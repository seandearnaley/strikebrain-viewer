//! One local SQLite database per source and encoder revision. A file's
//! vectors and identifying metadata commit together, including on pause.
mod related;
use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::fs::{self, File, Metadata, OpenOptions};
use std::hash::{BuildHasher as _, Hasher as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context as _, Result, ensure};
use half::f16;
use half::slice::HalfFloatSliceExt as _;
use rusqlite::{Connection, OptionalExtension as _, params};
use sha2::{Digest as _, Sha256};

use super::encoder::{EncodedFile, Soundtrack, WIDTH};
use super::fts;
use super::issues::{
    FolderIssueSummary, IndexIssue, build_issue, classify_issue, should_ignore_stored_failure,
};
use super::pack::{ModelProfile, SearchSettings, VisionDetail};
use super::results::{KindCounts, MatchProvenance, MediaKind, SegmentSpan, SemanticHeatmap};
use super::slab_cache::KeepingVectors;
use super::{Entry, Hit};
use crate::stage::load::open_regular;

const SCHEMA_VERSION: &str = "3";
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) fn f32_to_f16(values: &[f32]) -> Vec<f16> {
    let mut out = vec![f16::ZERO; values.len()];
    out.convert_from_f32_slice(values);
    out
}

pub(super) struct StoredVectors {
    pub bytes: Vec<u8>,
    pub spans: Option<Vec<u8>>,
    pub encoded_as: EncodedAs,
    pub text: Option<String>,
}

/// What a stored file was encoded as, which a pass compares with what it would
/// encode the file as now.
#[derive(Clone, Copy)]
pub(super) struct EncodedAs {
    media_kind: i64,
    soundtrack: Soundtrack,
    vision_tokens: Option<i64>,
}

/// Cache validation policy for a background indexing pass or checkpoint lookup.
#[derive(Clone, Copy, Debug)]
pub(super) struct CheckPolicy {
    pub media_vectors_enabled: bool,
    pub image_vision_tokens: usize,
    pub video_vision_tokens: usize,
    pub ffmpeg_stamp: Option<(u64, i64)>,
}

impl CheckPolicy {
    pub(super) fn from_settings(settings: SearchSettings, media_vectors_enabled: bool) -> Self {
        Self {
            media_vectors_enabled,
            image_vision_tokens: settings.vision_detail.max_tokens(),
            video_vision_tokens: settings.vision_detail.video_max_tokens(),
            ffmpeg_stamp: crate::video::ffmpeg_stamp(),
        }
    }

    fn vision_tokens_for(self, kind: MediaKind) -> Option<i64> {
        let tokens = match kind {
            MediaKind::Image => self.image_vision_tokens,
            MediaKind::Video => self.video_vision_tokens,
            MediaKind::Text | MediaKind::Audio => return None,
        };
        i64::try_from(tokens).ok()
    }

    pub(super) fn accepts(self, kind: MediaKind, stored: EncodedAs) -> bool {
        let wants_soundtrack = kind == MediaKind::Video && self.media_vectors_enabled;
        stored.media_kind == kind as i64
            && stored.vision_tokens == self.vision_tokens_for(kind)
            && !(wants_soundtrack && stored.soundtrack == Soundtrack::Pending)
    }
}

impl Default for CheckPolicy {
    fn default() -> Self {
        Self {
            media_vectors_enabled: false,
            image_vision_tokens: VisionDetail::default().max_tokens(),
            video_vision_tokens: VisionDetail::default().video_max_tokens(),
            ffmpeg_stamp: None,
        }
    }
}

fn failure_version(kind: MediaKind, ffmpeg_stamp: Option<(u64, i64)>) -> String {
    if kind != MediaKind::Video {
        return APP_VERSION.to_owned();
    }
    match ffmpeg_stamp {
        Some((len, mtime)) => format!("{APP_VERSION}+ffmpeg:{len}:{mtime}"),
        None => format!("{APP_VERSION}-noffmpeg"),
    }
}

struct WarmFile {
    size: i64,
    mtime: i64,
    encoded_as: EncodedAs,
}

/// Preloaded in-memory inventory of cached `files` and `text_docs` rows so warm
/// re-index passes skip per-file SQLite `SELECT` round-trips.
pub(super) struct WarmSnapshot {
    files: HashMap<String, WarmFile>,
    text_docs: HashMap<String, (i64, i64, i64)>,
    failed_files: HashMap<String, (i64, i64, i64, String)>,
}

impl WarmSnapshot {
    fn failed_reason(&self, key: &str, size: i64, stamp: i64, kind: MediaKind) -> Option<&str> {
        self.failed_files
            .get(key)
            .filter(|&&(s, m, k, _)| s == size && m == stamp && k == kind as i64)
            .map(|(_, _, _, reason)| reason.as_str())
    }
    fn matches_file(
        &self,
        key: &str,
        size: i64,
        stamp: i64,
        kind: MediaKind,
        policy: CheckPolicy,
    ) -> bool {
        self.files.get(key).is_some_and(|row| {
            row.size == size && row.mtime == stamp && policy.accepts(kind, row.encoded_as)
        })
    }

    fn has_lexical(&self, key: &str, size: i64, stamp: i64, kind: MediaKind) -> bool {
        self.text_docs
            .get(key)
            .is_some_and(|&row| row == (size, stamp, kind as i64))
    }
}

/// Metadata captured when probing an uncached file prior to batch encoding.
pub(super) struct PreparedFile {
    pub path: PathBuf,
    pub key: String,
    pub kind: MediaKind,
    pub size: i64,
    pub stamp: i64,
}

impl PreparedFile {
    pub(super) const fn version(&self) -> FileVersion {
        FileVersion {
            size: self.size,
            stamp: self.stamp,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FileVersion {
    size: i64,
    stamp: i64,
}

impl FileVersion {
    pub(super) fn of(path: &Path) -> Option<Self> {
        let meta = fs::symlink_metadata(path).ok()?;
        meta.is_file().then_some(())?;
        Some(Self {
            size: i64::try_from(meta.len()).ok()?,
            stamp: stamp(&meta).ok()?,
        })
    }
}

/// Outcome of probing a file against the current index and related ancestor indexes.
pub(super) enum ProbeOutcome {
    CachedHit,
    CachedFailure(String),
    ReusedRelated(Entry),
    NeedsEncode(PreparedFile),
}

fn encode_f16_bytes(vectors: &[f16]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(vectors.len() * 2);
    for v in vectors {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    bytes
}

fn encode_spans(spans: &[SegmentSpan]) -> Option<Vec<u8>> {
    if spans.is_empty() {
        return None;
    }
    let mut bytes = Vec::with_capacity(spans.len() * 16);
    for span in spans {
        bytes.extend_from_slice(&span.start_ms.to_le_bytes());
        bytes.extend_from_slice(&span.end_ms.to_le_bytes());
    }
    Some(bytes)
}

fn decode_spans(raw: Option<&[u8]>, vector_count: usize) -> Result<Vec<SegmentSpan>> {
    let Some(bytes) = raw else {
        return Ok(Vec::new());
    };
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    ensure!(
        bytes.len().is_multiple_of(16) && bytes.len() / 16 == vector_count,
        "Damaged search segment spans"
    );
    let mut spans = Vec::with_capacity(vector_count);
    for chunk in bytes.as_chunks::<16>().0 {
        let start_ms = u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]);
        let end_ms = u64::from_le_bytes([
            chunk[8], chunk[9], chunk[10], chunk[11], chunk[12], chunk[13], chunk[14], chunk[15],
        ]);
        spans.push(SegmentSpan { start_ms, end_ms });
    }
    Ok(spans)
}

pub(super) struct Index {
    db: Connection,
    root: PathBuf,
    _lock: File,
    related: related::Related,
    cancel: Arc<AtomicBool>,
    in_batch: bool,
}

impl Drop for Index {
    fn drop(&mut self) {
        if self.in_batch {
            let _committed = self.db.execute_batch("COMMIT");
            self.in_batch = false;
        }
    }
}

fn index_dir(base: &Path, profile: ModelProfile) -> PathBuf {
    base.join("indexes").join(profile.index_namespace(WIDTH))
}

fn prune_legacy_index_dirs(base: &Path) {
    let indexes = base.join("indexes");
    let Ok(entries) = fs::read_dir(&indexes) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with("gguf-")
            && (name.ends_with("-v1") || name.ends_with("-v2") || name.ends_with("-v3"))
        {
            let _removed = fs::remove_dir_all(entry.path());
        }
    }
}

pub(crate) fn index_path(base: &Path, profile: ModelProfile, root: &Path) -> PathBuf {
    let key = Sha256::digest(root.as_os_str().as_encoded_bytes());
    index_dir(base, profile).join(format!("{}.sqlite", hex::encode(key)))
}

#[derive(Debug)]
pub(crate) struct StoredIndex {
    pub path: PathBuf,
    pub label: String,
    pub bytes: u64,
    pub indexed_count: usize,
    pub issue_summary: FolderIssueSummary,
}

fn sqlite_sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

pub(crate) fn catalog(base: &Path, profile: ModelProfile) -> Result<Vec<StoredIndex>> {
    prune_legacy_index_dirs(base);
    let dir = index_dir(base, profile);
    if !dir.try_exists()? {
        return Ok(Vec::new());
    }
    let mut list = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "sqlite") {
            continue;
        }
        // One that cannot be read is listed too, by its file name, for it can
        // still be deleted.
        let (label, indexed_count, issue_summary) =
            indexed_folder_summary(&path).unwrap_or_else(|_| {
                let name = path.file_name().unwrap_or(path.as_os_str());
                (
                    name.to_string_lossy().into_owned(),
                    0,
                    FolderIssueSummary::default(),
                )
            });
        let wal_bytes = fs::metadata(sqlite_sidecar_path(&path, "-wal")).map_or(0, |m| m.len());
        list.push(StoredIndex {
            bytes: path.metadata()?.len().saturating_add(wal_bytes),
            path,
            label,
            indexed_count,
            issue_summary,
        });
    }
    list.sort_by(|a, b| a.label.cmp(&b.label));
    Ok(list)
}

/// The folder the index at `path` is of.
fn indexed_folder_summary(path: &Path) -> Result<(String, usize, FolderIssueSummary)> {
    let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let _timeout = db.busy_timeout(SQLITE_BUSY_TIMEOUT);
    let label: String = db.query_row("SELECT name FROM source LIMIT 1", [], |row| row.get(0))?;
    let indexed_raw: i64 = db
        .query_row("SELECT COUNT(*) FROM files", [], |row| row.get(0))
        .unwrap_or(0);
    let indexed_count = usize::try_from(indexed_raw).unwrap_or(0);
    let mut summary = FolderIssueSummary::default();
    if let Ok(mut stmt) = db.prepare("SELECT path, media_kind, reason FROM failed_files")
        && let Ok(mut rows) = stmt.query([])
    {
        while let Ok(Some(row)) = rows.next() {
            let Ok(rel): rusqlite::Result<String> = row.get(0) else {
                continue;
            };
            let Ok(kind_raw): rusqlite::Result<i64> = row.get(1) else {
                continue;
            };
            let Ok(reason): rusqlite::Result<String> = row.get(2) else {
                continue;
            };
            if should_ignore_stored_failure(&rel, &reason) {
                continue;
            }
            let kind = MediaKind::from_db(kind_raw).unwrap_or(MediaKind::Text);
            let (severity, _, _) = classify_issue(kind, &reason);
            summary.record(severity);
        }
    }
    Ok((label, indexed_count, summary))
}

pub(crate) fn cached_counts_by_kind(
    base: &Path,
    settings: SearchSettings,
    media_vectors_enabled: bool,
    root: &Path,
) -> KindCounts {
    let path = index_path(base, settings.profile, root);
    if !path.is_file() {
        return KindCounts::default();
    }
    let Ok(db) = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return KindCounts::default();
    };
    let _timeout = db.busy_timeout(SQLITE_BUSY_TIMEOUT);
    let policy = CheckPolicy::from_settings(settings, media_vectors_enabled);
    let mut counts = KindCounts::default();
    if let Ok(mut stmt) = db.prepare(
        "SELECT media_kind, vision_tokens, audio_vec, COUNT(*)
         FROM files
         GROUP BY media_kind, vision_tokens, audio_vec",
    ) && let Ok(mut rows) = stmt.query([])
    {
        while let Ok(Some(row)) = rows.next() {
            let Ok(kind_raw): rusqlite::Result<i64> = row.get(0) else {
                continue;
            };
            let Ok(kind) = MediaKind::from_db(kind_raw) else {
                continue;
            };
            let vision_tokens: Option<i64> = row.get(1).ok().flatten();
            let audio_vec: i64 = row.get(2).unwrap_or(0);
            let n_raw: i64 = row.get(3).unwrap_or(0);
            let stored = EncodedAs {
                media_kind: kind_raw,
                soundtrack: Soundtrack::from_db(audio_vec),
                vision_tokens,
            };
            if policy.accepts(kind, stored) {
                counts.add(kind, usize::try_from(n_raw).unwrap_or(0));
            }
        }
    }
    if let Ok(mut stmt) = db.prepare(
        "SELECT media_kind, app_version, COUNT(*)
         FROM failed_files
         GROUP BY media_kind, app_version",
    ) && let Ok(mut rows) = stmt.query([])
    {
        while let Ok(Some(row)) = rows.next() {
            let Ok(kind_raw): rusqlite::Result<i64> = row.get(0) else {
                continue;
            };
            let Ok(kind) = MediaKind::from_db(kind_raw) else {
                continue;
            };
            let Ok(version): rusqlite::Result<String> = row.get(1) else {
                continue;
            };
            let n_raw: i64 = row.get(2).unwrap_or(0);
            if version == failure_version(kind, policy.ffmpeg_stamp) {
                counts.add(kind, usize::try_from(n_raw).unwrap_or(0));
            }
        }
    }
    counts
}

fn read_issues_from_path(path: &Path) -> Result<Vec<IndexIssue>> {
    let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let _timeout = db.busy_timeout(SQLITE_BUSY_TIMEOUT);
    let label: String = db.query_row("SELECT name FROM source LIMIT 1", [], |row| row.get(0))?;
    let root = PathBuf::from(label);
    let mut stmt = db.prepare("SELECT path, media_kind, reason FROM failed_files")?;
    let mut rows = stmt.query([])?;
    let mut issues = Vec::new();
    while let Some(row) = rows.next()? {
        let rel: String = row.get(0)?;
        let kind_raw: i64 = row.get(1)?;
        let reason: String = row.get(2)?;
        if should_ignore_stored_failure(&rel, &reason) {
            continue;
        }
        let kind = MediaKind::from_db(kind_raw).unwrap_or(MediaKind::Text);
        issues.push(build_issue(&root, rel, kind, reason));
    }
    issues.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then_with(|| a.root.cmp(&b.root))
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    Ok(issues)
}

#[cfg(test)]
pub(crate) fn read_issues(
    base: &Path,
    profile: ModelProfile,
    root: &Path,
) -> Result<Vec<IndexIssue>> {
    let path = index_path(base, profile, root);
    if !path.try_exists()? {
        return Ok(Vec::new());
    }
    read_issues_from_path(&path)
}

pub(crate) fn read_all_issues(base: &Path, profile: ModelProfile) -> Result<Vec<IndexIssue>> {
    let dir = index_dir(base, profile);
    if !dir.try_exists()? {
        return Ok(Vec::new());
    }
    let mut all = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "sqlite") {
            continue;
        }
        if let Ok(issues) = read_issues_from_path(&path) {
            all.extend(issues);
        }
    }
    all.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then_with(|| a.root.cmp(&b.root))
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    Ok(all)
}

