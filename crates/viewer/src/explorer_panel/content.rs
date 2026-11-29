//! A submitted content query names its source. The folder tree and its
//! filename filter continue to work while inference runs on a worker.
mod controls;
mod library;
mod previews;
mod render;
mod storage;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};

use super::ExplorerPanel;
use crate::search::{self, Event, Order, Query, Request, Results};
use explorer::KindFilter;
use futures::StreamExt as _;
use gpui_kit::component::input::InputState;
use gpui_kit::{App, AppContext as _, Context, Entity, Window};

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Offer,
    Working(String),
    Download(u64),
    Matches(Results),
    Paused,
    Pausing,
    WaitingForWriter,
    Error(String),
    Unavailable(String),
    Ready,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Notice {
    Collapsed,
    Expanded,
    Dismissed,
}

enum Commands {
    Manual(Sender<Query>),
    Library(PathBuf, Sender<search::library::Read>),
}
impl Commands {
    fn send(&self, query: Query) -> bool {
        match self {
            Self::Manual(tx) => tx.send(query).is_ok(),
            Self::Library(_, tx) => tx.send(search::library::Read::Query(query)).is_ok(),
        }
    }
}

struct Job {
    stop: Arc<AtomicBool>,
    queries: Commands,
}
impl Job {
    fn launch(
        mut request: Request,
        root: Option<&Path>,
        events: futures::channel::mpsc::UnboundedSender<Result<Option<Event>, String>>,
    ) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&stop);
        let thread = std::thread::Builder::new().name("content-search".into());
        let updates = events.clone();
        let publish = move |event| {
            let _alive = updates.unbounded_send(Ok(Some(event)));
        };
        let done = move |outcome: anyhow::Result<()>| {
            let _done = events.unbounded_send(outcome.map(|()| None).map_err(|e| format!("{e:#}")));
        };
        let queries = if !request.download
            && let (Some(root), Some(scope)) = (root, &request.folder)
        {
            let (sender, rx) = mpsc::channel();
            let commands = Commands::Library(root.to_owned(), sender);
            let root = root.to_owned();
            let scope = scope.clone();
            thread.spawn(move || {
                done(search::library::search(
                    &request.store,
                    &root,
                    &scope,
                    request.query,
                    &cancel,
                    &rx,
                    |r| publish(Event::Results(r)),
                ));
            })?;
            commands
        } else {
            let (sender, rx) = mpsc::channel();
            if root.is_some() && request.download {
                request.folder = None;
            }
            thread.spawn(move || done(search::run(request, &cancel, &rx, publish)))?;
            Commands::Manual(sender)
        };
        Ok(Self { stop, queries })
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub(super) struct Content {
    pub(super) enabled: bool,
    pub(super) input: Entity<InputState>,
    phase: Phase,
    settings: Option<storage::Settings>,
    settings_generation: u64,
    library: library::Library,
    folder: Option<PathBuf>,
    query: String,
    scope: Option<PathBuf>,
    pub(super) kind: KindFilter,
    order: Order,
    limit: usize,
    gallery: bool,
    columns: usize,
    previews: previews::Previews,
    visible: Vec<search::Hit>,
    notice: Notice,
    job: Option<Job>,
    generation: u64,
    installed: bool,
    store: Option<PathBuf>,
    saved_bytes: u64,
    selected: Option<PathBuf>,
    indexed_generation: u64,
    result_scroll: gpui_kit::UniformListScrollHandle,
}

impl Content {
    fn ordered(&self, r: &Results) -> Vec<search::Hit> {
        self.order.sorted(&r.hits[..r.hits.len().min(self.limit)])
    }

    fn refresh_order(&mut self) {
        if let Phase::Matches(r) = &self.phase {
            self.visible = self.ordered(r);
            if let Some(i) = self
                .visible
                .iter()
                .position(|p| self.selected.as_ref() == Some(&p.path))
            {
                self.result_scroll
                    .scroll_to_item(i / self.columns, gpui_kit::ScrollStrategy::Nearest);
            }
        }
    }

