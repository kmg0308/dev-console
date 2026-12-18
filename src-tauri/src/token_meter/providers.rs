use super::*;
use std::sync::atomic::AtomicBool;
use tauri::ipc::Channel;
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
pub(super) type AccountLogins = Mutex<BTreeMap<Uuid, Arc<AtomicBool>>>;
const ANTIGRAVITY_CLI: &str = "cli";
const LOGIN_CANCELLED: &str = "Sign-in cancelled.";

fn antigravity_cli() -> ProviderAccountProfile {
    ProviderAccountProfile {
        id: ANTIGRAVITY_CLI.into(),
        label: "This device".into(),
        ..ProviderAccountProfile::default_for(AccountProvider::Antigravity)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderAccounts {
    accounts: Vec<AccountView>,
    active_accounts: BTreeMap<AccountProvider, String>,
    refresh_error: Option<String>,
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
    if provider == AccountProvider::Antigravity && id == ANTIGRAVITY_CLI {
        return Ok(antigravity_cli());
    }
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
        let save = || {
            self.with_settings(|settings| {
                let value = edit(settings)?;
                settings.save(&self.settings_path()).map_err(string_error)?;
                Ok(value)
            })
        };
        if invalidate_scan {
            self.cancel_scan();
            self.with_lock(|_| save())
        } else {
            save()
        }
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
        Some(match &profile.auth_revision {
            Some(revision) => privacy_hash(&format!("{text}:{revision}")),
            None => privacy_hash(&text),
        })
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
                    profile.managed && profile.registered,
                    timeout,
                )
                .map_err(string_error)?;
                if result.signed_out {
                    return Err("Sign in to Codex to refresh limits.".into());
                }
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
        force: bool,
    ) -> Result<(), String> {
        let provider = profile.provider;
        let id = &profile.id;
        let file_key = account_file_key(provider, id);
        let lock = self.lock_file(&format!("{file_key}.lock"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) if force => {
                return Err("Account refresh is already in progress.".into());
            }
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
        let changed = (status.config_key.is_some() || profile.auth_revision.is_some())
            && status.config_key != config_key;
        if changed {
            status = LocalAccountStatus::default();
        } else if !force
            && fs::metadata(&retry_path)
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age < Duration::from_secs(retry))
        {
            return Ok(());
        }
        status.config_key = config_key;
        let now = Utc::now();
        if !force
            && status.fetched_at.is_some_and(|time| {
                time <= now && time.timestamp().div_euclid(60) == now.timestamp().div_euclid(60)
            })
        {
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
            .filter(|_| status.error.is_none() && provider != AccountProvider::Antigravity)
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
            let same_profile = profile_for_sample(current, provider, id).is_some_and(|candidate| {
                candidate.auth_revision == profile.auth_revision
                    && self.profile_dir(current, &candidate) == self.profile_dir(settings, profile)
            });
            let source_paths_match = match provider {
                AccountProvider::Codex => {
                    current.codex_executable_path == settings.codex_executable_path
                }
                AccountProvider::Antigravity => {
                    current.antigravity_executable_path == settings.antigravity_executable_path
                        && id == ANTIGRAVITY_CLI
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
                        .user_id
                        .as_ref()
                        .zip(after.user_id.as_ref())
                        .is_some_and(|(a, b)| a != b)
                    || before
                        .email
                        .as_ref()
                        .zip(after.email.as_ref())
                        .is_some_and(|(a, b)| !a.eq_ignore_ascii_case(b))
                    || before
                        .workspace_name
                        .as_ref()
                        .zip(after.workspace_name.as_ref())
                        .is_some_and(|(a, b)| a != b)
            } else {
                false
            };
            if (changed || identity_changed) && status.error.is_some() {
                status.limits = None;
            }
            cache
                .record_provider(
                    provider,
                    id,
                    status.fetched_at.unwrap_or(now),
                    &status,
                    &history,
                    changed || identity_changed,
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
            .flat_map(|provider| {
                if provider == AccountProvider::Antigravity {
                    vec![antigravity_cli()]
                } else {
                    settings.profiles(provider).collect()
                }
            })
            .collect::<Vec<_>>();
        let mut first_error = None;
        for batch in profiles.chunks(6) {
            std::thread::scope(|scope| {
                let settings = &settings;
                let workers = batch
                    .iter()
                    .map(|profile| {
                        scope.spawn(move || self.sample_profile(settings, profile, false))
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
                if let Ok((Some(status), history)) =
                    cache.provider_reading(provider, &profile.id, since)
                    && ((status.config_key.is_none() && profile.auth_revision.is_none())
                        || status.config_key == self.profile_config_key(settings, &profile))
                    && let Some(key) = profile_key(&profile, &status, &settings.local_device_id)
                    && let Some(snapshot) = status.limits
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
                .filter(|event| {
                    event.source == TokenSource::Claude
                        && event.device_id == settings.local_device_id
                })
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
            let cli = (provider == AccountProvider::Antigravity).then(antigravity_cli);
            for mut profile in cli.into_iter().chain(settings.profiles(provider)) {
                let (status, mut history) = cache
                    .provider_reading(provider, &profile.id, since)
                    .map_err(string_error)?;
                let mut status = status.unwrap_or_default();
                if (status.config_key.is_some() || profile.auth_revision.is_some())
                    && status.config_key != self.profile_config_key(&settings, &profile)
                {
                    status = LocalAccountStatus::default();
                    history.clear();
                }
                let key = (profile.id != ANTIGRAVITY_CLI)
                    .then(|| profile_key(&profile, &status, &settings.local_device_id))
                    .flatten();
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
                    profile.external_user_id.clone_from(&identity.user_id);
                    profile.plan_type.clone_from(&identity.plan_type);
                    profile.workspace_name.clone_from(&identity.workspace_name);
                } else if let Some(claude) = status.claude.as_ref() {
                    profile.email.clone_from(&claude.email);
                    profile.plan_type.clone_from(&claude.subscription_type);
                }
                if provider == AccountProvider::Antigravity
                    && profile.id == "default"
                    && status.limits.is_none()
                    && history.is_empty()
                {
                    continue;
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
            refresh_error: None,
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
            let workspace = identity
                .and_then(|identity| identity.account_id.as_deref())
                .or(profile.external_account_id.as_deref());
            let user = identity
                .and_then(|identity| identity.user_id.as_deref())
                .or(profile.external_user_id.as_deref());
            let verified_key = verified_account_key(user, workspace);
            let legacy_key = if profile.registered {
                None
            } else {
                // Preserve keys produced before the CLI exposed the user and workspace separately.
                workspace.filter(|_| user.is_none()).or_else(|| {
                    identity
                        .and_then(|identity| identity.email.as_deref())
                        .or(profile.email.as_deref())
                })
            };
            Some(sync_account_key(
                provider,
                profile
                    .sync_key
                    .as_deref()
                    .filter(|_| profile.auth_revision.is_none())
                    .or(legacy_key)
                    .or(verified_key.as_deref())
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
        let refresh_error = if refresh.unwrap_or(false) {
            state.sample_providers(provider, false).err()
        } else {
            None
        };
        let mut accounts = state.provider_accounts(provider)?;
        accounts.refresh_error = refresh_error;
        Ok(accounts)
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
    if account_id.starts_with("remote:")
        && !state
            .provider_accounts(Some(provider))?
            .accounts
            .iter()
            .any(|account| account.profile.id == account_id)
    {
        return Err("The synced account is unavailable.".into());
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
pub fn token_meter_connect_account(
    state: State<'_, TokenMeterState>,
    provider: AccountProvider,
    data_dir: String,
) -> Result<ProviderAccountProfile, String> {
    if provider == AccountProvider::Antigravity {
        return Err("Antigravity uses the current CLI login.".into());
    }
    let directory = checked_path(Some(data_dir), PathKind::Directory)?
        .ok_or("Choose an account configuration directory.")?;
    let directory = checked_profile_directory(Path::new(&directory))?;
    let account = new_profile(provider, directory, false);
    state.commit_profile(account, || false)
}

fn new_profile(
    provider: AccountProvider,
    directory: PathBuf,
    managed: bool,
) -> ProviderAccountProfile {
    let id = Uuid::new_v4().to_string();
    ProviderAccountProfile {
        label: format!("Account {}", &id[..8]),
        id,
        provider,
        data_dir: Some(directory.to_string_lossy().into_owned()),
        managed,
        registered: true,
        ..ProviderAccountProfile::default_for(provider)
    }
}

fn checked_profile_directory(path: &Path) -> Result<PathBuf, String> {
    fs::canonicalize(path)
        .ok()
        .filter(|path| path.is_dir())
        .ok_or_else(|| "The account folder is unavailable.".into())
}

fn profile_for_sample(
    settings: &TokenMeterSettings,
    provider: AccountProvider,
    id: &str,
) -> Option<ProviderAccountProfile> {
    if provider == AccountProvider::Antigravity && id != ANTIGRAVITY_CLI {
        return None;
    }
    profile(settings, provider, id).ok()
}

fn verified_account_key(user: Option<&str>, workspace: Option<&str>) -> Option<String> {
    let (user, workspace) = user.zip(workspace)?;
    if user.is_empty() || workspace.is_empty() {
        return None;
    }
    Some(format!("user-workspace:{}:{user}:{workspace}", user.len()))
}

fn same_verified_account(a: &ProviderAccountProfile, b: &ProviderAccountProfile) -> bool {
    let key = |profile: &ProviderAccountProfile| {
        verified_account_key(
            profile.external_user_id.as_deref(),
            profile.external_account_id.as_deref(),
        )
    };
    key(a).is_some_and(|account| key(b).as_ref() == Some(&account))
}

impl TokenMeterState {
    fn verify_profile_folder(
        &self,
        settings: &TokenMeterSettings,
        profile: &ProviderAccountProfile,
        path: &Path,
    ) -> Result<(), String> {
        if settings
            .sync_folder_path
            .as_deref()
            .is_some_and(|folder| profile_overlaps_sync(path, Path::new(folder)))
        {
            return Err("Account folders must be outside the TokenMeter sync folder.".into());
        }
        if AccountProvider::ALL
            .into_iter()
            .flat_map(|provider| settings.profiles(provider))
            .filter(|other| other.provider != profile.provider || other.id != profile.id)
            .any(|other| {
                self.profile_dir(settings, &other)
                    .is_some_and(|folder| profile_overlaps_sync(path, &folder))
            })
        {
            return Err("This folder overlaps another account folder.".into());
        }
        Ok(())
    }

    fn commit_profile(
        &self,
        account: ProviderAccountProfile,
        cancelled: impl Fn() -> bool,
    ) -> Result<ProviderAccountProfile, String> {
        // A scan can finish with its existing roots while the new profile is saved.
        self.change_profiles(false, |settings| {
            if cancelled() {
                return Err(LOGIN_CANCELLED.into());
            }
            let provider = account.provider;
            let path = Path::new(
                account
                    .data_dir
                    .as_deref()
                    .ok_or("The account folder is unavailable.")?,
            );
            self.verify_profile_folder(settings, &account, path)?;
            let cache = (account.external_user_id.is_some()
                && account.external_account_id.is_some()
                && self.cache_path().is_file())
            .then(|| TokenEventCache::open_or_create(&self.cache_path()).ok())
            .flatten();
            let existing = settings.profiles(provider).find(|profile| {
                let mut identity = profile.clone();
                if let Some(status) = cache
                    .as_ref()
                    .and_then(|cache| {
                        cache
                            .provider_value::<LocalAccountStatus>(provider, &profile.id)
                            .ok()
                            .flatten()
                    })
                    .filter(|status| {
                        status.config_key == self.profile_config_key(settings, profile)
                    })
                    && let Some(codex) = status.codex_identity
                {
                    identity.external_account_id = codex.account_id;
                    identity.external_user_id = codex.user_id;
                }
                same_verified_account(&identity, &account)
            });
            if let Some(existing) = existing {
                settings
                    .active_accounts
                    .insert(provider, existing.id.clone());
                return Ok(existing);
            }
            settings
                .active_accounts
                .insert(provider, account.id.clone());
            settings.accounts.push(account.clone());
            Ok(account)
        })
    }

    fn authenticate_profile(
        &self,
        provider: AccountProvider,
        account_id: Option<&str>,
        cancelled: impl Fn() -> bool + Copy,
        progress: impl Fn(&'static str),
    ) -> Result<ProviderAccountProfile, String> {
        let settings = self.load_settings()?;
        let root = self.data_dir.join("profiles").join(provider.as_str());
        let pending;
        let mut account = if let Some(id) = account_id {
            let account = profile(&settings, provider, id)?;
            if id == "default" || !account.managed {
                return Err("Only accounts added in TokenMeter can be signed in here.".into());
            }
            pending = None;
            account
        } else {
            fs::create_dir_all(&root).map_err(string_error)?;
            let mut builder = tempfile::Builder::new();
            builder.prefix("account-");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                builder.permissions(fs::Permissions::from_mode(0o700));
            }
            let directory = builder.tempdir_in(&root).map_err(string_error)?;
            let profile = new_profile(provider, directory.path().to_owned(), true);
            pending = Some(directory);
            profile
        };
        let path = checked_profile_directory(Path::new(
            account
                .data_dir
                .as_deref()
                .ok_or("The account folder is unavailable.")?,
        ))?;
        let root = checked_profile_directory(&root)?;
        if path
            .parent()
            .is_none_or(|parent| !crate::platform_paths_equal(parent, &root))
            || [self.home_dir.join(".codex"), self.home_dir.join(".claude")]
                .iter()
                .any(|folder| profile_overlaps_sync(&path, folder))
        {
            return Err("Choose a TokenMeter-managed account folder.".into());
        }
        self.verify_profile_folder(&settings, &account, &path)?;
        let lock = self.lock_file(&format!("{}.lock", account_file_key(provider, &account.id)))?;
        lock.lock().map_err(string_error)?;
        progress("browser");
        let sign_in = match provider {
            AccountProvider::Codex => {
                login_codex_account(self.account_executable(&settings), &path, cancelled)
            }
            AccountProvider::Claude => claude_account::login_claude_account(
                settings.claude_executable_path.as_deref().map(OsStr::new),
                &self.home_dir,
                &path,
                cancelled,
            ),
            AccountProvider::Antigravity => {
                return Err("Antigravity uses the current CLI login.".into());
            }
        };
        if cancelled() {
            return Err(LOGIN_CANCELLED.into());
        }
        sign_in?;
        progress("verify");
        let previous = account.clone();
        account.email = None;
        account.workspace_name = None;
        account.plan_type = None;
        account.external_account_id = None;
        account.external_user_id = None;
        let timeout = Duration::from_secs(5);
        let mut confirmed = false;
        for _ in 0..2 {
            if cancelled() {
                return Err(LOGIN_CANCELLED.into());
            }
            match provider {
                AccountProvider::Codex => {
                    if let Ok(result) = fetch_codex_profile(
                        self.account_executable(&settings),
                        Some(&path),
                        true,
                        timeout,
                    ) && !result.signed_out
                    {
                        if let Some(identity) = result.identity {
                            account.email = identity.email;
                            account.plan_type = identity.plan_type;
                            account.workspace_name = identity.workspace_name;
                            account.external_account_id = identity.account_id;
                            account.external_user_id = identity.user_id;
                            confirmed = true;
                            if account.external_account_id.is_some()
                                && account.external_user_id.is_some()
                            {
                                break;
                            }
                        }
                        confirmed |= result.usage.is_ok();
                    }
                }
                AccountProvider::Claude => {
                    if let Ok(status) = claude_account::fetch(
                        settings.claude_executable_path.as_deref().map(OsStr::new),
                        &self.home_dir,
                        &path,
                        timeout,
                    ) && status.logged_in
                    {
                        account.email = status.email;
                        account.plan_type = status.subscription_type;
                        confirmed = true;
                        break;
                    }
                }
                AccountProvider::Antigravity => unreachable!(),
            }
        }
        if cancelled() {
            return Err(LOGIN_CANCELLED.into());
        }
        if !confirmed {
            return Err("Sign-in finished, but the CLI could not confirm the account.".into());
        }
        if let Some(pending) = pending {
            let saved = self.commit_profile(account.clone(), cancelled)?;
            if saved.id == account.id {
                let _kept_path = pending.keep();
            }
            return Ok(saved);
        }
        self.change_profiles(false, |settings| {
            let stored = settings
                .accounts
                .iter_mut()
                .find(|stored| stored.provider == provider && stored.id == account.id)
                .ok_or("The local account was removed during sign-in.")?;
            if stored != &previous {
                return Err("The local account changed during sign-in.".into());
            }
            account.registered = true;
            if provider == AccountProvider::Codex && !same_verified_account(&account, &previous) {
                // A new credential with uncertain identity must have a fresh history.
                account.auth_revision = Some(Uuid::new_v4().to_string());
            }
            *stored = account.clone();
            Ok(account)
        })
    }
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
        if account_id == "default" || account_id == ANTIGRAVITY_CLI {
            return Err("The system account comes from Data Sources.".into());
        }
        let login_lock = self.lock_file("provider-login.lock")?;
        login_lock
            .try_lock()
            .map_err(|_| "Wait for sign-in to finish before removing an account.")?;
        self.change_profiles(true, |settings| {
            profile(settings, provider, &account_id)?;
            settings
                .accounts
                .retain(|account| account.provider != provider || account.id != account_id);
            if settings.active_accounts.get(&provider) == Some(&account_id) {
                settings.active_accounts.remove(&provider);
            }
            Ok(())
        })
    }
}

#[tauri::command(async)]
pub fn token_meter_cancel_account_login(
    state: State<'_, TokenMeterState>,
    attempt_id: Uuid,
) -> Result<(), String> {
    state.account_access()?;
    if let Some(flag) = state
        .account_logins
        .lock()
        .map_err(string_error)?
        .get(&attempt_id)
    {
        flag.store(true, Ordering::Release);
    }
    Ok(())
}

#[tauri::command]
pub async fn token_meter_login_account(
    app: AppHandle,
    provider: AccountProvider,
    account_id: Option<String>,
    attempt_id: Uuid,
    progress: Channel<&'static str>,
) -> Result<ProviderAccountProfile, String> {
    let state = app.state::<TokenMeterState>();
    state.account_access()?;
    if provider == AccountProvider::Antigravity {
        return Err("Antigravity uses the current CLI login.".into());
    }
    let flag = Arc::new(AtomicBool::new(false));
    {
        let mut logins = state.account_logins.lock().map_err(string_error)?;
        if !logins.is_empty() {
            return Err("Sign-in is already in progress.".into());
        }
        logins.insert(attempt_id, flag.clone());
    }
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<TokenMeterState>();
        let result = (|| {
            let lock = state.lock_file("provider-login.lock")?;
            lock.try_lock()
                .map_err(|_| "Sign-in is already in progress in another window.")?;
            state.authenticate_profile(
                provider,
                account_id.as_deref(),
                || flag.load(Ordering::Acquire),
                |phase| {
                    let _ = progress.send(phase);
                },
            )
        })();
        state
            .account_logins
            .lock()
            .map_err(string_error)?
            .remove(&attempt_id);
        result
    })
    .await
    .map_err(string_error)?
}

#[tauri::command(async)]
pub fn token_meter_refresh_provider_account(
    state: State<'_, TokenMeterState>,
    provider: AccountProvider,
    account_id: String,
) -> Result<(), String> {
    state.account_access()?;
    let settings = state.load_settings()?;
    let account = profile_for_sample(&settings, provider, &account_id)
        .ok_or("This account has no live connection on this device.")?;
    state.sample_profile(&settings, &account, true)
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
        state.config_dir_env = None;
        state.local_device_name = device.into();
        state
    }

    #[test]
    fn profile_removal_keeps_folder_and_verified_duplicates_share_a_selection() {
        let root = tempfile::tempdir().unwrap();
        let state = state(root.path(), "Mac");
        let folder = root.path().join("account");
        fs::create_dir(&folder).unwrap();
        let mut codex = new_profile(AccountProvider::Codex, folder.clone(), true);
        codex.external_account_id = Some("fixture-first-workspace-id".into());
        codex.external_user_id = Some("fixture-user".into());
        codex.workspace_name = Some("First".into());
        let collector = state.lock_file("collector.lock").unwrap();
        collector.lock().unwrap();
        std::thread::scope(|scope| {
            let (send, receive) = std::sync::mpsc::channel();
            let state = &state;
            let profile = codex.clone();
            scope.spawn(move || send.send(state.commit_profile(profile, || false)).unwrap());
            let registered = receive.recv_timeout(Duration::from_secs(2));
            drop(collector);
            registered
                .expect("registration waited for collection")
                .unwrap();
        });

        let duplicate = root.path().join("duplicate");
        fs::create_dir(&duplicate).unwrap();
        let mut account = new_profile(AccountProvider::Codex, duplicate, true);
        account
            .external_account_id
            .clone_from(&codex.external_account_id);
        account.external_user_id.clone_from(&codex.external_user_id);
        account.workspace_name.clone_from(&codex.workspace_name);
        assert_eq!(
            state.commit_profile(account.clone(), || false).unwrap().id,
            codex.id
        );

        account.workspace_name = Some("Second".into());
        account.external_account_id = Some("fixture-second-workspace-id".into());
        assert!(state.commit_profile(account.clone(), || true).is_err());
        assert_eq!(state.load_settings().unwrap().accounts.len(), 1);
        let empty_status = LocalAccountStatus::default();
        assert_ne!(
            profile_key(&codex, &empty_status, "mac"),
            profile_key(&account, &empty_status, "mac")
        );
        assert_eq!(
            state.commit_profile(account.clone(), || false).unwrap().id,
            account.id
        );
        assert_eq!(
            state.load_settings().unwrap().active_accounts[&AccountProvider::Codex],
            account.id
        );
        assert!(
            state
                .commit_profile(
                    new_profile(AccountProvider::Codex, folder.clone(), false),
                    || false
                )
                .is_err()
        );

        state
            .remove_profile(AccountProvider::Codex, codex.id)
            .unwrap();
        assert!(folder.is_dir());
        assert!(
            profile_for_sample(
                &state.load_settings().unwrap(),
                AccountProvider::Antigravity,
                "default"
            )
            .is_none()
        );
        assert!(
            profile_for_sample(
                &state.load_settings().unwrap(),
                AccountProvider::Antigravity,
                ANTIGRAVITY_CLI
            )
            .is_some()
        );
    }

    #[cfg(unix)]
    #[test]
    fn browser_login_provisions_an_isolated_profile_before_publication() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let state = state(root.path(), "Mac");
        let default = state.home_dir.join(".codex");
        fs::create_dir_all(&default).unwrap();
        fs::write(default.join("sentinel"), "default").unwrap();
        let executable = root.path().join("codex");
        fs::write(&executable, r#"#!/bin/sh
test "$1" = "-c" && test "$2" = cli_auth_credentials_store=file || exit 2
case "$CODEX_HOME" in */profiles/codex/account-*) ;; *) exit 3;; esac
case "$3" in
login) touch "$CODEX_HOME/test-auth";;
app-server)
    test -f "$CODEX_HOME/test-auth" || exit 4
    read -r line
    case "$line" in *'"experimentalApi":true'*) ;; *) exit 6;; esac
    printf '%s
' '{"id":1,"result":{}}'
    read -r line
    read -r line
    read -r line
    printf '%s
' '{"id":2,"result":{"rateLimits":{"primary":{"usedPercent":72,"windowDurationMins":300,"resetsAt":1798000000}}}}'
    sleep 0.2
    printf '%s
' '{"id":3,"result":{"account":{"type":"chatgpt","email":"fixture@example.test","workspaceName":"Test"},"userId":"fixture-user","workspaceRouting":{"chatgptAccountId":"fixture-workspace"}}}'
    ;;
*) exit 5;;
esac
"#).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        state
            .with_settings(|settings| {
                settings.codex_executable_path = Some(executable.to_string_lossy().into_owned());
                settings.save(&state.settings_path()).map_err(string_error)
            })
            .unwrap();
        assert!(
            state
                .authenticate_profile(AccountProvider::Codex, Some("default"), || false, |_| {})
                .is_err()
        );
        let cancelled = AtomicBool::new(false);
        assert!(
            state
                .authenticate_profile(
                    AccountProvider::Codex,
                    None,
                    || cancelled.load(Ordering::Acquire),
                    |_| {
                        cancelled.store(true, Ordering::Release);
                    }
                )
                .is_err()
        );
        assert!(state.load_settings().unwrap().accounts.is_empty());

        let account = state
            .authenticate_profile(
                AccountProvider::Codex,
                None,
                || false,
                |_| {
                    assert!(state.load_settings().unwrap().accounts.is_empty());
                },
            )
            .unwrap();
        assert_eq!(account.email.as_deref(), Some("fixture@example.test"));
        assert_eq!(account.workspace_name.as_deref(), Some("Test"));
        assert_eq!(account.external_user_id.as_deref(), Some("fixture-user"));
        assert_eq!(
            account.external_account_id.as_deref(),
            Some("fixture-workspace")
        );
        assert_eq!(
            fs::metadata(account.data_dir.as_deref().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0
        );
        let duplicate = state
            .authenticate_profile(AccountProvider::Codex, None, || false, |_| {})
            .unwrap();
        assert_eq!(duplicate.id, account.id);
        assert_eq!(state.load_settings().unwrap().accounts.len(), 1);
        assert_eq!(
            fs::read_dir(state.data_dir.join("profiles/codex"))
                .unwrap()
                .count(),
            1
        );
        assert_eq!(
            fs::read_to_string(default.join("sentinel")).unwrap(),
            "default"
        );
        assert!(!default.join("test-auth").exists());
        let settings = state.load_settings().unwrap();
        state.sample_profile(&settings, &account, true).unwrap();
        let view = state
            .provider_accounts(Some(AccountProvider::Codex))
            .unwrap();
        assert_eq!(view.active_accounts[&AccountProvider::Codex], account.id);
        assert_eq!(
            view.accounts
                .iter()
                .find(|entry| entry.profile.id == account.id)
                .unwrap()
                .status
                .limits
                .as_ref()
                .unwrap()
                .windows[0]
                .used_percent,
            72
        );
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
                let mut legacy = ProviderAccountProfile::default_for(AccountProvider::Antigravity);
                legacy.sync_key = Some("same-account".into());
                settings.accounts.push(legacy);
                settings.save(&host.settings_path()).map_err(string_error)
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
                .record_provider(provider, id, at, &status, &history, false)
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
        let remote_folder = root.path().join("windows-profile");
        fs::create_dir(&remote_folder).unwrap();
        let mut remote = new_profile(AccountProvider::Codex, remote_folder, true);
        remote.label = "Windows only".into();
        let remote = win.commit_profile(remote, || false).unwrap();
        sample(&win, AccountProvider::Codex, &remote.id, minute, 35);
        win.collect_usage().unwrap();

        let accounts = mac.provider_accounts(None).unwrap().accounts;
        let ag = accounts
            .iter()
            .find(|account| {
                account.profile.provider == AccountProvider::Antigravity
                    && account.profile.id == "default"
            })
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
                .commit_profile(
                    new_profile(AccountProvider::Codex, root.path().into(), true),
                    || false
                )
                .is_err()
        );
        assert!(!state.cache_path().exists());
    }
}
