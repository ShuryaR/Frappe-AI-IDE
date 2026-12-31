use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use chrono::Utc;
use collections::HashMap;
use frappe_studio_core::{
    BackupSiteInput, BenchInfo, BenchManager, BenchRunMode, BenchSource, CreateAppInput,
    CreateBenchInput, CreateSiteInput, DbAuthCredentials, DropSiteInput, GetAppInput, HealthReport,
    MariadbAuthMode, RestoreSiteInput, RunningBenchRecord, SiteAppsResult, SiteAppsStatus,
    app_scaffolder::{
        create_app, get_app, install_app_on_site, remove_app, uninstall_app_from_site,
    },
    bench_discovery::{DiscoverBenchesOptions, discover_benches},
    bench_runner::{
        build_bench_assets, create_bench, init_pilot_bench, list_site_apps, run_bench_command,
        run_frappe_cli_command, site_console_command, spawn_bench_process,
        stop_bench_process,
    },
    debugger_config::generate_zed_debug_config,
    health_checker::check_health,
    oobe_credentials::{default_oobe_credentials_path, read_oobe_credentials},
    port_allocator::{
        allocate_free_port_block, apply_port_block_to_bench, default_is_port_free,
        detect_port_conflicts,
    },
    process_registry::{BenchLock, ProcessRegistry, bench_log_path, default_data_dir},
    runtime_resolver::{resolve_existing_bench_node, which_binary},
    site_manager::{
        backup_site, check_hosts_warning, clear_site_cache, create_site, drop_site, migrate_site,
        restore_site,
    },
};
use fs::Fs;
use futures::{StreamExt as _, channel::mpsc};
use gpui::{App, AppContext as _, Context, Entity, SharedString, Task, WeakEntity, Window};
use project::{Project, project_settings::ProjectSettings};
use settings::{
    ContextServerCommand, ContextServerSettingsContent, DockSide, FrappeStudioMariadbAuthMode,
    RegisterSetting, Settings, SettingsStore,
};
use task::{SpawnInTerminal, TaskId};
use util::ResultExt as _;
use workspace::Workspace;

pub const DB_CREDENTIALS_URL: &str = "https://frappe-studio.local/mariadb-root";
const MAX_ACTIVITY_ENTRIES: usize = 50;
const MAX_LINES_PER_OPERATION: usize = 250;
const STOP_GRACE_TIMEOUT: Duration = Duration::from_secs(5);
const NOTICE_AUTO_DISMISS: Duration = Duration::from_millis(4500);

#[derive(Debug, Clone, PartialEq, RegisterSetting)]
pub struct FrappeStudioSettings {
    pub dock: DockSide,
    pub scan_roots: Vec<String>,
    pub manual_benches: Vec<String>,
    pub mariadb_auth_mode: MariadbAuthMode,
    pub mariadb_root_username: Option<String>,
    pub node_overrides: HashMap<String, String>,
}

