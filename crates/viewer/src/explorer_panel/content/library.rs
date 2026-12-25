//! One background writer per viewer window. Folder listings come from the same
//! scan that populated the explorer, including refresh and watcher-driven scans.
mod controls;
mod monitor;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use gpui_kit::{AppContext as _, Context};

use super::{DoneGuard, ExplorerPanel, IndexEvent, WorkerBarrier, WorkerDone, storage::Remove};
use crate::explorer_panel::grouped;
use crate::search::{
    BatchTiming, FolderIndexPolicy, IndexPhase, MediaKind, PriorityFocus, Results,
    library::Progress,
};
use crate::state::LibraryChange;

/// Linear progress bar state for sidebar footer background activity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::explorer_panel) enum ActivityBar {
    Indeterminate,
    Determinate(f32),
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum QueueState {
    Pending,
    Current,
    Excluded,
}

/// Rolling window used to compute live indexing throughput and pipeline split.
const RATE_WINDOW: Duration = Duration::from_secs(30);

/// If no file has finished within this window (e.g., while embedding a large
/// document or video), hide the stale rate and show live active-file progress.
const RATE_STALE_AFTER: Duration = Duration::from_secs(4);

const INDEX_MOVED_THROTTLE: Duration = Duration::from_secs(1);

#[derive(Clone, Copy)]
struct TimingSample {
    at: Instant,
    files: usize,
    io_ms: u64,
    infer_ms: u64,
}

struct Source {
    root: PathBuf,
    offline: bool,
    dismissed: bool,
    queue: QueueState,
    phase: Option<IndexPhase>,
    /// The device the last phase that named one runs on. Reading between
    /// two batches names none.
    gpu: bool,
    run_started: Option<Instant>,
    recent_completions: VecDeque<(Instant, usize)>,
    recent_timings: VecDeque<TimingSample>,
    counts: Option<Results>,
    error: Option<String>,
}

