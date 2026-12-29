use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use chrono::{Duration as ChronoDuration, Local, Utc, Weekday};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, Runtime, State};
use token_meter_core::{
    account::WeeklyUsageSample,
    account_service::fetch_codex_profile,
    cache::{AccountCache, CacheError, OriginKind, TokenEventCache},
    cleanup::{CodexSessionCleanupPlan, CodexSessionEvidence, plan_codex_session_cleanup},
    cleanup_archive::{cleanup_source_snapshot, create_cleanup_archive, remove_cleanup_sources},
    dashboard::{
        DashboardAccount, DashboardAccountState, DashboardRequest, DashboardSettings,
        DashboardSnapshotDto, compose_dashboard,
    },
    models::{ScanResult, SyncFolderStatus, TokenDeviceMetadata},
    scanner::{AccountLogRoot, ScannerRoots, TokenLogScanner},
    settings::{AccountProvider, TokenMeterSettings},
    sync_store::{TokenSyncStore, merge_local_and_sync},
    usage_index,
};
use uuid::Uuid;

pub(crate) mod background;
mod collection;
pub(crate) mod providers;

pub struct TokenMeterState {
    operation: Mutex<()>,
    scan_generation: AtomicU64,
    dashboard_data: Arc<Mutex<DashboardData>>,
    cleanup_plan: Mutex<Option<PendingCleanup>>,
    data_dir: PathBuf,
    source_isolation_root: Option<PathBuf>,
    home_dir: PathBuf,
    legacy_preferences: Option<PathBuf>,
    codex_home_env: Option<PathBuf>,
    claude_home_env: Option<PathBuf>,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    config_dir_env: Option<PathBuf>,
    account_logins: providers::AccountLogins,
    account_executable: Option<OsString>,
    local_device_name: String,
}

struct DashboardData {
    account: DashboardAccountState,
    account_generation: u64,
    account_query_in_flight: bool,
    history_error: Option<String>,
}

struct PendingCleanup {
    id: Uuid,
    plan: CodexSessionCleanupPlan,
    account_id: String,
    codex_home: PathBuf,
}

