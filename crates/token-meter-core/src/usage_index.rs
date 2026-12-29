//! The published dashboard data is independent of the source scanner's working cache.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Duration,
};

use chrono::{DateTime, Offset, TimeZone, Utc, Weekday};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{
    aggregation::TimeRangePreset,
    cache::{CacheError, TokenEventCache},
    dashboard::{self, DashboardError, DashboardRequest, DashboardSnapshot},
    models::{ScanResult, TokenDeviceMetadata, TokenEvent},
    settings::TokenMeterSettings,
};

const MINUTE: i64 = 60;
const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;

#[derive(Debug, Error)]
pub enum UsageIndexError {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Dashboard(#[from] DashboardError),
    #[error(transparent)]
    Cache(#[from] CacheError),
    #[error("TokenMeter usage indexing was cancelled.")]
    Cancelled,
}

impl UsageIndexError {
    pub fn is_database_busy(&self) -> bool {
        matches!(
            self,
            Self::Sqlite(rusqlite::Error::SqliteFailure(error, _))
                if matches!(
                    error.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                )
        )
    }
}

#[derive(Serialize, Deserialize)]
struct Rollup {
    event: TokenEvent,
    count: usize,
}

fn segment_start(timestamp: DateTime<Utc>, seconds: i64) -> i64 {
    timestamp.timestamp().div_euclid(seconds) * seconds
}

pub fn start_of_day(timestamp: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp(segment_start(timestamp, DAY), 0).unwrap_or(timestamp)
}

fn roll_up(events: &[TokenEvent]) -> Vec<Rollup> {
    roll_up_weighted(events.iter().map(|event| (event, 1)))
}

fn roll_up_weighted<'a>(events: impl IntoIterator<Item = (&'a TokenEvent, usize)>) -> Vec<Rollup> {
    let mut groups = BTreeMap::new();
    for (event, count) in events {
        let key = (
            event.source,
            &event.device_id,
            &event.project_path,
            &event.model,
            &event.session_id,
        );
        let rollup = groups.entry(key).or_insert_with(|| Rollup {
            event: event.clone(),
            count: 0,
        });
        if rollup.count > 0 {
            rollup.event.usage = rollup.event.usage.adding(event.usage);
            rollup.event.timestamp = rollup.event.timestamp.max(event.timestamp);
        }
        rollup.count += count;
    }
    groups.into_values().collect()
}

pub fn prepare(cache: &TokenEventCache) -> Result<(), UsageIndexError> {
    // Readers keep their previous snapshot while the writer publishes a new one.
    cache
        .connection
        .pragma_update(None, "journal_mode", "WAL")?;
    let has_table = |name: &str| {
        cache.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
            [name],
            |row| row.get::<_, bool>(0),
        )
    };
    if has_table("usage_dirty_hours")? && !has_table("usage_dirty_days")? {
        return Ok(());
    }
    let transaction =
        Transaction::new_unchecked(&cache.connection, TransactionBehavior::Immediate)?;
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS usage_hours (
            hour INTEGER PRIMARY KEY, first_at TEXT NOT NULL, last_at TEXT NOT NULL,
            devices BLOB NOT NULL, events BLOB NOT NULL, rollups BLOB NOT NULL, minutes BLOB NOT NULL
        );
        CREATE TABLE IF NOT EXISTS usage_days (
            day INTEGER PRIMARY KEY, rollups BLOB NOT NULL
        );
        CREATE TABLE IF NOT EXISTS usage_snapshot (
            id INTEGER PRIMARY KEY CHECK (id = 1), metadata BLOB NOT NULL
        );
        CREATE TABLE IF NOT EXISTS usage_dirty_hours (
            hour INTEGER PRIMARY KEY, claimed INTEGER NOT NULL DEFAULT 0
        );",
    )?;

    // Unpublished mutations from an older app cannot be localized more precisely.
    // Expand those days once, without touching the last published snapshot.
    if has_table("usage_dirty_days")? {
        transaction.execute_batch(
            "DROP TRIGGER IF EXISTS usage_dirty_insert;
             DROP TRIGGER IF EXISTS usage_dirty_delete;
             WITH RECURSIVE offsets(n) AS (VALUES(0) UNION ALL SELECT n+1 FROM offsets WHERE n<23)
             INSERT OR REPLACE INTO usage_dirty_hours(hour)
             SELECT day + n*3600 FROM usage_dirty_days CROSS JOIN offsets;
             DROP TABLE usage_dirty_days;",
        )?;
    }
    // If multiple origins carry the same logical event, changing the winning
    // row can expose or hide a record in another hour. Check siblings by key.
    let mark = |row| {
        format!(
            "INSERT INTO usage_dirty_hours(hour)
             SELECT CAST(ts / 3600 AS INTEGER) * 3600
                 - CASE WHEN ts < CAST(ts / 3600 AS INTEGER) * 3600 THEN 3600 ELSE 0 END
             FROM (
                 SELECT {row}.timestamp AS ts
                 UNION ALL
                 SELECT timestamp FROM event_records INDEXED BY idx_event_records_identity
                 WHERE device_id={row}.device_id AND event_id={row}.event_id AND rowid<>{row}.rowid
             )
             WHERE {row}.origin_kind<>'sync_ledger' OR NOT EXISTS (
                 SELECT 1 FROM event_records INDEXED BY idx_event_records_identity
                 WHERE device_id={row}.device_id AND event_id={row}.event_id
                   AND origin_kind IN ('local_log', 'hermes_database')
             )
             ON CONFLICT(hour) DO UPDATE SET claimed=0 WHERE claimed=1;"
        )
    };
    let old = mark("OLD");
    let new = mark("NEW");
    transaction.execute_batch(&format!(
        "CREATE TRIGGER IF NOT EXISTS usage_hour_insert AFTER INSERT ON event_records BEGIN
            {new}
        END;
        CREATE TRIGGER IF NOT EXISTS usage_hour_delete AFTER DELETE ON event_records BEGIN
            {old}
        END;
        CREATE TRIGGER IF NOT EXISTS usage_hour_update AFTER UPDATE ON event_records BEGIN
            {old}
            {new}
        END;"
    ))?;
    transaction.commit()?;
    Ok(())
}

