use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const DEFAULT_OOBE_CREDENTIALS_PATH: &str = "/home/frappe/.config/frappe-studio/db-credentials.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OobeDbCredentials {
    #[serde(alias = "rootPassword")]
    pub root_password: String,
    #[serde(default, alias = "rootUsername")]
    pub root_username: Option<String>,
}

pub fn default_oobe_credentials_path() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
        let home_candidate = PathBuf::from(home).join(".config/frappe-studio/db-credentials.json");
        if home_candidate.is_file() {
            return home_candidate;
        }
    }
    PathBuf::from(DEFAULT_OOBE_CREDENTIALS_PATH)
}

pub fn read_oobe_credentials(path: &Path) -> Option<OobeDbCredentials> {
    let raw = fs::read_to_string(path).ok()?;
    let parsed: OobeDbCredentials = serde_json::from_str(&raw).ok()?;
    if parsed.root_password.trim().is_empty() {
        return None;
    }
    Some(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_camel_and_snake_oobe_credentials() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("db-credentials.json");
        fs::write(&path, r#"{"rootPassword": "frappe-dev-password", "rootUsername": "root"}"#)?;

        let creds = read_oobe_credentials(&path);
        assert_eq!(
            creds,
            Some(OobeDbCredentials {
                root_password: "frappe-dev-password".into(),
                root_username: Some("root".into()),
            })
        );
        Ok(())
    }
}
