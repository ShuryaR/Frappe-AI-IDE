//! A dock panel that shows the current repository's GitHub issues as a task list.
//!
//! Issues are fetched with the `gh` CLI (`gh issue list --json ...`), so the user's existing
//! `gh auth login` is reused and no tokens are handled here.

#[cfg(test)]
mod github_issues_panel_tests;
mod issues;
mod runs;

use std::{
    ffi::OsString,
    io::ErrorKind,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use agent_ui::{AgentPanel, ExternalSourcePrompt};
use anyhow::{Context as _, Result, bail, ensure};
use collections::HashMap;
use fs::Fs;
use futures::{FutureExt as _, future::BoxFuture};
use gpui::{
    Action, App, AsyncWindowContext, ClipboardItem, Context, Entity, EventEmitter, FocusHandle,
    Focusable, IntoElement, ParentElement, Pixels, PromptLevel, Render, Styled, Subscription, Task,
    WeakEntity, Window, actions, px,
};
use markdown::Markdown;
use project::Project;
use settings::{DockSide, GithubIssuesPanelAgent, RegisterSetting, Settings};
use task::{ShellKind, SpawnInTerminal, TaskId};
use ui::{
    Checkbox, IconButton, IconName, Label, LabelSize, ListItem, ToggleButtonGroup,
    ToggleButtonGroupStyle, ToggleButtonSimple, Tooltip, prelude::*,
};
use ui_input::InputField;
use util::ResultExt as _;
use workspace::{
    Workspace, WorkspaceSettings,
    dock::{DockPosition, Panel, PanelEvent},
};

use issues::{
    Issue, IssueDetail, IssueFilter, IssueQuery, IssueSource, IssueState, MAX_PROJECT_FILE_BYTES,
    PROJECT_FILE, RepoName, agent_prompt, gh_arguments, gh_detail_arguments, label_from_text,
    parse_issue_detail, parse_issues, parse_repo_override, read_limited,
};
use runs::{
    MAX_RECORD_BYTES, RUNNER_VARIABLE, RunRecord, RunStatus, RunnerLogAgentServer, log_path,
    parse_run_record, record_path, runner_arguments, runner_path, tooling_path,
};

actions!(
    github_issues_panel,
    [
        /// Toggles focus on the GitHub issues panel.
        ToggleFocus,
        /// Reloads the issue list from GitHub.
        Refresh,
    ]
);

const PANEL_KEY: &str = "GithubIssuesPanel";
/// No key may start a run by accident. Escape gives "Cancel", and so does Return in Zed's own prompt.
/// The native macOS prompt focuses the last answer that is not "Cancel", so Space presses
/// "Don't Run". No button has Return there, because gpui gives the first one Escape instead.
const RUN_PROMPT_ANSWERS: [&str; 3] = ["Cancel", "Run", "Don't Run"];
const RUN_ANSWER: usize = 1;
const RUN_RECORDS_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, RegisterSetting)]
struct GithubIssuesPanelSettings {
    dock: DockSide,
    runner: Option<String>,
    agent: GithubIssuesPanelAgent,
    no_sandbox: bool,
    tooling: Option<String>,
}

impl Settings for GithubIssuesPanelSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        // Dev builds read default.json at runtime from the checkout that contains the binary. With a
        // target directory shared between worktrees that file can be older than this setting, so
        // the default is repeated here instead of panicking at startup.
        let panel = content.github_issues_panel.as_ref();
        Self {
            dock: panel
                .and_then(|panel| panel.dock)
                .unwrap_or(DockSide::Right),
            runner: panel.and_then(|panel| panel.runner.clone()),
            agent: panel.and_then(|panel| panel.agent).unwrap_or_default(),
            no_sandbox: panel.and_then(|panel| panel.no_sandbox).unwrap_or(false),
            tooling: panel.and_then(|panel| panel.tooling.clone()),
        }
    }
}

type Fetcher<Query, Answer> =
    Arc<dyn Fn(Query) -> BoxFuture<'static, Result<Answer>> + Send + Sync>;

#[derive(Clone)]
struct GithubClient {
    list: Fetcher<IssueQuery, Vec<Issue>>,
    detail: Fetcher<IssueSource, IssueDetail>,
}

enum LoadState {
    Idle,
    Loading,
    Loaded(Vec<Issue>),
    Failed(String),
}

enum DetailState {
    Loading,
    Loaded(IssueDetail),
    Failed(String),
}

struct OpenIssue {
    source: IssueSource,
    title: String,
    state: DetailState,
    _fetch_task: Task<()>,
}