impl Source {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            offline: false,
            dismissed: false,
            queue: QueueState::Pending,
            phase: None,
            gpu: true,
            run_started: None,
            recent_completions: VecDeque::new(),
            recent_timings: VecDeque::new(),
            counts: None,
            error: None,
        }
    }

    /// Waits for its turn again, with nothing said about the last one.
    fn requeue(&mut self) {
        self.queue = QueueState::Pending;
        self.error = None;
        self.dismissed = false;
    }

    fn enter_phase(&mut self, phase: IndexPhase) {
        if let IndexPhase::Embedding { gpu, .. } | IndexPhase::LoadingModel { gpu, .. } = phase {
            self.gpu = gpu;
        }
        self.phase = Some(phase);
    }

    fn record_completions(&mut self, now: Instant, delta: usize) {
        if delta == 0 {
            return;
        }
        self.recent_completions.push_back((now, delta));
        while self
            .recent_completions
            .front()
            .is_some_and(|&(ts, _)| now.saturating_duration_since(ts) > RATE_WINDOW)
        {
            self.recent_completions.pop_front();
        }
    }

    fn record_timing(&mut self, now: Instant, sample: BatchTiming) {
        if sample.files == 0 && sample.io_ms == 0 && sample.infer_ms == 0 {
            return;
        }
        self.recent_timings.push_back(TimingSample {
            at: now,
            files: sample.files,
            io_ms: sample.io_ms,
            infer_ms: sample.infer_ms,
        });
        while self
            .recent_timings
            .front()
            .is_some_and(|s| now.saturating_duration_since(s.at) > RATE_WINDOW)
        {
            self.recent_timings.pop_front();
        }
    }

    fn elapsed_at(&self, now: Instant) -> Option<Duration> {
        let started = self.run_started?;
        Some(now.saturating_duration_since(started))
    }

    fn percent_done(&self) -> Option<f32> {
        match self.phase.as_ref() {
            Some(IndexPhase::Scanning { scanned, total }) if *total > 0 => {
                Some(percent(*scanned, *total))
            }
            Some(
                IndexPhase::Checking | IndexPhase::Reading { .. } | IndexPhase::Embedding { .. },
            ) => {
                let counts = self.counts.as_ref()?;
                (counts.total > 0).then(|| percent(counts.done(), counts.total))
            }
            _ => None,
        }
    }

    fn active_file_label(&self) -> Option<String> {
        match self.phase.as_ref() {
            Some(IndexPhase::Reading { file: Some(f), .. }) => Some(f.clone()),
            _ => self.counts.as_ref().and_then(|c| c.active_file.clone()),
        }
    }

    fn phase_summary(&self) -> String {
        match self.phase.as_ref() {
            None => "Preparing index".into(),
            Some(IndexPhase::Scanning { .. }) => "Scanning files".into(),
            Some(IndexPhase::Checking) => "Checking cached files".into(),
            Some(IndexPhase::LoadingModel { label, gpu }) => {
                format!("Loading {label} · {}", device(*gpu))
            }
            Some(IndexPhase::Reading { kind, .. }) => format!("Reading {}", kind.plural()),
            Some(IndexPhase::Embedding { kind, gpu }) => {
                format!("Indexing {} · {}", kind.plural(), device(*gpu))
            }
            Some(IndexPhase::Finalizing) => "Finalizing index".into(),
        }
    }

    /// Compact live telemetry line shown on row 2 of the sidebar activity footer.
    fn telemetry_line(&self, now: Instant) -> Option<String> {
        let elapsed = self
            .elapsed_at(now)
            .map(|d| d.as_secs_f64())
            .filter(|&s| s >= 1.0)
            .map(format_duration);
        let intra_file = self
            .counts
            .as_ref()
            .and_then(|c| c.active_file.as_deref())
            .filter(|f| f.ends_with('%'));

        if let Some(active) = intra_file {
            return Some(match elapsed {
                Some(el) => format!("{active} · {el} elapsed"),
                None => active.to_owned(),
            });
        }

        let mut parts: Vec<String> = Vec::with_capacity(3);
        if let Some(rate) = self.files_per_sec_at(now) {
            parts.push(format_rate(rate));
            if let Some(el) = elapsed {
                parts.push(format!("{el} elapsed"));
            }
            if let Some(eta) = self.eta_at(now) {
                parts.push(format!("~{eta} left"));
            }
        } else {
            if let Some(el) = elapsed {
                parts.push(format!("{el} elapsed"));
            }
            if let Some(file) = self.active_file_label() {
                parts.push(file);
            }
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    /// Average I/O and inference milliseconds per encoded file over the rolling window.
    fn stage_ms_per_file(&self, now: Instant) -> Option<(u64, u64)> {
        let mut files = 0usize;
        let mut io_ms = 0u64;
        let mut infer_ms = 0u64;
        for sample in &self.recent_timings {
            if now.saturating_duration_since(sample.at) <= RATE_WINDOW {
                files = files.saturating_add(sample.files);
                io_ms = io_ms.saturating_add(sample.io_ms);
                infer_ms = infer_ms.saturating_add(sample.infer_ms);
            }
        }
        let denom = u64::try_from(files).ok().filter(|&n| n > 0)?;
        Some((io_ms / denom, infer_ms / denom))
    }

    fn files_per_sec_at(&self, now: Instant) -> Option<f64> {
        let &(last_ts, _) = self.recent_completions.back()?;
        if now.saturating_duration_since(last_ts) > RATE_STALE_AFTER {
            return None;
        }
        let mut window_files = 0usize;
        let mut oldest = last_ts;
        for &(ts, delta) in &self.recent_completions {
            if now.saturating_duration_since(ts) <= RATE_WINDOW {
                if window_files == 0 {
                    oldest = ts;
                }
                window_files += delta;
            }
        }
        if window_files < 3 {
            return None;
        }
        let span = now
            .saturating_duration_since(oldest)
            .max(Duration::from_millis(1000));
        let encoded = f64::from(u32::try_from(window_files).unwrap_or(u32::MAX));
        let rate = encoded / span.as_secs_f64();
        (rate >= 0.1).then_some(rate)
    }

    fn files_per_sec(&self) -> Option<f64> {
        self.files_per_sec_at(Instant::now())
    }

    fn eta_at(&self, now: Instant) -> Option<String> {
        let rate = self.files_per_sec_at(now)?;
        let counts = self.counts.as_ref()?;
        let done = counts.done();
        let remaining = counts.total.saturating_sub(done);
        if remaining == 0 {
            return None;
        }
        let secs = f64::from(u32::try_from(remaining).unwrap_or(u32::MAX)) / rate;
        Some(format_duration(secs))
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "percentage is explicitly clamped to 0.0..=100.0"
)]
pub(in crate::explorer_panel) fn percent(done: usize, total: usize) -> f32 {
    if total == 0 {
        return 0.0;
    }
    let done = f64::from(u32::try_from(done).unwrap_or(u32::MAX));
    let total = f64::from(u32::try_from(total).unwrap_or(u32::MAX));
    ((done / total) * 100.0).clamp(0.0, 100.0) as f32
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "seconds is clamped to a finite non-negative ceiling"
)]
fn format_duration(seconds: f64) -> String {
    let total_secs = seconds.clamp(1.0, 86_400.0 * 30.0).round() as u64;
    if total_secs < 60 {
        format!("{total_secs}s")
    } else if total_secs < 3600 {
        let mins = total_secs / 60;
        let secs = total_secs % 60;
        if secs == 0 {
            format!("{mins}m")
        } else {
            format!("{mins}m {secs:02}s")
        }
    } else if total_secs < 86_400 {
        let hours = total_secs / 3600;
        let mins = (total_secs % 3600) / 60;
        if mins == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h {mins:02}m")
        }
    } else {
        let days = total_secs / 86_400;
        let hours = (total_secs % 86_400) / 3600;
        if hours == 0 {
            format!("{days}d")
        } else {
            format!("{days}d {hours}h")
        }
    }
}

const fn device(gpu: bool) -> &'static str {
    if gpu { "GPU" } else { "CPU" }
}

fn format_percent(pct: f32) -> String {
    if pct > 0.0 && pct < 10.0 {
        format!("{pct:.1}%")
    } else {
        format!("{pct:.0}%")
    }
}

fn format_rate(rate: f64) -> String {
    if rate >= 10.0 {
        format!("{rate:.0}/s")
    } else {
        format!("{rate:.1}/s")
    }
}

struct Active {
    root: PathBuf,
    stop: Arc<AtomicBool>,
    listening: Arc<AtomicBool>,
    done: Arc<WorkerDone>,
    last_index_moved: Option<Instant>,
    pass_changed: bool,
    _ticker: Option<gpui_kit::Task<()>>,
}

