use std::collections::HashSet;
use std::path::PathBuf;

use frappe_studio_core::{
    APP_PRESETS, BenchInfo, BenchManager, CreateAppInput, CreateBenchInput, CreateSiteInput,
    DropSiteInput, GetAppInput, HealthItemStatus, MariadbAuthMode, RestoreSiteInput,
    app_scaffolder::validate_app_name,
    bench_runner::validate_bench_name,
    pilot::{default_pilot_benches_dir, locate_pilot},
    site_manager::validate_site_name,
};
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, IntoElement,
    KeyDownEvent, ParentElement, PathPromptOptions, Render, SharedString, Styled, Subscription,
    WeakEntity, Window, px,
};
use settings::Settings as _;
use ui::{
    Banner, Button, ButtonSize, ButtonStyle, Checkbox, CopyButton, Icon, IconName, IconSize, Label,
    LabelSize, Severity, TintColor, ToggleState, Tooltip, prelude::*,
};
use ui_input::{ErasedEditorEvent, InputField};
use util::ResultExt as _;
use workspace::{ModalView, Workspace};

use crate::{
    DashboardTab, FrappeStudioDashboard,
    state::{FrappeStudioSettings, StudioStore},
};

const FRAPPE_BRANCH_PRESETS: &[&str] = &["version-16", "version-15", "develop"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StudioModalKind {
    NewBench,
    AddExistingBench,
    DbCredentials,
    NewSite,
    RestoreSite { site_name: String },
    DropSite { site_name: String },
    CreateApp,
    GetApp,
}

struct ModalInputs {
    new_bench_name: Entity<InputField>,
    new_bench_parent: Entity<InputField>,
    new_bench_branch: Entity<InputField>,
    new_bench_python: Entity<InputField>,
    new_bench_node: Entity<InputField>,
    existing_bench_path: Entity<InputField>,
    db_username: Entity<InputField>,
    db_password: Entity<InputField>,
    site_name: Entity<InputField>,
    site_admin_password: Entity<InputField>,
    site_install_apps: Entity<InputField>,
    restore_db_path: Entity<InputField>,
    restore_public_files: Entity<InputField>,
    restore_private_files: Entity<InputField>,
    drop_confirm: Entity<InputField>,
    app_name: Entity<InputField>,
    app_title: Entity<InputField>,
    app_description: Entity<InputField>,
    app_publisher: Entity<InputField>,
    app_email: Entity<InputField>,
    app_license: Entity<InputField>,
    get_app_source: Entity<InputField>,
    get_app_branch: Entity<InputField>,
}

impl ModalInputs {
    fn new(window: &mut Window, cx: &mut Context<FrappeStudioModal>) -> Self {
        let default_benches_parent = std::env::var_os("HOME")
            .map(|home| PathBuf::from(home).join("frappe-benches"))
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|| "~/frappe-benches".to_string());

        let new_bench_parent =
            cx.new(|cx| InputField::new(window, cx, "Parent directory").label("Parent directory"));
        new_bench_parent.update(cx, |field, cx| {
            field.set_text(&default_benches_parent, window, cx);
        });
        let new_bench_branch =
            cx.new(|cx| InputField::new(window, cx, "version-16").label("Frappe branch"));
        new_bench_branch.update(cx, |field, cx| {
            field.set_text("version-16", window, cx);
        });
        let app_license = cx.new(|cx| InputField::new(window, cx, "MIT").label("License"));
        app_license.update(cx, |field, cx| {
            field.set_text("MIT", window, cx);
        });

        Self {
            new_bench_name: cx.new(|cx| {
                InputField::new(window, cx, "my-frappe-bench")
                    .label("Bench name")
                    .tab_index(1)
            }),
            new_bench_parent,
            new_bench_branch,
            new_bench_python: cx.new(|cx| {
                InputField::new(window, cx, "Auto (3.14 / 3.12)")
                    .label("Python version")
                    .tab_index(3)
            }),
            new_bench_node: cx.new(|cx| {
                InputField::new(window, cx, "Auto (24 / 20)")
                    .label("Node.js version")
                    .tab_index(4)
            }),
            existing_bench_path: cx.new(|cx| {
                InputField::new(window, cx, "/home/user/frappe-bench")
                    .label("Bench directory")
                    .tab_index(1)
            }),
            db_username: cx.new(|cx| {
                InputField::new(window, cx, "root")
                    .label("Root username")
                    .tab_index(1)
            }),
            db_password: cx.new(|cx| {
                InputField::new(window, cx, "MariaDB root password")
                    .label("Root password")
                    .masked(true)
                    .tab_index(2)
            }),
            site_name: cx.new(|cx| {
                InputField::new(window, cx, "demo.localhost")
                    .label("Site name")
                    .tab_index(1)
            }),
            site_admin_password: cx.new(|cx| {
                InputField::new(window, cx, "Administrator password")
                    .label("Administrator password")
                    .masked(true)
                    .tab_index(2)
            }),
            site_install_apps: cx.new(|cx| {
                InputField::new(window, cx, "Optional extra apps, comma-separated")
                    .label("Additional apps (optional)")
                    .tab_index(3)
            }),
            restore_db_path: cx.new(|cx| {
                InputField::new(window, cx, "/path/to/database.sql.gz")
                    .label("Database backup (.sql / .sql.gz)")
                    .tab_index(1)
            }),
            restore_public_files: cx.new(|cx| {
                InputField::new(window, cx, "Optional public files .tar")
                    .label("Public files archive (optional)")
                    .tab_index(2)
            }),
            restore_private_files: cx.new(|cx| {
                InputField::new(window, cx, "Optional private files .tar")
                    .label("Private files archive (optional)")
                    .tab_index(3)
            }),
            drop_confirm: cx.new(|cx| {
                InputField::new(window, cx, "Type the exact site name to confirm")
                    .label("Confirmation")
                    .tab_index(1)
            }),
            app_name: cx.new(|cx| {
                InputField::new(window, cx, "my_custom_app")
                    .label("App name (snake_case)")
                    .tab_index(1)
            }),
            app_title: cx.new(|cx| {
                InputField::new(window, cx, "My Custom App")
                    .label("App title")
                    .tab_index(2)
            }),
            app_description: cx.new(|cx| {
                InputField::new(window, cx, "Short description")
                    .label("Description")
                    .tab_index(3)
            }),
            app_publisher: cx.new(|cx| {
                InputField::new(window, cx, "Publisher name")
                    .label("Publisher")
                    .tab_index(4)
            }),
            app_email: cx.new(|cx| {
                InputField::new(window, cx, "dev@example.com")
                    .label("Publisher email")
                    .tab_index(5)
            }),
            app_license,
            get_app_source: cx.new(|cx| {
                InputField::new(
                    window,
                    cx,
                    "Git URL or app name (e.g. https://github.com/frappe/erpnext)",
                )
                .label("Repository URL or app name")
                .tab_index(1)
            }),
            get_app_branch: cx.new(|cx| {
                InputField::new(window, cx, "Optional branch (e.g. version-16)")
                    .label("Branch (optional)")
                    .tab_index(2)
            }),
        }
    }
}

