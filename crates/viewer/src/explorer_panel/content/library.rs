//! One background writer per viewer window. Folder listings come from the same
//! scan that populated the explorer, including refresh and watcher-driven scans.
mod controls;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use gpui_kit::Context;

use super::{ExplorerPanel, IndexEvent, storage::Remove};
use crate::explorer_panel::grouped;
use crate::search::{BatchTiming, IndexPhase, PriorityFocus, Results, library::Progress};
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
    encoding: bool,
    queue: QueueState,
    phase: Option<IndexPhase>,
    run_started: Option<Instant>,
    recent_completions: VecDeque<(Instant, usize)>,
    recent_timings: VecDeque<TimingSample>,
    counts: Option<Results>,
    error: Option<String>,
}

impl Source {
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

    fn elapsed_text(&self) -> Option<String> {
        let secs = self.elapsed_at(Instant::now())?.as_secs_f64();
        (secs >= 1.0).then(|| format_eta(secs))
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

    fn eta_text(&self) -> Option<String> {
        let rate = self.files_per_sec()?;
        let counts = self.counts.as_ref()?;
        let done = counts.indexed + counts.failed;
        let remaining = counts.total.saturating_sub(done);
        if remaining == 0 {
            return None;
        }
        let secs = f64::from(u32::try_from(remaining).unwrap_or(u32::MAX)) / rate;
        Some(format_eta(secs))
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
fn format_eta(seconds: f64) -> String {
    let total_secs = seconds.clamp(1.0, 86_400.0 * 7.0).round() as u64;
    if total_secs < 60 {
        format!("{total_secs}s")
    } else if total_secs < 3600 {
        let mins = total_secs / 60;
        let secs = total_secs % 60;
        if secs == 0 {
            format!("{mins}m")
        } else {
            format!("{mins}m {secs}s")
        }
    } else {
        let hours = total_secs / 3600;
        let mins = (total_secs % 3600) / 60;
        if mins == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h {mins}m")
        }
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
}

impl Drop for Active {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub(super) struct Library {
    executor: gpui_kit::BackgroundExecutor,
    sources: Vec<Source>,
    active: Option<Active>,
    priority_focus: PriorityFocus,
    pub(super) paused: bool,
    removing: bool,
    preferred: Option<PathBuf>,
    next: usize,
    deferred: Option<Remove>,
}
impl Library {
    pub(super) fn new(paused: bool, executor: gpui_kit::BackgroundExecutor) -> Self {
        Self {
            executor,
            paused,
            removing: false,
            preferred: None,
            next: 0,
            deferred: None,
            sources: Vec::new(),
            active: None,
            priority_focus: PriorityFocus::default(),
        }
    }
    pub(super) fn roots(&self) -> impl Iterator<Item = &PathBuf> {
        self.sources.iter().map(|s| &s.root)
    }
    fn source(&mut self, root: &Path) -> Option<&mut Source> {
        self.sources.iter_mut().find(|s| s.root.as_path() == root)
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
    fn active_source(&self) -> Option<(&Active, &Source)> {
        let active = self.active.as_ref()?;
        let source = self.sources.iter().find(|s| s.root == active.root)?;
        if source.counts.as_ref().is_some_and(|c| c.complete) {
            return None;
        }
        Some((active, source))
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
                        counts.indexed + counts.failed,
                        counts.total,
                    )))
                }
            }
        }
    }

    fn status(&self) -> Option<String> {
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
            IndexPhase::LoadingModel { label, gpu } => {
                let device = if *gpu { "GPU" } else { "CPU" };
                Some(format!("Loading {label} ({device})…"))
            }
            IndexPhase::Finalizing => Some(format!("Finalizing {name}…")),
            IndexPhase::Checking => {
                let counts = source.counts.as_ref()?;
                let done = counts.indexed + counts.failed;
                Some(format!(
                    "Checking {name} · {} / {}",
                    grouped(done),
                    grouped(counts.total)
                ))
            }
            IndexPhase::Reading { kind, file } => {
                let counts = source.counts.as_ref()?;
                let done = counts.indexed + counts.failed;
                let mut text = format!(
                    "Reading {} · {} / {}",
                    kind.plural(),
                    grouped(done),
                    grouped(counts.total)
                );
                if let Some(file) = file.as_deref().or(counts.active_file.as_deref()) {
                    text.push_str(" · ");
                    text.push_str(file);
                }
                Some(text)
            }
            IndexPhase::Embedding { kind, .. } => {
                let counts = source.counts.as_ref()?;
                let done = counts.indexed + counts.failed;
                let mut text = format!(
                    "Indexing {} · {} / {}",
                    kind.plural(),
                    grouped(done),
                    grouped(counts.total)
                );
                let has_intra_pct = counts
                    .active_file
                    .as_deref()
                    .is_some_and(|f| f.ends_with('%'));
                if has_intra_pct && let Some(file) = counts.active_file.as_deref() {
                    text.push_str(" · ");
                    text.push_str(file);
                } else if let Some(rate) = source.files_per_sec() {
                    text.push_str(" · ");
                    text.push_str(&format_rate(rate));
                } else if let Some(file) = counts.active_file.as_deref() {
                    text.push_str(" · ");
                    text.push_str(file);
                }
                Some(text)
            }
        }
    }

    fn detail_tooltip(&self) -> Option<String> {
        let (active, source) = self.active_source()?;
        let name = active
            .root
            .file_name()
            .unwrap_or(active.root.as_os_str())
            .to_string_lossy();
        let phase_line = match source.phase.as_ref() {
            None => format!("{name} — Preparing index"),
            Some(IndexPhase::Scanning { scanned, total }) if *total > 0 => format!(
                "{name} — Scanning files ({} of {})",
                grouped(*scanned),
                grouped(*total)
            ),
            Some(IndexPhase::Scanning { .. }) => format!("{name} — Scanning files"),
            Some(IndexPhase::Checking) => format!("{name} — Checking cached files"),
            Some(IndexPhase::LoadingModel { label, gpu }) => {
                let device = if *gpu { "GPU" } else { "CPU" };
                format!("{name} — Starting {label} on {device}")
            }
            Some(IndexPhase::Reading { kind, .. }) => {
                format!("{name} — Reading & decoding {}", kind.plural())
            }
            Some(IndexPhase::Embedding { kind, gpu }) => {
                let device = if *gpu { "GPU" } else { "CPU" };
                format!("{name} — Embedding {} on {device}", kind.plural())
            }
            Some(IndexPhase::Finalizing) => format!("{name} — Finalizing index"),
        };
        let mut lines = vec![phase_line];
        if let Some(counts) = source.counts.as_ref()
            && counts.total > 0
        {
            let done = counts.indexed + counts.failed;
            let pct = percent(done, counts.total);
            let mut progress =
                format!("{} of {} ({pct:.0}%)", grouped(done), grouped(counts.total));
            if let Some(rate) = source.files_per_sec() {
                progress.push_str(" · ");
                progress.push_str(&format_rate(rate));
            }
            if let Some(eta) = source.eta_text() {
                progress.push_str(" · ~");
                progress.push_str(&eta);
                progress.push_str(" left");
            }
            if let Some(elapsed) = source.elapsed_text() {
                progress.push_str(" · ");
                progress.push_str(&elapsed);
                progress.push_str(" elapsed");
            }
            lines.push(progress);
            if let Some((io_ms, infer_ms)) = source.stage_ms_per_file(Instant::now())
                && (io_ms > 0 || infer_ms > 0)
            {
                lines.push(format!(
                    "Pipeline: I/O {io_ms} ms/file · Model {infer_ms} ms/file"
                ));
            }
            let active_file = match source.phase.as_ref() {
                Some(IndexPhase::Reading { file: Some(f), .. }) => Some(f.as_str()),
                _ => counts.active_file.as_deref(),
            };
            if let Some(file) = active_file {
                lines.push(format!("Current: {file}"));
            }
        }
        Some(lines.join("\n"))
    }
}

