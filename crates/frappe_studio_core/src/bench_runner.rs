use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;

use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};

use crate::bench_discovery::{inspect_bench, parse_procfile};
use crate::pilot::{locate_pilot, pilot_command_target, read_pilot_bench_pid};
use crate::port_allocator::{allocate_free_port_block, apply_port_block_to_bench, default_is_port_free};
use crate::process_registry::{is_process_alive, stop_process_group};
use crate::runtime_resolver::{resolve_new_bench_runtime, which_binary};
use crate::secret_scrubber::scrub_secrets;
use crate::types::{
    BenchInfo, BenchManager, BenchRunMode, BenchSource, CreateBenchInput, SiteAppsResult,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

pub fn bench_command_env(node_bin_dir: Option<&Path>) -> Vec<(String, OsString)> {
    let mut path_entries: Vec<PathBuf> = Vec::new();
    if let Some(dir) = node_bin_dir {
        path_entries.push(dir.to_path_buf());
    }
    if let Some(existing) = std::env::var_os("PATH") {
        path_entries.extend(std::env::split_paths(&existing));
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for extra in [
            home.join("pilot/bin"),
            home.join(".local/bin"),
            home.join(".cargo/bin"),
            home.join(".local/share/fnm"),
        ] {
            if extra.is_dir() && !path_entries.contains(&extra) {
                path_entries.push(extra);
            }
        }
    }

    let joined_path = std::env::join_paths(&path_entries)
        .unwrap_or_else(|_| std::env::var_os("PATH").unwrap_or_default());

    vec![
        ("FRAPPE_DOCKER_BUILD".into(), OsString::from("1")),
        ("PYTHONUNBUFFERED".into(), OsString::from("1")),
        ("PATH".into(), joined_path),
    ]
}

pub fn run_command_streaming(
    program: &str,
    args: &[String],
    cwd: &Path,
    node_bin_dir: Option<&Path>,
    secrets: &[&str],
    stdin_data: Option<&str>,
    on_line: &mut dyn FnMut(&str),
) -> Result<CommandOutput> {
    let resolved_program = if Path::new(program).is_absolute() {
        PathBuf::from(program)
    } else {
        which_binary(program).unwrap_or_else(|| PathBuf::from(program))
    };

    let mut command = Command::new(&resolved_program);
    command
        .args(args)
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if stdin_data.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }

    for (key, value) in bench_command_env(node_bin_dir) {
        command.env(key, value);
    }

    let mut child = command.spawn().with_context(|| {
        format!(
            "spawning `{}` in {}",
            resolved_program.display(),
            cwd.display()
        )
    })?;

    if let Some(payload) = stdin_data {
        if let Some(mut stdin_pipe) = child.stdin.take() {
            stdin_pipe.write_all(payload.as_bytes())?;
        }
    }

    let (sender, receiver) = mpsc::channel::<(bool, String)>();
    let stdout_handle = child.stdout.take().map(|stdout| {
        let sender = sender.clone();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                if sender.send((false, line)).is_err() {
                    break;
                }
            }
        })
    });
    let stderr_handle = child.stderr.take().map(|stderr| {
        let sender = sender.clone();
        std::thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                if sender.send((true, line)).is_err() {
                    break;
                }
            }
        })
    });
    drop(sender);

    let mut stdout_lines = Vec::new();
    let mut stderr_lines = Vec::new();
    for (is_stderr, raw_line) in receiver {
        let safe_line = scrub_secrets(&raw_line, secrets);
        on_line(&safe_line);
        if is_stderr {
            stderr_lines.push(safe_line);
        } else {
            stdout_lines.push(safe_line);
        }
    }

    if let Some(handle) = stdout_handle {
        if handle.join().is_err() {
            bail!("stdout reader thread panicked");
        }
    }
    if let Some(handle) = stderr_handle {
        if handle.join().is_err() {
            bail!("stderr reader thread panicked");
        }
    }

    let status = child.wait().context("waiting for child process")?;
    let exit_code = status.code().unwrap_or(-1);

    Ok(CommandOutput {
        stdout: stdout_lines.join("\n"),
        stderr: stderr_lines.join("\n"),
        exit_code,
    })
}