pub struct FrappeStudioModal {
    workspace: WeakEntity<Workspace>,
    store: Entity<StudioStore>,
    focus_handle: FocusHandle,
    kind: StudioModalKind,
    bench_path: Option<PathBuf>,
    new_bench_manager: BenchManager,
    new_bench_database: &'static str,
    new_bench_skip_assets: bool,
    new_site_selected_apps: HashSet<String>,
    create_app_target_site: Option<String>,
    drop_backup_before_drop: bool,
    create_app_git_repo: bool,
    create_app_github_workflow: bool,
    inputs: ModalInputs,
    _subscriptions: Vec<Subscription>,
}

impl FrappeStudioModal {
    pub fn open(
        workspace: &mut Workspace,
        store: Entity<StudioStore>,
        bench_path: Option<PathBuf>,
        kind: StudioModalKind,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if let Some(path) = bench_path.clone() {
            store.update(cx, |store, cx| {
                store.select_bench(path, cx);
            });
        }

        if let Some(existing) = workspace.active_modal::<FrappeStudioModal>(cx) {
            existing.update(cx, |modal, cx| {
                modal.bench_path = bench_path;
                modal.switch_kind(kind, window, cx);
            });
            return;
        }

        let workspace_handle = workspace.weak_handle();
        workspace.toggle_modal(window, cx, |window, cx| {
            Self::new(workspace_handle, store, bench_path, kind, window, cx)
        });
    }

    fn new(
        workspace: WeakEntity<Workspace>,
        store: Entity<StudioStore>,
        bench_path: Option<PathBuf>,
        kind: StudioModalKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = vec![cx.observe(&store, |_, _, cx| cx.notify())];
        let inputs = ModalInputs::new(window, cx);

        let reactive_fields = [
            inputs.drop_confirm.clone(),
            inputs.new_bench_name.clone(),
            inputs.new_bench_parent.clone(),
            inputs.existing_bench_path.clone(),
            inputs.db_password.clone(),
            inputs.site_name.clone(),
            inputs.site_admin_password.clone(),
            inputs.restore_db_path.clone(),
            inputs.app_name.clone(),
            inputs.get_app_source.clone(),
        ];
        for field in reactive_fields {
            let view = cx.weak_entity();
            let field_weak = field.downgrade();
            let editor = field.read(cx).editor().clone();
            subscriptions.push(editor.subscribe(
                Box::new(move |event, _window, cx| {
                    if event == ErasedEditorEvent::BufferEdited {
                        field_weak
                            .update(cx, |input, cx| {
                                input.set_error(None::<&str>, cx);
                            })
                            .log_err();
                        view.update(cx, |_, cx| cx.notify()).log_err();
                    }
                }),
                window,
                cx,
            ));
        }

        let default_manager = if locate_pilot().is_some() {
            BenchManager::Pilot
        } else {
            BenchManager::Bench
        };

        Self {
            workspace,
            store,
            focus_handle: cx.focus_handle(),
            kind,
            bench_path,
            new_bench_manager: default_manager,
            new_bench_database: "mariadb",
            new_bench_skip_assets: false,
            new_site_selected_apps: HashSet::new(),
            create_app_target_site: None,
            drop_backup_before_drop: true,
            create_app_git_repo: true,
            create_app_github_workflow: false,
            inputs,
            _subscriptions: subscriptions,
        }
    }

    pub fn kind(&self) -> &StudioModalKind {
        &self.kind
    }

    fn clear_form_errors(&self, cx: &mut Context<Self>) {
        for field in [
            &self.inputs.new_bench_name,
            &self.inputs.new_bench_parent,
            &self.inputs.existing_bench_path,
            &self.inputs.db_password,
            &self.inputs.site_name,
            &self.inputs.site_admin_password,
            &self.inputs.restore_db_path,
            &self.inputs.drop_confirm,
            &self.inputs.app_name,
            &self.inputs.get_app_source,
        ] {
            field.update(cx, |input, cx| input.set_error(None::<&str>, cx));
        }
    }

    fn primary_input_for_kind(&self) -> &Entity<InputField> {
        match &self.kind {
            StudioModalKind::NewBench => &self.inputs.new_bench_name,
            StudioModalKind::AddExistingBench => &self.inputs.existing_bench_path,
            StudioModalKind::DbCredentials => &self.inputs.db_password,
            StudioModalKind::NewSite => &self.inputs.site_name,
            StudioModalKind::RestoreSite { .. } => &self.inputs.restore_db_path,
            StudioModalKind::DropSite { .. } => &self.inputs.drop_confirm,
            StudioModalKind::CreateApp => &self.inputs.app_name,
            StudioModalKind::GetApp => &self.inputs.get_app_source,
        }
    }

    fn switch_kind(
        &mut self,
        kind: StudioModalKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_form_errors(cx);
        match &kind {
            StudioModalKind::NewSite => self.new_site_selected_apps.clear(),
            StudioModalKind::DropSite { .. } => {
                self.drop_backup_before_drop = true;
                self.inputs.drop_confirm.update(cx, |field, cx| {
                    field.clear(window, cx);
                });
            }
            StudioModalKind::CreateApp => self.create_app_target_site = None,
            _ => {}
        }
        self.kind = kind;
        let handle = self.primary_input_for_kind().read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        cx.notify();
    }