pub struct GithubIssuesPanel {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    fs: Arc<dyn Fs>,
    github: GithubClient,
    runner_from_environment: Option<OsString>,
    focus_handle: FocusHandle,
    filter: IssueFilter,
    label_input: Entity<InputField>,
    state: LoadState,
    is_active: bool,
    /// The folder that `state` and `repo_override` belong to.
    root: Option<PathBuf>,
    repo_override: Option<RepoName>,
    fetch_task: Task<()>,
    open_issue: Option<OpenIssue>,
    runs: HashMap<u64, RunRecord>,
    runs_task: Task<()>,
    /// Outcome of the last action that the user has to know about.
    notice: Option<SharedString>,
    _project_subscription: Subscription,
}

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
            workspace.toggle_panel_focus::<GithubIssuesPanel>(window, cx);
        });
    })
    .detach();
}

impl GithubIssuesPanel {
    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> Result<Entity<Self>> {
        workspace.update_in(&mut cx, |workspace, window, cx| {
            let project = workspace.project().clone();
            let github = GithubClient {
                list: Arc::new(|query| fetch_with_gh(query).boxed()),
                detail: Arc::new(|source| fetch_detail_with_gh(source).boxed()),
            };
            let runner = std::env::var_os(RUNNER_VARIABLE);
            let workspace = cx.weak_entity();
            cx.new(|cx| Self::new(workspace, project, github, runner, window, cx))
        })
    }

    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        github: GithubClient,
        runner_from_environment: Option<OsString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let project_subscription = cx.subscribe(&project, |this, _, event, cx| match event {
            project::Event::WorktreeAdded(_)
            | project::Event::WorktreeRemoved(_)
            | project::Event::WorktreeOrderChanged
            | project::Event::WorktreePathsChanged { .. } => this.project_root_may_have_changed(cx),
            _ => {}
        });
        Self {
            fs: project.read(cx).fs().clone(),
            workspace,
            project,
            github,
            runner_from_environment,
            focus_handle: cx.focus_handle(),
            filter: IssueFilter::default(),
            label_input: cx
                .new(|cx| InputField::new(window, cx, "Filter by label, then press Enter")),
            state: LoadState::Idle,
            is_active: false,
            root: None,
            repo_override: None,
            fetch_task: Task::ready(()),
            open_issue: None,
            runs: HashMap::default(),
            runs_task: Task::ready(()),
            notice: None,
            _project_subscription: project_subscription,
        }
    }

    fn project_root(&self, cx: &App) -> Option<PathBuf> {
        let worktree = self
            .project
            .read(cx)
            .visible_worktrees(cx)
            .find(|worktree| worktree.read(cx).is_local())?;
        Some(worktree.read(cx).abs_path().to_path_buf())
    }

    fn project_root_may_have_changed(&mut self, cx: &mut Context<Self>) {
        if self.project_root(cx) == self.root {
            return;
        }
        self.fetch_task = Task::ready(());
        self.state = LoadState::Idle;
        self.root = None;
        self.repo_override = None;
        self.open_issue = None;
        self.runs.clear();
        self.runs_task = Task::ready(());
        self.notice = None;
        cx.notify();
        if self.is_active {
            self.refresh(cx);
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        // Dropping the task cancels a fetch that is still running, so a slow answer for an older
        // filter or folder can never overwrite a newer state.
        self.fetch_task = Task::ready(());
        cx.notify();
        self.root = self.project_root(cx);
        let Some(root) = self.root.clone() else {
            self.repo_override = None;
            self.state = LoadState::Failed("Open a local folder to see its issues.".into());
            return;
        };
        self.state = LoadState::Loading;
        let fs = self.fs.clone();
        let fetcher = self.github.list.clone();
        let filter = self.filter.clone();
        self.fetch_task = cx.spawn(async move |this, cx| {
            let repo = cx
                .background_spawn({
                    let root = root.clone();
                    async move { load_repo_override(fs.as_ref(), &root).await }
                })
                .await;
            let shown = this.update(cx, |this, cx| {
                this.repo_override = repo.as_ref().ok().cloned().flatten();
                cx.notify();
            });
            if shown.is_err() {
                return;
            }
            let result = match repo {
                Ok(repo) => {
                    let query = IssueQuery { root, repo, filter };
                    cx.background_spawn(async move { fetcher(query).await })
                        .await
                }
                Err(error) => Err(error),
            };
            this.update(cx, |this, cx| {
                this.state = match result {
                    Ok(issues) => LoadState::Loaded(issues),
                    Err(error) => LoadState::Failed(format!("{error:#}")),
                };
                this.follow_runs(cx);
                cx.notify();
            })
            .ok();
        });
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.notice = None;
        if let Some(open_issue) = self.open_issue.take() {
            self.show_issue(open_issue.source, open_issue.title, cx);
        }
        self.refresh(cx);
    }

    fn show_issue(&mut self, source: IssueSource, title: String, cx: &mut Context<Self>) {
        self.notice = None;
        let fetch = (self.github.detail)(source.clone());
        let fetch_task = cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(fetch).await;
            this.update(cx, |this, cx| {
                if let Some(open_issue) = &mut this.open_issue {
                    open_issue.state = match result {
                        Ok(detail) => DetailState::Loaded(detail),
                        Err(error) => DetailState::Failed(format!("{error:#}")),
                    };
                    cx.notify();
                }
            })
            .ok();
        });
        // Replacing the previous issue cancels its fetch.
        self.open_issue = Some(OpenIssue {
            source,
            title,
            state: DetailState::Loading,
            _fetch_task: fetch_task,
        });
        cx.notify();
    }

    fn close_issue(&mut self, cx: &mut Context<Self>) {
        self.open_issue = None;
        self.notice = None;
        cx.notify();
    }

    /// Rereads the run records of the shown issues for as long as the panel is visible.
    fn follow_runs(&mut self, cx: &mut Context<Self>) {
        self.runs_task = Task::ready(());
        if !self.is_active {
            return;
        }
        self.runs_task = cx.spawn(async move |this, cx| {
            loop {
                let Ok(Some((fs, root, numbers))) = this.read_with(cx, |this, _| {
                    let mut numbers: Vec<u64> = match &this.state {
                        LoadState::Loaded(issues) => {
                            issues.iter().map(|issue| issue.number).collect()
                        }
                        // Keeps the known records while the list reloads.
                        _ => this.runs.keys().copied().collect(),
                    };
                    numbers.extend(this.open_issue.as_ref().map(|issue| issue.source.number));
                    Some((this.fs.clone(), this.root.clone()?, numbers))
                }) else {
                    return;
                };
                let runs = cx
                    .background_spawn(async move { load_runs(fs.as_ref(), &root, numbers).await })
                    .await;
                let updated = this.update(cx, |this, cx| {
                    if this.runs != runs {
                        this.runs = runs;
                        cx.notify();
                    }
                });
                if updated.is_err() {
                    return;
                }
                cx.background_executor().timer(RUN_RECORDS_INTERVAL).await;
            }
        });
    }

    fn run_with_agent(
        &mut self,
        source: IssueSource,
        title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.notice = None;
        cx.notify();
        let settings = GithubIssuesPanelSettings::get_global(cx);
        let runner = runner_path(
            settings.runner.as_deref(),
            self.runner_from_environment.clone(),
        );
        let agent = settings.agent;
        let no_sandbox = settings.no_sandbox;
        let tooling = if agent == GithubIssuesPanelAgent::Antigravity {
            tooling_path(settings.tooling.as_deref())
        } else {
            Ok(None)
        };
        let fs = self.fs.clone();
        let workspace = self.workspace.clone();
        // The same condition as in `ui_prompt`, whose own prompts render Markdown.
        let prompt_is_markdown = !WorkspaceSettings::get_global(cx).use_system_prompts
            || cfg!(any(target_os = "linux", target_os = "freebsd"));
        cx.spawn_in(window, async move |this, cx| {
            let run = async {
                let runner = runner?;
                ensure!(
                    fs.is_file(&runner).await,
                    "The runner does not exist: {}",
                    runner.display()
                );
                let tooling = tooling?;
                if let Some(tooling) = &tooling {
                    ensure!(
                        fs.is_file(tooling).await,
                        "The tooling server does not exist: {}",
                        tooling.display()
                    );
                }
                let root = fs.canonicalize(&source.root).await?;
                if let Some(record) = record_path(&root, source.number)
                    && fs.metadata(&record).await?.is_some()
                {
                    bail!(
                        "Issue #{} already has a run, so the runner would refuse a new one. Use \
                         the runner's `retry` command, or delete the record {} and the branch \
                         of that run.",
                        source.number,
                        record.display()
                    );
                }
                let task = runner_task(&runner, &source, agent, no_sandbox, tooling.as_deref())?;
                let answer = cx.prompt(
                    PromptLevel::Warning,
                    &format!("Run issue #{} with an agent?", source.number),
                    Some(&run_warning(
                        &task,
                        &source,
                        &title,
                        no_sandbox,
                        prompt_is_markdown,
                    )),
                    &RUN_PROMPT_ANSWERS,
                );
                if answer.await != Ok(RUN_ANSWER) {
                    return Ok(());
                }
                // Not inside an update of this panel: revealing the terminal can update the dock
                // that holds it.
                let exit = workspace.update_in(cx, |workspace, window, cx| {
                    workspace.spawn_in_terminal(task, window, cx)
                })?;
                if let (Some(log_path), Some(record_path)) = (
                    log_path(&root, source.number),
                    record_path(&root, source.number),
                ) {
                    let server = Rc::new(RunnerLogAgentServer::new(
                        source.number,
                        title.clone(),
                        log_path,
                        record_path,
                        fs.clone(),
                    ));
                    let thread_title: SharedString =
                        format!("#{} {}", source.number, title).into();
                    workspace
                        .update_in(cx, |workspace, window, cx| {
                            if let Some(agent_panel) =
                                workspace.focus_panel::<AgentPanel>(window, cx)
                            {
                                agent_panel.update(cx, |agent_panel, cx| {
                                    agent_panel.open_readonly_thread_with_server(
                                        server,
                                        Some(thread_title),
                                        window,
                                        cx,
                                    );
                                });
                            }
                        })
                        .log_err();
                }
                match exit.await {
                    Some(Err(error)) => Err(error.context("The runner did not start")),
                    // The terminal and the run record show how the run itself ended.
                    Some(Ok(_)) | None => Ok(()),
                }
            };
            if let Err(error) = run.await {
                this.update(cx, |this, cx| {
                    this.notice = Some(format!("{error:#}").into());
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    fn open_run_in_agent_panel(
        &mut self,
        source: IssueSource,
        title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.notice = None;
        cx.notify();
        let fs = self.fs.clone();
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |this, cx| {
            let open = async {
                let root = fs.canonicalize(&source.root).await?;
                let log_path = log_path(&root, source.number)
                    .context("Cannot determine runner log path for this folder.")?;
                let record_path = record_path(&root, source.number)
                    .context("Cannot determine runner record path for this folder.")?;
                let server = Rc::new(RunnerLogAgentServer::new(
                    source.number,
                    title.clone(),
                    log_path,
                    record_path,
                    fs,
                ));
                let thread_title: SharedString = format!("#{} {}", source.number, title).into();
                let opened = workspace.update_in(cx, |workspace, window, cx| {
                    let Some(agent_panel) = workspace.focus_panel::<AgentPanel>(window, cx) else {
                        return false;
                    };
                    agent_panel.update(cx, |agent_panel, cx| {
                        agent_panel.open_readonly_thread_with_server(
                            server,
                            Some(thread_title),
                            window,
                            cx,
                        );
                    });
                    true
                })?;
                ensure!(opened, "The agent panel is not available.");
                Ok(())
            };
            if let Err(error) = open.await {
                this.update(cx, |this, cx| {
                    this.notice = Some(format!("{error:#}").into());
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    fn send_to_agent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(OpenIssue {
            source,
            state: DetailState::Loaded(detail),
            ..
        }) = &self.open_issue
        else {
            return;
        };
        let marker = uuid::Uuid::new_v4().simple().to_string();
        let Some(prompt) = ExternalSourcePrompt::new(&agent_prompt(source, detail, &marker)) else {
            return;
        };
        self.notice = None;
        cx.notify();
        let workspace = self.workspace.clone();
        let this = cx.weak_entity();
        // Deferred, because focusing the agent panel deactivates this one when they share a dock.
        window.defer(cx, move |window, cx| {
            let agent_panel = workspace
                .update(cx, |workspace, cx| {
                    workspace.focus_panel::<AgentPanel>(window, cx)
                })
                .ok()
                .flatten();
            if let Some(agent_panel) = agent_panel {
                agent_panel.update(cx, |agent_panel, cx| {
                    agent_panel.new_agent_thread_with_external_source_prompt(
                        Some(prompt),
                        window,
                        cx,
                    );
                });
                return;
            }
            cx.write_to_clipboard(ClipboardItem::new_string(prompt.into_string()));
            this.update(cx, |this, cx| {
                this.notice = Some(
                    "The agent panel is not available. The prompt was copied to the clipboard."
                        .into(),
                );
                cx.notify();
            })
            .ok();
        });
    }

    fn update_filter(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut IssueFilter)) {
        let previous = self.filter.clone();
        change(&mut self.filter);
        if self.filter != previous {
            self.refresh(cx);
        }
    }

    fn render_run(
        &self,
        source: IssueSource,
        title: String,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let number = source.number;
        let run = self.runs.get(&number)?;
        let color = match run.status {
            RunStatus::Ready | RunStatus::PrOpened => Color::Success,
            RunStatus::Started => Color::Accent,
            RunStatus::NeedsReview => Color::Warning,
            RunStatus::NoChanges | RunStatus::Unknown => Color::Muted,
            RunStatus::AgentFailed
            | RunStatus::VerifyFailed
            | RunStatus::SiteFailed
            | RunStatus::ImportFailed
            | RunStatus::PushFailed
            | RunStatus::PrFailed
            | RunStatus::Error
            | RunStatus::Interrupted => Color::Error,
        };
        Some(
            h_flex()
                .flex_wrap()
                .gap_2()
                .child(
                    div()
                        .debug_selector(move || format!("github-issue-status-{number}"))
                        .child(
                            Label::new(run.status.title())
                                .size(LabelSize::Small)
                                .color(color),
                        ),
                )
                .child(
                    div()
                        .debug_selector(move || format!("github-issue-view-run-{number}"))
                        .child(
                            Button::new(("github-issue-view-run", number), "View run")
                                .label_size(LabelSize::Small)
                                .tooltip(Tooltip::text("Open run log in Agent Panel"))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_run_in_agent_panel(
                                        source.clone(),
                                        title.clone(),
                                        window,
                                        cx,
                                    )
                                })),
                        ),
                )
                .when_some(run.pull_request.clone(), |this, url| {
                    this.child(
                        div()
                            .debug_selector(move || format!("github-issue-pr-{number}"))
                            .child(
                                Button::new(("github-issue-pr", number), "Open PR")
                                    .label_size(LabelSize::Small)
                                    .tooltip(Tooltip::text(url.clone()))
                                    .on_click(move |_, _, cx| cx.open_url(&url)),
                            ),
                    )
                }),
        )
    }

    fn render_issue(
        &self,
        root: &Path,
        issue: &Issue,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let number = issue.number;
        let title = issue.title.clone();
        let source = IssueSource {
            root: root.to_path_buf(),
            repo: self.repo_override.clone(),
            number,
        };
        let labels = issue
            .labels
            .iter()
            .map(|label| label.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        div()
            .debug_selector(move || format!("github-issue-{number}"))
            .child(
                ListItem::new(("github-issue", number))
                    .on_click(cx.listener({
                        let source = source.clone();
                        let title = title.clone();
                        move |this, _, _, cx| this.show_issue(source.clone(), title.clone(), cx)
                    }))
                    .end_slot(
                        div()
                            .debug_selector(move || format!("github-issue-run-{number}"))
                            .child(
                                IconButton::new(
                                    ("github-issue-run", number),
                                    IconName::PlayOutlined,
                                )
                                .tooltip(Tooltip::text("Run with agent"))
                                .on_click(cx.listener({
                                    let source = source.clone();
                                    let title = title.clone();
                                    move |this, _, window, cx| {
                                        this.run_with_agent(
                                            source.clone(),
                                            title.clone(),
                                            window,
                                            cx,
                                        )
                                    }
                                })),
                            ),
                    )
                    .child(
                        v_flex()
                            .min_w_0()
                            .child(Label::new(format!("#{number} {}", issue.title)))
                            .when(!labels.is_empty(), |this| {
                                this.child(
                                    Label::new(labels)
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                            })
                            .children(self.render_run(source, title, cx)),
                    ),
            )
    }

    /// Issue text is shown as plain text: as Markdown it could load remote images and offer links
    /// with any scheme.
    fn render_open_issue(
        &self,
        open_issue: &OpenIssue,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let source = open_issue.source.clone();
        let title = open_issue.title.clone();
        let actions = h_flex()
            .flex_wrap()
            .gap_1()
            .child(
                div().debug_selector(|| "github-issue-back".into()).child(
                    IconButton::new("github-issue-back", IconName::ArrowLeft)
                        .tooltip(Tooltip::text("Back to the list"))
                        .on_click(cx.listener(|this, _, _, cx| this.close_issue(cx))),
                ),
            )
            .child(
                div()
                    .debug_selector(|| "github-issue-detail-run".into())
                    .child(
                        Button::new("github-issue-detail-run", "Run with agent").on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.run_with_agent(source.clone(), title.clone(), window, cx)
                            }),
                        ),
                    ),
            );
        let (actions, content) = match &open_issue.state {
            DetailState::Loading => (
                actions,
                v_flex()
                    .debug_selector(|| "github-issue-detail-loading".into())
                    .child(Label::new("Loading issue…").color(Color::Muted)),
            ),
            DetailState::Failed(error) => (
                actions,
                v_flex()
                    .debug_selector(|| "github-issue-detail-error".into())
                    .child(Label::new(error.clone()).color(Color::Error)),
            ),
            DetailState::Loaded(detail) => {
                let url = detail.url.clone();
                let text = |author: String, body: &str| {
                    v_flex()
                        .child(
                            Label::new(author)
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .child(Label::new(if body.trim().is_empty() {
                            "(no text)".to_string()
                        } else {
                            body.to_string()
                        }))
                };
                let actions = actions
                    .child(
                        div().debug_selector(|| "github-issue-send".into()).child(
                            Button::new("github-issue-send", "Send to Agent")
                                .tooltip(Tooltip::text(
                                    "Opens a thread with the agent selected in the agent panel. \
                                     Nothing is sent until you send it.",
                                ))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.send_to_agent(window, cx)
                                })),
                        ),
                    )
                    .child(
                        div()
                            .debug_selector(|| "github-issue-open-url".into())
                            .child(
                                IconButton::new("github-issue-open-url", IconName::ArrowUpRight)
                                    .tooltip(Tooltip::text("Open on GitHub"))
                                    .on_click(move |_, _, cx| cx.open_url(&url)),
                            ),
                    );
                let content = v_flex()
                    .debug_selector(|| "github-issue-detail".into())
                    .gap_3()
                    .child(text(detail.author.clone(), &detail.body))
                    .when(detail.omitted_comments > 0, |this| {
                        this.child(
                            Label::new(format!(
                                "{} older comments are not shown.",
                                detail.omitted_comments
                            ))
                            .color(Color::Muted),
                        )
                    })
                    .children(detail.comments.iter().enumerate().map(|(index, comment)| {
                        div()
                            .debug_selector(move || format!("github-issue-comment-{index}"))
                            .child(text(format!("{} commented", comment.author), &comment.body))
                    }));
                (actions, content)
            }
        };
        let number = open_issue.source.number;
        let title = match &open_issue.state {
            DetailState::Loaded(detail) => &detail.title,
            _ => &open_issue.title,
        };
        v_flex()
            .px_2()
            .pb_2()
            .gap_2()
            .child(actions)
            .child(Label::new(format!("#{number} {title}")))
            .children(self.render_run(open_issue.source.clone(), title.to_string(), cx))
            .child(content)
    }

    fn render_filters(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let state_buttons = IssueState::ALL.map(|state| {
            ToggleButtonSimple::new(
                state.title(),
                cx.listener(move |this, _, _, cx| {
                    this.update_filter(cx, |filter| filter.state = state)
                }),
            )
        });
        let selected_state = IssueState::ALL
            .iter()
            .position(|state| *state == self.filter.state)
            .unwrap_or_default();

        v_flex()
            .px_2()
            .pb_2()
            .gap_2()
            .child(
                div().debug_selector(|| "github-issues-state".into()).child(
                    ToggleButtonGroup::single_row("github-issues-state", state_buttons)
                        .style(ToggleButtonGroupStyle::Outlined)
                        .selected_index(selected_state),
                ),
            )
            .child(
                div()
                    .debug_selector(|| "github-issues-label".into())
                    .on_action(cx.listener(|this, _: &menu::Confirm, _, cx| {
                        let label = label_from_text(&this.label_input.read(cx).text(cx));
                        this.update_filter(cx, |filter| filter.label = label);
                    }))
                    .child(self.label_input.clone()),
            )
            .child(
                h_flex().child(
                    div()
                        .debug_selector(|| "github-issues-assigned-to-me".into())
                        .child(
                            Checkbox::new(
                                "github-issues-assigned-to-me",
                                self.filter.assigned_to_me.into(),
                            )
                            .label("Assigned to me")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.update_filter(cx, |filter| {
                                    filter.assigned_to_me = !filter.assigned_to_me
                                })
                            })),
                        ),
                ),
            )
    }
}

