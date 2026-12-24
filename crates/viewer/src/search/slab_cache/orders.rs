use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use half::f16;

use super::{CacheInner, Change, DbStamp, FileStamp, IndexRead, Lookup, SharedSlab};
use crate::search::encoder::WIDTH;
use crate::search::pack::ModelProfile;
use crate::search::results::{Hit, MatchProvenance, MediaKind};
use crate::search::slab::VectorSlab;
use crate::search::{Entry, index};

const DB: &str = "/store/library.sqlite";
const PROFILE: ModelProfile = ModelProfile::BalancedQ8;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Write {
    Commit(&'static str, usize),
    Remove(&'static str),
    CommitWithoutVectors,
    BeginRecord,
    ApplyRecord,
    EndRecord,
    RecordNoVectors,
    PassBegins,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    Writer(Write),
    TakesStamp(usize),
    LooksUp(usize),
    ReadsIndex(usize),
    Finishes(usize),
}

const A_COMMIT_RECORDED: [Write; 3] = [Write::Commit("b", 2), Write::BeginRecord, Write::EndRecord];

const EVERY_COMMIT_RECORDED: [Write; 10] = [
    Write::Commit("a", 2),
    Write::BeginRecord,
    Write::ApplyRecord,
    Write::EndRecord,
    Write::Remove("a"),
    Write::BeginRecord,
    Write::ApplyRecord,
    Write::EndRecord,
    Write::CommitWithoutVectors,
    Write::RecordNoVectors,
];

const A_PAUSE_BEFORE_A_COMMIT_IS_RECORDED: [Write; 6] = [
    Write::Commit("a", 2),
    Write::PassBegins,
    Write::Commit("b", 3),
    Write::BeginRecord,
    Write::ApplyRecord,
    Write::EndRecord,
];

fn reader(who: usize) -> Vec<Step> {
    vec![
        Step::TakesStamp(who),
        Step::LooksUp(who),
        Step::ReadsIndex(who),
        Step::Finishes(who),
    ]
}

fn writer(writes: &[Write]) -> Vec<Step> {
    writes.iter().copied().map(Step::Writer).collect()
}

fn vectors(axis: usize) -> Vec<f16> {
    let mut vector = vec![0.0; WIDTH];
    vector[axis] = 1.0;
    index::f32_to_f16(&vector)
}

fn entry(name: &str, axis: usize) -> Entry {
    Entry {
        hit: Hit {
            path: PathBuf::from(name),
            kind: MediaKind::Text,
            size: 1,
            modified: 1,
            provenance: MatchProvenance::default(),
            snippet: None,
            span: None,
        },
        vectors: vectors(axis),
        spans: Vec::new(),
    }
}

struct Reader {
    stamp: DbStamp,
    read: Option<IndexRead>,
    slab: Option<VectorSlab>,
}

struct World {
    cache: CacheInner,
    files: BTreeMap<&'static str, usize>,
    commits: u64,
    unrecorded: Option<Change>,
    changing: Option<(SharedSlab, u64)>,
    readers: [Reader; 2],
}

impl World {
    fn new() -> Self {
        Self {
            cache: CacheInner::default(),
            files: BTreeMap::from([("a", 1)]),
            commits: 1,
            unrecorded: None,
            changing: None,
            readers: [(); 2].map(|()| Reader {
                stamp: DbStamp::default(),
                read: None,
                slab: None,
            }),
        }
    }

    fn stamp_after(commits: u64) -> DbStamp {
        let file = FileStamp {
            len: commits,
            mtime_ns: 0,
        };
        DbStamp {
            db: Some(file),
            wal: None,
        }
    }

    fn stamp(&self) -> DbStamp {
        Self::stamp_after(self.commits)
    }

    fn take(&mut self, step: Step) {
        let now = self.stamp();
        let db = Path::new(DB);
        match step {
            Step::Writer(write) => self.write(write),
            Step::TakesStamp(who) => self.readers[who].stamp = now,
            Step::LooksUp(who) => {
                let stamp = self.readers[who].stamp;
                let found =
                    self.cache
                        .look_up(db.to_owned(), PROFILE, Path::new("/library"), stamp);
                if let Lookup::MustRead(read) = found {
                    self.readers[who].read = Some(read);
                }
            }
            Step::ReadsIndex(who) => {
                let entries = self.files.iter().map(|(name, axis)| entry(name, *axis));
                self.readers[who].slab = Some(VectorSlab::from_entries(entries));
            }
            Step::Finishes(who) => {
                let slab = self.readers[who].slab.take().unwrap();
                if let Some(read) = self.readers[who].read.take() {
                    self.cache.finish_read(read, Ok(slab)).unwrap();
                }
            }
        }
    }

    fn write(&mut self, write: Write) {
        let db = Path::new(DB);
        match write {
            Write::Commit(name, axis) => {
                self.commits += 1;
                self.files.insert(name, axis);
                self.unrecorded = Some(Change::Committed(vec![entry(name, axis)]));
            }
            Write::Remove(name) => {
                self.commits += 1;
                self.files.remove(name);
                self.unrecorded = Some(Change::Pruned(vec![PathBuf::from(name)]));
            }
            Write::CommitWithoutVectors => self.commits += 1,
            Write::BeginRecord => {
                let change = self.unrecorded.as_ref().unwrap();
                let after = Self::stamp_after(self.commits);
                let slab = self.cache.begin_change(db, change, after);
                self.changing = slab.map(|slab| (slab, self.commits));
            }
            Write::ApplyRecord => self.apply_record(),
            Write::EndRecord => {
                self.apply_record();
                if let Some((slab, commits)) = self.changing.take() {
                    let after = Self::stamp_after(commits);
                    self.cache.end_change(db, &slab, 0, after);
                }
            }
            Write::RecordNoVectors => {
                let before = Self::stamp_after(self.commits - 1);
                self.cache.kept_vectors(db, before, self.stamp());
            }
            Write::PassBegins => {
                self.unrecorded = None;
                self.cache.pass_began(db, self.stamp());
            }
        }
    }

    fn apply_record(&mut self) {
        if let Some(change) = self.unrecorded.take()
            && let Some((slab, _)) = &self.changing
        {
            change.apply(&mut slab.write().unwrap());
        }
    }

    fn current(&self) -> Option<SharedSlab> {
        let cached = self.cache.entries.get(Path::new(DB))?;
        (cached.stamp == self.stamp()).then(|| Arc::clone(&cached.slab))
    }

    fn check(&self, order: &[Step]) {
        let Some(slab) = self.current() else {
            return;
        };
        let slab = slab.read().unwrap();
        let held: BTreeMap<PathBuf, Vec<f16>> = slab
            .entries_in_scope(Path::new(""))
            .into_iter()
            .map(|entry| (entry.hit.path, entry.vectors))
            .collect();
        let stored: BTreeMap<PathBuf, Vec<f16>> = self
            .files
            .iter()
            .map(|(name, axis)| (PathBuf::from(name), vectors(*axis)))
            .collect();
        assert!(
            held == stored,
            "a slab marked current is not, after {order:?}"
        );
    }
}

fn in_every_order(actors: &[Vec<Step>], mut finished: impl FnMut(&World, &[Step])) -> usize {
    let mut choices: Vec<(usize, usize)> = Vec::new();
    let mut orders = 0;
    loop {
        let mut world = World::new();
        let mut waiting: Vec<_> = actors.iter().map(|steps| steps.iter()).collect();
        let mut order = Vec::new();
        loop {
            waiting.retain(|steps| steps.len() > 0);
            if waiting.is_empty() {
                break;
            }
            if order.len() == choices.len() {
                choices.push((0, waiting.len()));
            }
            let step = *waiting[choices[order.len()].0].next().unwrap();
            order.push(step);
            world.take(step);
            world.check(&order);
        }
        finished(&world, &order);
        orders += 1;
        while choices.pop_if(|(at, of)| *at + 1 == *of).is_some() {}
        let Some((at, _)) = choices.last_mut() else {
            return orders;
        };
        *at += 1;
    }
}

fn looked_up_as_soon_as_stamped(order: &[Step]) -> bool {
    order
        .array_windows()
        .any(|pair| *pair == [Step::TakesStamp(0), Step::LooksUp(0)])
}

#[test]
fn a_slab_marked_current_holds_what_is_stored_whenever_it_was_read() {
    let mut kept = 0;
    let actors = [writer(&EVERY_COMMIT_RECORDED), reader(0)];
    let orders = in_every_order(&actors, |world, order| {
        if looked_up_as_soon_as_stamped(order) {
            assert!(world.current().is_some(), "read for nothing: {order:?}");
            kept += 1;
        }
    });
    assert_eq!((orders, kept), (1_001, 286));
}

#[test]
fn a_commit_a_paused_pass_never_recorded_is_not_lost_to_the_next_pass() {
    let actors = [writer(&A_PAUSE_BEFORE_A_COMMIT_IS_RECORDED), reader(0)];
    assert_eq!(in_every_order(&actors, |_, _| {}), 210);
}

#[test]
fn two_reads_at_once_each_hear_of_what_was_committed_meanwhile() {
    let actors = [writer(&A_COMMIT_RECORDED), reader(0), reader(1)];
    assert_eq!(in_every_order(&actors, |_, _| {}), 11_550);
}