impl Drop for Active {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub(super) struct Library {
    executor: gpui_kit::BackgroundExecutor,
    sources: Vec<Source>,
    policies: BTreeMap<PathBuf, FolderIndexPolicy>,
    active: Option<Active>,
    priority_focus: PriorityFocus,
    pub(super) paused: bool,
    removing: bool,
    reloading: usize,
    clearing: HashMap<PathBuf, usize>,
    preferred: Option<PathBuf>,
    next: usize,
    /// Removals waiting for the worker to stop, in the order asked.
    deferred: VecDeque<Remove>,
}
impl Library {
    pub(super) fn new(
        paused: bool,
        policies: BTreeMap<PathBuf, FolderIndexPolicy>,
        executor: gpui_kit::BackgroundExecutor,
    ) -> Self {
        Self {
            executor,
            paused,
            policies,
            removing: false,
            reloading: 0,
            clearing: HashMap::new(),
            preferred: None,
            next: 0,
            deferred: VecDeque::new(),
            sources: Vec::new(),
            active: None,
            priority_focus: PriorityFocus::default(),
        }
    }
    pub(super) fn policy(&self, root: &Path) -> FolderIndexPolicy {
        self.policies.get(root).cloned().unwrap_or_default()
    }
    pub(super) fn set_policy(&mut self, root: &Path, policy: FolderIndexPolicy) {
        let clean = policy.sanitized();
        if clean.is_default() {
            self.policies.remove(root);
        } else {
            self.policies.insert(root.to_path_buf(), clean);
        }
    }
    fn next_schedulable_index(&mut self) -> Option<usize> {
        let count = self.sources.len();
        let preferred = self.preferred.as_deref().and_then(|root| {
            self.sources.iter().position(|s| {
                s.root == root
                    && s.queue == QueueState::Pending
                    && !s.offline
                    && !self.clearing.contains_key(&s.root)
            })
        });
        if preferred.is_some()
            || self
                .preferred
                .as_deref()
                .is_some_and(|root| !self.clearing.contains_key(root))
        {
            self.preferred = None;
        }
        let index = preferred.or_else(|| {
            (0..count).map(|n| (self.next + n) % count).find(|&i| {
                let s = &self.sources[i];
                s.queue == QueueState::Pending
                    && !s.offline
                    && !self.clearing.contains_key(&s.root)
                    && self.policy(&s.root).enabled
            })
        })?;
        self.next = index + 1;
        Some(index)
    }
    pub(super) fn has_source(&self, root: &Path) -> bool {
        self.sources.iter().any(|s| s.root.as_path() == root)
    }
    pub(super) fn roots(&self) -> impl Iterator<Item = &PathBuf> {
        self.sources.iter().map(|s| &s.root)
    }
    fn source(&mut self, root: &Path) -> Option<&mut Source> {
        self.sources.iter_mut().find(|s| s.root.as_path() == root)
    }
    /// The folder `root`, unless its index was deleted: it stays left out.
    fn included_source(&mut self, root: &Path) -> Option<&mut Source> {
        self.source(root)
            .filter(|source| source.queue != QueueState::Excluded)
    }
    pub(super) fn set_listening(&self, active: bool) {
        if let Some(active_job) = &self.active {
            active_job.listening.store(active, Ordering::Relaxed);
        }
    }
    fn stop(&self) {
        if let Some(active) = &self.active {
            active.stop.store(true, Ordering::Relaxed);
        }
    }
    pub(super) fn stop_before(&self, barrier: &WorkerBarrier) {
        self.stop();
        if let Some(active) = &self.active {
            barrier.register(Arc::clone(&active.done));
        }
    }
    pub(super) fn is_removing(&self) -> bool {
        self.removing || !self.deferred.is_empty()
    }
    pub(super) const fn begin_reload(&mut self) {
        self.reloading += 1;
    }
    pub(super) const fn end_reload(&mut self) {
        self.reloading -= 1;
    }
    fn active_source(&self) -> Option<(&Active, &Source)> {
        let active = self.active.as_ref()?;
        let source = self.sources.iter().find(|s| s.root == active.root)?;
        if source.counts.as_ref().is_some_and(|c| c.complete) {
            return None;
        }
        Some((active, source))
    }

    pub(super) fn is_actively_indexing(&self) -> bool {
        !self.paused && self.active_source().is_some()
    }

    fn has_unfinished_sources(&self) -> bool {
        self.sources.iter().any(|s| {
            !s.offline
                && s.queue != QueueState::Excluded
                && self.policy(&s.root).enabled
                && s.counts.as_ref().is_none_or(|c| !c.complete)
        })
    }

    /// Concise primary status line shown on row 1 of the sidebar activity footer
    /// (paired with row 2's live rate/elapsed/ETA telemetry strip).
    fn primary_status(&self) -> Option<String> {
        let (active, source) = self.active_source()?;
        let name = active
            .root
            .file_name()
            .unwrap_or(active.root.as_os_str())
            .to_string_lossy();
        let Some(phase) = source.phase.as_ref() else {
            return Some(format!("Preparing {name}…"));
        };
        match phase {
            IndexPhase::Scanning { scanned, total } if *total > 0 && *scanned > 0 => Some(format!(
                "Scanning {name} · {} / {}",
                grouped(*scanned),
                grouped(*total)
            )),
            IndexPhase::Scanning { .. } => Some(format!("Scanning {name}…")),
            IndexPhase::LoadingModel { .. } => Some(source.phase_summary()),
            IndexPhase::Finalizing => Some(format!("Finalizing {name}…")),
            IndexPhase::Checking => {
                let counts = source.counts.as_ref()?;
                let done = counts.done();
                Some(format!(
                    "Checking {name} · {} / {}",
                    grouped(done),
                    grouped(counts.total)
                ))
            }
            IndexPhase::Reading { kind, .. } => {
                let counts = source.counts.as_ref()?;
                let done = counts.done();
                Some(format!(
                    "Reading {} · {} / {}",
                    kind.plural(),
                    grouped(done),
                    grouped(counts.total)
                ))
            }
            IndexPhase::Embedding { kind, .. } => {
                let counts = source.counts.as_ref()?;
                let done = counts.done();
                Some(format!(
                    "Indexing {} · {} / {}",
                    kind.plural(),
                    grouped(done),
                    grouped(counts.total)
                ))
            }
        }
    }

