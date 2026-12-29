//! Durable local export queue. A slow upload must not consume events that arrived
//! during that upload, or require the next scan to read a day's worth of sessions.
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

use crate::{
    cache::{CacheError, TokenEventCache},
    models::TokenEvent,
};

/// All operations that change the configured folder are serialized with sync.
/// Resolving a cloud path belongs to the sync worker, never the local scan.
pub fn configure(
    cache: &TokenEventCache,
    folder: Option<&str>,
    upgrade_since: Option<DateTime<Utc>>,
) -> Result<(), CacheError> {
    let db = &cache.connection;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS usage_export_target (
            id INTEGER PRIMARY KEY CHECK(id = 1), folder TEXT NOT NULL,
            canonical TEXT, initial_from INTEGER
        );
        CREATE TABLE IF NOT EXISTS usage_export_queue (
            seq INTEGER PRIMARY KEY AUTOINCREMENT, device TEXT NOT NULL, event TEXT NOT NULL,
            UNIQUE(device, event)
        );
        CREATE TRIGGER IF NOT EXISTS usage_export_insert AFTER INSERT ON event_records
        WHEN NEW.origin_kind IN ('local_log', 'hermes_database')
             AND EXISTS (SELECT 1 FROM usage_export_target)
        BEGIN
            INSERT OR REPLACE INTO usage_export_queue(device, event)
            VALUES (NEW.device_id, NEW.event_id);
        END;",
    )?;
    let current: Option<String> = db
        .query_row("SELECT folder FROM usage_export_target", [], |row| {
            row.get(0)
        })
        .optional()?;
    if current.as_deref() == folder {
        return Ok(());
    }
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    tx.execute("DELETE FROM usage_export_queue", [])?;
    tx.execute("DELETE FROM usage_export_target", [])?;
    if let Some(folder) = folder {
        // An existing installation already exported older events. On first use
        // of a different folder, offer all local history to the ledger writer.
        let since = upgrade_since
            .filter(|_| current.is_none())
            .map_or(i64::MIN, |t| t.timestamp());
        tx.execute(
            "INSERT INTO usage_export_target(id, folder, initial_from) VALUES(1, ?1, ?2)",
            params![folder, since],
        )?;
    }
    tx.commit()?;
    Ok(())
}

