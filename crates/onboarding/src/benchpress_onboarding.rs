use std::process::Command;

use client::UserStore;
use frappe_studio::{
    DashboardNavigation, FrappeStudioModal, StudioModalKind, StudioStore, open_dashboard_with,
};
use frappe_studio_core::{
    BenchManager, HealthItemStatus, HealthReport,
    health_checker::{
        DependencyInstallPlan, PackageManager, detect_host_environment, detect_package_manager,
        install_all_missing_plan, install_plan_for_item,
    },
    runtime_resolver::which_binary,
};
use fs::Fs;
use gpui::{
    AnyElement, App, Context, Entity, IntoElement, ParentElement, PathPromptOptions, SharedString,
    Styled, WeakEntity, Window, px,
};
use settings::{GithubIssuesPanelAgent, SettingsStore, update_settings_file};
use task::{SpawnInTerminal, TaskId};
use ui::{
    Banner, Button, ButtonSize, ButtonStyle, CommonAnimationExt, CopyButton, Divider, Icon,
    IconName, IconSize, Label, LabelSize, Severity, TintColor, Tooltip, prelude::*,
};
use util::ResultExt as _;
use workspace::Workspace;

use crate::{Onboarding, basics_page};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum OnboardingStep {
    #[default]
    Environment,
    Bench,
    AiTooling,
    GitHub,
    EditorBasics,
}

impl OnboardingStep {
    pub(crate) const ALL: [OnboardingStep; 5] = [
        OnboardingStep::Environment,
        OnboardingStep::Bench,
        OnboardingStep::AiTooling,
        OnboardingStep::GitHub,
        OnboardingStep::EditorBasics,
    ];