    pub(super) fn progress_bar(&self) -> Option<ActivityBar> {
        if self.paused {
            return None;
        }
        let (_, source) = self.active_source()?;
        match source.phase.as_ref() {
            None
            | Some(
                IndexPhase::LoadingModel { .. }
                | IndexPhase::Finalizing
                | IndexPhase::Scanning { total: 0, .. },
            ) => Some(ActivityBar::Indeterminate),
            Some(IndexPhase::Scanning { scanned, total }) => {
                Some(ActivityBar::Determinate(percent(*scanned, *total)))
            }
            Some(
                IndexPhase::Checking | IndexPhase::Reading { .. } | IndexPhase::Embedding { .. },
            ) => {
                let counts = source.counts.as_ref()?;
                if counts.total == 0 {
                    Some(ActivityBar::Indeterminate)
                } else {
                    Some(ActivityBar::Determinate(percent(
                        counts.done(),
                        counts.total,
                    )))
                }
            }
        }
    }
}

impl ExplorerPanel {
    pub(crate) fn indexing_paused(&self) -> bool {
        self.content.library.paused
    }

    pub(crate) fn folder_index_policies(&self) -> BTreeMap<PathBuf, FolderIndexPolicy> {
        self.content.library.policies.clone()
    }

    pub(crate) fn folder_policy(&self, root: &Path) -> FolderIndexPolicy {
        self.content.library.policy(root)
    }

    pub(crate) fn set_folder_policy(
        &mut self,
        root: &Path,
        policy: FolderIndexPolicy,
        cx: &mut Context<Self>,
    ) {
        let clean = policy.sanitized();
        if self.content.library.policy(root) == clean {
            return;
        }
        let enabled = clean.enabled;
        self.content.library.set_policy(root, clean);
        if self
            .content
            .library
            .active
            .as_ref()
            .is_some_and(|a| a.root.as_path() == root)
        {
            self.content.library.stop();
        }
        if let Some(source) = self.content.library.source(root) {
            if enabled {
                source.requeue();
            } else {
                source.error = None;
                source.queue = QueueState::Pending;
            }
        }
        if enabled {
            self.content.library.preferred = Some(root.to_path_buf());
            self.schedule_library(cx);
        } else if self
            .content
            .library
            .preferred
            .as_deref()
            .is_some_and(|p| p == root)
        {
            self.content.library.preferred = None;
        }
        self.state.update(cx, |_, cx| cx.notify());
        cx.notify();
    }

    pub(crate) fn set_folder_enabled(
        &mut self,
        root: &Path,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        let mut policy = self.folder_policy(root);
        policy.enabled = enabled;
        self.set_folder_policy(root, policy, cx);
    }

    pub(crate) fn set_folder_kind(
        &mut self,
        root: &Path,
        kind: MediaKind,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        let mut policy = self.folder_policy(root);
        policy.set_kind(kind, enabled);
        self.set_folder_policy(root, policy, cx);
    }

    pub(crate) fn exclude_subfolder_from_index(
        &mut self,
        root: &Path,
        rel: &str,
        cx: &mut Context<Self>,
    ) {
        let mut policy = self.folder_policy(root);
        if policy.exclude_subfolder(rel) {
            self.set_folder_policy(root, policy, cx);
        }
    }

    pub(crate) fn include_subfolder_in_index(
        &mut self,
        root: &Path,
        rel: &str,
        cx: &mut Context<Self>,
    ) {
        let mut policy = self.folder_policy(root);
        if policy.include_subfolder(rel) {
            self.set_folder_policy(root, policy, cx);
        }
    }

    pub(crate) fn retry_folder_issues(&mut self, root: &Path, cx: &mut Context<Self>) {
        if !self.content.library.has_source(root) {
            return;
        }
        let Some(store) = self.content.store.clone() else {
            return;
        };
        let profile = self.content.search_settings.profile;
        let target = root.to_path_buf();
        *self
            .content
            .library
            .clearing
            .entry(target.clone())
            .or_insert(0) += 1;
        let barrier = WorkerBarrier::default();
        if self
            .content
            .library
            .active
            .as_ref()
            .is_some_and(|a| a.root.as_path() == root)
        {
            self.content.library.stop_before(&barrier);
        }
        barrier.seal();
        if let Some(source) = self.content.library.source(root) {
            source.counts = None;
            source.error = None;
        }
        let task = cx.background_spawn(async move {
            barrier.wait_all();
            crate::search::clear_folder_failures(&store, profile, &target)
                .map_err(|err| format!("{err:#}"))
        });
        let retry_root = root.to_path_buf();
        cx.spawn(async move |this, cx| {
            let cleared = task.await;
            let _alive = this.update(cx, |this, cx| {
                let still_clearing = match this.content.library.clearing.get_mut(&retry_root) {
                    Some(count) if *count > 1 => {
                        *count -= 1;
                        true
                    }
                    Some(_) => {
                        this.content.library.clearing.remove(&retry_root);
                        false
                    }
                    None => false,
                };
                if still_clearing {
                    return;
                }
                match cleared {
                    Ok(()) => {
                        if let Some(source) = this.content.library.source(&retry_root) {
                            source.counts = None;
                            source.error = None;
                        }
                        this.retry_folder(&retry_root, cx);
                    }
                    Err(err) => {
                        if let Some(source) = this.content.library.source(&retry_root) {
                            source.error = Some(err);
                        }
                        this.schedule_library(cx);
                    }
                }
                this.refresh_storage_quiet(cx);
            });
        })
        .detach();
    }

    /// Whether `path` belongs to a folder that can be re-indexed right now:
    /// nothing is indexed while paused.
    pub(in crate::explorer_panel) fn can_reindex(&self, path: &Path, cx: &gpui_kit::App) -> bool {
        self.content.store.is_some()
            && self.content.installed
            && !self.indexing_paused()
            && self.index_owner(path, cx).is_some()
    }

    /// Queues the owning root folder of `path` for an immediate re-index pass.
    pub(in crate::explorer_panel) fn reindex_folder(
        &mut self,
        path: &Path,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.index_owner(path, cx) else {
            return;
        };
        if let Some(source) = self.content.library.source(&root) {
            // Asked for by name, a folder left out is indexed again.
            source.requeue();
            self.content.library.preferred = Some(root);
            self.schedule_library(cx);
            cx.notify();
        }
    }

