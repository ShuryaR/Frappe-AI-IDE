use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Result, bail, ensure};

use crate::bench_runner::{run_bench_command, run_frappe_cli_command, run_pilot_command};
use crate::health_checker::detect_host_environment;
use crate::types::{
    BackupSiteInput, BenchInfo, BenchManager, CreateSiteInput, DbAuthCredentials, DropSiteInput,
    HostEnvironment, MariadbAuthMode, PortBlock, RestoreSiteInput,
};

pub fn validate_site_name(site_name: &str) -> Result<()> {
    let trimmed = site_name.trim();
    ensure!(!trimmed.is_empty(), "Site name cannot be empty.");
    ensure!(
        !trimmed.contains('/') && !trimmed.contains('\\') && !trimmed.contains(".."),
        "Site name must not contain path separators or traversal segments."
    );
    ensure!(
        trimmed
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || ".-_".contains(character)),
        "Site name may only contain letters, digits, dots, hyphens, and underscores."
    );
    Ok(())
}

pub fn build_new_site_args(
    input: &CreateSiteInput,
    db_auth: &DbAuthCredentials,
) -> Result<Vec<String>> {
    validate_site_name(&input.site_name)?;
    ensure!(
        !input.admin_password.is_empty(),
        "Admin password cannot be empty."
    );

    let mut args = vec![
        "new-site".to_string(),
        input.site_name.trim().to_string(),
        "--admin-password".to_string(),
        input.admin_password.clone(),
    ];

    append_db_auth_args(&mut args, db_auth)?;

    for app in &input.install_apps {
        let trimmed = app.trim();
        if !trimmed.is_empty() && trimmed != "frappe" {
            args.push("--install-app".to_string());
            args.push(trimmed.to_string());
        }
    }

    Ok(args)
}

fn append_db_auth_args(args: &mut Vec<String>, db_auth: &DbAuthCredentials) -> Result<()> {
    match db_auth.mode {
        MariadbAuthMode::Password => {
            let password = db_auth
                .root_password
                .as_deref()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!("MariaDB root password is required in password auth mode.")
                })?;
            args.push("--mariadb-root-password".to_string());
            args.push(password.to_string());
            if let Some(username) = db_auth
                .root_username
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                args.push("--mariadb-root-username".to_string());
                args.push(username.to_string());
            }
        }
        MariadbAuthMode::Socket => {
            args.push("--mariadb-user-host-login-scope=%".to_string());
        }
    }
    Ok(())
}

pub fn build_pilot_new_site_args(input: &CreateSiteInput) -> Result<Vec<String>> {
    validate_site_name(&input.site_name)?;
    ensure!(
        !input.admin_password.is_empty(),
        "Admin password cannot be empty."
    );

    let mut args = vec![
        "new-site".to_string(),
        input.site_name.trim().to_string(),
        "--admin-password".to_string(),
        input.admin_password.clone(),
    ];

    let apps: Vec<String> = input
        .install_apps
        .iter()
        .map(|app| app.trim())
        .filter(|app| !app.is_empty())
        .map(str::to_string)
        .collect();
    if !apps.is_empty() {
        args.push("--apps".to_string());
        if !apps.iter().any(|app| app == "frappe") {
            args.push("frappe".to_string());
        }
        args.extend(apps);
    }

    Ok(args)
}

pub fn create_site(
    bench: &BenchInfo,
    input: &CreateSiteInput,
    db_auth: &DbAuthCredentials,
    node_bin_dir: Option<&Path>,
    on_line: &mut dyn FnMut(&str),
) -> Result<()> {
    if bench.manager == BenchManager::Pilot {
        let args = build_pilot_new_site_args(input)?;
        let secrets: Vec<&str> = vec![input.admin_password.as_str()];
        run_pilot_command(bench, false, &args, node_bin_dir, &secrets, on_line)?;
        let dev_mode_args = vec![
            "--site".to_string(),
            input.site_name.trim().to_string(),
            "set-config".to_string(),
            "developer_mode".to_string(),
            "1".to_string(),
        ];
        run_frappe_cli_command(bench, &dev_mode_args, node_bin_dir, &secrets, on_line)?;
        return Ok(());
    }

    let args = build_new_site_args(input, db_auth)?;
    let mut secrets: Vec<&str> = vec![input.admin_password.as_str()];
    if let Some(root_password) = db_auth.root_password.as_deref() {
        secrets.push(root_password);
    }

    run_bench_command(&bench.path, &args, node_bin_dir, &secrets, on_line)?;

    let dev_mode_args = vec![
        "--site".to_string(),
        input.site_name.trim().to_string(),
        "set-config".to_string(),
        "developer_mode".to_string(),
        "1".to_string(),
    ];
    run_bench_command(&bench.path, &dev_mode_args, node_bin_dir, &secrets, on_line)?;

    Ok(())
}

