//! Single shared inference actor per search store.
//!
//! Coordinates background indexing and interactive search queries through one
//! resident [`Encoder`] instance so the 1.5 GB model is never loaded twice,
//! interactive queries preempt queued background batches, scope switches reuse
//! the warm model, and inactivity automatically unloads weights and releases
//! `use.lock`.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow};

use super::encoder::Encoder;
use super::pack;

/// Default inactivity window before the resident model and GPU buffers unload.
pub(super) const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// Marker error indicating that loading the local model weights failed, so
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
    /// Background indexing passage batch or image.
    Background,
}

pub(super) trait Backend: Send + 'static {
    fn load(store: &Path) -> Result<Self>
    where
        Self: Sized;

    fn encode_query(&mut self, text: &str) -> Result<Vec<f32>>;

    fn encode_passages(
        &mut self,
        formatted_passages: &[String],
        cancel: &AtomicBool,
    ) -> Result<Vec<Vec<f32>>>;

    fn encode_image(&mut self, file: File, cancel: &AtomicBool) -> Result<Vec<f32>>;
}

pub(super) struct LiveBackend {
    _lease: File,
    encoder: Encoder,
}

impl Backend for LiveBackend {
    fn load(store: &Path) -> Result<Self> {
        let lease = pack::lease(store)?;
        if !pack::installed(store) {
            anyhow::bail!("Search model has been removed");
        }
        let encoder = Encoder::load(&store.join(pack::REVISION))?;
        Ok(Self {
            _lease: lease,
            encoder,
        })
    }

    fn encode_query(&mut self, text: &str) -> Result<Vec<f32>> {
        self.encoder.query(text)
    }

    fn encode_passages(
        &mut self,
        formatted_passages: &[String],
        cancel: &AtomicBool,
    ) -> Result<Vec<Vec<f32>>> {
        self.encoder
            .encode_formatted_passages(formatted_passages, cancel)
    }

    fn encode_image(&mut self, file: File, cancel: &AtomicBool) -> Result<Vec<f32>> {
        self.encoder.encode_image_vectors(file, cancel)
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
    Image {
        file: File,
        cancel: Arc<AtomicBool>,
        reply: mpsc::Sender<Result<Vec<f32>>>,
    },
}

impl Work {
    fn is_cancelled(&self) -> bool {
        match self {
            Self::Query { .. } => false,
            Self::Passages { cancel, .. } | Self::Image { cancel, .. } => {
                cancel.load(Ordering::Relaxed)
            }
        }
    }

    fn fail(self, error: anyhow::Error) {
        match self {
            Self::Query { reply, .. } | Self::Image { reply, .. } => {
                let _sent = reply.send(Err(error));
            }
            Self::Passages { reply, .. } => {
                let _sent = reply.send(Err(error));
            }
        }
    }