/// Claim the affected hours before reading the merged events. Only one publisher
/// may run at a time. Writers reset the claim on any concurrent mutation. A crash
/// or cancellation leaves the hour queued for the next publisher.
pub fn dirty_hours(cache: &TokenEventCache) -> Result<BTreeSet<DateTime<Utc>>, UsageIndexError> {
    if !cache.connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM usage_dirty_hours)",
        [],
        |row| row.get::<_, bool>(0),
    )? {
        return Ok(BTreeSet::new());
    }
    read_hours(
        cache,
        "UPDATE usage_dirty_hours SET claimed=1 RETURNING hour",
    )
}

fn read_hours(
    cache: &TokenEventCache,
    sql: &str,
) -> Result<BTreeSet<DateTime<Utc>>, UsageIndexError> {
    let mut statement = cache.connection.prepare(sql)?;
    let mut hours = BTreeSet::new();
    for hour in statement.query_map([], |row| row.get::<_, i64>(0))? {
        if let Some(time) = DateTime::from_timestamp(hour?, 0) {
            hours.insert(time);
        }
    }
    Ok(hours)
}

pub fn dirty_days(cache: &TokenEventCache) -> Result<BTreeSet<DateTime<Utc>>, UsageIndexError> {
    Ok(read_hours(cache, "SELECT hour FROM usage_dirty_hours")?
        .into_iter()
        .map(start_of_day)
        .collect())
}

