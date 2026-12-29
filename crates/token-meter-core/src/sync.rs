use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::{
    SYNC_SCHEMA_VERSION,
    models::{TokenSource, TokenUsage},
};

pub type SyncUsage = TokenUsage;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct SyncLedgerRecord {
    pub schema_version: u32,
    pub device_id: String,
    pub device_name: String,
    pub event_id: String,
    #[serde(with = "canonical_timestamp")]
    pub timestamp: DateTime<Utc>,
    pub source: TokenSource,
    pub model: String,
    pub project_hash: String,
    pub session_hash: String,
    pub usage: SyncUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

impl SyncLedgerRecord {
    #[allow(clippy::too_many_arguments)]
    pub fn v2(
        device_id: String,
        device_name: String,
        event_id: String,
        timestamp: DateTime<Utc>,
        source: TokenSource,
        model: String,
        project_path: &str,
        session_id: &str,
        usage: SyncUsage,
    ) -> Self {
        Self {
            schema_version: SYNC_SCHEMA_VERSION,
            device_id,
            device_name,
            event_id,
            timestamp,
            source,
            model: if model.is_empty() {
                "Unknown".into()
            } else {
                model
            },
            project_hash: privacy_hash(project_path),
            session_hash: privacy_hash(session_id),
            usage,
            account_id: None,
        }
    }

    pub fn identity_key(&self) -> String {
        format!("{}|{}", self.device_id, self.event_id)
    }

    pub fn project_display_name(&self) -> String {
        display_hash("Project", &self.project_hash)
    }

    pub fn session_display_name(&self) -> String {
        display_hash("Session", &self.session_hash)
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LedgerRead {
    pub records: Vec<SyncLedgerRecord>,
    pub parse_error_count: usize,
    pub file_size: u64,
    pub modified_at: Option<SystemTime>,
    pub file_identity: Option<String>,
}

#[derive(Deserialize)]
struct LedgerSchema {
    schema_version: u32,
}

pub fn read_ledger(
    path: &Path,
    imported_after: Option<DateTime<Utc>>,
) -> Result<LedgerRead, SyncError> {
    if !path.exists() {
        return Ok(LedgerRead::default());
    }
    let mut is_cancelled = || false;
    with_ledger_lock(path, |_| {
        read_ledger_unlocked(path, 0, imported_after, &mut is_cancelled)
    })
}

pub fn read_ledger_cancelable(
    path: &Path,
    offset: u64,
    mut is_cancelled: impl FnMut() -> bool,
) -> Result<LedgerRead, SyncError> {
    with_ledger_lock(path, |_| {
        read_ledger_unlocked(path, offset, None, &mut is_cancelled)
    })
}

/// Only our own successful, metadata-checked append can skip reading the
/// complete prefix. Cloud copies and external changes must prove byte equality.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct VerifiedAppend {
    file_identity: String,
    file_size: u64,
    modified_at: SystemTime,
}

pub(crate) struct CachedPrefix<'a> {
    pub size: u64,
    pub fingerprints: &'a str,
    pub append: Option<&'a VerifiedAppend>,
}

/// Cache-only fingerprints of fixed-size byte ranges. The last partial block
/// is recomputed on append, without keeping any record data in the marker.
const FINGERPRINT_BLOCK: u64 = 4 * 1024 * 1024;
const HEX_LEN: usize = 64;

pub(crate) fn read_ledger_for_cache(
    path: &Path,
    prefix: Option<CachedPrefix<'_>>,
    is_cancelled: &mut impl FnMut() -> bool,
) -> Result<(LedgerRead, String, bool), SyncError> {
    with_ledger_lock(path, |boundary| {
        let (mut file, identity) = open_regular_nofollow(path, OpenOptions::new().read(true))?;
        boundary.validate_target(path, Some(identity))?;
        let metadata = file.metadata()?;
        let size = metadata.len();
        let current = VerifiedAppend {
            file_identity: identity.cache_token(),
            file_size: size,
            modified_at: metadata.modified()?,
        };
        let mut hashes = String::new();
        let mut offset = 0;
        if let Some(old) = prefix.filter(|old| {
            old.size <= size
                && old.fingerprints.len() == old.size.div_ceil(FINGERPRINT_BLOCK) as usize * HEX_LEN
                && old.fingerprints.bytes().all(|b| b.is_ascii_hexdigit())
        }) {
            if old.append == Some(&current) {
                offset = old.size;
                let complete = (offset / FINGERPRINT_BLOCK) as usize * HEX_LEN;
                hashes.push_str(&old.fingerprints[..complete]);
            } else {
                hash_blocks(&mut file, old.size, &mut hashes, is_cancelled)?;
                if hashes == old.fingerprints {
                    offset = old.size;
                }
                if old.size != size && !old.size.is_multiple_of(FINGERPRINT_BLOCK) {
                    hashes.truncate(hashes.len() - HEX_LEN);
                }
            }
        }
        hash_blocks(&mut file, size, &mut hashes, is_cancelled)?;
        let mut delta = offset > 0;
        let ledger = if offset == size && delta {
            LedgerRead {
                file_size: size,
                file_identity: Some(current.file_identity),
                modified_at: Some(current.modified_at),
                ..LedgerRead::default()
            }
        } else {
            match read_ledger_file(&mut file, offset, None, is_cancelled) {
                Err(SyncError::RequiresFullRead) if delta => {
                    delta = false;
                    read_ledger_file(&mut file, 0, None, is_cancelled)?
                }
                result => result?,
            }
        };
        let end = file.metadata()?;
        boundary.validate_target(path, Some(identity))?;
        if end.len() != size || end.modified()? != current.modified_at {
            return Err(identity_changed("sync ledger changed during read").into());
        }
        Ok((ledger, hashes, delta))
    })
}

fn hash_blocks(
    file: &mut fs::File,
    size: u64,
    hashes: &mut String,
    is_cancelled: &mut impl FnMut() -> bool,
) -> Result<(), SyncError> {
    use std::fmt::Write as _;
    let start = (hashes.len() / HEX_LEN) as u64 * FINGERPRINT_BLOCK;
    if start >= size {
        return Ok(());
    }
    file.seek(SeekFrom::Start(start))?;
    let mut remaining = size - start;
    let mut bytes = vec![0; remaining.min(FINGERPRINT_BLOCK) as usize];
    while remaining > 0 {
        if is_cancelled() {
            return Err(SyncError::Cancelled);
        }
        let len = remaining.min(FINGERPRINT_BLOCK) as usize;
        file.read_exact(&mut bytes[..len])?;
        for byte in Sha256::digest(&bytes[..len]) {
            write!(hashes, "{byte:02x}").expect("writing into a String");
        }
        remaining -= len as u64;
    }
    Ok(())
}

pub(crate) fn verified_ledger_snapshot(
    path: &Path,
) -> Result<(PathBuf, u64, SystemTime, String), SyncError> {
    verified_ledger_snapshot_with(path, || Ok(()))
}

pub(crate) fn dataless_ledger_snapshot(
    path: &Path,
) -> Result<Option<(PathBuf, u64, SystemTime, String)>, SyncError> {
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt as MacMetadataExt;
        use std::os::unix::fs::MetadataExt as UnixMetadataExt;

        let first = fs::symlink_metadata(path)?;
        if !first.is_file() || !macos_dataless_flags(first.st_flags()) {
            return Ok(None);
        }
        let first_identity = FileIdentity(first.dev(), first.ino());
        let boundary = LedgerBoundary::open_existing(path)?;
        boundary.validate(path)?;
        let current = fs::symlink_metadata(path)?;
        if !current.is_file()
            || !macos_dataless_flags(current.st_flags())
            || FileIdentity(current.dev(), current.ino()) != first_identity
        {
            return Err(identity_changed(
                "dataless sync ledger changed while its metadata was read",
            )
            .into());
        }
        boundary.validate(path)?;
        let name = path.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "sync ledger name is missing")
        })?;
        Ok(Some((
            boundary.canonical_devices.join(name),
            current.len(),
            current.modified()?,
            first_identity.cache_token(),
        )))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        Ok(None)
    }
}

#[cfg(target_os = "macos")]
fn macos_dataless_flags(flags: u32) -> bool {
    const SF_DATALESS: u32 = 0x4000_0000;
    flags & SF_DATALESS != 0
}

pub(crate) fn verified_direct_ledger_paths(devices: &Path) -> io::Result<Vec<PathBuf>> {
    verified_direct_ledger_paths_with(devices, || Ok(()))
}