    fn run<B: Backend>(self, backend: &mut B) {
        match self {
            Self::Query { text, reply } => {
                let _sent = reply.send(backend.encode_query(&text));
            }
            Self::Passages {
                formatted,
                cancel,
                reply,
            } => {
                let _sent = reply.send(backend.encode_passages(&formatted, &cancel));
            }
            Self::Image {
                file,
                cancel,
                reply,
            } => {
                let _sent = reply.send(backend.encode_image(file, &cancel));
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkerLifecycle {
    Stopped,
    Idle,
    Busy,
    Shutdown,
}

struct QueueState {
    interactive: VecDeque<Work>,
    background: VecDeque<Work>,
    lifecycle: WorkerLifecycle,
    loaded: bool,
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
            load_count: 0,
            unload_count: 0,
            unload_requested: false,
            unload_ack: 0,
            idle_timeout,
        }
    }

    fn pop_next(&mut self) -> Option<Work> {
        self.interactive
            .pop_front()
            .or_else(|| self.background.pop_front())
    }
}

/// Shared priority-scheduled inference handle parameterized by backend.
pub(super) struct Actor<B: Backend = LiveBackend> {
    store: PathBuf,
    inner: Arc<(Mutex<QueueState>, Condvar)>,
    _backend: std::marker::PhantomData<fn() -> B>,
}

impl<B: Backend> Actor<B> {
    pub(super) fn new(store: PathBuf, idle_timeout: Duration) -> Self {
        Self {
            store,
            inner: Arc::new((Mutex::new(QueueState::new(idle_timeout)), Condvar::new())),
            _backend: std::marker::PhantomData,
        }
    }

    fn ensure_worker(&self, state: &mut QueueState) -> Result<()> {
        if state.lifecycle != WorkerLifecycle::Stopped {
            return Ok(());
        }
        let store = self.store.clone();
        let inner = Arc::clone(&self.inner);
        std::thread::Builder::new()
            .name("encoder-actor".into())
            .spawn(move || worker_loop::<B>(&store, &inner))
            .context("Spawn shared encoder actor")?;
        state.lifecycle = WorkerLifecycle::Idle;
        Ok(())
    }

    fn enqueue(&self, priority: Priority, work: Work) -> Result<()> {
        let (lock, cv) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if state.lifecycle == WorkerLifecycle::Shutdown {
            anyhow::bail!("Search encoder actor shut down");
        }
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
        if cancel.load(Ordering::Relaxed) {
            anyhow::bail!("Paused");
        }
        let (tx, rx) = mpsc::channel();
        self.enqueue(
            Priority::Background,
            Work::Passages {
                formatted,
                cancel: Arc::clone(cancel),
                reply: tx,
            },
        )?;
        rx.recv().context("Search encoder worker stopped")?
    }

    /// Encodes one image file at [`Priority::Background`].
    pub(super) fn encode_image(&self, file: File, cancel: &Arc<AtomicBool>) -> Result<Vec<f32>> {
        if cancel.load(Ordering::Relaxed) {
            anyhow::bail!("Paused");
        }
        let (tx, rx) = mpsc::channel();
        self.enqueue(
            Priority::Background,
            Work::Image {
                file,
                cancel: Arc::clone(cancel),
                reply: tx,
            },
        )?;
        rx.recv().context("Search encoder worker stopped")?
    }

    /// Synchronously unloads any resident model (and its `use.lock` lease) so
    /// model removal or repair can acquire an exclusive lock cleanly.
    pub(super) fn unload_and_wait(&self) {
        let (lock, cv) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(
            state.lifecycle,
            WorkerLifecycle::Stopped | WorkerLifecycle::Shutdown
        ) || (!state.loaded
            && state.lifecycle != WorkerLifecycle::Busy
            && state.interactive.is_empty()
            && state.background.is_empty())
        {
            return;
        }
        let target_ack = state.unload_ack + 1;
        state.unload_requested = true;
        cv.notify_all();
        while state.unload_ack < target_ack && state.lifecycle != WorkerLifecycle::Shutdown {
            state = cv.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }

    #[cfg(test)]
    fn metrics(&self) -> (bool, u64, u64) {
        let (lock, _) = &*self.inner;
        let state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        (state.loaded, state.load_count, state.unload_count)
    }

    #[cfg(test)]
    fn shutdown(&self) {
        let (lock, cv) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        state.lifecycle = WorkerLifecycle::Shutdown;
        cv.notify_all();
    }
}

fn drop_backend<B: Backend>(backend: &mut Option<B>, state: &mut QueueState, count_unload: bool) {
    if backend.take().is_some() {
        state.loaded = false;
        if count_unload {
            state.unload_count += 1;
        }
    }
}

fn worker_loop<B: Backend>(store: &Path, inner: &(Mutex<QueueState>, Condvar)) {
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
                    drop_backend(&mut backend, &mut state, true);
                    state.unload_requested = false;
                    state.unload_ack += 1;
                    cv.notify_all();
                }
                if state.lifecycle == WorkerLifecycle::Shutdown {
                    drop_backend(&mut backend, &mut state, false);
                    state.unload_ack += 1;
                    cv.notify_all();
                    return;
                }
                if let Some(work) = state.pop_next() {
                    state.lifecycle = WorkerLifecycle::Busy;
                    break work;
                }
                if backend.is_some() {
                    let timeout = state.idle_timeout;
                    let elapsed = last_activity.elapsed();
                    if elapsed >= timeout {
                        drop_backend(&mut backend, &mut state, true);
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
            match B::load(store) {
                Ok(loaded) => {
                    backend = Some(loaded);
                    let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    state.loaded = true;
                    state.load_count += 1;
                }
                Err(error) => {
                    work.fail(anyhow::Error::new(ModelLoadError(format!("{error:#}"))));
                    continue;
                }
            }
        }

        if let Some(active) = backend.as_mut() {
            work.run(active);
            last_activity = Instant::now();
        }
    }
}

static ACTORS: LazyLock<Mutex<HashMap<PathBuf, Arc<Actor<LiveBackend>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn registry_key(store: &Path) -> PathBuf {
    explorer::canonical(store).unwrap_or_else(|_| store.to_owned())
}

/// Returns the process-wide shared encoder actor for `store`.
pub(super) fn for_store(store: &Path) -> Arc<Actor<LiveBackend>> {
    let key = registry_key(store);
    let mut map = ACTORS.lock().unwrap_or_else(PoisonError::into_inner);
    Arc::clone(
        map.entry(key.clone())
            .or_insert_with(|| Arc::new(Actor::new(key, DEFAULT_IDLE_TIMEOUT))),
    )
}

/// Unloads any resident model held for `store` and waits until its weights and
/// `use.lock` lease have been dropped.
pub(super) fn unload_store(store: &Path) {
    let key = registry_key(store);
    let actor = {
        let map = ACTORS.lock().unwrap_or_else(PoisonError::into_inner);
        map.get(&key).cloned()
    };
    if let Some(actor) = actor {
        actor.unload_and_wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    static FAKE_HOOK: LazyLock<Mutex<Option<FakeHooks>>> = LazyLock::new(|| Mutex::new(None));

    struct FakeHooks {
        order: Arc<Mutex<Vec<String>>>,
        block_first_bg: Option<(Arc<Barrier>, Arc<Barrier>)>,
        unload_tx: Option<mpsc::Sender<()>>,
    }

    struct FakeBackend {
        order: Arc<Mutex<Vec<String>>>,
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

    impl Backend for FakeBackend {
        fn load(_store: &Path) -> Result<Self> {
            let guard = FAKE_HOOK.lock().unwrap_or_else(PoisonError::into_inner);
            let hooks = guard.as_ref().expect("fake hooks configured");
            Ok(Self {
                order: Arc::clone(&hooks.order),
                block_first_bg: hooks.block_first_bg.clone(),
                unload_tx: hooks.unload_tx.clone(),
            })
        }

        fn encode_query(&mut self, text: &str) -> Result<Vec<f32>> {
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

        fn encode_image(&mut self, _file: File, _cancel: &AtomicBool) -> Result<Vec<f32>> {
            self.order
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push("image".into());
            Ok(vec![0.25; super::super::encoder::WIDTH])
        }
    }

    // Serialize fake-backend tests since FakeBackend reads a static test hook.
    static TEST_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

    #[test]
    fn shared_actor_reuses_single_instance_and_preempts_background_for_queries() {
        let _serial = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let order = Arc::new(Mutex::new(Vec::new()));
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        *FAKE_HOOK.lock().unwrap() = Some(FakeHooks {
            order: Arc::clone(&order),
            block_first_bg: Some((Arc::clone(&entered), Arc::clone(&release))),
            unload_tx: None,
        });

        let actor = Arc::new(Actor::<FakeBackend>::new(
            PathBuf::from("test-store"),
            Duration::from_secs(60),
        ));
        let cancel = Arc::new(AtomicBool::new(false));

        // Start bg-0 and wait until it is executing inside the actor.
        let a0 = Arc::clone(&actor);
        let c0 = Arc::clone(&cancel);
        let t0 = std::thread::spawn(move || a0.encode_passages(vec!["bg-0".into()], &c0).unwrap());
        entered.wait();

        // Queue two background batches followed by an interactive query.
        let a1 = Arc::clone(&actor);
        let c1 = Arc::clone(&cancel);
        let t1 = std::thread::spawn(move || a1.encode_passages(vec!["bg-1".into()], &c1).unwrap());
        let a2 = Arc::clone(&actor);
        let c2 = Arc::clone(&cancel);
        let t2 = std::thread::spawn(move || a2.encode_passages(vec!["bg-2".into()], &c2).unwrap());

        // Wait until both background jobs are queued before submitting the interactive query.
        let (lock, _) = &*actor.inner;
        while lock.lock().unwrap().background.len() < 2 {
            std::thread::yield_now();
        }
        let aq = Arc::clone(&actor);
        let tq = std::thread::spawn(move || aq.encode_query("urgent").unwrap());
        while lock.lock().unwrap().interactive.is_empty() {
            std::thread::yield_now();
        }

        // Unblock bg-0; interactive query must run BEFORE bg-1 and bg-2.
        release.wait();
        t0.join().unwrap();
        tq.join().unwrap();
        t1.join().unwrap();
        t2.join().unwrap();

        let executed = order.lock().unwrap().clone();
        assert_eq!(executed[0], "bg:bg-0");
        assert_eq!(executed[1], "query:urgent");
        assert_eq!(executed.len(), 4);

        // Only a single model load occurred across both background and interactive jobs.
        let (loaded, loads, unloads) = actor.metrics();
        assert!(loaded);
        assert_eq!(loads, 1);
        assert_eq!(unloads, 0);

        // Explicit unload drops the resident model and a subsequent query reloads seamlessly.
        actor.unload_and_wait();
        let (loaded, loads, unloads) = actor.metrics();
        assert!(!loaded);
        assert_eq!(loads, 1);
        assert_eq!(unloads, 1);

        actor.encode_query("after-unload").unwrap();
        let (loaded, loads, unloads) = actor.metrics();
        assert!(loaded);
        assert_eq!(loads, 2);
        assert_eq!(unloads, 1);

        actor.shutdown();
    }

    #[test]
    fn idle_timeout_unloads_resident_model_and_reloads_transparently() {
        let _serial = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let order = Arc::new(Mutex::new(Vec::new()));
        let (unload_tx, unload_rx) = mpsc::channel();
        *FAKE_HOOK.lock().unwrap() = Some(FakeHooks {
            order,
            block_first_bg: None,
            unload_tx: Some(unload_tx),
        });

        let actor =
            Actor::<FakeBackend>::new(PathBuf::from("test-store-idle"), Duration::from_millis(5));
        actor.encode_query("first").unwrap();
        assert_eq!(actor.metrics().1, 1);

        // Wait on the drop channel (no sleep) for the idle timer to unload the model.
        unload_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("idle timeout unloads resident backend");

        let (loaded, loads, unloads) = actor.metrics();
        assert!(!loaded);
        assert_eq!(loads, 1);
        assert_eq!(unloads, 1);

        // Next query reloads seamlessly.
        actor.encode_query("second").unwrap();
        let (loaded, loads, unloads) = actor.metrics();
        assert!(loaded);
        assert_eq!(loads, 2);
        assert_eq!(unloads, 1);

        actor.shutdown();
    }
}
