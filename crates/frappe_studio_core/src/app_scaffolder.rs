use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};

use crate::bench_runner::{run_bench_command, run_command_streaming, run_pilot_command};
use crate::runtime_resolver::which_binary;
use crate::types::{BenchInfo, BenchManager, CreateAppInput, GetAppInput};

const CREATE_APP_SCRIPT: &str = include_str!("scripts/create_app.py");

pub fn validate_app_name(app_name: &str) -> Result<()> {
    let trimmed = app_name.trim();
    ensure!(!trimmed.is_empty(), "App name cannot be empty.");
    ensure!(
        trimmed != "frappe",
        "`frappe` is the core framework app and cannot be created or removed."
    );
    let mut chars = trimmed.chars();
    let first = chars.next().context("app name is empty")?;
    ensure!(
        first.is_ascii_lowercase(),
        "App name must start with a lowercase letter (snake_case)."
    );
    ensure!(
        chars.all(|character| character.is_ascii_lowercase()
            || character.is_ascii_digit()
            || character == '_'),
        "App name must be lowercase snake_case (letters, digits, and underscores only)."
    );
    Ok(())
}

pub fn create_app(
    bench: &BenchInfo,
    input: &CreateAppInput,
    node_bin_dir: Option<&Path>,
    on_line: &mut dyn FnMut(&str),
) -> Result<PathBuf> {
    validate_app_name(&input.app_name)?;
    let app_name = input.app_name.trim();
    let app_dir = bench.path.join("apps").join(app_name);
    ensure!(
        !app_dir.exists(),
        "App directory already exists: {}",
        app_dir.display()
    );

    if bench.manager == BenchManager::Pilot {
        let title = if input.app_title.trim().is_empty() {
            app_name.replace('_', " ")
        } else {
            input.app_title.trim().to_string()
        };
        let description = if input.app_description.trim().is_empty() {
            format!("{title} Frappe app")
        } else {
            input.app_description.trim().to_string()
        };
        let publisher = if input.app_publisher.trim().is_empty() {
            "Frappe Developer".to_string()
        } else {
            input.app_publisher.trim().to_string()
        };
        let email = if input.app_email.trim().is_empty() {
            "dev@localhost".to_string()
        } else {
            input.app_email.trim().to_string()
        };
        let license = if input.app_license.trim().is_empty() {
            "mit".to_string()
        } else {
            input.app_license.trim().to_ascii_lowercase()
        };
        let mut args = vec![
            "new-app".to_string(),
            app_name.to_string(),
            "--title".to_string(),
            title,
            "--description".to_string(),
            description,
            "--publisher".to_string(),
            publisher,
            "--email".to_string(),
            email,
            "--license".to_string(),
            license,
            "--branch".to_string(),
            "develop".to_string(),
        ];
        if input.create_github_workflow {
            args.push("--github-workflow".to_string());
        }
        run_pilot_command(bench, false, &args, node_bin_dir, &[], on_line)?;

        if let Some(target_site) = input
            .target_site
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            install_app_on_site(bench, target_site, app_name, node_bin_dir, on_line)?;
        }
        return Ok(app_dir);
    }

    let python = bench
        .python_path
        .clone()
        .unwrap_or_else(|| bench.path.join("env/bin/python"));
    ensure!(
        python.is_file(),
        "Bench Python interpreter not found at {}",
        python.display()
    );

    let payload = serde_json::json!({
        "benchPath": bench.path,
        "appName": app_name,
        "appTitle": input.app_title,
        "appDescription": input.app_description,
        "appPublisher": input.app_publisher,
        "appEmail": input.app_email,
        "appLicense": input.app_license,
        "createGithubWorkflow": input.create_github_workflow,
    })
    .to_string();

    let script_args = vec!["-c".to_string(), CREATE_APP_SCRIPT.to_string()];
    let output = run_command_streaming(
        &python.to_string_lossy(),
        &script_args,
        &bench.path,
        node_bin_dir,
        &[],
        Some(&payload),
        on_line,
    )?;
    if output.exit_code != 0 {
        bail!(
            "App boilerplate script failed (exit {}): {}",
            output.exit_code,
            output.stderr.trim()
        );
    }

    if input.create_git_repo {
        initialize_app_git_repo(&app_dir, input, node_bin_dir, on_line)?;
    }

    install_app_editable(bench, &python, &app_dir, node_bin_dir, on_line)?;
    ensure_app_in_apps_txt(&bench.path, app_name)?;

    if let Some(target_site) = input
        .target_site
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        install_app_on_site(bench, target_site, app_name, node_bin_dir, on_line)?;
    }

    Ok(app_dir)
}