impl Settings for FrappeStudioSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let studio = content.frappe_studio.as_ref();
        let mariadb_auth_mode = match studio
            .and_then(|section| section.mariadb_auth_mode)
            .unwrap_or(FrappeStudioMariadbAuthMode::Password)
        {
            FrappeStudioMariadbAuthMode::Password => MariadbAuthMode::Password,
            FrappeStudioMariadbAuthMode::Socket => MariadbAuthMode::Socket,
        };
        Self {
            dock: studio
                .and_then(|section| section.dock)
                .unwrap_or(DockSide::Left),
            scan_roots: studio
                .and_then(|section| section.scan_roots.clone())
                .unwrap_or_else(|| vec!["~/frappe-benches".to_string()]),
            manual_benches: studio
                .and_then(|section| section.manual_benches.clone())
                .unwrap_or_default(),
            mariadb_auth_mode,
            mariadb_root_username: studio.and_then(|section| section.mariadb_root_username.clone()),
            node_overrides: studio
                .and_then(|section| section.node_overrides.clone())
                .unwrap_or_default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeLevel {
    Info,
    Success,
    Warning,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivityStatus {
    Running,
    Succeeded,
    Failed,
}

impl ActivityStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ActivityEntry {
    pub id: String,
    pub operation: String,
    pub bench_name: Option<String>,
    pub status: ActivityStatus,
    pub updated_at: String,
    pub message: Option<String>,
    pub output_lines: Vec<String>,
}

pub struct StudioStore {
    window_id: String,
    data_dir: PathBuf,
    fs: Arc<dyn Fs>,
    project: Entity<Project>,
    pub benches: Vec<BenchInfo>,
    pub selected_bench_path: Option<PathBuf>,
    pub health: Option<HealthReport>,
    pub is_loading: bool,
    pub is_refreshing_health: bool,
    pub is_busy: bool,
    pub busy_label: Option<SharedString>,
    pub operations: Vec<ActivityEntry>,
    pub notice: Option<(SharedString, NoticeLevel)>,
    pub has_saved_db_password: bool,
    refresh_task: Task<()>,
    health_task: Task<()>,
    operation_task: Task<()>,
    notice_clear_task: Task<()>,
}

impl StudioStore {
    pub fn new(
        project: Entity<Project>,
        data_dir: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Self {
        let fs = project.read(cx).fs().clone();
        Self {
            window_id: uuid::Uuid::new_v4().to_string(),
            data_dir: data_dir.unwrap_or_else(default_data_dir),
            fs,
            project,
            benches: Vec::new(),
            selected_bench_path: None,
            health: None,
            is_loading: false,
            is_refreshing_health: false,
            is_busy: false,
            busy_label: None,
            operations: Vec::new(),
            notice: None,
            has_saved_db_password: false,
            refresh_task: Task::ready(()),
            health_task: Task::ready(()),
            operation_task: Task::ready(()),
            notice_clear_task: Task::ready(()),
        }
    }

    pub fn window_id(&self) -> &str {
        &self.window_id
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn fs(&self) -> &Arc<dyn Fs> {
        &self.fs
    }

    pub fn selected_bench(&self) -> Option<&BenchInfo> {
        let target = self.selected_bench_path.as_ref()?;
        self.benches
            .iter()
            .find(|bench| &bench.realpath == target || &bench.path == target)
    }

    pub fn db_auth_summary(&self, cx: &App) -> String {
        let settings = FrappeStudioSettings::get_global(cx);
        match settings.mariadb_auth_mode {
            MariadbAuthMode::Socket => format!(
                "socket ({})",
                settings
                    .mariadb_root_username
                    .as_deref()
                    .unwrap_or("current user")
            ),
            MariadbAuthMode::Password => {
                if self.has_saved_db_password {
                    "password (saved)".to_string()
                } else {
                    "password (not set)".to_string()
                }
            }
        }
    }

    pub fn select_bench(&mut self, bench_path: PathBuf, cx: &mut Context<Self>) {
        self.selected_bench_path = Some(bench_path.clone());
        cx.notify();
        self.ensure_site_apps_loaded(&bench_path, cx);
    }

    pub fn is_mcp_server_registered(&self, cx: &App) -> bool {
        cx.try_global::<SettingsStore>()
            .and_then(|store| store.try_get::<ProjectSettings>(None))
            .is_some_and(|settings| settings.context_servers.contains_key("frappe-studio"))
    }

    pub fn has_running_operation(&self) -> bool {
        self.operations
            .iter()
            .any(|entry| entry.status == ActivityStatus::Running)
    }

    pub fn last_operation_failed(&self) -> bool {
        self.operations
            .first()
            .is_some_and(|entry| entry.status == ActivityStatus::Failed)
    }

    pub fn clear_notice(&mut self, cx: &mut Context<Self>) {
        self.notice = None;
        self.notice_clear_task = Task::ready(());
        cx.notify();
    }

    pub fn clear_operations(&mut self, cx: &mut Context<Self>) {
        self.operations.clear();
        cx.notify();
    }

    pub fn set_notice(
        &mut self,
        message: impl Into<SharedString>,
        level: NoticeLevel,
        cx: &mut Context<Self>,
    ) {
        let message: SharedString = message.into();
        self.notice = Some((message.clone(), level));
        cx.notify();

        if matches!(level, NoticeLevel::Info | NoticeLevel::Success) {
            self.notice_clear_task = cx.spawn(async move |this, cx| {
                cx.background_executor().timer(NOTICE_AUTO_DISMISS).await;
                this.update(cx, |this, cx| {
                    if let Some((current, current_level)) = &this.notice
                        && current == &message
                        && *current_level == level
                    {
                        this.notice = None;
                        cx.notify();
                    }
                })
                .log_err();
            });
        } else {
            self.notice_clear_task = Task::ready(());
        }
    }

    fn guard_not_busy(&mut self, cx: &mut Context<Self>) -> bool {
        if self.is_busy {
            let current = self.busy_label.as_deref().unwrap_or("current operation");
            self.set_notice(
                format!("Wait for `{current}` to finish before starting another operation."),
                NoticeLevel::Warning,
                cx,
            );
            return false;
        }
        true
    }

    fn append_operation_lines(
        &mut self,
        operation_id: &str,
        new_lines: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        if new_lines.is_empty() {
            return;
        }
        if let Some(entry) = self
            .operations
            .iter_mut()
            .find(|item| item.id == operation_id)
        {
            entry.output_lines.extend(new_lines);
            if entry.output_lines.len() > MAX_LINES_PER_OPERATION {
                let overflow = entry.output_lines.len() - MAX_LINES_PER_OPERATION;
                entry.output_lines.drain(0..overflow);
            }
            entry.updated_at = Utc::now().format("%H:%M:%S").to_string();
            cx.notify();
        }
    }

    fn spawn_log_forwarder(
        &self,
        operation_id: String,
        mut receiver: mpsc::UnboundedReceiver<String>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            while let Some(first_line) = receiver.next().await {
                let mut batch = vec![first_line];
                while let Ok(next_line) = receiver.try_recv() {
                    batch.push(next_line);
                    if batch.len() >= 32 {
                        break;
                    }
                }
                let alive = this
                    .update(cx, |this, cx| {
                        this.append_operation_lines(&operation_id, batch, cx);
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
    }

    fn finish_operation_preserving_lines(
        &mut self,
        operation_id: &str,
        status: ActivityStatus,
        message: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(entry) = self
            .operations
            .iter_mut()
            .find(|item| item.id == operation_id)
        {
            entry.status = status;
            entry.updated_at = Utc::now().format("%H:%M:%S").to_string();
            entry.message = message;
        }
        cx.notify();
    }

    fn start_operation(
        &mut self,
        operation: impl Into<String>,
        bench_name: Option<String>,
        cx: &mut Context<Self>,
    ) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        let entry = ActivityEntry {
            id: id.clone(),
            operation: operation.into(),
            bench_name,
            status: ActivityStatus::Running,
            updated_at: Utc::now().format("%H:%M:%S").to_string(),
            message: None,
            output_lines: Vec::new(),
        };
        self.operations.insert(0, entry);
        if self.operations.len() > MAX_ACTIVITY_ENTRIES {
            self.operations.truncate(MAX_ACTIVITY_ENTRIES);
        }
        cx.notify();
        id
    }

    fn finish_operation(
        &mut self,
        operation_id: &str,
        status: ActivityStatus,
        message: Option<String>,
        lines: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(entry) = self
            .operations
            .iter_mut()
            .find(|item| item.id == operation_id)
        {
            entry.status = status;
            entry.updated_at = Utc::now().format("%H:%M:%S").to_string();
            entry.message = message;
            let trimmed: Vec<String> = if lines.len() > MAX_LINES_PER_OPERATION {
                lines[lines.len() - MAX_LINES_PER_OPERATION..].to_vec()
            } else {
                lines
            };
            entry.output_lines = trimmed;
        }
        cx.notify();
    }

    pub fn workspace_folders(&self, cx: &App) -> Vec<PathBuf> {
        self.project
            .read(cx)
            .visible_worktrees(cx)
            .filter(|worktree| worktree.read(cx).is_local())
            .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
            .collect()
    }

    pub fn refresh_all(&mut self, cx: &mut Context<Self>) {
        self.refresh_benches(cx);
        self.refresh_health(cx);
        self.check_db_credentials(cx);
    }

    pub fn refresh_benches(&mut self, cx: &mut Context<Self>) {
        let settings = FrappeStudioSettings::get_global(cx).clone();
        let workspace_folders = self.workspace_folders(cx);
        let options = DiscoverBenchesOptions {
            workspace_folders,
            scan_roots: settings.scan_roots.iter().map(PathBuf::from).collect(),
            manual_benches: settings.manual_benches.iter().map(PathBuf::from).collect(),
            pilot_benches_dir: None,
            home_dir: None,
        };
        let data_dir = self.data_dir.clone();
        let window_id = self.window_id.clone();
        let node_overrides = settings.node_overrides;
        let previous_sites: HashMap<
            PathBuf,
            HashMap<String, (Option<Vec<String>>, SiteAppsStatus, Option<String>)>,
        > = self
            .benches
            .iter()
            .map(|bench| {
                let map = bench
                    .sites
                    .iter()
                    .map(|site| {
                        (
                            site.name.clone(),
                            (
                                site.installed_apps.clone(),
                                site.apps_status,
                                site.apps_error.clone(),
                            ),
                        )
                    })
                    .collect();
                (bench.realpath.clone(), map)
            })
            .collect();

        self.is_loading = true;
        cx.notify();

        self.refresh_task = cx.spawn(async move |this, cx| {
            let discovered = cx
                .background_spawn(async move {
                    let mut benches = discover_benches(&options);
                    let registry = ProcessRegistry::new(data_dir);
                    registry.hydrate_benches(&mut benches, &window_id).log_err();

                    let snapshot = benches.clone();
                    for bench in &mut benches {
                        let override_key = bench.realpath.to_string_lossy().into_owned();
                        bench.node_version_override = node_overrides.get(&override_key).cloned();
                        let mut port_check = default_is_port_free;
                        bench.port_conflicts =
                            detect_port_conflicts(bench, &snapshot, Some(&mut port_check));

                        if let Some(prev_map) = previous_sites.get(&bench.realpath) {
                            for site in &mut bench.sites {
                                if let Some((apps, status, error)) = prev_map.get(&site.name) {
                                    site.installed_apps = apps.clone();
                                    site.apps_status = *status;
                                    site.apps_error = error.clone();
                                }
                            }
                        }
                    }
                    benches
                })
                .await;

            this.update(cx, |this, cx| {
                this.is_loading = false;
                this.benches = discovered;
                let still_exists = this.selected_bench_path.as_ref().is_some_and(|selected| {
                    this.benches
                        .iter()
                        .any(|bench| &bench.realpath == selected || &bench.path == selected)
                });
                if !still_exists {
                    this.selected_bench_path =
                        this.benches.first().map(|bench| bench.realpath.clone());
                }
                let selected_for_lazy = this.selected_bench_path.clone();
                cx.notify();
                if let Some(path) = selected_for_lazy {
                    this.ensure_site_apps_loaded(&path, cx);
                }
            })
            .log_err();
        });
    }

    pub fn ensure_site_apps_loaded(&mut self, bench_path: &Path, cx: &mut Context<Self>) {
        let idle_sites: Vec<String> = self
            .find_bench(bench_path)
            .map(|bench| {
                bench
                    .sites
                    .iter()
                    .filter(|site| site.apps_status == SiteAppsStatus::Idle)
                    .map(|site| site.name.clone())
                    .collect()
            })
            .unwrap_or_default();

        for site_name in idle_sites {
            self.load_site_apps(bench_path.to_path_buf(), site_name, cx);
        }
    }

    pub fn refresh_health(&mut self, cx: &mut Context<Self>) {
        self.is_refreshing_health = true;
        cx.notify();
        self.health_task = cx.spawn(async move |this, cx| {
            let report = cx.background_spawn(async move { check_health() }).await;
            this.update(cx, |this, cx| {
                this.is_refreshing_health = false;
                this.health = Some(report);
                cx.notify();
            })
            .log_err();
        });
    }

    pub fn check_db_credentials(&mut self, cx: &mut Context<Self>) {
        let provider = zed_credentials_provider::global(cx);
        cx.spawn(async move |this, cx| {
            let existing = provider
                .read_credentials(DB_CREDENTIALS_URL, cx)
                .await
                .ok()
                .flatten();

            let has_password = if existing.is_some() {
                true
            } else {
                let oobe = cx
                    .background_spawn(async move {
                        read_oobe_credentials(&default_oobe_credentials_path())
                    })
                    .await;
                if let Some(creds) = oobe {
                    let username = creds
                        .root_username
                        .unwrap_or_else(|| "root".to_string());
                    provider
                        .write_credentials(
                            DB_CREDENTIALS_URL,
                            &username,
                            creds.root_password.as_bytes(),
                            cx,
                        )
                        .await
                        .is_ok()
                } else {
                    false
                }
            };

            this.update(cx, |this, cx| {
                this.has_saved_db_password = has_password;
                cx.notify();
            })
            .log_err();
        })
        .detach();
    }

    pub fn save_db_password(
        &mut self,
        username: Option<String>,
        password: String,
        cx: &mut Context<Self>,
    ) {
        if password.is_empty() {
            self.set_notice(
                "MariaDB root password cannot be empty.",
                NoticeLevel::Warning,
                cx,
            );
            return;
        }
        let provider = zed_credentials_provider::global(cx);
        let effective_user = username
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "root".to_string());

        cx.spawn(async move |this, cx| {
            let result = provider
                .write_credentials(DB_CREDENTIALS_URL, &effective_user, password.as_bytes(), cx)
                .await;
            this.update(cx, |this, cx| match result {
                Ok(()) => {
                    this.has_saved_db_password = true;
                    this.set_notice(
                        "Saved MariaDB root password.",
                        NoticeLevel::Success,
                        cx,
                    );
                }
                Err(error) => {
                    this.set_notice(
                        format!("Failed to save MariaDB password: {error}"),
                        NoticeLevel::Error,
                        cx,
                    );
                }
            })
            .log_err();
        })
        .detach();
    }

    pub fn clear_db_password(&mut self, cx: &mut Context<Self>) {
        let provider = zed_credentials_provider::global(cx);
        cx.spawn(async move |this, cx| {
            let result = provider.delete_credentials(DB_CREDENTIALS_URL, cx).await;
            this.update(cx, |this, cx| match result {
                Ok(()) => {
                    this.has_saved_db_password = false;
                    this.set_notice("Cleared saved MariaDB password.", NoticeLevel::Info, cx);
                }
                Err(error) => {
                    this.set_notice(
                        format!("Failed to clear MariaDB password: {error}"),
                        NoticeLevel::Error,
                        cx,
                    );
                }
            })
            .log_err();
        })
        .detach();
    }

    pub fn start_bench(
        &mut self,
        bench_path: PathBuf,
        mode: BenchRunMode,
        cx: &mut Context<Self>,
    ) {
        let Some(bench) = self.find_bench(&bench_path).cloned() else {
            return;
        };
        if !self.guard_not_busy(cx) {
            return;
        }
        if bench.status.is_running() {
            self.set_notice(
                format!("Bench `{}` is already running.", bench.name),
                NoticeLevel::Info,
                cx,
            );
            return;
        }

        let data_dir = self.data_dir.clone();
        let window_id = self.window_id.clone();
        let mode_label = match mode {
            BenchRunMode::Normal => "Start bench",
            BenchRunMode::Debug => "Start bench (Debug Mode)",
        };
        let op_id = self.start_operation(mode_label, Some(bench.name.clone()), cx);
        self.begin_busy(format!("{mode_label}: {}", bench.name), cx);

        self.operation_task = cx.spawn(async move |this, cx| {
            let result: Result<u32> = cx
                .background_spawn(async move {
                    let _lock = BenchLock::acquire(&data_dir, &bench.realpath)?;
                    let node = resolve_existing_bench_node(
                        bench.node_version_override.as_deref(),
                        bench.node_path.as_deref(),
                    );
                    let log_path = bench_log_path(&data_dir, &bench.realpath);
                    let pgid =
                        spawn_bench_process(&bench, mode, node.node_bin_dir.as_deref(), &log_path)?;
                    let registry = ProcessRegistry::new(data_dir);
                    registry.register(RunningBenchRecord {
                        bench_path: bench.realpath.clone(),
                        pgid,
                        mode,
                        owner_window_id: window_id,
                        started_at: Utc::now().to_rfc3339(),
                    })?;
                    Ok(pgid)
                })
                .await;

            this.update(cx, |this, cx| {
                this.end_busy(cx);
                match result {
                    Ok(pgid) => {
                        let detail = match mode {
                            BenchRunMode::Normal => format!("Started bench (pgid {pgid})."),
                            BenchRunMode::Debug => format!(
                                "Started in Debug Mode without web (pgid {pgid}). Attach Debugpy via `.zed/debug.json`."
                            ),
                        };
                        this.finish_operation(
                            &op_id,
                            ActivityStatus::Succeeded,
                            Some(detail.clone()),
                            vec![detail.clone()],
                            cx,
                        );
                        this.set_notice(detail, NoticeLevel::Success, cx);
                        this.refresh_benches(cx);
                    }
                    Err(error) => {
                        let msg = format!("Start failed: {error}");
                        this.finish_operation(
                            &op_id,
                            ActivityStatus::Failed,
                            Some(msg.clone()),
                            vec![msg.clone()],
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Error, cx);
                    }
                }
            })
            .log_err();
        });
    }

    pub fn stop_bench(&mut self, bench_path: PathBuf, cx: &mut Context<Self>) {
        let Some(bench) = self.find_bench(&bench_path).cloned() else {
            return;
        };
        if !self.guard_not_busy(cx) {
            return;
        }
        if !bench.status.is_running() && bench.pgid.is_none() {
            self.set_notice("Bench is not running.", NoticeLevel::Info, cx);
            return;
        }
        let pgid = bench.pgid;
        let bench_name = bench.name.clone();

        let data_dir = self.data_dir.clone();
        let op_id = self.start_operation("Stop bench", Some(bench_name.clone()), cx);
        self.begin_busy(format!("Stopping {bench_name}"), cx);

        self.operation_task = cx.spawn(async move |this, cx| {
            let result: Result<()> = cx
                .background_spawn(async move {
                    let _lock = BenchLock::acquire(&data_dir, &bench.realpath)?;
                    stop_bench_process(&bench, pgid, STOP_GRACE_TIMEOUT)?;
                    let registry = ProcessRegistry::new(data_dir);
                    registry.unregister(&bench.realpath)?;
                    Ok(())
                })
                .await;

            this.update(cx, |this, cx| {
                this.end_busy(cx);
                match result {
                    Ok(()) => {
                        let message = format!("Stopped bench `{bench_name}`.");
                        this.finish_operation(
                            &op_id,
                            ActivityStatus::Succeeded,
                            Some(message.clone()),
                            vec![message.clone()],
                            cx,
                        );
                        this.set_notice(message, NoticeLevel::Success, cx);
                        this.refresh_benches(cx);
                    }
                    Err(error) => {
                        let msg = format!("Stop failed: {error}");
                        this.finish_operation(
                            &op_id,
                            ActivityStatus::Failed,
                            Some(msg.clone()),
                            vec![msg.clone()],
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Error, cx);
                    }
                }
            })
            .log_err();
        });
    }

    pub fn open_bench_logs_terminal(
        &self,
        bench: &BenchInfo,
        workspace: &WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let log_path = bench_log_path(&self.data_dir, &bench.realpath);
        let label = format!("Frappe Logs: {}", bench.name);
        let task = SpawnInTerminal {
            id: TaskId(format!("frappe-studio-logs-{}", bench.name)),
            full_label: label.clone(),
            label,
            command: None,
            shell: task::Shell::WithArguments {
                program: "tail".to_string(),
                args: vec![
                    "-n".to_string(),
                    "200".to_string(),
                    "-F".to_string(),
                    log_path.to_string_lossy().into_owned(),
                ],
                title_override: None,
            },
            cwd: Some(bench.path.clone()),
            use_new_terminal: true,
            allow_concurrent_runs: true,
            show_summary: false,
            show_command: false,
            show_rerun: false,
            ..SpawnInTerminal::default()
        };
        workspace
            .update(cx, |workspace, cx| {
                workspace.spawn_in_terminal(task, window, cx).detach();
            })
            .log_err();
    }

    pub fn open_site_console_terminal(
        &self,
        bench: &BenchInfo,
        site_name: &str,
        workspace: &WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let label = format!("Bench Console: {site_name}");
        let mut env = collections::HashMap::default();
        env.insert("FRAPPE_DOCKER_BUILD".to_string(), "1".to_string());
        let (program, args, cwd) = site_console_command(bench, site_name);
        let task = SpawnInTerminal {
            id: TaskId(format!("frappe-studio-console-{site_name}")),
            full_label: label.clone(),
            label,
            command: None,
            shell: task::Shell::WithArguments {
                program,
                args,
                title_override: None,
            },
            cwd: Some(cwd),
            env,
            use_new_terminal: true,
            allow_concurrent_runs: true,
            show_summary: false,
            show_command: true,
            show_rerun: true,
            ..SpawnInTerminal::default()
        };
        workspace
            .update(cx, |workspace, cx| {
                workspace.spawn_in_terminal(task, window, cx).detach();
            })
            .log_err();
    }

    pub fn build_assets_action(&mut self, bench_path: PathBuf, cx: &mut Context<Self>) {
        let Some(bench) = self.find_bench(&bench_path).cloned() else {
            return;
        };
        if !self.guard_not_busy(cx) {
            return;
        }
        let label = "Build assets".to_string();
        let data_dir = self.data_dir.clone();
        let op_id = self.start_operation(label.clone(), Some(bench.name.clone()), cx);
        self.begin_busy(label.clone(), cx);
        let (line_tx, line_rx) = mpsc::unbounded::<String>();
        let forwarder = self.spawn_log_forwarder(op_id.clone(), line_rx, cx);

        self.operation_task = cx.spawn(async move |this, cx| {
            let result: Result<()> = cx
                .background_spawn(async move {
                    let _lock = BenchLock::acquire(&data_dir, &bench.realpath)?;
                    let node = resolve_existing_bench_node(
                        bench.node_version_override.as_deref(),
                        bench.node_path.as_deref(),
                    );
                    let mut sink = |line: &str| {
                        line_tx.unbounded_send(line.to_string()).log_err();
                    };
                    build_bench_assets(&bench, node.node_bin_dir.as_deref(), &mut sink)
                })
                .await;
            forwarder.await;

            this.update(cx, |this, cx| {
                this.end_busy(cx);
                match result {
                    Ok(()) => {
                        let msg = format!("{label} completed.");
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Succeeded,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Success, cx);
                        this.refresh_benches(cx);
                    }
                    Err(error) => {
                        let msg = format!("{label} failed: {error}");
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Failed,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Error, cx);
                    }
                }
            })
            .log_err();
        });
    }

    pub fn init_pilot_bench_action(&mut self, bench_path: PathBuf, cx: &mut Context<Self>) {
        let Some(bench) = self.find_bench(&bench_path).cloned() else {
            return;
        };
        if !self.guard_not_busy(cx) {
            return;
        }
        let bench_name = bench.name.clone();
        let label = format!("Initialize Pilot bench {bench_name}");
        let data_dir = self.data_dir.clone();
        let op_id = self.start_operation(label.clone(), Some(bench_name.clone()), cx);
        self.begin_busy(label.clone(), cx);
        let (line_tx, line_rx) = mpsc::unbounded::<String>();
        let forwarder = self.spawn_log_forwarder(op_id.clone(), line_rx, cx);

        self.operation_task = cx.spawn(async move |this, cx| {
            let result: Result<()> = cx
                .background_spawn(async move {
                    let _lock = BenchLock::acquire(&data_dir, &bench.realpath)?;
                    let mut sink = |line: &str| {
                        line_tx.unbounded_send(line.to_string()).log_err();
                    };
                    init_pilot_bench(&bench, false, &mut sink)
                })
                .await;
            forwarder.await;

            this.update(cx, |this, cx| {
                this.end_busy(cx);
                match result {
                    Ok(()) => {
                        let msg = format!("Initialized Pilot bench `{bench_name}`.");
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Succeeded,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Success, cx);
                        this.refresh_benches(cx);
                    }
                    Err(error) => {
                        let msg = format!("Pilot init failed: {error}");
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Failed,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Error, cx);
                    }
                }
            })
            .log_err();
        });
    }

    pub fn enable_developer_mode_action(
        &mut self,
        bench_path: PathBuf,
        site_name: String,
        cx: &mut Context<Self>,
    ) {
        let Some(bench) = self.find_bench(&bench_path).cloned() else {
            return;
        };
        if !self.guard_not_busy(cx) {
            return;
        }
        let label = format!("Enable developer_mode on {site_name}");
        let data_dir = self.data_dir.clone();
        let op_id = self.start_operation(label.clone(), Some(bench.name.clone()), cx);
        self.begin_busy(label.clone(), cx);
        let (line_tx, line_rx) = mpsc::unbounded::<String>();
        let forwarder = self.spawn_log_forwarder(op_id.clone(), line_rx, cx);

        self.operation_task = cx.spawn(async move |this, cx| {
            let result: Result<()> = cx
                .background_spawn(async move {
                    let _lock = BenchLock::acquire(&data_dir, &bench.realpath)?;
                    let node = resolve_existing_bench_node(
                        bench.node_version_override.as_deref(),
                        bench.node_path.as_deref(),
                    );
                    let mut sink = |line: &str| {
                        line_tx.unbounded_send(line.to_string()).log_err();
                    };
                    let args = vec![
                        "--site".to_string(),
                        site_name.clone(),
                        "set-config".to_string(),
                        "developer_mode".to_string(),
                        "1".to_string(),
                    ];
                    run_frappe_cli_command(
                        &bench,
                        &args,
                        node.node_bin_dir.as_deref(),
                        &[],
                        &mut sink,
                    )?;
                    Ok(())
                })
                .await;
            forwarder.await;

            this.update(cx, |this, cx| {
                this.end_busy(cx);
                match result {
                    Ok(()) => {
                        let msg = format!("{label} completed.");
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Succeeded,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Success, cx);
                        this.refresh_benches(cx);
                    }
                    Err(error) => {
                        let msg = format!("{label} failed: {error}");
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Failed,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Error, cx);
                    }
                }
            })
            .log_err();
        });
    }

    pub fn run_bench_cli_action(
        &mut self,
        bench_path: PathBuf,
        label: impl Into<String>,
        args: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(bench) = self.find_bench(&bench_path).cloned() else {
            return;
        };
        if !self.guard_not_busy(cx) {
            return;
        }
        let label = label.into();
        let data_dir = self.data_dir.clone();
        let op_id = self.start_operation(label.clone(), Some(bench.name.clone()), cx);
        self.begin_busy(label.clone(), cx);
        let (line_tx, line_rx) = mpsc::unbounded::<String>();
        let forwarder = self.spawn_log_forwarder(op_id.clone(), line_rx, cx);

        self.operation_task = cx.spawn(async move |this, cx| {
            let result: Result<()> = cx
                .background_spawn(async move {
                    let _lock = BenchLock::acquire(&data_dir, &bench.realpath)?;
                    let node = resolve_existing_bench_node(
                        bench.node_version_override.as_deref(),
                        bench.node_path.as_deref(),
                    );
                    let mut sink = |line: &str| {
                        line_tx.unbounded_send(line.to_string()).log_err();
                    };
                    run_frappe_cli_command(&bench, &args, node.node_bin_dir.as_deref(), &[], &mut sink)?;
                    Ok(())
                })
                .await;
            forwarder.await;

            this.update(cx, |this, cx| {
                this.end_busy(cx);
                match result {
                    Ok(()) => {
                        let msg = format!("{label} completed.");
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Succeeded,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Success, cx);
                        this.refresh_benches(cx);
                    }
                    Err(error) => {
                        let msg = format!("{label} failed: {error}");
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Failed,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Error, cx);
                    }
                }
            })
            .log_err();
        });
    }

    pub fn create_new_bench(&mut self, input: CreateBenchInput, cx: &mut Context<Self>) {
        if !self.guard_not_busy(cx) {
            return;
        }
        let existing = self.benches.clone();
        let fs = self.fs.clone();
        let bench_name = input.name.clone();
        let op_id = self.start_operation("Create bench", Some(bench_name.clone()), cx);
        self.begin_busy(format!("Creating bench {bench_name}"), cx);
        let (line_tx, line_rx) = mpsc::unbounded::<String>();
        let forwarder = self.spawn_log_forwarder(op_id.clone(), line_rx, cx);

        self.operation_task = cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let mut sink = |line: &str| {
                        line_tx.unbounded_send(line.to_string()).log_err();
                    };
                    create_bench(&input, &existing, &mut sink)
                })
                .await;
            forwarder.await;

            this.update(cx, |this, cx| {
                this.end_busy(cx);
                match result {
                    Ok(created) => {
                        if created.source != BenchSource::Pilot {
                            let path_str = created.realpath.to_string_lossy().into_owned();
                            settings::update_settings_file(fs, cx, move |settings, _| {
                                let section = settings.frappe_studio.get_or_insert_default();
                                let list = section.manual_benches.get_or_insert_default();
                                if !list.contains(&path_str) {
                                    list.push(path_str);
                                }
                            });
                        }
                        this.selected_bench_path = Some(created.realpath.clone());
                        let msg = format!(
                            "Created {} bench `{}`.",
                            created.manager.label(),
                            created.name
                        );
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Succeeded,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Success, cx);
                        this.refresh_benches(cx);
                    }
                    Err(error) => {
                        let msg = format!("Failed to create bench: {error}");
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Failed,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Error, cx);
                    }
                }
            })
            .log_err();
        });
    }

    pub fn add_manual_bench(&mut self, path_input: String, cx: &mut Context<Self>) {
        let trimmed = path_input.trim().to_string();
        if trimmed.is_empty() {
            self.set_notice("Bench path cannot be empty.", NoticeLevel::Warning, cx);
            return;
        }
        let fs = self.fs.clone();
        let inserted = trimmed.clone();
        settings::update_settings_file(fs, cx, move |settings, _| {
            let section = settings.frappe_studio.get_or_insert_default();
            let list = section.manual_benches.get_or_insert_default();
            if !list.contains(&inserted) {
                list.push(inserted);
            }
        });
        self.set_notice(
            format!("Registered bench `{trimmed}`."),
            NoticeLevel::Success,
            cx,
        );
        self.refresh_benches(cx);
    }

    pub fn unregister_manual_bench(&mut self, bench_path: PathBuf, cx: &mut Context<Self>) {
        let target_raw = bench_path.to_string_lossy().into_owned();
        let fs = self.fs.clone();
        settings::update_settings_file(fs, cx, move |settings, _| {
            if let Some(section) = settings.frappe_studio.as_mut() {
                if let Some(list) = section.manual_benches.as_mut() {
                    list.retain(|entry| entry != &target_raw);
                }
            }
        });
        self.set_notice("Removed bench from manual list.", NoticeLevel::Info, cx);
        self.refresh_benches(cx);
    }

    pub fn load_site_apps(
        &mut self,
        bench_path: PathBuf,
        site_name: String,
        cx: &mut Context<Self>,
    ) {
        let Some(bench) = self.find_bench(&bench_path).cloned() else {
            return;
        };
        if let Some(target_bench) = self
            .benches
            .iter_mut()
            .find(|item| item.realpath == bench.realpath)
        {
            if let Some(site) = target_bench.sites.iter_mut().find(|s| s.name == site_name) {
                site.apps_status = SiteAppsStatus::Loading;
                site.apps_error = None;
            }
        }
        cx.notify();

        let target_realpath = bench.realpath.clone();
        let target_site = site_name.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let node = resolve_existing_bench_node(
                        bench.node_version_override.as_deref(),
                        bench.node_path.as_deref(),
                    );
                    list_site_apps(&bench, &site_name, node.node_bin_dir.as_deref())
                })
                .await;

            this.update(cx, |this, cx| {
                if let Some(target_bench) = this
                    .benches
                    .iter_mut()
                    .find(|item| item.realpath == target_realpath)
                {
                    if let Some(site) = target_bench
                        .sites
                        .iter_mut()
                        .find(|item| item.name == target_site)
                    {
                        match result {
                            Ok(SiteAppsResult::Ok { apps }) => {
                                site.installed_apps = Some(apps);
                                site.apps_status = SiteAppsStatus::Ok;
                                site.apps_error = None;
                            }
                            Ok(SiteAppsResult::DbOffline { message }) => {
                                site.apps_status = SiteAppsStatus::DbOffline;
                                site.apps_error = Some(message);
                            }
                            Err(error) => {
                                site.apps_status = SiteAppsStatus::DbOffline;
                                site.apps_error = Some(error.to_string());
                            }
                        }
                    }
                }
                cx.notify();
            })
            .log_err();
        })
        .detach();
    }

    pub fn create_site_action(
        &mut self,
        bench_path: PathBuf,
        input: CreateSiteInput,
        cx: &mut Context<Self>,
    ) {
        let Some(bench) = self.find_bench(&bench_path).cloned() else {
            return;
        };
        if !self.guard_not_busy(cx) {
            return;
        }
        let settings = FrappeStudioSettings::get_global(cx).clone();
        let data_dir = self.data_dir.clone();
        let provider = Some(zed_credentials_provider::global(cx));
        let site_name = input.site_name.clone();
        let op_id = self.start_operation(
            format!("Create site {site_name}"),
            Some(bench.name.clone()),
            cx,
        );
        self.begin_busy(format!("Creating site {site_name}"), cx);
        let (line_tx, line_rx) = mpsc::unbounded::<String>();
        let forwarder = self.spawn_log_forwarder(op_id.clone(), line_rx, cx);

        self.operation_task = cx.spawn(async move |this, cx| {
            let db_auth = resolve_db_auth_for_bench(
                bench.manager,
                settings.mariadb_auth_mode,
                settings.mariadb_root_username,
                provider,
                cx,
            )
            .await;

            let result: Result<()> = match db_auth {
                Ok(auth) => {
                    cx.background_spawn(async move {
                        let _lock = BenchLock::acquire(&data_dir, &bench.realpath)?;
                        let node = resolve_existing_bench_node(
                            bench.node_version_override.as_deref(),
                            bench.node_path.as_deref(),
                        );
                        let mut sink = |line: &str| {
                            line_tx.unbounded_send(line.to_string()).log_err();
                        };
                        create_site(&bench, &input, &auth, node.node_bin_dir.as_deref(), &mut sink)
                    })
                    .await
                }
                Err(error) => {
                    drop(line_tx);
                    Err(error)
                }
            };
            forwarder.await;

            this.update(cx, |this, cx| {
                this.end_busy(cx);
                match result {
                    Ok(()) => {
                        let hosts_warning = check_hosts_warning(&site_name, None);
                        let (msg, level) = if let Some(warning) = hosts_warning {
                            (
                                format!("Created site `{site_name}`. {warning}"),
                                NoticeLevel::Warning,
                            )
                        } else {
                            (
                                format!("Created site `{site_name}` with developer_mode enabled."),
                                NoticeLevel::Success,
                            )
                        };
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Succeeded,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, level, cx);
                        this.refresh_benches(cx);
                    }
                    Err(error) => {
                        let msg = format!("Create site failed: {error}");
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Failed,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Error, cx);
                    }
                }
            })
            .log_err();
        });
    }

    pub fn migrate_site_action(
        &mut self,
        bench_path: PathBuf,
        site_name: String,
        cx: &mut Context<Self>,
    ) {
        let Some(bench) = self.find_bench(&bench_path).cloned() else {
            return;
        };
        if !self.guard_not_busy(cx) {
            return;
        }
        let data_dir = self.data_dir.clone();
        let op_id = self.start_operation(
            format!("Migrate {site_name}"),
            Some(bench.name.clone()),
            cx,
        );
        self.begin_busy(format!("Migrating {site_name}"), cx);
        let (line_tx, line_rx) = mpsc::unbounded::<String>();
        let forwarder = self.spawn_log_forwarder(op_id.clone(), line_rx, cx);

        self.operation_task = cx.spawn(async move |this, cx| {
            let result: Result<()> = cx
                .background_spawn(async move {
                    let _lock = BenchLock::acquire(&data_dir, &bench.realpath)?;
                    let node = resolve_existing_bench_node(
                        bench.node_version_override.as_deref(),
                        bench.node_path.as_deref(),
                    );
                    let mut sink = |line: &str| {
                        line_tx.unbounded_send(line.to_string()).log_err();
                    };
                    migrate_site(&bench, &site_name, node.node_bin_dir.as_deref(), &mut sink)
                })
                .await;
            forwarder.await;

            this.update(cx, |this, cx| {
                this.end_busy(cx);
                match result {
                    Ok(()) => {
                        let msg = "Site migration complete.".to_string();
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Succeeded,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Success, cx);
                    }
                    Err(error) => {
                        let msg = format!("Migrate failed: {error}");
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Failed,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Error, cx);
                    }
                }
            })
            .log_err();
        });
    }

    pub fn clear_site_cache_action(
        &mut self,
        bench_path: PathBuf,
        site_name: String,
        cx: &mut Context<Self>,
    ) {
        let Some(bench) = self.find_bench(&bench_path).cloned() else {
            return;
        };
        if !self.guard_not_busy(cx) {
            return;
        }
        let data_dir = self.data_dir.clone();
        let op_id = self.start_operation(
            format!("Clear cache: {site_name}"),
            Some(bench.name.clone()),
            cx,
        );
        self.begin_busy(format!("Clearing cache for {site_name}"), cx);
        let (line_tx, line_rx) = mpsc::unbounded::<String>();
        let forwarder = self.spawn_log_forwarder(op_id.clone(), line_rx, cx);

        self.operation_task = cx.spawn(async move |this, cx| {
            let result: Result<()> = cx
                .background_spawn(async move {
                    let _lock = BenchLock::acquire(&data_dir, &bench.realpath)?;
                    let node = resolve_existing_bench_node(
                        bench.node_version_override.as_deref(),
                        bench.node_path.as_deref(),
                    );
                    let mut sink = |line: &str| {
                        line_tx.unbounded_send(line.to_string()).log_err();
                    };
                    clear_site_cache(&bench, &site_name, node.node_bin_dir.as_deref(), &mut sink)
                })
                .await;
            forwarder.await;

            this.update(cx, |this, cx| {
                this.end_busy(cx);
                match result {
                    Ok(()) => {
                        let msg = "Cleared site cache.".to_string();
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Succeeded,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Success, cx);
                    }
                    Err(error) => {
                        let msg = format!("Clear cache failed: {error}");
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Failed,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Error, cx);
                    }
                }
            })
            .log_err();
        });
    }

    pub fn backup_site_action(
        &mut self,
        bench_path: PathBuf,
        input: BackupSiteInput,
        cx: &mut Context<Self>,
    ) {
        let Some(bench) = self.find_bench(&bench_path).cloned() else {
            return;
        };
        if !self.guard_not_busy(cx) {
            return;
        }
        let data_dir = self.data_dir.clone();
        let op_id = self.start_operation(
            format!("Backup {}", input.site_name),
            Some(bench.name.clone()),
            cx,
        );
        self.begin_busy(format!("Backing up {}", input.site_name), cx);
        let (line_tx, line_rx) = mpsc::unbounded::<String>();
        let forwarder = self.spawn_log_forwarder(op_id.clone(), line_rx, cx);

        self.operation_task = cx.spawn(async move |this, cx| {
            let result: Result<()> = cx
                .background_spawn(async move {
                    let _lock = BenchLock::acquire(&data_dir, &bench.realpath)?;
                    let node = resolve_existing_bench_node(
                        bench.node_version_override.as_deref(),
                        bench.node_path.as_deref(),
                    );
                    let mut sink = |line: &str| {
                        line_tx.unbounded_send(line.to_string()).log_err();
                    };
                    backup_site(&bench, &input, node.node_bin_dir.as_deref(), &mut sink)
                })
                .await;
            forwarder.await;

            this.update(cx, |this, cx| {
                this.end_busy(cx);
                match result {
                    Ok(()) => {
                        let msg = "Site backup completed.".to_string();
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Succeeded,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Success, cx);
                    }
                    Err(error) => {
                        let msg = format!("Backup failed: {error}");
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Failed,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Error, cx);
                    }
                }
            })
            .log_err();
        });
    }

    pub fn restore_site_action(
        &mut self,
        bench_path: PathBuf,
        input: RestoreSiteInput,
        cx: &mut Context<Self>,
    ) {
        let Some(bench) = self.find_bench(&bench_path).cloned() else {
            return;
        };
        if !self.guard_not_busy(cx) {
            return;
        }
        let settings = FrappeStudioSettings::get_global(cx).clone();
        let data_dir = self.data_dir.clone();
        let provider = Some(zed_credentials_provider::global(cx));
        let op_id = self.start_operation(
            format!("Restore {}", input.site_name),
            Some(bench.name.clone()),
            cx,
        );
        self.begin_busy(format!("Restoring {}", input.site_name), cx);
        let (line_tx, line_rx) = mpsc::unbounded::<String>();
        let forwarder = self.spawn_log_forwarder(op_id.clone(), line_rx, cx);

        self.operation_task = cx.spawn(async move |this, cx| {
            let db_auth = resolve_db_auth_for_bench(
                bench.manager,
                settings.mariadb_auth_mode,
                settings.mariadb_root_username,
                provider,
                cx,
            )
            .await;

            let result: Result<()> = match db_auth {
                Ok(auth) => {
                    cx.background_spawn(async move {
                        let _lock = BenchLock::acquire(&data_dir, &bench.realpath)?;
                        let node = resolve_existing_bench_node(
                            bench.node_version_override.as_deref(),
                            bench.node_path.as_deref(),
                        );
                        let mut sink = |line: &str| {
                            line_tx.unbounded_send(line.to_string()).log_err();
                        };
                        restore_site(
                            &bench,
                            &input,
                            &auth,
                            node.node_bin_dir.as_deref(),
                            &mut sink,
                        )
                    })
                    .await
                }
                Err(error) => {
                    drop(line_tx);
                    Err(error)
                }
            };
            forwarder.await;

            this.update(cx, |this, cx| {
                this.end_busy(cx);
                match result {
                    Ok(()) => {
                        let msg = "Site restore completed.".to_string();
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Succeeded,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Success, cx);
                    }
                    Err(error) => {
                        let msg = format!("Restore failed: {error}");
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Failed,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Error, cx);
                    }
                }
            })
            .log_err();
        });
    }

    pub fn drop_site_action(
        &mut self,
        bench_path: PathBuf,
        input: DropSiteInput,
        cx: &mut Context<Self>,
    ) {
        let Some(bench) = self.find_bench(&bench_path).cloned() else {
            return;
        };
        if !self.guard_not_busy(cx) {
            return;
        }
        let settings = FrappeStudioSettings::get_global(cx).clone();
        let data_dir = self.data_dir.clone();
        let provider = Some(zed_credentials_provider::global(cx));
        let site_name = input.site_name.clone();
        let op_id = self.start_operation(
            format!("Drop site {site_name}"),
            Some(bench.name.clone()),
            cx,
        );
        self.begin_busy(format!("Dropping {site_name}"), cx);
        let (line_tx, line_rx) = mpsc::unbounded::<String>();
        let forwarder = self.spawn_log_forwarder(op_id.clone(), line_rx, cx);

        self.operation_task = cx.spawn(async move |this, cx| {
            let db_auth = resolve_db_auth_for_bench(
                bench.manager,
                settings.mariadb_auth_mode,
                settings.mariadb_root_username,
                provider,
                cx,
            )
            .await;

            let result: Result<()> = match db_auth {
                Ok(auth) => {
                    cx.background_spawn(async move {
                        let _lock = BenchLock::acquire(&data_dir, &bench.realpath)?;
                        let node = resolve_existing_bench_node(
                            bench.node_version_override.as_deref(),
                            bench.node_path.as_deref(),
                        );
                        let mut sink = |line: &str| {
                            line_tx.unbounded_send(line.to_string()).log_err();
                        };
                        drop_site(&bench, &input, &auth, node.node_bin_dir.as_deref(), &mut sink)
                    })
                    .await
                }
                Err(error) => {
                    drop(line_tx);
                    Err(error)
                }
            };
            forwarder.await;

            this.update(cx, |this, cx| {
                this.end_busy(cx);
                match result {
                    Ok(()) => {
                        let msg = format!("Dropped site `{site_name}`.");
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Succeeded,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Success, cx);
                        this.refresh_benches(cx);
                    }
                    Err(error) => {
                        let msg = format!("Drop site failed: {error}");
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Failed,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Error, cx);
                    }
                }
            })
            .log_err();
        });
    }

    pub fn create_app_action(
        &mut self,
        bench_path: PathBuf,
        input: CreateAppInput,
        cx: &mut Context<Self>,
    ) {
        let Some(bench) = self.find_bench(&bench_path).cloned() else {
            return;
        };
        if !self.guard_not_busy(cx) {
            return;
        }
        let data_dir = self.data_dir.clone();
        let app_name = input.app_name.clone();
        let op_id = self.start_operation(
            format!("Create app {app_name}"),
            Some(bench.name.clone()),
            cx,
        );
        self.begin_busy(format!("Creating app {app_name}"), cx);
        let (line_tx, line_rx) = mpsc::unbounded::<String>();
        let forwarder = self.spawn_log_forwarder(op_id.clone(), line_rx, cx);

        self.operation_task = cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let _lock = BenchLock::acquire(&data_dir, &bench.realpath)?;
                    let node = resolve_existing_bench_node(
                        bench.node_version_override.as_deref(),
                        bench.node_path.as_deref(),
                    );
                    let mut sink = |line: &str| {
                        line_tx.unbounded_send(line.to_string()).log_err();
                    };
                    create_app(&bench, &input, node.node_bin_dir.as_deref(), &mut sink)
                })
                .await;
            forwarder.await;

            this.update(cx, |this, cx| {
                this.end_busy(cx);
                match result {
                    Ok(_) => {
                        let msg = format!("Created app `{app_name}`.");
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Succeeded,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Success, cx);
                        this.refresh_benches(cx);
                    }
                    Err(error) => {
                        let msg = format!("Create app failed: {error}");
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Failed,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Error, cx);
                    }
                }
            })
            .log_err();
        });
    }

    pub fn get_app_action(
        &mut self,
        bench_path: PathBuf,
        input: GetAppInput,
        cx: &mut Context<Self>,
    ) {
        let Some(bench) = self.find_bench(&bench_path).cloned() else {
            return;
        };
        if !self.guard_not_busy(cx) {
            return;
        }
        let data_dir = self.data_dir.clone();
        let source = input.source.clone();
        let op_id = self.start_operation(
            format!("Get app {source}"),
            Some(bench.name.clone()),
            cx,
        );
        self.begin_busy(format!("Fetching app {source}"), cx);
        let (line_tx, line_rx) = mpsc::unbounded::<String>();
        let forwarder = self.spawn_log_forwarder(op_id.clone(), line_rx, cx);

        self.operation_task = cx.spawn(async move |this, cx| {
            let result: Result<()> = cx
                .background_spawn(async move {
                    let _lock = BenchLock::acquire(&data_dir, &bench.realpath)?;
                    let node = resolve_existing_bench_node(
                        bench.node_version_override.as_deref(),
                        bench.node_path.as_deref(),
                    );
                    let mut sink = |line: &str| {
                        line_tx.unbounded_send(line.to_string()).log_err();
                    };
                    get_app(&bench, &input, node.node_bin_dir.as_deref(), &mut sink)
                })
                .await;
            forwarder.await;

            this.update(cx, |this, cx| {
                this.end_busy(cx);
                match result {
                    Ok(()) => {
                        let msg = format!("Fetched app `{source}`.");
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Succeeded,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Success, cx);
                        this.refresh_benches(cx);
                    }
                    Err(error) => {
                        let msg = format!("Get app failed: {error}");
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Failed,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Error, cx);
                    }
                }
            })
            .log_err();
        });
    }

    pub fn install_app_action(
        &mut self,
        bench_path: PathBuf,
        site_name: String,
        app_name: String,
        cx: &mut Context<Self>,
    ) {
        let Some(bench) = self.find_bench(&bench_path).cloned() else {
            return;
        };
        if !self.guard_not_busy(cx) {
            return;
        }
        let data_dir = self.data_dir.clone();
        let bench_path_for_reload = bench.realpath.clone();
        let site_for_reload = site_name.clone();
        let op_id = self.start_operation(
            format!("Install {app_name} on {site_name}"),
            Some(bench.name.clone()),
            cx,
        );
        self.begin_busy(format!("Installing {app_name} on {site_name}"), cx);
        let (line_tx, line_rx) = mpsc::unbounded::<String>();
        let forwarder = self.spawn_log_forwarder(op_id.clone(), line_rx, cx);

        self.operation_task = cx.spawn(async move |this, cx| {
            let result: Result<()> = cx
                .background_spawn(async move {
                    let _lock = BenchLock::acquire(&data_dir, &bench.realpath)?;
                    let node = resolve_existing_bench_node(
                        bench.node_version_override.as_deref(),
                        bench.node_path.as_deref(),
                    );
                    let mut sink = |line: &str| {
                        line_tx.unbounded_send(line.to_string()).log_err();
                    };
                    install_app_on_site(
                        &bench,
                        &site_name,
                        &app_name,
                        node.node_bin_dir.as_deref(),
                        &mut sink,
                    )
                })
                .await;
            forwarder.await;

            this.update(cx, |this, cx| {
                this.end_busy(cx);
                match result {
                    Ok(()) => {
                        let msg = "App installed on site.".to_string();
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Succeeded,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Success, cx);
                        this.load_site_apps(bench_path_for_reload, site_for_reload, cx);
                    }
                    Err(error) => {
                        let msg = format!("Install app failed: {error}");
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Failed,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Error, cx);
                    }
                }
            })
            .log_err();
        });
    }

    pub fn uninstall_app_action(
        &mut self,
        bench_path: PathBuf,
        site_name: String,
        app_name: String,
        cx: &mut Context<Self>,
    ) {
        let Some(bench) = self.find_bench(&bench_path).cloned() else {
            return;
        };
        if !self.guard_not_busy(cx) {
            return;
        }
        let data_dir = self.data_dir.clone();
        let bench_path_for_reload = bench.realpath.clone();
        let site_for_reload = site_name.clone();
        let op_id = self.start_operation(
            format!("Uninstall {app_name} from {site_name}"),
            Some(bench.name.clone()),
            cx,
        );
        self.begin_busy(format!("Uninstalling {app_name} from {site_name}"), cx);
        let (line_tx, line_rx) = mpsc::unbounded::<String>();
        let forwarder = self.spawn_log_forwarder(op_id.clone(), line_rx, cx);

        self.operation_task = cx.spawn(async move |this, cx| {
            let result: Result<()> = cx
                .background_spawn(async move {
                    let _lock = BenchLock::acquire(&data_dir, &bench.realpath)?;
                    let node = resolve_existing_bench_node(
                        bench.node_version_override.as_deref(),
                        bench.node_path.as_deref(),
                    );
                    let mut sink = |line: &str| {
                        line_tx.unbounded_send(line.to_string()).log_err();
                    };
                    uninstall_app_from_site(
                        &bench,
                        &site_name,
                        &app_name,
                        node.node_bin_dir.as_deref(),
                        &mut sink,
                    )
                })
                .await;
            forwarder.await;

            this.update(cx, |this, cx| {
                this.end_busy(cx);
                match result {
                    Ok(()) => {
                        let msg = "App uninstalled from site.".to_string();
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Succeeded,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Success, cx);
                        this.load_site_apps(bench_path_for_reload, site_for_reload, cx);
                    }
                    Err(error) => {
                        let msg = format!("Uninstall app failed: {error}");
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Failed,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Error, cx);
                    }
                }
            })
            .log_err();
        });
    }

    pub fn remove_app_action(
        &mut self,
        bench_path: PathBuf,
        app_name: String,
        cx: &mut Context<Self>,
    ) {
        let Some(bench) = self.find_bench(&bench_path).cloned() else {
            return;
        };
        if !self.guard_not_busy(cx) {
            return;
        }
        let installed_sites: Vec<String> = bench
            .sites
            .iter()
            .filter(|site| {
                site.installed_apps
                    .as_ref()
                    .is_some_and(|apps| apps.iter().any(|installed| installed == &app_name))
            })
            .map(|site| site.name.clone())
            .collect();

        let data_dir = self.data_dir.clone();
        let op_id = self.start_operation(
            format!("Remove app {app_name}"),
            Some(bench.name.clone()),
            cx,
        );
        self.begin_busy(format!("Removing app {app_name}"), cx);
        let (line_tx, line_rx) = mpsc::unbounded::<String>();
        let forwarder = self.spawn_log_forwarder(op_id.clone(), line_rx, cx);

        self.operation_task = cx.spawn(async move |this, cx| {
            let result: Result<()> = cx
                .background_spawn(async move {
                    let _lock = BenchLock::acquire(&data_dir, &bench.realpath)?;
                    let node = resolve_existing_bench_node(
                        bench.node_version_override.as_deref(),
                        bench.node_path.as_deref(),
                    );
                    let mut sink = |line: &str| {
                        line_tx.unbounded_send(line.to_string()).log_err();
                    };
                    remove_app(
                        &bench,
                        &app_name,
                        &installed_sites,
                        node.node_bin_dir.as_deref(),
                        &mut sink,
                    )
                })
                .await;
            forwarder.await;

            this.update(cx, |this, cx| {
                this.end_busy(cx);
                match result {
                    Ok(()) => {
                        let msg = "App removed from bench.".to_string();
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Succeeded,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Success, cx);
                        this.refresh_benches(cx);
                    }
                    Err(error) => {
                        let msg = format!("Remove app failed: {error}");
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Failed,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Error, cx);
                    }
                }
            })
            .log_err();
        });
    }

    pub fn reassign_ports_action(&mut self, bench_path: PathBuf, cx: &mut Context<Self>) {
        let Some(bench) = self.find_bench(&bench_path).cloned() else {
            return;
        };
        if !self.guard_not_busy(cx) {
            return;
        }
        if bench.manager == BenchManager::Pilot {
            self.set_notice(
                "Pilot benches manage ports in `bench.toml` (edit `bench.toml` or open Pilot Admin UI).",
                NoticeLevel::Info,
                cx,
            );
            return;
        }
        if bench.status.is_running() {
            self.set_notice(
                "Stop the bench before reassigning its ports.",
                NoticeLevel::Warning,
                cx,
            );
            return;
        }
        let other_benches: Vec<BenchInfo> = self
            .benches
            .iter()
            .filter(|other| other.realpath != bench.realpath)
            .cloned()
            .collect();
        let data_dir = self.data_dir.clone();
        let op_id = self.start_operation("Reassign ports", Some(bench.name.clone()), cx);
        self.begin_busy(format!("Reassigning ports for {}", bench.name), cx);
        let (line_tx, line_rx) = mpsc::unbounded::<String>();
        let forwarder = self.spawn_log_forwarder(op_id.clone(), line_rx, cx);

        self.operation_task = cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let _lock = BenchLock::acquire(&data_dir, &bench.realpath)?;
                    let node = resolve_existing_bench_node(
                        bench.node_version_override.as_deref(),
                        bench.node_path.as_deref(),
                    );
                    let block = allocate_free_port_block(&other_benches, default_is_port_free)?;
                    apply_port_block_to_bench(&bench.path, block, true, |args| {
                        let string_args: Vec<String> =
                            args.iter().map(|arg| (*arg).to_string()).collect();
                        let mut sink = |line: &str| {
                            line_tx.unbounded_send(line.to_string()).log_err();
                        };
                        run_bench_command(
                            &bench.path,
                            &string_args,
                            node.node_bin_dir.as_deref(),
                            &[],
                            &mut sink,
                        )?;
                        Ok(())
                    })
                })
                .await;
            forwarder.await;

            this.update(cx, |this, cx| {
                this.end_busy(cx);
                match result {
                    Ok(reassigned) => {
                        let msg = format!(
                            "Assigned ports starting at :{} ({} backup file(s) created).",
                            reassigned.block.webserver_port,
                            reassigned.backups.len()
                        );
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Succeeded,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Success, cx);
                        this.refresh_benches(cx);
                    }
                    Err(error) => {
                        let msg = format!("Reassign ports failed: {error}");
                        this.finish_operation_preserving_lines(
                            &op_id,
                            ActivityStatus::Failed,
                            Some(msg.clone()),
                            cx,
                        );
                        this.set_notice(msg, NoticeLevel::Error, cx);
                    }
                }
            })
            .log_err();
        });
    }

    pub fn set_node_override(
        &mut self,
        bench_realpath: PathBuf,
        version: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let key = bench_realpath.to_string_lossy().into_owned();
        let cleaned = version
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let cleaned_for_notice = cleaned.clone();
        let fs = self.fs.clone();

        settings::update_settings_file(fs, cx, move |settings, _| {
            let section = settings.frappe_studio.get_or_insert_default();
            let overrides = section.node_overrides.get_or_insert_default();
            match cleaned {
                Some(version_value) => {
                    overrides.insert(key, version_value);
                }
                None => {
                    overrides.remove(&key);
                }
            }
        });

        let message = match cleaned_for_notice {
            Some(version_value) => format!("Saved Node.js override `v{version_value}`."),
            None => "Cleared Node.js override (using Procfile/system default).".to_string(),
        };
        self.set_notice(message, NoticeLevel::Success, cx);
        self.refresh_benches(cx);
    }

    pub fn setup_debugger_action(&mut self, bench_path: PathBuf, cx: &mut Context<Self>) {
        let Some(bench) = self.find_bench(&bench_path).cloned() else {
            return;
        };
        if !self.guard_not_busy(cx) {
            return;
        }
        let workspace_target = self.workspace_folders(cx).into_iter().next();

        self.begin_busy(format!("Generating .zed/debug.json for {}", bench.name), cx);
        self.operation_task = cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let primary = generate_zed_debug_config(&bench, &bench.path)?;
                    if let Some(workspace_dir) = workspace_target {
                        let canonical_workspace = std::fs::canonicalize(&workspace_dir)
                            .unwrap_or_else(|_| workspace_dir.clone());
                        if canonical_workspace != bench.realpath {
                            generate_zed_debug_config(&bench, &workspace_dir)?;
                        }
                    }
                    anyhow::Ok(primary)
                })
                .await;

            this.update(cx, |this, cx| {
                this.end_busy(cx);
                match result {
                    Ok(generated) => {
                        this.set_notice(
                            format!(
                                "Wrote `{}` ({}) on port {}. Start Debug Mode and launch debugger.",
                                generated.config_path.display(),
                                generated.label,
                                generated.webserver_port
                            ),
                            NoticeLevel::Success,
                            cx,
                        );
                    }
                    Err(error) => {
                        this.set_notice(
                            format!("Debugger setup failed: {error}"),
                            NoticeLevel::Error,
                            cx,
                        );
                    }
                }
            })
            .log_err();
        });
    }

    pub fn register_mcp_server(&mut self, cx: &mut Context<Self>) {
        let binary = resolve_mcp_binary_path();
        let fs = self.fs.clone();
        let binary_display = binary.display().to_string();

        settings::update_settings_file(fs, cx, move |settings, _| {
            settings.project.context_servers.insert(
                Arc::from("frappe-studio"),
                ContextServerSettingsContent::Stdio {
                    enabled: true,
                    remote: false,
                    command: ContextServerCommand {
                        path: binary,
                        args: Vec::new(),
                        env: None,
                        timeout: None,
                    },
                },
            );
        });

        self.set_notice(
            format!("Registered `frappe-studio` MCP server ({binary_display}) for AI agents."),
            NoticeLevel::Success,
            cx,
        );
    }

    pub fn stop_owned_benches_sync(&self) {
        let registry = ProcessRegistry::new(self.data_dir.clone());
        registry
            .stop_window_benches(&self.window_id, STOP_GRACE_TIMEOUT)
            .log_err();
    }

    fn find_bench(&self, path: &Path) -> Option<&BenchInfo> {
        self.benches
            .iter()
            .find(|bench| bench.realpath == path || bench.path == path)
    }

    fn begin_busy(&mut self, label: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.is_busy = true;
        self.busy_label = Some(label.into());
        cx.notify();
    }

    fn end_busy(&mut self, cx: &mut Context<Self>) {
        self.is_busy = false;
        self.busy_label = None;
        cx.notify();
    }
}

