//! Background library indexing, model downloads, and Index Settings storage
//! management. Search results themselves live full-width on the Stage
//! (`stage/search.rs`), keeping the sidebar purely for the file tree and filter.
mod library;
mod storage;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use futures::StreamExt as _;
use gpui_kit::{App, Context};

use super::ExplorerPanel;
use crate::search::{self, DownloadEvent, ModelProfile};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DownloadKind {
    Core(ModelProfile),
    Audio,
}

/// Live model download progress reported to both the sidebar footer and the
/// Stage Search non-blocking model banner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ModelDownloadState {
    Progress { bytes: u64, status: Option<String> },
    Error(String),
}

/// Completion signal for a background search worker thread holding a shared
/// model/index lease, waited on off the UI thread before destructive removal.
#[derive(Default)]
pub(crate) struct WorkerDone {
    finished: Mutex<bool>,
    cv: Condvar,
}

impl WorkerDone {
    pub(crate) fn mark_done(&self) {
        let mut done = self.finished.lock().unwrap_or_else(PoisonError::into_inner);
        *done = true;
        self.cv.notify_all();
    }

    pub(crate) fn is_done(&self) -> bool {
        *self.finished.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn wait(&self) {
        let mut done = self.finished.lock().unwrap_or_else(PoisonError::into_inner);
        while !*done {
            done = self.cv.wait(done).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

#[derive(Default)]
struct BarrierState {
    pending: Vec<Arc<WorkerDone>>,
    sealed: bool,
}

/// Collector passed through [`IndexEvent::StopSearch`] so Stage Search can
/// stop any active worker and hand back its completion handle before a
/// background removal or repair task runs.
///
/// GPUI delivers `cx.emit` effects asynchronously when the current update
/// flushes, so `wait_all` waits until the follow-up `cx.defer` seal fires
/// (strictly after all `StopSearch` subscribers have run) before draining the
/// registered handles.
#[derive(Clone, Default)]
pub(crate) struct WorkerBarrier {
    inner: Arc<(Mutex<BarrierState>, Condvar)>,
}

impl WorkerBarrier {
    /// Returns an already-sealed empty barrier for operations that do not stop
    /// search workers.
    pub(crate) fn sealed() -> Self {
        let barrier = Self::default();
        barrier.seal();
        barrier
    }

    pub(crate) fn register(&self, done: Arc<WorkerDone>) {
        let (lock, _) = &*self.inner;
        lock.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pending
            .push(done);
    }

    pub(crate) fn seal(&self) {
        let (lock, cv) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        state.sealed = true;
        cv.notify_all();
    }

    pub(crate) fn wait_all(&self) {
        let (lock, cv) = &*self.inner;
        let handles = {
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            while !state.sealed {
                state = cv.wait(state).unwrap_or_else(PoisonError::into_inner);
            }
            std::mem::take(&mut state.pending)
        };
        for done in handles {
            done.wait();
        }
    }
}

struct BarrierSeal(WorkerBarrier);

impl Drop for BarrierSeal {
    fn drop(&mut self) {
        self.0.seal();
    }
}

/// Indexing and model lifecycle events emitted by [`ExplorerPanel`] for
/// [`crate::stage::Stage`] to forward into Stage Search.
pub(crate) enum IndexEvent {
    Committed(Vec<search::Entry>),
    Reconciled(search::library::ReconcileDelta),
    StopSearch(WorkerBarrier),
    ModelState {
        profile: ModelProfile,
        installed: bool,
        audio_installed: bool,
        downloading_audio: bool,
        downloading: Option<ModelDownloadState>,
    },
}

struct DownloadJob {
    kind: DownloadKind,
    stop: Arc<AtomicBool>,
}

impl Drop for DownloadJob {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub(super) struct Content {
    library: library::Library,
    settings: Option<storage::Settings>,
    settings_generation: u64,
    store: Option<PathBuf>,
    thumbnail_cache_dir: Option<PathBuf>,
    profile: ModelProfile,
    configured_profile: Option<ModelProfile>,
    installed: bool,
    audio_installed: bool,
    download: Option<DownloadJob>,
    download_generation: u64,
    download_state: Option<ModelDownloadState>,
    search_listening: bool,
}

impl Content {
    pub(super) fn new(session: &crate::Session, cx: &mut Context<ExplorerPanel>) -> Self {
        let store = session.search_dir.clone();
        let profile = search::resolve_profile(store.as_deref(), session.model_profile);
        let installed = store
            .as_deref()
            .is_some_and(|dir| search::installed(dir, profile));
        let audio_installed = store.as_deref().is_some_and(search::audio_installed);
        Self {
            library: library::Library::new(
                session.indexing_paused,
                session
                    .index_executor
                    .map_or_else(|| cx.background_executor().clone(), |factory| factory()),
            ),
            settings: None,
            settings_generation: 0,
            store,
            thumbnail_cache_dir: session.thumbnail_cache_dir.clone(),
            profile,
            configured_profile: session.model_profile,
            installed,
            audio_installed,
            download: None,
            download_generation: 0,
            download_state: None,
            search_listening: false,
        }
    }

    pub(super) fn stop_download(&mut self) {
        self.download_generation += 1;
        self.download = None;
        self.download_state = None;
    }
}

impl ExplorerPanel {
    pub(crate) const fn configured_model_profile(&self) -> Option<ModelProfile> {
        self.content.configured_profile
    }

    pub(crate) fn set_search_listening(&mut self, active: bool) {
        self.content.search_listening = active;
        self.content.library.set_listening(active);
    }

    pub(super) fn index_owner(&self, scope: &Path, cx: &App) -> Option<PathBuf> {
        let state = self.state.read(cx);
        let tree = state.explorer().map(explorer::Explorer::tree);
        tree.into_iter()
            .flat_map(|tree| {
                tree.folders()
                    .filter(|id| tree.kind(*id).is_folder())
                    .map(|id| tree.abs_path(id))
            })
            .chain(self.content.library.roots().cloned())
            .filter(|root| scope.starts_with(root))
            .max_by_key(|root| root.components().count())
    }

    /// Emits [`IndexEvent::StopSearch`] and seals the returned barrier in a
    /// deferred effect queued strictly after subscribers process the event.
    pub(super) fn stop_search(cx: &mut Context<Self>) -> WorkerBarrier {
        let barrier = WorkerBarrier::default();
        cx.emit(IndexEvent::StopSearch(barrier.clone()));
        let seal = BarrierSeal(barrier.clone());
        cx.defer(move |_| drop(seal));
        barrier
    }

    /// Starts downloading (or repairing) the active semantic search model profile
    /// on a worker thread, streaming progress to both the sidebar footer and Stage Search.
    pub(crate) fn start_model_download(&mut self, cx: &mut Context<Self>) {
        self.start_download(DownloadKind::Core(self.content.profile), cx);
    }

    /// Starts downloading (or repairing) the optional Compact (Q8) audio encoder
    /// module on a worker thread.
    pub(crate) fn start_audio_download(&mut self, cx: &mut Context<Self>) {
        self.start_download(DownloadKind::Audio, cx);
    }

    fn start_download(&mut self, kind: DownloadKind, cx: &mut Context<Self>) {
        if self.content.download.is_some() {
            return;
        }
        let Some(store) = self.content.store.clone() else {
            self.content.download_state = Some(ModelDownloadState::Error(
                "Local search storage is unavailable".into(),
            ));
            self.emit_model_state(cx);
            cx.notify();
            return;
        };
        let barrier = Self::stop_search(cx);
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&stop);
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        let updates = tx.clone();
        let spawn_result = std::thread::Builder::new()
            .name("model-download".into())
            .spawn(move || {
                barrier.wait_all();
                let outcome = match kind {
                    DownloadKind::Core(profile) => {
                        search::install_model(&store, profile, &cancel, |event| {
                            let _alive = updates.unbounded_send(Ok(Some(event)));
                        })
                    }
                    DownloadKind::Audio => search::install_audio(&store, &cancel, |event| {
                        let _alive = updates.unbounded_send(Ok(Some(event)));
                    }),
                };
                let _done = tx.unbounded_send(outcome.map(|_| None).map_err(|e| format!("{e:#}")));
            });
        if let Err(error) = spawn_result {
            self.content.download_state = Some(ModelDownloadState::Error(error.to_string()));
            self.emit_model_state(cx);
            cx.notify();
            return;
        }
        self.content.download = Some(DownloadJob { kind, stop });
        self.content.download_generation += 1;
        let generation = self.content.download_generation;
        self.content.download_state = Some(ModelDownloadState::Progress {
            bytes: 0,
            status: Some("Connecting…".into()),
        });
        self.emit_model_state(cx);
        cx.notify();

        cx.spawn(async move |this, cx| {
            loop {
                let msg = rx
                    .next()
                    .await
                    .unwrap_or_else(|| Err("Model download stopped unexpectedly".into()));
                let finished = !matches!(&msg, Ok(Some(_)));
                if this
                    .update(cx, |this, cx| this.download_event(generation, msg, cx))
                    .is_err()
                    || finished
                {
                    break;
                }
            }
        })
        .detach();
    }

    pub(crate) fn cancel_model_download(&mut self, cx: &mut Context<Self>) {
        if self.content.download.is_some() {
            self.content.stop_download();
            self.emit_model_state(cx);
            cx.notify();
        }
    }

    fn download_event(
        &mut self,
        generation: u64,
        message: Result<Option<DownloadEvent>, String>,
        cx: &mut Context<Self>,
    ) {
        if self.content.download_generation != generation {
            return;
        }
        match message {
            Ok(Some(DownloadEvent::Progress(bytes))) => {
                self.content.download_state = Some(ModelDownloadState::Progress {
                    bytes,
                    status: None,
                });
            }
            Ok(Some(DownloadEvent::Status(status))) => {
                let bytes = match &self.content.download_state {
                    Some(ModelDownloadState::Progress { bytes, .. }) => *bytes,
                    _ => 0,
                };
                self.content.download_state = Some(ModelDownloadState::Progress {
                    bytes,
                    status: Some(status),
                });
            }
            Ok(None) => {
                let finished_kind = self.content.download.take().map(|job| job.kind);
                self.content.download_state = None;
                match finished_kind {
                    Some(DownloadKind::Core(profile)) if profile == self.content.profile => {
                        self.content.installed = true;
                    }
                    Some(DownloadKind::Audio) => {
                        self.content.audio_installed = true;
                        self.requeue_library_for_audio();
                    }
                    _ => {}
                }
                self.schedule_library(cx);
            }
            Err(error) => {
                self.content.download = None;
                self.content.download_state = Some(ModelDownloadState::Error(error));
            }
        }
        self.emit_model_state(cx);
        cx.notify();
    }

    pub(super) fn emit_model_state(&self, cx: &mut Context<Self>) {
        let downloading_audio = self
            .content
            .download
            .as_ref()
            .is_some_and(|job| job.kind == DownloadKind::Audio);
        cx.emit(IndexEvent::ModelState {
            profile: self.content.profile,
            installed: self.content.installed,
            audio_installed: self.content.audio_installed,
            downloading_audio,
            downloading: self.content.download_state.clone(),
        });
    }

    pub(in crate::explorer_panel) fn download_activity(
        &self,
        cx: &Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        use gpui_kit::IntoElement as _;
        let is_audio = self
            .content
            .download
            .as_ref()
            .is_some_and(|job| job.kind == DownloadKind::Audio);
        let label = match self.content.download_state.as_ref()? {
            ModelDownloadState::Progress {
                status: Some(s), ..
            } => s.clone(),
            ModelDownloadState::Progress { bytes, .. } => {
                if is_audio {
                    format!("Downloading audio encoder · {} MB", bytes / 1_000_000)
                } else {
                    format!("Downloading model · {} MB", bytes / 1_000_000)
                }
            }
            ModelDownloadState::Error(_) => return None,
        };
        Some(
            crate::title_bar::activity_label("search-activity", label.into(), cx)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn worker_barrier_waits_for_seal_before_draining_registered_workers() {
        let barrier = WorkerBarrier::default();
        let waiter_barrier = barrier.clone();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();

        let waiter = std::thread::spawn(move || {
            entered_tx.send(()).unwrap();
            waiter_barrier.wait_all();
            finished_tx.send(()).unwrap();
        });

        entered_rx.recv().unwrap();
        let worker_done = Arc::new(WorkerDone::default());
        barrier.register(Arc::clone(&worker_done));
        barrier.seal();

        // Still blocked because the registered worker has not finished yet.
        assert!(finished_rx.try_recv().is_err());

        worker_done.mark_done();
        finished_rx.recv().unwrap();
        waiter.join().unwrap();
    }
}
