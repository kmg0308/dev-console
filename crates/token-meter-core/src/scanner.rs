use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use chrono::{DateTime, Utc};

use crate::{
    cache::{CachedFile, FileSnapshot, TokenEventCache},
    hermes::{HermesScanOutcome, HermesScanner},
    models::{ScanResult, ScanSourceStatus, TokenDeviceMetadata, TokenEvent, TokenSource},
    parser::{ParseError, parse_antigravity_file, parse_claude_file, parse_codex_file},
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScannerRoots {
    pub codex_sessions: Option<PathBuf>,
    pub codex_archive: Option<PathBuf>,
    pub claude_projects: Option<PathBuf>,
    pub hermes_database: Option<PathBuf>,
    pub codex_homes: Vec<AccountLogRoot>,
    pub codex_orca_accounts: Option<PathBuf>,
    pub claude_profile_projects: Vec<AccountLogRoot>,
    pub antigravity_brains: Vec<AccountLogRoot>,
    pub antigravity_cli_brain: Option<PathBuf>,
    pub antigravity_orca_sessions: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountLogRoot {
    pub account_id: String,
    pub path: PathBuf,
}

impl ScannerRoots {
    pub fn new(
        codex_sessions: impl Into<PathBuf>,
        codex_archive: impl Into<PathBuf>,
        claude_projects: impl Into<PathBuf>,
        hermes_database: impl Into<PathBuf>,
    ) -> Self {
        Self {
            codex_sessions: Some(codex_sessions.into()),
            codex_archive: Some(codex_archive.into()),
            claude_projects: Some(claude_projects.into()),
            hermes_database: Some(hermes_database.into()),
            ..Self::default()
        }
    }
}

pub struct TokenLogScanner<'a> {
    roots: ScannerRoots,
    local_device: TokenDeviceMetadata,
    cache: Option<&'a TokenEventCache>,
}

impl<'a> TokenLogScanner<'a> {
    pub fn new(
        roots: ScannerRoots,
        local_device: TokenDeviceMetadata,
        cache: Option<&'a TokenEventCache>,
    ) -> Self {
        Self {
            roots,
            local_device,
            cache,
        }
    }

    pub fn scan(
        &self,
        modified_after: Option<DateTime<Utc>>,
        event_after: Option<DateTime<Utc>>,
        is_cancelled: impl Fn() -> bool,
    ) -> ScanResult {
        self.scan_impl(modified_after, event_after, false, is_cancelled)
    }

    /// Update the working cache without loading all of today's events for publication.
    /// The publisher reloads only changed hours after this pass.
    pub fn scan_changes(
        &self,
        modified_after: DateTime<Utc>,
        is_cancelled: impl Fn() -> bool,
    ) -> ScanResult {
        self.scan_impl(Some(modified_after), None, true, is_cancelled)
    }

    fn scan_impl(
        &self,
        modified_after: Option<DateTime<Utc>>,
        event_after: Option<DateTime<Utc>>,
        changes_only: bool,
        is_cancelled: impl Fn() -> bool,
    ) -> ScanResult {
        if is_cancelled() {
            return ScanResult::default();
        }
        let required_paths = self
            .cache
            .and_then(|cache| cache.local_log_paths_requiring_rebuild().ok())
            .unwrap_or_default()
            .into_iter()
            .collect::<HashSet<_>>();
        let mut roots = Vec::new();
        let mut enumeration_completed = true;
        for root in self.local_roots() {
            if is_cancelled() {
                return ScanResult::default();
            }
            let mut enumeration = root
                .path
                .as_deref()
                .map_or_else(Enumeration::empty, |path| match root.kind {
                    RootKind::AntigravityBrain => {
                        enumerate_antigravity_transcripts(path, &is_cancelled)
                    }
                    RootKind::AntigravityOrcaSessions => {
                        enumerate_antigravity_orca_sessions(path, &is_cancelled)
                    }
                    RootKind::Jsonl => enumerate_jsonl(path, root.source, &is_cancelled),
                });
            for file in &mut enumeration.files {
                file.snapshot.device_id = Some(self.local_device.id.clone());
                file.account_id.clone_from(&root.account_id);
            }
            enumeration_completed &= enumeration.completed;
            let selected_files = enumeration
                .files
                .iter()
                .filter(|file| {
                    required_paths.contains(&file.snapshot.path)
                        || modified_after.is_none_or(|cutoff| file.modified_at >= cutoff)
                })
                .cloned()
                .collect();
            roots.push(RootScan {
                root,
                files: enumeration.files,
                selected_files,
                parse_error_count: enumeration.error_count,
            });
        }
        if is_cancelled() {
            return ScanResult::default();
        }
        if enumeration_completed && let Some(cache) = self.cache {
            let keeping = roots
                .iter()
                .flat_map(|root| root.files.iter().map(|file| file.snapshot.path.clone()))
                .collect();
            let pruning_sources = if roots
                .iter()
                .any(|root| root.root.source == TokenSource::Claude && root.root.path.is_some())
            {
                HashSet::from([TokenSource::Claude])
            } else {
                HashSet::new()
            };
            let _ = cache.remove_missing_local_origins(&keeping, &pruning_sources);
        }

        let mut fresh_events = Vec::new();
        for root in &mut roots {
            for file in &root.selected_files {
                if is_cancelled() {
                    return ScanResult::default();
                }
                if self.cache.is_some_and(|cache| {
                    cache
                        .has_current_local_events(&file.snapshot)
                        .unwrap_or(false)
                }) {
                    continue;
                }
                match self.cached_or_parsed_events(file, changes_only, &is_cancelled) {
                    Ok(events) if !changes_only => fresh_events.extend(events),
                    Ok(_) => {}
                    Err(()) => root.parse_error_count += 1,
                }
                if is_cancelled() {
                    return ScanResult::default();
                }
            }
        }

        let hermes =
            self.roots
                .hermes_database
                .as_ref()
                .map_or_else(HermesScanOutcome::default, |path| {
                    HermesScanner::new(path, self.local_device.clone(), self.cache)
                        .scan(&is_cancelled)
                });
        if is_cancelled() {
            return ScanResult::default();
        }
        fresh_events.extend(hermes.events.iter().cloned());
        if enumeration_completed && let Some(cache) = self.cache {
            let pairs = self
                .roots
                .codex_sessions
                .iter()
                .zip(&self.roots.codex_archive)
                .map(|(sessions, archive)| (sessions.clone(), archive.clone()))
                .chain(self.roots.codex_homes.iter().map(|root| {
                    (
                        root.path.join("sessions"),
                        root.path.join("archived_sessions"),
                    )
                }))
                .chain(
                    self.orca_codex_homes()
                        .into_iter()
                        .map(|home| (home.join("sessions"), home.join("archived_sessions"))),
                );
            let mut cached_origins = None;
            for (sessions_root, archive_root) in pairs {
                let sessions_root = canonical_or_owned(&sessions_root);
                let archive_root = canonical_or_owned(&archive_root);
                let archived = roots
                    .iter()
                    .filter(|root| {
                        root.root.source == TokenSource::Codex
                            && root.root.path.as_deref().is_some_and(|path| {
                                platform_paths_equal(&canonical_or_owned(path), &archive_root)
                            })
                    })
                    .flat_map(|root| &root.files)
                    .filter_map(|file| {
                        codex_archive_match_key(&file.path).map(|key| (key, &file.snapshot))
                    })
                    .collect::<HashMap<_, _>>();
                if !archived.is_empty() {
                    let origins = cached_origins
                        .get_or_insert_with(|| cache.local_log_origins(None).unwrap_or_default());
                    let moved = origins
                        .iter()
                        .filter_map(|(path, source)| {
                            let old = Path::new(path);
                            if *source != TokenSource::Codex || !old.starts_with(&sessions_root) {
                                return None;
                            }
                            let archive = archived.get(&codex_archive_match_key(old)?)?;
                            if old.exists()
                                || !cache.has_current_local_events(archive).unwrap_or(false)
                            {
                                return None;
                            }
                            Some((path, &archive.path))
                        })
                        .collect::<Vec<_>>();
                    let mut overlap_errors = 0;
                    for (old, archive) in moved {
                        if is_cancelled() {
                            return ScanResult::default();
                        }
                        if cache.remove_moved_codex_overlap(old, archive).is_err() {
                            overlap_errors += 1;
                        }
                    }
                    if overlap_errors > 0
                        && let Some(root) = roots.iter_mut().find(|root| {
                            root.root.path.as_deref().is_some_and(|path| {
                                platform_paths_equal(&canonical_or_owned(path), &archive_root)
                            })
                        })
                    {
                        root.parse_error_count += overlap_errors;
                    }
                }
            }
        }
        if changes_only {
            return self.make_result(roots, hermes, Vec::new(), Vec::new());
        }
        let cached_events = self
            .cache
            .and_then(|cache| cache.events(event_after).ok())
            .unwrap_or_default();
        let events = deduplicated(cached_events.into_iter().chain(fresh_events));
        let cached_origins = self
            .cache
            .and_then(|cache| cache.local_log_origins(event_after).ok())
            .unwrap_or_default();
        self.make_result(roots, hermes, events, cached_origins)
    }

    pub fn cached_result(&self, event_after: Option<DateTime<Utc>>) -> Option<ScanResult> {
        let cache = self.cache?;
        let events = cache.events(event_after).ok()?;
        if events.is_empty() {
            return None;
        }
        let origins = cache.local_log_origins(event_after).unwrap_or_default();
        let mut source_statuses = self
            .local_roots()
            .into_iter()
            .filter_map(|root| {
                let canonical_root = root.path.as_deref().map(canonical_or_owned);
                let count = origins
                    .iter()
                    .filter(|(path, source)| {
                        *source == root.source
                            && canonical_root
                                .as_ref()
                                .is_some_and(|root| Path::new(path).starts_with(root))
                    })
                    .count();
                let exists = root.path.as_deref().is_some_and(Path::exists);
                if root.optional && !exists && count == 0 {
                    return None;
                }
                Some(ScanSourceStatus {
                    source: root.source,
                    label: root.label.into(),
                    path: root
                        .path
                        .as_ref()
                        .map_or_else(String::new, |path| path.to_string_lossy().into_owned()),
                    exists,
                    total_file_count: count,
                    scanned_file_count: count,
                    parse_error_count: 0,
                })
            })
            .collect::<Vec<_>>();
        let has_hermes = events
            .iter()
            .any(|event| event.raw_file_path.starts_with("hermes://"));
        let hermes_exists = self
            .roots
            .hermes_database
            .as_deref()
            .is_some_and(Path::is_file);
        source_statuses.push(ScanSourceStatus {
            source: TokenSource::Codex,
            label: "Hermes Agent".into(),
            path: self
                .roots
                .hermes_database
                .as_ref()
                .map_or_else(String::new, |path| path.to_string_lossy().into_owned()),
            exists: hermes_exists,
            total_file_count: usize::from(hermes_exists),
            scanned_file_count: usize::from(self.roots.hermes_database.is_some() && has_hermes),
            parse_error_count: 0,
        });
        Some(result_from(events, source_statuses))
    }

    pub fn find_codex_files(&self) -> Vec<PathBuf> {
        self.local_roots()
            .into_iter()
            .filter(|root| root.source == TokenSource::Codex)
            .filter_map(|root| root.path)
            .flat_map(|root| enumerate_jsonl(&root, TokenSource::Codex, &|| false).files)
            .map(|file| file.path)
            .collect()
    }

    pub fn find_claude_files(&self) -> Vec<PathBuf> {
        self.local_roots()
            .into_iter()
            .filter(|root| root.source == TokenSource::Claude)
            .filter_map(|root| root.path)
            .flat_map(|root| enumerate_jsonl(&root, TokenSource::Claude, &|| false).files)
            .map(|file| file.path)
            .collect()
    }

    pub fn clear_cache(&self) -> Result<(), crate::cache::CacheError> {
        if let Some(cache) = self.cache {
            cache.clear()?;
        }
        Ok(())
    }

    fn cached_or_parsed_events(
        &self,
        file: &LogFile,
        changes_only: bool,
        is_cancelled: &impl Fn() -> bool,
    ) -> Result<Vec<TokenEvent>, ()> {
        if let Some(cache) = self.cache
            && let Ok(Some(cached)) = cache.cached_file(&file.snapshot)
        {
            return match cached {
                CachedFile::Events(events) => Ok(events),
                CachedFile::ParseError => Err(()),
            };
        }
        if let Some(events) = self.append_cached_events(file, changes_only, is_cancelled) {
            return events;
        }
        let parsed = self.parse(file, 0, is_cancelled);
        if is_cancelled() {
            return Ok(Vec::new());
        }
        match parsed {
            Ok(events) => {
                let events = events
                    .into_iter()
                    .map(|event| {
                        event
                            .with_device(&self.local_device)
                            .with_account(file.account_id.clone())
                    })
                    .collect::<Vec<_>>();
                if let Some(cache) = self.cache
                    && cache
                        .replace_local_events(&file.snapshot, &events, false)
                        .is_err()
                    && changes_only
                {
                    return Err(());
                }
                Ok(events)
            }
            Err(_) => {
                if let Some(cache) = self.cache {
                    let _ = cache.replace_local_events(&file.snapshot, &[], true);
                }
                Err(())
            }
        }
    }

    fn append_cached_events(
        &self,
        file: &LogFile,
        changes_only: bool,
        is_cancelled: &impl Fn() -> bool,
    ) -> Option<Result<Vec<TokenEvent>, ()>> {
        let cache = self.cache?;
        let base = cache.incremental_append_base(&file.snapshot).ok()??;
        let base_snapshot = FileSnapshot {
            size: base.size,
            modified_at: base.modified_at,
            ..file.snapshot.clone()
        };
        let cached_events = if changes_only {
            Vec::new()
        } else {
            let CachedFile::Events(events) = cache.cached_file(&base_snapshot).ok()?? else {
                return None;
            };
            events
        };
        let new_events = match self.parse(file, base.size as u64, is_cancelled) {
            Ok(events) => events,
            Err(ParseError::RequiresFullFile) | Err(ParseError::Read { .. }) => return None,
        };
        if is_cancelled() {
            return Some(Ok(cached_events));
        }
        let new_events = new_events
            .into_iter()
            .map(|event| {
                event
                    .with_device(&self.local_device)
                    .with_account(file.account_id.clone())
            })
            .collect::<Vec<_>>();
        if cache
            .append_local_events(&file.snapshot, &new_events)
            .is_err()
        {
            return None;
        }
        Some(Ok(deduplicated(
            cached_events.into_iter().chain(new_events),
        )))
    }

    fn parse(
        &self,
        file: &LogFile,
        offset: u64,
        is_cancelled: &impl Fn() -> bool,
    ) -> Result<Vec<TokenEvent>, ParseError> {
        match file.source {
            TokenSource::Codex => parse_codex_file(&file.path, offset, is_cancelled),
            TokenSource::Claude => parse_claude_file(&file.path, offset, is_cancelled),
            TokenSource::Antigravity => parse_antigravity_file(&file.path, offset, is_cancelled),
            TokenSource::All => Ok(Vec::new()),
        }
    }

    fn make_result(
        &self,
        roots: Vec<RootScan>,
        hermes: HermesScanOutcome,
        events: Vec<TokenEvent>,
        cached_origins: Vec<(String, TokenSource)>,
    ) -> ScanResult {
        let mut source_statuses = roots
            .into_iter()
            .filter_map(|root| {
                let canonical_root = root.root.path.as_deref().map(canonical_or_owned);
                let cached_count = cached_origins
                    .iter()
                    .filter(|(path, source)| {
                        *source == root.root.source
                            && canonical_root
                                .as_ref()
                                .is_some_and(|root| Path::new(path).starts_with(root))
                    })
                    .count();
                let exists = root.root.path.as_deref().is_some_and(Path::exists);
                let total_file_count = root.files.len().max(cached_count);
                let scanned_file_count = root.selected_files.len().max(cached_count);
                if root.root.optional
                    && !exists
                    && total_file_count == 0
                    && root.parse_error_count == 0
                {
                    return None;
                }
                Some(ScanSourceStatus {
                    source: root.root.source,
                    label: root.root.label.into(),
                    path: root
                        .root
                        .path
                        .as_ref()
                        .map_or_else(String::new, |path| path.to_string_lossy().into_owned()),
                    exists,
                    total_file_count,
                    scanned_file_count,
                    parse_error_count: root.parse_error_count,
                })
            })
            .collect::<Vec<_>>();
        source_statuses.push(ScanSourceStatus {
            source: TokenSource::Codex,
            label: "Hermes Agent".into(),
            path: self
                .roots
                .hermes_database
                .as_ref()
                .map_or_else(String::new, |path| path.to_string_lossy().into_owned()),
            exists: hermes.database_exists,
            total_file_count: usize::from(hermes.database_exists),
            scanned_file_count: usize::from(
                hermes.database_exists && hermes.parse_error_count == 0,
            ),
            parse_error_count: hermes.parse_error_count,
        });
        result_from(events, source_statuses)
    }

    fn local_roots(&self) -> Vec<LogRoot> {
        let mut roots = Vec::new();
        let mut push = |source, kind, label, path: Option<PathBuf>, account_id: &str, optional| {
            if let Some(canonical) = path.as_deref().map(canonical_or_owned)
                && roots.iter().any(|root: &LogRoot| {
                    root.source == source
                        && root.kind == kind
                        && root
                            .path
                            .as_deref()
                            .map(canonical_or_owned)
                            .is_some_and(|other| platform_paths_equal(&other, &canonical))
                })
            {
                return;
            }
            roots.push(LogRoot {
                source,
                kind,
                label,
                path,
                account_id: Some(account_id.into()),
                optional,
            });
        };
        push(
            TokenSource::Codex,
            RootKind::Jsonl,
            "Codex sessions",
            self.roots.codex_sessions.clone(),
            "default",
            false,
        );
        push(
            TokenSource::Codex,
            RootKind::Jsonl,
            "Codex archive",
            self.roots.codex_archive.clone(),
            "default",
            false,
        );
        push(
            TokenSource::Claude,
            RootKind::Jsonl,
            "Claude projects",
            self.roots.claude_projects.clone(),
            "default",
            false,
        );
        for root in &self.roots.codex_homes {
            push(
                TokenSource::Codex,
                RootKind::Jsonl,
                "Codex sessions",
                Some(root.path.join("sessions")),
                &root.account_id,
                false,
            );
            push(
                TokenSource::Codex,
                RootKind::Jsonl,
                "Codex archive",
                Some(root.path.join("archived_sessions")),
                &root.account_id,
                false,
            );
        }
        for home in self.orca_codex_homes() {
            let sessions = home.join("sessions");
            if sessions.is_dir() {
                push(
                    TokenSource::Codex,
                    RootKind::Jsonl,
                    "Codex sessions (Orca)",
                    Some(sessions),
                    "default",
                    true,
                );
            }
            let archive = home.join("archived_sessions");
            if archive.is_dir() {
                push(
                    TokenSource::Codex,
                    RootKind::Jsonl,
                    "Codex archive (Orca)",
                    Some(archive),
                    "default",
                    true,
                );
            }
        }
        for root in &self.roots.claude_profile_projects {
            push(
                TokenSource::Claude,
                RootKind::Jsonl,
                "Claude projects",
                Some(root.path.clone()),
                &root.account_id,
                false,
            );
        }
        if self.roots.antigravity_brains.is_empty()
            && self.roots.antigravity_cli_brain.is_none()
            && self.roots.antigravity_orca_sessions.is_none()
        {
            push(
                TokenSource::Antigravity,
                RootKind::AntigravityBrain,
                "Antigravity brain",
                None,
                "default",
                false,
            );
        }
        for root in &self.roots.antigravity_brains {
            push(
                TokenSource::Antigravity,
                RootKind::AntigravityBrain,
                "Antigravity brain",
                Some(root.path.clone()),
                &root.account_id,
                false,
            );
        }
        if let Some(path) = &self.roots.antigravity_cli_brain {
            push(
                TokenSource::Antigravity,
                RootKind::AntigravityBrain,
                "Antigravity CLI",
                Some(path.clone()),
                "default",
                true,
            );
        }
        if let Some(path) = &self.roots.antigravity_orca_sessions {
            push(
                TokenSource::Antigravity,
                RootKind::AntigravityOrcaSessions,
                "Antigravity (Orca)",
                Some(path.clone()),
                "default",
                true,
            );
        }
        roots
    }

    fn orca_codex_homes(&self) -> Vec<PathBuf> {
        let Some(root) = self.roots.codex_orca_accounts.as_deref() else {
            return Vec::new();
        };
        let Ok(entries) = fs::read_dir(canonical_or_owned(root)) else {
            return Vec::new();
        };
        let mut homes = entries
            .filter_map(Result::ok)
            .filter(|entry| !is_hidden(entry) && entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| entry.path().join("home"))
            .filter(|home| home.is_dir())
            .collect::<Vec<_>>();
        homes.sort();
        homes
    }
}

fn result_from(events: Vec<TokenEvent>, source_statuses: Vec<ScanSourceStatus>) -> ScanResult {
    ScanResult {
        codex_file_count: source_statuses
            .iter()
            .filter(|status| status.source == TokenSource::Codex)
            .map(|status| status.scanned_file_count)
            .sum(),
        claude_file_count: source_statuses
            .iter()
            .filter(|status| status.source == TokenSource::Claude)
            .map(|status| status.scanned_file_count)
            .sum(),
        antigravity_file_count: source_statuses
            .iter()
            .filter(|status| status.source == TokenSource::Antigravity)
            .map(|status| status.scanned_file_count)
            .sum(),
        parse_error_count: source_statuses
            .iter()
            .map(|status| status.parse_error_count)
            .sum(),
        events,
        source_statuses,
        ..ScanResult::default()
    }
}

fn deduplicated(events: impl IntoIterator<Item = TokenEvent>) -> Vec<TokenEvent> {
    let mut by_key = HashMap::new();
    for event in events {
        let key = (event.device_id.clone(), event.id.clone());
        match by_key.get(&key) {
            Some(existing) if has_local_details(existing) && !has_local_details(&event) => {}
            _ => {
                by_key.insert(key, event);
            }
        }
    }
    let mut events = by_key.into_values().collect::<Vec<_>>();
    events.sort_by(|left, right| {
        left.timestamp
            .cmp(&right.timestamp)
            .then(left.id.cmp(&right.id))
    });
    events
}

fn has_local_details(event: &TokenEvent) -> bool {
    !event.raw_file_path.starts_with("sync://")
}

fn canonical_or_owned(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_owned())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RootKind {
    Jsonl,
    AntigravityBrain,
    AntigravityOrcaSessions,
}

#[derive(Clone)]
struct LogRoot {
    source: TokenSource,
    kind: RootKind,
    label: &'static str,
    path: Option<PathBuf>,
    account_id: Option<String>,
    optional: bool,
}

struct RootScan {
    root: LogRoot,
    files: Vec<LogFile>,
    selected_files: Vec<LogFile>,
    parse_error_count: usize,
}

#[derive(Clone)]
struct LogFile {
    path: PathBuf,
    source: TokenSource,
    modified_at: DateTime<Utc>,
    snapshot: FileSnapshot,
    account_id: Option<String>,
}

struct Enumeration {
    files: Vec<LogFile>,
    completed: bool,
    error_count: usize,
}

impl Enumeration {
    fn empty() -> Self {
        Self {
            files: Vec::new(),
            completed: true,
            error_count: 0,
        }
    }
}

fn enumerate_jsonl(
    root: &Path,
    source: TokenSource,
    is_cancelled: &impl Fn() -> bool,
) -> Enumeration {
    let root = canonical_or_owned(root);
    match fs::metadata(&root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Enumeration {
                files: Vec::new(),
                completed: true,
                error_count: 0,
            };
        }
        Err(_) => {
            return Enumeration {
                files: Vec::new(),
                completed: false,
                error_count: 1,
            };
        }
        Ok(metadata) if !metadata.is_dir() => {
            return Enumeration {
                files: Vec::new(),
                completed: false,
                error_count: 1,
            };
        }
        Ok(_) => {}
    }
    let mut paths = vec![root];
    let mut files = Vec::new();
    let mut completed = true;
    let mut error_count = 0;
    while let Some(directory) = paths.pop() {
        if is_cancelled() {
            return Enumeration {
                files,
                completed: false,
                error_count: 0,
            };
        }
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(_) => {
                return Enumeration {
                    files,
                    completed: false,
                    error_count: 1,
                };
            }
        };
        for entry in entries {
            if is_cancelled() {
                return Enumeration {
                    files,
                    completed: false,
                    error_count: 0,
                };
            }
            let Ok(entry) = entry else {
                return Enumeration {
                    files,
                    completed: false,
                    error_count: 1,
                };
            };
            if is_hidden(&entry) {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                return Enumeration {
                    files,
                    completed: false,
                    error_count: 1,
                };
            };
            if file_type.is_dir() {
                paths.push(entry.path());
                continue;
            }
            if !file_type.is_file() || !is_supported_log_file(&entry.path(), source) {
                continue;
            }
            let path = entry.path();
            let Ok(metadata) = fs::metadata(&path) else {
                completed = false;
                error_count += 1;
                continue;
            };
            match log_file(path, source, metadata) {
                Ok(file) => files.push(file),
                Err(_) => {
                    completed = false;
                    error_count += 1;
                }
            }
        }
    }
    files.sort_by(|left, right| {
        right
            .modified_at
            .cmp(&left.modified_at)
            .then(left.path.cmp(&right.path))
    });
    Enumeration {
        files,
        completed,
        error_count,
    }
}