pub(crate) fn clear_folder_failures(base: &Path, profile: ModelProfile, root: &Path) -> Result<()> {
    let path = index_path(base, profile, root);
    if !path.try_exists()? {
        return Ok(());
    }
    let lock = index_lock(&path)?;
    lock.lock_shared()?;
    let db = Connection::open(&path)?;
    db.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
    db.execute("DELETE FROM failed_files", [])?;
    Ok(())
}

fn index_lock(path: &Path) -> std::io::Result<File> {
    File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("lock"))
}

pub(crate) fn delete_index(path: &Path) -> Result<()> {
    let lock = index_lock(path)?;
    lock.try_lock()
        .context("Pause indexing this folder before deleting its index")?;
    super::slab_cache::invalidate_db_path(path);
    fs::remove_file(path)?;
    for suffix in ["-wal", "-shm"] {
        let sidecar = sqlite_sidecar_path(path, suffix);
        if sidecar.exists() {
            let _removed = fs::remove_file(sidecar);
        }
    }
    Ok(())
}

impl Index {
    pub(super) fn open(base: &Path, profile: ModelProfile, root: &Path) -> Result<Self> {
        fs::create_dir_all(index_dir(base, profile))?;
        prune_legacy_index_dirs(base);
        let path = index_path(base, profile, root);
        let lock = index_lock(&path)?;
        if is_of_another_version(&path)? {
            delete_index(&path)?;
        }
        lock.lock_shared()?;
        let mut db = Connection::open(path)?;
        db.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -16000;",
        )?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS files(
                 path TEXT PRIMARY KEY,
                 size INTEGER NOT NULL,
                 mtime INTEGER NOT NULL,
                 media_kind INTEGER NOT NULL,
                 audio_vec INTEGER NOT NULL,
                 vision_tokens INTEGER,
                 vectors BLOB NOT NULL,
                 spans_ms BLOB
             ) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS partial_text(
                 path TEXT NOT NULL,
                 digest BLOB NOT NULL,
                 vector BLOB NOT NULL,
                 PRIMARY KEY(path, digest)
             ) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS index_meta(
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             ) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS atlas_coords(
                 scope TEXT NOT NULL,
                 path TEXT NOT NULL,
                 x REAL NOT NULL,
                 y REAL NOT NULL,
                 PRIMARY KEY(scope, path)
             ) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS atlas_coords_path ON atlas_coords(path);
             CREATE TABLE IF NOT EXISTS failed_files(
                 path TEXT PRIMARY KEY,
                 size INTEGER NOT NULL,
                 mtime INTEGER NOT NULL,
                 media_kind INTEGER NOT NULL,
                 reason TEXT NOT NULL,
                 app_version TEXT NOT NULL
             ) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS media_metadata_checked(
                 path TEXT PRIMARY KEY,
                 size INTEGER NOT NULL,
                 mtime INTEGER NOT NULL
             ) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS source(id INTEGER PRIMARY KEY, name TEXT NOT NULL);
             CREATE TEMP TABLE seen(
                 path TEXT PRIMARY KEY,
                 keep_vectors INTEGER NOT NULL DEFAULT 1
             ) WITHOUT ROWID;",
        )?;
        verify_or_seed_meta(&tx, profile)?;
        forget_checks_of_another_version(&tx)?;
        tx.execute(
            "INSERT OR IGNORE INTO source VALUES(1,?)",
            [root.to_string_lossy().as_ref()],
        )?;
        fts::ensure_schema(&tx)?;
        tx.commit()?;
        Ok(Self {
            db,
            root: root.to_owned(),
            _lock: lock,
            related: related::Related::new(base, profile, root),
            cancel: Arc::default(),
            in_batch: false,
        })
    }

    pub(super) fn begin_batch(&mut self) -> Result<()> {
        if !self.in_batch {
            self.db.execute_batch("BEGIN IMMEDIATE")?;
            self.in_batch = true;
        }
        Ok(())
    }

    pub(super) fn commit_batch(&mut self) -> Result<()> {
        if self.in_batch {
            self.db.execute_batch("COMMIT")?;
            self.in_batch = false;
        }
        Ok(())
    }

    /// Preloads all cached file stamps and lexical metadata rows into RAM in
    /// one sequential scan so warm re-index passes avoid per-file SQLite queries.
    pub(super) fn preload_warm(&self, ffmpeg_stamp: Option<(u64, i64)>) -> Result<WarmSnapshot> {
        let mut files = HashMap::new();
        {
            let mut stmt = self.db.prepare(
                "SELECT path, size, mtime, media_kind, audio_vec, vision_tokens FROM files",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let key: String = row.get(0)?;
                files.insert(
                    key,
                    WarmFile {
                        size: row.get(1)?,
                        mtime: row.get(2)?,
                        encoded_as: EncodedAs {
                            media_kind: row.get(3)?,
                            soundtrack: Soundtrack::from_db(row.get(4)?),
                            vision_tokens: row.get(5)?,
                        },
                    },
                );
            }
        }
        let mut text_docs = HashMap::new();
        {
            let mut stmt = self
                .db
                .prepare("SELECT path, size, mtime, media_kind FROM text_docs")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let key: String = row.get(0)?;
                text_docs.insert(key, (row.get(1)?, row.get(2)?, row.get(3)?));
            }
        }
        let mut failed_files = HashMap::new();
        let video_ver = failure_version(MediaKind::Video, ffmpeg_stamp);
        {
            let mut stmt = self.db.prepare(
                "SELECT path, size, mtime, media_kind, reason FROM failed_files
                 WHERE (media_kind != ?1 AND app_version = ?2)
                    OR (media_kind = ?1 AND app_version = ?3)",
            )?;
            let mut rows = stmt.query(params![MediaKind::Video as i64, APP_VERSION, video_ver])?;
            while let Some(row) = rows.next()? {
                let key: String = row.get(0)?;
                failed_files.insert(key, (row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?));
            }
        }
        Ok(WarmSnapshot {
            files,
            text_docs,
            failed_files,
        })
    }

    pub(super) fn with_cancel(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancel = cancel;
        self
    }

    #[cfg(test)]
    pub(super) fn cached(&self) -> Result<Vec<Entry>> {
        read_entries(&self.db, &self.root, &self.root)
    }

    pub(super) fn keep_folder(&self, folder: &str) -> Result<()> {
        let inside = keys_inside(folder, std::path::MAIN_SEPARATOR);
        for table in [
            "files",
            "failed_files",
            "text_docs",
            "media_metadata_checked",
        ] {
            self.db.execute(
                &format!(
                    "INSERT OR IGNORE INTO seen(path)
                     SELECT path FROM {table} WHERE substr(path, 1, length(?1)) = ?1"
                ),
                [&inside],
            )?;
        }
        Ok(())
    }

    /// Evicts the rows of files this session has not seen, once the inventory
    /// is finished. Returns the absolute paths pruned from the index so readers
    /// can reconcile incrementally without reloading SQLite.
    pub(super) fn reconcile(&mut self) -> Result<Vec<PathBuf>> {
        self.commit_batch()?;
        let tx = self.db.transaction()?;
        let removed_keys = {
            let mut stmt = tx.prepare(
                "DELETE FROM files
                 WHERE NOT EXISTS (SELECT 1 FROM seen WHERE seen.path=files.path AND keep_vectors)
                 RETURNING path",
            )?;
            stmt.query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()?
        };
        tx.execute_batch(
            "DELETE FROM partial_text;
             DELETE FROM failed_files WHERE path NOT IN (SELECT path FROM seen);
             DELETE FROM media_metadata_checked WHERE path NOT IN (SELECT path FROM seen);",
        )?;
        fts::reconcile_text(&tx)?;
        for key in &removed_keys {
            tx.prepare_cached("DELETE FROM atlas_coords WHERE path = ?1")?
                .execute([key])?;
        }
        tx.commit()?;
        Ok(removed_keys
            .into_iter()
            .map(|key| self.root.join(key))
            .collect())
    }

    #[cfg(test)]
    pub(super) fn upsert_text_for_test(
        &mut self,
        key: &str,
        size: i64,
        stamp: i64,
        content: &str,
    ) -> Result<()> {
        fts::upsert_text(
            &self.db,
            key,
            size,
            stamp,
            MediaKind::from_path(Path::new(key)),
            content,
        )
    }

    #[cfg(test)]
    pub(super) fn check_fts_integrity_for_test(&self) -> Result<()> {
        self.db.execute(
            "INSERT INTO text_fts(text_fts) VALUES('integrity-check')",
            [],
        )?;
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn vectors(
        &mut self,
        path: &Path,
        encode: impl FnOnce(File) -> Result<Vec<f32>>,
    ) -> Result<Entry> {
        self.checkpoint_and_read(
            path,
            MediaKind::from_path(path),
            CheckPolicy::default(),
            |source| encode(source.file).map(EncodedFile::vectors_only),
        )
    }

    /// Checkpoints `path`, and reads what is stored of it if that was a cache hit.
    #[cfg(test)]
    pub(super) fn checkpoint_and_read(
        &mut self,
        path: &Path,
        kind: MediaKind,
        policy: CheckPolicy,
        encode: impl FnOnce(SourceFile) -> Result<EncodedFile>,
    ) -> Result<Entry> {
        if let Some(fresh) = self.checkpoint(path, kind, policy, encode)? {
            return Ok(fresh);
        }
        self.cached()?
            .into_iter()
            .find(|entry| entry.hit.path == path)
            .context("A cache hit is stored")
    }

    /// Indexes a media file's header metadata/tags into SQLite FTS5 without
    /// writing a new vector row, used when media indexing is disabled or the
    /// multimodal projector is not installed yet. Existing vectors for
    /// unchanged files are kept; modified files retire stale vectors on reconcile.
    pub(super) fn index_media_metadata_only(&mut self, path: &Path, kind: MediaKind) -> Result<()> {
        let key = path
            .strip_prefix(&self.root)?
            .to_str()
            .context("Invalid search path")?;
        let meta = fs::symlink_metadata(path)?;
        ensure!(meta.is_file(), "File is no longer a regular file");
        let stamp = stamp(&meta)?;
        let size = i64::try_from(meta.len())?;
        let mut has_text = false;
        let mut opens = true;
        if kind == MediaKind::Image {
            if fts::has_current_text(&self.db, key, size, stamp, kind)? {
                has_text = true;
            } else if !self.found_without_text(key, size, stamp)? {
                if let Some(prompt) = crate::metadata::extract_searchable_prompt_text(path) {
                    fts::upsert_text(&self.db, key, size, stamp, kind, &prompt)?;
                    has_text = true;
                } else {
                    fts::delete_text(&self.db, key)?;
                    opens = open_regular(path).is_ok();
                }
            }
        } else {
            backfill_lexical(&self.db, &self.cancel, kind, path, key, size, stamp)?;
            has_text = fts::has_current_text(&self.db, key, size, stamp, kind)?;
        }
        if has_text || !opens {
            self.db
                .prepare_cached("DELETE FROM media_metadata_checked WHERE path = ?1")?
                .execute([key])?;
        } else {
            self.db
                .prepare_cached(
                    "INSERT OR REPLACE INTO media_metadata_checked(path, size, mtime) VALUES(?1, ?2, ?3)",
                )?
                .execute(params![key, size, stamp])?;
        }
        self.db
            .prepare_cached(
                "INSERT OR IGNORE INTO seen(path, keep_vectors)
                 VALUES(?1, EXISTS(SELECT 1 FROM files WHERE path=?1 AND size=?2 AND mtime=?3))",
            )?
            .execute(params![key, size, stamp])?;
        Ok(())
    }

    fn found_without_text(&self, key: &str, size: i64, stamp: i64) -> Result<bool> {
        Ok(self
            .db
            .prepare_cached(
                "SELECT 1 FROM media_metadata_checked WHERE path = ?1 AND size = ?2 AND mtime = ?3",
            )?
            .exists(params![key, size, stamp])?)
    }

    /// Probes one file against the warm in-memory snapshot and any
    /// overlapping ancestor index, returning [`ProbeOutcome::NeedsEncode`] only
    /// when fresh model inference is required.
    pub(super) fn probe_file(
        &mut self,
        path: &Path,
        kind: MediaKind,
        policy: CheckPolicy,
        warm: &WarmSnapshot,
    ) -> Result<ProbeOutcome> {
        let key = path
            .strip_prefix(&self.root)?
            .to_str()
            .context("Invalid search path")?;
        let meta = fs::symlink_metadata(path)?;
        ensure!(meta.is_file(), "File is no longer a regular file");
        let stamp = stamp(&meta)?;
        let size = i64::try_from(meta.len())?;

        if warm.matches_file(key, size, stamp, kind, policy) {
            self.db
                .prepare_cached("INSERT OR IGNORE INTO seen(path) VALUES(?)")?
                .execute([key])?;
            if kind != MediaKind::Image && !warm.has_lexical(key, size, stamp, kind) {
                backfill_lexical(&self.db, &self.cancel, kind, path, key, size, stamp)?;
            }
            return Ok(ProbeOutcome::CachedHit);
        }
        if let Some(reason) = warm.failed_reason(key, size, stamp, kind) {
            self.db
                .prepare_cached("INSERT OR IGNORE INTO seen(path, keep_vectors) VALUES(?, 0)")?
                .execute([key])?;
            return Ok(ProbeOutcome::CachedFailure(reason.to_owned()));
        }

        if let Some(stored) = self
            .related
            .find(path, size, stamp)
            .filter(|stored| policy.accepts(kind, stored.encoded_as))
        {
            let vectors = decode_vectors(&stored.bytes)?;
            let spans = decode_spans(stored.spans.as_deref(), vectors.len() / WIDTH)?;
            self.store(
                key,
                size,
                stamp,
                &stored.bytes,
                kind,
                stored.spans.as_deref(),
                stored.encoded_as.soundtrack,
                stored.encoded_as.vision_tokens,
            )?;
            if let Some(text) = stored.text.filter(|t| !t.trim().is_empty()) {
                fts::upsert_text(&self.db, key, size, stamp, kind, &text)?;
            } else {
                backfill_lexical(&self.db, &self.cancel, kind, path, key, size, stamp)?;
            }
            self.db
                .prepare_cached("INSERT OR IGNORE INTO seen(path) VALUES(?)")?
                .execute([key])?;
            return Ok(ProbeOutcome::ReusedRelated(Entry {
                hit: Hit {
                    path: path.to_owned(),
                    size: meta.len(),
                    modified: stamp,
                    kind,
                    provenance: MatchProvenance::default(),
                    snippet: None,
                    span: None,
                },
                vectors,
                spans,
            }));
        }

        Ok(ProbeOutcome::NeedsEncode(PreparedFile {
            path: path.to_owned(),
            key: key.to_owned(),
            kind,
            size,
            stamp,
        }))
    }

    /// Verifies that `prepared` did not change on disk while batch-encoding and
    /// writes its vectors, segment spans, and lexical text into SQLite.
    pub(super) fn commit_encoded(
        &mut self,
        prepared: &PreparedFile,
        opened: &Metadata,
        encoded: EncodedFile,
        policy: CheckPolicy,
    ) -> Result<Entry> {
        let after = fs::symlink_metadata(&prepared.path)?;
        let expected_len = u64::try_from(prepared.size)?;
        ensure!(
            after.is_file()
                && opened.len() == expected_len
                && after.len() == expected_len
                && stamp(&after)? == prepared.stamp
                && stamp(opened)? == prepared.stamp,
            "File changed during indexing"
        );
        let vectors = f32_to_f16(&encoded.vectors);
        ensure!(
            !vectors.is_empty() && vectors.len().is_multiple_of(WIDTH),
            "Encoder returned invalid vector length"
        );
        ensure!(
            encoded.spans.is_empty() || encoded.spans.len() == vectors.len() / WIDTH,
            "Encoder returned mismatched segment span count"
        );
        let bytes = encode_f16_bytes(&vectors);
        let span_bytes = encode_spans(&encoded.spans);
        self.store(
            &prepared.key,
            prepared.size,
            prepared.stamp,
            &bytes,
            prepared.kind,
            span_bytes.as_deref(),
            encoded.soundtrack,
            policy.vision_tokens_for(prepared.kind),
        )?;
        if let Some(text) = encoded.text {
            if text.trim().is_empty() {
                fts::delete_text(&self.db, &prepared.key)?;
            } else {
                fts::upsert_text(
                    &self.db,
                    &prepared.key,
                    prepared.size,
                    prepared.stamp,
                    prepared.kind,
                    &text,
                )?;
            }
        } else {
            backfill_lexical(
                &self.db,
                &self.cancel,
                prepared.kind,
                &prepared.path,
                &prepared.key,
                prepared.size,
                prepared.stamp,
            )?;
        }
        if (prepared.kind == MediaKind::Text && expected_len > PASSAGE_CACHE_MIN)
            || (matches!(prepared.kind, MediaKind::Audio | MediaKind::Video)
                && encoded.spans.len() > 1)
        {
            self.db
                .prepare_cached("DELETE FROM partial_text WHERE path=?")?
                .execute([&prepared.key])?;
        }
        self.db
            .prepare_cached("INSERT OR IGNORE INTO seen(path) VALUES(?)")?
            .execute([&prepared.key])?;
        Ok(Entry {
            hit: Hit {
                path: prepared.path.clone(),
                size: expected_len,
                modified: prepared.stamp,
                kind: prepared.kind,
                provenance: MatchProvenance::default(),
                snippet: None,
                span: None,
            },
            vectors,
            spans: encoded.spans,
        })
    }

    #[cfg(test)]
    pub(super) fn record_failure(
        &self,
        path: &Path,
        kind: MediaKind,
        reason: &str,
        ffmpeg_stamp: Option<(u64, i64)>,
    ) -> Result<()> {
        let read = FileVersion::of(path).unwrap();
        self.record_failure_of(path, read, kind, reason, ffmpeg_stamp)
    }

    pub(super) fn record_failure_of(
        &self,
        path: &Path,
        read: FileVersion,
        kind: MediaKind,
        reason: &str,
        ffmpeg_stamp: Option<(u64, i64)>,
    ) -> Result<()> {
        let Some(key) = path.strip_prefix(&self.root)?.to_str() else {
            return Ok(());
        };
        if FileVersion::of(path) != Some(read) {
            return Ok(());
        }
        let FileVersion { size, stamp } = read;
        let has_vectors: i64 = self
            .db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM files WHERE path=?1 AND size=?2 AND mtime=?3)",
            )?
            .query_row(params![key, size, stamp], |row| row.get(0))?;
        if has_vectors != 0 {
            return Ok(());
        }
        let clipped = if reason.len() > 240 {
            reason
                .get(..reason.floor_char_boundary(240))
                .unwrap_or(reason)
        } else {
            reason
        };
        let version = failure_version(kind, ffmpeg_stamp);
        self.db
            .prepare_cached(
                "INSERT OR REPLACE INTO failed_files(path, size, mtime, media_kind, reason, app_version) VALUES(?,?,?,?,?,?)",
            )?
            .execute(params![key, size, stamp, kind as i64, clipped, version])?;
        self.db
            .prepare_cached("DELETE FROM text_docs WHERE path=?1 AND (size!=?2 OR mtime!=?3)")?
            .execute(params![key, size, stamp])?;
        self.db
            .prepare_cached("DELETE FROM media_metadata_checked WHERE path = ?1")?
            .execute([key])?;
        self.db
            .prepare_cached("INSERT OR IGNORE INTO seen(path, keep_vectors) VALUES(?, 0)")?
            .execute([key])?;
        Ok(())
    }

    /// Keeps what is stored of a file that could not be read this time, as
    /// when a network drive drops out for a moment: only a file that is gone
    /// or has changed loses it when the pass ends.
    pub(super) fn keep_unread(&self, path: &Path) -> Result<()> {
        let Some(key) = path.strip_prefix(&self.root)?.to_str() else {
            return Ok(());
        };
        match fs::symlink_metadata(path) {
            Ok(meta) => {
                // One whose date cannot be stored has nothing stored of it.
                let (Ok(size), Ok(stamp)) = (i64::try_from(meta.len()), stamp(&meta)) else {
                    return Ok(());
                };
                self.db
                    .prepare_cached(
                        "INSERT OR IGNORE INTO seen(path, keep_vectors)
                         SELECT path, MAX(vectors) FROM (
                             SELECT path, 1 AS vectors FROM files
                                 WHERE path=?1 AND size=?2 AND mtime=?3
                             UNION ALL
                             SELECT path, 0 FROM text_docs
                                 WHERE path=?1 AND size=?2 AND mtime=?3)
                         GROUP BY path",
                    )?
                    .execute(params![key, size, stamp])?;
            }
            // Gone, unless it is the drive that is.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && self.root.exists() => {}
            Err(_) => {
                self.db
                    .prepare_cached("INSERT OR IGNORE INTO seen(path) VALUES(?)")?
                    .execute([key])?;
            }
        }
        Ok(())
    }

    fn mark_fast_hit(
        &self,
        key: &str,
        size: i64,
        stamp: i64,
        kind: MediaKind,
        policy: CheckPolicy,
    ) -> Result<bool> {
        let wants_soundtrack = kind == MediaKind::Video && policy.media_vectors_enabled;
        let matched = self
            .db
            .prepare_cached(
                "INSERT OR IGNORE INTO seen(path) SELECT path FROM files
                 WHERE path=?1 AND size=?2 AND mtime=?3 AND media_kind=?4
                 AND vision_tokens IS ?5 AND NOT (?6 AND audio_vec=?7)",
            )?
            .execute(params![
                key,
                size,
                stamp,
                kind as i64,
                policy.vision_tokens_for(kind),
                wants_soundtrack,
                Soundtrack::Pending as i64,
            ])?;
        Ok(matched != 0)
    }

    /// A background cache hit marks the row seen without reading its vector blob.
    /// An audio-enabled video pass retries missing or unverified soundtracks, and
    /// image/video rows validate their stored `vision_tokens` budget.
    pub(super) fn checkpoint(
        &mut self,
        path: &Path,
        kind: MediaKind,
        policy: CheckPolicy,
        encode: impl FnOnce(SourceFile) -> Result<EncodedFile>,
    ) -> Result<Option<Entry>> {
        let key = path
            .strip_prefix(&self.root)?
            .to_str()
            .context("Invalid search path")?;
        let meta = fs::symlink_metadata(path)?;
        ensure!(meta.is_file(), "File is no longer a regular file");
        let stamp = stamp(&meta)?;
        let size = i64::try_from(meta.len())?;
        let hit = Hit {
            path: path.to_owned(),
            size: meta.len(),
            modified: stamp,
            kind,
            provenance: MatchProvenance::default(),
            snippet: None,
            span: None,
        };
        if self.mark_fast_hit(key, size, stamp, kind, policy)? {
            backfill_lexical(&self.db, &self.cancel, kind, path, key, size, stamp)?;
            return Ok(None);
        }
        let (vectors, spans) = if let Some(stored) = self
            .related
            .find(path, size, stamp)
            .filter(|stored| policy.accepts(kind, stored.encoded_as))
        {
            let vectors = decode_vectors(&stored.bytes)?;
            let spans = decode_spans(stored.spans.as_deref(), vectors.len() / WIDTH)?;
            self.store(
                key,
                size,
                stamp,
                &stored.bytes,
                kind,
                stored.spans.as_deref(),
                stored.encoded_as.soundtrack,
                stored.encoded_as.vision_tokens,
            )?;
            if let Some(text) = stored.text.filter(|t| !t.trim().is_empty()) {
                fts::upsert_text(&self.db, key, size, stamp, kind, &text)?;
            } else {
                backfill_lexical(&self.db, &self.cancel, kind, path, key, size, stamp)?;
            }
            (vectors, spans)
        } else {
            self.encode_and_store(path, key, &meta, size, stamp, kind, policy, encode)?
        };
        if (kind == MediaKind::Text && meta.len() > PASSAGE_CACHE_MIN)
            || (matches!(kind, MediaKind::Audio | MediaKind::Video) && spans.len() > 1)
        {
            self.db
                .prepare_cached("DELETE FROM partial_text WHERE path=?")?
                .execute([key])?;
        }
        self.db
            .prepare_cached("INSERT OR IGNORE INTO seen(path) VALUES(?)")?
            .execute([key])?;
        Ok(Some(Entry {
            hit,
            vectors,
            spans,
        }))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper factoring out cache-miss encoding from checkpoint"
    )]
    fn encode_and_store(
        &self,
        path: &Path,
        key: &str,
        meta: &Metadata,
        size: i64,
        stamp: i64,
        kind: MediaKind,
        policy: CheckPolicy,
        encode: impl FnOnce(SourceFile) -> Result<EncodedFile>,
    ) -> Result<(Vec<f16>, Vec<SegmentSpan>)> {
        let (file, opened) = open_regular(path)?.context("File is no longer readable")?;
        let encoded = encode(SourceFile {
            file,
            db: &self.db,
            key,
        })?;
        let after = fs::symlink_metadata(path)?;
        ensure!(
            after.is_file()
                && opened.len() == meta.len()
                && after.len() == meta.len()
                && self::stamp(&after)? == stamp
                && self::stamp(&opened)? == stamp,
            "File changed during indexing"
        );
        let vectors = f32_to_f16(&encoded.vectors);
        ensure!(
            !vectors.is_empty() && vectors.len().is_multiple_of(WIDTH),
            "Encoder returned invalid vector length"
        );
        ensure!(
            encoded.spans.is_empty() || encoded.spans.len() == vectors.len() / WIDTH,
            "Encoder returned mismatched segment span count"
        );
        let bytes = encode_f16_bytes(&vectors);
        let span_bytes = encode_spans(&encoded.spans);
        self.store(
            key,
            size,
            stamp,
            &bytes,
            kind,
            span_bytes.as_deref(),
            encoded.soundtrack,
            policy.vision_tokens_for(kind),
        )?;
        if let Some(text) = encoded.text {
            if text.trim().is_empty() {
                fts::delete_text(&self.db, key)?;
            } else {
                fts::upsert_text(&self.db, key, size, stamp, kind, &text)?;
            }
        } else {
            backfill_lexical(&self.db, &self.cancel, kind, path, key, size, stamp)?;
        }
        Ok((vectors, encoded.spans))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "direct column insert into SQLite files table"
    )]
    fn store(
        &self,
        key: &str,
        size: i64,
        stamp: i64,
        bytes: &[u8],
        kind: MediaKind,
        spans_ms: Option<&[u8]>,
        soundtrack: Soundtrack,
        vision_tokens: Option<i64>,
    ) -> Result<()> {
        // Only a replacement can leave old text behind. Cached pictures
        // should never take a write lock on the full-text database.
        if kind == MediaKind::Image {
            fts::delete_text(&self.db, key)?;
        }
        self.db
            .prepare_cached(
                "INSERT OR REPLACE INTO files(path,size,mtime,vectors,media_kind,spans_ms,audio_vec,vision_tokens) VALUES(?,?,?,?,?,?,?,?)",
            )?
            .execute(params![
                key,
                size,
                stamp,
                bytes,
                kind as i64,
                spans_ms,
                soundtrack as i64,
                vision_tokens,
            ])?;
        self.db
            .prepare_cached("DELETE FROM failed_files WHERE path = ?")?
            .execute([key])?;
        self.db
            .prepare_cached("DELETE FROM media_metadata_checked WHERE path = ?")?
            .execute([key])?;
        // Its place in every Atlas scope was for what the file held before.
        self.db
            .prepare_cached("DELETE FROM atlas_coords WHERE path = ?")?
            .execute([key])?;
        Ok(())
    }
}