pub fn cached_root(cache: &TokenEventCache, folder: &str) -> Result<PathBuf, CacheError> {
    let canonical: Option<String> = cache
        .connection
        .query_row(
            "SELECT canonical FROM usage_export_target WHERE folder = ?1",
            [folder],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    Ok(canonical.map_or_else(|| PathBuf::from(folder), PathBuf::from))
}

/// Used only for an unpublished/cold dashboard. Never probe the configured
/// folder on the local path, including when the provider is offline.
pub fn cached_events(cache: &TokenEventCache, folder: &str) -> Result<Vec<TokenEvent>, CacheError> {
    let paths = cache.cached_sync_paths(&cached_root(cache, folder)?)?;
    cache.sync_events(&paths, None)
}

/// A configured path can be spelled differently from the verified ledger
/// paths in origin_files (e.g. /var and /private/var on macOS).
pub fn remember_root(
    cache: &TokenEventCache,
    folder: &str,
    canonical: &Path,
) -> Result<(), CacheError> {
    if cached_root(cache, folder)? == canonical {
        return Ok(());
    }
    let tx = Transaction::new_unchecked(&cache.connection, TransactionBehavior::Immediate)?;
    tx.execute(
        "UPDATE usage_export_target SET canonical = ?1 WHERE folder = ?2",
        params![canonical.to_string_lossy(), folder],
    )?;
    // Re-enabling an existing cache can expose remote-only hours even if the
    // ledger is unchanged. Revisit only the newly included origins once.
    for path in cache.cached_sync_paths(canonical)? {
        tx.execute(
            "INSERT OR IGNORE INTO usage_dirty_hours(hour)
             SELECT DISTINCT CAST(timestamp / 3600 AS INTEGER) * 3600
                 - CASE WHEN timestamp < CAST(timestamp / 3600 AS INTEGER) * 3600 THEN 3600 ELSE 0 END
             FROM event_records WHERE origin_kind='sync_ledger' AND origin_path=?1
             ON CONFLICT(hour) DO UPDATE SET claimed=0", [path]
        )?;
    }
    tx.commit()?;
    Ok(())
}

pub struct ExportBatch {
    pub events: Vec<TokenEvent>,
    through: i64,
}

pub fn pending(cache: &TokenEventCache, full: bool) -> Result<ExportBatch, CacheError> {
    let (through, initial): (i64, Option<i64>) = cache.connection.query_row(
        "SELECT COALESCE((SELECT MAX(seq) FROM usage_export_queue), 0), initial_from
         FROM usage_export_target WHERE id = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let events = if full || initial == Some(i64::MIN) {
        cache.events(None)?
    } else {
        // Start with the small queue. Indexing the other way around would visit
        // every historical local event even when there were no changes.
        let mut queued = cache.connection.prepare(
            "SELECT e.event_json FROM usage_export_queue q
             CROSS JOIN event_records e INDEXED BY idx_event_records_identity
             WHERE q.seq <= ?1 AND e.device_id = q.device AND e.event_id = q.event
             AND e.origin_kind IN ('local_log','hermes_database')",
        )?;
        let mut by_key = std::collections::HashMap::new();
        if let Some(since) = initial {
            for event in cache.events(DateTime::from_timestamp(since, 0))? {
                by_key.insert((event.device_id.clone(), event.id.clone()), event);
            }
        }
        for row in queued.query_map([through], |row| row.get::<_, Vec<u8>>(0))? {
            let event: TokenEvent = serde_json::from_slice(&row?)?;
            by_key.insert((event.device_id.clone(), event.id.clone()), event);
        }
        by_key.into_values().collect()
    };
    Ok(ExportBatch { events, through })
}

impl ExportBatch {
    /// Only acknowledge a completed export. A retry after a crash is safe because
    /// ledger records are idempotent by device and event.
    pub fn acknowledge(self, cache: &TokenEventCache) -> Result<(), CacheError> {
        let tx = Transaction::new_unchecked(&cache.connection, TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM usage_export_queue WHERE seq <= ?1",
            [self.through],
        )?;
        tx.execute(
            "UPDATE usage_export_target SET initial_from = NULL WHERE id = 1 AND initial_from IS NOT NULL",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cache::FileSnapshot,
        models::{TokenSource, TokenUsage},
    };

    #[test]
    fn pending_survives_retries_and_only_acknowledges_the_captured_batch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.sqlite");
        let db = TokenEventCache::open_or_create(&path).unwrap();
        let add = |key: &str, input| {
            let file = FileSnapshot {
                path: key.into(),
                source: Some(TokenSource::Codex),
                size: input,
                modified_at: 0.0,
                device_id: Some("mac".into()),
            };
            let event = TokenEvent::new(
                key,
                TokenSource::Codex,
                DateTime::UNIX_EPOCH,
                "mac",
                "Mac",
                "/test",
                key,
                "model",
                TokenUsage::new(input, 0, 0, 0, 0, 0, None),
                key,
            );
            db.replace_local_events(&file, &[event], false).unwrap();
        };
        add("history", 2);
        configure(&db, Some("/sync"), None).unwrap();
        let initial = pending(&db, false).unwrap();
        assert_eq!(initial.events.len(), 1);
        add("a", 3);
        initial.acknowledge(&db).unwrap();
        let active = pending(&db, false).unwrap();
        assert_eq!(active.events.len(), 1);
        assert_eq!(active.events[0].id, "a");
        add("b", 4);
        add("a", 5);
        active.acknowledge(&db).unwrap();
        let reopened = TokenEventCache::open_or_create(&path).unwrap();
        for _ in 0..2 {
            let retry = pending(&reopened, false).unwrap();
            assert_eq!(retry.events.len(), 2);
            assert_eq!(retry.events.iter().map(|e| e.usage.total).sum::<i64>(), 9);
        }
        pending(&db, false).unwrap().acknowledge(&db).unwrap();
        assert!(pending(&db, false).unwrap().events.is_empty());
        assert_eq!(pending(&db, true).unwrap().events.len(), 3);
        configure(&db, Some("/other"), None).unwrap();
        assert_eq!(pending(&db, false).unwrap().events.len(), 3);
    }
}
