//! Maintain the local index from the explorer's authoritative listing. A reader
//! starts with a SQLite snapshot and receives newly committed entries as it runs.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{self, Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use explorer::{NodeId, Tree};
use serde_json::json;

use super::Journal;
use super::actor::{self, Actor, LiveBackend, ModelLoadError};
use super::backend::ComputeDevice;
use super::encoder::{
    self, BatchEncoded, BatchInput, BatchStage, DecodedAudioBatch, DecodedImageBatch,
    DecodedTextBatch, DecodedVideoFile, StageTiming, Undecodable,
};
use super::hybrid::{self, HybridRequest};
use super::index::{
    self, CheckPolicy, FileVersion, Index, PreparedFile, ProbeOutcome, WarmSnapshot,
};
use super::pack::{self, ComputeMode, SearchSettings};
use super::policy::FolderIndexPolicy;
use super::results::MediaKind;
use super::{Entry, Inventory, Query, Results};

mod prefetch;
#[cfg(test)]
mod prefetch_model;
use prefetch::prefetched;

const COMMIT_BATCH_FILES: usize = 16;
const COMMIT_BATCH_MAX_AGE: Duration = Duration::from_millis(500);
const TEXT_PULL_BATCH: usize = 32;
const TEXT_BATCH_MAX_BYTES: u64 = 256 * 1024;
const TEXT_PIPELINE_WINDOW: usize = 64;
const MEDIA_PULL_BATCH: usize = 8;
const AUDIO_PIPELINE_WINDOW: usize = 32;
const IMAGE_PIPELINE_WINDOW: usize = 64;
const VIDEO_PIPELINE_WINDOW: usize = 8;
/// Audio files above this size (~60 s uncompressed WAV or long compressed tracks)
/// run through single-file checkpointing so partial windows survive pause/resume.
const AUDIO_RESUMABLE_MIN_BYTES: u64 = 12 * 1024 * 1024;

/// Thread-safe handle pointing at the folder the user is actively viewing so
/// background indexing prioritizes that subtree ahead of deep queues.
#[derive(Clone, Default)]
pub(crate) struct PriorityFocus(Arc<Mutex<Option<PathBuf>>>);

impl PriorityFocus {
    pub(crate) fn set(&self, dir: Option<PathBuf>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = dir;
    }

    pub(crate) fn snapshot(&self) -> Option<PathBuf> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Measured wall-clock breakdown for the files completed in one batch or file
/// encoding step, powering live throughput, smoothed ETA, and I/O vs. GPU telemetry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct BatchTiming {
    pub kind: Option<MediaKind>,
    pub files: usize,
    pub io_ms: u64,
    pub infer_ms: u64,
}

impl BatchTiming {
    fn accumulate(&mut self, other: Self) {
        if self.kind.is_none() {
            self.kind = other.kind;
        }
        self.files = self.files.saturating_add(other.files);
        self.io_ms = self.io_ms.saturating_add(other.io_ms);
        self.infer_ms = self.infer_ms.saturating_add(other.infer_ms);
    }
}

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

impl IndexPhase {
    pub(crate) const fn kind(&self) -> Option<MediaKind> {
        match self {
            Self::Reading { kind, .. } | Self::Embedding { kind, .. } => Some(*kind),
            Self::Scanning { .. }
            | Self::Checking
            | Self::LoadingModel { .. }
            | Self::Finalizing => None,
        }
    }
}

pub(crate) struct Progress {
    pub encoded_delta: usize,
    pub slab_changed: bool,
    pub timing: Option<BatchTiming>,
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

#[derive(Clone, Copy)]
struct WindowSpec {
    media: MediaKind,
    window: usize,
    pull_limit: usize,
    max_bytes: Option<u64>,
}

struct ProbedWindow<'a> {
    batches: Vec<Vec<(NodeId<'a>, PreparedFile)>>,
    singles: Vec<NodeId<'a>>,
}

struct BuildCtx<'a> {
    store: &'a Path,
    tree: &'a Tree,
    top: NodeId<'a>,
    root: &'a Path,
    settings: SearchSettings,
    policy: CheckPolicy,
    actor: Arc<Actor<LiveBackend>>,
    cancel: &'a Arc<AtomicBool>,
    listening: &'a AtomicBool,
    priority: Option<&'a PriorityFocus>,
    last_priority_dir: Option<PathBuf>,
    log: &'a Journal,
    encoded_since_publish: usize,
    slab_changed_since_publish: bool,
    pending_timing: Option<BatchTiming>,
    last_phase: IndexPhase,
    changes: Vec<Entry>,
    pending_changes: Vec<Entry>,
    slab_batch: Vec<Entry>,
    pending_writes: usize,
    last_commit: Instant,
    last_publish: Instant,
}

impl<'a> BuildCtx<'a> {
    fn use_gpu(&self) -> bool {
        self.actor.active_device().map_or_else(
            || matches!(self.settings.compute, ComputeMode::Auto),
            |device| device == ComputeDevice::Gpu,
        )
    }

    fn record_timing(&mut self, sample: BatchTiming) {
        if sample.files == 0 && sample.io_ms == 0 && sample.infer_ms == 0 {
            return;
        }
        match &mut self.pending_timing {
            Some(existing) if existing.kind == sample.kind => existing.accumulate(sample),
            slot => *slot = Some(sample),
        }
    }

    fn is_priority_stale(&self) -> bool {
        self.priority
            .is_some_and(|focus| focus.snapshot() != self.last_priority_dir)
    }

    fn sync_priority(&mut self, inventory: &mut Inventory<'a>) {
        let Some(focus) = self.priority else {
            return;
        };
        let next_dir = focus.snapshot();
        if next_dir == self.last_priority_dir {
            return;
        }
        let range = next_dir
            .as_deref()
            .filter(|dir| *dir != self.root && dir.starts_with(self.root))
            .and_then(|dir| self.tree.find_abs(dir))
            .map(|id| self.tree.subtree(id));
        inventory.prioritize_subtree(range);
        self.last_priority_dir = next_dir;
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
        publish: &mut impl FnMut(Progress),
    ) {
        self.last_phase = phase.clone();
        publish(Progress {
            encoded_delta: std::mem::take(&mut self.encoded_since_publish),
            slab_changed: std::mem::take(&mut self.slab_changed_since_publish),
            timing: self.pending_timing.take(),
            phase,
            counts,
            changes: std::mem::take(&mut self.changes),
            removed: Vec::new(),
        });
        self.last_publish = Instant::now();
    }

    fn flush_slab_batch(&mut self) {
        let batch = std::mem::take(&mut self.slab_batch);
        super::slab_cache::record_commits(self.store, self.settings.profile, self.root, &batch);
        self.changes.append(&mut self.pending_changes);
    }

