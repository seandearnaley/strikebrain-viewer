//! Background library indexing, model downloads, and Index Settings storage
//! management. Search results themselves live full-width on the Stage
//! (`stage/search.rs`), keeping the sidebar purely for the file tree and filter.
mod issues_view;
mod library;
mod storage;

pub(in crate::explorer_panel) use library::ActivityBar;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use futures::StreamExt as _;
use gpui_kit::{App, Context};

use super::ExplorerPanel;
use crate::search::{self, DownloadEvent, ModelProfile, ModelStatus, SearchSettings};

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

impl DownloadKind {
    const fn is_repair(self) -> bool {
        match self {
            Self::Core { repair, .. } | Self::Media { repair, .. } => repair,
        }
    }

    const fn installs(self, is_media: bool) -> bool {
        match self {
            Self::Core { include_media, .. } => include_media || !is_media,
            Self::Media { .. } => is_media,
        }
    }

    fn takes_over(self, stopped: Self) -> bool {
        match (self, stopped) {
            (Self::Core { profile, .. }, Self::Core { profile: other, .. })
            | (Self::Media { profile, .. }, Self::Media { profile: other, .. }) => profile == other,
            _ => false,
        }
    }

    const fn total(self) -> u64 {
        match self {
            Self::Core {
                profile,
                include_media,
                ..
            } => search::total(profile, include_media),
            Self::Media { profile, .. } => search::media_total(profile),
        }
    }
}

/// Live model download progress reported to both the sidebar footer and the
/// Stage Search non-blocking model banner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ModelDownloadState {
    Progress {
        bytes: u64,
        total: u64,
        status: Option<String>,
    },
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

pub(crate) struct DoneGuard(pub(crate) Arc<WorkerDone>);

