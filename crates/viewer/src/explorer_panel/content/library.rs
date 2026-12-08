//! One background writer per viewer window. Folder listings come from the same
//! scan that populated the explorer, including refresh and watcher-driven scans.
mod controls;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::StreamExt as _;
use gpui_kit::Context;

use super::{ExplorerPanel, IndexEvent, storage::Remove};
use crate::search::{Results, library::Progress};
use crate::state::LibraryChange;

#[derive(Clone, Copy, Eq, PartialEq)]
enum QueueState {
    Pending,
    Current,
    Excluded,
}

struct Source {
    root: PathBuf,
    offline: bool,
    dismissed: bool,
    encoding: bool,
    queue: QueueState,
    counts: Option<Results>,
    error: Option<String>,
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
    pub(super) paused: bool,
    removing: bool,
    preferred: Option<PathBuf>,
    next: usize,
    deferred: Option<Remove>,
}
impl Library {
    pub(super) const fn new(paused: bool, executor: gpui_kit::BackgroundExecutor) -> Self {
        Self {
            executor,
            paused,
            removing: false,
            preferred: None,
            next: 0,
            deferred: None,
            sources: Vec::new(),
            active: None,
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
    fn status(&self) -> Option<String> {
        let active = self.active.as_ref()?;
        let name = active
            .root
            .file_name()
            .unwrap_or(active.root.as_os_str())
            .to_string_lossy();
        let source = self.sources.iter().find(|s| s.root == active.root)?;
        let Some(counts) = source.counts.as_ref() else {
            return Some(format!("Preparing {name}…"));
        };
        let done = counts.indexed + counts.failed;
        if counts.complete {
            return None;
        }
        let verb = if source.encoding {
            "Indexing"
        } else {
            "Checking"
        };
        let mut status = format!("{verb} {name} · {done} of {}", counts.total);
        if let Some(file) = &counts.active_file {
            status.push_str(" · ");
            status.push_str(file);
        }
        Some(status)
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
        library.active = Some(Active {
            root: root.clone(),
            stop: Arc::clone(&stop),
            listening: Arc::clone(&listening),
        });
        let profile = self.content.profile;
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        library
            .executor
            .spawn_with_priority(gpui_kit::Priority::Low, async move {
                let result = crate::search::library::build(
                    &store,
                    profile,
                    &tree,
                    &owner,
                    &stop,
                    &listening,
                    |progress| {
                        let _alive = tx.unbounded_send(Ok(Some(progress)));
                    },
                );
                let _done = tx.unbounded_send(result.map(|()| None).map_err(|e| format!("{e:#}")));
            })
            .detach();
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
            source.encoding = update.encoding;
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

    pub(super) fn requeue_library_for_audio(&mut self) {
        let library = &mut self.content.library;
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
                let profile = self.content.profile;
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
            Remove::Audio => {
                self.content.audio_installed = false;
            }
            Remove::AudioPartial | Remove::Partial | Remove::Thumbnails => {}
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