    pub(crate) fn label(self) -> &'static str {
        match self {
            OnboardingStep::Environment => "1. Environment",
            OnboardingStep::Bench => "2. First Bench",
            OnboardingStep::AiTooling => "3. AI & MCP",
            OnboardingStep::GitHub => "4. GitHub",
            OnboardingStep::EditorBasics => "5. Editor",
        }
    }

    pub(crate) fn prev(self) -> Option<OnboardingStep> {
        match self {
            OnboardingStep::Environment => None,
            OnboardingStep::Bench => Some(OnboardingStep::Environment),
            OnboardingStep::AiTooling => Some(OnboardingStep::Bench),
            OnboardingStep::GitHub => Some(OnboardingStep::AiTooling),
            OnboardingStep::EditorBasics => Some(OnboardingStep::GitHub),
        }
    }

    pub(crate) fn next(self) -> Option<OnboardingStep> {
        match self {
            OnboardingStep::Environment => Some(OnboardingStep::Bench),
            OnboardingStep::Bench => Some(OnboardingStep::AiTooling),
            OnboardingStep::AiTooling => Some(OnboardingStep::GitHub),
            OnboardingStep::GitHub => Some(OnboardingStep::EditorBasics),
            OnboardingStep::EditorBasics => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum GhAuthCheck {
    #[default]
    Checking,
    NotInstalled,
    NotSignedIn,
    SignedIn {
        account: String,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DetectedAgents {
    pub antigravity: bool,
    pub claude: bool,
    pub codex: bool,
    pub gemini: bool,
}

pub(crate) fn probe_gh_auth() -> GhAuthCheck {
    let Some(gh) = which_binary("gh") else {
        return GhAuthCheck::NotInstalled;
    };
    let Ok(output) = Command::new(gh).args(["auth", "status"]).output() else {
        return GhAuthCheck::NotSignedIn;
    };
    if !output.status.success() {
        return GhAuthCheck::NotSignedIn;
    }
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let account = combined
        .lines()
        .find_map(|line| {
            let trimmed = line.trim();
            if let Some(idx) = trimmed.find("account ") {
                let after = &trimmed[idx + "account ".len()..];
                after.split_whitespace().next().map(str::to_string)
            } else {
                None
            }
        })
        .unwrap_or_else(|| "authenticated".to_string());
    GhAuthCheck::SignedIn { account }
}

pub(crate) fn probe_local_agents() -> DetectedAgents {
    DetectedAgents {
        antigravity: which_binary("agy").is_some() || which_binary("antigravity").is_some(),
        claude: which_binary("claude").is_some(),
        codex: which_binary("codex").is_some(),
        gemini: which_binary("gemini").is_some(),
    }
}

pub(crate) fn detect_current_package_manager() -> PackageManager {
    detect_package_manager(detect_host_environment())
}

pub(crate) fn spawn_install_command(
    workspace: &WeakEntity<Workspace>,
    id_suffix: &str,
    label: String,
    command: String,
    window: &mut Window,
    cx: &mut App,
) {
    let task = SpawnInTerminal {
        id: TaskId(format!("benchpress-onboarding-{id_suffix}")),
        full_label: label.clone(),
        label,
        command: None,
        shell: task::Shell::WithArguments {
            program: "bash".to_string(),
            args: vec!["-lc".to_string(), command],
            title_override: None,
        },
        use_new_terminal: true,
        allow_concurrent_runs: true,
        show_summary: true,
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

pub(crate) fn is_step_ready(
    step: OnboardingStep,
    store: &Entity<StudioStore>,
    gh_status: &GhAuthCheck,
    cx: &App,
) -> bool {
    let store_ref = store.read(cx);
    match step {
        OnboardingStep::Environment => store_ref.health.as_ref().is_some_and(|report| {
            report
                .items
                .iter()
                .filter(|item| item.required)
                .all(|item| item.status == HealthItemStatus::Ok)
        }),
        OnboardingStep::Bench => !store_ref.benches.is_empty(),
        OnboardingStep::AiTooling => store_ref.is_mcp_server_registered(cx),
        OnboardingStep::GitHub => matches!(gh_status, GhAuthCheck::SignedIn { .. }),
        OnboardingStep::EditorBasics => true,
    }
}

pub(crate) fn render_step_content(
    step: OnboardingStep,
    workspace: &WeakEntity<Workspace>,
    store: &Entity<StudioStore>,
    user_store: &Entity<UserStore>,
    package_manager: PackageManager,
    gh_status: &GhAuthCheck,
    detected_agents: &DetectedAgents,
    cx: &mut Context<Onboarding>,
) -> AnyElement {
    match step {
        OnboardingStep::Environment => {
            render_environment_step(workspace, store, package_manager, cx).into_any_element()
        }
        OnboardingStep::Bench => render_bench_step(workspace, store, cx).into_any_element(),
        OnboardingStep::AiTooling => {
            render_ai_tooling_step(store, user_store, detected_agents, cx).into_any_element()
        }
        OnboardingStep::GitHub => {
            render_github_step(workspace, package_manager, gh_status, cx).into_any_element()
        }
        OnboardingStep::EditorBasics => {
            basics_page::render_editor_basics_sections(cx).into_any_element()
        }
    }
}

fn render_environment_step(
    workspace: &WeakEntity<Workspace>,
    store: &Entity<StudioStore>,
    package_manager: PackageManager,
    cx: &mut Context<Onboarding>,
) -> impl IntoElement {
    let store_ref = store.read(cx);
    let health = store_ref.health.clone();
    let is_checking = store_ref.is_refreshing_health || health.is_none();

    let combined_plan: Option<DependencyInstallPlan> = health
        .as_ref()
        .and_then(|report| install_all_missing_plan(report, package_manager));

    let env_badge = health
        .as_ref()
        .map(|report| format!("{} · {}", report.environment.label(), package_manager.label()))
        .unwrap_or_else(|| "Detecting host…".to_string());

    let required_issues = health
        .as_ref()
        .map(|report| {
            report
                .items
                .iter()
                .filter(|item| item.required && item.status != HealthItemStatus::Ok)
                .count()
        })
        .unwrap_or(0);

    let ws_for_all = workspace.clone();
    let store_for_recheck = store.clone();

    v_flex()
        .id("onboarding-env-step")
        .w_full()
        .min_w_0()
        .gap_4()
        .child(
            h_flex()
                .w_full()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    v_flex()
                        .gap_0p5()
                        .child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    Label::new("Frappe Development Environment")
                                        .size(LabelSize::Large)
                                        .weight(gpui::FontWeight::SEMIBOLD),
                                )
                                .child(pill(env_badge, Color::Muted, cx)),
                        )
                        .child(
                            Label::new(
                                "Verify Frappe Pilot, Redis, MariaDB, Python, Node.js, and Git — or install missing tools in one click.",
                            )
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                        ),
                )
                .child(
                    Button::new("onboarding-recheck-env", "Re-check")
                        .style(ButtonStyle::Outlined)
                        .size(ButtonSize::Compact)
                        .disabled(is_checking)
                        .start_icon(Icon::new(IconName::RotateCw).size(IconSize::XSmall))
                        .on_click(move |_, _, cx| {
                            store_for_recheck.update(cx, |store, cx| {
                                store.refresh_health(cx);
                                store.refresh_benches(cx);
                            });
                        }),
                ),
        )
        .when_some(combined_plan, |section, plan| {
            let cmd_for_run = plan.command.clone();
            let cmd_for_copy = plan.command.clone();
            let summary = plan.summary.clone();
            let label = plan.action_label.clone();
            let sudo_note = if plan.requires_sudo {
                " Runs in Benchpress terminal (will prompt for sudo password if needed)."
            } else {
                " Runs in Benchpress terminal."
            };
            let severity = if required_issues > 0 {
                Severity::Warning
            } else {
                Severity::Info
            };
            section.child(
                Banner::new()
                    .severity(severity)
                    .wrap_content(true)
                    .child(
                        v_flex()
                            .gap_0p5()
                            .child(
                                Label::new(format!("{summary}.{sudo_note}"))
                                    .size(LabelSize::Small),
                            ),
                    )
                    .action_slot(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .child(
                                CopyButton::new("onboarding-copy-all-install", cmd_for_copy)
                                    .icon_size(IconSize::XSmall)
                                    .tooltip_label("Copy combined install script"),
                            )
                            .child(
                                Button::new("onboarding-install-all", label.clone())
                                    .style(ButtonStyle::Tinted(TintColor::Accent))
                                    .size(ButtonSize::Compact)
                                    .start_icon(
                                        Icon::new(IconName::Download).size(IconSize::XSmall),
                                    )
                                    .on_click(move |_, window, cx| {
                                        spawn_install_command(
                                            &ws_for_all,
                                            "install-all",
                                            label.clone(),
                                            cmd_for_run.clone(),
                                            window,
                                            cx,
                                        );
                                    }),
                            ),
                    ),
            )
        })
        .when(health.is_some() && required_issues == 0, |section| {
            section.child(
                Banner::new()
                    .severity(Severity::Success)
                    .wrap_content(true)
                    .child(
                        Label::new(
                            "All required Frappe dependencies are installed and ready on this machine.",
                        )
                        .size(LabelSize::Small),
                    ),
            )
        })
        .child(match health {
            None => h_flex()
                .w_full()
                .items_center()
                .gap_2()
                .p_4()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().colors().border_variant)
                .bg(cx.theme().colors().surface_background)
                .child(
                    Icon::new(IconName::LoadCircle)
                        .size(IconSize::Small)
                        .color(Color::Accent)
                        .with_rotate_animation(2),
                )
                .child(
                    Label::new("Checking installed Frappe tools and services…")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element(),
            Some(report) => render_health_checklist(workspace, &report, package_manager, cx)
                .into_any_element(),
        })
}

fn render_health_checklist(
    workspace: &WeakEntity<Workspace>,
    report: &HealthReport,
    package_manager: PackageManager,
    cx: &mut Context<Onboarding>,
) -> impl IntoElement {
    v_flex()
        .w_full()
        .min_w_0()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().colors().border_variant)
        .bg(cx.theme().colors().surface_background)
        .overflow_hidden()
        .children(report.items.iter().map(|item| {
            let (icon, color) = match item.status {
                HealthItemStatus::Ok => (IconName::Check, Color::Success),
                HealthItemStatus::Warning => (IconName::Warning, Color::Warning),
                HealthItemStatus::Missing | HealthItemStatus::Offline => {
                    (IconName::XCircle, Color::Error)
                }
            };
            let status_text = item
                .version
                .clone()
                .or_else(|| item.detail.clone())
                .unwrap_or_else(|| format!("{:?}", item.status));
            let plan = install_plan_for_item(
                &item.id,
                item.status,
                report.environment,
                package_manager,
            );
            let ws_for_item = workspace.clone();

            h_flex()
                .w_full()
                .min_w_0()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .px_3()
                .py_2()
                .border_b_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    h_flex()
                        .flex_1()
                        .min_w(px(220.))
                        .items_center()
                        .gap_2()
                        .child(Icon::new(icon).size(IconSize::Small).color(color))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            Label::new(item.label.clone())
                                                .size(LabelSize::Small)
                                                .weight(gpui::FontWeight::MEDIUM),
                                        )
                                        .when(!item.required, |row| {
                                            row.child(pill("optional", Color::Muted, cx))
                                        }),
                                )
                                .child(
                                    Label::new(status_text)
                                        .size(LabelSize::XSmall)
                                        .color(if item.status == HealthItemStatus::Ok {
                                            Color::Muted
                                        } else {
                                            color
                                        })
                                        .truncate(),
                                ),
                        ),
                )
                .when_some(plan, |row, plan| {
                    let item_id = plan.item_id.clone();
                    let label = plan.action_label.clone();
                    let cmd_run = plan.command.clone();
                    let cmd_copy = plan.command.clone();
                    let tooltip = format!("Run in terminal: {}", plan.command);
                    row.child(
                        h_flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap_1()
                            .child(
                                CopyButton::new(
                                    SharedString::from(format!("onb-copy-{item_id}")),
                                    cmd_copy,
                                )
                                .icon_size(IconSize::XSmall)
                                .tooltip_label("Copy install command"),
                            )
                            .child(
                                Button::new(
                                    SharedString::from(format!("onb-install-{item_id}")),
                                    label.clone(),
                                )
                                .style(if item.required {
                                    ButtonStyle::Tinted(TintColor::Accent)
                                } else {
                                    ButtonStyle::Outlined
                                })
                                .size(ButtonSize::Compact)
                                .start_icon(Icon::new(IconName::Terminal).size(IconSize::XSmall))
                                .tooltip(Tooltip::text(tooltip))
                                .on_click(move |_, window, cx| {
                                    spawn_install_command(
                                        &ws_for_item,
                                        &item_id,
                                        label.clone(),
                                        cmd_run.clone(),
                                        window,
                                        cx,
                                    );
                                }),
                            ),
                    )
                })
        }))
}

