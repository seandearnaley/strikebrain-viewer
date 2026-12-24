use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::UNIX_EPOCH;

use anyhow::Result;
use explorer::KindFilter;
use half::f16;

use super::Entry;
use super::index::{self, index_path};
use super::pack::ModelProfile;
use super::results::{Hit, SegmentSpan};
use super::slab::{CentroidItem, VectorSlab};

#[cfg(test)]
mod orders;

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
        let holds_commits = |wal: &FileStamp| wal.len > 0;
        Self {
            db: FileStamp::of(db_path),
            wal: FileStamp::of(&wal_path).filter(holds_commits),
        }
    }
}

fn canonical_or_as_given(path: &Path) -> PathBuf {
    explorer::canonical(path).unwrap_or_else(|_| path.to_path_buf())
}

fn database(store: &Path, profile: ModelProfile, root: &Path) -> PathBuf {
    index_path(&canonical_or_as_given(store), profile, root)
}

type SharedSlab = Arc<RwLock<VectorSlab>>;

struct CachedSlab {
    profile: ModelProfile,
    root: PathBuf,
    stamp: DbStamp,
    slab: SharedSlab,
    approx_bytes: usize,
    last_used: u64,
}

#[derive(Clone)]
enum Change {
    Committed(Vec<Entry>),
    Pruned(Vec<PathBuf>),
}

impl Change {
    fn apply(self, slab: &mut VectorSlab) {
        match self {
            Self::Committed(entries) => {
                for entry in entries {
                    slab.upsert(entry);
                }
            }
            Self::Pruned(paths) => {
                slab.remove_paths(&paths);
            }
        }
    }
}

#[derive(Clone)]
enum Event {
    Changed { change: Change, after: DbStamp },
    KeptVectors { before: DbStamp, after: DbStamp },
    PassBegan { at: DbStamp },
}

#[derive(Default)]
struct ReadsUnderWay {
    count: usize,
    events: Vec<Event>,
}

struct IndexRead {
    db: PathBuf,
    profile: ModelProfile,
    root: PathBuf,
    stamp_before: DbStamp,
    events_before: usize,
}

enum Lookup {
    Current(SharedSlab),
    MustRead(IndexRead),
}

#[derive(Default)]
struct CacheInner {
    entries: HashMap<PathBuf, CachedSlab>,
    reads: HashMap<PathBuf, ReadsUnderWay>,
    open_folders: HashSet<PathBuf>,
    tick: u64,
}

impl CacheInner {
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn look_up(
        &mut self,
        db: PathBuf,
        profile: ModelProfile,
        root: &Path,
        stamp: DbStamp,
    ) -> Lookup {
        self.forget_unless_at(&db, stamp);
        let tick = self.next_tick();
        if let Some(cached) = self.entries.get_mut(&db) {
            cached.last_used = tick;
            return Lookup::Current(Arc::clone(&cached.slab));
        }
        let reads = self.reads.entry(db.clone()).or_default();
        reads.count += 1;
        Lookup::MustRead(IndexRead {
            events_before: reads.events.len(),
            db,
            profile,
            root: root.to_owned(),
            stamp_before: stamp,
        })
    }

    fn finish_read(&mut self, read: IndexRead, slab: Result<VectorSlab>) -> Result<SharedSlab> {
        let events = self.events_during(&read);
        let mut slab = slab?;
        let mut stamp = Some(read.stamp_before);
        for event in events {
            match event {
                Event::Changed { change, after } => {
                    change.apply(&mut slab);
                    stamp = stamp.map(|_| after);
                }
                Event::KeptVectors { before, after } if stamp == Some(before) => {
                    stamp = Some(after);
                }
                Event::KeptVectors { .. } => {}
                Event::PassBegan { at } => stamp = stamp.filter(|now| *now == at),
            }
        }
        let approx_bytes = slab.approx_bytes();
        let slab = Arc::new(RwLock::new(slab));
        if let Some(stamp) = stamp {
            let cached = CachedSlab {
                profile: read.profile,
                root: read.root,
                stamp,
                slab: Arc::clone(&slab),
                approx_bytes,
                last_used: self.next_tick(),
            };
            self.entries.insert(read.db.clone(), cached);
            self.make_room_for(&read.db, read.profile);
        }
        Ok(slab)
    }