/// Short documents finish in one visit. Long documents can span minutes or a restart.
pub(super) const PASSAGE_CACHE_MIN: u64 = 64 * 1024;

pub(super) struct SourceFile<'db> {
    pub file: File,
    db: &'db Connection,
    key: &'db str,
}

/// Borrowed handle to `partial_text` checkpoint rows, split out from
/// [`SourceFile`] when ownership of its `File` descriptor is transferred to a
/// streaming decoder (such as `symphonia`).
pub(super) struct SegmentCache<'db> {
    db: &'db Connection,
    key: &'db str,
}

impl SegmentCache<'_> {
    /// Looks up a previously encoded segment/passage vector by arbitrary SHA-256 digest.
    pub(super) fn cached_digest(&self, digest: &[u8]) -> Result<Option<Vec<f32>>> {
        let found: Option<Vec<u8>> = self
            .db
            .prepare_cached("SELECT vector FROM partial_text WHERE path=? AND digest=?")?
            .query_row(params![self.key, digest], |row| row.get(0))
            .optional()?;
        found
            .map(|bytes| {
                let half_vec = decode_vectors(&bytes)?;
                let mut out = vec![0.0_f32; half_vec.len()];
                half_vec.convert_to_f32_slice(&mut out);
                Ok(out)
            })
            .transpose()
    }

    /// Persists one encoded segment/passage vector by arbitrary SHA-256 digest.
    pub(super) fn store_digest(&self, digest: &[u8], vector: &[f32]) -> Result<()> {
        let index = Path::new(self.db.path().unwrap_or_default());
        let writing = KeepingVectors::begin(index);
        self.write_digest(digest, vector)?;
        writing.end();
        Ok(())
    }

    fn write_digest(&self, digest: &[u8], vector: &[f32]) -> Result<()> {
        let bytes = encode_f16_bytes(&f32_to_f16(vector));
        self.db
            .prepare_cached(
                "INSERT OR REPLACE INTO partial_text(path,digest,vector) VALUES(?,?,?)",
            )?
            .execute(params![self.key, digest, bytes])?;
        Ok(())
    }
}

impl<'db> SourceFile<'db> {
    /// Splits the opened file descriptor from its SQLite segment checkpoint cache.
    pub(super) fn into_parts(self) -> (File, SegmentCache<'db>) {
        (
            self.file,
            SegmentCache {
                db: self.db,
                key: self.key,
            },
        )
    }

    /// Looks up a previously encoded segment/passage vector by arbitrary SHA-256 digest.
    pub(super) fn cached_digest(&self, digest: &[u8]) -> Result<Option<Vec<f32>>> {
        SegmentCache {
            db: self.db,
            key: self.key,
        }
        .cached_digest(digest)
    }

    /// Persists one encoded segment/passage vector by arbitrary SHA-256 digest.
    pub(super) fn store_digest(&self, digest: &[u8], vector: &[f32]) -> Result<()> {
        SegmentCache {
            db: self.db,
            key: self.key,
        }
        .store_digest(digest, vector)
    }

    /// Looks up a previously encoded passage vector by content digest.
    pub(super) fn cached_passage(&self, text: &str) -> Result<Option<Vec<f32>>> {
        let digest = Sha256::digest(text.as_bytes());
        self.cached_digest(&digest[..])
    }

    /// Persists one encoded passage vector for resumable long-document indexing.
    pub(super) fn store_passage(&self, text: &str, vector: &[f32]) -> Result<()> {
        let digest = Sha256::digest(text.as_bytes());
        self.store_digest(&digest[..], vector)
    }

    /// Each passage is encoded independently with the same document prompt. Reusing
    /// its digest is valid even after an edit, and a partial file never enters results.
    #[cfg(test)]
    pub(super) fn passage(
        &self,
        text: &str,
        encode: impl FnOnce() -> Result<Vec<f32>>,
    ) -> Result<(Vec<f32>, bool)> {
        if let Some(vector) = self.cached_passage(text)? {
            return Ok((vector, true));
        }
        let vector = encode()?;
        self.store_passage(text, &vector)?;
        Ok((vector, false))
    }
}

static READONLY_SNAPSHOT_SEQ: AtomicU64 = AtomicU64::new(1);

