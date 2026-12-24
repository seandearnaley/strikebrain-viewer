//! One local SQLite database per source and encoder revision. A file's
//! vectors and identifying metadata commit together, including on pause.
mod related;
use std::cell::Cell;
use std::collections::HashMap;
use std::fs::{self, File, Metadata};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context as _, Result, ensure};
use explorer::KindFilter;
use half::f16;
use half::slice::HalfFloatSliceExt as _;
use rusqlite::{Connection, OptionalExtension as _, params};
use sha2::{Digest as _, Sha256};

use super::encoder::{EncodedFile, Soundtrack, WIDTH};
use super::fts;
use super::pack::{ModelProfile, SearchSettings, VisionDetail};
use super::results::{MatchProvenance, MediaKind, SegmentSpan, SemanticHeatmap};
use super::{Entry, Hit};
use crate::stage::load::open_regular;

const SCHEMA_VERSION: &str = "2";
const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Storage encoding of vector blobs in SQLite (`NULL`/`0` = legacy `f32`, `1` = compact `f16`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum VecFormat {
    F32 = 0,
    F16 = 1,
}

impl VecFormat {
    fn from_db(raw: Option<i64>) -> Result<Self> {
        match raw {
            None | Some(0) => Ok(Self::F32),
            Some(1) => Ok(Self::F16),
            Some(_) => anyhow::bail!("Unsupported vector format in search index"),
        }
    }
}

pub(super) fn f32_to_f16(values: &[f32]) -> Vec<f16> {
    let mut out = vec![f16::ZERO; values.len()];
    out.convert_from_f32_slice(values);
    out
}

pub(super) struct StoredVectors {
    pub bytes: Vec<u8>,
    pub fmt: VecFormat,
    pub spans: Option<Vec<u8>>,
    pub soundtrack: Soundtrack,
    pub media_kind: Option<i64>,
    pub vision_tokens: Option<i64>,
}

/// Cache validation policy for a background indexing pass or checkpoint lookup.
#[derive(Clone, Copy, Debug)]
pub(super) struct CheckPolicy {
    pub media_vectors_enabled: bool,
    pub image_vision_tokens: usize,
    pub video_vision_tokens: usize,
}

impl CheckPolicy {
    pub(super) const fn from_settings(
        settings: SearchSettings,
        media_vectors_enabled: bool,
    ) -> Self {
        Self {
            media_vectors_enabled,
            image_vision_tokens: settings.vision_detail.max_tokens(),
            video_vision_tokens: settings.vision_detail.video_max_tokens(),
        }
    }

    pub(super) const fn vision_tokens_for(self, kind: MediaKind) -> Option<usize> {
        match kind {
            MediaKind::Image => Some(self.image_vision_tokens),
            MediaKind::Video => Some(self.video_vision_tokens),
            MediaKind::Text | MediaKind::Audio => None,
        }
    }

    fn matches_stored(self, kind: MediaKind, stored: &StoredVectors) -> bool {
        let require_audio_vec = kind == MediaKind::Video && self.media_vectors_enabled;
        if stored.media_kind.is_some_and(|k| k != kind as i64) {
            return false;
        }
        if require_audio_vec && stored.soundtrack == Soundtrack::Pending {
            return false;
        }
        if let Some(expected) = self.vision_tokens_for(kind)
            && let Some(actual) = stored.vision_tokens
            && usize::try_from(actual).ok() != Some(expected)
        {
            return false;
        }
        true
    }
}

impl Default for CheckPolicy {
    fn default() -> Self {
        Self {
            media_vectors_enabled: false,
            image_vision_tokens: VisionDetail::default().max_tokens(),
            video_vision_tokens: VisionDetail::default().video_max_tokens(),
        }
    }
}

struct WarmFile {
    size: i64,
    mtime: i64,
    media_kind: Option<i64>,
    soundtrack: Soundtrack,
    vision_tokens: Option<i64>,
}

/// Preloaded in-memory inventory of cached `files` and `text_docs` rows so warm
/// re-index passes skip per-file SQLite `SELECT` round-trips.
pub(super) struct WarmSnapshot {
    files: HashMap<String, WarmFile>,
    text_docs: HashMap<String, (i64, i64, Option<i64>)>,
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
        let Some(row) = self.files.get(key) else {
            return false;
        };
        if row.size != size || row.mtime != stamp {
            return false;
        }
        if row.media_kind.is_some_and(|k| k != kind as i64) {
            return false;
        }
        if kind == MediaKind::Video
            && policy.media_vectors_enabled
            && row.soundtrack == Soundtrack::Pending
        {
            return false;
        }
        if let Some(expected) = policy.vision_tokens_for(kind)
            && let Some(actual) = row.vision_tokens
            && usize::try_from(actual).ok() != Some(expected)
        {
            return false;
        }
        true
    }

    fn has_lexical(&self, key: &str, size: i64, stamp: i64, kind: MediaKind) -> bool {
        self.text_docs
            .get(key)
            .is_some_and(|&(s, m, k)| s == size && m == stamp && k == Some(kind as i64))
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
    /// Files stored in this session: the neighbour graph was of the files
    /// before them.
    stored: Cell<bool>,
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

pub(crate) fn index_path(base: &Path, profile: ModelProfile, root: &Path) -> PathBuf {
    let key = Sha256::digest(root.as_os_str().as_encoded_bytes());
    index_dir(base, profile).join(format!("{}.sqlite", hex::encode(key)))
}

#[derive(Debug)]
pub(crate) struct StoredIndex {
    pub path: PathBuf,
    pub label: String,
    pub bytes: u64,
}

fn sqlite_sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

pub(crate) fn catalog(base: &Path, profile: ModelProfile) -> Result<Vec<StoredIndex>> {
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
        let label = indexed_folder(&path).unwrap_or_else(|_| {
            let name = path.file_name().unwrap_or(path.as_os_str());
            name.to_string_lossy().into_owned()
        });
        let wal_bytes = fs::metadata(sqlite_sidecar_path(&path, "-wal")).map_or(0, |m| m.len());
        list.push(StoredIndex {
            bytes: path.metadata()?.len().saturating_add(wal_bytes),
            path,
            label,
        });
    }
    list.sort_by(|a, b| a.label.cmp(&b.label));
    Ok(list)
}

/// The folder the index at `path` is of.
fn indexed_folder(path: &Path) -> Result<String> {
    let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let _timeout = db.busy_timeout(SQLITE_BUSY_TIMEOUT);
    Ok(db.query_row("SELECT name FROM source LIMIT 1", [], |row| row.get(0))?)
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
        let path = index_path(base, profile, root);
        let lock = index_lock(&path)?;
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
            "CREATE TABLE IF NOT EXISTS files(path TEXT PRIMARY KEY, size INTEGER NOT NULL, mtime INTEGER NOT NULL, vectors BLOB NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS partial_text(path TEXT NOT NULL, digest BLOB NOT NULL, vector BLOB NOT NULL, PRIMARY KEY(path,digest)) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS index_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS neighbors(src TEXT NOT NULL, dst TEXT NOT NULL, score REAL NOT NULL, PRIMARY KEY(src,dst)) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS idx_neighbors_dst ON neighbors(dst);
             CREATE TABLE IF NOT EXISTS atlas_coords(scope TEXT NOT NULL DEFAULT '', path TEXT NOT NULL, cluster_id INTEGER, x REAL, y REAL, PRIMARY KEY(scope,path)) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS failed_files(path TEXT PRIMARY KEY, size INTEGER NOT NULL, mtime INTEGER NOT NULL, media_kind INTEGER NOT NULL, reason TEXT NOT NULL) WITHOUT ROWID;
             CREATE TEMP TABLE seen(path TEXT PRIMARY KEY, keep_vectors INTEGER NOT NULL DEFAULT 1) WITHOUT ROWID;",
        )?;
        migrate_atlas_coords_scope(&tx)?;
        verify_or_seed_meta(&tx, profile)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS source(id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
        )?;
        if tx
            .prepare("SELECT * FROM files")?
            .column_index("image")
            .is_err()
        {
            tx.execute_batch("ALTER TABLE files ADD COLUMN image INTEGER")?;
        }
        if tx
            .prepare("SELECT * FROM files")?
            .column_index("vec_fmt")
            .is_err()
        {
            tx.execute_batch("ALTER TABLE files ADD COLUMN vec_fmt INTEGER")?;
        }
        if tx
            .prepare("SELECT * FROM files")?
            .column_index("media_kind")
            .is_err()
        {
            tx.execute_batch("ALTER TABLE files ADD COLUMN media_kind INTEGER")?;
        }
        if tx
            .prepare("SELECT * FROM files")?
            .column_index("spans_ms")
            .is_err()
        {
            tx.execute_batch("ALTER TABLE files ADD COLUMN spans_ms BLOB")?;
        }
        if tx
            .prepare("SELECT * FROM files")?
            .column_index("audio_vec")
            .is_err()
        {
            tx.execute_batch("ALTER TABLE files ADD COLUMN audio_vec INTEGER")?;
        }
        if tx
            .prepare("SELECT * FROM files")?
            .column_index("vision_tokens")
            .is_err()
        {
            tx.execute_batch("ALTER TABLE files ADD COLUMN vision_tokens INTEGER")?;
        }
        if tx
            .prepare("SELECT * FROM partial_text")?
            .column_index("vec_fmt")
            .is_err()
        {
            tx.execute_batch("ALTER TABLE partial_text ADD COLUMN vec_fmt INTEGER")?;
        }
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
            stored: Cell::new(false),
        })
    }

    /// Starts a batched WAL write transaction if one is not already open.
    pub(super) fn begin_batch(&mut self) -> Result<()> {
        if !self.in_batch {
            self.db.execute_batch("BEGIN IMMEDIATE")?;
            self.in_batch = true;
        }
        Ok(())
    }

    /// Commits any open batched WAL write transaction.
    pub(super) fn commit_batch(&mut self) -> Result<()> {
        if self.in_batch {
            self.db.execute_batch("COMMIT")?;
            self.in_batch = false;
        }
        Ok(())
    }

    /// Preloads all cached file stamps and lexical metadata rows into RAM in
    /// one sequential scan so warm re-index passes avoid per-file SQLite queries.
    pub(super) fn preload_warm(&self) -> Result<WarmSnapshot> {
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
                        media_kind: row.get(3)?,
                        soundtrack: Soundtrack::from_db(row.get(4)?),
                        vision_tokens: row.get(5)?,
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
        {
            let mut stmt = self
                .db
                .prepare("SELECT path, size, mtime, media_kind, reason FROM failed_files")?;
            let mut rows = stmt.query([])?;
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

    /// Only evict unseen rows for media whose inventory finished in this session.
    /// Returns the absolute paths pruned from the index so readers can reconcile
    /// incrementally without reloading SQLite.
    pub(super) fn reconcile(&mut self, kind: KindFilter) -> Result<Vec<PathBuf>> {
        self.reconcile_scope(&self.root.clone(), kind)
    }

    pub(super) fn reconcile_scope(
        &mut self,
        scope: &Path,
        kind: KindFilter,
    ) -> Result<Vec<PathBuf>> {
        self.commit_batch()?;
        let relative = scope
            .strip_prefix(&self.root)?
            .to_str()
            .context("Invalid search scope")?;
        let prefix = if relative.is_empty() {
            String::new()
        } else {
            format!("{relative}{}", std::path::MAIN_SEPARATOR)
        };
        let tx = self.db.transaction()?;
        let removed_keys = if kind == KindFilter::All {
            let stale = {
                let mut stmt = tx.prepare(
                    "DELETE FROM files
                     WHERE NOT EXISTS (SELECT 1 FROM seen WHERE seen.path=files.path AND keep_vectors)
                       AND (?1 = '' OR substr(path,1,length(?1)) = ?1)
                     RETURNING path",
                )?;
                let mut rows = stmt.query([&prefix])?;
                let mut stale = Vec::new();
                while let Some(row) = rows.next()? {
                    stale.push(row.get::<_, String>(0)?);
                }
                stale
            };
            tx.execute(
                "DELETE FROM partial_text WHERE (?1 = '' OR substr(path,1,length(?1)) = ?1)",
                [&prefix],
            )?;
            tx.execute(
                "DELETE FROM failed_files WHERE NOT EXISTS (SELECT 1 FROM seen WHERE seen.path=failed_files.path) AND (?1 = '' OR substr(path,1,length(?1)) = ?1)",
                [&prefix],
            )?;
            fts::reconcile_text(&tx, &prefix)?;
            stale
        } else {
            let stale = {
                let mut stmt = tx.prepare(
                    "SELECT path, image, media_kind FROM files
                     WHERE NOT EXISTS (SELECT 1 FROM seen WHERE seen.path=files.path AND keep_vectors)
                       AND (?1 = '' OR substr(path,1,length(?1)) = ?1)",
                )?;
                let mut rows = stmt.query([&prefix])?;
                let mut stale = Vec::new();
                while let Some(row) = rows.next()? {
                    let key: &str = row.get_ref(0)?.as_str()?;
                    let row_kind = MediaKind::from_db(
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<bool>>(1)?,
                        Path::new(key),
                    );
                    if row_kind.matches_filter(kind) {
                        stale.push(key.to_owned());
                    }
                }
                stale
            };
            for key in &stale {
                tx.prepare_cached("DELETE FROM files WHERE path = ?")?
                    .execute([key])?;
                tx.prepare_cached(
                    "DELETE FROM text_docs WHERE path=?1 AND NOT EXISTS (SELECT 1 FROM seen WHERE path=?1)",
                )?.execute([key])?;
            }
            stale
        };
        if !removed_keys.is_empty() {
            forget_graph(&tx)?;
        }
        for key in &removed_keys {
            tx.prepare_cached("DELETE FROM neighbors WHERE src = ?1 OR dst = ?1")?
                .execute([key])?;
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
        Ok(self
            .checkpoint(
                path,
                MediaKind::from_path(path),
                true,
                CheckPolicy::default(),
                |source| encode(source.file).map(EncodedFile::vectors_only),
            )?
            .expect("search requests the vectors on a cache hit"))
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
        backfill_lexical(&self.db, &self.cancel, kind, path, key, size, stamp)?;
        self.db
            .prepare_cached(
                "INSERT OR IGNORE INTO seen(path, keep_vectors)
                 VALUES(?1, EXISTS(SELECT 1 FROM files WHERE path=?1 AND size=?2 AND mtime=?3))",
            )?
            .execute(params![key, size, stamp])?;
        Ok(())
    }

    /// Probes one file against the warm in-memory snapshot (or SQLite) and any
    /// overlapping ancestor index, returning [`ProbeOutcome::NeedsEncode`] only
    /// when fresh model inference is required.
    pub(super) fn probe_file(
        &mut self,
        path: &Path,
        kind: MediaKind,
        policy: CheckPolicy,
        warm: Option<&WarmSnapshot>,
    ) -> Result<ProbeOutcome> {
        let key = path
            .strip_prefix(&self.root)?
            .to_str()
            .context("Invalid search path")?;
        let meta = fs::symlink_metadata(path)?;
        ensure!(meta.is_file(), "File is no longer a regular file");
        let stamp = stamp(&meta)?;
        let size = i64::try_from(meta.len())?;

        if let Some(snapshot) = warm {
            if snapshot.matches_file(key, size, stamp, kind, policy) {
                self.db
                    .prepare_cached("INSERT OR IGNORE INTO seen(path) VALUES(?)")?
                    .execute([key])?;
                if kind != MediaKind::Image && !snapshot.has_lexical(key, size, stamp, kind) {
                    backfill_lexical(&self.db, &self.cancel, kind, path, key, size, stamp)?;
                }
                return Ok(ProbeOutcome::CachedHit);
            }
            if let Some(reason) = snapshot.failed_reason(key, size, stamp, kind) {
                self.db
                    .prepare_cached("INSERT OR IGNORE INTO seen(path, keep_vectors) VALUES(?, 0)")?
                    .execute([key])?;
                return Ok(ProbeOutcome::CachedFailure(reason.to_owned()));
            }
        } else if self.mark_fast_hit(key, size, stamp, kind, policy)? {
            backfill_lexical(&self.db, &self.cancel, kind, path, key, size, stamp)?;
            return Ok(ProbeOutcome::CachedHit);
        } else if let Some(reason) = self.cached_failure(key, size, stamp, kind)? {
            self.db
                .prepare_cached("INSERT OR IGNORE INTO seen(path, keep_vectors) VALUES(?, 0)")?
                .execute([key])?;
            return Ok(ProbeOutcome::CachedFailure(reason));
        }

        if let Some(stored) = self
            .related
            .find(path, size, stamp)
            .filter(|s| policy.matches_stored(kind, s))
        {
            let vectors = decode_vectors(&stored.bytes, stored.fmt)?;
            let spans = decode_spans(stored.spans.as_deref(), vectors.len() / WIDTH)?;
            let compact = if stored.fmt == VecFormat::F16 {
                stored.bytes
            } else {
                encode_f16_bytes(&vectors)
            };
            self.store(
                key,
                size,
                stamp,
                &compact,
                kind,
                stored.spans.as_deref(),
                stored.soundtrack,
                stored.vision_tokens,
            )?;
            backfill_lexical(&self.db, &self.cancel, kind, path, key, size, stamp)?;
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
        let vision_tokens = policy
            .vision_tokens_for(prepared.kind)
            .and_then(|v| i64::try_from(v).ok());
        self.store(
            &prepared.key,
            prepared.size,
            prepared.stamp,
            &bytes,
            prepared.kind,
            span_bytes.as_deref(),
            encoded.soundtrack,
            vision_tokens,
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

    fn cached_failure(
        &self,
        key: &str,
        size: i64,
        stamp: i64,
        kind: MediaKind,
    ) -> Result<Option<String>> {
        self.db
            .prepare_cached(
                "SELECT reason FROM failed_files WHERE path=?1 AND size=?2 AND mtime=?3 AND media_kind=?4",
            )?
            .query_row(params![key, size, stamp, kind as i64], |row| row.get(0))
            .optional()
            .map_err(Into::into)
    }

    pub(super) fn record_failure(&self, path: &Path, kind: MediaKind, reason: &str) -> Result<()> {
        let Some(key) = path.strip_prefix(&self.root)?.to_str() else {
            return Ok(());
        };
        let Ok(meta) = fs::symlink_metadata(path) else {
            return Ok(());
        };
        if !meta.is_file() {
            return Ok(());
        }
        let (Ok(size), Ok(stamp)) = (i64::try_from(meta.len()), stamp(&meta)) else {
            return Ok(());
        };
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
        self.db
            .prepare_cached(
                "INSERT OR REPLACE INTO failed_files(path, size, mtime, media_kind, reason) VALUES(?,?,?,?,?)",
            )?
            .execute(params![key, size, stamp, kind as i64, clipped])?;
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

    /// Whether the neighbour graph is to be found again: files came, changed
    /// or left since it was. Never for more than `most` files, nor for one
    /// alone.
    pub(super) fn wants_graph(&self, most: usize) -> Result<bool> {
        let files: i64 = self
            .db
            .query_row("SELECT count(*) FROM files", [], |row| row.get(0))?;
        let is_current: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM index_meta WHERE key = ?1)",
            [GRAPH_IS_CURRENT],
            |row| row.get(0),
        )?;
        Ok(!is_current && (2..=most).contains(&usize::try_from(files)?))
    }

    fn mark_fast_hit(
        &self,
        key: &str,
        size: i64,
        stamp: i64,
        kind: MediaKind,
        policy: CheckPolicy,
    ) -> Result<bool> {
        let require_audio_vec = kind == MediaKind::Video && policy.media_vectors_enabled;
        let expected_vision = policy
            .vision_tokens_for(kind)
            .and_then(|v| i64::try_from(v).ok());
        let fast_hit_sql = "INSERT OR IGNORE INTO seen(path) SELECT path FROM files
             WHERE path=?1 AND size=?2 AND mtime=?3 AND (media_kind IS NULL OR media_kind=?4)
             AND (NOT ?5 OR audio_vec IN (?6, ?7, ?8))
             AND (?9 IS NULL OR vision_tokens IS NULL OR vision_tokens=?9)";
        let matched = self.db.prepare_cached(fast_hit_sql)?.execute(params![
            key,
            size,
            stamp,
            kind as i64,
            require_audio_vec,
            Soundtrack::Indexed as i64,
            Soundtrack::Silent as i64,
            Soundtrack::OverLimit as i64,
            expected_vision,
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
        read_cached: bool,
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
        if !read_cached && self.mark_fast_hit(key, size, stamp, kind, policy)? {
            backfill_lexical(&self.db, &self.cancel, kind, path, key, size, stamp)?;
            return Ok(None);
        }
        let reusable = |stored: &StoredVectors| policy.matches_stored(kind, stored);
        let own = if read_cached {
            lookup(&self.db, key, size, stamp)?.filter(reusable)
        } else {
            None
        };
        let (vectors, spans) = if let Some(stored) = own {
            backfill_lexical(&self.db, &self.cancel, kind, path, key, size, stamp)?;
            let vectors = decode_vectors(&stored.bytes, stored.fmt)?;
            let spans = decode_spans(stored.spans.as_deref(), vectors.len() / WIDTH)?;
            (vectors, spans)
        } else if let Some(stored) = self.related.find(path, size, stamp).filter(reusable) {
            let vectors = decode_vectors(&stored.bytes, stored.fmt)?;
            let spans = decode_spans(stored.spans.as_deref(), vectors.len() / WIDTH)?;
            let compact = if stored.fmt == VecFormat::F16 {
                stored.bytes
            } else {
                encode_f16_bytes(&vectors)
            };
            self.store(
                key,
                size,
                stamp,
                &compact,
                kind,
                stored.spans.as_deref(),
                stored.soundtrack,
                stored.vision_tokens,
            )?;
            backfill_lexical(&self.db, &self.cancel, kind, path, key, size, stamp)?;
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
        let vision_tokens = policy
            .vision_tokens_for(kind)
            .and_then(|v| i64::try_from(v).ok());
        self.store(
            key,
            size,
            stamp,
            &bytes,
            kind,
            span_bytes.as_deref(),
            encoded.soundtrack,
            vision_tokens,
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
        let is_image = kind == MediaKind::Image;
        // Only a replacement can leave old text behind. Cached pictures
        // should never take a write lock on the full-text database.
        if is_image {
            fts::delete_text(&self.db, key)?;
        }
        self.db
            .prepare_cached(
                "INSERT OR REPLACE INTO files(path,size,mtime,vectors,image,vec_fmt,media_kind,spans_ms,audio_vec,vision_tokens) VALUES(?,?,?,?,?,?,?,?,?,?)",
            )?
            .execute(params![
                key,
                size,
                stamp,
                bytes,
                is_image,
                VecFormat::F16 as i64,
                kind as i64,
                spans_ms,
                soundtrack as i64,
                vision_tokens,
            ])?;
        // Invalidate only this file's neighbor rows so finalize_build can
        // refresh changed nodes incrementally instead of rewriting the whole graph.
        self.db
            .prepare_cached("DELETE FROM neighbors WHERE src = ?1 OR dst = ?1")?
            .execute([key])?;
        if !self.stored.replace(true) {
            forget_graph(&self.db)?;
        }
        // Its place in every Atlas scope was for what the file held before.
        self.db
            .prepare_cached("DELETE FROM failed_files WHERE path = ?")?
            .execute([key])?;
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
        let found: Option<(Vec<u8>, Option<i64>)> = self
            .db
            .prepare_cached("SELECT vector, vec_fmt FROM partial_text WHERE path=? AND digest=?")?
            .query_row(params![self.key, digest], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        found
            .map(|(bytes, raw_fmt)| {
                let half_vec = decode_vectors(&bytes, VecFormat::from_db(raw_fmt)?)?;
                let mut out = vec![0.0_f32; half_vec.len()];
                half_vec.convert_to_f32_slice(&mut out);
                Ok(out)
            })
            .transpose()
    }

    /// Persists one encoded segment/passage vector by arbitrary SHA-256 digest.
    pub(super) fn store_digest(&self, digest: &[u8], vector: &[f32]) -> Result<()> {
        let bytes = encode_f16_bytes(&f32_to_f16(vector));
        self.db
            .prepare_cached(
                "INSERT OR REPLACE INTO partial_text(path,digest,vector,vec_fmt) VALUES(?,?,?,?)",
            )?
            .execute(params![self.key, digest, bytes, VecFormat::F16 as i64])?;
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

pub(super) fn library_entries(
    store: &Path,
    profile: ModelProfile,
    root: &Path,
    scope: &Path,
) -> Result<Vec<Entry>> {
    let path = index_path(store, profile, root);
    if !path.try_exists()? {
        return Ok(Vec::new());
    }
    let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let _timeout = db.busy_timeout(SQLITE_BUSY_TIMEOUT);
    // The first reader may arrive between SQLite creating the file and committing its schema.
    if !db.table_exists(None, "files")? {
        return Ok(Vec::new());
    }
    if db.table_exists(None, "index_meta")? && !meta_matches(&db, profile)? {
        return Ok(Vec::new());
    }
    read_entries(&db, root, scope)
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
    let db_path = index_path(store, profile, root);
    if !db_path.try_exists()? {
        return Ok(None);
    }
    let db = Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let _timeout = db.busy_timeout(SQLITE_BUSY_TIMEOUT);
    if !db.table_exists(None, "files")? {
        return Ok(None);
    }
    if db.table_exists(None, "index_meta")? && !meta_matches(&db, profile)? {
        return Ok(None);
    }
    let Ok(meta) = fs::metadata(path) else {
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
    let vectors = decode_vectors(&stored.bytes, stored.fmt)?;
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

/// Persisted cluster assignment and optional 2D Atlas projection coordinate
/// stored in the root SQLite index (`STR-66`, Phase 3 Atlas readiness).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AtlasCoord {
    pub path: PathBuf,
    pub cluster_id: Option<i64>,
    pub x: Option<f32>,
    pub y: Option<f32>,
}

/// Reads precomputed top-k semantic neighbors for `path` from `root`'s SQLite
/// `neighbors` table (returning live files ordered by descending cosine score).
pub(crate) fn read_neighbors(
    store: &Path,
    profile: ModelProfile,
    root: &Path,
    path: &Path,
    limit: usize,
) -> Result<Vec<(PathBuf, f32)>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let Ok(relative) = path.strip_prefix(root) else {
        return Ok(Vec::new());
    };
    let Some(key) = relative.to_str() else {
        return Ok(Vec::new());
    };
    let db_path = index_path(store, profile, root);
    if !db_path.try_exists()? {
        return Ok(Vec::new());
    }
    let db = Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let _timeout = db.busy_timeout(SQLITE_BUSY_TIMEOUT);
    if !db.table_exists(None, "neighbors")? || !db.table_exists(None, "files")? {
        return Ok(Vec::new());
    }
    if db.table_exists(None, "index_meta")? {
        if !meta_matches(&db, profile)? {
            return Ok(Vec::new());
        }
        let current: bool = db
            .query_row(
                "SELECT 1 FROM index_meta WHERE key = ?1",
                [GRAPH_IS_CURRENT],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !current {
            return Ok(Vec::new());
        }
    }
    let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut stmt = db.prepare(
        "SELECT n.dst, n.score
         FROM neighbors n
         INNER JOIN files f ON f.path = n.dst
         WHERE n.src = ?1
         ORDER BY n.score DESC, n.dst ASC
         LIMIT ?2",
    )?;
    let mut rows = stmt.query(params![key, limit_i64])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let dst: String = row.get(0)?;
        let sim: f64 = row.get(1)?;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "cosine similarity in [-1, 1] fits f32 cleanly"
        )]
        out.push((root.join(dst), sim as f32));
    }
    Ok(out)
}

/// Persists outgoing top-k kNN edges for each `src` path in `edges` into
/// `root`'s SQLite `neighbors` table in a single WAL transaction.
pub(crate) fn write_neighbors(
    store: &Path,
    profile: ModelProfile,
    root: &Path,
    edges: &[(PathBuf, Vec<(PathBuf, f32)>)],
) -> Result<()> {
    if edges.is_empty() {
        return Ok(());
    }
    let mut index = Index::open(store, profile, root)?;
    let tx = index
        .db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for (src, list) in edges {
        let Ok(src_rel) = src.strip_prefix(root) else {
            continue;
        };
        let Some(src_key) = src_rel.to_str() else {
            continue;
        };
        tx.prepare_cached("DELETE FROM neighbors WHERE src = ?1")?
            .execute([src_key])?;
        for (dst, score) in list {
            let Ok(dst_rel) = dst.strip_prefix(root) else {
                continue;
            };
            let Some(dst_key) = dst_rel.to_str() else {
                continue;
            };
            if dst_key == src_key {
                continue;
            }
            tx.prepare_cached(
                "INSERT OR REPLACE INTO neighbors(src, dst, score) VALUES(?1, ?2, ?3)",
            )?
            .execute(params![src_key, dst_key, f64::from(*score)])?;
        }
    }
    tx.execute(
        "INSERT OR IGNORE INTO index_meta(key, value) VALUES(?1, '')",
        [GRAPH_IS_CURRENT],
    )?;
    tx.commit()?;
    drop(index);
    super::slab_cache::refresh_stamp(store, profile, root);
    Ok(())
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

fn migrate_atlas_coords_scope(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    if tx
        .prepare("SELECT * FROM atlas_coords LIMIT 0")?
        .column_index("scope")
        .is_ok()
    {
        return Ok(());
    }
    tx.execute_batch(
        "ALTER TABLE atlas_coords RENAME TO atlas_coords_legacy;
         CREATE TABLE atlas_coords(
             scope TEXT NOT NULL DEFAULT '',
             path TEXT NOT NULL,
             cluster_id INTEGER,
             x REAL,
             y REAL,
             PRIMARY KEY(scope, path)
         ) WITHOUT ROWID;
         INSERT INTO atlas_coords(scope, path, cluster_id, x, y)
         SELECT '', path, cluster_id, x, y FROM atlas_coords_legacy;
         DROP TABLE atlas_coords_legacy;",
    )?;
    Ok(())
}

pub(crate) fn neighbor_source_count(
    store: &Path,
    profile: ModelProfile,
    root: &Path,
) -> Result<usize> {
    let db_path = index_path(store, profile, root);
    if !db_path.try_exists()? {
        return Ok(0);
    }
    let db = Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let _timeout = db.busy_timeout(SQLITE_BUSY_TIMEOUT);
    if !db.table_exists(None, "neighbors")? {
        return Ok(0);
    }
    let count: i64 = db.query_row("SELECT count(DISTINCT src) FROM neighbors", [], |r| {
        r.get(0)
    })?;
    Ok(usize::try_from(count).unwrap_or(0))
}

/// Reads persisted cluster assignments and 2D Atlas coordinates from `root`'s
/// SQLite `atlas_coords` table for `scope` (empty if not yet populated).
pub(crate) fn read_atlas_coords(
    store: &Path,
    profile: ModelProfile,
    root: &Path,
    scope: &Path,
) -> Result<Vec<AtlasCoord>> {
    let db_path = index_path(store, profile, root);
    if !db_path.try_exists()? {
        return Ok(Vec::new());
    }
    let db = Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let _timeout = db.busy_timeout(SQLITE_BUSY_TIMEOUT);
    if !db.table_exists(None, "atlas_coords")? || !db.table_exists(None, "files")? {
        return Ok(Vec::new());
    }
    if db.table_exists(None, "index_meta")? && !meta_matches(&db, profile)? {
        return Ok(Vec::new());
    }
    let scope_key = atlas_scope_key(root, scope);
    let has_scope = db
        .prepare("SELECT * FROM atlas_coords LIMIT 0")?
        .column_index("scope")
        .is_ok();
    if !has_scope && !scope_key.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut stmt = if has_scope {
        db.prepare(
            "SELECT a.path, a.cluster_id, a.x, a.y
             FROM atlas_coords a
             INNER JOIN files f ON f.path = a.path
             WHERE a.scope = ?1
             ORDER BY a.path ASC",
        )?
    } else {
        db.prepare(
            "SELECT a.path, a.cluster_id, a.x, a.y
             FROM atlas_coords a
             INNER JOIN files f ON f.path = a.path
             ORDER BY a.path ASC",
        )?
    };
    let mut rows = if has_scope {
        stmt.query([scope_key.as_str()])?
    } else {
        stmt.query([])?
    };
    while let Some(row) = rows.next()? {
        let rel: String = row.get(0)?;
        let cluster_id: Option<i64> = row.get(1)?;
        let x: Option<f64> = row.get(2)?;
        let y: Option<f64> = row.get(3)?;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "normalized 2D atlas coordinates fit f32 cleanly"
        )]
        out.push(AtlasCoord {
            path: root.join(rel),
            cluster_id,
            x: x.map(|v| v as f32),
            y: y.map(|v| v as f32),
        });
    }
    Ok(out)
}

/// Persists cluster assignments and/or 2D Atlas coordinates into `root`'s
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
    let mut index = Index::open(store, profile, root)?;
    let tx = index
        .db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for item in coords {
        let Ok(rel) = item.path.strip_prefix(root) else {
            continue;
        };
        let Some(key) = rel.to_str() else {
            continue;
        };
        tx.prepare_cached(
            "INSERT OR REPLACE INTO atlas_coords(scope, path, cluster_id, x, y) VALUES(?1, ?2, ?3, ?4, ?5)",
        )?
        .execute(params![
            scope_key,
            key,
            item.cluster_id,
            item.x.map(f64::from),
            item.y.map(f64::from),
        ])?;
    }
    tx.commit()?;
    drop(index);
    super::slab_cache::refresh_stamp(store, profile, root);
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

/// In `index_meta` while the neighbour graph is of the files as they are
/// stored. Whether it has rows says nothing: files may have no neighbours.
const GRAPH_IS_CURRENT: &str = "graph_is_current";

fn forget_graph(db: &Connection) -> Result<()> {
    db.execute("DELETE FROM index_meta WHERE key = ?1", [GRAPH_IS_CURRENT])?;
    Ok(())
}

fn verify_or_seed_meta(tx: &rusqlite::Transaction<'_>, profile: ModelProfile) -> Result<()> {
    for (key, expected) in expected_meta(profile) {
        let existing: Option<String> = tx
            .query_row(
                "SELECT value FROM index_meta WHERE key = ?1",
                [key],
                |row| row.get(0),
            )
            .optional()?;
        match existing {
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

fn meta_matches(db: &Connection, profile: ModelProfile) -> Result<bool> {
    for (key, expected) in expected_meta(profile) {
        let existing: Option<String> = db
            .query_row(
                "SELECT value FROM index_meta WHERE key = ?1",
                [key],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(found) = existing
            && found != expected
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn read_entries(db: &Connection, root: &Path, scope: &Path) -> Result<Vec<Entry>> {
    let relative = scope
        .strip_prefix(root)?
        .to_str()
        .context("Invalid search scope")?;
    // A read-only search can open a pre-upgrade index before its writer migrates it.
    let columns = db.prepare("SELECT * FROM files")?;
    let image = if columns.column_index("image").is_ok() {
        "image"
    } else {
        "NULL"
    };
    let vec_fmt = if columns.column_index("vec_fmt").is_ok() {
        "vec_fmt"
    } else {
        "0"
    };
    let media_kind = if columns.column_index("media_kind").is_ok() {
        "media_kind"
    } else {
        "NULL"
    };
    let spans_ms = if columns.column_index("spans_ms").is_ok() {
        "spans_ms"
    } else {
        "NULL"
    };
    drop(columns);
    let select = format!(
        "SELECT path, vectors, size, mtime, {image}, {vec_fmt}, {media_kind}, {spans_ms} FROM files"
    );
    let mut stmt;
    let mut rows = if relative.is_empty() {
        stmt = db.prepare(&format!("{select} ORDER BY path"))?;
        stmt.query([])?
    } else {
        // Paths are SQLite BINARY text keys. Bound the primary-key scan to descendants,
        // including literal wildcard characters and excluding siblings with the same prefix.
        let separator = std::path::MAIN_SEPARATOR;
        let after = char::from_u32(u32::from(separator) + 1).expect("path separator is ASCII");
        stmt = db.prepare(&format!(
            "{select} WHERE path >= ? AND path < ? ORDER BY path"
        ))?;
        stmt.query(params![
            format!("{relative}{separator}"),
            format!("{relative}{after}")
        ])?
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
        let fmt = VecFormat::from_db(row.get::<_, Option<i64>>(5)?)?;
        let kind = MediaKind::from_db(
            row.get::<_, Option<i64>>(6)?,
            row.get::<_, Option<bool>>(4)?,
            &path,
        );
        let vectors = decode_vectors(&row.get::<_, Vec<u8>>(1)?, fmt)?;
        let raw_spans: Option<Vec<u8>> = row.get(7)?;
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
    let columns = db.prepare_cached("SELECT * FROM files")?;
    let optional = |name: &'static str| {
        if columns.column_index(name).is_ok() {
            name
        } else {
            "NULL"
        }
    };
    // Only fixed schema column names enter SQL. Older indexes may lack any
    // of these fields, including those opened read-only for a related root.
    let sql = format!(
        "SELECT vectors, {}, {}, {}, {}, {} FROM files WHERE path=? AND size=? AND mtime=?",
        optional("vec_fmt"),
        optional("spans_ms"),
        optional("audio_vec"),
        optional("media_kind"),
        optional("vision_tokens"),
    );
    drop(columns);
    let mut stmt = db.prepare_cached(&sql)?;
    let mut rows = stmt.query(params![key, size, stamp])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    Ok(Some(StoredVectors {
        bytes: row.get(0)?,
        fmt: VecFormat::from_db(row.get(1)?)?,
        spans: row.get(2)?,
        soundtrack: Soundtrack::from_db(row.get(3)?),
        media_kind: row.get(4)?,
        vision_tokens: row.get(5)?,
    }))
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

fn decode_vectors(bytes: &[u8], fmt: VecFormat) -> Result<Vec<f16>> {
    match fmt {
        VecFormat::F32 => {
            ensure!(
                !bytes.is_empty() && bytes.len().is_multiple_of(WIDTH * 4),
                "Damaged search index"
            );
            Ok(bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f16::from_f32(f32::from_le_bytes(*b)))
                .collect())
        }
        VecFormat::F16 => {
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
    }
}

fn stamp(meta: &Metadata) -> Result<i64> {
    let nanos = match meta.modified()?.duration_since(UNIX_EPOCH) {
        Ok(since) => i128::try_from(since.as_nanos())?,
        Err(before) => -i128::try_from(before.duration().as_nanos())?,
    };
    Ok(i64::try_from(nanos)?)
}

#[cfg(test)]
mod tests {
    use super::*;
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
            .checkpoint(&path, MediaKind::Text, true, CheckPolicy::default(), |s| {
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
            .checkpoint(&path, MediaKind::Text, true, CheckPolicy::default(), |s| {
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
        index.reconcile(KindFilter::All).unwrap();
        drop(index);
        fs::remove_file(&first).unwrap();
        let mut index = Index::open(&store, profile, &root).unwrap();
        index.vectors(&second, |_| panic!("cached")).unwrap();
        index.reconcile(KindFilter::All).unwrap();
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
    fn a_completed_text_search_prunes_removed_text_and_keeps_unvisited_images() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("source");
        fs::create_dir(&root).unwrap();
        let store = tmp.path().join("indexes");
        let picture = root.join("sea.png");
        let text = root.join("sea.md");
        let profile = ModelProfile::BalancedQ8;
        let mut index = Index::open(&store, profile, &root).unwrap();
        for file in [&picture, &text] {
            fs::write(file, "waves").unwrap();
            index.vectors(file, |_| Ok(vec![0.5; WIDTH])).unwrap();
        }
        drop(index);
        fs::remove_file(text).unwrap();
        let mut index = Index::open(&store, profile, &root).unwrap();
        index.reconcile(KindFilter::Text).unwrap();
        let remaining = index.cached().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].hit.path, picture);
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
        let mut removed = index.reconcile(KindFilter::All).unwrap();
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
        let removed = index.reconcile(KindFilter::All).unwrap();
        fs::set_permissions(&share, fs::Permissions::from_mode(0o755)).unwrap();
        if out_of_reach {
            assert_eq!(removed, Vec::<PathBuf>::new());
        }
    }

    #[test]
    fn the_neighbour_graph_is_wanted_when_files_change_and_only_then() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, profile) = (tmp.path().join("store"), ModelProfile::BalancedQ8);
        let (root, index) = indexed(tmp.path(), &["a.txt", "b.txt"]);
        assert!(index.wants_graph(8).unwrap());
        assert!(!index.wants_graph(1).unwrap(), "too many files");
        let (a, b) = (root.join("a.txt"), root.join("b.txt"));
        write_neighbors(&store, profile, &root, &[(a.clone(), vec![(b, 0.9)])]).unwrap();
        let index = reopened(index, tmp.path(), &root);
        assert!(!index.wants_graph(8).unwrap(), "nothing new");
        drop(index);

        let (_, index) = indexed(tmp.path(), &["c.txt"]);
        assert!(index.wants_graph(8).unwrap());
        let stale = read_neighbors(&store, profile, &root, &a, 8).unwrap();
        assert_eq!(stale, Vec::new(), "none rather than old ones");
        // Files nothing like one another have a graph with nothing in it.
        write_neighbors(&store, profile, &root, &[(a.clone(), Vec::new())]).unwrap();
        let mut index = reopened(index, tmp.path(), &root);
        assert!(!index.wants_graph(8).unwrap());

        // Two of the three are gone when the next pass ends.
        index.keep_unread(&a).unwrap();
        index.keep_unread(&root.join("b.txt")).unwrap();
        assert_eq!(index.reconcile(KindFilter::All).unwrap().len(), 1);
        assert!(index.wants_graph(8).unwrap());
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
        let removed = index.reconcile(KindFilter::All).unwrap();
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
    fn an_old_index_is_searchable_offline_and_migrates_without_reencoding() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("archive");
        fs::create_dir(&root).unwrap();
        let file = root.join("image.png");
        fs::write(&file, "cached fixture").unwrap();
        let profile = ModelProfile::FullBf16;
        let store = tmp.path().join("store");
        let db = index_path(&store, profile, &root);
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        let legacy = Connection::open(db).unwrap();
        legacy.execute_batch("CREATE TABLE files(path TEXT PRIMARY KEY,size INTEGER NOT NULL,mtime INTEGER NOT NULL,vectors BLOB NOT NULL) WITHOUT ROWID").unwrap();
        let meta = file.metadata().unwrap();
        legacy
            .execute(
                "INSERT INTO files VALUES('image.png',?,?,?)",
                params![
                    i64::try_from(meta.len()).unwrap(),
                    stamp(&meta).unwrap(),
                    vec![0u8; WIDTH * 4]
                ],
            )
            .unwrap();
        drop(legacy);
        assert!(
            library_entries(&store, profile, &root, &root).unwrap()[0]
                .hit
                .is_image()
        );
        let mut writer = Index::open(&store, profile, &root).unwrap();
        assert!(
            writer
                .vectors(&file, |_| panic!("legacy vectors were re-encoded"))
                .unwrap()
                .hit
                .is_image()
        );
        assert_eq!(writer.cached().unwrap().len(), 1);
    }

    #[test]
    fn consecutive_scopes_of_the_same_kind_prune_independently() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let store = tmp.path().join("store");
        let profile = ModelProfile::BalancedQ8;
        let folders = [root.join("album"), root.join("album-2")];
        let mut db = Index::open(&store, profile, &root).unwrap();
        for folder in &folders {
            fs::create_dir_all(folder).unwrap();
            let file = folder.join("old.txt");
            fs::write(&file, "obsolete").unwrap();
            db.vectors(&file, |_| Ok(vec![0.5; WIDTH])).unwrap();
            fs::remove_file(&file).unwrap();
        }
        drop(db);
        let mut db = Index::open(&store, profile, &root).unwrap();
        for folder in &folders {
            assert_eq!(
                db.reconcile_scope(folder, KindFilter::All).unwrap(),
                [folder.join("old.txt")]
            );
        }
        assert!(db.cached().unwrap().is_empty());
    }

    #[test]
    fn scoped_maintenance_keeps_siblings_and_reopens_an_image_with_no_extension() {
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
        drop(db);
        let mut db = Index::open(&store, profile, &root).unwrap();
        db.checkpoint(
            &photo,
            MediaKind::Image,
            false,
            CheckPolicy::default(),
            |_| Ok(EncodedFile::vectors_only(vec![1.; WIDTH])),
        )
        .unwrap();
        db.reconcile_scope(&album, KindFilter::All).unwrap();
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
        let removed = db.reconcile(KindFilter::All).unwrap();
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
        db.checkpoint(&audio_path, MediaKind::Audio, true, policy, |source| {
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
            .checkpoint(&audio_path, MediaKind::Audio, true, policy, |source| {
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
        assert_eq!(
            db.reconcile(KindFilter::All).unwrap(),
            std::slice::from_ref(&changed)
        );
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
        db.checkpoint(
            &path,
            MediaKind::Video,
            false,
            CheckPolicy::default(),
            |_| panic!("cache miss"),
        )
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
        db.checkpoint(&path, MediaKind::Text, true, CheckPolicy::default(), |_| {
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
        db.reconcile(KindFilter::All).unwrap();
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
        for read_cached in [false, true, false] {
            let mut index = Index::open(&store, profile, &root).unwrap();
            let mut encoded = false;
            let entry = index
                .checkpoint(&clip, MediaKind::Video, read_cached, policy, |_| {
                    encoded = true;
                    Ok(EncodedFile::vectors_only(vec![0.25; WIDTH]))
                })
                .unwrap();
            assert!(encoded, "audio must be retried on the next indexing pass");
            assert_eq!(entry.unwrap().vectors.len(), WIDTH);
        }
    }

    #[test]
    fn known_silent_and_oversized_soundtracks_do_not_rebuild_on_every_pass() {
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
        ] {
            let path = root.join(name);
            fs::write(&path, b"fixture").unwrap();
            {
                let mut index = Index::open(&store, profile, &root).unwrap();
                index
                    .checkpoint(&path, MediaKind::Video, true, policy, |_| {
                        Ok(EncodedFile {
                            soundtrack,
                            ..EncodedFile::vectors_only(vec![0.25; WIDTH])
                        })
                    })
                    .unwrap();
            }
            for read_cached in [false, true] {
                let mut index = Index::open(&store, profile, &root).unwrap();
                let hit = index
                    .checkpoint(&path, MediaKind::Video, read_cached, policy, |_| {
                        panic!("unexpected rebuild for {name}")
                    })
                    .unwrap();
                assert_eq!(hit.is_some(), read_cached);
            }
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
            db.checkpoint(&clip, MediaKind::Video, false, without_media, |_| {
                clip_encodes += 1;
                Ok(EncodedFile::vectors_only(vec![0.25; WIDTH]))
            })
            .unwrap();
            db.checkpoint(&img, MediaKind::Image, false, without_media, |_| {
                img_encodes += 1;
                Ok(EncodedFile::vectors_only(vec![0.5; WIDTH]))
            })
            .unwrap();
        }
        assert_eq!((clip_encodes, img_encodes), (1, 1));

        // Pass 2: fresh build pass still without Media module -> hits cache (0 encodes).
        {
            let mut db = Index::open(&store, profile, &root).unwrap();
            db.checkpoint(&clip, MediaKind::Video, false, without_media, |_| {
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
                .checkpoint(&clip, MediaKind::Video, false, with_media, |_| {
                    clip_encodes += 1;
                    Ok(EncodedFile {
                        soundtrack: Soundtrack::Indexed,
                        ..EncodedFile::vectors_only(vec![0.75; 2 * WIDTH])
                    })
                })
                .unwrap();
            assert!(upgraded.is_some());
            db.checkpoint(&img, MediaKind::Image, false, with_media, |_| {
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
                .checkpoint(&clip, MediaKind::Video, false, with_media, |_| {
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
        };
        let detailed = CheckPolicy {
            media_vectors_enabled: true,
            image_vision_tokens: VisionDetail::Detailed.max_tokens(),
            video_vision_tokens: VisionDetail::Detailed.video_max_tokens(),
        };
        let fast = CheckPolicy {
            media_vectors_enabled: true,
            image_vision_tokens: VisionDetail::Fast.max_tokens(),
            video_vision_tokens: VisionDetail::Fast.video_max_tokens(),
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
            db.checkpoint(path, kind, false, balanced, |_| {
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
        let warm = db.preload_warm().unwrap();
        assert!(matches!(
            db.probe_file(&note, MediaKind::Text, detailed, Some(&warm))
                .unwrap(),
            ProbeOutcome::CachedHit
        ));
        assert!(matches!(
            db.probe_file(&clip, MediaKind::Video, detailed, Some(&warm))
                .unwrap(),
            ProbeOutcome::CachedHit
        ));
        assert!(matches!(
            db.probe_file(&photo, MediaKind::Image, detailed, Some(&warm))
                .unwrap(),
            ProbeOutcome::NeedsEncode(_)
        ));

        // Switching to Fast (70t) invalidates both photos and videos, while text stays warm.
        assert!(matches!(
            db.probe_file(&note, MediaKind::Text, fast, Some(&warm))
                .unwrap(),
            ProbeOutcome::CachedHit
        ));
        assert!(matches!(
            db.probe_file(&photo, MediaKind::Image, fast, Some(&warm))
                .unwrap(),
            ProbeOutcome::NeedsEncode(_)
        ));
        assert!(matches!(
            db.probe_file(&clip, MediaKind::Video, fast, Some(&warm))
                .unwrap(),
            ProbeOutcome::NeedsEncode(_)
        ));
    }

    #[test]
    fn persistent_decode_failure_skips_unchanged_file_and_retries_after_edit() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("lib");
        let store = tmp.path().join("store");
        fs::create_dir_all(&root).unwrap();
        let broken = root.join("broken.png");
        fs::write(&broken, b"not a valid png").unwrap();

        let profile = ModelProfile::BalancedQ8;
        let policy = CheckPolicy::default();
        let mut db = Index::open(&store, profile, &root).unwrap();
        db.begin_batch().unwrap();
        assert!(matches!(
            db.probe_file(&broken, MediaKind::Image, policy, None)
                .unwrap(),
            ProbeOutcome::NeedsEncode(_)
        ));
        db.record_failure(&broken, MediaKind::Image, "invalid png header")
            .unwrap();
        db.commit_batch().unwrap();
        drop(db);

        let mut db = Index::open(&store, profile, &root).unwrap();
        let warm = db.preload_warm().unwrap();
        assert!(matches!(
            db.probe_file(&broken, MediaKind::Image, policy, Some(&warm))
                .unwrap(),
            ProbeOutcome::CachedFailure(ref reason) if reason == "invalid png header"
        ));

        fs::write(&broken, b"replaced with longer valid bytes").unwrap();
        assert!(matches!(
            db.probe_file(&broken, MediaKind::Image, policy, Some(&warm))
                .unwrap(),
            ProbeOutcome::NeedsEncode(_)
        ));
    }
}
