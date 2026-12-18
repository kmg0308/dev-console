use super::*;
use std::sync::atomic::AtomicBool;
use token_meter_core::{
    account_service::{fetch_codex_profile, login_codex_account},
    antigravity_account, claude_account,
    limit_sync::{
        LimitHistory, LimitSample, LocalAccountStatus, SharedLimitAccount, merge_history,
        sync_account_key,
    },
    models::TokenSource,
    settings::{AccountProvider, ProviderAccountProfile},
    sync::privacy_hash,
};

type AccountKey = (AccountProvider, String);
pub(super) type AccountLogins = Mutex<BTreeMap<AccountKey, Arc<AtomicBool>>>;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderAccounts {
    accounts: Vec<AccountView>,
    active_accounts: BTreeMap<AccountProvider, String>,
    antigravity_active_login_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountView {
    #[serde(flatten)]
    profile: ProviderAccountProfile,
    #[serde(flatten)]
    status: LocalAccountStatus,
    history: LimitHistory,
    remote_device: Option<String>,
    activity: Option<AccountActivity>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountActivity {
    five_hour: String,
    weekly: String,
}

fn profile(
    settings: &TokenMeterSettings,
    provider: AccountProvider,
    id: &str,
) -> Result<ProviderAccountProfile, String> {
    settings
        .profiles(provider)
        .find(|profile| profile.id == id)
        .ok_or_else(|| "The local account was not found.".into())
}

fn account_file_key(provider: AccountProvider, id: &str) -> String {
    format!(
        "provider-{}",
        privacy_hash(&format!("{}:{id}", provider.as_str()))
    )
}

pub(super) fn profile_overlaps_sync(profile: &Path, folder: &Path) -> bool {
    let profile = fs::canonicalize(profile).unwrap_or_else(|_| profile.to_owned());
    let folder = fs::canonicalize(folder).unwrap_or_else(|_| folder.to_owned());
    profile
        .ancestors()
        .any(|parent| crate::platform_paths_equal(parent, &folder))
        || folder
            .ancestors()
            .any(|parent| crate::platform_paths_equal(parent, &profile))
}

fn active_ag(settings: &TokenMeterSettings) -> &str {
    settings
        .antigravity_active_login_id
        .as_deref()
        .unwrap_or("default")
}

fn label_text(label: &str) -> Result<String, String> {
    let label = label.trim();
    if label.is_empty() || label.chars().count() > 80 || label.chars().any(char::is_control) {
        return Err("Enter an account label between 1 and 80 characters.".into());
    }
    Ok(label.into())
}

impl TokenMeterState {
    fn account_access(&self) -> Result<(), String> {
        if self.source_isolation_root.is_some() {
            return Err("Provider accounts are disabled in updater QA.".into());
        }
        Ok(())
    }

    pub(super) fn profile_dir(
        &self,
        settings: &TokenMeterSettings,
        profile: &ProviderAccountProfile,
    ) -> Option<PathBuf> {
        if let Some(path) = &profile.data_dir {
            return Some(path.into());
        }
        match profile.provider {
            AccountProvider::Codex => self.codex_home(settings),
            AccountProvider::Claude => settings
                .claude_projects_path
                .as_deref()
                .and_then(|path| Path::new(path).parent().map(Path::to_owned))
                .or_else(|| self.claude_home_env.clone())
                .or_else(|| self.default_source_path(".claude")),
            AccountProvider::Antigravity => settings
                .antigravity_brain_path
                .as_ref()
                .map(PathBuf::from)
                .or_else(|| self.default_source_path(".gemini/antigravity/brain")),
        }
    }

    fn change_profiles<T>(
        &self,
        invalidate_scan: bool,
        edit: impl FnOnce(&mut TokenMeterSettings) -> Result<T, String>,
    ) -> Result<T, String> {
        self.account_access()?;
        if invalidate_scan {
            self.cancel_scan();
        }
        self.with_lock(|state| {
            let value = state.with_settings(|settings| {
                let value = edit(settings)?;
                settings
                    .save(&state.settings_path())
                    .map_err(string_error)?;
                Ok(value)
            })?;
            if invalidate_scan {
                state.invalidate_dashboard_data()?;
            }
            Ok(value)
        })
    }

    fn with_profile(
        &self,
        provider: AccountProvider,
        account_id: &str,
        edit: impl FnOnce(&mut ProviderAccountProfile) -> Result<(), String>,
    ) -> Result<(), String> {
        self.change_profiles(false, |settings| {
            let mut updated = profile(settings, provider, account_id)?;
            edit(&mut updated)?;
            settings
                .accounts
                .retain(|entry| entry.provider != provider || entry.id != account_id);
            settings.accounts.push(updated);
            Ok(())
        })
    }

    fn profile_config_key(
        &self,
        settings: &TokenMeterSettings,
        profile: &ProviderAccountProfile,
    ) -> Option<String> {
        if profile.provider == AccountProvider::Antigravity {
            return None;
        }
        let path = self.profile_dir(settings, profile)?;
        let path = fs::canonicalize(&path).unwrap_or(path);
        let text = path.to_string_lossy();
        #[cfg(windows)]
        let text = text.to_lowercase();
        Some(privacy_hash(&text))
    }

    fn force_account_sample(&self, provider: AccountProvider, id: &str) -> Result<(), String> {
        let file_key = account_file_key(provider, id);
        let _ = fs::remove_file(self.data_dir.join(format!("{file_key}.retry")));
        if self.cache_path().exists() {
            TokenEventCache::open_or_create(&self.cache_path())
                .map_err(string_error)?
                .mark_provider_due(provider, id)
                .map_err(string_error)?;
        }
        Ok(())
    }

    fn fetch_profile(
        &self,
        settings: &TokenMeterSettings,
        profile: &ProviderAccountProfile,
        previous: &mut LocalAccountStatus,
    ) -> Result<Option<token_meter_core::account::CodexAccountUsage>, String> {
        let directory = self.profile_dir(settings, profile);
        let timeout = Duration::from_secs(8);
        match profile.provider {
            AccountProvider::Codex => {
                let result = fetch_codex_profile(
                    self.account_executable(settings),
                    directory.as_deref(),
                    timeout,
                )
                .map_err(string_error)?;
                if let Some(identity) = result.identity {
                    previous.codex_identity = Some(identity);
                }
                let usage = result.usage.map_err(|error| match error {
                    // The app-server's message is arbitrary server output.
                    token_meter_core::account_service::CodexAccountUsageServiceError::Response(
                        _,
                    ) => "Codex could not read limits. Check the CLI login.".into(),
                    _ => string_error(error),
                })?;
                previous.limits = Some(usage.clone().into());
                Ok(Some(usage))
            }
            AccountProvider::Antigravity => {
                previous.limits = Some(antigravity_account::fetch(
                    settings
                        .antigravity_executable_path
                        .as_deref()
                        .map(OsStr::new),
                    &self.home_dir,
                    timeout,
                )?);
                Ok(None)
            }
            AccountProvider::Claude => {
                previous.claude = Some(claude_account::fetch(
                    settings.claude_executable_path.as_deref().map(OsStr::new),
                    &self.home_dir,
                    directory
                        .as_deref()
                        .ok_or("Claude configuration directory is unavailable.")?,
                    timeout,
                )?);
                Ok(None)
            }
        }
    }

    fn sample_profile(
        &self,
        settings: &TokenMeterSettings,
        profile: &ProviderAccountProfile,
        background: bool,
    ) -> Result<(), String> {
        let provider = profile.provider;
        let id = &profile.id;
        let file_key = account_file_key(provider, id);
        let lock = self.lock_file(&format!("{file_key}.lock"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => return Ok(()),
            Err(error) => return Err(string_error(error)),
        }
        let retry_path = self.data_dir.join(format!("{file_key}.retry"));
        let retry = fs::read_to_string(&retry_path)
            .ok()
            .and_then(|text| text.parse::<u64>().ok())
            .unwrap_or(0);
        let cache = TokenEventCache::open_or_create(&self.cache_path()).map_err(string_error)?;
        let mut status: LocalAccountStatus = cache
            .provider_value(provider, id)
            .map_err(string_error)?
            .unwrap_or_default();
        let config_key = self.profile_config_key(settings, profile);
        let changed = status.config_key.is_some() && status.config_key != config_key;
        if changed {
            status = LocalAccountStatus::default();
        } else {
            if fs::metadata(&retry_path)
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age < Duration::from_secs(retry))
            {
                return Ok(());
            }
        }
        status.config_key = config_key;
        let now = Utc::now();
        if status.fetched_at.is_some_and(|time| {
            time <= now && time.timestamp().div_euclid(60) == now.timestamp().div_euclid(60)
        }) {
            return Ok(());
        }
        if background && provider == AccountProvider::Claude {
            return Ok(());
        }
        let previous_identity = status.codex_identity.clone();
        let result = self.fetch_profile(settings, profile, &mut status);
        let mut legacy = None;
        status.error = match result {
            Ok(usage) => {
                legacy = usage;
                let _ = fs::remove_file(&retry_path);
                None
            }
            Err(error) => {
                let _ = fs::write(
                    &retry_path,
                    retry.saturating_mul(2).clamp(120, 960).to_string(),
                );
                Some(error)
            }
        };
        status.fetched_at = Some(Utc::now());
        let history = status
            .limits
            .as_ref()
            .filter(|_| status.error.is_none())
            .map_or_else(LimitHistory::new, |limits| {
                limits
                    .windows
                    .iter()
                    .filter(|window| window.duration_minutes == 10_080)
                    .map(|window| {
                        (
                            window.key.clone(),
                            vec![LimitSample {
                                fetched_at: limits.fetched_at,
                                used_percent: window.used_percent,
                                resets_at: window.resets_at,
                            }],
                        )
                    })
                    .collect()
            });
        self.with_settings(|current| {
            let same_profile = current.profiles(provider).any(|candidate| {
                candidate.id == *id
                    && self.profile_dir(current, &candidate) == self.profile_dir(settings, profile)
            });
            let source_paths_match = match provider {
                AccountProvider::Codex => {
                    current.codex_executable_path == settings.codex_executable_path
                }
                AccountProvider::Antigravity => {
                    current.antigravity_executable_path == settings.antigravity_executable_path
                        && active_ag(current) == id
                }
                AccountProvider::Claude => {
                    current.claude_executable_path == settings.claude_executable_path
                }
            };
            if !same_profile || !source_paths_match {
                return Ok(());
            }
            let identity_changed = if let (Some(before), Some(after)) =
                (previous_identity.as_ref(), status.codex_identity.as_ref())
            {
                before
                    .account_id
                    .as_ref()
                    .zip(after.account_id.as_ref())
                    .is_some_and(|(a, b)| a != b)
                    || before
                        .email
                        .as_ref()
                        .zip(after.email.as_ref())
                        .is_some_and(|(a, b)| !a.eq_ignore_ascii_case(b))
            } else {
                false
            };
            if changed || identity_changed {
                cache.clear_provider(provider, id).map_err(string_error)?;
                if status.error.is_some() {
                    status.limits = None;
                }
            }
            cache
                .record_provider(
                    provider,
                    id,
                    status.fetched_at.unwrap_or(now),
                    &status,
                    &history,
                )
                .map_err(string_error)?;
            if id == "default"
                && let Some(usage) = legacy
            {
                cache.record_account_usage(&usage).map_err(string_error)?;
            }
            Ok(())
        })
    }

    pub(super) fn sample_providers(
        &self,
        provider: Option<AccountProvider>,
        background: bool,
    ) -> Result<(), String> {
        self.account_access()?;
        let settings = self.load_settings()?;
        let profiles = AccountProvider::ALL
            .into_iter()
            .filter(|value| provider.is_none_or(|filter| filter == *value))
            .filter(|value| !background || *value != AccountProvider::Claude)
            .flat_map(|provider| settings.profiles(provider))
            .filter(|profile| {
                profile.provider != AccountProvider::Antigravity
                    || profile.id == active_ag(&settings)
            })
            .collect::<Vec<_>>();
        let mut first_error = None;
        for batch in profiles.chunks(6) {
            std::thread::scope(|scope| {
                let settings = &settings;
                let workers = batch
                    .iter()
                    .map(|profile| {
                        scope.spawn(move || self.sample_profile(settings, profile, background))
                    })
                    .collect::<Vec<_>>();
                for worker in workers {
                    if let Err(error) = worker
                        .join()
                        .unwrap_or_else(|_| Err("Account sampling failed.".into()))
                    {
                        first_error.get_or_insert(error);
                    }
                }
            });
        }
        let cache = TokenEventCache::open_or_create(&self.cache_path()).map_err(string_error)?;
        self.sync_limits(&self.load_settings()?, &cache);
        first_error.map_or(Ok(()), Err)
    }

    pub(super) fn sync_limits(&self, settings: &TokenMeterSettings, cache: &TokenEventCache) {
        if self.source_isolation_root.is_some() {
            return;
        }
        let Some(folder) = sync_folder(settings) else {
            return;
        };
        let Ok(lock) = self.lock_file("limits.lock") else {
            return;
        };
        if lock.try_lock().is_err() {
            return;
        }
        let since = Utc::now() - ChronoDuration::days(7);
        let mut accounts = BTreeMap::<AccountKey, SharedLimitAccount>::new();
        for provider in AccountProvider::ALL {
            for profile in settings.profiles(provider) {
                if let Ok(Some(status)) =
                    cache.provider_value::<LocalAccountStatus>(provider, &profile.id)
                    && (status.config_key.is_none()
                        || status.config_key == self.profile_config_key(settings, &profile))
                    && let Some(key) = profile_key(&profile, &status, &settings.local_device_id)
                    && let Some(snapshot) = status.limits
                    && let Ok(history) = cache.provider_history(provider, &profile.id, since)
                {
                    let account = SharedLimitAccount {
                        provider,
                        sync_account_key: key.clone(),
                        display_label: profile.label,
                        snapshot,
                        history,
                    };
                    match accounts.entry((provider, key)) {
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            entry.insert(account);
                        }
                        std::collections::btree_map::Entry::Occupied(mut entry) => {
                            merge_shared(entry.get_mut(), account);
                        }
                    }
                }
            }
        }
        let store = self.limit_store(settings, folder, cache);
        let _ = store.publish_limits(accounts.into_values().collect());
        store.remote_limits(Utc::now());
    }

    fn limit_store<'a>(
        &self,
        settings: &TokenMeterSettings,
        folder: &Path,
        cache: &'a TokenEventCache,
    ) -> TokenSyncStore<'a> {
        TokenSyncStore::new(
            folder,
            TokenDeviceMetadata::new(&settings.local_device_id, &self.local_device_name),
        )
        .with_cache(cache)
    }

    fn provider_accounts(
        &self,
        provider: Option<AccountProvider>,
    ) -> Result<ProviderAccounts, String> {
        self.account_access()?;
        let settings = self.load_settings()?;
        let cache = TokenEventCache::open_or_create(&self.cache_path()).map_err(string_error)?;
        let now = Utc::now();
        let since = now - ChronoDuration::days(7);
        let mut views = Vec::new();
        let devices = sync_folder(&settings).map_or_else(Vec::new, |folder| {
            self.limit_store(&settings, folder, &cache)
                .remote_limits(now)
        });
        let mut shared = BTreeMap::<AccountKey, (SharedLimitAccount, String)>::new();
        for device in devices {
            for account in device
                .accounts
                .into_iter()
                .filter(|entry| provider.is_none_or(|provider| entry.provider == provider))
            {
                let key = (account.provider, account.sync_account_key.clone());
                if let Some((existing, origin)) = shared.get_mut(&key) {
                    if merge_shared(existing, account) {
                        origin.clone_from(&device.device_name);
                    }
                } else {
                    shared.insert(key, (account, device.device_name.clone()));
                }
            }
        }

        let has_claude = provider.is_none_or(|provider| provider == AccountProvider::Claude);
        let mut claude_activity = BTreeMap::<String, (i64, i64)>::new();
        if has_claude {
            for event in cache
                .events(Some(since))
                .map_err(string_error)?
                .into_iter()
                .filter(|event| event.source == TokenSource::Claude)
            {
                let totals = claude_activity
                    .entry(event.account_id.unwrap_or_else(|| "default".into()))
                    .or_default();
                totals.1 = totals.1.saturating_add(event.usage.total);
                if event.timestamp >= now - ChronoDuration::hours(5) {
                    totals.0 = totals.0.saturating_add(event.usage.total);
                }
            }
        }
        let mut linked = BTreeSet::new();
        for provider in AccountProvider::ALL
            .into_iter()
            .filter(|value| provider.is_none_or(|filter| filter == *value))
        {
            for mut profile in settings.profiles(provider) {
                let mut status: LocalAccountStatus = cache
                    .provider_value(provider, &profile.id)
                    .map_err(string_error)?
                    .unwrap_or_default();
                let mut history = if status.config_key.is_some()
                    && status.config_key != self.profile_config_key(&settings, &profile)
                {
                    status = LocalAccountStatus::default();
                    LimitHistory::new()
                } else {
                    cache
                        .provider_history(provider, &profile.id, since)
                        .map_err(string_error)?
                };
                let key = profile_key(&profile, &status, &settings.local_device_id);
                if let Some(key) = key.map(|key| (provider, key))
                    && let Some((remote, _)) = shared.get(&key)
                {
                    linked.insert(key);
                    merge_history(&mut history, remote.history.clone());
                    if status
                        .limits
                        .as_ref()
                        .is_none_or(|local| remote.snapshot.fetched_at > local.fetched_at)
                    {
                        status.limits = Some(remote.snapshot.clone());
                    }
                }
                if let Some(identity) = status.codex_identity.as_ref() {
                    profile.email.clone_from(&identity.email);
                    profile.external_account_id.clone_from(&identity.account_id);
                    profile.plan_type.clone_from(&identity.plan_type);
                } else if let Some(claude) = status.claude.as_ref() {
                    profile.email.clone_from(&claude.email);
                    profile.plan_type.clone_from(&claude.subscription_type);
                }
                let activity = (provider == AccountProvider::Claude).then(|| {
                    let (short, weekly) = claude_activity
                        .get(&profile.id)
                        .copied()
                        .unwrap_or_default();
                    AccountActivity {
                        five_hour: short.to_string(),
                        weekly: weekly.to_string(),
                    }
                });
                profile.data_dir = self
                    .profile_dir(&settings, &profile)
                    .map(|path| path.to_string_lossy().into_owned());
                status.config_key = None;
                views.push(AccountView {
                    profile,
                    status,
                    history,
                    remote_device: None,
                    activity,
                });
            }
        }
        for (key, (account, origin)) in shared {
            if linked.contains(&key) {
                continue;
            }
            let mut profile = ProviderAccountProfile::default_for(account.provider);
            profile.id = format!("remote:{}", account.sync_account_key);
            profile.label = account.display_label;
            views.push(AccountView {
                profile,
                status: LocalAccountStatus {
                    limits: Some(account.snapshot),
                    ..Default::default()
                },
                history: account.history,
                remote_device: Some(origin),
                activity: None,
            });
        }
        Ok(ProviderAccounts {
            accounts: views,
            active_accounts: settings.active_accounts.clone(),
            antigravity_active_login_id: active_ag(&settings).into(),
        })
    }
}