/// Reads a small file that others may control: it never follows a link, blocks on a pipe or reads
/// more than `limit` bytes.
pub(crate) async fn read_untrusted_file(
    fs: &dyn Fs,
    path: &Path,
    limit: u64,
) -> Result<Option<Vec<u8>>> {
    #[cfg(unix)]
    if !fs.is_fake() {
        return match open_regular_file(path)? {
            Some(file) => read_limited(file, limit).map(Some),
            None => Ok(None),
        };
    }
    let Some(metadata) = fs.metadata(path).await? else {
        return Ok(None);
    };
    ensure!(
        !metadata.is_symlink && !metadata.is_dir && !metadata.is_fifo,
        "it must be a regular file"
    );
    read_limited(fs.open_sync(path).await?, limit).map(Some)
}

/// Checks the open file, so swapping the path in between changes nothing. `Fs` has no way to do
/// this.
#[cfg(unix)]
pub(crate) fn open_regular_file(path: &Path) -> Result<Option<std::fs::File>> {
    use std::os::unix::fs::OpenOptionsExt as _;

    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            bail!("it must be a regular file")
        }
        Err(error) => return Err(error.into()),
    };
    ensure!(file.metadata()?.is_file(), "it must be a regular file");
    Ok(Some(file))
}

async fn load_repo_override(fs: &dyn Fs, root: &Path) -> Result<Option<RepoName>> {
    let load = async {
        let path = root.join(PROJECT_FILE);
        match read_untrusted_file(fs, &path, MAX_PROJECT_FILE_BYTES).await? {
            Some(content) => parse_repo_override(&content),
            None => Ok(None),
        }
    };
    load.await
        .with_context(|| format!("reading {PROJECT_FILE}"))
}

