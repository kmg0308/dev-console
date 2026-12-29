use std::collections::HashSet;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};

use crate::CACHE_PARSER_VERSION;
use crate::cache::{FileSnapshot, OriginKind, TokenEventCache};
use crate::models::{SyncFolderStatus, TokenDeviceMetadata, TokenEvent, TokenSource};
use crate::sync::{
    CachedPrefix, LedgerRead, SyncLedgerRecord, VerifiedAppend, dataless_ledger_snapshot,
    read_ledger_cancelable, read_ledger_for_cache, requires_local_ledger_replacement_cancelable,
    safe_device_file_name, verified_direct_ledger_paths, verified_ledger_snapshot,
    write_and_track_append,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncOutcome {
    pub events: Vec<TokenEvent>,
    pub status: SyncFolderStatus,
}

pub struct TokenSyncStore<'a> {
    folder: PathBuf,
    local_device: TokenDeviceMetadata,
    cache: Option<&'a TokenEventCache>,
}

impl<'a> TokenSyncStore<'a> {
    pub fn new(folder: impl Into<PathBuf>, local_device: TokenDeviceMetadata) -> Self {
        Self {
            folder: folder.into(),
            local_device,
            cache: None,
        }
    }

    pub fn with_cache(mut self, cache: &'a TokenEventCache) -> Self {
        self.cache = Some(cache);
        self
    }

    pub fn local_ledger_path(&self) -> PathBuf {
        self.folder.join("devices").join(format!(
            "{}.jsonl",
            safe_device_file_name(&self.local_device.id)
        ))
    }

    pub fn migrate_legacy_local_device(
        &self,
        previous_id: &str,
        is_cancelled: impl Fn() -> bool,
    ) -> Result<bool, crate::cache::CacheError> {
        let Some(cache) = self.cache else {
            return Ok(false);
        };
        if previous_id == self.local_device.id {
            return Ok(false);
        }
        let events = cache.legacy_local_events(previous_id)?;
        if events.is_empty() || is_cancelled() {
            return Ok(false);
        }
        let legacy_file = format!("{}.jsonl", safe_device_file_name(previous_id));
        let own_path = self.local_ledger_path();
        let Ok(paths) = verified_direct_ledger_paths(&self.folder.join("devices")) else {
            return Ok(false);
        };
        // A separately published ledger is ambiguous. Keep its identity intact.
        if paths.iter().any(|path| {
            path.file_name()
                .is_some_and(|name| name == legacy_file.as_str())
        }) || !paths.contains(&own_path)
        {
            return Ok(false);
        }
        let Ok(ledger) = crate::sync::read_ledger_cancelable(&own_path, 0, &is_cancelled) else {
            return Ok(false);
        };
        if ledger.parse_error_count != 0
            || ledger
                .records
                .iter()
                .any(|record| record.device_id != self.local_device.id)
        {
            return Ok(false);
        }
        cache.migrate_local_device(
            previous_id,
            &self.local_device,
            events,
            &ledger.records,
            is_cancelled,
        )
    }

    pub fn cached_outcome(&self, imported_after: Option<DateTime<Utc>>) -> Option<SyncOutcome> {
        let path = self.folder.to_string_lossy().into_owned();
        if !self.folder.exists() {
            return Some(SyncOutcome {
                events: Vec::new(),
                status: SyncFolderStatus {
                    path: Some(path),
                    ..SyncFolderStatus::default()
                },
            });
        }
        let cache = self.cache?;
        let paths = verified_direct_ledger_paths(&self.folder.join("devices")).ok()?;
        let mut cache_paths = Vec::with_capacity(paths.len());
        for ledger_path in &paths {
            let Some(snapshot) = cache_file_snapshot(ledger_path).ok().map(|value| value.0) else {
                continue;
            };
            let cache_path = snapshot.path.clone();
            let Some(origin) = cache
                .origin_file(OriginKind::SyncLedger, &cache_path)
                .ok()
                .flatten()
            else {
                continue;
            };
            if origin.parser_version != CACHE_PARSER_VERSION
                || origin.parse_error
                || !origin_identity_matches(origin.device_id.as_deref(), &snapshot)
                || origin.file_size > snapshot.size
                || snapshot.modified_at + 0.000_001 < origin.modified_at
                || (ledger_path == &self.local_ledger_path()
                    && (origin.file_size != snapshot.size
                        || (origin.modified_at - snapshot.modified_at).abs() >= 0.000_001))
            {
                continue;
            }
            cache_paths.push(cache_path);
        }
        if !paths.is_empty() && cache_paths.is_empty() {
            return None;
        }
        let events = cache.sync_events(&cache_paths, imported_after).ok()?;
        Some(SyncOutcome {
            status: SyncFolderStatus {
                path: Some(path),
                exists: true,
                imported_event_count: events.len(),
                device_file_count: paths.len(),
                ..SyncFolderStatus::default()
            },
            events,
        })
    }

    /// Update only the persisted cache for incremental publication. Do not
    /// materialize the complete synchronized history after each append.
    pub fn synchronize_cache(
        &self,
        local_events: &[TokenEvent],
        replace_local_ledger: bool,
        is_cancelled: impl FnMut() -> bool,
    ) -> SyncFolderStatus {
        self.synchronize_inner(
            local_events,
            replace_local_ledger,
            LedgerSelection::CacheOnly,
            is_cancelled,
        )
        .status
    }

    pub fn synchronize(
        &self,
        local_events: &[TokenEvent],
        replace_local_ledger: bool,
        imported_after: Option<DateTime<Utc>>,
        is_cancelled: impl FnMut() -> bool,
    ) -> SyncOutcome {
        self.synchronize_inner(
            local_events,
            replace_local_ledger,
            LedgerSelection::Events(imported_after),
            is_cancelled,
        )
    }

    fn synchronize_inner(
        &self,
        local_events: &[TokenEvent],
        replace_local_ledger: bool,
        selection: LedgerSelection,
        mut is_cancelled: impl FnMut() -> bool,
    ) -> SyncOutcome {
        let path = self.folder.to_string_lossy().into_owned();
        if !self.folder.exists() {
            return SyncOutcome {
                events: Vec::new(),
                status: SyncFolderStatus {
                    path: Some(path),
                    ..SyncFolderStatus::default()
                },
            };
        }

        let mut status = SyncFolderStatus {
            path: Some(path),
            exists: true,
            last_synced_at: Some(Utc::now()),
            ..SyncFolderStatus::default()
        };
        if is_cancelled() {
            return SyncOutcome {
                events: Vec::new(),
                status,
            };
        }

        let mut append = None;
        match self.write_local_ledger(local_events, replace_local_ledger, &mut is_cancelled) {
            Ok((count, verified)) => {
                status.exported_event_count = count;
                append = verified.map(|stamp| (self.local_ledger_path(), stamp));
            }
            Err(error) => status.export_error = Some(error.to_string()),
        }
        if is_cancelled() {
            return SyncOutcome {
                events: Vec::new(),
                status,
            };
        }

        let read = read_device_ledgers(
            &self.folder,
            self.cache,
            selection,
            append.as_ref(),
            &mut is_cancelled,
        );
        status.device_file_count = read.device_file_count;
        status.imported_event_count = read.cached_count.unwrap_or(read.events.len());
        status.parse_error_count = read.parse_error_count;
        SyncOutcome {
            events: read.events,
            status,
        }
    }