fn verified_direct_ledger_paths_with(
    devices: &Path,
    after_validation: impl FnOnce() -> io::Result<()>,
) -> io::Result<Vec<PathBuf>> {
    verified_direct_paths(devices, "devices", "jsonl", after_validation)
}

pub(crate) fn verified_direct_paths(
    devices: &Path,
    collection: &str,
    extension: &str,
    after_validation: impl FnOnce() -> io::Result<()>,
) -> io::Result<Vec<PathBuf>> {
    let probe = devices.join(".enumeration");
    let boundary = match LedgerBoundary::open_collection(&probe, false, collection) {
        Ok(boundary) => boundary,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let root = devices.parent().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "sync root is missing")
            })?;
            let (_root_file, root_identity) = open_directory_nofollow(root)?;
            ensure_path_identity(devices, None)?;
            ensure_node_identity(root, NodeKind::Directory, root_identity)?;
            ensure_path_identity(devices, None)?;
            return Ok(Vec::new());
        }
        Err(error) => return Err(error),
    };
    boundary.validate(&probe)?;
    after_validation()?;
    let mut paths = Vec::new();
    for entry in fs::read_dir(devices)? {
        let entry = entry?;
        if !entry.file_name().to_string_lossy().starts_with('.')
            && entry
                .path()
                .extension()
                .is_some_and(|value| value == extension)
            && entry.file_type()?.is_file()
        {
            paths.push(entry.path());
        }
    }
    boundary.validate(&probe)?;
    paths.sort();
    Ok(paths)
}

pub(crate) fn limit_file_stamp(path: &Path) -> Result<Option<String>, SyncError> {
    let boundary = LedgerBoundary::open_collection(path, false, "limits")?;
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt;
        let metadata = fs::symlink_metadata(path)?;
        if metadata.is_file() && macos_dataless_flags(metadata.st_flags()) {
            boundary.validate(path)?;
            return Ok(None);
        }
    }
    let (file, identity) = open_regular_nofollow(path, OpenOptions::new().read(true))?;
    let metadata = file.metadata()?;
    boundary.validate_target(path, Some(identity))?;
    Ok(Some(format!(
        "{}:{}:{:?}",
        identity.cache_token(),
        metadata.len(),
        metadata.modified()?
    )))
}

pub(crate) fn read_limit_file(path: &Path, max_bytes: u64) -> Result<Option<Vec<u8>>, SyncError> {
    let boundary = LedgerBoundary::open_collection(path, false, "limits")?;
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt;
        let metadata = fs::symlink_metadata(path)?;
        if metadata.is_file() && macos_dataless_flags(metadata.st_flags()) {
            boundary.validate(path)?;
            return Ok(None);
        }
    }
    let (file, identity) = open_regular_nofollow(path, OpenOptions::new().read(true))?;
    boundary.validate_target(path, Some(identity))?;
    let mut data = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut data)?;
    boundary.validate_target(path, Some(identity))?;
    Ok((data.len() as u64 <= max_bytes).then_some(data))
}

pub(crate) fn write_limit_file(path: &Path, data: &[u8]) -> Result<(), SyncError> {
    let boundary = LedgerBoundary::open_collection(path, true, "limits")?;
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt;
        if fs::symlink_metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && macos_dataless_flags(metadata.st_flags()))
        {
            return Ok(());
        }
    }
    let existing = open_optional_regular_replace_probe(path)?;
    replace_sync_file(
        path,
        existing,
        &boundary,
        || Ok(()),
        |file| Ok(file.write_all(data)?),
    )
}

fn verified_ledger_snapshot_with(
    path: &Path,
    after_open: impl FnOnce() -> io::Result<()>,
) -> Result<(PathBuf, u64, SystemTime, String), SyncError> {
    let boundary = LedgerBoundary::open_existing(path)?;
    let mut options = OpenOptions::new();
    options.read(true);
    let (file, identity) = open_regular_nofollow(path, &mut options)?;
    after_open()?;
    boundary.validate_target(path, Some(identity))?;
    let canonical = fs::canonicalize(path)?;
    let metadata = file.metadata()?;
    boundary.validate_target(path, Some(identity))?;
    Ok((
        canonical,
        metadata.len(),
        metadata.modified()?,
        identity.cache_token(),
    ))
}

fn read_ledger_unlocked(
    path: &Path,
    offset: u64,
    imported_after: Option<DateTime<Utc>>,
    is_cancelled: &mut impl FnMut() -> bool,
) -> Result<LedgerRead, SyncError> {
    let mut options = OpenOptions::new();
    options.read(true);
    let (mut file, _) = open_regular_nofollow(path, &mut options)?;
    read_ledger_file(&mut file, offset, imported_after, is_cancelled)
}

fn read_ledger_file(
    file: &mut fs::File,
    offset: u64,
    imported_after: Option<DateTime<Utc>>,
    is_cancelled: &mut impl FnMut() -> bool,
) -> Result<LedgerRead, SyncError> {
    let metadata = file.metadata()?;
    let file_identity = node_identity(file, NodeKind::File)?.cache_token();
    if offset > metadata.len() {
        return Err(SyncError::RequiresFullRead);
    }
    let mut start = offset;
    if offset > 0 {
        let mut boundary = [0];
        if offset < metadata.len() {
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut boundary)?;
            if boundary[0] == b'\n' {
                start += 1;
            } else {
                file.seek(SeekFrom::Start(offset - 1))?;
                file.read_exact(&mut boundary)?;
                if boundary[0] != b'\n' {
                    return Err(SyncError::RequiresFullRead);
                }
            }
        } else {
            file.seek(SeekFrom::Start(offset - 1))?;
            file.read_exact(&mut boundary)?;
            if boundary[0] != b'\n' {
                return Err(SyncError::RequiresFullRead);
            }
        }
    }
    file.seek(SeekFrom::Start(start))?;
    let mut records = Vec::new();
    let mut parse_error_count = 0;
    for line in BufReader::new(file).lines() {
        if is_cancelled() {
            return Err(SyncError::Cancelled);
        }
        let line = match line {
            Ok(line) => line,
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                parse_error_count += 1;
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<SyncLedgerRecord>(&line) {
            Ok(record) if matches!(record.schema_version, 1 | SYNC_SCHEMA_VERSION) => {
                records.push(record)
            }
            Ok(_) | Err(_) => parse_error_count += 1,
        }
    }
    let mut records = deduplicated(records);
    if let Some(cutoff) = imported_after {
        records.retain(|record| record.timestamp >= cutoff);
    }
    Ok(LedgerRead {
        records,
        parse_error_count,
        file_size: metadata.len(),
        modified_at: metadata.modified().ok(),
        file_identity: Some(file_identity),
    })
}

pub fn requires_local_ledger_replacement(path: &Path) -> Result<bool, SyncError> {
    requires_local_ledger_replacement_cancelable(path, || false)
}

pub fn requires_local_ledger_replacement_cancelable(
    path: &Path,
    mut is_cancelled: impl FnMut() -> bool,
) -> Result<bool, SyncError> {
    if !path.exists() {
        return Ok(true);
    }
    with_ledger_lock(path, |_| {
        requires_local_ledger_replacement_unlocked(path, &mut is_cancelled)
    })
}

fn requires_local_ledger_replacement_unlocked(
    path: &Path,
    is_cancelled: &mut impl FnMut() -> bool,
) -> Result<bool, SyncError> {
    let mut options = OpenOptions::new();
    options.read(true);
    let (mut file, _) = open_regular_nofollow(path, &mut options)?;
    requires_local_ledger_replacement_file(&mut file, is_cancelled)
}

fn requires_local_ledger_replacement_file(
    file: &mut fs::File,
    is_cancelled: &mut impl FnMut() -> bool,
) -> Result<bool, SyncError> {
    file.seek(SeekFrom::Start(0))?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut replace = false;
    while reader.read_until(b'\n', &mut line)? != 0 {
        if is_cancelled() {
            return Err(SyncError::Cancelled);
        }
        if let Ok(schema) = serde_json::from_slice::<LedgerSchema>(&line) {
            if schema.schema_version > SYNC_SCHEMA_VERSION {
                return Err(SyncError::UnsupportedSchemaVersion {
                    found: schema.schema_version,
                    supported: SYNC_SCHEMA_VERSION,
                });
            }
            if schema.schema_version == 1 {
                replace = true;
            }
        }
        line.clear();
    }
    Ok(replace)
}