async fn load_runs(fs: &dyn Fs, root: &Path, numbers: Vec<u64>) -> HashMap<u64, RunRecord> {
    let mut runs = HashMap::default();
    let Ok(root) = fs.canonicalize(root).await else {
        return runs;
    };
    for number in numbers {
        let Some(path) = record_path(&root, number) else {
            continue;
        };
        let record = match read_untrusted_file(fs, &path, MAX_RECORD_BYTES).await {
            Ok(None) => continue,
            Ok(Some(content)) => parse_run_record(&content, number),
            Err(error) => Err(error),
        };
        // Also seen for a moment while the runner is writing the file.
        runs.insert(number, record.unwrap_or(RunRecord::UNREADABLE));
    }
    runs
}

fn runner_task(
    runner: &Path,
    source: &IssueSource,
    agent: GithubIssuesPanelAgent,
    no_sandbox: bool,
    tooling: Option<&Path>,
) -> Result<SpawnInTerminal> {
    let label = format!("Run issue #{} with agent", source.number);
    Ok(SpawnInTerminal {
        id: TaskId(format!("github-issue-run-{}", source.number)),
        full_label: label.clone(),
        label,
        // Zed joins `command` and `args` into an unquoted shell command line. Node takes the place
        // of the shell instead, so no shell ever reads the paths.
        command: None,
        shell: task::Shell::WithArguments {
            program: "node".to_string(),
            args: runner_arguments(runner, source, agent, no_sandbox, tooling)?,
            title_override: None,
        },
        // Not the project folder: its settings can add environment variables to terminals there,
        // and NODE_OPTIONS would run code before the runner starts.
        cwd: runner.parent().map(Path::to_path_buf),
        use_new_terminal: true,
        allow_concurrent_runs: true,
        show_summary: true,
        show_command: true,
        // A rerun would skip the confirmation.
        show_rerun: false,
        ..SpawnInTerminal::default()
    })
}

