//! Background library indexing, model downloads, and Index Settings storage
//! management. Search results themselves live full-width on the Stage
//! (`stage/search.rs`), keeping the sidebar purely for the file tree and filter.
mod library;
mod storage;

pub(in crate::explorer_panel) use library::ActivityBar;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use futures::StreamExt as _;
use gpui_kit::{App, Context};

use super::ExplorerPanel;
use crate::search::{self, DownloadEvent, ModelProfile, SearchSettings};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DownloadKind {
    Core {
        profile: ModelProfile,
        include_media: bool,
        repair: bool,
    },
    Media {
        profile: ModelProfile,
        repair: bool,
    },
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
/// background removal, settings switch, or repair task runs.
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
/// [`crate::stage::Stage`] to forward into Stage views.
pub(crate) enum IndexEvent {
    Committed(Vec<search::Entry>),
    IndexMoved,
    Reconciled(search::library::ReconcileDelta),
    StopSearch(WorkerBarrier),
    ModelState {
        settings: SearchSettings,
        installed: bool,
        media_installed: bool,
        downloading_media: bool,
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
    search_settings: SearchSettings,
    configured_profile: Option<ModelProfile>,
    installed: bool,
    media_installed: bool,
    download: Option<DownloadJob>,
    download_generation: u64,
    download_state: Option<ModelDownloadState>,
    /// What `download_state` is about: kept after a failure, which it names.
    download_kind: Option<DownloadKind>,
    verify_cancel: Option<Arc<AtomicBool>>,
    search_listening: bool,
}

impl Content {
    pub(super) fn new(session: &crate::Session, cx: &mut Context<ExplorerPanel>) -> Self {
        let store = session.search_dir.clone();
        let profile = search::resolve_profile(store.as_deref(), session.model_profile);
        let search_settings = SearchSettings {
            profile,
            compute: session.compute_mode,
            media_enabled: session.media_indexing.is_enabled(),
            vision_detail: session.vision_detail,
        };
        let installed = store
            .as_deref()
            .is_some_and(|dir| search::installed(dir, profile));
        let media_installed = store
            .as_deref()
            .is_some_and(|dir| search::media_installed(dir, profile));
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
            search_settings,
            configured_profile: session.model_profile,
            installed,
            media_installed,
            download: None,
            download_generation: 0,
            download_state: None,
            download_kind: None,
            verify_cancel: None,
            search_listening: false,
        }
    }

    pub(super) fn stop_verify(&mut self) {
        if let Some(cancel) = self.verify_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    pub(super) fn stop_download(&mut self) {
        self.download_generation += 1;
        self.download = None;
        self.download_state = None;
        self.download_kind = None;
    }

    fn downloads_media(&self) -> bool {
        matches!(self.download_kind, Some(DownloadKind::Media { .. }))
    }

    pub(super) fn is_downloading_core(&self, profile: ModelProfile) -> bool {
        self.download.is_some()
            && matches!(
                self.download_kind,
                Some(DownloadKind::Core { profile: p, .. }) if p == profile
            )
    }

    pub(super) fn is_downloading_media(&self, profile: ModelProfile) -> bool {
        self.download.is_some()
            && matches!(
                self.download_kind,
                Some(DownloadKind::Media { profile: p, .. }) if p == profile
            )
    }

    pub(super) fn download_error_for_core(&self, profile: ModelProfile) -> Option<&str> {
        let ModelDownloadState::Error(msg) = self.download_state.as_ref()? else {
            return None;
        };
        matches!(
            self.download_kind,
            Some(DownloadKind::Core { profile: p, .. }) if p == profile
        )
        .then_some(msg.as_str())
    }

    pub(super) fn download_error_for_media(&self, profile: ModelProfile) -> Option<&str> {
        let ModelDownloadState::Error(msg) = self.download_state.as_ref()? else {
            return None;
        };
        matches!(
            self.download_kind,
            Some(DownloadKind::Media { profile: p, .. }) if p == profile
        )
        .then_some(msg.as_str())
    }
}

impl ExplorerPanel {
    pub(crate) const fn configured_model_profile(&self) -> Option<ModelProfile> {
        self.content.configured_profile
    }

    pub(crate) const fn search_settings(&self) -> SearchSettings {
        self.content.search_settings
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

    /// Starts downloading (or repairing) the active semantic search model pack
    /// (plus its paired media projector when media indexing is enabled).
    pub(crate) fn start_model_download(&mut self, cx: &mut Context<Self>) {
        let settings = self.content.search_settings;
        self.start_download(
            DownloadKind::Core {
                profile: settings.profile,
                include_media: settings.media_enabled,
                repair: false,
            },
            cx,
        );
    }

    pub(crate) fn start_model_repair(&mut self, cx: &mut Context<Self>) {
        let settings = self.content.search_settings;
        self.start_download(
            DownloadKind::Core {
                profile: settings.profile,
                include_media: false,
                repair: true,
            },
            cx,
        );
    }

    /// Starts downloading (or repairing) only the paired multimodal media
    /// projector (`mmproj`) for the active profile.
    pub(crate) fn start_media_download(&mut self, cx: &mut Context<Self>) {
        self.start_download(
            DownloadKind::Media {
                profile: self.content.search_settings.profile,
                repair: false,
            },
            cx,
        );
    }

    pub(crate) fn start_media_repair(&mut self, cx: &mut Context<Self>) {
        self.start_download(
            DownloadKind::Media {
                profile: self.content.search_settings.profile,
                repair: true,
            },
            cx,
        );
    }

    fn start_download(&mut self, kind: DownloadKind, cx: &mut Context<Self>) {
        if self.content.download.is_some() {
            return;
        }
        self.content.download_kind = Some(kind);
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
                    DownloadKind::Core {
                        profile,
                        include_media,
                        repair: false,
                    } => search::install_model(&store, profile, include_media, &cancel, |event| {
                        let _alive = updates.unbounded_send(Ok(Some(event)));
                    }),
                    DownloadKind::Core {
                        profile,
                        include_media,
                        repair: true,
                    } => search::repair_model(&store, profile, include_media, &cancel, |event| {
                        let _alive = updates.unbounded_send(Ok(Some(event)));
                    }),
                    DownloadKind::Media {
                        profile,
                        repair: false,
                    } => search::install_media(&store, profile, &cancel, |event| {
                        let _alive = updates.unbounded_send(Ok(Some(event)));
                    }),
                    DownloadKind::Media {
                        profile,
                        repair: true,
                    } => search::repair_media(&store, profile, &cancel, |event| {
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
                self.content.download_kind = None;
                let active_profile = self.content.search_settings.profile;
                match finished_kind {
                    Some(DownloadKind::Core {
                        profile,
                        include_media,
                        ..
                    }) if profile == active_profile => {
                        self.content.installed = true;
                        if include_media {
                            self.content.media_installed = true;
                        }
                    }
                    Some(DownloadKind::Media { profile, .. }) if profile == active_profile => {
                        self.content.media_installed = true;
                        self.requeue_library_for_settings();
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
        cx.emit(IndexEvent::ModelState {
            settings: self.content.search_settings,
            installed: self.content.installed,
            media_installed: self.content.media_installed,
            downloading_media: self.content.downloads_media(),
            downloading: self.content.download_state.clone(),
        });
    }

    pub(in crate::explorer_panel) fn download_progress_bar(&self) -> Option<ActivityBar> {
        match self.content.download_state.as_ref()? {
            ModelDownloadState::Progress { bytes, status } => {
                let total = match self.content.download_kind {
                    Some(DownloadKind::Core {
                        profile,
                        include_media,
                        ..
                    }) => search::total(profile, include_media),
                    Some(DownloadKind::Media { profile, .. }) => search::media_total(profile),
                    None => 0,
                };
                if status.is_some() || total == 0 {
                    Some(ActivityBar::Indeterminate)
                } else {
                    #[expect(
                        clippy::cast_precision_loss,
                        clippy::cast_possible_truncation,
                        reason = "download byte ratio is clamped to 0..=100 for progress bar"
                    )]
                    let pct = ((*bytes as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as f32;
                    Some(ActivityBar::Determinate(pct))
                }
            }
            ModelDownloadState::Error(_) => None,
        }
    }

    pub(in crate::explorer_panel) fn download_activity(
        &self,
        cx: &Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        use gpui_kit::component::spinner::Spinner;
        use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex};
        use gpui_kit::{IntoElement as _, ParentElement as _, Styled as _};
        let is_media = self.content.downloads_media();
        let label = match self.content.download_state.as_ref()? {
            ModelDownloadState::Progress {
                status: Some(s), ..
            } => s.clone(),
            ModelDownloadState::Progress { bytes, .. } => {
                if is_media {
                    format!("Downloading media encoder · {} MB", bytes / 1_000_000)
                } else {
                    format!("Downloading model · {} MB", bytes / 1_000_000)
                }
            }
            ModelDownloadState::Error(_) => return None,
        };
        Some(
            h_flex()
                .min_w_0()
                .flex_1()
                .items_center()
                .gap_1p5()
                .child(Spinner::new().xsmall().color(cx.theme().muted_foreground))
                .child(crate::title_bar::activity_label(
                    "search-activity",
                    label.into(),
                    cx,
                ))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::mpsc;

    use gpui_kit::{AppContext as _, TestAppContext};

    /// The panel of an app whose search storage is an empty folder, with a
    /// media encoder download under way.
    fn downloading_media(
        cx: &mut TestAppContext,
    ) -> ([tempfile::TempDir; 2], gpui_kit::Entity<ExplorerPanel>) {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let session = crate::Session {
            search_dir: Some(dirs[1].path().to_owned()),
            ..crate::Session::default()
        };
        let root = explorer::canonical(dirs[0].path()).unwrap();
        let (_, view) = crate::testing::open_app(cx, root, session);
        let panel = cx.read_entity(&view, |view, _| view.explorer().clone());
        panel.update(cx, |panel, _| {
            let kind = DownloadKind::Media {
                profile: ModelProfile::default(),
                repair: false,
            };
            panel.content.download_kind = Some(kind);
            panel.content.download = Some(DownloadJob {
                kind,
                stop: Arc::new(AtomicBool::new(false)),
            });
        });
        (dirs, panel)
    }

    #[gpui_kit::test]
    fn a_failed_media_download_is_still_about_the_media_encoder(cx: &mut TestAppContext) {
        let (_dirs, panel) = downloading_media(cx);
        let said = Rc::new(RefCell::new(Vec::new()));
        let _listening = cx.update(|cx| {
            let said = Rc::clone(&said);
            cx.subscribe(&panel, move |_, event: &IndexEvent, _| {
                if let IndexEvent::ModelState {
                    downloading_media,
                    downloading,
                    ..
                } = event
                {
                    let failed = matches!(downloading, Some(ModelDownloadState::Error(_)));
                    said.borrow_mut().push((failed, *downloading_media));
                }
            })
        });
        panel.update(cx, |panel, cx| {
            let generation = panel.content.download_generation;
            panel.download_event(generation, Err("offline".into()), cx);
            // Said again later, as a change of settings does.
            panel.emit_model_state(cx);
        });
        assert_eq!(*said.borrow(), [(true, true), (true, true)]);
    }

    #[gpui_kit::test]
    fn deleting_an_index_leaves_a_download_running(cx: &mut TestAppContext) {
        let (dirs, panel) = downloading_media(cx);
        panel.update(cx, |panel, cx| {
            let index = dirs[1].path().join("gone.sqlite");
            panel.storage_operation(Some(storage::Remove::Index(index)), cx);
            assert!(panel.content.download.is_some());
            panel.storage_operation(Some(storage::Remove::MediaPartial), cx);
            assert!(panel.content.download.is_none(), "its own file goes");
        });
    }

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