    fn write_local_ledger(
        &self,
        events: &[TokenEvent],
        replace_local_ledger: bool,
        is_cancelled: &mut impl FnMut() -> bool,
    ) -> Result<(usize, Option<VerifiedAppend>), crate::sync::SyncError> {
        let mut records = Vec::with_capacity(events.len());
        for event in events
            .iter()
            .filter(|event| event.device_id == self.local_device.id)
        {
            if is_cancelled() {
                return Ok((0, None));
            }
            let mut record = SyncLedgerRecord::v2(
                self.local_device.id.clone(),
                self.local_device.name.clone(),
                event.id.clone(),
                event.timestamp,
                event.source,
                event.model.clone(),
                &event.project_path,
                &event.session_id,
                event.usage,
            );
            record.account_id.clone_from(&event.account_id);
            records.push(record);
        }
        if is_cancelled() || records.is_empty() {
            return Ok((0, None));
        }
        let path = self.local_ledger_path();
        let hint = if let Some(cache) = self.cache
            && !replace_local_ledger
            && path.try_exists()?
        {
            if cached_v2_snapshot(cache, &path).is_none() {
                // A cloud provider may replace our file with byte-identical
                // data. Reconcile before looking up the keys for this append.
                reconcile_cached_ledger(&path, cache, None, is_cancelled)?;
            }
            cached_writer_hint(cache, &path, &records)
        } else {
            None
        };
        write_and_track_append(&path, records, replace_local_ledger, hint, is_cancelled)
    }

    pub fn local_ledger_needs_full_export(
        &self,
        mut is_cancelled: impl FnMut() -> bool,
    ) -> Result<bool, crate::sync::SyncError> {
        if is_cancelled() {
            return Err(crate::sync::SyncError::Cancelled);
        }
        let path = self.local_ledger_path();
        if !path.try_exists()? {
            return Ok(true);
        }
        if let Some(cache) = self.cache {
            let (snapshot, dataless) = cache_file_snapshot(&path)?;
            let origin = cache
                .origin_file(OriginKind::SyncLedger, &snapshot.path)
                .map_err(std::io::Error::other)?;
            if origin.is_some_and(|origin| origin.parser_version != CACHE_PARSER_VERSION) {
                return Ok(true);
            }
            if dataless {
                return Err(std::io::Error::other("Local sync ledger is not downloaded.").into());
            }
            // A missing SQLite origin can mean a new cache with a populated
            // cloud ledger. Import v2 history before offering local events.
            let (usable, _, _, _) = reconcile_cached_ledger(&path, cache, None, &mut is_cancelled)?;
            if usable && cached_v2_snapshot(cache, &path).is_some() {
                return Ok(false);
            }
        }
        requires_local_ledger_replacement_cancelable(&path, &mut is_cancelled)
    }
}

pub fn merge_local_and_sync(
    local_events: impl IntoIterator<Item = TokenEvent>,
    sync_events: impl IntoIterator<Item = TokenEvent>,
) -> Vec<TokenEvent> {
    let mut events = std::collections::BTreeMap::new();
    for event in local_events.into_iter().chain(sync_events) {
        let key = (
            if event.source == TokenSource::Antigravity {
                ""
            } else {
                &event.device_id
            }
            .to_owned(),
            event.id.clone(),
        );
        let replace = events.get(&key).is_none_or(|existing: &TokenEvent| {
            if event.source == TokenSource::Antigravity && event.device_id != existing.device_id {
                return event.device_id < existing.device_id;
            }
            has_local_details(&event) || !has_local_details(existing)
        });
        if replace {
            events.insert(key, event);
        }
    }
    let mut events = events.into_values().collect::<Vec<_>>();
    events.sort_by(|left, right| {
        left.timestamp
            .cmp(&right.timestamp)
            .then_with(|| left.id.cmp(&right.id))
    });
    events
}

fn has_local_details(event: &TokenEvent) -> bool {
    !event.raw_file_path.starts_with("sync://")
}

enum LedgerSelection {
    Events(Option<DateTime<Utc>>),
    CacheOnly,
}

#[derive(Default)]
struct DeviceLedgerRead {
    cached_count: Option<usize>,
    events: Vec<TokenEvent>,
    device_file_count: usize,
    parse_error_count: usize,
}

fn read_device_ledgers(
    folder: &Path,
    cache: Option<&TokenEventCache>,
    selection: LedgerSelection,
    append: Option<&(PathBuf, VerifiedAppend)>,
    is_cancelled: &mut impl FnMut() -> bool,
) -> DeviceLedgerRead {
    let paths = match verified_direct_ledger_paths(&folder.join("devices")) {
        Ok(paths) => paths,
        Err(_) => {
            return DeviceLedgerRead {
                parse_error_count: 1,
                ..DeviceLedgerRead::default()
            };
        }
    };
    let mut keeping = HashSet::new();
    let mut read = DeviceLedgerRead::default();
    let mut completed = true;
    let mut cache_complete = cache.is_some();
    let mut prefetched = Vec::new();
    for path in &paths {
        if is_cancelled() {
            completed = false;
            break;
        }
        read.device_file_count += 1;
        let verified_append = append
            .filter(|(own, _)| own == path)
            .map(|(_, stamp)| stamp);
        match cache.map(|cache| reconcile_cached_ledger(path, cache, verified_append, is_cancelled))
        {
            Some(Ok((usable, parse_error_count, cache_path, ledger))) => {
                cache_complete &= usable;
                read.parse_error_count += parse_error_count;
                keeping.insert(cache_path);
                if let Some(ledger) = ledger {
                    prefetched.push((path.clone(), ledger));
                }
            }
            Some(Err(crate::sync::SyncError::Cancelled)) => completed = false,
            Some(Err(_)) => {
                completed = false;
                cache_complete = false;
                read.parse_error_count += 1;
            }
            None => cache_complete = false,
        }
    }

    if completed
        && !is_cancelled()
        && read.device_file_count == paths.len()
        && let Some(cache) = cache
        && cache.remove_missing_sync_origins(&keeping).is_err()
    {
        cache_complete = false;
    }
    let imported_after = match selection {
        LedgerSelection::Events(after) => after,
        LedgerSelection::CacheOnly if cache.is_none() => None,
        LedgerSelection::CacheOnly => {
            if !cache_complete && read.parse_error_count == 0 {
                read.parse_error_count += 1;
            }
            let mut count = 0;
            for path in keeping {
                match cache.unwrap().origin_file(OriginKind::SyncLedger, &path) {
                    Ok(Some(file)) => count += file.event_count.max(0) as usize,
                    _ if read.parse_error_count == 0 => read.parse_error_count += 1,
                    _ => {}
                }
            }
            read.cached_count = Some(count);
            return read;
        }
    };
    if completed && cache_complete {
        match cache
            .unwrap()
            .sync_events(&keeping.iter().cloned().collect::<Vec<_>>(), imported_after)
        {
            Ok(events) => read.events = events,
            Err(_) => {
                return read_ledgers_uncached(paths, prefetched, imported_after, is_cancelled);
            }
        }
    } else if !is_cancelled() {
        return read_ledgers_uncached(paths, prefetched, imported_after, is_cancelled);
    }
    read
}