fn run_warning(
    task: &SpawnInTerminal,
    source: &IssueSource,
    title: &str,
    no_sandbox: bool,
    as_markdown: bool,
) -> String {
    // Hidden characters could reorder the text, and line breaks could fake lines of this prompt.
    let clean = |text: &str| {
        ExternalSourcePrompt::new(text)
            .map(|text| text.into_string().replace('\n', " "))
            .unwrap_or_default()
    };
    let quote = |text: &str| {
        let text = clean(text);
        ShellKind::Posix
            .try_quote(&text)
            .map(|quoted| quoted.into_owned())
            .unwrap_or(text)
    };
    let command = match &task.shell {
        task::Shell::WithArguments { program, args, .. } => std::iter::once(program)
            .chain(args)
            .map(|part| quote(part))
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    };
    let sandbox_note = if no_sandbox {
        "\nSandboxing is turned OFF (--no-sandbox): the agent runs with your full file access."
    } else {
        ""
    };
    let warning = format!(
        "Issue: \u{201c}{}\u{201d}\nRepository: {}\nFolder: {}\n\nThe agent works on its own from \
         the text of the issue and its comments, which anyone may have written. It costs money \
         and adds a branch to this repository.{sandbox_note}\n\n{command}",
        util::truncate_and_trailoff(&clean(title), 100),
        source
            .repo
            .as_ref()
            .map_or("the GitHub repository of this folder", RepoName::as_str),
        quote(&source.root.to_string_lossy()),
    );
    if as_markdown {
        Markdown::escape(&warning).into_owned()
    } else {
        warning
    }
}