fn merge_shared(existing: &mut SharedLimitAccount, incoming: SharedLimitAccount) -> bool {
    merge_history(&mut existing.history, incoming.history);
    if incoming.snapshot.fetched_at <= existing.snapshot.fetched_at {
        return false;
    }
    existing.snapshot = incoming.snapshot;
    existing.display_label = incoming.display_label;
    true
}

fn sync_folder(settings: &TokenMeterSettings) -> Option<&Path> {
    settings
        .sync_folder_path
        .as_deref()
        .filter(|path| invalid_sync_folder_status(path).is_none())
        .map(Path::new)
        .filter(|path| path.is_dir())
}

fn profile_key(
    profile: &ProviderAccountProfile,
    status: &LocalAccountStatus,
    device_id: &str,
) -> Option<String> {
    let provider = profile.provider;
    match provider {
        AccountProvider::Claude => None,
        AccountProvider::Codex => {
            let identity = status.codex_identity.as_ref();
            let external = identity
                .and_then(|identity| identity.account_id.as_deref().or(identity.email.as_deref()))
                .or(profile.external_account_id.as_deref())
                .or(profile.email.as_deref());
            Some(sync_account_key(
                provider,
                profile
                    .sync_key
                    .as_deref()
                    .or(external)
                    .unwrap_or(&format!("{device_id}:{}", profile.id)),
            ))
        }
        AccountProvider::Antigravity => Some(sync_account_key(
            provider,
            profile.sync_key.as_deref().unwrap_or_else(|| {
                if profile.id == "default" && profile.label == "Default" {
                    device_id
                } else {
                    &profile.label
                }
            }),
        )),
    }
}

