//! One local SQLite database per source and encoder revision. A file's
//! vectors and identifying metadata commit together, including on pause.
mod related;
use std::fs::{self, File, Metadata};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{Context as _, Result, ensure};
use explorer::KindFilter;
use rusqlite::{Connection, OptionalExtension as _, params};
use sha2::{Digest as _, Sha256};

use super::pack::REVISION;
use super::{Entry, Hit, encoder::WIDTH};
use crate::stage::load::open_regular;

pub(super) struct Index {
    db: Connection,
    root: PathBuf,
    _lock: File,
    related: related::Related,
    reconciled: Option<KindFilter>,
}

fn index_dir(base: &Path) -> PathBuf {
    base.join("indexes").join(format!("{REVISION}-{WIDTH}-v2"))
}

pub(crate) fn index_path(base: &Path, root: &Path) -> PathBuf {
    let key = Sha256::digest(root.as_os_str().as_encoded_bytes());
    index_dir(base).join(format!("{}.sqlite", hex::encode(key)))
}

#[derive(Debug)]
pub(crate) struct StoredIndex {
    pub path: PathBuf,
    pub label: String,
    pub bytes: u64,
}

pub(crate) fn catalog(base: &Path) -> Result<Vec<StoredIndex>> {
    let dir = index_dir(base);
    if !dir.try_exists()? {
        return Ok(Vec::new());
    }
    let mut list = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "sqlite") {
            continue;
        }
        let db = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let label = db.query_row("SELECT name FROM source LIMIT 1", [], |row| row.get(0))?;
        list.push(StoredIndex {
            bytes: path.metadata()?.len(),
            path,
            label,
        });
    }
    list.sort_by(|a, b| a.label.cmp(&b.label));
    Ok(list)
}

pub(crate) fn delete_index(path: &Path) -> Result<()> {
    let lock = File::create(path.with_extension("lock"))?;
    lock.try_lock()
        .context("Pause indexing this folder before deleting its index")?;
    Ok(fs::remove_file(path)?)
}

