use std::path::Path;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs,
};

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Params, Statement, Transaction, TransactionBehavior,
    params, params_from_iter,
};
use serde_json::Value;
use thiserror::Error;

use crate::{
    CACHE_PARSER_VERSION,
    account::{CodexAccountUsage, WeeklyUsageSample},
    limit_sync::{LimitHistory, LimitSample, LocalAccountStatus},
    models::{TokenDeviceMetadata, TokenEvent, TokenSource, TokenUsage},
    settings::AccountProvider,
    sync::{SyncLedgerRecord, privacy_hash},
    sync_store::merge_local_and_sync,
};

pub const MAX_FIXTURE_MIGRATION_BYTES: u64 = 16 * 1024 * 1024;

const REQUIRED_TABLES: &[(&str, &[ExpectedColumn])] = &[
    (
        "origin_files",
        &[
            ExpectedColumn::required_pk("origin_kind", "TEXT", 1),
            ExpectedColumn::required_pk("origin_path", "TEXT", 2),
            ExpectedColumn::optional("source", "TEXT"),
            ExpectedColumn::required("file_size", "INTEGER"),
            ExpectedColumn::required("modified_at", "REAL"),
            ExpectedColumn::required("parser_version", "INTEGER"),
            ExpectedColumn::optional("device_id", "TEXT"),
            ExpectedColumn::required("parse_error", "INTEGER"),
            ExpectedColumn::required("event_count", "INTEGER"),
            ExpectedColumn::optional("first_event_at", "REAL"),
            ExpectedColumn::optional("last_event_at", "REAL"),
            ExpectedColumn::required("scanned_at", "REAL"),
        ],
    ),
    (
        "event_records",
        &[
            ExpectedColumn::required_pk("origin_kind", "TEXT", 1),
            ExpectedColumn::required_pk("origin_path", "TEXT", 2),
            ExpectedColumn::required_pk("device_id", "TEXT", 3),
            ExpectedColumn::required_pk("event_id", "TEXT", 4),
            ExpectedColumn::required("timestamp", "REAL"),
            ExpectedColumn::required("source", "TEXT"),
            ExpectedColumn::required("priority", "INTEGER"),
            ExpectedColumn::required("event_json", "BLOB"),
        ],
    ),
    (
        "hermes_checkpoints",
        &[
            ExpectedColumn::required_pk("origin_path", "TEXT", 1),
            ExpectedColumn::required_pk("device_id", "TEXT", 2),
            ExpectedColumn::required_pk("session_id", "TEXT", 3),
            ExpectedColumn::required("input_tokens", "INTEGER"),
            ExpectedColumn::required("cache_write_tokens", "INTEGER"),
            ExpectedColumn::required("cache_read_tokens", "INTEGER"),
            ExpectedColumn::required("output_tokens", "INTEGER"),
            ExpectedColumn::required("reasoning_tokens", "INTEGER"),
            ExpectedColumn::required("event_sequence", "INTEGER"),
            ExpectedColumn::required("updated_at", "REAL"),
        ],
    ),
    (
        "weekly_usage_history",
        &[
            ExpectedColumn::required_pk("minute", "INTEGER", 1),
            ExpectedColumn::required("fetched_at", "TEXT"),
            ExpectedColumn::required("used_percent", "INTEGER"),
            ExpectedColumn::required("resets_at", "TEXT"),
        ],
    ),
    (
        "provider_account_status",
        &[
            ExpectedColumn::required_pk("provider", "TEXT", 1),
            ExpectedColumn::required_pk("account_id", "TEXT", 2),
            ExpectedColumn::required("fetched_at", "TEXT"),
            ExpectedColumn::required("payload", "BLOB"),
        ],
    ),
    (
        "provider_limit_history",
        &[
            ExpectedColumn::required_pk("provider", "TEXT", 1),
            ExpectedColumn::required_pk("account_id", "TEXT", 2),
            ExpectedColumn::required_pk("series_key", "TEXT", 3),
            ExpectedColumn::required_pk("minute", "INTEGER", 4),
            ExpectedColumn::required("fetched_at", "TEXT"),
            ExpectedColumn::required("used_percent", "INTEGER"),
            ExpectedColumn::required("resets_at", "TEXT"),
        ],
    ),
];

const WEEKLY_HISTORY_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS weekly_usage_history (
    minute INTEGER NOT NULL PRIMARY KEY,
    fetched_at TEXT NOT NULL,
    used_percent INTEGER NOT NULL CHECK(used_percent BETWEEN 0 AND 100),
    resets_at TEXT NOT NULL
);";

const PROVIDER_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS provider_account_status (
        provider TEXT NOT NULL, account_id TEXT NOT NULL, fetched_at TEXT NOT NULL,
        payload BLOB NOT NULL, PRIMARY KEY (provider, account_id)
    );
    CREATE TABLE IF NOT EXISTS provider_limit_history (
        provider TEXT NOT NULL, account_id TEXT NOT NULL, series_key TEXT NOT NULL,
        minute INTEGER NOT NULL, fetched_at TEXT NOT NULL,
        used_percent INTEGER NOT NULL CHECK(used_percent BETWEEN 0 AND 100),
        resets_at TEXT NOT NULL, PRIMARY KEY (provider, account_id, series_key, minute)
    );
    CREATE INDEX IF NOT EXISTS idx_provider_limit_minute ON provider_limit_history(minute);";

const ACCOUNT_STATUS_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS account_status (
    id INTEGER PRIMARY KEY CHECK (id = 1), usage BLOB NOT NULL
);";

