//! Native Frappe Studio workbench panel and full-width workspace dashboard for Benchpress.

mod dashboard;
#[cfg(test)]
mod frappe_studio_tests;
mod modal;
mod state;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use frappe_studio_core::{
    AppInfo, BenchInfo, BenchManager, BenchRunMode, BenchStatus, HealthItem, HealthItemStatus,
    SiteAppsStatus, SiteInfo, site_manager::site_browser_url,
};
use gpui::{
    Action, App, AsyncWindowContext, ClipboardItem, Context, Entity, EntityId, EventEmitter,
    FocusHandle, Focusable, Global, IntoElement, ParentElement, PathPromptOptions, Pixels, Render,
    Styled, Subscription, WeakEntity, Window, px,
};
use settings::{DockSide, Settings as _};
use ui::{Icon, IconButton, IconName, IconSize, Label, LabelSize, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{
    OpenOptions, Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

pub use dashboard::{DashboardDrawerTarget, DashboardNavigation, DashboardTab, FrappeStudioDashboard};
pub use modal::{FrappeStudioModal, StudioModalKind};
pub use state::{ActivityEntry, ActivityStatus, FrappeStudioSettings, NoticeLevel, StudioStore};
pub use zed_actions::frappe_studio::{OpenDashboard, Refresh, ToggleFocus};

const PANEL_KEY: &str = "FrappeStudioPanel";

#[derive(Default)]
struct StudioStoreRegistry {
    stores: HashMap<EntityId, WeakEntity<StudioStore>>,
}

impl Global for StudioStoreRegistry {}

pub fn studio_store(workspace: &Workspace, cx: &mut App) -> Entity<StudioStore> {
    get_or_create_store(workspace, cx)
}

fn get_or_create_store(workspace: &Workspace, cx: &mut App) -> Entity<StudioStore> {
    let workspace_id = workspace.project().entity_id();
    if let Some(registry) = cx.try_global::<StudioStoreRegistry>() {
        if let Some(existing) = registry
            .stores
            .get(&workspace_id)
            .and_then(WeakEntity::upgrade)
        {
            return existing;
        }
    }

    let project = workspace.project().clone();
    let store = cx.new(|cx| StudioStore::new(project, None, cx));
    let weak_store = store.downgrade();
    if !cx.has_global::<StudioStoreRegistry>() {
        cx.set_global(StudioStoreRegistry::default());
    }
    cx.update_global::<StudioStoreRegistry, _>(|registry, _| {
        registry.stores.retain(|_, weak| weak.upgrade().is_some());
        registry.stores.insert(workspace_id, weak_store);
    });
    store
}

pub fn init(cx: &mut App) {
    if !cx.has_global::<StudioStoreRegistry>() {
        cx.set_global(StudioStoreRegistry::default());
    }

    cx.on_app_quit(|cx| {
        let stores: Vec<Entity<StudioStore>> = cx
            .try_global::<StudioStoreRegistry>()
            .map(|registry| {
                registry
                    .stores
                    .values()
                    .filter_map(WeakEntity::upgrade)
                    .collect()
            })
            .unwrap_or_default();

        for store in stores {
            store.read(cx).stop_owned_benches_sync();
        }
        async {}
    })
    .detach();

    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
            workspace.toggle_panel_focus::<FrappeStudioPanel>(window, cx);
        });
        workspace.register_action(|workspace, _: &OpenDashboard, window, cx| {
            let store = get_or_create_store(workspace, cx);
            open_dashboard_with(workspace, store, DashboardNavigation::default(), window, cx);
        });
    })
    .detach();
}

