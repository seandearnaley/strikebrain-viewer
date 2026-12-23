//! Unified 4-modality `EmbeddingGemma` 2 backend powered by the bundled
//! `llama.cpp` server (`llama-server`) over authenticated loopback HTTP.
//!
//! Runs with GPU acceleration across all three release targets (Metal on macOS,
//! Vulkan on Windows and Linux), with explicit CPU fallback (`ComputeMode::Cpu`
//! or automatic retry if GPU startup fails). Zero `unsafe` code, zero `CMake` or
//! `libclang` build dependencies, and instant OS RAM/VRAM reclamation when the
//! worker process terminates on idle timeout or quit.

use std::collections::hash_map::RandomState;
use std::fs::{self, OpenOptions};
use std::hash::{BuildHasher as _, Hasher as _};
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{Ipv4Addr, TcpListener};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use fast_image_resize::images::{Image as FirImage, ImageRef as FirImageRef};
use fast_image_resize::{FilterType as FirFilter, PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use image::{ExtendedColorType, ImageEncoder as _, RgbImage};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use ureq::Agent;

use super::{
    BackendCapabilities, ComputeDevice, SearchBackend, WIDTH, format_query, truncate_and_normalize,
};
use crate::search::pack::{self, ComputeMode, SearchSettings};

/// Bundled `llama.cpp` release tag directory used in dev and cache lookups.
pub(crate) const LLAMA_VERSION_DIR: &str = "b13591";

#[cfg(windows)]
const LLAMA_SERVER_BIN: &str = "llama-server.exe";
#[cfg(not(windows))]
const LLAMA_SERVER_BIN: &str = "llama-server";

const PATCH_SIZE: usize = 16;
const POOL_KERNEL: usize = 3;
const SIDE_MULT: usize = PATCH_SIZE * POOL_KERNEL;

const GPU_TEXT_BATCH: usize = 16;
const CPU_TEXT_BATCH: usize = 4;
const GPU_MEDIA_BATCH: usize = 4;
const CPU_MEDIA_BATCH: usize = 2;

/// Maximum estimated tokens submitted in a single `/v1/embeddings` HTTP call.
/// Keeps every request under ~0.2–1.2 s so pause/cancel and interactive search
/// preemption respond immediately and dense numeric/XML/JSONL text never stalls.
const MAX_TEXT_BATCH_TOKENS: usize = 3_072;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(25);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const STDERR_TAIL_LIMIT: usize = 8 * 1024;
const SAMPLE_RATE_HZ: u32 = 16_000;

/// Fast Gemma-calibrated token estimator for text passages.
///
/// Gemma's `SentencePiece` vocabulary splits every digit (`0`–`9`) into its own
/// token and expands dense punctuation/JSON/XML/TSV markup near 1 token/byte,
/// whereas English prose averages ~0.28 tokens/byte.
pub(crate) fn estimate_text_tokens(text: &str) -> usize {
    let mut quarter_tokens = 0usize;
    for b in text.bytes() {
        quarter_tokens += match b {
            // Digits tokenize 1:1 in Gemma; non-ASCII UTF-8 bytes expand near 1:1.
            b'0'..=b'9' | 0x80..=0xFF => 4,
            // Punctuation, delimiters, tabs, and markup tags tokenize heavily.
            b'\t' | b'\n' | b'\r' | b'!'..=b'/' | b':'..=b'@' | b'['..=b'`' | b'{'..=b'~' => 3,
            // Normal ASCII letters and spaces average ~0.28 tokens per byte.
            _ => 1,
        };
    }
    quarter_tokens.div_ceil(4).max(1)
}

/// Partitions `passages` into contiguous sub-batches bounded by BOTH `max_items`
/// and `max_tokens` (using [`estimate_text_tokens`]). Every single passage is
/// always admitted into a sub-batch of length >= 1.
fn partition_text_subbatches(
    passages: &[String],
    max_items: usize,
    max_tokens: usize,
) -> Vec<&[String]> {
    let max_items = max_items.max(1);
    let max_tokens = max_tokens.max(1);
    let mut chunks = Vec::new();
    let mut start = 0usize;
    while start < passages.len() {
        let mut end = start;
        let mut tokens = 0usize;
        while end < passages.len() && (end - start) < max_items {
            let est = estimate_text_tokens(&passages[end]);
            if end > start && tokens.saturating_add(est) > max_tokens {
                break;
            }
            tokens = tokens.saturating_add(est);
            end += 1;
        }
        chunks.push(&passages[start..end]);
        start = end;
    }
    chunks
}

static KEY_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Resolves the bundled or developer `llama-server` executable without touching
/// the network.
pub(crate) fn resolve_llama_server(store: &Path) -> Result<PathBuf> {
    if let Some(override_path) = std::env::var_os("LLAMA_SERVER_PATH")
        && !override_path.is_empty()
    {
        let path = PathBuf::from(override_path);
        ensure!(
            path.is_file(),
            "LLAMA_SERVER_PATH points to a missing file: {}",
            path.display()
        );
        return Ok(path);
    }

    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        #[cfg(target_os = "macos")]
        {
            candidates.push(exe_dir.join(LLAMA_SERVER_BIN));
            candidates.push(exe_dir.join("../Helpers/llama").join(LLAMA_SERVER_BIN));
        }
        #[cfg(target_os = "linux")]
        {
            candidates.push(
                exe_dir
                    .join("../lib/strikebrain-viewer/llama")
                    .join(LLAMA_SERVER_BIN),
            );
            candidates.push(exe_dir.join("llama").join(LLAMA_SERVER_BIN));
            candidates.push(exe_dir.join(LLAMA_SERVER_BIN));
        }
        #[cfg(target_os = "windows")]
        {
            candidates.push(exe_dir.join("llama").join(LLAMA_SERVER_BIN));
            candidates.push(exe_dir.join(LLAMA_SERVER_BIN));
        }
        // Local cargo dev / test layouts (`target/<profile>/...` -> `target/llama/b13591/`).
        for ancestor in exe_dir.ancestors().skip(1).take(6) {
            candidates.push(
                ancestor
                    .join("llama")
                    .join(LLAMA_VERSION_DIR)
                    .join(LLAMA_SERVER_BIN),
            );
        }
    }

    candidates.push(
        store
            .join("runtime")
            .join(LLAMA_VERSION_DIR)
            .join(LLAMA_SERVER_BIN),
    );
    if let Some(dirs) = crate::persist::project_dirs() {
        candidates.push(
            dirs.cache_dir()
                .join("llama")
                .join(LLAMA_VERSION_DIR)
                .join(LLAMA_SERVER_BIN),
        );
    }

    if let Some(found) = candidates.into_iter().find(|path| path.is_file()) {
        return Ok(found);
    }

    bail!(
        "Local search runtime ({LLAMA_SERVER_BIN}) was not found. Run `just fetch-llama` or set LLAMA_SERVER_PATH."
    );
}