fn reconcile_cached_ledger(
    path: &Path,
    cache: &TokenEventCache,
    append: Option<&VerifiedAppend>,
    is_cancelled: &mut impl FnMut() -> bool,
) -> Result<(bool, usize, String, Option<LedgerRead>), crate::sync::SyncError> {
    let (current, dataless) = cache_file_snapshot(path)?;
    let cache_path = current.path.clone();
    let origin = cache
        .origin_file(OriginKind::SyncLedger, &cache_path)
        .ok()
        .flatten()
        .filter(|origin| origin.parser_version == CACHE_PARSER_VERSION && !origin.parse_error);
    if let Some(origin) = &origin
        && origin_identity_matches(origin.device_id.as_deref(), &current)
        && origin.file_size == current.size
        && (origin.modified_at - current.modified_at).abs() < 0.000_001
    {
        return Ok((true, 0, cache_path, None));
    }
    // A dataless placeholder cannot prove replacement or deletion. Preserve
    // the last good cache and report the incomplete import instead.
    if dataless {
        return Ok((false, 1, cache_path, None));
    }

    let prefix = origin.as_ref().and_then(|origin| {
        let marker = origin.device_id.as_deref()?.strip_prefix("v2:")?;
        let (_, fingerprints) = marker.split_once("#sha256:")?;
        Some(CachedPrefix {
            size: origin.file_size.try_into().ok()?,
            fingerprints,
            append: append
                .filter(|_| origin_identity_matches(origin.device_id.as_deref(), &current)),
        })
    });
    let (ledger, fingerprints, delta) = read_ledger_for_cache(path, prefix, &mut *is_cancelled)?;
    if is_cancelled() {
        return Err(crate::sync::SyncError::Cancelled);
    }
    let is_v2 = ledger
        .records
        .iter()
        .all(|record| record.schema_version == crate::SYNC_SCHEMA_VERSION);
    if ledger.parse_error_count != 0 {
        // A tail alone is not a complete fallback for the uncached reader.
        return Ok((
            false,
            ledger.parse_error_count,
            cache_path,
            (!delta).then_some(ledger),
        ));
    }
    let Some(snapshot) = read_snapshot(&cache_path, &ledger, is_v2, &fingerprints) else {
        return Ok((false, 0, cache_path, (!delta).then_some(ledger)));
    };
    let events = ledger
        .records
        .into_iter()
        .map(record_event)
        .collect::<Vec<_>>();
    let usable = if delta {
        cache.append_sync_events(&snapshot, &events)
    } else {
        cache.replace_sync_events(&snapshot, &events)
    }
    .is_ok();
    Ok((usable, 0, cache_path, None))
}

fn read_ledgers_uncached(
    paths: Vec<PathBuf>,
    mut prefetched: Vec<(PathBuf, LedgerRead)>,
    imported_after: Option<DateTime<Utc>>,
    is_cancelled: &mut impl FnMut() -> bool,
) -> DeviceLedgerRead {
    let mut read = DeviceLedgerRead::default();
    let mut records = Vec::new();
    for path in paths {
        if is_cancelled() {
            break;
        }
        read.device_file_count += 1;
        match dataless_ledger_snapshot(&path) {
            Ok(Some(_)) | Err(_) => {
                read.parse_error_count += 1;
                continue;
            }
            Ok(None) => {}
        }
        let ledger = prefetched
            .iter()
            .position(|(prefetched_path, _)| prefetched_path == &path)
            .map(|index| prefetched.swap_remove(index).1)
            .map(Ok)
            .unwrap_or_else(|| read_ledger_cancelable(&path, 0, &mut *is_cancelled));
        match ledger {
            Ok(ledger) => {
                read.parse_error_count += ledger.parse_error_count;
                records.extend(ledger.records);
            }
            Err(_) => read.parse_error_count += 1,
        }
    }
    let mut seen = HashSet::new();
    read.events = records
        .into_iter()
        .filter(|record| seen.insert((record.device_id.clone(), record.event_id.clone())))
        .filter(|record| imported_after.is_none_or(|cutoff| record.timestamp >= cutoff))
        .map(record_event)
        .collect();
    read.events.sort_by(|left, right| {
        left.timestamp
            .cmp(&right.timestamp)
            .then_with(|| left.id.cmp(&right.id))
    });
    read
}

fn cached_v2_snapshot(cache: &TokenEventCache, path: &Path) -> Option<(String, u64, f64, String)> {
    let snapshot = file_snapshot(path).ok()?;
    let cache_path = snapshot.path.clone();
    let origin = cache
        .origin_file(OriginKind::SyncLedger, &cache_path)
        .ok()??;
    if origin.parser_version != CACHE_PARSER_VERSION
        || origin.parse_error
        || !v2_origin_identity_matches(origin.device_id.as_deref(), &snapshot)
        || origin.file_size != snapshot.size
        || (origin.modified_at - snapshot.modified_at).abs() >= 0.000_001
    {
        return None;
    }
    Some((
        cache_path,
        snapshot.size as u64,
        snapshot.modified_at,
        snapshot.device_id?,
    ))
}

fn cached_writer_hint(
    cache: &TokenEventCache,
    path: &Path,
    records: &[SyncLedgerRecord],
) -> Option<(u64, f64, String, HashSet<String>)> {
    let (cache_path, size, modified_at, identity) = cached_v2_snapshot(cache, path)?;
    let candidates = records
        .iter()
        .map(|record| (record.device_id.clone(), record.event_id.clone()))
        .collect::<Vec<_>>();
    let existing = cache
        .existing_sync_event_keys(&cache_path, &candidates)
        .ok()?;
    let keys = existing
        .into_iter()
        .map(|(device, event)| format!("{device}|{event}"))
        .collect();
    Some((size, modified_at, identity, keys))
}

fn file_snapshot(path: &Path) -> Result<FileSnapshot, crate::sync::SyncError> {
    let (canonical, size, modified, identity) = verified_ledger_snapshot(path)?;
    Ok(snapshot(canonical, size, modified, identity))
}

fn cache_file_snapshot(path: &Path) -> Result<(FileSnapshot, bool), crate::sync::SyncError> {
    if let Some((canonical, size, modified, identity)) = dataless_ledger_snapshot(path)? {
        return Ok((snapshot(canonical, size, modified, identity), true));
    }
    file_snapshot(path).map(|snapshot| (snapshot, false))
}