#[tauri::command]
pub async fn token_meter_provider_accounts(
    app: AppHandle,
    provider: Option<AccountProvider>,
    refresh: Option<bool>,
) -> Result<ProviderAccounts, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<TokenMeterState>();
        if refresh.unwrap_or(false) {
            state.sample_providers(provider, false)?;
        }
        state.provider_accounts(provider)
    })
    .await
    .map_err(string_error)?
}

#[tauri::command(async)]
pub fn token_meter_select_account(
    state: State<'_, TokenMeterState>,
    provider: AccountProvider,
    account_id: String,
) -> Result<(), String> {
    state.account_access()?;
    if account_id.starts_with("remote:") {
        if !state
            .provider_accounts(Some(provider))?
            .accounts
            .iter()
            .any(|account| account.profile.id == account_id)
        {
            return Err("The synced account is unavailable.".into());
        }
    }
    state.change_profiles(false, |settings| {
        if !account_id.starts_with("remote:") {
            profile(settings, provider, &account_id)?;
        }
        settings.active_accounts.insert(provider, account_id);
        Ok(())
    })
}

#[tauri::command(async)]
pub fn token_meter_add_account(
    state: State<'_, TokenMeterState>,
    provider: AccountProvider,
    label: String,
    data_dir: Option<String>,
    create_managed: Option<bool>,
    sync_key: Option<String>,
) -> Result<ProviderAccountProfile, String> {
    state.add_profile(provider, label, data_dir, create_managed, sync_key)
}

