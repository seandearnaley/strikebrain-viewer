//! Maintain the local index from the explorer's authoritative listing. A reader
//! starts with a SQLite snapshot and receives newly committed entries as it runs.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use explorer::{KindFilter, NodeId, Tree};
use serde_json::json;

use super::Journal;
use super::actor::{self, Actor, LiveBackend, ModelLoadError};
use super::encoder::{self, BatchEncoded, BatchInput, BatchStage};
use super::hybrid::{self, HybridRequest};
use super::index::{self, CheckPolicy, Index, PreparedFile, ProbeOutcome, WarmSnapshot};
use super::pack::{self, ComputeMode, SearchSettings};
use super::results::MediaKind;
use super::{Entry, Inventory, Query, Results};

const COMMIT_BATCH_FILES: usize = 16;
const COMMIT_BATCH_MAX_AGE: Duration = Duration::from_millis(500);
const TEXT_PULL_BATCH: usize = 16;
/// Byte cap per cross-file text batch so large 30–64 KB documents commit and
/// increment progress every ~0.5–1.0 s instead of stalling on 2 MB megabatches.
const TEXT_BATCH_MAX_BYTES: u64 = 96 * 1024;
/// Match `media_batch_size(Auto)` so the first batch hits GPU/CPU promptly,
/// SMB read latency stays bounded, and UI progress updates twice as often.
const MEDIA_PULL_BATCH: usize = 4;
/// Audio files above this size (~60 s uncompressed WAV or long compressed tracks)
/// run through single-file checkpointing so partial windows survive pause/resume.
const AUDIO_RESUMABLE_MIN_BYTES: u64 = 12 * 1024 * 1024;

/// Fine-grained phase of an active background indexing pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum IndexPhase {
    /// Opening the SQLite index and classifying folder entries.
    Scanning { scanned: usize, total: usize },
    /// Verifying files against the warm SQLite metadata cache.
    Checking,
    /// Cold-starting `llama-server` and loading weights onto GPU or CPU.
    LoadingModel { label: &'static str, gpu: bool },
    /// Reading and decoding a batch of files before inference.
    Reading {
        kind: MediaKind,
        file: Option<String>,
    },
    /// Running embedding inference on GPU or CPU.
    Embedding { kind: MediaKind, gpu: bool },
    /// Finalizing the index and pruning removed paths.
    Finalizing,
}

pub(crate) struct Progress {
    pub encoding: bool,
    pub encoded_delta: usize,
    pub phase: IndexPhase,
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

struct BuildCtx<'a> {
    tree: &'a Tree,
    top: NodeId,
    root: &'a Path,
    settings: SearchSettings,
    policy: CheckPolicy,
    actor: Arc<Actor<LiveBackend>>,
    cancel: &'a Arc<AtomicBool>,
    listening: &'a AtomicBool,
    log: &'a Journal,
    query: Query,
    encoded_any: bool,
    encoded_since_publish: usize,
    last_phase: IndexPhase,
    changes: Vec<Entry>,
    pending_writes: usize,
    last_commit: Instant,
    last_publish: Instant,
}