fn optimal_cpu_threads() -> usize {
    let cores = std::thread::available_parallelism().map_or(4, NonZeroUsize::get);
    if cores >= 10 {
        (cores - 2).clamp(4, 12)
    } else {
        cores.clamp(1, 8)
    }
}

fn generate_api_key() -> String {
    let mut hasher = Sha256::new();
    for _ in 0..4 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(KEY_COUNTER.fetch_add(1, Ordering::Relaxed));
        hasher.update(h.finish().to_le_bytes());
    }
    hasher.update(std::process::id().to_le_bytes());
    if let Ok(since) = SystemTime::now().duration_since(UNIX_EPOCH) {
        hasher.update(since.as_nanos().to_le_bytes());
    }
    hex::encode(hasher.finalize())
}

fn write_key_file(dir: &Path, key: &str) -> Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let seq = KEY_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("llama-key-{}-{seq}.txt", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&path)?;
    writeln!(file, "{key}")?;
    file.sync_all()?;
    Ok(path)
}

fn pick_ephemeral_port() -> Result<u16> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .context("Allocate loopback port for llama-server")?;
    Ok(listener.local_addr()?.port())
}

fn local_agent() -> Agent {
    Agent::config_builder()
        .proxy(None)
        .http_status_as_error(false)
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_per_read(Some(REQUEST_TIMEOUT))
        .timeout_per_write(Some(REQUEST_TIMEOUT))
        .build()
        .new_agent()
}

struct ManagedProcess {
    child: Child,
    key_file: PathBuf,
    stderr_tail: Arc<Mutex<String>>,
}

impl ManagedProcess {
    fn stderr_excerpt(&self) -> String {
        let guard = self
            .stderr_tail
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let line = guard
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| {
                !l.is_empty()
                    && (l.contains("error")
                        || l.contains("failed")
                        || l.contains("invalid")
                        || l.contains("cannot"))
            })
            .or_else(|| guard.lines().rev().map(str::trim).find(|l| !l.is_empty()))
            .unwrap_or_default();
        if line.len() > 240 {
            let cut = line.floor_char_boundary(240);
            format!("{}…", line.get(..cut).unwrap_or(line))
        } else {
            line.to_owned()
        }
    }
}

impl Drop for ManagedProcess {
    fn drop(&mut self) {
        let _killed = self.child.kill();
        let _reaped = self.child.wait();
        let _removed = fs::remove_file(&self.key_file);
    }
}

struct SpawnSpec<'a> {
    server_bin: &'a Path,
    model_path: &'a Path,
    mmproj_path: Option<&'a Path>,
    key_dir: &'a Path,
    vision_max_tokens: usize,
    use_gpu: bool,
}

fn build_server_command(spec: &SpawnSpec<'_>, port: u16, key_file: &Path) -> Command {
    let mut cmd = Command::new(spec.server_bin);
    cmd.args([
        "-m",
        &spec.model_path.to_string_lossy(),
        "--embeddings",
        "--pooling",
        "mean",
        "--embd-normalize",
        "2",
        "--host",
        "127.0.0.1",
        "--port",
        &port.to_string(),
        "--api-key-file",
        &key_file.to_string_lossy(),
        "--no-webui",
        "--no-warmup",
    ]);

    if let Some(mmproj) = spec.mmproj_path {
        cmd.arg("-mm")
            .arg(mmproj)
            .arg("--image-max-tokens")
            .arg(spec.vision_max_tokens.to_string());
    }

    if spec.use_gpu {
        // 4 parallel slots x 4096 tokens/slot = 16384 total context unlocks
        // concurrent Metal/Vulkan batching without sacrificing per-slot context
        // for long text, 280-token images, or 30s audio windows. Omit `--prio -1`
        // because background QoS pins macOS Apple Silicon work to E-cores (3x slower).
        cmd.args([
            "-c", "16384", "-b", "8192", "-ub", "8192", "-np", "4", "-ngl", "99", "-fa", "on",
        ]);
        if spec.mmproj_path.is_some() {
            cmd.arg("--mmproj-offload");
        }
    } else {
        let threads = optimal_cpu_threads().to_string();
        // Explicit `-fa off` avoids the slow scalar CPU flash-attention path
        // and uses Accelerate/BLAS GEMM kernels on CPU.
        cmd.args([
            "-c", "8192", "-b", "4096", "-ub", "4096", "-np", "2", "-ngl", "0", "-fa", "off", "-t",
            &threads, "-tb", &threads,
        ]);
        if spec.mmproj_path.is_some() {
            cmd.arg("--no-mmproj-offload");
        }
    }

    #[cfg(target_os = "linux")]
    if let Some(lib_dir) = spec.server_bin.parent() {
        let mut paths = vec![lib_dir.to_path_buf()];
        if let Some(existing) = std::env::var_os("LD_LIBRARY_PATH") {
            paths.extend(std::env::split_paths(&existing));
        }
        if let Ok(joined) = std::env::join_paths(paths) {
            cmd.env("LD_LIBRARY_PATH", joined);
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    cmd
}

fn spawn_server(spec: &SpawnSpec<'_>) -> Result<(ManagedProcess, String, String)> {
    let port = pick_ephemeral_port()?;
    let api_key = generate_api_key();
    let key_file = write_key_file(spec.key_dir, &api_key)?;
    let mut cmd = build_server_command(spec, port, &key_file);

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            let _removed = fs::remove_file(&key_file);
            return Err(error)
                .with_context(|| format!("Start llama-server from {}", spec.server_bin.display()));
        }
    };

    let stderr_tail = Arc::new(Mutex::new(String::new()));
    if let Some(stderr) = child.stderr.take() {
        let tail = Arc::clone(&stderr_tail);
        let _drain = std::thread::Builder::new()
            .name("llama-stderr".into())
            .spawn(move || drain_stderr(stderr, &tail));
    }

    let managed = ManagedProcess {
        child,
        key_file,
        stderr_tail,
    };
    let base_url = format!("http://127.0.0.1:{port}");
    Ok((managed, base_url, api_key))
}