    pub(super) fn new(
        session: &crate::Session,
        window: &mut Window,
        cx: &mut Context<ExplorerPanel>,
    ) -> Self {
        let store = session.search_dir.clone();
        let installed = store.as_deref().is_some_and(search::installed);
        Self {
            library: library::Library::new(
                session.indexing_paused,
                session
                    .index_executor
                    .map_or_else(|| cx.background_executor().clone(), |factory| factory()),
            ),
            store,
            saved_bytes: 0,
            selected: None,
            indexed_generation: 0,
            result_scroll: gpui_kit::UniformListScrollHandle::new(),
            enabled: false,
            input: cx.new(|cx| InputState::new(window, cx).placeholder("Search contents")),
            phase: Phase::Idle,
            settings: None,
            settings_generation: 0,
            folder: None,
            query: String::new(),
            scope: None,
            kind: KindFilter::All,
            order: Order::Relevance,
            limit: 20,
            gallery: true,
            columns: 1,
            previews: previews::Previews::new(cx),
            visible: Vec::new(),
            notice: Notice::Collapsed,
            job: None,
            generation: 0,
            installed,
        }
    }
}

impl ExplorerPanel {
    fn browsing_folder(&self, cx: &App) -> Option<PathBuf> {
        let state = self.state.read(cx);
        let tree = state.explorer()?.tree();
        let id = state
            .current()
            .or(state.focus())
            .or_else(|| tree.folders().next())?;
        if !tree.kind(id).is_folder() && self.content.selected.as_ref() == Some(&tree.abs_path(id))
        {
            return self.content.folder.clone();
        }
        let folder = if tree.kind(id).is_folder() {
            id
        } else {
            tree.parent(id)?
        };
        tree.folder_of(folder)?;
        tree.kind(folder).is_folder().then(|| tree.abs_path(folder))
    }