pub fn run_bench_command(
    bench_path: &Path,
    args: &[String],
    node_bin_dir: Option<&Path>,
    secrets: &[&str],
    on_line: &mut dyn FnMut(&str),
) -> Result<CommandOutput> {
    let output = run_command_streaming(
        "bench",
        args,
        bench_path,
        node_bin_dir,
        secrets,
        None,
        on_line,
    )?;
    if output.exit_code != 0 {
        let tail = if !output.stderr.trim().is_empty() {
            output.stderr.trim().to_string()
        } else {
            output.stdout.trim().to_string()
        };
        let scrubbed_args = scrub_secrets(&args.join(" "), secrets);
        bail!(
            "`bench {scrubbed_args}` exited with status {}: {tail}",
            output.exit_code
        );
    }
    Ok(output)
}

pub fn run_pilot_command(
    bench: &BenchInfo,
    assume_yes: bool,
    args: &[String],
    node_bin_dir: Option<&Path>,
    secrets: &[&str],
    on_line: &mut dyn FnMut(&str),
) -> Result<CommandOutput> {
    let (program, mut full_args, cwd) = pilot_command_target(bench, assume_yes);
    full_args.extend(args.iter().cloned());

    let output = run_command_streaming(
        &program,
        &full_args,
        &cwd,
        node_bin_dir,
        secrets,
        None,
        on_line,
    )?;
    if output.exit_code != 0 {
        let tail = if !output.stderr.trim().is_empty() {
            output.stderr.trim().to_string()
        } else {
            output.stdout.trim().to_string()
        };
        let scrubbed_args = scrub_secrets(&full_args.join(" "), secrets);
        bail!(
            "`pilot {scrubbed_args}` exited with status {}: {tail}",
            output.exit_code
        );
    }
    Ok(output)
}

pub fn run_frappe_cli_command(
    bench: &BenchInfo,
    args: &[String],
    node_bin_dir: Option<&Path>,
    secrets: &[&str],
    on_line: &mut dyn FnMut(&str),
) -> Result<CommandOutput> {
    match bench.manager {
        BenchManager::Pilot => {
            let mut pilot_args = Vec::with_capacity(args.len() + 1);
            pilot_args.push("frappe".to_string());
            pilot_args.extend(args.iter().cloned());
            run_pilot_command(bench, false, &pilot_args, node_bin_dir, secrets, on_line)
        }
        BenchManager::Bench => {
            run_bench_command(&bench.path, args, node_bin_dir, secrets, on_line)
        }
    }
}

pub fn build_bench_assets(
    bench: &BenchInfo,
    node_bin_dir: Option<&Path>,
    on_line: &mut dyn FnMut(&str),
) -> Result<()> {
    match bench.manager {
        BenchManager::Pilot => {
            run_pilot_command(
                bench,
                false,
                &["build".to_string()],
                node_bin_dir,
                &[],
                on_line,
            )?;
        }
        BenchManager::Bench => {
            run_bench_command(
                &bench.path,
                &["build".to_string()],
                node_bin_dir,
                &[],
                on_line,
            )?;
        }
    }
    Ok(())
}

pub fn init_pilot_bench(
    bench: &BenchInfo,
    skip_frontend: bool,
    on_line: &mut dyn FnMut(&str),
) -> Result<()> {
    ensure!(
        bench.manager == BenchManager::Pilot,
        "Only Frappe Pilot benches support `pilot init`."
    );
    let mut args = vec!["init".to_string()];
    if skip_frontend {
        args.push("--skip-frontend".to_string());
    }
    run_pilot_command(bench, false, &args, None, &[], on_line)?;
    Ok(())
}

pub fn site_console_command(bench: &BenchInfo, site_name: &str) -> (String, Vec<String>, PathBuf) {
    match bench.manager {
        BenchManager::Pilot => {
            let (program, mut args, cwd) = pilot_command_target(bench, false);
            args.extend([
                "frappe".to_string(),
                "--site".to_string(),
                site_name.to_string(),
                "console".to_string(),
            ]);
            (program, args, cwd)
        }
        BenchManager::Bench => (
            "bench".to_string(),
            vec![
                "--site".to_string(),
                site_name.to_string(),
                "console".to_string(),
            ],
            bench.path.clone(),
        ),
    }
}

pub fn non_web_procfile_processes(procfile_processes: &[String]) -> Vec<String> {
    procfile_processes
        .iter()
        .filter(|name| name.as_str() != "web")
        .cloned()
        .collect()
}