fn drain_stderr(stderr: std::process::ChildStderr, tail: &Mutex<String>) {
    let mut reader = BufReader::new(stderr);
    let mut line = String::new();
    while let Ok(read) = reader.read_line(&mut line) {
        if read == 0 {
            break;
        }
        let mut guard = tail.lock().unwrap_or_else(PoisonError::into_inner);
        guard.push_str(&line);
        if guard.len() > STDERR_TAIL_LIMIT {
            let keep_from = guard.ceil_char_boundary(guard.len() - STDERR_TAIL_LIMIT);
            guard.drain(..keep_from);
        }
        drop(guard);
        line.clear();
    }
}

fn wait_until_ready(
    agent: &Agent,
    base_url: &str,
    managed: &mut ManagedProcess,
    timeout: Duration,
) -> Result<()> {
    let health_url = format!("{base_url}/health");
    let started = Instant::now();
    let gate = (Mutex::new(()), Condvar::new());
    loop {
        if let Some(status) = managed.child.try_wait()? {
            let detail = managed.stderr_excerpt();
            if detail.is_empty() {
                bail!("llama-server exited early with status {status}");
            }
            bail!("llama-server exited early ({status}): {detail}");
        }
        if let Ok(resp) = agent.get(&health_url).call()
            && resp.status() == 200
        {
            return Ok(());
        }
        if started.elapsed() >= timeout {
            let detail = managed.stderr_excerpt();
            if detail.is_empty() {
                bail!("Timed out waiting for llama-server to start");
            }
            bail!("Timed out waiting for llama-server: {detail}");
        }
        let guard = gate.0.lock().unwrap_or_else(PoisonError::into_inner);
        let _timeout = gate
            .1
            .wait_timeout(guard, HEALTH_POLL_INTERVAL)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

#[derive(Deserialize)]
struct EmbeddingResponse {
    data: Vec<EmbeddingItem>,
}

#[derive(Deserialize)]
struct EmbeddingItem {
    index: usize,
    embedding: Vec<f32>,
}

#[derive(Deserialize)]
struct ServerErrorEnvelope {
    error: Option<ServerErrorBody>,
}

#[derive(Deserialize)]
struct ServerErrorBody {
    message: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    n_prompt_tokens: Option<usize>,
    n_ctx: Option<usize>,
}

enum PostError {
    ExceedContext {
        prompt_tokens: Option<usize>,
        max_ctx: Option<usize>,
        message: String,
    },
    /// Transient transport, timeout, or 5xx error on a multi-item batch that
    /// should bisect / fall back to smaller requests instead of retrying the
    /// same oversized batch unchanged.
    BatchRetryable(anyhow::Error),
    Other(anyhow::Error),
}

impl From<PostError> for anyhow::Error {
    fn from(value: PostError) -> Self {
        match value {
            PostError::ExceedContext { message, .. } => anyhow!(message),
            PostError::BatchRetryable(err) | PostError::Other(err) => err,
        }
    }
}

struct RestartSpec {
    server_bin: PathBuf,
    model_path: PathBuf,
    mmproj_path: Option<PathBuf>,
    key_dir: PathBuf,
    vision_max_tokens: usize,
    use_gpu: bool,
}

impl RestartSpec {
    fn as_spawn_spec(&self) -> SpawnSpec<'_> {
        SpawnSpec {
            server_bin: &self.server_bin,
            model_path: &self.model_path,
            mmproj_path: self.mmproj_path.as_deref(),
            key_dir: &self.key_dir,
            vision_max_tokens: self.vision_max_tokens,
            use_gpu: self.use_gpu,
        }
    }
}

/// Unified `llama.cpp` server-backed multimodal encoder.
pub(crate) struct LlamaBackend {
    process: Option<ManagedProcess>,
    restart: Option<RestartSpec>,
    agent: Agent,
    embeddings_url: String,
    auth_header: String,
    caps: BackendCapabilities,
}

impl LlamaBackend {
    /// Launches a managed `llama-server` for `settings` against `store`,
    /// automatically falling back from GPU to CPU when `ComputeMode::Auto`
    /// encounters an unusable GPU driver.
    pub(crate) fn load(store: &Path, settings: SearchSettings) -> Result<Self> {
        let server_bin = resolve_llama_server(store)?;
        let model_path = pack::model_file(store, settings.profile);
        ensure!(
            pack::installed_for(store, settings.profile) && model_path.is_file(),
            "Search model ({}) is not installed",
            settings.profile.label()
        );
        let media_ready =
            settings.media_enabled && pack::media_installed_for(store, settings.profile);
        let mmproj_path = media_ready.then(|| pack::media_file(store, settings.profile));
        let key_dir = store.join("runtime");
        let agent = local_agent();

        let (process, base_url, api_key, using_gpu) = match settings.compute {
            ComputeMode::Auto => {
                let gpu_spec = SpawnSpec {
                    server_bin: &server_bin,
                    model_path: &model_path,
                    mmproj_path: mmproj_path.as_deref(),
                    key_dir: &key_dir,
                    vision_max_tokens: settings.vision_detail.max_tokens(),
                    use_gpu: true,
                };
                match Self::start_and_wait(&agent, &gpu_spec) {
                    Ok((proc, url, key)) => (proc, url, key, true),
                    Err(gpu_err) => {
                        let cpu_spec = SpawnSpec {
                            use_gpu: false,
                            ..gpu_spec
                        };
                        let (proc, url, key) = Self::start_and_wait(&agent, &cpu_spec)
                            .with_context(|| {
                                format!("GPU startup failed ({gpu_err:#}) and CPU fallback failed")
                            })?;
                        (proc, url, key, false)
                    }
                }
            }
            ComputeMode::Cpu => {
                let cpu_spec = SpawnSpec {
                    server_bin: &server_bin,
                    model_path: &model_path,
                    mmproj_path: mmproj_path.as_deref(),
                    key_dir: &key_dir,
                    vision_max_tokens: settings.vision_detail.max_tokens(),
                    use_gpu: false,
                };
                let (proc, url, key) = Self::start_and_wait(&agent, &cpu_spec)?;
                (proc, url, key, false)
            }
        };

        let caps = BackendCapabilities {
            profile: settings.profile,
            compute: settings.compute,
            device: if using_gpu {
                ComputeDevice::Gpu
            } else {
                ComputeDevice::Cpu
            },
            vision_detail: settings.vision_detail,
            revision: settings.profile.revision(),
            embedding_dim: WIDTH,
            text: true,
            vision: media_ready,
            audio: media_ready,
            text_batch_size: if using_gpu {
                GPU_TEXT_BATCH
            } else {
                CPU_TEXT_BATCH
            },
            image_batch_size: if using_gpu {
                GPU_MEDIA_BATCH
            } else {
                CPU_MEDIA_BATCH
            },
            audio_batch_size: if using_gpu {
                GPU_MEDIA_BATCH
            } else {
                CPU_MEDIA_BATCH
            },
        };

        let restart = RestartSpec {
            server_bin,
            model_path,
            mmproj_path,
            key_dir,
            vision_max_tokens: settings.vision_detail.max_tokens(),
            use_gpu: using_gpu,
        };

        Ok(Self {
            process: Some(process),
            restart: Some(restart),
            agent,
            embeddings_url: format!("{base_url}/v1/embeddings"),
            auth_header: format!("Bearer {api_key}"),
            caps,
        })
    }

    fn start_and_wait(
        agent: &Agent,
        spec: &SpawnSpec<'_>,
    ) -> Result<(ManagedProcess, String, String)> {
        let (mut proc, base_url, api_key) = spawn_server(spec)?;
        wait_until_ready(agent, &base_url, &mut proc, STARTUP_TIMEOUT)?;
        Ok((proc, base_url, api_key))
    }

    fn child_has_exited(&mut self) -> bool {
        self.process
            .as_mut()
            .is_some_and(|proc| matches!(proc.child.try_wait(), Ok(Some(_))))
    }

    fn try_restart(&mut self) -> Result<bool> {
        let Some(restart) = &self.restart else {
            return Ok(false);
        };
        // Drop old child first so its key file and handle are cleaned up.
        self.process = None;
        let spec = restart.as_spawn_spec();
        let (proc, base_url, api_key) = Self::start_and_wait(&self.agent, &spec)?;
        self.process = Some(proc);
        self.embeddings_url = format!("{base_url}/v1/embeddings");
        self.auth_header = format!("Bearer {api_key}");
        Ok(true)
    }

    #[cfg(test)]
    pub(crate) fn connect_for_test(
        base_url: &str,
        api_key: &str,
        caps: BackendCapabilities,
    ) -> Self {
        Self {
            process: None,
            restart: None,
            agent: local_agent(),
            embeddings_url: format!("{base_url}/v1/embeddings"),
            auth_header: format!("Bearer {api_key}"),
            caps,
        }
    }

    fn post_embeddings_checked(
        &mut self,
        input: &Value,
        expected: usize,
    ) -> std::result::Result<Vec<Vec<f32>>, PostError> {
        let payload = json!({
            "model": "embeddinggemma-2",
            "input": input,
        });
        let body = serde_json::to_vec(&payload)
            .context("Serialize embedding request")
            .map_err(PostError::Other)?;
        for attempt in 0..2 {
            let send_res = self
                .agent
                .post(&self.embeddings_url)
                .header("Authorization", &self.auth_header)
                .header("Content-Type", "application/json")
                .send(&body);
            let mut response = match send_res {
                Ok(resp) => resp,
                Err(err) => {
                    let crashed = self.child_has_exited();
                    if expected > 1 && !crashed {
                        // A multi-item request timed out or dropped while the
                        // server is still alive: restart to cancel in-flight GPU
                        // work and let the caller split/isolate the batch.
                        let _restarted = self.try_restart();
                        return Err(PostError::BatchRetryable(anyhow!(
                            "Embedding batch request failed: {err}"
                        )));
                    }
                    if attempt == 0 && matches!(self.try_restart(), Ok(true)) {
                        continue;
                    }
                    return Err(PostError::Other(anyhow!("Embedding request failed: {err}")));
                }
            };
            let status = response.status().as_u16();
            if status >= 400 {
                let raw = response.body_mut().read_to_string().unwrap_or_default();
                if let Some(err) = classify_http_error(status, &raw, expected) {
                    return Err(err);
                }
                if attempt == 0 && matches!(self.try_restart(), Ok(true)) {
                    continue;
                }
                return Err(PostError::Other(anyhow!(
                    "Embedding request failed: HTTP {status}"
                )));
            }
            let mut parsed: EmbeddingResponse =
                serde_json::from_reader(response.body_mut().as_reader())
                    .map_err(|e| PostError::Other(anyhow!("Parse embedding response: {e}")))?;
            if parsed.data.len() != expected {
                return Err(PostError::Other(anyhow!(
                    "Embedding server returned {} vectors for {expected} inputs",
                    parsed.data.len()
                )));
            }
            parsed.data.sort_by_key(|item| item.index);
            return parsed
                .data
                .into_iter()
                .map(|item| truncate_and_normalize(&item.embedding, WIDTH))
                .collect::<Result<Vec<_>>>()
                .map_err(PostError::Other);
        }
        Err(PostError::Other(anyhow!(
            "Embedding request failed after server restart"
        )))
    }

    fn post_embeddings(&mut self, input: &Value, expected: usize) -> Result<Vec<Vec<f32>>> {
        self.post_embeddings_checked(input, expected)
            .map_err(Into::into)
    }

    fn encode_single_text_with_truncation(&mut self, text: &str) -> Result<Vec<f32>> {
        let mut slice = text;
        for _ in 0..6 {
            match self.post_embeddings_checked(&json!([slice]), 1) {
                Ok(mut vecs) => {
                    return vecs.pop().context("Missing text embedding");
                }
                Err(PostError::ExceedContext {
                    prompt_tokens,
                    max_ctx,
                    message,
                }) => {
                    let next_len = shrink_text_len(slice.len(), prompt_tokens, max_ctx);
                    if next_len >= slice.len() || next_len < 32 {
                        bail!("{message}");
                    }
                    let cut = slice.floor_char_boundary(next_len);
                    if cut == 0 {
                        bail!("{message}");
                    }
                    slice = slice.get(..cut).unwrap_or(slice);
                }
                Err(PostError::Other(err) | PostError::BatchRetryable(err)) => return Err(err),
            }
        }
        bail!("Text passage still exceeds model context after truncation")
    }
}

/// Classifies an HTTP `>= 400` error from `llama-server`. Returns `None` when
/// an empty/plain 5xx on a single-item request should trigger a server restart.
fn classify_http_error(status: u16, raw: &str, expected: usize) -> Option<PostError> {
    if let Ok(env) = serde_json::from_str::<ServerErrorEnvelope>(raw)
        && let Some(err) = env.error
    {
        let msg = err
            .message
            .unwrap_or_else(|| format!("Embedding server HTTP {status}"));
        if err.kind.as_deref() == Some("exceed_context_size_error")
            || (status == 400 && msg.contains("max context size"))
        {
            return Some(PostError::ExceedContext {
                prompt_tokens: err.n_prompt_tokens,
                max_ctx: err.n_ctx,
                message: msg,
            });
        }
        if status >= 500 && expected > 1 {
            return Some(PostError::BatchRetryable(anyhow!(
                "Embedding server HTTP {status}: {msg}"
            )));
        }
        return Some(PostError::Other(anyhow!(
            "Embedding server HTTP {status}: {msg}"
        )));
    }
    if status >= 500 {
        if expected > 1 {
            return Some(PostError::BatchRetryable(anyhow!(
                "Embedding server HTTP {status}"
            )));
        }
        return None;
    }
    let excerpt = raw.trim();
    if excerpt.is_empty() {
        Some(PostError::Other(anyhow!(
            "Embedding request failed: HTTP {status}"
        )))
    } else {
        Some(PostError::Other(anyhow!(
            "Embedding server HTTP {status}: {excerpt}"
        )))
    }
}

fn shrink_text_len(
    current_bytes: usize,
    prompt_tokens: Option<usize>,
    max_ctx: Option<usize>,
) -> usize {
    if let (Some(tokens), Some(ctx)) = (prompt_tokens, max_ctx)
        && tokens > ctx
        && ctx > 0
    {
        let scaled =
            current_bytes.saturating_mul(ctx).saturating_mul(85) / (tokens.saturating_mul(100));
        return scaled.min(current_bytes.saturating_sub(1));
    }
    current_bytes / 2
}

impl SearchBackend for LlamaBackend {
    fn capabilities(&self) -> BackendCapabilities {
        self.caps
    }

    fn encode_query(&mut self, query: &str) -> Result<Vec<f32>> {
        let formatted = format_query(query);
        self.encode_single_text_with_truncation(&formatted)
    }

    fn encode_text_batch(
        &mut self,
        formatted_passages: &[String],
        cancel: &AtomicBool,
    ) -> Result<Vec<Vec<f32>>> {
        if formatted_passages.is_empty() {
            return Ok(Vec::new());
        }
        let max_items = self.caps.text_batch_size.max(1);
        let subbatches =
            partition_text_subbatches(formatted_passages, max_items, MAX_TEXT_BATCH_TOKENS);
        let mut out = Vec::with_capacity(formatted_passages.len());
        for chunk in subbatches {
            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
            match self.post_embeddings_checked(&json!(chunk), chunk.len()) {
                Ok(vecs) => out.extend(vecs),
                Err(PostError::ExceedContext { .. } | PostError::BatchRetryable(_)) => {
                    for passage in chunk {
                        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
                        out.push(self.encode_single_text_with_truncation(passage)?);
                    }
                }
                Err(PostError::Other(err)) => return Err(err),
            }
        }
        Ok(out)
    }

    fn encode_image_batch(
        &mut self,
        images: &[&RgbImage],
        max_soft_tokens: usize,
        cancel: &AtomicBool,
    ) -> Result<Vec<Vec<f32>>> {
        ensure!(
            self.caps.vision,
            "Media encoder is not enabled or installed; enable it in Index Settings"
        );
        if images.is_empty() {
            return Ok(Vec::new());
        }
        let budget = max_soft_tokens.clamp(16, self.caps.vision_detail.max_tokens());
        let chunk_size = self.caps.image_batch_size.max(1);
        let mut out = Vec::with_capacity(images.len());
        for chunk in images.chunks(chunk_size) {
            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
            let mut items = Vec::with_capacity(chunk.len());
            for rgb in chunk {
                ensure!(!cancel.load(Ordering::Relaxed), "Paused");
                let png = encode_fast_png_for_budget(rgb, budget)?;
                let data_uri = format!("data:image/png;base64,{}", encode_base64(&png));
                items.push(json!({
                    "content": [{
                        "type": "image_url",
                        "image_url": { "url": data_uri }
                    }]
                }));
            }
            out.extend(self.post_embeddings(&Value::Array(items), chunk.len())?);
        }
        Ok(out)
    }

    fn encode_audio_batch(
        &mut self,
        clips_16k_mono: &[&[f32]],
        cancel: &AtomicBool,
    ) -> Result<Vec<Vec<f32>>> {
        ensure!(
            self.caps.audio,
            "Media encoder is not enabled or installed; enable it in Index Settings"
        );
        if clips_16k_mono.is_empty() {
            return Ok(Vec::new());
        }
        let chunk_size = self.caps.audio_batch_size.max(1);
        let mut out = Vec::with_capacity(clips_16k_mono.len());
        for chunk in clips_16k_mono.chunks(chunk_size) {
            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
            let mut items = Vec::with_capacity(chunk.len());
            for pcm in chunk {
                ensure!(!cancel.load(Ordering::Relaxed), "Paused");
                ensure!(!pcm.is_empty(), "Empty audio input");
                let wav = write_wav_16k_mono(pcm)?;
                items.push(json!({
                    "content": [{
                        "type": "input_audio",
                        "input_audio": {
                            "data": encode_base64(&wav),
                            "format": "wav"
                        }
                    }]
                }));
            }
            out.extend(self.post_embeddings(&Value::Array(items), chunk.len())?);
        }
        Ok(out)
    }
}

/// Computes an aspect-ratio-preserving target size for `max_soft_tokens`,
/// downscaling large photos into multiples of `48` (`patch 16 * pool 3`) while
/// returning `None` when the image already fits within the token budget (no
/// wasteful upscaling).
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "positive image dimensions floor cleanly into multiples of 48 within the soft-token budget"
)]
pub(crate) fn downscale_size_for_budget(
    width: u32,
    height: u32,
    max_soft_tokens: usize,
) -> Option<(u32, u32)> {
    if width == 0 || height == 0 || max_soft_tokens == 0 {
        return None;
    }
    let max_patches = max_soft_tokens.saturating_mul(POOL_KERNEL * POOL_KERNEL);
    let target_px = (max_patches * PATCH_SIZE * PATCH_SIZE) as f64;
    let total_px = f64::from(width) * f64::from(height);
    if total_px <= target_px {
        return None;
    }
    let factor = (target_px / total_px).sqrt();
    let side = SIDE_MULT as f64;
    let mut tw = ((factor * f64::from(width)) / side).floor() as usize * SIDE_MULT;
    let mut th = ((factor * f64::from(height)) / side).floor() as usize * SIDE_MULT;
    let max_side = max_soft_tokens * SIDE_MULT;
    if tw == 0 {
        tw = SIDE_MULT;
        th = (((f64::from(height) / f64::from(width)).floor() as usize) * SIDE_MULT)
            .clamp(SIDE_MULT, max_side);
    } else if th == 0 {
        th = SIDE_MULT;
        tw = (((f64::from(width) / f64::from(height)).floor() as usize) * SIDE_MULT)
            .clamp(SIDE_MULT, max_side);
    }
    let tw = u32::try_from(tw).ok()?;
    let th = u32::try_from(th).ok()?;
    (tw < width || th < height).then_some((tw, th))
}

