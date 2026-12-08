//! SQLite FTS5 full-text index stored inside each root's per-folder index DB.
//!
//! Uses an external-content FTS5 virtual table backed by `text_docs` so full
//! document text is stored once and kept synchronized via explicit triggers.
//! Readers open the DB read-only and degrade cleanly when opening a pre-FTS5
//! index that has not yet been migrated by a writer.

use std::cmp::Ordering as CmpOrdering;
use std::collections::{HashMap, HashSet};
use std::fs::{self, Metadata};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::UNIX_EPOCH;

use anyhow::{Context as _, Result, ensure};
use explorer::{
    Kind, KindFilter, Tree, compare_names, is_audio_extension, is_binary_extension,
    is_image_extension, is_video_extension,
};
use rusqlite::{Connection, OpenFlags, Transaction, params};

use super::index::index_path;
use super::pack::ModelProfile;
use super::results::{Hit, MatchProvenance, MediaKind, Snippet};
use crate::stage::load::{TEXT_LIMIT, open_regular};

/// Maximum characters included in a search result snippet excerpt.
const SNIPPET_CHARS: usize = 120;

/// One BM25-ranked FTS5 match from a root's index DB.
#[derive(Clone, Debug)]
pub(crate) struct FtsHit {
    pub hit: Hit,
    /// SQLite `bm25()` score (more negative = better match).
    pub bm25: f64,
}

/// Migrates a per-root index DB in-place to include `text_docs`, `text_fts`,
/// and synchronization triggers. Safe to call on existing pre-FTS5 databases.
pub(super) fn ensure_schema(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS text_docs(
             id INTEGER PRIMARY KEY,
             path TEXT NOT NULL UNIQUE,
             size INTEGER NOT NULL,
             mtime INTEGER NOT NULL,
             content TEXT NOT NULL
         );
         CREATE VIRTUAL TABLE IF NOT EXISTS text_fts USING fts5(
             content,
             content='text_docs',
             content_rowid='id',
             tokenize='unicode61'
         );
         CREATE TRIGGER IF NOT EXISTS text_docs_ai AFTER INSERT ON text_docs BEGIN
             INSERT INTO text_fts(rowid, content) VALUES (new.id, new.content);
         END;
         CREATE TRIGGER IF NOT EXISTS text_docs_ad AFTER DELETE ON text_docs BEGIN
             INSERT INTO text_fts(text_fts, rowid, content) VALUES ('delete', old.id, old.content);
         END;
         CREATE TRIGGER IF NOT EXISTS text_docs_au AFTER UPDATE ON text_docs BEGIN
             INSERT INTO text_fts(text_fts, rowid, content) VALUES ('delete', old.id, old.content);
             INSERT INTO text_fts(rowid, content) VALUES (new.id, new.content);
         END;",
    )?;
    Ok(())
}

/// Inserts or updates a text document's FTS5 row. Uses `ON CONFLICT DO UPDATE`
/// so `text_docs_au` fires reliably regardless of `PRAGMA recursive_triggers`.
pub(super) fn upsert_text(
    db: &Connection,
    key: &str,
    size: i64,
    stamp: i64,
    content: &str,
) -> Result<()> {
    db.prepare_cached(
        "INSERT INTO text_docs(path, size, mtime, content) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(path) DO UPDATE SET
             size = excluded.size,
             mtime = excluded.mtime,
             content = excluded.content",
    )?
    .execute(params![key, size, stamp, content])?;
    Ok(())
}

/// Returns whether `text_docs` already holds `key` at the exact `(size, stamp)`.
pub(super) fn has_current_text(db: &Connection, key: &str, size: i64, stamp: i64) -> Result<bool> {
    let found: i64 = db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM text_docs WHERE path=?1 AND size=?2 AND mtime=?3)",
        )?
        .query_row(params![key, size, stamp], |row| row.get(0))?;
    Ok(found != 0)
}

/// Removes one document from `text_docs` (and via trigger, from `text_fts`).
pub(super) fn delete_text(db: &Connection, key: &str) -> Result<()> {
    db.prepare_cached("DELETE FROM text_docs WHERE path = ?1")?
        .execute([key])?;
    Ok(())
}