pub fn start_bench_command(bench: &BenchInfo, mode: BenchRunMode) -> Result<(String, Vec<String>)> {
    if bench.manager == BenchManager::Pilot {
        return match mode {
            BenchRunMode::Normal => {
                let (program, mut args, _) = pilot_command_target(bench, false);
                args.push("start".to_string());
                Ok((program, args))
            }
            BenchRunMode::Debug => {
                bail!(
                    "Honcho Debug Mode is only for legacy `bench` Procfiles. Start Pilot benches normally or open Pilot Admin UI."
                )
            }
        };
    }

    match mode {
        BenchRunMode::Normal => Ok(("bench".to_string(), vec!["start".to_string()])),
        BenchRunMode::Debug => {
            let processes = if !bench.procfile_processes.is_empty() {
                bench.procfile_processes.clone()
            } else {
                let procfile_text = fs::read_to_string(bench.path.join("Procfile"))
                    .context("reading Procfile for Debug Mode")?;
                parse_procfile(&procfile_text).processes
            };
            let non_web = non_web_procfile_processes(&processes);
            ensure!(
                !non_web.is_empty(),
                "Procfile contains no non-web processes to launch in Debug Mode."
            );
            let honcho_in_env = bench.path.join("env/bin/honcho");
            let honcho_binary = if honcho_in_env.is_file() {
                honcho_in_env.to_string_lossy().into_owned()
            } else {
                "honcho".to_string()
            };
            let mut args = vec!["start".to_string()];
            args.extend(non_web);
            Ok((honcho_binary, args))
        }
    }
}

pub fn stop_bench_process(
    bench: &BenchInfo,
    pgid: Option<u32>,
    grace_timeout: Duration,
) -> Result<()> {
    if bench.manager == BenchManager::Pilot {
        // Without a live pid file, `pilot stop` may kill whatever listens on the bench's ports.
        if let Some(pid) = read_pilot_bench_pid(&bench.realpath).filter(|pid| is_process_alive(*pid))
        {
            let mut noop = |_: &str| {};
            if run_pilot_command(bench, false, &["stop".to_string()], None, &[], &mut noop).is_ok()
            {
                return Ok(());
            }
            return stop_process_group(pid, grace_timeout);
        }
        if let Some(group_id) = pgid {
            return stop_process_group(group_id, grace_timeout);
        }
        bail!("Pilot bench `{}` is not running.", bench.name);
    }

    let Some(group_id) = pgid else {
        bail!("Bench `{}` is not running.", bench.name);
    };
    stop_process_group(group_id, grace_timeout)
}

pub fn spawn_bench_process(
    bench: &BenchInfo,
    mode: BenchRunMode,
    node_bin_dir: Option<&Path>,
    log_file_path: &Path,
) -> Result<u32> {
    let (program, args) = start_bench_command(bench, mode)?;
    let cwd = if bench.manager == BenchManager::Pilot {
        pilot_command_target(bench, false).2
    } else {
        bench.path.clone()
    };
    if let Some(parent) = log_file_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let resolved_program = if Path::new(&program).is_absolute() {
        PathBuf::from(&program)
    } else {
        which_binary(&program).unwrap_or_else(|| PathBuf::from(&program))
    };

    let stdout_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_file_path)
        .with_context(|| format!("opening log file {}", log_file_path.display()))?;
    let stderr_file = stdout_file.try_clone()?;

    let mut command = Command::new(&resolved_program);
    command
        .args(&args)
        .current_dir(&cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));

    for (key, value) in bench_command_env(node_bin_dir) {
        command.env(key, value);
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // Place the bench runner in its own process group so Stop can terminate
        // honcho/pilot and every child worker cleanly via kill(-pgid, SIGTERM).
        command.process_group(0);
    }

    let child = command.spawn().with_context(|| {
        format!(
            "spawning `{}` in {}",
            resolved_program.display(),
            cwd.display()
        )
    })?;

    Ok(child.id())
}

pub fn validate_bench_name(name: &str) -> Result<()> {
    let trimmed = name.trim();
    ensure!(!trimmed.is_empty(), "Bench name cannot be empty.");
    ensure!(
        trimmed != "all",
        "`all` is reserved by Frappe Pilot and cannot be used as a bench name."
    );
    ensure!(
        !trimmed.contains('/') && !trimmed.contains('\\') && !trimmed.contains(".."),
        "Bench name must be a simple folder name without path separators."
    );
    ensure!(
        trimmed
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "_.-".contains(character)),
        "Bench name may only contain letters, digits, hyphens, underscores, and dots."
    );
    Ok(())
}