/// Resizes a tightly packed RGB8 pixel buffer using SIMD (`fast_image_resize`),
/// selecting `Box` area averaging for steep >= 4× downscales and `CatmullRom`
/// otherwise.
pub(crate) fn resize_rgb_pixels(
    src_w: u32,
    src_h: u32,
    src_pixels: &[u8],
    dst_w: u32,
    dst_h: u32,
) -> Result<Vec<u8>> {
    let src = FirImageRef::new(src_w, src_h, src_pixels, PixelType::U8x3)
        .map_err(|e| anyhow!("Wrap source image for SIMD resize: {e}"))?;
    let mut dst = FirImage::new(dst_w, dst_h, PixelType::U8x3);
    let filter = if src_w >= dst_w.saturating_mul(4) || src_h >= dst_h.saturating_mul(4) {
        FirFilter::Box
    } else {
        FirFilter::CatmullRom
    };
    let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(filter));
    let mut resizer = Resizer::new();
    resizer
        .resize(&src, &mut dst, &options)
        .map_err(|e| anyhow!("SIMD resize image for embedding: {e}"))?;
    Ok(dst.into_vec())
}

fn encode_fast_png_for_budget(rgb: &RgbImage, max_soft_tokens: usize) -> Result<Vec<u8>> {
    let resized_owned;
    let (width, height, raw): (u32, u32, &[u8]) = if let Some((tw, th)) =
        downscale_size_for_budget(rgb.width(), rgb.height(), max_soft_tokens)
    {
        resized_owned = resize_rgb_pixels(rgb.width(), rgb.height(), rgb.as_raw(), tw, th)?;
        (tw, th, &resized_owned)
    } else {
        (rgb.width(), rgb.height(), rgb.as_raw())
    };

    let mut png = Vec::with_capacity((width as usize * height as usize * 3) / 2 + 128);
    let encoder =
        PngEncoder::new_with_quality(&mut png, CompressionType::Fast, PngFilter::NoFilter);
    encoder
        .write_image(raw, width, height, ExtendedColorType::Rgb8)
        .context("Encode fast PNG for embedding")?;
    Ok(png)
}