pub fn site_browser_url(site_name: &str, ports: Option<PortBlock>) -> String {
    let port = ports.map(|block| block.webserver_port).unwrap_or(8000);
    format!("http://{}:{port}", site_name.trim())
}

pub fn check_hosts_warning(site_name: &str, hosts_content: Option<&str>) -> Option<String> {
    let host = site_name.trim().to_ascii_lowercase();
    if host.is_empty() || host == "localhost" || host.ends_with(".localhost") {
        return None;
    }

    let content = match hosts_content {
        Some(provided) => provided.to_string(),
        None => fs::read_to_string("/etc/hosts").unwrap_or_default(),
    };

    let is_mapped = content.lines().any(|line| {
        let without_comment = line.split('#').next().unwrap_or("");
        without_comment
            .split_whitespace()
            .skip(1)
            .any(|token| token.eq_ignore_ascii_case(&host))
    });

    if is_mapped {
        None
    } else {
        Some(format!(
            "Site `{site_name}` is not a `*.localhost` domain and was not found in `/etc/hosts`. Add `127.0.0.1 {site_name}` to `/etc/hosts` (or use `{site_name}.localhost`)."
        ))
    }
}

pub fn migrate_site(
    bench: &BenchInfo,
    site_name: &str,
    node_bin_dir: Option<&Path>,
    on_line: &mut dyn FnMut(&str),
) -> Result<()> {
    validate_site_name(site_name)?;
    let args = vec![
        "--site".to_string(),
        site_name.trim().to_string(),
        "migrate".to_string(),
    ];
    run_frappe_cli_command(bench, &args, node_bin_dir, &[], on_line)?;
    Ok(())
}

pub fn clear_site_cache(
    bench: &BenchInfo,
    site_name: &str,
    node_bin_dir: Option<&Path>,
    on_line: &mut dyn FnMut(&str),
) -> Result<()> {
    validate_site_name(site_name)?;
    let args = vec![
        "--site".to_string(),
        site_name.trim().to_string(),
        "clear-cache".to_string(),
    ];
    run_frappe_cli_command(bench, &args, node_bin_dir, &[], on_line)?;
    Ok(())
}

pub fn backup_site(
    bench: &BenchInfo,
    input: &BackupSiteInput,
    node_bin_dir: Option<&Path>,
    on_line: &mut dyn FnMut(&str),
) -> Result<()> {
    validate_site_name(&input.site_name)?;
    let mut args = vec![
        "--site".to_string(),
        input.site_name.trim().to_string(),
        "backup".to_string(),
    ];
    if input.with_files {
        args.push("--with-files".to_string());
    }
    run_frappe_cli_command(bench, &args, node_bin_dir, &[], on_line)?;
    Ok(())
}

pub fn restore_site(
    bench: &BenchInfo,
    input: &RestoreSiteInput,
    db_auth: &DbAuthCredentials,
    node_bin_dir: Option<&Path>,
    on_line: &mut dyn FnMut(&str),
) -> Result<()> {
    validate_site_name(&input.site_name)?;
    let db_path = normalize_restore_path(&input.db_backup_path)?;
    let mut args = vec![
        "--site".to_string(),
        input.site_name.trim().to_string(),
        "restore".to_string(),
        db_path.to_string_lossy().into_owned(),
    ];

    if let Some(public_files) = &input.public_files_path {
        let normalized = normalize_restore_path(public_files)?;
        args.push("--with-public-files".to_string());
        args.push(normalized.to_string_lossy().into_owned());
    }
    if let Some(private_files) = &input.private_files_path {
        let normalized = normalize_restore_path(private_files)?;
        args.push("--with-private-files".to_string());
        args.push(normalized.to_string_lossy().into_owned());
    }

    let mut secrets: Vec<&str> = Vec::new();
    if bench.manager == BenchManager::Bench {
        append_db_auth_args(&mut args, db_auth)?;
        if let Some(root_password) = db_auth.root_password.as_deref() {
            secrets.push(root_password);
        }
    } else if bench.db_type.as_deref().unwrap_or("mariadb") == "mariadb"
        && db_auth.mode == MariadbAuthMode::Password
        && let Some(root_password) = db_auth
            .root_password
            .as_deref()
            .filter(|value| !value.is_empty())
    {
        args.push("--mariadb-root-password".to_string());
        args.push(root_password.to_string());
        secrets.push(root_password);
        if let Some(username) = db_auth
            .root_username
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            args.push("--mariadb-root-username".to_string());
            args.push(username.to_string());
        }
    }

    run_frappe_cli_command(bench, &args, node_bin_dir, &secrets, on_line)?;
    Ok(())
}