fn initialize_app_git_repo(
    app_dir: &Path,
    input: &CreateAppInput,
    node_bin_dir: Option<&Path>,
    on_line: &mut dyn FnMut(&str),
) -> Result<()> {
    let init_args = vec!["init".to_string()];
    let init_output = run_command_streaming(
        "git",
        &init_args,
        app_dir,
        node_bin_dir,
        &[],
        None,
        on_line,
    )?;
    if init_output.exit_code != 0 {
        bail!("git init failed: {}", init_output.stderr.trim());
    }

    let add_args = vec!["add".to_string(), ".".to_string()];
    let add_output = run_command_streaming(
        "git",
        &add_args,
        app_dir,
        node_bin_dir,
        &[],
        None,
        on_line,
    )?;
    if add_output.exit_code != 0 {
        bail!("git add failed: {}", add_output.stderr.trim());
    }

    let author_name = if input.app_publisher.trim().is_empty() {
        "Frappe Developer"
    } else {
        input.app_publisher.trim()
    };
    let author_email = if input.app_email.trim().is_empty() {
        "dev@localhost"
    } else {
        input.app_email.trim()
    };

    let commit_args = vec![
        "-c".to_string(),
        format!("user.name={author_name}"),
        "-c".to_string(),
        format!("user.email={author_email}"),
        "commit".to_string(),
        "-m".to_string(),
        "Initial commit".to_string(),
    ];
    let commit_output = run_command_streaming(
        "git",
        &commit_args,
        app_dir,
        node_bin_dir,
        &[],
        None,
        on_line,
    )?;
    if commit_output.exit_code != 0 {
        bail!("git commit failed: {}", commit_output.stderr.trim());
    }

    Ok(())
}

fn install_app_editable(
    bench: &BenchInfo,
    python: &Path,
    app_dir: &Path,
    node_bin_dir: Option<&Path>,
    on_line: &mut dyn FnMut(&str),
) -> Result<()> {
    let pip_path = bench.path.join("env/bin/pip");
    if pip_path.is_file() {
        let args = vec![
            "install".to_string(),
            "--no-build-isolation".to_string(),
            "-e".to_string(),
            app_dir.to_string_lossy().into_owned(),
        ];
        let output = run_command_streaming(
            &pip_path.to_string_lossy(),
            &args,
            &bench.path,
            node_bin_dir,
            &[],
            None,
            on_line,
        )?;
        if output.exit_code != 0 {
            bail!("pip editable install failed: {}", output.stderr.trim());
        }
        return Ok(());
    }

    if let Some(uv) = which_binary("uv") {
        let args = vec![
            "pip".to_string(),
            "install".to_string(),
            "--python".to_string(),
            python.to_string_lossy().into_owned(),
            "--no-build-isolation".to_string(),
            "-e".to_string(),
            app_dir.to_string_lossy().into_owned(),
        ];
        let output = run_command_streaming(
            &uv.to_string_lossy(),
            &args,
            &bench.path,
            node_bin_dir,
            &[],
            None,
            on_line,
        )?;
        if output.exit_code != 0 {
            bail!("uv pip editable install failed: {}", output.stderr.trim());
        }
        return Ok(());
    }

    bail!("Neither env/bin/pip nor uv was found to editable-install the new app.")
}

pub fn ensure_app_in_apps_txt(bench_path: &Path, app_name: &str) -> Result<()> {
    let apps_txt_path = bench_path.join("sites/apps.txt");
    let mut lines: Vec<String> = fs::read_to_string(&apps_txt_path)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    if !lines.iter().any(|existing| existing == app_name) {
        lines.push(app_name.to_string());
        if let Some(parent) = apps_txt_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&apps_txt_path, format!("{}\n", lines.join("\n")))?;
    }
    Ok(())
}

pub fn get_app(
    bench: &BenchInfo,
    input: &GetAppInput,
    node_bin_dir: Option<&Path>,
    on_line: &mut dyn FnMut(&str),
) -> Result<()> {
    let source = input.source.trim();
    ensure!(!source.is_empty(), "App repository or name cannot be empty.");

    let mut args = vec!["get-app".to_string(), source.to_string()];
    if let Some(branch) = input
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        args.push("--branch".to_string());
        args.push(branch.to_string());
    }

    match bench.manager {
        BenchManager::Pilot => {
            run_pilot_command(bench, false, &args, node_bin_dir, &[], on_line)?;
        }
        BenchManager::Bench => {
            run_bench_command(&bench.path, &args, node_bin_dir, &[], on_line)?;
        }
    }
    Ok(())
}