pub fn open_dashboard(
    workspace: &mut Workspace,
    store: Entity<StudioStore>,
    select_bench: Option<PathBuf>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Entity<FrappeStudioDashboard> {
    open_dashboard_with(
        workspace,
        store,
        DashboardNavigation {
            bench_path: select_bench,
            tab: None,
            drawer: None,
        },
        window,
        cx,
    )
}

pub fn open_dashboard_with(
    workspace: &mut Workspace,
    store: Entity<StudioStore>,
    navigation: DashboardNavigation,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Entity<FrappeStudioDashboard> {
    let bench_path = navigation.bench_path.clone();
    if let Some(path) = bench_path.clone() {
        store.update(cx, |store, cx| {
            store.select_bench(path, cx);
        });
    }

    let existing = workspace
        .active_pane()
        .read(cx)
        .items()
        .find_map(|item| item.downcast::<FrappeStudioDashboard>());

    let dashboard = if let Some(existing) = existing {
        workspace.activate_item(&existing, true, true, window, cx);
        existing
    } else {
        let workspace_handle = workspace.weak_handle();
        let dashboard =
            cx.new(|cx| FrappeStudioDashboard::new(workspace_handle, store.clone(), window, cx));
        workspace.add_item_to_active_pane(
            Box::new(dashboard.clone()),
            None,
            true,
            window,
            cx,
        );
        dashboard
    };

    if let Some(tab) = navigation.tab {
        dashboard.update(cx, |dashboard, cx| {
            dashboard.set_active_tab(tab, cx);
        });
    }
    if let Some(drawer) = navigation.drawer {
        FrappeStudioModal::open(workspace, store, bench_path, drawer.into(), window, cx);
    }
    dashboard
}

pub struct FrappeStudioPanel {
    workspace: WeakEntity<Workspace>,
    store: Entity<StudioStore>,
    focus_handle: FocusHandle,
    is_active: bool,
    collapsed_benches: HashSet<PathBuf>,
    expanded_benches: HashSet<PathBuf>,
    collapsed_groups: HashSet<String>,
    expanded_groups: HashSet<String>,
    environment_expanded: Option<bool>,
    _subscriptions: Vec<Subscription>,
}

impl FrappeStudioPanel {
    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> Result<Entity<Self>> {
        workspace.update_in(&mut cx, |workspace, window, cx| {
            let store = get_or_create_store(workspace, cx);
            let workspace_handle = cx.weak_entity();
            cx.new(|cx| Self::new(workspace_handle, store, window, cx))
        })
    }

    pub fn new(
        workspace: WeakEntity<Workspace>,
        store: Entity<StudioStore>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let store_subscription = cx.observe(&store, |_, _, cx| cx.notify());
        let release_store = store.downgrade();
        let release_subscription = cx.on_release(move |_, cx| {
            if let Some(store) = release_store.upgrade() {
                store.read(cx).stop_owned_benches_sync();
            }
        });
        Self {
            workspace,
            store,
            focus_handle: cx.focus_handle(),
            is_active: false,
            collapsed_benches: HashSet::new(),
            expanded_benches: HashSet::new(),
            collapsed_groups: HashSet::new(),
            expanded_groups: HashSet::new(),
            environment_expanded: None,
            _subscriptions: vec![store_subscription, release_subscription],
        }
    }

    fn is_dashboard_active(&self, cx: &App) -> bool {
        self.workspace
            .upgrade()
            .and_then(|workspace| workspace.read(cx).active_item_as::<FrappeStudioDashboard>(cx))
            .is_some()
    }

    pub fn store(&self) -> &Entity<StudioStore> {
        &self.store
    }

    fn navigate_dashboard(
        &self,
        navigation: DashboardNavigation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.clone();
        self.workspace
            .update(cx, |workspace, cx| {
                open_dashboard_with(workspace, store, navigation, window, cx);
            })
            .log_err();
    }

    fn open_modal(
        &self,
        bench_path: Option<PathBuf>,
        kind: StudioModalKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.clone();
        self.workspace
            .update(cx, |workspace, cx| {
                FrappeStudioModal::open(workspace, store, bench_path, kind, window, cx);
            })
            .log_err();
    }

    fn pick_and_add_existing_bench(&self, window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Select existing Frappe bench directory".into()),
        });
        let store = self.store.clone();
        cx.spawn_in(window, async move |_, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await {
                if let Some(chosen) = paths.into_iter().next() {
                    let chosen_text = chosen.to_string_lossy().into_owned();
                    cx.update(|_, cx| {
                        store.update(cx, |store, cx| {
                            store.add_manual_bench(chosen_text, cx);
                        });
                    })
                    .log_err();
                }
            }
        })
        .detach();
    }

    fn is_bench_expanded(&self, bench: &BenchInfo, total_benches: usize) -> bool {
        if self.collapsed_benches.contains(&bench.realpath) {
            return false;
        }
        if self.expanded_benches.contains(&bench.realpath) {
            return true;
        }
        total_benches == 1 || bench.status.is_running()
    }

    fn toggle_bench_expanded(
        &mut self,
        bench_realpath: PathBuf,
        currently_expanded: bool,
        cx: &mut Context<Self>,
    ) {
        if currently_expanded {
            self.expanded_benches.remove(&bench_realpath);
            self.collapsed_benches.insert(bench_realpath);
        } else {
            self.collapsed_benches.remove(&bench_realpath);
            self.expanded_benches.insert(bench_realpath);
        }
        cx.notify();
    }

    fn is_group_expanded(&self, key: &str, default_expanded: bool) -> bool {
        if self.collapsed_groups.contains(key) {
            return false;
        }
        if self.expanded_groups.contains(key) {
            return true;
        }
        default_expanded
    }

    fn toggle_group_expanded(
        &mut self,
        key: String,
        currently_expanded: bool,
        cx: &mut Context<Self>,
    ) {
        if currently_expanded {
            self.expanded_groups.remove(&key);
            self.collapsed_groups.insert(key);
        } else {
            self.collapsed_groups.remove(&key);
            self.expanded_groups.insert(key);
        }
        cx.notify();
    }

    fn render_bench_tree(
        &self,
        bench: &BenchInfo,
        total_benches: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let store = self.store.read(cx);
        let is_busy = store.is_busy;
        let is_selected = store
            .selected_bench_path
            .as_ref()
            .is_some_and(|selected| selected == &bench.realpath || selected == &bench.path);
        let expanded = self.is_bench_expanded(bench, total_benches);
        let bench_key = bench.realpath.to_string_lossy().into_owned();
        let bench_for_toggle = bench.realpath.clone();
        let bench_for_start = bench.realpath.clone();
        let bench_for_debug = bench.realpath.clone();
        let bench_for_stop = bench.realpath.clone();
        let bench_for_logs = bench.clone();
        let is_running = bench.status.is_running();
        let is_pilot = bench.manager == BenchManager::Pilot;

        let mut summary_parts = vec![bench.manager.label().to_string()];
        if bench.status != BenchStatus::Stopped {
            summary_parts.push(bench.status.label().to_ascii_lowercase());
        }
        if let Some(branch) = &bench.frappe_branch {
            summary_parts.push(shorten_branch(branch));
        }
        if let Some(ports) = bench.ports {
            summary_parts.push(format!(":{}", ports.webserver_port));
        }
        summary_parts.push(format!(
            "{} {} · {} {}",
            bench.sites.len(),
            if bench.sites.len() == 1 { "site" } else { "sites" },
            bench.apps.len(),
            if bench.apps.len() == 1 { "app" } else { "apps" }
        ));
        if !bench.port_conflicts.is_empty() {
            summary_parts.push("port conflict".to_string());
        }
        let summary_text = summary_parts.join(" · ");

        let sites_group_key = format!("{bench_key}::sites");
        let apps_group_key = format!("{bench_key}::apps");
        let runtime_group_key = format!("{bench_key}::runtime");
        let sites_expanded = self.is_group_expanded(&sites_group_key, !bench.sites.is_empty());
        let apps_expanded = self.is_group_expanded(&apps_group_key, false);
        let runtime_expanded =
            self.is_group_expanded(&runtime_group_key, !bench.port_conflicts.is_empty());

        let mut children_elements: Vec<gpui::AnyElement> = Vec::new();
        if expanded {
            children_elements.push(self.render_sites_group(
                bench,
                sites_group_key,
                sites_expanded,
                cx,
            ));
            children_elements.push(self.render_apps_group(
                bench,
                apps_group_key,
                apps_expanded,
                cx,
            ));
            children_elements.push(self.render_runtime_group(
                bench,
                runtime_group_key,
                runtime_expanded,
                cx,
            ));
        }

        v_flex()
            .id(SharedString::from(format!("studio-tree-bench-{}", bench.name)))
            .w_full()
            .min_w_0()
            .gap_0p5()
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_start()
                    .justify_between()
                    .gap_1()
                    .px_1p5()
                    .py_1()
                    .rounded_sm()
                    .bg(if is_selected {
                        cx.theme().colors().element_selected
                    } else {
                        cx.theme().colors().surface_background
                    })
                    .border_1()
                    .border_color(if is_selected {
                        cx.theme().colors().border_focused
                    } else {
                        cx.theme().colors().border_variant
                    })
                    .child(
                        h_flex()
                            .id(SharedString::from(format!("studio-toggle-bench-{}", bench.name)))
                            .flex_1()
                            .min_w_0()
                            .items_start()
                            .gap_1()
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.store.update(cx, |store, cx| {
                                    store.select_bench(bench_for_toggle.clone(), cx);
                                });
                                this.toggle_bench_expanded(bench_for_toggle.clone(), expanded, cx);
                            }))
                            .child(
                                div().pt(px(2.)).flex_shrink_0().child(
                                    Icon::new(if expanded {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    })
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                                ),
                            )
                            .child(
                                div().pt(px(2.)).flex_shrink_0().child(
                                    Icon::new(bench_status_icon(bench.status))
                                        .size(IconSize::XSmall)
                                        .color(status_color(bench.status)),
                                ),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .child(
                                        Label::new(bench.name.clone())
                                            .size(LabelSize::Small)
                                            .weight(gpui::FontWeight::SEMIBOLD)
                                            .truncate(),
                                    )
                                    .child(
                                        div().w_full().min_w_0().child(
                                            Label::new(summary_text)
                                                .size(LabelSize::XSmall)
                                                .color(if !bench.port_conflicts.is_empty() {
                                                    Color::Warning
                                                } else {
                                                    Color::Muted
                                                }),
                                        ),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_0p5()
                            .when(!is_running, |row| {
                                row.child(
                                    IconButton::new(
                                        SharedString::from(format!("panel-start-{}", bench.name)),
                                        IconName::PlayFilled,
                                    )
                                    .icon_size(IconSize::XSmall)
                                    .disabled(is_busy)
                                    .tooltip(Tooltip::text("Start Bench"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.store.update(cx, |store, cx| {
                                            store.start_bench(
                                                bench_for_start.clone(),
                                                BenchRunMode::Normal,
                                                cx,
                                            );
                                        });
                                    })),
                                )
                                .when(!is_pilot, |row| {
                                    row.child(
                                        IconButton::new(
                                            SharedString::from(format!(
                                                "panel-debug-{}",
                                                bench.name
                                            )),
                                            IconName::Debug,
                                        )
                                        .icon_size(IconSize::XSmall)
                                        .disabled(is_busy)
                                        .tooltip(Tooltip::text(
                                            "Start in Debug Mode (without web)",
                                        ))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.store.update(cx, |store, cx| {
                                                store.start_bench(
                                                    bench_for_debug.clone(),
                                                    BenchRunMode::Debug,
                                                    cx,
                                                );
                                            });
                                        })),
                                    )
                                })
                            })
                            .when(is_running, |row| {
                                row.child(
                                    IconButton::new(
                                        SharedString::from(format!("panel-stop-{}", bench.name)),
                                        IconName::Stop,
                                    )
                                    .icon_size(IconSize::XSmall)
                                    .disabled(is_busy)
                                    .tooltip(Tooltip::text("Stop Bench"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.store.update(cx, |store, cx| {
                                            store.stop_bench(bench_for_stop.clone(), cx);
                                        });
                                    })),
                                )
                            })
                            .child(
                                IconButton::new(
                                    SharedString::from(format!("panel-logs-{}", bench.name)),
                                    IconName::Terminal,
                                )
                                .icon_size(IconSize::XSmall)
                                .tooltip(Tooltip::text("Open Bench Logs"))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let workspace = this.workspace.clone();
                                    this.store.update(cx, |store, cx| {
                                        store.open_bench_logs_terminal(
                                            &bench_for_logs,
                                            &workspace,
                                            window,
                                            cx,
                                        );
                                    });
                                })),
                            ),
                    ),
            )
            .when(!children_elements.is_empty(), |tree| {
                tree.child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .pl_3()
                        .gap_0p5()
                        .children(children_elements),
                )
            })
            .into_any_element()
    }

    fn render_sites_group(
        &self,
        bench: &BenchInfo,
        group_key: String,
        expanded: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let toggle_key = group_key.clone();
        let preview = if bench.sites.is_empty() {
            "none".to_string()
        } else {
            bench
                .sites
                .iter()
                .take(2)
                .map(|site| site.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };

        let mut rows: Vec<gpui::AnyElement> = Vec::new();
        if expanded {
            for site in &bench.sites {
                rows.push(self.render_sidebar_site_row(bench, site, cx));
            }
            let bench_for_new_site = bench.realpath.clone();
            let label = if bench.sites.is_empty() {
                "Create first site…"
            } else {
                "New Site…"
            };
            rows.push(
                h_flex()
                    .id(SharedString::from(format!("sidebar-new-site-{}", bench.name)))
                    .w_full()
                    .min_w_0()
                    .gap_1p5()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|style| style.bg(cx.theme().colors().element_hover))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_modal(
                            Some(bench_for_new_site.clone()),
                            StudioModalKind::NewSite,
                            window,
                            cx,
                        );
                    }))
                    .child(
                        Icon::new(IconName::Plus)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new(label)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted)
                            .truncate(),
                    )
                    .into_any_element(),
            );
        }

        v_flex()
            .w_full()
            .min_w_0()
            .gap_0p5()
            .child(
                h_flex()
                    .id(SharedString::from(format!("group-sites-{}", bench.name)))
                    .w_full()
                    .min_w_0()
                    .justify_between()
                    .gap_1()
                    .px_1()
                    .py_0p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|style| style.bg(cx.theme().colors().element_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_group_expanded(toggle_key.clone(), expanded, cx);
                    }))
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_1()
                            .child(
                                Icon::new(if expanded {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                            )
                            .child(
                                Icon::new(IconName::ToolWeb)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .child(
                                Label::new(format!("Sites ({})", bench.sites.len()))
                                    .size(LabelSize::XSmall)
                                    .weight(gpui::FontWeight::MEDIUM),
                            ),
                    )
                    .child(
                        div().flex_1().min_w_0().overflow_hidden().child(
                            Label::new(preview)
                                .size(LabelSize::XSmall)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                    ),
            )
            .when(!rows.is_empty(), |group| {
                group.child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .pl_3()
                        .gap_0p5()
                        .children(rows),
                )
            })
            .into_any_element()
    }

    fn render_sidebar_site_row(
        &self,
        bench: &BenchInfo,
        site: &SiteInfo,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let port = bench.ports.map(|ports| ports.webserver_port).unwrap_or(8000);
        let mut meta = Vec::new();
        if site.developer_mode {
            meta.push("dev".to_string());
        }
        meta.push(format!(":{port}"));
        match site.apps_status {
            SiteAppsStatus::Ok => {
                if let Some(apps) = &site.installed_apps {
                    meta.push(format!("{} apps", apps.len()));
                }
            }
            SiteAppsStatus::DbOffline => meta.push("DB offline".to_string()),
            SiteAppsStatus::Loading => meta.push("loading…".to_string()),
            SiteAppsStatus::Idle => {}
        }

        let bench_for_dash = bench.realpath.clone();
        let url_for_open = site_browser_url(&site.name, bench.ports);
        let bench_for_migrate = bench.realpath.clone();
        let site_for_migrate = site.name.clone();
        let is_busy = self.store.read(cx).is_busy;
        let globe_color = if bench.status.is_running() {
            Color::Success
        } else {
            Color::Muted
        };

        h_flex()
            .id(SharedString::from(format!(
                "sidebar-site-{}-{}",
                bench.name, site.name
            )))
            .w_full()
            .min_w_0()
            .items_start()
            .justify_between()
            .gap_1()
            .px_1p5()
            .py_0p5()
            .rounded_sm()
            .hover(|style| style.bg(cx.theme().colors().element_hover))
            .child(
                h_flex()
                    .id(SharedString::from(format!(
                        "sidebar-site-open-dash-{}-{}",
                        bench.name, site.name
                    )))
                    .flex_1()
                    .min_w_0()
                    .items_start()
                    .gap_1()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.navigate_dashboard(
                            DashboardNavigation {
                                bench_path: Some(bench_for_dash.clone()),
                                tab: Some(DashboardTab::Sites),
                                drawer: None,
                            },
                            window,
                            cx,
                        );
                    }))
                    .child(
                        div().pt(px(2.)).flex_shrink_0().child(
                            Icon::new(IconName::ToolWeb)
                                .size(IconSize::XSmall)
                                .color(globe_color),
                        ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .child(
                                Label::new(site.name.clone())
                                    .size(LabelSize::XSmall)
                                    .truncate(),
                            )
                            .child(
                                div().w_full().min_w_0().child(
                                    Label::new(meta.join(" · "))
                                        .size(LabelSize::XSmall)
                                        .color(if site.apps_status == SiteAppsStatus::DbOffline {
                                            Color::Warning
                                        } else {
                                            Color::Muted
                                        }),
                                ),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap_0p5()
                    .child(
                        IconButton::new(
                            SharedString::from(format!(
                                "sidebar-site-browser-{}-{}",
                                bench.name, site.name
                            )),
                            IconName::ArrowUpRight,
                        )
                        .icon_size(IconSize::XSmall)
                        .tooltip(Tooltip::text(format!("Open {url_for_open} in browser")))
                        .on_click(move |_, _, cx| {
                            cx.open_url(&url_for_open);
                        }),
                    )
                    .child(
                        IconButton::new(
                            SharedString::from(format!(
                                "sidebar-site-migrate-{}-{}",
                                bench.name, site.name
                            )),
                            IconName::RotateCw,
                        )
                        .icon_size(IconSize::XSmall)
                        .disabled(is_busy)
                        .tooltip(Tooltip::text(format!("Migrate {}", site.name)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |store, cx| {
                                store.migrate_site_action(
                                    bench_for_migrate.clone(),
                                    site_for_migrate.clone(),
                                    cx,
                                );
                            });
                        })),
                    ),
            )
            .into_any_element()
    }

    fn render_apps_group(
        &self,
        bench: &BenchInfo,
        group_key: String,
        expanded: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let toggle_key = group_key.clone();
        let preview = bench
            .apps
            .iter()
            .take(3)
            .map(|app| app.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");

        let mut rows: Vec<gpui::AnyElement> = Vec::new();
        if expanded {
            for app in &bench.apps {
                rows.push(self.render_sidebar_app_row(bench, app, cx));
            }
            let bench_for_new = bench.realpath.clone();
            let bench_for_get = bench.realpath.clone();
            rows.push(
                h_flex()
                    .id(SharedString::from(format!("sidebar-new-app-{}", bench.name)))
                    .w_full()
                    .min_w_0()
                    .gap_1p5()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|style| style.bg(cx.theme().colors().element_hover))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_modal(
                            Some(bench_for_new.clone()),
                            StudioModalKind::CreateApp,
                            window,
                            cx,
                        );
                    }))
                    .child(
                        Icon::new(IconName::Plus)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new("New App…")
                            .size(LabelSize::XSmall)
                            .color(Color::Muted)
                            .truncate(),
                    )
                    .into_any_element(),
            );
            rows.push(
                h_flex()
                    .id(SharedString::from(format!("sidebar-get-app-{}", bench.name)))
                    .w_full()
                    .min_w_0()
                    .gap_1p5()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|style| style.bg(cx.theme().colors().element_hover))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_modal(
                            Some(bench_for_get.clone()),
                            StudioModalKind::GetApp,
                            window,
                            cx,
                        );
                    }))
                    .child(
                        Icon::new(IconName::Download)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new("Get App (ERPNext, Git)…")
                            .size(LabelSize::XSmall)
                            .color(Color::Muted)
                            .truncate(),
                    )
                    .into_any_element(),
            );
        }

        v_flex()
            .w_full()
            .min_w_0()
            .gap_0p5()
            .child(
                h_flex()
                    .id(SharedString::from(format!("group-apps-{}", bench.name)))
                    .w_full()
                    .min_w_0()
                    .justify_between()
                    .gap_1()
                    .px_1()
                    .py_0p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|style| style.bg(cx.theme().colors().element_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_group_expanded(toggle_key.clone(), expanded, cx);
                    }))
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_1()
                            .child(
                                Icon::new(if expanded {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                            )
                            .child(
                                Icon::new(IconName::Box)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .child(
                                Label::new(format!("Apps ({})", bench.apps.len()))
                                    .size(LabelSize::XSmall)
                                    .weight(gpui::FontWeight::MEDIUM),
                            ),
                    )
                    .child(
                        div().flex_1().min_w_0().overflow_hidden().child(
                            Label::new(preview)
                                .size(LabelSize::XSmall)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                    ),
            )
            .when(!rows.is_empty(), |group| {
                group.child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .pl_3()
                        .gap_0p5()
                        .children(rows),
                )
            })
            .into_any_element()
    }

    fn render_sidebar_app_row(
        &self,
        bench: &BenchInfo,
        app: &AppInfo,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let mut meta = Vec::new();
        if let Some(branch) = &app.branch {
            meta.push(shorten_branch(branch));
        }
        if let Some(version) = &app.version {
            meta.push(format!("v{version}"));
        }
        let app_folder = app.path.clone();

        h_flex()
            .id(SharedString::from(format!(
                "sidebar-app-{}-{}",
                bench.name, app.name
            )))
            .w_full()
            .min_w_0()
            .justify_between()
            .gap_1p5()
            .px_1p5()
            .py_0p5()
            .rounded_sm()
            .cursor_pointer()
            .hover(|style| style.bg(cx.theme().colors().element_hover))
            .tooltip(Tooltip::text(format!(
                "{}\nClick to open app folder in a new window",
                app.path.display()
            )))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.workspace
                    .update(cx, |workspace, cx| {
                        workspace
                            .open_paths(
                                vec![app_folder.clone()],
                                OpenOptions {
                                    add_dirs_to_sidebar: false,
                                    ..OpenOptions::default()
                                },
                                None,
                                window,
                                cx,
                            )
                            .detach();
                    })
                    .log_err();
            }))
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .gap_1()
                    .child(
                        Icon::new(IconName::Box)
                            .size(IconSize::XSmall)
                            .color(if app.name == "frappe" {
                                Color::Accent
                            } else {
                                Color::Muted
                            }),
                    )
                    .child(
                        Label::new(app.name.clone())
                            .size(LabelSize::XSmall)
                            .truncate(),
                    ),
            )
            .when(!meta.is_empty(), |row| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .max_w(px(110.))
                        .overflow_hidden()
                        .child(
                            Label::new(meta.join(" · "))
                                .size(LabelSize::XSmall)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                )
            })
            .into_any_element()
    }

    fn render_runtime_group(
        &self,
        bench: &BenchInfo,
        group_key: String,
        expanded: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let toggle_key = group_key.clone();
        let has_conflicts = !bench.port_conflicts.is_empty();
        let mut summary_parts = Vec::new();
        if let Some(ports) = bench.ports {
            summary_parts.push(format!(":{}", ports.webserver_port));
        }
        if let Some(branch) = &bench.frappe_branch {
            summary_parts.push(shorten_branch(branch));
        }
        if has_conflicts {
            summary_parts.push("conflict".to_string());
        }

        let mut rows: Vec<gpui::AnyElement> = Vec::new();
        if expanded {
            let bench_for_ports = bench.realpath.clone();
            let web_port = bench
                .ports
                .map(|ports| format!(":{}", ports.webserver_port))
                .unwrap_or_else(|| "default :8000".to_string());
            let socketio_port = bench
                .ports
                .map(|ports| format!(":{}", ports.socketio_port))
                .unwrap_or_else(|| "default :9000".to_string());

            rows.push(
                h_flex()
                    .id(SharedString::from(format!("rt-web-{}", bench.name)))
                    .w_full()
                    .min_w_0()
                    .items_start()
                    .justify_between()
                    .gap_1()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|style| style.bg(cx.theme().colors().element_hover))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.navigate_dashboard(
                            DashboardNavigation {
                                bench_path: Some(bench_for_ports.clone()),
                                tab: Some(DashboardTab::Config),
                                drawer: None,
                            },
                            window,
                            cx,
                        );
                    }))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_start()
                            .gap_1()
                            .child(
                                div().pt(px(2.)).flex_shrink_0().child(
                                    Icon::new(if has_conflicts {
                                        IconName::Warning
                                    } else {
                                        IconName::Link
                                    })
                                    .size(IconSize::XSmall)
                                    .color(if has_conflicts {
                                        Color::Warning
                                    } else {
                                        Color::Muted
                                    }),
                                ),
                            )
                            .child(
                                div().flex_1().min_w_0().child(
                                    Label::new(format!(
                                        "Web {web_port} · SocketIO {socketio_port}"
                                    ))
                                    .size(LabelSize::XSmall),
                                ),
                            ),
                    )
                    .child(
                        div().flex_shrink_0().child(
                            Label::new(if has_conflicts {
                                format!("{} conflict(s)", bench.port_conflicts.len())
                            } else {
                                "ports".to_string()
                            })
                            .size(LabelSize::XSmall)
                            .color(if has_conflicts {
                                Color::Warning
                            } else {
                                Color::Muted
                            }),
                        ),
                    )
                    .into_any_element(),
            );

            let redis_cache = bench
                .ports
                .map(|ports| format!(":{}", ports.redis_cache_port))
                .unwrap_or_else(|| ":13000".to_string());
            let redis_queue = bench
                .ports
                .map(|ports| format!(":{}", ports.redis_queue_port))
                .unwrap_or_else(|| ":11000".to_string());
            rows.push(info_row(
                IconName::Server,
                Color::Muted,
                format!("Redis Cache {redis_cache} · Queue {redis_queue}"),
                None,
            ));

            let frappe_label = match (&bench.frappe_branch, &bench.frappe_version) {
                (Some(branch), Some(version)) => format!("{branch} (v{version})"),
                (Some(branch), None) => branch.clone(),
                (None, Some(version)) => format!("v{version}"),
                (None, None) => "unknown".to_string(),
            };
            rows.push(info_row(
                IconName::GitBranch,
                Color::Muted,
                format!("Frappe: {frappe_label}"),
                None,
            ));

            if let Some(python_path) = &bench.python_path {
                rows.push(info_row(
                    IconName::Info,
                    Color::Muted,
                    format!("Python: {}", format_short_path(python_path)),
                    None,
                ));
            }

            let node_label = if let Some(override_ver) = &bench.node_version_override {
                format!("v{override_ver} (override)")
            } else if let Some(node_path) = &bench.node_path {
                format_short_path(node_path)
            } else {
                "system PATH".to_string()
            };
            rows.push(info_row(
                IconName::Settings,
                Color::Muted,
                format!("Node: {node_label}"),
                None,
            ));

            rows.push(info_row(
                if bench.dns_multitenant {
                    IconName::Check
                } else {
                    IconName::Circle
                },
                if bench.dns_multitenant {
                    Color::Success
                } else {
                    Color::Muted
                },
                format!(
                    "Multitenant DNS: {}",
                    if bench.dns_multitenant {
                        "Enabled"
                    } else {
                        "Disabled"
                    }
                ),
                None,
            ));

            for conflict in &bench.port_conflicts {
                rows.push(info_row(
                    IconName::Warning,
                    Color::Warning,
                    conflict.clone(),
                    None,
                ));
            }

            if bench.is_slow_wsl_mount {
                rows.push(info_row(
                    IconName::Warning,
                    Color::Warning,
                    "Slow WSL mount (/mnt/*)".to_string(),
                    None,
                ));
            }

            let path_to_copy = bench.path.display().to_string();
            rows.push(
                h_flex()
                    .id(SharedString::from(format!("rt-copy-path-{}", bench.name)))
                    .w_full()
                    .min_w_0()
                    .justify_between()
                    .gap_1()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|style| style.bg(cx.theme().colors().element_hover))
                    .tooltip(Tooltip::text(format!("Click to copy: {path_to_copy}")))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(path_to_copy.clone()));
                        this.store.update(cx, |store, cx| {
                            store.set_notice(
                                "Bench path copied to clipboard.",
                                NoticeLevel::Info,
                                cx,
                            );
                        });
                    }))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .gap_1()
                            .child(
                                Icon::new(IconName::Folder)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .child(
                                Label::new(bench.path.display().to_string())
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted)
                                    .buffer_font(cx)
                                    .truncate_start(),
                            ),
                    )
                    .child(
                        div().flex_shrink_0().child(
                            Icon::new(IconName::Copy)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        ),
                    )
                    .into_any_element(),
            );
        }

        v_flex()
            .w_full()
            .min_w_0()
            .gap_0p5()
            .child(
                h_flex()
                    .id(SharedString::from(format!("group-runtime-{}", bench.name)))
                    .w_full()
                    .min_w_0()
                    .justify_between()
                    .gap_1()
                    .px_1()
                    .py_0p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|style| style.bg(cx.theme().colors().element_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_group_expanded(toggle_key.clone(), expanded, cx);
                    }))
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_1()
                            .child(
                                Icon::new(if expanded {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                            )
                            .child(
                                Icon::new(if has_conflicts {
                                    IconName::Warning
                                } else {
                                    IconName::Settings
                                })
                                .size(IconSize::XSmall)
                                .color(if has_conflicts {
                                    Color::Warning
                                } else {
                                    Color::Muted
                                }),
                            )
                            .child(
                                Label::new("Ports & Runtime")
                                    .size(LabelSize::XSmall)
                                    .weight(gpui::FontWeight::MEDIUM),
                            ),
                    )
                    .child(
                        div().flex_1().min_w_0().overflow_hidden().child(
                            Label::new(summary_parts.join(" · "))
                                .size(LabelSize::XSmall)
                                .color(if has_conflicts {
                                    Color::Warning
                                } else {
                                    Color::Muted
                                })
                                .truncate(),
                        ),
                    ),
            )
            .when(!rows.is_empty(), |group| {
                group.child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .pl_3()
                        .gap_0p5()
                        .children(rows),
                )
            })
            .into_any_element()
    }

    fn render_environment_section(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let store = self.store.read(cx);
        let health = store.health.clone();
        let db_auth_summary = store.db_auth_summary(cx);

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
        let optional_issues = health
            .as_ref()
            .map(|report| {
                report
                    .items
                    .iter()
                    .filter(|item| !item.required && item.status != HealthItemStatus::Ok)
                    .count()
            })
            .unwrap_or(0);
        let expanded = self.environment_expanded.unwrap_or(required_issues > 0);
        let (status_text, status_color) = match &health {
            None => ("Checking…".to_string(), Color::Muted),
            Some(_) if required_issues > 0 => (
                format!(
                    "{required_issues} issue{}",
                    if required_issues == 1 { "" } else { "s" }
                ),
                Color::Error,
            ),
            Some(_) if optional_issues > 0 => (format!("{optional_issues} optional"), Color::Warning),
            Some(_) => ("Healthy".to_string(), Color::Success),
        };

        let mut env_rows: Vec<gpui::AnyElement> = Vec::new();
        if expanded {
            match health {
                None => {
                    env_rows.push(info_row(
                        IconName::RotateCw,
                        Color::Muted,
                        "Checking environment…".to_string(),
                        None,
                    ));
                }
                Some(report) => {
                    env_rows.push(info_row(
                        IconName::Server,
                        Color::Muted,
                        "Runtime".to_string(),
                        Some(report.environment.label().to_string()),
                    ));
                    for item in &report.items {
                        env_rows.push(render_health_row(item, cx));
                    }
                }
            }

            env_rows.push(
                h_flex()
                    .id("sidebar-env-db-credentials")
                    .w_full()
                    .min_w_0()
                    .justify_between()
                    .gap_1()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|style| style.bg(cx.theme().colors().element_hover))
                    .tooltip(Tooltip::text(
                        "Configure MariaDB authentication mode and root credentials in Dashboard",
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_modal(None, StudioModalKind::DbCredentials, window, cx);
                    }))
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_1()
                            .child(
                                Icon::new(IconName::Lock)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .child(Label::new("DB Credentials").size(LabelSize::XSmall)),
                    )
                    .child(
                        div().flex_1().min_w_0().overflow_hidden().child(
                            Label::new(db_auth_summary)
                                .size(LabelSize::XSmall)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                    )
                    .into_any_element(),
            );
        }

        v_flex()
            .w_full()
            .min_w_0()
            .pt_2()
            .mt_1()
            .border_t_1()
            .border_color(cx.theme().colors().border_variant)
            .gap_0p5()
            .child(
                h_flex()
                    .id("sidebar-env-header")
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .px_1()
                    .py_0p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|style| style.bg(cx.theme().colors().element_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.environment_expanded = Some(!expanded);
                        cx.notify();
                    }))
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Icon::new(if expanded {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                            )
                            .child(
                                Label::new("ENVIRONMENT")
                                    .size(LabelSize::XSmall)
                                    .weight(gpui::FontWeight::SEMIBOLD)
                                    .color(Color::Muted),
                            ),
                    )
                    .child(
                        Label::new(status_text)
                            .size(LabelSize::XSmall)
                            .color(status_color),
                    ),
            )
            .when(!env_rows.is_empty(), |section| {
                section.child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .pl_1()
                        .gap_0p5()
                        .children(env_rows),
                )
            })
            .into_any_element()
    }
}