/// Updates one device ledger while holding the same cross-process lock for the
/// legacy decision, existing-record snapshot, and final rewrite or append.
pub fn write_local_ledger_v2(
    path: &Path,
    records: impl IntoIterator<Item = SyncLedgerRecord>,
    replace_existing: bool,
    is_cancelled: impl FnMut() -> bool,
) -> Result<usize, SyncError> {
    write_local_ledger_v2_cached(path, records, replace_existing, None, is_cancelled)
}

pub fn write_local_ledger_v2_cached(
    path: &Path,
    records: impl IntoIterator<Item = SyncLedgerRecord>,
    replace_existing: bool,
    cached: Option<(u64, f64, String, HashSet<String>)>,
    is_cancelled: impl FnMut() -> bool,
) -> Result<usize, SyncError> {
    write_and_track_append(path, records, replace_existing, cached, is_cancelled)
        .map(|(count, _)| count)
}

pub(crate) fn write_and_track_append(
    path: &Path,
    records: impl IntoIterator<Item = SyncLedgerRecord>,
    replace_existing: bool,
    cached: Option<(u64, f64, String, HashSet<String>)>,
    mut is_cancelled: impl FnMut() -> bool,
) -> Result<(usize, Option<VerifiedAppend>), SyncError> {
    with_ledger_lock(path, |boundary| {
        let records = sorted_v2_records(records)?;
        if records.is_empty() {
            return Ok((0, None));
        }
        if !replace_existing && let Some(cached) = cached {
            return append_new_v2_records_unlocked(
                path,
                records,
                Some(cached),
                &mut is_cancelled,
                boundary,
            );
        }
        let (existing, replace_legacy) = local_ledger_state(path, &mut is_cancelled)?;
        if replace_existing || replace_legacy {
            if is_cancelled() {
                return Err(SyncError::Cancelled);
            }
            rewrite_local_ledger_v2_unlocked(path, &records, existing, boundary)?;
            Ok((records.len(), None))
        } else {
            drop(existing);
            append_new_v2_records_unlocked(path, records, None, &mut is_cancelled, boundary)
        }
    })
}

pub fn rewrite_local_ledger_v2(
    path: &Path,
    records: impl IntoIterator<Item = SyncLedgerRecord>,
) -> Result<usize, SyncError> {
    let records = sorted_v2_records(records)?;
    if records.is_empty() {
        return Ok(0);
    }
    with_ledger_lock(path, |boundary| {
        let (existing, _) = local_ledger_state(path, &mut || false)?;
        rewrite_local_ledger_v2_unlocked(path, &records, existing, boundary)
    })?;
    Ok(records.len())
}

fn rewrite_local_ledger_v2_unlocked(
    path: &Path,
    records: &[SyncLedgerRecord],
    existing: Option<OpenedLedger>,
    boundary: &LedgerBoundary,
) -> Result<(), SyncError> {
    rewrite_local_ledger_v2_unlocked_with(path, records, existing, boundary, || Ok(()))
}

fn rewrite_local_ledger_v2_unlocked_with(
    path: &Path,
    records: &[SyncLedgerRecord],
    existing: Option<OpenedLedger>,
    boundary: &LedgerBoundary,
    before_replace: impl FnOnce() -> Result<(), SyncError>,
) -> Result<(), SyncError> {
    replace_sync_file(path, existing, boundary, before_replace, |file| {
        write_lines(file, records)
    })
}

fn replace_sync_file(
    path: &Path,
    existing: Option<OpenedLedger>,
    boundary: &LedgerBoundary,
    before_replace: impl FnOnce() -> Result<(), SyncError>,
    write: impl FnOnce(&mut fs::File) -> Result<(), SyncError>,
) -> Result<(), SyncError> {
    let expected_identity = existing.as_ref().map(|opened| opened.identity);
    let temp = temporary_sibling(path);
    #[cfg(target_os = "windows")]
    let mut owned_temp_identity = None;
    #[cfg(target_os = "macos")]
    let mut owned_temp_identity = None;
    #[cfg(target_os = "macos")]
    let mut namespace_mutated = false;
    let result = (|| -> Result<(), SyncError> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        boundary.validate_target(path, expected_identity)?;
        let (mut file, temp_identity) = open_regular_nofollow(&temp, &mut options)?;
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            owned_temp_identity = Some(temp_identity);
        }
        boundary.validate_target(&temp, Some(temp_identity))?;
        write(&mut file)?;
        file.sync_all()?;
        #[cfg(target_os = "macos")]
        let temp_probe = OpenedLedger {
            file,
            identity: temp_identity,
        };
        #[cfg(not(target_os = "macos"))]
        drop(file);
        #[cfg(target_os = "macos")]
        let observed_temp_identity = temp_probe.identity;
        #[cfg(not(target_os = "macos"))]
        let observed_temp_identity = current_replace_compatible_identity(&temp)?;
        if observed_temp_identity != temp_identity {
            return Err(identity_changed("temporary sync ledger changed after writing").into());
        }
        boundary.validate_target(path, expected_identity)?;
        boundary.validate_target(&temp, Some(temp_identity))?;
        before_replace()?;
        #[cfg(target_os = "macos")]
        replace_ledger_identity_bound(
            &temp,
            path,
            &temp_probe,
            existing.as_ref(),
            boundary,
            &mut namespace_mutated,
        )?;
        #[cfg(target_os = "windows")]
        replace_ledger_identity_bound(
            &temp,
            path,
            observed_temp_identity,
            existing.as_ref(),
            boundary,
        )?;
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        replace_ledger_identity_bound(
            &temp,
            path,
            observed_temp_identity,
            existing.as_ref(),
            boundary,
        )?;
        Ok(())
    })();
    #[cfg(target_os = "macos")]
    if result.is_err()
        && !namespace_mutated
        && let Some(identity) = owned_temp_identity
    {
        let _ = remove_checked_temp(boundary, &temp, identity);
    }
    #[cfg(target_os = "windows")]
    if result.is_err()
        && let Some(identity) = owned_temp_identity
    {
        let _ = remove_exact_leaf(boundary, &temp, identity);
    }
    result
}

#[cfg(target_os = "macos")]
fn replace_ledger_identity_bound(
    temp: &Path,
    destination: &Path,
    temp_probe: &OpenedLedger,
    existing: Option<&OpenedLedger>,
    boundary: &LedgerBoundary,
    namespace_mutated: &mut bool,
) -> Result<(), SyncError> {
    let temp_identity = temp_probe.identity;
    if let Some(existing) = existing {
        renameatx(boundary, temp, destination, libc::RENAME_SWAP)?;
        *namespace_mutated = true;
        let destination_after = open_regular_replace_probe(destination)?;
        let displaced_after = open_regular_replace_probe(temp)?;
        if destination_after.identity == temp_identity
            && displaced_after.identity == existing.identity
        {
            remove_checked_temp(boundary, temp, existing.identity)?;
            return Ok(());
        }

        boundary.validate_target(destination, Some(destination_after.identity))?;
        boundary.validate_target(temp, Some(displaced_after.identity))?;
        renameatx(boundary, temp, destination, libc::RENAME_SWAP)?;
        boundary.validate_target(destination, Some(displaced_after.identity))?;
        boundary.validate_target(temp, Some(destination_after.identity))?;
        if destination_after.identity == temp_identity {
            remove_checked_temp(boundary, temp, temp_identity)?;
        }
        return Err(identity_changed("sync ledger destination changed during replacement").into());
    }

    renameatx(boundary, temp, destination, libc::RENAME_EXCL)?;
    *namespace_mutated = true;
    boundary.validate_target(destination, Some(temp_identity))?;
    boundary._devices_file.sync_all()?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn remove_checked_temp(
    boundary: &LedgerBoundary,
    path: &Path,
    expected: FileIdentity,
) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    boundary.validate(path)?;
    let opened = open_regular_replace_probe(path)?;
    if opened.identity != expected {
        return Err(identity_changed(
            "temporary sync ledger identity changed before cleanup",
        ));
    }
    boundary.validate_target(path, Some(expected))?;
    let leaf = leaf_cstring(path)?;
    // ponytail: this relies on the agreed non-malicious cloud-writer boundary for our unique leaf.
    // SAFETY: the checked leaf is relative to the verified, held devices directory handle.
    if unsafe { libc::unlinkat(boundary._devices_file.as_raw_fd(), leaf.as_ptr(), 0) } == -1 {
        return Err(io::Error::last_os_error());
    }
    boundary._devices_file.sync_all()
}