pub(super) struct ReadOnlyDb {
    conn: Option<Connection>,
    temp_dir: Option<PathBuf>,
}

impl std::ops::Deref for ReadOnlyDb {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        self.conn
            .as_ref()
            .expect("ReadOnlyDb connection stays open until Drop")
    }
}

impl Drop for ReadOnlyDb {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            if self.temp_dir.is_none() {
                let _ended = conn.execute_batch("ROLLBACK;");
            }
            drop(conn);
        }
        if let Some(dir) = self.temp_dir.take() {
            let _removed = fs::remove_dir_all(dir);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileMetaStamp {
    exists: bool,
    len: u64,
    mtime: Option<i64>,
}

fn file_meta_stamp(path: &Path) -> FileMetaStamp {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => FileMetaStamp {
            exists: true,
            len: meta.len(),
            mtime: stamp(&meta).ok(),
        },
        _ => FileMetaStamp {
            exists: false,
            len: 0,
            mtime: None,
        },
    }
}

const SNAPSHOT_DIR_PREFIX: &str = "strikebrain-viewer-ro";
pub(super) const KEY_DIR_PREFIX: &str = "strikebrain-viewer-cli";

pub(super) fn private_temp_dir_maker(name: &str) -> Option<u32> {
    let (pid, tag) = [SNAPSHOT_DIR_PREFIX, KEY_DIR_PREFIX]
        .iter()
        .find_map(|prefix| name.strip_prefix(prefix)?.strip_prefix('-'))?
        .split_once('-')?;
    let maker: u32 = pid.parse().ok()?;
    let as_made = maker.to_string() == pid
        && tag.len() == 32
        && tag.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    as_made.then_some(maker)
}

pub(super) fn create_private_temp_dir(prefix: &str) -> Result<PathBuf> {
    let base = std::env::temp_dir();
    let pid = std::process::id();
    for _ in 0..32 {
        let seq = READONLY_SNAPSHOT_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut h1 = RandomState::new().build_hasher();
        h1.write_u64(seq);
        let mut h2 = RandomState::new().build_hasher();
        h2.write_u32(pid);
        let candidate = base.join(format!(
            "{prefix}-{pid}-{:016x}{:016x}",
            h1.finish(),
            h2.finish()
        ));
        let builder = {
            #[cfg(unix)]
            {
                let mut builder = fs::DirBuilder::new();
                std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
                builder
            }
            #[cfg(not(unix))]
            {
                fs::DirBuilder::new()
            }
        };
        match builder.create(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.into()),
        }
    }
    anyhow::bail!("Could not allocate exclusive temporary directory")
}

fn copy_private_file(src: &Path, dst: &Path) -> Result<()> {
    let (mut reader, _) = open_regular(src)?.context("Expected regular SQLite index file")?;
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut writer = opts.open(dst)?;
    std::io::copy(&mut reader, &mut writer)?;
    Ok(())
}

fn open_temp_snapshot(path: &Path) -> Result<ReadOnlyDb> {
    open_temp_snapshot_inner(path, || {})
}

fn open_temp_snapshot_inner(path: &Path, mut before_wal_copy: impl FnMut()) -> Result<ReadOnlyDb> {
    let wal_path = sqlite_sidecar_path(path, "-wal");
    for _ in 0..5 {
        let db_before = file_meta_stamp(path);
        let wal_before = file_meta_stamp(&wal_path);
        let temp_dir = create_private_temp_dir(SNAPSHOT_DIR_PREFIX)?;
        let copy_db = temp_dir.join("index.sqlite");
        let copy_wal = sqlite_sidecar_path(&copy_db, "-wal");
        let copied = (|| -> Result<bool> {
            copy_private_file(path, &copy_db)?;
            if wal_before.exists && wal_before.len > 0 {
                before_wal_copy();
                match copy_private_file(&wal_path, &copy_wal) {
                    Ok(()) => {}
                    Err(err)
                        if err
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
                    {
                        return Ok(false);
                    }
                    Err(err) => return Err(err),
                }
            }
            Ok(true)
        })();
        match copied {
            Ok(false) => {
                let _removed = fs::remove_dir_all(&temp_dir);
                continue;
            }
            Err(err) => {
                let _removed = fs::remove_dir_all(&temp_dir);
                if file_meta_stamp(path) != db_before || file_meta_stamp(&wal_path) != wal_before {
                    continue;
                }
                return Err(err);
            }
            Ok(true) => {}
        }
        let db_after = file_meta_stamp(path);
        let wal_after = file_meta_stamp(&wal_path);
        if db_before != db_after || wal_before != wal_after {
            let _removed = fs::remove_dir_all(&temp_dir);
            continue;
        }
        let opened = (|| -> Result<Connection> {
            let db =
                Connection::open_with_flags(&copy_db, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            let _timeout = db.busy_timeout(SQLITE_BUSY_TIMEOUT);
            db.execute_batch("PRAGMA query_only = ON;")?;
            Ok(db)
        })();
        return match opened {
            Ok(conn) => Ok(ReadOnlyDb {
                conn: Some(conn),
                temp_dir: Some(temp_dir),
            }),
            Err(err) => {
                let _removed = fs::remove_dir_all(&temp_dir);
                Err(err)
            }
        };
    }
    let shm_exists = sqlite_sidecar_path(path, "-shm")
        .try_exists()
        .unwrap_or(false);
    ensure!(
        shm_exists,
        "Index database changed while snapshotting: {}",
        path.display()
    );
    let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let _timeout = db.busy_timeout(SQLITE_BUSY_TIMEOUT);
    db.execute_batch(
        "PRAGMA query_only = ON; BEGIN DEFERRED; SELECT 1 FROM sqlite_master LIMIT 1;",
    )?;
    Ok(ReadOnlyDb {
        conn: Some(db),
        temp_dir: None,
    })
}

pub(super) struct ScopeFileRecord {
    pub size: i64,
    pub mtime: i64,
    pub kind: MediaKind,
    pub encoded_as: EncodedAs,
}

pub(super) struct ScopeIndexInventory {
    pub files: HashMap<String, ScopeFileRecord>,
    pub text_docs: HashMap<String, (i64, i64, MediaKind)>,
    pub failed_files: HashMap<String, (i64, i64)>,
    pub metadata_checked: HashMap<String, (i64, i64)>,
}

pub(super) fn open_cli_reader(
    store: &Path,
    profile: ModelProfile,
    root: &Path,
) -> Result<Option<ReadOnlyDb>> {
    let path = index_path(store, profile, root);
    if !path.try_exists()? {
        return Ok(None);
    }
    let db = open_temp_snapshot(&path)?;
    let readable = db.table_exists(None, "files")? && meta_matches(&db, profile)?;
    Ok(readable.then_some(db))
}

pub(super) struct DiscoveredIndexes {
    pub roots: Vec<(PathBuf, ReadOnlyDb)>,
    pub failures: Vec<String>,
}

pub(super) fn open_indexed_roots_read_only(
    base: &Path,
    profile: ModelProfile,
) -> DiscoveredIndexes {
    let mut out = DiscoveredIndexes {
        roots: Vec::new(),
        failures: Vec::new(),
    };
    let dir = index_dir(base, profile);
    match dir.try_exists() {
        Ok(false) => return out,
        Ok(true) => {}
        Err(err) => {
            out.failures.push(format!(
                "{}: could not inspect index directory ({err})",
                dir.display()
            ));
            return out;
        }
    }
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) => {
            out.failures.push(format!(
                "{}: could not read index directory ({err})",
                dir.display()
            ));
            return out;
        }
    };
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(err) => {
                out.failures.push(format!(
                    "{}: could not list index entry ({err})",
                    dir.display()
                ));
                continue;
            }
        };
        if path.extension().is_none_or(|ext| ext != "sqlite") {
            continue;
        }
        let db = match open_temp_snapshot(&path) {
            Ok(db) => db,
            Err(err) => {
                out.failures
                    .push(format!("{}: could not open index ({err})", path.display()));
                continue;
            }
        };
        match (
            db.table_exists(None, "files"),
            db.table_exists(None, "index_meta"),
        ) {
            (Ok(true), Ok(true)) => match meta_matches(&db, profile) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(err) => {
                    out.failures.push(format!(
                        "{}: could not validate index ({err})",
                        path.display()
                    ));
                    continue;
                }
            },
            (Ok(_), Ok(_)) => continue,
            (Err(err), _) | (_, Err(err)) => {
                out.failures.push(format!(
                    "{}: could not validate index ({err})",
                    path.display()
                ));
                continue;
            }
        }
        match db.query_row("SELECT name FROM source LIMIT 1", [], |row| {
            row.get::<_, String>(0)
        }) {
            Ok(name) if !name.is_empty() => out.roots.push((PathBuf::from(name), db)),
            Ok(_) | Err(rusqlite::Error::QueryReturnedNoRows) => {}
            Err(err) => out.failures.push(format!(
                "{}: could not read index root ({err})",
                path.display()
            )),
        }
    }
    out.roots.sort_by(|a, b| a.0.cmp(&b.0));
    out.failures.sort();
    out
}

/// The keys between which everything inside `scope` lies, or none for all of `root`.
pub(super) fn scope_bounds(root: &Path, scope: &Path) -> Result<Option<(String, String)>> {
    let relative = scope
        .strip_prefix(root)
        .context("Search scope outside index root")?
        .to_str()
        .context("Invalid search scope")?;
    if relative.is_empty() {
        return Ok(None);
    }
    let separator = std::path::MAIN_SEPARATOR;
    let after = char::from_u32(u32::from(separator) + 1).expect("path separator is ASCII");
    Ok(Some((
        format!("{relative}{separator}"),
        format!("{relative}{after}"),
    )))
}

fn query_scope_files(
    db: &Connection,
    bounds: Option<&(String, String)>,
) -> Result<HashMap<String, ScopeFileRecord>> {
    let mut files = HashMap::new();
    if !db.table_exists(None, "files")? {
        return Ok(files);
    }
    let mut stmt;
    let mut rows = if let Some((lo, hi)) = bounds {
        stmt = db.prepare(
            "SELECT path, size, mtime, media_kind, audio_vec, vision_tokens FROM files WHERE path >= ?1 AND path < ?2",
        )?;
        stmt.query(params![lo, hi])?
    } else {
        stmt = db
            .prepare("SELECT path, size, mtime, media_kind, audio_vec, vision_tokens FROM files")?;
        stmt.query([])?
    };
    while let Some(row) = rows.next()? {
        let path: String = row.get(0)?;
        let media_kind: i64 = row.get(3)?;
        let kind = MediaKind::from_db(media_kind)?;
        files.insert(
            path,
            ScopeFileRecord {
                size: row.get(1)?,
                mtime: row.get(2)?,
                kind,
                encoded_as: EncodedAs {
                    media_kind,
                    soundtrack: Soundtrack::from_db(row.get(4)?),
                    vision_tokens: row.get(5)?,
                },
            },
        );
    }
    Ok(files)
}

pub(super) fn index_scope_inventory(
    db: &Connection,
    root: &Path,
    scope: &Path,
    ffmpeg_stamp: Option<(u64, i64)>,
) -> Result<ScopeIndexInventory> {
    let bounds = scope_bounds(root, scope)?;
    let files = query_scope_files(db, bounds.as_ref())?;
    let mut text_docs = HashMap::new();
    let mut failed_files = HashMap::new();
    let mut metadata_checked = HashMap::new();
    if db.table_exists(None, "text_docs")? {
        let mut stmt;
        let mut rows = if let Some((lo, hi)) = &bounds {
            stmt = db.prepare(
                "SELECT path, size, mtime, media_kind FROM text_docs WHERE path >= ?1 AND path < ?2",
            )?;
            stmt.query(params![lo, hi])?
        } else {
            stmt = db.prepare("SELECT path, size, mtime, media_kind FROM text_docs")?;
            stmt.query([])?
        };
        while let Some(row) = rows.next()? {
            let path: String = row.get(0)?;
            let size: i64 = row.get(1)?;
            let mtime: i64 = row.get(2)?;
            let kind = MediaKind::from_db(row.get(3)?)?;
            text_docs.insert(path, (size, mtime, kind));
        }
    }
    if db.table_exists(None, "failed_files")? {
        let video_ver = failure_version(MediaKind::Video, ffmpeg_stamp);
        let mut stmt;
        let mut rows = if let Some((lo, hi)) = &bounds {
            stmt = db.prepare(
                "SELECT path, size, mtime FROM failed_files
                 WHERE path >= ?1 AND path < ?2
                   AND ((media_kind != ?3 AND app_version = ?4)
                        OR (media_kind = ?3 AND app_version = ?5))",
            )?;
            stmt.query(params![
                lo,
                hi,
                MediaKind::Video as i64,
                APP_VERSION,
                video_ver
            ])?
        } else {
            stmt = db.prepare(
                "SELECT path, size, mtime FROM failed_files
                 WHERE (media_kind != ?1 AND app_version = ?2)
                    OR (media_kind = ?1 AND app_version = ?3)",
            )?;
            stmt.query(params![MediaKind::Video as i64, APP_VERSION, video_ver])?
        };
        while let Some(row) = rows.next()? {
            failed_files.insert(row.get(0)?, (row.get(1)?, row.get(2)?));
        }
    }
    if db.table_exists(None, "media_metadata_checked")? {
        let mut stmt;
        let mut rows = if let Some((lo, hi)) = &bounds {
            stmt = db.prepare(
                "SELECT path, size, mtime FROM media_metadata_checked WHERE path >= ?1 AND path < ?2",
            )?;
            stmt.query(params![lo, hi])?
        } else {
            stmt = db.prepare("SELECT path, size, mtime FROM media_metadata_checked")?;
            stmt.query([])?
        };
        while let Some(row) = rows.next()? {
            metadata_checked.insert(row.get(0)?, (row.get(1)?, row.get(2)?));
        }
    }
    Ok(ScopeIndexInventory {
        files,
        text_docs,
        failed_files,
        metadata_checked,
    })
}

/// Opens `root`'s index to read it, unless there is none, or none of this
/// profile and version.
pub(super) fn open_reader(
    store: &Path,
    profile: ModelProfile,
    root: &Path,
) -> Result<Option<Connection>> {
    let path = index_path(store, profile, root);
    if !path.try_exists()? {
        return Ok(None);
    }
    let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let _timeout = db.busy_timeout(SQLITE_BUSY_TIMEOUT);
    // The first reader may arrive between SQLite creating the file and committing its schema.
    let readable = db.table_exists(None, "files")? && meta_matches(&db, profile)?;
    Ok(readable.then_some(db))
}

pub(super) fn library_entries(
    store: &Path,
    profile: ModelProfile,
    root: &Path,
    scope: &Path,
) -> Result<Vec<Entry>> {
    match open_reader(store, profile, root)? {
        Some(db) => read_entries(&db, root, scope),
        None => Ok(Vec::new()),
    }
}

/// Stored segment vectors and optional timestamp spans read for a single file.
pub(super) struct FileSegments {
    pub vectors: Vec<f16>,
    pub spans: Vec<SegmentSpan>,
}

/// Reads stored segment vectors and spans for a single file directly from
/// `root`'s SQLite index without scanning the full table or invoking any ML
/// runtime. Returns `None` when the file is absent or modified on disk.
pub(super) fn read_file_segments(
    store: &Path,
    profile: ModelProfile,
    root: &Path,
    path: &Path,
) -> Result<Option<FileSegments>> {
    let Ok(relative) = path.strip_prefix(root) else {
        return Ok(None);
    };
    let Some(key) = relative.to_str() else {
        return Ok(None);
    };
    let Some(db) = open_reader(store, profile, root)? else {
        return Ok(None);
    };
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(None);
    };
    if !meta.is_file() {
        return Ok(None);
    }
    let size = i64::try_from(meta.len()).unwrap_or(i64::MAX);
    let stamp = stamp(&meta)?;
    let Some(stored) = lookup(&db, key, size, stamp)? else {
        return Ok(None);
    };
    let vectors = decode_vectors(&stored.bytes)?;
    let spans = decode_spans(stored.spans.as_deref(), vectors.len() / WIDTH)?;
    Ok(Some(FileSegments { vectors, spans }))
}