impl Index {
    pub(super) fn open(base: &Path, root: &Path) -> Result<Self> {
        fs::create_dir_all(index_dir(base))?;
        let path = index_path(base, root);
        let lock = File::create(path.with_extension("lock"))?;
        lock.lock_shared()?;
        let db = Connection::open(path)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS files(path TEXT PRIMARY KEY, size INTEGER NOT NULL, mtime INTEGER NOT NULL, vectors BLOB NOT NULL) WITHOUT ROWID;
             CREATE TEMP TABLE seen(path TEXT PRIMARY KEY) WITHOUT ROWID;",
        )?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS source(id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
        )?;
        db.execute(
            "INSERT OR IGNORE INTO source VALUES(1,?)",
            [root.to_string_lossy().as_ref()],
        )?;
        Ok(Self {
            db,
            root: root.to_owned(),
            _lock: lock,
            related: related::Related::new(base, root),
            reconciled: None,
        })
    }

    pub(super) fn cached(&self) -> Result<Vec<Entry>> {
        read_entries(&self.db, &self.root, &self.root)
    }

    /// Only evict unseen rows for media whose inventory finished in this session.
    pub(super) fn reconcile(&mut self, kind: KindFilter) -> Result<()> {
        if self.reconciled == Some(kind) {
            return Ok(());
        }
        if kind == KindFilter::All {
            self.db.execute(
                "DELETE FROM files WHERE path NOT IN (SELECT path FROM seen)",
                [],
            )?;
        } else {
            let tx = self.db.transaction()?;
            let stale = {
                let mut stmt =
                    tx.prepare("SELECT path FROM files WHERE path NOT IN (SELECT path FROM seen)")?;
                let mut rows = stmt.query([])?;
                let mut stale = Vec::new();
                while let Some(row) = rows.next()? {
                    let key: &str = row.get_ref(0)?.as_str()?;
                    if kind.passes(
                        Path::new(key)
                            .extension()
                            .and_then(|s| s.to_str())
                            .unwrap_or_default(),
                    ) {
                        stale.push(key.to_owned());
                    }
                }
                stale
            };
            for key in stale {
                tx.prepare_cached("DELETE FROM files WHERE path = ?")?
                    .execute([key])?;
            }
            tx.commit()?;
        }
        self.reconciled = Some(kind);
        Ok(())
    }

    pub(super) fn vectors(
        &mut self,
        path: &Path,
        encode: impl FnOnce(File) -> Result<Vec<f32>>,
    ) -> Result<Entry> {
        Ok(self
            .checkpoint(path, true, encode)?
            .expect("search requests the vectors on a cache hit"))
    }

    /// A background cache hit marks the row seen without reading its vector blob.
    pub(super) fn checkpoint(
        &mut self,
        path: &Path,
        read_cached: bool,
        encode: impl FnOnce(File) -> Result<Vec<f32>>,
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
        };
        if !read_cached && self.db.prepare_cached(
            "INSERT OR IGNORE INTO seen SELECT path FROM files WHERE path=? AND size=? AND mtime=?"
        )?.execute(params![key, size, stamp])? != 0 {
            return Ok(None);
        }
        let own = if read_cached {
            lookup(&self.db, key, size, stamp)?
        } else {
            None
        };
        let vectors = if let Some(bytes) = own {
            decode(&bytes)?
        } else if let Some(bytes) = self.related.find(path, size, stamp)? {
            let vectors = decode(&bytes)?;
            self.store(key, size, stamp, &bytes)?;
            vectors
        } else {
            let (file, opened) = open_regular(path)?.context("File is no longer readable")?;
            let vectors = encode(file)?;
            let after = fs::symlink_metadata(path)?;
            ensure!(
                after.is_file()
                    && opened.len() == meta.len()
                    && after.len() == meta.len()
                    && self::stamp(&after)? == stamp
                    && self::stamp(&opened)? == stamp,
                "File changed during indexing"
            );
            let bytes: Vec<u8> = vectors
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect();
            self.store(key, size, stamp, &bytes)?;
            vectors
        };
        self.db
            .prepare_cached("INSERT OR IGNORE INTO seen VALUES(?)")?
            .execute([key])?;
        Ok(Some(Entry { hit, vectors }))
    }
    fn store(&self, key: &str, size: i64, stamp: i64, bytes: &[u8]) -> Result<()> {
        self.db
            .prepare_cached("INSERT OR REPLACE INTO files VALUES(?,?,?,?)")?
            .execute(params![key, size, stamp, bytes])?;
        Ok(())
    }
}

pub(super) fn library_entries(store: &Path, root: &Path, scope: &Path) -> Result<Vec<Entry>> {
    let path = index_path(store, root);
    if !path.try_exists()? {
        return Ok(Vec::new());
    }
    let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    // The first reader may arrive between SQLite creating the file and committing its schema.
    if !db.table_exists(None, "files")? {
        return Ok(Vec::new());
    }
    read_entries(&db, root, scope)
}

fn read_entries(db: &Connection, root: &Path, scope: &Path) -> Result<Vec<Entry>> {
    let relative = scope
        .strip_prefix(root)?
        .to_str()
        .context("Invalid search scope")?;
    let mut stmt;
    let mut rows = if relative.is_empty() {
        stmt = db.prepare("SELECT path, vectors, size, mtime FROM files ORDER BY path")?;
        stmt.query([])?
    } else {
        // Paths are SQLite BINARY text keys. Bound the primary-key scan to descendants,
        // including literal wildcard characters and excluding siblings with the same prefix.
        let separator = std::path::MAIN_SEPARATOR;
        let after = char::from_u32(u32::from(separator) + 1).expect("path separator is ASCII");
        stmt = db.prepare("SELECT path, vectors, size, mtime FROM files WHERE path >= ? AND path < ? ORDER BY path")?;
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
        entries.push(Entry {
            hit: Hit {
                path,
                size: u64::try_from(row.get::<_, i64>(2)?)?,
                modified: row.get(3)?,
            },
            vectors: decode(&row.get::<_, Vec<u8>>(1)?)?,
        });
    }
    Ok(entries)
}

fn lookup(db: &Connection, key: &str, size: i64, stamp: i64) -> Result<Option<Vec<u8>>> {
    Ok(db
        .prepare_cached("SELECT vectors FROM files WHERE path=? AND size=? AND mtime=?")?
        .query_row(params![key, size, stamp], |row| row.get(0))
        .optional()?)
}

