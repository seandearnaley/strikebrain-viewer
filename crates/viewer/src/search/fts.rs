//! SQLite FTS5 full-text index stored inside each root's per-folder index DB.
//!
//! Uses an external-content FTS5 virtual table backed by `text_docs` so full
//! document text is stored once and kept synchronized via explicit triggers.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, Metadata};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::UNIX_EPOCH;

use anyhow::{Context as _, Result, ensure};
use explorer::{
    HeldNode, Kind, Tree, compare_names, is_audio_extension, is_binary_extension,
    is_image_extension, is_video_extension,
};
use rusqlite::{Connection, Transaction, params};

use super::index::open_reader;
use super::pack::ModelProfile;
use super::results::{FileFilter, Hit, MatchProvenance, MediaKind, Snippet};
use crate::stage::load::{TEXT_LIMIT, open_regular};

/// Maximum characters included in a search result snippet excerpt.
const SNIPPET_CHARS: usize = 120;
const LIVE_IMAGE_PROMPT_BUDGET: usize = 1_024;

/// One BM25-ranked FTS5 match from a root's index DB.
#[derive(Clone, Debug)]
pub(crate) struct FtsHit {
    pub hit: Hit,
}

/// Adds `text_docs`, `text_fts` and their synchronization triggers.
pub(super) fn ensure_schema(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS text_docs(
             id INTEGER PRIMARY KEY,
             path TEXT NOT NULL UNIQUE,
             size INTEGER NOT NULL,
             mtime INTEGER NOT NULL,
             content TEXT NOT NULL,
             media_kind INTEGER NOT NULL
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
    kind: MediaKind,
    content: &str,
) -> Result<()> {
    db.prepare_cached(
        "INSERT INTO text_docs(path, size, mtime, content, media_kind) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(path) DO UPDATE SET
             size = excluded.size,
             mtime = excluded.mtime,
             media_kind = excluded.media_kind,
             content = excluded.content",
    )?
    .execute(params![key, size, stamp, content, kind as i64])?;
    Ok(())
}

/// Returns whether `text_docs` already holds `key` at the exact `(size, stamp)`.
pub(super) fn has_current_text(
    db: &Connection,
    key: &str,
    size: i64,
    stamp: i64,
    kind: MediaKind,
) -> Result<bool> {
    let found: i64 = db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM text_docs WHERE path=?1 AND size=?2 AND mtime=?3 AND media_kind=?4)",
        )?
        .query_row(params![key, size, stamp, kind as i64], |row| row.get(0))?;
    Ok(found != 0)
}

/// Removes one document from `text_docs` (and via trigger, from `text_fts`).
pub(super) fn delete_text(db: &Connection, key: &str) -> Result<()> {
    db.prepare_cached("DELETE FROM text_docs WHERE path = ?1")?
        .execute([key])?;
    Ok(())
}

/// Deletes `text_docs` rows that were not seen in this pass.
pub(super) fn reconcile_text(db: &Connection) -> Result<()> {
    db.execute(
        "DELETE FROM text_docs WHERE path NOT IN (SELECT path FROM seen)",
        [],
    )?;
    Ok(())
}

/// Whether `ch` is a combining accent, which belongs to the letter before
/// it, inside a word too. These are `unicode61`'s standalone diacritics.
pub(crate) const fn is_accent(ch: char) -> bool {
    matches!(ch,
        '\u{300}'..='\u{304}' | '\u{306}'..='\u{30c}' | '\u{30f}' | '\u{311}' |
        '\u{31b}' | '\u{323}'..='\u{328}' | '\u{32d}'..='\u{32e}' | '\u{330}'..='\u{331}')
}