const DASHBOARD_REFRESH_CANCELLED: &str = "TokenMeter refresh was cancelled.";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourcePaths {
    codex_home: Option<String>,
    claude_projects_path: Option<String>,
    hermes_database_path: Option<String>,
    codex_executable_path: Option<String>,
    antigravity_brain_path: Option<String>,
    antigravity_executable_path: Option<String>,
    claude_executable_path: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RebuildCacheResult {
    event_count: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountSnapshot {
    codex_account: DashboardAccount,
    weekly_history: Vec<WeeklyUsageSample>,
    #[serde(skip_serializing_if = "Option::is_none")]
    history_error: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupTarget {
    id: String,
    path: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupPreviewResult {
    plan_id: Uuid,
    candidate_count: usize,
    codex_home: String,
    total_bytes: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupApplyResult {
    archived_count: usize,
}

pub fn initialize<R: Runtime>(app: &AppHandle<R>) -> Result<TokenMeterState, String> {
    let identifier = &app.config().identifier;
    let home_dir = app.path().home_dir().map_err(|error| error.to_string())?;
    let local_data_dir = app
        .path()
        .local_data_dir()
        .map_err(|error| error.to_string())?;
    let isolated_data_dir = updater_qa_data_directory(identifier)?;
    if isolated_data_dir
        .as_ref()
        .is_some_and(|path| crate::platform_paths_equal(path, &local_data_dir.join("TokenMeter")))
    {
        return Err("Updater QA local data isolation is unavailable".to_owned());
    }
    let data_dir = isolated_data_dir
        .clone()
        .unwrap_or_else(|| local_data_dir.join("TokenMeter"));
    let state = TokenMeterState::new(home_dir, data_dir, isolated_data_dir);
    state.load_settings()?;
    Ok(state)
}

pub(crate) fn updater_qa_data_directory(identifier: &str) -> Result<Option<PathBuf>, String> {
    if let Some(root) = crate::windows_updater_qa_root(identifier)? {
        return Ok(Some(root.join("TokenMeter")));
    }
    isolated_data_directory(
        identifier,
        option_env!("TOKEN_METER_UPDATER_QA_ROOT").map(PathBuf::from),
    )
}

fn isolated_data_directory(
    identifier: &str,
    configured_root: Option<PathBuf>,
) -> Result<Option<PathBuf>, String> {
    if !crate::is_token_meter_updater_qa(identifier) {
        return Ok(None);
    }
    let root = configured_root
        .filter(|path| path.is_absolute() && path.file_name() == Some(OsStr::new(identifier)))
        .ok_or_else(|| "Updater QA requires an isolated local data root".to_owned())?;
    if root.parent().is_none() {
        return Err("Updater QA local data isolation is unavailable".to_owned());
    }
    Ok(Some(root))
}

#[tauri::command(async)]
pub fn token_meter_dashboard(
    state: State<'_, TokenMeterState>,
    request: DashboardRequest,
) -> Result<Option<DashboardSnapshotDto>, String> {
    state.dashboard(&request)
}

#[tauri::command(async)]
pub fn token_meter_collect_usage(state: State<'_, TokenMeterState>) -> Result<bool, String> {
    state.collect_local_usage()
}

#[tauri::command(async)]
pub fn token_meter_sync_usage(state: State<'_, TokenMeterState>) -> Result<bool, String> {
    state.sync_usage()
}

#[tauri::command]
pub fn token_meter_background_enabled(state: State<'_, TokenMeterState>) -> Option<bool> {
    state
        .background_available()
        .then(|| state.background_enabled())
}

#[tauri::command(async)]
pub fn token_meter_set_background(
    state: State<'_, TokenMeterState>,
    enabled: bool,
) -> Result<bool, String> {
    state.set_background(enabled)?;
    Ok(enabled)
}

#[tauri::command]
pub fn token_meter_cancel_dashboard_refresh(state: State<'_, TokenMeterState>) {
    state.cancel_scan();
}

#[tauri::command(async)]
pub fn token_meter_refresh_account(
    state: State<'_, TokenMeterState>,
) -> Result<AccountSnapshot, String> {
    state.refresh_account()
}

#[tauri::command(async)]
pub fn token_meter_rebuild_cache(
    state: State<'_, TokenMeterState>,
) -> Result<RebuildCacheResult, String> {
    state.cancel_scan();
    state.with_lock(|state| {
        let settings = state.load_settings()?;
        let event_count = state.refresh_dashboard_data(&settings, true, true, || false)?;
        Ok(RebuildCacheResult { event_count })
    })
}

#[tauri::command(async)]
pub fn token_meter_set_sync_folder(
    state: State<'_, TokenMeterState>,
    path: Option<String>,
) -> Result<DashboardSettings, String> {
    state.cancel_scan();
    state.with_lock(|state| {
        if state.source_isolation_root.is_some() {
            return Err("Source configuration is disabled in updater QA.".to_owned());
        }
        state.with_settings(|settings| {
            let path = checked_sync_folder_path(path)?;
            if let Some(path) = path.as_deref() {
                state.check_sync_account_paths(settings, Path::new(path))?;
                state.prepare_icloud_sync_folder_if_default(Path::new(path))?;
            }
            settings.sync_folder_path = path;
            settings
                .save(&state.settings_path())
                .map_err(string_error)?;
            state.invalidate_dashboard_data()?;
            Ok(state.dashboard_settings(settings))
        })
    })
}

#[tauri::command(async)]
pub fn token_meter_set_source_paths(
    state: State<'_, TokenMeterState>,
    paths: SourcePaths,
) -> Result<DashboardSettings, String> {
    state.cancel_scan();
    state.with_lock(|state| {
        if state.source_isolation_root.is_some() {
            return Err("Source configuration is disabled in updater QA.".to_owned());
        }
        state.with_settings(|settings| {
            settings.codex_home = checked_path(paths.codex_home, PathKind::Directory)?;
            settings.claude_projects_path =
                checked_path(paths.claude_projects_path, PathKind::Directory)?;
            settings.hermes_database_path =
                checked_path(paths.hermes_database_path, PathKind::File)?;
            settings.codex_executable_path = checked_executable_path(paths.codex_executable_path)?;
            settings.antigravity_brain_path =
                checked_path(paths.antigravity_brain_path, PathKind::Directory)?;
            settings.antigravity_executable_path =
                checked_executable_path(paths.antigravity_executable_path)?;
            settings.claude_executable_path =
                checked_executable_path(paths.claude_executable_path)?;
            if let Some(folder) = settings.sync_folder_path.as_deref() {
                state.check_sync_account_paths(settings, Path::new(folder))?;
            }
            settings
                .save(&state.settings_path())
                .map_err(string_error)?;
            state.invalidate_dashboard_data()?;
            Ok(state.dashboard_settings(settings))
        })
    })
}

#[tauri::command(async)]
pub fn token_meter_set_show_full_numbers(
    state: State<'_, TokenMeterState>,
    value: bool,
) -> Result<DashboardSettings, String> {
    state.with_local_lock(|state| {
        state.with_settings(|settings| {
            settings.show_full_token_numbers = value;
            settings
                .save(&state.settings_path())
                .map_err(string_error)?;
            Ok(state.dashboard_settings(settings))
        })
    })
}

#[tauri::command(async)]
pub fn token_meter_cleanup_targets(
    state: State<'_, TokenMeterState>,
) -> Result<Vec<CleanupTarget>, String> {
    let settings = state.load_settings()?;
    Ok(state.cleanup_targets(&settings))
}

#[tauri::command(async)]
pub fn token_meter_cleanup_preview(
    state: State<'_, TokenMeterState>,
    older_than_days: u32,
    account_id: Option<String>,
) -> Result<CleanupPreviewResult, String> {
    state.with_lock(|state| state.cleanup_preview(older_than_days, account_id.as_deref()))
}

#[tauri::command(async)]
pub fn token_meter_cleanup_apply(
    state: State<'_, TokenMeterState>,
    plan_id: Uuid,
) -> Result<CleanupApplyResult, String> {
    state.with_lock(|state| state.cleanup_apply(plan_id))
}

impl TokenMeterState {
    fn new(home_dir: PathBuf, data_dir: PathBuf, isolated_data_dir: Option<PathBuf>) -> Self {
        let is_isolated = isolated_data_dir.is_some();
        Self {
            operation: Mutex::new(()),
            scan_generation: AtomicU64::new(0),
            dashboard_data: Arc::new(Mutex::new(DashboardData {
                account: DashboardAccountState::Updating(None),
                account_generation: 0,
                account_query_in_flight: false,
                history_error: None,
            })),
            cleanup_plan: Mutex::new(None),
            data_dir,
            source_isolation_root: isolated_data_dir.map(|path| path.join("sources")),
            #[cfg(target_os = "macos")]
            legacy_preferences: (!is_isolated).then(|| {
                home_dir.join(format!(
                    "Library/Preferences/{}.plist",
                    crate::TOKEN_METER_IDENTIFIER
                ))
            }),
            #[cfg(not(target_os = "macos"))]
            legacy_preferences: None,
            codex_home_env: std::env::var_os("CODEX_HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute() && !is_isolated),
            claude_home_env: std::env::var_os("CLAUDE_CONFIG_DIR")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute() && !is_isolated),
            #[cfg(target_os = "windows")]
            config_dir_env: std::env::var_os("APPDATA")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute() && !is_isolated),
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            config_dir_env: std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute() && !is_isolated),
            #[cfg(target_os = "macos")]
            config_dir_env: None,
            account_logins: Default::default(),
            account_executable: None,
            home_dir,
            local_device_name: local_device_name(),
        }
    }

    fn with_lock<T>(
        &self,
        operation: impl FnOnce(&Self) -> Result<T, String>,
    ) -> Result<T, String> {
        let sync = self.lock_file("usage-sync.lock")?;
        sync.lock().map_err(string_error)?;
        self.with_local_lock(operation)
    }

    fn with_local_lock<T>(
        &self,
        operation: impl FnOnce(&Self) -> Result<T, String>,
    ) -> Result<T, String> {
        let _guard = self.operation.lock().map_err(string_error)?;
        let shared = self.lock_file("collector.lock")?;
        shared.lock().map_err(string_error)?;
        operation(self)
    }

    fn lock_file(&self, name: &str) -> Result<fs::File, String> {
        fs::create_dir_all(&self.data_dir).map_err(string_error)?;
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.data_dir.join(name))
            .map_err(string_error)
    }

    fn settings_path(&self) -> PathBuf {
        self.data_dir.join("settings.json")
    }

    fn cache_path(&self) -> PathBuf {
        self.data_dir.join("TokenMeter.sqlite")
    }

    fn account_cache_path(&self) -> PathBuf {
        self.data_dir.join("TokenMeterAccounts.sqlite")
    }

    fn account_cache(&self) -> Result<AccountCache, CacheError> {
        AccountCache::open_or_create(&self.account_cache_path(), &self.cache_path())
    }

    fn load_settings(&self) -> Result<TokenMeterSettings, String> {
        self.with_settings(|settings| Ok(settings.clone()))
    }

    fn with_settings<T>(
        &self,
        operation: impl FnOnce(&mut TokenMeterSettings) -> Result<T, String>,
    ) -> Result<T, String> {
        fs::create_dir_all(&self.data_dir).map_err(string_error)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.data_dir.join("settings.lock"))
            .map_err(string_error)?;
        lock.lock().map_err(string_error)?;
        let fallback_preferences = self
            .legacy_preferences
            .as_ref()
            .map(|path| path.with_file_name("TokenMeter.plist"));
        let preferences = self
            .legacy_preferences
            .as_deref()
            .filter(|path| path.exists())
            .or(fallback_preferences.as_deref());
        let mut settings = TokenMeterSettings::load_or_import(
            &self.settings_path(),
            preferences,
            &Uuid::new_v4().to_string(),
        )
        .map_err(string_error)?;
        operation(&mut settings)
    }

    fn dashboard(
        &self,
        request: &DashboardRequest,
    ) -> Result<Option<DashboardSnapshotDto>, String> {
        let settings = self.load_settings()?;
        let now = Utc::now();
        let first_weekday = current_first_weekday()?;
        let published = usage_index::read(
            &self.cache_path(),
            request,
            &settings,
            &self.local_device_name,
            now,
            &Local,
            first_weekday,
        );
        let mut dashboard = match published {
            Err(error) if error.is_database_busy() => return Ok(None),
            Err(error) => return Err(string_error(error)),
            Ok(Some(value)) => value,
            Ok(None) => {
                let mut initial = compose_dashboard(
                    request,
                    &ScanResult::default(),
                    &settings,
                    &self.local_device_name,
                    None,
                    now,
                    &Local,
                    first_weekday,
                )
                .map_err(string_error)?;
                initial.scanned_at = None;
                initial
            }
        };
        dashboard.settings.icloud_sync_folder_path = self.icloud_sync_folder_path();
        Ok(Some(dashboard.into()))
    }

    fn refresh_dashboard_data(
        &self,
        settings: &TokenMeterSettings,
        rebuild_cache: bool,
        synchronize_sync: bool,
        is_cancelled: impl Fn() -> bool,
    ) -> Result<usize, String> {
        let cache = TokenEventCache::open_or_create(&self.cache_path()).map_err(string_error)?;
        usage_index::prepare(&cache).map_err(string_error)?;
        let sync_exists = settings.sync_folder_path.as_deref().is_some_and(|path| {
            invalid_sync_folder_status(path).is_none() && Path::new(path).is_dir()
        });
        if !rebuild_cache
            && synchronize_sync
            && sync_exists
            && let Some(path) = self.legacy_preferences.as_ref()
            && let Ok(Some(previous_id)) =
                TokenMeterSettings::legacy_device_id(&path.with_file_name("TokenMeter.plist"))
            && let Some(folder) = settings.sync_folder_path.as_deref()
        {
            let device =
                TokenDeviceMetadata::new(&settings.local_device_id, &self.local_device_name);
            TokenSyncStore::new(folder, device)
                .with_cache(&cache)
                .migrate_legacy_local_device(&previous_id, &is_cancelled)
                .map_err(string_error)?;
        }
        // Explicit rebuild and cleanup verification run under both locks.
        // Timed foreground/background updates use collection.rs instead.
        let scan = self.scan(
            settings,
            rebuild_cache,
            None,
            None,
            synchronize_sync,
            &is_cancelled,
        )?;
        if synchronize_sync {
            self.sync_limits(settings);
        }
        let count = scan.events.len();
        usage_index::publish(&cache, scan, None, &is_cancelled).map_err(|error| {
            if is_cancelled() {
                DASHBOARD_REFRESH_CANCELLED.to_owned()
            } else {
                string_error(error)
            }
        })?;
        self.store_device_colors(&cache)?;
        Ok(count)
    }

    fn store_device_colors(&self, cache: &TokenEventCache) -> Result<(), String> {
        if let Some(published) = usage_index::published_status(cache).map_err(string_error)? {
            self.with_settings(|settings| {
                let mut ids = std::iter::once(settings.local_device_id.as_str()).chain(
                    published
                        .sync_devices
                        .iter()
                        .map(|device| device.id.as_str()),
                );
                if ids.any(|id| !settings.device_colors.contains_key(id)) {
                    let local_id = settings.local_device_id.clone();
                    settings.assign_device_colors(
                        std::iter::once(local_id.as_str()).chain(
                            published
                                .sync_devices
                                .iter()
                                .map(|device| device.id.as_str()),
                        ),
                    );
                    settings.save(&self.settings_path()).map_err(string_error)?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    fn begin_account_refresh(&self) -> Result<Option<u64>, String> {
        let mut data = self
            .dashboard_data
            .lock()
            .map_err(|_| "TokenMeter dashboard cache lock is poisoned".to_owned())?;
        if self.source_isolation_root.is_some() {
            data.account_generation = data.account_generation.wrapping_add(1);
            data.account_query_in_flight = false;
            data.account = DashboardAccountState::Unavailable(
                "Codex account access is disabled in updater QA.".to_owned(),
            );
            return Ok(None);
        }
        if data.account_query_in_flight {
            return Ok(None);
        }
        data.account_generation = data.account_generation.wrapping_add(1);
        data.account_query_in_flight = true;
        let previous = match &data.account {
            DashboardAccountState::Available(usage)
            | DashboardAccountState::Updating(Some(usage)) => Some(usage.clone()),
            DashboardAccountState::Updating(None) | DashboardAccountState::Unavailable(_) => None,
        };
        data.account = DashboardAccountState::Updating(previous);
        Ok(Some(data.account_generation))
    }

    fn refresh_account(&self) -> Result<AccountSnapshot, String> {
        self.sample_account(false)?;
        self.account_snapshot()
    }

    fn sample_account(&self, background: bool) -> Result<(), String> {
        if self.source_isolation_root.is_some() {
            self.begin_account_refresh()?;
            return Ok(());
        }
        let lock = self.lock_file("account.lock")?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => return Ok(()),
            Err(error) => return Err(string_error(error)),
        }
        let retry_path = self.data_dir.join("account-retry");
        let previous_retry = fs::read_to_string(&retry_path)
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or_default();
        if background
            && fs::metadata(&retry_path)
                .and_then(|file| file.modified())
                .ok()
                .and_then(|time| time.elapsed().ok())
                .is_some_and(|age| age < Duration::from_secs(previous_retry))
        {
            return Ok(());
        }
        let settings = self.load_settings()?;
        let cached = self
            .account_cache()
            .ok()
            .and_then(|cache| cache.last_account_usage().ok().flatten());
        let now = Utc::now();
        let idle = background
            && usage_index::last_event(&self.cache_path())
                .ok()
                .flatten()
                .is_none_or(|time| now - time >= ChronoDuration::minutes(10));
        if let Some(usage) = cached
            && usage.fetched_at <= now
            && now.timestamp().div_euclid(60) - usage.fetched_at.timestamp().div_euclid(60)
                < if idle { 2 } else { 1 }
        {
            self.dashboard_data.lock().map_err(string_error)?.account =
                DashboardAccountState::Available(usage);
            return Ok(());
        }
        if let Some(generation) = self.begin_account_refresh()? {
            let account = fetch_account(
                self.account_executable(&settings),
                self.codex_home(&settings).as_deref(),
            );
            if matches!(account, DashboardAccountState::Available(_)) {
                let _ = fs::remove_file(&retry_path);
            } else {
                let delay = previous_retry.saturating_mul(2).clamp(120, 960);
                let _ = fs::write(retry_path, delay.to_string());
            }
            update_account_if_current(self, generation, account);
        }
        Ok(())
    }

    fn account_snapshot(&self) -> Result<AccountSnapshot, String> {
        let data = self
            .dashboard_data
            .lock()
            .map_err(|_| "TokenMeter dashboard cache lock is poisoned".to_owned())?;
        let account = data.account.clone();
        let mut history_error = data.history_error.clone();
        drop(data);
        let cache = self.account_cache();
        let codex_account = if matches!(account, DashboardAccountState::Updating(None))
            && self.source_isolation_root.is_none()
            && let Some(usage) = cache
                .as_ref()
                .ok()
                .and_then(|db| db.last_account_usage().ok().flatten())
        {
            DashboardAccount::from(&DashboardAccountState::Available(usage))
        } else {
            DashboardAccount::from(&account)
        };
        let weekly_history = cache
            .and_then(|cache| cache.weekly_usage_history(Utc::now() - ChronoDuration::days(7)))
            .unwrap_or_else(|_| {
                history_error = Some("Could not load usage history.".to_owned());
                Vec::new()
            });
        Ok(AccountSnapshot {
            codex_account,
            weekly_history,
            history_error,
        })
    }

    fn invalidate_dashboard_data(&self) -> Result<(), String> {
        let mut data = self
            .dashboard_data
            .lock()
            .map_err(|_| "TokenMeter dashboard cache lock is poisoned".to_owned())?;
        if self.cache_path().exists() {
            let cache =
                TokenEventCache::open_or_create(&self.cache_path()).map_err(string_error)?;
            usage_index::invalidate(&cache).map_err(string_error)?;
        }
        data.account_generation = data.account_generation.wrapping_add(1);
        data.account_query_in_flight = false;
        Ok(())
    }

    fn scan_epoch(&self) -> u64 {
        self.scan_generation.load(Ordering::SeqCst)
    }

    fn cancel_scan(&self) {
        self.scan_generation.fetch_add(1, Ordering::SeqCst);
    }

    fn scan_is_current(&self, generation: u64) -> bool {
        self.scan_generation.load(Ordering::SeqCst) == generation
    }

    #[cfg(test)]
    fn cached_scan(
        &self,
        settings: &TokenMeterSettings,
        event_after: Option<chrono::DateTime<Utc>>,
    ) -> Result<ScanResult, String> {
        let cache = TokenEventCache::open_or_create(&self.cache_path()).map_err(string_error)?;
        let local_device = TokenDeviceMetadata::new(
            settings.local_device_id.clone(),
            self.local_device_name.clone(),
        );
        let invalid_sync = settings
            .sync_folder_path
            .as_deref()
            .and_then(invalid_sync_folder_status);
        let sync = if invalid_sync.is_none()
            && self.source_isolation_root.is_none()
            && let Some(folder) = settings.sync_folder_path.as_deref()
        {
            TokenSyncStore::new(folder, local_device.clone())
                .with_cache(&cache)
                .cached_outcome(event_after)
        } else {
            None
        };
        let scanner =
            TokenLogScanner::new(self.scanner_roots(settings), local_device, Some(&cache));
        let mut scan = scanner.cached_result(event_after).unwrap_or_default();
        if let Some(status) = invalid_sync {
            scan.sync_status = status;
        } else if let Some(sync) = sync {
            scan.events = merge_local_and_sync(scan.events, sync.events);
            scan.sync_status = sync.status;
            scan.sync_devices = devices(&scan.events);
        }
        Ok(scan)
    }

    fn scan(
        &self,
        settings: &TokenMeterSettings,
        rebuild_cache: bool,
        modified_after: Option<chrono::DateTime<Utc>>,
        event_after: Option<chrono::DateTime<Utc>>,
        synchronize_sync: bool,
        is_cancelled: impl Fn() -> bool,
    ) -> Result<token_meter_core::models::ScanResult, String> {
        let cache = TokenEventCache::open_or_create(&self.cache_path()).map_err(string_error)?;
        let local_device = TokenDeviceMetadata::new(
            settings.local_device_id.clone(),
            self.local_device_name.clone(),
        );
        let scanner = TokenLogScanner::new(
            self.scanner_roots(settings),
            local_device.clone(),
            Some(&cache),
        );
        if rebuild_cache {
            scanner.clear_cache().map_err(string_error)?;
        }
        let invalid_sync = settings
            .sync_folder_path
            .as_deref()
            .and_then(invalid_sync_folder_status);
        let sync_store =
            (invalid_sync.is_none() && synchronize_sync && self.source_isolation_root.is_none())
                .then_some(settings.sync_folder_path.as_deref())
                .flatten()
                .map(|folder| TokenSyncStore::new(folder, local_device.clone()).with_cache(&cache));
        let force_full_export = if !rebuild_cache && modified_after.is_some() {
            sync_store.as_ref().is_some_and(|store| {
                store
                    .local_ledger_needs_full_export(&is_cancelled)
                    .unwrap_or(false)
            })
        } else {
            false
        };
        let mut scan = scanner.scan(
            if force_full_export {
                None
            } else {
                modified_after
            },
            if force_full_export { None } else { event_after },
            &is_cancelled,
        );
        if is_cancelled() {
            return Err(DASHBOARD_REFRESH_CANCELLED.to_owned());
        }
        if let Some(status) = invalid_sync {
            scan.sync_status = status;
        } else if let Some(sync_store) = sync_store {
            let scan_complete = scan.parse_error_count == 0;
            let outcome = sync_store.synchronize(
                if scan_complete { &scan.events } else { &[] },
                (rebuild_cache || force_full_export) && scan_complete,
                event_after,
                &is_cancelled,
            );
            if is_cancelled() {
                return Err(DASHBOARD_REFRESH_CANCELLED.to_owned());
            }
            let mut outcome = outcome;
            if force_full_export && let Some(cutoff) = event_after {
                scan.events.retain(|event| event.timestamp >= cutoff);
            }
            if !scan_complete {
                outcome.status.export_error = Some(
                    "Local sync export was skipped because token source scanning was incomplete."
                        .to_owned(),
                );
            }
            scan.events = merge_local_and_sync(scan.events, outcome.events);
            scan.sync_status = outcome.status;
            scan.sync_devices = devices(&scan.events);
        }
        Ok(scan)
    }

    fn scanner_roots(&self, settings: &TokenMeterSettings) -> ScannerRoots {
        if let Some(root) = &self.source_isolation_root {
            let codex_home = root.join("codex");
            return ScannerRoots {
                codex_sessions: Some(codex_home.join("sessions")),
                codex_archive: Some(codex_home.join("archived_sessions")),
                claude_projects: Some(root.join("claude/projects")),
                hermes_database: Some(root.join("hermes/state.db")),
                ..ScannerRoots::default()
            };
        }
        let codex_home = self.codex_home(settings);
        let roots = |provider: AccountProvider| {
            settings
                .profiles(provider)
                .filter_map(|profile| {
                    if profile.id == "default" && provider != AccountProvider::Antigravity {
                        return None;
                    }
                    if profile.id != "default" && profile.data_dir.is_none() {
                        return None;
                    }
                    let path = self.profile_dir(settings, &profile)?;
                    Some(AccountLogRoot {
                        account_id: profile.id,
                        path: if provider == AccountProvider::Claude {
                            path.join("projects")
                        } else {
                            path
                        },
                    })
                })
                .collect()
        };
        ScannerRoots {
            codex_sessions: codex_home.as_ref().map(|path| path.join("sessions")),
            codex_archive: codex_home
                .as_ref()
                .map(|path| path.join("archived_sessions")),
            claude_projects: settings
                .claude_projects_path
                .as_ref()
                .map(PathBuf::from)
                .or_else(|| {
                    self.claude_home_env
                        .as_ref()
                        .map(|path| path.join("projects"))
                })
                .or_else(|| self.default_source_path(".claude/projects")),
            hermes_database: settings
                .hermes_database_path
                .as_ref()
                .map(PathBuf::from)
                .or_else(|| self.default_source_path(".hermes/state.db")),
            codex_homes: roots(AccountProvider::Codex),
            codex_orca_accounts: self
                .default_orca_data_dir()
                .map(|dir| dir.join("codex-accounts")),
            claude_profile_projects: roots(AccountProvider::Claude),
            antigravity_brains: roots(AccountProvider::Antigravity),
            antigravity_cli_brain: self.default_source_path(".gemini/antigravity-cli/brain"),
            antigravity_orca_sessions: self
                .default_orca_data_dir()
                .map(|dir| dir.join("agy-sessions")),
        }
    }

    fn default_orca_data_dir(&self) -> Option<PathBuf> {
        #[cfg(target_os = "macos")]
        return Some(self.home_dir.join("Library/Application Support/orca"));

        #[cfg(target_os = "windows")]
        return Some(
            self.config_dir_env
                .clone()
                .unwrap_or_else(|| self.home_dir.join("AppData/Roaming"))
                .join("orca"),
        );

        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        return Some(
            self.config_dir_env
                .clone()
                .unwrap_or_else(|| self.home_dir.join(".config"))
                .join("orca"),
        );
    }

    fn codex_home(&self, settings: &TokenMeterSettings) -> Option<PathBuf> {
        if let Some(root) = &self.source_isolation_root {
            return Some(root.join("codex"));
        }
        settings
            .codex_home
            .as_ref()
            .map(PathBuf::from)
            .or_else(|| self.codex_home_env.clone())
            .or_else(|| self.default_source_path(".codex"))
    }

    fn check_sync_account_paths(
        &self,
        settings: &TokenMeterSettings,
        folder: &Path,
    ) -> Result<(), String> {
        let account_dirs = [AccountProvider::Codex, AccountProvider::Claude]
            .into_iter()
            .flat_map(|provider| settings.profiles(provider))
            .filter_map(|profile| self.profile_dir(settings, &profile));
        if std::iter::once(self.data_dir.clone())
            .chain(account_dirs)
            .any(|path| providers::profile_overlaps_sync(&path, folder))
        {
            return Err("Choose a sync folder separate from TokenMeter data and account configuration folders.".into());
        }
        Ok(())
    }

    fn default_source_path(&self, relative: &str) -> Option<PathBuf> {
        Some(self.home_dir.join(relative))
    }

    fn cleanup_targets(&self, settings: &TokenMeterSettings) -> Vec<CleanupTarget> {
        if self.source_isolation_root.is_some() {
            return Vec::new();
        }
        settings
            .profiles(AccountProvider::Codex)
            .filter_map(|profile| {
                let path = self.profile_dir(settings, &profile)?;
                path.is_dir().then(|| CleanupTarget {
                    id: profile.id,
                    path: path.to_string_lossy().into_owned(),
                })
            })
            .collect()
    }

    fn cleanup_preview(
        &self,
        retention_days: u32,
        account_id: Option<&str>,
    ) -> Result<CleanupPreviewResult, String> {
        let settings = self.load_settings()?;
        let targets = self.cleanup_targets(&settings);
        let account_id = account_id
            .or(match targets.as_slice() {
                [target] => Some(target.id.as_str()),
                _ => None,
            })
            .ok_or("Choose a local Codex folder for cleanup.")?;
        let (codex_home, evidence, sync_keys) = self.cleanup_proofs(&settings, account_id)?;
        let plan = plan_codex_session_cleanup(&evidence, &sync_keys, retention_days, Utc::now());
        let result = CleanupPreviewResult {
            plan_id: Uuid::new_v4(),
            candidate_count: plan.eligible_file_count(),
            codex_home: codex_home.to_string_lossy().into_owned(),
            total_bytes: plan.eligible_byte_count().to_string(),
        };
        let mut pending = self
            .cleanup_plan
            .lock()
            .map_err(|_| "TokenMeter cleanup plan lock is poisoned".to_owned())?;
        *pending = Some(PendingCleanup {
            id: result.plan_id,
            plan,
            account_id: account_id.into(),
            codex_home,
        });
        Ok(result)
    }

    fn cleanup_apply(&self, plan_id: Uuid) -> Result<CleanupApplyResult, String> {
        let mut plans = self
            .cleanup_plan
            .lock()
            .map_err(|_| "TokenMeter cleanup plan lock is poisoned".to_owned())?;
        if plans.as_ref().is_none_or(|pending| pending.id != plan_id) {
            return Err("Cleanup preview expired; preview again before archiving.".to_owned());
        }
        let pending = plans.take().expect("matching cleanup plan exists");
        drop(plans);
        let settings = self.load_settings()?;
        let (codex_home, evidence, sync_keys) =
            self.cleanup_proofs(&settings, &pending.account_id)?;
        if !crate::platform_paths_equal(&pending.codex_home, &codex_home) {
            return Err("The selected Codex folder changed. Preview cleanup again.".into());
        }
        let request = pending
            .plan
            .archive_request(&evidence, &sync_keys)
            .map_err(string_error)?;
        let destination = cleanup_archive_path(&codex_home, pending.plan.retention_days);
        let inspection = create_cleanup_archive(&codex_home, &destination, &request, &evidence)
            .map_err(string_error)?;
        let authorization = pending
            .plan
            .authorize_removal(&evidence, &sync_keys, &inspection)
            .map_err(string_error)?;
        let result = remove_cleanup_sources(&codex_home, &destination, &evidence, &authorization)
            .map_err(string_error)?;
        self.refresh_dashboard_data(&settings, false, true, || false)?;
        Ok(CleanupApplyResult {
            archived_count: result.archived_file_count,
        })
    }

    fn cleanup_proofs(
        &self,
        settings: &TokenMeterSettings,
        account_id: &str,
    ) -> Result<(PathBuf, Vec<CodexSessionEvidence>, BTreeSet<String>), String> {
        if self.source_isolation_root.is_some() {
            return Err("Session cleanup is disabled in updater QA.".to_owned());
        }
        let sync_folder = settings
            .sync_folder_path
            .as_deref()
            .ok_or_else(|| "Choose a sync folder before cleaning Codex sessions.".to_owned())?;
        if !Path::new(sync_folder).is_dir() {
            return Err("The configured sync folder is unavailable.".to_owned());
        }
        let profile = settings
            .profiles(AccountProvider::Codex)
            .find(|profile| profile.id == account_id)
            .ok_or("Select a local Codex profile before cleaning sessions.")?;
        let codex_home = self.profile_dir(settings, &profile).ok_or_else(|| {
            "Configure an absolute Codex home before cleaning sessions.".to_owned()
        })?;
        let codex_home = fs::canonicalize(codex_home)
            .map_err(|_| "The configured Codex home is unavailable.".to_owned())?;
        let scan = self.scan(settings, false, None, None, true, || false)?;
        if !scan.sync_status.exists
            || scan.sync_status.export_error.is_some()
            || scan.sync_status.parse_error_count != 0
        {
            return Err("Sync verification failed; no Codex sessions were changed.".to_owned());
        }
        let sync_keys = scan
            .events
            .iter()
            .map(|event| format!("{}|{}", event.device_id, event.id))
            .collect();
        let cache = TokenEventCache::open_or_create(&self.cache_path()).map_err(string_error)?;
        let files = TokenLogScanner::new(
            ScannerRoots {
                codex_sessions: Some(codex_home.join("sessions")),
                codex_archive: Some(codex_home.join("archived_sessions")),
                ..ScannerRoots::default()
            },
            TokenDeviceMetadata::new(
                settings.local_device_id.clone(),
                self.local_device_name.clone(),
            ),
            None,
        )
        .find_codex_files();
        let evidence = files
            .into_iter()
            .map(|path| cleanup_evidence(&codex_home, &cache, &path))
            .collect::<Result<Vec<_>, _>>()?;
        Ok((codex_home, evidence, sync_keys))
    }

    fn dashboard_settings(&self, settings: &TokenMeterSettings) -> DashboardSettings {
        DashboardSettings {
            show_full_token_numbers: settings.show_full_token_numbers,
            sync_folder_path: settings.sync_folder_path.clone(),
            icloud_sync_folder_path: self.icloud_sync_folder_path(),
            local_device_id: settings.local_device_id.clone(),
            local_device_name: self.local_device_name.clone(),
            codex_home: settings.codex_home.clone(),
            claude_projects_path: settings.claude_projects_path.clone(),
            hermes_database_path: settings.hermes_database_path.clone(),
            codex_executable_path: settings.codex_executable_path.clone(),
            antigravity_brain_path: settings.antigravity_brain_path.clone(),
            antigravity_executable_path: settings.antigravity_executable_path.clone(),
            claude_executable_path: settings.claude_executable_path.clone(),
        }
    }

    fn icloud_sync_folder_path(&self) -> Option<String> {
        #[cfg(target_os = "macos")]
        {
            if self.source_isolation_root.is_some() {
                return None;
            }
            let home = fs::canonicalize(&self.home_dir).ok()?;
            let mut root = self.home_dir.clone();
            for component in ["Library", "Mobile Documents", "com~apple~CloudDocs"] {
                root.push(component);
                let metadata = fs::symlink_metadata(&root).ok()?;
                if !metadata.is_dir() || metadata.file_type().is_symlink() {
                    return None;
                }
            }
            let canonical_root = fs::canonicalize(&root).ok()?;
            if !canonical_root.starts_with(home) {
                return None;
            }
            let folder = root.join("TokenMeter");
            match fs::symlink_metadata(&folder) {
                Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                _ => return None,
            }
            folder.into_os_string().into_string().ok()
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn prepare_icloud_sync_folder_if_default(&self, path: &Path) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            let expected = self
                .home_dir
                .join("Library/Mobile Documents/com~apple~CloudDocs/TokenMeter");
            if path != expected {
                return Ok(());
            }
            if self.icloud_sync_folder_path().as_deref() != expected.to_str() {
                return Err("The iCloud Drive sync folder is unavailable or unsafe.".to_owned());
            }
            match fs::create_dir(&expected) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.to_string()),
            }
            if self.icloud_sync_folder_path().as_deref() != expected.to_str() {
                return Err("The iCloud Drive sync folder is unavailable or unsafe.".to_owned());
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = path;
        Ok(())
    }

    fn account_executable<'a>(&'a self, settings: &'a TokenMeterSettings) -> Option<&'a OsStr> {
        settings
            .codex_executable_path
            .as_deref()
            .map(OsStr::new)
            .or(self.account_executable.as_deref())
    }
}

fn update_account_if_current(
    state: &TokenMeterState,
    generation: u64,
    account: DashboardAccountState,
) -> bool {
    let Ok(mut data) = state.dashboard_data.lock() else {
        return false;
    };
    if data.account_generation != generation {
        return false;
    }
    data.account_query_in_flight = false;
    if let DashboardAccountState::Available(usage) = &account {
        data.history_error = state
            .account_cache()
            .and_then(|cache| cache.record_account_usage(usage))
            .err()
            .map(|_| "Could not save usage history.".to_owned());
    }
    data.account = account;
    true
}

fn fetch_account(executable: Option<&OsStr>, home: Option<&Path>) -> DashboardAccountState {
    fetch_codex_profile(executable, home, false, Duration::from_secs(15))
        .and_then(|result| result.usage)
        .map(DashboardAccountState::Available)
        .unwrap_or_else(|_| {
            DashboardAccountState::Unavailable(
                "Codex account status is unavailable. Check that Codex is installed and signed in."
                    .to_owned(),
            )
        })
}

#[derive(Clone, Copy)]
enum PathKind {
    Directory,
    File,
}

fn checked_path(value: Option<String>, kind: PathKind) -> Result<Option<String>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_empty() {
        return Ok(None);
    }
    let path = Path::new(&value);
    if !path.is_absolute() {
        return Err("path must be absolute".to_owned());
    }
    if path.exists()
        && match kind {
            PathKind::Directory => !path.is_dir(),
            PathKind::File => !path.is_file(),
        }
    {
        return Err(match kind {
            PathKind::Directory => "path must identify a directory",
            PathKind::File => "path must identify a file",
        }
        .to_owned());
    }
    Ok(Some(value))
}

fn checked_sync_folder_path(value: Option<String>) -> Result<Option<String>, String> {
    let value = checked_path(value, PathKind::Directory)?;
    if let Some(path) = value.as_deref()
        && let Some(error) = invalid_sync_folder_error(Path::new(path))
    {
        return Err(error);
    }
    Ok(value)
}

fn invalid_sync_folder_status(path: &str) -> Option<SyncFolderStatus> {
    Some(SyncFolderStatus {
        path: Some(path.to_owned()),
        exists: Path::new(path).is_dir(),
        export_error: Some(invalid_sync_folder_error(Path::new(path))?),
        ..SyncFolderStatus::default()
    })
}

fn invalid_sync_folder_error(path: &Path) -> Option<String> {
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| {
            name.eq_ignore_ascii_case("devices") || name.eq_ignore_ascii_case("limits")
        })
        .then(|| {
            "Choose the TokenMeter sync root containing the devices and limits folders.".to_owned()
        })
}

fn checked_executable_path(value: Option<String>) -> Result<Option<String>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_empty() {
        return Ok(None);
    }
    let path = Path::new(&value);
    if !path.is_absolute() {
        return Err("Codex executable path must be absolute".to_owned());
    }
    let metadata = fs::metadata(path).map_err(|_| {
        "Codex executable path must identify an existing executable file".to_owned()
    })?;
    if !metadata.is_file() {
        return Err("Codex executable path must identify an existing executable file".to_owned());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err(
                "Codex executable path must identify an existing executable file".to_owned(),
            );
        }
    }
    Ok(Some(value))
}

fn cleanup_evidence(
    codex_home: &Path,
    cache: &TokenEventCache,
    path: &Path,
) -> Result<CodexSessionEvidence, String> {
    let canonical = fs::canonicalize(path).map_err(string_error)?;
    let relative = canonical.strip_prefix(codex_home).map_err(|_| {
        "Refusing to inspect a Codex session outside the configured home.".to_owned()
    })?;
    let snapshot = cleanup_source_snapshot(codex_home, relative).map_err(string_error)?;
    let origin_path = canonical.to_string_lossy();
    let cached_event_keys = cache
        .origin_file(OriginKind::LocalLog, &origin_path)
        .map_err(string_error)?
        .filter(|origin| origin.source.as_deref() == Some("codex") && !origin.parse_error)
        .map(|_| {
            cache
                .events_for_origin(OriginKind::LocalLog, &origin_path)
                .map(|records| {
                    records
                        .into_iter()
                        .map(|record| format!("{}|{}", record.device_id, record.event_id))
                        .collect()
                })
        })
        .transpose()
        .map_err(string_error)?;
    Ok(CodexSessionEvidence {
        snapshot,
        cached_event_keys,
    })
}

fn cleanup_archive_path(codex_home: &Path, retention_days: u32) -> PathBuf {
    codex_home.join("session_archives").join(format!(
        "codex-sessions-older-than-{}d-{}-{}.zip",
        retention_days.max(1),
        Utc::now().format("%Y%m%d-%H%M%S"),
        Uuid::new_v4()
    ))
}

fn devices(events: &[token_meter_core::models::TokenEvent]) -> Vec<TokenDeviceMetadata> {
    events
        .iter()
        .map(|event| (event.device_id.clone(), event.device_name.clone()))
        .collect::<BTreeMap<_, _>>()
        .into_iter()
        .map(|(id, name)| TokenDeviceMetadata::new(id, name))
        .collect()
}

fn string_error(error: impl std::fmt::Display) -> String {
    error.to_string()
}

#[cfg(target_os = "macos")]
fn local_device_name() -> String {
    use std::{ffi::CStr, ffi::c_char, ffi::c_void};

    const UTF8: u32 = 0x0800_0100;

    #[link(name = "SystemConfiguration", kind = "framework")]
    unsafe extern "C" {
        fn SCDynamicStoreCopyComputerName(
            store: *const c_void,
            name_encoding: *mut u32,
        ) -> *const c_void;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringGetLength(value: *const c_void) -> isize;
        fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
        fn CFStringGetCString(
            value: *const c_void,
            buffer: *mut c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;
        fn CFRelease(value: *const c_void);
    }

    // SAFETY: NULL requests the documented temporary dynamic-store session.
    let name = unsafe { SCDynamicStoreCopyComputerName(std::ptr::null(), std::ptr::null_mut()) };
    if name.is_null() {
        return "This Mac".to_owned();
    }
    let decoded = (|| {
        // SAFETY: `name` is a live CFString returned above.
        let length = unsafe { CFStringGetLength(name) };
        // SAFETY: uses the valid CFString length and a public CoreFoundation encoding constant.
        let maximum = unsafe { CFStringGetMaximumSizeForEncoding(length, UTF8) };
        let buffer_size = maximum.checked_add(1)?;
        let mut buffer: Vec<c_char> = vec![0; usize::try_from(buffer_size).ok()?];
        // SAFETY: the buffer has the exact size passed to CoreFoundation and remains live.
        if unsafe { CFStringGetCString(name, buffer.as_mut_ptr(), buffer_size, UTF8) } == 0 {
            return None;
        }
        // SAFETY: CFStringGetCString guarantees a terminating NUL on success.
        let value = unsafe { CStr::from_ptr(buffer.as_ptr()) }
            .to_str()
            .ok()?
            .to_owned();
        (!value.is_empty()).then_some(value)
    })();
    // SAFETY: balances the retained result from SCDynamicStoreCopyComputerName.
    unsafe { CFRelease(name) };
    decoded.unwrap_or_else(|| "This Mac".to_owned())
}

#[cfg(target_os = "windows")]
fn local_device_name() -> String {
    use windows_sys::Win32::System::SystemInformation::{
        ComputerNamePhysicalDnsHostname, GetComputerNameExW,
    };

    let mut size = 0_u32;
    // SAFETY: the documented sizing call accepts a NULL output buffer.
    unsafe {
        GetComputerNameExW(
            ComputerNamePhysicalDnsHostname,
            std::ptr::null_mut(),
            &raw mut size,
        )
    };
    if size == 0 {
        return "This PC".to_owned();
    }
    let mut buffer = vec![0_u16; size as usize];
    // SAFETY: the buffer capacity is the size returned by the sizing call.
    let succeeded = unsafe {
        GetComputerNameExW(
            ComputerNamePhysicalDnsHostname,
            buffer.as_mut_ptr(),
            &raw mut size,
        )
    } != 0;
    if !succeeded {
        return "This PC".to_owned();
    }
    buffer.truncate(size as usize);
    String::from_utf16(&buffer)
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "This PC".to_owned())
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn local_device_name() -> String {
    "This device".to_owned()
}

#[cfg(target_os = "macos")]
fn current_first_weekday() -> Result<Weekday, String> {
    use std::ffi::c_void;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFCalendarCopyCurrent() -> *const c_void;
        fn CFCalendarGetFirstWeekday(calendar: *const c_void) -> isize;
        fn CFRelease(value: *const c_void);
    }

    // SAFETY: CoreFoundation returns a retained CFCalendar; it is checked and released once.
    let calendar = unsafe { CFCalendarCopyCurrent() };
    if calendar.is_null() {
        return Err("current calendar is unavailable".to_owned());
    }
    // SAFETY: `calendar` is a live CFCalendar returned above.
    let first = unsafe { CFCalendarGetFirstWeekday(calendar) };
    // SAFETY: balances the retained result from CFCalendarCopyCurrent.
    unsafe { CFRelease(calendar) };
    match first {
        1 => Ok(Weekday::Sun),
        2 => Ok(Weekday::Mon),
        3 => Ok(Weekday::Tue),
        4 => Ok(Weekday::Wed),
        5 => Ok(Weekday::Thu),
        6 => Ok(Weekday::Fri),
        7 => Ok(Weekday::Sat),
        _ => Err(format!(
            "current calendar returned invalid first weekday {first}"
        )),
    }
}

#[cfg(target_os = "windows")]
fn current_first_weekday() -> Result<Weekday, String> {
    use windows_sys::Win32::Globalization::{
        GetLocaleInfoEx, LOCALE_IFIRSTDAYOFWEEK, LOCALE_RETURN_NUMBER,
    };

    let mut first = 0_u32;
    // SAFETY: a DWORD is the documented output buffer for LOCALE_RETURN_NUMBER.
    let result = unsafe {
        GetLocaleInfoEx(
            std::ptr::null(),
            LOCALE_IFIRSTDAYOFWEEK | LOCALE_RETURN_NUMBER,
            (&raw mut first).cast(),
            2,
        )
    };
    if result == 0 {
        return Err("current locale first weekday is unavailable".to_owned());
    }
    match first {
        0 => Ok(Weekday::Mon),
        1 => Ok(Weekday::Tue),
        2 => Ok(Weekday::Wed),
        3 => Ok(Weekday::Thu),
        4 => Ok(Weekday::Fri),
        5 => Ok(Weekday::Sat),
        6 => Ok(Weekday::Sun),
        _ => Err(format!(
            "current locale returned invalid first weekday {first}"
        )),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn current_first_weekday() -> Result<Weekday, String> {
    Ok(Weekday::Mon)
}

#[cfg(test)]
mod tests {
    use std::{
        fs::FileTimes,
        sync::mpsc::{self, RecvTimeoutError},
        thread,
        time::{Duration, SystemTime},
    };

    use super::*;

    fn state(root: &Path) -> TokenMeterState {
        TokenMeterState {
            operation: Mutex::new(()),
            scan_generation: AtomicU64::new(0),
            dashboard_data: Arc::new(Mutex::new(DashboardData {
                account: DashboardAccountState::Updating(None),
                account_generation: 0,
                account_query_in_flight: false,
                history_error: None,
            })),
            cleanup_plan: Mutex::new(None),
            data_dir: root.join("TokenMeter"),
            source_isolation_root: None,
            home_dir: root.join("home"),
            legacy_preferences: None,
            codex_home_env: None,
            claude_home_env: None,
            config_dir_env: None,
            account_logins: Default::default(),
            account_executable: Some(root.join("missing-codex").into_os_string()),
            local_device_name: "Test device".into(),
        }
    }

    fn write_codex_session(path: &Path, timestamp: &str, input: i64) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let value = serde_json::json!({
            "timestamp": timestamp,
            "payload": {
                "cwd": "/tmp/project",
                "model": "gpt",
                "info": {
                    "last_token_usage": {"input_tokens": input, "total_tokens": input},
                    "total_token_usage": {"input_tokens": input, "total_tokens": input},
                },
            },
        });
        fs::write(path, format!("{value}\n")).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn legacy_mac_id_is_reconciled_with_its_current_ledger_before_republishing() {
        use token_meter_core::{
            dashboard::DashboardFilters,
            models::TokenSource,
            sync::{SyncLedgerRecord, read_ledger, rewrite_local_ledger_v2},
        };

        let directory = tempfile::tempdir().unwrap();
        let mut state = state(directory.path());
        let prefs = directory.path().join("local.tokenmeter.app.plist");
        state.legacy_preferences = Some(prefs.clone());
        let mut plist = plist::Dictionary::new();
        plist.insert("tokenMeter.localDeviceId".into(), "previous-mac".into());
        plist::Value::Dictionary(plist)
            .to_file_xml(prefs.with_file_name("TokenMeter.plist"))
            .unwrap();
        let mut settings = state.load_settings().unwrap();
        assert_eq!(settings.local_device_id, "previous-mac");

        let sync = directory.path().join("sync");
        fs::create_dir(&sync).unwrap();
        settings.sync_folder_path = Some(sync.to_string_lossy().into_owned());
        let sessions = state.home_dir.join(".codex/sessions");
        let duplicate = sessions.join("duplicate.jsonl");
        let unique = sessions.join("unique.jsonl");
        write_codex_session(&duplicate, "2026-01-01T00:00:00.000Z", 10);
        write_codex_session(&unique, "2026-01-01T00:10:00.000Z", 20);
        let mut previous = state
            .scan(&settings, false, None, None, false, || false)
            .unwrap();
        let cache = TokenEventCache::open_or_create(&state.cache_path()).unwrap();
        usage_index::prepare(&cache).unwrap();
        previous.sync_status.exists = true;
        usage_index::publish(&cache, previous.clone(), None, || false).unwrap();
        fs::remove_file(duplicate).unwrap();
        fs::remove_file(unique).unwrap();

        settings.local_device_id = "current-mac".into();
        settings.save(&state.settings_path()).unwrap();
        let event = &previous.events[0];
        let ledger_for = |id: &str, usage: token_meter_core::models::TokenUsage| {
            let path = TokenSyncStore::new(&sync, TokenDeviceMetadata::new(id, "Test device"))
                .local_ledger_path();
            rewrite_local_ledger_v2(
                &path,
                vec![SyncLedgerRecord::v2(
                    id.into(),
                    "Test device".into(),
                    event.id.clone(),
                    event.timestamp,
                    event.source,
                    event.model.clone(),
                    &event.project_path,
                    &event.session_id,
                    usage,
                )],
            )
            .unwrap();
            path
        };
        let peer = ledger_for("separate-pc", event.usage);
        let current = ledger_for("current-mac", previous.events[1].usage);
        let store = TokenSyncStore::new(
            &sync,
            TokenDeviceMetadata::new("current-mac", "Test device"),
        )
        .with_cache(&cache);
        assert!(
            !store
                .migrate_legacy_local_device("previous-mac", || false)
                .unwrap()
        );
        ledger_for("current-mac", event.usage);
        let ambiguous = ledger_for("previous-mac", event.usage);
        assert!(
            !store
                .migrate_legacy_local_device("previous-mac", || false)
                .unwrap()
        );
        fs::remove_file(ambiguous).unwrap();
        assert!(
            state
                .refresh_dashboard_data(&settings, false, true, || true)
                .is_err()
        );

        let request = DashboardRequest {
            source: TokenSource::All,
            range: "All".into(),
            bucket: "auto".into(),
            filters: DashboardFilters::default(),
        };
        let before = serde_json::to_value(state.dashboard(&request).unwrap().unwrap()).unwrap();
        assert_eq!(before["total"]["total"], "30");
        for _ in 0..2 {
            state
                .refresh_dashboard_data(&settings, false, true, || false)
                .unwrap();
            let after = serde_json::to_value(state.dashboard(&request).unwrap().unwrap()).unwrap();
            assert_eq!(after["total"]["total"], "40");
            let devices = after["filterOptions"]["devices"].as_array().unwrap();
            assert_eq!(devices.len(), 2);
            assert_eq!(devices[0]["id"], "current-mac");
            assert_eq!(devices[1]["id"], "separate-pc");
            assert_ne!(devices[0]["name"], devices[1]["name"]);
        }
        assert_eq!(read_ledger(&current, None).unwrap().records.len(), 2);
        assert_eq!(read_ledger(&peer, None).unwrap().records.len(), 1);
        assert_eq!(state.load_settings().unwrap().device_colors.len(), 2);
    }

    #[test]
    fn cached_dashboard_is_immediate_and_refresh_adds_new_events() {
        use token_meter_core::{dashboard::DashboardFilters, models::TokenSource};

        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path());
        let sessions = state.home_dir.join(".codex/sessions/2026");
        write_codex_session(
            &sessions.join("cached.jsonl"),
            "2026-01-01T00:00:00.000Z",
            10,
        );
        let settings = state.load_settings().unwrap();
        assert_eq!(
            state
                .refresh_dashboard_data(&settings, false, true, || false)
                .unwrap(),
            1
        );
        write_codex_session(&sessions.join("new.jsonl"), "2026-01-02T00:00:00.000Z", 20);
        let request = DashboardRequest {
            source: TokenSource::All,
            range: "All".into(),
            bucket: "auto".into(),
            filters: DashboardFilters::default(),
        };

        assert_eq!(state.dashboard(&request).unwrap().unwrap().event_count, 1);
        state.collect_usage().unwrap();
        let refreshed = state.dashboard(&request).unwrap().unwrap();
        assert_eq!(refreshed.event_count, 2);
    }

    #[test]
    fn local_usage_advances_while_sync_is_busy_and_preserves_remote_history() {
        use token_meter_core::{
            dashboard::DashboardFilters,
            models::{TokenSource, TokenUsage},
            sync::{SyncLedgerRecord, read_ledger, rewrite_local_ledger_v2},
        };
        let dir = tempfile::tempdir().unwrap();
        let app = state(dir.path());
        let folder = dir.path().join("sync");
        let remote = folder.join("devices/remote.jsonl");
        fs::create_dir_all(remote.parent().unwrap()).unwrap();
        let sessions = app.home_dir.join(".codex/sessions");
        let mut settings = app.load_settings().unwrap();
        settings.sync_folder_path = Some(folder.to_string_lossy().into_owned());
        settings.save(&app.settings_path()).unwrap();
        let local = TokenSyncStore::new(
            &folder,
            TokenDeviceMetadata::new(&settings.local_device_id, "Mac"),
        )
        .local_ledger_path();
        let peer = |amount| {
            SyncLedgerRecord::v2(
                "remote".into(),
                "Remote".into(),
                "r1".into(),
                "2026-01-01T12:01:01Z".parse().unwrap(),
                TokenSource::Codex,
                "gpt".into(),
                "/project",
                "remote-session",
                TokenUsage::new(amount, 0, 0, 0, 0, 0, None),
            )
        };
        rewrite_local_ledger_v2(&remote, [peer(30)]).unwrap();
        let request = DashboardRequest {
            source: TokenSource::All,
            range: "All".into(),
            bucket: "auto".into(),
            filters: DashboardFilters::default(),
        };
        let dashboard = || app.dashboard(&request).unwrap().unwrap();
        write_codex_session(&sessions.join("main.jsonl"), "2026-01-01T12:00:00Z", 10);
        assert!(app.collect_local_usage().unwrap());
        assert!(!local.exists());
        assert_eq!(dashboard().total.total, "10");
        assert!(app.sync_usage().unwrap());
        let synced = dashboard();
        assert_eq!(synced.total.total, "40");
        assert_eq!(synced.event_count, 2);
        assert!(synced.sync_status.last_synced_at.is_some());
        // Reproduce a separate process holding the cloud lock. The same hour
        // contains both a local session and a cached, remote-only session.
        let busy = app.lock_file("usage-sync.lock").unwrap();
        busy.lock().unwrap();
        write_codex_session(&sessions.join("sub.jsonl"), "2026-01-01T12:02:00Z", 7);
        assert!(app.collect_local_usage().unwrap());
        assert!(!app.sync_usage().unwrap());
        let ahead = dashboard();
        assert_eq!(ahead.total.total, "47");
        assert_eq!(
            ahead.sync_status.last_synced_at,
            synced.sync_status.last_synced_at
        );
        assert_eq!(read_ledger(&local, None).unwrap().records.len(), 1);
        drop(busy);

        // A partial cloud write must neither remove the previous remote data
        // nor advance the last successful sync time.
        fs::write(&remote, b"{incomplete\n").unwrap();
        assert!(app.sync_usage().unwrap());
        let failed = dashboard();
        assert!(failed.sync_status.parse_error_count > 0);
        assert_eq!(
            failed.sync_status.last_synced_at,
            synced.sync_status.last_synced_at
        );
        assert_eq!(failed.total.total, "47");
        rewrite_local_ledger_v2(&remote, [peer(60)]).unwrap();
        assert!(app.sync_usage().unwrap());
        let recovered = dashboard();
        assert_eq!(recovered.scanned_at, ahead.scanned_at);
        assert_eq!(recovered.total.total, "77");
        assert_eq!(recovered.event_count, 3);
        assert_eq!(read_ledger(&local, None).unwrap().records.len(), 2);
        assert_eq!(recovered.sync_status.parse_error_count, 0);
        assert!(app.collect_usage().unwrap());
        assert_eq!(dashboard().total.total, "77");
        assert_eq!(dashboard().sync_status.exported_event_count, 0);

        // Disabling and re-enabling the same folder must not double count or
        // lose remote-only history, even with no new file writes.
        settings.sync_folder_path = None;
        settings.save(&app.settings_path()).unwrap();
        app.invalidate_dashboard_data().unwrap();
        app.collect_usage().unwrap();
        assert_eq!(dashboard().total.total, "17");
        settings.sync_folder_path = Some(folder.to_string_lossy().into_owned());
        settings.save(&app.settings_path()).unwrap();
        app.invalidate_dashboard_data().unwrap();
        app.collect_usage().unwrap();
        assert_eq!(dashboard().total.total, "77");
    }

    #[test]
    fn first_dashboard_paints_an_empty_cache_before_scanning_sources() {
        use token_meter_core::{dashboard::DashboardFilters, models::TokenSource};

        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path());
        write_codex_session(
            &state.home_dir.join(".codex/sessions/local.jsonl"),
            "2026-01-01T00:00:00.000Z",
            10,
        );
        let sync = directory.path().join("sync");
        let ledger = sync.join("devices/remote.jsonl");
        fs::create_dir_all(ledger.parent().unwrap()).unwrap();
        fs::write(&ledger, "not json\n").unwrap();
        let mut settings = state.load_settings().unwrap();
        settings.sync_folder_path = Some(sync.to_string_lossy().into_owned());
        settings.save(&state.settings_path()).unwrap();
        let request = DashboardRequest {
            source: TokenSource::All,
            range: "All".into(),
            bucket: "auto".into(),
            filters: DashboardFilters::default(),
        };

        let dashboard = state.dashboard(&request).unwrap().unwrap();

        assert_eq!(dashboard.event_count, 0);
        let cache = TokenEventCache::open_or_create(&state.cache_path()).unwrap();
        assert!(
            cache
                .origin_file(
                    OriginKind::SyncLedger,
                    &ledger.canonicalize().unwrap().to_string_lossy(),
                )
                .unwrap()
                .is_none()
        );
        state.collect_usage().unwrap();
        assert_eq!(state.dashboard(&request).unwrap().unwrap().event_count, 1);
    }

    #[test]
    fn disabling_sync_keeps_ledger_cache_for_reenable() {
        use chrono::TimeZone;
        use token_meter_core::{
            models::{TokenSource, TokenUsage},
            sync::{SyncLedgerRecord, rewrite_local_ledger_v2},
        };

        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path());
        let sync = directory.path().join("sync");
        let ledger = sync.join("devices/remote.jsonl");
        fs::create_dir(&sync).unwrap();
        rewrite_local_ledger_v2(
            &ledger,
            [SyncLedgerRecord::v2(
                "remote".into(),
                "Remote".into(),
                "event".into(),
                Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
                TokenSource::Codex,
                "gpt".into(),
                "/project",
                "session",
                TokenUsage::default(),
            )],
        )
        .unwrap();
        let mut settings = state.load_settings().unwrap();
        settings.sync_folder_path = Some(sync.to_string_lossy().into_owned());
        state
            .scan(&settings, false, None, None, true, || false)
            .unwrap();
        let cache = TokenEventCache::open_or_create(&state.cache_path()).unwrap();
        let key = ledger
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            cache
                .origin_file(OriginKind::SyncLedger, &key)
                .unwrap()
                .is_some()
        );

        settings.sync_folder_path = None;
        state
            .scan(&settings, false, None, None, true, || false)
            .unwrap();

        assert!(
            cache
                .origin_file(OriginKind::SyncLedger, &key)
                .unwrap()
                .is_some()
        );
    }

    #[cfg(unix)]
    #[test]
    fn background_invocation_samples_weekly_usage_without_a_window() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let mut collector = state(directory.path());
        let executable = directory.path().join("codex-fixture");
        fs::write(
            &executable,
            r#"#!/bin/sh
read -r initialize
printf '%s
' '{"id":1,"result":{"userAgent":"fixture"}}'
read -r initialized
read -r limits
printf '%s
' '{"id":2,"result":{"rateLimits":{"primary":{"usedPercent":22,"windowDurationMins":10080,"resetsAt":1800000000}}}}'
"#,
        ).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        collector.account_executable = Some(executable.into_os_string());

        background::collect_enabled(&collector).unwrap();
        assert!(!collector.cache_path().exists());

        fs::create_dir_all(&collector.data_dir).unwrap();
        fs::write(collector.data_dir.join("background-enabled"), []).unwrap();
        background::collect_enabled(&collector).unwrap();

        let app = state(directory.path());
        let snapshot = app.account_snapshot().unwrap();
        assert_eq!(snapshot.weekly_history.len(), 1);
        assert_eq!(snapshot.weekly_history[0].used_percent, 22);
        assert_eq!(snapshot.codex_account.status, "available");
        assert!(usage_index::last_scan(&app.cache_path()).unwrap().is_some());

        background::collect_enabled(&collector).unwrap();
        let history = app.account_snapshot().unwrap().weekly_history;
        assert!((1..=2).contains(&history.len()));
        assert!(history.iter().all(|sample| sample.used_percent == 22));
        assert!(history.windows(2).all(|pair| {
            pair[0].fetched_at.timestamp().div_euclid(60)
                < pair[1].fetched_at.timestamp().div_euclid(60)
        }));
    }

    #[test]
    fn all_reads_published_history_without_scanning() {
        use token_meter_core::{dashboard::DashboardFilters, models::TokenSource};

        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path());
        let session = state.home_dir.join(".codex/sessions/old.jsonl");
        write_codex_session(&session, "2025-01-01T00:00:00.000Z", 10);
        let old = SystemTime::now() - Duration::from_secs(60 * 60 * 24 * 30);
        OpenOptions::new()
            .write(true)
            .open(&session)
            .unwrap()
            .set_times(FileTimes::new().set_modified(old))
            .unwrap();
        let request = DashboardRequest {
            source: TokenSource::All,
            range: "All".into(),
            bucket: "auto".into(),
            filters: DashboardFilters::default(),
        };

        let dashboard = state.dashboard(&request).unwrap().unwrap();

        assert_eq!(dashboard.event_count, 0);

        state.collect_usage().unwrap();
        assert_eq!(state.dashboard(&request).unwrap().unwrap().event_count, 1);
    }

    #[test]
    fn cancelled_refresh_preserves_the_previous_dashboard() {
        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path());
        let settings = state.load_settings().unwrap();
        state.collect_usage().unwrap();
        let cache = TokenEventCache::open_or_create(&state.cache_path()).unwrap();
        let before = usage_index::published_status(&cache).unwrap().unwrap();
        let error = state
            .refresh_dashboard_data(&settings, false, true, || true)
            .unwrap_err();
        assert_eq!(error, DASHBOARD_REFRESH_CANCELLED);
        assert_eq!(
            usage_index::published_status(&cache).unwrap().unwrap(),
            before
        );
    }

    #[test]
    fn stale_account_worker_cannot_replace_the_current_generation() {
        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path());
        state.dashboard_data.lock().unwrap().account_generation = 2;

        assert!(!update_account_if_current(
            &state,
            1,
            DashboardAccountState::Unavailable("stale".into()),
        ));
        assert!(matches!(
            &state.dashboard_data.lock().unwrap().account,
            DashboardAccountState::Updating(None)
        ));
        assert!(update_account_if_current(
            &state,
            2,
            DashboardAccountState::Unavailable("current".into()),
        ));
    }

    fn weekly_account(used_percent: i64) -> token_meter_core::account::CodexAccountUsage {
        let fetched_at = Utc::now();
        token_meter_core::account::CodexAccountUsage {
            five_hour_window: None,
            seven_day_window: Some(token_meter_core::account::CodexRateLimitWindow {
                used_percent,
                window_duration_minutes: 10_080,
                resets_at: fetched_at + ChronoDuration::days(3),
            }),
            reset_credits: None,
            fetched_at,
        }
    }

    #[test]
    fn log_refresh_and_account_refresh_share_the_running_account_query() {
        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path());
        let generation = state.begin_account_refresh().unwrap().unwrap();
        assert!(state.dashboard_data.lock().unwrap().account_query_in_flight);
        assert_eq!(
            state.refresh_account().unwrap().codex_account.status,
            "updating"
        );
        state
            .refresh_dashboard_data(&state.load_settings().unwrap(), false, true, || false)
            .unwrap();
        {
            let data = state.dashboard_data.lock().unwrap();
            assert_eq!(data.account_generation, generation);
            assert!(data.account_query_in_flight);
        }
        assert!(update_account_if_current(
            &state,
            generation,
            DashboardAccountState::Available(weekly_account(42)),
        ));
        assert!(!state.dashboard_data.lock().unwrap().account_query_in_flight);
        assert_eq!(state.account_snapshot().unwrap().weekly_history.len(), 1);
        assert!(state.begin_account_refresh().unwrap().unwrap() > generation);
    }

    #[test]
    fn invalidation_releases_query_and_stale_completion_cannot_release_its_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path());
        let stale_generation = state.begin_account_refresh().unwrap().unwrap();
        state.invalidate_dashboard_data().unwrap();
        assert!(!state.dashboard_data.lock().unwrap().account_query_in_flight);
        let generation = state.begin_account_refresh().unwrap().unwrap();
        assert!(generation > stale_generation);
        assert!(!update_account_if_current(
            &state,
            stale_generation,
            DashboardAccountState::Available(weekly_account(10)),
        ));
        assert!(!state.account_cache_path().exists());
        assert!(state.dashboard_data.lock().unwrap().account_query_in_flight);
        assert!(state.begin_account_refresh().unwrap().is_none());
        assert!(update_account_if_current(
            &state,
            generation,
            DashboardAccountState::Unavailable("fixture failure".into()),
        ));
        assert!(!state.dashboard_data.lock().unwrap().account_query_in_flight);
        assert!(state.begin_account_refresh().unwrap().is_some());
    }

    #[test]
    fn account_only_refresh_preserves_history_on_failure_without_scanning_sources() {
        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path());
        let usage = weekly_account(42);
        state
            .account_cache()
            .unwrap()
            .record_weekly_usage(&usage)
            .unwrap();

        let snapshot = state.refresh_account().unwrap();

        assert_eq!(snapshot.codex_account.status, "unavailable");
        assert_eq!(snapshot.weekly_history.len(), 1);
        assert_eq!(snapshot.weekly_history[0].fetched_at, usage.fetched_at);
        assert_eq!(snapshot.weekly_history[0].used_percent, 42);
        assert!(snapshot.history_error.is_none());
        let restarted = self::state(directory.path());
        assert_eq!(
            restarted.account_snapshot().unwrap().weekly_history,
            snapshot.weekly_history
        );
        state
            .refresh_dashboard_data(&state.load_settings().unwrap(), true, true, || false)
            .unwrap();
        assert_eq!(
            state.account_snapshot().unwrap().weekly_history,
            snapshot.weekly_history
        );
    }

    #[test]
    fn only_current_successful_weekly_responses_are_recorded() {
        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path());
        state.dashboard_data.lock().unwrap().account_generation = 2;
        assert!(!update_account_if_current(
            &state,
            1,
            DashboardAccountState::Available(weekly_account(10)),
        ));
        assert!(!state.account_cache_path().exists());
        let usage = weekly_account(42);
        assert!(update_account_if_current(
            &state,
            2,
            DashboardAccountState::Available(usage.clone()),
        ));
        let mut missing = usage.clone();
        missing.seven_day_window = None;
        update_account_if_current(&state, 2, DashboardAccountState::Available(missing));
        update_account_if_current(
            &state,
            2,
            DashboardAccountState::Unavailable("fixture failure".into()),
        );
        let snapshot = state.account_snapshot().unwrap();
        assert_eq!(snapshot.weekly_history.len(), 1);
        assert_eq!(snapshot.weekly_history[0].used_percent, 42);
        assert_eq!(snapshot.weekly_history[0].fetched_at, usage.fetched_at);
    }

    #[test]
    fn history_write_failure_is_visible_without_discarding_current_account_status() {
        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path());
        fs::create_dir_all(&state.data_dir).unwrap();
        fs::create_dir(state.account_cache_path()).unwrap();
        update_account_if_current(
            &state,
            0,
            DashboardAccountState::Available(weekly_account(42)),
        );
        let data = state.dashboard_data.lock().unwrap();
        assert!(data.history_error.is_some());
        assert!(matches!(data.account, DashboardAccountState::Available(_)));
        drop(data);
        let mut missing = weekly_account(0);
        missing.seven_day_window = None;
        update_account_if_current(&state, 0, DashboardAccountState::Available(missing));
        assert!(state.dashboard_data.lock().unwrap().history_error.is_some());
        let snapshot = state.account_snapshot().unwrap();
        assert!(snapshot.history_error.is_some());
        assert!(snapshot.weekly_history.is_empty());
    }

    #[test]
    fn account_only_refresh_honors_updater_qa_isolation() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = state(directory.path());
        let stale_generation = state.begin_account_refresh().unwrap().unwrap();
        state.source_isolation_root = Some(directory.path().join("sources"));
        assert!(state.begin_account_refresh().unwrap().is_none());
        assert!(!state.dashboard_data.lock().unwrap().account_query_in_flight);
        assert!(!update_account_if_current(
            &state,
            stale_generation,
            DashboardAccountState::Available(weekly_account(42)),
        ));
        let snapshot = state.refresh_account().unwrap();
        assert_eq!(snapshot.codex_account.status, "unavailable");
        assert!(
            snapshot
                .codex_account
                .message
                .unwrap()
                .contains("updater QA")
        );
        assert!(snapshot.weekly_history.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn blank_source_paths_use_the_verified_home_defaults() {
        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path());
        let settings = state.load_settings().unwrap();
        let home = directory.path().join("home");
        let roots = state.scanner_roots(&settings);

        assert_eq!(state.codex_home(&settings), Some(home.join(".codex")));
        assert_eq!(roots.codex_sessions, Some(home.join(".codex/sessions")));
        assert_eq!(
            roots.codex_archive,
            Some(home.join(".codex/archived_sessions"))
        );
        assert_eq!(roots.claude_projects, Some(home.join(".claude/projects")));
        assert_eq!(roots.hermes_database, Some(home.join(".hermes/state.db")));
        assert_eq!(
            roots.antigravity_cli_brain,
            Some(home.join(".gemini/antigravity-cli/brain"))
        );
        assert_eq!(
            roots.antigravity_orca_sessions,
            state
                .default_orca_data_dir()
                .map(|dir| dir.join("agy-sessions"))
        );
        assert_eq!(
            roots.codex_orca_accounts,
            state
                .default_orca_data_dir()
                .map(|dir| dir.join("codex-accounts"))
        );
    }

    #[test]
    fn icloud_sync_folder_is_platform_verified_before_creation() {
        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path());

        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(state.icloud_sync_folder_path(), None);
            let path = directory.path().join("iCloud/TokenMeter");
            state.prepare_icloud_sync_folder_if_default(&path).unwrap();
            assert!(!path.exists());
        }

        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::symlink;

            let mut state = state;
            let root = state
                .home_dir
                .join("Library/Mobile Documents/com~apple~CloudDocs");
            let expected = root.join("TokenMeter");
            assert_eq!(state.icloud_sync_folder_path(), None);
            fs::create_dir_all(&root).unwrap();
            assert_eq!(
                state.icloud_sync_folder_path().as_deref(),
                expected.to_str()
            );

            let other = directory.path().join("other");
            state.prepare_icloud_sync_folder_if_default(&other).unwrap();
            assert!(!other.exists());

            fs::write(&expected, b"not a directory").unwrap();
            assert_eq!(state.icloud_sync_folder_path(), None);
            assert!(
                state
                    .prepare_icloud_sync_folder_if_default(&expected)
                    .is_err()
            );
            fs::remove_file(&expected).unwrap();

            state
                .prepare_icloud_sync_folder_if_default(&expected)
                .unwrap();
            assert!(expected.is_dir());
            fs::remove_dir(&expected).unwrap();

            let outside = directory.path().join("outside");
            fs::create_dir(&outside).unwrap();
            symlink(&outside, &expected).unwrap();
            assert_eq!(state.icloud_sync_folder_path(), None);
            assert!(
                state
                    .prepare_icloud_sync_folder_if_default(&expected)
                    .is_err()
            );
            fs::remove_file(&expected).unwrap();

            state.source_isolation_root = Some(directory.path().join("updater-qa"));
            assert_eq!(state.icloud_sync_folder_path(), None);
            assert!(
                state
                    .prepare_icloud_sync_folder_if_default(&expected)
                    .is_err()
            );
            state.source_isolation_root = None;

            fs::remove_dir(&root).unwrap();
            let mobile_documents = root.parent().unwrap();
            fs::remove_dir(mobile_documents).unwrap();
            let escaped_mobile_documents = directory.path().join("outside-mobile-documents");
            fs::create_dir_all(escaped_mobile_documents.join("com~apple~CloudDocs")).unwrap();
            symlink(&escaped_mobile_documents, mobile_documents).unwrap();
            assert_eq!(state.icloud_sync_folder_path(), None);
            assert!(
                state
                    .prepare_icloud_sync_folder_if_default(&expected)
                    .is_err()
            );
            assert!(
                !escaped_mobile_documents
                    .join("com~apple~CloudDocs/TokenMeter")
                    .exists()
            );
        }
    }

    #[test]
    fn updater_qa_uses_only_identifier_scoped_data_and_source_roots() {
        let directory = tempfile::tempdir().unwrap();
        let local_data = directory.path().join("Library/Application Support");
        let identifier = format!(
            "{}0123456789abcdef01234567",
            crate::TOKEN_METER_UPDATER_QA_IDENTIFIER_PREFIX
        );
        let isolated = local_data.join(&identifier);
        assert_eq!(
            isolated_data_directory(&identifier, Some(isolated.clone())).unwrap(),
            Some(isolated.clone())
        );
        assert!(isolated_data_directory(&identifier, None).is_err());
        assert!(isolated_data_directory(&identifier, Some(PathBuf::from("relative"))).is_err());
        assert!(isolated_data_directory(&identifier, Some(local_data.join("wrong"))).is_err());
        assert_eq!(
            isolated_data_directory(crate::TOKEN_METER_IDENTIFIER, Some(isolated.clone())).unwrap(),
            None
        );

        let mut state = state(directory.path());
        state.data_dir = isolated.clone();
        state.source_isolation_root = Some(isolated.join("sources"));
        let mut settings = state.load_settings().unwrap();
        settings.codex_home = Some("/production/codex".into());
        settings.claude_projects_path = Some("/production/claude".into());
        settings.hermes_database_path = Some("/production/hermes.db".into());
        settings.sync_folder_path = Some("/production/sync".into());

        let source_root = state.source_isolation_root.as_ref().unwrap();
        let roots = state.scanner_roots(&settings);
        assert_eq!(state.codex_home(&settings), Some(source_root.join("codex")));
        assert_eq!(
            roots.codex_sessions,
            Some(source_root.join("codex/sessions"))
        );
        assert_eq!(
            roots.claude_projects,
            Some(source_root.join("claude/projects"))
        );
        assert_eq!(
            roots.hermes_database,
            Some(source_root.join("hermes/state.db"))
        );
        assert!(roots.antigravity_brains.is_empty());
        assert_eq!(roots.antigravity_cli_brain, None);
        assert_eq!(roots.antigravity_orca_sessions, None);
        assert_eq!(roots.codex_orca_accounts, None);
        assert!(state.cleanup_proofs(&settings, "default").is_err());
        assert!(
            state
                .scan(&settings, false, None, None, true, || false)
                .unwrap()
                .sync_status
                .path
                .is_none()
        );
        assert!(state.cache_path().starts_with(isolated));
    }

    #[test]
    fn empty_host_uses_only_injected_paths_and_returns_wire_counts() {
        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path());
        let request: DashboardRequest = serde_json::from_value(serde_json::json!({
            "source": "all",
            "range": "8h",
            "bucket": "auto",
            "filters": {}
        }))
        .unwrap();

        let dashboard = state
            .with_lock(|state| state.dashboard(&request))
            .unwrap()
            .unwrap();

        assert_eq!(dashboard.total.total, "0");
        assert_eq!(
            state.settings_path(),
            directory.path().join("TokenMeter/settings.json")
        );
        assert_eq!(
            state.cache_path(),
            directory.path().join("TokenMeter/TokenMeter.sqlite")
        );
    }

    #[test]
    fn setters_reject_relative_or_wrong_kind_paths() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("file");
        let spaced_directory = directory.path().join(" spaced ");
        std::fs::write(&file, b"test").unwrap();
        std::fs::create_dir(&spaced_directory).unwrap();

        assert!(checked_path(Some("relative".into()), PathKind::Directory).is_err());
        assert!(
            checked_path(
                Some(file.to_string_lossy().into_owned()),
                PathKind::Directory
            )
            .is_err()
        );
        let spaced = spaced_directory.to_string_lossy().into_owned();
        assert_eq!(
            checked_path(Some(spaced.clone()), PathKind::Directory).unwrap(),
            Some(spaced)
        );
        assert_eq!(
            checked_path(Some(String::new()), PathKind::File).unwrap(),
            None
        );
    }

    #[test]
    fn sync_folder_rejects_internal_devices_directories() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("TokenMeter");
        let devices = root.join("devices");
        let nested_devices = devices.join("DEVICES");
        fs::create_dir_all(&nested_devices).unwrap();

        let valid = root.to_string_lossy().into_owned();
        assert_eq!(
            checked_sync_folder_path(Some(valid.clone())).unwrap(),
            Some(valid)
        );
        for invalid in [devices, nested_devices] {
            assert!(
                checked_sync_folder_path(Some(invalid.to_string_lossy().into_owned()))
                    .unwrap_err()
                    .contains("sync root")
            );
        }
    }

    #[test]
    fn legacy_devices_setting_does_not_create_another_nested_ledger() {
        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path());
        let invalid = directory.path().join("TokenMeter Sync/devices");
        fs::create_dir_all(&invalid).unwrap();
        write_codex_session(
            &state.home_dir.join(".codex/sessions/local.jsonl"),
            "2026-01-01T00:00:00.000Z",
            10,
        );
        let mut settings = state.load_settings().unwrap();
        settings.sync_folder_path = Some(invalid.to_string_lossy().into_owned());

        let cached = state.cached_scan(&settings, None).unwrap();
        assert!(cached.sync_status.export_error.is_some());
        let scan = state
            .scan(&settings, false, None, None, true, || false)
            .unwrap();

        assert_eq!(scan.events.len(), 1);
        assert!(scan.sync_status.export_error.is_some());
        assert!(!invalid.join("devices").exists());
    }

    #[test]
    fn executable_path_preserves_stable_symlink_and_controls_account_selection() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join(" codex target ");
        let link = directory.path().join("codex-link");
        fs::write(&target, b"fixture").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).unwrap();
        #[cfg(not(unix))]
        fs::copy(&target, &link).unwrap();

        let stable = link.to_string_lossy().into_owned();
        let stored = checked_executable_path(Some(stable.clone())).unwrap();
        assert_eq!(stored.as_deref(), Some(stable.as_str()));

        let old_target = directory.path().join("old-target");
        fs::rename(&target, old_target).unwrap();
        fs::write(&target, b"upgraded fixture").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(
            checked_executable_path(Some(stable.clone())).unwrap(),
            Some(stable.clone())
        );
        assert!(checked_executable_path(Some("relative".into())).is_err());
        assert!(
            checked_executable_path(Some(directory.path().to_string_lossy().into_owned())).is_err()
        );
        assert!(
            checked_executable_path(Some(
                directory
                    .path()
                    .join("missing")
                    .to_string_lossy()
                    .into_owned()
            ))
            .is_err()
        );
        assert_eq!(checked_executable_path(Some(String::new())).unwrap(), None);
        #[cfg(unix)]
        {
            let non_executable = directory.path().join("not-executable");
            fs::write(&non_executable, b"fixture").unwrap();
            assert!(
                checked_executable_path(Some(non_executable.to_string_lossy().into_owned()))
                    .is_err()
            );
        }

        let state = state(directory.path());
        let mut settings = state.load_settings().unwrap();
        assert_eq!(
            state.account_executable(&settings),
            state.account_executable.as_deref()
        );
        settings.codex_executable_path = stored;
        assert_eq!(
            state.account_executable(&settings),
            Some(OsStr::new(&stable))
        );
    }

    #[test]
    fn settings_updates_are_serialized_across_host_instances() {
        let directory = tempfile::tempdir().unwrap();
        state(directory.path()).load_settings().unwrap();
        let first = state(directory.path());
        let second = state(directory.path());
        let first_path = first.settings_path();
        let second_path = second.settings_path();
        let (entered_tx, entered_rx) = mpsc::sync_channel(0);
        let (release_tx, release_rx) = mpsc::sync_channel(0);
        let first_update = thread::spawn(move || {
            first
                .with_settings(|settings| {
                    settings.show_full_token_numbers = true;
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    settings.save(&first_path).map_err(string_error)
                })
                .unwrap();
        });
        entered_rx.recv().unwrap();

        let (done_tx, done_rx) = mpsc::channel();
        let second_update = thread::spawn(move || {
            second
                .with_settings(|settings| {
                    settings.sync_folder_path = Some("/sync".into());
                    settings.save(&second_path).map_err(string_error)
                })
                .unwrap();
            done_tx.send(()).unwrap();
        });
        let was_blocked = matches!(
            done_rx.recv_timeout(Duration::from_millis(100)),
            Err(RecvTimeoutError::Timeout)
        );
        release_tx.send(()).unwrap();
        first_update.join().unwrap();
        second_update.join().unwrap();

        let settings = state(directory.path()).load_settings().unwrap();
        assert!(was_blocked);
        assert!(settings.show_full_token_numbers);
        assert_eq!(settings.sync_folder_path.as_deref(), Some("/sync"));
    }

    #[test]
    fn native_device_name_or_fallback_is_not_empty() {
        assert!(!local_device_name().is_empty());
    }

    #[test]
    fn incomplete_source_scan_preserves_the_local_sync_ledger_exactly() {
        use chrono::TimeZone;
        use token_meter_core::{
            models::{TokenSource, TokenUsage},
            sync::{SyncLedgerRecord, rewrite_local_ledger_v2},
        };

        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path());
        let codex_home = directory.path().join("codex");
        let archive = codex_home.join("archived_sessions/valid.jsonl");
        let sync = directory.path().join("sync");
        fs::create_dir_all(archive.parent().unwrap()).unwrap();
        fs::create_dir(&sync).unwrap();
        fs::write(codex_home.join("sessions"), b"not a directory").unwrap();
        fs::write(
            &archive,
            concat!(
                "{\"timestamp\":\"2026-01-01T00:00:00.000Z\",",
                "\"payload\":{\"cwd\":\"/tmp/project\",\"model\":\"gpt\",",
                "\"info\":{\"last_token_usage\":{\"input_tokens\":10,\"total_tokens\":10},",
                "\"total_token_usage\":{\"input_tokens\":10,\"total_tokens\":10}}}}\n"
            ),
        )
        .unwrap();

        let mut settings = state.load_settings().unwrap();
        settings.codex_home = Some(codex_home.to_string_lossy().into_owned());
        settings.sync_folder_path = Some(sync.to_string_lossy().into_owned());
        settings.save(&state.settings_path()).unwrap();
        let store = TokenSyncStore::new(
            &sync,
            TokenDeviceMetadata::new(
                settings.local_device_id.clone(),
                state.local_device_name.clone(),
            ),
        );
        rewrite_local_ledger_v2(
            &store.local_ledger_path(),
            [SyncLedgerRecord::v2(
                settings.local_device_id.clone(),
                state.local_device_name.clone(),
                "preserved-event".into(),
                Utc.with_ymd_and_hms(2025, 12, 31, 0, 0, 0).unwrap(),
                TokenSource::Codex,
                "gpt".into(),
                "/private/preserved",
                "preserved-session",
                TokenUsage {
                    input: 20,
                    total: 20,
                    ..TokenUsage::default()
                },
            )],
        )
        .unwrap();
        let before = fs::read(store.local_ledger_path()).unwrap();

        let scan = state
            .scan(&settings, true, None, None, true, || false)
            .unwrap();

        assert!(scan.parse_error_count > 0);
        assert_eq!(fs::read(store.local_ledger_path()).unwrap(), before);
        assert!(
            scan.sync_status
                .export_error
                .as_deref()
                .is_some_and(|error| error.contains("scanning was incomplete"))
        );
        assert!(scan.events.iter().any(|event| event.usage.total == 10));
        assert!(
            scan.events
                .iter()
                .any(|event| event.id == "preserved-event")
        );
    }

    #[test]
    fn windowed_refresh_exports_full_history_when_local_ledger_is_missing() {
        use token_meter_core::sync::read_ledger;

        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path());
        let session = state.home_dir.join(".codex/sessions/old.jsonl");
        let sync = directory.path().join("sync");
        fs::create_dir(&sync).unwrap();
        write_codex_session(&session, "2026-01-01T00:00:00.000Z", 10);
        fs::OpenOptions::new()
            .write(true)
            .open(&session)
            .unwrap()
            .set_times(
                fs::FileTimes::new()
                    .set_modified(SystemTime::now() - Duration::from_secs(30 * 86_400)),
            )
            .unwrap();
        let mut settings = state.load_settings().unwrap();
        settings.sync_folder_path = Some(sync.to_string_lossy().into_owned());
        settings.save(&state.settings_path()).unwrap();
        let cutoff = Utc::now() - ChronoDuration::hours(8);

        let scan = state
            .scan(&settings, false, Some(cutoff), Some(cutoff), true, || false)
            .unwrap();
        let ledger = TokenSyncStore::new(
            &sync,
            TokenDeviceMetadata::new(
                settings.local_device_id.clone(),
                state.local_device_name.clone(),
            ),
        )
        .local_ledger_path();

        assert_eq!(read_ledger(&ledger, None).unwrap().records.len(), 1);
        assert!(scan.events.iter().all(|event| event.timestamp >= cutoff));
    }

    #[test]
    fn cleanup_archives_only_a_server_synced_fixture_under_an_arbitrary_codex_home() {
        use std::time::{Duration as StdDuration, SystemTime};

        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path());
        let codex_home = directory.path().join("explicit-codex-data");
        let source = codex_home.join("sessions/2026/old.jsonl");
        let recent = codex_home.join("sessions/2026/recent.jsonl");
        let sync = directory.path().join("sync");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::create_dir(&sync).unwrap();
        fs::write(
            &source,
            concat!(
                "{\"timestamp\":\"2026-01-01T00:00:00.000Z\",",
                "\"payload\":{\"cwd\":\"/tmp/project\",\"model\":\"gpt\",",
                "\"info\":{\"last_token_usage\":{\"input_tokens\":10,\"total_tokens\":10},",
                "\"total_token_usage\":{\"input_tokens\":10,\"total_tokens\":10}}}}\n"
            ),
        )
        .unwrap();
        fs::write(
            &recent,
            concat!(
                "{\"timestamp\":\"2026-01-02T00:00:00.000Z\",",
                "\"payload\":{\"cwd\":\"/tmp/project\",\"model\":\"gpt\",",
                "\"info\":{\"last_token_usage\":{\"input_tokens\":20,\"total_tokens\":20},",
                "\"total_token_usage\":{\"input_tokens\":20,\"total_tokens\":20}}}}\n"
            ),
        )
        .unwrap();
        fs::File::options()
            .write(true)
            .open(&source)
            .unwrap()
            .set_times(
                fs::FileTimes::new()
                    .set_modified(SystemTime::now() - StdDuration::from_secs(3 * 86_400)),
            )
            .unwrap();
        state
            .with_settings(|settings| {
                settings.codex_home = Some(codex_home.to_string_lossy().into_owned());
                settings.sync_folder_path = Some(sync.to_string_lossy().into_owned());
                settings.save(&state.settings_path()).map_err(string_error)
            })
            .unwrap();

        let preview = state.cleanup_preview(1, None).unwrap();
        let another = codex_home.with_file_name("other-codex");
        fs::create_dir_all(&another).unwrap();
        state
            .with_settings(|settings| {
                settings
                    .accounts
                    .push(token_meter_core::settings::ProviderAccountProfile {
                        id: "another".into(),
                        data_dir: Some(another.to_string_lossy().into_owned()),
                        ..token_meter_core::settings::ProviderAccountProfile::default_for(
                            AccountProvider::Codex,
                        )
                    });
                settings
                    .active_accounts
                    .insert(AccountProvider::Codex, "another".into());
                settings.save(&state.settings_path()).map_err(string_error)
            })
            .unwrap();
        assert!(state.cleanup_preview(1, None).is_err());
        assert_eq!(preview.candidate_count, 1);
        assert_ne!(preview.total_bytes, "0");
        assert!(state.cleanup_apply(Uuid::new_v4()).is_err());
        let result = state.cleanup_apply(preview.plan_id).unwrap();

        assert_eq!(result.archived_count, 1);
        assert!(!source.exists());
        assert!(recent.exists());
        assert_eq!(
            fs::read_dir(codex_home.join("session_archives"))
                .unwrap()
                .count(),
            1
        );
        let settings = state.load_settings().unwrap();
        assert_eq!(
            state
                .scan(&settings, false, None, None, true, || false)
                .unwrap()
                .events
                .iter()
                .map(|event| event.usage.total)
                .sum::<i64>(),
            30
        );
        assert!(state.cleanup_apply(preview.plan_id).is_err());
    }

    #[test]
    fn host_scans_orca_antigravity_cli_brain_and_codex_fallback_alongside_brain_override() {
        let directory = tempfile::tempdir().unwrap();
        let state = state(directory.path());
        let custom_brain = directory.path().join("custom-agy-brain");
        let write_agy = |brain: &Path, conv_id: &str, tokens: i64| {
            let logs = brain.join(conv_id).join(".system_generated/logs");
            fs::create_dir_all(&logs).unwrap();
            let line = format!(
                "{{\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"step_index\":1,\"created_at\":\"2026-12-18T03:49:14Z\",\"model\":\"gemini-4-neon-high\",\"input_tokens\":{tokens},\"output_tokens\":0,\"cache_read_tokens\":0}}\n"
            );
            fs::write(logs.join("transcript_full.jsonl"), line).unwrap();
        };
        write_agy(&custom_brain, "conv-custom", 10);
        write_agy(
            &state.home_dir.join(".gemini/antigravity-cli/brain"),
            "conv-cli",
            20,
        );
        let orca_dir = state.default_orca_data_dir().unwrap();
        write_agy(
            &orca_dir.join("agy-sessions/session-1/brain"),
            "conv-orca",
            30,
        );
        write_codex_session(
            &orca_dir.join("codex-accounts/acct-1/home/sessions/fallback.jsonl"),
            "2026-12-18T03:49:14.000Z",
            40,
        );

        let mut settings = state.load_settings().unwrap();
        settings.antigravity_brain_path = Some(custom_brain.to_string_lossy().into_owned());
        let scan = state
            .scan(&settings, false, None, None, true, || false)
            .unwrap();
        assert_eq!(scan.parse_error_count, 0);
        assert_eq!(
            scan.events
                .iter()
                .map(|event| event.usage.total)
                .sum::<i64>(),
            100
        );
        assert!(
            scan.source_statuses
                .iter()
                .any(|status| status.label == "Antigravity brain" && status.scanned_file_count == 1)
        );
        assert!(
            scan.source_statuses
                .iter()
                .any(|status| status.label == "Antigravity CLI" && status.scanned_file_count == 1)
        );
        assert!(scan.source_statuses.iter().any(|status| {
            status.label == "Antigravity (Orca)" && status.scanned_file_count == 1
        }));
        assert!(scan.source_statuses.iter().any(|status| {
            status.label == "Codex sessions (Orca)" && status.scanned_file_count == 1
        }));
    }
}
