use std::{
    env,
    ffi::OsStr,
    path::{Path, PathBuf},
    time::Duration,
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::process_util::{resolve_cli, run_cli};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeAccountStatus {
    pub logged_in: bool,
    pub config_directory: Option<String>,
    #[serde(default, deserialize_with = "parse_expiration")]
    pub login_expires_at: Option<DateTime<Utc>>,
    pub email: Option<String>,
    pub subscription_type: Option<String>,
    pub auth_method: Option<String>,
}

fn parse_expiration<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<DateTime<Utc>>, D::Error> {
    let value = serde_json::Value::deserialize(input)?;
    Ok(match value {
        serde_json::Value::String(date) => DateTime::parse_from_rfc3339(&date)
            .ok()
            .map(|date| date.with_timezone(&Utc)),
        serde_json::Value::Number(value) => value.as_i64().and_then(|time| {
            if time > 100_000_000_000 {
                DateTime::from_timestamp_millis(time)
            } else {
                DateTime::from_timestamp(time, 0)
            }
        }),
        _ => None,
    })
}

fn executable(configured: Option<&OsStr>, home: &Path) -> Result<PathBuf, String> {
    let candidates = if cfg!(windows) {
        let mut paths = vec![home.join(".local/bin/claude.exe")];
        for (var, relative) in [
            ("APPDATA", "npm/claude.cmd"),
            ("LOCALAPPDATA", "Programs/claude/claude.exe"),
        ] {
            paths.extend(env::var_os(var).map(|base| PathBuf::from(base).join(relative)));
        }
        paths
    } else {
        vec![
            home.join(".local/bin/claude"),
            "/opt/homebrew/bin/claude".into(),
            "/usr/local/bin/claude".into(),
        ]
    };
    resolve_cli(configured, "claude", candidates)
}

pub fn fetch(
    configured: Option<&OsStr>,
    home: &Path,
    config: &Path,
    timeout: Duration,
) -> Result<ClaudeAccountStatus, String> {
    let executable = executable(configured, home)?;
    let (exit, data) = run_cli(
        &executable,
        &["auth", "status"],
        Some(("CLAUDE_CONFIG_DIR", config)),
        timeout,
        || false,
    )?;
    let mut status: ClaudeAccountStatus =
        serde_json::from_slice(data.as_deref().unwrap_or_default())
            .map_err(|_| "Claude Code returned an unrecognized authentication status.")?;
    if !exit.success() && status.logged_in {
        return Err("Claude Code could not read authentication status.".into());
    }
    if status.config_directory.is_none() {
        status.config_directory = Some(config.to_string_lossy().into_owned());
    }
    Ok(status)
}

pub fn login_claude_account(
    configured: Option<&OsStr>,
    home: &Path,
    config: &Path,
    cancelled: impl Fn() -> bool,
) -> Result<(), String> {
    let executable = executable(configured, home)?;
    let (status, _) = run_cli(
        &executable,
        &["auth", "login"],
        Some(("CLAUDE_CONFIG_DIR", config)),
        Duration::from_secs(300),
        cancelled,
    )?;
    if status.success() {
        Ok(())
    } else {
        Err("Claude Code login failed.".into())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use super::*;

    #[test]
    fn auth_status_uses_config_directory_and_accepts_signed_out_exit() {
        let fixture = tempfile::tempdir().unwrap();
        let binary = fixture.path().join("claude");
        fs::write(&binary, r#"#!/bin/sh
test "$1 $2" = 'auth status' || exit 2
case "$CLAUDE_CONFIG_DIR" in
  */work) printf '%s\n' '{"loggedIn":true,"loginExpiresAt":1800000000000,"subscriptionType":"pro"}' ;;
  */personal) printf '%s\n' '{"loggedIn":false}'; exit 1 ;;
  *) exit 2 ;;
esac
"#).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        let status = fetch(
            Some(binary.as_os_str()),
            fixture.path(),
            &fixture.path().join("work"),
            Duration::from_secs(1),
        )
        .unwrap();
        assert!(status.logged_in);
        assert_eq!(status.login_expires_at.unwrap().timestamp(), 1_800_000_000);
        let status = fetch(
            Some(binary.as_os_str()),
            fixture.path(),
            &fixture.path().join("personal"),
            Duration::from_secs(1),
        )
        .unwrap();
        assert!(!status.logged_in);
    }
}
