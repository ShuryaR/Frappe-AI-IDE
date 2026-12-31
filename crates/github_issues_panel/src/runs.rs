//! Pure data for agent runs: how to start the runner and how to read the records it leaves.

use std::{
    any::Any,
    ffi::OsString,
    io::{Read as _, Seek as _, SeekFrom},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use acp_thread::{AcpThread, AgentConnection};
use action_log::ActionLog;
use agent_client_protocol::{schema::ProtocolVersion, v1::schema as acp_v1, v2::schema as acp_v2};
use agent_servers::{AgentServer, AgentServerDelegate};
use anyhow::{Context as _, Result, anyhow, ensure};
use fs::Fs;
use gpui::{App, AppContext as _, Entity, SharedString, Task};
use project::{AgentId, Project};
use serde::Deserialize;
use settings::GithubIssuesPanelAgent;
use ui::IconName;
use util::{ResultExt as _, path_list::PathList};

use crate::issues::{IssueSource, RepoName};

pub(crate) const RUNNER_VARIABLE: &str = "FRAPPE_RUNNER";
pub(crate) const MAX_RECORD_BYTES: u64 = 1024 * 1024;
const MAX_LOG_BYTES: u64 = 64 * 1024 * 1024;
const MAX_LOG_CHUNK_BYTES: usize = 256 * 1024;
const MAX_LOG_LINE_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const LOG_POLL_INTERVAL: Duration = Duration::from_millis(300);
const LOG_STARTUP_POLL_LIMIT: usize = 200; // ~60s waiting for the runner to create files

/// The runner comes from the user's own settings or environment. A relative path is refused,
/// because it could end up naming a file of the opened repository.
pub(crate) fn runner_path(setting: Option<&str>, environment: Option<OsString>) -> Result<PathBuf> {
    let path = setting
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            environment
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
        })
        .with_context(|| {
            format!(
                "Set `github_issues_panel.runner` in your user settings, or {RUNNER_VARIABLE}, \
                 to the absolute path of frappe-runner.js."
            )
        })?;
    ensure!(
        path.is_absolute(),
        "The runner path must be absolute: {}",
        path.display()
    );
    Ok(path)
}

pub(crate) fn tooling_path(setting: Option<&str>) -> Result<Option<PathBuf>> {
    let Some(path) = setting.filter(|path| !path.is_empty()).map(PathBuf::from) else {
        return Ok(None);
    };
    ensure!(
        path.is_absolute(),
        "The tooling path must be absolute: {}",
        path.display()
    );
    Ok(Some(path))
}

pub(crate) fn runner_arguments(
    runner: &Path,
    source: &IssueSource,
    agent: GithubIssuesPanelAgent,
    no_sandbox: bool,
    tooling: Option<&Path>,
) -> Result<Vec<String>> {
    let text = |path: &Path| {
        path.to_str()
            .map(str::to_string)
            .with_context(|| format!("The path is not valid UTF-8: {}", path.display()))
    };
    let mut arguments = vec![
        text(runner)?,
        "run".to_string(),
        source.number.to_string(),
        "--repo-dir".to_string(),
        text(&source.root)?,
    ];
    // Without this the runner would load the issue with this number from another repository.
    if let Some(repo) = &source.repo {
        arguments.extend(["--repo".to_string(), repo.as_str().to_string()]);
    }
    if agent == GithubIssuesPanelAgent::Antigravity {
        arguments.extend(["--agent".to_string(), "antigravity".to_string()]);
        if let Some(tooling) = tooling {
            arguments.extend(["--tooling".to_string(), text(tooling)?]);
        }
    }
    if no_sandbox {
        arguments.push("--no-sandbox".to_string());
    }
    Ok(arguments)
}

/// Where the runner keeps the record of a run by default. It resolves links in the project path
/// first, so `root` must already be canonical.
pub(crate) fn record_path(root: &Path, number: u64) -> Option<PathBuf> {
    let mut file_name = root.file_name()?.to_os_string();
    file_name.push(format!("-issue-{number}.json"));
    Some(root.parent()?.join(".frappe-runs").join(file_name))
}