#[cfg(target_os = "macos")]
fn renameatx(
    boundary: &LedgerBoundary,
    source: &Path,
    destination: &Path,
    flags: libc::c_uint,
) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    let source = leaf_cstring(source)?;
    let destination = leaf_cstring(destination)?;
    // SAFETY: both names are direct NUL-terminated leaves relative to the held devices dirfd.
    if unsafe {
        libc::renameatx_np(
            boundary._devices_file.as_raw_fd(),
            source.as_ptr(),
            boundary._devices_file.as_raw_fd(),
            destination.as_ptr(),
            flags,
        )
    } == -1
    {
        Err(map_race_safe_rename_error(io::Error::last_os_error()))
    } else {
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn map_race_safe_rename_error(error: io::Error) -> io::Error {
    if error.raw_os_error() == Some(libc::ENOTSUP) || error.raw_os_error() == Some(libc::EOPNOTSUPP)
    {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "race-safe sync ledger replacement is unsupported by this filesystem",
        )
    } else {
        error
    }
}

#[cfg(target_os = "windows")]
fn replace_ledger_identity_bound(
    temp: &Path,
    destination: &Path,
    temp_identity: FileIdentity,
    existing: Option<&OpenedLedger>,
    boundary: &LedgerBoundary,
) -> Result<(), SyncError> {
    let Some(existing) = existing else {
        fs::rename(temp, destination)?;
        let destination_after = open_regular_replace_probe(destination)?;
        if destination_after.identity != temp_identity {
            return Err(
                identity_changed("sync ledger destination changed during replacement").into(),
            );
        }
        boundary.validate_target(destination, Some(temp_identity))?;
        return Ok(());
    };
    let existing_identity = existing.identity;

    let backup = recovery_sibling(destination, "backup");
    boundary.validate_target(&backup, None)?;
    replace_file_windows(temp, destination, &backup)?;
    let destination_after = open_regular_replace_probe(destination)?;
    let displaced_after = open_regular_replace_probe(&backup)?;
    if destination_after.identity == temp_identity && displaced_after.identity == existing_identity
    {
        remove_exact_leaf(boundary, &backup, existing_identity)?;
        return Ok(());
    }

    let rollback = recovery_sibling(destination, "rollback");
    boundary.validate_target(&rollback, None)?;
    let destination_identity = destination_after.identity;
    let displaced_identity = displaced_after.identity;
    boundary.validate_target(destination, Some(destination_identity))?;
    boundary.validate_target(&backup, Some(displaced_identity))?;
    drop(destination_after);
    drop(displaced_after);
    replace_file_windows(&backup, destination, &rollback)?;
    boundary.validate_target(destination, Some(displaced_identity))?;
    boundary.validate_target(&rollback, Some(destination_identity))?;
    if destination_identity == temp_identity {
        remove_exact_leaf(boundary, &rollback, temp_identity)?;
    }
    Err(identity_changed("sync ledger destination changed during replacement").into())
}

#[cfg(target_os = "windows")]
fn replace_file_windows(replacement: &Path, destination: &Path, backup: &Path) -> io::Result<()> {
    use std::{os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;

    let replacement = replacement
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let destination = destination
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let backup = backup
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    // SAFETY: all three paths are valid NUL-terminated UTF-16 buffers for this call.
    if unsafe {
        ReplaceFileW(
            destination.as_ptr(),
            replacement.as_ptr(),
            backup.as_ptr(),
            0,
            ptr::null(),
            ptr::null(),
        )
    } == 0
    {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn replace_ledger_identity_bound(
    temp: &Path,
    destination: &Path,
    temp_identity: FileIdentity,
    _: Option<&OpenedLedger>,
    boundary: &LedgerBoundary,
) -> Result<(), SyncError> {
    fs::rename(temp, destination)?;
    boundary.validate_target(destination, Some(temp_identity))?;
    boundary._devices_file.sync_all()?;
    Ok(())
}

fn identity_changed(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

pub fn append_new_v2_records(
    path: &Path,
    candidates: impl IntoIterator<Item = SyncLedgerRecord>,
) -> Result<usize, SyncError> {
    let candidates = sorted_v2_records(candidates)?;
    with_ledger_lock(path, |boundary| {
        append_new_v2_records_unlocked(path, candidates, None, &mut || false, boundary)
            .map(|(count, _)| count)
    })
}

fn append_new_v2_records_unlocked(
    path: &Path,
    candidates: Vec<SyncLedgerRecord>,
    cached: Option<(u64, f64, String, HashSet<String>)>,
    is_cancelled: &mut impl FnMut() -> bool,
    boundary: &LedgerBoundary,
) -> Result<(usize, Option<VerifiedAppend>), SyncError> {
    let mut options = OpenOptions::new();
    options.read(true).append(true);
    let mut file = open_optional_regular_nofollow(path, &mut options)?;
    let mut matched = false;
    let existing_keys = if let Some((file, identity)) = file.as_mut() {
        boundary.validate_target(path, Some(*identity))?;
        if let Some((size, modified_at, cached_identity, keys)) = cached
            && metadata_matches(&file.metadata()?, size, modified_at)
            && identity.cache_token() == cached_identity
        {
            matched = true;
            keys
        } else {
            if requires_local_ledger_replacement_file(file, &mut *is_cancelled)? {
                return Err(SyncError::LegacyLedgerRequiresReplacement);
            }
            read_ledger_file(file, 0, None, &mut *is_cancelled)?
                .records
                .into_iter()
                .map(|record| record.identity_key())
                .collect::<HashSet<_>>()
        }
    } else {
        HashSet::new()
    };
    let candidates = candidates
        .into_iter()
        .filter(|record| !existing_keys.contains(&record.identity_key()))
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        return Ok((0, None));
    }
    if is_cancelled() {
        return Err(SyncError::Cancelled);
    }
    let (mut file, identity) = match file {
        Some((file, identity)) => (file, identity),
        None => {
            boundary.validate_target(path, None)?;
            let mut options = OpenOptions::new();
            options.read(true).append(true).create_new(true);
            open_regular_nofollow(path, &mut options)?
        }
    };
    boundary.validate_target(path, Some(identity))?;
    let length = file.metadata()?.len();
    if length > 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut final_byte = [0];
        file.read_exact(&mut final_byte)?;
        if final_byte[0] != b'\n' {
            file.write_all(b"\n")?;
        }
        file.seek(SeekFrom::End(0))?;
    }
    write_lines(&mut file, &candidates)?;
    file.sync_data()?;
    boundary.validate_target(path, Some(identity))?;
    let append = if matched {
        let metadata = file.metadata()?;
        Some(VerifiedAppend {
            file_identity: identity.cache_token(),
            file_size: metadata.len(),
            modified_at: metadata.modified()?,
        })
    } else {
        None
    };
    Ok((candidates.len(), append))
}

fn metadata_matches(metadata: &fs::Metadata, size: u64, modified_at: f64) -> bool {
    metadata.len() == size
        && metadata.modified().is_ok_and(|modified| {
            modified
                .duration_since(UNIX_EPOCH)
                .is_ok_and(|value| (value.as_secs_f64() - modified_at).abs() < 0.000_001)
        })
}

pub fn privacy_hash(value: &str) -> String {
    if value.is_empty() || value == "Unknown" {
        return "unknown".into();
    }
    Sha256::digest(value.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn safe_device_file_name(device_id: &str) -> String {
    let name = device_id
        .chars()
        .map(|character| {
            if character.is_alphanumeric() || matches!(character, '-' | '_') {
                character
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_owned();
    if name.is_empty() {
        "device".into()
    } else {
        name
    }
}

fn sorted_v2_records(
    records: impl IntoIterator<Item = SyncLedgerRecord>,
) -> Result<Vec<SyncLedgerRecord>, SyncError> {
    let mut by_key = BTreeMap::new();
    for mut record in records {
        if record.device_id.is_empty() || record.event_id.is_empty() {
            return Err(SyncError::MissingIdentity);
        }
        record.schema_version = SYNC_SCHEMA_VERSION;
        by_key.insert(record.identity_key(), record);
    }
    let mut records = by_key.into_values().collect::<Vec<_>>();
    records.sort_by(|left, right| {
        left.timestamp
            .cmp(&right.timestamp)
            .then_with(|| left.event_id.cmp(&right.event_id))
    });
    Ok(records)
}

fn deduplicated(records: Vec<SyncLedgerRecord>) -> Vec<SyncLedgerRecord> {
    let mut seen = HashSet::new();
    records
        .into_iter()
        .filter(|record| seen.insert(record.identity_key()))
        .collect()
}

fn write_lines(writer: &mut impl Write, records: &[SyncLedgerRecord]) -> Result<(), SyncError> {
    for record in records {
        // serde_json::Map is key-sorted by default, matching Swift's .sortedKeys output.
        let mut line = serde_json::to_vec(&serde_json::to_value(record)?)?;
        line.push(b'\n');
        writer.write_all(&line)?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileIdentity(u64, u64);

impl FileIdentity {
    fn cache_token(self) -> String {
        format!("{:016x}:{:016x}", self.0, self.1)
    }
}

struct OpenedLedger {
    file: fs::File,
    identity: FileIdentity,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum NodeKind {
    File,
    Directory,
}

struct LedgerBoundary {
    root_path: PathBuf,
    devices_path: PathBuf,
    canonical_root: PathBuf,
    canonical_devices: PathBuf,
    root_identity: FileIdentity,
    devices_identity: FileIdentity,
    _root_file: fs::File,
    _devices_file: fs::File,
}

impl LedgerBoundary {
    fn open(ledger_path: &Path) -> io::Result<Self> {
        Self::open_with(ledger_path, true)
    }

    fn open_existing(ledger_path: &Path) -> io::Result<Self> {
        Self::open_with(ledger_path, false)
    }

    fn open_with(ledger_path: &Path, create_devices: bool) -> io::Result<Self> {
        Self::open_collection(ledger_path, create_devices, "devices")
    }

    fn open_collection(
        ledger_path: &Path,
        create_devices: bool,
        collection: &str,
    ) -> io::Result<Self> {
        let devices_path = ledger_path.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "sync ledger must be a direct child of a devices directory",
            )
        })?;
        if devices_path.file_name() != Some(std::ffi::OsStr::new(collection)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "sync ledger must be a direct child of a devices directory",
            ));
        }
        let root_path = devices_path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));

        let (root_file, root_identity) = open_directory_nofollow(root_path)?;
        ensure_node_identity(root_path, NodeKind::Directory, root_identity)?;
        if create_devices {
            match fs::create_dir(devices_path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        ensure_node_identity(root_path, NodeKind::Directory, root_identity)?;
        let (devices_file, devices_identity) = open_directory_nofollow(devices_path)?;

        let boundary = Self {
            root_path: root_path.to_path_buf(),
            devices_path: devices_path.to_path_buf(),
            canonical_root: fs::canonicalize(root_path)?,
            canonical_devices: fs::canonicalize(devices_path)?,
            root_identity,
            devices_identity,
            _root_file: root_file,
            _devices_file: devices_file,
        };
        boundary.validate(ledger_path)?;
        Ok(boundary)
    }

    fn validate(&self, ledger_path: &Path) -> io::Result<()> {
        if ledger_path.parent() != Some(self.devices_path.as_path()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "sync ledger escaped its devices directory",
            ));
        }
        ensure_node_identity(&self.root_path, NodeKind::Directory, self.root_identity)?;
        ensure_node_identity(
            &self.devices_path,
            NodeKind::Directory,
            self.devices_identity,
        )?;

        let canonical_root = fs::canonicalize(&self.root_path)?;
        let canonical_devices = fs::canonicalize(&self.devices_path)?;
        if canonical_root != self.canonical_root
            || canonical_devices != self.canonical_devices
            || canonical_devices.parent() != Some(canonical_root.as_path())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "sync devices directory escaped its root",
            ));
        }

        ensure_node_identity(&self.root_path, NodeKind::Directory, self.root_identity)?;
        ensure_node_identity(
            &self.devices_path,
            NodeKind::Directory,
            self.devices_identity,
        )
    }

    fn validate_target(
        &self,
        target: &Path,
        expected_identity: Option<FileIdentity>,
    ) -> io::Result<()> {
        self.validate(target)?;
        ensure_path_identity(target, expected_identity)?;
        self.validate(target)
    }
}