fn log_file(
    path: PathBuf,
    source: TokenSource,
    metadata: fs::Metadata,
) -> std::io::Result<LogFile> {
    let modified = metadata.modified()?;
    Ok(LogFile {
        snapshot: FileSnapshot {
            path: path.to_string_lossy().into_owned(),
            source: Some(source),
            size: i64::try_from(metadata.len()).unwrap_or(i64::MAX),
            modified_at: modified
                .duration_since(UNIX_EPOCH)
                .map_or(0.0, |duration| duration.as_secs_f64()),
            device_id: None,
        },
        path,
        source,
        modified_at: modified.into(),
        account_id: None,
    })
}

fn enumerate_antigravity_transcripts(root: &Path, is_cancelled: &impl Fn() -> bool) -> Enumeration {
    let mut result = Enumeration::empty();
    let entries = match fs::read_dir(canonical_or_owned(root)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return result,
        Err(_) => {
            return Enumeration {
                completed: false,
                error_count: 1,
                ..result
            };
        }
    };
    let transcript = |entry: std::io::Result<fs::DirEntry>| -> std::io::Result<Option<LogFile>> {
        let entry = entry?;
        if !entry.file_type()?.is_dir() || is_hidden(&entry) {
            return Ok(None);
        }
        let generated = entry.path().join(".system_generated");
        let logs = generated.join("logs");
        for dir in [&generated, &logs] {
            match fs::symlink_metadata(dir) {
                Ok(metadata) if metadata.is_dir() => {}
                Ok(_) => return Ok(None),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error),
            }
        }
        for name in ["transcript_full.jsonl", "transcript.jsonl"] {
            let path = logs.join(name);
            match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_file() => {
                    return log_file(path, TokenSource::Antigravity, metadata).map(Some);
                }
                Ok(_) => return Ok(None),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    };
    for entry in entries {
        if is_cancelled() {
            result.completed = false;
            break;
        }
        match transcript(entry) {
            Ok(Some(file)) => result.files.push(file),
            Ok(None) => {}
            Err(_) => {
                result.completed = false;
                result.error_count += 1;
            }
        }
    }
    result
}

