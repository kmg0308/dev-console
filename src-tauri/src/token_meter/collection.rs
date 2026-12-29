//! Local scans and ledger reconciliation have independent lifetimes. Only the
//! short publication step is shared. Maintenance always locks sync first.
use super::*;
use token_meter_core::sync_queue;

impl TokenMeterState {
    pub(super) fn collect_usage_if_due(&self) -> Result<(), String> {
        let last_scan = usage_index::last_scan(&self.cache_path()).map_err(string_error)?;
        if last_scan.is_none_or(|time| Utc::now() - time >= ChronoDuration::seconds(55)) {
            self.collect_usage()?;
        }
        Ok(())
    }

    // Headless invocations need to stay alive until both stages finish.
    pub(super) fn collect_usage(&self) -> Result<bool, String> {
        if !self.collect_local_usage()? {
            return Ok(false);
        }
        self.sync_usage()?;
        Ok(true)
    }

    pub(super) fn collect_local_usage(&self) -> Result<bool, String> {
        let _guard = match self.operation.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::WouldBlock) => return Ok(false),
            Err(error) => return Err(string_error(error)),
        };
        let shared = self.lock_file("collector.lock")?;
        match shared.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => return Ok(false),
            Err(error) => return Err(string_error(error)),
        }
        let epoch = self.scan_epoch();
        let cancelled = || !self.scan_is_current(epoch);
        let settings = self.load_settings()?;
        let cache = TokenEventCache::open_or_create(&self.cache_path()).map_err(string_error)?;
        usage_index::prepare(&cache).map_err(string_error)?;
        let previous = usage_index::published_status(&cache).map_err(string_error)?;
        let folder = self.usage_sync_folder(&settings);
        let upgrade_since = previous
            .as_ref()
            .filter(|s| s.sync_status.path.as_deref() == folder)
            .and_then(|s| s.sync_status.last_synced_at)
            .map(|t| usage_index::start_of_day(t.min(Utc::now()) - ChronoDuration::hours(1)));
        let device = TokenDeviceMetadata::new(&settings.local_device_id, &self.local_device_name);
        let scanner = TokenLogScanner::new(self.scanner_roots(&settings), device, Some(&cache));
        if let Some(previous) = previous {
            sync_queue::configure(&cache, folder, upgrade_since).map_err(string_error)?;
            let since = usage_index::start_of_day(
                previous.scanned_at.min(Utc::now()) - ChronoDuration::hours(1),
            );
            let mut scan = scanner.scan_changes(since, cancelled);
            if previous.sync_status.path.as_deref() == folder {
                scan.sync_status = previous.sync_status;
            }
            self.publish_changes(&cache, scan, folder, cancelled)?;
        } else {
            // Cold start only. The first export includes all local history, so
            // do not build a second queue of every historical event.
            let mut scan = scanner.scan(None, None, cancelled);
            if cancelled() {
                return Err(DASHBOARD_REFRESH_CANCELLED.into());
            }
            sync_queue::configure(&cache, folder, None).map_err(string_error)?;
            if let Some(folder) = folder {
                scan.sync_status.path = Some(folder.to_owned());
                let remote = sync_queue::cached_events(&cache, folder).map_err(string_error)?;
                scan.events = merge_local_and_sync(scan.events, remote);
            }
            usage_index::publish(&cache, scan, None, cancelled).map_err(string_error)?;
            self.store_device_colors(&cache)?;
        }
        Ok(true)
    }

    fn usage_sync_folder<'a>(&self, settings: &'a TokenMeterSettings) -> Option<&'a str> {
        self.source_isolation_root
            .is_none()
            .then_some(settings.sync_folder_path.as_deref())
            .flatten()
    }

    fn publish_changes(
        &self,
        cache: &TokenEventCache,
        mut scan: ScanResult,
        folder: Option<&str>,
        cancelled: impl Fn() -> bool,
    ) -> Result<(), String> {
        if cancelled() {
            return Err(DASHBOARD_REFRESH_CANCELLED.into());
        }
        let hours = usage_index::dirty_hours(cache).map_err(string_error)?;
        if hours.is_empty() {
            return usage_index::publish_status(cache, scan).map_err(string_error);
        }
        let root = folder
            .map(|f| sync_queue::cached_root(cache, f))
            .transpose()
            .map_err(string_error)?;
        scan.events = cache
            .events_in_hours(&hours, root.as_deref())
            .map_err(string_error)?;
        scan.sync_devices.clear();
        usage_index::publish_hours(cache, scan, &hours, &cancelled).map_err(|error| {
            if cancelled() {
                DASHBOARD_REFRESH_CANCELLED.to_owned()
            } else {
                string_error(error)
            }
        })?;
        self.store_device_colors(cache)
    }

    pub(super) fn sync_usage(&self) -> Result<bool, String> {
        let sync = self.lock_file("usage-sync.lock")?;
        match sync.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => return Ok(false),
            Err(error) => return Err(string_error(error)),
        }
        let settings = self.load_settings()?;
        let Some(folder) = self.usage_sync_folder(&settings) else {
            return Ok(false);
        };
        let epoch = self.scan_epoch();
        let cancelled = || !self.scan_is_current(epoch);
        let cache = TokenEventCache::open_or_create(&self.cache_path()).map_err(string_error)?;
        let Some(previous) = usage_index::published_status(&cache).map_err(string_error)? else {
            return Ok(false);
        };
        self.sync_limits(&settings);
        let mut status = if let Some(status) = invalid_sync_folder_status(folder) {
            status
        } else if !Path::new(folder).is_dir() {
            SyncFolderStatus {
                path: Some(folder.to_owned()),
                ..Default::default()
            }
        } else {
            let canonical = fs::canonicalize(folder).map_err(string_error)?;
            sync_queue::remember_root(&cache, folder, &canonical).map_err(string_error)?;
            let device =
                TokenDeviceMetadata::new(&settings.local_device_id, &self.local_device_name);
            let store = TokenSyncStore::new(folder, device).with_cache(&cache);
            if let Some(path) = self.legacy_preferences.as_ref()
                && let Ok(Some(previous_id)) =
                    TokenMeterSettings::legacy_device_id(&path.with_file_name("TokenMeter.plist"))
            {
                store
                    .migrate_legacy_local_device(&previous_id, cancelled)
                    .map_err(string_error)?;
            }
            let full = store
                .local_ledger_needs_full_export(cancelled)
                .map_err(string_error)?;
            let batch = if previous.parse_error_count == 0 {
                Some(sync_queue::pending(&cache, full).map_err(string_error)?)
            } else {
                None
            };
            let mut status = store.synchronize_cache(
                batch.as_ref().map_or(&[][..], |b| &b.events),
                full && batch.is_some(),
                cancelled,
            );
            if cancelled() {
                return Err(DASHBOARD_REFRESH_CANCELLED.into());
            }
            if let Some(batch) = batch {
                if status.exists && status.export_error.is_none() && status.parse_error_count == 0 {
                    batch.acknowledge(&cache).map_err(string_error)?;
                }
            } else {
                status.export_error = Some(
                    "Local sync export was skipped because token source scanning was incomplete."
                        .into(),
                );
            }
            status
        };
        // Re-read after acquiring the publisher lock. New local scans may have
        // finished while the cloud files were being verified.
        self.with_local_lock(|state| {
            let Some(mut scan) = usage_index::published_status(&cache).map_err(string_error)?
            else {
                return Ok(false);
            };
            status.last_synced_at = if status.exists
                && status.export_error.is_none()
                && status.parse_error_count == 0
            {
                Some(Utc::now())
            } else {
                scan.sync_status.last_synced_at
            };
            scan.sync_status = status;
            state.publish_changes(&cache, scan, Some(folder), cancelled)?;
            Ok(true)
        })
    }
}