    /// Indexes `root` next: a failed pass's Retry and Resume.
    pub(super) fn retry_folder(&mut self, root: &Path, cx: &mut Context<Self>) {
        let library = &mut self.content.library;
        if let Some(source) = library.included_source(root) {
            source.requeue();
        }
        library.preferred = Some(root.to_owned());
        self.schedule_library(cx);
        cx.notify();
    }

    /// Moves `root` to the front of the indexing queue (and switches immediately
    /// if another folder is currently running).
    pub(super) fn prioritize_folder(&mut self, root: &Path, cx: &mut Context<Self>) {
        if let Some(source) = self.content.library.included_source(root) {
            source.requeue();
        }
        self.content.library.preferred = Some(root.to_path_buf());
        if self
            .content
            .library
            .active
            .as_ref()
            .is_some_and(|a| a.root.as_path() != root)
        {
            self.content.library.stop();
        } else {
            self.schedule_library(cx);
        }
        cx.notify();
    }

    /// Points the background indexer at the folder currently open in the viewer
    /// so its files are indexed ahead of deeper background queues.
    pub(in crate::explorer_panel) fn sync_priority_focus(&self, cx: &gpui_kit::App) {
        let state = self.state.read(cx);
        let dir = state.explorer().and_then(|explorer| {
            let tree = explorer.tree();
            let id = tree.node(state.current().or_else(|| state.focus())?)?;
            if tree.kind(id).is_folder() {
                Some(tree.abs_path(id))
            } else {
                tree.abs_path(id).parent().map(Path::to_path_buf)
            }
        });
        self.content.library.priority_focus.set(dir);
    }

    pub(in crate::explorer_panel) fn library_changed(
        &mut self,
        event: &LibraryChange,
        cx: &mut Context<Self>,
    ) {
        if self.content.store.is_none() {
            return;
        }
        let library = &mut self.content.library;
        match event {
            LibraryChange::Listed(root) => {
                if let Some(source) = library.source(root) {
                    source.offline = false;
                    if source.queue != QueueState::Excluded {
                        source.queue = QueueState::Pending;
                    }
                } else {
                    library.sources.push(Source::new(root.clone()));
                }
            }
            LibraryChange::Unavailable(path) => {
                if let Some(source) = library.source(path) {
                    source.offline = true;
                }
                if library.active.as_ref().is_some_and(|a| &a.root == path) {
                    library.stop();
                }
            }
            LibraryChange::Removed(path) => {
                library.sources.retain(|s| s.root.as_path() != path);
                if library.active.as_ref().is_some_and(|a| &a.root == path) {
                    library.stop();
                }
            }
        }
        crate::search::slab_cache::keep_slabs_of_open_folders(library.roots());
        self.schedule_library(cx);
        cx.notify();
    }