    fn dismiss(&mut self, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn switch_active_dashboard_to_activity(&self, cx: &mut App) {
        if let Some(workspace) = self.workspace.upgrade()
            && let Some(dashboard) = workspace
                .read(cx)
                .active_item_as::<FrappeStudioDashboard>(cx)
        {
            dashboard.update(cx, |dashboard, cx| {
                dashboard.set_active_tab(DashboardTab::Activity, cx);
            });
        }
    }

    fn target_bench(&self, cx: &App) -> Option<BenchInfo> {
        let store = self.store.read(cx);
        if let Some(path) = &self.bench_path {
            if let Some(found) = store
                .benches
                .iter()
                .find(|bench| &bench.realpath == path || &bench.path == path)
            {
                return Some(found.clone());
            }
        }
        store.selected_bench().cloned()
    }

    fn pick_path_into_input(
        &self,
        input: Entity<InputField>,
        files: bool,
        directories: bool,
        prompt: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files,
            directories,
            multiple: false,
            prompt: Some(prompt.into()),
        });
        cx.spawn_in(window, async move |_, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await {
                if let Some(chosen) = paths.into_iter().next() {
                    let chosen_text = chosen.to_string_lossy().into_owned();
                    cx.update(|window, cx| {
                        input.update(cx, |field, cx| {
                            field.set_text(&chosen_text, window, cx);
                        });
                    })
                    .log_err();
                }
            }
        })
        .detach();
    }

    fn render_path_picker_row(
        &self,
        button_id: &'static str,
        input: Entity<InputField>,
        files: bool,
        directories: bool,
        prompt: &'static str,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let input_for_picker = input.clone();
        h_flex()
            .w_full()
            .min_w_0()
            .items_end()
            .gap_2()
            .child(div().flex_1().min_w_0().child(input))
            .child(
                div().flex_shrink_0().pb(px(2.)).child(
                    Button::new(button_id, "Browse…")
                        .style(ButtonStyle::Outlined)
                        .start_icon(Icon::new(IconName::FolderOpen).size(IconSize::Small))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.pick_path_into_input(
                                input_for_picker.clone(),
                                files,
                                directories,
                                prompt,
                                window,
                                cx,
                            );
                        })),
                ),
            )
            .into_any_element()
    }

    fn render_content(&self, cx: &mut Context<Self>) -> (String, gpui::Div) {
        let bench = self.target_bench(cx);
        match &self.kind {
            StudioModalKind::NewBench => {
                let skip_assets = self.new_bench_skip_assets;
                let selected_manager = self.new_bench_manager;
                let is_pilot = selected_manager == BenchManager::Pilot;
                let selected_db = self.new_bench_database;
                let pilot_dir_hint = default_pilot_benches_dir(None)
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "~/pilot/benches".to_string());
                let missing_cli_notice: Option<(String, Option<String>)> = {
                    let target_id = if is_pilot { "pilot" } else { "bench" };
                    self.store.read(cx).health.as_ref().and_then(|report| {
                        report
                            .items
                            .iter()
                            .find(|item| {
                                item.id == target_id && item.status != HealthItemStatus::Ok
                            })
                            .map(|item| {
                                (
                                    item.detail.clone().unwrap_or_else(|| {
                                        format!("`{target_id}` CLI is not installed.")
                                    }),
                                    item.guidance.clone(),
                                )
                            })
                    })
                };
                let parent_picker = self.render_path_picker_row(
                    "browse-new-bench-parent",
                    self.inputs.new_bench_parent.clone(),
                    false,
                    true,
                    "Select parent directory for new bench",
                    cx,
                );
                let branch_presets_row = h_flex()
                    .w_full()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .child(
                        Label::new("Presets:")
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .children(FRAPPE_BRANCH_PRESETS.iter().map(|preset| {
                        let preset_str = *preset;
                        Button::new(
                            SharedString::from(format!("branch-preset-{preset_str}")),
                            preset_str,
                        )
                        .style(ButtonStyle::Outlined)
                        .size(ButtonSize::Compact)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.inputs.new_bench_branch.update(cx, |field, cx| {
                                field.set_text(preset_str, window, cx);
                            });
                        }))
                    }));
                let body = v_flex()
                    .gap_2p5()
                    .child(
                        v_flex()
                            .w_full()
                            .min_w_0()
                            .gap_1()
                            .child(
                                Label::new("Manager")
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .p_0p5()
                                    .gap_0p5()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(cx.theme().colors().border_variant)
                                    .bg(cx.theme().colors().surface_background)
                                    .child(
                                        h_flex()
                                            .id("new-bench-mgr-pilot")
                                            .flex_1()
                                            .min_w_0()
                                            .justify_center()
                                            .items_center()
                                            .px_2p5()
                                            .py_1()
                                            .rounded_sm()
                                            .border_1()
                                            .border_color(if is_pilot {
                                                cx.theme().colors().border
                                            } else {
                                                gpui::transparent_black()
                                            })
                                            .bg(if is_pilot {
                                                cx.theme().colors().element_selected
                                            } else {
                                                gpui::transparent_black()
                                            })
                                            .cursor_pointer()
                                            .when(!is_pilot, |el| {
                                                el.hover(|style| {
                                                    style.bg(cx.theme().colors().element_hover)
                                                })
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.new_bench_manager = BenchManager::Pilot;
                                                cx.notify();
                                            }))
                                            .child(
                                                Label::new("Frappe Pilot (Recommended)")
                                                    .size(LabelSize::Small)
                                                    .weight(if is_pilot {
                                                        gpui::FontWeight::MEDIUM
                                                    } else {
                                                        gpui::FontWeight::NORMAL
                                                    })
                                                    .color(if is_pilot {
                                                        Color::Default
                                                    } else {
                                                        Color::Muted
                                                    })
                                                    .truncate(),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .id("new-bench-mgr-bench")
                                            .flex_1()
                                            .min_w_0()
                                            .justify_center()
                                            .items_center()
                                            .px_2p5()
                                            .py_1()
                                            .rounded_sm()
                                            .border_1()
                                            .border_color(if !is_pilot {
                                                cx.theme().colors().border
                                            } else {
                                                gpui::transparent_black()
                                            })
                                            .bg(if !is_pilot {
                                                cx.theme().colors().element_selected
                                            } else {
                                                gpui::transparent_black()
                                            })
                                            .cursor_pointer()
                                            .when(is_pilot, |el| {
                                                el.hover(|style| {
                                                    style.bg(cx.theme().colors().element_hover)
                                                })
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.new_bench_manager = BenchManager::Bench;
                                                cx.notify();
                                            }))
                                            .child(
                                                Label::new("Legacy Bench")
                                                    .size(LabelSize::Small)
                                                    .weight(if !is_pilot {
                                                        gpui::FontWeight::MEDIUM
                                                    } else {
                                                        gpui::FontWeight::NORMAL
                                                    })
                                                    .color(if !is_pilot {
                                                        Color::Default
                                                    } else {
                                                        Color::Muted
                                                    })
                                                    .truncate(),
                                            ),
                                    ),
                            ),
                    )
                    .when_some(missing_cli_notice, |form, (detail, guidance)| {
                        let text = match &guidance {
                            Some(hint) => format!("{detail} {hint}"),
                            None => detail,
                        };
                        let mut banner = Banner::new()
                            .severity(Severity::Warning)
                            .wrap_content(true)
                            .child(Label::new(text).size(LabelSize::XSmall));
                        if let Some(hint) = guidance {
                            banner = banner.action_slot(
                                CopyButton::new("copy-missing-cli-hint", hint)
                                    .icon_size(IconSize::XSmall),
                            );
                        }
                        form.child(banner)
                    })
                    .child(div().w_full().min_w_0().child(self.inputs.new_bench_name.clone()))
                    .child(if is_pilot {
                        v_flex()
                            .w_full()
                            .min_w_0()
                            .gap_2p5()
                            .child(
                                div().w_full().min_w_0().child(
                                    Label::new(format!(
                                        "Pilot manages benches in `{pilot_dir_hint}/<name>` with `bench.toml` and `uv`."
                                    ))
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                                ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .child(self.inputs.new_bench_branch.clone()),
                            )
                            .child(branch_presets_row)
                            .child(
                                v_flex()
                                    .w_full()
                                    .min_w_0()
                                    .gap_1()
                                    .child(
                                        Label::new("Database engine")
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted),
                                    )
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .p_0p5()
                                            .gap_0p5()
                                            .rounded_md()
                                            .border_1()
                                            .border_color(cx.theme().colors().border_variant)
                                            .bg(cx.theme().colors().surface_background)
                                            .children(["mariadb", "postgres", "sqlite"].into_iter().map(
                                                |engine| {
                                                    let active = selected_db == engine;
                                                    h_flex()
                                                        .id(SharedString::from(format!(
                                                            "pilot-db-{engine}"
                                                        )))
                                                        .flex_1()
                                                        .min_w_0()
                                                        .justify_center()
                                                        .items_center()
                                                        .px_2()
                                                        .py_1()
                                                        .rounded_sm()
                                                        .border_1()
                                                        .border_color(if active {
                                                            cx.theme().colors().border
                                                        } else {
                                                            gpui::transparent_black()
                                                        })
                                                        .bg(if active {
                                                            cx.theme().colors().element_selected
                                                        } else {
                                                            gpui::transparent_black()
                                                        })
                                                        .cursor_pointer()
                                                        .when(!active, |el| {
                                                            el.hover(|style| {
                                                                style.bg(
                                                                    cx.theme().colors().element_hover,
                                                                )
                                                            })
                                                        })
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            this.new_bench_database = engine;
                                                            cx.notify();
                                                        }))
                                                        .child(
                                                            Label::new(engine)
                                                                .size(LabelSize::XSmall)
                                                                .weight(if active {
                                                                    gpui::FontWeight::MEDIUM
                                                                } else {
                                                                    gpui::FontWeight::NORMAL
                                                                })
                                                                .color(if active {
                                                                    Color::Default
                                                                } else {
                                                                    Color::Muted
                                                                })
                                                                .truncate(),
                                                        )
                                                },
                                            )),
                                    )
                                    .child(
                                        Label::new(
                                            "MariaDB (ERPNext default) · Postgres · SQLite (zero-daemon local dev)",
                                        )
                                        .size(LabelSize::XSmall)
                                        .color(Color::Muted),
                                    ),
                            )
                    } else {
                        v_flex()
                            .w_full()
                            .min_w_0()
                            .gap_2p5()
                            .child(parent_picker)
                            .child(
                                h_flex()
                                    .w_full()
                                    .flex_wrap()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(200.))
                                            .child(self.inputs.new_bench_branch.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(200.))
                                            .child(self.inputs.new_bench_python.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(200.))
                                            .child(self.inputs.new_bench_node.clone()),
                                    ),
                            )
                            .child(branch_presets_row)
                    })
                    .child(
                        Checkbox::new(
                            "new-bench-skip-assets",
                            if skip_assets {
                                ToggleState::Selected
                            } else {
                                ToggleState::Unselected
                            },
                        )
                        .label(if is_pilot {
                            "Skip frontend build (--skip-frontend)"
                        } else {
                            "Skip asset build (--skip-assets)"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.new_bench_skip_assets = !this.new_bench_skip_assets;
                            cx.notify();
                        })),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .justify_end()
                            .gap_2()
                            .pt_3()
                            .border_t_1()
                            .border_color(cx.theme().colors().border_variant)
                            .child(
                                Button::new("cancel-new-bench", "Cancel")
                                    .style(ButtonStyle::Subtle)
                                    .on_click(cx.listener(|this, _, _, cx| this.dismiss(cx))),
                            )
                            .child(
                                Button::new(
                                    "submit-new-bench",
                                    if is_pilot {
                                        "Create Pilot Bench"
                                    } else {
                                        "Create Legacy Bench"
                                    },
                                )
                                .style(ButtonStyle::Tinted(TintColor::Accent))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let name = this.inputs.new_bench_name.read(cx).text(cx);
                                    if let Err(error) = validate_bench_name(&name) {
                                        this.inputs.new_bench_name.update(cx, |field, cx| {
                                            field.set_error(Some(error.to_string()), cx);
                                        });
                                        return;
                                    }
                                    let parent_raw =
                                        this.inputs.new_bench_parent.read(cx).text(cx);
                                    if this.new_bench_manager == BenchManager::Bench
                                        && parent_raw.trim().is_empty()
                                    {
                                        this.inputs.new_bench_parent.update(cx, |field, cx| {
                                            field.set_error(
                                                Some("Parent directory cannot be empty."),
                                                cx,
                                            );
                                        });
                                        return;
                                    }
                                    let input = CreateBenchInput {
                                        manager: this.new_bench_manager,
                                        name,
                                        parent_dir: PathBuf::from(parent_raw.trim()),
                                        branch: this.inputs.new_bench_branch.read(cx).text(cx),
                                        database: (this.new_bench_manager == BenchManager::Pilot)
                                            .then(|| this.new_bench_database.to_string()),
                                        python_version: non_empty(
                                            this.inputs.new_bench_python.read(cx).text(cx),
                                        ),
                                        node_version: non_empty(
                                            this.inputs.new_bench_node.read(cx).text(cx),
                                        ),
                                        skip_assets: this.new_bench_skip_assets,
                                    };
                                    this.switch_active_dashboard_to_activity(cx);
                                    this.dismiss(cx);
                                    this.store.update(cx, |store, cx| {
                                        store.create_new_bench(input, cx);
                                    });
                                })),
                            ),
                    );
                ("Create New Frappe Bench".to_string(), body)
            }
            StudioModalKind::AddExistingBench => {
                let bench_picker = self.render_path_picker_row(
                    "browse-existing-bench",
                    self.inputs.existing_bench_path.clone(),
                    false,
                    true,
                    "Select existing Frappe bench directory",
                    cx,
                );
                let body = v_flex()
                    .gap_2p5()
                    .child(
                        div().w_full().min_w_0().child(
                            Label::new("Existing benches are never mutated on registration.")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                    )
                    .child(bench_picker)
                    .child(
                        h_flex()
                            .w_full()
                            .justify_end()
                            .gap_2()
                            .pt_3()
                            .border_t_1()
                            .border_color(cx.theme().colors().border_variant)
                            .child(
                                Button::new("cancel-existing-bench", "Cancel")
                                    .style(ButtonStyle::Subtle)
                                    .on_click(cx.listener(|this, _, _, cx| this.dismiss(cx))),
                            )
                            .child(
                                Button::new("submit-existing-bench", "Add Bench")
                                    .style(ButtonStyle::Tinted(TintColor::Accent))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let path =
                                            this.inputs.existing_bench_path.read(cx).text(cx);
                                        if path.trim().is_empty() {
                                            this.inputs.existing_bench_path.update(
                                                cx,
                                                |field, cx| {
                                                    field.set_error(
                                                        Some("Select or enter a bench directory."),
                                                        cx,
                                                    );
                                                },
                                            );
                                            return;
                                        }
                                        this.dismiss(cx);
                                        this.store.update(cx, |store, cx| {
                                            store.add_manual_bench(path, cx);
                                        });
                                    })),
                            ),
                    );
                ("Register Existing Bench".to_string(), body)
            }
            StudioModalKind::DbCredentials => {
                let has_saved = self.store.read(cx).has_saved_db_password;
                let body = v_flex()
                    .gap_2p5()
                    .child(
                        div().w_full().min_w_0().child(
                            Label::new(if has_saved {
                                "A MariaDB root password is saved. Enter a new one to update it."
                            } else {
                                "Stored via Benchpress credentials provider for legacy bench DB operations."
                            })
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                        ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(200.))
                                    .child(self.inputs.db_username.clone()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(200.))
                                    .child(self.inputs.db_password.clone()),
                            ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .justify_end()
                            .flex_wrap()
                            .gap_2()
                            .pt_3()
                            .border_t_1()
                            .border_color(cx.theme().colors().border_variant)
                            .when(has_saved, |row| {
                                row.child(
                                    Button::new("clear-db-creds", "Clear Saved")
                                        .style(ButtonStyle::Subtle)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.dismiss(cx);
                                            this.store.update(cx, |store, cx| {
                                                store.clear_db_password(cx);
                                            });
                                        })),
                                )
                            })
                            .child(
                                Button::new("cancel-db-creds", "Cancel")
                                    .style(ButtonStyle::Subtle)
                                    .on_click(cx.listener(|this, _, _, cx| this.dismiss(cx))),
                            )
                            .child(
                                Button::new("save-db-creds", "Save Password")
                                    .style(ButtonStyle::Tinted(TintColor::Accent))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let user = non_empty(
                                            this.inputs.db_username.read(cx).text(cx),
                                        );
                                        let pass = this.inputs.db_password.read(cx).text(cx);
                                        if pass.is_empty() {
                                            this.inputs.db_password.update(cx, |field, cx| {
                                                field.set_error(
                                                    Some("MariaDB root password cannot be empty."),
                                                    cx,
                                                );
                                            });
                                            return;
                                        }
                                        this.inputs.db_password.update(cx, |field, cx| {
                                            field.clear(window, cx);
                                        });
                                        this.dismiss(cx);
                                        this.store.update(cx, |store, cx| {
                                            store.save_db_password(user, pass, cx);
                                        });
                                    })),
                            ),
                    );
                ("MariaDB Root Credentials".to_string(), body)
            }
            StudioModalKind::NewSite => {
                let Some(bench_ref) = bench else {
                    return self.render_missing_bench("Create New Site", cx);
                };
                let bench_path = bench_ref.realpath.clone();
                let bench_name = bench_ref.name.clone();
                let needs_db_password = bench_ref.manager == BenchManager::Bench
                    && FrappeStudioSettings::get_global(cx).mariadb_auth_mode
                        == MariadbAuthMode::Password
                    && !self.store.read(cx).has_saved_db_password;
                let installable_apps: Vec<String> = bench_ref
                    .apps
                    .iter()
                    .filter(|app| app.name != "frappe")
                    .map(|app| app.name.clone())
                    .collect();
                let selected_apps = self.new_site_selected_apps.clone();
                let body = v_flex()
                    .gap_2p5()
                    .when(needs_db_password, |form| {
                        form.child(
                            Banner::new()
                                .severity(Severity::Warning)
                                .wrap_content(true)
                                .child(
                                    Label::new(
                                        "MariaDB root password is not saved yet (required for legacy benches).",
                                    )
                                    .size(LabelSize::XSmall),
                                )
                                .action_slot(
                                    Button::new("new-site-set-db", "Set DB Credentials")
                                        .style(ButtonStyle::Outlined)
                                        .size(ButtonSize::Compact)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.switch_kind(
                                                StudioModalKind::DbCredentials,
                                                window,
                                                cx,
                                            );
                                        })),
                                ),
                        )
                    })
                    .child(
                        div().w_full().min_w_0().child(
                            Label::new("Use `*.localhost` (e.g. demo.localhost) for zero /etc/hosts setup. developer_mode is enabled automatically.")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(200.))
                                    .child(self.inputs.site_name.clone()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(200.))
                                    .child(self.inputs.site_admin_password.clone()),
                            ),
                    )
                    .when(!installable_apps.is_empty(), |form| {
                        form.child(
                            v_flex()
                                .w_full()
                                .min_w_0()
                                .gap_1()
                                .child(
                                    Label::new("Install bench apps")
                                        .size(LabelSize::XSmall)
                                        .color(Color::Muted),
                                )
                                .child(
                                    h_flex().w_full().flex_wrap().gap_1().children(
                                        installable_apps.into_iter().map(|app_name| {
                                            let is_selected = selected_apps.contains(&app_name);
                                            let toggle_name = app_name.clone();
                                            Button::new(
                                                SharedString::from(format!(
                                                    "new-site-app-chip-{app_name}"
                                                )),
                                                app_name,
                                            )
                                            .style(ButtonStyle::Outlined)
                                            .toggle_state(is_selected)
                                            .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                                            .size(ButtonSize::Compact)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if !this.new_site_selected_apps.remove(&toggle_name)
                                                {
                                                    this.new_site_selected_apps
                                                        .insert(toggle_name.clone());
                                                }
                                                cx.notify();
                                            }))
                                        }),
                                    ),
                                ),
                        )
                    })
                    .child(div().w_full().min_w_0().child(self.inputs.site_install_apps.clone()))
                    .child(
                        h_flex()
                            .w_full()
                            .justify_end()
                            .gap_2()
                            .pt_3()
                            .border_t_1()
                            .border_color(cx.theme().colors().border_variant)
                            .child(
                                Button::new("cancel-new-site", "Cancel")
                                    .style(ButtonStyle::Subtle)
                                    .on_click(cx.listener(|this, _, _, cx| this.dismiss(cx))),
                            )
                            .child(
                                Button::new("submit-new-site", "Create Site")
                                    .style(ButtonStyle::Tinted(TintColor::Accent))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let site_name =
                                            this.inputs.site_name.read(cx).text(cx);
                                        if let Err(error) = validate_site_name(&site_name) {
                                            this.inputs.site_name.update(cx, |field, cx| {
                                                field.set_error(Some(error.to_string()), cx);
                                            });
                                            return;
                                        }
                                        let admin_password = this
                                            .inputs
                                            .site_admin_password
                                            .read(cx)
                                            .text(cx);
                                        if admin_password.is_empty() {
                                            this.inputs.site_admin_password.update(
                                                cx,
                                                |field, cx| {
                                                    field.set_error(
                                                        Some("Administrator password cannot be empty."),
                                                        cx,
                                                    );
                                                },
                                            );
                                            return;
                                        }
                                        let mut install_apps: Vec<String> = this
                                            .new_site_selected_apps
                                            .iter()
                                            .cloned()
                                            .collect();
                                        install_apps.sort();
                                        for extra in this
                                            .inputs
                                            .site_install_apps
                                            .read(cx)
                                            .text(cx)
                                            .split(',')
                                            .map(str::trim)
                                            .filter(|item| !item.is_empty())
                                        {
                                            if !install_apps.iter().any(|existing| existing == extra)
                                            {
                                                install_apps.push(extra.to_string());
                                            }
                                        }
                                        let input = CreateSiteInput {
                                            site_name,
                                            admin_password,
                                            install_apps,
                                        };
                                        this.inputs.site_admin_password.update(cx, |field, cx| {
                                            field.clear(window, cx);
                                        });
                                        this.switch_active_dashboard_to_activity(cx);
                                        this.dismiss(cx);
                                        this.store.update(cx, |store, cx| {
                                            store.create_site_action(bench_path.clone(), input, cx);
                                        });
                                    })),
                            ),
                    );
                (format!("Create New Site · {bench_name}"), body)
            }
            StudioModalKind::RestoreSite { site_name } => {
                let Some(bench_ref) = bench else {
                    return self.render_missing_bench("Restore Site", cx);
                };
                let bench_path = bench_ref.realpath.clone();
                let needs_db_password = bench_ref.manager == BenchManager::Bench
                    && FrappeStudioSettings::get_global(cx).mariadb_auth_mode
                        == MariadbAuthMode::Password
                    && !self.store.read(cx).has_saved_db_password;
                let site_name = site_name.clone();
                let db_picker = self.render_path_picker_row(
                    "browse-restore-db",
                    self.inputs.restore_db_path.clone(),
                    true,
                    false,
                    "Select Frappe SQL backup (.sql or .sql.gz)",
                    cx,
                );
                let public_picker = self.render_path_picker_row(
                    "browse-restore-public",
                    self.inputs.restore_public_files.clone(),
                    true,
                    false,
                    "Select public files archive (.tar)",
                    cx,
                );
                let private_picker = self.render_path_picker_row(
                    "browse-restore-private",
                    self.inputs.restore_private_files.clone(),
                    true,
                    false,
                    "Select private files archive (.tar)",
                    cx,
                );
                let title = format!("Restore Site: {site_name}");
                let body = v_flex()
                    .gap_2p5()
                    .when(needs_db_password, |form| {
                        form.child(
                            Banner::new()
                                .severity(Severity::Warning)
                                .wrap_content(true)
                                .child(
                                    Label::new(
                                        "MariaDB root password is not saved yet (required for legacy benches).",
                                    )
                                    .size(LabelSize::XSmall),
                                )
                                .action_slot(
                                    Button::new("restore-site-set-db", "Set DB Credentials")
                                        .style(ButtonStyle::Outlined)
                                        .size(ButtonSize::Compact)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.switch_kind(
                                                StudioModalKind::DbCredentials,
                                                window,
                                                cx,
                                            );
                                        })),
                                ),
                        )
                    })
                    .child(db_picker)
                    .child(public_picker)
                    .child(private_picker)
                    .child(
                        h_flex()
                            .w_full()
                            .justify_end()
                            .gap_2()
                            .pt_3()
                            .border_t_1()
                            .border_color(cx.theme().colors().border_variant)
                            .child(
                                Button::new("cancel-restore-site", "Cancel")
                                    .style(ButtonStyle::Subtle)
                                    .on_click(cx.listener(|this, _, _, cx| this.dismiss(cx))),
                            )
                            .child(
                                Button::new("submit-restore-site", "Restore Database & Files")
                                    .style(ButtonStyle::Tinted(TintColor::Accent))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let db_raw =
                                            this.inputs.restore_db_path.read(cx).text(cx);
                                        if db_raw.trim().is_empty() {
                                            this.inputs.restore_db_path.update(cx, |field, cx| {
                                                field.set_error(
                                                    Some("Select a .sql or .sql.gz backup file."),
                                                    cx,
                                                );
                                            });
                                            return;
                                        }
                                        let input = RestoreSiteInput {
                                            site_name: site_name.clone(),
                                            db_backup_path: PathBuf::from(db_raw.trim()),
                                            public_files_path: non_empty(
                                                this.inputs.restore_public_files.read(cx).text(cx),
                                            )
                                            .map(PathBuf::from),
                                            private_files_path: non_empty(
                                                this.inputs.restore_private_files.read(cx).text(cx),
                                            )
                                            .map(PathBuf::from),
                                        };
                                        this.switch_active_dashboard_to_activity(cx);
                                        this.dismiss(cx);
                                        this.store.update(cx, |store, cx| {
                                            store.restore_site_action(
                                                bench_path.clone(),
                                                input,
                                                cx,
                                            );
                                        });
                                    })),
                            ),
                    );
                (title, body)
            }
            StudioModalKind::DropSite { site_name } => {
                let Some(bench_ref) = bench else {
                    return self.render_missing_bench("Drop Site", cx);
                };
                let bench_path = bench_ref.realpath.clone();
                let needs_db_password = bench_ref.manager == BenchManager::Bench
                    && FrappeStudioSettings::get_global(cx).mariadb_auth_mode
                        == MariadbAuthMode::Password
                    && !self.store.read(cx).has_saved_db_password;
                let site_name = site_name.clone();
                let backup_before_drop = self.drop_backup_before_drop;
                let confirmed =
                    self.inputs.drop_confirm.read(cx).text(cx).trim() == site_name.as_str();
                let title = format!("Drop Site: {site_name}");
                let warning_text = format!(
                    "This permanently deletes site `{site_name}` and its database. Type `{site_name}` below to confirm."
                );
                let body = v_flex()
                    .gap_2p5()
                    .when(needs_db_password, |form| {
                        form.child(
                            Banner::new()
                                .severity(Severity::Warning)
                                .wrap_content(true)
                                .child(
                                    Label::new(
                                        "MariaDB root password is not saved yet (required for legacy benches).",
                                    )
                                    .size(LabelSize::XSmall),
                                )
                                .action_slot(
                                    Button::new("drop-site-set-db", "Set DB Credentials")
                                        .style(ButtonStyle::Outlined)
                                        .size(ButtonSize::Compact)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.switch_kind(
                                                StudioModalKind::DbCredentials,
                                                window,
                                                cx,
                                            );
                                        })),
                                ),
                        )
                    })
                    .child(
                        Banner::new()
                            .severity(Severity::Warning)
                            .wrap_content(true)
                            .child(Label::new(warning_text).size(LabelSize::Small)),
                    )
                    .child(div().w_full().min_w_0().child(self.inputs.drop_confirm.clone()))
                    .child(
                        Checkbox::new(
                            "drop-backup-checkbox",
                            if backup_before_drop {
                                ToggleState::Selected
                            } else {
                                ToggleState::Unselected
                            },
                        )
                        .label("Create backup before dropping")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.drop_backup_before_drop = !this.drop_backup_before_drop;
                            cx.notify();
                        })),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .justify_end()
                            .gap_2()
                            .pt_3()
                            .border_t_1()
                            .border_color(cx.theme().colors().border_variant)
                            .child(
                                Button::new("cancel-drop-site", "Cancel")
                                    .style(ButtonStyle::Subtle)
                                    .on_click(cx.listener(|this, _, _, cx| this.dismiss(cx))),
                            )
                            .child(
                                Button::new("submit-drop-site", "Drop Site Permanently")
                                    .style(ButtonStyle::Tinted(TintColor::Error))
                                    .disabled(!confirmed)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let input = DropSiteInput {
                                            site_name: site_name.clone(),
                                            backup_before_drop: this.drop_backup_before_drop,
                                        };
                                        this.switch_active_dashboard_to_activity(cx);
                                        this.dismiss(cx);
                                        this.store.update(cx, |store, cx| {
                                            store.drop_site_action(bench_path.clone(), input, cx);
                                        });
                                    })),
                            ),
                    );
                (title, body)
            }
            StudioModalKind::CreateApp => {
                let Some(bench_ref) = bench else {
                    return self.render_missing_bench("Create Custom Frappe App", cx);
                };
                let bench_path = bench_ref.realpath.clone();
                let bench_name = bench_ref.name.clone();
                let bench_sites: Vec<String> =
                    bench_ref.sites.iter().map(|s| s.name.clone()).collect();
                let selected_target = self.create_app_target_site.clone();
                let git_repo = self.create_app_git_repo;
                let gh_workflow = self.create_app_github_workflow;
                let body = v_flex()
                    .gap_2p5()
                    .child(
                        h_flex()
                            .w_full()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(200.))
                                    .child(self.inputs.app_name.clone()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(200.))
                                    .child(self.inputs.app_title.clone()),
                            ),
                    )
                    .child(div().w_full().min_w_0().child(self.inputs.app_description.clone()))
                    .child(
                        h_flex()
                            .w_full()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(200.))
                                    .child(self.inputs.app_publisher.clone()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(200.))
                                    .child(self.inputs.app_email.clone()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(140.))
                                    .child(self.inputs.app_license.clone()),
                            ),
                    )
                    .when(!bench_sites.is_empty(), |form| {
                        form.child(
                            v_flex()
                                .w_full()
                                .min_w_0()
                                .gap_1()
                                .child(
                                    Label::new("Install on site (optional)")
                                        .size(LabelSize::XSmall)
                                        .color(Color::Muted),
                                )
                                .child(
                                    h_flex()
                                        .w_full()
                                        .flex_wrap()
                                        .gap_1()
                                        .child(
                                            Button::new("create-app-site-none", "None")
                                                .style(ButtonStyle::Outlined)
                                                .toggle_state(selected_target.is_none())
                                                .selected_style(ButtonStyle::Tinted(
                                                    TintColor::Accent,
                                                ))
                                                .size(ButtonSize::Compact)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.create_app_target_site = None;
                                                    cx.notify();
                                                })),
                                        )
                                        .children(bench_sites.into_iter().map(|site_name| {
                                            let is_selected = selected_target.as_deref()
                                                == Some(site_name.as_str());
                                            let pick_site = site_name.clone();
                                            Button::new(
                                                SharedString::from(format!(
                                                    "create-app-site-{site_name}"
                                                )),
                                                site_name,
                                            )
                                            .style(ButtonStyle::Outlined)
                                            .toggle_state(is_selected)
                                            .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                                            .size(ButtonSize::Compact)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.create_app_target_site =
                                                    Some(pick_site.clone());
                                                cx.notify();
                                            }))
                                        })),
                                ),
                        )
                    })
                    .child(
                        h_flex()
                            .w_full()
                            .flex_wrap()
                            .gap_3()
                            .child(
                                Checkbox::new(
                                    "create-app-git",
                                    if git_repo {
                                        ToggleState::Selected
                                    } else {
                                        ToggleState::Unselected
                                    },
                                )
                                .label("Initialize Git repo")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.create_app_git_repo = !this.create_app_git_repo;
                                    cx.notify();
                                })),
                            )
                            .child(
                                Checkbox::new(
                                    "create-app-ci",
                                    if gh_workflow {
                                        ToggleState::Selected
                                    } else {
                                        ToggleState::Unselected
                                    },
                                )
                                .label("Include GitHub Actions workflow")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.create_app_github_workflow =
                                        !this.create_app_github_workflow;
                                    cx.notify();
                                })),
                            ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .justify_end()
                            .gap_2()
                            .pt_3()
                            .border_t_1()
                            .border_color(cx.theme().colors().border_variant)
                            .child(
                                Button::new("cancel-create-app", "Cancel")
                                    .style(ButtonStyle::Subtle)
                                    .on_click(cx.listener(|this, _, _, cx| this.dismiss(cx))),
                            )
                            .child(
                                Button::new("submit-create-app", "Create App")
                                    .style(ButtonStyle::Tinted(TintColor::Accent))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let app_name =
                                            this.inputs.app_name.read(cx).text(cx);
                                        if let Err(error) = validate_app_name(&app_name) {
                                            this.inputs.app_name.update(cx, |field, cx| {
                                                field.set_error(Some(error.to_string()), cx);
                                            });
                                            return;
                                        }
                                        let input = CreateAppInput {
                                            app_name,
                                            app_title: this.inputs.app_title.read(cx).text(cx),
                                            app_description: this
                                                .inputs
                                                .app_description
                                                .read(cx)
                                                .text(cx),
                                            app_publisher: this
                                                .inputs
                                                .app_publisher
                                                .read(cx)
                                                .text(cx),
                                            app_email: this.inputs.app_email.read(cx).text(cx),
                                            app_license: this.inputs.app_license.read(cx).text(cx),
                                            create_git_repo: this.create_app_git_repo,
                                            create_github_workflow: this.create_app_github_workflow,
                                            target_site: this.create_app_target_site.clone(),
                                        };
                                        this.switch_active_dashboard_to_activity(cx);
                                        this.dismiss(cx);
                                        this.store.update(cx, |store, cx| {
                                            store.create_app_action(bench_path.clone(), input, cx);
                                        });
                                    })),
                            ),
                    );
                (format!("Create Custom Frappe App · {bench_name}"), body)
            }
            StudioModalKind::GetApp => {
                let Some(bench_ref) = bench else {
                    return self.render_missing_bench("Get Existing App", cx);
                };
                let bench_path = bench_ref.realpath.clone();
                let bench_name = bench_ref.name.clone();
                let default_branch = bench_ref.frappe_branch.clone();
                let body = v_flex()
                    .gap_2p5()
                    .child(
                        h_flex()
                            .w_full()
                            .flex_wrap()
                            .gap_1()
                            .children(APP_PRESETS.iter().map(|preset| {
                                let repo = preset.repo_url;
                                let branch_hint = default_branch.clone();
                                Button::new(
                                    SharedString::from(format!("preset-{}", preset.name)),
                                    preset.label,
                                )
                                .style(ButtonStyle::Outlined)
                                .size(ButtonSize::Compact)
                                .tooltip(Tooltip::text(preset.description))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.inputs.get_app_source.update(cx, |field, cx| {
                                        field.set_text(repo, window, cx);
                                    });
                                    if let Some(branch) = &branch_hint {
                                        this.inputs.get_app_branch.update(cx, |field, cx| {
                                            field.set_text(branch, window, cx);
                                        });
                                    }
                                }))
                            })),
                    )
                    .child(div().w_full().min_w_0().child(self.inputs.get_app_source.clone()))
                    .child(div().w_full().min_w_0().child(self.inputs.get_app_branch.clone()))
                    .child(
                        h_flex()
                            .w_full()
                            .justify_end()
                            .gap_2()
                            .pt_3()
                            .border_t_1()
                            .border_color(cx.theme().colors().border_variant)
                            .child(
                                Button::new("cancel-get-app", "Cancel")
                                    .style(ButtonStyle::Subtle)
                                    .on_click(cx.listener(|this, _, _, cx| this.dismiss(cx))),
                            )
                            .child(
                                Button::new("submit-get-app", "Fetch App")
                                    .style(ButtonStyle::Tinted(TintColor::Accent))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let source =
                                            this.inputs.get_app_source.read(cx).text(cx);
                                        if source.trim().is_empty() {
                                            this.inputs.get_app_source.update(cx, |field, cx| {
                                                field.set_error(
                                                    Some("Enter a Git URL or pick a preset above."),
                                                    cx,
                                                );
                                            });
                                            return;
                                        }
                                        let input = GetAppInput {
                                            source,
                                            branch: non_empty(
                                                this.inputs.get_app_branch.read(cx).text(cx),
                                            ),
                                        };
                                        this.switch_active_dashboard_to_activity(cx);
                                        this.dismiss(cx);
                                        this.store.update(cx, |store, cx| {
                                            store.get_app_action(bench_path.clone(), input, cx);
                                        });
                                    })),
                            ),
                    );
                (format!("Get Existing App · {bench_name}"), body)
            }
        }
    }

    fn render_missing_bench(
        &self,
        title: &str,
        cx: &mut Context<Self>,
    ) -> (String, gpui::Div) {
        let body = v_flex()
            .gap_3()
            .child(
                Label::new("Select or create a Frappe bench before running this action.")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .child(
                        Button::new("close-missing-bench", "Close")
                            .style(ButtonStyle::Subtle)
                            .on_click(cx.listener(|this, _, _, cx| this.dismiss(cx))),
                    ),
            );
        (title.to_string(), body)
    }
}