/// Reads stored embeddings for a single file directly from `root`'s SQLite
/// index without scanning the full table or invoking any ML runtime. Returns
/// `None` when the file is absent from the index or modified on disk since indexing.
pub(super) fn read_file_vectors(
    store: &Path,
    profile: ModelProfile,
    root: &Path,
    path: &Path,
) -> Result<Option<Vec<f32>>> {
    let Some(segments) = read_file_segments(store, profile, root, path)? else {
        return Ok(None);
    };
    let mut f32s = vec![0.0_f32; segments.vectors.len()];
    half::slice::HalfFloatSliceExt::convert_to_f32_slice(segments.vectors.as_slice(), &mut f32s);
    Ok(Some(f32s))
}

/// Persisted 2D Atlas projection coordinate stored in the root SQLite index
/// (`STR-66`, Phase 3 Atlas readiness).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AtlasCoord {
    pub path: PathBuf,
    pub x: f32,
    pub y: f32,
}

fn atlas_scope_key(root: &Path, scope: &Path) -> String {
    let Ok(rel) = scope.strip_prefix(root) else {
        return String::new();
    };
    let mut parts = Vec::new();
    for comp in rel.components() {
        parts.push(comp.as_os_str().to_string_lossy().into_owned());
    }
    parts.join("/")
}

/// Reads persisted 2D Atlas coordinates from `root`'s
/// SQLite `atlas_coords` table for `scope` (empty if not yet populated).
pub(crate) fn read_atlas_coords(
    store: &Path,
    profile: ModelProfile,
    root: &Path,
    scope: &Path,
) -> Result<Vec<AtlasCoord>> {
    let Some(db) = open_reader(store, profile, root)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut stmt = db.prepare(
        "SELECT a.path, a.x, a.y
         FROM atlas_coords a
         INNER JOIN files f ON f.path = a.path
         WHERE a.scope = ?1
         ORDER BY a.path ASC",
    )?;
    let mut rows = stmt.query([atlas_scope_key(root, scope)])?;
    while let Some(row) = rows.next()? {
        let rel: String = row.get(0)?;
        out.push(AtlasCoord {
            path: root.join(rel),
            x: row.get(1)?,
            y: row.get(2)?,
        });
    }
    Ok(out)
}

/// Persists 2D Atlas coordinates into `root`'s
/// SQLite `atlas_coords` table under `scope` transactionally.
pub(crate) fn write_atlas_coords(
    store: &Path,
    profile: ModelProfile,
    root: &Path,
    scope: &Path,
    coords: &[AtlasCoord],
) -> Result<()> {
    if coords.is_empty() {
        return Ok(());
    }
    let scope_key = atlas_scope_key(root, scope);
    let path = index_path(store, profile, root);
    let lock = index_lock(&path)?;
    lock.lock_shared()?;
    if !path.try_exists()? {
        return Ok(());
    }
    let mut index = Index::open(store, profile, root)?;
    let tx = index
        .db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let writing = KeepingVectors::begin(&path);
    for item in coords {
        let Ok(rel) = item.path.strip_prefix(root) else {
            continue;
        };
        let Some(key) = rel.to_str() else {
            continue;
        };
        tx.prepare_cached(
            "INSERT OR REPLACE INTO atlas_coords(scope, path, x, y) VALUES(?1, ?2, ?3, ?4)",
        )?
        .execute(params![scope_key, key, item.x, item.y])?;
    }
    tx.commit()?;
    drop(index);
    writing.end();
    Ok(())
}

/// Scores every indexed segment/passage of `path` against `query_vector` from
/// the matching root's resident slab (falling back to SQLite) and returns a
/// normalized [`SemanticHeatmap`].
pub(crate) fn score_file_heatmap(
    store: &Path,
    profile: ModelProfile,
    roots: &[PathBuf],
    path: &Path,
    query_vector: &[f32],
    text_contents: Option<&str>,
) -> Option<SemanticHeatmap> {
    let root = roots
        .iter()
        .filter(|r| path.starts_with(r))
        .max_by_key(|r| r.components().count())?;
    let (vectors, spans) = if let Ok(Some((vectors, spans))) =
        super::slab_cache::file_segments(store, profile, roots, path)
    {
        (vectors, spans)
    } else {
        let segments = read_file_segments(store, profile, root, path).ok()??;
        (segments.vectors, segments.spans)
    };
    super::slab::score_segments_to_heatmap(path, &vectors, &spans, query_vector, text_contents)
}

fn expected_meta(profile: ModelProfile) -> [(&'static str, String); 4] {
    [
        ("profile_id", profile.id().to_owned()),
        ("revision", profile.revision().to_owned()),
        ("dim", WIDTH.to_string()),
        ("schema_version", SCHEMA_VERSION.to_owned()),
    ]
}

fn is_of_another_version(path: &Path) -> Result<bool> {
    if !path.try_exists()? {
        return Ok(false);
    }
    let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let _timeout = db.busy_timeout(SQLITE_BUSY_TIMEOUT);
    Ok(db.table_exists(None, "index_meta")?
        && stored_meta(&db, "schema_version")?.is_some_and(|found| found != SCHEMA_VERSION))
}

fn stored_meta(db: &Connection, key: &str) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT value FROM index_meta WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()?)
}

fn verify_or_seed_meta(tx: &rusqlite::Transaction<'_>, profile: ModelProfile) -> Result<()> {
    for (key, expected) in expected_meta(profile) {
        match stored_meta(tx, key)? {
            Some(found) => ensure!(
                found == expected,
                "Search index metadata mismatch for {key}: expected {expected}, found {found}"
            ),
            None => {
                tx.execute(
                    "INSERT INTO index_meta(key, value) VALUES(?1, ?2)",
                    params![key, expected],
                )?;
            }
        }
    }
    Ok(())
}

/// Another version of the app may find text where this one found none.
fn forget_checks_of_another_version(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    const CHECKED_BY: &str = "metadata_checked_by";
    if stored_meta(tx, CHECKED_BY)?.as_deref() != Some(APP_VERSION) {
        tx.execute("DELETE FROM media_metadata_checked", [])?;
        tx.execute(
            "INSERT OR REPLACE INTO index_meta(key, value) VALUES(?1, ?2)",
            [CHECKED_BY, APP_VERSION],
        )?;
    }
    Ok(())
}

fn meta_matches(db: &Connection, profile: ModelProfile) -> Result<bool> {
    for (key, expected) in expected_meta(profile) {
        if stored_meta(db, key)? != Some(expected) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn read_entries(db: &Connection, root: &Path, scope: &Path) -> Result<Vec<Entry>> {
    let select = "SELECT path, vectors, size, mtime, media_kind, spans_ms FROM files";
    let mut stmt;
    let mut rows = if let Some((lo, hi)) = scope_bounds(root, scope)? {
        stmt = db.prepare(&format!(
            "{select} WHERE path >= ? AND path < ? ORDER BY path"
        ))?;
        stmt.query([lo, hi])?
    } else {
        stmt = db.prepare(&format!("{select} ORDER BY path"))?;
        stmt.query([])?
    };
    let mut entries = Vec::new();
    while let Some(row) = rows.next()? {
        let relative = PathBuf::from(row.get::<_, String>(0)?);
        ensure!(
            !relative.as_os_str().is_empty()
                && relative
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_))),
            "Invalid cached search path"
        );
        let path = root.join(relative);
        let kind = MediaKind::from_db(row.get(4)?)?;
        let vectors = decode_vectors(&row.get::<_, Vec<u8>>(1)?)?;
        let raw_spans: Option<Vec<u8>> = row.get(5)?;
        let spans = decode_spans(raw_spans.as_deref(), vectors.len() / WIDTH)?;
        entries.push(Entry {
            hit: Hit {
                kind,
                path,
                size: u64::try_from(row.get::<_, i64>(2)?)?,
                modified: row.get(3)?,
                provenance: MatchProvenance::default(),
                snippet: None,
                span: None,
            },
            vectors,
            spans,
        });
    }
    Ok(entries)
}

fn lookup(db: &Connection, key: &str, size: i64, stamp: i64) -> Result<Option<StoredVectors>> {
    let mut stmt = db.prepare_cached(
        "SELECT vectors, spans_ms, media_kind, audio_vec, vision_tokens FROM files WHERE path=? AND size=? AND mtime=?",
    )?;
    let mut rows = stmt.query(params![key, size, stamp])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    Ok(Some(StoredVectors {
        bytes: row.get(0)?,
        spans: row.get(1)?,
        encoded_as: EncodedAs {
            media_kind: row.get(2)?,
            soundtrack: Soundtrack::from_db(row.get(3)?),
            vision_tokens: row.get(4)?,
        },
        text: None,
    }))
}

fn lookup_text(db: &Connection, key: &str, size: i64, stamp: i64) -> Result<Option<String>> {
    Ok(db
        .prepare_cached("SELECT content FROM text_docs WHERE path=?1 AND size=?2 AND mtime=?3")?
        .query_row(params![key, size, stamp], |row| row.get(0))
        .optional()?)
}

fn backfill_lexical(
    db: &Connection,
    cancel: &AtomicBool,
    kind: MediaKind,
    path: &Path,
    key: &str,
    size: i64,
    stamp: i64,
) -> Result<()> {
    if kind == MediaKind::Image || fts::has_current_text(db, key, size, stamp, kind)? {
        return Ok(());
    }
    let text = fts::read_document(path, kind, size, stamp, cancel);
    ensure!(!cancel.load(Ordering::Relaxed), "Paused");
    if let Some(text) = text {
        fts::upsert_text(db, key, size, stamp, kind, &text)
    } else {
        // The same key can have old content even if the new file has no tags.
        fts::delete_text(db, key)
    }
}

fn decode_vectors(bytes: &[u8]) -> Result<Vec<f16>> {
    ensure!(
        !bytes.is_empty() && bytes.len().is_multiple_of(WIDTH * 2),
        "Damaged search index"
    );
    Ok(bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| f16::from_le_bytes(*b))
        .collect())
}

pub(super) fn stamp(meta: &Metadata) -> Result<i64> {
    let nanos = match meta.modified()?.duration_since(UNIX_EPOCH) {
        Ok(since) => i128::try_from(since.as_nanos())?,
        Err(before) => -i128::try_from(before.duration().as_nanos())?,
    };
    Ok(i64::try_from(nanos)?)
}

pub(super) fn file_stamp(meta: &Metadata) -> i64 {
    stamp(meta).unwrap_or(0)
}

fn keys_inside(folder: &str, separator: char) -> String {
    if folder.is_empty() {
        String::new()
    } else {
        let folder = folder.replace('/', &separator.to_string());
        format!("{folder}{separator}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_keys_inside_a_folder_are_written_as_the_platform_writes_them() {
        for (folder, separator, inside) in [
            ("", '\\', ""),
            ("photos", '\\', "photos\\"),
            ("photos/2024/june", '\\', "photos\\2024\\june\\"),
            ("photos/2024/june", '/', "photos/2024/june/"),
        ] {
            assert_eq!(keys_inside(folder, separator), inside);
        }
    }

    #[test]
    fn an_interrupted_document_reuses_completed_passages_and_only_publishes_a_complete_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("source");
        fs::create_dir(&root).unwrap();
        let path = root.join("book.txt");
        File::create(&path)
            .unwrap()
            .set_len(PASSAGE_CACHE_MIN + 1)
            .unwrap();
        let profile = ModelProfile::BalancedQ8;
        let mut index = Index::open(tmp.path(), profile, &root).unwrap();
        index
            .checkpoint(&path, MediaKind::Text, CheckPolicy::default(), |s| {
                s.passage("first", || Ok(vec![1.; WIDTH]))?;
                anyhow::bail!("Interrupted")
            })
            .unwrap_err();
        drop(index);
        assert!(
            library_entries(tmp.path(), profile, &root, &root)
                .unwrap()
                .is_empty()
        );
        let mut index = Index::open(tmp.path(), profile, &root).unwrap();
        let full = index
            .checkpoint(&path, MediaKind::Text, CheckPolicy::default(), |s| {
                let (mut v, reused) =
                    s.passage("first", || panic!("completed passage re-encoded"))?;
                assert!(reused);
                v.extend(
                    s.passage("edited second passage", || Ok(vec![0.5; WIDTH]))?
                        .0,
                );
                Ok(EncodedFile::vectors_only(v))
            })
            .unwrap()
            .unwrap();
        assert_eq!(full.vectors.len(), 2 * WIDTH);
        assert_eq!(
            index
                .db
                .query_row("SELECT count(*) FROM partial_text", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn pre_epoch_file_times_keep_their_order_and_reuse_cached_vectors() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("archive");
        fs::create_dir(&root).unwrap();
        let path = root.join("letter.md");
        let file = File::create(&path).unwrap();
        file.set_modified(UNIX_EPOCH - Duration::from_secs(10))
            .unwrap();
        let mut index = Index::open(tmp.path(), ModelProfile::BalancedQ8, &root).unwrap();
        let saved = index.vectors(&path, |_| Ok(vec![1.; WIDTH])).unwrap();
        assert_eq!(saved.hit.modified, -10_000_000_000);
        drop(index);
        let mut index = Index::open(tmp.path(), ModelProfile::BalancedQ8, &root).unwrap();
        assert_eq!(
            index
                .vectors(&path, |_| panic!("unchanged file was encoded"))
                .unwrap()
                .hit
                .modified,
            saved.hit.modified
        );
    }

    #[test]
    fn overlapping_folders_reuse_only_current_vectors_in_both_directions() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("art");
        let child = root.join("albums");
        fs::create_dir_all(&child).unwrap();
        let file = child.join("one.md");
        fs::write(&file, "one").unwrap();
        for (n, (from, to)) in [(&child, &root), (&root, &child)].into_iter().enumerate() {
            let store = tmp.path().join(format!("store-{n}"));
            let profile = ModelProfile::BalancedQ8;
            Index::open(&store, profile, from)
                .unwrap()
                .vectors(&file, |_| Ok(vec![0.1; WIDTH]))
                .unwrap();
            // A restored SQLite database may precede its local lock file.
            fs::remove_file(index_path(&store, profile, from).with_extension("lock")).unwrap();
            let mut next = Index::open(&store, profile, to).unwrap();
            let reused = next
                .vectors(&file, |_| panic!("unchanged overlapping file reencoded"))
                .unwrap();
            assert_eq!(reused.vectors, vec![f16::from_f32(0.1); WIDTH]);
            fs::write(
                &file,
                format!("new text {n} with a different length {}", "x".repeat(n)),
            )
            .unwrap();
            assert_eq!(
                next.vectors(&file, |_| Ok(vec![0.2; WIDTH]))
                    .unwrap()
                    .vectors,
                vec![f16::from_f32(0.2); WIDTH]
            );
        }
    }

    #[test]
    fn disconnected_source_keeps_only_matches_from_the_last_complete_inventory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("share");
        fs::create_dir(&root).unwrap();
        let store = tmp.path().join("store");
        let first = root.join("one.txt");
        let second = root.join("two.txt");
        for path in [&first, &second] {
            fs::write(path, "sea").unwrap();
        }
        let profile = ModelProfile::BalancedQ8;
        let mut index = Index::open(&store, profile, &root).unwrap();
        for path in [&first, &second] {
            index.vectors(path, |_| Ok(vec![0.25; WIDTH])).unwrap();
        }
        index.reconcile().unwrap();
        drop(index);
        fs::remove_file(&first).unwrap();
        let mut index = Index::open(&store, profile, &root).unwrap();
        index.vectors(&second, |_| panic!("cached")).unwrap();
        index.reconcile().unwrap();
        drop(index);
        fs::remove_dir_all(&root).unwrap();
        let entries = Index::open(&store, profile, &root)
            .unwrap()
            .cached()
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].hit.path, second);
        assert_eq!(entries[0].vectors, vec![f16::from_f32(0.25); WIDTH]);
    }
    #[test]
    fn caches_complete_vectors_and_replaces_changed_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("art");
        fs::create_dir(&root).unwrap();
        let store = tmp.path().join("data");
        let path = root.join("file.md");
        fs::write(&path, "sea").unwrap();
        let profile = ModelProfile::BalancedQ8;
        let mut index = Index::open(&store, profile, &root).unwrap();
        let first = vec![0.25_f32; WIDTH];
        let first_f16 = f32_to_f16(&first);
        assert_eq!(
            index.vectors(&path, |_| Ok(first.clone())).unwrap().vectors,
            first_f16
        );
        drop(index);
        let mut index = Index::open(&store, profile, &root).unwrap();
        assert_eq!(
            index
                .vectors(&path, |_| panic!("unchanged source was encoded"))
                .unwrap()
                .vectors,
            first_f16
        );
        fs::write(&path, "mountains").unwrap();
        assert_eq!(
            index
                .vectors(&path, |_| anyhow::bail!("decode failed"))
                .unwrap_err()
                .to_string(),
            "decode failed"
        );
        assert_eq!(
            index
                .vectors(&path, |_| Ok(vec![0.75; WIDTH]))
                .unwrap()
                .vectors,
            vec![f16::from_f32(0.75); WIDTH]
        );
        let list = catalog(&store, profile).unwrap();
        assert_eq!(list.len(), 1);
        delete_index(&list[0].path).unwrap_err();
        drop(index);
        delete_index(&list[0].path).unwrap();
        assert!(path.exists());
        assert!(catalog(&store, profile).unwrap().is_empty());
    }
}