fn local_ledger_state(
    path: &Path,
    is_cancelled: &mut impl FnMut() -> bool,
) -> Result<(Option<OpenedLedger>, bool), SyncError> {
    let Some(mut opened) = open_optional_regular_replace_probe(path)? else {
        return Ok((None, false));
    };
    let replace = requires_local_ledger_replacement_file(&mut opened.file, is_cancelled)?;
    Ok((Some(opened), replace))
}

fn open_optional_regular_replace_probe(path: &Path) -> io::Result<Option<OpenedLedger>> {
    match open_regular_replace_probe(path) {
        Ok(opened) => Ok(Some(opened)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn open_optional_regular_nofollow(
    path: &Path,
    options: &mut OpenOptions,
) -> io::Result<Option<(fs::File, FileIdentity)>> {
    match open_regular_nofollow(path, options) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn open_regular_replace_probe(path: &Path) -> io::Result<OpenedLedger> {
    let mut options = OpenOptions::new();
    options.read(true);
    let (file, identity) = open_node_replace_compatible(path, &mut options)?;
    Ok(OpenedLedger { file, identity })
}

fn open_node_replace_compatible(
    path: &Path,
    options: &mut OpenOptions,
) -> io::Result<(fs::File, FileIdentity)> {
    configure_replace_compatible(options);
    let file = options.open(path)?;
    let identity = node_identity(&file, NodeKind::File)?;
    if current_replace_compatible_identity(path)? != identity {
        return Err(identity_changed(
            "sync ledger path changed while it was opened",
        ));
    }
    Ok((file, identity))
}

fn current_replace_compatible_identity(path: &Path) -> io::Result<FileIdentity> {
    let mut options = OpenOptions::new();
    options.read(true);
    configure_replace_compatible(&mut options);
    let file = options.open(path)?;
    node_identity(&file, NodeKind::File)
}

fn open_regular_nofollow(
    path: &Path,
    options: &mut OpenOptions,
) -> io::Result<(fs::File, FileIdentity)> {
    open_node_nofollow(path, options, NodeKind::File)
}

fn open_directory_nofollow(path: &Path) -> io::Result<(fs::File, FileIdentity)> {
    let mut options = OpenOptions::new();
    options.read(true);
    open_node_nofollow(path, &mut options, NodeKind::Directory)
}

fn open_node_nofollow(
    path: &Path,
    options: &mut OpenOptions,
    kind: NodeKind,
) -> io::Result<(fs::File, FileIdentity)> {
    configure_nofollow(options, kind);
    let file = options.open(path)?;
    let identity = node_identity(&file, kind)?;
    if current_path_identity(path, kind)? != identity {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "sync ledger path changed while it was opened",
        ));
    }
    Ok((file, identity))
}

fn ensure_path_identity(path: &Path, expected: Option<FileIdentity>) -> io::Result<()> {
    match expected {
        Some(expected) if current_path_identity(path, NodeKind::File)? == expected => Ok(()),
        Some(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "sync ledger path identity changed before replacement",
        )),
        None => match fs::symlink_metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "sync ledger path appeared before replacement",
            )),
            Err(error) => Err(error),
        },
    }
}

fn ensure_node_identity(path: &Path, kind: NodeKind, expected: FileIdentity) -> io::Result<()> {
    if current_path_identity(path, kind)? == expected {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "sync path identity changed while it was in use",
        ))
    }
}

fn current_path_identity(path: &Path, kind: NodeKind) -> io::Result<FileIdentity> {
    let mut options = OpenOptions::new();
    options.read(true);
    configure_nofollow(&mut options, kind);
    let file = options.open(path)?;
    node_identity(&file, kind)
}

#[cfg(unix)]
fn configure_nofollow(options: &mut OpenOptions, _: NodeKind) {
    use std::os::unix::fs::OpenOptionsExt;
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
}

#[cfg(unix)]
fn configure_replace_compatible(options: &mut OpenOptions) {
    configure_nofollow(options, NodeKind::File);
}

#[cfg(target_os = "windows")]
fn configure_nofollow(options: &mut OpenOptions, kind: NodeKind) {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let directory_flag = if kind == NodeKind::Directory {
        FILE_FLAG_BACKUP_SEMANTICS
    } else {
        0
    };
    options
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | directory_flag)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
}

#[cfg(target_os = "windows")]
fn configure_replace_compatible(options: &mut OpenOptions) {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    options
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
}

#[cfg(unix)]
fn node_identity(file: &fs::File, kind: NodeKind) -> io::Result<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    if (kind == NodeKind::File && !metadata.is_file())
        || (kind == NodeKind::Directory && !metadata.is_dir())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "sync ledger path is not a regular file",
        ));
    }
    Ok(FileIdentity(metadata.dev(), metadata.ino()))
}

