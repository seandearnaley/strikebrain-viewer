use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, RwLock};
use std::time::UNIX_EPOCH;

use anyhow::Result;
use explorer::KindFilter;
use half::f16;

use super::Entry;
use super::index::{self, index_path};
use super::pack::ModelProfile;
use super::results::{Hit, SegmentSpan};
use super::slab::{CentroidItem, VectorSlab};

const MAX_CACHED_ROOTS: usize = 16;
const MAX_CACHE_BYTES: usize = 256 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct FileStamp {
    len: u64,
    mtime_ns: i64,
}

impl FileStamp {
    fn of(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| match t.duration_since(UNIX_EPOCH) {
                Ok(since) => i128::try_from(since.as_nanos()).ok(),
                Err(before) => i128::try_from(before.duration().as_nanos())
                    .ok()
                    .map(|n| -n),
            })
            .and_then(|n| i64::try_from(n).ok())
            .unwrap_or(0);
        Some(Self {
            len: meta.len(),
            mtime_ns,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct DbStamp {
    db: Option<FileStamp>,
    wal: Option<FileStamp>,
}

impl DbStamp {
    fn of(db_path: &Path) -> Self {
        let mut wal_os = db_path.as_os_str().to_os_string();
        wal_os.push("-wal");
        let wal_path = PathBuf::from(wal_os);
        Self {
            db: FileStamp::of(db_path),
            wal: FileStamp::of(&wal_path),
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct SlabKey {
    store: PathBuf,
    profile: ModelProfile,
    root: PathBuf,
}

impl SlabKey {
    fn new(store: &Path, profile: ModelProfile, root: &Path) -> Self {
        Self {
            store: canonical_key(store),
            profile,
            root: canonical_key(root),
        }
    }
}

fn canonical_key(path: &Path) -> PathBuf {
    explorer::canonical(path).unwrap_or_else(|_| path.to_path_buf())
}

struct CachedSlab {
    db_path: PathBuf,
    stamp: DbStamp,
    slab: Arc<RwLock<VectorSlab>>,
    approx_bytes: usize,
    last_used: u64,
}

#[derive(Default)]
struct CacheInner {
    entries: HashMap<SlabKey, CachedSlab>,
    tick: u64,
    total_bytes: usize,
}

impl CacheInner {
    fn touch(&mut self, key: &SlabKey) {
        self.tick = self.tick.wrapping_add(1);
        if let Some(entry) = self.entries.get_mut(key) {
            entry.last_used = self.tick;
        }
    }

    fn insert(
        &mut self,
        key: &SlabKey,
        db_path: PathBuf,
        stamp: DbStamp,
        slab: VectorSlab,
    ) -> Arc<RwLock<VectorSlab>> {
        self.tick = self.tick.wrapping_add(1);
        let approx_bytes = slab.approx_bytes();
        let arc = Arc::new(RwLock::new(slab));
        if let Some(prev) = self.entries.insert(
            key.clone(),
            CachedSlab {
                db_path,
                stamp,
                slab: Arc::clone(&arc),
                approx_bytes,
                last_used: self.tick,
            },
        ) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.approx_bytes);
        }
        self.total_bytes = self.total_bytes.saturating_add(approx_bytes);
        self.evict_if_needed(key);
        arc
    }

    fn evict_if_needed(&mut self, keep: &SlabKey) {
        while self.entries.len() > MAX_CACHED_ROOTS
            || (self.entries.len() > 1 && self.total_bytes > MAX_CACHE_BYTES)
        {
            let Some(victim) = self
                .entries
                .iter()
                .filter(|(k, _)| *k != keep)
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.approx_bytes);
            }
        }
    }
}

static CACHE: LazyLock<Mutex<CacheInner>> = LazyLock::new(|| Mutex::new(CacheInner::default()));

pub(crate) fn get_or_load(
    store: &Path,
    profile: ModelProfile,
    root: &Path,
) -> Result<Arc<RwLock<VectorSlab>>> {
    let key = SlabKey::new(store, profile, root);
    let db_path = index_path(store, profile, root);
    let stamp = DbStamp::of(&db_path);

    {
        let mut guard = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(cached) = guard.entries.get(&key)
            && cached.stamp == stamp
        {
            let slab = Arc::clone(&cached.slab);
            guard.touch(&key);
            return Ok(slab);
        }
    }

    let entries = index::library_entries(store, profile, root, root)?;
    let fresh_stamp = DbStamp::of(&db_path);
    let slab = VectorSlab::from_entries(entries);
    let mut guard = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    Ok(guard.insert(&key, db_path, fresh_stamp, slab))
}

pub(crate) fn record_commits(store: &Path, profile: ModelProfile, root: &Path, entries: &[Entry]) {
    if entries.is_empty() {
        return;
    }
    let key = SlabKey::new(store, profile, root);
    let db_path = index_path(store, profile, root);
    let slab_arc = {
        let guard = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        guard.entries.get(&key).map(|c| Arc::clone(&c.slab))
    };
    let Some(slab_arc) = slab_arc else {
        return;
    };
    let new_bytes = {
        let mut slab = slab_arc.write().unwrap_or_else(PoisonError::into_inner);
        for entry in entries {
            slab.upsert(entry.clone());
        }
        slab.approx_bytes()
    };
    let fresh_stamp = DbStamp::of(&db_path);
    let mut guard = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    let old_bytes = guard.entries.get_mut(&key).map(|cached| {
        let prev = cached.approx_bytes;
        cached.approx_bytes = new_bytes;
        cached.stamp = fresh_stamp;
        prev
    });
    if let Some(prev) = old_bytes {
        guard.total_bytes = guard
            .total_bytes
            .saturating_sub(prev)
            .saturating_add(new_bytes);
        guard.touch(&key);
    }
}

pub(crate) fn record_pruned(store: &Path, profile: ModelProfile, root: &Path, removed: &[PathBuf]) {
    let key = SlabKey::new(store, profile, root);
    let db_path = index_path(store, profile, root);
    let slab_arc = {
        let guard = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        guard.entries.get(&key).map(|c| Arc::clone(&c.slab))
    };
    let Some(slab_arc) = slab_arc else {
        return;
    };
    let new_bytes = {
        let mut slab = slab_arc.write().unwrap_or_else(PoisonError::into_inner);
        if !removed.is_empty() {
            slab.remove_paths(removed);
        }
        slab.approx_bytes()
    };
    let fresh_stamp = DbStamp::of(&db_path);
    let mut guard = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    let old_bytes = guard.entries.get_mut(&key).map(|cached| {
        let prev = cached.approx_bytes;
        cached.approx_bytes = new_bytes;
        cached.stamp = fresh_stamp;
        prev
    });
    if let Some(prev) = old_bytes {
        guard.total_bytes = guard
            .total_bytes
            .saturating_sub(prev)
            .saturating_add(new_bytes);
        guard.touch(&key);
    }
}

pub(crate) fn refresh_stamp(store: &Path, profile: ModelProfile, root: &Path) {
    let key = SlabKey::new(store, profile, root);
    let db_path = index_path(store, profile, root);
    let fresh_stamp = DbStamp::of(&db_path);
    let mut guard = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(cached) = guard.entries.get_mut(&key) {
        cached.stamp = fresh_stamp;
    }
}

pub(crate) fn invalidate_db_path(sqlite_path: &Path) {
    let target = canonical_key(sqlite_path);
    let mut guard = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    let doomed: Vec<SlabKey> = guard
        .entries
        .iter()
        .filter(|(_, v)| v.db_path == sqlite_path || canonical_key(&v.db_path) == target)
        .map(|(k, _)| k.clone())
        .collect();
    for key in doomed {
        if let Some(removed) = guard.entries.remove(&key) {
            guard.total_bytes = guard.total_bytes.saturating_sub(removed.approx_bytes);
        }
    }
}

pub(crate) fn centroids_for_scope(
    store: &Path,
    profile: ModelProfile,
    roots: &[PathBuf],
    scope: &Path,
) -> Result<Vec<CentroidItem>> {
    let mut items = Vec::new();
    for root in roots {
        if scope.starts_with(root) {
            let slab = get_or_load(store, profile, root)?;
            let guard = slab.read().unwrap_or_else(PoisonError::into_inner);
            items.extend(guard.centroid_items_in_scope(scope));
        } else if root.starts_with(scope) {
            let slab = get_or_load(store, profile, root)?;
            let guard = slab.read().unwrap_or_else(PoisonError::into_inner);
            items.extend(guard.centroid_items());
        }
    }
    items.sort_by(|a, b| a.path.cmp(&b.path));
    items.dedup_by(|a, b| a.path == b.path);
    Ok(items)
}

pub(crate) fn entries_for_scopes(
    store: &Path,
    profile: ModelProfile,
    scopes: &[(PathBuf, PathBuf)],
) -> Result<Vec<Entry>> {
    let mut out = Vec::new();
    for (root, sub_scope) in scopes {
        let slab = get_or_load(store, profile, root)?;
        let guard = slab.read().unwrap_or_else(PoisonError::into_inner);
        out.extend(guard.entries_in_scope(sub_scope));
    }
    Ok(out)
}

pub(crate) fn file_segments(
    store: &Path,
    profile: ModelProfile,
    roots: &[PathBuf],
    path: &Path,
) -> Result<Option<(Vec<f16>, Vec<SegmentSpan>)>> {
    let Some(root) = roots
        .iter()
        .filter(|r| path.starts_with(r))
        .max_by_key(|r| r.components().count())
    else {
        return Ok(None);
    };
    let Some(disk_stamp) = FileStamp::of(path) else {
        return Ok(None);
    };
    if !fs::metadata(path).is_ok_and(|m| m.is_file()) {
        return Ok(None);
    }
    let slab = get_or_load(store, profile, root)?;
    let guard = slab.read().unwrap_or_else(PoisonError::into_inner);
    let Some(seg) = guard.file_segments(path) else {
        return Ok(None);
    };
    if seg.size != disk_stamp.len || seg.modified != disk_stamp.mtime_ns {
        return Ok(None);
    }
    Ok(Some((seg.vectors, seg.spans)))
}

pub(crate) fn related_hits(
    store: &Path,
    profile: ModelProfile,
    roots: &[PathBuf],
    target: &Path,
    min_score: f32,
    limit: usize,
) -> Result<Vec<Hit>> {
    if limit == 0 || roots.is_empty() {
        return Ok(Vec::new());
    }
    let mut slabs = Vec::with_capacity(roots.len());
    let mut seed_vecs: Option<Vec<f32>> = None;
    for root in roots {
        let slab = get_or_load(store, profile, root)?;
        if seed_vecs.is_none() && target.starts_with(root) {
            let guard = slab.read().unwrap_or_else(PoisonError::into_inner);
            seed_vecs = guard.seed_vectors_for(target);
        }
        slabs.push(slab);
    }
    let Some(seed_vecs) = seed_vecs else {
        return Ok(Vec::new());
    };
    let exclude = [target.to_path_buf()];
    let mut combined: Vec<Hit> = Vec::new();
    for slab in &slabs {
        let guard = slab.read().unwrap_or_else(PoisonError::into_inner);
        combined.extend(guard.rank_similar_excluding(
            &seed_vecs,
            &exclude,
            KindFilter::All,
            min_score,
            limit,
        ));
    }
    combined.sort_by(|a, b| {
        b.provenance
            .score_pct
            .cmp(&a.provenance.score_pct)
            .then_with(|| a.path.cmp(&b.path))
    });
    combined.dedup_by(|a, b| a.path == b.path);
    combined.truncate(limit);
    Ok(combined)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::encoder::WIDTH;
    use crate::testing::Indexed;

    #[test]
    fn resident_slab_serves_commits_and_reloads_on_external_write() {
        let mut v_a = vec![0.0_f32; WIDTH];
        let mut v_b = vec![0.0_f32; WIDTH];
        v_a[0] = 1.0;
        v_b[0] = 0.96;
        v_b[1] = 0.28;
        let fixture = Indexed::new(&[("a.txt", v_a), ("b.txt", v_b)]);
        let root = &fixture.root;
        let store = fixture.store.path();
        let profile = ModelProfile::BalancedQ8;

        let first = get_or_load(store, profile, root).unwrap();
        assert_eq!(first.read().unwrap().len(), 2);

        let second = get_or_load(store, profile, root).unwrap();
        assert!(Arc::ptr_eq(&first, &second));

        let related = related_hits(
            store,
            profile,
            std::slice::from_ref(root),
            &root.join("a.txt"),
            0.4,
            8,
        )
        .unwrap();
        assert_eq!(related.len(), 1);
        assert_eq!(related[0].path, root.join("b.txt"));

        let mut v_c = vec![0.0_f32; WIDTH];
        v_c[1] = 1.0;
        fixture.add(&[("c.txt", v_c)]);
        let third = get_or_load(store, profile, root).unwrap();
        assert_eq!(third.read().unwrap().len(), 3);
    }
}