#[cfg(test)]
mod library_tests {
    use super::*;
    use explorer::KindFilter;

    /// An index of `library`, holding a vector of each of these files, which
    /// it writes.
    fn indexed(tmp: &Path, names: &[&str]) -> (PathBuf, Index) {
        let root = tmp.join("library");
        fs::create_dir_all(&root).unwrap();
        let mut index = Index::open(&tmp.join("store"), ModelProfile::BalancedQ8, &root).unwrap();
        for name in names {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, name).unwrap();
            index.vectors(&path, |_| Ok(vec![1.; WIDTH])).unwrap();
        }
        (root, index)
    }

    fn reopened(index: Index, tmp: &Path, root: &Path) -> Index {
        drop(index);
        Index::open(&tmp.join("store"), ModelProfile::BalancedQ8, root).unwrap()
    }

    #[test]
    fn a_file_that_could_not_be_read_keeps_what_is_stored_unless_it_changed() {
        let tmp = tempfile::tempdir().unwrap();
        let names = ["same.txt", "changed.txt", "gone.txt", "unlisted.txt"];
        let (root, index) = indexed(tmp.path(), &names);
        let mut index = reopened(index, tmp.path(), &root);
        fs::write(root.join("changed.txt"), "other words").unwrap();
        fs::remove_file(root.join("gone.txt")).unwrap();
        for name in ["same.txt", "changed.txt", "gone.txt"] {
            index.keep_unread(&root.join(name)).unwrap();
        }
        let mut removed = index.reconcile().unwrap();
        removed.sort();
        let left = ["changed.txt", "gone.txt", "unlisted.txt"].map(|name| root.join(name));
        assert_eq!(removed, left);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_out_of_reach_keeps_what_is_stored() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let (root, index) = indexed(tmp.path(), &["share/a.txt"]);
        let mut index = reopened(index, tmp.path(), &root);
        let share = root.join("share");
        let path = share.join("a.txt");
        fs::set_permissions(&share, fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads through any permissions; there is nothing to test then.
        let out_of_reach = fs::symlink_metadata(&path).is_err();
        index.keep_unread(&path).unwrap();
        let removed = index.reconcile().unwrap();
        fs::set_permissions(&share, fs::Permissions::from_mode(0o755)).unwrap();
        if out_of_reach {
            assert_eq!(removed, Vec::<PathBuf>::new());
        }
    }

    // macOS gives such a date back as the last one that is stored.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_with_a_date_past_what_is_stored_fails_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, index) = indexed(tmp.path(), &["a.txt"]);
        let path = root.join("a.txt");
        let year_2300 = UNIX_EPOCH + Duration::from_hours(331 * 365 * 24);
        let file = File::options().write(true).open(&path).unwrap();
        file.set_modified(year_2300).unwrap();
        stamp(&path.metadata().unwrap()).unwrap_err();
        index.keep_unread(&path).unwrap();
    }

    #[test]
    fn a_drive_that_is_away_takes_nothing_with_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, index) = indexed(tmp.path(), &["a.txt"]);
        let mut index = reopened(index, tmp.path(), &root);
        fs::rename(&root, tmp.path().join("away")).unwrap();
        index.keep_unread(&root.join("a.txt")).unwrap();
        let removed = index.reconcile().unwrap();
        assert_eq!(removed, Vec::<PathBuf>::new());
    }

    #[test]
    fn a_damaged_index_is_listed_and_stands_in_nobodys_way() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let profile = ModelProfile::BalancedQ8;
        let (root, index) = indexed(tmp.path(), &["photos/a.txt"]);
        drop(index);
        let damaged = index_path(&store, profile, &root);
        for suffix in ["-wal", "-shm"] {
            let _gone = fs::remove_file(sqlite_sidecar_path(&damaged, suffix));
        }
        fs::write(&damaged, "not a database, of any length").unwrap();

        // A folder inside the damaged one's looks there for vectors first.
        let photos = root.join("photos");
        let mut index = Index::open(&store, profile, &photos).unwrap();
        index
            .vectors(&photos.join("a.txt"), |_| Ok(vec![1.; WIDTH]))
            .unwrap();
        drop(index);

        let list = catalog(&store, profile).unwrap();
        assert_eq!(list.len(), 2);
        let broken = list.iter().find(|entry| entry.path == damaged).unwrap();
        let name = damaged.file_name().unwrap().to_string_lossy();
        assert_eq!(broken.label, name);
        delete_index(&damaged).unwrap();
        assert_eq!(catalog(&store, profile).unwrap().len(), 1);
    }

    #[test]
    fn an_index_still_being_created_reads_as_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, root) = (tmp.path(), tmp.path().join("library"));
        let profile = ModelProfile::BalancedQ8;
        let path = index_path(store, profile, &root);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let created = Connection::open(&path).unwrap();
        created.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
        assert!(open_reader(store, profile, &root).unwrap().is_none());
    }

    #[test]
    fn an_index_of_another_version_is_rebuilt() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let profile = ModelProfile::BalancedQ8;
        let (root, index) = indexed(tmp.path(), &["a.txt"]);
        drop(index);
        let old = Connection::open(index_path(&store, profile, &root)).unwrap();
        old.execute_batch(
            "UPDATE index_meta SET value = '1' WHERE key = 'schema_version';
             ALTER TABLE files DROP COLUMN media_kind;",
        )
        .unwrap();
        drop(old);
        assert!(
            library_entries(&store, profile, &root, &root)
                .unwrap()
                .is_empty()
        );
        let (_, index) = indexed(tmp.path(), &["b.txt"]);
        let paths: Vec<PathBuf> = index
            .cached()
            .unwrap()
            .into_iter()
            .map(|entry| entry.hit.path)
            .collect();
        assert_eq!(paths, [root.join("b.txt")]);
    }

    #[test]
    fn an_image_with_no_extension_is_still_one_when_its_folder_is_read() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let album = root.join("album");
        let sibling = root.join("album-cover.txt");
        let photo = album.join("untitled");
        fs::create_dir_all(&album).unwrap();
        for p in [&sibling, &photo] {
            fs::write(p, "fixture").unwrap();
        }
        let profile = ModelProfile::BalancedQ8;
        let store = tmp.path().join("store");
        let mut db = Index::open(&store, profile, &root).unwrap();
        db.vectors(&sibling, |_| Ok(vec![1.; WIDTH])).unwrap();
        db.checkpoint(&photo, MediaKind::Image, CheckPolicy::default(), |_| {
            Ok(EncodedFile::vectors_only(vec![1.; WIDTH]))
        })
        .unwrap();
        drop(db);
        fs::remove_dir_all(&root).unwrap();
        let all = library_entries(&store, profile, &root, &root).unwrap();
        assert_eq!(all.len(), 2);
        assert!(
            library_entries(&store, profile, &root, &album).unwrap()[0]
                .hit
                .is_image()
        );
        assert!(!index_path(&store, profile, &album).exists());
    }

    #[test]
    fn searching_a_prepared_subfolder_uses_only_its_local_vectors() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let scope = root.join("art");
        let profile = ModelProfile::BalancedQ8;
        let store = tmp.path().join("store");
        for dir in [&scope, &root.join("artwork")] {
            fs::create_dir_all(dir).unwrap();
            let path = dir.join("sea.md");
            fs::write(&path, "ocean").unwrap();
            Index::open(&store, profile, &root)
                .unwrap()
                .vectors(&path, |_| Ok(vec![0.25; WIDTH]))
                .unwrap();
        }
        fs::remove_dir_all(&root).unwrap();
        let entries = library_entries(&store, profile, &root, &scope).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].hit.path, scope.join("sea.md"));
    }

    #[test]
    fn f16_storage_halves_blob_size_and_reconcile_reports_pruned_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("workspace");
        let store = tmp.path().join("store");
        fs::create_dir_all(&root).unwrap();

        let keep = root.join("keep.md");
        let drop_file = root.join("drop.md");
        fs::write(&keep, "keep me").unwrap();
        fs::write(&drop_file, "drop me").unwrap();

        let profile = ModelProfile::BalancedQ8;
        let mut db = Index::open(&store, profile, &root).unwrap();
        db.vectors(&keep, |_| Ok(vec![0.5; WIDTH])).unwrap();
        db.vectors(&drop_file, |_| Ok(vec![0.25; WIDTH])).unwrap();

        // Compact f16 blob is exactly half the size of f32 (WIDTH * 2 bytes).
        let blob_len: i64 = db
            .db
            .query_row(
                "SELECT length(vectors) FROM files WHERE path = 'keep.md'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(blob_len, i64::try_from(WIDTH * 2).unwrap());
        drop(db);

        // Reconcile after seeing only `keep.md` returns exactly `[drop_file]`.
        fs::remove_file(&drop_file).unwrap();
        let mut db = Index::open(&store, profile, &root).unwrap();
        db.vectors(&keep, |_| panic!("cached")).unwrap();
        let removed = db.reconcile().unwrap();
        assert_eq!(removed, vec![drop_file]);
    }

    #[test]
    fn model_profiles_isolate_vector_namespaces_and_reject_mismatched_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("workspace");
        let store = tmp.path().join("store");
        fs::create_dir_all(&root).unwrap();
        let file = root.join("note.md");
        fs::write(&file, "quantized isolation check").unwrap();

        let q8_path = index_path(&store, ModelProfile::BalancedQ8, &root);
        let bf16_path = index_path(&store, ModelProfile::FullBf16, &root);
        assert_ne!(q8_path, bf16_path);

        let mut q8 = Index::open(&store, ModelProfile::BalancedQ8, &root).unwrap();
        q8.vectors(&file, |_| Ok(vec![0.25; WIDTH])).unwrap();
        drop(q8);

        let mut bf16 = Index::open(&store, ModelProfile::FullBf16, &root).unwrap();
        bf16.vectors(&file, |_| Ok(vec![0.75; WIDTH])).unwrap();
        drop(bf16);

        let q8_entries = library_entries(&store, ModelProfile::BalancedQ8, &root, &root).unwrap();
        let bf16_entries = library_entries(&store, ModelProfile::FullBf16, &root, &root).unwrap();
        assert_eq!(q8_entries[0].vectors, vec![f16::from_f32(0.25); WIDTH]);
        assert_eq!(bf16_entries[0].vectors, vec![f16::from_f32(0.75); WIDTH]);

        // Manually tampering with index_meta profile_id must be rejected cleanly.
        let raw = Connection::open(&q8_path).unwrap();
        raw.execute(
            "UPDATE index_meta SET value = 'full-bf16' WHERE key = 'profile_id'",
            [],
        )
        .unwrap();
        drop(raw);
        assert!(Index::open(&store, ModelProfile::BalancedQ8, &root).is_err());
        assert!(
            library_entries(&store, ModelProfile::BalancedQ8, &root, &root)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn interrupted_multi_window_audio_resumes_from_checkpoints_and_persists_spans() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("samples");
        fs::create_dir(&root).unwrap();
        let store = tmp.path().join("store");
        let audio_path = root.join("ambient_stem.wav");
        crate::audio::decode::write_test_wav(
            &audio_path,
            16_000,
            1,
            &[0i16; 1600],
            Some(118.0),
            None,
        )
        .unwrap();

        let profile = ModelProfile::BalancedQ8;
        let spans = vec![
            SegmentSpan {
                start_ms: 0,
                end_ms: 25_000,
            },
            SegmentSpan {
                start_ms: 20_000,
                end_ms: 45_000,
            },
            SegmentSpan {
                start_ms: 40_000,
                end_ms: 65_000,
            },
        ];
        let digest_0 = Sha256::digest(b"audio-seg-0");
        let digest_1 = Sha256::digest(b"audio-seg-1");
        let digest_2 = Sha256::digest(b"audio-seg-2");

        // Pass 1: checkpoint segment 0 and fail mid-file.
        let policy = CheckPolicy {
            media_vectors_enabled: true,
            ..CheckPolicy::default()
        };
        let mut db = Index::open(&store, profile, &root).unwrap();
        db.checkpoint(&audio_path, MediaKind::Audio, policy, |source| {
            let (_file, cache) = source.into_parts();
            cache.store_digest(&digest_0[..], &vec![0.25; WIDTH])?;
            anyhow::bail!("Paused")
        })
        .unwrap_err();
        drop(db);
        assert!(
            library_entries(&store, profile, &root, &root)
                .unwrap()
                .is_empty(),
            "interrupted audio file must not publish partial vectors"
        );

        // Pass 2: segment 0 is reused from SQLite checkpoint; segments 1..2 complete and commit.
        let mut db = Index::open(&store, profile, &root).unwrap();
        let entry = db
            .checkpoint(&audio_path, MediaKind::Audio, policy, |source| {
                let (_file, cache) = source.into_parts();
                let seg0 = cache
                    .cached_digest(&digest_0[..])?
                    .expect("segment 0 must be reused from checkpoint");
                assert!(cache.cached_digest(&digest_1[..])?.is_none());
                let seg1 = vec![0.5; WIDTH];
                let seg2 = vec![0.75; WIDTH];
                cache.store_digest(&digest_1[..], &seg1)?;
                cache.store_digest(&digest_2[..], &seg2)?;
                let mut vectors = Vec::with_capacity(3 * WIDTH);
                vectors.extend(seg0);
                vectors.extend(seg1);
                vectors.extend(seg2);
                Ok(EncodedFile {
                    vectors,
                    text: Some("118bpm ambient".into()),
                    soundtrack: Soundtrack::Pending,
                    spans: spans.clone(),
                })
            })
            .unwrap()
            .unwrap();
        assert_eq!(entry.hit.kind, MediaKind::Audio);
        assert_eq!(entry.spans, spans);
        assert_eq!(
            db.db
                .query_row("SELECT count(*) FROM partial_text", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0,
            "completed audio file must clear checkpoint rows"
        );
        drop(db);

        // Reloading from read-only SQLite preserves MediaKind::Audio and exact segment spans.
        let reloaded = library_entries(&store, profile, &root, &root).unwrap();
        assert_eq!(reloaded.len(), 1);
        assert_eq!(reloaded[0].hit.kind, MediaKind::Audio);
        assert_eq!(reloaded[0].spans, spans);
        assert_eq!(reloaded[0].vectors.len(), 3 * WIDTH);
    }

    #[test]
    fn metadata_only_pass_retires_vectors_for_changed_audio_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("audio");
        fs::create_dir(&root).unwrap();
        let store = tmp.path().join("store");
        let changed = root.join("changed.wav");
        let kept = root.join("kept.wav");
        let profile = ModelProfile::BalancedQ8;
        let mut db = Index::open(&store, profile, &root).unwrap();
        for path in [&changed, &kept] {
            crate::audio::decode::write_test_wav(path, 16_000, 1, &[0; 800], Some(120.0), None)
                .unwrap();
            db.vectors(path, |_| Ok(vec![0.5; WIDTH])).unwrap();
        }
        drop(db);
        crate::audio::decode::write_test_wav(&changed, 16_000, 1, &[10; 1600], Some(129.0), None)
            .unwrap();
        let mut db = Index::open(&store, profile, &root).unwrap();
        for path in [&changed, &kept] {
            db.index_media_metadata_only(path, MediaKind::Audio)
                .unwrap();
        }
        assert_eq!(db.reconcile().unwrap(), std::slice::from_ref(&changed));
        let entries = db.cached().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].hit.path, kept);
        drop(db);
        let hits = fts::query_root(
            &store,
            profile,
            &root,
            &root,
            "129bpm",
            KindFilter::Audio,
            5,
        )
        .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].hit.path, changed);
    }

    /// A `tEXt` chunk holds a prompt; any other kind is skipped.
    fn png_with_chunk(kind: [u8; 4]) -> Vec<u8> {
        let text = b"parameters\0a lighthouse at dusk\nSteps: 20, Sampler: Euler";
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend(u32::try_from(text.len()).unwrap().to_be_bytes());
        png.extend(kind);
        png.extend(text);
        png.extend([0; 4]);
        png
    }

    fn write_as_of(path: &Path, bytes: &[u8], modified: std::time::SystemTime) {
        fs::write(path, bytes).unwrap();
        let file = File::options().write(true).open(path).unwrap();
        file.set_modified(modified).unwrap();
    }

    fn image_text_after_a_pass(store: &Path, image: &Path) -> Option<String> {
        let mut db = Index::open(store, ModelProfile::BalancedQ8, image.parent()?).unwrap();
        db.index_media_metadata_only(image, MediaKind::Image)
            .unwrap();
        db.reconcile().unwrap();
        let meta = fs::symlink_metadata(image).unwrap();
        let size = i64::try_from(meta.len()).unwrap();
        lookup_text(&db.db, "still.png", size, stamp(&meta).unwrap()).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn an_image_that_could_not_be_opened_is_opened_again() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("images");
        fs::create_dir(&root).unwrap();
        let store = tmp.path().join("store");
        let image = root.join("still.png");
        fs::write(&image, png_with_chunk(*b"tEXt")).unwrap();
        fs::set_permissions(&image, fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(image_text_after_a_pass(&store, &image), None);

        fs::set_permissions(&image, fs::Permissions::from_mode(0o600)).unwrap();
        let text = image_text_after_a_pass(&store, &image).unwrap();
        assert!(text.contains("lighthouse"), "{text}");
    }

    #[test]
    fn an_image_without_text_is_opened_again_only_by_another_version() {
        for has_vectors in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join("images");
            fs::create_dir(&root).unwrap();
            let store = tmp.path().join("store");
            let image = root.join("still.png");
            let profile = ModelProfile::BalancedQ8;
            let modified = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
            write_as_of(&image, &png_with_chunk(*b"noNe"), modified);
            if has_vectors {
                let mut db = Index::open(&store, profile, &root).unwrap();
                db.vectors(&image, |_| Ok(vec![0.5; WIDTH])).unwrap();
            }
            assert_eq!(image_text_after_a_pass(&store, &image), None);

            write_as_of(&image, &png_with_chunk(*b"tEXt"), modified);
            assert_eq!(
                image_text_after_a_pass(&store, &image),
                None,
                "vectors: {has_vectors}"
            );

            Index::open(&store, profile, &root)
                .unwrap()
                .db
                .execute(
                    "UPDATE index_meta SET value = '0.0.1' WHERE value = ?1",
                    [APP_VERSION],
                )
                .unwrap();
            let text = image_text_after_a_pass(&store, &image).unwrap();
            assert!(text.contains("lighthouse"), "{text}");
            assert_eq!(
                library_entries(&store, profile, &root, &root)
                    .unwrap()
                    .len(),
                usize::from(has_vectors)
            );
        }
    }

    #[test]
    fn places_in_the_atlas_are_dropped_by_path_without_a_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let open = || Index::open(tmp.path(), ModelProfile::BalancedQ8, tmp.path()).unwrap();
        let plan = |index: &Index| -> String {
            index
                .db
                .query_row(
                    "EXPLAIN QUERY PLAN DELETE FROM atlas_coords WHERE path = ?1",
                    ["a.png"],
                    |row| row.get(3),
                )
                .unwrap()
        };
        let index = open();
        assert!(plan(&index).starts_with("SEARCH"), "{}", plan(&index));

        index
            .db
            .execute_batch("DROP INDEX atlas_coords_path")
            .unwrap();
        assert!(plan(&index).starts_with("SCAN"), "{}", plan(&index));
        drop(index);
        let reopened = plan(&open());
        assert!(reopened.starts_with("SEARCH"), "an older store: {reopened}");
    }

    #[test]
    fn cached_video_backfills_metadata_without_reencoding() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("videos");
        fs::create_dir(&root).unwrap();
        let store = tmp.path().join("store");
        let path = root.join("scene.mkv");
        crate::video::decode::write_test_mkv(&path, &[(0, image::RgbImage::new(160, 90))], None)
            .unwrap();
        let profile = ModelProfile::BalancedQ8;
        let mut db = Index::open(&store, profile, &root).unwrap();
        db.vectors(&path, |_| Ok(vec![0.5; WIDTH])).unwrap();
        fts::delete_text(&db.db, "scene.mkv").unwrap();
        drop(db);
        let mut db = Index::open(&store, profile, &root).unwrap();
        db.checkpoint(&path, MediaKind::Video, CheckPolicy::default(), |_| {
            panic!("cache miss")
        })
        .unwrap();
        drop(db);
        let hits = fts::query_root(
            &store,
            profile,
            &root,
            &root,
            "160x90",
            KindFilter::Video,
            5,
        )
        .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].hit.path, path);
    }

    #[test]
    fn empty_replacement_removes_previous_search_text() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("docs");
        fs::create_dir(&root).unwrap();
        let store = tmp.path().join("store");
        let path = root.join("doc.txt");
        let profile = ModelProfile::BalancedQ8;
        let mut db = Index::open(&store, profile, &root).unwrap();
        fs::write(&path, "obsolete").unwrap();
        db.vectors(&path, |_| Ok(vec![0.5; WIDTH])).unwrap();
        fs::write(&path, " ").unwrap();
        db.checkpoint(&path, MediaKind::Text, CheckPolicy::default(), |_| {
            Ok(EncodedFile {
                vectors: vec![0.2; WIDTH],
                text: Some(" ".into()),
                soundtrack: Soundtrack::Pending,
                spans: Vec::new(),
            })
        })
        .unwrap();
        db.check_fts_integrity_for_test().unwrap();
        drop(db);
        assert!(
            fts::query_root(
                &store,
                profile,
                &root,
                &root,
                "obsolete",
                KindFilter::All,
                5
            )
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn audio_metadata_only_indexes_fts_without_creating_vector_row() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("drums");
        fs::create_dir(&root).unwrap();
        let store = tmp.path().join("store");
        let wav = root.join("SAMPLE_042.wav");
        crate::audio::decode::write_test_wav(&wav, 16_000, 1, &[0i16; 800], Some(128.0), None)
            .unwrap();

        let profile = ModelProfile::BalancedQ8;
        let mut db = Index::open(&store, profile, &root).unwrap();
        db.index_media_metadata_only(&wav, MediaKind::Audio)
            .unwrap();
        db.reconcile().unwrap();
        drop(db);

        // No fake vector row was written, so installing the audio encoder later encodes it.
        assert!(
            library_entries(&store, profile, &root, &root)
                .unwrap()
                .is_empty()
        );
        // Embedded 128 BPM RIFF acid metadata IS searchable in FTS5 immediately.
        let hits = fts::query_root(
            &store,
            profile,
            &root,
            &root,
            "128bpm",
            KindFilter::Audio,
            10,
        )
        .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].hit.path, wav);
        assert_eq!(hits[0].hit.kind, MediaKind::Audio);
        assert!(hits[0].hit.snippet.is_none());
    }

    #[test]
    fn unsuccessful_video_soundtrack_is_retried_without_losing_visual_matches() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("clips");
        fs::create_dir(&root).unwrap();
        let store = tmp.path().join("store");
        let clip = root.join("unreadable-track.mkv");
        fs::write(&clip, b"clip").unwrap();
        let profile = ModelProfile::BalancedQ8;
        let policy = CheckPolicy {
            media_vectors_enabled: true,
            ..CheckPolicy::default()
        };
        for _ in 0..2 {
            let mut index = Index::open(&store, profile, &root).unwrap();
            let mut encoded = false;
            let entry = index
                .checkpoint(&clip, MediaKind::Video, policy, |_| {
                    encoded = true;
                    Ok(EncodedFile::vectors_only(vec![0.25; WIDTH]))
                })
                .unwrap();
            assert!(encoded, "audio must be retried on the next indexing pass");
            assert_eq!(entry.unwrap().vectors.len(), WIDTH);
        }
    }

    #[test]
    fn soundtracks_that_will_never_be_heard_do_not_rebuild_on_every_pass() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("clips");
        fs::create_dir(&root).unwrap();
        let store = tmp.path().join("store");
        let profile = ModelProfile::BalancedQ8;
        let policy = CheckPolicy {
            media_vectors_enabled: true,
            ..CheckPolicy::default()
        };
        for (name, soundtrack) in [
            ("silent.mp4", Soundtrack::Silent),
            ("large.mp4", Soundtrack::OverLimit),
            ("undecodable.mp4", Soundtrack::Undecodable),
        ] {
            let path = root.join(name);
            fs::write(&path, b"fixture").unwrap();
            {
                let mut index = Index::open(&store, profile, &root).unwrap();
                index
                    .checkpoint(&path, MediaKind::Video, policy, |_| {
                        Ok(EncodedFile {
                            soundtrack,
                            ..EncodedFile::vectors_only(vec![0.25; WIDTH])
                        })
                    })
                    .unwrap();
            }
            let mut index = Index::open(&store, profile, &root).unwrap();
            let warm = index.preload_warm(None).unwrap();
            assert!(matches!(
                index
                    .probe_file(&path, MediaKind::Video, policy, &warm)
                    .unwrap(),
                ProbeOutcome::CachedHit
            ));
            drop(index);
            let mut index = Index::open(&store, profile, &root).unwrap();
            let hit = index
                .checkpoint(&path, MediaKind::Video, policy, |_| {
                    panic!("unexpected rebuild for {name}")
                })
                .unwrap();
            assert!(hit.is_none());
        }
    }

    #[test]
    fn cached_visual_only_video_is_upgraded_when_audio_vectors_become_enabled() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("clips");
        fs::create_dir(&root).unwrap();
        let store = tmp.path().join("store");
        let clip = root.join("reel.mp4");
        let img = root.join("still.png");
        fs::write(&clip, b"fake-mp4-payload").unwrap();
        fs::write(&img, b"fake-png-payload").unwrap();

        let profile = ModelProfile::BalancedQ8;
        let mut clip_encodes = 0usize;
        let mut img_encodes = 0usize;
        let without_media = CheckPolicy::default();
        let with_media = CheckPolicy {
            media_vectors_enabled: true,
            ..CheckPolicy::default()
        };

        // Pass 1: index without Media module -> stores visual-only video (`audio_vec = 0`).
        {
            let mut db = Index::open(&store, profile, &root).unwrap();
            db.checkpoint(&clip, MediaKind::Video, without_media, |_| {
                clip_encodes += 1;
                Ok(EncodedFile::vectors_only(vec![0.25; WIDTH]))
            })
            .unwrap();
            db.checkpoint(&img, MediaKind::Image, without_media, |_| {
                img_encodes += 1;
                Ok(EncodedFile::vectors_only(vec![0.5; WIDTH]))
            })
            .unwrap();
        }
        assert_eq!((clip_encodes, img_encodes), (1, 1));

        // Pass 2: fresh build pass still without Media module -> hits cache (0 encodes).
        {
            let mut db = Index::open(&store, profile, &root).unwrap();
            db.checkpoint(&clip, MediaKind::Video, without_media, |_| {
                clip_encodes += 1;
                Ok(EncodedFile::vectors_only(vec![0.25; WIDTH]))
            })
            .unwrap();
        }
        assert_eq!(clip_encodes, 1);

        // Pass 3: Media module installed (`media_vectors_enabled = true`) ->
        // unchanged video misses cache and upgrades to visual + audio vectors,
        // while unchanged image remains a cache hit.
        {
            let mut db = Index::open(&store, profile, &root).unwrap();
            let upgraded = db
                .checkpoint(&clip, MediaKind::Video, with_media, |_| {
                    clip_encodes += 1;
                    Ok(EncodedFile {
                        soundtrack: Soundtrack::Indexed,
                        ..EncodedFile::vectors_only(vec![0.75; 2 * WIDTH])
                    })
                })
                .unwrap();
            assert!(upgraded.is_some());
            db.checkpoint(&img, MediaKind::Image, with_media, |_| {
                img_encodes += 1;
                Ok(EncodedFile::vectors_only(vec![0.5; WIDTH]))
            })
            .unwrap();
        }
        assert_eq!(clip_encodes, 2);
        assert_eq!(img_encodes, 1, "unchanged image must stay cached");

        // Pass 4: subsequent build pass with Media module enabled hits cache for upgraded video.
        {
            let mut db = Index::open(&store, profile, &root).unwrap();
            let cached = db
                .checkpoint(&clip, MediaKind::Video, with_media, |_| {
                    clip_encodes += 1;
                    Ok(EncodedFile::vectors_only(vec![0.9; WIDTH]))
                })
                .unwrap();
            assert!(cached.is_none());
        }
        assert_eq!(clip_encodes, 2);

        let entries = library_entries(&store, profile, &root, &root).unwrap();
        let clip_entry = entries.iter().find(|e| e.hit.path == clip).unwrap();
        assert_eq!(clip_entry.vectors.len(), 2 * WIDTH);
    }

    #[test]
    fn wal_mode_and_vision_detail_invalidation_only_reencode_affected_media() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("library");
        fs::create_dir(&root).unwrap();
        let store = tmp.path().join("store");
        let note = root.join("note.md");
        let photo = root.join("photo.png");
        let clip = root.join("clip.mp4");
        fs::write(&note, "hello").unwrap();
        fs::write(&photo, b"png").unwrap();
        fs::write(&clip, b"mp4").unwrap();

        let profile = ModelProfile::BalancedQ8;
        let balanced = CheckPolicy {
            media_vectors_enabled: true,
            image_vision_tokens: VisionDetail::Balanced.max_tokens(),
            video_vision_tokens: VisionDetail::Balanced.video_max_tokens(),
            ..CheckPolicy::default()
        };
        let detailed = CheckPolicy {
            media_vectors_enabled: true,
            image_vision_tokens: VisionDetail::Detailed.max_tokens(),
            video_vision_tokens: VisionDetail::Detailed.video_max_tokens(),
            ..CheckPolicy::default()
        };
        let fast = CheckPolicy {
            media_vectors_enabled: true,
            image_vision_tokens: VisionDetail::Fast.max_tokens(),
            video_vision_tokens: VisionDetail::Fast.video_max_tokens(),
            ..CheckPolicy::default()
        };

        let mut db = Index::open(&store, profile, &root).unwrap();
        let journal_mode: String = db
            .db
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

        db.begin_batch().unwrap();
        for (path, kind) in [
            (&note, MediaKind::Text),
            (&photo, MediaKind::Image),
            (&clip, MediaKind::Video),
        ] {
            db.checkpoint(path, kind, balanced, |_| {
                Ok(EncodedFile {
                    soundtrack: Soundtrack::Silent,
                    ..EncodedFile::vectors_only(vec![0.25; WIDTH])
                })
            })
            .unwrap();
        }
        db.commit_batch().unwrap();
        drop(db);

        // Switching Balanced (140t) -> Detailed (280t) invalidates ONLY photos;
        // text and video (which stays at 140t) remain warm cache hits.
        let mut db = Index::open(&store, profile, &root).unwrap();
        let warm = db.preload_warm(None).unwrap();
        assert!(matches!(
            db.probe_file(&note, MediaKind::Text, detailed, &warm)
                .unwrap(),
            ProbeOutcome::CachedHit
        ));
        assert!(matches!(
            db.probe_file(&clip, MediaKind::Video, detailed, &warm)
                .unwrap(),
            ProbeOutcome::CachedHit
        ));
        assert!(matches!(
            db.probe_file(&photo, MediaKind::Image, detailed, &warm)
                .unwrap(),
            ProbeOutcome::NeedsEncode(_)
        ));

        // Switching to Fast (70t) invalidates both photos and videos, while text stays warm.
        assert!(matches!(
            db.probe_file(&note, MediaKind::Text, fast, &warm).unwrap(),
            ProbeOutcome::CachedHit
        ));
        assert!(matches!(
            db.probe_file(&photo, MediaKind::Image, fast, &warm)
                .unwrap(),
            ProbeOutcome::NeedsEncode(_)
        ));
        assert!(matches!(
            db.probe_file(&clip, MediaKind::Video, fast, &warm).unwrap(),
            ProbeOutcome::NeedsEncode(_)
        ));
    }

    #[test]
    fn a_stored_failure_skips_the_file_until_it_or_the_app_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("lib");
        let store = tmp.path().join("store");
        fs::create_dir_all(&root).unwrap();
        let broken = root.join("broken.png");
        fs::write(&broken, b"not a valid png").unwrap();

        let profile = ModelProfile::BalancedQ8;
        let policy = CheckPolicy::default();
        let probe = |db: &mut Index| {
            let warm = db.preload_warm(policy.ffmpeg_stamp).unwrap();
            db.probe_file(&broken, MediaKind::Image, policy, &warm)
                .unwrap()
        };
        let mut db = Index::open(&store, profile, &root).unwrap();
        assert!(matches!(probe(&mut db), ProbeOutcome::NeedsEncode(_)));
        db.begin_batch().unwrap();
        db.record_failure(&broken, MediaKind::Image, "invalid png header", None)
            .unwrap();
        db.commit_batch().unwrap();
        drop(db);

        let mut db = Index::open(&store, profile, &root).unwrap();
        assert!(matches!(
            probe(&mut db),
            ProbeOutcome::CachedFailure(ref reason) if reason == "invalid png header"
        ));
        db.db
            .execute("UPDATE failed_files SET app_version = '0.0.1'", [])
            .unwrap();
        assert!(
            matches!(probe(&mut db), ProbeOutcome::NeedsEncode(_)),
            "another build may decode it"
        );
        db.record_failure(&broken, MediaKind::Image, "invalid png header", None)
            .unwrap();

        fs::write(&broken, b"replaced with longer valid bytes").unwrap();
        assert!(matches!(probe(&mut db), ProbeOutcome::NeedsEncode(_)));
    }

    #[test]
    fn video_failures_cache_until_ffmpeg_changes_or_file_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("lib");
        let store = tmp.path().join("store");
        fs::create_dir_all(&root).unwrap();
        let clip = root.join("clip.mkv");
        fs::write(&clip, b"corrupt video bytes").unwrap();

        let profile = ModelProfile::BalancedQ8;
        let mut db = Index::open(&store, profile, &root).unwrap();

        db.record_failure(&clip, MediaKind::Video, "unsupported codec", None)
            .unwrap();
        let no_ffmpeg = CheckPolicy {
            ffmpeg_stamp: None,
            ..CheckPolicy::default()
        };
        let warm_none = db.preload_warm(None).unwrap();
        assert!(matches!(
            db.probe_file(&clip, MediaKind::Video, no_ffmpeg, &warm_none)
                .unwrap(),
            ProbeOutcome::CachedFailure(ref r) if r == "unsupported codec"
        ));

        let installed = Some((1_000_000, 1_700_000_000));
        let with_ffmpeg = CheckPolicy {
            ffmpeg_stamp: installed,
            ..CheckPolicy::default()
        };
        let warm_installed = db.preload_warm(installed).unwrap();
        assert!(matches!(
            db.probe_file(&clip, MediaKind::Video, with_ffmpeg, &warm_installed)
                .unwrap(),
            ProbeOutcome::NeedsEncode(_)
        ));

        db.record_failure(&clip, MediaKind::Video, "corrupt stream", installed)
            .unwrap();
        let warm_installed = db.preload_warm(installed).unwrap();
        assert!(matches!(
            db.probe_file(&clip, MediaKind::Video, with_ffmpeg, &warm_installed)
                .unwrap(),
            ProbeOutcome::CachedFailure(ref r) if r == "corrupt stream"
        ));

        let upgraded = Some((1_100_000, 1_750_000_000));
        let warm_upgraded = db.preload_warm(upgraded).unwrap();
        assert!(matches!(
            db.probe_file(
                &clip,
                MediaKind::Video,
                CheckPolicy {
                    ffmpeg_stamp: upgraded,
                    ..CheckPolicy::default()
                },
                &warm_upgraded
            )
            .unwrap(),
            ProbeOutcome::NeedsEncode(_)
        ));
    }

    #[test]
    fn opening_v4_index_prunes_stale_v3_index_directories() {
        let store = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let root = explorer::canonical(folder.path()).unwrap();
        let indexes = store.path().join("indexes");
        let legacy_v3 = indexes.join("gguf-balanced-q8-deadbeef-256-v3");
        let custom = indexes.join("user-notes");
        fs::create_dir_all(&legacy_v3).unwrap();
        fs::write(legacy_v3.join("old.sqlite"), b"old").unwrap();
        fs::create_dir_all(&custom).unwrap();
        #[cfg(unix)]
        let outside = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let outside_file = outside.path().join("keep.txt");
        #[cfg(unix)]
        {
            fs::write(&outside_file, b"keep").unwrap();
            std::os::unix::fs::symlink(
                outside.path(),
                indexes.join("gguf-symlinked-deadbeef-256-v3"),
            )
            .unwrap();
        }

        let _db = Index::open(store.path(), ModelProfile::BalancedQ8, &root).unwrap();
        assert!(!legacy_v3.exists());
        assert!(custom.is_dir());
        assert!(index_dir(store.path(), ModelProfile::BalancedQ8).is_dir());
        #[cfg(unix)]
        assert!(outside_file.is_file());
    }

    #[test]
    fn catalog_and_read_issues_filter_legacy_noise_and_clear_failures() {
        let store = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let root = explorer::canonical(folder.path()).unwrap();
        let profile = ModelProfile::BalancedQ8;
        let mut db = Index::open(store.path(), profile, &root).unwrap();
        let ok_file = root.join("photo.png");
        let bad_png = root.join("broken.png");
        let locked = root.join("locked.md");
        let empty = root.join(".localized");
        let bin = root.join("sean.streamdeckprofile");
        let bundle_dir = root.join("Game.app").join("Contents").join("Resources");
        fs::create_dir_all(&bundle_dir).unwrap();
        let bundle_icon = bundle_dir.join("shortcut.icns");
        for file in [&ok_file, &bad_png, &locked, &empty, &bin, &bundle_icon] {
            fs::write(file, b"data").unwrap();
        }
        db.vectors(&ok_file, |_| Ok(vec![0.25; WIDTH])).unwrap();
        db.record_failure(
            &bad_png,
            MediaKind::Image,
            "Identify image format: unknown",
            None,
        )
        .unwrap();
        db.record_failure(
            &locked,
            MediaKind::Text,
            "Permission denied (os error 13)",
            None,
        )
        .unwrap();
        db.record_failure(&empty, MediaKind::Text, "Empty text file", None)
            .unwrap();
        db.record_failure(&bin, MediaKind::Text, "Unsupported binary file", None)
            .unwrap();
        db.record_failure(&bundle_icon, MediaKind::Image, "bad icon", None)
            .unwrap();
        drop(db);

        let entries = catalog(store.path(), profile).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].indexed_count, 1);
        assert_eq!(entries[0].issue_summary.errors, 1);
        assert_eq!(entries[0].issue_summary.warnings, 1);
        assert_eq!(entries[0].issue_summary.total(), 2);
        assert!(!entries[0].issue_summary.is_empty());

        let issues = read_issues(store.path(), profile, &root).unwrap();
        assert_eq!(issues.len(), 2);
        assert_eq!(issues[0].rel_path, "locked.md");
        assert_eq!(issues[1].rel_path, "broken.png");

        let all = read_all_issues(store.path(), profile).unwrap();
        assert_eq!(all, issues);

        clear_folder_failures(store.path(), profile, &root).unwrap();
        assert_eq!(
            read_issues(store.path(), profile, &root).unwrap(),
            Vec::<IndexIssue>::new()
        );
    }

    #[test]
    fn record_failure_prunes_stale_text_docs_after_file_becomes_empty() {
        let store = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let root = explorer::canonical(folder.path()).unwrap();
        let profile = ModelProfile::BalancedQ8;
        let note = root.join("note.txt");
        fs::write(&note, "unique searchable token").unwrap();

        let mut db = Index::open(store.path(), profile, &root).unwrap();
        db.vectors(&note, |_| Ok(vec![0.25; WIDTH])).unwrap();
        let count_before: i64 = db
            .db
            .query_row(
                "SELECT count(*) FROM text_docs WHERE path='note.txt'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count_before, 1);

        fs::write(&note, "").unwrap();
        db.record_failure(&note, MediaKind::Text, "Empty text file", None)
            .unwrap();
        let count_after: i64 = db
            .db
            .query_row(
                "SELECT count(*) FROM text_docs WHERE path='note.txt'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count_after, 0);
    }

    #[test]
    fn temp_snapshot_retries_when_wal_disappears_mid_copy() {
        let store = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let root = explorer::canonical(folder.path()).unwrap();
        let profile = ModelProfile::BalancedQ8;
        let note = root.join("note.txt");
        let body = "checkpointed when last connection closes";
        fs::write(&note, body).unwrap();

        let mut writer = Some(Index::open(store.path(), profile, &root).unwrap());
        let meta = fs::symlink_metadata(&note).unwrap();
        let mtime = stamp(&meta).unwrap();
        writer
            .as_mut()
            .unwrap()
            .upsert_text_for_test("note.txt", i64::try_from(body.len()).unwrap(), mtime, body)
            .unwrap();

        let db_path = index_path(store.path(), profile, &root);
        let wal_path = sqlite_sidecar_path(&db_path, "-wal");
        assert!(wal_path.exists());

        let mut hook_runs = 0usize;
        let snapshot = open_temp_snapshot_inner(&db_path, || {
            hook_runs += 1;
            drop(writer.take());
        })
        .unwrap();
        assert_eq!(hook_runs, 1);
        assert!(!wal_path.exists());
        let inventory = index_scope_inventory(&snapshot, &root, &root, None).unwrap();
        assert!(inventory.text_docs.contains_key("note.txt"));
    }

    #[test]
    fn scope_inventory_excludes_expired_app_and_ffmpeg_failures() {
        let store = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let root = explorer::canonical(folder.path()).unwrap();
        let profile = ModelProfile::BalancedQ8;
        let bad_img = root.join("corrupt.png");
        let old_img = root.join("legacy.png");
        let bad_vid = root.join("clip.mp4");
        fs::write(&bad_img, b"not-a-png").unwrap();
        fs::write(&old_img, b"not-a-png").unwrap();
        fs::write(&bad_vid, b"not-an-mp4").unwrap();

        let db = Index::open(store.path(), profile, &root).unwrap();
        db.record_failure(&bad_img, MediaKind::Image, "Corrupt image", None)
            .unwrap();
        db.record_failure(&old_img, MediaKind::Image, "Old failure", None)
            .unwrap();
        db.record_failure(&bad_vid, MediaKind::Video, "Needs ffmpeg", None)
            .unwrap();
        db.db
            .execute(
                "UPDATE failed_files SET app_version = '0.0.1' WHERE path = 'legacy.png'",
                [],
            )
            .unwrap();

        let without_ffmpeg = index_scope_inventory(&db.db, &root, &root, None).unwrap();
        assert!(without_ffmpeg.failed_files.contains_key("corrupt.png"));
        assert!(!without_ffmpeg.failed_files.contains_key("legacy.png"));
        assert!(without_ffmpeg.failed_files.contains_key("clip.mp4"));

        let with_ffmpeg =
            index_scope_inventory(&db.db, &root, &root, Some((1024, 1_700_000_000))).unwrap();
        assert!(with_ffmpeg.failed_files.contains_key("corrupt.png"));
        assert!(!with_ffmpeg.failed_files.contains_key("legacy.png"));
        assert!(!with_ffmpeg.failed_files.contains_key("clip.mp4"));
    }

    #[test]
    fn cached_counts_by_kind_tracks_indexed_files_and_vision_detail_changes() {
        let store = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let root = explorer::canonical(folder.path()).unwrap();
        let settings = SearchSettings::default();
        assert!(cached_counts_by_kind(store.path(), settings, true, &root).is_empty());

        let note = root.join("note.txt");
        let photo = root.join("photo.png");
        let bad = root.join("bad.wav");
        fs::write(&note, "hello").unwrap();
        fs::write(&photo, b"img").unwrap();
        fs::write(&bad, b"bad").unwrap();
        let db = Index::open(store.path(), settings.profile, &root).unwrap();
        let img_tokens = i64::try_from(settings.vision_detail.max_tokens()).unwrap();
        db.db
            .execute(
                "INSERT INTO files(path, size, mtime, media_kind, audio_vec, vision_tokens, vectors)
                 VALUES('note.txt', 5, 1, 0, 0, NULL, X'0000')",
                [],
            )
            .unwrap();
        db.db
            .execute(
                "INSERT INTO files(path, size, mtime, media_kind, audio_vec, vision_tokens, vectors)
                 VALUES('photo.png', 3, 1, 1, 0, ?1, X'0000')",
                [img_tokens],
            )
            .unwrap();
        db.record_failure(&bad, MediaKind::Audio, "Corrupt audio", None)
            .unwrap();
        drop(db);

        let matched = cached_counts_by_kind(store.path(), settings, true, &root);
        assert_eq!(matched.get(MediaKind::Text), 1);
        assert_eq!(matched.get(MediaKind::Image), 1);
        assert_eq!(matched.get(MediaKind::Audio), 1);

        let detailed = SearchSettings {
            vision_detail: VisionDetail::Detailed,
            ..settings
        };
        let after_switch = cached_counts_by_kind(store.path(), detailed, true, &root);
        assert_eq!(after_switch.get(MediaKind::Text), 1);
        assert_eq!(after_switch.get(MediaKind::Image), 0);
        assert_eq!(after_switch.get(MediaKind::Audio), 1);
    }
}