#[cfg(target_os = "windows")]
fn node_identity(file: &fs::File, kind: NodeKind) -> io::Result<FileIdentity> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the File owns a live HANDLE and information points to writable storage.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut information) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if !windows_attributes_match_kind(information.dwFileAttributes, kind) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "sync ledger path is not a direct regular file",
        ));
    }
    Ok(FileIdentity(
        u64::from(information.dwVolumeSerialNumber),
        (u64::from(information.nFileIndexHigh) << 32) | u64::from(information.nFileIndexLow),
    ))
}

#[cfg(any(test, target_os = "windows"))]
fn windows_attributes_match_kind(attributes: u32, kind: NodeKind) -> bool {
    const DIRECTORY: u32 = 0x10;
    const REPARSE_POINT: u32 = 0x400;
    attributes & REPARSE_POINT == 0
        && ((attributes & DIRECTORY != 0) == (kind == NodeKind::Directory))
}

fn ledger_lock_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    name.into()
}

fn with_ledger_lock<T>(
    path: &Path,
    operation: impl FnOnce(&LedgerBoundary) -> Result<T, SyncError>,
) -> Result<T, SyncError> {
    let boundary = LedgerBoundary::open(path)?;
    boundary.validate(path)?;
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock_path = ledger_lock_path(path);
    let (lock, identity) = open_regular_nofollow(&lock_path, &mut options)?;
    boundary.validate_target(&lock_path, Some(identity))?;
    lock.lock()?;
    boundary.validate_target(&lock_path, Some(identity))?;
    let value = operation(&boundary)?;
    boundary.validate_target(&lock_path, Some(identity))?;
    boundary.validate(path)?;
    Ok(value)
}

fn display_hash(prefix: &str, hash: &str) -> String {
    if hash == "unknown" {
        "Unknown".into()
    } else {
        format!("{prefix} {}", hash.chars().take(8).collect::<String>())
    }
}

fn temporary_sibling(path: &Path) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    #[cfg(target_os = "macos")]
    {
        let mut name = std::ffi::OsString::from(".");
        name.push(path.file_name().unwrap_or(std::ffi::OsStr::new("ledger")));
        name.push(format!(".tmp-{}-{nonce}", std::process::id()));
        path.with_file_name(name)
    }
    #[cfg(not(target_os = "macos"))]
    {
        path.with_extension(format!("tmp-{}-{nonce}", std::process::id()))
    }
}

#[cfg(target_os = "windows")]
fn recovery_sibling(path: &Path, role: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    path.with_extension(format!("{role}-{}-{nonce}", std::process::id()))
}

#[cfg(target_os = "macos")]
fn leaf_cstring(path: &Path) -> io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;

    let leaf = path.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "sync ledger leaf is missing")
    })?;
    std::ffi::CString::new(leaf.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "sync ledger leaf contains a NUL byte",
        )
    })
}