fn decode(bytes: &[u8]) -> Result<Vec<f32>> {
    ensure!(
        !bytes.is_empty() && bytes.len().is_multiple_of(WIDTH * 4),
        "Damaged search index"
    );
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect())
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
    fn pre_epoch_file_times_keep_their_order_and_reuse_cached_vectors() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("archive");
        fs::create_dir(&root).unwrap();
        let path = root.join("letter.md");
        let file = File::create(&path).unwrap();
        file.set_modified(UNIX_EPOCH - std::time::Duration::from_secs(10))
            .unwrap();
        let mut index = Index::open(tmp.path(), &root).unwrap();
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
            Index::open(&store, from)
                .unwrap()
                .vectors(&file, |_| Ok(vec![0.1; WIDTH]))
                .unwrap();
            let mut next = Index::open(&store, to).unwrap();
            let reused = next
                .vectors(&file, |_| panic!("unchanged overlapping file reencoded"))
                .unwrap();
            assert_eq!(reused.vectors, vec![0.1; WIDTH]);
            fs::write(
                &file,
                format!("new text {n} with a different length {}", "x".repeat(n)),
            )
            .unwrap();
            assert_eq!(
                next.vectors(&file, |_| Ok(vec![0.2; WIDTH]))
                    .unwrap()
                    .vectors,
                vec![0.2; WIDTH]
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
        let mut index = Index::open(&store, &root).unwrap();
        for path in [&first, &second] {
            index.vectors(path, |_| Ok(vec![0.25; WIDTH])).unwrap();
        }
        index.reconcile(KindFilter::All).unwrap();
        drop(index);
        fs::remove_file(&first).unwrap();
        let mut index = Index::open(&store, &root).unwrap();
        index.vectors(&second, |_| panic!("cached")).unwrap();
        index.reconcile(KindFilter::All).unwrap();
        drop(index);
        fs::remove_dir_all(&root).unwrap();
        let entries = Index::open(&store, &root).unwrap().cached().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].hit.path, second);
        assert_eq!(entries[0].vectors, vec![0.25; WIDTH]);
    }
    #[test]
    fn a_completed_text_search_prunes_removed_text_and_keeps_unvisited_images() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("source");
        fs::create_dir(&root).unwrap();
        let store = tmp.path().join("indexes");
        let picture = root.join("sea.png");
        let text = root.join("sea.md");
        let mut index = Index::open(&store, &root).unwrap();
        for file in [&picture, &text] {
            fs::write(file, "waves").unwrap();
            index.vectors(file, |_| Ok(vec![0.5; WIDTH])).unwrap();
        }
        drop(index);
        fs::remove_file(text).unwrap();
        let mut index = Index::open(&store, &root).unwrap();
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
        let mut index = Index::open(&store, &root).unwrap();
        let first = vec![0.25; WIDTH];
        assert_eq!(
            index.vectors(&path, |_| Ok(first.clone())).unwrap().vectors,
            first
        );
        drop(index);
        let mut index = Index::open(&store, &root).unwrap();
        assert_eq!(
            index
                .vectors(&path, |_| panic!("unchanged source was encoded"))
                .unwrap()
                .vectors,
            first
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
            vec![0.75; WIDTH]
        );
        let list = catalog(&store).unwrap();
        assert_eq!(list.len(), 1);
        delete_index(&list[0].path).unwrap_err();
        drop(index);
        delete_index(&list[0].path).unwrap();
        assert!(path.exists());
        assert!(catalog(&store).unwrap().is_empty());
    }
}

#[cfg(test)]
mod library_tests {
    use super::*;

    #[test]
    fn searching_a_prepared_subfolder_uses_only_its_local_vectors() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let scope = root.join("art");
        let store = tmp.path().join("store");
        for dir in [&scope, &root.join("artwork")] {
            fs::create_dir_all(dir).unwrap();
            let path = dir.join("sea.md");
            fs::write(&path, "ocean").unwrap();
            Index::open(&store, &root)
                .unwrap()
                .vectors(&path, |_| Ok(vec![0.25; WIDTH]))
                .unwrap();
        }
        fs::remove_dir_all(&root).unwrap();
        let entries = library_entries(&store, &root, &scope).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].hit.path, scope.join("sea.md"));
    }
}