impl TokenMeterState {
    fn add_profile(
        &self,
        provider: AccountProvider,
        label: String,
        data_dir: Option<String>,
        create_managed: Option<bool>,
        sync_key: Option<String>,
    ) -> Result<ProviderAccountProfile, String> {
        let label = label_text(&label)?;
        let sync_key = sync_key
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .map(label_text)
            .transpose()?;
        self.change_profiles(true, |settings| {
            let id = Uuid::new_v4().to_string();
            let managed = create_managed.unwrap_or(false);
            let data_dir = checked_path(data_dir, PathKind::Directory)?;
            if managed && (data_dir.is_some() || provider == AccountProvider::Antigravity) {
                return Err(
                    "Managed folders are available for Codex and Claude Code profiles.".into(),
                );
            }
            let data_dir = if managed {
                let root = self.data_dir.join("profiles").join(provider.as_str());
                let path = root.join(&id);
                if settings
                    .sync_folder_path
                    .as_deref()
                    .is_some_and(|folder| profile_overlaps_sync(&root, Path::new(folder)))
                {
                    return Err(
                        "Account folders must be outside the TokenMeter sync folder.".into(),
                    );
                }
                let mut builder = fs::DirBuilder::new();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                builder
                    .recursive(true)
                    .create(&path)
                    .map_err(string_error)?;
                Some(path.to_string_lossy().into_owned())
            } else {
                data_dir
            };
            if provider != AccountProvider::Antigravity && data_dir.is_none() {
                return Err("Choose the account’s existing configuration folder.".into());
            }
            if let Some(path) = &data_dir {
                let path = checked_profile_directory(Path::new(path))?;
                if settings.profiles(provider).any(|other| {
                    self.profile_dir(settings, &other)
                        .and_then(|other| fs::canonicalize(other).ok())
                        .is_some_and(|other| crate::platform_paths_equal(&other, &path))
                }) {
                    return Err("This folder is already connected to a profile.".into());
                }
                if settings
                    .sync_folder_path
                    .as_deref()
                    .is_some_and(|folder| profile_overlaps_sync(&path, Path::new(folder)))
                {
                    return Err(
                        "Account folders must be outside the TokenMeter sync folder.".into(),
                    );
                }
            }
            let account = ProviderAccountProfile {
                id,
                provider,
                label,
                data_dir,
                managed,
                sync_key,
                ..ProviderAccountProfile::default_for(provider)
            };
            settings
                .active_accounts
                .insert(provider, account.id.clone());
            settings.accounts.push(account.clone());
            Ok(account)
        })
    }
}