fn enumerate_antigravity_orca_sessions(
    root: &Path,
    is_cancelled: &impl Fn() -> bool,
) -> Enumeration {
    let mut result = Enumeration::empty();
    let entries = match fs::read_dir(canonical_or_owned(root)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return result,
        Err(_) => {
            return Enumeration {
                completed: false,
                error_count: 1,
                ..result
            };
        }
    };
    for entry in entries {
        if is_cancelled() {
            result.completed = false;
            break;
        }
        let Ok(entry) = entry else {
            result.completed = false;
            result.error_count += 1;
            continue;
        };
        let Ok(file_type) = entry.file_type() else {
            result.completed = false;
            result.error_count += 1;
            continue;
        };
        if !file_type.is_dir() || is_hidden(&entry) {
            continue;
        }
        let brain = entry.path().join("brain");
        match fs::symlink_metadata(&brain) {
            Ok(metadata) if metadata.is_dir() => {
                let sub = enumerate_antigravity_transcripts(&brain, is_cancelled);
                result.files.extend(sub.files);
                result.completed &= sub.completed;
                result.error_count += sub.error_count;
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                result.completed = false;
                result.error_count += 1;
            }
        }
    }
    result
}

fn is_supported_log_file(path: &Path, source: TokenSource) -> bool {
    let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
        return false;
    };
    name.ends_with(".jsonl") || (source == TokenSource::Codex && name.ends_with(".jsonl.zst"))
}