    fn events_during(&mut self, read: &IndexRead) -> Vec<Event> {
        let reads = self.reads.get_mut(&read.db);
        let reads = reads.expect("a read is counted until it finishes");
        let events = reads.events[read.events_before..].to_vec();
        reads.count -= 1;
        if reads.count == 0 {
            self.reads.remove(&read.db);
        }
        events
    }

    fn tell_reads(&mut self, db: &Path, event: impl FnOnce() -> Event) {
        if let Some(reads) = self.reads.get_mut(db) {
            reads.events.push(event());
        }
    }

    fn begin_change(&mut self, db: &Path, change: &Change, after: DbStamp) -> Option<SharedSlab> {
        self.tell_reads(db, || Event::Changed {
            change: change.clone(),
            after,
        });
        self.entries.get(db).map(|cached| Arc::clone(&cached.slab))
    }

    fn end_change(&mut self, db: &Path, slab: &SharedSlab, approx_bytes: usize, after: DbStamp) {
        let last_used = self.next_tick();
        if let Some(cached) = self.entries.get_mut(db)
            && Arc::ptr_eq(&cached.slab, slab)
        {
            cached.approx_bytes = approx_bytes;
            cached.stamp = after;
            cached.last_used = last_used;
        }
    }

    fn kept_vectors(&mut self, db: &Path, before: DbStamp, after: DbStamp) {
        self.tell_reads(db, || Event::KeptVectors { before, after });
        if let Some(cached) = self.entries.get_mut(db)
            && cached.stamp == before
        {
            cached.stamp = after;
        }
    }

    fn pass_began(&mut self, db: &Path, at: DbStamp) {
        self.tell_reads(db, || Event::PassBegan { at });
        self.forget_unless_at(db, at);
    }

    fn forget_unless_at(&mut self, db: &Path, stamp: DbStamp) {
        self.entries
            .retain(|path, cached| path != db || cached.stamp == stamp);
    }

    fn make_room_for(&mut self, newest: &Path, profile: ModelProfile) {
        loop {
            let bytes: usize = self.entries.values().map(|c| c.approx_bytes).sum();
            if self.entries.len() <= MAX_CACHED_ROOTS && bytes <= MAX_CACHE_BYTES {
                return;
            }
            let in_use = |cached: &CachedSlab| {
                cached.profile == profile && self.open_folders.contains(&cached.root)
            };
            let oldest_unused = self
                .entries
                .iter()
                .filter(|(db, cached)| *db != newest && !in_use(cached))
                .min_by_key(|(_, cached)| cached.last_used)
                .map(|(db, _)| db.clone());
            let Some(oldest_unused) = oldest_unused else {
                return;
            };
            self.entries.remove(&oldest_unused);
        }
    }
}

static CACHE: LazyLock<Mutex<CacheInner>> = LazyLock::new(|| Mutex::new(CacheInner::default()));

fn cache() -> MutexGuard<'static, CacheInner> {
    CACHE.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn get_or_load(store: &Path, profile: ModelProfile, root: &Path) -> Result<SharedSlab> {
    let db = database(store, profile, root);
    let stamp = DbStamp::of(&db);
    let looked_up = cache().look_up(db, profile, root, stamp);
    match looked_up {
        Lookup::Current(slab) => Ok(slab),
        Lookup::MustRead(read) => {
            let entries = index::library_entries(store, profile, root, root);
            let slab = entries.map(VectorSlab::from_entries);
            cache().finish_read(read, slab)
        }
    }
}

pub(crate) fn record_commits(store: &Path, profile: ModelProfile, root: &Path, entries: &[Entry]) {
    let change = Change::Committed(entries.to_vec());
    record(&database(store, profile, root), change);
}

pub(crate) fn record_pruned(store: &Path, profile: ModelProfile, root: &Path, removed: &[PathBuf]) {
    let change = Change::Pruned(removed.to_vec());
    record(&database(store, profile, root), change);
}