pub fn drop_site(
    bench: &BenchInfo,
    input: &DropSiteInput,
    db_auth: &DbAuthCredentials,
    node_bin_dir: Option<&Path>,
    on_line: &mut dyn FnMut(&str),
) -> Result<()> {
    validate_site_name(&input.site_name)?;
    if bench.manager == BenchManager::Pilot {
        let mut args = vec![
            "drop-site".to_string(),
            input.site_name.trim().to_string(),
            "--force".to_string(),
        ];
        if !input.backup_before_drop {
            args.push("--no-backup".to_string());
        }
        run_pilot_command(bench, true, &args, node_bin_dir, &[], on_line)?;
        return Ok(());
    }

    if input.backup_before_drop {
        backup_site(
            bench,
            &BackupSiteInput {
                site_name: input.site_name.clone(),
                with_files: true,
            },
            node_bin_dir,
            on_line,
        )?;
    }

    let mut args = vec![
        "drop-site".to_string(),
        input.site_name.trim().to_string(),
        "--force".to_string(),
        "--no-backup".to_string(),
    ];
    append_db_auth_args(&mut args, db_auth)?;

    let mut secrets: Vec<&str> = Vec::new();
    if let Some(root_password) = db_auth.root_password.as_deref() {
        secrets.push(root_password);
    }

    run_bench_command(&bench.path, &args, node_bin_dir, &secrets, on_line)?;
    Ok(())
}

fn normalize_restore_path(path: &Path) -> Result<PathBuf> {
    let raw = path.to_string_lossy();
    let looks_like_windows_drive = raw.len() >= 3
        && raw.as_bytes()[0].is_ascii_alphabetic()
        && raw.as_bytes()[1] == b':'
        && (raw.as_bytes()[2] == b'\\' || raw.as_bytes()[2] == b'/');

    if looks_like_windows_drive && detect_host_environment() == HostEnvironment::Wsl2 {
        let output = Command::new("wslpath").args(["-u", &raw]).output()?;
        if output.status.success() {
            let converted = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !converted.is_empty() {
                return Ok(PathBuf::from(converted));
            }
        }
        bail!("Could not convert Windows backup path `{raw}` via `wslpath -u`.");
    }

    Ok(path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_password_and_socket_new_site_args() -> Result<()> {
        let input = CreateSiteInput {
            site_name: "demo.localhost".into(),
            admin_password: "admin-secret".into(),
            install_apps: vec!["frappe".into(), "erpnext".into()],
        };
        let password_auth = DbAuthCredentials {
            mode: MariadbAuthMode::Password,
            root_password: Some("db-root-secret".into()),
            root_username: Some("root".into()),
        };
        let args = build_new_site_args(&input, &password_auth)?;
        assert_eq!(
            args,
            [
                "new-site",
                "demo.localhost",
                "--admin-password",
                "admin-secret",
                "--mariadb-root-password",
                "db-root-secret",
                "--mariadb-root-username",
                "root",
                "--install-app",
                "erpnext",
            ]
        );

        let socket_auth = DbAuthCredentials {
            mode: MariadbAuthMode::Socket,
            root_password: None,
            root_username: None,
        };
        let socket_args = build_new_site_args(&input, &socket_auth)?;
        assert!(socket_args.iter().any(|arg| arg == "--mariadb-user-host-login-scope=%"));
        assert!(!socket_args.iter().any(|arg| arg == "--mariadb-root-password"));

        let pilot_args = build_pilot_new_site_args(&input)?;
        assert_eq!(
            pilot_args,
            [
                "new-site",
                "demo.localhost",
                "--admin-password",
                "admin-secret",
                "--apps",
                "frappe",
                "erpnext",
            ]
        );
        Ok(())
    }

    #[test]
    fn checks_hosts_warning_only_for_non_localhost_domains() {
        assert!(check_hosts_warning("demo.localhost", Some("")).is_none());
        assert!(check_hosts_warning("localhost", Some("")).is_none());
        assert!(check_hosts_warning("erp.local", Some("127.0.0.1 erp.local\n")).is_none());
        assert!(check_hosts_warning("erp.local", Some("127.0.0.1 other.local\n")).is_some());
    }

    #[test]
    fn formats_site_browser_url() {
        let block = PortBlock {
            webserver_port: 8004,
            socketio_port: 9004,
            redis_queue_port: 11004,
            redis_cache_port: 13004,
        };
        assert_eq!(
            site_browser_url("demo.localhost", Some(block)),
            "http://demo.localhost:8004"
        );
        assert_eq!(site_browser_url("demo.localhost", None), "http://demo.localhost:8000");
    }
}