fn render_bench_step(
    workspace: &WeakEntity<Workspace>,
    store: &Entity<StudioStore>,
    cx: &mut Context<Onboarding>,
) -> impl IntoElement {
    let store_ref = store.read(cx);
    let benches = store_ref.benches.clone();
    let is_loading = store_ref.is_loading;
    let has_saved_db_password = store_ref.has_saved_db_password;
    let has_legacy_bench = benches.iter().any(|b| b.manager == BenchManager::Bench);
    let bench_needing_site = benches
        .iter()
        .find(|bench| bench.sites.is_empty())
        .map(|bench| (bench.name.clone(), bench.realpath.clone()));

    let ws_new_bench = workspace.clone();
    let store_new_bench = store.clone();
    let store_add_existing = store.clone();
    let ws_db_creds = workspace.clone();
    let store_db_creds = store.clone();
    let store_refresh = store.clone();

    v_flex()
        .id("onboarding-bench-step")
        .w_full()
        .min_w_0()
        .gap_4()
        .child(
            h_flex()
                .w_full()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    v_flex()
                        .gap_0p5()
                        .child(
                            Label::new("Connect or Create Your First Bench")
                                .size(LabelSize::Large)
                                .weight(gpui::FontWeight::SEMIBOLD),
                        )
                        .child(
                            Label::new(
                                "Benchpress auto-discovers Frappe Pilot (`~/pilot/benches`) and legacy benches (`~/frappe-benches`).",
                            )
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                        ),
                )
                .child(
                    Button::new("onboarding-rescan-benches", "Rescan")
                        .style(ButtonStyle::Outlined)
                        .size(ButtonSize::Compact)
                        .disabled(is_loading)
                        .start_icon(Icon::new(IconName::RotateCw).size(IconSize::XSmall))
                        .on_click(move |_, _, cx| {
                            store_refresh.update(cx, |store, cx| store.refresh_benches(cx));
                        }),
                ),
        )
        .child(
            h_flex()
                .w_full()
                .flex_wrap()
                .gap_2()
                .child(
                    Button::new("onboarding-create-bench", "Create New Bench")
                        .style(ButtonStyle::Tinted(TintColor::Accent))
                        .start_icon(Icon::new(IconName::Plus).size(IconSize::Small))
                        .on_click(move |_, window, cx| {
                            let store = store_new_bench.clone();
                            ws_new_bench
                                .update(cx, |workspace, cx| {
                                    FrappeStudioModal::open(
                                        workspace,
                                        store,
                                        None,
                                        StudioModalKind::NewBench,
                                        window,
                                        cx,
                                    );
                                })
                                .log_err();
                        }),
                )
                .child(
                    Button::new("onboarding-add-existing-bench", "Add Existing Bench Folder…")
                        .style(ButtonStyle::Outlined)
                        .start_icon(Icon::new(IconName::Folder).size(IconSize::Small))
                        .on_click(move |_, window, cx| {
                            let receiver = cx.prompt_for_paths(PathPromptOptions {
                                files: false,
                                directories: true,
                                multiple: false,
                                prompt: Some("Select existing Frappe bench directory".into()),
                            });
                            let store = store_add_existing.clone();
                            window
                                .spawn(cx, async move |cx| {
                                    if let Ok(Ok(Some(paths))) = receiver.await
                                        && let Some(chosen) = paths.into_iter().next()
                                    {
                                        let chosen_text = chosen.to_string_lossy().into_owned();
                                        cx.update(|_, cx| {
                                            store.update(cx, |store, cx| {
                                                store.add_manual_bench(chosen_text, cx);
                                            });
                                        })
                                        .log_err();
                                    }
                                })
                                .detach();
                        }),
                )
                .child(
                    Button::new(
                        "onboarding-db-creds",
                        if has_saved_db_password {
                            "DB Credentials (Saved)"
                        } else {
                            "Set DB Credentials"
                        },
                    )
                    .style(ButtonStyle::Outlined)
                    .start_icon(
                        Icon::new(IconName::Lock)
                            .size(IconSize::Small)
                            .color(if has_saved_db_password {
                                Color::Success
                            } else {
                                Color::Muted
                            }),
                    )
                    .tooltip(Tooltip::text(
                        "Save MariaDB root credentials for legacy benches (Pilot benches manage DB credentials automatically)",
                    ))
                    .on_click(move |_, window, cx| {
                        let store = store_db_creds.clone();
                        ws_db_creds
                            .update(cx, |workspace, cx| {
                                FrappeStudioModal::open(
                                    workspace,
                                    store,
                                    None,
                                    StudioModalKind::DbCredentials,
                                    window,
                                    cx,
                                );
                            })
                            .log_err();
                    }),
                ),
        )
        .when(has_legacy_bench && !has_saved_db_password, |section| {
            section.child(
                Banner::new()
                    .severity(Severity::Info)
                    .wrap_content(true)
                    .child(
                        Label::new(
                            "You have a legacy bench. Save your MariaDB root password via `Set DB Credentials` so site creation, restore, and drop work without prompts.",
                        )
                        .size(LabelSize::Small),
                    ),
            )
        })
        .when_some(bench_needing_site, |section, (bench_name, bench_path)| {
            let ws_site = workspace.clone();
            let store_site = store.clone();
            section.child(
                Banner::new()
                    .severity(Severity::Info)
                    .wrap_content(true)
                    .child(
                        Label::new(format!(
                            "Bench `{bench_name}` has no sites yet. Create a local `*.localhost` site to start developing immediately."
                        ))
                        .size(LabelSize::Small),
                    )
                    .action_slot(
                        Button::new("onboarding-create-first-site", "Create First Site")
                            .style(ButtonStyle::Tinted(TintColor::Accent))
                            .size(ButtonSize::Compact)
                            .start_icon(Icon::new(IconName::Plus).size(IconSize::XSmall))
                            .on_click(move |_, window, cx| {
                                let store = store_site.clone();
                                let path = bench_path.clone();
                                ws_site
                                    .update(cx, |workspace, cx| {
                                        FrappeStudioModal::open(
                                            workspace,
                                            store,
                                            Some(path),
                                            StudioModalKind::NewSite,
                                            window,
                                            cx,
                                        );
                                    })
                                    .log_err();
                            }),
                    ),
            )
        })
        .child(if is_loading && benches.is_empty() {
            h_flex()
                .w_full()
                .items_center()
                .gap_2()
                .p_4()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().colors().border_variant)
                .bg(cx.theme().colors().surface_background)
                .child(
                    Icon::new(IconName::LoadCircle)
                        .size(IconSize::Small)
                        .color(Color::Accent)
                        .with_rotate_animation(2),
                )
                .child(
                    Label::new("Scanning for local Frappe benches…")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element()
        } else if benches.is_empty() {
            v_flex()
                .w_full()
                .p_4()
                .gap_1()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().colors().border_variant)
                .bg(cx.theme().colors().surface_background)
                .child(
                    Label::new("No benches discovered yet")
                        .size(LabelSize::Small)
                        .weight(gpui::FontWeight::SEMIBOLD),
                )
                .child(
                    Label::new(
                        "Click `Create New Bench` above to initialize an isolated Frappe Pilot bench, or register an existing folder from disk.",
                    )
                    .size(LabelSize::Small)
                    .color(Color::Muted),
                )
                .into_any_element()
        } else {
            v_flex()
                .w_full()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().colors().border_variant)
                .bg(cx.theme().colors().surface_background)
                .overflow_hidden()
                .children(benches.iter().map(|bench| {
                    let is_pilot = bench.manager == BenchManager::Pilot;
                    let port_label = bench
                        .ports
                        .map(|p| format!(":{}", p.webserver_port))
                        .unwrap_or_else(|| "no ports".to_string());
                    let summary = format!(
                        "{} · {} site(s) · {} app(s) · {}",
                        bench.frappe_branch.as_deref().unwrap_or("unknown branch"),
                        bench.sites.len(),
                        bench.apps.len(),
                        port_label
                    );
                    let ws_open = workspace.clone();
                    let store_open = store.clone();
                    let bench_path = bench.realpath.clone();
                    h_flex()
                        .w_full()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .border_b_1()
                        .border_color(cx.theme().colors().border_variant)
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w(px(200.))
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            Label::new(bench.name.clone())
                                                .size(LabelSize::Small)
                                                .weight(gpui::FontWeight::SEMIBOLD),
                                        )
                                        .child(pill(
                                            bench.manager.label(),
                                            if is_pilot {
                                                Color::Accent
                                            } else {
                                                Color::Muted
                                            },
                                            cx,
                                        )),
                                )
                                .child(
                                    Label::new(summary)
                                        .size(LabelSize::XSmall)
                                        .color(Color::Muted),
                                ),
                        )
                        .child(
                            Button::new(
                                SharedString::from(format!("onb-open-bench-{}", bench.name)),
                                "Open in Studio",
                            )
                            .style(ButtonStyle::Outlined)
                            .size(ButtonSize::Compact)
                            .end_icon(Icon::new(IconName::ArrowUpRight).size(IconSize::XSmall))
                            .on_click(move |_, window, cx| {
                                let store = store_open.clone();
                                let path = bench_path.clone();
                                ws_open
                                    .update(cx, |workspace, cx| {
                                        open_dashboard_with(
                                            workspace,
                                            store,
                                            DashboardNavigation {
                                                bench_path: Some(path),
                                                tab: None,
                                                drawer: None,
                                            },
                                            window,
                                            cx,
                                        );
                                    })
                                    .log_err();
                            }),
                        )
                }))
                .into_any_element()
        })
}