fn record(db: &Path, change: Change) {
    let after = DbStamp::of(db);
    let Some(slab) = cache().begin_change(db, &change, after) else {
        return;
    };
    let approx_bytes = {
        let mut slab = slab.write().unwrap_or_else(PoisonError::into_inner);
        change.apply(&mut slab);
        slab.approx_bytes()
    };
    cache().end_change(db, &slab, approx_bytes, after);
}

pub(crate) fn record_pass_began(store: &Path, profile: ModelProfile, root: &Path) {
    let db = database(store, profile, root);
    let at = DbStamp::of(&db);
    cache().pass_began(&db, at);
}

/// A write that changes no vector. It begins once nobody else can store one:
/// the slab may lack what another stored before that.
pub(crate) struct KeepingVectors {
    db: PathBuf,
    before: DbStamp,
}

impl KeepingVectors {
    pub(crate) fn begin(index: &Path) -> Self {
        let db = canonical_or_as_given(index);
        let before = DbStamp::of(&db);
        Self { db, before }
    }

    pub(crate) fn end(self) {
        let after = DbStamp::of(&self.db);
        cache().kept_vectors(&self.db, self.before, after);
    }
}

pub(crate) fn invalidate_db_path(sqlite_path: &Path) {
    let db = canonical_or_as_given(sqlite_path);
    cache().entries.remove(&db);
}

pub(crate) fn keep_slabs_of_open_folders<'a>(folders: impl Iterator<Item = &'a PathBuf>) {
    cache().open_folders = folders.cloned().collect();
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
            KindFilter::All.into(),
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

/// Playback timestamp or normalized document scroll position for Live Companion queries.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum MomentQuery {
    TimeMs(u64),
    Fraction(f32),
}