async fn resolve_db_auth_for_bench(
    manager: BenchManager,
    mode: MariadbAuthMode,
    root_username: Option<String>,
    provider: Option<Arc<dyn credentials_provider::CredentialsProvider>>,
    cx: &gpui::AsyncApp,
) -> Result<DbAuthCredentials> {
    match resolve_db_auth(mode, root_username.clone(), provider, cx).await {
        Ok(creds) => Ok(creds),
        Err(_) if manager == BenchManager::Pilot => Ok(DbAuthCredentials {
            mode,
            root_password: None,
            root_username,
        }),
        Err(error) => Err(error),
    }
}

async fn resolve_db_auth(
    mode: MariadbAuthMode,
    root_username: Option<String>,
    provider: Option<Arc<dyn credentials_provider::CredentialsProvider>>,
    cx: &gpui::AsyncApp,
) -> Result<DbAuthCredentials> {
    match mode {
        MariadbAuthMode::Socket => Ok(DbAuthCredentials {
            mode,
            root_password: None,
            root_username,
        }),
        MariadbAuthMode::Password => {
            if let Some(provider) = provider {
                if let Some((stored_user, password_bytes)) = provider
                    .read_credentials(DB_CREDENTIALS_URL, cx)
                    .await
                    .context("reading MariaDB root password from keychain")?
                {
                    let password = String::from_utf8(password_bytes)
                        .context("stored MariaDB password is not valid UTF-8")?;
                    if !password.is_empty() {
                        return Ok(DbAuthCredentials {
                            mode,
                            root_password: Some(password),
                            root_username: root_username.or(Some(stored_user)),
                        });
                    }
                }
            }
            if let Some(oobe) = read_oobe_credentials(&default_oobe_credentials_path()) {
                return Ok(DbAuthCredentials {
                    mode,
                    root_password: Some(oobe.root_password),
                    root_username: root_username.or(oobe.root_username),
                });
            }
            bail!("No MariaDB root password is saved. Click `DB Credentials` to save it first.")
        }
    }
}

fn resolve_mcp_binary_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("frappe-studio-mcp");
            if sibling.is_file() {
                return sibling;
            }
        }
    }
    which_binary("frappe-studio-mcp").unwrap_or_else(|| PathBuf::from("frappe-studio-mcp"))
}