/// Deletes `text_docs` rows inside `prefix` that were not seen in this pass.
pub(super) fn reconcile_text(db: &Connection, prefix: &str) -> Result<()> {
    db.execute(
        "DELETE FROM text_docs WHERE path NOT IN (SELECT path FROM seen) AND (?1 = '' OR substr(path,1,length(?1)) = ?1)",
        [prefix],
    )?;
    Ok(())
}

/// Splits `raw` into alphanumeric tokens matching SQLite's `unicode61` tokenizer.
pub(crate) fn query_tokens(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in raw.chars() {
        if ch.is_alphanumeric() {
            current.push(ch);
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Builds a safe FTS5 `MATCH` expression from arbitrary user input, returning
/// `(primary_and_query, optional_fallback_or_query)`.
///
/// Every token is double-quoted so FTS5 operators (`AND`, `OR`, `NOT`, `NEAR`)
/// and punctuation never trigger syntax errors. The final token carries `*` for
/// incremental prefix matching while typing.
pub(crate) fn build_query(raw: &str) -> Option<(String, Option<String>)> {
    let tokens = query_tokens(raw);
    if tokens.is_empty() {
        return None;
    }
    let last = tokens.len() - 1;
    let terms: Vec<String> = tokens
        .iter()
        .enumerate()
        .map(|(i, tok)| {
            let escaped = tok.replace('"', "\"\"");
            if i == last {
                format!("\"{escaped}\"*")
            } else {
                format!("\"{escaped}\"")
            }
        })
        .collect();
    let and_query = terms.join(" ");
    let or_query = (terms.len() > 1).then(|| terms.join(" OR "));
    Some((and_query, or_query))
}

struct ScopeOverlay {
    /// Relative keys whose on-disk `text_docs` row matches the current file's `(size, mtime)`.
    valid_disk: HashSet<String>,
    /// Whether the on-disk `text_docs` table has deleted or modified rows outside `valid_disk`.
    has_stale_disk: bool,
    /// In-memory FTS5 database holding only files missing or modified relative to disk `text_docs`.
    delta_db: Option<Connection>,
}

/// Reconciled FTS5 overlay cache for a workspace tree generation.
///
/// Reuses up-to-date on-disk `text_docs` rows without copying them into RAM,
/// suppresses deleted or stale disk rows, and indexes missing or modified text
/// files in an in-memory SQLite FTS5 table with zero disk writes.
pub(crate) struct MemoryFts {
    scopes: HashMap<(PathBuf, PathBuf), ScopeOverlay>,
}

impl MemoryFts {
    pub(crate) fn new() -> Self {
        Self {
            scopes: HashMap::new(),
        }
    }

    pub(crate) fn clear(&mut self) {
        self.scopes.clear();
    }

    pub(crate) fn sync_scope(
        &mut self,
        store: Option<&Path>,
        profile: ModelProfile,
        tree: &Tree,
        root: &Path,
        scope: &Path,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let key = (root.to_owned(), scope.to_owned());
        if self.scopes.contains_key(&key) {
            return Ok(());
        }
        let canonical_scope = explorer::canonical(scope).ok();
        let Some(top) = tree
            .find_abs(scope)
            .or_else(|| canonical_scope.as_deref().and_then(|c| tree.find_abs(c)))
        else {
            return Ok(());
        };
        let tree_root = explorer::canonical(root).unwrap_or_else(|_| root.to_owned());
        let disk_rows = store
            .map(|dir| disk_inventory(dir, profile, root, scope))
            .transpose()?
            .unwrap_or_default();
        let excluded = store.and_then(|dir| explorer::canonical(dir).ok());
        let skip = excluded
            .as_deref()
            .and_then(|dir| tree.find_abs(dir).map(|id| tree.subtree(id)));

        let mut valid_disk = HashSet::new();
        let mut delta_docs = Vec::new();
        let range = tree.subtree(top);
        for id in tree.ids().skip(range.start).take(range.len()) {
            if cancel.load(Ordering::Relaxed) {
                return Ok(());
            }
            if skip.as_ref().is_some_and(|r| r.contains(&id.index())) || tree.kind(id) != Kind::File
            {
                continue;
            }
            let ext = tree.extension(id);
            let media = if is_audio_extension(ext) {
                MediaKind::Audio
            } else if is_video_extension(ext) {
                MediaKind::Video
            } else if is_binary_extension(ext)
                || is_image_extension(ext)
                || ext.eq_ignore_ascii_case("svg")
            {
                continue;
            } else {
                MediaKind::Text
            };
            let abs = tree.abs_path(id);
            let Some(rel_key) = abs
                .strip_prefix(root)
                .or_else(|_| abs.strip_prefix(&tree_root))
                .ok()
                .and_then(Path::to_str)
            else {
                continue;
            };
            collect_delta_doc(
                &abs,
                rel_key,
                media,
                &disk_rows,
                &mut valid_disk,
                &mut delta_docs,
            );
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        let delta_db = build_delta_db(&delta_docs)?;
        let has_stale_disk = valid_disk.len() < disk_rows.len();
        self.scopes.insert(
            key,
            ScopeOverlay {
                valid_disk,
                has_stale_disk,
                delta_db,
            },
        );
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "scoped FTS5 query threads store, profile, root, scope, raw query, kind filter, and limit"
    )]
    pub(crate) fn query_scope(
        &self,
        store: Option<&Path>,
        profile: ModelProfile,
        root: &Path,
        scope: &Path,
        raw_query: &str,
        kind: KindFilter,
        limit: usize,
    ) -> Result<Vec<FtsHit>> {
        if limit == 0 || kind == KindFilter::Images {
            return Ok(Vec::new());
        }
        let Some(overlay) = self.scopes.get(&(root.to_owned(), scope.to_owned())) else {
            return match store {
                Some(store) => query_root(store, profile, root, scope, raw_query, kind, limit),
                None => Ok(Vec::new()),
            };
        };
        let mut hits = Vec::new();
        if !overlay.valid_disk.is_empty()
            && let Some(store) = store
        {
            let allowed = overlay.has_stale_disk.then_some(&overlay.valid_disk);
            hits.extend(query_root_filtered(
                store, profile, root, scope, raw_query, kind, limit, allowed,
            )?);
        }
        if let Some(delta_db) = &overlay.delta_db {
            hits.extend(query_connection(
                delta_db, root, scope, raw_query, kind, limit, None,
            )?);
        }
        if hits.len() > 1 {
            hits.sort_by(|a, b| {
                a.bm25
                    .partial_cmp(&b.bm25)
                    .unwrap_or(CmpOrdering::Equal)
                    .then_with(|| {
                        let a_name = a
                            .hit
                            .path
                            .file_name()
                            .and_then(std::ffi::OsStr::to_str)
                            .unwrap_or_default();
                        let b_name = b
                            .hit
                            .path
                            .file_name()
                            .and_then(std::ffi::OsStr::to_str)
                            .unwrap_or_default();
                        compare_names(a_name, b_name)
                    })
                    .then_with(|| a.hit.path.cmp(&b.hit.path))
            });
            let mut seen = HashSet::new();
            hits.retain(|h| seen.insert(h.hit.path.clone()));
            hits.truncate(limit);
        }
        Ok(hits)
    }
}

fn collect_delta_doc(
    abs: &Path,
    rel_key: &str,
    media: MediaKind,
    disk_rows: &HashMap<String, (i64, i64)>,
    valid_disk: &mut HashSet<String>,
    delta_docs: &mut Vec<(String, i64, i64, String)>,
) {
    let Ok(meta) = fs::symlink_metadata(abs) else {
        return;
    };
    let limit = match media {
        MediaKind::Audio => crate::audio::AUDIO_FILE_LIMIT,
        MediaKind::Video => crate::video::VIDEO_FILE_LIMIT,
        MediaKind::Text | MediaKind::Image => TEXT_LIMIT,
    };
    if !meta.is_file() || meta.len() > limit {
        return;
    }
    let size = i64::try_from(meta.len()).unwrap_or(i64::MAX);
    let stamp = file_stamp(&meta);
    if disk_rows.get(rel_key) == Some(&(size, stamp)) {
        valid_disk.insert(rel_key.to_owned());
        return;
    }
    match media {
        MediaKind::Audio => {
            if let Ok(audio_meta) = crate::audio::probe_audio_metadata(abs) {
                let fts_text = audio_meta.fts_text();
                if !fts_text.trim().is_empty() {
                    delta_docs.push((rel_key.to_owned(), size, stamp, fts_text));
                }
            }
        }
        MediaKind::Video => {
            if let Ok(video_meta) = crate::video::probe_video_metadata(abs) {
                let fts_text = video_meta.fts_text();
                if !fts_text.trim().is_empty() {
                    delta_docs.push((rel_key.to_owned(), size, stamp, fts_text));
                }
            }
        }
        MediaKind::Text | MediaKind::Image => {
            if let Some((actual_size, actual_stamp, text)) = read_text_file(abs) {
                delta_docs.push((rel_key.to_owned(), actual_size, actual_stamp, text));
            }
        }
    }
}

fn build_delta_db(delta_docs: &[(String, i64, i64, String)]) -> Result<Option<Connection>> {
    if delta_docs.is_empty() {
        return Ok(None);
    }
    let mut conn = Connection::open_in_memory()?;
    let tx = conn.transaction()?;
    ensure_schema(&tx)?;
    for (rel_key, size, stamp, text) in delta_docs {
        upsert_text(&tx, rel_key, *size, *stamp, text)?;
    }
    tx.commit()?;
    Ok(Some(conn))
}

fn disk_inventory(
    store: &Path,
    profile: ModelProfile,
    root: &Path,
    scope: &Path,
) -> Result<HashMap<String, (i64, i64)>> {
    let db_path = index_path(store, profile, root);
    if !db_path.try_exists()? {
        return Ok(HashMap::new());
    }
    let db = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    if !db.table_exists(None, "text_docs")? || !db.table_exists(None, "text_fts")? {
        return Ok(HashMap::new());
    }
    let relative = scope
        .strip_prefix(root)
        .context("Search scope outside index root")?
        .to_str()
        .context("Invalid search scope")?;
    let mut stmt;
    let mut rows = if relative.is_empty() {
        stmt = db.prepare("SELECT path, size, mtime FROM text_docs")?;
        stmt.query([])?
    } else {
        let separator = std::path::MAIN_SEPARATOR;
        let after = char::from_u32(u32::from(separator) + 1).expect("path separator is ASCII");
        stmt =
            db.prepare("SELECT path, size, mtime FROM text_docs WHERE path >= ?1 AND path < ?2")?;
        stmt.query(params![
            format!("{relative}{separator}"),
            format!("{relative}{after}")
        ])?
    };
    let mut out = HashMap::new();
    while let Some(row) = rows.next()? {
        out.insert(row.get::<_, String>(0)?, (row.get(1)?, row.get(2)?));
    }
    Ok(out)
}

pub(super) fn file_stamp(meta: &Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|m| match m.duration_since(UNIX_EPOCH) {
            Ok(since) => i64::try_from(since.as_nanos()).ok(),
            Err(before) => i128::try_from(before.duration().as_nanos())
                .ok()
                .and_then(|n| i64::try_from(-n).ok()),
        })
        .unwrap_or(0)
}

fn read_text_file(abs: &Path) -> Option<(i64, i64, String)> {
    let (file, meta) = open_regular(abs).ok()??;
    if meta.len() > TEXT_LIMIT {
        return None;
    }
    let mut bytes = Vec::new();
    if file.take(TEXT_LIMIT + 1).read_to_end(&mut bytes).is_err()
        || bytes.len() as u64 > TEXT_LIMIT
        || bytes.contains(&0)
    {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    let size = i64::try_from(meta.len()).unwrap_or(i64::MAX);
    Some((size, file_stamp(&meta), text))
}

/// Queries a single root's SQLite FTS5 index within `scope` (which must equal
/// `root` or be a descendant of `root`). Returns BM25-ranked hits with snippets
/// and 1-based line / byte-offset locations (for text documents) or lexical tag
/// matches (for audio metadata).
pub(crate) fn query_root(
    store: &Path,
    profile: ModelProfile,
    root: &Path,
    scope: &Path,
    raw_query: &str,
    kind: KindFilter,
    limit: usize,
) -> Result<Vec<FtsHit>> {
    query_root_filtered(store, profile, root, scope, raw_query, kind, limit, None)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal FTS5 query helper forwards store, profile, root, scope, query, kind filter, limit, and overlay filter"
)]
fn query_root_filtered(
    store: &Path,
    profile: ModelProfile,
    root: &Path,
    scope: &Path,
    raw_query: &str,
    kind: KindFilter,
    limit: usize,
    allowed: Option<&HashSet<String>>,
) -> Result<Vec<FtsHit>> {
    if limit == 0 || kind == KindFilter::Images {
        return Ok(Vec::new());
    }
    let db_path = index_path(store, profile, root);
    if !db_path.try_exists()? {
        return Ok(Vec::new());
    }
    let db = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    if !db.table_exists(None, "text_fts")? || !db.table_exists(None, "text_docs")? {
        return Ok(Vec::new());
    }
    query_connection(&db, root, scope, raw_query, kind, limit, allowed)
}

fn query_connection(
    db: &Connection,
    root: &Path,
    scope: &Path,
    raw_query: &str,
    kind: KindFilter,
    limit: usize,
    allowed: Option<&HashSet<String>>,
) -> Result<Vec<FtsHit>> {
    if limit == 0 || kind == KindFilter::Images {
        return Ok(Vec::new());
    }
    let Some((primary, fallback)) = build_query(raw_query) else {
        return Ok(Vec::new());
    };
    let relative = scope
        .strip_prefix(root)
        .context("Search scope outside index root")?
        .to_str()
        .context("Invalid search scope")?;
    let mut hits = run_match(
        db, root, relative, &primary, raw_query, kind, limit, allowed,
    )?;
    if hits.is_empty()
        && let Some(or_query) = fallback
    {
        hits = run_match(
            db, root, relative, &or_query, raw_query, kind, limit, allowed,
        )?;
    }
    Ok(hits)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal SQLite FTS5 match runner forwards query, kind filter, limit, and allowed-key filter"
)]
fn run_match(
    db: &Connection,
    root: &Path,
    relative: &str,
    fts_expr: &str,
    raw_query: &str,
    kind: KindFilter,
    limit: usize,
    allowed: Option<&HashSet<String>>,
) -> Result<Vec<FtsHit>> {
    let limit_i64 = if allowed.is_some() || kind != KindFilter::All {
        i64::MAX
    } else {
        i64::try_from(limit).unwrap_or(i64::MAX)
    };
    let mut stmt;
    let mut rows = if relative.is_empty() {
        stmt = db.prepare(
            "SELECT d.path, d.size, d.mtime, d.content, bm25(text_fts) AS rank
             FROM text_fts
             JOIN text_docs d ON d.id = text_fts.rowid
             WHERE text_fts MATCH ?1
             ORDER BY rank, d.path
             LIMIT ?2",
        )?;
        stmt.query(params![fts_expr, limit_i64])?
    } else {
        let separator = std::path::MAIN_SEPARATOR;
        let after = char::from_u32(u32::from(separator) + 1).expect("path separator is ASCII");
        let low = format!("{relative}{separator}");
        let high = format!("{relative}{after}");
        stmt = db.prepare(
            "SELECT d.path, d.size, d.mtime, d.content, bm25(text_fts) AS rank
             FROM text_fts
             JOIN text_docs d ON d.id = text_fts.rowid
             WHERE text_fts MATCH ?1
               AND d.path >= ?2 AND d.path < ?3
             ORDER BY rank, d.path
             LIMIT ?4",
        )?;
        stmt.query(params![fts_expr, low, high, limit_i64])?
    };

    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let rel_str: String = row.get(0)?;
        if let Some(valid) = allowed
            && !valid.contains(&rel_str)
        {
            continue;
        }
        let rel_path = PathBuf::from(rel_str);
        ensure!(
            !rel_path.as_os_str().is_empty()
                && rel_path
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_))),
            "Invalid cached FTS path"
        );
        let full_path = root.join(&rel_path);
        let media_kind = MediaKind::from_path(&full_path);
        if !media_kind.matches_filter(kind) {
            continue;
        }
        let size = u64::try_from(row.get::<_, i64>(1)?)?;
        let modified: i64 = row.get(2)?;
        let content: String = row.get(3)?;
        let bm25: f64 = row.get(4)?;
        let snippet = (media_kind == MediaKind::Text).then(|| locate_match(&content, raw_query));
        out.push(FtsHit {
            hit: Hit {
                path: full_path,
                kind: media_kind,
                size,
                modified,
                provenance: MatchProvenance {
                    lexical: true,
                    ..MatchProvenance::default()
                },
                snippet,
                span: None,
            },
            bm25,
        });
        if out.len() >= limit {
            break;
        }
    }
    Ok(out)
}

