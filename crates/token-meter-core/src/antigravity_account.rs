use std::{env, ffi::OsStr, path::PathBuf, time::Duration};

use chrono::Utc;
use serde::Deserialize;

use crate::{
    limit_sync::{LimitSnapshot, LimitWindow},
    process_util::{resolve_cli, run_cli},
};

pub fn fetch(
    executable: Option<&OsStr>,
    home: &std::path::Path,
    timeout: Duration,
) -> Result<LimitSnapshot, String> {
    let candidates = if cfg!(windows) {
        env::var_os("LOCALAPPDATA")
            .into_iter()
            .map(|base| PathBuf::from(base).join("agy/bin/agy.exe"))
            .collect()
    } else {
        vec![
            home.join(".local/bin/agy"),
            "/opt/homebrew/bin/agy".into(),
            "/usr/local/bin/agy".into(),
        ]
    };
    let executable = resolve_cli(executable, "agy", candidates)?;
    let (status, data) = run_cli(&executable, &["usage", "--json"], None, timeout, || false)?;
    if !status.success() {
        return Err("Antigravity could not read usage. Check the active CLI login.".into());
    }
    parse(data.as_deref().unwrap_or_default())
}

fn parse(data: &[u8]) -> Result<LimitSnapshot, String> {
    use serde_json::Value;
    let invalid = || "Antigravity returned an unrecognized usage response.".to_owned();
    let value: Value = serde_json::from_slice(data).map_err(|_| invalid())?;
    #[derive(Deserialize)]
    struct Group {
        name: String,
        buckets: Vec<Bucket>,
    }
    #[derive(Deserialize)]
    struct Bucket {
        id: Option<String>,
        window: String,
        remaining_fraction: Option<f64>,
        reset_time: Option<chrono::DateTime<Utc>>,
    }
    let groups = value
        .pointer("/command/data/groups")
        .or_else(|| value.get("groups"))
        .ok_or_else(invalid)?;
    let groups: Vec<Group> = serde_json::from_value(groups.clone()).map_err(|_| invalid())?;
    let windows = groups
        .into_iter()
        .flat_map(|group| {
            group.buckets.into_iter().filter_map(move |bucket| {
                let duration_minutes = match bucket.window.as_str() {
                    "5h" => 300,
                    "weekly" | "7d" => 10_080,
                    _ => return None,
                };
                let remaining = bucket
                    .remaining_fraction
                    .filter(|value| (0.0..=1.0).contains(value))?;
                Some(LimitWindow {
                    key: bucket
                        .id
                        .unwrap_or_else(|| format!("{}:{}", group.name, bucket.window)),
                    label: group.name.clone(),
                    duration_minutes,
                    used_percent: ((1.0 - remaining) * 100.0).round() as i64,
                    resets_at: bucket.reset_time,
                })
            })
        })
        .collect();
    Ok(LimitSnapshot {
        fetched_at: Utc::now(),
        windows,
        reset_credits: None,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_cli_envelope_and_optional_reset() {
        let response = br#"{"command":{"data":{"groups":[{"name":"Gemini","buckets":[
            {"id":"gemini-week","window":"weekly","remaining_fraction":0.65,"reset_time":"2026-12-21T00:00:00Z"},
            {"id":"gemini-short","window":"5h","remaining_fraction":1}
        ]}]}}}"#;
        let snapshot = super::parse(response).unwrap();
        assert_eq!(snapshot.windows[0].used_percent, 35);
        assert_eq!(snapshot.windows[0].duration_minutes, 10_080);
        assert!(snapshot.windows[1].resets_at.is_none());
    }
}