fn render_ai_tooling_step(
    store: &Entity<StudioStore>,
    user_store: &Entity<UserStore>,
    detected_agents: &DetectedAgents,
    cx: &mut Context<Onboarding>,
) -> impl IntoElement {
    let mcp_attached = store.read(cx).is_mcp_server_registered(cx);
    let current_issue_agent = cx
        .try_global::<SettingsStore>()
        .and_then(|s| s.raw_user_settings())
        .and_then(|u| u.content.github_issues_panel.as_ref())
        .and_then(|p| p.agent)
        .unwrap_or(GithubIssuesPanelAgent::Claude);

    let store_for_mcp = store.clone();
    let fs_for_claude = <dyn Fs>::global(cx);
    let fs_for_antigravity = fs_for_claude.clone();

    let local_cli_badges = [
        ("Antigravity (agy)", detected_agents.antigravity),
        ("Claude Code (claude)", detected_agents.claude),
        ("Codex (codex)", detected_agents.codex),
        ("Gemini CLI (gemini)", detected_agents.gemini),
    ];

    v_flex()
        .id("onboarding-ai-step")
        .w_full()
        .min_w_0()
        .gap_5()
        .child(
            v_flex()
                .gap_0p5()
                .child(
                    Label::new("AI Agents & Frappe MCP Tooling")
                        .size(LabelSize::Large)
                        .weight(gpui::FontWeight::SEMIBOLD),
                )
                .child(
                    Label::new(
                        "Connect Benchpress's built-in 25-tool Frappe/Pilot MCP server so AI agents can inspect DocTypes, manage benches & sites, tail logs, and run Frappe CLI commands.",
                    )
                    .size(LabelSize::Small)
                    .color(Color::Muted),
                ),
        )
        .child(
            h_flex()
                .w_full()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_3()
                .p_4()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().colors().border_variant)
                .bg(cx.theme().colors().surface_background)
                .child(
                    v_flex()
                        .flex_1()
                        .min_w(px(240.))
                        .gap_1()
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    Icon::new(IconName::Link)
                                        .size(IconSize::Small)
                                        .color(if mcp_attached {
                                            Color::Success
                                        } else {
                                            Color::Accent
                                        }),
                                )
                                .child(
                                    Label::new("Frappe Studio MCP Server (25 tools)")
                                        .weight(gpui::FontWeight::SEMIBOLD),
                                )
                                .child(pill(
                                    if mcp_attached {
                                        "Attached"
                                    } else {
                                        "Not attached"
                                    },
                                    if mcp_attached {
                                        Color::Success
                                    } else {
                                        Color::Muted
                                    },
                                    cx,
                                )),
                        )
                        .child(
                            Label::new(
                                "Registers `frappe-studio-mcp` in Benchpress `context_servers` for Antigravity, Claude, and other ACP agents.",
                            )
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                        ),
                )
                .child(
                    Button::new(
                        "onboarding-attach-mcp",
                        if mcp_attached {
                            "Re-attach MCP Server"
                        } else {
                            "Attach MCP Server"
                        },
                    )
                    .style(if mcp_attached {
                        ButtonStyle::Outlined
                    } else {
                        ButtonStyle::Tinted(TintColor::Accent)
                    })
                    .start_icon(Icon::new(IconName::Link).size(IconSize::Small))
                    .on_click(move |_, _, cx| {
                        store_for_mcp.update(cx, |store, cx| {
                            store.register_mcp_server(cx);
                        });
                    }),
                ),
        )
        .child(
            v_flex()
                .w_full()
                .gap_3()
                .p_4()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().colors().border_variant)
                .bg(cx.theme().colors().surface_background)
                .child(
                    h_flex()
                        .w_full()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            v_flex()
                                .gap_0p5()
                                .child(
                                    Label::new("Default Issue Runner Agent")
                                        .weight(gpui::FontWeight::SEMIBOLD),
                                )
                                .child(
                                    Label::new(
                                        "Choose which agent Benchpress uses when running GitHub issues with live streaming.",
                                    )
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_1()
                                .child(
                                    Button::new("onb-agent-antigravity", "Antigravity")
                                        .style(if current_issue_agent == GithubIssuesPanelAgent::Antigravity {
                                            ButtonStyle::Tinted(TintColor::Accent)
                                        } else {
                                            ButtonStyle::Outlined
                                        })
                                        .size(ButtonSize::Compact)
                                        .on_click(move |_, _, cx| {
                                            update_settings_file(
                                                fs_for_antigravity.clone(),
                                                cx,
                                                |settings, _| {
                                                    settings
                                                        .github_issues_panel
                                                        .get_or_insert_default()
                                                        .agent =
                                                        Some(GithubIssuesPanelAgent::Antigravity);
                                                },
                                            );
                                        }),
                                )
                                .child(
                                    Button::new("onb-agent-claude", "Claude")
                                        .style(if current_issue_agent == GithubIssuesPanelAgent::Claude {
                                            ButtonStyle::Tinted(TintColor::Accent)
                                        } else {
                                            ButtonStyle::Outlined
                                        })
                                        .size(ButtonSize::Compact)
                                        .on_click(move |_, _, cx| {
                                            update_settings_file(
                                                fs_for_claude.clone(),
                                                cx,
                                                |settings, _| {
                                                    settings
                                                        .github_issues_panel
                                                        .get_or_insert_default()
                                                        .agent =
                                                        Some(GithubIssuesPanelAgent::Claude);
                                                },
                                            );
                                        }),
                                ),
                        ),
                )
                .child(Divider::horizontal())
                .child(
                    v_flex()
                        .gap_1p5()
                        .child(
                            Label::new("Detected Local Agent CLIs")
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                        .child(h_flex().w_full().flex_wrap().gap_1p5().children(
                            local_cli_badges.into_iter().map(|(label, present)| {
                                h_flex()
                                    .items_center()
                                    .gap_1()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(cx.theme().colors().border_variant)
                                    .bg(cx.theme().colors().element_background)
                                    .child(
                                        Icon::new(if present {
                                            IconName::Check
                                        } else {
                                            IconName::Circle
                                        })
                                        .size(IconSize::XSmall)
                                        .color(if present {
                                            Color::Success
                                        } else {
                                            Color::Muted
                                        }),
                                    )
                                    .child(
                                        Label::new(label)
                                            .size(LabelSize::XSmall)
                                            .color(if present {
                                                Color::Default
                                            } else {
                                                Color::Muted
                                            }),
                                    )
                            }),
                        )),
                ),
        )
        .child(basics_page::render_ai_section(user_store, cx))
}

