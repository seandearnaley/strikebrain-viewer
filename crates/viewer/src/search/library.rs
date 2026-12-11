//! Maintain the local index from the explorer's authoritative listing. A reader
//! starts with a SQLite snapshot and receives newly committed entries as it runs.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use super::Journal;
use anyhow::{Result, ensure};
use explorer::{KindFilter, Tree};
use serde_json::json;

use super::actor::{self, ModelLoadError};
use super::hybrid::{self, HybridRequest};
use super::pack::{self, ModelProfile};
use super::results::MediaKind;
use super::{Entry, Inventory, Query, Results, encoder, index};

pub(crate) struct Progress {
    pub encoding: bool,
    pub counts: Results,
    pub changes: Vec<Entry>,
    pub removed: Vec<PathBuf>,
}

/// Incremental vs. full reload signal sent to active hybrid search sessions.
#[derive(Clone, Debug)]
pub(crate) enum ReconcileDelta {
    /// Remove only these pruned paths from the in-memory vector cache.
    Pruned(Vec<PathBuf>),
    /// Reload vectors from disk (used after deleting an entire folder index).
    ReloadAll,
}

pub(crate) fn build(
    store: &Path,
    profile: ModelProfile,
    tree: &Tree,
    root: &Path,
    cancel: &Arc<AtomicBool>,
    listening: &AtomicBool,
    mut publish: impl FnMut(Progress),
) -> Result<()> {
    Journal::run(store, "background_index", Some(root), cancel, |log| {
        let top = tree
            .find_abs(root)
            .ok_or_else(|| anyhow::anyhow!("Folder is no longer in the library"))?;
        let _lease = pack::lease(store)?;
        ensure!(
            pack::installed_for(store, profile),
            "Search model has been removed"
        );
        let mut db = index::Index::open(store, profile, root)?.with_cancel(Arc::clone(cancel));
        let actor = actor::for_store(store, profile);
        let audio_vectors_enabled = profile.supports_audio() && pack::audio_installed(store);
        let mut encoded_any = false;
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
            removed: Vec::new(),
        });
        while let Some((id, media)) = inventory.next(KindFilter::All) {
            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
            let path = tree.abs_path(id);
            let relative = path.strip_prefix(root)?;
            if media == MediaKind::Audio && !audio_vectors_enabled {
                let outcome = log.processing(relative, || db.index_audio_metadata_only(&path))?;
                inventory.record_file(media, outcome, || tree.path_from(top, id))?;
            } else {
                let outcome = log.processing(relative, || {
                    let target = encoder::EncodeTarget {
                        abs_path: &path,
                        relative_path: relative,
                        kind: media,
                        audio_vectors_enabled,
                    };
                    db.checkpoint(&path, media, false, audio_vectors_enabled, |file| {
                        encoded_any = true;
                        encoder::encode_file(&actor, file, &target, cancel, log, |d, t| {
                            if t == 0 || last.elapsed() >= Duration::from_millis(100) {
                                publish(Progress {
                                    counts: inventory.processing(&query, tree.name(id), d, t),
                                    changes: std::mem::take(&mut changes),
                                    encoding: true,
                                    removed: Vec::new(),
                                });
                                last = Instant::now();
                            }
                        })
                    })
                })?;
                if let Err(error) = &outcome
                    && error.downcast_ref::<ModelLoadError>().is_some()
                {
                    return Err(anyhow::anyhow!("{error:#}"));
                }
                if let Some(Some(entry)) =
                    inventory.record_file(media, outcome, || tree.path_from(top, id))?
                    && listening.load(Ordering::Relaxed)
                {
                    changes.push(entry);
                }
            }
            if last.elapsed() >= Duration::from_millis(100) {
                let mut counts = inventory.results(&query);
                counts.complete = false;
                publish(Progress {
                    encoding: encoded_any,
                    counts,
                    changes: std::mem::take(&mut changes),
                    removed: Vec::new(),
                });
                last = Instant::now();
            }
        }
        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
        std::fs::read_dir(root)?;
        let removed = if inventory.unreadable {
            Vec::new()
        } else {
            db.reconcile(KindFilter::All)?
        };
        let counts = inventory.results(&query);
        log.event("index_summary",json!({"indexed":counts.indexed,"skipped":counts.failed,"total":counts.total,"unreadable_directories":inventory.unreadable}))?;
        publish(Progress {
            encoding: encoded_any,
            counts,
            changes,
            removed,
        });
        Ok(())
    })
}