/// Locates the best match for `raw_query` inside `content` and returns its
/// 1-based line number, UTF-8 byte offset, matched byte length, and a compact
/// single-line excerpt around the match.
pub(crate) fn locate_match(content: &str, raw_query: &str) -> Snippet {
    let trimmed = raw_query.trim();
    let (byte_offset, match_len) = find_best_span(content, trimmed).unwrap_or((0, 0));
    let line = content
        .get(..byte_offset)
        .map_or(0, |prefix| prefix.bytes().filter(|&b| b == b'\n').count())
        + 1;
    let text = excerpt_around(content, byte_offset, match_len);
    Snippet {
        text,
        line,
        byte_offset,
        match_len,
    }
}

/// Finds the earliest case-insensitive byte span matching either the whole
/// trimmed query (preferred) or any individual query token.
fn find_best_span(content: &str, trimmed: &str) -> Option<(usize, usize)> {
    if trimmed.is_empty() {
        return None;
    }
    if let Some(span) = find_ascii_or_unicode_ci(content, trimmed) {
        return Some(span);
    }
    let tokens = query_tokens(trimmed);
    tokens
        .iter()
        .filter_map(|tok| find_ascii_or_unicode_ci(content, tok))
        .min_by_key(|&(start, _)| start)
}

/// Case-insensitive substring search returning a valid UTF-8 `(start, len)` in
/// `haystack`. Fast ASCII path avoids allocating when both strings are ASCII.
fn find_ascii_or_unicode_ci(haystack: &str, needle: &str) -> Option<(usize, usize)> {
    if needle.is_empty() {
        return None;
    }
    if haystack.is_ascii() && needle.is_ascii() {
        let h = haystack.as_bytes();
        let n = needle.as_bytes();
        return h
            .windows(n.len())
            .position(|w| w.eq_ignore_ascii_case(n))
            .map(|pos| (pos, n.len()));
    }
    let needle_lower = needle.to_lowercase();
    for (idx, _) in haystack.char_indices() {
        let Some(tail) = haystack.get(idx..) else {
            continue;
        };
        let mut h_chars = tail.chars();
        let mut n_chars = needle_lower.chars();
        let mut matched_bytes = 0;
        let mut matched = true;
        for nc in &mut n_chars {
            let Some(hc) = h_chars.next() else {
                matched = false;
                break;
            };
            let mut lower = hc.to_lowercase();
            if lower.next() != Some(nc) || lower.next().is_some() {
                matched = false;
                break;
            }
            matched_bytes += hc.len_utf8();
        }
        if matched {
            return Some((idx, matched_bytes));
        }
    }
    None
}