impl BuildCtx<'_> {
    const fn use_gpu(&self) -> bool {
        matches!(self.settings.compute, ComputeMode::Auto)
    }

    fn inference_phase(&self, kind: MediaKind) -> IndexPhase {
        let gpu = self.use_gpu();
        if self.actor.is_loaded() {
            IndexPhase::Embedding { kind, gpu }
        } else {
            IndexPhase::LoadingModel {
                label: self.settings.profile.label(),
                gpu,
            }
        }
    }

    fn emit_phase(
        &mut self,
        phase: IndexPhase,
        counts: Results,
        encoding: bool,
        publish: &mut impl FnMut(Progress),
    ) {
        self.last_phase = phase.clone();
        publish(Progress {
            encoding,
            encoded_delta: std::mem::take(&mut self.encoded_since_publish),
            phase,
            counts,
            changes: std::mem::take(&mut self.changes),
            removed: Vec::new(),
        });
        self.last_publish = Instant::now();
    }

    fn maybe_commit(&mut self, db: &mut Index) -> Result<()> {
        if self.pending_writes >= COMMIT_BATCH_FILES
            || self.last_commit.elapsed() >= COMMIT_BATCH_MAX_AGE
        {
            db.commit_batch()?;
            db.begin_batch()?;
            self.pending_writes = 0;
            self.last_commit = Instant::now();
        }
        Ok(())
    }

    fn maybe_publish(&mut self, inventory: &Inventory, publish: &mut impl FnMut(Progress)) {
        if self.last_publish.elapsed() >= Duration::from_millis(100) {
            let mut counts = inventory.results(&self.query);
            counts.complete = false;
            let phase = self.last_phase.clone();
            let encoding = self.encoded_any;
            self.emit_phase(phase, counts, encoding, publish);
        }
    }

    fn record_entry(&mut self, entry: Entry) {
        if self.listening.load(Ordering::Relaxed) {
            self.changes.push(entry);
        }
    }

    fn run_resumable_single(
        &mut self,
        db: &mut Index,
        inventory: &mut Inventory,
        id: NodeId,
        media: MediaKind,
        publish: &mut impl FnMut(Progress),
    ) -> Result<()> {
        ensure!(!self.cancel.load(Ordering::Relaxed), "Paused");
        // Commit open batch writes first so per-segment `partial_text` checkpoints
        // commit immediately on disk and survive mid-file pause/resume.
        db.commit_batch()?;
        self.pending_writes = 0;
        self.last_commit = Instant::now();

        let path = self.tree.abs_path(id);
        let relative = path.strip_prefix(self.root)?;
        let target = encoder::EncodeTarget {
            abs_path: &path,
            relative_path: relative,
            kind: media,
            settings: self.settings,
            media_vectors_enabled: self.policy.media_vectors_enabled,
        };
        let log = self.log;
        let use_gpu = self.use_gpu();
        let profile_label = self.settings.profile.label();
        let file_name = self.tree.name(id);
        let outcome = log.processing(relative, || {
            db.checkpoint(&path, media, false, self.policy, |file| {
                self.encoded_any = true;
                let initial_phase = if self.actor.is_loaded() {
                    IndexPhase::Reading {
                        kind: media,
                        file: Some(file_name.to_owned()),
                    }
                } else {
                    IndexPhase::LoadingModel {
                        label: profile_label,
                        gpu: use_gpu,
                    }
                };
                self.emit_phase(
                    initial_phase,
                    inventory.processing(&self.query, file_name, 0, 0),
                    true,
                    publish,
                );
                let actor = Arc::clone(&self.actor);
                let cancel = self.cancel;
                encoder::encode_file(&actor, file, &target, cancel, log, |d, t| {
                    if t == 0 || self.last_publish.elapsed() >= Duration::from_millis(100) {
                        let phase = if actor.is_loaded() {
                            IndexPhase::Embedding {
                                kind: media,
                                gpu: use_gpu,
                            }
                        } else {
                            IndexPhase::LoadingModel {
                                label: profile_label,
                                gpu: use_gpu,
                            }
                        };
                        self.last_phase = phase.clone();
                        publish(Progress {
                            counts: inventory.processing(&self.query, file_name, d, t),
                            changes: std::mem::take(&mut self.changes),
                            encoding: true,
                            encoded_delta: std::mem::take(&mut self.encoded_since_publish),
                            phase,
                            removed: Vec::new(),
                        });
                        self.last_publish = Instant::now();
                    }
                })
            })
        })?;
        db.begin_batch()?;
        if let Err(error) = &outcome
            && (error.downcast_ref::<ModelLoadError>().is_some()
                || self.cancel.load(Ordering::Relaxed))
        {
            return Err(anyhow::anyhow!("{error:#}"));
        }
        if let Some(Some(entry)) =
            inventory.record_file(media, outcome, || self.tree.path_from(self.top, id))?
        {
            self.encoded_since_publish += 1;
            self.record_entry(entry);
        }
        Ok(())
    }

    fn process_homogeneous_batch(
        &mut self,
        db: &mut Index,
        warm: &WarmSnapshot,
        inventory: &mut Inventory,
        batch: Vec<(NodeId, MediaKind)>,
        publish: &mut impl FnMut(Progress),
    ) -> Result<()> {
        let Some(&(_, media)) = batch.first() else {
            return Ok(());
        };
        if media != MediaKind::Text && !self.policy.media_vectors_enabled {
            for (id, _) in batch {
                ensure!(!self.cancel.load(Ordering::Relaxed), "Paused");
                let path = self.tree.abs_path(id);
                let relative = path.strip_prefix(self.root)?;
                let outcome = self
                    .log
                    .processing(relative, || db.index_media_metadata_only(&path, media))?;
                inventory.record_file(media, outcome, || self.tree.path_from(self.top, id))?;
                self.pending_writes += 1;
            }
            return Ok(());
        }

        let mut to_batch: Vec<(NodeId, PreparedFile)> = Vec::new();
        let mut batch_bytes = 0_u64;
        let mut singles: Vec<NodeId> = Vec::new();

        for (id, _) in batch {
            ensure!(!self.cancel.load(Ordering::Relaxed), "Paused");
            let path = self.tree.abs_path(id);
            let relative = path.strip_prefix(self.root)?;
            let probe = self.log.processing(relative, || {
                db.probe_file(&path, media, self.policy, Some(warm))
            })?;
            match probe {
                Ok(ProbeOutcome::CachedHit) => {
                    inventory.record_file(media, Ok(()), || self.tree.path_from(self.top, id))?;
                    self.pending_writes += 1;
                }
                Ok(ProbeOutcome::ReusedRelated(entry)) => {
                    inventory.record_file(media, Ok(()), || self.tree.path_from(self.top, id))?;
                    self.record_entry(entry);
                    self.pending_writes += 1;
                }
                Ok(ProbeOutcome::NeedsEncode(prepared)) => {
                    let file_bytes = u64::try_from(prepared.size).unwrap_or(u64::MAX);
                    let is_resumable = match media {
                        MediaKind::Video => true,
                        MediaKind::Text => file_bytes > index::PASSAGE_CACHE_MIN,
                        MediaKind::Audio => file_bytes > AUDIO_RESUMABLE_MIN_BYTES,
                        MediaKind::Image => false,
                    };
                    if is_resumable {
                        singles.push(id);
                    } else {
                        if media == MediaKind::Text
                            && !to_batch.is_empty()
                            && batch_bytes.saturating_add(file_bytes) > TEXT_BATCH_MAX_BYTES
                        {
                            let ready = std::mem::take(&mut to_batch);
                            batch_bytes = 0;
                            self.encode_and_commit_batch(db, inventory, media, ready, publish)?;
                            self.maybe_publish(inventory, publish);
                        }
                        batch_bytes = batch_bytes.saturating_add(file_bytes);
                        to_batch.push((id, prepared));
                    }
                }
                Err(error) => {
                    inventory.record_file::<()>(media, Err(error), || {
                        self.tree.path_from(self.top, id)
                    })?;
                }
            }
        }

        if !to_batch.is_empty() {
            self.encode_and_commit_batch(db, inventory, media, to_batch, publish)?;
        }
        for id in singles {
            self.run_resumable_single(db, inventory, id, media, publish)?;
        }
        Ok(())
    }

    fn publish_batch_stage(
        &mut self,
        inventory: &Inventory,
        media: MediaKind,
        first_name: &str,
        emitted_reading: &mut bool,
        stage: BatchStage<'_>,
        publish: &mut impl FnMut(Progress),
    ) {
        match stage {
            BatchStage::Reading(file_name) => {
                if !*emitted_reading || self.last_publish.elapsed() >= Duration::from_millis(100) {
                    *emitted_reading = true;
                    let mut counts = inventory.results(&self.query);
                    counts.complete = false;
                    counts.active_file = Some(file_name.to_owned());
                    self.emit_phase(
                        IndexPhase::Reading {
                            kind: media,
                            file: Some(file_name.to_owned()),
                        },
                        counts,
                        true,
                        publish,
                    );
                }
            }
            BatchStage::Embedding => {
                let mut counts = inventory.results(&self.query);
                counts.complete = false;
                if !first_name.is_empty() {
                    counts.active_file = Some(first_name.to_owned());
                }
                let phase = self.inference_phase(media);
                self.emit_phase(phase, counts, true, publish);
            }
            BatchStage::EmbeddingProgress { done, total } => {
                if self.last_publish.elapsed() >= Duration::from_millis(100) {
                    let mut counts = inventory.results(&self.query);
                    counts.complete = false;
                    let pct = done.saturating_mul(100).checked_div(total).unwrap_or(0);
                    counts.active_file = if first_name.is_empty() {
                        Some(format!("{pct}%"))
                    } else {
                        Some(format!("{first_name} · {pct}%"))
                    };
                    let phase = self.inference_phase(media);
                    self.emit_phase(phase, counts, true, publish);
                }
            }
        }
    }

    fn encode_and_commit_batch(
        &mut self,
        db: &mut Index,
        inventory: &mut Inventory,
        media: MediaKind,
        items: Vec<(NodeId, PreparedFile)>,
        publish: &mut impl FnMut(Progress),
    ) -> Result<()> {
        ensure!(!self.cancel.load(Ordering::Relaxed), "Paused");
        // Release SQLite's `BEGIN IMMEDIATE` write lock before performing disk
        // decoding and HTTP inference so Atlas / Search never contend on SQLite.
        db.commit_batch()?;
        self.pending_writes = 0;
        self.last_commit = Instant::now();

        self.encoded_any = true;
        let inputs: Vec<BatchInput<'_>> = items
            .iter()
            .map(|(_, prepared)| BatchInput {
                prepared,
                relative: Path::new(&prepared.key),
            })
            .collect();
        for input in &inputs {
            self.log.event(
                "encoding",
                json!({"path": input.prepared.key, "kind": media as u8}),
            )?;
        }
        let actor = Arc::clone(&self.actor);
        let cancel = self.cancel;
        let vision_tokens = self.policy.image_vision_tokens;
        let mut emitted_reading = false;
        let first_name = items
            .first()
            .map_or_default(|(id, _)| self.tree.name(*id).to_owned());
        let mut on_stage = |stage: BatchStage<'_>| {
            self.publish_batch_stage(
                inventory,
                media,
                &first_name,
                &mut emitted_reading,
                stage,
                publish,
            );
        };
        let encoded_batch: Result<Vec<Result<BatchEncoded>>> = match media {
            MediaKind::Text => {
                encoder::encode_text_files_batch(&actor, &inputs, cancel, &mut on_stage)
            }
            MediaKind::Image => encoder::encode_image_files_batch(
                &actor,
                &inputs,
                vision_tokens,
                cancel,
                &mut on_stage,
            ),
            MediaKind::Audio => {
                encoder::encode_audio_files_batch(&actor, &inputs, cancel, &mut on_stage)
            }
            MediaKind::Video => unreachable!("videos route through resumable single-file encoding"),
        };
        let encoded_results = match encoded_batch {
            Ok(results) => results,
            Err(error) => {
                if error.downcast_ref::<ModelLoadError>().is_some()
                    || self.cancel.load(Ordering::Relaxed)
                {
                    db.begin_batch()?;
                    return Err(error);
                }
                // Non-fatal batch failure: record each file as skipped and continue
                // indexing the rest of the library.
                let msg = format!("{error:#}");
                items
                    .iter()
                    .map(|_| Err(anyhow::anyhow!("{msg}")))
                    .collect()
            }
        };
        db.begin_batch()?;
        for ((id, prepared), encoded_res) in items.into_iter().zip(encoded_results) {
            let relative = Path::new(&prepared.key);
            let outcome = self.log.processing(relative, || {
                let batch_item = encoded_res?;
                db.commit_encoded(
                    &prepared,
                    &batch_item.opened,
                    batch_item.encoded,
                    self.policy,
                )
            })?;
            if let Some(entry) =
                inventory.record_file(media, outcome, || self.tree.path_from(self.top, id))?
            {
                self.encoded_since_publish += 1;
                self.record_entry(entry);
                self.pending_writes += 1;
            }
        }
        db.commit_batch()?;
        db.begin_batch()?;
        self.pending_writes = 0;
        self.last_commit = Instant::now();
        Ok(())
    }

    fn drain_inventory(
        &mut self,
        db: &mut Index,
        warm: &WarmSnapshot,
        inventory: &mut Inventory,
        publish: &mut impl FnMut(Progress),
    ) -> Result<()> {
        while let Some(next_kind) = inventory.peek_kind(KindFilter::All) {
            ensure!(!self.cancel.load(Ordering::Relaxed), "Paused");
            let pull_limit = match next_kind {
                MediaKind::Text => TEXT_PULL_BATCH,
                MediaKind::Image | MediaKind::Audio => MEDIA_PULL_BATCH,
                MediaKind::Video => 1,
            };
            let batch = inventory.next_batch(KindFilter::All, pull_limit);
            self.process_homogeneous_batch(db, warm, inventory, batch, publish)?;
            self.maybe_commit(db)?;
            self.maybe_publish(inventory, publish);
        }
        Ok(())
    }
}

