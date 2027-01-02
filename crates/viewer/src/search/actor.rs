//! Single shared inference actor per `(search store, search settings)`.
//!
//! Coordinates background indexing and interactive search queries through one
//! resident [`SearchBackend`] (`llama-server`) so weights are never loaded
//! twice, interactive queries preempt queued background batches, scope switches
//! reuse the warm worker, and inactivity or app quit immediately unloads the
//! child process and releases `use.lock`.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow};
use image::RgbImage;

use super::backend::{self, ComputeDevice, SearchBackend};
use super::pack::{self, SearchSettings};
use super::throttle::ResourceBudget;

const UNLOAD_QUIT_DEADLINE: Duration = Duration::from_secs(2);
const UNLOAD_STORE_DEADLINE: Duration = Duration::from_secs(5);

/// Marker error indicating that loading the local model runtime failed, so
/// background indexing should stop the pass rather than skip individual files.
#[derive(Debug)]
pub(super) struct ModelLoadError(pub String);

impl std::fmt::Display for ModelLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ModelLoadError {}

/// Priority for inference requests handled by the shared actor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Priority {
    /// Foreground user query; always runs ahead of queued background batches.
    Interactive,
    /// Background indexing passage batch, image batch, or audio batch.
    Background,
}

pub(super) trait ActorBackend: Send + 'static {
    fn load(store: &Path, settings: SearchSettings) -> Result<Self>
    where
        Self: Sized;

    fn device(&self) -> ComputeDevice;

    fn encode_query(&mut self, text: &str) -> Result<Vec<f32>>;

    fn encode_passages(
        &mut self,
        formatted_passages: &[String],
        cancel: &AtomicBool,
    ) -> Result<Vec<Vec<f32>>>;

    fn encode_images(
        &mut self,
        images: &[RgbImage],
        max_soft_tokens: usize,
        cancel: &AtomicBool,
    ) -> Result<Vec<Vec<f32>>>;

    fn encode_audios(
        &mut self,
        clips_16k_mono: &[Vec<f32>],
        cancel: &AtomicBool,
    ) -> Result<Vec<Vec<f32>>>;
}

pub(super) struct LiveBackend {
    _lease: File,
    backend: Box<dyn SearchBackend>,
}

impl ActorBackend for LiveBackend {
    fn load(store: &Path, settings: SearchSettings) -> Result<Self> {
        let lease = pack::lease(store)?;
        if !pack::installed_for(store, settings.profile) {
            anyhow::bail!("Search model has been removed");
        }
        Ok(Self {
            _lease: lease,
            backend: backend::load_backend(store, settings)?,
        })
    }

    fn device(&self) -> ComputeDevice {
        self.backend.capabilities().device
    }

    fn encode_query(&mut self, text: &str) -> Result<Vec<f32>> {
        self.backend.encode_query(text)
    }

    fn encode_passages(
        &mut self,
        formatted_passages: &[String],
        cancel: &AtomicBool,
    ) -> Result<Vec<Vec<f32>>> {
        self.backend.encode_text_batch(formatted_passages, cancel)
    }

    fn encode_images(
        &mut self,
        images: &[RgbImage],
        max_soft_tokens: usize,
        cancel: &AtomicBool,
    ) -> Result<Vec<Vec<f32>>> {
        anyhow::ensure!(
            self.backend.capabilities().vision,
            "Media encoder is not enabled or installed"
        );
        let refs: Vec<&RgbImage> = images.iter().collect();
        self.backend
            .encode_image_batch(&refs, max_soft_tokens, cancel)
    }

    fn encode_audios(
        &mut self,
        clips_16k_mono: &[Vec<f32>],
        cancel: &AtomicBool,
    ) -> Result<Vec<Vec<f32>>> {
        anyhow::ensure!(
            self.backend.capabilities().audio,
            "Media encoder is not enabled or installed"
        );
        let refs: Vec<&[f32]> = clips_16k_mono.iter().map(Vec::as_slice).collect();
        self.backend.encode_audio_batch(&refs, cancel)
    }
}