/// Wraps 16 kHz mono float32 PCM samples in `[-1.0, 1.0]` as a standard 16-bit
/// signed little-endian RIFF/WAVE buffer.
fn write_wav_16k_mono(pcm: &[f32]) -> Result<Vec<u8>> {
    let data_bytes = u32::try_from(pcm.len().saturating_mul(2))
        .context("Audio clip exceeds WAV RIFF byte limit")?;
    let riff_size = data_bytes
        .checked_add(36)
        .context("Audio clip exceeds WAV header size")?;
    let mut wav = Vec::with_capacity(44 + data_bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_size.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes()); // PCM fmt chunk size
    wav.extend_from_slice(&1_u16.to_le_bytes()); // PCM format
    wav.extend_from_slice(&1_u16.to_le_bytes()); // mono
    wav.extend_from_slice(&SAMPLE_RATE_HZ.to_le_bytes());
    wav.extend_from_slice(&(SAMPLE_RATE_HZ * 2).to_le_bytes()); // byte rate
    wav.extend_from_slice(&2_u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16_u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    for &sample in pcm {
        let clamped = if sample.is_finite() {
            sample.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        #[expect(
            clippy::cast_possible_truncation,
            reason = "clamped float32 sample in [-1.0, 1.0] scaled by 32767.0 fits i16 cleanly"
        )]
        let pcm16 = (clamped * 32_767.0).round() as i16;
        wav.extend_from_slice(&pcm16.to_le_bytes());
    }
    Ok(wav)
}

