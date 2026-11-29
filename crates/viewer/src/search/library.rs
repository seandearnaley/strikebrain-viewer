//! Maintain the local index from the explorer's authoritative listing. A reader
//! starts with a SQLite snapshot and receives newly committed entries as it runs.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use super::Journal;
use anyhow::{Result, ensure};
use explorer::{KindFilter, Tree};
use serde_json::json;

use super::{Entry, Inventory, Query, Ranking, Results, encoder::Encoder, index, pack};

pub(crate) struct Progress {
    pub encoding: bool,
    pub counts: Results,
    pub changes: Vec<Entry>,
}

pub(crate) fn build(
    store: &Path,
    tree: &Tree,
    root: &Path,
    cancel: &AtomicBool,
    listening: &AtomicBool,
    mut publish: impl FnMut(Progress),
) -> Result<()> {
    Journal::run(store, "background_index", Some(root), cancel, |log| {
        let top = tree
            .find_abs(root)
            .ok_or_else(|| anyhow::anyhow!("Folder is no longer in the library"))?;
        let _lease = pack::lease(store)?;
        ensure!(pack::installed(store), "Search model has been removed");
        let mut db = index::Index::open(store, root)?;
        let mut encoder = None;
        let mut inventory = Inventory::for_source(tree, top, store, log, cancel)?;
        let mut changes = Vec::new();
        let mut last = Instant::now();
        let query = Query::default();
        let mut counts = inventory.results(&query);
        counts.complete = false;
        publish(Progress {
            encoding: false,
            counts,
            changes: Vec::new(),
        });
        while let Some((id, picture)) = inventory.next(KindFilter::All) {
            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
            let path = tree.abs_path(id);
            let relative = path.strip_prefix(root)?;
            let outcome = log.processing(relative, || {
                db.checkpoint(&path, picture, false, |file| {
                    let model =
                        encoder.get_or_insert_with(|| Encoder::load(&store.join(pack::REVISION)));
                    match model {
                        Ok(model) => {
                            model.file(file, picture, cancel, relative, log, |done, total| {
                                if total == 0 || last.elapsed() >= Duration::from_millis(100) {
                                    publish(Progress {
                                        counts: inventory.processing(
                                            &query,
                                            tree.name(id),
                                            done,
                                            total,
                                        ),
                                        changes: std::mem::take(&mut changes),
                                        encoding: true,
                                    });
                                    last = Instant::now();
                                }
                            })
                        }
                        Err(error) => Err(anyhow::anyhow!("{error:#}")),
                    }
                })
            })?;
            if encoder.as_ref().is_some_and(Result::is_err) {
                return Err(encoder
                    .take()
                    .and_then(Result::err)
                    .expect("model load failed"));
            }
            if let Some(Some(entry)) =
                inventory.record_file(picture, outcome, || tree.path_from(top, id))?
                && listening.load(Ordering::Relaxed)
            {
                changes.push(entry);
            }
            if last.elapsed() >= Duration::from_millis(100) {
                let mut counts = inventory.results(&query);
                counts.complete = false;
                publish(Progress {
                    encoding: encoder.is_some(),
                    counts,
                    changes: std::mem::take(&mut changes),
                });
                last = Instant::now();
            }
        }
        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
        std::fs::read_dir(root)?;
        if !inventory.unreadable {
            db.reconcile(KindFilter::All)?;
        }
        let counts = inventory.results(&query);
        log.event("index_summary",json!({"indexed":counts.indexed,"skipped":counts.failed,"total":counts.total,"unreadable_directories":inventory.unreadable}))?;
        publish(Progress {
            encoding: encoder.is_some(),
            counts,
            changes,
        });
        Ok(())
    })
}

pub(crate) enum Read {
    Query(Query),
    Committed(Vec<Entry>),
    Reconciled,
}

struct Matches {
    entries: Vec<Entry>,
    positions: HashMap<PathBuf, usize>,
    images: usize,
}