fn checked_profile_directory(path: &Path) -> Result<PathBuf, String> {
    fs::canonicalize(path)
        .ok()
        .filter(|path| path.is_dir())
        .ok_or_else(|| "The account folder is unavailable.".into())
}

#[tauri::command(async)]
pub fn token_meter_rename_account(
    state: State<'_, TokenMeterState>,
    provider: AccountProvider,
    account_id: String,
    label: String,
) -> Result<(), String> {
    state.with_profile(provider, &account_id, |profile| {
        profile.label = label_text(&label)?;
        Ok(())
    })
}

#[tauri::command(async)]
pub fn token_meter_set_account_sync_key(
    state: State<'_, TokenMeterState>,
    provider: AccountProvider,
    account_id: String,
    sync_key: Option<String>,
) -> Result<(), String> {
    state.with_profile(provider, &account_id, |profile| {
        profile.sync_key = sync_key
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .map(label_text)
            .transpose()?;
        Ok(())
    })
}

#[tauri::command(async)]
pub fn token_meter_remove_account(
    state: State<'_, TokenMeterState>,
    provider: AccountProvider,
    account_id: String,
) -> Result<(), String> {
    state.remove_profile(provider, account_id)
}

impl TokenMeterState {
    fn remove_profile(&self, provider: AccountProvider, account_id: String) -> Result<(), String> {
        self.account_access()?;
        if account_id == "default" {
            return Err("The default profile comes from Data Sources.".into());
        }
        cancel_login(self, provider, &account_id)?;
        self.change_profiles(true, |settings| {
            profile(settings, provider, &account_id)?;
            settings
                .accounts
                .retain(|account| account.provider != provider || account.id != account_id);
            if settings.active_accounts.get(&provider) == Some(&account_id) {
                settings.active_accounts.remove(&provider);
            }
            if provider == AccountProvider::Antigravity
                && settings.antigravity_active_login_id.as_ref() == Some(&account_id)
            {
                settings.antigravity_active_login_id = Some(String::new());
            }
            Ok(())
        })
    }
}

