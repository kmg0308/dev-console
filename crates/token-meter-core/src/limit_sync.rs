use std::{collections::BTreeMap, path::Path};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    account::{CodexAccountIdentity, CodexAccountUsage, CodexResetCreditSummary},
    cache::TokenEventCache,
    claude_account::ClaudeAccountStatus,
    settings::AccountProvider,
    sync::{
        SyncError, limit_file_stamp, privacy_hash, read_limit_file, safe_device_file_name,
        verified_direct_paths, write_limit_file,
    },
};

const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitWindow {
    pub key: String,
    pub label: String,
    pub duration_minutes: i64,
    pub used_percent: i64,
    pub resets_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitSnapshot {
    pub fetched_at: DateTime<Utc>,
    pub windows: Vec<LimitWindow>,
    pub reset_credits: Option<CodexResetCreditSummary>,
}

impl From<CodexAccountUsage> for LimitSnapshot {
    fn from(usage: CodexAccountUsage) -> Self {
        let windows = [
            ("five-hour", "5 hours", usage.five_hour_window),
            ("weekly", "7 days", usage.seven_day_window),
        ]
        .into_iter()
        .filter_map(|(key, label, window)| {
            window.map(|window| LimitWindow {
                key: key.into(),
                label: label.into(),
                duration_minutes: window.window_duration_minutes,
                used_percent: window.used_percent,
                resets_at: Some(window.resets_at),
            })
        })
        .collect();
        Self {
            fetched_at: usage.fetched_at,
            windows,
            reset_credits: usage.reset_credits,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalAccountStatus {
    pub fetched_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_key: Option<String>,
    pub limits: Option<LimitSnapshot>,
    pub codex_identity: Option<CodexAccountIdentity>,
    pub claude: Option<ClaudeAccountStatus>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitSample {
    pub fetched_at: DateTime<Utc>,
    pub used_percent: i64,
    pub resets_at: Option<DateTime<Utc>>,
}

pub type LimitHistory = BTreeMap<String, Vec<LimitSample>>;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct SharedLimitAccount {
    pub provider: AccountProvider,
    pub sync_account_key: String,
    pub display_label: String,
    pub snapshot: LimitSnapshot,
    pub history: LimitHistory,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct DeviceLimits {
    schema_version: u32,
    pub device_id: String,
    pub device_name: String,
    pub accounts: Vec<SharedLimitAccount>,
}

impl DeviceLimits {
    pub fn new(device_id: String, device_name: String, accounts: Vec<SharedLimitAccount>) -> Self {
        Self {
            schema_version: 1,
            device_id,
            device_name,
            accounts,
        }
    }

    pub fn publish(&self, folder: &Path) -> Result<(), SyncError> {
        let path = folder.join("limits").join(file_name(&self.device_id));
        let data = serde_json::to_vec(self)?;
        if data.len() as u64 > MAX_FILE_BYTES {
            return Err(std::io::Error::other("TokenMeter limits file is too large").into());
        }
        if read_limit_file(&path, MAX_FILE_BYTES)
            .ok()
            .flatten()
            .as_deref()
            == Some(&data)
        {
            return Ok(());
        }
        write_limit_file(&path, &data)
    }

    pub fn read_remote(
        folder: &Path,
        local_id: &str,
        now: DateTime<Utc>,
        cache: Option<&TokenEventCache>,
    ) -> Vec<Self> {
        let paths = verified_direct_paths(&folder.join("limits"), "limits", "json", || Ok(()))
            .unwrap_or_default();
        let local = file_name(local_id);
        paths
            .into_iter()
            .filter(|path| path.file_name().is_none_or(|name| name != local.as_str()))
            .filter_map(|path| Self::load_remote(&path, local_id, now, cache))
            .collect()
    }

    fn load_remote(
        path: &Path,
        local_id: &str,
        now: DateTime<Utc>,
        cache: Option<&TokenEventCache>,
    ) -> Option<Self> {
        let stamp = limit_file_stamp(path).ok()?;
        let since = now - Duration::days(7);
        let prefix = format!("remote:{}", privacy_hash(&path.to_string_lossy()));
        let cached = cache.and_then(|cache| {
            cache
                .provider_value::<CachedLimitFile>(AccountProvider::Codex, &prefix)
                .ok()
                .flatten()
        });
        if let Some(mut cached) = cached
            && (stamp.is_none() || stamp.as_ref() == Some(&cached.stamp))
            && let Some(cache) = cache
        {
            for account in &mut cached.device.accounts {
                account.history = cache
                    .provider_history(
                        account.provider,
                        &format!("{prefix}:{}", account.sync_account_key),
                        since,
                    )
                    .ok()?;
            }
            return Some(cached.device);
        }

        let stamp = stamp?;
        let data = read_limit_file(path, MAX_FILE_BYTES).ok()??;
        let mut device: Self = serde_json::from_slice(&data).ok()?;
        if device.schema_version != 1
            || device.device_id == local_id
            || path
                .file_name()
                .is_none_or(|name| name != file_name(&device.device_id).as_str())
        {
            return None;
        }
        device.accounts.retain_mut(|account| {
            if account.sync_account_key.len() != 64
                || !account
                    .sync_account_key
                    .bytes()
                    .all(|c| c.is_ascii_hexdigit())
                || account.snapshot.fetched_at > now + Duration::minutes(5)
                || account
                    .snapshot
                    .windows
                    .iter()
                    .any(|window| !(0..=100).contains(&window.used_percent))
            {
                return false;
            }
            for samples in account.history.values_mut() {
                samples.retain(|sample| {
                    (0..=100).contains(&sample.used_percent)
                        && sample.fetched_at >= since
                        && sample.fetched_at <= now + Duration::minutes(5)
                });
            }
            true
        });
        if let Some(cache) = cache {
            let mut metadata = device.clone();
            let mut complete = true;
            for (entry, account) in metadata.accounts.iter_mut().zip(&mut device.accounts) {
                entry.history.clear();
                let id = format!("{prefix}:{}", account.sync_account_key);
                if cache
                    .record_provider(
                        account.provider,
                        &id,
                        account.snapshot.fetched_at,
                        &entry.snapshot,
                        &account.history,
                        false,
                    )
                    .is_ok()
                    && let Ok(history) = cache.provider_history(account.provider, &id, since)
                {
                    account.history = history;
                } else {
                    complete = false;
                }
            }
            if complete {
                let _ = cache.record_provider(
                    AccountProvider::Codex,
                    &prefix,
                    now,
                    &CachedLimitFile {
                        stamp,
                        device: metadata,
                    },
                    &LimitHistory::new(),
                    false,
                );
            }
        }
        Some(device)
    }
}

#[derive(Serialize, Deserialize)]
struct CachedLimitFile {
    stamp: String,
    device: DeviceLimits,
}

fn file_name(device_id: &str) -> String {
    format!("{}.json", safe_device_file_name(device_id))
}

pub fn sync_account_key(provider: AccountProvider, identity: &str) -> String {
    privacy_hash(&format!(
        "token-meter:{}:{}",
        provider.as_str(),
        identity.trim().to_lowercase()
    ))
}

pub fn merge_history(left: &mut LimitHistory, right: LimitHistory) {
    for (key, samples) in right {
        let target = left.entry(key).or_default();
        let mut minutes = BTreeMap::new();
        for sample in std::mem::take(target).into_iter().chain(samples) {
            let minute = sample.fetched_at.timestamp().div_euclid(60);
            let current = minutes.entry(minute).or_insert_with(|| sample.clone());
            if sample.fetched_at > current.fetched_at {
                *current = sample;
            }
        }
        target.extend(minutes.into_values());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_limits_keep_device_ledgers_separate_and_skip_corrupt_neighbors() {
        let folder = tempfile::tempdir().unwrap();
        let devices = folder.path().join("devices");
        std::fs::create_dir(&devices).unwrap();
        let ledger = devices.join("mac.jsonl");
        std::fs::write(&ledger, "ledger").unwrap();
        let now = Utc::now();
        let key = sync_account_key(AccountProvider::Codex, "private@example.test");
        let local = LocalAccountStatus {
            codex_identity: Some(CodexAccountIdentity {
                account_id: Some("private-account".into()),
                user_id: Some("private-user".into()),
                email: Some("private@example.test".into()),
                plan_type: None,
                workspace_name: None,
            }),
            limits: Some(LimitSnapshot {
                fetched_at: now,
                windows: vec![],
                reset_credits: None,
            }),
            ..Default::default()
        };
        let entry = SharedLimitAccount {
            provider: AccountProvider::Codex,
            sync_account_key: key,
            display_label: "Work".into(),
            snapshot: local.limits.unwrap(),
            history: LimitHistory::new(),
        };
        let writer = DeviceLimits::new("win".into(), "Windows PC".into(), vec![entry]);
        writer.publish(folder.path()).unwrap();
        let limits = folder.path().join("limits");
        std::fs::write(limits.join("incomplete.json"), "{").unwrap();
        let raw = std::fs::read_to_string(limits.join("win.json")).unwrap();
        for forbidden in [
            "private@example.test",
            "private-account",
            "configDirectory",
            "dataDir",
            "auth.json",
            "token",
        ] {
            assert!(!raw.contains(forbidden));
        }
        let remote = DeviceLimits::read_remote(folder.path(), "mac", now, None);
        assert_eq!(remote.len(), 1);
        assert_eq!(remote[0].device_name, "Windows PC");
        assert_eq!(remote[0].accounts[0].display_label, "Work");
        assert!(DeviceLimits::read_remote(folder.path(), "win", now, None).is_empty());
        assert_eq!(std::fs::read_to_string(ledger).unwrap(), "ledger");
    }

    #[cfg(unix)]
    #[test]
    fn limits_reject_symlinked_collection_and_destination() {
        use std::os::unix::fs::symlink;

        let folder = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let limits = folder.path().join("limits");
        symlink(outside.path(), &limits).unwrap();
        let writer = DeviceLimits::new("mac".into(), "Mac".into(), vec![]);
        assert!(writer.publish(folder.path()).is_err());
        std::fs::remove_file(&limits).unwrap();
        std::fs::create_dir(&limits).unwrap();
        let victim = outside.path().join("victim");
        std::fs::write(&victim, "private").unwrap();
        symlink(&victim, limits.join("mac.json")).unwrap();
        assert!(writer.publish(folder.path()).is_err());
        assert_eq!(std::fs::read_to_string(victim).unwrap(), "private");
    }
}