fn info_row(
    icon: IconName,
    icon_color: Color,
    text: String,
    right_detail: Option<String>,
) -> gpui::AnyElement {
    h_flex()
        .w_full()
        .min_w_0()
        .items_start()
        .justify_between()
        .gap_1p5()
        .px_1p5()
        .py_0p5()
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .items_start()
                .gap_1()
                .child(
                    div().pt(px(2.)).flex_shrink_0().child(
                        Icon::new(icon).size(IconSize::XSmall).color(icon_color),
                    ),
                )
                .child(
                    div().flex_1().min_w_0().child(
                        Label::new(text)
                            .size(LabelSize::XSmall)
                            .color(if icon_color == Color::Warning {
                                Color::Warning
                            } else {
                                Color::Default
                            }),
                    ),
                ),
        )
        .when_some(right_detail, |row, detail| {
            row.child(
                div()
                    .flex_shrink_0()
                    .max_w(px(120.))
                    .overflow_hidden()
                    .child(
                        Label::new(detail)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted)
                            .truncate(),
                    ),
            )
        })
        .into_any_element()
}

fn render_health_row(item: &HealthItem, cx: &App) -> gpui::AnyElement {
    let (icon, color) = match item.status {
        HealthItemStatus::Ok => (IconName::Check, Color::Success),
        HealthItemStatus::Warning => (IconName::Warning, Color::Warning),
        HealthItemStatus::Missing | HealthItemStatus::Offline => (IconName::XCircle, Color::Error),
    };
    let right_text = item
        .version
        .as_deref()
        .map(shorten_version)
        .or_else(|| match item.status {
            HealthItemStatus::Ok => item.detail.as_deref().map(shorten_health_detail),
            HealthItemStatus::Offline => Some("offline".to_string()),
            HealthItemStatus::Missing => Some("missing".to_string()),
            HealthItemStatus::Warning => Some("optional".to_string()),
        });

    let tooltip_text = format!(
        "{}: {}{}",
        item.label,
        item.detail.as_deref().unwrap_or(""),
        item.guidance
            .as_deref()
            .map(|guidance| format!("\n{guidance}"))
            .unwrap_or_default()
    );

    h_flex()
        .id(SharedString::from(format!("env-check-{}", item.id)))
        .w_full()
        .min_w_0()
        .justify_between()
        .gap_1p5()
        .px_1p5()
        .py_0p5()
        .tooltip(Tooltip::text(tooltip_text))
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .gap_1()
                .child(Icon::new(icon).size(IconSize::XSmall).color(color))
                .child(
                    Label::new(item.label.clone())
                        .size(LabelSize::XSmall)
                        .truncate(),
                ),
        )
        .when_some(right_text, |row, value| {
            row.child(
                div()
                    .flex_shrink_0()
                    .max_w(px(110.))
                    .overflow_hidden()
                    .child(
                        Label::new(value)
                            .size(LabelSize::XSmall)
                            .buffer_font(cx)
                            .color(if item.status == HealthItemStatus::Ok {
                                Color::Muted
                            } else {
                                color
                            })
                            .truncate(),
                    ),
            )
        })
        .into_any_element()
}