#[tauri::command(async)]
pub fn token_meter_set_antigravity_active_login(
    state: State<'_, TokenMeterState>,
    account_id: String,
) -> Result<(), String> {
    state.bind_antigravity_login(account_id)
}

impl TokenMeterState {
    fn bind_antigravity_login(&self, account_id: String) -> Result<(), String> {
        self.change_profiles(false, |settings| {
            profile(settings, AccountProvider::Antigravity, &account_id)?;
            settings.antigravity_active_login_id = Some(account_id.clone());
            Ok(())
        })?;
        self.force_account_sample(AccountProvider::Antigravity, &account_id)
    }
}

fn cancel_login(
    state: &TokenMeterState,
    provider: AccountProvider,
    id: &str,
) -> Result<(), String> {
    state.account_access()?;
    if let Some(flag) = state
        .account_logins
        .lock()
        .map_err(string_error)?
        .get(&(provider, id.into()))
    {
        flag.store(true, Ordering::Release);
    }
    Ok(())
}

#[tauri::command(async)]
pub fn token_meter_cancel_account_login(
    state: State<'_, TokenMeterState>,
    provider: AccountProvider,
    account_id: String,
) -> Result<(), String> {
    cancel_login(&state, provider, &account_id)
}

#[tauri::command]
pub async fn token_meter_login_account(
    app: AppHandle,
    provider: AccountProvider,
    account_id: String,
) -> Result<(), String> {
    let state = app.state::<TokenMeterState>();
    state.account_access()?;
    if provider == AccountProvider::Antigravity {
        return Err("Sign in using Antigravity and bind the active login to a profile.".into());
    }
    let settings = state.load_settings()?;
    let profile = profile(&settings, provider, &account_id)?;
    let path = state
        .profile_dir(&settings, &profile)
        .ok_or("The account folder is unavailable.")?;
    if let Some(folder) = settings.sync_folder_path.as_deref()
        && profile_overlaps_sync(&path, Path::new(folder))
    {
        return Err("Account folders must be outside the TokenMeter sync folder.".into());
    }
    let key = (provider, account_id);
    let flag = Arc::new(AtomicBool::new(false));
    {
        let mut logins = state.account_logins.lock().map_err(string_error)?;
        if logins.contains_key(&key) {
            return Err("Login is already in progress.".into());
        }
        logins.insert(key.clone(), flag.clone());
    }
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<TokenMeterState>();
        let cancelled = || flag.load(Ordering::Acquire);
        let result = match provider {
            AccountProvider::Codex => {
                login_codex_account(state.account_executable(&settings), &path, cancelled)
            }
            AccountProvider::Claude => claude_account::login_claude_account(
                settings.claude_executable_path.as_deref().map(OsStr::new),
                &state.home_dir,
                &path,
                cancelled,
            ),
            AccountProvider::Antigravity => unreachable!(),
        };
        state
            .account_logins
            .lock()
            .map_err(string_error)?
            .remove(&key);
        if result.is_ok() {
            state.force_account_sample(provider, &key.1)?;
        }
        result
    })
    .await
    .map_err(string_error)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use token_meter_core::limit_sync::{LimitSnapshot, LimitWindow};

    fn state(root: &Path, device: &str) -> TokenMeterState {
        let home = root.join(device).join("home");
        let mut state = TokenMeterState::new(home, root.join(device).join("data"), None);
        state.codex_home_env = None;
        state.claude_home_env = None;
        state.local_device_name = device.into();
        state
    }

    #[test]
    fn manages_profiles_binds_antigravity_and_keeps_managed_folders() {
        let root = tempfile::tempdir().unwrap();
        let state = state(root.path(), "Mac");
        let codex = state
            .add_profile(
                AccountProvider::Codex,
                "Work".into(),
                None,
                Some(true),
                None,
            )
            .unwrap();
        let path = PathBuf::from(codex.data_dir.as_deref().unwrap());
        assert!(path.is_dir());
        assert!(
            state
                .add_profile(
                    AccountProvider::Codex,
                    "Duplicate".into(),
                    codex.data_dir.clone(),
                    None,
                    None
                )
                .is_err()
        );
        assert_eq!(
            state.load_settings().unwrap().active_accounts[&AccountProvider::Codex],
            codex.id
        );
        state
            .with_profile(AccountProvider::Codex, &codex.id, |profile| {
                profile.label = "Renamed".into();
                Ok(())
            })
            .unwrap();
        assert_eq!(
            profile(
                &state.load_settings().unwrap(),
                AccountProvider::Codex,
                &codex.id
            )
            .unwrap()
            .label,
            "Renamed"
        );
        state
            .remove_profile(AccountProvider::Codex, codex.id)
            .unwrap();
        assert!(path.is_dir());
        assert!(
            !state
                .load_settings()
                .unwrap()
                .active_accounts
                .contains_key(&AccountProvider::Codex)
        );
        let ag = state
            .add_profile(
                AccountProvider::Antigravity,
                "Work".into(),
                None,
                None,
                Some("paired".into()),
            )
            .unwrap();
        state.bind_antigravity_login(ag.id.clone()).unwrap();
        assert_eq!(active_ag(&state.load_settings().unwrap()), ag.id);
        state
            .remove_profile(AccountProvider::Antigravity, ag.id)
            .unwrap();
        assert_eq!(active_ag(&state.load_settings().unwrap()), "");
    }

    #[test]
    fn merges_minute_samples_across_hosts_and_exposes_remote_only_accounts() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("sync");
        fs::create_dir(&folder).unwrap();
        let mac = state(root.path(), "Mac");
        let win = state(root.path(), "Windows PC");
        for host in [&mac, &win] {
            host.with_settings(|settings| {
                settings.sync_folder_path = Some(folder.to_string_lossy().into_owned());
                settings.save(&host.settings_path()).map_err(string_error)
            })
            .unwrap();
            host.with_profile(AccountProvider::Antigravity, "default", |profile| {
                profile.sync_key = Some("same-account".into());
                Ok(())
            })
            .unwrap();
        }
        let now = Utc::now();
        let minute =
            chrono::DateTime::from_timestamp(now.timestamp().div_euclid(60) * 60 - 60, 0).unwrap();
        let sample = |host: &TokenMeterState, provider: AccountProvider, id: &str, at, used| {
            let cache = TokenEventCache::open_or_create(&host.cache_path()).unwrap();
            let status = LocalAccountStatus {
                fetched_at: Some(at),
                limits: Some(LimitSnapshot {
                    fetched_at: at,
                    windows: vec![LimitWindow {
                        key: "weekly".into(),
                        label: "Week".into(),
                        duration_minutes: 10_080,
                        used_percent: used,
                        resets_at: None,
                    }],
                    reset_credits: None,
                }),
                ..Default::default()
            };
            let history = LimitHistory::from([(
                "weekly".into(),
                vec![LimitSample {
                    fetched_at: at,
                    used_percent: used,
                    resets_at: None,
                }],
            )]);
            cache
                .record_provider(provider, id, at, &status, &history)
                .unwrap();
        };
        sample(&mac, AccountProvider::Antigravity, "default", minute, 20);
        sample(
            &win,
            AccountProvider::Antigravity,
            "default",
            minute + ChronoDuration::seconds(10),
            60,
        );
        let remote = win
            .add_profile(
                AccountProvider::Codex,
                "Windows only".into(),
                None,
                Some(true),
                None,
            )
            .unwrap();
        sample(&win, AccountProvider::Codex, &remote.id, minute, 35);
        win.collect_usage().unwrap();

        let accounts = mac.provider_accounts(None).unwrap().accounts;
        let ag = accounts
            .iter()
            .find(|account| account.profile.provider == AccountProvider::Antigravity)
            .unwrap();
        assert_eq!(ag.history["weekly"].len(), 1);
        assert_eq!(ag.history["weekly"][0].used_percent, 60);
        assert_eq!(
            ag.status.limits.as_ref().unwrap().windows[0].used_percent,
            60
        );
        let remote = accounts
            .iter()
            .find(|account| account.profile.label == "Windows only")
            .unwrap();
        assert_eq!(remote.remote_device.as_deref(), Some("Windows PC"));
        assert!(remote.profile.data_dir.is_none());
        assert!(remote.status.codex_identity.is_none());
        assert!(remote.profile.id.starts_with("remote:"));
        fs::write(folder.join("limits/partial.json"), "[{").unwrap();
        assert!(
            mac.provider_accounts(Some(AccountProvider::Codex))
                .unwrap()
                .accounts
                .iter()
                .any(|account| account.remote_device.is_some())
        );
    }

    #[test]
    fn updater_qa_blocks_unified_account_and_profile_commands() {
        let root = tempfile::tempdir().unwrap();
        let mut state = state(root.path(), "qa");
        state.source_isolation_root = Some(root.path().join("sources"));
        assert!(state.provider_accounts(None).is_err());
        assert!(state.sample_providers(None, false).is_err());
        assert!(
            state
                .add_profile(
                    AccountProvider::Codex,
                    "Work".into(),
                    None,
                    Some(true),
                    None
                )
                .is_err()
        );
        assert!(state.bind_antigravity_login("default".into()).is_err());
        assert!(cancel_login(&state, AccountProvider::Claude, "default").is_err());
        assert!(!state.cache_path().exists());
    }
}