pub fn create_bench(
    input: &CreateBenchInput,
    existing_benches: &[BenchInfo],
    on_line: &mut dyn FnMut(&str),
) -> Result<BenchInfo> {
    validate_bench_name(&input.name)?;
    if input.manager == BenchManager::Pilot {
        return create_pilot_bench(input, on_line);
    }

    fs::create_dir_all(&input.parent_dir)?;
    let bench_path = input.parent_dir.join(input.name.trim());
    ensure!(
        !bench_path.exists(),
        "Destination already exists: {}",
        bench_path.display()
    );

    let runtime = resolve_new_bench_runtime(
        &input.branch,
        input.python_version.as_deref(),
        input.node_version.as_deref(),
    );
    for warning in &runtime.warnings {
        on_line(&format!("[warning] {warning}"));
    }

    let block = allocate_free_port_block(existing_benches, default_is_port_free)?;
    on_line(&format!(
        "Allocated ports: web {}, socketio {}, redis_queue {}, redis_cache {}",
        block.webserver_port,
        block.socketio_port,
        block.redis_queue_port,
        block.redis_cache_port
    ));

    let mut init_args = vec![
        "init".to_string(),
        input.name.trim().to_string(),
        "--frappe-branch".to_string(),
        input.branch.trim().to_string(),
        "--python".to_string(),
        runtime.python_path.clone(),
    ];
    if input.skip_assets {
        init_args.push("--skip-assets".to_string());
    }

    run_bench_command(
        &input.parent_dir,
        &init_args,
        runtime.node_bin_dir.as_deref(),
        &[],
        on_line,
    )?;

    let node_bin_dir = runtime.node_bin_dir.clone();
    apply_port_block_to_bench(&bench_path, block, false, |args| {
        let string_args: Vec<String> = args.iter().map(|value| (*value).to_string()).collect();
        run_bench_command(
            &bench_path,
            &string_args,
            node_bin_dir.as_deref(),
            &[],
            on_line,
        )?;
        Ok(())
    })?;

    inspect_bench(&bench_path, BenchSource::ScanRoot)
        .context("bench init completed, but the new bench directory could not be inspected")
}

fn create_pilot_bench(
    input: &CreateBenchInput,
    on_line: &mut dyn FnMut(&str),
) -> Result<BenchInfo> {
    let install = locate_pilot().ok_or_else(|| {
        anyhow::anyhow!(
            "Frappe Pilot (`pilot`) is not installed. Install it with `curl -fsSL https://raw.githubusercontent.com/frappe/pilot/develop/install.sh | bash`."
        )
    })?;
    let program = install.executable.to_string_lossy().into_owned();
    let benches_dir = install
        .benches_dir
        .clone()
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .map(|home| home.join("pilot/benches"))
        })
        .context("Could not determine Pilot benches directory.")?;
    fs::create_dir_all(&benches_dir)?;

    let name = input.name.trim();
    let bench_path = benches_dir.join(name);
    ensure!(
        !bench_path.exists(),
        "Pilot bench already exists: {}",
        bench_path.display()
    );

    let mut new_args = vec!["new".to_string(), name.to_string()];
    let branch = input.branch.trim();
    if !branch.is_empty() {
        new_args.push("--frappe-branch".to_string());
        new_args.push(branch.to_string());
    }
    if let Some(database) = input
        .database
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        new_args.push("--database".to_string());
        new_args.push(database.to_string());
    }

    on_line(&format!("Running `pilot {}`...", new_args.join(" ")));
    let new_output = run_command_streaming(
        &program,
        &new_args,
        &benches_dir,
        None,
        &[],
        None,
        on_line,
    )?;
    if new_output.exit_code != 0 {
        let tail = if !new_output.stderr.trim().is_empty() {
            new_output.stderr.trim()
        } else {
            new_output.stdout.trim()
        };
        bail!(
            "`pilot {}` exited with status {}: {tail}",
            new_args.join(" "),
            new_output.exit_code
        );
    }

    let mut init_args = vec!["-b".to_string(), name.to_string(), "init".to_string()];
    if input.skip_assets {
        init_args.push("--skip-frontend".to_string());
    }
    on_line(&format!("Running `pilot {}`...", init_args.join(" ")));
    let init_output = run_command_streaming(
        &program,
        &init_args,
        &benches_dir,
        None,
        &[],
        None,
        on_line,
    )?;
    if init_output.exit_code != 0 {
        let tail = if !init_output.stderr.trim().is_empty() {
            init_output.stderr.trim()
        } else {
            init_output.stdout.trim()
        };
        bail!(
            "`pilot {}` exited with status {}: {tail}",
            init_args.join(" "),
            init_output.exit_code
        );
    }

    inspect_bench(&bench_path, BenchSource::Pilot)
        .context("pilot init completed, but the new Pilot bench directory could not be inspected")
}