impl Matches {
    fn from_disk(store: &Path, root: &Path, scope: &Path) -> Result<Self> {
        let entries = index::library_entries(store, root, scope)?;
        let positions = entries
            .iter()
            .enumerate()
            .map(|(i, e)| (e.hit.path.clone(), i))
            .collect();
        let images = entries.iter().filter(|e| e.hit.image).count();
        Ok(Self {
            entries,
            positions,
            images,
        })
    }

    fn include(&mut self, scope: &Path, delta: Vec<Entry>, ranking: &mut Ranking) -> bool {
        let mut replaced = false;
        for entry in delta
            .into_iter()
            .filter(|entry| entry.hit.path.starts_with(scope))
        {
            if let Some(&i) = self.positions.get(&entry.hit.path) {
                self.images = self.images - usize::from(self.entries[i].hit.image)
                    + usize::from(entry.hit.image);
                self.entries[i] = entry;
                replaced = true;
            } else {
                self.images += usize::from(entry.hit.image);
                let i = self.entries.len();
                self.positions.insert(entry.hit.path.clone(), i);
                ranking.add(i, &entry);
                self.entries.push(entry);
            }
        }
        replaced
    }
}

pub(crate) fn search(
    store: &Path,
    root: &Path,
    scope: &Path,
    query: Query,
    cancel: &AtomicBool,
    commands: &Receiver<Read>,
    mut publish: impl FnMut(Results),
) -> Result<()> {
    Journal::run(store, "search_index", Some(root), cancel, |log| {
        log.event("reading_index", json!({"scope":scope.to_string_lossy()}))?;
        let _lease = pack::lease(store)?;
        let mut encoder = Encoder::load(&store.join(pack::REVISION))?;
        let start = Instant::now();
        let mut ranking = Ranking::new(query, &mut encoder)?;
        let mut matches = Matches::from_disk(store, root, scope)?;
        ranking.rebuild(&matches.entries);
        log.event("ranked", json!({"entries":matches.entries.len(),"kind":format!("{:?}",ranking.query.kind),"ms":start.elapsed().as_millis()}))?;
        loop {
            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
            let indexed = match ranking.query.kind {
                KindFilter::All => matches.entries.len(),
                KindFilter::Images => matches.images,
                KindFilter::Text => matches.entries.len() - matches.images,
            };
            publish(Results {
                query: ranking.query.clone(),
                hits: ranking.hits(&matches.entries),
                total: indexed,
                indexed,
                complete: true,
                ..Results::default()
            });
            let Ok(first) = commands.recv() else {
                return Ok(());
            };
            let mut rebuild = false;
            let mut reload = false;
            let mut query = None;
            for command in std::iter::once(first).chain(commands.try_iter()) {
                match command {
                    Read::Query(next) => query = Some(next),
                    Read::Committed(delta) => {
                        rebuild |= matches.include(scope, delta, &mut ranking);
                    }
                    Read::Reconciled => reload = true,
                }
            }
            if reload {
                matches = Matches::from_disk(store, root, scope)?;
                rebuild = true;
            }
            if let Some(next) = query
                && next != ranking.query
            {
                let start = Instant::now();
                ranking.update(next, &mut encoder, &matches.entries)?;
                log.event("ranked",json!({"entries":matches.entries.len(),"kind":format!("{:?}",ranking.query.kind),"ms":start.elapsed().as_millis()}))?;
            } else if rebuild {
                ranking.rebuild(&matches.entries);
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::encoder::WIDTH;

    #[test]
    #[ignore = "requires an explicit benchmark store and source"]
    fn benchmark_background_index() {
        let root = explorer::canonical(Path::new(&std::env::var_os("EXPLORER_SCAN_ROOT").unwrap()))
            .unwrap();
        let store = PathBuf::from(std::env::var_os("STRIKEBRAIN_VIEWER_SEARCH_DIR").unwrap());
        let cancel = AtomicBool::new(false);
        let tree = explorer::scan(&root, explorer::ScanOptions::default(), &cancel).unwrap();
        let mut final_counts = None;
        let mut intra_file_updates = 0;
        let started = Instant::now();
        build(&store, &tree, &root, &cancel, &false.into(), |p| {
            intra_file_updates += usize::from(p.counts.active_file.is_some());
            if p.counts.complete {
                final_counts = Some(p.counts);
            }
        })
        .unwrap();
        let counts = final_counts.unwrap();
        let report = json!({"indexed":counts.indexed,"skipped":counts.failed,"total":counts.total,"seconds":started.elapsed().as_secs_f64(),"intra_file_updates":intra_file_updates});
        std::fs::write(
            std::env::var_os("STRIKEBRAIN_BENCH_RESULT").unwrap(),
            report.to_string(),
        )
        .unwrap();
    }

    #[test]
    fn warm_maintenance_uses_the_accepted_listing_and_ignores_its_own_store() {
        let tmp = tempfile::tempdir().unwrap();
        let root = explorer::canonical(tmp.path()).unwrap();
        let store = root.join("search-storage");
        std::fs::create_dir_all(store.join(pack::REVISION)).unwrap();
        std::fs::write(store.join("internal.txt"), "never search the index itself").unwrap();
        let kept = root.join("kept.md");
        let gone = root.join("gone.md");
        let mut db = index::Index::open(&store, &root).unwrap();
        for file in [&kept, &gone] {
            std::fs::write(file, "checked").unwrap();
            db.vectors(file, |_| Ok(vec![0.5; WIDTH])).unwrap();
        }
        drop(db);
        std::fs::remove_file(&gone).unwrap();
        let cancel = AtomicBool::new(false);
        let tree = explorer::scan(&root, explorer::ScanOptions::default(), &cancel).unwrap();
        // A second directory walk would try to encode this file with the empty test model.
        std::fs::write(root.join("after-listing.md"), "new").unwrap();
        let mut last = None;
        build(&store, &tree, &root, &cancel, &AtomicBool::new(true), |p| {
            assert!(
                p.changes.is_empty(),
                "warm files need no vector publication"
            );
            assert!(!p.encoding);
            last = Some(p.counts);
        })
        .unwrap();
        let report = last.unwrap();
        assert!(report.complete);
        assert_eq!((report.indexed, report.failed, report.total), (1, 0, 1));
        assert_eq!(
            index::library_entries(&store, &root, &root).unwrap()[0]
                .hit
                .path,
            kept
        );
        assert_eq!(
            index::library_entries(&store, &root, &root).unwrap().len(),
            1
        );
    }

    #[test]
    fn cancellation_preserves_checkpoints_and_a_broken_model_interrupts_the_pass() {
        let tmp = tempfile::tempdir().unwrap();
        let root = explorer::canonical(tmp.path()).unwrap();
        let store = root.join("store");
        std::fs::create_dir_all(store.join(pack::REVISION)).unwrap();
        let stale = root.join("stale.md");
        std::fs::write(&stale, "old").unwrap();
        index::Index::open(&store, &root)
            .unwrap()
            .vectors(&stale, |_| Ok(vec![1.0; WIDTH]))
            .unwrap();
        std::fs::remove_file(&stale).unwrap();
        std::fs::write(root.join("new.txt"), "new").unwrap();
        let cancel = AtomicBool::new(false);
        let tree = explorer::scan(&root, explorer::ScanOptions::default(), &cancel).unwrap();
        let paused = build(&store, &tree, &root, &cancel, &cancel, |_| {
            cancel.store(true, Ordering::Relaxed);
        })
        .unwrap_err();
        assert_eq!(paused.to_string(), "Paused");
        cancel.store(false, Ordering::Relaxed);
        assert!(
            build(&store, &tree, &root, &cancel, &cancel, |p| assert!(
                !p.counts.complete
            ))
            .is_err()
        );
        assert_eq!(
            index::library_entries(&store, &root, &root).unwrap().len(),
            1
        );
    }
}