/// Pure-Rust RFC 4648 standard Base64 encoder (zero extra dependencies).
fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, remainder) = input.as_chunks::<3>();
    for chunk in chunks {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        out.push(char::from(TABLE[((n >> 18) & 0x3f) as usize]));
        out.push(char::from(TABLE[((n >> 12) & 0x3f) as usize]));
        out.push(char::from(TABLE[((n >> 6) & 0x3f) as usize]));
        out.push(char::from(TABLE[(n & 0x3f) as usize]));
    }
    match remainder {
        [a] => {
            let n = u32::from(*a) << 16;
            out.push(char::from(TABLE[((n >> 18) & 0x3f) as usize]));
            out.push(char::from(TABLE[((n >> 12) & 0x3f) as usize]));
            out.push('=');
            out.push('=');
        }
        [a, b] => {
            let n = (u32::from(*a) << 16) | (u32::from(*b) << 8);
            out.push(char::from(TABLE[((n >> 18) & 0x3f) as usize]));
            out.push(char::from(TABLE[((n >> 12) & 0x3f) as usize]));
            out.push(char::from(TABLE[((n >> 6) & 0x3f) as usize]));
            out.push('=');
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::pack::{ModelProfile, VisionDetail};
    use std::io::Read as _;

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"a"), "YQ==");
        assert_eq!(encode_base64(b"ab"), "YWI=");
        assert_eq!(encode_base64(b"abc"), "YWJj");
        assert_eq!(encode_base64(b"abcdef"), "YWJjZGVm");
    }

    #[test]
    fn wav_encoder_writes_valid_16k_mono_pcm_header_and_clamps() {
        let wav = write_wav_16k_mono(&[-2.0, 0.0, f32::NAN, 2.0]).unwrap();
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(wav.len(), 44 + 8);
        assert_eq!(i16::from_le_bytes([wav[44], wav[45]]), -32_767);
        assert_eq!(i16::from_le_bytes([wav[46], wav[47]]), 0);
        assert_eq!(i16::from_le_bytes([wav[48], wav[49]]), 0);
        assert_eq!(i16::from_le_bytes([wav[50], wav[51]]), 32_767);
    }

    #[test]
    fn downscale_preserves_small_images_and_caps_large_images_to_multiples_of_48() {
        assert_eq!(downscale_size_for_budget(480, 360, 140), None);
        assert_eq!(downscale_size_for_budget(480, 360, 280), None);

        let (w140, h140) = downscale_size_for_budget(1920, 1080, 140).unwrap();
        assert_eq!(w140 % 48, 0);
        assert_eq!(h140 % 48, 0);
        assert!((w140 as usize / 48) * (h140 as usize / 48) <= 140);

        let (w70, h70) = downscale_size_for_budget(1920, 1080, 70).unwrap();
        assert_eq!(w70 % 48, 0);
        assert_eq!(h70 % 48, 0);
        assert!((w70 as usize / 48) * (h70 as usize / 48) <= 70);
        assert!(w70 < w140);
    }

    fn spawn_mock_llama(
        expected_key: &'static str,
        responses: usize,
    ) -> (String, std::thread::JoinHandle<Vec<Value>>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut captured = Vec::new();
            for _ in 0..responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let header_end;
                loop {
                    let n = stream.read(&mut tmp).unwrap();
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = pos + 4;
                        break;
                    }
                }
                let header_str = String::from_utf8_lossy(&buf[..header_end]);
                assert!(header_str.to_ascii_lowercase().contains(&format!(
                    "authorization: bearer {}",
                    expected_key.to_ascii_lowercase()
                )));
                let content_len: usize = header_str
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while buf.len() < header_end + content_len {
                    let n = stream.read(&mut tmp).unwrap();
                    buf.extend_from_slice(&tmp[..n]);
                }
                let body: Value =
                    serde_json::from_slice(&buf[header_end..header_end + content_len]).unwrap();
                let count = body["input"].as_array().unwrap().len();
                captured.push(body);
                // Return out-of-order 768d vectors to verify index sorting and Matryoshka truncation.
                let data: Vec<Value> = (0..count)
                    .rev()
                    .map(|idx| {
                        let mut emb = vec![0.0_f32; 768];
                        emb[idx % WIDTH] = 3.0;
                        emb[(idx + 1) % WIDTH] = 4.0;
                        json!({"index": idx, "embedding": emb})
                    })
                    .collect();
                let reply = serde_json::to_vec(&json!({"data": data})).unwrap();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    reply.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
                stream.write_all(&reply).unwrap();
            }
            captured
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn mock_http_roundtrip_handles_text_image_audio_auth_and_mrl_normalization() {
        let (url, handle) = spawn_mock_llama("secret-key", 3);
        let caps = BackendCapabilities {
            profile: ModelProfile::BalancedQ8,
            compute: ComputeMode::Auto,
            device: ComputeDevice::Gpu,
            vision_detail: VisionDetail::Balanced,
            revision: ModelProfile::BalancedQ8.revision(),
            embedding_dim: WIDTH,
            text: true,
            vision: true,
            audio: true,
            text_batch_size: 32,
            image_batch_size: 4,
            audio_batch_size: 4,
        };
        let mut backend = LlamaBackend::connect_for_test(&url, "secret-key", caps);
        let cancel = AtomicBool::new(false);

        let text_vecs = backend
            .encode_text_batch(&["a".into(), "b".into()], &cancel)
            .unwrap();
        assert_eq!(text_vecs.len(), 2);
        assert_eq!(text_vecs[0].len(), WIDTH);
        assert!((text_vecs[0][0] - 0.6).abs() < 1e-5);
        assert!((text_vecs[0][1] - 0.8).abs() < 1e-5);
        assert!((text_vecs[1][1] - 0.6).abs() < 1e-5);

        let img = RgbImage::from_pixel(64, 64, image::Rgb([255, 0, 0]));
        let img_vecs = backend.encode_image_batch(&[&img], 140, &cancel).unwrap();
        assert_eq!(img_vecs.len(), 1);
        assert_eq!(img_vecs[0].len(), WIDTH);

        let pcm = vec![0.25_f32; 800];
        let aud_vecs = backend
            .encode_audio_batch(&[pcm.as_slice()], &cancel)
            .unwrap();
        assert_eq!(aud_vecs.len(), 1);
        assert_eq!(aud_vecs[0].len(), WIDTH);

        let captured = handle.join().unwrap();
        assert_eq!(captured[0]["input"], json!(["a", "b"]));
        assert!(
            captured[1]["input"][0]["content"][0]["image_url"]["url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        assert_eq!(
            captured[2]["input"][0]["content"][0]["input_audio"]["format"],
            "wav"
        );
    }

    fn read_mock_json(stream: &mut std::net::TcpStream) -> Value {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut content_len = 0usize;
        let mut header_end = None;
        loop {
            let n = stream.read(&mut tmp).unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if header_end.is_none()
                && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
            {
                header_end = Some(pos + 4);
                let headers = String::from_utf8_lossy(&buf[..pos]);
                for line in headers.lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            if let Some(end) = header_end
                && buf.len() >= end + content_len
            {
                break;
            }
        }
        let body_start = header_end.unwrap();
        serde_json::from_slice(&buf[body_start..body_start + content_len]).unwrap()
    }

    #[test]
    fn text_batch_auto_truncates_passages_that_exceed_context_size() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut seen_lengths = Vec::new();
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let payload = read_mock_json(&mut stream);
                let inputs = payload["input"].as_array().unwrap();
                let lengths: Vec<usize> =
                    inputs.iter().map(|v| v.as_str().unwrap().len()).collect();
                let oversized = lengths.iter().copied().max().unwrap_or(0);
                seen_lengths.push(lengths);
                let (status, resp_body) = if oversized > 2000 {
                    (
                        "400 Bad Request",
                        json!({
                            "error": {
                                "code": 400,
                                "type": "exceed_context_size_error",
                                "message": "input exceeds max context size",
                                "n_prompt_tokens": oversized,
                                "n_ctx": 2000
                            }
                        })
                        .to_string(),
                    )
                } else {
                    let data: Vec<Value> = (0..inputs.len())
                        .map(|idx| {
                            let mut emb = vec![0.0_f32; WIDTH];
                            emb[0] = 1.0;
                            json!({"index": idx, "embedding": emb})
                        })
                        .collect();
                    ("200 OK", json!({"data": data}).to_string())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
            seen_lengths
        });

        let caps = BackendCapabilities {
            profile: ModelProfile::BalancedQ8,
            compute: ComputeMode::Auto,
            device: ComputeDevice::Gpu,
            vision_detail: VisionDetail::Balanced,
            revision: ModelProfile::BalancedQ8.revision(),
            embedding_dim: WIDTH,
            text: true,
            vision: true,
            audio: true,
            text_batch_size: 32,
            image_batch_size: 4,
            audio_batch_size: 4,
        };
        let mut backend = LlamaBackend::connect_for_test(&format!("http://{addr}"), "k", caps);
        let cancel = AtomicBool::new(false);
        let long_js = "a".repeat(3000);
        let vecs = backend
            .encode_text_batch(&["short".into(), long_js], &cancel)
            .unwrap();
        assert_eq!(vecs.len(), 2);
        let seen = handle.join().unwrap();
        assert_eq!(seen[0], vec![5, 3000]);
        assert_eq!(seen[1], vec![5]);
        assert_eq!(seen[2], vec![3000]);
        assert!(seen[3][0] < 2000);
    }

    #[test]
    fn token_budgeted_subbatches_keep_dense_numeric_requests_small_and_group_short_ones() {
        let short_items: Vec<String> = (0..12).map(|i| format!("short item {i}")).collect();
        let short_chunks = partition_text_subbatches(&short_items, 16, MAX_TEXT_BATCH_TOKENS);
        assert_eq!(short_chunks.len(), 1);
        assert_eq!(short_chunks[0].len(), 12);

        // Dense numeric TSV passages (~1000 estimated tokens each) split cleanly to <= 3 per HTTP call.
        let dense = "2026-01-15\t12.4\tmg/dL\t[10.0-15.0]\tREF#991283\n".repeat(25);
        assert!(estimate_text_tokens(&dense) >= 850);
        let dense_items: Vec<String> = vec![dense; 10];
        let dense_chunks = partition_text_subbatches(&dense_items, 16, MAX_TEXT_BATCH_TOKENS);
        assert!(
            dense_chunks.len() >= 3,
            "dense numeric passages must split into small bounded HTTP sub-batches"
        );
        for chunk in &dense_chunks {
            let total_tokens: usize = chunk.iter().map(|s| estimate_text_tokens(s)).sum();
            assert!(chunk.len() == 1 || total_tokens <= MAX_TEXT_BATCH_TOKENS);
        }
    }
}