pub(crate) fn status_color(status: BenchStatus) -> Color {
    match status {
        BenchStatus::Running | BenchStatus::RunningOtherWindow => Color::Success,
        BenchStatus::Debug | BenchStatus::DebugOtherWindow => Color::Accent,
        BenchStatus::Degraded => Color::Warning,
        BenchStatus::Stopped => Color::Muted,
    }
}

pub(crate) fn bench_status_icon(status: BenchStatus) -> IconName {
    match status {
        BenchStatus::Running | BenchStatus::RunningOtherWindow => IconName::PlayFilled,
        BenchStatus::Debug | BenchStatus::DebugOtherWindow => IconName::Debug,
        BenchStatus::Degraded => IconName::Warning,
        BenchStatus::Stopped => IconName::Circle,
    }
}

pub(crate) fn shorten_branch(branch: &str) -> String {
    let trimmed = branch.trim();
    if let Some(rest) = trimmed
        .strip_prefix("version-")
        .or_else(|| trimmed.strip_prefix("VERSION-"))
    {
        if !rest.is_empty() && rest.chars().all(|character| character.is_ascii_digit()) {
            return format!("v{rest}");
        }
    }
    trimmed.to_string()
}

pub(crate) fn format_short_path(path: &Path) -> String {
    let components: Vec<String> = path
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    if components.len() <= 3 {
        path.display().to_string()
    } else {
        components[components.len() - 3..].join("/")
    }
}

