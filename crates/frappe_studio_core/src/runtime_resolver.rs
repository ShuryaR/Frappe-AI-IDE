use std::path::{Path, PathBuf};
use std::process::Command;

use crate::types::{NodeRuntimeSelection, NodeRuntimeSource};

pub struct RuntimePreset {
    pub python: &'static str,
    pub node: &'static str,
}

pub fn preset_for_branch(branch: &str) -> RuntimePreset {
    match branch.trim() {
        "version-15" => RuntimePreset {
            python: "3.12",
            node: "20",
        },
        _ => RuntimePreset {
            python: "3.14",
            node: "24",
        },
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewBenchRuntimeResult {
    pub python_path: String,
    pub node_bin_dir: Option<PathBuf>,
    pub node_version: Option<String>,
    pub warnings: Vec<String>,
}

pub fn which_binary(binary: &str) -> Option<PathBuf> {
    if binary.is_empty() {
        return None;
    }
    let path_var = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&path_var) {
        let candidate = directory.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    // Check common user-local install directories (uv, fnm, pipx).
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for extra in [
            home.join(".local/bin"),
            home.join(".cargo/bin"),
            home.join(".local/share/fnm"),
        ] {
            let candidate = extra.join(binary);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

pub fn resolve_new_bench_runtime(
    branch: &str,
    python_version: Option<&str>,
    node_version: Option<&str>,
) -> NewBenchRuntimeResult {
    let preset = preset_for_branch(branch);
    let target_python = python_version
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(preset.python);
    let target_node = node_version
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(preset.node);

    let mut warnings = Vec::new();
    let python_path = resolve_python_for_new_bench(target_python, &mut warnings);
    let (node_bin_dir, resolved_node_version) =
        resolve_node_for_new_bench(target_node, &mut warnings);

    NewBenchRuntimeResult {
        python_path,
        node_bin_dir,
        node_version: resolved_node_version,
        warnings,
    }
}

fn resolve_python_for_new_bench(target_python: &str, warnings: &mut Vec<String>) -> String {
    if let Some(uv) = which_binary("uv") {
        if let Ok(output) = Command::new(&uv)
            .args(["python", "find", target_python])
            .output()
            && output.status.success()
        {
            let found = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !found.is_empty() {
                return found;
            }
        }
        if let Ok(output) = Command::new(&uv)
            .args(["python", "install", target_python])
            .output()
            && output.status.success()
            && let Ok(find) = Command::new(&uv)
                .args(["python", "find", target_python])
                .output()
            && find.status.success()
        {
            let found = String::from_utf8_lossy(&find.stdout).trim().to_string();
            if !found.is_empty() {
                return found;
            }
        }
        warnings.push(format!(
            "uv could not resolve Python {target_python}; falling back to system python3."
        ));
    } else {
        warnings.push(format!(
            "uv is not installed; using system python3 instead of Python {target_python}."
        ));
    }

    which_binary("python3")
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|| "python3".to_string())
}

fn resolve_node_for_new_bench(
    target_node: &str,
    warnings: &mut Vec<String>,
) -> (Option<PathBuf>, Option<String>) {
    if let Some(fnm) = which_binary("fnm") {
        let _install_ok = Command::new(&fnm)
            .args(["install", target_node])
            .output()
            .is_ok_and(|output| output.status.success());
        if let Ok(output) = Command::new(&fnm)
            .args(["exec", &format!("--using={target_node}"), "--", "which", "node"])
            .output()
            && output.status.success()
        {
            let node_path = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
            if let Some(bin_dir) = node_path.parent() {
                return (Some(bin_dir.to_path_buf()), Some(target_node.to_string()));
            }
        }
        warnings.push(format!(
            "fnm could not resolve Node {target_node}; falling back to system node."
        ));
    } else {
        warnings.push(format!(
            "fnm is not installed; using system node instead of Node {target_node}."
        ));
    }

    let system_bin = which_binary("node").and_then(|path| path.parent().map(Path::to_path_buf));
    (system_bin, None)
}

/// Resolves Node for a pre-existing bench using non-mutating precedence:
/// explicit override -> Procfile pinned node -> system PATH node.
pub fn resolve_existing_bench_node(
    override_version: Option<&str>,
    procfile_node_path: Option<&Path>,
) -> NodeRuntimeSelection {
    let mut override_warning = None;
    if let Some(version) = override_version
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if let Some(fnm) = which_binary("fnm") {
            if let Ok(output) = Command::new(&fnm)
                .args(["exec", &format!("--using={version}"), "--", "which", "node"])
                .output()
                && output.status.success()
            {
                let node_path = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
                let node_bin_dir = node_path.parent().map(Path::to_path_buf);
                return NodeRuntimeSelection {
                    node_path: Some(node_path),
                    node_bin_dir,
                    version: Some(version.to_string()),
                    source: NodeRuntimeSource::Override,
                    warning: None,
                };
            }
            override_warning = Some(format!(
                "Node {version} is not installed in fnm; run `fnm install {version}` or pick another version."
            ));
        } else {
            override_warning = Some(format!(
                "fnm is not installed, so Node override {version} could not be applied."
            ));
        }
    }

    if let Some(procfile_node) = procfile_node_path {
        return NodeRuntimeSelection {
            node_path: Some(procfile_node.to_path_buf()),
            node_bin_dir: procfile_node.parent().map(Path::to_path_buf),
            version: None,
            source: NodeRuntimeSource::Procfile,
            warning: override_warning,
        };
    }

    if let Some(system_node) = which_binary("node") {
        return NodeRuntimeSelection {
            node_bin_dir: system_node.parent().map(Path::to_path_buf),
            node_path: Some(system_node),
            version: None,
            source: NodeRuntimeSource::System,
            warning: override_warning,
        };
    }

    NodeRuntimeSelection {
        node_path: None,
        node_bin_dir: None,
        version: None,
        source: NodeRuntimeSource::System,
        warning: Some(match override_warning {
            Some(existing) => format!("{existing} System node binary was not found on PATH."),
            None => "System node binary was not found on PATH.".to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_frappe_branches_to_expected_presets() {
        let v15 = preset_for_branch("version-15");
        assert_eq!((v15.python, v15.node), ("3.12", "20"));
        let v16 = preset_for_branch("version-16");
        assert_eq!((v16.python, v16.node), ("3.14", "24"));
        let dev = preset_for_branch("develop");
        assert_eq!((dev.python, dev.node), ("3.14", "24"));
    }

    #[test]
    fn existing_bench_honors_procfile_node_without_override() {
        let pinned = Path::new("/opt/fnm/v20/bin/node");
        let resolved = resolve_existing_bench_node(None, Some(pinned));
        assert_eq!(resolved.source, NodeRuntimeSource::Procfile);
        assert_eq!(resolved.node_path.as_deref(), Some(pinned));
        assert_eq!(resolved.node_bin_dir.as_deref(), Some(Path::new("/opt/fnm/v20/bin")));
    }
}