async fn fetch_with_gh(query: IssueQuery) -> Result<Vec<Issue>> {
    let arguments = gh_arguments(query.repo.as_ref(), &query.filter);
    parse_issues(&run_gh(&query.root, &arguments).await?)
}

async fn fetch_detail_with_gh(source: IssueSource) -> Result<IssueDetail> {
    parse_issue_detail(&run_gh(&source.root, &gh_detail_arguments(&source)).await?)
}

/// Runs `gh` in the project root. Zed started from the Dock has a minimal PATH, so Homebrew
/// locations are tried as a fallback.
async fn run_gh(root: &Path, arguments: &[String]) -> Result<Vec<u8>> {
    for program in ["gh", "/opt/homebrew/bin/gh", "/usr/local/bin/gh"] {
        let output = util::command::new_command(program)
            .args(arguments)
            .current_dir(root)
            .kill_on_drop(true)
            .output()
            .await;
        match output {
            Ok(output) if output.status.success() => return Ok(output.stdout),
            Ok(output) => {
                bail!(
                    "gh failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                )
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("running `{program}`")),
        }
    }
    // A missing working directory is reported as "not found" too.
    ensure!(
        root.is_dir(),
        "The project folder no longer exists: {}",
        root.display()
    );
    bail!("`gh` was not found. Install the GitHub CLI and run `gh auth login`.")
}

impl EventEmitter<PanelEvent> for GithubIssuesPanel {}

impl Focusable for GithubIssuesPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for GithubIssuesPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = h_flex()
            .justify_between()
            .px_2()
            .py_1()
            .child(
                h_flex()
                    .gap_2()
                    .child(Label::new("GitHub Issues"))
                    .when_some(self.repo_override.as_ref(), |this, repo| {
                        this.child(
                            div().debug_selector(|| "github-issues-repo".into()).child(
                                Label::new(repo.as_str().to_string())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            ),
                        )
                    }),
            )
            .child(
                div()
                    .debug_selector(|| "github-issues-refresh".into())
                    .child(
                        IconButton::new("refresh-issues", IconName::RotateCw)
                            .tooltip(Tooltip::text("Refresh"))
                            .on_click(cx.listener(|this, _, _, cx| this.reload(cx))),
                    ),
            );

        let message = |selector: &'static str, text: SharedString, color: Color| {
            v_flex()
                .debug_selector(move || selector.into())
                .p_2()
                .child(Label::new(text).color(color))
        };
        let body = match &self.state {
            LoadState::Idle | LoadState::Loading => message(
                "github-issues-loading",
                "Loading issues…".into(),
                Color::Muted,
            ),
            LoadState::Failed(error) => {
                message("github-issues-error", error.clone().into(), Color::Error)
            }
            LoadState::Loaded(issues) if issues.is_empty() => message(
                "github-issues-empty",
                "No issues match the filters.".into(),
                Color::Muted,
            ),
            LoadState::Loaded(issues) => v_flex().children(self.root.as_ref().map(|root| {
                v_flex().children(
                    issues
                        .iter()
                        .map(|issue| self.render_issue(root, issue, cx)),
                )
            })),
        };
        let content = match &self.open_issue {
            Some(open_issue) => div()
                .id("github-issue-open")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .child(self.render_open_issue(open_issue, cx))
                .into_any_element(),
            None => v_flex()
                .flex_1()
                .min_h_0()
                .child(self.render_filters(cx))
                .child(
                    div()
                        .id("github-issues-body")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .child(body),
                )
                .into_any_element(),
        };

        v_flex()
            .id("github-issues-panel")
            .key_context("GithubIssuesPanel")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &Refresh, _, cx| this.reload(cx)))
            .size_full()
            .child(header)
            .when_some(self.notice.clone(), |this, notice| {
                this.child(message("github-issues-notice", notice, Color::Warning))
            })
            .child(content)
    }
}