fn codex_archive_match_key(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    Some(
        name.strip_suffix(".jsonl.zst")
            .map_or_else(|| name.to_owned(), |stem| format!("{stem}.jsonl")),
    )
}

fn platform_paths_equal(left: &Path, right: &Path) -> bool {
    #[cfg(windows)]
    return left
        .to_string_lossy()
        .eq_ignore_ascii_case(&right.to_string_lossy());
    #[cfg(not(windows))]
    return left == right;
}

fn is_hidden(entry: &fs::DirEntry) -> bool {
    if entry.file_name().to_string_lossy().starts_with('.') {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        entry
            .metadata()
            .is_ok_and(|metadata| metadata.file_attributes() & 0x2 != 0)
    }
    #[cfg(not(windows))]
    false
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, io::Write};

    use tempfile::tempdir;

    use super::*;
    use crate::cache::OriginKind;

    #[test]
    fn multi_profile_scan_prefers_full_transcripts_and_keeps_portable_ids() {
        let dir = tempdir().unwrap();
        let brains = [dir.path().join("mac-brain"), dir.path().join("win-brain")];
        let transcript = concat!(
            "{\"type\":\"USER_INPUT\",\"content\":\"Active Workspaces:\\n/tmp/project\"}\n",
            "{\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"step_index\":2,\"created_at\":\"2026-12-18T03:49:14Z\",\"model\":\"gemini\",\"input_tokens\":11,\"output_tokens\":9,\"cache_read_tokens\":47}\n",
        );
        let mut full_paths = Vec::new();
        for brain in &brains {
            let logs = brain.join("b31830b8-061a-4dd0-a100-4371357a4570/.system_generated/logs");
            fs::create_dir_all(&logs).unwrap();
            let full = logs.join("transcript_full.jsonl");
            fs::write(&full, transcript).unwrap();
            fs::write(
                logs.join("transcript.jsonl"),
                transcript.replace("47", "100"),
            )
            .unwrap();
            full_paths.push(full);
        }
        let first = parse_antigravity_file(&full_paths[0], 0, || false).unwrap();
        let second = parse_antigravity_file(&full_paths[1], 0, || false).unwrap();
        assert_eq!(first[0].id, second[0].id);
        assert_eq!(first[0].session_id, "b31830b8-061a-4dd0-a100-4371357a4570");
        assert_eq!(first[0].project_path, "/tmp/project");
        assert_eq!(first[0].usage.total, 67);
        let cache = TokenEventCache::open_or_create(&dir.path().join("cache.sqlite")).unwrap();
        let mut roots = roots(dir.path());
        roots.antigravity_brains.push(AccountLogRoot {
            account_id: "agy-work".into(),
            path: brains[0].clone(),
        });
        let claude = dir.path().join("work-claude/projects");
        fs::create_dir_all(&claude).unwrap();
        fs::write(
            claude.join("fixture.jsonl"),
            r#"{"timestamp":"2026-12-18T03:49:14Z","message":{"usage":{"input_tokens":4}}}"#,
        )
        .unwrap();
        roots.claude_profile_projects.push(AccountLogRoot {
            account_id: "claude-work".into(),
            path: claude,
        });
        let scanner =
            TokenLogScanner::new(roots, TokenDeviceMetadata::local_fallback(), Some(&cache));
        let first_scan = scanner.scan(None, None, || false);
        assert_eq!(first_scan.antigravity_file_count, 1);
        assert_eq!(first_scan.events.len(), 2);
        assert!(
            first_scan
                .events
                .iter()
                .any(|event| event.account_id.as_deref() == Some("agy-work"))
        );
        assert!(
            first_scan
                .events
                .iter()
                .any(|event| event.account_id.as_deref() == Some("claude-work"))
        );
        let extra = transcript
            .lines()
            .nth(1)
            .unwrap()
            .replace("\"step_index\":2", "\"step_index\":3");
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(&full_paths[0])
            .unwrap();
        writeln!(file, "{extra}").unwrap();
        let appended =
            parse_antigravity_file(&full_paths[0], transcript.len() as u64, || false).unwrap();
        assert_eq!(appended.len(), 1);
        assert_ne!(appended[0].id, first[0].id);
        assert_eq!(scanner.scan(None, None, || false).events.len(), 3);
        fs::remove_dir_all(&brains[0]).unwrap();
        assert_eq!(scanner.scan(None, None, || false).events.len(), 3);
    }

    fn roots(base: &Path) -> ScannerRoots {
        ScannerRoots::new(
            base.join("codex/sessions"),
            base.join("codex/archive"),
            base.join("claude/projects"),
            base.join("hermes/state.db"),
        )
    }

    fn configured(root: &Option<PathBuf>) -> &Path {
        root.as_deref().unwrap()
    }

    fn write_claude(path: &Path, request: &str, input: i64) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let value = serde_json::json!({
            "timestamp": "2026-01-01T00:00:00.000Z",
            "sessionId": "s",
            "requestId": request,
            "cwd": "/tmp/p",
            "message": {"model": "claude", "usage": {"input_tokens": input}},
        });
        fs::write(path, format!("{value}\n")).unwrap();
    }

    fn write_codex(path: &Path, input: i64) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let value = serde_json::json!({
            "timestamp": "2026-01-01T00:00:00.000Z",
            "payload": {
                "cwd": "/tmp/p",
                "model": "gpt",
                "info": {
                    "last_token_usage": {"input_tokens": input, "total_tokens": input},
                    "total_token_usage": {"input_tokens": input, "total_tokens": input},
                },
            },
        });
        fs::write(path, format!("{value}\n")).unwrap();
    }

    #[test]
    fn recursively_scans_files_but_not_jsonl_directories() {
        let directory = tempdir().unwrap();
        let roots = roots(directory.path());
        for index in 0..45 {
            write_claude(
                &configured(&roots.claude_projects).join(format!("nested/{index}.jsonl")),
                &index.to_string(),
                1,
            );
        }
        fs::create_dir_all(configured(&roots.claude_projects).join("ignored.jsonl")).unwrap();
        let scanner = TokenLogScanner::new(roots, TokenDeviceMetadata::local_fallback(), None);
        let result = scanner.scan(None, None, || false);
        assert_eq!(result.claude_file_count, 45);
        assert_eq!(result.events.len(), 45);
        assert_eq!(result.parse_error_count, 0);
    }

    #[cfg(unix)]
    #[test]
    fn root_metadata_failure_is_an_incomplete_scan() {
        use std::os::unix::fs::symlink;

        let directory = tempdir().unwrap();
        let root = directory.path().join("loop");
        symlink(&root, &root).unwrap();

        let enumeration = enumerate_jsonl(&root, TokenSource::Codex, &|| false);

        assert!(!enumeration.completed);
        assert_eq!(enumeration.error_count, 1);
        assert!(enumeration.files.is_empty());
    }

    #[test]
    fn cache_observes_growth_with_an_open_writer_and_deduplicates_requests() {
        let directory = tempdir().unwrap();
        let roots = roots(directory.path());
        let path = configured(&roots.claude_projects).join("one.jsonl");
        write_claude(&path, "a", 10);
        let cache =
            TokenEventCache::open_or_create(&directory.path().join("cache.sqlite")).unwrap();
        let scanner =
            TokenLogScanner::new(roots, TokenDeviceMetadata::local_fallback(), Some(&cache));
        assert_eq!(scanner.scan(None, None, || false).events[0].usage.total, 10);
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file, "{{\"timestamp\":\"2026-01-01T00:01:00.000Z\",\"sessionId\":\"s\",\"requestId\":\"a\",\"message\":{{\"usage\":{{\"input_tokens\":90}}}}}}").unwrap();
        writeln!(file, "{{\"timestamp\":\"2026-01-01T00:02:00.000Z\",\"sessionId\":\"s\",\"requestId\":\"b\",\"message\":{{\"usage\":{{\"input_tokens\":25}}}}}}").unwrap();
        let result = scanner.scan(None, None, || false);
        assert_eq!(result.events.len(), 2);
        assert_eq!(
            result
                .events
                .iter()
                .map(|event| event.usage.total)
                .sum::<i64>(),
            115
        );
        assert_eq!(
            cache
                .origin_file(
                    OriginKind::LocalLog,
                    &path.canonicalize().unwrap().to_string_lossy()
                )
                .unwrap()
                .unwrap()
                .event_count,
            2
        );
        assert_eq!(scanner.cached_result(None).unwrap().events.len(), 2);
    }

    #[test]
    fn full_parse_replaces_growth_when_mtime_regresses() {
        let directory = tempdir().unwrap();
        let roots = roots(directory.path());
        let path = configured(&roots.claude_projects).join("one.jsonl");
        write_claude(&path, "old", 10);
        let future = std::fs::FileTimes::new()
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(2_000_000_000));
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(future)
            .unwrap();
        let cache =
            TokenEventCache::open_or_create(&directory.path().join("cache.sqlite")).unwrap();
        let scanner =
            TokenLogScanner::new(roots, TokenDeviceMetadata::local_fallback(), Some(&cache));
        scanner.scan(None, None, || false);
        write_claude(&path, "new-a", 20);
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file, "{{\"timestamp\":\"2026-01-01T00:01:00.000Z\",\"requestId\":\"new-b\",\"message\":{{\"usage\":{{\"input_tokens\":30}}}}}}").unwrap();
        let result = scanner.scan(None, None, || false);
        assert_eq!(
            result
                .events
                .iter()
                .map(|event| event.usage.total)
                .sum::<i64>(),
            50
        );
    }

    #[test]
    fn preserves_missing_codex_and_prunes_missing_claude() {
        let directory = tempdir().unwrap();
        let roots = roots(directory.path());
        let codex = configured(&roots.codex_sessions).join("one.jsonl");
        let claude = configured(&roots.claude_projects).join("one.jsonl");
        write_codex(&codex, 10);
        write_claude(&claude, "one", 20);
        let cache =
            TokenEventCache::open_or_create(&directory.path().join("cache.sqlite")).unwrap();
        let scanner =
            TokenLogScanner::new(roots, TokenDeviceMetadata::local_fallback(), Some(&cache));
        assert_eq!(scanner.scan(None, None, || false).events.len(), 2);
        fs::remove_file(codex).unwrap();
        fs::remove_file(claude).unwrap();
        let result = scanner.scan(None, None, || false);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].source, TokenSource::Codex);
    }

    #[test]
    fn copied_then_archived_codex_session_counts_once() {
        let directory = tempdir().unwrap();
        let roots = roots(directory.path());
        let session = configured(&roots.codex_sessions).join("rollout.jsonl");
        let archive = configured(&roots.codex_archive).join("rollout.jsonl");
        write_codex(&session, 10);
        fs::create_dir_all(archive.parent().unwrap()).unwrap();
        let cache =
            TokenEventCache::open_or_create(&directory.path().join("cache.sqlite")).unwrap();
        let scanner =
            TokenLogScanner::new(roots, TokenDeviceMetadata::local_fallback(), Some(&cache));
        assert_eq!(scanner.scan(None, None, || false).events.len(), 1);

        fs::copy(&session, &archive).unwrap();
        assert_eq!(scanner.scan(None, None, || false).events.len(), 1);
        let cached_session = session.canonicalize().unwrap();
        let origin = cache
            .origin_file(OriginKind::LocalLog, &cached_session.to_string_lossy())
            .unwrap()
            .unwrap();
        let mut legacy = parse_codex_file(&session, 0, || false).unwrap().remove(0);
        legacy.id = "legacy-path-id".into();
        legacy.usage = crate::models::TokenUsage::new(11, 0, 0, 0, 0, 0, None);
        cache
            .replace_local_events(
                &FileSnapshot {
                    path: cached_session.to_string_lossy().into_owned(),
                    source: Some(TokenSource::Codex),
                    size: origin.file_size,
                    modified_at: origin.modified_at,
                    device_id: origin.device_id,
                },
                &[legacy],
                false,
            )
            .unwrap();
        fs::remove_file(&session).unwrap();
        let result = scanner.scan(None, None, || false);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].usage.total, 10);
        assert!(
            cache
                .origin_file(OriginKind::LocalLog, &cached_session.to_string_lossy())
                .unwrap()
                .is_none()
        );
        assert_eq!(cache.events(None).unwrap().len(), 1);
    }

    #[test]
    fn shorter_archive_preserves_usage_only_in_the_missing_session() {
        let directory = tempdir().unwrap();
        let roots = roots(directory.path());
        let session = configured(&roots.codex_sessions).join("rollout.jsonl");
        let archive = configured(&roots.codex_archive).join("rollout.jsonl");
        write_codex(&session, 10);
        let first_line = fs::read_to_string(&session).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&session)
            .unwrap()
            .write_all(b"{\"timestamp\":\"2026-01-01T00:00:01Z\",\"payload\":{\"info\":{\"total_token_usage\":{\"input_tokens\":20,\"total_tokens\":20},\"last_token_usage\":{\"input_tokens\":10,\"total_tokens\":10}}}}\n")
            .unwrap();
        let cached_session = session.canonicalize().unwrap();
        let cache =
            TokenEventCache::open_or_create(&directory.path().join("cache.sqlite")).unwrap();
        let scanner =
            TokenLogScanner::new(roots, TokenDeviceMetadata::local_fallback(), Some(&cache));
        assert_eq!(scanner.scan(None, None, || false).events.len(), 2);

        fs::create_dir_all(archive.parent().unwrap()).unwrap();
        fs::write(&archive, first_line).unwrap();
        fs::remove_file(&session).unwrap();
        let result = scanner.scan(None, None, || false);
        assert_eq!(result.events.len(), 2);
        assert_eq!(
            result
                .events
                .iter()
                .map(|event| event.usage.total)
                .sum::<i64>(),
            20
        );
        assert_eq!(
            cache
                .origin_file(OriginKind::LocalLog, &cached_session.to_string_lossy())
                .unwrap()
                .unwrap()
                .event_count,
            1
        );
    }

    #[test]
    fn cancellation_during_parse_writes_no_partial_cache() {
        let directory = tempdir().unwrap();
        let roots = roots(directory.path());
        let path = configured(&roots.claude_projects).join("large.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let contents = (0..2_000)
            .map(|index| format!("{{\"timestamp\":\"2026-01-01T00:00:00.000Z\",\"requestId\":\"{index}\",\"message\":{{\"usage\":{{\"input_tokens\":1}}}}}}"))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(path, contents).unwrap();
        let cache =
            TokenEventCache::open_or_create(&directory.path().join("cache.sqlite")).unwrap();
        let scanner =
            TokenLogScanner::new(roots, TokenDeviceMetadata::local_fallback(), Some(&cache));
        let checks = Cell::new(0);
        let result = scanner.scan(None, None, || {
            checks.set(checks.get() + 1);
            checks.get() >= 12
        });
        assert!(result.events.is_empty());
        assert!(cache.events(None).unwrap().is_empty());
    }

    #[test]
    fn cancelled_enumeration_does_not_prune_existing_cache() {
        let directory = tempdir().unwrap();
        let roots = roots(directory.path());
        let removed = configured(&roots.claude_projects).join("removed.jsonl");
        let kept = configured(&roots.claude_projects).join("kept.jsonl");
        write_claude(&removed, "removed", 10);
        write_claude(&kept, "kept", 20);
        let cache =
            TokenEventCache::open_or_create(&directory.path().join("cache.sqlite")).unwrap();
        let scanner =
            TokenLogScanner::new(roots, TokenDeviceMetadata::local_fallback(), Some(&cache));
        assert_eq!(scanner.scan(None, None, || false).events.len(), 2);
        fs::remove_file(removed).unwrap();

        let checks = Cell::new(0);
        scanner.scan(None, None, || {
            checks.set(checks.get() + 1);
            checks.get() >= 6
        });
        assert_eq!(scanner.cached_result(None).unwrap().events.len(), 2);
    }

    #[test]
    fn parser_version_rebuilds_existing_file_outside_refresh_window_once() {
        let directory = tempdir().unwrap();
        let roots = roots(directory.path());
        let path = configured(&roots.codex_sessions).join("one.jsonl");
        write_codex(&path, 10);
        let cache_path = directory.path().join("cache.sqlite");
        let cache = TokenEventCache::open_or_create(&cache_path).unwrap();
        let scanner =
            TokenLogScanner::new(roots, TokenDeviceMetadata::local_fallback(), Some(&cache));
        scanner.scan(None, None, || false);
        rusqlite::Connection::open(&cache_path)
            .unwrap()
            .execute("UPDATE origin_files SET parser_version = 3", [])
            .unwrap();
        write_codex(&path, 20);
        let future = DateTime::from_timestamp(2_000_000_000, 0).unwrap();
        let rebuilt = scanner.scan(Some(future), Some(future), || false);
        assert_eq!(rebuilt.events[0].usage.total, 20);
        fs::remove_file(path).unwrap();
        assert!(
            scanner
                .scan(Some(future), Some(future), || false)
                .events
                .is_empty()
        );
    }

    #[test]
    fn file_refresh_window_does_not_truncate_the_requested_event_window() {
        let directory = tempdir().unwrap();
        let roots = roots(directory.path());
        write_codex(&configured(&roots.codex_sessions).join("one.jsonl"), 10);
        let cache =
            TokenEventCache::open_or_create(&directory.path().join("cache.sqlite")).unwrap();
        let scanner =
            TokenLogScanner::new(roots, TokenDeviceMetadata::local_fallback(), Some(&cache));
        assert_eq!(scanner.scan(None, None, || false).events.len(), 1);

        let future = DateTime::from_timestamp(2_000_000_000, 0).unwrap();
        assert_eq!(scanner.scan(Some(future), None, || false).events.len(), 1);
    }

    #[test]
    fn unconfigured_roots_do_not_probe_or_prune_cached_history() {
        let directory = tempdir().unwrap();
        let configured_roots = roots(directory.path());
        let claude = configured(&configured_roots.claude_projects).join("one.jsonl");
        write_claude(&claude, "one", 10);
        let cache =
            TokenEventCache::open_or_create(&directory.path().join("cache.sqlite")).unwrap();
        TokenLogScanner::new(
            configured_roots,
            TokenDeviceMetadata::local_fallback(),
            Some(&cache),
        )
        .scan(None, None, || false);

        let scanner = TokenLogScanner::new(
            ScannerRoots::default(),
            TokenDeviceMetadata::local_fallback(),
            Some(&cache),
        );
        let result = scanner.scan(None, None, || false);
        assert_eq!(result.events.len(), 1);
        assert!(result.source_statuses.iter().all(|status| {
            status.path.is_empty()
                && !status.exists
                && status.total_file_count == 0
                && status.scanned_file_count == 0
        }));
        assert!(scanner.find_codex_files().is_empty());
        assert!(scanner.find_claude_files().is_empty());
        assert_eq!(cache.events(None).unwrap().len(), 1);
    }

    fn write_antigravity_transcript(brain: &Path, conv_id: &str, step: u64, tokens: i64) {
        let logs = brain.join(conv_id).join(".system_generated/logs");
        fs::create_dir_all(&logs).unwrap();
        let content = format!(
            "{{\"type\":\"USER_INPUT\",\"content\":\"Active Workspaces:\\n/tmp/project\"}}\n\
             {{\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"step_index\":{step},\"created_at\":\"2026-12-18T03:49:14Z\",\"model\":\"gemini-4-neon-high\",\"input_tokens\":{tokens},\"output_tokens\":0,\"cache_read_tokens\":0}}\n"
        );
        fs::write(logs.join("transcript_full.jsonl"), content).unwrap();
    }

    #[test]
    fn scans_orca_antigravity_sessions_and_cli_brain_grouped_by_root() {
        let dir = tempdir().unwrap();
        let default_brain = dir.path().join("home/.gemini/antigravity/brain");
        let cli_brain = dir.path().join("home/.gemini/antigravity-cli/brain");
        let orca_sessions = dir.path().join("home/orca/agy-sessions");

        write_antigravity_transcript(&default_brain, "conv-default", 1, 100);
        write_antigravity_transcript(&cli_brain, "conv-cli", 1, 200);
        write_antigravity_transcript(&orca_sessions.join("hash-a/brain"), "conv-orca-1", 1, 300);
        write_antigravity_transcript(&orca_sessions.join("hash-b/brain"), "conv-orca-2", 1, 400);
        // Duplicate conversation id/step/timestamp/tokens across roots should deduplicate cleanly.
        write_antigravity_transcript(&orca_sessions.join("hash-b/brain"), "conv-default", 1, 100);
        // Session without brain dir and hidden dir should be ignored without error.
        fs::create_dir_all(orca_sessions.join("hash-empty")).unwrap();
        fs::create_dir_all(orca_sessions.join(".hidden/brain")).unwrap();

        let cache = TokenEventCache::open_or_create(&dir.path().join("cache.sqlite")).unwrap();
        let mut scan_roots = roots(dir.path());
        scan_roots.antigravity_brains.push(AccountLogRoot {
            account_id: "default".into(),
            path: default_brain,
        });
        scan_roots.antigravity_cli_brain = Some(cli_brain);
        scan_roots.antigravity_orca_sessions = Some(orca_sessions.clone());

        let scanner = TokenLogScanner::new(
            scan_roots,
            TokenDeviceMetadata::local_fallback(),
            Some(&cache),
        );
        let result = scanner.scan(None, None, || false);
        assert_eq!(result.parse_error_count, 0);
        assert_eq!(result.events.len(), 4);
        assert_eq!(
            result
                .events
                .iter()
                .map(|event| event.usage.total)
                .sum::<i64>(),
            1000
        );
        // Orca sessions should appear as a single grouped Data Sources entry, not per hash.
        let orca_statuses = result
            .source_statuses
            .iter()
            .filter(|status| status.label == "Antigravity (Orca)")
            .collect::<Vec<_>>();
        assert_eq!(orca_statuses.len(), 1);
        assert_eq!(orca_statuses[0].path, orca_sessions.to_string_lossy());
        assert_eq!(orca_statuses[0].scanned_file_count, 3);
        assert_eq!(orca_statuses[0].total_file_count, 3);
        assert!(
            result
                .source_statuses
                .iter()
                .any(|status| status.label == "Antigravity CLI" && status.scanned_file_count == 1)
        );
        let cached = scanner.cached_result(None).unwrap();
        assert_eq!(cached.events.len(), 4);
        let cached_orca = cached
            .source_statuses
            .iter()
            .find(|status| status.label == "Antigravity (Orca)")
            .unwrap();
        assert_eq!(cached_orca.scanned_file_count, 3);
    }

    #[test]
    fn missing_optional_antigravity_roots_are_omitted_from_source_statuses() {
        let dir = tempdir().unwrap();
        let mut scan_roots = roots(dir.path());
        scan_roots.antigravity_brains.push(AccountLogRoot {
            account_id: "default".into(),
            path: dir.path().join("missing-default"),
        });
        scan_roots.antigravity_cli_brain = Some(dir.path().join("missing-cli"));
        scan_roots.antigravity_orca_sessions = Some(dir.path().join("missing-orca"));

        let scanner = TokenLogScanner::new(scan_roots, TokenDeviceMetadata::local_fallback(), None);
        let result = scanner.scan(None, None, || false);
        assert!(!result.source_statuses.iter().any(
            |status| status.label == "Antigravity CLI" || status.label == "Antigravity (Orca)"
        ));
        assert!(
            result
                .source_statuses
                .iter()
                .any(|status| status.label == "Antigravity brain")
        );
    }

    #[test]
    fn scans_codex_zstd_archives_and_cleans_up_moved_uncompressed_overlap() {
        use ruzstd::encoding::{CompressionLevel, compress_to_vec};

        let dir = tempdir().unwrap();
        let scan_roots = roots(dir.path());
        let session_path = configured(&scan_roots.codex_sessions).join("rollout-2026-04-06.jsonl");
        let archive_path =
            configured(&scan_roots.codex_archive).join("rollout-2026-04-06.jsonl.zst");
        write_codex(&session_path, 42);
        let raw = fs::read(&session_path).unwrap();
        fs::create_dir_all(configured(&scan_roots.codex_archive).join("ignored.jsonl.zst"))
            .unwrap();

        let cache = TokenEventCache::open_or_create(&dir.path().join("cache.sqlite")).unwrap();
        let scanner = TokenLogScanner::new(
            scan_roots,
            TokenDeviceMetadata::local_fallback(),
            Some(&cache),
        );
        let first = scanner.scan(None, None, || false);
        assert_eq!(first.events.len(), 1);
        assert_eq!(first.events[0].usage.total, 42);
        let original_id = first.events[0].id.clone();

        // Simulate Codex moving & compressing the session into archived_sessions/*.jsonl.zst.
        fs::remove_file(&session_path).unwrap();
        fs::write(
            &archive_path,
            compress_to_vec(raw.as_slice(), CompressionLevel::Fastest),
        )
        .unwrap();

        let second = scanner.scan(None, None, || false);
        assert_eq!(second.parse_error_count, 0);
        assert_eq!(second.events.len(), 1);
        assert_eq!(second.events[0].id, original_id);
        assert_eq!(second.events[0].usage.total, 42);
        assert_eq!(second.codex_file_count, 1);
        // The moved uncompressed session origin should be removed once the zst archive is indexed.
        let origins = cache.local_log_origins(None).unwrap();
        assert_eq!(origins.len(), 1);
        assert!(origins[0].0.ends_with("rollout-2026-04-06.jsonl.zst"));
    }

    #[test]
    fn orca_codex_fallback_scans_distinct_homes_and_deduplicates_symlinks() {
        let dir = tempdir().unwrap();
        let mut scan_roots = roots(dir.path());
        write_codex(
            &configured(&scan_roots.codex_sessions).join("main.jsonl"),
            10,
        );
        write_codex(
            &configured(&scan_roots.codex_archive).join("main-arch.jsonl"),
            20,
        );

        let orca_accounts = dir.path().join("orca/codex-accounts");
        let distinct_home = orca_accounts.join("acct-distinct/home");
        write_codex(&distinct_home.join("sessions/fallback.jsonl"), 30);
        write_codex(
            &distinct_home.join("archived_sessions/fallback-arch.jsonl"),
            40,
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let linked_home = orca_accounts.join("acct-linked/home");
            fs::create_dir_all(&linked_home).unwrap();
            symlink(
                configured(&scan_roots.codex_sessions),
                linked_home.join("sessions"),
            )
            .unwrap();
            symlink(
                configured(&scan_roots.codex_archive),
                linked_home.join("archived_sessions"),
            )
            .unwrap();
        }

        scan_roots.codex_orca_accounts = Some(orca_accounts);
        let scanner = TokenLogScanner::new(scan_roots, TokenDeviceMetadata::local_fallback(), None);
        let result = scanner.scan(None, None, || false);
        assert_eq!(result.parse_error_count, 0);
        assert_eq!(result.events.len(), 4);
        assert_eq!(
            result
                .events
                .iter()
                .map(|event| event.usage.total)
                .sum::<i64>(),
            100
        );
        // Only the distinct Orca home should appear; symlinked home must be deduplicated.
        assert_eq!(
            result
                .source_statuses
                .iter()
                .filter(|status| status.label == "Codex sessions (Orca)")
                .count(),
            1
        );
        assert_eq!(
            result
                .source_statuses
                .iter()
                .filter(|status| status.label == "Codex archive (Orca)")
                .count(),
            1
        );
    }
}