pub(crate) fn shorten_version(raw: &str) -> String {
    let trimmed = raw.trim();
    for token in trimmed.split_whitespace() {
        let cleaned = token.trim_start_matches("v=").trim_start_matches('v');
        let starts_digit = cleaned
            .chars()
            .next()
            .is_some_and(|character| character.is_ascii_digit());
        if starts_digit && cleaned.contains('.') {
            let short: String = cleaned
                .chars()
                .take_while(|character| {
                    character.is_ascii_alphanumeric() || ".-".contains(*character)
                })
                .collect();
            if !short.is_empty() {
                return short;
            }
        }
    }
    trimmed.chars().take(18).collect()
}

fn shorten_health_detail(detail: &str) -> String {
    if detail.contains("127.0.0.1:3306") {
        "127.0.0.1:3306".to_string()
    } else if detail.contains("socket") {
        "socket".to_string()
    } else {
        detail.chars().take(18).collect()
    }
}

impl EventEmitter<PanelEvent> for FrappeStudioPanel {}

impl Focusable for FrappeStudioPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for FrappeStudioPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let dashboard_active = self.is_dashboard_active(cx);
        let store = self.store.read(cx);
        let benches = store.benches.clone();
        let is_loading = store.is_loading;
        let notice = if dashboard_active {
            None
        } else {
            store.notice.clone()
        };
        let running_count = benches
            .iter()
            .filter(|bench| bench.status.is_running())
            .count();
        let dashboard_subtitle = if benches.is_empty() {
            "workbench".to_string()
        } else {
            format!(
                "{} {} · {} running",
                benches.len(),
                if benches.len() == 1 { "bench" } else { "benches" },
                running_count
            )
        };

        let mut bench_trees = Vec::with_capacity(benches.len());
        for bench in &benches {
            bench_trees.push(self.render_bench_tree(bench, benches.len(), cx));
        }

        v_flex()
            .id("frappe-studio-panel")
            .key_context("FrappeStudioPanel")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &Refresh, _, cx| {
                this.store.update(cx, |store, cx| store.refresh_all(cx));
            }))
            .size_full()
            .overflow_hidden()
            .p_2()
            .gap_1p5()
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .justify_between()
                    .gap_1()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .gap_1p5()
                            .child(Icon::new(IconName::Server).size(IconSize::Small))
                            .child(
                                Label::new("Frappe Studio")
                                    .weight(gpui::FontWeight::SEMIBOLD)
                                    .truncate(),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_0p5()
                            .child(
                                IconButton::new("frappe-studio-panel-new-bench", IconName::Plus)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("Create New Bench"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_modal(
                                            None,
                                            StudioModalKind::NewBench,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                IconButton::new(
                                    "frappe-studio-panel-add-existing",
                                    IconName::Folder,
                                )
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text("Add Existing Bench Folder…"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.pick_and_add_existing_bench(window, cx);
                                })),
                            )
                            .child(
                                IconButton::new(
                                    "frappe-studio-panel-refresh",
                                    IconName::RotateCw,
                                )
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text("Refresh Benches & Health"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.store.update(cx, |store, cx| store.refresh_all(cx));
                                })),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .id("frappe-studio-open-dashboard")
                    .w_full()
                    .min_w_0()
                    .justify_between()
                    .px_2()
                    .py_1p5()
                    .rounded_md()
                    .border_1()
                    .border_color(if dashboard_active {
                        cx.theme().colors().border_variant
                    } else {
                        cx.theme().colors().border
                    })
                    .bg(if dashboard_active {
                        cx.theme().colors().surface_background
                    } else {
                        cx.theme().colors().element_background
                    })
                    .cursor_pointer()
                    .hover(|style| style.bg(cx.theme().colors().element_hover))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.navigate_dashboard(DashboardNavigation::default(), window, cx);
                    }))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .gap_1p5()
                            .child(
                                div().flex_shrink_0().child(
                                    Icon::new(if dashboard_active {
                                        IconName::Check
                                    } else {
                                        IconName::ArrowUpRight
                                    })
                                    .size(IconSize::Small)
                                    .color(if dashboard_active {
                                        Color::Success
                                    } else {
                                        Color::Accent
                                    }),
                                ),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .child(
                                        Label::new(if dashboard_active {
                                            "Frappe Studio Dashboard"
                                        } else {
                                            "Open Frappe Studio Dashboard"
                                        })
                                        .size(LabelSize::Small)
                                        .weight(gpui::FontWeight::MEDIUM)
                                        .color(if dashboard_active {
                                            Color::Muted
                                        } else {
                                            Color::Default
                                        })
                                        .truncate(),
                                    )
                                    .child(
                                        Label::new(if dashboard_active {
                                            format!("Active · {dashboard_subtitle}")
                                        } else {
                                            dashboard_subtitle
                                        })
                                        .size(LabelSize::XSmall)
                                        .color(Color::Muted)
                                        .truncate(),
                                    ),
                            ),
                    ),
            )
            .when_some(notice, |this, (message, level)| {
                let color = match level {
                    NoticeLevel::Success => Color::Success,
                    NoticeLevel::Warning => Color::Warning,
                    NoticeLevel::Error => Color::Error,
                    NoticeLevel::Info => Color::Muted,
                };
                this.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .bg(cx.theme().colors().surface_background)
                        .child(Label::new(message).size(LabelSize::XSmall).color(color)),
                )
            })
            .child(
                div()
                    .id("frappe-studio-panel-scroll")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .overflow_x_hidden()
                    .child(
                        v_flex()
                            .w_full()
                            .min_w_0()
                            .gap_1p5()
                            .child(
                                div().px_1().child(
                                    Label::new("BENCHES")
                                        .size(LabelSize::XSmall)
                                        .weight(gpui::FontWeight::SEMIBOLD)
                                        .color(Color::Muted),
                                ),
                            )
                            .child(if is_loading && benches.is_empty() {
                                v_flex()
                                    .w_full()
                                    .min_w_0()
                                    .p_2()
                                    .child(Label::new("Discovering benches…").color(Color::Muted))
                            } else if benches.is_empty() {
                                v_flex()
                                    .w_full()
                                    .min_w_0()
                                    .p_2()
                                    .gap_1()
                                    .child(
                                        Label::new("No local benches found.")
                                            .size(LabelSize::Small)
                                            .color(Color::Muted),
                                    )
                                    .child(
                                        h_flex()
                                            .id("empty-create-bench")
                                            .gap_1()
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.open_modal(
                                                    None,
                                                    StudioModalKind::NewBench,
                                                    window,
                                                    cx,
                                                );
                                            }))
                                            .child(
                                                Icon::new(IconName::Plus)
                                                    .size(IconSize::XSmall)
                                                    .color(Color::Accent),
                                            )
                                            .child(
                                                Label::new("Create New Bench…")
                                                    .size(LabelSize::Small)
                                                    .color(Color::Accent),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .id("empty-add-existing-bench")
                                            .gap_1()
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.pick_and_add_existing_bench(window, cx);
                                            }))
                                            .child(
                                                Icon::new(IconName::Folder)
                                                    .size(IconSize::XSmall)
                                                    .color(Color::Accent),
                                            )
                                            .child(
                                                Label::new("Add Existing Bench Folder…")
                                                    .size(LabelSize::Small)
                                                    .color(Color::Accent),
                                            ),
                                    )
                            } else {
                                v_flex()
                                    .w_full()
                                    .min_w_0()
                                    .gap_1p5()
                                    .children(bench_trees)
                            })
                            .child(self.render_environment_section(cx)),
                    ),
            )
    }
}