fn non_empty(value: String) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

impl EventEmitter<DismissEvent> for FrappeStudioModal {}

impl Focusable for FrappeStudioModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.primary_input_for_kind().read(cx).focus_handle(cx)
    }
}

impl ModalView for FrappeStudioModal {
    fn fade_out_background(&self) -> bool {
        true
    }
}

impl Render for FrappeStudioModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (title, body) = self.render_content(cx);
        v_flex()
            .id("frappe-studio-modal-card")
            .key_context("FrappeStudioModal")
            .track_focus(&self.focus_handle)
            .elevation_3(cx)
            .w(px(580.))
            .max_w(vw(0.92, window))
            .overflow_hidden()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().elevated_surface_background)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    this.dismiss(cx);
                }
            }))
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px_4()
                    .py_3()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        div().flex_1().min_w_0().child(
                            Label::new(title)
                                .size(LabelSize::Default)
                                .weight(gpui::FontWeight::SEMIBOLD)
                                .truncate(),
                        ),
                    )
                    .child(
                        div().flex_shrink_0().child(
                            Button::new("close-studio-modal", "Close")
                                .style(ButtonStyle::Subtle)
                                .size(ButtonSize::Compact)
                                .on_click(cx.listener(|this, _, _, cx| this.dismiss(cx))),
                        ),
                    ),
            )
            .child(
                div()
                    .id("frappe-studio-modal-body")
                    .w_full()
                    .min_w_0()
                    .max_h(vh(0.72, window))
                    .overflow_y_scroll()
                    .overflow_x_hidden()
                    .p_4()
                    .child(body.w_full().min_w_0()),
            )
    }
}