    pub(crate) fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.read(cx).is_empty() {
            self.manage_content(cx);
            return;
        }
        self.set_content_mode(true, cx);
        self.focus_filter(window, cx);
        cx.notify();
    }

    pub(super) fn set_content_mode(&mut self, enabled: bool, cx: &App) {
        self.content.enabled = enabled;
        self.content.settings = None;
        if enabled {
            if self.content.scope.is_none() {
                self.content.scope = self.search_folder(cx);
            }
        } else {
            self.content.scope = None;
        }
    }

    fn index_owner(&self, scope: &Path, cx: &App) -> Option<PathBuf> {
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

    fn search_folder(&self, cx: &App) -> Option<PathBuf> {
        self.content
            .scope
            .clone()
            .or_else(|| self.index_owner(&self.browsing_folder(cx)?, cx))
    }

    fn live_query(&self) -> Query {
        Query {
            text: self.content.query.clone(),
            kind: self.content.kind,
        }
    }

    pub(super) fn filter_content(&mut self, kind: KindFilter, cx: &mut Context<Self>) {
        self.content.kind = kind;
        if !self.content.query.is_empty()
            && let Some(job) = &self.content.job
        {
            let _alive = job.queries.send(self.live_query());
        }
        cx.notify();
    }

    pub(super) fn submit_content(&mut self, cx: &mut Context<Self>) {
        let query = self.content.input.read(cx).value().trim().to_owned();
        if query.is_empty() {
            return;
        }
        let Some(folder) = self.search_folder(cx) else {
            self.content.phase = Phase::Unavailable("Select a folder to search".into());
            cx.notify();
            return;
        };
        if self.content.folder.as_ref() == Some(&folder)
            && let Some(job) = &self.content.job
            && (matches!(job.queries, Commands::Library(_, _))
                || self.content.indexed_generation == self.state.read(cx).staged().0)
            && job.queries.send(Query {
                text: query.clone(),
                kind: self.content.kind,
            })
        {
            self.content.query = query;
            cx.notify();
            return;
        }
        if self.content.job.is_some() {
            // Keep the active source visible until its worker has stopped.
            self.content.stop();
        }
        self.offer(Some(folder), query, cx);
    }

    fn offer(&mut self, folder: Option<PathBuf>, query: String, cx: &mut Context<Self>) {
        self.content.selected = None;
        if self.content.folder != folder {
            self.content.notice = Notice::Collapsed;
        }
        self.content.folder = folder;
        self.content.query = query;
        self.content.phase = match self
            .content
            .store
            .clone()
            .ok_or("Local search storage is unavailable")
        {
            Ok(store) => {
                self.content.installed = search::installed(&store);
                match search::partial_bytes(&store) {
                    Ok(bytes) => self.content.saved_bytes = bytes,
                    Err(error) => {
                        self.content.phase = Phase::Error(error.to_string());
                        cx.notify();
                        return;
                    }
                }
                if self.content.installed
                    && (self.library_scope(cx).is_some()
                        || self
                            .content
                            .folder
                            .as_deref()
                            .and_then(|scope| self.index_owner(scope, cx))
                            .is_some_and(|root| search::index_path(&store, &root).is_file()))
                {
                    self.start_content(cx);
                    return;
                }
                Phase::Offer
            }
            Err(e) => Phase::Unavailable(e.to_string()),
        };
        cx.notify();
    }

    pub(super) fn dismiss_content(&mut self, cx: &mut Context<Self>) {
        if matches!(self.content.phase, Phase::Offer) {
            self.content.phase = Phase::Idle;
        } else {
            self.content.enabled = false;
        }
        cx.notify();
    }

    pub(super) fn start_content(&mut self, cx: &mut Context<Self>) {
        if self.content.job.is_some() {
            return;
        }
        let store = match self
            .content
            .store
            .clone()
            .ok_or("Local search storage is unavailable")
        {
            Ok(dir) => dir,
            Err(e) => {
                self.content.phase = Phase::Error(e.to_string());
                cx.notify();
                return;
            }
        };
        if self.library_writer_stopping() {
            self.content.phase = Phase::WaitingForWriter;
            cx.notify();
            return;
        }
        let folder = self.content.folder.clone();
        let request = Request {
            store,
            owner: folder
                .as_deref()
                .and_then(|scope| self.index_owner(scope, cx)),
            folder,
            query: self.live_query(),
            show_ignored: self.state.read(cx).shows_ignored(),
            download: !self.content.installed,
        };
        let (tx, mut events) = futures::channel::mpsc::unbounded();
        let root = self.library_scope(cx);
        if let Some(root) = &root {
            self.listen_to_library(root);
        }
        match Job::launch(request, root.as_deref(), tx) {
            Ok(job) => self.content.job = Some(job),
            Err(error) => {
                self.content.phase = Phase::Error(error.to_string());
                cx.notify();
                return;
            }
        }
        self.content.indexed_generation = self.state.read(cx).staged().0;
        self.content.generation += 1;
        let generation = self.content.generation;
        self.content.phase = Phase::Working(
            if self.content.installed {
                "Preparing search…"
            } else {
                "Connecting…"
            }
            .into(),
        );
        cx.notify();
        cx.spawn(async move |this, cx| {
            loop {
                let message = events
                    .next()
                    .await
                    .unwrap_or_else(|| Err("Search worker stopped unexpectedly".into()));
                let finished = !matches!(&message, Ok(Some(_)));
                if this
                    .update(cx, |this, cx| this.search_event(generation, message, cx))
                    .is_err()
                    || finished
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn search_event(
        &mut self,
        generation: u64,
        message: Result<Option<Event>, String>,
        cx: &mut Context<Self>,
    ) {
        if self.content.generation != generation {
            return;
        }
        if matches!(self.content.phase, Phase::WaitingForWriter) {
            if !matches!(message, Ok(Some(_))) {
                self.content.job = None;
                self.schedule_library(cx);
                self.start_content(cx);
            }
            return;
        }
        if matches!(self.content.phase, Phase::Pausing) {
            if !matches!(message, Ok(Some(_))) {
                self.content.job = None;
                self.content.phase = Phase::Paused;
                cx.notify();
            }
            return;
        }
        self.content.phase = match message {
            Ok(Some(Event::Status(s))) => Phase::Working(s),
            Ok(Some(Event::Download(n))) => {
                self.content.saved_bytes = n;
                Phase::Download(n)
            }
            Ok(Some(Event::Results(r))) => {
                self.content.installed = true;
                self.content.visible = self.content.ordered(&r);
                Phase::Matches(r)
            }
            Ok(None) => {
                self.content.job = None;
                self.content.installed = true;
                self.schedule_library(cx);
                if self.content.folder.is_some() && self.library_scope(cx).is_some() {
                    self.start_content(cx);
                    return;
                }
                Phase::Ready
            }
            Err(s) => {
                self.content.job = None;
                Phase::Error(s)
            }
        };
        cx.notify();
    }

    fn pause_content(&mut self, cx: &mut Context<Self>) {
        if let Some(job) = self.content.job.as_ref() {
            job.stop.store(true, Ordering::Relaxed);
            let _wake = job.queries.send(self.live_query());
        }
        self.content.phase = Phase::Pausing;
        cx.notify();
    }

    fn open_hit(&mut self, path: &Path, cx: &mut Context<Self>) {
        if self.offline_reader()
            || matches!(&self.content.phase, Phase::Matches(r) if r.unavailable.is_some())
        {
            return;
        }
        self.content.selected = Some(path.to_owned());
        self.state.update(cx, |state, cx| {
            if let Some(id) = state.explorer().and_then(|e| e.tree().find_abs(path)) {
                state.show(id, cx);
            } else {
                state.open_paths(vec![path.to_owned()], Vec::new(), cx);
            }
        });
    }

    pub(super) fn preview_from_input(
        &mut self,
        event: &gpui_kit::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.key != "down"
            || event.keystroke.modifiers != gpui_kit::Modifiers::default()
            || !matches!(&self.content.phase, Phase::Matches(r) if r.query == self.live_query() && r.unavailable.is_none())
            || self.content.visible.is_empty()
        {
            return;
        }
        cx.stop_propagation();
        window.prevent_default();
        window.focus(&self.focus_handle, cx);
        self.move_hit(true, cx);
    }

    fn move_hit(&mut self, forward: bool, cx: &mut Context<Self>) {
        self.step_hit(forward, self.content.columns, cx);
    }

    fn step_hit(&mut self, forward: bool, step: usize, cx: &mut Context<Self>) {
        let Phase::Matches(r) = &self.content.phase else {
            return;
        };
        if self.content.visible.is_empty() || r.query != self.live_query() {
            return;
        }
        let pos = self
            .content
            .selected
            .as_ref()
            .and_then(|p| self.content.visible.iter().position(|hit| &hit.path == p));
        let at = pos.map_or(0, |i| {
            if forward {
                (i + step).min(self.content.visible.len() - 1)
            } else {
                i.saturating_sub(step)
            }
        });
        let hit = self.content.visible[at].path.clone();
        self.content
            .result_scroll
            .scroll_to_item(at / self.content.columns, gpui_kit::ScrollStrategy::Nearest);
        self.open_hit(&hit, cx);
    }

    fn activate_hit(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = self.content.selected.clone()
            && self.content.visible.iter().any(|hit| hit.path == path)
        {
            self.open_hit(&path, cx);
        } else {
            self.move_hit(true, cx);
        }
    }

    pub(super) fn edit_content(&mut self, cx: &mut Context<Self>) {
        let value = self.content.input.read(cx).value().trim().to_owned();
        if self.content.enabled
            && self.content.folder.is_some()
            && self.content.folder == self.search_folder(cx)
        {
            self.content.query.clone_from(&value);
            if !value.is_empty()
                && let Some(job) = &self.content.job
            {
                let _alive = job.queries.send(self.live_query());
            }
        }
        cx.notify();
    }
}