    fn maybe_commit(&mut self, db: &mut Index) -> Result<()> {
        if self.pending_writes >= COMMIT_BATCH_FILES
            || self.last_commit.elapsed() >= COMMIT_BATCH_MAX_AGE
        {
            db.commit_batch()?;
            self.flush_slab_batch();
            db.begin_batch()?;
            self.pending_writes = 0;
            self.last_commit = Instant::now();
        }
        Ok(())
    }

    fn maybe_publish(&mut self, inventory: &Inventory<'a>, publish: &mut impl FnMut(Progress)) {
        if self.last_publish.elapsed() >= Duration::from_millis(100) {
            let mut counts = inventory.results();
            counts.complete = false;
            let phase = self.last_phase.clone();
            self.emit_phase(phase, counts, publish);
        }
    }

    fn record<T>(
        &self,
        db: &Index,
        inventory: &mut Inventory<'a>,
        id: NodeId<'a>,
        media: MediaKind,
        read: Option<FileVersion>,
        outcome: Result<T>,
    ) -> Result<Option<T>> {
        let abs = self.tree.abs_path(id);
        let undecodable = outcome
            .as_ref()
            .err()
            .filter(|error| error.is::<Undecodable>())
            .map(|error| format!("{error:#}"));
        let failed = outcome.is_err();
        let recorded =
            inventory.record_file(media, outcome, || self.tree.path_from(self.top, id))?;
        if failed {
            db.keep_unread(&abs)?;
            if let Some((read, reason)) = read.zip(undecodable) {
                let ffmpeg = self.policy.ffmpeg_stamp;
                let _cached = db.record_failure_of(&abs, read, media, &reason, ffmpeg);
            }
        }
        Ok(recorded)
    }

    fn record_entry(&mut self, entry: Entry) {
        self.slab_changed_since_publish = true;
        if self.listening.load(Ordering::Relaxed) {
            self.slab_batch.push(entry.clone());
            self.pending_changes.push(entry);
        } else {
            self.slab_batch.push(entry);
        }
    }