/// Splits `raw` into alphanumeric tokens matching SQLite's `unicode61` tokenizer.
pub(crate) fn query_tokens(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in raw.chars() {
        if ch.is_alphanumeric() || (is_accent(ch) && !current.is_empty()) {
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

#[derive(Clone, Copy)]
pub(crate) struct TextSearch<'a> {
    typed: &'a str,
    match_expr: &'a str,
    filter: FileFilter,
    limit: usize,
}

pub(crate) fn every_word_else_any(
    typed: &str,
    filter: FileFilter,
    limit: usize,
    mut ask: impl FnMut(TextSearch<'_>) -> Result<Vec<FtsHit>>,
) -> Result<Vec<FtsHit>> {
    let Some((every, any)) = build_query(typed) else {
        return Ok(Vec::new());
    };
    let mut ask = |match_expr: &str| {
        ask(TextSearch {
            typed,
            match_expr,
            filter,
            limit,
        })
    };
    let hits = ask(&every)?;
    match any {
        Some(any) if hits.is_empty() => ask(&any),
        _ => Ok(hits),
    }
}

#[derive(Default)]
struct PendingImages {
    queue: VecDeque<(HeldNode, String)>,
    keys: HashSet<String>,
}

impl PendingImages {
    fn push(&mut self, held: HeldNode, rel_key: String) {
        if self.keys.insert(rel_key.clone()) {
            self.queue.push_back((held, rel_key));
        }
    }

    fn remove_key(&mut self, rel_key: &str) {
        if !self.keys.is_empty() {
            self.keys.remove(rel_key);
        }
    }

    fn pop_live(&mut self) -> Option<(HeldNode, String)> {
        while let Some((held, rel_key)) = self.queue.pop_front() {
            if self.keys.remove(&rel_key) {
                return Some((held, rel_key));
            }
        }
        None
    }

    fn len(&self) -> usize {
        self.keys.len()
    }

    fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    fn clear_if_empty(&mut self) {
        if self.keys.is_empty() {
            self.queue.clear();
        }
    }
}

struct ScopeOverlay {
    canonical_root: PathBuf,
    canonical_scope: PathBuf,
    /// Relative keys whose on-disk `text_docs` row matches the current file's `(size, mtime)`.
    valid_disk: HashSet<String>,
    /// Whether the on-disk `text_docs` table has deleted or modified rows outside `valid_disk`.
    has_stale_disk: bool,
    /// In-memory FTS5 database holding only files missing or modified relative to disk `text_docs`.
    delta_db: Option<Connection>,
    pending_images: PendingImages,
}

/// Reconciled FTS5 overlay cache for a workspace tree generation.
///
/// Reuses up-to-date on-disk `text_docs` rows without copying them into RAM,
/// suppresses deleted or stale disk rows, and indexes missing or modified text
/// files in an in-memory SQLite FTS5 table with zero disk writes.
pub(crate) struct MemoryFts {
    scopes: HashMap<(PathBuf, PathBuf), ScopeOverlay>,
    kinds: HashMap<HeldNode, MediaKind>,
    #[cfg(test)]
    sync_count: u64,
}

impl MemoryFts {
    pub(crate) fn new() -> Self {
        Self {
            scopes: HashMap::new(),
            kinds: HashMap::new(),
            #[cfg(test)]
            sync_count: 0,
        }
    }

    pub(super) fn classify(&mut self, node: HeldNode, path: &Path) -> MediaKind {
        *self.kinds.entry(node).or_insert_with(|| {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default();
            let may_be_media = ext.is_empty()
                || is_image_extension(ext)
                || is_audio_extension(ext)
                || is_video_extension(ext);
            if !may_be_media {
                return MediaKind::Text;
            }
            if path.is_absolute()
                && let Ok(kind) = super::inventory::sniff(path)
            {
                return kind;
            }
            MediaKind::from_path(path)
        })
    }

    pub(crate) fn clear(&mut self) {
        self.scopes.clear();
        self.kinds.clear();
    }

    /// Promotes committed non-image entries into cached overlays without full scope rebuilds.
    pub(crate) fn on_committed(&mut self, committed: &[super::Entry]) {
        if self.scopes.is_empty() || committed.is_empty() {
            return;
        }
        for entry in committed {
            let path = &entry.hit.path;
            for ((root, scope), overlay) in &mut self.scopes {
                if !path.starts_with(scope) && !path.starts_with(&overlay.canonical_scope) {
                    continue;
                }
                let Some(rel_key) = path
                    .strip_prefix(root)
                    .or_else(|_| path.strip_prefix(&overlay.canonical_root))
                    .ok()
                    .and_then(Path::to_str)
                else {
                    continue;
                };
                overlay.valid_disk.insert(rel_key.to_owned());
                if entry.hit.kind == MediaKind::Image {
                    overlay.pending_images.remove_key(rel_key);
                }
                if let Some(delta_db) = &overlay.delta_db {
                    let _deleted = delete_text(delta_db, rel_key);
                }
            }
        }
    }

    pub(crate) fn on_pruned(&mut self, pruned: &[PathBuf]) {
        if self.scopes.is_empty() || pruned.is_empty() {
            return;
        }
        for path in pruned {
            for ((root, scope), overlay) in &mut self.scopes {
                if !path.starts_with(scope) && !path.starts_with(&overlay.canonical_scope) {
                    continue;
                }
                let Some(rel_key) = path
                    .strip_prefix(root)
                    .or_else(|_| path.strip_prefix(&overlay.canonical_root))
                    .ok()
                    .and_then(Path::to_str)
                else {
                    continue;
                };
                overlay.valid_disk.remove(rel_key);
                overlay.has_stale_disk = true;
                overlay.pending_images.remove_key(rel_key);
                if let Some(delta_db) = &overlay.delta_db {
                    let _deleted = delete_text(delta_db, rel_key);
                }
            }
        }
    }

    pub(crate) fn skipped_images(&self, scopes: &[(PathBuf, PathBuf)]) -> usize {
        let mut seen: HashSet<(&Path, &Path)> = HashSet::with_capacity(scopes.len());
        let mut total = 0_usize;
        for (root, scope) in scopes {
            if seen.insert((root.as_path(), scope.as_path()))
                && let Some(overlay) = self.scopes.get(&(root.clone(), scope.clone()))
            {
                total = total.saturating_add(overlay.pending_images.len());
            }
        }
        total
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
        self.sync_scope_with_budget(
            store,
            profile,
            tree,
            root,
            scope,
            cancel,
            LIVE_IMAGE_PROMPT_BUDGET,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "scope sync threads store, profile, tree, root, scope, cancellation, and live image scan budget"
    )]
    fn sync_scope_with_budget(
        &mut self,
        store: Option<&Path>,
        profile: ModelProfile,
        tree: &Tree,
        root: &Path,
        scope: &Path,
        cancel: &AtomicBool,
        image_budget: usize,
    ) -> Result<()> {
        let key = (root.to_owned(), scope.to_owned());
        if self.scopes.contains_key(&key) {
            return self.advance_pending_images(&key, tree, cancel, image_budget);
        }
        #[cfg(test)]
        {
            self.sync_count += 1;
        }
        let canonical_scope = explorer::canonical(scope).unwrap_or_else(|_| scope.to_owned());
        let Some(top) = tree
            .find_abs(scope)
            .or_else(|| tree.find_abs(&canonical_scope))
        else {
            return Ok(());
        };
        let tree_root = explorer::canonical(root).unwrap_or_else(|_| root.to_owned());
        let disk_rows = store
            .map(|dir| disk_inventory(dir, profile, root, scope))
            .transpose()?
            .unwrap_or_default();
        let skip = excluded_store_range(store, tree, top);

        let mut valid_disk = HashSet::new();
        // Stream bodies into one transaction. Keeping all the Strings until
        // commit would duplicate the entire corpus alongside SQLite.
        let mut delta = Connection::open_in_memory()?;
        let tx = delta.transaction()?;
        let mut populated = false;
        let mut live_images_scanned = 0usize;
        let mut pending_images = PendingImages::default();
        let range = tree.subtree(top);
        for id in tree.ids().skip(range.start).take(range.len()) {
            if cancel.load(Ordering::Relaxed) {
                return Ok(());
            }
            if skip.as_ref().is_some_and(|r| r.contains(&id.index())) || tree.kind(id) != Kind::File
            {
                continue;
            }
            let abs = tree.abs_path(id);
            let Some(rel_key) = abs
                .strip_prefix(root)
                .or_else(|_| abs.strip_prefix(&tree_root))
                .ok()
                .and_then(Path::to_str)
            else {
                continue;
            };
            let Ok(meta) = fs::symlink_metadata(&abs) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let size = i64::try_from(meta.len())?;
            let stamp = file_stamp(&meta);
            if let Some(&(old_size, old_stamp, kind)) = disk_rows.get(rel_key)
                && (size, stamp) == (old_size, old_stamp)
                && meta.len() <= document_limit(kind, &abs)
            {
                self.kinds.insert(tree.hold(id), kind);
                valid_disk.insert(rel_key.to_owned());
                continue;
            }
            let held = tree.hold(id);
            let media = self.classify(held, &abs);
            if media == MediaKind::Text && is_binary_extension(tree.extension(id)) {
                continue;
            }
            if media == MediaKind::Image {
                if live_images_scanned >= image_budget {
                    pending_images.push(held, rel_key.to_owned());
                    continue;
                }
                live_images_scanned += 1;
            }
            if let Some(text) = read_document(&abs, media, size, stamp, cancel) {
                if !populated {
                    ensure_schema(&tx)?;
                    populated = true;
                }
                upsert_text(&tx, rel_key, size, stamp, media, &text)?;
            }
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        tx.commit()?;
        let delta_db = populated.then_some(delta);
        let has_stale_disk = valid_disk.len() < disk_rows.len();
        self.scopes.insert(
            key,
            ScopeOverlay {
                canonical_root: tree_root,
                canonical_scope,
                valid_disk,
                has_stale_disk,
                delta_db,
                pending_images,
            },
        );
        Ok(())
    }

    fn advance_pending_images(
        &mut self,
        key: &(PathBuf, PathBuf),
        tree: &Tree,
        cancel: &AtomicBool,
        image_budget: usize,
    ) -> Result<()> {
        let Some(overlay) = self.scopes.get_mut(key) else {
            return Ok(());
        };
        if overlay.pending_images.is_empty() {
            overlay.pending_images.clear_if_empty();
            return Ok(());
        }
        if image_budget == 0 {
            return Ok(());
        }
        let mut delta_holder = overlay.delta_db.take();
        let mut scanned = 0usize;
        let mut updates: Vec<(String, i64, i64, String)> = Vec::new();
        while scanned < image_budget {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let Some((held, rel_key)) = overlay.pending_images.pop_live() else {
                break;
            };
            if overlay.valid_disk.contains(&rel_key) {
                continue;
            }
            let Some(id) = tree.node(held) else {
                continue;
            };
            let abs = tree.abs_path(id);
            let Ok(meta) = fs::symlink_metadata(&abs) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let Ok(size) = i64::try_from(meta.len()) else {
                continue;
            };
            let stamp = file_stamp(&meta);
            scanned += 1;
            if let Some(text) = read_document(&abs, MediaKind::Image, size, stamp, cancel) {
                updates.push((rel_key, size, stamp, text));
            }
        }
        if !updates.is_empty() {
            let mut db = match delta_holder {
                Some(existing) => existing,
                None => Connection::open_in_memory()?,
            };
            let tx = db.transaction()?;
            ensure_schema(&tx)?;
            for (rel_key, size, stamp, text) in updates {
                upsert_text(&tx, &rel_key, size, stamp, MediaKind::Image, &text)?;
            }
            tx.commit()?;
            delta_holder = Some(db);
        }
        overlay.pending_images.clear_if_empty();
        overlay.delta_db = delta_holder;
        Ok(())
    }

    pub(crate) fn query_scope(
        &self,
        store: Option<&Path>,
        profile: ModelProfile,
        root: &Path,
        scope: &Path,
        search: TextSearch<'_>,
    ) -> Result<Vec<FtsHit>> {
        let Some(overlay) = self.scopes.get(&(root.to_owned(), scope.to_owned())) else {
            return match store {
                Some(store) => query_disk(store, profile, root, scope, search, None),
                None => Ok(Vec::new()),
            };
        };
        let mut lists: Vec<Vec<FtsHit>> = Vec::with_capacity(2);
        if !overlay.valid_disk.is_empty()
            && let Some(store) = store
        {
            let allowed = overlay.has_stale_disk.then_some(&overlay.valid_disk);
            let disk_hits = query_disk(store, profile, root, scope, search, allowed)?;
            if !disk_hits.is_empty() {
                lists.push(disk_hits);
            }
        }
        if let Some(delta_db) = &overlay.delta_db {
            let delta_hits = query_connection(delta_db, root, scope, search, None)?;
            if !delta_hits.is_empty() {
                lists.push(delta_hits);
            }
        }
        Ok(interleave_ranked_fts(lists, search.limit))
    }
}

pub(super) fn interleave_ranked_fts(mut lists: Vec<Vec<FtsHit>>, limit: usize) -> Vec<FtsHit> {
    if limit == 0 || lists.is_empty() {
        return Vec::new();
    }
    if lists.len() == 1 {
        let mut only = lists.pop().unwrap_or_default();
        only.truncate(limit);
        return only;
    }
    let max_len = lists.iter().map(Vec::len).max().unwrap_or(0);
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(limit.min(lists.iter().map(Vec::len).sum()));
    for rank in 0..max_len {
        let mut tier: Vec<FtsHit> = Vec::with_capacity(lists.len());
        for list in &mut lists {
            if rank < list.len() {
                tier.push(list[rank].clone());
            }
        }
        tier.sort_by(|a, b| {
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
            compare_names(a_name, b_name).then_with(|| a.hit.path.cmp(&b.hit.path))
        });
        for item in tier {
            if seen.insert(item.hit.path.clone()) {
                out.push(item);
                if out.len() >= limit {
                    return out;
                }
            }
        }
    }
    out
}

fn excluded_store_range(
    store: Option<&Path>,
    tree: &Tree,
    top: explorer::NodeId<'_>,
) -> Option<std::ops::Range<usize>> {
    let dir = store.and_then(|dir| explorer::canonical(dir).ok())?;
    if tree.abs_path(top).starts_with(&dir) {
        Some(tree.subtree(top))
    } else {
        tree.find_abs(&dir).map(|id| tree.subtree(id))
    }
}

fn document_limit(media: MediaKind, path: &Path) -> u64 {
    match media {
        MediaKind::Audio => crate::audio::AUDIO_FILE_LIMIT,
        MediaKind::Video => crate::video::VIDEO_FILE_LIMIT,
        MediaKind::Text => TEXT_LIMIT,
        MediaKind::Image if crate::stage::raw::is_raw(path) => u64::MAX,
        MediaKind::Image => crate::stage::load::IMAGE_LIMIT,
    }
}

/// Read the same document for the live overlay and for cached vector rows.
pub(super) fn read_document(
    path: &Path,
    kind: MediaKind,
    size: i64,
    stamp: i64,
    cancel: &AtomicBool,
) -> Option<String> {
    if u64::try_from(size).ok()? > document_limit(kind, path) {
        return None;
    }
    let text = match kind {
        MediaKind::Audio => crate::audio::probe_audio_metadata(path).ok()?.fts_text(),
        MediaKind::Video => crate::video::probe_video_metadata(path, cancel)
            .ok()?
            .fts_text(),
        MediaKind::Text => {
            let (actual_size, actual_stamp, text) = read_text_file(path)?;
            if (size, stamp) != (actual_size, actual_stamp) {
                return None;
            }
            text
        }
        MediaKind::Image => crate::metadata::extract_searchable_prompt_text(path)?,
    };
    (!text.trim().is_empty()).then_some(text)
}

type DiskInventory = HashMap<String, (i64, i64, MediaKind)>;

fn disk_inventory(
    store: &Path,
    profile: ModelProfile,
    root: &Path,
    scope: &Path,
) -> Result<DiskInventory> {
    let Some(db) = open_reader(store, profile, root)? else {
        return Ok(HashMap::new());
    };
    let relative = scope
        .strip_prefix(root)
        .context("Search scope outside index root")?
        .to_str()
        .context("Invalid search scope")?;
    let mut stmt;
    let mut rows = if relative.is_empty() {
        stmt = db.prepare("SELECT path, size, mtime, media_kind FROM text_docs")?;
        stmt.query([])?
    } else {
        let separator = std::path::MAIN_SEPARATOR;
        let after = char::from_u32(u32::from(separator) + 1).expect("path separator is ASCII");
        stmt = db.prepare(
            "SELECT path, size, mtime, media_kind FROM text_docs WHERE path >= ?1 AND path < ?2",
        )?;
        stmt.query(params![
            format!("{relative}{separator}"),
            format!("{relative}{after}")
        ])?
    };
    let mut out = HashMap::new();
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        let kind = MediaKind::from_db(row.get(3)?)?;
        out.insert(key, (row.get(1)?, row.get(2)?, kind));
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

#[cfg(test)]
pub(crate) fn query_root(
    store: &Path,
    profile: ModelProfile,
    root: &Path,
    scope: &Path,
    raw_query: &str,
    kind: explorer::KindFilter,
    limit: usize,
) -> Result<Vec<FtsHit>> {
    every_word_else_any(raw_query, kind.into(), limit, |search| {
        query_disk(store, profile, root, scope, search, None)
    })
}

/// Queries a single root's SQLite FTS5 index within `scope` (which must equal
/// `root` or be a descendant of `root`). Returns BM25-ranked hits with snippets
/// and 1-based line / byte-offset locations (for text documents) or lexical tag
/// matches (for audio metadata).
pub(crate) fn query_disk(
    store: &Path,
    profile: ModelProfile,
    root: &Path,
    scope: &Path,
    search: TextSearch<'_>,
    allowed: Option<&HashSet<String>>,
) -> Result<Vec<FtsHit>> {
    let Some(db) = open_reader(store, profile, root)? else {
        return Ok(Vec::new());
    };
    query_connection(&db, root, scope, search, allowed)
}

pub(super) fn query_connection(
    db: &Connection,
    root: &Path,
    scope: &Path,
    search: TextSearch<'_>,
    allowed: Option<&HashSet<String>>,
) -> Result<Vec<FtsHit>> {
    if search.limit == 0 {
        return Ok(Vec::new());
    }
    let relative = scope
        .strip_prefix(root)
        .context("Search scope outside index root")?
        .to_str()
        .context("Invalid search scope")?;
    let limit_i64 = if allowed.is_some() || !search.filter.admits_every_file() {
        i64::MAX
    } else {
        i64::try_from(search.limit).unwrap_or(i64::MAX)
    };
    let mut stmt;
    let mut rows = if relative.is_empty() {
        stmt = db.prepare(
            "SELECT d.path, d.size, d.mtime, d.id, bm25(text_fts) AS rank, d.media_kind
             FROM text_fts
             JOIN text_docs d ON d.id = text_fts.rowid
             WHERE text_fts MATCH ?1
             ORDER BY rank, d.path
             LIMIT ?2",
        )?;
        stmt.query(params![search.match_expr, limit_i64])?
    } else {
        let separator = std::path::MAIN_SEPARATOR;
        let after = char::from_u32(u32::from(separator) + 1).expect("path separator is ASCII");
        let low = format!("{relative}{separator}");
        let high = format!("{relative}{after}");
        stmt = db.prepare(
            "SELECT d.path, d.size, d.mtime, d.id, bm25(text_fts) AS rank, d.media_kind
             FROM text_fts
             JOIN text_docs d ON d.id = text_fts.rowid
             WHERE text_fts MATCH ?1
               AND d.path >= ?2 AND d.path < ?3
             ORDER BY rank, d.path
             LIMIT ?4",
        )?;
        stmt.query(params![search.match_expr, low, high, limit_i64])?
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
        let media_kind = MediaKind::from_db(row.get(5)?)?;
        let size = u64::try_from(row.get::<_, i64>(1)?)?;
        let modified: i64 = row.get(2)?;
        if !search.filter.admits(media_kind, size, modified) {
            continue;
        }
        let snippet = if media_kind == MediaKind::Text {
            Some(locate_match(
                db,
                row.get(3)?,
                search.match_expr,
                search.typed,
            )?)
        } else {
            None
        };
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
        });
        if out.len() >= search.limit {
            break;
        }
    }
    Ok(out)
}

/// Ask the same tokenizer that selected the row to mark its matches. Only
/// accepted text hits need the original body and the highlighted copy.
fn locate_match(db: &Connection, id: i64, expr: &str, raw: &str) -> Result<Snippet> {
    let mut stmt = db.prepare_cached(
        "SELECT content, highlight(text_fts, 0, ?3, ?3)
         FROM text_fts WHERE rowid = ?1 AND text_fts MATCH ?2",
    )?;
    let mut marker = String::from("\u{1e}\u{1f}");
    loop {
        let (content, highlighted): (String, String) = stmt
            .query_row(params![id, expr, marker], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        // Keep delimiters short even when a file contains control sequences.
        // Use a fresh marker only if the first one collides with the source.
        if content.contains(&marker) {
            use std::hash::BuildHasher as _;
            let key = std::collections::hash_map::RandomState::new().hash_one(&marker);
            marker = format!("\u{1e}{key:x}\u{1f}");
            continue;
        }
        let (prefix, rest) = highlighted
            .split_once(&marker)
            .context("Missing FTS match")?;
        let (token, _) = rest.split_once(&marker).context("Incomplete FTS match")?;
        let byte_offset = prefix.len();
        // Select a whole literal identifier such as calculate_rrf_score
        // when its first token matched. A prefix still selects the full token.
        let literal = raw.trim();
        let match_len = if literal.len() > token.len()
            && content
                .get(byte_offset..byte_offset + literal.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(literal))
        {
            literal.len()
        } else {
            token.len()
        };
        return Ok(Snippet {
            line: prefix.bytes().filter(|&b| b == b'\n').count() + 1,
            byte_offset,
            match_len,
            text: excerpt_around(&content, byte_offset, match_len),
        });
    }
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
    use explorer::KindFilter;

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
        let mut db = Connection::open_in_memory().unwrap();
        let tx = db.transaction().unwrap();
        ensure_schema(&tx).unwrap();
        upsert_text(&tx, "code.rs", 1, 2, MediaKind::Text, doc).unwrap();
        let raw = "calculate_rrf_score";
        let snippet = locate_match(&tx, 1, &build_query(raw).unwrap().0, raw).unwrap();
        assert_eq!(snippet.line, 2);
        assert_eq!(snippet.byte_offset, 12);
        assert_eq!(snippet.match_len, "calculate_rrf_score".len());
        assert!(snippet.text.contains("calculate_rrf_score"));
    }

    #[test]
    fn sqlite_matches_point_to_the_original_utf8_token() {
        let mut db = Connection::open_in_memory().unwrap();
        let tx = db.transaction().unwrap();
        ensure_schema(&tx).unwrap();
        let root = Path::new("root");
        for (query, word, rest) in [
            ("cafe", "Café", ""),
            ("café", "cafe\u{301}", ""),
            ("cafe\u{301}teria", "Caféteria", ""),
            ("istanbul", "İstanbul", ""),
            ("cafe horizon", "CAFÉ", "\nnear the horizon"),
            ("missing cafe", "café", ""),
            ("cafe", "caféine", ""),
        ] {
            // Neither an embedded substring nor a delimiter in the document is a match.
            let prefix = "preface\u{1e}\u{1f}\nscafeteria\n🦀 more text\n";
            let body = format!("{prefix}{word}{rest}");
            upsert_text(&tx, "note.md", 1, 2, MediaKind::Text, &body).unwrap();
            let hits = every_word_else_any(query, KindFilter::Text.into(), 10, |search| {
                query_connection(&tx, root, root, search, None)
            })
            .unwrap();
            assert_eq!(hits.len(), 1, "{query}");
            let hit = hits[0].hit.snippet.as_ref().unwrap();
            assert_eq!(hit.line, 4, "{query} in {body}");
            assert_eq!(hit.byte_offset, prefix.len());
            assert_eq!(
                body.get(hit.byte_offset..hit.byte_offset + hit.match_len),
                Some(word)
            );
            assert!(hit.text.contains(word));
        }
    }

    #[test]
    fn text_read_as_one_kind_is_not_current_as_another() {
        let mut db = Connection::open_in_memory().unwrap();
        let tx = db.transaction().unwrap();
        ensure_schema(&tx).unwrap();
        upsert_text(&tx, "sound", 1, 2, MediaKind::Audio, "tempo").unwrap();
        assert!(has_current_text(&tx, "sound", 1, 2, MediaKind::Audio).unwrap());
        assert!(!has_current_text(&tx, "sound", 1, 2, MediaKind::Text).unwrap());
    }

    #[test]
    fn an_updated_document_loses_its_old_words_and_passes_the_integrity_check() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root = tmp.path().join("repo");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("docs")).unwrap();

        let profile = ModelProfile::BalancedQ8;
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

        let profile = ModelProfile::BalancedQ8;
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
        fs::write(&added, "steady velvet telescope notes").unwrap();

        let cancel = AtomicBool::new(false);
        let tree = explorer::scan(&root, explorer::ScanOptions::default(), &cancel).unwrap();
        let mut memory = MemoryFts::new();
        memory
            .sync_scope(Some(&store), profile, &tree, &root, &root, &cancel)
            .unwrap();

        let search = |q: &str| {
            every_word_else_any(q, KindFilter::All.into(), 10, |search| {
                memory.query_scope(Some(&store), profile, &root, &root, search)
            })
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

        let added_hits = search("velvet");
        assert_eq!(added_hits.len(), 1);
        assert_eq!(added_hits[0].hit.path, added);

        let with_both_words = search("steady harbor");
        assert_eq!(with_both_words.len(), 1);
        assert_eq!(with_both_words[0].hit.path, kept);
        assert_eq!(search("missing steady").len(), 2);
    }

    #[test]
    fn interleave_ranked_fts_preserves_top_rank_across_separate_databases() {
        let make = |name: &str| FtsHit {
            hit: Hit {
                path: PathBuf::from(name),
                kind: MediaKind::Text,
                size: 10,
                modified: 1,
                provenance: MatchProvenance::default(),
                snippet: None,
                span: None,
            },
        };
        let disk = vec![make("/lib/z_disk_1.md"), make("/lib/z_disk_2.md")];
        let delta = vec![make("/lib/a_fresh.md")];
        let merged = interleave_ranked_fts(vec![disk, delta], 10);
        let paths: Vec<&Path> = merged.iter().map(|h| h.hit.path.as_path()).collect();
        assert_eq!(
            paths,
            vec![
                Path::new("/lib/a_fresh.md"),
                Path::new("/lib/z_disk_1.md"),
                Path::new("/lib/z_disk_2.md"),
            ]
        );
    }

    #[test]
    fn on_committed_and_on_pruned_update_overlapping_scopes_without_rebuilding() {
        let tmp = tempfile::tempdir().unwrap();
        let root = explorer::canonical(tmp.path()).unwrap().join("repo");
        let sub = root.join("sub");
        let store = explorer::canonical(tmp.path()).unwrap().join("store");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&store).unwrap();

        let top_file = root.join("top.md");
        let sub_file = sub.join("nested.md");
        fs::write(&top_file, "common token alpine ridge").unwrap();
        fs::write(&sub_file, "common token glacier valley").unwrap();

        let profile = ModelProfile::BalancedQ8;
        let cancel = AtomicBool::new(false);
        let tree = explorer::scan(&root, explorer::ScanOptions::default(), &cancel).unwrap();
        let mut memory = MemoryFts::new();
        for scope in [&root, &sub] {
            memory
                .sync_scope(Some(&store), profile, &tree, &root, scope, &cancel)
                .unwrap();
        }
        assert_eq!(memory.sync_count, 2);

        let mut index = Index::open(&store, profile, &root).unwrap();
        let meta = fs::symlink_metadata(&sub_file).unwrap();
        let rel = sub_file.strip_prefix(&root).unwrap().to_str().unwrap();
        index
            .upsert_text_for_test(
                rel,
                i64::try_from(meta.len()).unwrap(),
                file_stamp(&meta),
                "common token glacier valley",
            )
            .unwrap();
        drop(index);

        let committed = vec![super::super::Entry {
            hit: Hit {
                path: sub_file.clone(),
                kind: MediaKind::Text,
                size: meta.len(),
                modified: file_stamp(&meta),
                provenance: MatchProvenance::default(),
                snippet: None,
                span: None,
            },
            vectors: Vec::new(),
            spans: Vec::new(),
        }];
        memory.on_committed(&committed);
        for scope in [&root, &sub] {
            memory
                .sync_scope(Some(&store), profile, &tree, &root, scope, &cancel)
                .unwrap();
        }
        assert_eq!(memory.sync_count, 2);

        let hits_in = |mem: &MemoryFts, scope: &Path, q: &str| {
            every_word_else_any(q, KindFilter::Text.into(), 10, |search| {
                mem.query_scope(Some(&store), profile, &root, scope, search)
            })
            .unwrap()
        };
        let root_paths: HashSet<PathBuf> = hits_in(&memory, &root, "common")
            .into_iter()
            .map(|h| h.hit.path)
            .collect();
        assert_eq!(
            root_paths,
            HashSet::from([top_file.clone(), sub_file.clone()])
        );
        assert_eq!(hits_in(&memory, &sub, "glacier")[0].hit.path, sub_file);

        memory.on_pruned(std::slice::from_ref(&sub_file));
        assert!(hits_in(&memory, &sub, "glacier").is_empty());
        let remaining = hits_in(&memory, &root, "common");
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].hit.path, top_file);
        assert_eq!(memory.sync_count, 2);
    }

    #[test]
    fn live_image_prompt_scan_reports_and_progressively_completes_beyond_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let root = explorer::canonical(tmp.path()).unwrap();
        let write_prompt_png = |name: &str, prompt: &str| {
            let path = root.join(name);
            let mut base = Vec::new();
            image::RgbImage::from_pixel(2, 2, image::Rgb([1, 2, 3]))
                .write_to(
                    &mut std::io::Cursor::new(&mut base),
                    image::ImageFormat::Png,
                )
                .unwrap();
            let iend_pos = base.len() - 12;
            let payload = format!("parameters\0{prompt}\nSteps: 20, Sampler: Euler");
            let mut out = Vec::new();
            out.extend_from_slice(&base[..iend_pos]);
            out.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_be_bytes());
            out.extend_from_slice(b"tEXt");
            out.extend_from_slice(payload.as_bytes());
            out.extend_from_slice(&0_u32.to_be_bytes());
            out.extend_from_slice(&base[iend_pos..]);
            fs::write(&path, &out).unwrap();
            path
        };

        let _p1 = write_prompt_png("01.png", "cobalt lantern");
        let _p2 = write_prompt_png("02.png", "amber meadow");
        let _p3 = write_prompt_png("03.png", "velvet eclipse");
        let p4 = write_prompt_png("04.png", "obsidian lighthouse");

        let cancel = AtomicBool::new(false);
        let tree = explorer::scan(&root, explorer::ScanOptions::default(), &cancel).unwrap();
        let mut memory = MemoryFts::new();
        let scopes = vec![(root.clone(), root.clone())];

        memory
            .sync_scope_with_budget(
                None,
                ModelProfile::BalancedQ8,
                &tree,
                &root,
                &root,
                &cancel,
                2,
            )
            .unwrap();
        assert_eq!(memory.skipped_images(&scopes), 2);

        memory
            .sync_scope_with_budget(
                None,
                ModelProfile::BalancedQ8,
                &tree,
                &root,
                &root,
                &cancel,
                2,
            )
            .unwrap();
        assert_eq!(memory.skipped_images(&scopes), 0);

        let hits = every_word_else_any("obsidian lighthouse", KindFilter::Images.into(), 10, |s| {
            memory.query_scope(None, ModelProfile::BalancedQ8, &root, &root, s)
        })
        .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].hit.path, p4);
    }
}