impl Panel for GithubIssuesPanel {
    fn persistent_name() -> &'static str {
        "GitHub Issues"
    }

    fn panel_key() -> &'static str {
        PANEL_KEY
    }

    fn position(&self, _window: &Window, cx: &App) -> DockPosition {
        match GithubIssuesPanelSettings::get_global(cx).dock {
            DockSide::Left => DockPosition::Left,
            DockSide::Right => DockPosition::Right,
        }
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        matches!(position, DockPosition::Left | DockPosition::Right)
    }

    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        settings::update_settings_file(self.fs.clone(), cx, move |settings, _| {
            let dock = match position {
                DockPosition::Left | DockPosition::Bottom => DockSide::Left,
                DockPosition::Right => DockSide::Right,
            };
            settings.github_issues_panel.get_or_insert_default().dock = Some(dock);
        });
    }

    fn default_size(&self, _window: &Window, _cx: &App) -> Pixels {
        px(320.)
    }

    fn icon(&self, _window: &Window, _cx: &App) -> Option<IconName> {
        Some(IconName::ListTodo)
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
        Some("GitHub Issues")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn set_active(&mut self, active: bool, _window: &mut Window, cx: &mut Context<Self>) {
        self.is_active = active;
        // Load lazily the first time the panel is shown (and retry after a failure), so nothing
        // runs while the workspace is still starting up.
        if active && matches!(self.state, LoadState::Idle | LoadState::Failed(_)) {
            self.refresh(cx);
        }
        self.follow_runs(cx);
    }

    fn activation_priority(&self) -> u32 {
        8
    }
}