fn render_github_step(
    workspace: &WeakEntity<Workspace>,
    package_manager: PackageManager,
    gh_status: &GhAuthCheck,
    cx: &mut Context<Onboarding>,
) -> impl IntoElement {
    let gh_install_plan = install_plan_for_item(
        "gh",
        HealthItemStatus::Missing,
        detect_host_environment(),
        package_manager,
    );
    let ws_install = workspace.clone();
    let ws_login = workspace.clone();

    v_flex()
        .id("onboarding-github-step")
        .w_full()
        .min_w_0()
        .gap_4()
        .child(
            h_flex()
                .w_full()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    v_flex()
                        .gap_0p5()
                        .child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    Label::new("GitHub Issues & Agent Runner")
                                        .size(LabelSize::Large)
                                        .weight(gpui::FontWeight::SEMIBOLD),
                                )
                                .child(pill("optional", Color::Muted, cx)),
                        )
                        .child(
                            Label::new(
                                "Benchpress uses the local GitHub CLI (`gh`) to list repository issues and launch agents directly on them.",
                            )
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                        ),
                )
                .child(
                    Button::new("onboarding-recheck-gh", "Re-check")
                        .style(ButtonStyle::Outlined)
                        .size(ButtonSize::Compact)
                        .start_icon(Icon::new(IconName::RotateCw).size(IconSize::XSmall))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.refresh_environment_probes(cx);
                        })),
                ),
        )
        .child(match gh_status {
            GhAuthCheck::Checking => h_flex()
                .w_full()
                .items_center()
                .gap_2()
                .p_4()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().colors().border_variant)
                .bg(cx.theme().colors().surface_background)
                .child(
                    Icon::new(IconName::LoadCircle)
                        .size(IconSize::Small)
                        .color(Color::Accent)
                        .with_rotate_animation(2),
                )
                .child(
                    Label::new("Checking GitHub CLI (`gh auth status`)…")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element(),
            GhAuthCheck::SignedIn { account } => Banner::new()
                .severity(Severity::Success)
                .wrap_content(true)
                .child(
                    Label::new(format!(
                        "GitHub CLI is installed and signed in as `{account}`. The GitHub Issues panel is ready to use."
                    ))
                    .size(LabelSize::Small),
                )
                .into_any_element(),
            GhAuthCheck::NotInstalled => v_flex()
                .w_full()
                .p_4()
                .gap_3()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().colors().border_variant)
                .bg(cx.theme().colors().surface_background)
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Icon::new(IconName::Warning)
                                .size(IconSize::Small)
                                .color(Color::Warning),
                        )
                        .child(
                            Label::new("GitHub CLI (`gh`) is not installed")
                                .weight(gpui::FontWeight::SEMIBOLD),
                        ),
                )
                .child(
                    Label::new(
                        "Install `gh` if you want to browse GitHub issues and launch Antigravity/Claude runs from the right dock panel.",
                    )
                    .size(LabelSize::Small)
                    .color(Color::Muted),
                )
                .when_some(gh_install_plan, |card, plan| {
                    let cmd_run = plan.command.clone();
                    let cmd_copy = plan.command.clone();
                    card.child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("onb-install-gh", plan.action_label.clone())
                                    .style(ButtonStyle::Tinted(TintColor::Accent))
                                    .size(ButtonSize::Compact)
                                    .start_icon(
                                        Icon::new(IconName::Download).size(IconSize::XSmall),
                                    )
                                    .on_click(move |_, window, cx| {
                                        spawn_install_command(
                                            &ws_install,
                                            "install-gh",
                                            "Install GitHub CLI".to_string(),
                                            cmd_run.clone(),
                                            window,
                                            cx,
                                        );
                                    }),
                            )
                            .child(
                                CopyButton::new("onb-copy-gh-install", cmd_copy)
                                    .icon_size(IconSize::XSmall)
                                    .tooltip_label("Copy `gh` install command"),
                            ),
                    )
                })
                .into_any_element(),
            GhAuthCheck::NotSignedIn => v_flex()
                .w_full()
                .p_4()
                .gap_3()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().colors().border_variant)
                .bg(cx.theme().colors().surface_background)
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Icon::new(IconName::Info)
                                .size(IconSize::Small)
                                .color(Color::Accent),
                        )
                        .child(
                            Label::new("GitHub CLI is installed, but not signed in")
                                .weight(gpui::FontWeight::SEMIBOLD),
                        ),
                )
                .child(
                    Label::new(
                        "Run `gh auth login` in Benchpress's terminal to connect your GitHub account. Benchpress never stores your GitHub token directly.",
                    )
                    .size(LabelSize::Small)
                    .color(Color::Muted),
                )
                .child(
                    h_flex().gap_2().child(
                        Button::new("onb-gh-auth-login", "Sign in with `gh auth login`")
                            .style(ButtonStyle::Tinted(TintColor::Accent))
                            .size(ButtonSize::Compact)
                            .start_icon(Icon::new(IconName::Terminal).size(IconSize::XSmall))
                            .on_click(move |_, window, cx| {
                                spawn_install_command(
                                    &ws_login,
                                    "gh-auth-login",
                                    "GitHub CLI Sign In".to_string(),
                                    "gh auth login".to_string(),
                                    window,
                                    cx,
                                );
                            }),
                    ),
                )
                .into_any_element(),
        })
}

fn pill(text: impl Into<SharedString>, color: Color, cx: &App) -> gpui::AnyElement {
    div()
        .flex_shrink_0()
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(cx.theme().colors().border_variant)
        .bg(cx.theme().colors().element_background)
        .child(Label::new(text).size(LabelSize::XSmall).color(color))
        .into_any_element()
}