impl Drop for DoneGuard {
    fn drop(&mut self) {
        self.0.mark_done();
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
        hold: SearchHold,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SearchHold {
    #[default]
    Free,
    WithoutModel,
    Stopped,
}

struct DownloadJob {
    kind: DownloadKind,
    stop: Arc<AtomicBool>,
    done: Arc<WorkerDone>,
    replaces_files: bool,
}

impl DownloadJob {
    fn new(kind: DownloadKind) -> Self {
        Self {
            kind,
            stop: Arc::default(),
            done: Arc::default(),
            replaces_files: kind.is_repair(),
        }
    }
}

impl Drop for DownloadJob {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub(super) struct Content {
    library: library::Library,
    settings: Option<storage::Settings>,
    settings_tab: Option<storage::SettingsTab>,
    initial_settings_tab: Option<storage::SettingsTab>,
    issues_folder_filter: Option<PathBuf>,
    issues_severity_filter: Option<search::issues::IssueSeverity>,
    issues_category_filter: Option<search::issues::IssueCategory>,
    settings_generation: u64,
    settings_changes: Arc<AtomicU64>,
    store: Option<PathBuf>,
    thumbnail_cache_dir: Option<PathBuf>,
    search_settings: SearchSettings,
    configured_profile: Option<ModelProfile>,
    installed: bool,
    media_installed: bool,
    download: Option<DownloadJob>,
    download_generation: u64,
    stopping_downloads: Vec<(DownloadKind, Arc<WorkerDone>)>,
    download_state: Option<ModelDownloadState>,
    /// What `download_state` is about: kept after a failure, which it names.
    download_kind: Option<DownloadKind>,
    checks: storage::FileChecks,
    search_listening: bool,
}

impl Content {
    pub(super) fn new(session: &crate::Session, cx: &mut Context<ExplorerPanel>) -> Self {
        let store = session.search_dir.clone();
        let profile = search::resolve_profile(store.as_deref(), session.model_profile);
        let search_settings = SearchSettings {
            profile,
            compute: session.compute_mode,
            resources: session.indexing_resources,
            media_enabled: session.media_indexing.is_enabled(),
            vision_detail: session.vision_detail,
        };
        let mut content = Self {
            library: library::Library::new(
                session.indexing_paused,
                session.folder_index_policies.clone(),
                session
                    .index_executor
                    .map_or_else(|| cx.background_executor().clone(), |factory| factory()),
            ),
            settings: None,
            settings_tab: None,
            initial_settings_tab: None,
            issues_folder_filter: None,
            issues_severity_filter: None,
            issues_category_filter: None,
            settings_generation: 0,
            settings_changes: Arc::default(),
            store,
            thumbnail_cache_dir: session.thumbnail_cache_dir.clone(),
            search_settings,
            configured_profile: session.model_profile,
            installed: false,
            media_installed: false,
            download: None,
            download_generation: 0,
            stopping_downloads: Vec::new(),
            download_state: None,
            download_kind: None,
            checks: storage::FileChecks::default(),
            search_listening: false,
        };
        content.read_installed();
        content
    }

    fn read_installed(&mut self) {
        let (store, profile) = (self.store.as_deref(), self.search_settings.profile);
        self.installed = store.is_some_and(|dir| search::installed(dir, profile));
        self.media_installed = store.is_some_and(|dir| search::media_installed(dir, profile));
    }

    fn begin_download(&mut self, job: DownloadJob) {
        let kind = job.kind;
        self.download_generation += 1;
        self.download = Some(job);
        self.download_kind = Some(kind);
        self.download_state = Some(ModelDownloadState::Progress {
            bytes: 0,
            total: kind.total(),
            status: Some("Connecting…".into()),
        });
    }

    pub(super) fn set_in_background(&self, in_background: bool) {
        self.library.set_in_background(in_background);
    }

    pub(super) fn is_downloading(&self) -> bool {
        self.download.is_some()
    }

    fn is_repairing(&self) -> bool {
        self.download.as_ref().is_some_and(|job| job.replaces_files)
    }

    pub(super) fn stop_download(&mut self) {
        self.download_generation += 1;
        if let Some(job) = self.download.take() {
            self.stopping_downloads
                .push((job.kind, Arc::clone(&job.done)));
        }
        self.download_state = None;
        self.download_kind = None;
    }

    fn downloads_in_the_way_of(&mut self, next: Option<DownloadKind>) -> Vec<Arc<WorkerDone>> {
        self.stopping_downloads.retain(|(_, done)| !done.is_done());
        self.stopping_downloads
            .iter()
            .filter(|(kind, _)| !next.is_some_and(|next| next.takes_over(*kind)))
            .map(|(_, done)| Arc::clone(done))
            .collect()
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

    pub(crate) fn search_store(&self) -> Option<PathBuf> {
        self.content.store.clone()
    }

    pub(crate) const fn has_installed_model(&self) -> bool {
        self.content.store.is_some() && self.content.installed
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
        let has_media = self.content.store.as_deref().is_some_and(|dir| {
            search::media_status(dir, settings.profile) == ModelStatus::Installed
        });
        self.start_download(
            DownloadKind::Core {
                profile: settings.profile,
                include_media: settings.media_enabled && !has_media,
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

    pub(crate) fn retry_download(&mut self, cx: &mut Context<Self>) {
        if let Some(kind) = self.content.download_kind {
            self.start_download(kind, cx);
        }
    }

    fn start_download(&mut self, kind: DownloadKind, cx: &mut Context<Self>) {
        if self.content.is_downloading() {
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
        let mut job = DownloadJob::new(kind);
        if let DownloadKind::Media { profile, .. } = kind {
            job.replaces_files |= search::media_status(&store, profile) == ModelStatus::Damaged;
        }
        if job.replaces_files {
            self.content.library.stop_before(&barrier);
        }
        for done in self.content.downloads_in_the_way_of(Some(kind)) {
            barrier.register(done);
        }
        let cancel = Arc::clone(&job.stop);
        let done = DoneGuard(Arc::clone(&job.done));
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        let updates = tx.clone();
        let spawn_result = std::thread::Builder::new()
            .name("model-download".into())
            .spawn(move || {
                let _done = done;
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
        self.content.begin_download(job);
        let generation = self.content.download_generation;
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
        if self.content.is_downloading() {
            self.content.stop_download();
            self.download_ended(cx);
            self.emit_model_state(cx);
            cx.notify();
        }
    }

    fn download_ended(&mut self, cx: &mut Context<Self>) {
        self.content.read_installed();
        self.schedule_library(cx);
        if self.content.settings.is_some() && !self.content.library.is_removing() {
            self.storage_operation(None, cx);
        }
    }

    fn download_event(
        &mut self,
        generation: u64,
        message: Result<Option<DownloadEvent>, String>,
        cx: &mut Context<Self>,
    ) {
        let late = self.content.download_generation != generation;
        match message {
            Ok(None) => {
                let kind = self.content.download_kind.filter(|_| !late);
                for is_media in [false, true] {
                    if kind.is_none_or(|kind| kind.installs(is_media)) {
                        self.content.checks.forget(is_media);
                    }
                }
                if !late {
                    self.content.stop_download();
                }
                self.requeue_library_for_settings();
                self.download_ended(cx);
            }
            _ if late => return,
            Ok(Some(event)) => {
                if let Some(ModelDownloadState::Progress { bytes, status, .. }) =
                    &mut self.content.download_state
                {
                    match event {
                        DownloadEvent::Progress(done) => {
                            *bytes = done;
                            *status = None;
                        }
                        DownloadEvent::Status(said) => *status = Some(said),
                    }
                }
            }
            Err(error) => {
                self.content.download = None;
                self.content.download_state = Some(ModelDownloadState::Error(error));
                self.download_ended(cx);
            }
        }
        self.emit_model_state(cx);
        cx.notify();
    }

    fn search_hold(&self) -> SearchHold {
        if self.content.library.is_removing() {
            SearchHold::Stopped
        } else if self.content.is_repairing() {
            SearchHold::WithoutModel
        } else {
            SearchHold::Free
        }
    }

    pub(super) fn emit_model_state(&self, cx: &mut Context<Self>) {
        cx.emit(IndexEvent::ModelState {
            settings: self.content.search_settings,
            installed: self.content.installed,
            media_installed: self.content.media_installed,
            downloading_media: self.content.downloads_media(),
            downloading: self.content.download_state.clone(),
            hold: self.search_hold(),
        });
    }

    pub(in crate::explorer_panel) fn download_progress_bar(&self) -> Option<ActivityBar> {
        match self.content.download_state.as_ref()? {
            ModelDownloadState::Progress {
                bytes,
                total,
                status,
            } => {
                if status.is_some() {
                    Some(ActivityBar::Indeterminate)
                } else {
                    #[expect(
                        clippy::cast_precision_loss,
                        clippy::cast_possible_truncation,
                        reason = "download byte ratio is clamped to 0..=100 for progress bar"
                    )]
                    let pct = ((*bytes as f64 / *total as f64) * 100.0).clamp(0.0, 100.0) as f32;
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
                let noun = if is_media { "media encoder" } else { "model" };
                format!("Downloading {noun} · {}", explorer::format_size(*bytes))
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
    use std::fs::File;
    use std::rc::Rc;
    use std::sync::mpsc;

    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};

    /// The app with a folder open, its search storage an empty folder.
    pub(super) struct Opened {
        pub(super) handle: AnyWindowHandle,
        pub(super) panel: Entity<ExplorerPanel>,
        pub(super) store: tempfile::TempDir,
        root: tempfile::TempDir,
    }

    impl Opened {
        pub(super) fn new(cx: &mut TestAppContext) -> Self {
            let (root, store) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let session = crate::Session {
                search_dir: Some(store.path().to_owned()),
                ..crate::Session::default()
            };
            let folder = explorer::canonical(root.path()).unwrap();
            let (handle, view) = crate::testing::open_app(cx, folder, session);
            Self {
                handle,
                panel: cx.read_entity(&view, |view, _| view.explorer_entity().clone()),
                store,
                root,
            }
        }

        pub(super) fn root(&self) -> &Path {
            self.root.path()
        }

        pub(super) fn downloading(cx: &mut TestAppContext, kind: DownloadKind) -> Self {
            let opened = Self::new(cx);
            opened
                .panel
                .update(cx, |panel, _| download_nothing(panel, kind));
            opened
        }

        pub(super) fn install_model(&self) {
            let profile = ModelProfile::default();
            let file = "gguf-q8-6ea3e3a3/embeddinggemma-2-Q8_0.gguf";
            self.write_sparse(file, search::core_total(profile));
            assert!(search::installed(self.store.path(), profile));
        }

        pub(super) fn install_media_encoder(&self) {
            let profile = ModelProfile::default();
            let file = "gguf-mmproj-q8-6ea3e3a3/mmproj-embeddinggemma-2-Q8_0.gguf";
            self.write_sparse(file, search::media_total(profile));
        }

        fn write_sparse(&self, file: &str, bytes: u64) {
            let path = self.store.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            File::create(path).unwrap().set_len(bytes).unwrap();
        }

        pub(super) fn refuse_installs_while_held(&self, cx: &TestAppContext) -> File {
            // The download thread wakes the app.
            cx.executor().allow_parking();
            let lock = File::create(self.store.path().join("install.lock")).unwrap();
            lock.lock().unwrap();
            lock
        }

        pub(super) fn stalled_download(&self, cx: &mut TestAppContext, kind: DownloadKind) {
            let job = DownloadJob::new(kind);
            let (stop, done) = (Arc::clone(&job.stop), DoneGuard(Arc::clone(&job.done)));
            let lock = self.refuse_installs_while_held(cx);
            std::thread::spawn(move || {
                let _done = done;
                let (_never, stalled) = mpsc::channel::<()>();
                let slice = std::time::Duration::from_millis(50);
                while !stop.load(Ordering::Relaxed) {
                    let _timed_out = stalled.recv_timeout(slice);
                }
                let _timed_out = stalled.recv_timeout(slice * 4);
                drop(lock);
            });
            self.panel
                .update(cx, |panel, _| panel.content.begin_download(job));
        }

        pub(super) fn render(&self, cx: &mut TestAppContext) {
            cx.update_window(self.handle, |_, window, cx| window.render_frame(cx))
                .unwrap();
        }
    }

    pub(super) fn download_nothing(panel: &mut ExplorerPanel, kind: DownloadKind) {
        let job = DownloadJob::new(kind);
        job.done.mark_done();
        panel.content.begin_download(job);
    }

    pub(super) const MEDIA: DownloadKind = DownloadKind::Media {
        profile: ModelProfile::BalancedQ8,
        repair: false,
    };
    pub(super) const MODEL_AND_MEDIA: DownloadKind = DownloadKind::Core {
        profile: ModelProfile::BalancedQ8,
        include_media: true,
        repair: false,
    };
    pub(super) const REPAIR: DownloadKind = DownloadKind::Core {
        profile: ModelProfile::BalancedQ8,
        include_media: false,
        repair: true,
    };

    #[gpui_kit::test]
    fn a_failed_media_download_is_still_about_the_media_encoder(cx: &mut TestAppContext) {
        let app = Opened::downloading(cx, MEDIA);
        let said = Rc::new(RefCell::new(Vec::new()));
        let _listening = cx.update(|cx| {
            let said = Rc::clone(&said);
            cx.subscribe(&app.panel, move |_, event: &IndexEvent, _| {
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
        app.panel.update(cx, |panel, cx| {
            let generation = panel.content.download_generation;
            panel.download_event(generation, Err("offline".into()), cx);
            // Said again later, as a change of settings does.
            panel.emit_model_state(cx);
        });
        assert_eq!(*said.borrow(), [(true, true), (true, true)]);
    }

    #[gpui_kit::test]
    fn deleting_an_index_leaves_a_download_running(cx: &mut TestAppContext) {
        let app = Opened::downloading(cx, MEDIA);
        let index = app.store.path().join("gone.sqlite");
        app.panel.update(cx, |panel, cx| {
            panel.storage_operation(Some(storage::Remove::Index(index)), cx);
            assert!(panel.content.download.is_some());
            panel.storage_operation(Some(storage::Remove::MediaPartial), cx);
            assert!(panel.content.download.is_none(), "its own file goes");
        });
    }

    #[gpui_kit::test]
    fn another_download_waits_for_the_one_that_was_cancelled(cx: &mut TestAppContext) {
        let app = Opened::downloading(cx, MEDIA);
        app.panel.update(cx, |panel, _| {
            let content = &mut panel.content;
            let stalled = Arc::new(WorkerDone::default());
            content.download.as_mut().unwrap().done = Arc::clone(&stalled);
            content.stop_download();
            assert_eq!(
                content.downloads_in_the_way_of(Some(MODEL_AND_MEDIA)).len(),
                1
            );
            assert_eq!(
                content.downloads_in_the_way_of(Some(MEDIA)).len(),
                0,
                "the same file is taken over where it stopped"
            );
            stalled.mark_done();
            assert_eq!(
                content.downloads_in_the_way_of(Some(MODEL_AND_MEDIA)).len(),
                0
            );
        });
    }

    #[gpui_kit::test]
    fn retry_repeats_the_repair_that_failed(cx: &mut TestAppContext) {
        let app = Opened::downloading(cx, REPAIR);
        app.install_model();
        let _held = app.refuse_installs_while_held(cx);
        app.panel.update(cx, |panel, cx| {
            panel.content.library.paused = true;
            let generation = panel.content.download_generation;
            panel.download_event(generation, Err("offline".into()), cx);
            assert_eq!(panel.content.download_kind, Some(REPAIR));
        });
        cx.update_window(app.handle, |_, window, cx| {
            window.render_frame(cx);
            window.click("title-search", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(app.handle, |_, window, cx| {
            window.render_frame(cx);
            window.click("search-download-model", cx);
        })
        .unwrap();
        app.panel.read_with(cx, |panel, _| {
            let job = panel.content.download.as_ref();
            assert_eq!(job.map(|job| job.kind), Some(REPAIR));
        });
    }

    #[gpui_kit::test]
    fn progress_counts_only_what_a_job_downloads(cx: &mut TestAppContext) {
        let app = Opened::new(cx);
        app.install_media_encoder();
        let _held = app.refuse_installs_while_held(cx);
        app.panel.update(cx, |panel, cx| {
            panel.start_model_download(cx);
            let generation = panel.content.download_generation;
            let model = search::core_total(ModelProfile::default());
            panel.download_event(generation, Ok(Some(DownloadEvent::Progress(model))), cx);
            assert_eq!(
                panel.download_progress_bar(),
                Some(ActivityBar::Determinate(100.)),
                "the media encoder is here already"
            );
            assert!(matches!(
                panel.content.download_state,
                Some(ModelDownloadState::Progress { total, .. }) if total == model
            ));
        });
    }

    #[gpui_kit::test]
    fn the_model_is_installed_though_its_media_encoder_failed_or_paused(cx: &mut TestAppContext) {
        for pause in [false, true] {
            let app = Opened::downloading(cx, MODEL_AND_MEDIA);
            app.install_model();
            app.panel.update(cx, |panel, cx| {
                panel.content.library.paused = true;
                assert!(!panel.content.installed);
                if pause {
                    panel.cancel_model_download(cx);
                } else {
                    let generation = panel.content.download_generation;
                    panel.download_event(generation, Err("offline".into()), cx);
                }
                assert!(panel.content.installed, "pause: {pause}");
                assert!(!panel.content.media_installed);
            });
        }
    }

    #[gpui_kit::test]
    fn the_footer_names_the_download_its_bar_shows(cx: &mut TestAppContext) {
        let app = Opened::downloading(cx, MEDIA);
        app.panel.update(cx, |panel, cx| {
            panel.content.installed = true;
            panel.content.library.paused = true;
            let generation = panel.content.download_generation;
            panel.download_event(generation, Ok(Some(DownloadEvent::Progress(1))), cx);
        });
        cx.update_window(app.handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.find("search-activity").visible());
            assert!(window.try_find("resume-library-footer").is_none());
        })
        .unwrap();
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