pub(crate) enum Read {
    Query(Query),
    Committed(Vec<Entry>),
    Reconciled(ReconcileDelta),
}

pub(crate) fn search(
    request: HybridRequest,
    cancel: &Arc<AtomicBool>,
    commands: &Receiver<Read>,
    publish: impl FnMut(Results),
) -> Result<()> {
    hybrid::run_hybrid(request, cancel, commands, publish)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::search::encoder::WIDTH;

    #[test]
    #[ignore = "requires an explicit benchmark store and source"]
    fn benchmark_background_index() {
        let root = explorer::canonical(Path::new(&std::env::var_os("EXPLORER_SCAN_ROOT").unwrap()))
            .unwrap();
        let store = PathBuf::from(std::env::var_os("STRIKEBRAIN_VIEWER_SEARCH_DIR").unwrap());
        let cancel = Arc::new(AtomicBool::new(false));
        let tree = explorer::scan(&root, explorer::ScanOptions::default(), &cancel).unwrap();
        let mut final_counts = None;
        let mut intra_file_updates = 0;
        let started = Instant::now();
        let profile = pack::resolve_profile(Some(&store), None);
        build(&store, profile, &tree, &root, &cancel, &false.into(), |p| {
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
        let profile = ModelProfile::CompactQ8;
        pack::create_sparse_installed(&store);
        std::fs::write(store.join("internal.txt"), "never search the index itself").unwrap();
        let kept = root.join("kept.md");
        let gone = root.join("gone.md");
        let mut db = index::Index::open(&store, profile, &root).unwrap();
        for file in [&kept, &gone] {
            std::fs::write(file, "checked").unwrap();
            db.vectors(file, |_| Ok(vec![0.5; WIDTH])).unwrap();
        }
        drop(db);
        std::fs::remove_file(&gone).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let tree = explorer::scan(&root, explorer::ScanOptions::default(), &cancel).unwrap();
        // A second directory walk would try to encode this file with the empty test model.
        std::fs::write(root.join("after-listing.md"), "new").unwrap();
        let mut last = None;
        build(
            &store,
            profile,
            &tree,
            &root,
            &cancel,
            &AtomicBool::new(true),
            |p| {
                assert!(
                    p.changes.is_empty(),
                    "warm files need no vector publication"
                );
                assert!(!p.encoding);
                last = Some(p.counts);
            },
        )
        .unwrap();
        let report = last.unwrap();
        assert!(report.complete);
        assert_eq!((report.indexed, report.failed, report.total), (1, 0, 1));
        assert_eq!(
            index::library_entries(&store, profile, &root, &root).unwrap()[0]
                .hit
                .path,
            kept
        );
        assert_eq!(
            index::library_entries(&store, profile, &root, &root)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn cancellation_preserves_checkpoints_and_a_broken_model_interrupts_the_pass() {
        let tmp = tempfile::tempdir().unwrap();
        let root = explorer::canonical(tmp.path()).unwrap();
        let store = root.join("store");
        let profile = ModelProfile::CompactQ8;
        pack::create_sparse_installed(&store);
        let stale = root.join("stale.md");
        std::fs::write(&stale, "old").unwrap();
        index::Index::open(&store, profile, &root)
            .unwrap()
            .vectors(&stale, |_| Ok(vec![1.0; WIDTH]))
            .unwrap();
        std::fs::remove_file(&stale).unwrap();
        std::fs::write(root.join("new.txt"), "new").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let tree = explorer::scan(&root, explorer::ScanOptions::default(), &cancel).unwrap();
        let paused = build(&store, profile, &tree, &root, &cancel, &cancel, |_| {
            cancel.store(true, Ordering::Relaxed);
        })
        .unwrap_err();
        assert_eq!(paused.to_string(), "Paused");
        cancel.store(false, Ordering::Relaxed);
        assert!(
            build(
                &store,
                profile,
                &tree,
                &root,
                &cancel,
                &cancel,
                |p| assert!(!p.counts.complete)
            )
            .is_err()
        );
        assert_eq!(
            index::library_entries(&store, profile, &root, &root)
                .unwrap()
                .len(),
            1
        );
    }
}