impl Panel for FrappeStudioPanel {
    fn persistent_name() -> &'static str {
        "Frappe Studio"
    }

    fn panel_key() -> &'static str {
        PANEL_KEY
    }

    fn position(&self, _window: &Window, cx: &App) -> DockPosition {
        match FrappeStudioSettings::get_global(cx).dock {
            DockSide::Left => DockPosition::Left,
            DockSide::Right => DockPosition::Right,
        }
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        matches!(position, DockPosition::Left | DockPosition::Right)
    }

    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        let fs = self.store.read(cx).fs().clone();
        settings::update_settings_file(fs, cx, move |settings, _| {
            let dock = match position {
                DockPosition::Left | DockPosition::Bottom => DockSide::Left,
                DockPosition::Right => DockSide::Right,
            };
            settings.frappe_studio.get_or_insert_default().dock = Some(dock);
        });
    }

    fn default_size(&self, _window: &Window, _cx: &App) -> Pixels {
        px(300.)
    }

    fn icon(&self, _window: &Window, _cx: &App) -> Option<IconName> {
        Some(IconName::Server)
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
        Some("Frappe Studio")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn set_active(&mut self, active: bool, _window: &mut Window, cx: &mut Context<Self>) {
        self.is_active = active;
        if active {
            self.store.update(cx, |store, cx| {
                if store.benches.is_empty() || store.health.is_none() {
                    store.refresh_all(cx);
                }
            });
        }
    }

    fn activation_priority(&self) -> u32 {
        9
    }
}