pub fn list_site_apps(
    bench: &BenchInfo,
    site_name: &str,
    node_bin_dir: Option<&Path>,
) -> Result<SiteAppsResult> {
    let mut noop = |_: &str| {};
    let output = match bench.manager {
        BenchManager::Pilot => {
            let (program, mut args, cwd) = pilot_command_target(bench, false);
            args.push("list-site-apps".to_string());
            args.push(site_name.to_string());
            run_command_streaming(&program, &args, &cwd, node_bin_dir, &[], None, &mut noop)?
        }
        BenchManager::Bench => {
            let args = vec![
                "--site".to_string(),
                site_name.to_string(),
                "list-apps".to_string(),
            ];
            run_command_streaming(
                "bench",
                &args,
                &bench.path,
                node_bin_dir,
                &[],
                None,
                &mut noop,
            )?
        }
    };

    if output.exit_code != 0 {
        let combined = format!("{}\n{}", output.stderr, output.stdout);
        if looks_like_mariadb_offline(&combined) {
            return Ok(SiteAppsResult::DbOffline {
                message: "MariaDB is offline or unreachable.".to_string(),
            });
        }
        bail!("Failed to list apps for {site_name}: {}", combined.trim());
    }

    let apps = parse_list_apps_output(&output.stdout);
    Ok(SiteAppsResult::Ok { apps })
}

pub fn parse_list_apps_output(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter_map(|line| line.split_whitespace().next())
        .filter(|token| {
            token
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || "_-".contains(character))
        })
        .map(str::to_string)
        .collect()
}

pub fn looks_like_mariadb_offline(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("can't connect to mysql")
        || lower.contains("can't connect to local mysql")
        || lower.contains("connection refused")
        || lower.contains("operationalerror")
        || lower.contains("pymysql")
        || lower.contains("2002")
        || lower.contains("2003")
        || lower.contains("2006")
        || lower.contains("mariadb")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_debug_mode_honcho_args_excluding_web() -> Result<()> {
        let bench = BenchInfo {
            name: "demo".into(),
            path: PathBuf::from("/tmp/demo"),
            realpath: PathBuf::from("/tmp/demo"),
            manager: BenchManager::Bench,
            source: BenchSource::ScanRoot,
            status: crate::types::BenchStatus::Stopped,
            diagnostic: None,
            frappe_branch: None,
            frappe_version: None,
            python_path: None,
            node_path: None,
            node_version_override: None,
            ports: None,
            admin_url: None,
            db_type: None,
            dns_multitenant: true,
            is_slow_wsl_mount: false,
            apps: Vec::new(),
            sites: Vec::new(),
            procfile_processes: vec![
                "redis_cache".into(),
                "redis_queue".into(),
                "web".into(),
                "socketio".into(),
                "watch".into(),
            ],
            port_conflicts: Vec::new(),
            owner_window_id: None,
            pgid: None,
        };

        let (normal_bin, normal_args) = start_bench_command(&bench, BenchRunMode::Normal)?;
        assert_eq!(normal_bin, "bench");
        assert_eq!(normal_args, ["start"]);

        let (debug_bin, debug_args) = start_bench_command(&bench, BenchRunMode::Debug)?;
        assert_eq!(debug_bin, "honcho");
        assert_eq!(
            debug_args,
            ["start", "redis_cache", "redis_queue", "socketio", "watch"]
        );
        Ok(())
    }

    #[test]
    fn parses_list_apps_table_and_detects_db_offline() {
        let stdout = "frappe 16.0.0-dev version-16\nerpnext 16.0.0-dev version-16\n";
        assert_eq!(parse_list_apps_output(stdout), ["frappe", "erpnext"]);
        assert!(looks_like_mariadb_offline(
            "pymysql.err.OperationalError: (2003, \"Can't connect to MySQL server on '127.0.0.1'\")"
        ));
        assert!(!looks_like_mariadb_offline("Site does not exist"));
    }

    #[test]
    fn bench_env_sets_non_blocking_flags() {
        let env = bench_command_env(Some(Path::new("/opt/node24/bin")));
        assert!(env.iter().any(|(k, v)| k == "FRAPPE_DOCKER_BUILD" && v == "1"));
        assert!(env.iter().any(|(k, v)| k == "PYTHONUNBUFFERED" && v == "1"));
        let path_val = env
            .iter()
            .find(|(k, _)| k == "PATH")
            .map(|(_, v)| v.to_string_lossy().into_owned())
            .unwrap_or_default();
        assert!(path_val.starts_with("/opt/node24/bin"));
    }
}