const REQUIRED_INDEXES: &[&str] = &[
    "idx_origin_files_rebuild",
    "idx_event_records_origin",
    "idx_event_records_origin_time",
    "idx_event_records_timestamp",
    "idx_event_records_source_status",
    "idx_event_records_identity",
    "idx_provider_limit_minute",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OriginKind {
    LocalLog,
    HermesDatabase,
    SyncLedger,
}

impl OriginKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LocalLog => "local_log",
            Self::HermesDatabase => "hermes_database",
            Self::SyncLedger => "sync_ledger",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CachedEventRecord {
    pub origin_kind: String,
    pub origin_path: String,
    pub device_id: String,
    pub event_id: String,
    pub timestamp: f64,
    pub source: String,
    pub priority: i64,
    pub event_json: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OriginFile {
    pub origin_kind: String,
    pub origin_path: String,
    pub source: Option<String>,
    pub file_size: i64,
    pub modified_at: f64,
    pub parser_version: i64,
    pub device_id: Option<String>,
    pub parse_error: bool,
    pub event_count: i64,
    pub first_event_at: Option<f64>,
    pub last_event_at: Option<f64>,
    pub scanned_at: f64,
}

impl CachedEventRecord {
    pub fn event_value(&self) -> Result<Value, CacheError> {
        Ok(serde_json::from_slice(&self.event_json)?)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct HermesCheckpoint {
    pub origin_path: String,
    pub device_id: String,
    pub session_id: String,
    pub input_tokens: i64,
    pub cache_write_tokens: i64,
    pub cache_read_tokens: i64,
    pub output_tokens: i64,
    pub reasoning_tokens: i64,
    pub event_sequence: i64,
    pub updated_at: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FileSnapshot {
    pub path: String,
    pub source: Option<TokenSource>,
    pub size: i64,
    pub modified_at: f64,
    pub device_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum CachedFile {
    Events(Vec<TokenEvent>),
    ParseError,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IncrementalAppendBase {
    pub size: i64,
    pub modified_at: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HermesCheckpointUpdate {
    pub session_id: String,
    pub usage: TokenUsage,
    pub sequence: i64,
    pub event: Option<TokenEvent>,
}

pub struct TokenEventCache {
    pub(crate) connection: Connection,
}

impl TokenEventCache {
    pub fn open_or_create(path: &Path) -> Result<Self, CacheError> {
        initialize_database(path, create_schema)?;
        Self::validate_file_without_writing(path)?;
        let mut connection = open_database(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        connection.pragma_update(None, "recursive_triggers", true)?;
        if schema_state(&connection)? != SchemaState::Current
            || !has_all_required_indexes(&connection)?
        {
            migrate_known_schema(&mut connection)?;
        }
        validate_schema(&connection)?;
        Ok(Self { connection })
    }

    pub fn validate_file_without_writing(path: &Path) -> Result<(), CacheError> {
        let connection = open_database(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        schema_state(&connection).map(|_| ())
    }

    pub fn events_for_origin(
        &self,
        origin_kind: OriginKind,
        origin_path: &str,
    ) -> Result<Vec<CachedEventRecord>, CacheError> {
        let mut statement = self.connection.prepare(
            "SELECT origin_kind, origin_path, device_id, event_id, timestamp, source, priority, event_json
             FROM event_records
             WHERE origin_kind = ?1 AND origin_path = ?2
             ORDER BY timestamp ASC, event_id ASC",
        )?;
        let rows = statement.query_map(params![origin_kind.as_str(), origin_path], |row| {
            Ok(CachedEventRecord {
                origin_kind: row.get(0)?,
                origin_path: row.get(1)?,
                device_id: row.get(2)?,
                event_id: row.get(3)?,
                timestamp: row.get(4)?,
                source: row.get(5)?,
                priority: row.get(6)?,
                event_json: row.get(7)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn origin_file(
        &self,
        origin_kind: OriginKind,
        origin_path: &str,
    ) -> Result<Option<OriginFile>, CacheError> {
        Ok(self
            .connection
            .query_row(
                "SELECT origin_kind, origin_path, source, file_size, modified_at, parser_version,
                        device_id, parse_error, event_count, first_event_at, last_event_at, scanned_at
                 FROM origin_files WHERE origin_kind = ?1 AND origin_path = ?2",
                params![origin_kind.as_str(), origin_path],
                |row| {
                    Ok(OriginFile {
                        origin_kind: row.get(0)?,
                        origin_path: row.get(1)?,
                        source: row.get(2)?,
                        file_size: row.get(3)?,
                        modified_at: row.get(4)?,
                        parser_version: row.get(5)?,
                        device_id: row.get(6)?,
                        parse_error: row.get::<_, i64>(7)? != 0,
                        event_count: row.get(8)?,
                        first_event_at: row.get(9)?,
                        last_event_at: row.get(10)?,
                        scanned_at: row.get(11)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn upsert_origin_file(&self, origin: &OriginFile) -> Result<(), CacheError> {
        if origin.parser_version != CACHE_PARSER_VERSION {
            return Err(CacheError::UnsupportedParserVersion(origin.parser_version));
        }
        self.connection.execute(
            "INSERT OR REPLACE INTO origin_files (
                origin_kind, origin_path, source, file_size, modified_at, parser_version,
                device_id, parse_error, event_count, first_event_at, last_event_at, scanned_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                origin.origin_kind,
                origin.origin_path,
                origin.source,
                origin.file_size,
                origin.modified_at,
                origin.parser_version,
                origin.device_id,
                origin.parse_error,
                origin.event_count,
                origin.first_event_at,
                origin.last_event_at,
                origin.scanned_at,
            ],
        )?;
        Ok(())
    }

    pub fn local_log_paths_requiring_rebuild(&self) -> Result<Vec<String>, CacheError> {
        let mut statement = self.connection.prepare(
            "SELECT origin_path FROM origin_files
             WHERE origin_kind = 'local_log' AND parser_version != ?1
             ORDER BY origin_path",
        )?;
        let rows = statement.query_map([CACHE_PARSER_VERSION], |row| row.get(0))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn cached_file(&self, snapshot: &FileSnapshot) -> Result<Option<CachedFile>, CacheError> {
        let Some(origin) = self.current_local_origin(snapshot)? else {
            return Ok(None);
        };
        if origin.parse_error {
            return Ok(Some(CachedFile::ParseError));
        }
        Ok(Some(CachedFile::Events(self.events_for_origin_decoded(
            OriginKind::LocalLog,
            &snapshot.path,
        )?)))
    }

    pub fn has_current_local_events(&self, snapshot: &FileSnapshot) -> Result<bool, CacheError> {
        Ok(self
            .current_local_origin(snapshot)?
            .is_some_and(|origin| !origin.parse_error))
    }

    pub fn incremental_append_base(
        &self,
        snapshot: &FileSnapshot,
    ) -> Result<Option<IncrementalAppendBase>, CacheError> {
        let Some(origin) = self.origin_file(OriginKind::LocalLog, &snapshot.path)? else {
            return Ok(None);
        };
        Ok((origin.parser_version == CACHE_PARSER_VERSION
            && origin.device_id == snapshot.device_id
            && origin.source.as_deref().and_then(parse_source) == snapshot.source
            && !origin.parse_error
            && origin.file_size > 0
            && snapshot.modified_at + 0.000_001 >= origin.modified_at
            && snapshot.size > origin.file_size)
            .then_some(IncrementalAppendBase {
                size: origin.file_size,
                modified_at: origin.modified_at,
            }))
    }

    pub fn replace_local_events(
        &self,
        snapshot: &FileSnapshot,
        events: &[TokenEvent],
        parse_error: bool,
    ) -> Result<(), CacheError> {
        self.replace_events(OriginKind::LocalLog, snapshot, events, parse_error)
    }

    pub fn replace_sync_events(
        &self,
        snapshot: &FileSnapshot,
        events: &[TokenEvent],
    ) -> Result<(), CacheError> {
        // A cloud provider can replace the file without changing any events.
        // Diff a single sequential read against borrowed keys, before taking
        // the SQLite writer lock. Preserve the input order for new rows.
        let origin = self.origin_file(OriginKind::SyncLedger, &snapshot.path)?;
        // Previously invalid origins were excluded by cached_sync_paths. Their
        // rows must become visible to the index when successfully revalidated.
        let was_visible = origin
            .as_ref()
            .is_some_and(|file| file.parser_version == CACHE_PARSER_VERSION && !file.parse_error);
        let mut pending: HashMap<_, _> = events
            .iter()
            .enumerate()
            .map(|(i, e)| ((e.device_id.as_str(), e.id.as_str()), i))
            .collect();
        let event_count = pending.len() as i64;
        let mut removed = Vec::new();
        {
            let mut statement = self.connection.prepare(
                "SELECT rowid, device_id, event_id, timestamp, source, priority, event_json
                 FROM event_records INDEXED BY idx_event_records_origin
                 WHERE origin_kind = 'sync_ledger' AND origin_path = ?1",
            )?;
            let mut rows = statement.query([&snapshot.path])?;
            let mut json = Vec::new();
            while let Some(row) = rows.next()? {
                let key = (
                    row.get_ref(1)?.as_str().map_err(rusqlite::Error::from)?,
                    row.get_ref(2)?.as_str().map_err(rusqlite::Error::from)?,
                );
                let Some(&index) = pending.get(&key) else {
                    removed.push(row.get::<_, i64>(0)?);
                    continue;
                };
                if !was_visible {
                    continue;
                }
                let event = &events[index];
                json.clear();
                serde_json::to_writer(&mut json, event)?;
                if row.get::<_, f64>(3)? == unix_timestamp(event.timestamp)
                    && row.get_ref(4)?
                        == rusqlite::types::ValueRef::Text(source_name(event.source).as_bytes())
                    && row.get::<_, i64>(5)? == 1
                    && row.get_ref(6)? == rusqlite::types::ValueRef::Blob(&json)
                {
                    pending.remove(&(event.device_id.as_str(), event.id.as_str()));
                }
            }
        }
        let mut changed: Vec<_> = pending.into_values().collect();
        changed.sort_unstable();
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        if self.origin_file(OriginKind::SyncLedger, &snapshot.path)? != origin {
            return Err(CacheError::SyncOriginChanged);
        }
        {
            let mut delete = transaction.prepare(
                "DELETE FROM event_records WHERE rowid = ?1
                   AND origin_kind = 'sync_ledger' AND origin_path = ?2",
            )?;
            for rowid in removed {
                delete.execute(params![rowid, snapshot.path])?;
            }
        }
        insert_events(
            &transaction,
            OriginKind::SyncLedger,
            &snapshot.path,
            changed.into_iter().map(|i| &events[i]),
        )?;
        insert_origin(
            &transaction,
            OriginKind::SyncLedger,
            snapshot,
            false,
            event_count,
        )?;
        transaction.commit()?;
        Ok(())
    }

    fn replace_events(
        &self,
        origin_kind: OriginKind,
        snapshot: &FileSnapshot,
        events: &[TokenEvent],
        parse_error: bool,
    ) -> Result<(), CacheError> {
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        transaction.execute(
            "DELETE FROM event_records WHERE origin_kind = ?1 AND origin_path = ?2",
            params![origin_kind.as_str(), snapshot.path],
        )?;
        insert_origin(
            &transaction,
            origin_kind,
            snapshot,
            parse_error,
            events.len() as i64,
        )?;
        if !parse_error {
            insert_events(&transaction, origin_kind, &snapshot.path, events)?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn append_local_events(
        &self,
        snapshot: &FileSnapshot,
        events: &[TokenEvent],
    ) -> Result<(), CacheError> {
        self.append_events(OriginKind::LocalLog, snapshot, events)
    }

    pub fn append_sync_events(
        &self,
        snapshot: &FileSnapshot,
        events: &[TokenEvent],
    ) -> Result<(), CacheError> {
        // A ledger is first-record-wins. Only count truly new keys so the
        // append cost does not include counting the entire cached prefix.
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let previous = self
            .origin_file(OriginKind::SyncLedger, &snapshot.path)?
            .ok_or(CacheError::SyncOriginChanged)?;
        let mut count = previous.event_count;
        {
            let mut insert = transaction.prepare(
                "INSERT INTO event_records (
                    origin_kind, origin_path, device_id, event_id, timestamp, source, priority, event_json
                 ) VALUES ('sync_ledger', ?1, ?2, ?3, ?4, ?5, 1, ?6) ON CONFLICT DO NOTHING",
            )?;
            for event in events {
                count += insert.execute(params![
                    snapshot.path,
                    event.device_id,
                    event.id,
                    unix_timestamp(event.timestamp),
                    source_name(event.source),
                    serde_json::to_vec(event)?,
                ])? as i64;
            }
        }
        insert_origin(&transaction, OriginKind::SyncLedger, snapshot, false, count)?;
        transaction.commit()?;
        Ok(())
    }

    fn append_events(
        &self,
        origin_kind: OriginKind,
        snapshot: &FileSnapshot,
        events: &[TokenEvent],
    ) -> Result<(), CacheError> {
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        insert_events(&transaction, origin_kind, &snapshot.path, events)?;
        let event_count: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM event_records WHERE origin_kind = ?1 AND origin_path = ?2",
            params![origin_kind.as_str(), snapshot.path],
            |row| row.get(0),
        )?;
        insert_origin(&transaction, origin_kind, snapshot, false, event_count)?;
        transaction.commit()?;
        Ok(())
    }

    pub fn remove_missing_sync_origins(&self, keeping: &HashSet<String>) -> Result<(), CacheError> {
        let mut statement = self
            .connection
            .prepare("SELECT origin_path FROM origin_files WHERE origin_kind = 'sync_ledger'")?;
        let paths = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|path| !keeping.contains(path))
            .collect::<Vec<_>>();
        drop(statement);
        if paths.is_empty() {
            return Ok(());
        }
        self.remove_origins(OriginKind::SyncLedger, paths.iter().map(String::as_str))
    }

    pub fn remove_sync_origin(&self, path: &str) -> Result<(), CacheError> {
        self.remove_origins(OriginKind::SyncLedger, [path])
    }

    fn remove_origins<'b>(
        &self,
        origin_kind: OriginKind,
        paths: impl IntoIterator<Item = &'b str>,
    ) -> Result<(), CacheError> {
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        for path in paths {
            transaction.execute(
                "DELETE FROM event_records WHERE origin_kind = ?1 AND origin_path = ?2",
                params![origin_kind.as_str(), path],
            )?;
            transaction.execute(
                "DELETE FROM origin_files WHERE origin_kind = ?1 AND origin_path = ?2",
                params![origin_kind.as_str(), path],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn sync_events(
        &self,
        paths: &[String],
        event_after: Option<DateTime<Utc>>,
    ) -> Result<Vec<TokenEvent>, CacheError> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let values = (1..=paths.len())
            .map(|index| format!("(?{index})"))
            .collect::<Vec<_>>()
            .join(", ");
        let cutoff = event_after
            .map(|_| format!("AND event.timestamp >= ?{}", paths.len() + 1))
            .unwrap_or_default();
        let sql = format!(
            "WITH current(origin_path) AS (VALUES {values})
             SELECT event_json FROM event_records AS event
             WHERE event.origin_kind = 'sync_ledger'
               AND event.origin_path IN (SELECT origin_path FROM current)
               {cutoff}
               AND event.origin_path = (
                    SELECT MIN(first.origin_path)
                    FROM event_records AS first INDEXED BY idx_event_records_identity
                    WHERE first.origin_kind = 'sync_ledger'
                      AND first.origin_path IN (SELECT origin_path FROM current)
                      AND first.device_id = event.device_id
                      AND first.event_id = event.event_id
               )
             ORDER BY event.timestamp, event.event_id"
        );
        let mut parameters = paths
            .iter()
            .cloned()
            .map(rusqlite::types::Value::Text)
            .collect::<Vec<_>>();
        parameters.extend(event_after.map(|value| unix_timestamp(value).into()));
        let mut statement = self.connection.prepare(&sql)?;
        let rows =
            statement.query_map(params_from_iter(parameters), |row| row.get::<_, Vec<u8>>(0))?;
        Ok(rows
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter_map(|json| serde_json::from_slice(&json).ok())
            .collect())
    }

    pub fn existing_sync_event_keys(
        &self,
        origin_path: &str,
        candidates: &[(String, String)],
    ) -> Result<HashSet<(String, String)>, CacheError> {
        let mut statement = self.connection.prepare(
            "SELECT EXISTS(
                SELECT 1 FROM event_records
                WHERE origin_kind = 'sync_ledger' AND origin_path = ?1
                  AND device_id = ?2 AND event_id = ?3
             )",
        )?;
        let mut existing = HashSet::new();
        for (device_id, event_id) in candidates {
            if statement.query_row(params![origin_path, device_id, event_id], |row| row.get(0))? {
                existing.insert((device_id.clone(), event_id.clone()));
            }
        }
        Ok(existing)
    }

    pub fn remove_missing_local_origins(
        &self,
        keeping: &HashSet<String>,
        pruning_sources: &HashSet<TokenSource>,
    ) -> Result<(), CacheError> {
        let mut statement = self.connection.prepare(
            "SELECT origin_path, source FROM origin_files WHERE origin_kind = 'local_log'",
        )?;
        let paths = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter_map(|(path, source)| {
                source
                    .as_deref()
                    .and_then(parse_source)
                    .filter(|source| pruning_sources.contains(source) && !keeping.contains(&path))
                    .map(|_| path)
            })
            .collect::<Vec<_>>();
        drop(statement);
        if paths.is_empty() {
            return Ok(());
        }
        self.remove_origins(OriginKind::LocalLog, paths.iter().map(String::as_str))
    }

    pub fn remove_moved_codex_overlap(
        &self,
        old_path: &str,
        archive_path: &str,
    ) -> Result<usize, CacheError> {
        let old = self.events_for_origin(OriginKind::LocalLog, old_path)?;
        let archived = self.events_for_origin(OriginKind::LocalLog, archive_path)?;
        if old.is_empty() || archived.is_empty() {
            return Ok(0);
        }
        let usage = |record: &CachedEventRecord| {
            serde_json::from_slice::<TokenEvent>(&record.event_json)
                .ok()
                .map(|event| event.usage)
        };
        let mut exact = HashMap::<(u64, TokenUsage), Vec<usize>>::new();
        for (index, record) in old.iter().enumerate() {
            if let Some(usage) = usage(record) {
                exact
                    .entry((record.timestamp.to_bits(), usage))
                    .or_default()
                    .push(index);
            }
        }
        let mut matched = HashSet::new();
        let mut unmatched_archive = Vec::new();
        for record in &archived {
            let Some(archive_usage) = usage(record) else {
                continue;
            };
            let matched_exact = exact
                .get_mut(&(record.timestamp.to_bits(), archive_usage))
                .and_then(Vec::pop);
            if let Some(index) = matched_exact {
                matched.insert(index);
            } else {
                unmatched_archive.push(record);
            }
        }
        let mut old_by_time = HashMap::<u64, Vec<usize>>::new();
        for (index, record) in old.iter().enumerate() {
            if !matched.contains(&index) && usage(record).is_some() {
                old_by_time
                    .entry(record.timestamp.to_bits())
                    .or_default()
                    .push(index);
            }
        }
        let mut archive_by_time = HashMap::<u64, usize>::new();
        for record in unmatched_archive {
            *archive_by_time
                .entry(record.timestamp.to_bits())
                .or_default() += 1;
        }
        for (timestamp, indexes) in old_by_time {
            if indexes.len() == 1 && archive_by_time.get(&timestamp) == Some(&1) {
                matched.insert(indexes[0]);
            }
        }
        if matched.is_empty() {
            return Ok(0);
        }
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        for index in &matched {
            let record = &old[*index];
            transaction.execute(
                "DELETE FROM event_records WHERE origin_kind = 'local_log' AND origin_path = ?1 AND device_id = ?2 AND event_id = ?3",
                params![old_path, record.device_id, record.event_id],
            )?;
        }
        let remaining = old.len() - matched.len();
        if remaining == 0 {
            transaction.execute(
                "DELETE FROM origin_files WHERE origin_kind = 'local_log' AND origin_path = ?1",
                [old_path],
            )?;
        } else {
            transaction.execute(
                "UPDATE origin_files SET event_count = ?2 WHERE origin_kind = 'local_log' AND origin_path = ?1",
                params![old_path, remaining as i64],
            )?;
        }
        transaction.commit()?;
        Ok(matched.len())
    }

    pub fn events(
        &self,
        modified_after: Option<DateTime<Utc>>,
    ) -> Result<Vec<TokenEvent>, CacheError> {
        let mut statement = self.connection.prepare(&format!(
            "SELECT event_json, device_id, event_id, priority
             FROM event_records
             WHERE origin_kind IN ('local_log', 'hermes_database')
               {} ORDER BY timestamp, event_id, priority",
            cutoff_clause(modified_after, "AND timestamp >= ?1"),
        ))?;
        collect_events(
            &mut statement,
            params_from_iter(modified_after.map(unix_timestamp)),
        )
    }

    pub(crate) fn cached_sync_paths(&self, folder: &Path) -> Result<Vec<String>, CacheError> {
        let devices = folder.join("devices");
        let mut origins = self.connection.prepare(
            "SELECT origin_path FROM origin_files
             WHERE origin_kind = 'sync_ledger' AND parser_version = ?1 AND parse_error = 0",
        )?;
        let mut paths = Vec::new();
        for path in origins.query_map([CACHE_PARSER_VERSION], |row| row.get::<_, String>(0))? {
            let path = path?;
            if Path::new(&path).parent() == Some(&devices) {
                paths.push(path);
            }
        }
        Ok(paths)
    }

    /// Read only the affected UTC hours, without touching any cloud files.
    /// The caller passes the canonical root used by the last verified sync.
    pub fn events_in_hours(
        &self,
        hours: &BTreeSet<DateTime<Utc>>,
        sync_folder: Option<&Path>,
    ) -> Result<Vec<TokenEvent>, CacheError> {
        if hours.is_empty() {
            return Ok(Vec::new());
        }
        let read = self.connection.unchecked_transaction()?;
        let paths = sync_folder
            .map(|folder| self.cached_sync_paths(folder))
            .transpose()?
            .unwrap_or_default();

        // Choose the winner across *all* hours. A duplicate ledger entry can
        // have a different timestamp from its local or earlier-ledger copy.
        let active = (3..3 + paths.len())
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut statement = read.prepare(&format!(
            "SELECT e.event_json FROM event_records AS e INDEXED BY idx_event_records_timestamp
             WHERE e.timestamp >= ?1 AND e.timestamp < ?2
               AND (e.origin_kind IN ('local_log', 'hermes_database')
                    OR (e.origin_kind='sync_ledger' AND e.origin_path IN ({active})))
               AND NOT EXISTS (
                   SELECT 1 FROM event_records AS other INDEXED BY idx_event_records_identity
                   WHERE other.device_id=e.device_id AND other.event_id=e.event_id
                     AND other.rowid<>e.rowid
                     AND (
                         (other.origin_kind IN ('local_log', 'hermes_database')
                          AND (e.origin_kind='sync_ledger' OR
                               (other.priority, other.timestamp, other.rowid) >
                               (e.priority, e.timestamp, e.rowid)))
                         OR (e.origin_kind='sync_ledger' AND other.origin_kind='sync_ledger'
                             AND other.origin_path IN ({active}) AND other.origin_path<e.origin_path)
                     )
               )"
        ))?;
        for (i, path) in paths.iter().enumerate() {
            statement.raw_bind_parameter(i + 3, path)?;
        }
        let mut result = Vec::new();
        for hour in hours {
            statement.raw_bind_parameter(1, hour.timestamp())?;
            statement.raw_bind_parameter(2, hour.timestamp() + 3600)?;
            let mut rows = statement.raw_query();
            let mut events = Vec::new();
            while let Some(row) = rows.next()? {
                let bytes = row.get_ref(0)?.as_blob().map_err(rusqlite::Error::from)?;
                if let Ok(event) = serde_json::from_slice(bytes) {
                    events.push(event);
                }
            }
            // Also collapse matching Antigravity steps across devices.
            result.extend(merge_local_and_sync(events, []));
        }
        drop(statement);
        read.commit()?;
        Ok(result)
    }

    pub fn recent_claude_events(
        path: &Path,
        since: DateTime<Utc>,
        device_id: &str,
    ) -> Result<Vec<TokenEvent>, CacheError> {
        if !path.try_exists()? {
            return Ok(Vec::new());
        }
        let connection = open_database(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        connection.busy_timeout(std::time::Duration::from_millis(100))?;
        let mut statement = connection.prepare(
            "SELECT event_json, device_id, event_id, priority FROM event_records
             WHERE origin_kind IN ('local_log', 'hermes_database')
               AND timestamp >= ?1 AND source = 'claude' AND device_id = ?2
             ORDER BY timestamp, event_id, priority",
        )?;
        collect_events(&mut statement, params![unix_timestamp(since), device_id])
    }

    pub(crate) fn legacy_local_events(
        &self,
        previous_id: &str,
    ) -> Result<Vec<(String, TokenEvent)>, CacheError> {
        let remote: bool = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM event_records WHERE device_id = ?1 AND origin_kind = 'sync_ledger')",
            [previous_id],
            |row| row.get(0),
        )?;
        if remote {
            return Ok(Vec::new());
        }
        let mut statement = self.connection.prepare(
            "SELECT origin_path, event_json FROM event_records
             WHERE device_id = ?1 AND origin_kind = 'local_log'",
        )?;
        let mut rows = statement.query([previous_id])?;
        let mut events = Vec::new();
        while let Some(row) = rows.next()? {
            events.push((
                row.get(0)?,
                serde_json::from_slice(&row.get::<_, Vec<u8>>(1)?)?,
            ));
        }
        Ok(events)
    }

    pub(crate) fn migrate_local_device(
        &self,
        previous_id: &str,
        current: &TokenDeviceMetadata,
        events: Vec<(String, TokenEvent)>,
        records: &[SyncLedgerRecord],
        is_cancelled: impl Fn() -> bool,
    ) -> Result<bool, CacheError> {
        let current_records: HashMap<_, _> = records
            .iter()
            .filter(|record| record.device_id == current.id)
            .map(|record| (record.event_id.as_str(), record))
            .collect();
        let mut proven = false;
        for (_, event) in &events {
            if let Some(record) = current_records.get(event.id.as_str()) {
                if record.usage != event.usage
                    || record.source != event.source
                    || record.model != event.model
                    || record.session_hash != privacy_hash(&event.session_id)
                    || (record.timestamp - event.timestamp)
                        .num_milliseconds()
                        .abs()
                        > 1
                {
                    return Ok(false);
                }
                proven = true;
            }
        }
        if !proven || is_cancelled() {
            return Ok(false);
        }
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let mut changed_origins = HashSet::new();
        for (path, event) in events {
            if is_cancelled() {
                return Ok(false);
            }
            let mut lookup = transaction.prepare_cached(
                "SELECT origin_path, event_json FROM event_records
                 WHERE device_id = ?1 AND event_id = ?2 AND origin_kind = 'local_log'",
            )?;
            let mut matches = lookup.query(params![current.id, event.id])?;
            let mut same_origin = false;
            while let Some(row) = matches.next()? {
                let other: TokenEvent = serde_json::from_slice(&row.get::<_, Vec<u8>>(1)?)?;
                if other.usage != event.usage || other.source != event.source {
                    return Ok(false);
                }
                same_origin |= row.get::<_, String>(0)? == path;
            }
            transaction.execute(
                "DELETE FROM event_records WHERE origin_kind = 'local_log'
                 AND origin_path = ?1 AND device_id = ?2 AND event_id = ?3",
                params![path, previous_id, event.id],
            )?;
            if !same_origin {
                insert_events(
                    &transaction,
                    OriginKind::LocalLog,
                    &path,
                    &[event.with_device(current)],
                )?;
            }
            changed_origins.insert(path);
        }
        for path in changed_origins {
            transaction.execute(
                "UPDATE origin_files SET device_id = ?2,
                   event_count = (SELECT COUNT(*) FROM event_records WHERE origin_kind = 'local_log' AND origin_path = ?1)
                 WHERE origin_kind = 'local_log' AND origin_path = ?1 AND device_id = ?3",
                params![path, current.id, previous_id],
            )?;
        }
        if is_cancelled() {
            return Ok(false);
        }
        transaction.commit()?;
        Ok(true)
    }

    pub fn local_log_origins(
        &self,
        modified_after: Option<DateTime<Utc>>,
    ) -> Result<Vec<(String, TokenSource)>, CacheError> {
        // Archive overlap checks need one row per file, not one per event.
        let mut statement = self.connection.prepare(if modified_after.is_some() {
            "SELECT DISTINCT origin_path, source FROM event_records
             WHERE origin_kind = 'local_log' AND timestamp >= ?1 ORDER BY origin_path"
        } else {
            "SELECT origin_path, source FROM origin_files
             WHERE origin_kind = 'local_log' AND event_count > 0 AND source IS NOT NULL
             ORDER BY origin_path"
        })?;
        let rows = statement.query_map(
            params_from_iter(modified_after.map(unix_timestamp)),
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?;
        Ok(rows
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter_map(|(path, source)| parse_source(&source).map(|source| (path, source)))
            .collect())
    }
}

pub struct AccountCache {
    connection: Connection,
}

impl AccountCache {
    pub fn open_or_create(path: &Path, legacy_path: &Path) -> Result<Self, CacheError> {
        initialize_database(path, |connection| {
            let transaction = connection.transaction()?;
            transaction.execute_batch(WEEKLY_HISTORY_SCHEMA)?;
            transaction.execute_batch(PROVIDER_SCHEMA)?;
            transaction.execute_batch(ACCOUNT_STATUS_SCHEMA)?;
            if legacy_path.try_exists()? {
                copy_legacy_accounts(&transaction, legacy_path)?;
            }
            transaction.commit()?;
            connection.pragma_update(None, "journal_mode", "WAL")?;
            Ok(())
        })?;
        Ok(Self {
            connection: open_database(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?,
        })
    }

    pub fn provider_value<T: serde::de::DeserializeOwned>(
        &self,
        provider: AccountProvider,
        account_id: &str,
    ) -> Result<Option<T>, CacheError> {
        let value = self.connection.query_row(
            "SELECT payload FROM provider_account_status WHERE provider = ?1 AND account_id = ?2",
            params![provider.as_str(), account_id], |row| row.get::<_, Vec<u8>>(0),
        ).optional()?;
        Ok(value
            .map(|value| serde_json::from_slice(&value))
            .transpose()?)
    }

    pub fn record_provider<T: serde::Serialize>(
        &self,
        provider: AccountProvider,
        account_id: &str,
        fetched_at: DateTime<Utc>,
        payload: &T,
        history: &LimitHistory,
        reset_history: bool,
    ) -> Result<(), CacheError> {
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        if reset_history {
            transaction.execute(
                "DELETE FROM provider_account_status WHERE provider = ?1 AND account_id = ?2",
                params![provider.as_str(), account_id],
            )?;
            transaction.execute(
                "DELETE FROM provider_limit_history WHERE provider = ?1 AND account_id = ?2",
                params![provider.as_str(), account_id],
            )?;
        }
        transaction.execute(
            "INSERT INTO provider_account_status VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(provider, account_id) DO UPDATE SET fetched_at = excluded.fetched_at, payload = excluded.payload
             WHERE excluded.fetched_at >= provider_account_status.fetched_at",
            params![provider.as_str(), account_id, limit_time(fetched_at), serde_json::to_vec(payload)?],
        )?;
        {
            let mut insert = transaction.prepare(
                "INSERT INTO provider_limit_history VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(provider, account_id, series_key, minute) DO UPDATE SET
                 fetched_at = excluded.fetched_at, used_percent = excluded.used_percent, resets_at = excluded.resets_at
                 WHERE excluded.fetched_at > provider_limit_history.fetched_at",
            )?;
            for (key, samples) in history {
                for sample in samples
                    .iter()
                    .filter(|sample| (0..=100).contains(&sample.used_percent))
                {
                    insert.execute(params![
                        provider.as_str(),
                        account_id,
                        key,
                        sample.fetched_at.timestamp().div_euclid(60),
                        limit_time(sample.fetched_at),
                        sample.used_percent,
                        sample.resets_at.map(limit_time).unwrap_or_default()
                    ])?;
                }
            }
        }
        transaction.execute(
            "DELETE FROM provider_limit_history WHERE minute < ?1",
            [(Utc::now() - Duration::days(7)).timestamp().div_euclid(60)],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn provider_reading(
        &self,
        provider: AccountProvider,
        account_id: &str,
        since: DateTime<Utc>,
    ) -> Result<(Option<LocalAccountStatus>, LimitHistory), CacheError> {
        let transaction = self.connection.unchecked_transaction()?;
        let status = self.provider_value(provider, account_id)?;
        let history = self.provider_history(provider, account_id, since)?;
        transaction.commit()?;
        Ok((status, history))
    }

    pub fn provider_history(
        &self,
        provider: AccountProvider,
        account_id: &str,
        since: DateTime<Utc>,
    ) -> Result<LimitHistory, CacheError> {
        let mut query = self.connection.prepare(
            "SELECT series_key, fetched_at, used_percent, resets_at FROM provider_limit_history
             WHERE provider = ?1 AND account_id = ?2 AND minute >= ?3 ORDER BY minute",
        )?;
        let mut rows = query.query(params![
            provider.as_str(),
            account_id,
            since.timestamp().div_euclid(60)
        ])?;
        let mut history = LimitHistory::new();
        while let Some(row) = rows.next()? {
            let date =
                |index| -> Result<DateTime<Utc>, CacheError> {
                    Ok(DateTime::parse_from_rfc3339(&row.get::<_, String>(index)?)?
                        .with_timezone(&Utc))
                };
            let reset: String = row.get(3)?;
            history.entry(row.get(0)?).or_default().push(LimitSample {
                fetched_at: date(1)?,
                used_percent: row.get(2)?,
                resets_at: if reset.is_empty() {
                    None
                } else {
                    Some(date(3)?)
                },
            });
        }
        Ok(history)
    }

    pub fn last_account_usage(&self) -> Result<Option<CodexAccountUsage>, CacheError> {
        let exists: bool = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'account_status')",
            [],
            |row| row.get(0),
        )?;
        if !exists {
            return Ok(None);
        }
        let json = self
            .connection
            .query_row("SELECT usage FROM account_status WHERE id = 1", [], |row| {
                row.get::<_, Vec<u8>>(0)
            })
            .optional()?;
        Ok(json
            .map(|value| serde_json::from_slice(&value))
            .transpose()?)
    }

    pub fn record_account_usage(&self, usage: &CodexAccountUsage) -> Result<(), CacheError> {
        self.record_weekly_usage(usage)?;
        self.connection.execute(
            "INSERT OR REPLACE INTO account_status VALUES (1, ?1)",
            [serde_json::to_vec(usage)?],
        )?;
        Ok(())
    }

    pub fn record_weekly_usage(&self, usage: &CodexAccountUsage) -> Result<(), CacheError> {
        let Some(window) = &usage.seven_day_window else {
            return Ok(());
        };
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        transaction.execute(
            "INSERT INTO weekly_usage_history (minute, fetched_at, used_percent, resets_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(minute) DO UPDATE SET
                fetched_at = excluded.fetched_at,
                used_percent = excluded.used_percent,
                resets_at = excluded.resets_at
             WHERE excluded.fetched_at > weekly_usage_history.fetched_at",
            params![
                usage.fetched_at.timestamp().div_euclid(60),
                usage.fetched_at.to_rfc3339_opts(SecondsFormat::Nanos, true),
                window.used_percent,
                window.resets_at.to_rfc3339_opts(SecondsFormat::Nanos, true),
            ],
        )?;
        // The UI offers at most seven days; keep the boundary minute without averaging samples.
        transaction.execute(
            "DELETE FROM weekly_usage_history WHERE minute < ?1",
            [(usage.fetched_at - Duration::days(7))
                .timestamp()
                .div_euclid(60)],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn weekly_usage_history(
        &self,
        since: DateTime<Utc>,
    ) -> Result<Vec<WeeklyUsageSample>, CacheError> {
        let mut statement = self.connection.prepare(
            "SELECT fetched_at, used_percent, resets_at FROM weekly_usage_history
             WHERE minute >= ?1 ORDER BY minute ASC",
        )?;
        let rows = statement.query_map([since.timestamp().div_euclid(60)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        rows.map(|row| {
            let (fetched_at, used_percent, resets_at) = row?;
            Ok(WeeklyUsageSample {
                fetched_at: DateTime::parse_from_rfc3339(&fetched_at)?.with_timezone(&Utc),
                used_percent,
                resets_at: DateTime::parse_from_rfc3339(&resets_at)?.with_timezone(&Utc),
            })
        })
        .collect()
    }
}

impl TokenEventCache {
    pub fn clear(&self) -> Result<(), CacheError> {
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        transaction.execute("DELETE FROM event_records", [])?;
        transaction.execute("DELETE FROM origin_files", [])?;
        transaction.execute("DELETE FROM hermes_checkpoints", [])?;
        transaction.commit()?;
        Ok(())
    }

    pub fn insert_event_raw(&self, record: &CachedEventRecord) -> Result<(), CacheError> {
        // Validate at the trust boundary while retaining the original Swift JSON bytes.
        let _: Value = serde_json::from_slice(&record.event_json)?;
        self.connection.execute(
            "INSERT OR REPLACE INTO event_records (
                origin_kind, origin_path, device_id, event_id, timestamp, source, priority, event_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                record.origin_kind,
                record.origin_path,
                record.device_id,
                record.event_id,
                record.timestamp,
                record.source,
                record.priority,
                record.event_json,
            ],
        )?;
        Ok(())
    }

    pub fn hermes_checkpoints(
        &self,
        origin_path: &str,
        device_id: &str,
    ) -> Result<Vec<HermesCheckpoint>, CacheError> {
        let mut statement = self.connection.prepare(
            "SELECT origin_path, device_id, session_id, input_tokens, cache_write_tokens,
                    cache_read_tokens, output_tokens, reasoning_tokens, event_sequence, updated_at
             FROM hermes_checkpoints
             WHERE origin_path = ?1 AND device_id = ?2
             ORDER BY session_id",
        )?;
        let rows = statement.query_map(params![origin_path, device_id], |row| {
            Ok(HermesCheckpoint {
                origin_path: row.get(0)?,
                device_id: row.get(1)?,
                session_id: row.get(2)?,
                input_tokens: row.get(3)?,
                cache_write_tokens: row.get(4)?,
                cache_read_tokens: row.get(5)?,
                output_tokens: row.get(6)?,
                reasoning_tokens: row.get(7)?,
                event_sequence: row.get(8)?,
                updated_at: row.get(9)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn insert_hermes_checkpoint(
        &self,
        checkpoint: &HermesCheckpoint,
    ) -> Result<(), CacheError> {
        self.connection.execute(
            "INSERT OR REPLACE INTO hermes_checkpoints (
                origin_path, device_id, session_id, input_tokens, cache_write_tokens,
                cache_read_tokens, output_tokens, reasoning_tokens, event_sequence, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                checkpoint.origin_path,
                checkpoint.device_id,
                checkpoint.session_id,
                checkpoint.input_tokens,
                checkpoint.cache_write_tokens,
                checkpoint.cache_read_tokens,
                checkpoint.output_tokens,
                checkpoint.reasoning_tokens,
                checkpoint.event_sequence,
                checkpoint.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn apply_hermes_updates(
        &self,
        origin_path: &str,
        device_id: &str,
        updates: &[HermesCheckpointUpdate],
        updated_at: DateTime<Utc>,
    ) -> Result<(), CacheError> {
        if updates.is_empty() {
            return Ok(());
        }
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        for update in updates {
            if let Some(event) = &update.event {
                insert_events(
                    &transaction,
                    OriginKind::HermesDatabase,
                    origin_path,
                    std::slice::from_ref(event),
                )?;
            }
            transaction.execute(
                "INSERT INTO hermes_checkpoints (
                    origin_path, device_id, session_id, input_tokens, cache_write_tokens,
                    cache_read_tokens, output_tokens, reasoning_tokens, event_sequence, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(origin_path, device_id, session_id) DO UPDATE SET
                    input_tokens = excluded.input_tokens,
                    cache_write_tokens = excluded.cache_write_tokens,
                    cache_read_tokens = excluded.cache_read_tokens,
                    output_tokens = excluded.output_tokens,
                    reasoning_tokens = excluded.reasoning_tokens,
                    event_sequence = excluded.event_sequence,
                    updated_at = excluded.updated_at",
                params![
                    origin_path,
                    device_id,
                    update.session_id,
                    update.usage.input,
                    update.usage.cache_creation,
                    update.usage.cache_read,
                    update.usage.output,
                    update.usage.reasoning,
                    update.sequence,
                    unix_timestamp(updated_at),
                ],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    fn events_for_origin_decoded(
        &self,
        origin_kind: OriginKind,
        origin_path: &str,
    ) -> Result<Vec<TokenEvent>, CacheError> {
        Ok(self
            .events_for_origin(origin_kind, origin_path)?
            .into_iter()
            .filter_map(|record| serde_json::from_slice(&record.event_json).ok())
            .collect())
    }

    fn current_local_origin(
        &self,
        snapshot: &FileSnapshot,
    ) -> Result<Option<OriginFile>, CacheError> {
        Ok(self
            .origin_file(OriginKind::LocalLog, &snapshot.path)?
            .filter(|origin| {
                origin.file_size == snapshot.size
                    && (origin.modified_at - snapshot.modified_at).abs() < 0.000_001
                    && origin.parser_version == CACHE_PARSER_VERSION
                    && origin.device_id == snapshot.device_id
                    && origin.source.as_deref().and_then(parse_source) == snapshot.source
            }))
    }

    pub fn mark_fixture_migrated(path: &Path, migration: &str) -> Result<(), CacheError> {
        let size = fs::metadata(path)?.len();
        if size > MAX_FIXTURE_MIGRATION_BYTES {
            return Err(CacheError::FixtureTooLarge {
                actual: size,
                maximum: MAX_FIXTURE_MIGRATION_BYTES,
            });
        }
        let mut connection = Self::open_or_create(path)?.connection;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute_batch(
            "CREATE TABLE IF NOT EXISTS token_meter_migrations (
                migration TEXT PRIMARY KEY NOT NULL,
                applied_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
             )",
        )?;
        transaction.execute(
            "INSERT OR IGNORE INTO token_meter_migrations (migration) VALUES (?1)",
            [migration],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn has_migration_marker(&self, migration: &str) -> Result<bool, CacheError> {
        let table_exists: bool = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'token_meter_migrations')",
            [],
            |row| row.get(0),
        )?;
        if !table_exists {
            return Ok(false);
        }
        Ok(self
            .connection
            .query_row(
                "SELECT 1 FROM token_meter_migrations WHERE migration = ?1",
                [migration],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    #[cfg(test)]
    fn connection(&self) -> &Connection {
        &self.connection
    }
}

fn collect_events(
    statement: &mut Statement<'_>,
    parameters: impl Params,
) -> Result<Vec<TokenEvent>, CacheError> {
    let rows = statement.query_map(parameters, |row| {
        Ok((
            row.get::<_, Vec<u8>>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;
    let mut by_key = std::collections::BTreeMap::new();
    for row in rows {
        let (json, device_id, event_id, priority) = row?;
        let Ok(event) = serde_json::from_slice::<TokenEvent>(&json) else {
            continue;
        };
        let key = (device_id, event_id);
        if by_key
            .get(&key)
            .is_none_or(|(_, existing_priority)| *existing_priority <= priority)
        {
            by_key.insert(key, (event, priority));
        }
    }
    let mut events = by_key
        .into_values()
        .map(|(event, _)| event)
        .collect::<Vec<_>>();
    events.sort_by(|left, right| {
        left.timestamp
            .cmp(&right.timestamp)
            .then(left.id.cmp(&right.id))
    });
    Ok(events)
}

fn insert_origin(
    connection: &Connection,
    origin_kind: OriginKind,
    snapshot: &FileSnapshot,
    parse_error: bool,
    event_count: i64,
) -> Result<(), CacheError> {
    connection.execute(
        "INSERT OR REPLACE INTO origin_files (
            origin_kind, origin_path, source, file_size, modified_at, parser_version,
            device_id, parse_error, event_count, first_event_at, last_event_at, scanned_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, NULL, ?10)",
        params![
            origin_kind.as_str(),
            snapshot.path,
            snapshot.source.map(source_name),
            snapshot.size,
            snapshot.modified_at,
            CACHE_PARSER_VERSION,
            snapshot.device_id,
            i64::from(parse_error),
            event_count,
            unix_timestamp(Utc::now()),
        ],
    )?;
    Ok(())
}

fn open_database(path: &Path, flags: OpenFlags) -> Result<Connection, CacheError> {
    let connection = Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_FULL_MUTEX)?;
    connection.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(connection)
}

fn initialize_database(
    path: &Path,
    initialize: impl FnOnce(&mut Connection) -> Result<(), CacheError>,
) -> Result<(), CacheError> {
    if path.try_exists()? {
        return Ok(());
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let temp = tempfile::NamedTempFile::new_in(parent)?;
    {
        let mut connection = Connection::open(temp.path())?;
        initialize(&mut connection)?;
    }
    if let Err(error) = temp.persist_noclobber(path)
        && error.error.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(error.error.into());
    }
    Ok(())
}

fn copy_legacy_accounts(destination: &Connection, legacy_path: &Path) -> Result<(), CacheError> {
    let mut source = open_database(legacy_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    // Read all legacy tables from the same committed snapshot, including any data in the WAL.
    let source = source.transaction()?;
    schema_state(&source)?;
    let mut missing_provider_tables = false;
    for (table, columns) in [
        ("weekly_usage_history", 4),
        ("account_status", 2),
        ("provider_account_status", 4),
        ("provider_limit_history", 7),
    ] {
        if !source.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1)",
            [table],
            |row| row.get::<_, bool>(0),
        )? {
            missing_provider_tables |= table.starts_with("provider_");
            continue;
        }
        let mut select = source.prepare(&format!("SELECT * FROM {table}"))?;
        let mut rows = select.query([])?;
        let parameters = vec!["?"; columns].join(", ");
        let mut insert =
            destination.prepare(&format!("INSERT INTO {table} VALUES ({parameters})"))?;
        while let Some(row) = rows.next()? {
            let values = (0..columns)
                .map(|index| row.get::<_, rusqlite::types::Value>(index))
                .collect::<Result<Vec<_>, _>>()?;
            insert.execute(params_from_iter(values))?;
        }
    }
    if missing_provider_tables {
        seed_legacy_codex_limits(destination)?;
    }
    source.commit()?;
    Ok(())
}

fn insert_events<'a>(
    connection: &Connection,
    origin_kind: OriginKind,
    origin_path: &str,
    events: impl IntoIterator<Item = &'a TokenEvent>,
) -> Result<(), CacheError> {
    let priority = if origin_kind == OriginKind::SyncLedger {
        1
    } else {
        2
    };
    let mut statement = connection.prepare(
        "INSERT OR REPLACE INTO event_records (
            origin_kind, origin_path, device_id, event_id, timestamp, source, priority, event_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?;
    for event in events {
        statement.execute(params![
            origin_kind.as_str(),
            origin_path,
            event.device_id,
            event.id,
            unix_timestamp(event.timestamp),
            source_name(event.source),
            priority,
            serde_json::to_vec(event)?,
        ])?;
    }
    Ok(())
}

fn source_name(source: TokenSource) -> &'static str {
    match source {
        TokenSource::All => "all",
        TokenSource::Codex => "codex",
        TokenSource::Claude => "claude",
        TokenSource::Antigravity => "antigravity",
    }
}

fn parse_source(source: &str) -> Option<TokenSource> {
    match source {
        "all" => Some(TokenSource::All),
        "codex" => Some(TokenSource::Codex),
        "claude" => Some(TokenSource::Claude),
        "antigravity" => Some(TokenSource::Antigravity),
        _ => None,
    }
}

fn cutoff_clause(cutoff: Option<DateTime<Utc>>, clause: &str) -> &str {
    cutoff.map_or("", |_| clause)
}

fn limit_time(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn unix_timestamp(date: DateTime<Utc>) -> f64 {
    date.timestamp() as f64 + f64::from(date.timestamp_subsec_nanos()) / 1e9
}

fn create_schema(connection: &mut Connection) -> Result<(), CacheError> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute_batch(
        "CREATE TABLE origin_files (
            origin_kind TEXT NOT NULL,
            origin_path TEXT NOT NULL,
            source TEXT,
            file_size INTEGER NOT NULL,
            modified_at REAL NOT NULL,
            parser_version INTEGER NOT NULL,
            device_id TEXT,
            parse_error INTEGER NOT NULL,
            event_count INTEGER NOT NULL,
            first_event_at REAL,
            last_event_at REAL,
            scanned_at REAL NOT NULL,
            PRIMARY KEY (origin_kind, origin_path)
        );
        CREATE TABLE event_records (
            origin_kind TEXT NOT NULL,
            origin_path TEXT NOT NULL,
            device_id TEXT NOT NULL,
            event_id TEXT NOT NULL,
            timestamp REAL NOT NULL,
            source TEXT NOT NULL,
            priority INTEGER NOT NULL,
            event_json BLOB NOT NULL,
            PRIMARY KEY (origin_kind, origin_path, device_id, event_id)
        );
        CREATE INDEX idx_origin_files_rebuild
            ON origin_files(origin_kind, parser_version, origin_path);
        CREATE INDEX idx_event_records_origin
            ON event_records(origin_kind, origin_path);
        CREATE INDEX idx_event_records_origin_time
            ON event_records(origin_kind, origin_path, timestamp, event_id);
        CREATE INDEX idx_event_records_timestamp ON event_records(timestamp);
        CREATE INDEX idx_event_records_source_status
            ON event_records(origin_kind, timestamp, source, origin_path);
        CREATE INDEX idx_event_records_identity
            ON event_records(device_id, event_id, priority);
        CREATE TABLE hermes_checkpoints (
            origin_path TEXT NOT NULL,
            device_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            input_tokens INTEGER NOT NULL,
            cache_write_tokens INTEGER NOT NULL,
            cache_read_tokens INTEGER NOT NULL,
            output_tokens INTEGER NOT NULL,
            reasoning_tokens INTEGER NOT NULL,
            event_sequence INTEGER NOT NULL,
            updated_at REAL NOT NULL,
            PRIMARY KEY (origin_path, device_id, session_id)
        );",
    )?;
    transaction.execute_batch(WEEKLY_HISTORY_SCHEMA)?;
    transaction.execute_batch(PROVIDER_SCHEMA)?;
    transaction.commit()?;
    validate_schema(connection)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SchemaState {
    Current,
    PreHermes,
    PreWeeklyHistory,
    PreProviders,
}

fn schema_state(connection: &Connection) -> Result<SchemaState, CacheError> {
    for (table, expected) in &REQUIRED_TABLES[..2] {
        validate_table(connection, table, expected)?;
    }

    let mut state = SchemaState::Current;
    for (table, expected) in &REQUIRED_TABLES[2..] {
        let actual = table_columns(connection, table)?;
        if actual.is_empty() {
            let object_exists: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = ?1)",
                [table],
                |row| row.get(0),
            )?;
            if object_exists {
                return Err(CacheError::SchemaMismatch { table, actual });
            }
            if state == SchemaState::Current {
                state = if *table == "hermes_checkpoints" {
                    SchemaState::PreHermes
                } else if *table == "weekly_usage_history" {
                    SchemaState::PreWeeklyHistory
                } else {
                    SchemaState::PreProviders
                };
            }
        } else {
            ensure_columns_match(table, actual, expected)?;
        }
    }
    Ok(state)
}

fn migrate_known_schema(connection: &mut Connection) -> Result<(), CacheError> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if schema_state(&transaction)? == SchemaState::PreHermes {
        transaction.execute_batch(
            "CREATE TABLE hermes_checkpoints (
            origin_path TEXT NOT NULL,
            device_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            input_tokens INTEGER NOT NULL,
            cache_write_tokens INTEGER NOT NULL,
            cache_read_tokens INTEGER NOT NULL,
            output_tokens INTEGER NOT NULL,
            reasoning_tokens INTEGER NOT NULL,
            event_sequence INTEGER NOT NULL,
            updated_at REAL NOT NULL,
            PRIMARY KEY (origin_path, device_id, session_id)
        );",
        )?;
    }
    transaction.execute_batch(WEEKLY_HISTORY_SCHEMA)?;
    transaction.execute_batch(PROVIDER_SCHEMA)?;
    seed_legacy_codex_limits(&transaction)?;
    transaction.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_origin_files_rebuild
            ON origin_files(origin_kind, parser_version, origin_path);
        CREATE INDEX IF NOT EXISTS idx_event_records_origin
            ON event_records(origin_kind, origin_path);
        CREATE INDEX IF NOT EXISTS idx_event_records_origin_time
            ON event_records(origin_kind, origin_path, timestamp, event_id);
        CREATE INDEX IF NOT EXISTS idx_event_records_timestamp
            ON event_records(timestamp);
        CREATE INDEX IF NOT EXISTS idx_event_records_source_status
            ON event_records(origin_kind, timestamp, source, origin_path);
        CREATE INDEX IF NOT EXISTS idx_event_records_identity
            ON event_records(device_id, event_id, priority);",
    )?;
    transaction.commit()?;
    validate_schema(connection)
}

fn seed_legacy_codex_limits(connection: &Connection) -> Result<(), CacheError> {
    connection.execute("INSERT OR IGNORE INTO provider_limit_history
        SELECT 'codex', 'default', 'weekly', minute, fetched_at, used_percent, resets_at FROM weekly_usage_history", [])?;
    let has_legacy: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'account_status')",
        [],
        |row| row.get(0),
    )?;
    if has_legacy {
        let payload = connection
            .query_row("SELECT usage FROM account_status WHERE id = 1", [], |row| {
                row.get::<_, Vec<u8>>(0)
            })
            .optional()?;
        if let Some(usage) =
            payload.and_then(|payload| serde_json::from_slice::<CodexAccountUsage>(&payload).ok())
        {
            let fetched_at = usage.fetched_at;
            let status = LocalAccountStatus {
                fetched_at: Some(fetched_at),
                limits: Some(usage.into()),
                ..Default::default()
            };
            connection.execute(
                "INSERT OR IGNORE INTO provider_account_status VALUES ('codex', 'default', ?1, ?2)",
                params![limit_time(fetched_at), serde_json::to_vec(&status)?],
            )?;
        }
    }
    Ok(())
}

fn has_all_required_indexes(connection: &Connection) -> Result<bool, CacheError> {
    let mut statement =
        connection.prepare("SELECT name FROM sqlite_master WHERE type = 'index'")?;
    let indexes = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<HashSet<_>, _>>()?;
    Ok(REQUIRED_INDEXES
        .iter()
        .all(|index| indexes.contains(*index)))
}

fn validate_schema(connection: &Connection) -> Result<(), CacheError> {
    for (table, expected) in REQUIRED_TABLES {
        validate_table(connection, table, expected)?;
    }
    Ok(())
}

fn validate_table(
    connection: &Connection,
    table: &'static str,
    expected: &[ExpectedColumn],
) -> Result<(), CacheError> {
    ensure_columns_match(table, table_columns(connection, table)?, expected)
}

fn table_columns(connection: &Connection, table: &str) -> Result<Vec<Column>, CacheError> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    Ok(statement
        .query_map([], |row| {
            Ok(Column {
                name: row.get(1)?,
                data_type: row.get(2)?,
                not_null: row.get::<_, i64>(3)? != 0,
                primary_key: row.get(5)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?)
}

fn ensure_columns_match(
    table: &'static str,
    actual: Vec<Column>,
    expected: &[ExpectedColumn],
) -> Result<(), CacheError> {
    let matches = actual.len() == expected.len()
        && actual.iter().zip(expected).all(|(actual, expected)| {
            actual.name == expected.name
                && actual.data_type.eq_ignore_ascii_case(expected.data_type)
                && actual.not_null == expected.not_null
                && actual.primary_key == expected.primary_key
        });
    if matches {
        Ok(())
    } else {
        Err(CacheError::SchemaMismatch { table, actual })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Column {
    name: String,
    data_type: String,
    not_null: bool,
    primary_key: i64,
}

#[derive(Clone, Copy)]
struct ExpectedColumn {
    name: &'static str,
    data_type: &'static str,
    not_null: bool,
    primary_key: i64,
}

impl ExpectedColumn {
    const fn required(name: &'static str, data_type: &'static str) -> Self {
        Self {
            name,
            data_type,
            not_null: true,
            primary_key: 0,
        }
    }

    const fn optional(name: &'static str, data_type: &'static str) -> Self {
        Self {
            name,
            data_type,
            not_null: false,
            primary_key: 0,
        }
    }

    const fn required_pk(name: &'static str, data_type: &'static str, position: i64) -> Self {
        Self {
            name,
            data_type,
            not_null: true,
            primary_key: position,
        }
    }
}

#[derive(Debug, Error)]
pub enum CacheError {
    #[error("cached sync ledger changed during reconciliation")]
    SyncOriginChanged,
    #[error("usage history timestamp is invalid: {0}")]
    InvalidHistoryTimestamp(#[from] chrono::ParseError),
    #[error("cache I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("cache SQLite operation failed: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("cached event JSON is invalid: {0}")]
    Json(#[from] serde_json::Error),
    #[error("cache writes require parser version {CACHE_PARSER_VERSION}, got {0}")]
    UnsupportedParserVersion(i64),
    #[error("cache table {table} does not match the TokenMeter schema")]
    SchemaMismatch {
        table: &'static str,
        actual: Vec<Column>,
    },
    #[error("fixture cache is {actual} bytes, exceeding the {maximum}-byte migration limit")]
    FixtureTooLarge { actual: u64, maximum: u64 },
}

impl CacheError {
    pub fn is_database_busy(&self) -> bool {
        matches!(self, Self::Sqlite(rusqlite::Error::SqliteFailure(error, _))
            if matches!(error.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ledger_file(path: &Path) -> FileSnapshot {
        FileSnapshot {
            path: path.to_string_lossy().into_owned(),
            source: None,
            size: 100,
            modified_at: 1.0,
            device_id: Some("v2:original".into()),
        }
    }

    fn ledger_event(device: &str, id: &str, hour: i64) -> TokenEvent {
        TokenEvent::new(
            id,
            TokenSource::Codex,
            DateTime::from_timestamp(hour * 3600, 0).unwrap(),
            device,
            device,
            "project",
            "session",
            "model",
            TokenUsage {
                input: 10,
                total: 10,
                ..Default::default()
            },
            format!("sync://{device}/{id}"),
        )
    }

    #[test]
    fn replaced_ledger_updates_only_changed_events_and_append_ignores_existing_keys() {
        let dir = tempfile::tempdir().unwrap();
        let cache = TokenEventCache::open_or_create(&dir.path().join("cache.sqlite")).unwrap();
        let mut file = ledger_file(&dir.path().join("devices/one.jsonl"));
        let keep = ledger_event("one", "keep", 1);
        let mut edit = ledger_event("one", "edit", 2);
        let remove = ledger_event("one", "remove", 3);
        let added = ledger_event("one", "added", 4);
        cache
            .replace_sync_events(&file, &[keep.clone(), edit.clone(), remove])
            .unwrap();
        // Fail if a file replacement rewrites an untouched row, even if the
        // resulting data would be identical.
        cache
            .connection
            .execute_batch(
                "CREATE TRIGGER keep_delete BEFORE DELETE ON event_records WHEN OLD.event_id='keep'
                 BEGIN SELECT RAISE(ABORT, 'unexpected deletion'); END;
             CREATE TRIGGER keep_update BEFORE UPDATE ON event_records WHEN OLD.event_id='keep'
                 BEGIN SELECT RAISE(ABORT, 'unexpected update'); END;",
            )
            .unwrap();
        file.device_id = Some("v2:replacement".into());
        edit.model = "new-model".into();
        cache
            .replace_sync_events(&file, &[added.clone(), edit.clone(), keep.clone()])
            .unwrap();
        let stored = cache
            .origin_file(OriginKind::SyncLedger, &file.path)
            .unwrap()
            .unwrap();
        assert_eq!(stored.device_id, file.device_id);
        assert_eq!(stored.event_count, 3);
        file.size += 10;
        let last = ledger_event("one", "last", 6);
        cache
            .append_sync_events(
                &file,
                &[ledger_event("one", "keep", 5), last.clone(), last.clone()],
            )
            .unwrap();
        let stored = cache
            .origin_file(OriginKind::SyncLedger, &file.path)
            .unwrap()
            .unwrap();
        assert_eq!(stored.event_count, 4);
        assert_eq!(stored.file_size, file.size);
        assert_eq!(
            cache.sync_events(&[file.path], None).unwrap(),
            vec![keep, edit, added, last],
        );
    }

    #[test]
    fn affected_hours_match_merged_cache_without_opening_the_sync_folder() {
        let dir = tempfile::tempdir().unwrap();
        let cache = TokenEventCache::open_or_create(&dir.path().join("cache.sqlite")).unwrap();
        let root = dir.path().join("offline");
        let first = ledger_file(&root.join("devices/a.jsonl"));
        let second = ledger_file(&root.join("devices/b.jsonl"));
        let foreign = ledger_file(&root.join("other/devices/c.jsonl"));
        let mut local = ledger_event("mac", "local", 1);
        local.raw_file_path = "/local/codex.jsonl".into();
        let mut ag = ledger_event("mac", "same-step", 4);
        ag.source = TokenSource::Antigravity;
        ag.raw_file_path = "/local/ag.jsonl".into();
        let mut peer = ledger_event("windows", "same-step", 4);
        peer.source = TokenSource::Antigravity;
        let mut log = ledger_file(Path::new(&local.raw_file_path));
        log.source = Some(TokenSource::Codex);
        cache
            .replace_local_events(&log, &[local.clone(), ag.clone()], false)
            .unwrap();
        let remote = ledger_event("windows", "remote", 4);
        cache
            .replace_sync_events(
                &first,
                &[
                    ledger_event("mac", "local", 4),
                    ledger_event("windows", "dup", 2),
                    peer,
                ],
            )
            .unwrap();
        cache
            .replace_sync_events(
                &second,
                &[
                    ledger_event("windows", "dup", 4),
                    ledger_event("windows", "later", 5),
                    remote.clone(),
                ],
            )
            .unwrap();
        cache
            .replace_sync_events(&foreign, &[ledger_event("foreign", "excluded", 4)])
            .unwrap();
        let hours = BTreeSet::from([local.timestamp, remote.timestamp]);
        assert_eq!(
            cache.events_in_hours(&hours, Some(&root)).unwrap(),
            vec![local.clone(), remote, ag.clone()]
        );
        assert_eq!(
            cache.events_in_hours(&hours, None).unwrap(),
            vec![local, ag]
        );
        assert!(!root.exists());
    }

    #[test]
    fn revalidating_an_obsolete_ledger_marks_its_newly_visible_hour() {
        let dir = tempfile::tempdir().unwrap();
        let cache = TokenEventCache::open_or_create(&dir.path().join("cache.sqlite")).unwrap();
        let file = ledger_file(&dir.path().join("devices/remote.jsonl"));
        let events = [ledger_event("remote", "same", 1)];
        cache.replace_sync_events(&file, &events).unwrap();
        cache
            .connection
            .execute(
                "UPDATE origin_files SET parser_version = ?1 WHERE origin_kind = 'sync_ledger'",
                [CACHE_PARSER_VERSION - 1],
            )
            .unwrap();
        crate::usage_index::prepare(&cache).unwrap();
        let hours = BTreeSet::from([events[0].timestamp]);
        assert!(
            cache
                .events_in_hours(&hours, Some(dir.path()))
                .unwrap()
                .is_empty()
        );
        cache.replace_sync_events(&file, &events).unwrap();
        assert_eq!(crate::usage_index::dirty_hours(&cache).unwrap(), hours);
        assert_eq!(
            cache.events_in_hours(&hours, Some(dir.path())).unwrap(),
            events
        );
    }

    fn account_usage(fetched_at: DateTime<Utc>, used_percent: i64) -> CodexAccountUsage {
        CodexAccountUsage {
            five_hour_window: None,
            seven_day_window: Some(crate::account::CodexRateLimitWindow {
                used_percent,
                window_duration_minutes: 10_080,
                resets_at: fetched_at + Duration::days(3),
            }),
            reset_credits: None,
            fetched_at,
        }
    }

    #[test]
    fn account_migration_and_refresh_do_not_wait_for_the_usage_writer() {
        let directory = tempfile::tempdir().unwrap();
        let usage_path = directory.path().join("usage.sqlite");
        let account_path = directory.path().join("accounts.sqlite");
        let scanner = TokenEventCache::open_or_create(&usage_path).unwrap();
        crate::usage_index::prepare(&scanner).unwrap();
        let legacy = AccountCache {
            connection: open_database(&usage_path, OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap(),
        };
        legacy
            .connection
            .execute_batch(ACCOUNT_STATUS_SCHEMA)
            .unwrap();
        let now = Utc::now();
        legacy
            .record_account_usage(&account_usage(now, 25))
            .unwrap();
        let sample = LimitSample {
            fetched_at: now,
            used_percent: 25,
            resets_at: None,
        };
        let history = LimitHistory::from([("weekly".into(), vec![sample])]);
        legacy
            .record_provider(AccountProvider::Codex, "profile", now, &25, &history, false)
            .unwrap();
        legacy
            .record_provider(
                AccountProvider::Antigravity,
                "cli",
                now,
                &50,
                &LimitHistory::new(),
                false,
            )
            .unwrap();

        let scan = Transaction::new_unchecked(&scanner.connection, TransactionBehavior::Immediate)
            .unwrap();
        legacy
            .connection
            .busy_timeout(std::time::Duration::ZERO)
            .unwrap();
        assert!(
            legacy
                .record_provider(AccountProvider::Codex, "profile", now, &26, &history, false)
                .unwrap_err()
                .is_database_busy()
        );
        let accounts = AccountCache::open_or_create(&account_path, &usage_path).unwrap();
        assert_eq!(
            accounts.last_account_usage().unwrap(),
            legacy.last_account_usage().unwrap()
        );
        assert_eq!(
            accounts.weekly_usage_history(now).unwrap(),
            legacy.weekly_usage_history(now).unwrap()
        );
        assert_eq!(
            accounts
                .provider_history(AccountProvider::Codex, "profile", now)
                .unwrap(),
            history
        );
        for (provider, id, previous) in [
            (AccountProvider::Codex, "profile", 25),
            (AccountProvider::Antigravity, "cli", 50),
        ] {
            assert_eq!(
                accounts.provider_value::<i64>(provider, id).unwrap(),
                Some(previous)
            );
            accounts
                .record_provider(
                    provider,
                    id,
                    now,
                    &(previous + 1),
                    &LimitHistory::new(),
                    false,
                )
                .unwrap();
            assert_eq!(
                legacy.provider_value::<i64>(provider, id).unwrap(),
                Some(previous)
            );
        }
        scan.commit().unwrap();

        let restarted = AccountCache::open_or_create(&account_path, &usage_path).unwrap();
        assert_eq!(
            restarted
                .provider_value::<i64>(AccountProvider::Codex, "profile")
                .unwrap(),
            Some(26)
        );
        assert_eq!(
            restarted
                .provider_value::<i64>(AccountProvider::Antigravity, "cli")
                .unwrap(),
            Some(51)
        );
    }

    #[test]
    fn migrates_legacy_limits_and_merges_the_most_recent_sample_in_a_minute() {
        use crate::account::CodexRateLimitWindow;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.sqlite");
        let cache = AccountCache {
            connection: TokenEventCache::open_or_create(&path).unwrap().connection,
        };
        cache
            .connection
            .execute_batch(ACCOUNT_STATUS_SCHEMA)
            .unwrap();
        let now = Utc::now();
        let minute = DateTime::from_timestamp(now.timestamp().div_euclid(60) * 60, 0).unwrap();
        let legacy = CodexAccountUsage {
            five_hour_window: None,
            seven_day_window: Some(CodexRateLimitWindow {
                used_percent: 21,
                window_duration_minutes: 10_080,
                resets_at: now + Duration::days(5),
            }),
            fetched_at: minute,
            reset_credits: None,
        };
        cache.record_account_usage(&legacy).unwrap();
        cache
            .connection
            .execute_batch("DROP TABLE provider_account_status; DROP TABLE provider_limit_history;")
            .unwrap();
        drop(cache);
        let cache =
            AccountCache::open_or_create(&directory.path().join("accounts.sqlite"), &path).unwrap();
        let status = cache
            .provider_value::<LocalAccountStatus>(AccountProvider::Codex, "default")
            .unwrap()
            .unwrap();
        assert_eq!(status.limits.unwrap().windows[0].used_percent, 21);
        let newer = LimitSample {
            fetched_at: minute + Duration::seconds(1),
            used_percent: 40,
            resets_at: None,
        };
        let older = LimitSample {
            fetched_at: minute,
            used_percent: 2,
            resets_at: None,
        };
        cache
            .record_provider(
                AccountProvider::Codex,
                "default",
                now,
                &status.fetched_at,
                &LimitHistory::from([("weekly".into(), vec![newer.clone(), older])]),
                false,
            )
            .unwrap();
        assert_eq!(
            cache
                .provider_history(AccountProvider::Codex, "default", minute)
                .unwrap()["weekly"],
            [newer]
        );
    }

    #[test]
    fn weekly_history_keeps_latest_original_sample_and_survives_cache_clear_and_restart() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.sqlite");
        let accounts = directory.path().join("accounts.sqlite");
        let minute = DateTime::parse_from_rfc3339("2026-10-21T01:02:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let latest = account_usage(
            minute + Duration::seconds(59) + Duration::nanoseconds(123_456_789),
            42,
        );
        let next = account_usage(minute + Duration::minutes(1), 0);
        {
            let cache = AccountCache::open_or_create(&accounts, &path).unwrap();
            cache
                .record_weekly_usage(&account_usage(minute, 20))
                .unwrap();
            cache.record_weekly_usage(&latest).unwrap();
            cache
                .record_weekly_usage(&account_usage(minute + Duration::seconds(30), 30))
                .unwrap();
            cache.record_weekly_usage(&next).unwrap();
            TokenEventCache::open_or_create(&path)
                .unwrap()
                .clear()
                .unwrap();
        }
        let cache = AccountCache::open_or_create(&accounts, &path).unwrap();
        let history = cache.weekly_usage_history(minute).unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].fetched_at, latest.fetched_at);
        assert_eq!(history[0].used_percent, 42);
        assert_eq!(
            history[0].resets_at,
            latest.seven_day_window.unwrap().resets_at
        );
        assert_eq!(history[1].used_percent, 0);
    }

    #[test]
    fn weekly_history_retains_seven_days_and_never_synthesizes_missing_windows() {
        let directory = tempfile::tempdir().unwrap();
        let cache = AccountCache::open_or_create(
            &directory.path().join("accounts.sqlite"),
            &directory.path().join("cache.sqlite"),
        )
        .unwrap();
        let now = DateTime::parse_from_rfc3339("2026-10-21T01:02:30Z")
            .unwrap()
            .with_timezone(&Utc);
        let boundary = now - Duration::days(7);
        cache
            .record_weekly_usage(&account_usage(boundary - Duration::minutes(1), 10))
            .unwrap();
        cache
            .record_weekly_usage(&account_usage(boundary - Duration::seconds(20), 20))
            .unwrap();
        cache.record_weekly_usage(&account_usage(now, 40)).unwrap();
        let mut missing = account_usage(now + Duration::minutes(1), 0);
        missing.seven_day_window = None;
        cache.record_weekly_usage(&missing).unwrap();
        let history = cache.weekly_usage_history(boundary).unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].used_percent, 20);
        assert_eq!(history[1].used_percent, 40);
        assert_eq!(cache.weekly_usage_history(now).unwrap().len(), 1);
    }

    #[test]
    fn existing_cache_adds_history_without_changing_existing_data() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.sqlite");
        {
            let cache = TokenEventCache::open_or_create(&path).unwrap();
            insert_origin(&cache, "/existing/codex.jsonl", "codex");
            cache
                .connection()
                .execute("DROP TABLE weekly_usage_history", [])
                .unwrap();
        }
        let before = fs::read(&path).unwrap();
        TokenEventCache::validate_file_without_writing(&path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), before);
        TokenEventCache::mark_fixture_migrated(&path, "history-schema").unwrap();
        let cache = TokenEventCache::open_or_create(&path).unwrap();
        assert!(cache.has_migration_marker("history-schema").unwrap());
        assert!(
            cache
                .origin_file(OriginKind::LocalLog, "/existing/codex.jsonl")
                .unwrap()
                .is_some()
        );
        let accounts =
            AccountCache::open_or_create(&directory.path().join("accounts.sqlite"), &path).unwrap();
        assert!(
            accounts
                .weekly_usage_history(Utc::now())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn malformed_history_is_rejected_before_migrating_other_missing_tables() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.sqlite");
        {
            let cache = TokenEventCache::open_or_create(&path).unwrap();
            cache
                .connection()
                .execute_batch(
                    "DROP TABLE hermes_checkpoints;
                 DROP TABLE weekly_usage_history;
                 CREATE TABLE weekly_usage_history (minute TEXT);",
                )
                .unwrap();
        }
        let before = fs::read(&path).unwrap();
        assert!(matches!(
            TokenEventCache::open_or_create(&path),
            Err(CacheError::SchemaMismatch {
                table: "weekly_usage_history",
                ..
            })
        ));
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    fn insert_origin(cache: &TokenEventCache, path: &str, source: &str) {
        cache
            .connection()
            .execute(
                "INSERT INTO origin_files (
                    origin_kind, origin_path, source, file_size, modified_at, parser_version,
                    device_id, parse_error, event_count, first_event_at, last_event_at, scanned_at
                 ) VALUES ('local_log', ?1, ?2, 10, 1.0, ?3, 'mac-a', 0, 1, 1.0, 1.0, 1.0)",
                params![path, source, CACHE_PARSER_VERSION],
            )
            .unwrap();
    }

    #[test]
    fn reads_legacy_swift_json_without_reencoding_it() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.sqlite");
        let cache = TokenEventCache::open_or_create(&path).unwrap();
        insert_origin(&cache, "/removed/codex.jsonl", "codex");
        let event_json = br#"{"id":"event-a","source":"codex","timestamp":796608000.0,"deviceId":"mac-a","deviceName":"Mac A","projectPath":"/tmp/project","sessionId":"session-a","model":"gpt","usage":{"input":3,"cachedInput":2,"cacheCreation":0,"cacheRead":0,"output":1,"reasoning":0,"total":4},"rawFilePath":"/removed/codex.jsonl"}"#.to_vec();
        cache
            .insert_event_raw(&CachedEventRecord {
                origin_kind: "local_log".into(),
                origin_path: "/removed/codex.jsonl".into(),
                device_id: "mac-a".into(),
                event_id: "event-a".into(),
                timestamp: 1_774_915_200.0,
                source: "codex".into(),
                priority: 2,
                event_json: event_json.clone(),
            })
            .unwrap();

        let rows = cache
            .events_for_origin(OriginKind::LocalLog, "/removed/codex.jsonl")
            .unwrap();
        assert_eq!(rows[0].event_json, event_json);
        assert_eq!(rows[0].event_value().unwrap()["usage"]["cachedInput"], 2);
        assert_eq!(cache.events(None).unwrap()[0].usage.total, 4);
        assert_eq!(
            cache
                .events(DateTime::from_timestamp(1_774_915_199, 0))
                .unwrap()
                .len(),
            1
        );
        assert!(
            cache
                .events(DateTime::from_timestamp(1_774_915_201, 0))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn current_file_check_uses_only_origin_metadata() {
        let directory = tempfile::tempdir().unwrap();
        let cache =
            TokenEventCache::open_or_create(&directory.path().join("cache.sqlite")).unwrap();
        insert_origin(&cache, "/cached/codex.jsonl", "codex");
        let snapshot = FileSnapshot {
            path: "/cached/codex.jsonl".into(),
            source: Some(TokenSource::Codex),
            size: 10,
            modified_at: 1.0,
            device_id: Some("mac-a".into()),
        };

        assert!(cache.has_current_local_events(&snapshot).unwrap());
        assert!(
            !cache
                .has_current_local_events(&FileSnapshot {
                    size: 11,
                    ..snapshot
                })
                .unwrap()
        );
    }

    #[test]
    fn fixture_marker_preserves_removed_codex_history_and_hermes_checkpoint() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.sqlite");
        {
            let cache = TokenEventCache::open_or_create(&path).unwrap();
            insert_origin(&cache, "/removed/codex.jsonl", "codex");
            cache
                .insert_event_raw(&CachedEventRecord {
                    origin_kind: "local_log".into(),
                    origin_path: "/removed/codex.jsonl".into(),
                    device_id: "mac-a".into(),
                    event_id: "old-event".into(),
                    timestamp: 1.0,
                    source: "codex".into(),
                    priority: 2,
                    event_json: br#"{"id":"old-event","source":"codex","timestamp":-978307199.0,"deviceId":"mac-a","deviceName":"Mac A","projectPath":"/removed","sessionId":"old-session","model":"gpt","usage":{"input":10,"cachedInput":0,"cacheCreation":0,"cacheRead":0,"output":0,"reasoning":0,"total":10},"rawFilePath":"/removed/codex.jsonl"}"#.to_vec(),
                })
                .unwrap();
            cache
                .insert_hermes_checkpoint(&HermesCheckpoint {
                    origin_path: "/Library/Application Support/Hermes/hermes.db".into(),
                    device_id: "mac-a".into(),
                    session_id: "session-a".into(),
                    input_tokens: 10,
                    cache_write_tokens: 2,
                    cache_read_tokens: 3,
                    output_tokens: 4,
                    reasoning_tokens: 1,
                    event_sequence: 7,
                    updated_at: 99.0,
                })
                .unwrap();
        }

        TokenEventCache::mark_fixture_migrated(&path, "rust-v1").unwrap();
        let cache = TokenEventCache::open_or_create(&path).unwrap();
        assert!(cache.has_migration_marker("rust-v1").unwrap());
        assert_eq!(
            cache
                .events_for_origin(OriginKind::LocalLog, "/removed/codex.jsonl")
                .unwrap()[0]
                .event_id,
            "old-event"
        );
        assert_eq!(cache.events(None).unwrap()[0].usage.total, 10);
        assert_eq!(
            cache
                .hermes_checkpoints("/Library/Application Support/Hermes/hermes.db", "mac-a")
                .unwrap()[0]
                .event_sequence,
            7
        );
    }

    #[test]
    fn schema_mismatch_is_rejected_before_any_write() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("wrong.sqlite");
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute("CREATE TABLE origin_files (origin_kind TEXT)", [])
                .unwrap();
        }
        let before = fs::read(&path).unwrap();
        assert!(matches!(
            TokenEventCache::mark_fixture_migrated(&path, "must-not-write"),
            Err(CacheError::SchemaMismatch { .. })
        ));
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn existing_cache_keeps_the_multi_process_busy_timeout() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.sqlite");
        drop(TokenEventCache::open_or_create(&path).unwrap());
        let cache = TokenEventCache::open_or_create(&path).unwrap();
        let timeout: i64 = cache
            .connection()
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        assert_eq!(timeout, 5_000);
    }

    #[test]
    fn opens_pre_hermes_cache_additively_without_rewriting_existing_rows() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("pre-hermes.sqlite");
        let event_json = br#"{"id":"legacy-event","source":"codex","timestamp":-978306200.0,"deviceId":"mac-a","deviceName":"Mac A","projectPath":"/legacy/project","sessionId":"legacy-session","model":"gpt","usage":{"input":12,"cachedInput":0,"cacheCreation":0,"cacheRead":0,"output":0,"reasoning":0,"total":12},"rawFilePath":"/legacy/session.jsonl"}"#.to_vec();
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch(
                    "CREATE TABLE origin_files (
                        origin_kind TEXT NOT NULL, origin_path TEXT NOT NULL, source TEXT,
                        file_size INTEGER NOT NULL, modified_at REAL NOT NULL,
                        parser_version INTEGER NOT NULL, device_id TEXT, parse_error INTEGER NOT NULL,
                        event_count INTEGER NOT NULL, first_event_at REAL, last_event_at REAL,
                        scanned_at REAL NOT NULL, PRIMARY KEY (origin_kind, origin_path)
                     );
                     CREATE TABLE event_records (
                        origin_kind TEXT NOT NULL, origin_path TEXT NOT NULL, device_id TEXT NOT NULL,
                        event_id TEXT NOT NULL, timestamp REAL NOT NULL, source TEXT NOT NULL,
                        priority INTEGER NOT NULL, event_json BLOB NOT NULL,
                        PRIMARY KEY (origin_kind, origin_path, device_id, event_id)
                     );
                     CREATE INDEX idx_event_records_origin
                        ON event_records(origin_kind, origin_path);
                     CREATE INDEX idx_event_records_origin_time
                        ON event_records(origin_kind, origin_path, timestamp, event_id);
                     CREATE INDEX idx_event_records_timestamp ON event_records(timestamp);
                     CREATE INDEX idx_event_records_identity
                        ON event_records(device_id, event_id, priority);",
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO origin_files VALUES
                     ('local_log', '/legacy/session.jsonl', 'codex', 321, 1001.25, 3,
                      'mac-a', 0, 1, 1000.0, 1000.0, 1002.5)",
                    [],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO event_records VALUES
                     ('local_log', '/legacy/session.jsonl', 'mac-a', 'legacy-event',
                      1000.0, 'codex', 2, ?1)",
                    [&event_json],
                )
                .unwrap();
        }

        let before_validation = fs::read(&path).unwrap();
        TokenEventCache::validate_file_without_writing(&path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), before_validation);

        let cache = TokenEventCache::open_or_create(&path).unwrap();
        let origin = cache
            .origin_file(OriginKind::LocalLog, "/legacy/session.jsonl")
            .unwrap()
            .unwrap();
        assert_eq!(origin.file_size, 321);
        assert_eq!(origin.modified_at, 1001.25);
        assert_eq!(origin.parser_version, 3);
        assert_eq!(origin.first_event_at, Some(1000.0));
        assert_eq!(origin.last_event_at, Some(1000.0));
        assert_eq!(origin.scanned_at, 1002.5);
        assert_eq!(cache.events(None).unwrap()[0].usage.total, 12);
        assert_eq!(
            cache
                .events_for_origin(OriginKind::LocalLog, "/legacy/session.jsonl")
                .unwrap()[0]
                .event_json,
            event_json
        );

        let indexes = cache
            .connection()
            .prepare(
                "SELECT name FROM sqlite_master
                 WHERE type = 'index' AND name NOT LIKE 'sqlite_autoindex%'
                 ORDER BY name",
            )
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            indexes,
            [
                "idx_event_records_identity",
                "idx_event_records_origin",
                "idx_event_records_origin_time",
                "idx_event_records_source_status",
                "idx_event_records_timestamp",
                "idx_origin_files_rebuild",
                "idx_provider_limit_minute",
            ]
        );

        cache
            .insert_hermes_checkpoint(&HermesCheckpoint {
                origin_path: "/legacy/hermes.db".into(),
                device_id: "mac-a".into(),
                session_id: "hermes-session".into(),
                input_tokens: 5,
                cache_write_tokens: 1,
                cache_read_tokens: 2,
                output_tokens: 3,
                reasoning_tokens: 1,
                event_sequence: 4,
                updated_at: 1003.0,
            })
            .unwrap();
        assert_eq!(
            cache
                .hermes_checkpoints("/legacy/hermes.db", "mac-a")
                .unwrap()[0]
                .event_sequence,
            4
        );
    }

    #[test]
    fn malformed_hermes_table_is_not_treated_as_pre_hermes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("malformed-hermes.sqlite");
        {
            let source = TokenEventCache::open_or_create(&path).unwrap();
            source
                .connection()
                .execute_batch(
                    "DROP TABLE hermes_checkpoints;
                     CREATE TABLE hermes_checkpoints (origin_path TEXT);",
                )
                .unwrap();
        }
        let before = fs::read(&path).unwrap();
        assert!(matches!(
            TokenEventCache::open_or_create(&path),
            Err(CacheError::SchemaMismatch {
                table: "hermes_checkpoints",
                ..
            })
        ));
        assert_eq!(fs::read(&path).unwrap(), before);
    }
}