    pub(super) fn schedule_library(&mut self, cx: &mut Context<Self>) {
        let repairing = self.content.is_repairing();
        let Some(tree) = self
            .state
            .read(cx)
            .explorer()
            .map(|explorer| Arc::clone(explorer.tree()))
        else {
            return;
        };
        let library = &mut self.content.library;
        let held = library.paused || library.is_removing() || library.reloading > 0 || repairing;
        if held || !self.content.installed || library.active.is_some() {
            return;
        }
        let Some(store) = self.content.store.clone() else {
            return;
        };
        let Some(i) = library.next_schedulable_index() else {
            return;
        };
        let folder_policy = library.policy(&library.sources[i].root);
        let source = &mut library.sources[i];
        source.queue = QueueState::Current;
        source.phase = None;
        source.run_started = Some(Instant::now());
        source.recent_completions.clear();
        source.recent_timings.clear();
        source.counts = None;
        source.error = None;
        let root = source.root.clone();
        let owner = root.clone();
        let listening = Arc::new(AtomicBool::new(self.content.search_listening));
        let stop = Arc::new(AtomicBool::new(false));
        let worker_listening = Arc::clone(&listening);
        let worker_stop = Arc::clone(&stop);
        let done = Arc::new(WorkerDone::default());
        let worker_done = DoneGuard(Arc::clone(&done));
        let priority = library.priority_focus.clone();
        let settings = self.content.search_settings;
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        library
            .executor
            .spawn_with_priority(gpui_kit::Priority::Low, async move {
                let _done = worker_done;
                let result = crate::search::library::build(
                    &store,
                    settings,
                    &folder_policy,
                    &tree,
                    &owner,
                    &worker_stop,
                    &worker_listening,
                    Some(&priority),
                    |progress| {
                        let _alive = tx.unbounded_send(Ok(Some(progress)));
                    },
                );
                let _told = tx.unbounded_send(result.map(|()| None).map_err(|e| format!("{e:#}")));
            })
            .detach();
        let ticker = Self::spawn_elapsed_ticker(cx);
        self.content.library.active = Some(Active {
            root: root.clone(),
            stop: Arc::clone(&stop),
            listening: Arc::clone(&listening),
            done,
            last_index_moved: None,
            pass_changed: false,
            _ticker: Some(ticker),
        });
        self.sync_priority_focus(cx);
        cx.spawn(async move |this, cx| {
            loop {
                let event = rx
                    .next()
                    .await
                    .unwrap_or_else(|| Err("Index worker stopped unexpectedly".into()));
                let finished = !matches!(&event, Ok(Some(_)));
                if this
                    .update(cx, |this, cx| match event {
                        Ok(Some(progress)) => this.library_progress(&root, progress, cx),
                        done => this.library_finished(&root, done.err(), cx),
                    })
                    .is_err()
                    || finished
                {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn spawn_elapsed_ticker(cx: &mut Context<Self>) -> gpui_kit::Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let alive = this
                    .update(cx, |this, cx| {
                        if this.content.library.active.is_some() {
                            cx.notify();
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if !alive {
                    break;
                }
            }
        })
    }

    fn library_progress(&mut self, root: &Path, update: Progress, cx: &mut Context<Self>) {
        let now = Instant::now();
        let emit_index_moved = {
            let Some(active) = &mut self.content.library.active else {
                return;
            };
            if active.stop.load(Ordering::Relaxed) {
                return;
            }
            if update.slab_changed {
                active.pass_changed = true;
            }
            if update.counts.complete {
                let changed = active.pass_changed || !update.removed.is_empty();
                if changed {
                    active.last_index_moved = Some(now);
                }
                changed
            } else if update.slab_changed
                && active
                    .last_index_moved
                    .is_none_or(|prev| now.saturating_duration_since(prev) >= INDEX_MOVED_THROTTLE)
            {
                active.last_index_moved = Some(now);
                true
            } else {
                false
            }
        };
        if update.counts.complete {
            if !update.changes.is_empty() {
                cx.emit(IndexEvent::Committed(update.changes));
            }
            cx.emit(IndexEvent::Reconciled(
                crate::search::library::ReconcileDelta::Pruned(update.removed),
            ));
        } else if !update.changes.is_empty() {
            cx.emit(IndexEvent::Committed(update.changes));
        }
        if emit_index_moved {
            cx.emit(IndexEvent::IndexMoved);
        }
        if let Some(source) = self.content.library.source(root) {
            source.enter_phase(update.phase);
            if update.encoded_delta > 0 {
                source.record_completions(now, update.encoded_delta);
            }
            if let Some(timing) = update.timing {
                source.record_timing(now, timing);
            }
            source.counts = Some(update.counts);
        }
        cx.notify();
    }

    fn library_finished(&mut self, root: &Path, error: Option<String>, cx: &mut Context<Self>) {
        let cancelled = self
            .content
            .library
            .active
            .take()
            .is_some_and(|a| a.stop.load(Ordering::Relaxed));
        if let Some(source) = self.content.library.source(root) {
            source.phase = None;
            source.run_started = None;
            source.recent_completions.clear();
            source.recent_timings.clear();
            if cancelled {
                if source.queue != QueueState::Excluded {
                    source.queue = QueueState::Pending;
                }
            } else {
                // A notice dismissed was about an earlier pass.
                source.dismissed &= error.is_none();
                source.error = error;
            }
        }
        self.next_removal_or_index(cx);
        self.refresh_storage_quiet(cx);
        cx.notify();
    }

    /// Runs the next removal that waited for the worker, or indexes on.
    pub(super) fn next_removal_or_index(&mut self, cx: &mut Context<Self>) {
        if let Some(remove) = self.content.library.deferred.pop_front() {
            self.content.library.removing = false;
            self.storage_operation(Some(remove), cx);
        } else {
            self.schedule_library(cx);
        }
    }

    pub(super) fn suspend_for_removal(&mut self, remove: &Remove) -> bool {
        let library = &mut self.content.library;
        if library.active.is_some() || library.removing {
            library.deferred.push_back(remove.clone());
            library.stop();
            return true;
        }
        library.removing = true;
        false
    }

    pub(super) fn stop_active_library(&mut self) {
        self.content.library.stop();
    }

    pub(super) fn requeue_library_for_settings(&mut self) {
        let library = &mut self.content.library;
        library.stop();
        for source in &mut library.sources {
            if source.queue != QueueState::Excluded {
                source.queue = QueueState::Pending;
                source.error = None;
            }
        }
    }

    pub(super) fn reset_library_for_profile_switch(&mut self) {
        let library = &mut self.content.library;
        library.stop();
        for source in &mut library.sources {
            if source.queue != QueueState::Excluded {
                source.queue = QueueState::Pending;
            }
            source.phase = None;
            source.run_started = None;
            source.recent_completions.clear();
            source.recent_timings.clear();
            source.counts = None;
            source.error = None;
        }
    }

    pub(super) fn removal_finished(&mut self, action: &Remove, success: bool) {
        let library = &mut self.content.library;
        library.removing = false;
        if !success {
            return;
        }
        match action {
            Remove::Index(file) => {
                let profile = self.content.search_settings.profile;
                if let Some(store) = &self.content.store
                    && let Some(source) = library
                        .sources
                        .iter_mut()
                        .find(|s| crate::search::index_path(store, profile, &s.root) == *file)
                {
                    source.queue = QueueState::Excluded;
                    source.counts = None;
                    source.error = None;
                }
            }
            Remove::Model => {
                self.content.installed = false;
                for source in &mut library.sources {
                    if source.queue != QueueState::Excluded {
                        source.queue = QueueState::Pending;
                    }
                }
            }
            Remove::Media => {
                self.content.media_installed = false;
            }
            Remove::MediaPartial | Remove::Partial | Remove::Thumbnails => {}
        }
    }

    fn set_automatic(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.content.library.paused = !enabled;
        if enabled {
            self.schedule_library(cx);
        } else {
            self.content.library.stop();
        }
        self.state.update(cx, |_, cx| cx.notify()); // Persist the preference with the existing session.
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::TestAppContext;
    use gpui_kit::test::TestWindowExt as _;

    use super::super::tests::{Opened, REPAIR, download_nothing};
    use super::*;

    /// The panel of an app with one folder open, its model said to be
    /// installed and `prepare` applied to its indexing state.
    fn with_library(
        cx: &mut TestAppContext,
        check: impl FnOnce(&mut ExplorerPanel, &Path, &mut Context<ExplorerPanel>),
    ) {
        let (dir, store) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let root = explorer::canonical(dir.path()).unwrap();
        let session = crate::Session {
            search_dir: Some(store.path().to_owned()),
            ..crate::Session::default()
        };
        let (_, view) = crate::testing::open_app(cx, root.clone(), session);
        let panel = cx.read_entity(&view, |view, _| view.explorer().clone());
        panel.update(cx, |panel, cx| {
            panel.content.installed = true;
            assert!(panel.content.library.source(&root).is_some());
            check(panel, &root, cx);
        });
    }

    #[gpui_kit::test]
    fn a_dismissed_notice_does_not_hide_a_later_failure(cx: &mut TestAppContext) {
        with_library(cx, |panel, root, cx| {
            panel.content.library.paused = true;
            panel.content.library.source(root).unwrap().dismissed = true;
            panel.library_finished(root, None, cx);
            assert!(panel.content.library.source(root).unwrap().dismissed);
            panel.library_finished(root, Some("The disk is full".into()), cx);
            assert!(!panel.content.library.source(root).unwrap().dismissed);
        });
    }

    #[gpui_kit::test]
    fn a_folder_offers_to_index_unless_paused(cx: &mut TestAppContext) {
        let app = Opened::new(cx);
        for paused in [false, true] {
            let row = app.panel.update(cx, |panel, cx| {
                panel.content.installed = true;
                panel.content.library.paused = paused;
                let explorer = panel.state.read(cx).explorer().unwrap();
                explorer.rows()[0].index()
            });
            cx.update_window(app.handle, |_, window, cx| {
                window.render_frame(cx);
                window.right_click(("row", row), cx);
            })
            .unwrap();
            cx.run_until_parked();
            cx.update_window(app.handle, |_, window, cx| {
                window.render_frame(cx);
                let menu = window.within("popup-menu");
                let offered = menu.try_find_by_label("Re-index Folder").is_some();
                assert_eq!(offered, !paused);
                window.press("escape", cx);
            })
            .unwrap();
            cx.run_until_parked();
        }
    }

    #[gpui_kit::test]
    fn the_indexing_monitor_opens_index_settings(cx: &mut TestAppContext) {
        let app = Opened::new(cx);
        app.panel.update(cx, |panel, _| {
            let library = &mut panel.content.library;
            let root = library.sources[0].root.clone();
            library.active = Some(pass(&root));
        });
        for control in ["indexing-monitor-trigger", "monitor-open-settings"] {
            cx.update_window(app.handle, |_, window, cx| {
                window.render_frame(cx);
                window.click(control, cx);
            })
            .unwrap();
            cx.run_until_parked();
        }
        cx.update_window(app.handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.find("search-storage").visible());
        })
        .unwrap();
    }

    fn pass(root: &Path) -> Active {
        Active {
            root: root.to_owned(),
            stop: Arc::new(AtomicBool::new(false)),
            listening: Arc::new(AtomicBool::new(false)),
            done: Arc::new(WorkerDone::default()),
            last_index_moved: None,
            pass_changed: false,
            _ticker: None,
        }
    }

    #[gpui_kit::test]
    fn a_repair_waits_for_indexing_which_goes_on_after_it(cx: &mut TestAppContext) {
        let app = Opened::new(cx);
        app.install_model();
        let _held = app.refuse_installs_while_held(cx);
        app.panel.update(cx, |panel, cx| {
            let root = panel.content.library.sources[0].root.clone();
            panel.content.library.active = Some(pass(&root));
            panel.start_model_repair(cx);
            let stopped = panel.content.library.active.as_ref().unwrap();
            assert!(stopped.stop.load(Ordering::Relaxed));

            panel.content.installed = true;
            panel.library_finished(&root, None, cx);
            assert!(panel.content.library.active.is_none(), "it holds the model");
            panel.cancel_model_download(cx);
            assert!(panel.content.library.active.is_some(), "then it goes on");
        });
    }

    #[gpui_kit::test]
    fn a_repaired_model_indexes_the_folders_that_failed(cx: &mut TestAppContext) {
        with_library(cx, |panel, root, cx| {
            panel.content.library.paused = true;
            download_nothing(panel, REPAIR);
            let source = panel.content.library.source(root).unwrap();
            source.queue = QueueState::Current;
            source.error = Some("The model is damaged".into());
            let generation = panel.content.download_generation;
            panel.download_event(generation, Ok(None), cx);
            let source = panel.content.library.source(root).unwrap();
            assert_eq!(source.error, None);
            assert!(source.queue == QueueState::Pending);
        });
    }

    #[gpui_kit::test]
    fn a_new_setting_is_loaded_before_indexing_goes_on(cx: &mut TestAppContext) {
        let app = Opened::new(cx);
        app.panel.update(cx, |panel, cx| {
            let library = &mut panel.content.library;
            let root = library.sources[0].root.clone();
            library.active = Some(pass(&root));
            panel.content.installed = true;
            panel.select_compute_mode(crate::search::ComputeMode::Cpu, cx);
            panel.library_finished(&root, None, cx);
            assert!(panel.content.library.active.is_none(), "still unloading");
        });
        cx.run_until_parked();
        app.panel.read_with(cx, |panel, _| {
            let source = &panel.content.library.sources[0];
            assert!(source.queue == QueueState::Current, "then it had its turn");
        });
    }

    #[gpui_kit::test]
    fn a_repair_starts_once_the_pass_lets_go_of_the_model(cx: &mut TestAppContext) {
        with_library(cx, |panel, root, _| {
            let active = pass(root);
            let done = Arc::clone(&active.done);
            panel.content.library.active = Some(active);
            let barrier = WorkerBarrier::default();
            panel.content.library.stop_before(&barrier);
            barrier.seal();
            let (tell, told) = std::sync::mpsc::channel();
            let waiting = std::thread::spawn(move || {
                barrier.wait_all();
                tell.send(()).unwrap();
            });
            assert!(told.try_recv().is_err());
            drop(DoneGuard(done));
            told.recv().unwrap();
            waiting.join().unwrap();
        });
    }

    #[gpui_kit::test]
    fn removals_asked_for_while_indexing_all_run_in_turn(cx: &mut TestAppContext) {
        let indexes = tempfile::tempdir().unwrap();
        with_library(cx, |panel, root, cx| {
            let library = &mut panel.content.library;
            library.paused = true;
            library.active = Some(pass(root));
            for path in ["one.sqlite", "two.sqlite"] {
                assert!(panel.suspend_for_removal(&Remove::Index(indexes.path().join(path))));
            }
            assert_eq!(panel.content.library.deferred.len(), 2);
            panel.library_finished(root, None, cx);
            assert_eq!(panel.content.library.deferred.len(), 1, "one runs");
            panel.next_removal_or_index(cx);
            assert!(panel.content.library.deferred.is_empty(), "then the other");
            assert!(
                panel.suspend_for_removal(&Remove::Index(indexes.path().join("three.sqlite"))),
                "a removal while one is already running is deferred"
            );
            assert_eq!(panel.content.library.deferred.len(), 1);
        });
    }

    #[test]
    fn activity_formatting_handles_eta_rate_and_percent_cleanly() {
        assert!((percent(0, 0) - 0.0).abs() < f32::EPSILON);
        assert!((percent(50, 200) - 25.0).abs() < 0.01);
        assert!((percent(250, 200) - 100.0).abs() < f32::EPSILON);
        assert_eq!(format_duration(14.4), "14s");
        assert_eq!(format_duration(120.0), "2m");
        assert_eq!(format_duration(125.0), "2m 05s");
        assert_eq!(format_duration(3660.0), "1h 01m");
        assert_eq!(format_duration(93_600.0), "1d 2h");
        assert_eq!(format_rate(14.6), "15/s");
        assert_eq!(format_rate(3.25), "3.2/s");
    }

    #[test]
    fn rolling_rate_reports_live_speed_and_clears_when_stalled() {
        let t0 = Instant::now();
        let mut src = Source {
            run_started: Some(t0),
            counts: Some(Results {
                indexed: 20,
                total: 120,
                active_file: Some("IMG_0020.png".into()),
                ..Results::default()
            }),
            ..Source::new(PathBuf::from("/tmp/lib"))
        };
        src.enter_phase(IndexPhase::Embedding {
            kind: MediaKind::Image,
            gpu: true,
        });
        src.record_completions(t0, 5);
        src.record_completions(t0 + Duration::from_secs(2), 15);
        src.record_timing(
            t0 + Duration::from_secs(2),
            BatchTiming {
                kind: Some(MediaKind::Image),
                files: 4,
                io_ms: 200,
                infer_ms: 840,
            },
        );
        let live = src
            .files_per_sec_at(t0 + Duration::from_secs(2))
            .expect("active burst reports rolling throughput");
        assert!((live - 10.0).abs() < 0.1, "got {live}");
        assert_eq!(
            src.stage_ms_per_file(t0 + Duration::from_secs(2)),
            Some((50, 210))
        );
        assert_eq!(
            src.elapsed_at(t0 + Duration::from_secs(12)),
            Some(Duration::from_secs(12))
        );
        assert_eq!(
            src.telemetry_line(t0 + Duration::from_secs(2)).as_deref(),
            Some("10/s · 2s elapsed · ~10s left")
        );
        // Once > 4s pass with no completions, stale rate clears so active filename + elapsed show instead.
        assert!(
            src.files_per_sec_at(t0 + Duration::from_secs(7)).is_none(),
            "stale window must hide misleading throughput"
        );
        assert_eq!(
            src.telemetry_line(t0 + Duration::from_secs(7)).as_deref(),
            Some("7s elapsed · IMG_0020.png")
        );
    }

    #[gpui_kit::test]
    fn per_folder_policy_updates_and_retry_issues_work_through_explorer_panel(
        cx: &mut TestAppContext,
    ) {
        with_library(cx, |panel, root, cx| {
            panel.content.library.paused = true;
            assert!(panel.folder_policy(root).is_default());
            panel.set_folder_kind(root, MediaKind::Text, false, cx);
            assert!(!panel.folder_policy(root).text);
            assert!(panel.folder_policy(root).images);
            panel.exclude_subfolder_from_index(root, "SteamLibrary", cx);
            assert_eq!(
                panel.folder_policy(root).excluded_subfolders,
                ["SteamLibrary"]
            );
            panel.set_folder_enabled(root, false, cx);
            assert!(!panel.folder_policy(root).enabled);
            assert_eq!(panel.folder_index_policies().len(), 1);
            panel.include_subfolder_in_index(root, "SteamLibrary", cx);
            assert_eq!(
                panel.folder_policy(root).excluded_subfolders,
                Vec::<String>::new()
            );
            panel.retry_folder_issues(root, cx);
        });
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn disabling_folder_clears_preferred_and_retry_holds_scheduling_while_clearing(
        cx: &mut TestAppContext,
    ) {
        with_library(cx, |panel, root, cx| {
            panel.content.installed = true;
            panel.content.library.paused = true;
            panel.set_folder_kind(root, MediaKind::Text, false, cx);
            assert_eq!(panel.content.library.preferred.as_deref(), Some(root));

            panel.set_folder_enabled(root, false, cx);
            assert!(panel.content.library.preferred.is_none());
            assert!(panel.content.library.next_schedulable_index().is_none());

            panel.set_folder_enabled(root, true, cx);
            panel.content.library.paused = false;
            let active = pass(root);
            let done = Arc::clone(&active.done);
            panel.content.library.active = Some(active);
            panel.retry_folder_issues(root, cx);
            assert!(panel.content.library.clearing.contains_key(root));

            panel.library_finished(root, None, cx);
            assert!(
                panel.content.library.active.is_none(),
                "replacement pass must wait until failure clearing finishes"
            );

            let closed = root.join("not-an-open-root");
            panel.retry_folder_issues(&closed, cx);
            assert!(!panel.content.library.clearing.contains_key(&closed));

            drop(DoneGuard(done));
        });
        cx.run_until_parked();
    }
}