enum Work {
    Query {
        text: String,
        reply: mpsc::Sender<Result<Vec<f32>>>,
    },
    Passages {
        formatted: Vec<String>,
        cancel: Arc<AtomicBool>,
        reply: mpsc::Sender<Result<Vec<Vec<f32>>>>,
    },
    Images {
        images: Vec<RgbImage>,
        max_soft_tokens: usize,
        cancel: Arc<AtomicBool>,
        reply: mpsc::Sender<Result<Vec<Vec<f32>>>>,
    },
    Audios {
        clips_16k_mono: Vec<Vec<f32>>,
        cancel: Arc<AtomicBool>,
        reply: mpsc::Sender<Result<Vec<Vec<f32>>>>,
    },
}

impl Work {
    fn is_cancelled(&self) -> bool {
        match self {
            Self::Query { .. } => false,
            Self::Passages { cancel, .. }
            | Self::Images { cancel, .. }
            | Self::Audios { cancel, .. } => cancel.load(Ordering::Relaxed),
        }
    }

    fn fail(self, error: anyhow::Error) {
        match self {
            Self::Query { reply, .. } => {
                let _sent = reply.send(Err(error));
            }
            Self::Passages { reply, .. }
            | Self::Images { reply, .. }
            | Self::Audios { reply, .. } => {
                let _sent = reply.send(Err(error));
            }
        }
    }