#[cfg(target_os = "windows")]
fn remove_exact_leaf(
    boundary: &LedgerBoundary,
    path: &Path,
    expected: FileIdentity,
) -> io::Result<()> {
    use std::{mem::size_of, os::windows::fs::OpenOptionsExt, os::windows::io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
        FILE_DISPOSITION_INFO_EX, FILE_READ_ATTRIBUTES, FileDispositionInfoEx,
        SetFileInformationByHandle,
    };

    boundary.validate_target(path, Some(expected))?;
    let mut options = OpenOptions::new();
    options.access_mode(DELETE | FILE_READ_ATTRIBUTES);
    let (file, identity) = open_node_replace_compatible(path, &mut options)?;
    if identity != expected {
        return Err(identity_changed(
            "temporary sync ledger identity changed before cleanup",
        ));
    }
    boundary.validate(path)?;
    let disposition = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    };
    // SAFETY: the verified file handle has DELETE access and the typed buffer has exact size.
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfoEx,
            (&raw const disposition).cast(),
            size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    } == 0
    {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

mod canonical_timestamp {
    use super::*;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S>(date: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&date.to_rfc3339_opts(SecondsFormat::Millis, true))
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<DateTime<Utc>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        DateTime::parse_from_rfc3339(&value)
            .map(|date| date.with_timezone(&Utc))
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Error)]
pub enum SyncError {
    #[error("sync ledger I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("sync ledger JSON is invalid: {0}")]
    Json(#[from] serde_json::Error),
    #[error("sync record device_id and event_id must not be empty")]
    MissingIdentity,
    #[error("schema v1 local ledger must be replaced before appending")]
    LegacyLedgerRequiresReplacement,
    #[error("sync ledger changed incompatibly with its cached prefix")]
    RequiresFullRead,
    #[error("sync ledger read was cancelled")]
    Cancelled,
    #[error(
        "sync ledger schema version {found} is unsupported; this app supports up to version {supported}"
    )]
    UnsupportedSchemaVersion { found: u32, supported: u32 },
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::sync::{Arc, Barrier, mpsc};
    use std::time::Duration;

    #[cfg(target_os = "macos")]
    #[test]
    fn recognizes_macos_dataless_flag() {
        assert!(macos_dataless_flags(0x4000_0000));
        assert!(!macos_dataless_flags(0));
    }

    fn record(device: &str, event: &str, input: i64) -> SyncLedgerRecord {
        SyncLedgerRecord::v2(
            device.into(),
            "Mac A".into(),
            event.into(),
            Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap(),
            TokenSource::Codex,
            "gpt-5.5".into(),
            "/private/project",
            "private-session",
            SyncUsage {
                input,
                total: input,
                ..SyncUsage::default()
            },
        )
    }

    fn recovery_files(path: &Path) -> Vec<PathBuf> {
        fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                let name = path.file_name().unwrap().to_string_lossy();
                name.contains(".tmp-") || name.contains(".backup-") || name.contains(".rollback-")
            })
            .collect()
    }

    #[test]
    fn verified_append_extends_partial_block_and_cloud_verification_checks_earlier_blocks() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices/mac-a.jsonl");
        let mut old = record("mac-a", "first", 1);
        old.model = "a".repeat(FINGERPRINT_BLOCK as usize);
        rewrite_local_ledger_v2(&path, [old]).unwrap();
        let (first, hashes, _) = read_ledger_for_cache(&path, None, &mut || false).unwrap();
        assert_eq!(hashes.len(), 2 * HEX_LEN);
        let (_, size, modified, identity) = verified_ledger_snapshot(&path).unwrap();
        let hint = (
            size,
            modified.duration_since(UNIX_EPOCH).unwrap().as_secs_f64(),
            identity,
            HashSet::new(),
        );
        let (_, append) = write_and_track_append(
            &path,
            [record("mac-a", "second", 2)],
            false,
            Some(hint),
            || false,
        )
        .unwrap();
        assert!(append.is_some());
        let (tail, updated, delta) = read_ledger_for_cache(
            &path,
            Some(CachedPrefix {
                size: first.file_size,
                fingerprints: &hashes,
                append: append.as_ref(),
            }),
            &mut || false,
        )
        .unwrap();
        assert!(delta);
        assert_eq!(tail.records.len(), 1);
        assert_eq!(tail.records[0].event_id, "second");
        let (_, complete, _) = read_ledger_for_cache(&path, None, &mut || false).unwrap();
        assert_eq!(updated, complete);
        // Mutating only the first block must invalidate the entire prefix.
        let mut file = OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start(FINGERPRINT_BLOCK / 2)).unwrap();
        file.write_all(b"b").unwrap();
        drop(file);
        let (replacement, _, delta) = read_ledger_for_cache(
            &path,
            Some(CachedPrefix {
                size: tail.file_size,
                fingerprints: &updated,
                append: None,
            }),
            &mut || false,
        )
        .unwrap();
        assert!(!delta);
        assert_eq!(replacement.records.len(), 2);
        assert!(replacement.records[0].model.contains('b'));
    }

    #[test]
    fn writes_exact_v2_keys_hashes_private_values_and_deduplicates() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices/mac-a.jsonl");
        let count = rewrite_local_ledger_v2(
            &path,
            [record("mac-a", "event-a", 1), record("mac-a", "event-a", 2)],
        )
        .unwrap();
        assert_eq!(count, 1);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(r#""schema_version":2"#));
        assert!(text.contains(r#""device_id":"mac-a""#));
        assert!(text.contains(r#""cachedInput":0"#));
        assert!(!text.contains("project_path"));
        assert!(!text.contains("/private/project"));
        assert!(!text.contains("private-session"));
        assert!(text.contains("\"timestamp\":\"2026-01-02T03:04:05.000Z\""));
        assert_eq!(
            privacy_hash("secret"),
            "2bb80d537b1da3e38bd30361aa855686bde0eacd7162fef6a25fe97bf527a25b"
        );
    }

    #[test]
    fn reads_v1_and_safely_rewrites_local_ledger_as_v2() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices/mac-a.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            concat!(
                r#"{"device_id":"mac-a","device_name":"Mac A","event_id":"stale","model":"gpt-5.5","project_hash":"abcdef","schema_version":1,"session_hash":"123456","source":"codex","timestamp":"2026-01-01T00:00:00.000Z","usage":{"input":1000,"cachedInput":900,"cacheCreation":0,"cacheRead":0,"output":0,"reasoning":0,"total":1000}}"#,
                "\n"
            ),
        )
        .unwrap();
        let legacy = read_ledger(&path, None).unwrap();
        assert_eq!(legacy.records[0].schema_version, 1);
        assert!(requires_local_ledger_replacement(&path).unwrap());

        rewrite_local_ledger_v2(&path, [record("mac-a", "fresh", 10)]).unwrap();
        let current = read_ledger(&path, None).unwrap();
        assert_eq!(current.records.len(), 1);
        assert_eq!(current.records[0].schema_version, SYNC_SCHEMA_VERSION);
        assert_eq!(current.records[0].event_id, "fresh");
        assert!(!fs::read_to_string(path).unwrap().contains("stale"));
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn replacement_race_preserves_both_the_original_and_competing_destination() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices/mac-a.jsonl");
        let moved = path.with_extension("moved");
        rewrite_local_ledger_v2(&path, [record("mac-a", "original", 1)]).unwrap();
        let original = fs::read(&path).unwrap();
        let replacement = sorted_v2_records([record("mac-a", "new", 2)]).unwrap();

        let result = with_ledger_lock(&path, |boundary| {
            let (existing, _) = local_ledger_state(&path, &mut || false)?;
            rewrite_local_ledger_v2_unlocked_with(&path, &replacement, existing, boundary, || {
                fs::rename(&path, &moved)?;
                fs::write(&path, b"competing destination\n")?;
                Ok(())
            })
        });

        assert!(result.is_err());
        #[cfg(target_os = "windows")]
        match &result {
            Err(SyncError::Io(error)) => assert_ne!(error.raw_os_error(), Some(32)),
            other => panic!("unexpected replacement race result: {other:?}"),
        }
        assert_eq!(fs::read(&path).unwrap(), b"competing destination\n");
        assert_eq!(fs::read(&moved).unwrap(), original);
        assert!(recovery_files(&path).is_empty());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_rewrite_closes_the_replacement_source_before_replace_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices/windows.jsonl");
        rewrite_local_ledger_v2(&path, [record("windows", "original", 1)]).unwrap();

        rewrite_local_ledger_v2(&path, [record("windows", "replacement", 2)]).unwrap();

        assert_eq!(
            read_ledger(&path, None).unwrap().records[0].event_id,
            "replacement"
        );
        assert!(recovery_files(&path).is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn successful_existing_rewrite_leaves_no_temporary_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices/mac-a.jsonl");
        rewrite_local_ledger_v2(&path, [record("mac-a", "original", 1)]).unwrap();

        rewrite_local_ledger_v2(&path, [record("mac-a", "replacement", 2)]).unwrap();

        assert_eq!(
            read_ledger(&path, None).unwrap().records[0].event_id,
            "replacement"
        );
        assert!(recovery_files(&path).is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn unsupported_pre_swap_failure_keeps_destination_and_removes_temp() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices/mac-a.jsonl");
        rewrite_local_ledger_v2(&path, [record("mac-a", "original", 1)]).unwrap();
        let original = fs::read(&path).unwrap();
        let replacement = sorted_v2_records([record("mac-a", "new", 2)]).unwrap();

        let error = with_ledger_lock(&path, |boundary| {
            let (existing, _) = local_ledger_state(&path, &mut || false)?;
            rewrite_local_ledger_v2_unlocked_with(&path, &replacement, existing, boundary, || {
                Err(map_race_safe_rename_error(io::Error::from_raw_os_error(libc::ENOTSUP)).into())
            })
        })
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("race-safe sync ledger replacement")
        );
        assert_eq!(fs::read(&path).unwrap(), original);
        assert!(recovery_files(&path).is_empty());
    }

    #[test]
    fn finds_the_first_valid_schema_after_a_malformed_prefix() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices/mac-a.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut bytes = b"not json\n".repeat(16);
        bytes.extend_from_slice(&serde_json::to_vec(&record("mac-a", "current", 1)).unwrap());
        bytes.push(b'\n');
        fs::write(&path, bytes).unwrap();
        assert!(!requires_local_ledger_replacement(&path).unwrap());

        fs::write(&path, b"not json\n".repeat(20)).unwrap();
        assert!(!requires_local_ledger_replacement(&path).unwrap());
    }

    #[test]
    fn append_deduplicates_by_device_and_event() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices/mac-a.jsonl");
        rewrite_local_ledger_v2(&path, [record("mac-a", "same", 1)]).unwrap();
        assert_eq!(
            append_new_v2_records(
                &path,
                [record("mac-a", "same", 2), record("mac-b", "same", 3)]
            )
            .unwrap(),
            1
        );
        let records = read_ledger(&path, None).unwrap().records;
        assert_eq!(records.len(), 2);
        assert_eq!(
            records
                .iter()
                .map(SyncLedgerRecord::identity_key)
                .collect::<HashSet<_>>(),
            HashSet::from(["mac-a|same".into(), "mac-b|same".into()])
        );
    }

    #[test]
    fn deduplicates_before_windowing_and_isolates_bad_lines() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices/mac-a.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let old = record("mac-a", "duplicate", 10);
        let mut late = old.clone();
        late.timestamp = Utc.with_ymd_and_hms(2026, 1, 3, 0, 0, 0).unwrap();
        let mut bytes = serde_json::to_vec(&old).unwrap();
        bytes.extend_from_slice(b"\n{\xff}\n");
        bytes.extend_from_slice(&serde_json::to_vec(&late).unwrap());
        bytes.push(b'\n');
        fs::write(&path, bytes).unwrap();

        let loaded = read_ledger(
            &path,
            Some(Utc.with_ymd_and_hms(2026, 1, 2, 12, 0, 0).unwrap()),
        )
        .unwrap();
        assert!(loaded.records.is_empty());
        assert_eq!(loaded.parse_error_count, 1);
    }

    #[test]
    fn tail_read_accepts_newline_inserted_at_the_cached_end() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices/mac-a.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = serde_json::to_vec(&record("mac-a", "old", 1)).unwrap();
        fs::write(&path, &original).unwrap();
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"\n").unwrap();
        write_lines(&mut file, &[record("mac-a", "new", 1)]).unwrap();
        file.sync_all().unwrap();

        let tail = read_ledger_cancelable(&path, original.len() as u64, || false).unwrap();

        assert_eq!(tail.records.len(), 1);
        assert_eq!(tail.records[0].event_id, "new");
    }

    #[test]
    fn ledger_read_stops_between_lines_when_cancelled() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices/mac-a.jsonl");
        let records = (0..100)
            .map(|index| record("mac-a", &index.to_string(), 1))
            .collect::<Vec<_>>();
        rewrite_local_ledger_v2(&path, records).unwrap();
        let checks = std::cell::Cell::new(0);

        let result = read_ledger_cancelable(&path, 0, || {
            checks.set(checks.get() + 1);
            checks.get() == 5
        });

        assert!(matches!(result, Err(SyncError::Cancelled)));
    }

    #[test]
    fn writer_fallback_stops_between_existing_lines_without_mutation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices/mac-a.jsonl");
        rewrite_local_ledger_v2(
            &path,
            (0..100).map(|index| record("mac-a", &index.to_string(), 1)),
        )
        .unwrap();
        let before = fs::read(&path).unwrap();
        let checks = std::cell::Cell::new(0);

        let result = write_local_ledger_v2(&path, [record("mac-a", "new", 1)], false, || {
            checks.set(checks.get() + 1);
            checks.get() == 5
        });

        assert!(matches!(result, Err(SyncError::Cancelled)));
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn normalizes_legacy_usage_and_preserves_unicode_device_file_names() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices/legacy.jsonl");
        fs::create_dir(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            concat!(
                r#"{"device_id":"기기-1","device_name":"Mac","event_id":"event","model":"claude","project_hash":"unknown","schema_version":1,"session_hash":"unknown","source":"claude","timestamp":"2026-01-01T00:00:00.000Z","usage":{"input":-100,"cachedInput":-1,"cacheCreation":2,"cacheRead":3,"output":5,"reasoning":-2,"total":-1}}"#,
                "\n"
            ),
        )
        .unwrap();

        let loaded = read_ledger(&path, None).unwrap();
        assert_eq!(loaded.records[0].usage.input, 0);
        assert_eq!(loaded.records[0].usage.total, 10);
        assert_eq!(safe_device_file_name("기기-1"), "기기-1");
    }

    #[test]
    fn serializes_concurrent_host_appends() {
        let directory = tempfile::tempdir().unwrap();
        let path = Arc::new(directory.path().join("devices/mac-a.jsonl"));
        rewrite_local_ledger_v2(&path, [record("mac-a", "base", 1)]).unwrap();
        let barrier = Arc::new(Barrier::new(3));
        let threads: Vec<_> = ["token-meter", "dev-console"]
            .into_iter()
            .map(|event| {
                let path = Arc::clone(&path);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    append_new_v2_records(&path, [record("mac-a", event, 1)]).unwrap();
                })
            })
            .collect();
        barrier.wait();
        for thread in threads {
            thread.join().unwrap();
        }

        let loaded = read_ledger(&path, None).unwrap();
        assert_eq!(loaded.records.len(), 3);
        assert_eq!(loaded.parse_error_count, 0);
    }

    #[test]
    fn serializes_legacy_decision_and_write_across_two_hosts() {
        let directory = tempfile::tempdir().unwrap();
        let path = Arc::new(directory.path().join("devices/mac-a.jsonl"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut legacy = record("mac-a", "old", 1);
        legacy.schema_version = 1;
        let mut line = serde_json::to_vec(&legacy).unwrap();
        line.push(b'\n');
        fs::write(&*path, line).unwrap();

        let a_inside = Arc::new(Barrier::new(2));
        let release_a = Arc::new(Barrier::new(2));
        let path_a = Arc::clone(&path);
        let a_inside_thread = Arc::clone(&a_inside);
        let release_a_thread = Arc::clone(&release_a);
        let host_a = std::thread::spawn(move || {
            let mut paused = false;
            write_local_ledger_v2(&path_a, [record("mac-a", "old", 1)], false, || {
                if !paused {
                    paused = true;
                    a_inside_thread.wait();
                    release_a_thread.wait();
                }
                false
            })
            .unwrap();
        });
        a_inside.wait();

        let b_started = Arc::new(Barrier::new(2));
        let b_started_thread = Arc::clone(&b_started);
        let path_b = Arc::clone(&path);
        let (b_inside_tx, b_inside_rx) = mpsc::channel();
        let host_b = std::thread::spawn(move || {
            b_started_thread.wait();
            write_local_ledger_v2(
                &path_b,
                [record("mac-a", "old", 1), record("mac-a", "new", 2)],
                false,
                || {
                    b_inside_tx.send(()).unwrap();
                    false
                },
            )
            .unwrap();
        });
        b_started.wait();
        let b_entered_while_a_was_paused =
            b_inside_rx.recv_timeout(Duration::from_millis(100)).is_ok();
        release_a.wait();
        host_a.join().unwrap();
        host_b.join().unwrap();

        assert!(!b_entered_while_a_was_paused);
        let ids = read_ledger(&path, None)
            .unwrap()
            .records
            .into_iter()
            .map(|record| record.event_id)
            .collect::<HashSet<_>>();
        assert_eq!(ids, HashSet::from(["old".into(), "new".into()]));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_a_precreated_ledger_symlink_without_touching_its_victim() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices/mac-a.jsonl");
        let victim = directory.path().join("victim.txt");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&victim, b"keep me").unwrap();
        symlink(&victim, &path).unwrap();

        assert!(
            write_local_ledger_v2(&path, [record("mac-a", "event", 1)], false, || false).is_err()
        );
        assert_eq!(fs::read(&victim).unwrap(), b"keep me");
        assert!(fs::symlink_metadata(path).unwrap().file_type().is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_a_precreated_lock_symlink_without_touching_its_victim() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices/mac-a.jsonl");
        let lock_path = ledger_lock_path(&path);
        let victim = directory.path().join("victim.txt");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&victim, b"keep me").unwrap();
        symlink(&victim, &lock_path).unwrap();

        assert!(
            write_local_ledger_v2(&path, [record("mac-a", "event", 1)], false, || false).is_err()
        );
        assert_eq!(fs::read(&victim).unwrap(), b"keep me");
        assert!(!path.exists());
        assert!(
            fs::symlink_metadata(lock_path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_a_devices_symlink_without_touching_an_outside_ledger() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("sync");
        let outside = directory.path().join("outside");
        let path = root.join("devices/mac-a.jsonl");
        let victim = outside.join("mac-a.jsonl");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(&victim, b"keep me").unwrap();
        symlink(&outside, root.join("devices")).unwrap();

        assert!(
            write_local_ledger_v2(&path, [record("mac-a", "event", 1)], false, || false).is_err()
        );
        assert_eq!(fs::read(&victim).unwrap(), b"keep me");
        assert!(!outside.join("mac-a.jsonl.lock").exists());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_a_sync_root_symlink_without_touching_an_outside_ledger() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let outside = directory.path().join("outside");
        let victim = outside.join("devices/mac-a.jsonl");
        fs::create_dir_all(victim.parent().unwrap()).unwrap();
        fs::write(&victim, b"keep me").unwrap();
        let root = directory.path().join("sync");
        symlink(&outside, &root).unwrap();
        let path = root.join("devices/mac-a.jsonl");

        assert!(
            write_local_ledger_v2(&path, [record("mac-a", "event", 1)], false, || false).is_err()
        );
        assert_eq!(fs::read(&victim).unwrap(), b"keep me");
        assert!(!outside.join("devices/mac-a.jsonl.lock").exists());
    }

    #[cfg(unix)]
    #[test]
    fn detects_a_replaced_ledger_identity_before_reporting_success() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices/mac-a.jsonl");
        let boundary = LedgerBoundary::open(&path).unwrap();
        fs::write(&path, b"original").unwrap();
        let mut options = OpenOptions::new();
        options.read(true);
        let (file, identity) = open_regular_nofollow(&path, &mut options).unwrap();
        drop(file);

        fs::rename(&path, path.with_extension("moved")).unwrap();
        fs::write(&path, b"replacement").unwrap();

        assert!(boundary.validate_target(&path, Some(identity)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn verified_snapshot_rejects_a_ledger_symlink_swap_without_creating_a_lock() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let empty_root = directory.path().join("empty");
        let missing = empty_root.join("devices/missing.jsonl");
        fs::create_dir(&empty_root).unwrap();
        assert!(verified_ledger_snapshot(&missing).is_err());
        assert!(!empty_root.join("devices").exists());

        let path = directory.path().join("sync/devices/mac-a.jsonl");
        let outside = directory.path().join("outside.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"original").unwrap();
        fs::write(&outside, b"outside").unwrap();

        let result = verified_ledger_snapshot_with(&path, || {
            fs::rename(&path, path.with_extension("moved"))?;
            symlink(&outside, &path)
        });

        assert!(result.is_err());
        assert!(!ledger_lock_path(&path).exists());
        assert_eq!(fs::read(outside).unwrap(), b"outside");
    }

    #[cfg(unix)]
    #[test]
    fn verified_enumeration_rejects_an_empty_devices_directory_swap() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("sync");
        let devices = root.join("devices");
        let moved = root.join("moved-devices");
        fs::create_dir_all(&devices).unwrap();
        fs::write(devices.join("remote.jsonl"), b"event").unwrap();

        let result = verified_direct_ledger_paths_with(&devices, || {
            fs::rename(&devices, &moved)?;
            fs::create_dir(&devices)
        });

        assert!(result.is_err());
        assert!(devices.read_dir().unwrap().next().is_none());
        assert!(moved.join("remote.jsonl").exists());
    }

    #[test]
    fn windows_reparse_points_never_match_direct_files_or_directories() {
        const DIRECTORY: u32 = 0x10;
        const REPARSE_POINT: u32 = 0x400;

        assert!(windows_attributes_match_kind(0, NodeKind::File));
        assert!(windows_attributes_match_kind(
            DIRECTORY,
            NodeKind::Directory
        ));
        assert!(!windows_attributes_match_kind(
            REPARSE_POINT,
            NodeKind::File
        ));
        assert!(!windows_attributes_match_kind(
            DIRECTORY | REPARSE_POINT,
            NodeKind::Directory
        ));
    }
}