/// Builds a compact single-line excerpt around `byte_offset..byte_offset+match_len`.
fn excerpt_around(content: &str, byte_offset: usize, match_len: usize) -> String {
    let clamped = content.floor_char_boundary(byte_offset.min(content.len()));
    let line_start = content
        .get(..clamped)
        .and_then(|before| before.rfind('\n'))
        .map_or(0, |i| i + 1);
    let line_end = content
        .get(clamped..)
        .and_then(|after| after.find('\n'))
        .map_or(content.len(), |i| clamped + i);
    let line_raw = content.get(line_start..line_end).unwrap_or_default();
    let line = line_raw.trim();
    if line.chars().count() <= SNIPPET_CHARS {
        return collapse_whitespace(line);
    }

    // Center window around the match inside the line.
    let rel_offset = clamped.saturating_sub(line_start);
    let start_clamped = line_raw.floor_char_boundary(rel_offset.min(line_raw.len()));
    let end_clamped = line_raw.ceil_char_boundary((rel_offset + match_len).min(line_raw.len()));
    let match_char = line_raw
        .get(..start_clamped)
        .map_or(0, |s| s.chars().count());
    let match_chars = line_raw
        .get(start_clamped..end_clamped)
        .map_or(0, |s| s.chars().count());
    let total_chars = line_raw.chars().count();
    let lead = SNIPPET_CHARS.saturating_sub(match_chars) / 3;
    let start_char = match_char.saturating_sub(lead);
    let end_char = (start_char + SNIPPET_CHARS).min(total_chars);
    let start_byte = char_to_byte(line_raw, start_char);
    let end_byte = char_to_byte(line_raw, end_char);

    let mut snippet = String::new();
    if start_char > 0 {
        snippet.push('…');
    }
    if let Some(slice) = line_raw.get(start_byte..end_byte) {
        snippet.push_str(&collapse_whitespace(slice.trim()));
    }
    if end_char < total_chars {
        snippet.push('…');
    }
    snippet
}

fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map_or(s.len(), |(byte_idx, _)| byte_idx)
}

fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() || ch.is_control() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::index::Index;

    #[test]
    fn build_query_escapes_punctuation_and_operators_safely() {
        assert_eq!(build_query("   ::: --- "), None);
        assert_eq!(
            build_query("search_scope"),
            Some((
                "\"search\" \"scope\"*".to_owned(),
                Some("\"search\" OR \"scope\"*".to_owned())
            ))
        );
        assert_eq!(
            build_query("NOT OR \"unclosed"),
            Some((
                "\"NOT\" \"OR\" \"unclosed\"*".to_owned(),
                Some("\"NOT\" OR \"OR\" OR \"unclosed\"*".to_owned())
            ))
        );
        assert_eq!(build_query("fn"), Some(("\"fn\"*".to_owned(), None)));
    }

    #[test]
    fn locate_match_computes_exact_line_offset_and_snippet() {
        let doc = "line one\nfn calculate_rrf_score(rank: usize) -> f32 {\n    1.0 / (60.0 + rank as f32)\n}\n";
        let snippet = locate_match(doc, "calculate_rrf_score");
        assert_eq!(snippet.line, 2);
        assert_eq!(snippet.byte_offset, 12);
        assert_eq!(snippet.match_len, "calculate_rrf_score".len());
        assert!(snippet.text.contains("calculate_rrf_score"));
    }

    #[test]
    fn fts_schema_migrates_updates_reconciles_and_passes_integrity_check() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root = tmp.path().join("repo");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("docs")).unwrap();

        // Simulate a legacy pre-FTS5 index database with only `files` and `source`.
        let profile = ModelProfile::CompactQ8;
        let db_path = index_path(&store, profile, &root);
        fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        {
            let legacy = Connection::open(&db_path).unwrap();
            legacy
                .execute_batch(
                    "CREATE TABLE files(path TEXT PRIMARY KEY, size INTEGER NOT NULL, mtime INTEGER NOT NULL, vectors BLOB NOT NULL) WITHOUT ROWID;
                     CREATE TABLE source(id INTEGER PRIMARY KEY, name TEXT NOT NULL);
                     INSERT INTO source VALUES(1, 'repo');",
                )
                .unwrap();
        }
        // Read-only query on pre-migrated DB returns empty cleanly without error.
        assert!(
            query_root(&store, profile, &root, &root, "hybrid", KindFilter::All, 10)
                .unwrap()
                .is_empty()
        );

        // Opening via Index migrates seamlessly and adds FTS5 triggers.
        let mut index = Index::open(&store, profile, &root).unwrap();
        let a = root.join("src").join("engine.rs");
        let b = root.join("docs").join("guide.md");
        fs::write(&a, "pub fn reciprocal_rank_fusion() {}\n").unwrap();
        fs::write(&b, "# Guide\nHow reciprocal rank works in prose.\n").unwrap();
        let a_key = a.strip_prefix(&root).unwrap().to_str().unwrap().to_owned();
        let b_key = b.strip_prefix(&root).unwrap().to_str().unwrap().to_owned();

        index
            .upsert_text_for_test(&a_key, 35, 100, "pub fn reciprocal_rank_fusion() {}\n")
            .unwrap();
        index
            .upsert_text_for_test(
                &b_key,
                45,
                100,
                "# Guide\nHow reciprocal rank works in prose.\n",
            )
            .unwrap();

        // Update an existing doc: old term must disappear, new term must match.
        index
            .upsert_text_for_test(&b_key, 50, 200, "# Guide\nUpdated bm25 ranking notes.\n")
            .unwrap();

        let old_hits =
            query_root(&store, profile, &root, &root, "prose", KindFilter::All, 10).unwrap();
        assert!(old_hits.is_empty(), "updated doc must not match stale term");

        let bm25_hits =
            query_root(&store, profile, &root, &root, "bm25", KindFilter::All, 10).unwrap();
        assert_eq!(bm25_hits.len(), 1);
        assert_eq!(bm25_hits[0].hit.path, b);
        assert_eq!(bm25_hits[0].hit.snippet.as_ref().unwrap().line, 2);

        // Subfolder scope filters cleanly to descendants.
        let scoped = query_root(
            &store,
            profile,
            &root,
            &root.join("src"),
            "reciprocal",
            KindFilter::All,
            10,
        )
        .unwrap();
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].hit.path, a);

        // Verify SQLite FTS5 internal index integrity after insert + update.
        index.check_fts_integrity_for_test().unwrap();
    }

    #[test]
    fn memory_fts_reconciles_partial_stale_and_deleted_disk_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let root = explorer::canonical(tmp.path()).unwrap().join("workspace");
        let store = explorer::canonical(tmp.path()).unwrap().join("store");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&store).unwrap();

        let kept = root.join("kept.md");
        let edited = root.join("edited.md");
        let deleted = root.join("deleted.md");
        fs::write(&kept, "steady harbor beacon").unwrap();
        fs::write(&edited, "obsolete manuscript draft").unwrap();
        fs::write(&deleted, "vanished chronicle archive").unwrap();

        let profile = ModelProfile::CompactQ8;
        let mut index = Index::open(&store, profile, &root).unwrap();
        for (file, body) in [
            (&kept, "steady harbor beacon"),
            (&edited, "obsolete manuscript draft"),
            (&deleted, "vanished chronicle archive"),
        ] {
            let meta = fs::symlink_metadata(file).unwrap();
            let key = file.strip_prefix(&root).unwrap().to_str().unwrap();
            index
                .upsert_text_for_test(
                    key,
                    i64::try_from(meta.len()).unwrap(),
                    file_stamp(&meta),
                    body,
                )
                .unwrap();
        }
        drop(index);

        // Mutate the workspace without updating the disk FTS DB (simulates removed model or partial index).
        fs::write(&edited, "crimson revised edition longer").unwrap();
        fs::remove_file(&deleted).unwrap();
        let added = root.join("added.md");
        fs::write(&added, "velvet telescope notes").unwrap();

        let cancel = AtomicBool::new(false);
        let tree = explorer::scan(&root, explorer::ScanOptions::default(), &cancel).unwrap();
        let mut memory = MemoryFts::new();
        memory
            .sync_scope(Some(&store), profile, &tree, &root, &root, &cancel)
            .unwrap();

        let search = |q: &str| {
            memory
                .query_scope(Some(&store), profile, &root, &root, q, KindFilter::All, 10)
                .unwrap()
        };

        // Unchanged disk row matches cleanly from disk.
        let kept_hits = search("harbor");
        assert_eq!(kept_hits.len(), 1);
        assert_eq!(kept_hits[0].hit.path, kept);

        // Deleted file's stale disk row is suppressed.
        assert!(search("vanished").is_empty());

        // Edited file suppresses stale disk text and matches fresh text.
        assert!(search("obsolete").is_empty());
        let edited_hits = search("crimson");
        assert_eq!(edited_hits.len(), 1);
        assert_eq!(edited_hits[0].hit.path, edited);

        // Newly added file matches via the in-memory delta overlay.
        let added_hits = search("velvet");
        assert_eq!(added_hits.len(), 1);
        assert_eq!(added_hits[0].hit.path, added);
    }
}