    fn run_resumable_single(
        &mut self,
        db: &mut Index,
        inventory: &mut Inventory<'a>,
        id: NodeId<'a>,
        media: MediaKind,
        publish: &mut impl FnMut(Progress),
    ) -> Result<()> {
        ensure!(!self.cancel.load(Ordering::Relaxed), "Paused");
        // Commit open batch writes first so per-segment `partial_text` checkpoints
        // commit immediately on disk and survive mid-file pause/resume.
        db.commit_batch()?;
        self.flush_slab_batch();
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
        let actor = Arc::clone(&self.actor);
        let profile_label = self.settings.profile.label();
        let file_name = self.tree.name(id);
        let single_started = Instant::now();
        let read = FileVersion::of(&path);
        let outcome = log.processing(relative, || {
            db.checkpoint(&path, media, self.policy, |file| {
                let use_gpu = self.use_gpu();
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
                    inventory.processing(file_name, 0, 0),
                    publish,
                );
                let actor = Arc::clone(&actor);
                let cancel = self.cancel;
                let default_gpu = matches!(self.settings.compute, ComputeMode::Auto);
                encoder::encode_file(&actor, file, &target, cancel, log, |d, t| {
                    if t == 0 || self.last_publish.elapsed() >= Duration::from_millis(100) {
                        let gpu = actor
                            .active_device()
                            .map_or(default_gpu, |dev| dev == ComputeDevice::Gpu);
                        let phase = if actor.is_loaded() {
                            IndexPhase::Embedding { kind: media, gpu }
                        } else {
                            IndexPhase::LoadingModel {
                                label: profile_label,
                                gpu,
                            }
                        };
                        self.last_phase = phase.clone();
                        publish(Progress {
                            counts: inventory.processing(file_name, d, t),
                            changes: std::mem::take(&mut self.changes),
                            encoded_delta: std::mem::take(&mut self.encoded_since_publish),
                            slab_changed: std::mem::take(&mut self.slab_changed_since_publish),
                            timing: self.pending_timing.take(),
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
        if let Some(Some(entry)) = self.record(db, inventory, id, media, read, outcome)? {
            self.encoded_since_publish += 1;
            let elapsed = u64::try_from(single_started.elapsed().as_millis()).unwrap_or(u64::MAX);
            self.record_timing(BatchTiming {
                kind: Some(media),
                files: 1,
                io_ms: 0,
                infer_ms: elapsed,
            });
            self.record_entry(entry);
            self.flush_slab_batch();
        }
        Ok(())
    }

    fn process_homogeneous_batch(
        &mut self,
        db: &mut Index,
        warm: &WarmSnapshot,
        inventory: &mut Inventory<'a>,
        batch: Vec<(NodeId<'a>, MediaKind)>,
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
                let read = FileVersion::of(&path);
                let outcome = self
                    .log
                    .processing(relative, || db.index_media_metadata_only(&path, media))?;
                self.record(db, inventory, id, media, read, outcome)?;
                self.pending_writes += 1;
            }
            return Ok(());
        }

        let mut to_batch: Vec<(NodeId<'a>, PreparedFile)> = Vec::new();
        let mut batch_bytes = 0_u64;
        let mut singles: Vec<NodeId<'a>> = Vec::new();

        for (id, _) in batch {
            ensure!(!self.cancel.load(Ordering::Relaxed), "Paused");
            let path = self.tree.abs_path(id);
            let relative = path.strip_prefix(self.root)?;
            let probe = self
                .log
                .processing(relative, || db.probe_file(&path, media, self.policy, warm))?;
            match probe {
                Ok(ProbeOutcome::CachedHit) => {
                    self.record(db, inventory, id, media, None, Ok(()))?;
                    self.pending_writes += 1;
                }
                Ok(ProbeOutcome::CachedFailure(reason)) => {
                    inventory.record_file::<()>(media, Err(anyhow::anyhow!(reason)), || {
                        self.tree.path_from(self.top, id)
                    })?;
                    self.pending_writes += 1;
                }
                Ok(ProbeOutcome::ReusedRelated(entry)) => {
                    self.record(db, inventory, id, media, None, Ok(()))?;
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
                    self.record::<()>(db, inventory, id, media, None, Err(error))?;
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
        inventory: &Inventory<'a>,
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
                    let mut counts = inventory.results();
                    counts.complete = false;
                    counts.active_file = Some(file_name.to_owned());
                    self.emit_phase(
                        IndexPhase::Reading {
                            kind: media,
                            file: Some(file_name.to_owned()),
                        },
                        counts,
                        publish,
                    );
                }
            }
            BatchStage::Embedding => {
                let mut counts = inventory.results();
                counts.complete = false;
                if !first_name.is_empty() {
                    counts.active_file = Some(first_name.to_owned());
                }
                let phase = self.inference_phase(media);
                self.emit_phase(phase, counts, publish);
            }
            BatchStage::EmbeddingProgress { done, total } => {
                if self.last_publish.elapsed() >= Duration::from_millis(100) {
                    let mut counts = inventory.results();
                    counts.complete = false;
                    let pct = done.saturating_mul(100).checked_div(total).unwrap_or(0);
                    counts.active_file = if first_name.is_empty() {
                        Some(format!("{pct}%"))
                    } else {
                        Some(format!("{first_name} · {pct}%"))
                    };
                    let phase = self.inference_phase(media);
                    self.emit_phase(phase, counts, publish);
                }
            }
        }
    }

    fn encode_and_commit_batch(
        &mut self,
        db: &mut Index,
        inventory: &mut Inventory<'a>,
        media: MediaKind,
        items: Vec<(NodeId<'a>, PreparedFile)>,
        publish: &mut impl FnMut(Progress),
    ) -> Result<()> {
        ensure!(!self.cancel.load(Ordering::Relaxed), "Paused");
        // Release SQLite's `BEGIN IMMEDIATE` write lock before performing disk
        // decoding and HTTP inference so Atlas / Search never contend on SQLite.
        db.commit_batch()?;
        self.flush_slab_batch();
        self.pending_writes = 0;
        self.last_commit = Instant::now();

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
        let encoded_batch: Result<(Vec<Result<BatchEncoded>>, StageTiming)> = match media {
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
        let (encoded_results, timing) = match encoded_batch {
            Ok(pair) => pair,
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
                let errs = items
                    .iter()
                    .map(|_| Err(anyhow::anyhow!("{msg}")))
                    .collect();
                (errs, StageTiming::default())
            }
        };
        let committed = self.commit_encoded_items(db, inventory, media, items, encoded_results)?;
        self.record_timing(BatchTiming {
            kind: Some(media),
            files: committed,
            io_ms: timing.io_ms,
            infer_ms: timing.infer_ms,
        });
        db.begin_batch()?;
        Ok(())
    }

    fn commit_encoded_items(
        &mut self,
        db: &mut Index,
        inventory: &mut Inventory<'a>,
        media: MediaKind,
        items: Vec<(NodeId<'a>, PreparedFile)>,
        encoded_results: Vec<Result<BatchEncoded>>,
    ) -> Result<usize> {
        let mut committed = 0usize;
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
            let read = Some(prepared.version());
            if let Some(entry) = self.record(db, inventory, id, media, read, outcome)? {
                self.encoded_since_publish += 1;
                committed += 1;
                self.record_entry(entry);
                self.pending_writes += 1;
            }
        }
        db.commit_batch()?;
        self.flush_slab_batch();
        self.pending_writes = 0;
        self.last_commit = Instant::now();
        Ok(committed)
    }

    fn probe_batch_window(
        &mut self,
        db: &mut Index,
        warm: &WarmSnapshot,
        inventory: &mut Inventory<'a>,
        spec: WindowSpec,
    ) -> Result<ProbedWindow<'a>> {
        let pulled = inventory.next_batch(spec.window);
        let mut batches: Vec<Vec<(NodeId<'a>, PreparedFile)>> = Vec::new();
        let mut current: Vec<(NodeId<'a>, PreparedFile)> = Vec::with_capacity(spec.pull_limit);
        let mut current_bytes = 0_u64;
        let mut singles: Vec<NodeId<'a>> = Vec::new();

        for (id, _) in pulled {
            ensure!(!self.cancel.load(Ordering::Relaxed), "Paused");
            let path = self.tree.abs_path(id);
            let relative = path.strip_prefix(self.root)?;
            let probe = self.log.processing(relative, || {
                db.probe_file(&path, spec.media, self.policy, warm)
            })?;
            match probe {
                Ok(ProbeOutcome::CachedHit) => {
                    self.record(db, inventory, id, spec.media, None, Ok(()))?;
                    self.pending_writes += 1;
                }
                Ok(ProbeOutcome::CachedFailure(reason)) => {
                    inventory.record_file::<()>(
                        spec.media,
                        Err(anyhow::anyhow!(reason)),
                        || self.tree.path_from(self.top, id),
                    )?;
                    self.pending_writes += 1;
                }
                Ok(ProbeOutcome::ReusedRelated(entry)) => {
                    self.record(db, inventory, id, spec.media, None, Ok(()))?;
                    self.record_entry(entry);
                    self.pending_writes += 1;
                }
                Ok(ProbeOutcome::NeedsEncode(prepared)) => {
                    let file_bytes = u64::try_from(prepared.size).unwrap_or(u64::MAX);
                    let is_resumable = match spec.media {
                        MediaKind::Video => true,
                        MediaKind::Text => file_bytes > index::PASSAGE_CACHE_MIN,
                        MediaKind::Audio => file_bytes > AUDIO_RESUMABLE_MIN_BYTES,
                        MediaKind::Image => false,
                    };
                    if is_resumable {
                        singles.push(id);
                        continue;
                    }
                    let exceeds_bytes = spec.max_bytes.is_some_and(|cap| {
                        !current.is_empty() && current_bytes.saturating_add(file_bytes) > cap
                    });
                    if exceeds_bytes {
                        batches.push(std::mem::replace(
                            &mut current,
                            Vec::with_capacity(spec.pull_limit),
                        ));
                        current_bytes = 0;
                    }
                    current_bytes = current_bytes.saturating_add(file_bytes);
                    current.push((id, prepared));
                    if current.len() >= spec.pull_limit {
                        batches.push(std::mem::replace(
                            &mut current,
                            Vec::with_capacity(spec.pull_limit),
                        ));
                        current_bytes = 0;
                    }
                }
                Err(error) => {
                    self.record::<()>(db, inventory, id, spec.media, None, Err(error))?;
                }
            }
        }
        if !current.is_empty() {
            batches.push(current);
        }
        Ok(ProbedWindow { batches, singles })
    }

    fn probe_video_window(
        &mut self,
        db: &mut Index,
        warm: &WarmSnapshot,
        inventory: &mut Inventory<'a>,
    ) -> Result<Vec<(NodeId<'a>, PreparedFile)>> {
        let pulled = inventory.next_batch(VIDEO_PIPELINE_WINDOW);
        let mut videos = Vec::with_capacity(pulled.len());
        for (id, _) in pulled {
            ensure!(!self.cancel.load(Ordering::Relaxed), "Paused");
            let path = self.tree.abs_path(id);
            let relative = path.strip_prefix(self.root)?;
            let probe = self.log.processing(relative, || {
                db.probe_file(&path, MediaKind::Video, self.policy, warm)
            })?;
            match probe {
                Ok(ProbeOutcome::CachedHit) => {
                    self.record(db, inventory, id, MediaKind::Video, None, Ok(()))?;
                    self.pending_writes += 1;
                }
                Ok(ProbeOutcome::CachedFailure(reason)) => {
                    inventory.record_file::<()>(
                        MediaKind::Video,
                        Err(anyhow::anyhow!(reason)),
                        || self.tree.path_from(self.top, id),
                    )?;
                    self.pending_writes += 1;
                }
                Ok(ProbeOutcome::ReusedRelated(entry)) => {
                    self.record(db, inventory, id, MediaKind::Video, None, Ok(()))?;
                    self.record_entry(entry);
                    self.pending_writes += 1;
                }
                Ok(ProbeOutcome::NeedsEncode(prepared)) => {
                    videos.push((id, prepared));
                }
                Err(error) => {
                    self.record::<()>(db, inventory, id, MediaKind::Video, None, Err(error))?;
                }
            }
        }
        Ok(videos)
    }

    fn run_window_singles(
        &mut self,
        db: &mut Index,
        inventory: &mut Inventory<'a>,
        media: MediaKind,
        singles: &[NodeId<'a>],
        publish: &mut impl FnMut(Progress),
    ) -> Result<()> {
        for (idx, &id) in singles.iter().enumerate() {
            if self.is_priority_stale() {
                inventory.push_front_batch(media, singles[idx..].iter().copied());
                break;
            }
            self.run_resumable_single(db, inventory, id, media, publish)?;
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "generic prefetch coordinator spanning all homogeneous batch media kinds"
    )]
    fn run_pipelined_window<D: Send>(
        &mut self,
        db: &mut Index,
        inventory: &mut Inventory<'a>,
        media: MediaKind,
        mut window: ProbedWindow<'a>,
        decode: impl Fn(&[BatchInput<'_>]) -> Result<(D, u64)> + Send,
        embed: impl Fn(
            &Actor<LiveBackend>,
            D,
            &Arc<AtomicBool>,
            &mut dyn FnMut(BatchStage<'_>),
        ) -> Result<(Vec<Result<BatchEncoded>>, u64)>,
        publish: &mut impl FnMut(Progress),
    ) -> Result<()> {
        if window.batches.len() <= 1 {
            if let Some(single_batch) = window.batches.pop() {
                self.encode_and_commit_batch(db, inventory, media, single_batch, publish)?;
            }
            return self.run_window_singles(db, inventory, media, &window.singles, publish);
        }
        ensure!(!self.cancel.load(Ordering::Relaxed), "Paused");
        db.commit_batch()?;
        self.flush_slab_batch();
        self.pending_writes = 0;
        self.last_commit = Instant::now();

        let cancel = self.cancel;
        let prepare = move |items: &Vec<(NodeId<'a>, PreparedFile)>| {
            let inputs: Vec<BatchInput<'_>> = items
                .iter()
                .map(|(_, prepared)| BatchInput {
                    prepared,
                    relative: Path::new(&prepared.key),
                })
                .collect();
            decode(&inputs)
        };
        let (left, outcome) = prefetched(window.batches, prepare, |items, decoded| {
            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
            self.consume_prefetched_batch(db, inventory, media, items, decoded, &embed, publish)?;
            Ok(!self.is_priority_stale())
        });
        outcome?;
        let mut returned: Vec<NodeId<'a>> = left.into_iter().flatten().map(|(id, _)| id).collect();
        if !returned.is_empty() || self.is_priority_stale() {
            returned.extend(window.singles);
            inventory.push_front_batch(media, returned.into_iter());
            return db.begin_batch();
        }
        db.begin_batch()?;
        self.run_window_singles(db, inventory, media, &window.singles, publish)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "shared consumer committing any pre-decoded media batch through the inference actor"
    )]
    fn consume_prefetched_batch<D>(
        &mut self,
        db: &mut Index,
        inventory: &mut Inventory<'a>,
        media: MediaKind,
        items: Vec<(NodeId<'a>, PreparedFile)>,
        decoded_res: Result<(D, u64)>,
        embed: &impl Fn(
            &Actor<LiveBackend>,
            D,
            &Arc<AtomicBool>,
            &mut dyn FnMut(BatchStage<'_>),
        ) -> Result<(Vec<Result<BatchEncoded>>, u64)>,
        publish: &mut impl FnMut(Progress),
    ) -> Result<()> {
        for (_, prepared) in &items {
            self.log.event(
                "encoding",
                json!({"path": prepared.key, "kind": media as u8}),
            )?;
        }
        let first_name = items
            .first()
            .map_or_default(|(id, _)| self.tree.name(*id).to_owned());
        let (decoded, io_ms) = decoded_res?;
        let actor = Arc::clone(&self.actor);
        let cancel = self.cancel;
        let mut emitted_reading = false;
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
        let (encoded_results, infer_ms) = match embed(&actor, decoded, cancel, &mut on_stage) {
            Ok(pair) => pair,
            Err(error) => {
                if error.downcast_ref::<ModelLoadError>().is_some()
                    || self.cancel.load(Ordering::Relaxed)
                {
                    return Err(error);
                }
                let msg = format!("{error:#}");
                let errs = items
                    .iter()
                    .map(|_| Err(anyhow::anyhow!("{msg}")))
                    .collect();
                (errs, 0)
            }
        };
        let committed = self.commit_encoded_items(db, inventory, media, items, encoded_results)?;
        self.record_timing(BatchTiming {
            kind: Some(media),
            files: committed,
            io_ms,
            infer_ms,
        });
        let mut counts = inventory.results();
        counts.complete = false;
        if !first_name.is_empty() {
            counts.active_file = Some(first_name);
        }
        let phase = self.inference_phase(media);
        self.emit_phase(phase, counts, publish);
        Ok(())
    }

    fn run_pipelined_video_files(
        &mut self,
        db: &mut Index,
        inventory: &mut Inventory<'a>,
        videos: Vec<(NodeId<'a>, PreparedFile)>,
        publish: &mut impl FnMut(Progress),
    ) -> Result<()> {
        ensure!(!self.cancel.load(Ordering::Relaxed), "Paused");
        db.commit_batch()?;
        self.flush_slab_batch();
        self.pending_writes = 0;
        self.last_commit = Instant::now();

        let cancel = self.cancel;
        let media_vectors_enabled = self.policy.media_vectors_enabled;
        let decode = |(_, prepared): &(NodeId<'a>, PreparedFile)| {
            encoder::decode_video_for_index(
                &prepared.path,
                Path::new(&prepared.key),
                media_vectors_enabled,
                cancel,
            )
        };
        let (left, outcome) = prefetched(videos, decode, |(id, prepared), decoded| {
            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
            self.consume_prefetched_video(db, inventory, id, &prepared, decoded, publish)?;
            Ok(!self.is_priority_stale())
        });
        outcome?;
        let left_ids = left.into_iter().map(|(id, _)| id);
        inventory.push_front_batch(MediaKind::Video, left_ids.collect::<Vec<_>>().into_iter());
        db.begin_batch()
    }

    fn emit_video_progress(
        &mut self,
        inventory: &Inventory<'a>,
        file_name: &str,
        done: usize,
        total: usize,
        publish: &mut impl FnMut(Progress),
    ) {
        if total == 0 || self.last_publish.elapsed() >= Duration::from_millis(100) {
            let phase = self.inference_phase(MediaKind::Video);
            self.emit_phase(phase, inventory.processing(file_name, done, total), publish);
        }
    }

    fn consume_prefetched_video(
        &mut self,
        db: &mut Index,
        inventory: &mut Inventory<'a>,
        id: NodeId<'a>,
        prepared: &PreparedFile,
        decoded_res: Result<(DecodedVideoFile, u64)>,
        publish: &mut impl FnMut(Progress),
    ) -> Result<()> {
        let relative = Path::new(&prepared.key);
        let file_name = self.tree.name(id);
        let read = Some(prepared.version());
        self.log.event(
            "encoding",
            json!({"path": prepared.key, "kind": MediaKind::Video as u8}),
        )?;

        let (decoded, io_ms) = match decoded_res {
            Ok(pair) => pair,
            Err(error) => {
                if self.cancel.load(Ordering::Relaxed) {
                    return Err(error);
                }
                let _recorded =
                    self.record::<()>(db, inventory, id, MediaKind::Video, read, Err(error))?;
                return Ok(());
            }
        };

        let actor = Arc::clone(&self.actor);
        let log = self.log;
        let settings = self.settings;
        let mut infer_ms = 0_u64;
        let outcome = log.processing(relative, || {
            db.checkpoint(&prepared.path, MediaKind::Video, self.policy, |source| {
                let (file, cache) = source.into_parts();
                let current = file.metadata()?;
                ensure!(
                    current.len() == decoded.opened.len()
                        && current.modified().ok() == decoded.opened.modified().ok(),
                    "File changed during indexing"
                );
                self.emit_video_progress(inventory, file_name, 0, 0, publish);
                let cancel = self.cancel;
                let (encoded, elapsed) = encoder::embed_decoded_video_file(
                    &actor,
                    &cache,
                    decoded,
                    settings,
                    relative,
                    cancel,
                    log,
                    |d, t| self.emit_video_progress(inventory, file_name, d, t, publish),
                )?;
                infer_ms = elapsed;
                Ok(encoded)
            })
        })?;
        if let Err(error) = &outcome
            && (error.downcast_ref::<ModelLoadError>().is_some()
                || self.cancel.load(Ordering::Relaxed))
        {
            return Err(anyhow::anyhow!("{error:#}"));
        }
        if let Some(Some(entry)) =
            self.record(db, inventory, id, MediaKind::Video, read, outcome)?
        {
            self.encoded_since_publish += 1;
            self.record_timing(BatchTiming {
                kind: Some(MediaKind::Video),
                files: 1,
                io_ms,
                infer_ms,
            });
            self.record_entry(entry);
            self.flush_slab_batch();
        }
        Ok(())
    }

    fn drain_pipelined_kind(
        &mut self,
        db: &mut Index,
        warm: &WarmSnapshot,
        inventory: &mut Inventory<'a>,
        kind: MediaKind,
        publish: &mut impl FnMut(Progress),
    ) -> Result<bool> {
        let cancel = self.cancel;
        match kind {
            MediaKind::Image if self.policy.media_vectors_enabled => {
                let window = self.probe_batch_window(
                    db,
                    warm,
                    inventory,
                    WindowSpec {
                        media: MediaKind::Image,
                        window: IMAGE_PIPELINE_WINDOW,
                        pull_limit: MEDIA_PULL_BATCH,
                        max_bytes: None,
                    },
                )?;
                let vision_tokens = self.policy.image_vision_tokens;
                self.run_pipelined_window::<DecodedImageBatch>(
                    db,
                    inventory,
                    MediaKind::Image,
                    window,
                    move |inputs| {
                        encoder::decode_image_files_batch(inputs, vision_tokens, cancel, |_| {})
                    },
                    move |actor, decoded, cancel, on_stage| {
                        encoder::embed_decoded_image_batch(
                            actor,
                            decoded,
                            vision_tokens,
                            cancel,
                            on_stage,
                        )
                    },
                    publish,
                )?;
                Ok(true)
            }
            MediaKind::Text => {
                let window = self.probe_batch_window(
                    db,
                    warm,
                    inventory,
                    WindowSpec {
                        media: MediaKind::Text,
                        window: TEXT_PIPELINE_WINDOW,
                        pull_limit: TEXT_PULL_BATCH,
                        max_bytes: Some(TEXT_BATCH_MAX_BYTES),
                    },
                )?;
                self.run_pipelined_window::<DecodedTextBatch>(
                    db,
                    inventory,
                    MediaKind::Text,
                    window,
                    move |inputs| encoder::decode_text_files_batch(inputs, cancel, |_| {}),
                    |actor, decoded, cancel, on_stage| {
                        encoder::embed_decoded_text_batch(actor, decoded, cancel, on_stage)
                    },
                    publish,
                )?;
                Ok(true)
            }
            MediaKind::Audio if self.policy.media_vectors_enabled => {
                let window = self.probe_batch_window(
                    db,
                    warm,
                    inventory,
                    WindowSpec {
                        media: MediaKind::Audio,
                        window: AUDIO_PIPELINE_WINDOW,
                        pull_limit: MEDIA_PULL_BATCH,
                        max_bytes: None,
                    },
                )?;
                self.run_pipelined_window::<DecodedAudioBatch>(
                    db,
                    inventory,
                    MediaKind::Audio,
                    window,
                    move |inputs| encoder::decode_audio_files_batch(inputs, cancel, |_| {}),
                    |actor, decoded, cancel, on_stage| {
                        encoder::embed_decoded_audio_batch(actor, decoded, cancel, on_stage)
                    },
                    publish,
                )?;
                Ok(true)
            }
            MediaKind::Video if self.policy.media_vectors_enabled => {
                let mut videos = self.probe_video_window(db, warm, inventory)?;
                if videos.len() == 1
                    && let Some((id, _)) = videos.pop()
                {
                    self.run_resumable_single(db, inventory, id, MediaKind::Video, publish)?;
                } else if videos.len() > 1 {
                    self.run_pipelined_video_files(db, inventory, videos, publish)?;
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn drain_inventory(
        &mut self,
        db: &mut Index,
        warm: &WarmSnapshot,
        inventory: &mut Inventory<'a>,
        publish: &mut impl FnMut(Progress),
    ) -> Result<()> {
        loop {
            self.sync_priority(inventory);
            let Some(next_kind) = inventory.peek_kind() else {
                break;
            };
            ensure!(!self.cancel.load(Ordering::Relaxed), "Paused");
            if !self.drain_pipelined_kind(db, warm, inventory, next_kind, publish)? {
                let pull_limit = match next_kind {
                    MediaKind::Text => TEXT_PULL_BATCH,
                    MediaKind::Image | MediaKind::Audio => MEDIA_PULL_BATCH,
                    MediaKind::Video => 1,
                };
                let batch = inventory.next_batch(pull_limit);
                self.process_homogeneous_batch(db, warm, inventory, batch, publish)?;
            }
            self.maybe_commit(db)?;
            self.maybe_publish(inventory, publish);
        }
        Ok(())
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "build accepts the store, settings, folder policy, listing, cancellation, search listener, optional active-folder focus, and progress sink"
)]
pub(crate) fn build(
    store: &Path,
    settings: SearchSettings,
    folder_policy: &FolderIndexPolicy,
    tree: &Tree,
    root: &Path,
    cancel: &Arc<AtomicBool>,
    listening: &AtomicBool,
    priority: Option<&PriorityFocus>,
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
        super::slab_cache::record_pass_began(store, settings.profile, root);
        let media_vectors_enabled =
            settings.media_enabled && pack::media_installed_for(store, settings.profile);
        let policy = CheckPolicy::from_settings(settings, media_vectors_enabled);
        let mut db = Index::open(store, settings.profile, root)?.with_cancel(Arc::clone(cancel));
        let warm = db.preload_warm(policy.ffmpeg_stamp)?;
        let actor = actor::for_store(store, settings);
        let mut inventory = Inventory::for_source(
            tree,
            top,
            store,
            folder_policy,
            log,
            cancel,
            |scanned, total| {
                publish(Progress {
                    encoded_delta: 0,
                    slab_changed: false,
                    timing: None,
                    phase: IndexPhase::Scanning { scanned, total },
                    counts: Results {
                        complete: false,
                        ..Results::default()
                    },
                    changes: Vec::new(),
                    removed: Vec::new(),
                });
            },
        )?;
        let mut counts = inventory.results();
        counts.complete = false;
        publish(Progress {
            encoded_delta: 0,
            slab_changed: false,
            timing: None,
            phase: IndexPhase::Checking,
            counts,
            changes: Vec::new(),
            removed: Vec::new(),
        });

        db.begin_batch()?;
        let mut ctx = BuildCtx {
            store,
            tree,
            top,
            root,
            settings,
            policy,
            actor,
            cancel,
            listening,
            priority,
            last_priority_dir: None,
            log,
            encoded_since_publish: 0,
            slab_changed_since_publish: false,
            pending_timing: None,
            last_phase: IndexPhase::Checking,
            changes: Vec::new(),
            pending_changes: Vec::new(),
            slab_batch: Vec::new(),
            pending_writes: 0,
            last_commit: Instant::now(),
            last_publish: Instant::now(),
        };
        ctx.drain_inventory(&mut db, &warm, &mut inventory, &mut publish)?;
        db.commit_batch()?;
        ctx.flush_slab_batch();
        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
        std::fs::read_dir(root)?;
        finalize_build(store, root, db, &inventory, ctx, &mut publish)
    })
}

fn finalize_build(
    store: &Path,
    root: &Path,
    mut db: Index,
    inventory: &Inventory<'_>,
    mut ctx: BuildCtx<'_>,
    publish: &mut impl FnMut(Progress),
) -> Result<()> {
    let pre_counts = inventory.results();
    if pre_counts.total >= 250 {
        let mut finalizing = pre_counts;
        finalizing.complete = false;
        ctx.emit_phase(IndexPhase::Finalizing, finalizing, publish);
    }
    for folder in &inventory.unreadable {
        db.keep_folder(folder)?;
    }
    let removed = db.reconcile()?;
    drop(db);
    super::slab_cache::record_pruned(store, ctx.settings.profile, root, &removed);
    let counts = inventory.results();
    ctx.log.event(
        "index_summary",
        json!({"indexed":counts.indexed,"ignored":counts.ignored,"excluded":counts.excluded,"skipped":counts.failed,"total":counts.total,"unreadable_directories":!inventory.unreadable.is_empty()}),
    )?;
    let slab_changed = ctx.slab_changed_since_publish || !removed.is_empty();
    publish(Progress {
        encoded_delta: ctx.encoded_since_publish,
        slab_changed,
        timing: ctx.pending_timing.take(),
        phase: IndexPhase::Finalizing,
        counts,
        changes: ctx.changes,
        removed,
    });
    Ok(())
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
            &FolderIndexPolicy::default(),
            &tree,
            &root,
            &cancel,
            &false.into(),
            None,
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
        actor::unload_store(&store, None);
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
            &FolderIndexPolicy::default(),
            &tree,
            &root,
            &cancel,
            &AtomicBool::new(true),
            None,
            |p| {
                assert!(
                    p.changes.is_empty(),
                    "warm files need no vector publication"
                );
                assert_eq!(p.encoded_delta, 0);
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
        let paused = build(
            &store,
            settings,
            &FolderIndexPolicy::default(),
            &tree,
            &root,
            &cancel,
            &cancel,
            None,
            |_| {
                cancel.store(true, Ordering::Relaxed);
            },
        )
        .unwrap_err();
        assert_eq!(paused.to_string(), "Paused");
        cancel.store(false, Ordering::Relaxed);
        assert!(
            build(
                &store,
                settings,
                &FolderIndexPolicy::default(),
                &tree,
                &root,
                &cancel,
                &cancel,
                None,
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

    #[test]
    fn batch_timing_accumulates_and_priority_focus_updates_cleanly() {
        let mut t = BatchTiming {
            kind: Some(MediaKind::Image),
            files: 4,
            io_ms: 180,
            infer_ms: 820,
        };
        t.accumulate(BatchTiming {
            kind: Some(MediaKind::Image),
            files: 4,
            io_ms: 220,
            infer_ms: 840,
        });
        assert_eq!(
            t,
            BatchTiming {
                kind: Some(MediaKind::Image),
                files: 8,
                io_ms: 400,
                infer_ms: 1660,
            }
        );

        let focus = PriorityFocus::default();
        assert_eq!(focus.snapshot(), None);
        focus.set(Some(PathBuf::from("/tmp/art/cover_art")));
        assert_eq!(focus.snapshot(), Some(PathBuf::from("/tmp/art/cover_art")));
        focus.set(None);
        assert_eq!(focus.snapshot(), None);
    }

    #[test]
    fn only_what_a_file_holds_is_kept_as_its_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let root = explorer::canonical(tmp.path()).unwrap().join("library");
        let store = root.with_file_name("store");
        std::fs::create_dir(&root).unwrap();
        let settings = SearchSettings::default();
        pack::create_sparse_installed(&store);
        pack::create_sparse_media_for(&store, settings.profile);
        for (name, bytes) in [
            ("empty.txt", &b" "[..]),
            ("latin.txt", b"\xe9t\xe9"),
            ("broken.png", b"\x89PNG\r\n\x1a\nnot a picture"),
            ("broken.wav", b"RIFF\x04\0\0\0WAVE"),
            ("broken.mkv", b"not a film"),
        ] {
            std::fs::write(root.join(name), bytes).unwrap();
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let tree = explorer::scan(&root, explorer::ScanOptions::default(), &cancel).unwrap();
        let mut last = None;
        build(
            &store,
            settings,
            &FolderIndexPolicy::default(),
            &tree,
            &root,
            &cancel,
            &false.into(),
            None,
            |progress| last = Some(progress.counts),
        )
        .unwrap();
        let counts = last.unwrap();
        assert_eq!(
            (counts.failed, counts.ignored, counts.total),
            (4, 1, 5),
            "{:?}",
            counts.details
        );

        let mut db = Index::open(&store, settings.profile, &root).unwrap();
        let policy = CheckPolicy::from_settings(settings, true);
        let warm = db.preload_warm(policy.ffmpeg_stamp).unwrap();
        let is_kept = |db: &mut Index, name: &str, warm: &WarmSnapshot, pol: CheckPolicy| {
            let path = root.join(name);
            let kind = MediaKind::from_path(&path);
            let probe = db.probe_file(&path, kind, pol, warm).unwrap();
            matches!(probe, ProbeOutcome::CachedFailure(_))
        };
        for name in [
            "empty.txt",
            "latin.txt",
            "broken.png",
            "broken.wav",
            "broken.mkv",
        ] {
            assert!(is_kept(&mut db, name, &warm, policy), "{name}");
        }
        let changed_stamp = match policy.ffmpeg_stamp {
            Some((len, mtime)) => Some((len + 1, mtime + 1)),
            None => Some((1234, 5678)),
        };
        let changed_policy = CheckPolicy {
            ffmpeg_stamp: changed_stamp,
            ..policy
        };
        let warm_changed = db.preload_warm(changed_stamp).unwrap();
        assert!(
            !is_kept(&mut db, "broken.mkv", &warm_changed, changed_policy),
            "installing or updating ffmpeg retries failed videos"
        );
    }

    #[test]
    fn disabling_a_modality_or_excluding_a_subfolder_prunes_stale_entries_on_reconcile() {
        let tmp = tempfile::tempdir().unwrap();
        let root = explorer::canonical(tmp.path()).unwrap();
        let store = root.join("store");
        let settings = SearchSettings::default();
        let profile = settings.profile;
        pack::create_sparse_installed(&store);
        pack::create_sparse_media_for(&store, profile);
        let kept_img = root.join("art").join("hero.png");
        let excluded_txt = root.join("art").join("hero_settings.txt");
        let excluded_dir_img = root.join("SteamLibrary").join("asset.png");
        std::fs::create_dir_all(kept_img.parent().unwrap()).unwrap();
        std::fs::create_dir_all(excluded_dir_img.parent().unwrap()).unwrap();
        std::fs::write(&kept_img, b"png").unwrap();
        std::fs::write(&excluded_txt, b"prompt settings").unwrap();
        std::fs::write(&excluded_dir_img, b"png").unwrap();

        let mut db = Index::open(&store, profile, &root).unwrap();
        let check_policy = CheckPolicy::from_settings(settings, true);
        for (path, kind) in [
            (&kept_img, MediaKind::Image),
            (&excluded_txt, MediaKind::Text),
            (&excluded_dir_img, MediaKind::Image),
        ] {
            db.checkpoint(path, kind, check_policy, |_| {
                Ok(encoder::EncodedFile::vectors_only(vec![0.5; WIDTH]))
            })
            .unwrap();
        }
        drop(db);

        let cancel = Arc::new(AtomicBool::new(false));
        let tree = explorer::scan(&root, explorer::ScanOptions::default(), &cancel).unwrap();
        let mut folder_policy = FolderIndexPolicy {
            text: false,
            ..FolderIndexPolicy::default()
        };
        assert!(folder_policy.exclude_subfolder("SteamLibrary"));
        let mut pruned = Vec::new();
        build(
            &store,
            settings,
            &folder_policy,
            &tree,
            &root,
            &cancel,
            &false.into(),
            None,
            |progress| pruned.extend(progress.removed),
        )
        .unwrap();

        let entries = index::library_entries(&store, profile, &root, &root).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].hit.path, kept_img);
        assert!(pruned.contains(&excluded_txt));
        assert!(pruned.contains(&excluded_dir_img));
    }

    struct Pass {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        store: PathBuf,
        settings: SearchSettings,
        policy: CheckPolicy,
    }

    impl Pass {
        fn of(files: &[&str]) -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let top = explorer::canonical(tmp.path()).unwrap();
            let (root, store) = (top.join("library"), top.join("store"));
            let settings = SearchSettings::default();
            pack::create_sparse_installed(&store);
            pack::create_sparse_media_for(&store, settings.profile);
            let policy = CheckPolicy::from_settings(settings, true);
            for file in files {
                let path = root.join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, file).unwrap();
            }
            Self {
                _tmp: tmp,
                root,
                store,
                settings,
                policy,
            }
        }

        fn index(&self) -> Index {
            Index::open(&self.store, self.settings.profile, &self.root).unwrap()
        }

        fn with_context(
            &self,
            tree: &Tree,
            cancel: &Arc<AtomicBool>,
            act: impl for<'a> FnOnce(&mut BuildCtx<'a>, &mut Inventory<'a>),
        ) {
            Journal::run(&self.store, "test", Some(&self.root), cancel, |log| {
                let mut ctx = BuildCtx {
                    store: &self.store,
                    tree,
                    top: tree.find_abs(&self.root).unwrap(),
                    root: &self.root,
                    settings: self.settings,
                    policy: self.policy,
                    actor: actor::for_store(&self.store, self.settings),
                    cancel,
                    listening: &false.into(),
                    priority: None,
                    last_priority_dir: None,
                    log,
                    encoded_since_publish: 0,
                    slab_changed_since_publish: false,
                    pending_timing: None,
                    last_phase: IndexPhase::Checking,
                    changes: Vec::new(),
                    pending_changes: Vec::new(),
                    slab_batch: Vec::new(),
                    pending_writes: 0,
                    last_commit: Instant::now(),
                    last_publish: Instant::now(),
                };
                let policy = FolderIndexPolicy::default();
                let mut inventory = Inventory::for_source(
                    tree,
                    ctx.top,
                    &self.store,
                    &policy,
                    log,
                    cancel,
                    |_, _| {},
                )?;
                act(&mut ctx, &mut inventory);
                Ok(())
            })
            .unwrap();
        }
    }

    #[cfg(unix)]
    impl Pass {
        fn store_all(&self, files: &[&str]) {
            let mut db = self.index();
            for file in files {
                let path = self.root.join(file);
                let kind = MediaKind::from_path(&path);
                db.checkpoint(&path, kind, self.policy, |_| {
                    Ok(encoder::EncodedFile::vectors_only(vec![0.5; WIDTH]))
                })
                .unwrap();
            }
        }

        fn run(&self, folder_policy: &FolderIndexPolicy) {
            let cancel = Arc::new(AtomicBool::new(false));
            let options = explorer::ScanOptions::default();
            let tree = explorer::scan(&self.root, options, &cancel).unwrap();
            build(
                &self.store,
                self.settings,
                folder_policy,
                &tree,
                &self.root,
                &cancel,
                &false.into(),
                None,
                |_| {},
            )
            .unwrap();
        }

        fn stored(&self) -> Vec<String> {
            let profile = self.settings.profile;
            let entries =
                index::library_entries(&self.store, profile, &self.root, &self.root).unwrap();
            let mut names: Vec<String> = entries
                .iter()
                .map(|entry| {
                    let inside = entry.hit.path.strip_prefix(&self.root).unwrap();
                    inside.to_string_lossy().replace('\\', "/")
                })
                .collect();
            names.sort();
            names
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_folder_keeps_what_it_holds_and_nothing_else() {
        use std::os::unix::fs::PermissionsExt as _;

        let files = ["a.png", "gone.png", "drafts/b.png", "locked/c.png"];
        let pass = Pass::of(&files);
        pass.store_all(&files);
        std::fs::remove_file(pass.root.join("gone.png")).unwrap();
        let mut folder_policy = FolderIndexPolicy::default();
        assert!(folder_policy.exclude_subfolder("drafts"));

        let locked = pass.root.join("locked");
        let allow = |mode| {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        allow(0o000);
        pass.run(&folder_policy);
        allow(0o755);
        assert_eq!(pass.stored(), ["a.png", "locked/c.png"]);

        allow(0o000);
        assert!(folder_policy.exclude_subfolder("locked"));
        pass.run(&folder_policy);
        allow(0o755);
        assert_eq!(pass.stored(), ["a.png"]);
    }

    #[test]
    fn a_file_still_being_copied_is_read_again_once_it_is_whole() {
        let pass = Pass::of(&["shot.png"]);
        let shot = pass.root.join("shot.png");
        let cancel = Arc::new(AtomicBool::new(false));
        let options = explorer::ScanOptions::default();
        let tree = explorer::scan(&pass.root, options, &cancel).unwrap();
        let mut db = pass.index();
        let warm = db.preload_warm(pass.policy.ffmpeg_stamp).unwrap();
        let read = db
            .probe_file(&shot, MediaKind::Image, pass.policy, &warm)
            .unwrap();
        let ProbeOutcome::NeedsEncode(half) = read else {
            panic!("it has not been read");
        };
        image::RgbImage::new(8, 8).save(&shot).unwrap();

        pass.with_context(&tree, &cancel, |ctx, inventory| {
            let id = ctx.tree.find_abs(&shot).unwrap();
            assert_eq!(inventory.next_batch(1), [(id, MediaKind::Image)]);
            let cut_short = Undecodable::because("cut short");
            ctx.commit_encoded_items(
                &mut db,
                inventory,
                MediaKind::Image,
                vec![(id, half)],
                vec![Err(cut_short)],
            )
            .unwrap();
        });
        let warm = db.preload_warm(pass.policy.ffmpeg_stamp).unwrap();
        let again = db
            .probe_file(&shot, MediaKind::Image, pass.policy, &warm)
            .unwrap();
        assert!(matches!(again, ProbeOutcome::NeedsEncode(_)));
    }

    #[test]
    fn pipelined_windows_cover_multi_batch_text_audio_and_video_passes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = explorer::canonical(tmp.path()).unwrap().join("library");
        let store = root.with_file_name("store");
        std::fs::create_dir(&root).unwrap();
        let settings = SearchSettings::default();
        pack::create_sparse_installed(&store);
        pack::create_sparse_media_for(&store, settings.profile);

        let mut names = Vec::new();
        for i in 0..35 {
            let name = format!("empty_{i:02}.txt");
            std::fs::write(root.join(&name), b" ").unwrap();
            names.push(name);
        }
        for i in 0..5 {
            let name = format!("latin_{i:02}.txt");
            std::fs::write(root.join(&name), b"\xe9t\xe9").unwrap();
            names.push(name);
        }
        for i in 0..10 {
            let name = format!("broken_{i:02}.wav");
            std::fs::write(root.join(&name), b"RIFF\x04\0\0\0WAVE").unwrap();
            names.push(name);
        }
        for i in 0..5 {
            let name = format!("broken_{i:02}.mkv");
            std::fs::write(root.join(&name), b"not a film").unwrap();
            names.push(name);
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let tree = explorer::scan(&root, explorer::ScanOptions::default(), &cancel).unwrap();
        let mut last = None;
        build(
            &store,
            settings,
            &FolderIndexPolicy::default(),
            &tree,
            &root,
            &cancel,
            &false.into(),
            None,
            |progress| last = Some(progress.counts),
        )
        .unwrap();
        let counts = last.unwrap();
        assert_eq!((counts.failed, counts.ignored, counts.total), (20, 35, 55));

        let mut db = Index::open(&store, settings.profile, &root).unwrap();
        let policy = CheckPolicy::from_settings(settings, true);
        let warm = db.preload_warm(policy.ffmpeg_stamp).unwrap();
        for name in &names {
            let path = root.join(name);
            let kind = MediaKind::from_path(&path);
            let probe = db.probe_file(&path, kind, policy, &warm).unwrap();
            assert!(matches!(probe, ProbeOutcome::CachedFailure(_)), "{name}");
        }
    }
}