pub fn install_app_on_site(
    bench: &BenchInfo,
    site_name: &str,
    app_name: &str,
    node_bin_dir: Option<&Path>,
    on_line: &mut dyn FnMut(&str),
) -> Result<()> {
    match bench.manager {
        BenchManager::Pilot => {
            let args = vec![
                "install-app".to_string(),
                site_name.trim().to_string(),
                app_name.trim().to_string(),
            ];
            run_pilot_command(bench, false, &args, node_bin_dir, &[], on_line)?;
        }
        BenchManager::Bench => {
            let args = vec![
                "--site".to_string(),
                site_name.trim().to_string(),
                "install-app".to_string(),
                app_name.trim().to_string(),
            ];
            run_bench_command(&bench.path, &args, node_bin_dir, &[], on_line)?;
        }
    }
    Ok(())
}

pub fn uninstall_app_from_site(
    bench: &BenchInfo,
    site_name: &str,
    app_name: &str,
    node_bin_dir: Option<&Path>,
    on_line: &mut dyn FnMut(&str),
) -> Result<()> {
    ensure!(
        app_name.trim() != "frappe",
        "`frappe` cannot be uninstalled from a site."
    );
    match bench.manager {
        BenchManager::Pilot => {
            let args = vec![
                "uninstall-app".to_string(),
                site_name.trim().to_string(),
                app_name.trim().to_string(),
                "--keep-on-bench".to_string(),
            ];
            run_pilot_command(bench, false, &args, node_bin_dir, &[], on_line)?;
        }
        BenchManager::Bench => {
            let args = vec![
                "--site".to_string(),
                site_name.trim().to_string(),
                "uninstall-app".to_string(),
                app_name.trim().to_string(),
                "--yes".to_string(),
            ];
            run_bench_command(&bench.path, &args, node_bin_dir, &[], on_line)?;
        }
    }
    Ok(())
}

pub fn remove_app(
    bench: &BenchInfo,
    app_name: &str,
    installed_on_sites: &[String],
    node_bin_dir: Option<&Path>,
    on_line: &mut dyn FnMut(&str),
) -> Result<()> {
    validate_app_name(app_name)?;
    ensure!(
        installed_on_sites.is_empty(),
        "Cannot remove `{app_name}` while it is installed on: {}. Uninstall it from those sites first.",
        installed_on_sites.join(", ")
    );

    match bench.manager {
        BenchManager::Pilot => {
            let args = vec!["remove-app".to_string(), app_name.trim().to_string()];
            run_pilot_command(bench, true, &args, node_bin_dir, &[], on_line)?;
        }
        BenchManager::Bench => {
            let args = vec![
                "remove-app".to_string(),
                app_name.trim().to_string(),
                "--force".to_string(),
            ];
            run_bench_command(&bench.path, &args, node_bin_dir, &[], on_line)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_snake_case_app_names_and_blocks_frappe() {
        assert!(validate_app_name("my_custom_app").is_ok());
        assert!(validate_app_name("crm2").is_ok());
        assert!(validate_app_name("frappe").is_err());
        assert!(validate_app_name("MyApp").is_err());
        assert!(validate_app_name("my-app").is_err());
        assert!(validate_app_name("2fast").is_err());
        assert!(validate_app_name("").is_err());
    }

    #[test]
    fn updates_apps_txt_without_duplicates() -> Result<()> {
        let temp = tempfile::tempdir()?;
        fs::create_dir_all(temp.path().join("sites"))?;
        fs::write(temp.path().join("sites/apps.txt"), "frappe\n")?;

        ensure_app_in_apps_txt(temp.path(), "my_app")?;
        ensure_app_in_apps_txt(temp.path(), "my_app")?;

        let content = fs::read_to_string(temp.path().join("sites/apps.txt"))?;
        assert_eq!(content, "frappe\nmy_app\n");
        Ok(())
    }

    #[test]
    fn refuses_removing_app_still_installed_on_sites() {
        let bench = BenchInfo {
            name: "demo".into(),
            path: PathBuf::from("/tmp/demo"),
            realpath: PathBuf::from("/tmp/demo"),
            manager: BenchManager::Bench,
            source: crate::types::BenchSource::ScanRoot,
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
            procfile_processes: Vec::new(),
            port_conflicts: Vec::new(),
            owner_window_id: None,
            pgid: None,
        };
        let mut noop = |_: &str| {};
        let result = remove_app(
            &bench,
            "erpnext",
            &["demo.localhost".to_string()],
            None,
            &mut noop,
        );
        assert!(result.is_err());
    }
}