pub(crate) fn build(
    store: &Path,
    settings: SearchSettings,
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
            pack::installed_for(store, settings.profile),
            "Search model has been removed"
        );
        let mut db = Index::open(store, settings.profile, root)?.with_cancel(Arc::clone(cancel));
        let warm = db.preload_warm()?;
        let media_vectors_enabled =
            settings.media_enabled && pack::media_installed_for(store, settings.profile);
        let policy = CheckPolicy::from_settings(settings, media_vectors_enabled);
        let actor = actor::for_store(store, settings);
        let mut inventory =
            Inventory::for_source(tree, top, store, log, cancel, |scanned, total| {
                publish(Progress {
                    encoding: false,
                    encoded_delta: 0,
                    phase: IndexPhase::Scanning { scanned, total },
                    counts: Results {
                        complete: false,
                        ..Results::default()
                    },
                    changes: Vec::new(),
                    removed: Vec::new(),
                });
            })?;
        let query = Query::default();
        let mut counts = inventory.results(&query);
        counts.complete = false;
        publish(Progress {
            encoding: false,
            encoded_delta: 0,
            phase: IndexPhase::Checking,
            counts,
            changes: Vec::new(),
            removed: Vec::new(),
        });

        db.begin_batch()?;
        let mut ctx = BuildCtx {
            tree,
            top,
            root,
            settings,
            policy,
            actor,
            cancel,
            listening,
            log,
            query: query.clone(),
            encoded_any: false,
            encoded_since_publish: 0,
            last_phase: IndexPhase::Checking,
            changes: Vec::new(),
            pending_writes: 0,
            last_commit: Instant::now(),
            last_publish: Instant::now(),
        };
        ctx.drain_inventory(&mut db, &warm, &mut inventory, &mut publish)?;
        db.commit_batch()?;
        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
        std::fs::read_dir(root)?;
        let pre_counts = inventory.results(&query);
        if pre_counts.total >= 250 {
            let mut finalizing = pre_counts;
            finalizing.complete = false;
            ctx.emit_phase(
                IndexPhase::Finalizing,
                finalizing,
                ctx.encoded_any,
                &mut publish,
            );
        }
        let removed = if inventory.unreadable {
            Vec::new()
        } else {
            db.reconcile(KindFilter::All)?
        };
        drop(db);
        if (ctx.encoded_any || !removed.is_empty()) && !cancel.load(Ordering::Relaxed) {
            let _refreshed =
                super::graph::refresh_root_neighbors(store, settings.profile, root, cancel);
        }
        let counts = inventory.results(&query);
        log.event(
            "index_summary",
            json!({"indexed":counts.indexed,"skipped":counts.failed,"total":counts.total,"unreadable_directories":inventory.unreadable}),
        )?;
        publish(Progress {
            encoding: ctx.encoded_any,
            encoded_delta: ctx.encoded_since_publish,
            phase: IndexPhase::Finalizing,
            counts,
            changes: ctx.changes,
            removed,
        });
        Ok(())
    })
}