pub fn published_status(cache: &TokenEventCache) -> Result<Option<ScanResult>, UsageIndexError> {
    cache
        .connection
        .query_row(
            "SELECT metadata FROM usage_snapshot WHERE id = 1",
            [],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .optional()?
        .map(|bytes| serde_json::from_slice(&bytes).map_err(Into::into))
        .transpose()
}

pub fn publish_status(
    cache: &TokenEventCache,
    mut scan: ScanResult,
) -> Result<(), UsageIndexError> {
    scan.events.clear();
    if let Some(previous) = published_status(cache)? {
        scan.sync_devices = previous.sync_devices;
        cache.connection.execute(
            "UPDATE usage_snapshot SET metadata = ?1 WHERE id = 1",
            [serde_json::to_vec(&scan)?],
        )?;
    }
    Ok(())
}

pub fn last_scan(path: &Path) -> Result<Option<DateTime<Utc>>, UsageIndexError> {
    if !path.is_file() {
        return Ok(None);
    }
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'usage_snapshot')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    let bytes = connection
        .query_row(
            "SELECT metadata FROM usage_snapshot WHERE id = 1",
            [],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .optional()?;
    Ok(bytes
        .map(|value| serde_json::from_slice::<ScanResult>(&value))
        .transpose()?
        .map(|scan| scan.scanned_at))
}

pub fn last_event(path: &Path) -> Result<Option<DateTime<Utc>>, UsageIndexError> {
    if !path.is_file() {
        return Ok(None);
    }
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'usage_hours')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    let value = connection
        .query_row(
            "SELECT last_at FROM usage_hours ORDER BY hour DESC LIMIT 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    parse_timestamp(value)
}

fn parse_timestamp(value: Option<String>) -> Result<Option<DateTime<Utc>>, UsageIndexError> {
    Ok(value
        .map(|value| DateTime::parse_from_rfc3339(&value).map(|date| date.to_utc()))
        .transpose()
        .map_err(CacheError::from)?)
}

pub fn invalidate(cache: &TokenEventCache) -> Result<(), UsageIndexError> {
    prepare(cache)?;
    cache.connection.execute("DELETE FROM usage_snapshot", [])?;
    Ok(())
}

/// Full rebuilds and legacy day replacements run with exclusive collector access.
pub fn publish(
    cache: &TokenEventCache,
    scan: ScanResult,
    changed_days: Option<&BTreeSet<DateTime<Utc>>>,
    cancelled: impl Fn() -> bool,
) -> Result<(), UsageIndexError> {
    let hours = changed_days.map(|days| {
        days.iter()
            .flat_map(|day| (0..24).map(move |n| *day + chrono::Duration::hours(n)))
            .collect()
    });
    publish_partitions(cache, scan, hours.as_ref(), false, cancelled)
}

/// Replace the complete contents of just the claimed UTC hours, including
/// hours that are now empty. A stale claim must never clear newer dirty work.
pub fn publish_hours(
    cache: &TokenEventCache,
    scan: ScanResult,
    hours: &BTreeSet<DateTime<Utc>>,
    cancelled: impl Fn() -> bool,
) -> Result<(), UsageIndexError> {
    publish_partitions(cache, scan, Some(hours), true, cancelled)
}

fn publish_partitions(
    cache: &TokenEventCache,
    mut scan: ScanResult,
    hours: Option<&BTreeSet<DateTime<Utc>>>,
    claimed_only: bool,
    cancelled: impl Fn() -> bool,
) -> Result<(), UsageIndexError> {
    let transaction =
        Transaction::new_unchecked(&cache.connection, TransactionBehavior::Immediate)?;
    let mut old_devices = BTreeMap::new();
    let mut new_devices = BTreeMap::new();
    if let Some(hours) = hours {
        let mut delete =
            transaction.prepare("DELETE FROM usage_hours WHERE hour=?1 RETURNING devices")?;
        let mut clear = transaction
            .prepare("DELETE FROM usage_dirty_hours WHERE hour=?1 AND (claimed=1 OR NOT ?2)")?;
        for hour in hours {
            if cancelled() {
                return Err(UsageIndexError::Cancelled);
            }
            let hour = hour.timestamp();
            if let Some(bytes) = delete
                .query_row([hour], |row| row.get::<_, Vec<u8>>(0))
                .optional()?
            {
                for (id, name) in serde_json::from_slice::<BTreeMap<String, String>>(&bytes)? {
                    old_devices.entry(id).or_insert(name);
                }
            }
            clear.execute(params![hour, claimed_only])?;
        }
    } else {
        transaction.execute("DELETE FROM usage_hours", [])?;
        transaction.execute("DELETE FROM usage_days", [])?;
        transaction.execute("DELETE FROM usage_dirty_hours", [])?;
    }

    let mut events = std::mem::take(&mut scan.events);
    for event in &mut events {
        // These fields are only used during source reconciliation.
        event.id.clear();
        event.raw_file_path.clear();
    }
    {
        let mut insert_hour = transaction
            .prepare_cached("INSERT INTO usage_hours VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)")?;
        for hour in events.chunk_by(|left, right| {
            segment_start(left.timestamp, HOUR) == segment_start(right.timestamp, HOUR)
        }) {
            if cancelled() {
                return Err(UsageIndexError::Cancelled);
            }
            let first = hour[0].timestamp;
            let last = hour[hour.len() - 1].timestamp;
            let start = segment_start(first, HOUR);
            if let Some(hours) = hours
                && !DateTime::from_timestamp(start, 0).is_some_and(|time| hours.contains(&time))
            {
                continue;
            }
            let mut devices = BTreeMap::new();
            for event in hour {
                devices
                    .entry(&event.device_id)
                    .or_insert(&event.device_name);
            }
            for (&id, &name) in &devices {
                new_devices
                    .entry(id.clone())
                    .or_insert_with(|| name.clone());
            }
            let minutes = hour
                .chunk_by(|left, right| {
                    segment_start(left.timestamp, MINUTE) == segment_start(right.timestamp, MINUTE)
                })
                .flat_map(roll_up)
                .collect::<Vec<_>>();
            insert_hour.execute(params![
                start,
                first.to_rfc3339(),
                last.to_rfc3339(),
                serde_json::to_vec(&devices)?,
                serde_json::to_vec(hour)?,
                serde_json::to_vec(&roll_up(hour))?,
                serde_json::to_vec(&minutes)?,
            ])?;
        }
    }
    if let Some(hours) = hours {
        let days: BTreeSet<_> = hours.iter().copied().map(start_of_day).collect();
        let mut rows = transaction.prepare(
            "SELECT rollups FROM usage_hours WHERE hour >= ?1 AND hour < ?2 ORDER BY hour",
        )?;
        let mut insert_day =
            transaction.prepare("INSERT OR REPLACE INTO usage_days VALUES (?1, ?2)")?;
        for day in days {
            if cancelled() {
                return Err(UsageIndexError::Cancelled);
            }
            let day = day.timestamp();
            let mut rollups = Vec::new();
            for row in rows.query_map([day, day + DAY], |row| row.get::<_, Vec<u8>>(0))? {
                rollups.extend(serde_json::from_slice::<Vec<Rollup>>(&row?)?);
            }
            if rollups.is_empty() {
                transaction.execute("DELETE FROM usage_days WHERE day=?1", [day])?;
            } else {
                let daily = roll_up_weighted(rollups.iter().map(|r| (&r.event, r.count)));
                insert_day.execute(params![day, serde_json::to_vec(&daily)?])?;
            }
        }
    } else {
        let mut insert_day =
            transaction.prepare_cached("INSERT INTO usage_days VALUES (?1, ?2)")?;
        for day in events.chunk_by(|left, right| {
            segment_start(left.timestamp, DAY) == segment_start(right.timestamp, DAY)
        }) {
            if cancelled() {
                return Err(UsageIndexError::Cancelled);
            }
            insert_day.execute(params![
                segment_start(day[0].timestamp, DAY),
                serde_json::to_vec(&roll_up(day))?
            ])?;
        }
    }

    // Most updates are appends. In that case the previous device list is still
    // valid and we need not read device maps for the entire history.
    let mut devices = BTreeMap::new();
    if hours.is_some() {
        if old_devices
            .iter()
            .all(|(id, name)| new_devices.get(id) == Some(name))
            && let Some(previous) = published_status(cache)?
            && previous.sync_devices.iter().all(|device| {
                new_devices
                    .get(&device.id)
                    .is_none_or(|name| name == &device.name)
            })
        {
            for device in previous.sync_devices {
                devices.insert(device.id, device.name);
            }
        } else {
            let mut statement =
                transaction.prepare("SELECT devices FROM usage_hours ORDER BY hour")?;
            let rows = statement.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
            for row in rows {
                for (id, name) in serde_json::from_slice::<BTreeMap<String, String>>(&row?)? {
                    devices.entry(id).or_insert(name);
                }
            }
        }
    }
    for (id, name) in new_devices {
        devices.entry(id).or_insert(name);
    }
    for device in scan.sync_devices {
        devices.insert(device.id, device.name);
    }
    scan.sync_devices = devices
        .into_iter()
        .map(|(id, name)| TokenDeviceMetadata::new(id, name))
        .collect();
    transaction.execute(
        "INSERT OR REPLACE INTO usage_snapshot VALUES (1, ?1)",
        [serde_json::to_vec(&scan)?],
    )?;
    if cancelled() {
        return Err(UsageIndexError::Cancelled);
    }
    transaction.commit()?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn read<Tz: TimeZone>(
    path: &Path,
    request: &DashboardRequest,
    settings: &TokenMeterSettings,
    local_device_name: &str,
    now: DateTime<Utc>,
    timezone: &Tz,
    first_weekday: Weekday,
) -> Result<Option<DashboardSnapshot>, UsageIndexError>
where
    Tz::Offset: Copy,
{
    if !path.is_file() {
        return Ok(None);
    }
    let mut connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(Duration::from_millis(100))?;
    let transaction = connection.transaction()?;
    let exists: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'usage_snapshot')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    let metadata = transaction
        .query_row(
            "SELECT metadata FROM usage_snapshot WHERE id = 1",
            [],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .optional()?;
    let Some(metadata) = metadata else {
        return Ok(None);
    };
    let scan: ScanResult = serde_json::from_slice(&metadata)?;

    let time_bound = |sql: &str| -> Result<Option<DateTime<Utc>>, UsageIndexError> {
        let value = transaction
            .query_row(sql, [], |row| row.get::<_, String>(0))
            .optional()?;
        parse_timestamp(value)
    };
    let earliest = time_bound("SELECT first_at FROM usage_hours ORDER BY hour LIMIT 1")?;
    let latest = time_bound("SELECT last_at FROM usage_hours ORDER BY hour DESC LIMIT 1")?;
    let range = dashboard::parse_range(&request.range)?;
    let interval = range.interval(now, timezone, earliest, latest);
    let previous = range.previous_interval(now, timezone, earliest, latest);
    let bucket = dashboard::display_bucket(
        dashboard::parse_bucket(&request.bucket, range)?,
        interval,
        timezone,
        first_weekday,
    );
    let mut records = Vec::new();
    if earliest.is_some() {
        let mut days = transaction
            .prepare("SELECT day FROM usage_days WHERE day BETWEEN ?1 AND ?2 ORDER BY day")?;
        let mut daily_rollups =
            transaction.prepare("SELECT rollups FROM usage_days WHERE day = ?1")?;
        let mut hours = transaction
            .prepare("SELECT hour FROM usage_hours WHERE hour BETWEEN ?1 AND ?2 ORDER BY hour")?;
        let mut hour_records = transaction.prepare(
            "SELECT CASE ?2 WHEN 1 THEN rollups WHEN 2 THEN minutes ELSE events END FROM usage_hours WHERE hour = ?1",
        )?;
        let inside_current = |start, end| {
            range == TimeRangePreset::All || (start >= interval.start && end <= interval.end)
        };
        let can_roll_up = |start, end| {
            (start >= previous.start && end <= previous.end)
                || (inside_current(start, end)
                    && bucket.start(start, timezone, first_weekday)
                        == bucket.start(
                            end - chrono::Duration::nanoseconds(1),
                            timezone,
                            first_weekday,
                        ))
        };
        let rows = days.query_map(
            [
                segment_start(previous.start, DAY),
                segment_start(interval.end, DAY),
            ],
            |row| row.get::<_, i64>(0),
        )?;
        for row in rows {
            let day = row?;
            let (Some(start), Some(end)) = (
                DateTime::from_timestamp(day, 0),
                DateTime::from_timestamp(day + DAY, 0),
            ) else {
                continue;
            };
            if can_roll_up(start, end) {
                let bytes = daily_rollups.query_row([day], |row| row.get::<_, Vec<u8>>(0))?;
                records.extend(serde_json::from_slice::<Vec<Rollup>>(&bytes)?);
                continue;
            }
            let bounds = [
                day.max(segment_start(previous.start, HOUR)),
                (day + DAY - HOUR).min(segment_start(interval.end, HOUR)),
            ];
            let hour_rows = hours.query_map(bounds, |row| row.get::<_, i64>(0))?;
            for hour in hour_rows {
                let hour = hour?;
                let (Some(start), Some(end)) = (
                    DateTime::from_timestamp(hour, 0),
                    DateTime::from_timestamp(hour + HOUR, 0),
                ) else {
                    continue;
                };
                let offset = start.with_timezone(timezone).offset().fix();
                let mode = if can_roll_up(start, end) {
                    1
                } else if inside_current(start, end)
                    && offset.local_minus_utc() % 60 == 0
                    && offset
                        == (end - chrono::Duration::nanoseconds(1))
                            .with_timezone(timezone)
                            .offset()
                            .fix()
                {
                    2
                } else {
                    0
                };
                let bytes = hour_records.query_row([hour, mode], |row| row.get::<_, Vec<u8>>(0))?;
                if mode == 0 {
                    records.extend(
                        serde_json::from_slice::<Vec<TokenEvent>>(&bytes)?
                            .into_iter()
                            .map(|event| Rollup { event, count: 1 }),
                    );
                } else {
                    records.extend(serde_json::from_slice::<Vec<Rollup>>(&bytes)?);
                }
            }
        }
    }
    let weights: Vec<_> = records
        .iter()
        .map(|value| (&value.event, value.count))
        .collect();
    let mut devices = dashboard::device_options(&scan, settings, local_device_name);
    dashboard::compose_usage(
        request,
        &scan,
        settings,
        None,
        now,
        timezone,
        first_weekday,
        earliest,
        latest,
        &weights,
        &mut devices,
    )
    .map(|mut value| {
        value.generated_at = scan.scanned_at;
        Some(value)
    })
    .map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, FixedOffset};

    use super::*;
    use crate::{
        dashboard::DashboardFilters,
        models::{TokenSource, TokenUsage},
    };

    #[test]
    fn migrates_pending_days_once_and_retries_hours_modified_during_publication() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("usage.sqlite");
        let cache = TokenEventCache::open_or_create(&path).unwrap();
        cache
            .connection
            .execute_batch(
                "CREATE TABLE usage_dirty_days (day INTEGER PRIMARY KEY);
             CREATE TRIGGER usage_dirty_insert AFTER INSERT ON event_records BEGIN
               INSERT OR IGNORE INTO usage_dirty_days VALUES (0);
             END;
             INSERT INTO usage_dirty_days VALUES (86400);",
            )
            .unwrap();
        prepare(&cache).unwrap();
        let dt = |t| DateTime::from_timestamp(t, 0).unwrap();
        let migrated = dirty_hours(&cache).unwrap();
        assert_eq!(migrated, (0..24).map(|i| dt(DAY + i * HOUR)).collect());
        publish_hours(&cache, ScanResult::default(), &migrated, || false).unwrap();
        prepare(&cache).unwrap();
        assert!(dirty_hours(&cache).unwrap().is_empty());

        let other = TokenEventCache::open_or_create(&path).unwrap();
        other.connection.execute_batch(
            "INSERT INTO event_records VALUES ('local_log','path','mac','id',-0.25,'codex',2,X'00');"
        ).unwrap();
        let claimed = dirty_hours(&cache).unwrap();
        assert_eq!(claimed, BTreeSet::from([dt(-HOUR)]));
        other
            .connection
            .execute("UPDATE event_records SET timestamp=3601", [])
            .unwrap();
        publish_hours(&cache, ScanResult::default(), &claimed, || false).unwrap();
        let pending = dirty_hours(&cache).unwrap();
        assert_eq!(pending, BTreeSet::from([dt(-HOUR), dt(HOUR)]));
        assert!(matches!(
            publish_hours(&cache, ScanResult::default(), &pending, || true),
            Err(UsageIndexError::Cancelled)
        ));
        assert_eq!(dirty_hours(&cache).unwrap(), pending);
        publish_hours(&cache, ScanResult::default(), &pending, || false).unwrap();
        assert!(dirty_hours(&cache).unwrap().is_empty());

        // Exporting an identical local event cannot change the visible usage.
        other.connection.execute_batch(
            "INSERT INTO event_records VALUES ('sync_ledger','a','mac','id',3601,'codex',1,X'00');
             INSERT INTO event_records VALUES ('sync_ledger','b','mac','id',7202,'codex',1,X'00');"
        ).unwrap();
        assert!(dirty_hours(&cache).unwrap().is_empty());
        other
            .connection
            .execute("DELETE FROM event_records WHERE origin_path='path'", [])
            .unwrap();
        let siblings = BTreeSet::from([dt(HOUR), dt(2 * HOUR)]);
        assert_eq!(dirty_hours(&cache).unwrap(), siblings);
        publish_hours(&cache, ScanResult::default(), &siblings, || false).unwrap();
        other
            .connection
            .execute("DELETE FROM event_records WHERE origin_path='a'", [])
            .unwrap();
        assert_eq!(dirty_hours(&cache).unwrap(), siblings);

        // SQLite REPLACE fires the delete trigger for the old timestamp.
        other
            .connection
            .execute_batch(
                "INSERT OR REPLACE INTO event_records VALUES
             ('sync_ledger','b','mac','id',10803,'codex',1,X'00');",
            )
            .unwrap();
        publish_hours(&cache, ScanResult::default(), &siblings, || false).unwrap();
        assert_eq!(
            dirty_hours(&cache).unwrap(),
            BTreeSet::from([dt(2 * HOUR), dt(3 * HOUR)])
        );
    }

    #[test]
    fn hourly_publish_preserves_other_hours_and_weighted_daily_totals() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("usage.sqlite");
        let cache = TokenEventCache::open_or_create(&path).unwrap();
        prepare(&cache).unwrap();
        let dt = |t| DateTime::from_timestamp(t, 0).unwrap();
        let event = |seconds: i64, device: &str, total| {
            TokenEvent::new(
                seconds.to_string(),
                TokenSource::Codex,
                dt(seconds),
                device,
                device,
                "project",
                "session",
                "model",
                TokenUsage::new(total, 0, 0, 0, 0, 0, None),
                "path",
            )
        };
        let first = ScanResult {
            events: vec![
                event(5, "a", 10),
                event(6, "a", 20),
                event(HOUR + 7, "a", 30),
                event(2 * HOUR + 8, "b", 40),
                event(DAY + 9, "c", 50),
            ],
            ..ScanResult::default()
        };
        publish(&cache, first, None, || false).unwrap();
        cache
            .connection
            .execute_batch(
                "CREATE TRIGGER untouched BEFORE DELETE ON usage_hours WHEN OLD.hour IN (0, 7200)
             BEGIN SELECT RAISE(ABORT, 'unexpected rewrite'); END;",
            )
            .unwrap();
        let changes = ScanResult {
            events: vec![event(HOUR + 7, "a", 41), event(HOUR + 8, "a", 42)],
            ..ScanResult::default()
        };
        publish_hours(
            &cache,
            changes,
            &BTreeSet::from([dt(HOUR), dt(DAY)]),
            || false,
        )
        .unwrap();
        let bytes: Vec<u8> = cache
            .connection
            .query_row("SELECT rollups FROM usage_days WHERE day=0", [], |row| {
                row.get(0)
            })
            .unwrap();
        let daily: Vec<Rollup> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(daily.len(), 2);
        assert_eq!(daily[0].count, 4);
        assert_eq!(daily[0].event.usage.total, 113);
        assert_eq!(daily[0].event.timestamp, dt(HOUR + 8));
        assert_eq!(daily[1].count, 1);
        assert_eq!(daily[1].event.usage.total, 40);
        assert_eq!(
            cache
                .connection
                .query_row("SELECT count(*) FROM usage_days", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            published_status(&cache).unwrap().unwrap().sync_devices,
            vec![
                TokenDeviceMetadata::new("a", "a"),
                TokenDeviceMetadata::new("b", "b")
            ]
        );
    }

    #[test]
    fn dashboard_read_recovers_after_database_lock_is_released() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("usage.sqlite");
        let settings = TokenMeterSettings::load_or_import(
            &directory.path().join("settings.json"),
            None,
            "mac",
        )
        .unwrap();
        let cache = TokenEventCache::open_or_create(&path).unwrap();
        prepare(&cache).unwrap();
        let snapshot = ScanResult::default();
        publish(&cache, snapshot.clone(), None, || false).unwrap();
        drop(cache);

        let mut writer = Connection::open(&path).unwrap();
        writer
            .pragma_update(None, "journal_mode", "DELETE")
            .unwrap();
        let locked = writer
            .transaction_with_behavior(TransactionBehavior::Exclusive)
            .unwrap();
        let request = DashboardRequest {
            source: TokenSource::All,
            range: "8h".into(),
            bucket: "auto".into(),
            filters: DashboardFilters::default(),
        };
        let read_dashboard = || {
            read(
                &path,
                &request,
                &settings,
                "Mac",
                snapshot.scanned_at,
                &Utc,
                Weekday::Mon,
            )
        };
        assert!(read_dashboard().unwrap_err().is_database_busy());
        locked.rollback().unwrap();
        assert!(read_dashboard().unwrap().is_some());
    }

    #[test]
    fn bucket_groups_follow_source_and_device_filters_on_the_wire() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("usage.sqlite");
        let settings = TokenMeterSettings::load_or_import(
            &directory.path().join("settings.json"),
            None,
            "mac",
        )
        .unwrap();
        let cache = TokenEventCache::open_or_create(&path).unwrap();
        prepare(&cache).unwrap();
        let now = Utc.with_ymd_and_hms(2026, 12, 16, 12, 0, 0).unwrap();
        let ts = now - Duration::minutes(5);
        let scan = ScanResult {
            events: [
                ("a", "mac", TokenSource::Codex, 9_007_199_254_740_993i64),
                ("b", "mac", TokenSource::Claude, 20),
                ("c", "pc", TokenSource::Codex, 30),
                ("d", "mac", TokenSource::Antigravity, 40),
            ]
            .into_iter()
            .map(|(id, device, source, total)| {
                TokenEvent::new(
                    id,
                    source,
                    ts,
                    device,
                    device,
                    "project",
                    id,
                    "model",
                    TokenUsage::new(total, 0, 0, 0, 0, 0, None),
                    "fixture",
                )
            })
            .collect(),
            ..ScanResult::default()
        };
        publish(&cache, scan, None, || false).unwrap();
        for (source, device, expected_devices, expected_sources) in [
            (
                TokenSource::All,
                None,
                serde_json::json!({"mac":"9007199254741053","pc":"30"}),
                serde_json::json!({"codex":"9007199254741023","claude":"20","antigravity":"40"}),
            ),
            (
                TokenSource::Codex,
                None,
                serde_json::json!({"mac":"9007199254740993","pc":"30"}),
                serde_json::json!({"codex":"9007199254741023"}),
            ),
            (
                TokenSource::All,
                Some("mac"),
                serde_json::json!({"mac":"9007199254741053"}),
                serde_json::json!({"codex":"9007199254740993","claude":"20","antigravity":"40"}),
            ),
            (
                TokenSource::Antigravity,
                Some("mac"),
                serde_json::json!({"mac":"40"}),
                serde_json::json!({"antigravity":"40"}),
            ),
            (
                TokenSource::Antigravity,
                Some("pc"),
                serde_json::json!({}),
                serde_json::json!({}),
            ),
        ] {
            let request = DashboardRequest {
                source,
                range: "8h".into(),
                bucket: "10m".into(),
                filters: DashboardFilters {
                    device: device.map(str::to_owned),
                    ..DashboardFilters::default()
                },
            };
            let result = read(&path, &request, &settings, "Mac", now, &Utc, Weekday::Mon)
                .unwrap()
                .unwrap();
            assert_eq!(result.filter_options.devices.len(), 2);
            let dto = crate::dashboard::DashboardSnapshotDto::from(result);
            let json = serde_json::to_value(dto).unwrap();
            let mut nonempty = 0;
            for bucket in json["buckets"].as_array().unwrap() {
                let devices = bucket["deviceTotals"].as_object().unwrap();
                let sources = bucket["sourceUsage"].as_object().unwrap();
                if devices.is_empty() && sources.is_empty() {
                    assert_eq!(bucket["usage"]["total"], "0");
                    continue;
                }
                nonempty += 1;
                assert_eq!(bucket["deviceTotals"], expected_devices);
                let sources = serde_json::Value::Object(
                    sources
                        .iter()
                        .map(|(source, usage)| (source.clone(), usage["total"].clone()))
                        .collect(),
                );
                assert_eq!(sources, expected_sources);
                let sum = devices
                    .values()
                    .map(|total| total.as_str().unwrap().parse::<i64>().unwrap())
                    .sum::<i64>();
                assert_eq!(bucket["usage"]["total"], sum.to_string());
                assert_eq!(json["total"]["total"], sum.to_string());
            }
            assert_eq!(
                nonempty,
                usize::from(!expected_devices.as_object().unwrap().is_empty())
            );
        }
    }

    #[test]
    fn minute_hour_and_day_rollups_match_event_totals_and_preserve_exact_edges() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("usage.sqlite");
        let settings = TokenMeterSettings::load_or_import(
            &directory.path().join("settings.json"),
            None,
            "local",
        )
        .unwrap();
        let cache = TokenEventCache::open_or_create(&path).unwrap();
        prepare(&cache).unwrap();
        let now = Utc.with_ymd_and_hms(2026, 12, 15, 12, 18, 39).unwrap();
        let scan = ScanResult {
            events: (0..12_000)
                .map(|index| {
                    let stamp = now - Duration::seconds((12_000 - index) * 121);
                    TokenEvent::new(
                        index.to_string(),
                        if index % 2 == 0 {
                            TokenSource::Codex
                        } else {
                            TokenSource::Claude
                        },
                        stamp,
                        if index % 3 == 0 { "local" } else { "remote" },
                        "Device",
                        format!("/project/{}", index % 5),
                        format!("session-{}", index % 11),
                        format!("model-{}", index % 3),
                        TokenUsage::new(index + 1, 0, 0, 0, 0, 0, None),
                        "fixture",
                    )
                })
                .collect(),
            scanned_at: now,
            ..ScanResult::default()
        };
        publish(&cache, scan.clone(), None, || false).unwrap();

        for (range, bucket, offset) in [
            ("30m", "1m", 9 * 3600),
            ("24h", "10m", 9 * 3600),
            ("Today", "1h", 5 * 3600 + 30 * 60),
            ("7d", "1h", 5 * 3600 + 30 * 60),
            ("30d", "1d", -4 * 3600),
            ("All", "1mo", 9 * 3600),
        ] {
            for device in [None, Some("remote".to_owned())] {
                let request = DashboardRequest {
                    source: TokenSource::All,
                    range: range.into(),
                    bucket: bucket.into(),
                    filters: DashboardFilters {
                        device,
                        ..DashboardFilters::default()
                    },
                };
                let timezone = FixedOffset::east_opt(offset).unwrap();
                let actual = read(
                    &path,
                    &request,
                    &settings,
                    "Device",
                    now,
                    &timezone,
                    Weekday::Mon,
                )
                .unwrap()
                .unwrap();
                let expected = dashboard::compose_dashboard(
                    &request,
                    &scan,
                    &settings,
                    "Device",
                    None,
                    now,
                    &timezone,
                    Weekday::Mon,
                )
                .unwrap();
                assert_eq!(actual, expected, "{range} / {bucket} / {offset}");
            }
        }

        let request = DashboardRequest {
            source: TokenSource::All,
            range: "All".into(),
            bucket: "auto".into(),
            filters: DashboardFilters::default(),
        };
        let cutoff = start_of_day(now);
        let changed_days = BTreeSet::from([cutoff]);
        let mut shortened = scan.clone();
        shortened.events.retain(|event| event.timestamp < cutoff);
        assert!(matches!(
            publish(&cache, ScanResult::default(), Some(&changed_days), || true),
            Err(UsageIndexError::Cancelled)
        ));
        let still_published = read(
            &path,
            &request,
            &settings,
            "Device",
            now,
            &Utc,
            Weekday::Mon,
        )
        .unwrap()
        .unwrap();
        assert_eq!(still_published.event_count, scan.events.len());
        publish(
            &cache,
            ScanResult {
                scanned_at: now,
                ..ScanResult::default()
            },
            Some(&changed_days),
            || false,
        )
        .unwrap();
        let after = read(
            &path,
            &request,
            &settings,
            "Device",
            now,
            &Utc,
            Weekday::Mon,
        )
        .unwrap()
        .unwrap();
        assert_eq!(after.event_count, shortened.events.len());
    }
}