fn snapshot(
    canonical: PathBuf,
    size: u64,
    modified: std::time::SystemTime,
    identity: String,
) -> FileSnapshot {
    let modified_at = modified
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |duration| duration.as_secs_f64());
    FileSnapshot {
        path: canonical.to_string_lossy().into_owned(),
        source: None,
        size: i64::try_from(size).unwrap_or(i64::MAX),
        modified_at,
        device_id: Some(identity),
    }
}

fn read_snapshot(
    cache_path: &str,
    read: &crate::sync::LedgerRead,
    is_v2: bool,
    fingerprints: &str,
) -> Option<FileSnapshot> {
    Some(FileSnapshot {
        path: cache_path.to_owned(),
        source: None,
        size: i64::try_from(read.file_size).ok()?,
        modified_at: read
            .modified_at?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs_f64(),
        device_id: read.file_identity.as_ref().map(|identity| {
            format!(
                "{}:{identity}#sha256:{fingerprints}",
                if is_v2 { "v2" } else { "legacy" }
            )
        }),
    })
}

fn origin_identity_matches(marker: Option<&str>, snapshot: &FileSnapshot) -> bool {
    marker
        .and_then(|marker| marker.split_once(':'))
        .map(|(_, marker)| marker.split('#').next().unwrap_or_default())
        .zip(snapshot.device_id.as_deref())
        .is_some_and(|(cached, current)| cached == current)
}

fn v2_origin_identity_matches(marker: Option<&str>, snapshot: &FileSnapshot) -> bool {
    marker
        .and_then(|marker| marker.strip_prefix("v2:"))
        .map(|marker| marker.split('#').next().unwrap_or_default())
        .zip(snapshot.device_id.as_deref())
        .is_some_and(|(cached, current)| cached == current)
}