pub(crate) enum Read {
    Query { query: Query, immediate: bool },
    Flush,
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
    use crate::search::pack::{ComputeMode, ModelProfile, VisionDetail};

    fn bench_settings(store: &Path) -> SearchSettings {
        let profile = match std::env::var("STRIKEBRAIN_BENCH_PROFILE").ok().as_deref() {
            Some("compact-q4" | "q4") => ModelProfile::CompactQ4,
            Some("full-bf16" | "bf16") => ModelProfile::FullBf16,
            _ => pack::resolve_profile(Some(store), None),
        };
        let compute = match std::env::var("STRIKEBRAIN_BENCH_COMPUTE").ok().as_deref() {
            Some("cpu") => ComputeMode::Cpu,
            _ => ComputeMode::Auto,
        };
        let vision_detail = match std::env::var("STRIKEBRAIN_BENCH_VISION").ok().as_deref() {
            Some("fast" | "70") => VisionDetail::Fast,
            Some("detailed" | "280") => VisionDetail::Detailed,
            _ => VisionDetail::Balanced,
        };
        SearchSettings {
            profile,
            compute,
            media_enabled: true,
            vision_detail,
        }
    }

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
        let settings = bench_settings(&store);
        build(
            &store,
            settings,
            &tree,
            &root,
            &cancel,
            &false.into(),
            |p| {
                intra_file_updates += usize::from(p.counts.active_file.is_some());
                if p.counts.complete {
                    final_counts = Some(p.counts);
                }
            },
        )
        .unwrap();
        let counts = final_counts.unwrap();
        let report = json!({
            "profile": settings.profile.id(),
            "compute": format!("{:?}", settings.compute),
            "vision_tokens": settings.vision_detail.max_tokens(),
            "indexed": counts.indexed,
            "skipped": counts.failed,
            "total": counts.total,
            "seconds": started.elapsed().as_secs_f64(),
            "intra_file_updates": intra_file_updates,
        });
        std::fs::write(
            std::env::var_os("STRIKEBRAIN_BENCH_RESULT").unwrap(),
            report.to_string(),
        )
        .unwrap();
        actor::unload_store(&store);
    }

    #[test]
    fn warm_maintenance_uses_the_accepted_listing_and_ignores_its_own_store() {
        let tmp = tempfile::tempdir().unwrap();
        let root = explorer::canonical(tmp.path()).unwrap();
        let store = root.join("search-storage");
        let settings = SearchSettings::default();
        let profile = settings.profile;
        pack::create_sparse_installed(&store);
        std::fs::write(store.join("internal.txt"), "never search the index itself").unwrap();
        let kept = root.join("kept.md");
        let gone = root.join("gone.md");
        let mut db = Index::open(&store, profile, &root).unwrap();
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
            settings,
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
        let settings = SearchSettings::default();
        let profile = settings.profile;
        pack::create_sparse_installed(&store);
        let stale = root.join("stale.md");
        std::fs::write(&stale, "old").unwrap();
        Index::open(&store, profile, &root)
            .unwrap()
            .vectors(&stale, |_| Ok(vec![1.0; WIDTH]))
            .unwrap();
        std::fs::remove_file(&stale).unwrap();
        std::fs::write(root.join("new.txt"), "new").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let tree = explorer::scan(&root, explorer::ScanOptions::default(), &cancel).unwrap();
        let paused = build(&store, settings, &tree, &root, &cancel, &cancel, |_| {
            cancel.store(true, Ordering::Relaxed);
        })
        .unwrap_err();
        assert_eq!(paused.to_string(), "Paused");
        cancel.store(false, Ordering::Relaxed);
        assert!(
            build(
                &store,
                settings,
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