impl ExplorerPanel {
    pub(crate) fn indexing_paused(&self) -> bool {
        self.content.library.paused
    }

    /// Whether `path` belongs to a folder that can be re-indexed right now.
    pub(in crate::explorer_panel) fn can_reindex(&self, path: &Path, cx: &gpui_kit::App) -> bool {
        self.content.store.is_some()
            && self.content.installed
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
            source.queue = QueueState::Pending;
            source.error = None;
            source.dismissed = false;
            self.content.library.preferred = Some(root);
            self.schedule_library(cx);
            cx.notify();
        }
    }

    /// Points the background indexer at the folder currently open in the viewer
    /// so its files are indexed ahead of deeper background queues.
    pub(in crate::explorer_panel) fn sync_priority_focus(&self, cx: &gpui_kit::App) {
        let state = self.state.read(cx);
        let dir = state.explorer().and_then(|explorer| {
            let id = state.current().or_else(|| state.focus())?;
            let tree = explorer.tree();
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
                    library.sources.push(Source {
                        root: root.clone(),
                        offline: false,
                        dismissed: false,
                        encoding: false,
                        queue: QueueState::Pending,
                        phase: None,
                        run_started: None,
                        recent_completions: VecDeque::new(),
                        recent_timings: VecDeque::new(),
                        counts: None,
                        error: None,
                    });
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
        self.schedule_library(cx);
        cx.notify();
    }

    pub(super) fn schedule_library(&mut self, cx: &mut Context<Self>) {
        let library = &mut self.content.library;
        if library.paused || library.removing || !self.content.installed || library.active.is_some()
        {
            return;
        }
        let Some(store) = self.content.store.clone() else {
            return;
        };
        let available = |s: &Source| s.queue == QueueState::Pending && !s.offline;
        let count = library.sources.len();
        let preferred = library.preferred.take().and_then(|root| {
            library
                .sources
                .iter()
                .position(|s| s.root == root && available(s))
        });
        let Some(i) = preferred.or_else(|| {
            (0..count)
                .map(|n| (library.next + n) % count)
                .find(|&i| available(&library.sources[i]))
        }) else {
            return;
        };
        library.next = i + 1;
        let source = &mut library.sources[i];
        source.queue = QueueState::Current;
        source.phase = None;
        source.run_started = Some(Instant::now());
        source.recent_completions.clear();
        source.recent_timings.clear();
        source.counts = None;
        source.error = None;
        let Some(explorer) = self.state.read(cx).explorer() else {
            return;
        };
        let tree = Arc::clone(explorer.tree());
        let root = source.root.clone();
        let owner = root.clone();
        let listening = Arc::new(AtomicBool::new(self.content.search_listening));
        let stop = Arc::new(AtomicBool::new(false));
        let priority = library.priority_focus.clone();
        library.active = Some(Active {
            root: root.clone(),
            stop: Arc::clone(&stop),
            listening: Arc::clone(&listening),
        });
        let settings = self.content.search_settings;
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        library
            .executor
            .spawn_with_priority(gpui_kit::Priority::Low, async move {
                let result = crate::search::library::build(
                    &store,
                    settings,
                    &tree,
                    &owner,
                    &stop,
                    &listening,
                    Some(&priority),
                    |progress| {
                        let _alive = tx.unbounded_send(Ok(Some(progress)));
                    },
                );
                let _done = tx.unbounded_send(result.map(|()| None).map_err(|e| format!("{e:#}")));
            })
            .detach();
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

    fn library_progress(&mut self, root: &Path, update: Progress, cx: &mut Context<Self>) {
        let Some(active) = &self.content.library.active else {
            return;
        };
        if active.stop.load(Ordering::Relaxed) {
            return;
        }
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
        if let Some(source) = self.content.library.source(root) {
            let now = Instant::now();
            source.encoding = update.encoding;
            source.phase = Some(update.phase);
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
                source.error = error;
            }
        }
        if let Some(remove) = self.content.library.deferred.take() {
            self.storage_operation(Some(remove), cx);
        } else {
            self.schedule_library(cx);
        }
        cx.notify();
    }

    pub(super) fn suspend_for_removal(&mut self, remove: &Remove) -> bool {
        let library = &mut self.content.library;
        library.removing = true;
        if library.active.is_some() {
            library.deferred = Some(remove.clone());
            library.stop();
            return true;
        }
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
    use super::*;

    #[test]
    fn activity_formatting_handles_eta_rate_and_percent_cleanly() {
        assert!((percent(0, 0) - 0.0).abs() < f32::EPSILON);
        assert!((percent(50, 200) - 25.0).abs() < 0.01);
        assert!((percent(250, 200) - 100.0).abs() < f32::EPSILON);
        assert_eq!(format_eta(14.4), "14s");
        assert_eq!(format_eta(120.0), "2m");
        assert_eq!(format_eta(125.0), "2m 5s");
        assert_eq!(format_eta(3660.0), "1h 1m");
        assert_eq!(format_rate(14.6), "15/s");
        assert_eq!(format_rate(3.25), "3.2/s");
    }

    #[test]
    fn rolling_rate_reports_live_speed_and_clears_when_stalled() {
        let mut src = Source {
            root: PathBuf::from("/tmp/lib"),
            offline: false,
            dismissed: false,
            encoding: true,
            queue: QueueState::Current,
            phase: None,
            run_started: Some(Instant::now()),
            recent_completions: VecDeque::new(),
            recent_timings: VecDeque::new(),
            counts: None,
            error: None,
        };
        let t0 = Instant::now();
        src.run_started = Some(t0);
        src.record_completions(t0, 5);
        src.record_completions(t0 + Duration::from_secs(2), 15);
        src.record_timing(
            t0 + Duration::from_secs(2),
            BatchTiming {
                kind: Some(crate::search::MediaKind::Image),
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
        // Once > 4s pass with no completions, stale rate clears so active filename shows instead.
        assert!(
            src.files_per_sec_at(t0 + Duration::from_secs(7)).is_none(),
            "stale window must hide misleading throughput"
        );
    }
}