fn record_event(record: SyncLedgerRecord) -> TokenEvent {
    let project = record.project_display_name();
    let session = record.session_display_name();
    let raw_path = format!("sync://{}/{}", record.device_id, record.event_id);
    TokenEvent::new(
        record.event_id,
        record.source,
        record.timestamp,
        record.device_id,
        record.device_name,
        project,
        session,
        record.model,
        record.usage,
        raw_path,
    )
    .with_account(record.account_id)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs;
    use std::io::Write;

    use chrono::TimeZone;

    use super::*;
    use crate::models::{TokenSource, TokenUsage};
    use crate::sync::{read_ledger, rewrite_local_ledger_v2};

    fn event(device: &str, id: &str, day: u32, raw_path: &str) -> TokenEvent {
        TokenEvent::new(
            id,
            TokenSource::Codex,
            Utc.with_ymd_and_hms(2026, 1, day, 0, 0, 0).unwrap(),
            device,
            format!("{device} name"),
            "/private/project",
            "private-session",
            "gpt-5.5",
            TokenUsage {
                input: 10,
                total: 10,
                ..TokenUsage::default()
            },
            raw_path,
        )
    }

    fn ledger_record(device: &str, id: &str, day: u32) -> SyncLedgerRecord {
        SyncLedgerRecord::v2(
            device.into(),
            format!("{device} name"),
            id.into(),
            Utc.with_ymd_and_hms(2026, 1, day, 0, 0, 0).unwrap(),
            TokenSource::Codex,
            "gpt".into(),
            "/project",
            "session",
            TokenUsage::default(),
        )
    }

    fn store(folder: &Path, device: &str) -> TokenSyncStore<'static> {
        TokenSyncStore::new(
            folder,
            TokenDeviceMetadata::new(device, format!("{device} name")),
        )
    }

    #[test]
    fn antigravity_v2_round_trip_keeps_account_and_deduplicates_device_copies() {
        let folder = tempfile::tempdir().unwrap();
        let mut windows = event("win", "same-step", 3, "/private/log");
        windows.source = TokenSource::Antigravity;
        windows.account_id = Some("work".into());
        store(folder.path(), "win").synchronize(
            std::slice::from_ref(&windows),
            false,
            None,
            || false,
        );
        let local = store(folder.path(), "mac");
        let outcome = local.synchronize(&[], false, None, || false);
        assert_eq!(outcome.status.parse_error_count, 0);
        assert_eq!(outcome.events[0].account_id.as_deref(), Some("work"));
        let ledger = read_ledger(&store(folder.path(), "win").local_ledger_path(), None).unwrap();
        assert_eq!(ledger.records[0].schema_version, 2);
        assert_eq!(ledger.records[0].source, TokenSource::Antigravity);
        let mut mac = windows.clone();
        mac.device_id = "mac".into();
        let merged = merge_local_and_sync([mac], outcome.events);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].device_id, "mac");
    }

    #[test]
    fn merges_all_ledgers_and_prefers_local_details() {
        let directory = tempfile::tempdir().unwrap();
        let sync = directory.path().join("sync");
        fs::create_dir(&sync).unwrap();
        store(&sync, "mac-a").synchronize(
            &[event("mac-a", "same", 1, "/local/a.jsonl")],
            false,
            None,
            || false,
        );
        store(&sync, "mac-b").synchronize(
            &[event("mac-b", "remote", 2, "/local/b.jsonl")],
            false,
            None,
            || false,
        );

        let outcome = store(&sync, "reader").synchronize(&[], false, None, || false);
        assert_eq!(outcome.status.device_file_count, 2);
        assert_eq!(outcome.events.len(), 2);
        assert!(
            outcome
                .events
                .iter()
                .all(|event| event.raw_file_path.starts_with("sync://"))
        );
        assert!(
            outcome
                .events
                .iter()
                .all(|event| event.project_path.starts_with("Project "))
        );

        let local = event("mac-a", "same", 1, "/local/a.jsonl");
        let merged = merge_local_and_sync([local.clone()], outcome.events);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0], local);
    }

    #[test]
    fn parser_upgrade_replaces_stale_local_ledger() {
        let directory = tempfile::tempdir().unwrap();
        let sync = directory.path().join("sync");
        fs::create_dir(&sync).unwrap();
        let cache_path = directory.path().join("cache.sqlite");
        let cache = TokenEventCache::open_or_create(&cache_path).unwrap();
        let writer = store(&sync, "mac-a").with_cache(&cache);
        let mut old = event("mac-a", "same", 1, "/local/a.jsonl");
        old.model = "Unknown".into();
        writer.synchronize(&[old], true, None, || false);
        assert!(!writer.local_ledger_needs_full_export(|| false).unwrap());

        rusqlite::Connection::open(&cache_path)
            .unwrap()
            .execute(
                "UPDATE origin_files SET parser_version = ?1 WHERE origin_kind = 'sync_ledger'",
                [CACHE_PARSER_VERSION - 1],
            )
            .unwrap();
        assert!(writer.local_ledger_needs_full_export(|| false).unwrap());

        writer.synchronize(
            &[event("mac-a", "same", 1, "/local/a.jsonl")],
            true,
            None,
            || false,
        );
        let records = read_ledger(&writer.local_ledger_path(), None)
            .unwrap()
            .records;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].model, "gpt-5.5");
        assert!(!writer.local_ledger_needs_full_export(|| false).unwrap());
    }

    #[test]
    fn deduplicates_before_applying_import_window() {
        let directory = tempfile::tempdir().unwrap();
        let sync = directory.path().join("sync");
        let devices = sync.join("devices");
        fs::create_dir_all(&devices).unwrap();
        let old = SyncLedgerRecord::v2(
            "same-device".into(),
            "Mac".into(),
            "duplicate".into(),
            Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
            TokenSource::Codex,
            "gpt-5.5".into(),
            "/project",
            "session",
            TokenUsage::default(),
        );
        let mut late = old.clone();
        late.timestamp = Utc.with_ymd_and_hms(2026, 1, 3, 0, 0, 0).unwrap();
        rewrite_local_ledger_v2(&devices.join("a.jsonl"), [old]).unwrap();
        rewrite_local_ledger_v2(&devices.join("b.jsonl"), [late]).unwrap();

        let outcome = store(&sync, "reader").synchronize(
            &[],
            false,
            Some(Utc.with_ymd_and_hms(2026, 1, 2, 0, 0, 0).unwrap()),
            || false,
        );
        assert!(outcome.events.is_empty());
        assert_eq!(outcome.status.imported_event_count, 0);

        let cache =
            TokenEventCache::open_or_create(&directory.path().join("cache.sqlite")).unwrap();
        let cached = store(&sync, "reader").with_cache(&cache);
        let cutoff = Utc.with_ymd_and_hms(2026, 1, 2, 0, 0, 0).unwrap();
        assert!(
            cached
                .synchronize(&[], false, Some(cutoff), || false)
                .events
                .is_empty()
        );
        assert!(
            cached
                .cached_outcome(Some(cutoff))
                .unwrap()
                .events
                .is_empty()
        );
    }

    #[test]
    fn rewrites_local_v1_to_sorted_private_v2() {
        let directory = tempfile::tempdir().unwrap();
        let sync = directory.path().join("sync");
        let ledger = sync.join("devices/mac-a.jsonl");
        fs::create_dir_all(ledger.parent().unwrap()).unwrap();
        fs::write(
            &ledger,
            concat!(
                r#"{"device_id":"mac-a","device_name":"Mac A","event_id":"stale","model":"gpt-5.5","project_hash":"abcdef","schema_version":1,"session_hash":"123456","source":"codex","timestamp":"2026-01-01T00:00:00.000Z","usage":{"input":1,"cachedInput":0,"cacheCreation":0,"cacheRead":0,"output":0,"reasoning":0,"total":1}}"#,
                "\n"
            ),
        )
        .unwrap();

        let outcome = store(&sync, "mac-a").synchronize(
            &[
                event("mac-a", "later", 2, "/local/later.jsonl"),
                event("mac-a", "earlier", 1, "/local/earlier.jsonl"),
            ],
            false,
            None,
            || false,
        );
        assert_eq!(outcome.status.exported_event_count, 2);
        let text = fs::read_to_string(ledger).unwrap();
        assert!(!text.contains("stale"));
        assert!(!text.contains("/private/project"));
        assert!(!text.contains("private-session"));
        assert!(
            text.lines()
                .all(|line| line.contains(r#""schema_version":2"#))
        );
        assert!(text.find("earlier").unwrap() < text.find("later").unwrap());
    }

    #[test]
    fn rejects_a_mixed_future_local_ledger_without_losing_remote_results_or_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let sync = directory.path().join("sync");
        let devices = sync.join("devices");
        fs::create_dir_all(&devices).unwrap();
        rewrite_local_ledger_v2(
            &devices.join("mac-b.jsonl"),
            [SyncLedgerRecord::v2(
                "mac-b".into(),
                "Mac B".into(),
                "remote".into(),
                Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
                TokenSource::Claude,
                "claude".into(),
                "/project",
                "session",
                TokenUsage::default(),
            )],
        )
        .unwrap();

        let ledger = devices.join("mac-a.jsonl");
        let current = SyncLedgerRecord::v2(
            "mac-a".into(),
            "Mac A".into(),
            "current".into(),
            Utc.with_ymd_and_hms(2026, 1, 2, 0, 0, 0).unwrap(),
            TokenSource::Codex,
            "current-model".into(),
            "/current-project",
            "current-session",
            TokenUsage::default(),
        );
        let mut future = serde_json::to_value(&current).unwrap();
        future["schema_version"] = serde_json::json!(3);
        future["event_id"] = serde_json::json!("future");
        future["future_only"] = serde_json::json!("must survive");
        let mut original = serde_json::to_vec(&current).unwrap();
        original.push(b'\n');
        original.extend(serde_json::to_vec(&future).unwrap());
        original.push(b'\n');
        fs::write(&ledger, &original).unwrap();

        for replace in [false, true] {
            let outcome = store(&sync, "mac-a").synchronize(
                &[event("mac-a", "local", 3, "/local/event.jsonl")],
                replace,
                None,
                || false,
            );

            assert_eq!(fs::read(&ledger).unwrap(), original);
            assert_eq!(outcome.status.exported_event_count, 0);
            assert!(
                outcome
                    .status
                    .export_error
                    .as_deref()
                    .is_some_and(|error| error.contains("schema version 3"))
            );
            assert_eq!(outcome.status.device_file_count, 2);
            assert_eq!(outcome.status.imported_event_count, 2);
            assert_eq!(outcome.status.parse_error_count, 1);
            assert!(outcome.events.iter().any(|event| event.id == "remote"));
        }
    }

    #[test]
    fn reads_only_direct_regular_jsonl_files_and_counts_bad_lines() {
        let directory = tempfile::tempdir().unwrap();
        let sync = directory.path().join("sync");
        let devices = sync.join("devices");
        fs::create_dir_all(devices.join("ignored.jsonl")).unwrap();
        fs::create_dir_all(devices.join("nested")).unwrap();
        let valid = SyncLedgerRecord::v2(
            "mac-b".into(),
            "Mac B".into(),
            "direct".into(),
            Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
            TokenSource::Claude,
            "claude".into(),
            "/project",
            "session",
            TokenUsage::default(),
        );
        rewrite_local_ledger_v2(&devices.join("direct.jsonl"), [valid.clone()]).unwrap();
        fs::write(
            devices.join("nested/ignored.jsonl"),
            serde_json::to_vec(&valid).unwrap(),
        )
        .unwrap();
        fs::write(devices.join("bad.jsonl"), "not json\n").unwrap();

        let outcome = store(&sync, "reader").synchronize(&[], false, None, || false);
        assert_eq!(outcome.status.device_file_count, 2);
        assert_eq!(outcome.status.parse_error_count, 1);
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.events[0].id, "direct");
    }

    #[test]
    fn cancellation_before_and_after_write_never_leaves_a_partial_ledger() {
        let directory = tempfile::tempdir().unwrap();
        let sync = directory.path().join("sync");
        fs::create_dir(&sync).unwrap();
        let store = store(&sync, "mac-a");
        let events = [
            event("mac-a", "first", 1, "/first.jsonl"),
            event("mac-a", "second", 2, "/second.jsonl"),
        ];
        let checks = Cell::new(0);
        store.synchronize(&events, true, None, || {
            checks.set(checks.get() + 1);
            checks.get() >= 4
        });
        assert!(!store.local_ledger_path().exists());

        let checks = Cell::new(0);
        store.synchronize(&events, true, None, || {
            checks.set(checks.get() + 1);
            checks.get() >= 6
        });
        let ledger = fs::read_to_string(store.local_ledger_path()).unwrap();
        assert_eq!(ledger.lines().count(), 2);
        assert!(
            ledger
                .lines()
                .all(|line| serde_json::from_str::<SyncLedgerRecord>(line).is_ok())
        );
    }

    #[test]
    fn cached_ledger_reads_append_only_tail_and_deduplicates_before_cutoff() {
        let directory = tempfile::tempdir().unwrap();
        let sync = directory.path().join("sync");
        let devices = sync.join("devices");
        fs::create_dir_all(&devices).unwrap();
        let path = devices.join("a.jsonl");
        let old = SyncLedgerRecord::v2(
            "remote".into(),
            "Remote".into(),
            "duplicate".into(),
            Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
            TokenSource::Codex,
            "gpt".into(),
            "/project",
            "session",
            TokenUsage::default(),
        );
        rewrite_local_ledger_v2(&path, [old.clone()]).unwrap();
        let cache =
            TokenEventCache::open_or_create(&directory.path().join("cache.sqlite")).unwrap();
        let store = store(&sync, "reader").with_cache(&cache);
        assert_eq!(
            store.synchronize(&[], false, None, || false).events.len(),
            1
        );
        let cached = store.cached_outcome(None).unwrap();
        assert_eq!(cached.events.len(), 1);
        rewrite_local_ledger_v2(
            &devices.join("b.jsonl"),
            [ledger_record("other", "uncached", 1)],
        )
        .unwrap();
        assert_eq!(store.cached_outcome(None).unwrap().events.len(), 1);

        let mut late = old;
        late.timestamp = Utc.with_ymd_and_hms(2026, 1, 3, 0, 0, 0).unwrap();
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        serde_json::to_writer(&mut file, &late).unwrap();
        writeln!(file).unwrap();
        file.sync_all().unwrap();

        let outcome = store.synchronize(
            &[],
            false,
            Some(Utc.with_ymd_and_hms(2026, 1, 2, 0, 0, 0).unwrap()),
            || false,
        );
        assert!(outcome.events.is_empty());
        assert!(store.cached_outcome(None).is_some());
    }

    #[test]
    fn cold_cache_imports_archived_v2_events_before_appending_new_local_work() {
        let directory = tempfile::tempdir().unwrap();
        let sync = directory.path().join("sync");
        fs::create_dir(&sync).unwrap();
        let cache =
            TokenEventCache::open_or_create(&directory.path().join("cache.sqlite")).unwrap();
        let writer = store(&sync, "mac").with_cache(&cache);
        let path = writer.local_ledger_path();
        assert!(writer.local_ledger_needs_full_export(|| false).unwrap());
        rewrite_local_ledger_v2(&path, [ledger_record("mac", "archived", 1)]).unwrap();
        assert!(matches!(
            writer.local_ledger_needs_full_export(|| true),
            Err(crate::sync::SyncError::Cancelled)
        ));
        assert!(!writer.local_ledger_needs_full_export(|| false).unwrap());
        let status = writer.synchronize_cache(
            &[event("mac", "new-local", 3, "/new-local.jsonl")],
            false,
            || false,
        );
        assert_eq!(status.imported_event_count, 2);
        assert_eq!(status.exported_event_count, 1);
        assert_eq!(
            read_ledger(&path, None).unwrap().records[0].event_id,
            "archived"
        );
        fs::remove_file(path).unwrap();
        assert!(writer.local_ledger_needs_full_export(|| false).unwrap());
    }

    #[test]
    fn cloud_copy_and_append_parse_only_new_records_and_keep_unchanged_rows() {
        let directory = tempfile::tempdir().unwrap();
        let sync = directory.path().join("sync");
        fs::create_dir(&sync).unwrap();
        let cache =
            TokenEventCache::open_or_create(&directory.path().join("cache.sqlite")).unwrap();
        let writer = store(&sync, "mac").with_cache(&cache);
        let path = writer.local_ledger_path();
        let mut records = (0..256)
            .map(|i| ledger_record("mac", &format!("id-{i}"), 1))
            .collect::<Vec<_>>();
        rewrite_local_ledger_v2(&path, records.clone()).unwrap();
        assert_eq!(
            writer
                .synchronize_cache(&[], false, || false)
                .imported_event_count,
            256
        );
        cache
            .connection
            .execute_batch(
                "CREATE TEMP TABLE changes(id TEXT);
             CREATE TEMP TRIGGER record_inserts AFTER INSERT ON event_records BEGIN
               INSERT INTO changes VALUES (NEW.event_id);
             END;
             CREATE TEMP TRIGGER record_deletes AFTER DELETE ON event_records BEGIN
               INSERT INTO changes VALUES (OLD.event_id);
             END;",
            )
            .unwrap();
        // The parser checks for cancellation on every record. A full JSON scan
        // would exceed this bound, even if it later diffed all rows correctly.
        let mut checks = 0;
        let mut cancelled = || {
            checks += 1;
            checks > 100
        };
        rewrite_local_ledger_v2(&path, records.clone()).unwrap();
        assert!(writer.cached_outcome(None).is_none());
        assert!(
            !writer
                .local_ledger_needs_full_export(&mut cancelled)
                .unwrap()
        );
        assert_eq!(writer.cached_outcome(None).unwrap().events.len(), 256);

        records.push(ledger_record("mac", "from-cloud", 2));
        rewrite_local_ledger_v2(&path, records).unwrap();
        assert!(
            !writer
                .local_ledger_needs_full_export(&mut cancelled)
                .unwrap()
        );
        let status = writer.synchronize_cache(
            &[event("mac", "new-local", 3, "/new-local.jsonl")],
            false,
            &mut cancelled,
        );
        assert_eq!(status.parse_error_count, 0);
        assert_eq!(status.export_error, None);
        assert_eq!(status.exported_event_count, 1);
        assert_eq!(status.imported_event_count, 258);
        let changes = cache
            .connection
            .prepare("SELECT id FROM changes ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(changes, ["from-cloud", "new-local"]);
    }

    #[test]
    fn replacing_a_year_of_history_and_adding_733_events_dirties_only_the_new_hour() {
        use crate::{models::ScanResult, usage_index};
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("sync");
        fs::create_dir(&folder).unwrap();
        let cache = TokenEventCache::open_or_create(&dir.path().join("test.sqlite")).unwrap();
        usage_index::prepare(&cache).unwrap();
        let reader = store(&folder, "local").with_cache(&cache);
        let path = folder.join("devices/peer.jsonl");
        let mut records: Vec<_> = (0..357)
            .map(|day| {
                let mut record = ledger_record("peer", &format!("old-{day}"), 1);
                record.timestamp += chrono::Duration::days(day);
                record
            })
            .collect();
        rewrite_local_ledger_v2(&path, records.clone()).unwrap();
        let initial = reader.synchronize(&[], false, None, || false);
        assert_eq!(usage_index::dirty_days(&cache).unwrap().len(), 357);
        usage_index::publish(
            &cache,
            ScanResult {
                events: initial.events,
                ..Default::default()
            },
            None,
            || false,
        )
        .unwrap();

        rewrite_local_ledger_v2(&path, records.clone()).unwrap();
        assert_eq!(
            reader
                .synchronize_cache(&[], false, || false)
                .imported_event_count,
            357
        );
        assert!(usage_index::dirty_hours(&cache).unwrap().is_empty());

        let hour = Utc.with_ymd_and_hms(2026, 12, 29, 6, 0, 0).unwrap();
        records.extend((0..733).map(|i| {
            let mut record = ledger_record("peer", &format!("new-{i}"), 1);
            record.timestamp = hour + chrono::Duration::seconds(i);
            record
        }));
        rewrite_local_ledger_v2(&path, records).unwrap();
        let status = reader.synchronize_cache(&[], false, || false);
        assert_eq!(status.imported_event_count, 357 + 733);
        let hours = usage_index::dirty_hours(&cache).unwrap();
        assert_eq!(hours, [hour].into());
        let events = cache
            .events_in_hours(&hours, Some(&folder.canonicalize().unwrap()))
            .unwrap();
        assert_eq!(events.len(), 733);
        usage_index::publish_hours(
            &cache,
            ScanResult {
                events,
                ..Default::default()
            },
            &hours,
            || false,
        )
        .unwrap();
        let days: i64 = cache
            .connection
            .query_row("SELECT COUNT(*) FROM usage_days", [], |row| row.get(0))
            .unwrap();
        assert_eq!(days, 358);
        assert!(usage_index::dirty_hours(&cache).unwrap().is_empty());
    }

    #[test]
    fn edited_same_inode_with_a_valid_tail_must_reconcile_the_prefix() {
        let directory = tempfile::tempdir().unwrap();
        let sync = directory.path().join("sync");
        let path = sync.join("devices/remote.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let cache =
            TokenEventCache::open_or_create(&directory.path().join("cache.sqlite")).unwrap();
        let store = store(&sync, "reader").with_cache(&cache);
        let old = ledger_record("remote", "old", 1);
        let new = ledger_record("remote", "new", 1);
        let extra = ledger_record("remote", "extra", 2);
        let line =
            |record: &SyncLedgerRecord| format!("{}\n", serde_json::to_string(record).unwrap());
        assert_eq!(line(&old).len(), line(&new).len());
        fs::write(&path, line(&old)).unwrap();
        store.synchronize_cache(&[], false, || false);
        let identity = file_snapshot(&path).unwrap().device_id;
        fs::write(&path, line(&new) + &line(&extra)).unwrap();
        assert_eq!(file_snapshot(&path).unwrap().device_id, identity);
        let status = store.synchronize_cache(&[], false, || false);
        assert_eq!(status.imported_event_count, 2);
        let events = store.cached_outcome(None).unwrap().events;
        assert_eq!(
            events.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            ["new", "extra"]
        );
    }

    #[test]
    fn atomic_growth_replacement_never_reuses_the_old_cached_prefix() {
        let directory = tempfile::tempdir().unwrap();
        let sync = directory.path().join("sync");
        let path = sync.join("devices/remote.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let old = ledger_record("remote", "old", 1);
        let new = ledger_record("remote", "new", 1);
        assert_eq!(
            serde_json::to_vec(&old).unwrap().len(),
            serde_json::to_vec(&new).unwrap().len()
        );
        rewrite_local_ledger_v2(&path, [old]).unwrap();
        let cached_offset = path.metadata().unwrap().len();
        let cache_db = directory.path().join("cache.sqlite");
        let cache = TokenEventCache::open_or_create(&cache_db).unwrap();
        let store = store(&sync, "reader").with_cache(&cache);
        assert_eq!(
            store.synchronize(&[], false, None, || false).events[0].id,
            "old"
        );
        rusqlite::Connection::open(&cache_db)
            .unwrap()
            .execute(
                "UPDATE origin_files SET device_id = 'v2' WHERE origin_kind = 'sync_ledger'",
                [],
            )
            .unwrap();
        assert!(store.cached_outcome(None).is_none());
        assert_eq!(
            store.synchronize(&[], false, None, || false).events[0].id,
            "old"
        );
        let origin_path = path.canonicalize().unwrap().to_string_lossy().into_owned();
        assert!(
            cache
                .origin_file(OriginKind::SyncLedger, &origin_path)
                .unwrap()
                .unwrap()
                .device_id
                .unwrap()
                .starts_with("v2:")
        );

        rewrite_local_ledger_v2(&path, [new, ledger_record("remote", "second", 2)]).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert!(bytes.len() as u64 > cached_offset);
        assert_eq!(bytes[(cached_offset - 1) as usize], b'\n');
        assert!(store.cached_outcome(None).is_none());

        let outcome = store.synchronize(&[], false, None, || false);
        assert_eq!(
            outcome
                .events
                .iter()
                .map(|event| event.id.as_str())
                .collect::<Vec<_>>(),
            ["new", "second"]
        );
    }

    #[test]
    fn replacement_replaces_cached_events_and_warmed_v1_is_not_appended() {
        let directory = tempfile::tempdir().unwrap();
        let sync = directory.path().join("sync");
        let devices = sync.join("devices");
        fs::create_dir_all(&devices).unwrap();
        let remote = devices.join("remote.jsonl");
        rewrite_local_ledger_v2(&remote, [ledger_record("remote", "old", 1)]).unwrap();
        let cache =
            TokenEventCache::open_or_create(&directory.path().join("cache.sqlite")).unwrap();
        let reader = store(&sync, "reader").with_cache(&cache);
        assert_eq!(
            reader.synchronize(&[], false, None, || false).events[0].id,
            "old"
        );
        rewrite_local_ledger_v2(&remote, [ledger_record("remote", "new", 2)]).unwrap();
        let replaced = reader.synchronize(&[], false, None, || false);
        assert_eq!(replaced.events.len(), 1);
        assert_eq!(replaced.events[0].id, "new");

        let local = devices.join("mac-a.jsonl");
        let mut legacy = ledger_record("mac-a", "legacy", 1);
        legacy.schema_version = 1;
        fs::write(
            &local,
            format!("{}\n", serde_json::to_string(&legacy).unwrap()),
        )
        .unwrap();
        let writer = store(&sync, "mac-a").with_cache(&cache);
        writer.synchronize(&[], false, None, || false);
        writer.synchronize(
            &[event("mac-a", "current", 2, "/local/current.jsonl")],
            false,
            None,
            || false,
        );
        let records = read_ledger(&local, None).unwrap().records;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].schema_version, crate::SYNC_SCHEMA_VERSION);
        assert_eq!(records[0].event_id, "current");
        let cached = writer.cached_outcome(None).unwrap();
        assert!(cached.events.iter().any(|event| event.id == "current"));
        assert!(!cached.events.iter().any(|event| event.id == "legacy"));
    }

    #[test]
    fn invalid_or_cancelled_tail_keeps_last_good_cache_and_completed_removal_prunes() {
        let directory = tempfile::tempdir().unwrap();
        let sync = directory.path().join("sync");
        let devices = sync.join("devices");
        fs::create_dir_all(&devices).unwrap();
        let first = devices.join("a.jsonl");
        let removed = devices.join("b.jsonl");
        rewrite_local_ledger_v2(&first, [ledger_record("a", "old", 1)]).unwrap();
        rewrite_local_ledger_v2(&removed, [ledger_record("b", "removed", 1)]).unwrap();
        let cache =
            TokenEventCache::open_or_create(&directory.path().join("cache.sqlite")).unwrap();
        let store = store(&sync, "reader").with_cache(&cache);
        store.synchronize(&[], false, None, || false);
        let first_key = first.canonicalize().unwrap().to_string_lossy().into_owned();
        let removed_key = removed
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let last_good = cache
            .origin_file(OriginKind::SyncLedger, &first_key)
            .unwrap()
            .unwrap();

        writeln!(
            fs::OpenOptions::new().append(true).open(&first).unwrap(),
            "bad"
        )
        .unwrap();
        let invalid = store.synchronize(&[], false, None, || false);
        assert_eq!(invalid.status.parse_error_count, 1);
        assert_eq!(
            cache
                .origin_file(OriginKind::SyncLedger, &first_key)
                .unwrap()
                .unwrap(),
            last_good
        );

        let mut file = fs::OpenOptions::new().append(true).open(&first).unwrap();
        serde_json::to_writer(&mut file, &ledger_record("a", "tail", 2)).unwrap();
        writeln!(file).unwrap();
        let checks = Cell::new(0);
        assert!(matches!(
            reconcile_cached_ledger(&first, &cache, None, &mut || {
                checks.set(checks.get() + 1);
                checks.get() >= 2
            }),
            Err(crate::sync::SyncError::Cancelled)
        ));
        assert_eq!(
            cache
                .origin_file(OriginKind::SyncLedger, &first_key)
                .unwrap()
                .unwrap(),
            last_good
        );

        fs::remove_file(removed).unwrap();
        store.synchronize(&[], false, None, || false);
        assert!(
            cache
                .origin_file(OriginKind::SyncLedger, &removed_key)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn full_parse_error_reuses_valid_records_without_reading_the_ledger_twice() {
        let directory = tempfile::tempdir().unwrap();
        let sync = directory.path().join("sync");
        fs::create_dir(&sync).unwrap();
        let path = sync.join("devices/remote.jsonl");
        rewrite_local_ledger_v2(&path, [ledger_record("remote", &"old".repeat(100), 1)]).unwrap();
        let cache =
            TokenEventCache::open_or_create(&directory.path().join("cache.sqlite")).unwrap();
        store(&sync, "reader")
            .with_cache(&cache)
            .synchronize(&[], false, None, || false);
        fs::write(
            &path,
            format!(
                "{}\nbad\n",
                serde_json::to_string(&ledger_record("remote", "visible", 2)).unwrap()
            ),
        )
        .unwrap();
        let checks = Cell::new(0);

        let read = read_device_ledgers(
            &sync,
            Some(&cache),
            LedgerSelection::Events(None),
            None,
            &mut || {
                checks.set(checks.get() + 1);
                checks.get() >= 9
            },
        );

        assert_eq!(read.parse_error_count, 1);
        assert_eq!(read.events.len(), 1);
        assert_eq!(read.events[0].id, "visible");
        assert!(checks.get() < 9);
    }

    #[cfg(unix)]
    #[test]
    fn cached_outcome_rejects_a_symlinked_sync_root() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let actual = directory.path().join("actual");
        fs::create_dir(&actual).unwrap();
        rewrite_local_ledger_v2(
            &actual.join("devices/remote.jsonl"),
            [ledger_record("remote", "event", 1)],
        )
        .unwrap();
        let cache =
            TokenEventCache::open_or_create(&directory.path().join("cache.sqlite")).unwrap();
        store(&actual, "reader")
            .with_cache(&cache)
            .synchronize(&[], false, None, || false);
        let linked = directory.path().join("linked");
        symlink(&actual, &linked).unwrap();

        assert!(
            store(&linked, "reader")
                .with_cache(&cache)
                .cached_outcome(None)
                .is_none()
        );
    }

    #[test]
    fn failed_writer_or_cache_refresh_never_serves_a_stale_local_prefix() {
        let directory = tempfile::tempdir().unwrap();
        let sync = directory.path().join("sync");
        fs::create_dir(&sync).unwrap();
        let cache_db_path = directory.path().join("cache.sqlite");
        let cache = TokenEventCache::open_or_create(&cache_db_path).unwrap();
        let writer = store(&sync, "mac-a").with_cache(&cache);
        rewrite_local_ledger_v2(
            &writer.local_ledger_path(),
            [ledger_record("mac-a", "old", 1)],
        )
        .unwrap();
        writer.synchronize(&[], false, None, || false);
        let origin_path = writer
            .local_ledger_path()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let last_good = cache
            .origin_file(OriginKind::SyncLedger, &origin_path)
            .unwrap()
            .unwrap();
        let checks = Cell::new(0);
        let cancelled = writer.write_local_ledger(
            &[event("mac-a", "cancelled", 2, "/cancelled.jsonl")],
            true,
            &mut || {
                checks.set(checks.get() + 1);
                checks.get() >= 3
            },
        );
        assert!(matches!(cancelled, Err(crate::sync::SyncError::Cancelled)));
        assert_eq!(
            cache
                .origin_file(OriginKind::SyncLedger, &origin_path)
                .unwrap()
                .unwrap(),
            last_good
        );

        let blocker = rusqlite::Connection::open(&cache_db_path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        let failed = writer.synchronize_cache(
            &[event("mac-a", "replacement", 2, "/replacement.jsonl")],
            true,
            || false,
        );
        assert!(failed.parse_error_count > 0);
        assert_eq!(
            cache
                .origin_file(OriginKind::SyncLedger, &origin_path)
                .unwrap(),
            Some(last_good.clone())
        );
        assert!(writer.cached_outcome(None).is_none());
        blocker.execute_batch("ROLLBACK").unwrap();
        assert_eq!(
            read_ledger(&writer.local_ledger_path(), None)
                .unwrap()
                .records[0]
                .event_id,
            "replacement"
        );

        let recovered = writer.synchronize(&[], false, None, || false);
        assert_eq!(recovered.events.len(), 1);
        assert_eq!(recovered.events[0].id, "replacement");
        assert_ne!(
            cache
                .origin_file(OriginKind::SyncLedger, &origin_path)
                .unwrap()
                .unwrap(),
            last_good
        );
    }
}