    fn run<B: ActorBackend>(&self, backend: &mut B) {
        match self {
            Self::Query { text, reply } => {
                let _sent = reply.send(backend.encode_query(text));
            }
            Self::Passages {
                formatted,
                cancel,
                reply,
            } => {
                let _sent = reply.send(backend.encode_passages(formatted, cancel));
            }
            Self::Images {
                images,
                max_soft_tokens,
                cancel,
                reply,
            } => {
                let _sent = reply.send(backend.encode_images(images, *max_soft_tokens, cancel));
            }
            Self::Audios {
                clips_16k_mono,
                cancel,
                reply,
            } => {
                let _sent = reply.send(backend.encode_audios(clips_16k_mono, cancel));
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkerLifecycle {
    Stopped,
    Idle,
    Busy,
}

struct QueueState {
    interactive: VecDeque<Work>,
    background: VecDeque<Work>,
    lifecycle: WorkerLifecycle,
    loaded: bool,
    active_device: Option<ComputeDevice>,
    load_count: u64,
    unload_count: u64,
    unload_requested: bool,
    unload_ack: u64,
    idle_timeout: Duration,
}

impl QueueState {
    fn new(idle_timeout: Duration) -> Self {
        Self {
            interactive: VecDeque::new(),
            background: VecDeque::new(),
            lifecycle: WorkerLifecycle::Stopped,
            loaded: false,
            active_device: None,
            load_count: 0,
            unload_count: 0,
            unload_requested: false,
            unload_ack: 0,
            idle_timeout,
        }
    }

    fn drain_queued(&mut self) -> Vec<Work> {
        let mut drained = Vec::with_capacity(self.interactive.len() + self.background.len());
        drained.extend(self.interactive.drain(..));
        drained.extend(self.background.drain(..));
        drained
    }

    fn pop_next(&mut self) -> Option<Work> {
        self.interactive
            .pop_front()
            .or_else(|| self.background.pop_front())
    }
}

/// Shared priority-scheduled inference handle parameterized by backend.
pub(super) struct Actor<B: ActorBackend = LiveBackend> {
    store: PathBuf,
    settings: SearchSettings,
    inner: Arc<(Mutex<QueueState>, Condvar)>,
    _backend: std::marker::PhantomData<fn() -> B>,
}

impl<B: ActorBackend> Actor<B> {
    pub(super) fn new(store: PathBuf, settings: SearchSettings, idle_timeout: Duration) -> Self {
        Self {
            store,
            settings,
            inner: Arc::new((Mutex::new(QueueState::new(idle_timeout)), Condvar::new())),
            _backend: std::marker::PhantomData,
        }
    }

    pub(super) const fn settings(&self) -> SearchSettings {
        self.settings
    }

    pub(super) fn is_loaded(&self) -> bool {
        let (lock, _) = &*self.inner;
        lock.lock().unwrap_or_else(PoisonError::into_inner).loaded
    }

    pub(super) fn active_device(&self) -> Option<ComputeDevice> {
        let (lock, _) = &*self.inner;
        lock.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active_device
    }

    fn ensure_worker(&self, state: &mut QueueState) -> Result<()> {
        if state.lifecycle != WorkerLifecycle::Stopped {
            return Ok(());
        }
        let store = self.store.clone();
        let settings = self.settings;
        let inner = Arc::clone(&self.inner);
        std::thread::Builder::new()
            .name("encoder-actor".into())
            .spawn(move || worker_loop::<B>(&store, settings, &inner))
            .context("Spawn shared encoder actor")?;
        state.lifecycle = WorkerLifecycle::Idle;
        Ok(())
    }

    fn enqueue(&self, priority: Priority, work: Work) -> Result<()> {
        let (lock, cv) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        self.ensure_worker(&mut state)?;
        match priority {
            Priority::Interactive => state.interactive.push_back(work),
            Priority::Background => state.background.push_back(work),
        }
        cv.notify_all();
        Ok(())
    }

    /// Encodes a search query at [`Priority::Interactive`], preempting any
    /// queued background indexing work.
    pub(super) fn encode_query(&self, text: &str) -> Result<Vec<f32>> {
        let (tx, rx) = mpsc::channel();
        self.enqueue(
            Priority::Interactive,
            Work::Query {
                text: text.to_owned(),
                reply: tx,
            },
        )?;
        rx.recv().context("Search encoder worker stopped")?
    }

    /// Encodes a batch of already-formatted text passages at
    /// [`Priority::Background`].
    pub(super) fn encode_passages(
        &self,
        formatted: Vec<String>,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Vec<Vec<f32>>> {
        self.encode_passages_with_priority(Priority::Background, formatted, cancel)
    }

    pub(super) fn encode_passages_interactive(
        &self,
        formatted: Vec<String>,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Vec<Vec<f32>>> {
        self.encode_passages_with_priority(Priority::Interactive, formatted, cancel)
    }

    fn encode_passages_with_priority(
        &self,
        priority: Priority,
        formatted: Vec<String>,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Vec<Vec<f32>>> {
        if cancel.load(Ordering::Relaxed) {
            anyhow::bail!("Paused");
        }
        let (tx, rx) = mpsc::channel();
        self.enqueue(
            priority,
            Work::Passages {
                formatted,
                cancel: Arc::clone(cancel),
                reply: tx,
            },
        )?;
        rx.recv().context("Search encoder worker stopped")?
    }

    /// Encodes a batch of decoded RGB8 images at [`Priority::Background`].
    pub(super) fn encode_images(
        &self,
        images: Vec<RgbImage>,
        max_soft_tokens: usize,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Vec<Vec<f32>>> {
        self.encode_images_with_priority(Priority::Background, images, max_soft_tokens, cancel)
    }

    pub(super) fn encode_images_interactive(
        &self,
        images: Vec<RgbImage>,
        max_soft_tokens: usize,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Vec<Vec<f32>>> {
        self.encode_images_with_priority(Priority::Interactive, images, max_soft_tokens, cancel)
    }

    fn encode_images_with_priority(
        &self,
        priority: Priority,
        images: Vec<RgbImage>,
        max_soft_tokens: usize,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Vec<Vec<f32>>> {
        if cancel.load(Ordering::Relaxed) {
            anyhow::bail!("Paused");
        }
        let (tx, rx) = mpsc::channel();
        self.enqueue(
            priority,
            Work::Images {
                images,
                max_soft_tokens,
                cancel: Arc::clone(cancel),
                reply: tx,
            },
        )?;
        rx.recv().context("Search encoder worker stopped")?
    }

    /// Encodes one decoded RGB8 image at [`Priority::Background`].
    pub(super) fn encode_image(
        &self,
        rgb: RgbImage,
        max_soft_tokens: usize,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Vec<f32>> {
        self.encode_images(vec![rgb], max_soft_tokens, cancel)?
            .into_iter()
            .next()
            .context("Missing image embedding")
    }

    pub(super) fn encode_image_interactive(
        &self,
        rgb: RgbImage,
        max_soft_tokens: usize,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Vec<f32>> {
        self.encode_images_interactive(vec![rgb], max_soft_tokens, cancel)?
            .into_iter()
            .next()
            .context("Missing image embedding")
    }

    /// Encodes a batch of 16 kHz mono audio windows at [`Priority::Background`].
    pub(super) fn encode_audios(
        &self,
        clips_16k_mono: Vec<Vec<f32>>,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Vec<Vec<f32>>> {
        self.encode_audios_with_priority(Priority::Background, clips_16k_mono, cancel)
    }

    pub(super) fn encode_audios_interactive(
        &self,
        clips_16k_mono: Vec<Vec<f32>>,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Vec<Vec<f32>>> {
        self.encode_audios_with_priority(Priority::Interactive, clips_16k_mono, cancel)
    }

    fn encode_audios_with_priority(
        &self,
        priority: Priority,
        clips_16k_mono: Vec<Vec<f32>>,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Vec<Vec<f32>>> {
        if cancel.load(Ordering::Relaxed) {
            anyhow::bail!("Paused");
        }
        let (tx, rx) = mpsc::channel();
        self.enqueue(
            priority,
            Work::Audios {
                clips_16k_mono,
                cancel: Arc::clone(cancel),
                reply: tx,
            },
        )?;
        rx.recv().context("Search encoder worker stopped")?
    }

    #[cfg(test)]
    pub(super) fn unload_and_wait(&self) {
        self.unload_and_wait_timeout(UNLOAD_STORE_DEADLINE, false);
    }

    pub(super) fn unload_and_wait_timeout(&self, deadline: Duration, force_kill: bool) {
        let (lock, cv) = &*self.inner;
        let (target_ack, drained, is_busy) = {
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            let drained = state.drain_queued();
            if !state.loaded && state.lifecycle != WorkerLifecycle::Busy {
                drop(state);
                for work in drained {
                    work.fail(anyhow::Error::new(ModelLoadError(
                        "Search runtime unloading".to_owned(),
                    )));
                }
                return;
            }
            let target_ack = state.unload_ack + 1;
            state.unload_requested = true;
            let is_busy = state.lifecycle == WorkerLifecycle::Busy;
            cv.notify_all();
            (target_ack, drained, is_busy)
        };
        for work in drained {
            work.fail(anyhow::Error::new(ModelLoadError(
                "Search runtime unloading".to_owned(),
            )));
        }
        let mut killed = force_kill && is_busy;
        if killed {
            backend::llama::terminate_server(&self.store, self.settings);
        }
        let started = Instant::now();
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while state.unload_ack < target_ack {
            let elapsed = started.elapsed();
            if elapsed >= deadline {
                drop(state);
                backend::llama::terminate_server(&self.store, self.settings);
                return;
            }
            if !killed && elapsed >= Duration::from_millis(200) {
                drop(state);
                backend::llama::terminate_server(&self.store, self.settings);
                killed = true;
                state = lock.lock().unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            let wait_for = deadline
                .saturating_sub(elapsed)
                .min(Duration::from_millis(200));
            let (guard, _) = cv
                .wait_timeout(state, wait_for)
                .unwrap_or_else(PoisonError::into_inner);
            state = guard;
        }
    }

    #[cfg(test)]
    fn metrics(&self) -> (bool, u64, u64) {
        let (lock, _) = &*self.inner;
        let state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        (state.loaded, state.load_count, state.unload_count)
    }
}

fn drop_backend<B: ActorBackend>(backend: &mut Option<B>, state: &mut QueueState) {
    if backend.take().is_some() {
        state.loaded = false;
        state.active_device = None;
        state.unload_count += 1;
    }
}

fn worker_loop<B: ActorBackend>(
    store: &Path,
    settings: SearchSettings,
    inner: &(Mutex<QueueState>, Condvar),
) {
    let (lock, cv) = inner;
    let mut backend: Option<B> = None;
    let mut last_activity = Instant::now();

    loop {
        let work = {
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            if state.lifecycle == WorkerLifecycle::Busy {
                state.lifecycle = WorkerLifecycle::Idle;
            }
            loop {
                if state.unload_requested {
                    drop_backend(&mut backend, &mut state);
                    state.unload_requested = false;
                    state.unload_ack += 1;
                    cv.notify_all();
                }
                if let Some(work) = state.pop_next() {
                    state.lifecycle = WorkerLifecycle::Busy;
                    break work;
                }
                if backend.is_some() {
                    let timeout = state.idle_timeout;
                    let elapsed = last_activity.elapsed();
                    if elapsed >= timeout {
                        drop_backend(&mut backend, &mut state);
                        cv.notify_all();
                        continue;
                    }
                    let remaining = timeout.saturating_sub(elapsed);
                    let (guard, _) = cv
                        .wait_timeout(state, remaining)
                        .unwrap_or_else(PoisonError::into_inner);
                    state = guard;
                } else {
                    state = cv.wait(state).unwrap_or_else(PoisonError::into_inner);
                }
            }
        };

        if work.is_cancelled() {
            work.fail(anyhow!("Paused"));
            continue;
        }

        if backend.is_none() {
            let loaded = catch_unwind(|| B::load(store, settings))
                .unwrap_or_else(|_| Err(anyhow!("Search encoder panicked while loading")));
            match loaded {
                Ok(loaded) => {
                    let device = loaded.device();
                    backend = Some(loaded);
                    let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    state.loaded = true;
                    state.active_device = Some(device);
                    state.load_count += 1;
                    if state.unload_requested {
                        drop_backend(&mut backend, &mut state);
                        state.unload_requested = false;
                        state.unload_ack += 1;
                        cv.notify_all();
                        drop(state);
                        work.fail(anyhow::Error::new(ModelLoadError(
                            "Search runtime unloading".to_owned(),
                        )));
                        continue;
                    }
                }
                Err(error) => {
                    work.fail(anyhow::Error::new(ModelLoadError(format!("{error:#}"))));
                    continue;
                }
            }
        }

        if let Some(active) = backend.as_mut() {
            if catch_unwind(AssertUnwindSafe(|| work.run(active))).is_err() {
                let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
                drop_backend(&mut backend, &mut state);
                work.fail(anyhow!("Search encoder panicked during inference"));
            }
            last_activity = Instant::now();
        }
    }
}

type ActorKey = (PathBuf, SearchSettings);

static ACTORS: LazyLock<Mutex<HashMap<ActorKey, Arc<Actor<LiveBackend>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn registry_key(store: &Path) -> PathBuf {
    explorer::canonical(store).unwrap_or_else(|_| store.to_owned())
}

/// Returns the process-wide shared encoder actor for `(store, settings)`.
pub(super) fn for_store(store: &Path, settings: SearchSettings) -> Arc<Actor<LiveBackend>> {
    let key = (registry_key(store), settings);
    let mut map = ACTORS.lock().unwrap_or_else(PoisonError::into_inner);
    Arc::clone(map.entry(key.clone()).or_insert_with(|| {
        let idle = ResourceBudget::for_settings(key.1).idle_timeout;
        Arc::new(Actor::new(key.0, key.1, idle))
    }))
}

fn actors_of(store: &Path, spared: Option<SearchSettings>) -> Vec<Arc<Actor<LiveBackend>>> {
    let store = registry_key(store);
    let map = ACTORS.lock().unwrap_or_else(PoisonError::into_inner);
    map.iter()
        .filter(|((path, settings), _)| *path == store && Some(*settings) != spared)
        .map(|(_, actor)| Arc::clone(actor))
        .collect()
}

/// Unloads any resident worker held for `store` (across all settings but
/// `spared`) and waits until processes and `use.lock` leases have been released.
pub(super) fn unload_store(store: &Path, spared: Option<SearchSettings>) {
    for actor in actors_of(store, spared) {
        actor.unload_and_wait_timeout(UNLOAD_STORE_DEADLINE, false);
    }
}

#[cfg(test)]
pub(crate) fn pretend_loaded(store: &Path, settings: SearchSettings) {
    let actor = for_store(store, settings);
    let mut state = actor.inner.0.lock().unwrap();
    actor.ensure_worker(&mut state).unwrap();
    state.loaded = true;
}

#[cfg(test)]
pub(crate) fn unloads(store: &Path, settings: SearchSettings) -> u64 {
    let actor = for_store(store, settings);
    actor.inner.0.lock().unwrap().unload_ack
}

pub(super) fn unload_all() {
    backend::llama::terminate_all_processes();
    let actors: Vec<_> = {
        let map = ACTORS.lock().unwrap_or_else(PoisonError::into_inner);
        map.values().cloned().collect()
    };
    for actor in actors {
        actor.unload_and_wait_timeout(UNLOAD_QUIT_DEADLINE, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::pack::ComputeMode;
    use std::sync::Barrier;

    static FAKE_HOOK: LazyLock<Mutex<Option<FakeHooks>>> = LazyLock::new(|| Mutex::new(None));

    struct FakeHooks {
        order: Arc<Mutex<Vec<String>>>,
        device: ComputeDevice,
        block_first_bg: Option<(Arc<Barrier>, Arc<Barrier>)>,
        unload_tx: Option<mpsc::Sender<()>>,
    }

    struct FakeBackend {
        order: Arc<Mutex<Vec<String>>>,
        device: ComputeDevice,
        block_first_bg: Option<(Arc<Barrier>, Arc<Barrier>)>,
        unload_tx: Option<mpsc::Sender<()>>,
    }

    impl Drop for FakeBackend {
        fn drop(&mut self) {
            if let Some(tx) = &self.unload_tx {
                let _sent = tx.send(());
            }
        }
    }

    impl ActorBackend for FakeBackend {
        fn load(_store: &Path, _settings: SearchSettings) -> Result<Self> {
            let guard = FAKE_HOOK.lock().unwrap_or_else(PoisonError::into_inner);
            let hooks = guard.as_ref().expect("fake hooks configured");
            Ok(Self {
                order: Arc::clone(&hooks.order),
                device: hooks.device,
                block_first_bg: hooks.block_first_bg.clone(),
                unload_tx: hooks.unload_tx.clone(),
            })
        }

        fn device(&self) -> ComputeDevice {
            self.device
        }

        fn encode_query(&mut self, text: &str) -> Result<Vec<f32>> {
            assert_ne!(text, "panic", "simulated backend failure");
            self.order
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(format!("query:{text}"));
            Ok(vec![1.0; super::super::encoder::WIDTH])
        }

        fn encode_passages(
            &mut self,
            formatted_passages: &[String],
            _cancel: &AtomicBool,
        ) -> Result<Vec<Vec<f32>>> {
            let label = formatted_passages.first().cloned().unwrap_or_default();
            self.order
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(format!("bg:{label}"));
            if label == "bg-0"
                && let Some((entered, release)) = self.block_first_bg.take()
            {
                entered.wait();
                release.wait();
            }
            Ok(formatted_passages
                .iter()
                .map(|_| vec![0.5; super::super::encoder::WIDTH])
                .collect())
        }

        fn encode_images(
            &mut self,
            images: &[RgbImage],
            _max_soft_tokens: usize,
            _cancel: &AtomicBool,
        ) -> Result<Vec<Vec<f32>>> {
            self.order
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(format!("images:{}", images.len()));
            Ok(images
                .iter()
                .map(|_| vec![0.25; super::super::encoder::WIDTH])
                .collect())
        }

        fn encode_audios(
            &mut self,
            clips: &[Vec<f32>],
            _cancel: &AtomicBool,
        ) -> Result<Vec<Vec<f32>>> {
            self.order
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(format!("audios:{}", clips.len()));
            Ok(clips
                .iter()
                .map(|_| vec![0.125; super::super::encoder::WIDTH])
                .collect())
        }
    }

    #[test]
    fn a_change_of_settings_spares_the_worker_of_the_new_ones() {
        let store = tempfile::tempdir().unwrap();
        let old = SearchSettings::default();
        let new = SearchSettings {
            compute: ComputeMode::Cpu,
            ..old
        };
        for settings in [old, new] {
            for_store(store.path(), settings);
        }
        let doomed = |spared| actors_of(store.path(), spared);
        assert_eq!(doomed(None).len(), 2);
        let doomed = doomed(Some(new));
        assert_eq!(doomed.len(), 1);
        assert_eq!(doomed[0].settings(), old);
    }

    #[test]
    fn a_paused_download_leaves_alone_what_was_started_meanwhile() {
        let store = tempfile::tempdir().unwrap();
        let actor = for_store(store.path(), SearchSettings::default());
        let (lock, _) = &*actor.inner;
        let never = AtomicBool::new(false);
        let paused =
            super::super::unloading_encoders_after(store.path(), "model_install", &never, |_| {
                lock.lock().unwrap().loaded = true;
                Err(anyhow!("Paused"))
            });
        assert_eq!(paused.unwrap_err().to_string(), "Paused");
        assert!(!lock.lock().unwrap().unload_requested);
    }

    #[test]
    fn a_download_leaves_alone_the_indexing_under_way() {
        let store = tempfile::tempdir().unwrap();
        let store = store.path();
        let settings = SearchSettings::default();
        let install = |paused: bool| {
            super::super::install_media(store, settings.profile, &AtomicBool::new(paused), |_| {})
        };
        pretend_loaded(store, settings);
        assert_eq!(install(true).unwrap_err().to_string(), "Paused");
        let (profile, paused) = (settings.profile, AtomicBool::new(true));
        let model = super::super::repair_model(store, profile, false, &paused, |_| {});
        let media = super::super::repair_media(store, profile, &paused, |_| {});
        for repair in [model, media] {
            assert_eq!(repair.unwrap_err().to_string(), "Paused");
        }
        assert_eq!(unloads(store, settings), 0);

        pack::create_sparse_media_for(store, settings.profile);
        install(false).unwrap();
        assert_eq!(
            unloads(store, settings),
            1,
            "it did not know of the encoder"
        );
    }

    static TEST_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

    #[test]
    fn encoder_panic_releases_the_caller_and_next_request_loads_afresh() {
        let _serial = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        *FAKE_HOOK.lock().unwrap() = Some(FakeHooks {
            order: Arc::default(),
            device: ComputeDevice::Gpu,
            block_first_bg: None,
            unload_tx: None,
        });
        let actor = Actor::<FakeBackend>::new(
            PathBuf::from("test-store"),
            SearchSettings::default(),
            Duration::from_secs(60),
        );
        let error = actor.encode_query("panic").unwrap_err();
        assert!(error.to_string().contains("panicked"));
        assert_eq!(actor.metrics(), (false, 1, 1));
        assert_eq!(
            actor.encode_query("retry").unwrap().len(),
            super::super::encoder::WIDTH
        );
        actor.unload_and_wait();
        assert_eq!(actor.metrics(), (false, 2, 2));
        *FAKE_HOOK.lock().unwrap() = None;
    }

    #[test]
    fn shared_actor_reuses_single_instance_and_preempts_background_for_queries() {
        let _serial = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let order = Arc::new(Mutex::new(Vec::new()));
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        *FAKE_HOOK.lock().unwrap() = Some(FakeHooks {
            order: Arc::clone(&order),
            device: ComputeDevice::Cpu,
            block_first_bg: Some((Arc::clone(&entered), Arc::clone(&release))),
            unload_tx: None,
        });

        let actor = Arc::new(Actor::<FakeBackend>::new(
            PathBuf::from("test-store"),
            SearchSettings::default(),
            Duration::from_secs(60),
        ));
        let cancel = Arc::new(AtomicBool::new(false));

        let a0 = Arc::clone(&actor);
        let c0 = Arc::clone(&cancel);
        let t0 = std::thread::spawn(move || a0.encode_passages(vec!["bg-0".into()], &c0).unwrap());
        entered.wait();

        let a1 = Arc::clone(&actor);
        let c1 = Arc::clone(&cancel);
        let t1 = std::thread::spawn(move || a1.encode_passages(vec!["bg-1".into()], &c1).unwrap());
        let a2 = Arc::clone(&actor);
        let c2 = Arc::clone(&cancel);
        let t2 = std::thread::spawn(move || a2.encode_passages(vec!["bg-2".into()], &c2).unwrap());

        let (lock, _) = &*actor.inner;
        while lock.lock().unwrap().background.len() < 2 {
            std::thread::yield_now();
        }
        let aq = Arc::clone(&actor);
        let tq = std::thread::spawn(move || aq.encode_query("urgent").unwrap());
        while lock.lock().unwrap().interactive.is_empty() {
            std::thread::yield_now();
        }

        release.wait();
        t0.join().unwrap();
        tq.join().unwrap();
        t1.join().unwrap();
        t2.join().unwrap();

        let executed = order.lock().unwrap().clone();
        assert_eq!(executed[0], "bg:bg-0");
        assert_eq!(executed[1], "query:urgent");
        assert_eq!(executed.len(), 4);

        let (loaded, loads, unloads) = actor.metrics();
        assert!(loaded);
        assert_eq!(actor.active_device(), Some(ComputeDevice::Cpu));
        assert_eq!(loads, 1);
        assert_eq!(unloads, 0);

        actor.unload_and_wait();
        let (loaded, loads, unloads) = actor.metrics();
        assert!(!loaded);
        assert_eq!(actor.active_device(), None);
        assert_eq!(loads, 1);
        assert_eq!(unloads, 1);

        actor.encode_query("after-unload").unwrap();
        let (loaded, loads, unloads) = actor.metrics();
        assert!(loaded);
        assert_eq!(loads, 2);
        assert_eq!(unloads, 1);
    }

    #[test]
    fn idle_timeout_unloads_resident_model_and_reloads_transparently() {
        let _serial = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let order = Arc::new(Mutex::new(Vec::new()));
        let (unload_tx, unload_rx) = mpsc::channel();
        *FAKE_HOOK.lock().unwrap() = Some(FakeHooks {
            order,
            device: ComputeDevice::Gpu,
            block_first_bg: None,
            unload_tx: Some(unload_tx),
        });

        let actor = Actor::<FakeBackend>::new(
            PathBuf::from("test-store-idle"),
            SearchSettings::default(),
            Duration::from_millis(5),
        );
        actor.encode_query("first").unwrap();
        assert_eq!(actor.metrics().1, 1);

        unload_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("idle timeout unloads resident backend");

        let (loaded, loads, unloads) = actor.metrics();
        assert!(!loaded);
        assert_eq!(loads, 1);
        assert_eq!(unloads, 1);

        actor.encode_query("second").unwrap();
        let (loaded, loads, unloads) = actor.metrics();
        assert!(loaded);
        assert_eq!(loads, 2);
        assert_eq!(unloads, 1);
    }

    #[test]
    fn unload_fails_queued_work_immediately_and_respects_hard_deadline() {
        let _serial = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        *FAKE_HOOK.lock().unwrap() = Some(FakeHooks {
            order: Arc::default(),
            device: ComputeDevice::Gpu,
            block_first_bg: Some((Arc::clone(&entered), Arc::clone(&release))),
            unload_tx: None,
        });
        let actor = Arc::new(Actor::<FakeBackend>::new(
            PathBuf::from("test-store-deadline"),
            SearchSettings::default(),
            Duration::from_secs(60),
        ));
        let cancel = Arc::new(AtomicBool::new(false));
        let a0 = Arc::clone(&actor);
        let c0 = Arc::clone(&cancel);
        let t0 = std::thread::spawn(move || a0.encode_passages(vec!["bg-0".into()], &c0));
        entered.wait();

        let a1 = Arc::clone(&actor);
        let c1 = Arc::clone(&cancel);
        let t1 = std::thread::spawn(move || a1.encode_passages(vec!["bg-1".into()], &c1));
        let (lock, _) = &*actor.inner;
        while lock.lock().unwrap().background.is_empty() {
            std::thread::yield_now();
        }

        let started = Instant::now();
        actor.unload_and_wait_timeout(Duration::from_millis(40), true);
        assert!(started.elapsed() < Duration::from_secs(1));
        t1.join().unwrap().unwrap_err();

        release.wait();
        let _ok = t0.join().unwrap();
        *FAKE_HOOK.lock().unwrap() = None;
    }
}