/// Where the runner streams raw agent output for a run by default.
pub(crate) fn log_path(root: &Path, number: u64) -> Option<PathBuf> {
    let mut file_name = root.file_name()?.to_os_string();
    file_name.push(format!("-issue-{number}.log"));
    Some(root.parent()?.join(".frappe-runs").join(file_name))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RunStatus {
    Started,
    Ready,
    NeedsReview,
    PrOpened,
    NoChanges,
    AgentFailed,
    VerifyFailed,
    SiteFailed,
    ImportFailed,
    PushFailed,
    PrFailed,
    Error,
    Interrupted,
    #[serde(other)]
    Unknown,
}

impl RunStatus {
    pub fn title(self) -> &'static str {
        match self {
            Self::Started => "Run started",
            Self::Ready => "Branch ready",
            Self::NeedsReview => "Needs review",
            Self::PrOpened => "Draft PR opened",
            Self::NoChanges => "No changes",
            Self::AgentFailed => "Agent failed",
            Self::VerifyFailed => "Verify failed",
            Self::SiteFailed => "Site test failed",
            Self::ImportFailed => "Import failed",
            Self::PushFailed => "Push failed",
            Self::PrFailed => "PR failed",
            Self::Error => "Run failed",
            Self::Interrupted => "Run interrupted",
            Self::Unknown => "Run record not readable",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RunRecord {
    pub status: RunStatus,
    pub pull_request: Option<String>,
}

impl RunRecord {
    pub const UNREADABLE: Self = Self {
        status: RunStatus::Unknown,
        pull_request: None,
    };
}

/// Only the status and the PR link are used. Everything else in a record, including its error
/// text, can come from the issue or the agent.
pub(crate) fn parse_run_record(content: &[u8], number: u64) -> Result<RunRecord> {
    #[derive(Deserialize)]
    struct Record {
        issue: u64,
        status: RunStatus,
        pr: Option<String>,
    }

    let record: Record = serde_json::from_slice(content)?;
    ensure!(record.issue == number, "the record is for another issue");
    Ok(RunRecord {
        status: record.status,
        pull_request: record.pr.filter(|url| is_pull_request_url(url)),
    })
}

fn is_pull_request_url(url: &str) -> bool {
    let Some(path) = url.strip_prefix("https://github.com/") else {
        return false;
    };
    let Some((repo, number)) = path.split_once("/pull/") else {
        return false;
    };
    RepoName::parse(repo).is_ok()
        && !number.is_empty()
        && number.chars().all(|character| character.is_ascii_digit())
}

#[derive(Debug)]
pub(crate) enum LogEvent {
    SessionUpdate(acp_v1::SessionUpdate),
    AssistantText(String),
    AgentError(String),
}

pub(crate) fn parse_log_line(line: &str) -> Option<LogEvent> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    let object = value.as_object()?;
    if object.get("method").and_then(serde_json::Value::as_str) == Some("session/update") {
        let update = object
            .get("params")
            .and_then(|params| params.get("update"))?;
        let parsed: acp_v1::SessionUpdate = serde_json::from_value(update.clone()).ok()?;
        return Some(LogEvent::SessionUpdate(parsed));
    }
    if object.get("type").and_then(serde_json::Value::as_str) == Some("result") {
        let text = object.get("result").and_then(serde_json::Value::as_str)?;
        if !text.trim().is_empty() {
            return Some(LogEvent::AssistantText(text.to_string()));
        }
        return None;
    }
    if let Some(message) = object
        .get("error")
        .and_then(|error| error.get("message"))
        .and_then(serde_json::Value::as_str)
        && !message.trim().is_empty()
    {
        return Some(LogEvent::AgentError(
            util::truncate_and_trailoff(message, 500).to_string(),
        ));
    }
    None
}

async fn read_log_chunk(fs: &dyn Fs, path: &Path, offset: u64) -> Result<Option<Vec<u8>>> {
    if offset >= MAX_LOG_BYTES {
        return Ok(Some(Vec::new()));
    }
    #[cfg(unix)]
    if !fs.is_fake() {
        let Some(mut file) = crate::open_regular_file(path)? else {
            return Ok(None);
        };
        let remaining = (MAX_LOG_BYTES - offset).min(MAX_LOG_CHUNK_BYTES as u64);
        file.seek(SeekFrom::Start(offset))?;
        let mut buffer = Vec::new();
        file.take(remaining).read_to_end(&mut buffer)?;
        return Ok(Some(buffer));
    }
    let Some(metadata) = fs.metadata(path).await? else {
        return Ok(None);
    };
    ensure!(
        !metadata.is_symlink && !metadata.is_dir && !metadata.is_fifo,
        "it must be a regular file"
    );
    let reader = fs.open_sync(path).await?;
    let mut all_bytes = Vec::new();
    reader.take(MAX_LOG_BYTES).read_to_end(&mut all_bytes)?;
    let start = usize::try_from(offset).unwrap_or(all_bytes.len());
    let slice = all_bytes.get(start..).unwrap_or(&[]);
    let end = slice.len().min(MAX_LOG_CHUNK_BYTES);
    Ok(Some(slice[..end].to_vec()))
}

fn completion_notice(record: &RunRecord) -> acp_v2::Notice {
    let severity = match record.status {
        RunStatus::Ready | RunStatus::PrOpened => acp_v2::NoticeSeverity::Info,
        RunStatus::NeedsReview | RunStatus::NoChanges | RunStatus::Started => {
            acp_v2::NoticeSeverity::Warning
        }
        RunStatus::AgentFailed
        | RunStatus::VerifyFailed
        | RunStatus::SiteFailed
        | RunStatus::ImportFailed
        | RunStatus::PushFailed
        | RunStatus::PrFailed
        | RunStatus::Error
        | RunStatus::Interrupted
        | RunStatus::Unknown => acp_v2::NoticeSeverity::Error,
    };
    let mut notice = acp_v2::Notice::new(severity, record.status.title());
    if let Some(pull_request) = &record.pull_request {
        notice = notice.description(format!("Pull request: {pull_request}"));
    }
    notice
}

/// Read-only `AgentServer` that tails a `frappe-runner.js` run log into a native `AcpThread`.
pub(crate) struct RunnerLogAgentServer {
    number: u64,
    title: String,
    log_path: PathBuf,
    record_path: PathBuf,
    fs: Arc<dyn Fs>,
}

impl RunnerLogAgentServer {
    pub(crate) fn new(
        number: u64,
        title: String,
        log_path: PathBuf,
        record_path: PathBuf,
        fs: Arc<dyn Fs>,
    ) -> Self {
        Self {
            number,
            title,
            log_path,
            record_path,
            fs,
        }
    }
}

impl AgentServer for RunnerLogAgentServer {
    fn logo(&self) -> IconName {
        IconName::ListTodo
    }

    fn agent_id(&self) -> AgentId {
        AgentId::new(format!("frappe-runner-issue-{}", self.number))
    }

    fn connect(
        &self,
        _delegate: AgentServerDelegate,
        _project: Entity<Project>,
        _cx: &mut App,
    ) -> Task<Result<Rc<dyn AgentConnection>>> {
        Task::ready(Ok(Rc::new(RunnerLogConnection {
            agent_id: self.agent_id(),
            number: self.number,
            title: self.title.clone(),
            log_path: self.log_path.clone(),
            record_path: self.record_path.clone(),
            fs: self.fs.clone(),
        })))
    }

    fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
        self
    }
}

struct RunnerLogConnection {
    agent_id: AgentId,
    number: u64,
    title: String,
    log_path: PathBuf,
    record_path: PathBuf,
    fs: Arc<dyn Fs>,
}

impl AgentConnection for RunnerLogConnection {
    fn agent_id(&self) -> AgentId {
        self.agent_id.clone()
    }

    fn agent_display_name(&self) -> Option<&str> {
        Some("Issue Runner")
    }

    fn protocol_version(&self) -> Option<ProtocolVersion> {
        Some(ProtocolVersion::V1)
    }

    fn telemetry_id(&self) -> SharedString {
        "frappe-runner".into()
    }

    fn new_session(
        self: Rc<Self>,
        project: Entity<Project>,
        work_dirs: PathList,
        cx: &mut App,
    ) -> Task<Result<Entity<AcpThread>>> {
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let session_id = acp_v2::SessionId::new(format!(
            "frappe-runner-issue-{}-{}",
            self.number,
            uuid::Uuid::new_v4().simple()
        ));
        let title: SharedString = format!("#{} {}", self.number, self.title).into();
        let prompt_capabilities_rx = watch::Receiver::constant(acp_v2::PromptCapabilities::new());
        let number = self.number;
        let log_path = self.log_path.clone();
        let record_path = self.record_path.clone();
        let fs = self.fs.clone();

        let thread = cx.new(|cx| {
            let mut thread = AcpThread::new(
                None,
                Some(title),
                Some(work_dirs),
                self.clone(),
                project,
                action_log,
                session_id,
                prompt_capabilities_rx,
                cx,
            );
            thread.push_notice(
                acp_v2::Notice::new(
                    acp_v2::NoticeSeverity::Info,
                    format!("Issue #{number} autonomous run"),
                )
                .description(
                    "Streaming output from the runner log (read-only). Closing this panel does \
                     not stop the run.",
                ),
                cx,
            );
            thread
        });

        let weak_thread = thread.downgrade();
        cx.spawn(async move |cx| {
            let mut offset: u64 = 0;
            let mut pending = String::new();
            let mut seen_any_file = false;
            let mut idle_startup_polls = 0usize;

            loop {
                let mut saw_new_bytes = false;
                let chunk = cx
                    .background_spawn({
                        let fs = fs.clone();
                        let log_path = log_path.clone();
                        async move { read_log_chunk(fs.as_ref(), &log_path, offset).await }
                    })
                    .await;

                let mut events = Vec::new();
                match chunk {
                    Ok(Some(bytes)) => {
                        seen_any_file = true;
                        if !bytes.is_empty() {
                            saw_new_bytes = true;
                            offset = offset.saturating_add(bytes.len() as u64);
                            pending.push_str(&String::from_utf8_lossy(&bytes));
                            while let Some(newline) = pending.find('\n') {
                                let line = pending[..newline].to_string();
                                pending.drain(..=newline);
                                if let Some(event) = parse_log_line(&line) {
                                    events.push(event);
                                }
                            }
                            if pending.len() > MAX_LOG_LINE_BYTES {
                                pending.clear();
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        weak_thread
                            .update(cx, |thread, cx| {
                                thread.push_notice(
                                    acp_v2::Notice::new(
                                        acp_v2::NoticeSeverity::Error,
                                        "Could not read runner log",
                                    )
                                    .description(format!("{error:#}")),
                                    cx,
                                );
                            })
                            .log_err();
                        return;
                    }
                }

                let record = cx
                    .background_spawn({
                        let fs = fs.clone();
                        let record_path = record_path.clone();
                        async move {
                            match crate::read_untrusted_file(
                                fs.as_ref(),
                                &record_path,
                                MAX_RECORD_BYTES,
                            )
                            .await
                            {
                                Ok(Some(content)) => {
                                    Some(parse_run_record(&content, number).unwrap_or(RunRecord::UNREADABLE))
                                }
                                Ok(None) => None,
                                Err(_) => Some(RunRecord::UNREADABLE),
                            }
                        }
                    })
                    .await;

                if record.is_some() {
                    seen_any_file = true;
                }

                let finished_record = record
                    .as_ref()
                    .filter(|record| record.status != RunStatus::Started && !saw_new_bytes)
                    .cloned();

                if finished_record.is_some() && !pending.is_empty() {
                    let trailing = std::mem::take(&mut pending);
                    if let Some(event) = parse_log_line(&trailing) {
                        events.push(event);
                    }
                }

                // Apply each event in its own `update` call so GPUI flushes
                // `AcpThreadEvent::NewEntry` after each entry before another is appended.
                for event in events {
                    let applied = weak_thread.update(cx, |thread, cx| match event {
                        LogEvent::SessionUpdate(update) => {
                            if let Err(error) = thread.handle_session_update(update, cx) {
                                log::debug!("skipping runner ACP update: {error}");
                            }
                        }
                        LogEvent::AssistantText(text) => {
                            if let Err(error) = thread.handle_session_update(
                                acp_v1::SessionUpdate::AgentMessageChunk(
                                    acp_v1::ContentChunk::new(text.into()),
                                ),
                                cx,
                            ) {
                                log::debug!("skipping runner result text: {error}");
                            }
                        }
                        LogEvent::AgentError(message) => {
                            thread.push_notice(
                                acp_v2::Notice::new(acp_v2::NoticeSeverity::Error, "Agent error")
                                    .description(message),
                                cx,
                            );
                        }
                    });
                    if applied.is_err() {
                        return;
                    }
                }

                if let Some(record) = &finished_record {
                    weak_thread
                        .update(cx, |thread, cx| {
                            thread.push_notice(completion_notice(record), cx);
                        })
                        .log_err();
                    return;
                }

                if weak_thread.upgrade().is_none() {
                    return;
                }

                if !seen_any_file {
                    idle_startup_polls += 1;
                    if idle_startup_polls >= LOG_STARTUP_POLL_LIMIT {
                        weak_thread
                            .update(cx, |thread, cx| {
                                thread.push_notice(
                                    acp_v2::Notice::new(
                                        acp_v2::NoticeSeverity::Warning,
                                        "Runner log did not appear",
                                    )
                                    .description(format!(
                                        "Expected log at {}",
                                        log_path.display()
                                    )),
                                    cx,
                                );
                            })
                            .log_err();
                        return;
                    }
                }

                if !saw_new_bytes {
                    cx.background_executor().timer(LOG_POLL_INTERVAL).await;
                }
            }
        })
        .detach();

        Task::ready(Ok(thread))
    }

    fn auth_methods(&self) -> &[acp_v2::AuthMethod] {
        &[]
    }

    fn authenticate(&self, _method: acp_v2::AuthMethodId, _cx: &mut App) -> Task<Result<()>> {
        Task::ready(Ok(()))
    }

    fn validate_prompt_content(&self, _content: &[acp_v2::ContentBlock]) -> Result<()> {
        Err(anyhow!(
            "This is a read-only view of an autonomous issue run."
        ))
    }

    fn prompt(
        &self,
        _params: acp_v2::PromptRequest,
        _cx: &mut App,
    ) -> Task<Result<acp_v1::PromptResponse>> {
        Task::ready(Err(anyhow!(
            "This is a read-only view of an autonomous issue run."
        )))
    }

    fn cancel(&self, _session_id: &acp_v2::SessionId, _cx: &mut App) -> Result<()> {
        Ok(())
    }

    fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runner_comes_from_the_setting_and_then_the_environment() -> Result<()> {
        let environment = || Some(OsString::from("/env/runner.js"));
        assert_eq!(
            runner_path(Some("/setting/runner.js"), environment())?,
            Path::new("/setting/runner.js")
        );
        for unset in [None, Some("")] {
            assert_eq!(
                runner_path(unset, environment())?,
                Path::new("/env/runner.js")
            );
        }
        assert!(runner_path(None, None).is_err());
        assert!(runner_path(None, Some(OsString::new())).is_err());
        assert!(runner_path(Some("runner.js"), environment()).is_err());
        assert!(runner_path(None, Some("./runner.js".into())).is_err());
        Ok(())
    }

    #[test]
    fn runner_gets_the_issue_the_folder_and_the_repo() -> Result<()> {
        let mut source = IssueSource {
            root: "/work/my $(app)".into(),
            repo: None,
            number: 42,
        };
        let runner = Path::new("/tools/runner.js");
        let expected = [
            "/tools/runner.js",
            "run",
            "42",
            "--repo-dir",
            "/work/my $(app)",
        ];
        assert_eq!(
            runner_arguments(
                runner,
                &source,
                GithubIssuesPanelAgent::Claude,
                false,
                None,
            )?,
            expected
        );

        source.repo = Some(RepoName::parse("frappe/hrms")?);
        let arguments = runner_arguments(
            runner,
            &source,
            GithubIssuesPanelAgent::Claude,
            false,
            Some(Path::new("/tools/server.js")),
        )?;
        assert_eq!(arguments[..5], expected);
        assert_eq!(arguments[5..], ["--repo", "frappe/hrms"]);

        let arguments = runner_arguments(
            runner,
            &source,
            GithubIssuesPanelAgent::Antigravity,
            true,
            Some(Path::new("/tools/server.js")),
        )?;
        assert_eq!(arguments[..5], expected);
        assert_eq!(
            arguments[5..],
            [
                "--repo",
                "frappe/hrms",
                "--agent",
                "antigravity",
                "--tooling",
                "/tools/server.js",
                "--no-sandbox",
            ]
        );
        assert_eq!(tooling_path(None)?, None);
        assert_eq!(tooling_path(Some(""))?, None);
        assert_eq!(
            tooling_path(Some("/tools/server.js"))?.as_deref(),
            Some(Path::new("/tools/server.js"))
        );
        assert!(tooling_path(Some("server.js")).is_err());
        Ok(())
    }

    #[test]
    fn record_is_next_to_the_project() {
        assert_eq!(
            record_path(Path::new("/work/my.app"), 7).as_deref(),
            Some(Path::new("/work/.frappe-runs/my.app-issue-7.json"))
        );
        assert_eq!(
            log_path(Path::new("/work/my.app"), 7).as_deref(),
            Some(Path::new("/work/.frappe-runs/my.app-issue-7.log"))
        );
        assert_eq!(record_path(Path::new("/"), 7), None);
        assert_eq!(log_path(Path::new("/"), 7), None);
    }

    #[test]
    fn log_lines_parse_acp_updates_claude_results_and_errors() {
        let chunk = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Working on it"}}}}"#;
        assert!(matches!(
            parse_log_line(chunk),
            Some(LogEvent::SessionUpdate(
                acp_v1::SessionUpdate::AgentMessageChunk(_)
            ))
        ));

        let claude = r#"{"type":"result","result":"Done fixing #7","total_cost_usd":0.12}"#;
        assert!(matches!(
            parse_log_line(claude),
            Some(LogEvent::AssistantText(ref text)) if text == "Done fixing #7"
        ));

        let err = r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32000,"message":"auth failed"}}"#;
        assert!(matches!(
            parse_log_line(err),
            Some(LogEvent::AgentError(ref message)) if message == "auth failed"
        ));

        for ignored in [
            "",
            "not json at all",
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
            r#"{"type":"result","result":"   "}"#,
        ] {
            assert!(parse_log_line(ignored).is_none(), "{ignored:?}");
        }
    }

    #[test]
    fn every_runner_status_is_known() -> Result<()> {
        for status in [
            "started",
            "ready",
            "needs_review",
            "pr_opened",
            "no_changes",
            "agent_failed",
            "verify_failed",
            "site_failed",
            "import_failed",
            "push_failed",
            "pr_failed",
            "error",
            "interrupted",
        ] {
            let record = parse_run_record(
                format!(r#"{{"issue": 7, "status": "{status}", "title": "x"}}"#).as_bytes(),
                7,
            )?;
            assert_ne!(record.status, RunStatus::Unknown, "{status}");
        }
        let record = parse_run_record(br#"{"issue": 7, "status": "Run this now"}"#, 7)?;
        assert_eq!(record, RunRecord::UNREADABLE);
        Ok(())
    }

    #[test]
    fn records_of_another_issue_and_broken_records_are_refused() {
        for invalid in [
            &br#"{"issue": 8, "status": "ready"}"#[..],
            br#"{"status": "ready"}"#,
            br#"{"issue": 7"#,
            b"",
        ] {
            assert!(parse_run_record(invalid, 7).is_err());
        }
    }

    #[test]
    fn only_github_pull_request_links_are_kept() -> Result<()> {
        let link = |url: &str| -> Result<Option<String>> {
            let record = serde_json::json!({"issue": 7, "status": "pr_opened", "pr": url});
            Ok(parse_run_record(record.to_string().as_bytes(), 7)?.pull_request)
        };
        let valid = "https://github.com/frappe/hrms/pull/12";
        assert_eq!(link(valid)?.as_deref(), Some(valid));
        for invalid in [
            "",
            "http://github.com/frappe/hrms/pull/12",
            "https://github.com.evil.example/frappe/hrms/pull/12",
            "https://github.com@evil.example/frappe/hrms/pull/12",
            "https://evil.example/https://github.com/frappe/hrms/pull/12",
            "https://github.com/frappe/hrms/pull/",
            "https://github.com/frappe/hrms/pull/12/../../settings",
            "https://github.com/frappe/hrms/pull/12?x=1",
            "https://github.com/login/oauth/authorize",
            "https://github.com/../hrms/pull/12",
            "file:///Applications/Calculator.app",
            "zed://agent?prompt=x",
            "a pull request already exists:\nhttps://github.com/frappe/hrms/pull/12",
        ] {
            assert_eq!(link(invalid)?, None, "{invalid:?}");
        }
        Ok(())
    }
}