/// Ranks nearest neighbors in resident slabs for the active segment of `target`.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "segment index selection over bounded per-file window counts"
)]
pub(crate) fn related_hits_for_moment(
    store: &Path,
    profile: ModelProfile,
    roots: &[PathBuf],
    target: &Path,
    moment: MomentQuery,
    min_score: f32,
    limit: usize,
) -> Result<Option<(Vec<Hit>, Option<String>)>> {
    use super::backend::WIDTH;
    use half::slice::HalfFloatSliceExt as _;

    if limit == 0 || roots.is_empty() {
        return Ok(None);
    }
    let Some((vectors, spans)) = file_segments(store, profile, roots, target)? else {
        return Ok(None);
    };
    let seg_count = vectors.len() / WIDTH;
    if seg_count <= 1 {
        return Ok(None);
    }

    let (seg_idx, label) = match moment {
        MomentQuery::TimeMs(ms) if spans.len() == seg_count => {
            let best_idx = spans
                .iter()
                .enumerate()
                .min_by_key(|(_, span)| {
                    if ms < span.start_ms {
                        span.start_ms - ms
                    } else {
                        ms.saturating_sub(span.end_ms)
                    }
                })
                .map_or(0, |(idx, _)| idx);
            let lbl = crate::audio::format_duration_ms(spans[best_idx].start_ms, false);
            (best_idx, Some(lbl))
        }
        MomentQuery::TimeMs(_) => (0, None),
        MomentQuery::Fraction(frac) => {
            let clamped = frac.clamp(0.0, 1.0);
            let idx = ((clamped * seg_count as f32).floor() as usize).min(seg_count - 1);
            (idx, Some(format!("§ {}/{seg_count}", idx + 1)))
        }
    };

    let mut query_vec = vec![0.0_f32; WIDTH];
    vectors[seg_idx * WIDTH..(seg_idx + 1) * WIDTH].convert_to_f32_slice(&mut query_vec);

    let exclude = [target.to_path_buf()];
    let mut combined: Vec<Hit> = Vec::new();
    for root in roots {
        let slab = get_or_load(store, profile, root)?;
        let guard = slab.read().unwrap_or_else(PoisonError::into_inner);
        combined.extend(guard.rank_similar_excluding(
            &query_vec,
            &exclude,
            KindFilter::All.into(),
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
    Ok(Some((combined, label)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::encoder::WIDTH;
    use crate::testing::{Indexed, along};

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

    #[test]
    fn a_file_committed_while_the_index_was_read_is_in_the_slab() {
        let fixture = Indexed::new(&[("a.txt", along(0, 1, 1.0))]);
        let (store, root) = (fixture.store.path(), fixture.root.as_path());
        let profile = ModelProfile::BalancedQ8;
        let db = database(store, profile, root);
        let stamp = DbStamp::of(&db);
        let Lookup::MustRead(read) = cache().look_up(db, profile, root, stamp) else {
            panic!("nothing is cached yet");
        };
        let read_before = index::library_entries(store, profile, root, root).unwrap();
        fixture.add(&[("b.txt", along(1, 2, 1.0))]);
        let mut committed = index::library_entries(store, profile, root, root).unwrap();
        committed.retain(|entry| entry.hit.path == root.join("b.txt"));
        record_commits(store, profile, root, &committed);
        let loaded = cache()
            .finish_read(read, Ok(VectorSlab::from_entries(read_before)))
            .unwrap();
        assert_eq!(loaded.read().unwrap().len(), 2);
        let next = get_or_load(store, profile, root).unwrap();
        assert_eq!(next.read().unwrap().len(), 2);
        assert!(Arc::ptr_eq(&loaded, &next), "read again for nothing");
    }

    #[test]
    fn an_index_is_read_again_only_once_its_vectors_have_changed() {
        let fixture = Indexed::new(&[("a.txt", along(0, 1, 1.0))]);
        let (store, root) = (fixture.store.path(), fixture.root.as_path());
        let profile = ModelProfile::BalancedQ8;
        let first = get_or_load(store, profile, root).unwrap();
        let assert_is_current = |after: &str| {
            let now = get_or_load(store, profile, root).unwrap();
            assert!(Arc::ptr_eq(&first, &now), "read again after {after}");
        };
        record_pruned(store, profile, root, &[]);
        crate::search::fts::query_root(store, profile, root, root, "a", KindFilter::All, 1)
            .unwrap();
        assert_is_current("a full-text query");

        let place = index::AtlasCoord {
            path: root.join("a.txt"),
            x: 0.5,
            y: 0.5,
        };
        index::write_atlas_coords(store, profile, root, root, &[place]).unwrap();
        assert_is_current("the Atlas kept its places");

        let long = root.join("long.txt");
        fs::write(&long, "long").unwrap();
        let mut index = index::Index::open(store, profile, root).unwrap();
        let policy = index::CheckPolicy::default();
        index
            .checkpoint(&long, crate::search::MediaKind::Text, policy, |file| {
                file.store_digest(b"the first passage", &along(1, 2, 1.0))?;
                assert_is_current("a passage of a long document");
                let vectors = along(1, 2, 1.0);
                Ok(crate::search::encoder::EncodedFile::vectors_only(vectors))
            })
            .unwrap();
        drop(index);
        let now = get_or_load(store, profile, root).unwrap();
        assert_eq!(now.read().unwrap().len(), 2);
    }

    #[test]
    fn an_atlas_kept_as_a_pass_breaks_off_does_not_hide_what_the_pass_stored() {
        let fixture = Indexed::new(&[("a.txt", along(0, 1, 1.0))]);
        let (store, root) = (fixture.store.path(), fixture.root.as_path());
        let profile = ModelProfile::BalancedQ8;
        assert_eq!(files_in(store, root), 1);
        let pass = rusqlite::Connection::open(database(store, profile, root)).unwrap();
        pass.execute_batch(
            "BEGIN IMMEDIATE;
             INSERT INTO files(path, size, mtime, media_kind, audio_vec, vectors)
             SELECT 'b.txt', size, mtime, media_kind, audio_vec, vectors FROM files;",
        )
        .unwrap();
        std::thread::scope(|threads| {
            let (saved, wait) = std::sync::mpsc::channel();
            threads.spawn(move || {
                let place = index::AtlasCoord {
                    path: root.join("a.txt"),
                    x: 0.5,
                    y: 0.5,
                };
                index::write_atlas_coords(store, profile, root, root, &[place]).unwrap();
                let _received = saved.send(());
            });
            let while_the_pass_writes = wait.recv_timeout(std::time::Duration::from_millis(100));
            while_the_pass_writes.unwrap_err();
            pass.execute_batch("COMMIT").unwrap();
        });
        assert_eq!(files_in(store, root), 2);
    }

    fn files_in(store: &Path, root: &Path) -> usize {
        let slab = get_or_load(store, ModelProfile::BalancedQ8, root).unwrap();
        let slab = slab.read().unwrap();
        slab.len()
    }

    #[gpui_kit::test]
    fn the_folders_the_app_has_open_are_the_ones_whose_slabs_stay(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let fixture = Indexed::new(&[("a.txt", along(0, 1, 1.0))]);
        fixture.open(cx, crate::FolderLayout::Gallery);
        assert!(cache().open_folders.contains(&fixture.root));
    }

    #[test]
    fn an_open_folders_slab_makes_no_room_for_others() {
        let mut cache = CacheInner::default();
        let folder = |n: usize| PathBuf::from(format!("/library/{n}"));
        cache.open_folders = (0..MAX_CACHED_ROOTS).map(folder).collect();
        let profile = ModelProfile::BalancedQ8;
        for n in 0..MAX_CACHED_ROOTS + 3 {
            let stamp = DbStamp::default();
            let Lookup::MustRead(read) = cache.look_up(folder(n), profile, &folder(n), stamp)
            else {
                panic!("nothing is cached of this folder");
            };
            cache.finish_read(read, Ok(VectorSlab::default())).unwrap();
        }
        let closed_and_last = folder(MAX_CACHED_ROOTS + 2);
        let mut kept: Vec<_> = cache.entries.into_keys().collect();
        kept.sort_by_key(|path| (path != &closed_and_last, path.clone()));
        let mut expected: Vec<_> = (0..MAX_CACHED_ROOTS).map(folder).collect();
        expected.sort();
        assert_eq!(kept[0], closed_and_last);
        assert_eq!(kept[1..], expected);
    }

    #[test]
    fn related_hits_for_moment_tracks_active_segment() {
        let mut seg0 = vec![0.0_f32; WIDTH];
        let mut seg1 = vec![0.0_f32; WIDTH];
        seg0[0] = 1.0;
        seg1[1] = 1.0;
        let mut combined = seg0.clone();
        combined.extend_from_slice(&seg1);

        let fixture = Indexed::new(&[("a_match.txt", seg0), ("b_match.txt", seg1)]);
        let multi = fixture.root.join("track.wav");
        fs::write(&multi, b"stub audio").unwrap();
        let mut db = index::Index::open(
            fixture.store.path(),
            ModelProfile::BalancedQ8,
            &fixture.root,
        )
        .unwrap();
        let spans = vec![
            SegmentSpan {
                start_ms: 0,
                end_ms: 25_000,
            },
            SegmentSpan {
                start_ms: 25_000,
                end_ms: 50_000,
            },
        ];
        db.checkpoint(
            &multi,
            crate::search::MediaKind::Audio,
            index::CheckPolicy::default(),
            |_| {
                Ok(crate::search::encoder::EncodedFile {
                    spans,
                    ..crate::search::encoder::EncodedFile::vectors_only(combined)
                })
            },
        )
        .unwrap();
        drop(db);

        let roots = vec![fixture.root.clone()];
        let (early_hits, early_label) = related_hits_for_moment(
            fixture.store.path(),
            ModelProfile::BalancedQ8,
            &roots,
            &multi,
            MomentQuery::TimeMs(5_000),
            0.4,
            4,
        )
        .unwrap()
        .unwrap();
        assert_eq!(early_label.as_deref(), Some("0:00"));
        assert_eq!(early_hits[0].path, fixture.root.join("a_match.txt"));

        let (late_hits, late_label) = related_hits_for_moment(
            fixture.store.path(),
            ModelProfile::BalancedQ8,
            &roots,
            &multi,
            MomentQuery::TimeMs(32_000),
            0.4,
            4,
        )
        .unwrap()
        .unwrap();
        assert_eq!(late_label.as_deref(), Some("0:25"));
        assert_eq!(late_hits[0].path, fixture.root.join("b_match.txt"));
    }
}
