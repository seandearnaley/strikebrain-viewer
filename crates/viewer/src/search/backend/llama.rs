//! Unified 4-modality `EmbeddingGemma` 2 backend powered by the bundled
//! `llama.cpp` server (`llama-server`) over authenticated loopback HTTP.
//!
//! Runs with GPU acceleration across all three release targets (Metal on macOS,
//! Vulkan on Windows and Linux), with explicit CPU fallback (`ComputeMode::Cpu`
//! or automatic retry if GPU startup fails). Zero `unsafe` code, zero `CMake` or
//! `libclang` build dependencies, and instant OS RAM/VRAM reclamation when the
//! worker process terminates on idle timeout or quit.

use std::cell::RefCell;
use std::convert::Infallible;
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write as _};
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use fast_image_resize::images::{Image as FirImage, ImageRef as FirImageRef};
use fast_image_resize::{FilterType as FirFilter, PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::RgbImage;
use serde::Deserialize;
use serde_json::{Value, json};
use ureq::Agent;

use super::{
    BackendCapabilities, ComputeDevice, SearchBackend, WIDTH, format_query, truncate_and_normalize,
};
use crate::search::actor::ModelLoadError;
use crate::search::diagnostics::Journal;
use crate::search::index;
use crate::search::pack::{self, ComputeMode, SearchSettings};
use crate::search::throttle::ResourceBudget;
use crate::secret;

/// Bundled `llama.cpp` release tag directory used in dev and cache lookups.
pub(crate) const LLAMA_VERSION_DIR: &str = "b13791";

#[cfg(windows)]
const LLAMA_SERVER_BIN: &str = "llama-server.exe";
#[cfg(not(windows))]
const LLAMA_SERVER_BIN: &str = "llama-server";

const PATCH_SIZE: usize = 16;
const POOL_KERNEL: usize = 3;
const SIDE_MULT: usize = PATCH_SIZE * POOL_KERNEL;

#[cfg(test)]
const MAX_TEXT_BATCH_TOKENS: usize = 3_072;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(25);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const STDERR_TAIL_LIMIT: usize = 8 * 1024;
const STDERR_CLOSES_WITHIN: Duration = Duration::from_secs(2);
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

pub(crate) fn resolve_llama_server() -> Result<PathBuf> {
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
        }
        #[cfg(target_os = "linux")]
        {
            candidates.push(
                exe_dir
                    .join("../lib/strikebrain-viewer/llama")
                    .join(LLAMA_SERVER_BIN),
            );
        }
        #[cfg(target_os = "windows")]
        {
            candidates.push(exe_dir.join("llama").join(LLAMA_SERVER_BIN));
        }
        for ancestor in exe_dir.ancestors().skip(1).take(6) {
            candidates.push(
                ancestor
                    .join("llama")
                    .join(LLAMA_VERSION_DIR)
                    .join(LLAMA_SERVER_BIN),
            );
        }
    }

    if let Some(found) = candidates.into_iter().find(|path| path.is_file()) {
        return Ok(found);
    }

    bail!(
        "Local search runtime ({LLAMA_SERVER_BIN}) was not found. Run `just fetch-llama` or set LLAMA_SERVER_PATH."
    );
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

type ChildHandle = Arc<Mutex<Option<Child>>>;

struct LiveChild {
    id: u64,
    key_dir: PathBuf,
    settings: SearchSettings,
    abort: Arc<AtomicBool>,
    child: ChildHandle,
}

struct LiveChildren {
    quitting: bool,
    children: Vec<LiveChild>,
}

static LIVE: Mutex<LiveChildren> = Mutex::new(LiveChildren {
    quitting: false,
    children: Vec::new(),
});
static LIVE_CHILD_ID: AtomicU64 = AtomicU64::new(1);

fn live() -> MutexGuard<'static, LiveChildren> {
    LIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn refuse_when_quitting(abort: &AtomicBool) -> Result<()> {
    if live().quitting {
        abort.store(true, Ordering::Relaxed);
        bail!("Search runtime unloading");
    }
    Ok(())
}

fn canonical_dir(dir: &Path) -> PathBuf {
    explorer::canonical(dir).unwrap_or_else(|_| dir.to_path_buf())
}

fn kill_live_entries(doomed: impl Fn(&LiveChild) -> bool) {
    let matches: Vec<(Arc<AtomicBool>, ChildHandle)> = live()
        .children
        .iter()
        .filter(|entry| doomed(entry))
        .map(|entry| (Arc::clone(&entry.abort), Arc::clone(&entry.child)))
        .collect();
    for (abort, child_slot) in matches {
        abort.store(true, Ordering::Relaxed);
        if let Some(child) = child_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            let _killed = child.kill();
        }
    }
}

/// Kills the server `store` runs for `settings`, and no other of its servers.
pub(crate) fn terminate_server(store: &Path, settings: SearchSettings) {
    let key_dir = canonical_dir(&store.join("runtime"));
    kill_live_entries(|entry| entry.key_dir == key_dir && entry.settings == settings);
}

/// Kills every server, and lets no other start while the app quits.
pub(crate) fn terminate_all_processes() {
    live().quitting = true;
    kill_live_entries(|_| true);
}

fn write_pid_file(dir: &Path, child_pid: u32) -> Option<PathBuf> {
    fs::create_dir_all(dir).ok()?;
    let owner_pid = std::process::id();
    let path = dir.join(format!("llama-pid-{owner_pid}-{child_pid}.txt"));
    fs::write(&path, format!("{owner_pid}\n{child_pid}\n")).ok()?;
    Some(path)
}

#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_or(true, |s| s.success())
}

#[cfg(windows)]
fn process_is_alive(pid: u32) -> bool {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let Ok(output) = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return true;
    };
    let pid_str = pid.to_string();
    !output.status.success()
        || String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line.split_whitespace().nth(1) == Some(pid_str.as_str()))
}

#[cfg(unix)]
fn is_llama_server_of(owner: u32, pid: u32) -> bool {
    let shows = |column: &str, text: &str| {
        Command::new("ps")
            .args(["-ww", "-p", &pid.to_string(), "-o", column])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|output| {
                output.status.success() && String::from_utf8_lossy(&output.stdout).contains(text)
            })
    };
    shows("comm=", "llama-server") && shows("command=", &format!("llama-key-{owner}-"))
}

#[cfg(windows)]
fn is_llama_server_of(_owner: u32, pid: u32) -> bool {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let Ok(output) = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return false;
    };
    let pid_str = pid.to_string();
    String::from_utf8_lossy(&output.stdout).lines().any(|line| {
        let mut cols = line.split_whitespace();
        let is_llama = cols
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case("llama-server.exe"));
        is_llama && cols.next() == Some(pid_str.as_str())
    })
}

#[cfg(unix)]
fn terminate_orphan_pid(pid: u32) {
    let _term = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(windows)]
fn terminate_orphan_pid(pid: u32) {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let _kill = Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn reap_orphaned_servers(key_dir: &Path) {
    let Ok(entries) = fs::read_dir(key_dir) else {
        return;
    };
    let current_pid = std::process::id();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some(rest) = name
            .strip_prefix("llama-pid-")
            .and_then(|s| s.strip_suffix(".txt"))
            && let Some((owner_s, child_s)) = rest.split_once('-')
            && let (Ok(owner), Ok(child)) = (owner_s.parse::<u32>(), child_s.parse::<u32>())
        {
            if owner == current_pid {
                continue;
            }
            if !process_is_alive(owner) {
                if is_llama_server_of(owner, child) {
                    terminate_orphan_pid(child);
                }
                let _removed = fs::remove_file(&path);
            }
        } else if let Some(rest) = name
            .strip_prefix("llama-key-")
            .and_then(|s| s.strip_suffix(".txt"))
            && let Some((owner_s, _)) = rest.split_once('-')
            && let Ok(owner) = owner_s.parse::<u32>()
            && owner != current_pid
            && !process_is_alive(owner)
        {
            let _removed = fs::remove_file(&path);
        }
    }
}

/// Ends the servers, and removes the temporary folders, that killed searches left.
pub(crate) fn sweep_killed_searches() {
    if let Ok(own) = index::create_private_temp_dir(index::KEY_DIR_PREFIX) {
        sweep_killed_searches_beside(&own);
        let _removed = fs::remove_dir_all(own);
    }
}

fn sweep_killed_searches_beside(own: &Path) {
    let (Some(temp), Ok(own)) = (own.parent(), fs::symlink_metadata(own)) else {
        return;
    };
    for entry in fs::read_dir(temp).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some(maker) = name.to_str().and_then(index::private_temp_dir_maker) else {
            continue;
        };
        let ours = entry
            .metadata()
            .is_ok_and(|meta| meta.is_dir() && same_user(&meta, &own));
        if ours && !process_is_alive(maker) {
            reap_orphaned_servers(&entry.path());
            let _removed = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(unix)]
fn same_user(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    a.uid() == b.uid()
}

/// Windows gives each user a temporary folder of their own.
#[cfg(windows)]
fn same_user(_: &fs::Metadata, _: &fs::Metadata) -> bool {
    true
}

struct ManagedProcess {
    live_id: u64,
    abort: Arc<AtomicBool>,
    child: ChildHandle,
    key_file: PathBuf,
    pid_file: Option<PathBuf>,
    stderr_tail: Arc<Mutex<String>>,
    stderr_closed: Receiver<Infallible>,
}

impl ManagedProcess {
    fn register(
        mut child: Child,
        key_dir: &Path,
        settings: SearchSettings,
        abort: Arc<AtomicBool>,
        key_file: PathBuf,
    ) -> Self {
        let pid_file = write_pid_file(key_dir, child.id());
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        let (open, stderr_closed) = mpsc::channel();
        if let Some(stderr) = child.stderr.take() {
            let tail = Arc::clone(&stderr_tail);
            let _drain = std::thread::Builder::new()
                .name("llama-stderr".into())
                .spawn(move || {
                    drain_stderr(stderr, &tail);
                    drop(open);
                });
        }
        let live_id = LIVE_CHILD_ID.fetch_add(1, Ordering::Relaxed);
        let child = Arc::new(Mutex::new(Some(child)));
        live().children.push(LiveChild {
            id: live_id,
            key_dir: canonical_dir(key_dir),
            settings,
            abort: Arc::clone(&abort),
            child: Arc::clone(&child),
        });
        Self {
            live_id,
            abort,
            child,
            key_file,
            pid_file,
            stderr_tail,
            stderr_closed,
        }
    }

    #[cfg(test)]
    fn pid(&self) -> Option<u32> {
        self.child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(Child::id)
    }

    fn try_wait(&self) -> std::io::Result<Option<std::process::ExitStatus>> {
        let mut guard = self.child.lock().unwrap_or_else(PoisonError::into_inner);
        match guard.as_mut() {
            Some(child) => child.try_wait(),
            None => Ok(None),
        }
    }

    fn wait_until_stderr_closes(&self) {
        let _closed = self.stderr_closed.recv_timeout(STDERR_CLOSES_WITHIN);
    }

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
        live().children.retain(|entry| entry.id != self.live_id);
        let taken = self
            .child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(mut child) = taken {
            let _killed = child.kill();
            let _reaped = child.wait();
        }
        let _removed = fs::remove_file(&self.key_file);
        if let Some(pid_file) = &self.pid_file {
            let _removed_pid = fs::remove_file(pid_file);
        }
    }
}

struct ServerSpec {
    server_bin: PathBuf,
    model_path: PathBuf,
    mmproj_path: Option<PathBuf>,
    key_dir: PathBuf,
    settings: SearchSettings,
    use_gpu: bool,
}

fn build_server_command(spec: &ServerSpec, port: u16, key_file: &Path) -> Command {
    let budget = ResourceBudget::for_host(spec.settings.resources, spec.use_gpu);
    let mut cmd = Command::new(&spec.server_bin);
    cmd.arg("-m")
        .arg(&spec.model_path)
        .args([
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
        ])
        .arg(key_file)
        .args(["--no-webui", "--no-warmup"]);

    if let Some(mmproj) = &spec.mmproj_path {
        cmd.arg("-mm")
            .arg(mmproj)
            .arg("--image-max-tokens")
            .arg(spec.settings.vision_detail.max_tokens().to_string());
        if let Some(mtmd_tokens) = budget.mtmd_batch_max_tokens {
            cmd.args(["--mtmd-batch-max-tokens", &mtmd_tokens.to_string()]);
        }
    }

    let ctx = budget.ctx_size.to_string();
    let batch = budget.batch_size.to_string();
    let slots = budget.slots.to_string();
    if spec.use_gpu {
        cmd.args([
            "-c", &ctx, "-b", &batch, "-ub", &batch, "-np", &slots, "-ngl", "99", "-fa", "on",
        ]);
        if spec.mmproj_path.is_some() {
            cmd.arg("--mmproj-offload");
        }
    } else {
        cmd.args([
            "-c", &ctx, "-b", &batch, "-ub", &batch, "-np", &slots, "-ngl", "0", "-fa", "off",
        ]);
        if spec.mmproj_path.is_some() {
            cmd.arg("--no-mmproj-offload");
        }
    }

    if let Some(threads) = budget.server_threads {
        let count = threads.to_string();
        cmd.args(["-t", &count, "-tb", &count]);
    }
    if let Some(http_threads) = budget.http_threads {
        cmd.args(["--threads-http", &http_threads.to_string()]);
    }
    if budget.disable_polling {
        cmd.args(["--poll", "0"]);
    }
    #[cfg(unix)]
    if budget.low_process_priority {
        cmd.args(["--prio", "-1"]);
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
        const IDLE_PRIORITY_CLASS: u32 = 0x0000_0040;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        let priority = if budget.low_process_priority {
            IDLE_PRIORITY_CLASS
        } else {
            BELOW_NORMAL_PRIORITY_CLASS
        };
        cmd.creation_flags(CREATE_NO_WINDOW | priority);
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    cmd
}

fn spawn_server(
    spec: &ServerSpec,
    abort: Arc<AtomicBool>,
) -> Result<(ManagedProcess, String, String)> {
    refuse_when_quitting(&abort)?;
    let port = pick_ephemeral_port()?;
    let api_key = secret::generate().context("Make the key for llama-server")?;
    let key_file = write_key_file(&spec.key_dir, &api_key)?;
    let mut cmd = build_server_command(spec, port, &key_file);

    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            let _removed = fs::remove_file(&key_file);
            return Err(error)
                .with_context(|| format!("Start llama-server from {}", spec.server_bin.display()));
        }
    };

    let managed = ManagedProcess::register(child, &spec.key_dir, spec.settings, abort, key_file);
    refuse_when_quitting(&managed.abort)?;
    let base_url = format!("http://127.0.0.1:{port}");
    Ok((managed, base_url, api_key))
}

fn drain_stderr(mut stderr: std::process::ChildStderr, tail: &Mutex<String>) {
    let mut buf = [0_u8; 4096];
    while let Ok(read) = stderr.read(&mut buf) {
        if read == 0 {
            break;
        }
        let chunk = String::from_utf8_lossy(&buf[..read]);
        let mut guard = tail.lock().unwrap_or_else(PoisonError::into_inner);
        guard.push_str(&chunk);
        if guard.len() > STDERR_TAIL_LIMIT {
            let keep_from = guard.ceil_char_boundary(guard.len() - STDERR_TAIL_LIMIT);
            guard.drain(..keep_from);
        }
    }
}

fn wait_until_ready(
    agent: &Agent,
    base_url: &str,
    managed: &ManagedProcess,
    timeout: Duration,
) -> Result<()> {
    let health_url = format!("{base_url}/health");
    let started = Instant::now();
    let gate = (Mutex::new(()), Condvar::new());
    loop {
        if managed.abort.load(Ordering::Relaxed) {
            bail!("Search runtime unloading");
        }
        if let Some(status) = managed.try_wait()? {
            managed.wait_until_stderr_closes();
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

enum SinglePostError {
    Transport(String),
    ServerRestartable(u16),
    Fatal(PostError),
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

/// Unified `llama.cpp` server-backed multimodal encoder.
pub(crate) struct LlamaBackend {
    process: Option<ManagedProcess>,
    restart: Option<ServerSpec>,
    agent: Agent,
    embeddings_url: String,
    auth_header: String,
    caps: BackendCapabilities,
    slots: usize,
    max_request_tokens: usize,
    prep_workers: usize,
}

impl LlamaBackend {
    /// Launches a managed `llama-server` for `settings` against `store`,
    /// automatically falling back from GPU to CPU when `ComputeMode::Auto`
    /// encounters an unusable GPU driver.
    pub(crate) fn load(store: &Path, settings: SearchSettings, log: &Journal) -> Result<Self> {
        Self::load_with_key_dir(store, settings, store.join("runtime"), Some(log))
    }

    pub(crate) fn load_read_only(
        store: &Path,
        settings: SearchSettings,
        key_dir: PathBuf,
    ) -> Result<Self> {
        let text_only = SearchSettings {
            media_enabled: false,
            ..settings
        };
        Self::load_with_key_dir(store, text_only, key_dir, None)
    }

    fn load_with_key_dir(
        store: &Path,
        settings: SearchSettings,
        key_dir: PathBuf,
        log: Option<&Journal>,
    ) -> Result<Self> {
        let server_bin = resolve_llama_server()?;
        let model_path = pack::model_file(store, settings.profile);
        ensure!(
            pack::installed_for(store, settings.profile) && model_path.is_file(),
            "Search model ({}) is not installed",
            settings.profile.label()
        );
        let media_ready =
            settings.media_enabled && pack::media_installed_for(store, settings.profile);
        let mut spec = ServerSpec {
            server_bin,
            model_path,
            mmproj_path: media_ready.then(|| pack::media_file(store, settings.profile)),
            key_dir,
            settings,
            use_gpu: settings.compute == ComputeMode::Auto,
        };
        if log.is_some() {
            reap_orphaned_servers(&spec.key_dir);
        }
        sweep_killed_searches();
        let agent = local_agent();
        let (process, base_url, api_key) = Self::start_or_fall_back(&agent, &mut spec, log)?;
        let using_gpu = spec.use_gpu;
        let budget = ResourceBudget::for_host(settings.resources, using_gpu);

        let caps = BackendCapabilities {
            device: if using_gpu {
                ComputeDevice::Gpu
            } else {
                ComputeDevice::Cpu
            },
            vision_detail: settings.vision_detail,
            vision: media_ready,
            audio: media_ready,
            text_batch_size: budget.text_batch_size,
            image_batch_size: budget.media_batch_size,
            audio_batch_size: budget.media_batch_size,
        };

        Ok(Self {
            process: Some(process),
            restart: Some(spec),
            agent,
            embeddings_url: format!("{base_url}/v1/embeddings"),
            auth_header: format!("Bearer {api_key}"),
            caps,
            slots: budget.slots,
            max_request_tokens: budget.max_request_tokens,
            prep_workers: budget.prep_workers,
        })
    }

    fn start_or_fall_back(
        agent: &Agent,
        spec: &mut ServerSpec,
        log: Option<&Journal>,
    ) -> Result<(ManagedProcess, String, String)> {
        let abort = Arc::new(AtomicBool::new(false));
        let gpu_error = match Self::start_and_wait(agent, spec, Arc::clone(&abort)) {
            Err(error) if spec.use_gpu => error,
            started => return started,
        };
        ensure!(!abort.load(Ordering::Relaxed), "Search runtime unloading");
        if let Some(log) = log {
            log.event("gpu_failed", json!({"error": format!("{gpu_error:#}")}))?;
        }
        spec.use_gpu = false;
        Self::start_and_wait(agent, spec, abort)
            .with_context(|| format!("GPU startup failed ({gpu_error:#}) and CPU fallback failed"))
    }

    fn start_and_wait(
        agent: &Agent,
        spec: &ServerSpec,
        abort: Arc<AtomicBool>,
    ) -> Result<(ManagedProcess, String, String)> {
        let (proc, base_url, api_key) = spawn_server(spec, abort)?;
        wait_until_ready(agent, &base_url, &proc, STARTUP_TIMEOUT)?;
        Ok((proc, base_url, api_key))
    }

    const fn slots(&self) -> usize {
        self.slots
    }

    fn child_has_exited(&self) -> bool {
        self.process
            .as_ref()
            .is_some_and(|proc| matches!(proc.try_wait(), Ok(Some(_))))
    }

    fn try_restart(&mut self) -> Result<bool> {
        let Some(spec) = &self.restart else {
            return Ok(false);
        };
        self.process = None;
        let (proc, base_url, api_key) = Self::start_and_wait(&self.agent, spec, Arc::default())?;
        self.process = Some(proc);
        self.embeddings_url = format!("{base_url}/v1/embeddings");
        self.auth_header = format!("Bearer {api_key}");
        Ok(true)
    }

    fn restart(&mut self, cancel: &AtomicBool) -> std::result::Result<bool, PostError> {
        if cancel.load(Ordering::Relaxed) {
            self.process = None;
            return Err(PostError::Other(anyhow!("Paused")));
        }
        if self
            .process
            .as_ref()
            .is_some_and(|proc| proc.abort.load(Ordering::Relaxed))
        {
            self.process = None;
            return Err(PostError::Other(anyhow::Error::new(ModelLoadError(
                "Search runtime unloading".to_owned(),
            ))));
        }
        self.try_restart().map_err(|error| {
            PostError::Other(anyhow::Error::new(ModelLoadError(format!(
                "Embedding server restart failed: {error:#}"
            ))))
        })
    }

    #[cfg(test)]
    pub(crate) fn connect_for_test(
        base_url: &str,
        api_key: &str,
        caps: BackendCapabilities,
    ) -> Self {
        let budget = ResourceBudget::for_machine(
            pack::IndexingResources::Max,
            8,
            caps.device == ComputeDevice::Gpu,
        );
        Self {
            process: None,
            restart: None,
            agent: local_agent(),
            embeddings_url: format!("{base_url}/v1/embeddings"),
            auth_header: format!("Bearer {api_key}"),
            caps,
            slots: budget.slots,
            max_request_tokens: budget.max_request_tokens,
            prep_workers: budget.prep_workers,
        }
    }

    fn send_embeddings_once(
        agent: &Agent,
        url: &str,
        auth_header: &str,
        input: &Value,
        expected: usize,
    ) -> std::result::Result<Vec<Vec<f32>>, SinglePostError> {
        let payload = json!({
            "model": "embeddinggemma-2",
            "input": input,
        });
        let body = serde_json::to_vec(&payload)
            .context("Serialize embedding request")
            .map_err(|e| SinglePostError::Fatal(PostError::Other(e)))?;
        let mut response = agent
            .post(url)
            .header("Authorization", auth_header)
            .header("Content-Type", "application/json")
            .send(&body)
            .map_err(|err| SinglePostError::Transport(err.to_string()))?;
        let status = response.status().as_u16();
        if status >= 400 {
            let raw = response.body_mut().read_to_string().unwrap_or_default();
            return match classify_http_error(status, &raw, expected) {
                Some(err) => Err(SinglePostError::Fatal(err)),
                None => Err(SinglePostError::ServerRestartable(status)),
            };
        }
        let mut parsed: EmbeddingResponse =
            serde_json::from_reader(response.body_mut().as_reader()).map_err(|e| {
                SinglePostError::Fatal(PostError::Other(anyhow!("Parse embedding response: {e}")))
            })?;
        if parsed.data.len() != expected {
            return Err(SinglePostError::Fatal(PostError::Other(anyhow!(
                "Embedding server returned {} vectors for {expected} inputs",
                parsed.data.len()
            ))));
        }
        parsed.data.sort_by_key(|item| item.index);
        parsed
            .data
            .into_iter()
            .map(|item| truncate_and_normalize(&item.embedding, WIDTH))
            .collect::<Result<Vec<_>>>()
            .map_err(|e| SinglePostError::Fatal(PostError::Other(e)))
    }

    fn post_embeddings_checked(
        &mut self,
        input: &Value,
        expected: usize,
        cancel: &AtomicBool,
    ) -> std::result::Result<Vec<Vec<f32>>, PostError> {
        for attempt in 0..2 {
            match Self::send_embeddings_once(
                &self.agent,
                &self.embeddings_url,
                &self.auth_header,
                input,
                expected,
            ) {
                Ok(vecs) => return Ok(vecs),
                Err(SinglePostError::Fatal(err)) => return Err(err),
                Err(SinglePostError::Transport(err)) => {
                    let crashed = self.child_has_exited();
                    if expected > 1 && !crashed {
                        self.restart(cancel)?;
                        return Err(PostError::BatchRetryable(anyhow!(
                            "Embedding batch request failed: {err}"
                        )));
                    }
                    if attempt == 0 && self.restart(cancel)? {
                        continue;
                    }
                    return Err(PostError::Other(anyhow!("Embedding request failed: {err}")));
                }
                Err(SinglePostError::ServerRestartable(status)) => {
                    if attempt == 0 && self.restart(cancel)? {
                        continue;
                    }
                    return Err(PostError::Other(anyhow!(
                        "Embedding request failed: HTTP {status}"
                    )));
                }
            }
        }
        Err(PostError::Other(anyhow!(
            "Embedding request failed after server restart"
        )))
    }

    fn post_embeddings_wave(
        &mut self,
        payloads: &[Value],
        expected: &[usize],
        cancel: &AtomicBool,
    ) -> std::result::Result<Vec<Vec<Vec<f32>>>, PostError> {
        if payloads.len() == 1 {
            return self
                .post_embeddings_checked(&payloads[0], expected[0], cancel)
                .map(|v| vec![v]);
        }
        let agent = &self.agent;
        let url = self.embeddings_url.as_str();
        let auth = self.auth_header.as_str();
        let results: Vec<std::result::Result<Vec<Vec<f32>>, SinglePostError>> =
            std::thread::scope(|scope| {
                let handles: Vec<_> = payloads
                    .iter()
                    .zip(expected)
                    .map(|(input, &exp)| {
                        scope.spawn(move || {
                            if cancel.load(Ordering::Relaxed) {
                                return Err(SinglePostError::Fatal(PostError::Other(anyhow!(
                                    "Paused"
                                ))));
                            }
                            Self::send_embeddings_once(agent, url, auth, input, exp)
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join().unwrap_or_else(|_| {
                            Err(SinglePostError::Fatal(PostError::Other(anyhow!(
                                "Concurrent embedding worker panicked"
                            ))))
                        })
                    })
                    .collect()
            });

        let mut ok_vecs = Vec::with_capacity(results.len());
        let mut first_err: Option<SinglePostError> = None;
        for res in results {
            match res {
                Ok(v) => ok_vecs.push(v),
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }
        let Some(err) = first_err else {
            return Ok(ok_vecs);
        };
        match err {
            SinglePostError::Fatal(_) if cancel.load(Ordering::Relaxed) => {
                Err(PostError::Other(anyhow!("Paused")))
            }
            SinglePostError::Fatal(post_err) => Err(post_err),
            SinglePostError::Transport(msg) => {
                self.restart(cancel)?;
                Err(PostError::BatchRetryable(anyhow!(
                    "Concurrent embedding batch failed: {msg}"
                )))
            }
            SinglePostError::ServerRestartable(status) => {
                self.restart(cancel)?;
                Err(PostError::BatchRetryable(anyhow!(
                    "Concurrent embedding batch failed: HTTP {status}"
                )))
            }
        }
    }

    fn post_embeddings(
        &mut self,
        input: &Value,
        expected: usize,
        cancel: &AtomicBool,
    ) -> Result<Vec<Vec<f32>>> {
        self.post_embeddings_checked(input, expected, cancel)
            .map_err(Into::into)
    }

    fn encode_single_text_with_truncation(
        &mut self,
        text: &str,
        cancel: &AtomicBool,
    ) -> Result<Vec<f32>> {
        let mut slice = text;
        for _ in 0..6 {
            match self.post_embeddings_checked(&json!([slice]), 1, cancel) {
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

    #[cfg(test)]
    fn worker_pid(&self) -> Option<u32> {
        self.process.as_ref().and_then(ManagedProcess::pid)
    }

    fn encode_query(&mut self, query: &str) -> Result<Vec<f32>> {
        let formatted = format_query(query);
        self.encode_single_text_with_truncation(&formatted, &AtomicBool::new(false))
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
            partition_text_subbatches(formatted_passages, max_items, self.max_request_tokens);
        let mut out = Vec::with_capacity(formatted_passages.len());
        let wave_width = self.slots();
        for wave in subbatches.chunks(wave_width) {
            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
            let payloads: Vec<Value> = wave.iter().map(|chunk| json!(chunk)).collect();
            let expected: Vec<usize> = wave.iter().map(|chunk| chunk.len()).collect();
            match self.post_embeddings_wave(&payloads, &expected, cancel) {
                Ok(batches) => {
                    for vecs in batches {
                        out.extend(vecs);
                    }
                }
                Err(PostError::ExceedContext { .. } | PostError::BatchRetryable(_)) => {
                    for chunk in wave {
                        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
                        if wave.len() > 1 {
                            match self.post_embeddings_checked(&json!(chunk), chunk.len(), cancel) {
                                Ok(vecs) => {
                                    out.extend(vecs);
                                    continue;
                                }
                                Err(
                                    PostError::ExceedContext { .. } | PostError::BatchRetryable(_),
                                ) => {}
                                Err(PostError::Other(err)) => return Err(err),
                            }
                        }
                        for passage in *chunk {
                            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
                            out.push(self.encode_single_text_with_truncation(passage, cancel)?);
                        }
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
        let prepared: Vec<Value> = prepare_batch_items(images, self.prep_workers, cancel, |rgb| {
            prepare_image_item(rgb, budget)
        })?;
        let chunk_size = self.caps.image_batch_size.max(1);
        let chunks: Vec<&[Value]> = prepared.chunks(chunk_size).collect();
        let mut out = Vec::with_capacity(images.len());
        let wave_width = self.slots();
        for wave in chunks.chunks(wave_width) {
            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
            let payloads: Vec<Value> = wave.iter().map(|c| Value::Array(c.to_vec())).collect();
            let expected: Vec<usize> = wave.iter().map(|c| c.len()).collect();
            match self.post_embeddings_wave(&payloads, &expected, cancel) {
                Ok(batches) => {
                    for vecs in batches {
                        out.extend(vecs);
                    }
                }
                Err(PostError::BatchRetryable(_)) => {
                    for chunk in wave {
                        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
                        if wave.len() > 1 {
                            match self.post_embeddings_checked(
                                &Value::Array(chunk.to_vec()),
                                chunk.len(),
                                cancel,
                            ) {
                                Ok(vecs) => {
                                    out.extend(vecs);
                                    continue;
                                }
                                Err(PostError::BatchRetryable(_)) if chunk.len() > 1 => {}
                                Err(err) => return Err(err.into()),
                            }
                        }
                        for item in *chunk {
                            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
                            out.extend(self.post_embeddings(
                                &Value::Array(vec![item.clone()]),
                                1,
                                cancel,
                            )?);
                        }
                    }
                }
                Err(err) => return Err(err.into()),
            }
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
        let prepared: Vec<Value> =
            prepare_batch_items(clips_16k_mono, self.prep_workers, cancel, |pcm| {
                prepare_audio_item(pcm)
            })?;
        let chunk_size = self.caps.audio_batch_size.max(1);
        let chunks: Vec<&[Value]> = prepared.chunks(chunk_size).collect();
        let mut out = Vec::with_capacity(clips_16k_mono.len());
        let wave_width = self.slots();
        for wave in chunks.chunks(wave_width) {
            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
            let payloads: Vec<Value> = wave.iter().map(|c| Value::Array(c.to_vec())).collect();
            let expected: Vec<usize> = wave.iter().map(|c| c.len()).collect();
            match self.post_embeddings_wave(&payloads, &expected, cancel) {
                Ok(batches) => {
                    for vecs in batches {
                        out.extend(vecs);
                    }
                }
                Err(PostError::BatchRetryable(_)) => {
                    for chunk in wave {
                        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
                        if wave.len() > 1 {
                            match self.post_embeddings_checked(
                                &Value::Array(chunk.to_vec()),
                                chunk.len(),
                                cancel,
                            ) {
                                Ok(vecs) => {
                                    out.extend(vecs);
                                    continue;
                                }
                                Err(PostError::BatchRetryable(_)) if chunk.len() > 1 => {}
                                Err(err) => return Err(err.into()),
                            }
                        }
                        for item in *chunk {
                            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
                            out.extend(self.post_embeddings(
                                &Value::Array(vec![item.clone()]),
                                1,
                                cancel,
                            )?);
                        }
                    }
                }
                Err(err) => return Err(err.into()),
            }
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

thread_local! {
    static RGB_RESIZER: RefCell<Resizer> = RefCell::new(Resizer::new());
}

fn prepare_batch_items<T: Sync>(
    items: &[T],
    max_workers: usize,
    cancel: &AtomicBool,
    prepare: impl Fn(&T) -> Result<Value> + Sync,
) -> Result<Vec<Value>> {
    let workers = max_workers.min(items.len());
    if workers <= 1 || items.len() <= 1 {
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
            out.push(prepare(item)?);
        }
        return Ok(out);
    }
    let chunk_len = items.len().div_ceil(workers);
    std::thread::scope(|scope| {
        let handles: Vec<_> = items
            .chunks(chunk_len)
            .map(|slice| {
                let f = &prepare;
                scope.spawn(move || {
                    let mut part = Vec::with_capacity(slice.len());
                    for item in slice {
                        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
                        part.push(f(item)?);
                    }
                    Ok::<_, anyhow::Error>(part)
                })
            })
            .collect();
        let mut out = Vec::with_capacity(items.len());
        for handle in handles {
            let part = handle
                .join()
                .unwrap_or_else(|_| Err(anyhow!("Payload preparation worker panicked")))?;
            out.extend(part);
        }
        Ok(out)
    })
}

fn prepare_image_item(rgb: &RgbImage, budget: usize) -> Result<Value> {
    let bmp = encode_bmp_for_budget(rgb, budget)?;
    let data_uri = format!("data:image/bmp;base64,{}", encode_base64(&bmp));
    Ok(json!({
        "content": [{
            "type": "image_url",
            "image_url": { "url": data_uri }
        }]
    }))
}

fn prepare_audio_item(pcm: &[f32]) -> Result<Value> {
    ensure!(!pcm.is_empty(), "Empty audio input");
    let wav = write_wav_16k_mono(pcm)?;
    Ok(json!({
        "content": [{
            "type": "input_audio",
            "input_audio": {
                "data": encode_base64(&wav),
                "format": "wav"
            }
        }]
    }))
}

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
    RGB_RESIZER.with(|cell| {
        cell.borrow_mut()
            .resize(&src, &mut dst, &options)
            .map_err(|e| anyhow!("SIMD resize image for embedding: {e}"))
    })?;
    Ok(dst.into_vec())
}

pub(crate) fn encode_bmp_for_budget(rgb: &RgbImage, max_soft_tokens: usize) -> Result<Vec<u8>> {
    let resized_owned;
    let (width, height, raw): (u32, u32, &[u8]) = if let Some((tw, th)) =
        downscale_size_for_budget(rgb.width(), rgb.height(), max_soft_tokens)
    {
        resized_owned = resize_rgb_pixels(rgb.width(), rgb.height(), rgb.as_raw(), tw, th)?;
        (tw, th, &resized_owned)
    } else {
        (rgb.width(), rgb.height(), rgb.as_raw())
    };
    encode_rgb24_bmp(width, height, raw)
}

fn encode_rgb24_bmp(width: u32, height: u32, rgb: &[u8]) -> Result<Vec<u8>> {
    let w = usize::try_from(width).context("BMP width overflow")?;
    let h = usize::try_from(height).context("BMP height overflow")?;
    ensure!(w > 0 && h > 0, "Empty image dimensions");
    let src_stride = w.checked_mul(3).context("BMP row stride overflow")?;
    ensure!(rgb.len() >= src_stride * h, "Truncated RGB buffer");
    let row_stride = (src_stride + 3) & !3;
    let pixel_bytes = row_stride.checked_mul(h).context("BMP size overflow")?;
    let total_bytes = 54usize
        .checked_add(pixel_bytes)
        .context("BMP size overflow")?;
    let file_size = u32::try_from(total_bytes).context("BMP exceeds 4 GB limit")?;
    let image_size = u32::try_from(pixel_bytes).context("BMP image exceeds 4 GB limit")?;
    let width_i32 = i32::try_from(width).context("BMP width exceeds i32")?;
    let height_i32 = i32::try_from(height).context("BMP height exceeds i32")?;
    let pad = row_stride - src_stride;

    let mut bmp = Vec::with_capacity(total_bytes);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&file_size.to_le_bytes());
    bmp.extend_from_slice(&0_u32.to_le_bytes());
    bmp.extend_from_slice(&54_u32.to_le_bytes());
    bmp.extend_from_slice(&40_u32.to_le_bytes());
    bmp.extend_from_slice(&width_i32.to_le_bytes());
    bmp.extend_from_slice(&height_i32.to_le_bytes());
    bmp.extend_from_slice(&1_u16.to_le_bytes());
    bmp.extend_from_slice(&24_u16.to_le_bytes());
    bmp.extend_from_slice(&0_u32.to_le_bytes());
    bmp.extend_from_slice(&image_size.to_le_bytes());
    bmp.extend_from_slice(&0_u32.to_le_bytes());
    bmp.extend_from_slice(&0_u32.to_le_bytes());
    bmp.extend_from_slice(&0_u32.to_le_bytes());
    bmp.extend_from_slice(&0_u32.to_le_bytes());

    for y in (0..h).rev() {
        let row = &rgb[y * src_stride..(y + 1) * src_stride];
        for px in row.as_chunks::<3>().0 {
            bmp.push(px[2]);
            bmp.push(px[1]);
            bmp.push(px[0]);
        }
        bmp.resize(bmp.len() + pad, 0);
    }
    Ok(bmp)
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
    use crate::search::pack::VisionDetail;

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

    const fn gpu_caps(text_batch_size: usize, media_batch_size: usize) -> BackendCapabilities {
        BackendCapabilities {
            device: ComputeDevice::Gpu,
            vision_detail: VisionDetail::Balanced,
            vision: true,
            audio: true,
            text_batch_size,
            image_batch_size: media_batch_size,
            audio_batch_size: media_batch_size,
        }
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
        let mut backend = LlamaBackend::connect_for_test(&url, "secret-key", gpu_caps(32, 4));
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
                .starts_with("data:image/bmp;base64,")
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

        let mut backend =
            LlamaBackend::connect_for_test(&format!("http://{addr}"), "k", gpu_caps(32, 4));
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

    #[test]
    fn bmp_encoder_roundtrips_odd_dimensions_losslessly_through_image_decoder() {
        let mut img = RgbImage::new(65, 33);
        for (x, y, px) in img.enumerate_pixels_mut() {
            let r = u8::try_from((x * 3) % 256).unwrap();
            let g = u8::try_from((y * 7) % 256).unwrap();
            let b = u8::try_from((x + y) % 256).unwrap();
            *px = image::Rgb([r, g, b]);
        }
        let bmp = encode_bmp_for_budget(&img, 140).unwrap();
        let decoded = image::load_from_memory_with_format(&bmp, image::ImageFormat::Bmp)
            .unwrap()
            .into_rgb8();
        assert_eq!(decoded, img);
    }

    #[test]
    fn concurrent_slot_dispatch_runs_multiple_http_batches_in_parallel_and_preserves_order() {
        use std::sync::Barrier;

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let both_in_flight = Arc::new(Barrier::new(2));
        let barrier = Arc::clone(&both_in_flight);
        let server = std::thread::spawn(move || {
            let mut workers = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let gate = Arc::clone(&barrier);
                workers.push(std::thread::spawn(move || {
                    let payload = read_mock_json(&mut stream);
                    gate.wait();
                    let inputs = payload["input"].as_array().unwrap();
                    let data: Vec<Value> = inputs
                        .iter()
                        .enumerate()
                        .map(|(idx, val)| {
                            let tag: usize = val
                                .as_str()
                                .unwrap()
                                .strip_prefix("item-")
                                .unwrap()
                                .parse()
                                .unwrap();
                            let mut emb = vec![0.0_f32; WIDTH];
                            emb[tag % WIDTH] = 1.0;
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
                }));
            }
            for w in workers {
                w.join().unwrap();
            }
        });

        let mut backend =
            LlamaBackend::connect_for_test(&format!("http://{addr}"), "k", gpu_caps(2, 2));
        let cancel = AtomicBool::new(false);
        let inputs: Vec<String> = (0..4).map(|i| format!("item-{i}")).collect();
        let vecs = backend.encode_text_batch(&inputs, &cancel).unwrap();
        server.join().unwrap();
        assert_eq!(vecs.len(), 4);
        for (i, v) in vecs.iter().enumerate() {
            assert!(
                (v[i] - 1.0).abs() < 1e-5,
                "slot {i} preserved exact ordering"
            );
        }
    }

    #[test]
    fn orphan_pid_and_key_files_for_dead_owner_are_reaped_safely() {
        let dir = tempfile::tempdir().unwrap();
        let live_owner = std::process::id();
        let dead_owner = 999_999_991_u32;
        let fake_child = 999_999_992_u32;
        let live_pid_file = dir.path().join(format!("llama-pid-{live_owner}-12345.txt"));
        let dead_pid_file = dir
            .path()
            .join(format!("llama-pid-{dead_owner}-{fake_child}.txt"));
        let dead_key_file = dir.path().join(format!("llama-key-{dead_owner}-1.txt"));
        fs::write(&live_pid_file, format!("{live_owner}\n12345\n")).unwrap();
        fs::write(&dead_pid_file, format!("{dead_owner}\n{fake_child}\n")).unwrap();
        fs::write(&dead_key_file, "stale-key\n").unwrap();

        reap_orphaned_servers(dir.path());

        assert!(live_pid_file.exists());
        assert!(!dead_pid_file.exists());
        assert!(!dead_key_file.exists());
    }

    #[cfg(unix)]
    fn fake_server_of(owner: u32, dir: &Path) -> Child {
        let server = dir.join("llama-server");
        if !server.exists() {
            std::os::unix::fs::symlink("/bin/sh", &server).unwrap();
        }
        Command::new(server)
            .args(["-c", "read _", "--api-key-file"])
            .arg(format!("llama-key-{owner}-1.txt"))
            .stdin(Stdio::piped())
            .spawn()
            .unwrap()
    }

    #[cfg(unix)]
    fn another_program() -> Child {
        Command::new("/bin/sh")
            .args(["-c", "read _"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap()
    }

    #[cfg(unix)]
    fn ended_by_us(mut child: Child) -> bool {
        use std::os::unix::process::ExitStatusExt as _;
        const KILLED_BY_THIS_TEST: i32 = 9;
        let _killed = child.kill();
        child.wait().unwrap().signal() == Some(KILLED_BY_THIS_TEST)
    }

    #[cfg(unix)]
    #[test]
    fn what_a_killed_search_left_is_ended_and_removed_and_nothing_else_is() {
        use std::os::unix::process::ExitStatusExt as _;
        const DEAD: u32 = 999_999_991;
        const TAG: &str = "0123456789abcdef0123456789abcdef";
        const TERMINATED: i32 = 15;
        let bin = tempfile::tempdir().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let folder = |name: &str, files: &[String]| {
            let dir = tmp.path().join(name);
            fs::create_dir(&dir).unwrap();
            for file in files {
                fs::write(dir.join(file), "x").unwrap();
            }
            dir
        };
        let pid_file =
            |owner: u32, server: &Child| format!("llama-pid-{owner}-{}.txt", server.id());

        let ours = folder(
            &format!("strikebrain-viewer-ro-{}-{TAG}", std::process::id()),
            &[],
        );
        let mut left_running = fake_server_of(DEAD, bin.path());
        let other_server = fake_server_of(DEAD - 1, bin.path());
        let no_server = another_program();
        let gone = [
            folder(
                &format!("strikebrain-viewer-cli-{DEAD}-{TAG}"),
                &[
                    format!("llama-key-{DEAD}-1.txt"),
                    pid_file(DEAD, &left_running),
                    pid_file(DEAD, &other_server),
                    pid_file(DEAD, &no_server),
                ],
            ),
            folder(
                &format!("strikebrain-viewer-ro-{DEAD}-{TAG}"),
                &["index.sqlite".to_owned()],
            ),
        ];

        let live_search = another_program();
        let live = live_search.id();
        let live_server = fake_server_of(live, bin.path());
        let mut kept = vec![
            ours.clone(),
            folder(
                &format!("strikebrain-viewer-cli-{live}-{TAG}"),
                &[pid_file(live, &live_server)],
            ),
            folder(
                &format!("strikebrain-viewer-ro-{live}-{TAG}"),
                &["index.sqlite".to_owned()],
            ),
        ];
        for foreign in [
            format!("strikebrain-viewer-cli-{DEAD}"),
            format!("strikebrain-viewer-cli-{DEAD}-notes"),
            format!("strikebrain-viewer-cli-{DEAD}-{TAG}0"),
            format!("strikebrain-viewer-cli-{}-{}", DEAD - 2, TAG.to_uppercase()),
            format!("strikebrain-viewer-cli-0{DEAD}-{TAG}"),
            format!("strikebrain-viewer-cli-+{DEAD}-{TAG}"),
            format!("strikebrain-viewer-{DEAD}-{TAG}"),
            format!("my-strikebrain-viewer-cli-{DEAD}-{TAG}"),
            format!("strikebrain-ocr-{DEAD}-{TAG}"),
        ] {
            kept.push(folder(&foreign, &["mine.txt".to_owned()]));
        }
        let linked = folder("linked", &["mine.txt".to_owned()]);
        let link = tmp
            .path()
            .join(format!("strikebrain-viewer-ro-{}-{TAG}", DEAD - 1));
        std::os::unix::fs::symlink(&linked, &link).unwrap();
        let file = tmp
            .path()
            .join(format!("strikebrain-viewer-cli-{}-{TAG}", DEAD - 1));
        fs::write(&file, "x").unwrap();
        kept.extend([linked.join("mine.txt"), file]);

        sweep_killed_searches_beside(&ours);

        for dir in gone {
            assert!(!dir.exists(), "{} is left", dir.display());
        }
        for path in kept {
            assert!(path.exists(), "{} is gone", path.display());
        }
        assert!(link.is_symlink());
        assert_eq!(left_running.wait().unwrap().signal(), Some(TERMINATED));
        for untouched in [other_server, no_server, live_search, live_server] {
            assert!(ended_by_us(untouched));
        }
    }

    #[cfg(unix)]
    fn sleeping(store: &Path, settings: SearchSettings) -> ManagedProcess {
        let child = Command::new("sleep").arg("60").spawn().unwrap();
        let key_dir = store.join("runtime");
        let key_file = key_dir.join("key");
        ManagedProcess::register(child, &key_dir, settings, Arc::default(), key_file)
    }

    #[cfg(unix)]
    fn scripted(store: &Path, script: &str) -> ServerSpec {
        use std::os::unix::fs::PermissionsExt as _;
        let server_bin = store.join("llama-server");
        fs::write(&server_bin, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&server_bin, fs::Permissions::from_mode(0o755)).unwrap();
        ServerSpec {
            server_bin,
            model_path: store.join("model"),
            mmproj_path: None,
            key_dir: store.join("runtime"),
            settings: SearchSettings::default(),
            use_gpu: true,
        }
    }

    /// A backend whose server is a `sleep`, reached through a port nothing
    /// listens on, and the file any server started in its place would write.
    #[cfg(unix)]
    fn unreachable_backend(store: &Path) -> (LlamaBackend, PathBuf) {
        let marker = store.join("started");
        let port = pick_ephemeral_port().unwrap();
        let url = format!("http://127.0.0.1:{port}");
        let mut backend = LlamaBackend::connect_for_test(&url, "k", gpu_caps(2, 2));
        backend.process = Some(sleeping(store, SearchSettings::default()));
        backend.restart = Some(scripted(
            store,
            &format!("echo started > '{}'", marker.display()),
        ));
        (backend, marker)
    }

    #[cfg(unix)]
    #[test]
    fn quitting_kills_the_server_and_starts_none_in_its_place() {
        let store = tempfile::tempdir().unwrap();
        let (mut backend, marker) = unreachable_backend(store.path());
        let server = backend.worker_pid().unwrap();
        terminate_all_processes();
        let error = backend.encode_query("sea").unwrap_err();
        assert!(!marker.exists(), "{error:#}");
        assert!(error.is::<ModelLoadError>(), "{error:#}");
        assert!(!process_is_alive(server));

        let late = spawn_server(&scripted(store.path(), "sleep 60"), Arc::default());
        assert_eq!(late.err().unwrap().to_string(), "Search runtime unloading");
        assert!(live().children.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_paused_request_starts_no_server_in_place_of_one_that_died() {
        let store = tempfile::tempdir().unwrap();
        let (mut backend, marker) = unreachable_backend(store.path());
        terminate_server(store.path(), SearchSettings::default());
        let paused = backend.post_embeddings(&json!(["sea"]), 1, &AtomicBool::new(true));
        assert_eq!(paused.unwrap_err().to_string(), "Paused");
        assert!(!marker.exists());
        backend
            .post_embeddings(&json!(["sea"]), 1, &AtomicBool::new(false))
            .unwrap_err();
        assert!(marker.exists(), "a server that died otherwise is replaced");
    }

    #[cfg(unix)]
    #[test]
    fn a_paused_request_lets_go_of_a_server_that_did_not_answer() {
        let store = tempfile::tempdir().unwrap();
        for inputs in [
            json!(["sea"]),
            json!(["sea", "sky"]),
            json!(["a", "b", "c", "d", "e"]),
        ] {
            let (mut backend, marker) = unreachable_backend(store.path());
            let server = backend.worker_pid().unwrap();
            let expected = inputs.as_array().unwrap().len();
            let paused = backend.post_embeddings(&inputs, expected, &AtomicBool::new(true));
            assert_eq!(paused.unwrap_err().to_string(), "Paused");
            assert!(!process_is_alive(server), "{expected} inputs");
            assert!(!marker.exists(), "{expected} inputs");
        }
    }

    #[cfg(unix)]
    #[test]
    fn unloading_one_setting_leaves_the_server_of_another_alone() {
        let store = tempfile::tempdir().unwrap();
        let old = SearchSettings::default();
        let new = SearchSettings {
            compute: ComputeMode::Cpu,
            ..old
        };
        let (old_server, new_server) = (sleeping(store.path(), old), sleeping(store.path(), new));
        terminate_server(store.path(), old);
        assert!(old_server.abort.load(Ordering::Relaxed));
        assert!(!new_server.abort.load(Ordering::Relaxed));
        assert!(new_server.try_wait().unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn each_server_reads_a_key_of_its_own_from_its_key_file() {
        let store = tempfile::tempdir().unwrap();
        let key_of_a_new_server = || {
            let spec = scripted(store.path(), "exec sleep 60");
            let (server, _, key) = spawn_server(&spec, Arc::default()).unwrap();
            assert_eq!(
                fs::read_to_string(&server.key_file).unwrap(),
                format!("{key}\n")
            );
            key
        };
        let key = key_of_a_new_server();
        assert_eq!(key.len(), 64);
        assert_ne!(key, key_of_a_new_server());
    }

    #[cfg(unix)]
    fn error_of_a_server_that_exits_at_once(script: &str) -> String {
        let store = tempfile::tempdir().unwrap();
        let (server, url, _) =
            spawn_server(&scripted(store.path(), script), Arc::default()).unwrap();
        let ready = wait_until_ready(&local_agent(), &url, &server, STARTUP_TIMEOUT);
        ready.unwrap_err().to_string()
    }

    #[cfg(unix)]
    #[test]
    fn a_server_that_exits_is_reported_with_its_reason_however_late_that_is_read() {
        let error = error_of_a_server_that_exits_at_once(
            "{ sleep 0.2; echo 'error: no usable GPU' >&2; } & exit 1",
        );
        assert!(error.contains("no usable GPU"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_server_that_exits_is_reported_while_another_process_holds_its_output() {
        let started = Instant::now();
        let error = error_of_a_server_that_exits_at_once("sleep 8 & exit 1");
        assert!(error.contains("exited early"), "{error}");
        let took = started.elapsed();
        assert!(took < Duration::from_secs(6), "reported after {took:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_gpu_that_fails_is_logged_and_the_cpu_is_tried_instead() {
        let store = tempfile::tempdir().unwrap();
        let starts = store.path().join("starts");
        let script = format!(
            "echo \"$*\" >> '{}'; echo 'error: no usable GPU' >&2; exit 1",
            starts.display()
        );
        let mut spec = scripted(store.path(), &script);
        let cancel = AtomicBool::new(false);
        let error = Journal::run(store.path(), "test", None, &cancel, |log| {
            LlamaBackend::start_or_fall_back(&local_agent(), &mut spec, Some(log)).map(|_| ())
        })
        .unwrap_err();
        let starts = fs::read_to_string(starts).unwrap();
        let layers: Vec<&str> = starts
            .lines()
            .filter_map(|line| line.split_once("-ngl ")?.1.split(' ').next())
            .collect();
        assert_eq!(layers, ["99", "0"], "{error:#}");
        let journal = crate::search::diagnostics_path(store.path());
        let journal = fs::read_to_string(journal).unwrap();
        let logged = journal
            .lines()
            .find(|line| line.contains("\"gpu_failed\""))
            .unwrap();
        assert!(logged.contains("no usable GPU"), "{logged}");
    }

    #[test]
    fn build_server_command_applies_resource_budget_flags() {
        use crate::search::IndexingResources;

        let arg_list =
            |resources: IndexingResources, use_gpu: bool, with_mmproj: bool| -> Vec<String> {
                let spec = ServerSpec {
                    server_bin: PathBuf::from("/opt/llama-server"),
                    model_path: PathBuf::from("/opt/model.gguf"),
                    mmproj_path: with_mmproj.then(|| PathBuf::from("/opt/mmproj.gguf")),
                    key_dir: PathBuf::from("/opt/runtime"),
                    settings: SearchSettings {
                        resources,
                        ..SearchSettings::default()
                    },
                    use_gpu,
                };
                build_server_command(&spec, 9999, Path::new("/opt/key"))
                    .get_args()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect()
            };
        let flag_value = |args: &[String], flag: &str| -> Option<String> {
            args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
        };

        let low_gpu = arg_list(IndexingResources::Low, true, true);
        assert_eq!(flag_value(&low_gpu, "-np").as_deref(), Some("1"));
        assert_eq!(flag_value(&low_gpu, "-c").as_deref(), Some("4096"));
        assert_eq!(flag_value(&low_gpu, "-b").as_deref(), Some("4096"));
        assert_eq!(flag_value(&low_gpu, "--poll").as_deref(), Some("0"));
        assert_eq!(
            flag_value(&low_gpu, "--mtmd-batch-max-tokens").as_deref(),
            Some("512")
        );
        assert!(flag_value(&low_gpu, "-t").is_some());
        assert!(flag_value(&low_gpu, "-tb").is_some());
        assert!(flag_value(&low_gpu, "--threads-http").is_some());
        #[cfg(unix)]
        assert_eq!(flag_value(&low_gpu, "--prio").as_deref(), Some("-1"));

        let low_text_only = arg_list(IndexingResources::Low, true, false);
        assert!(flag_value(&low_text_only, "--mtmd-batch-max-tokens").is_none());

        let balanced_gpu = arg_list(IndexingResources::Balanced, true, true);
        assert_eq!(flag_value(&balanced_gpu, "-np").as_deref(), Some("2"));
        assert_eq!(flag_value(&balanced_gpu, "-c").as_deref(), Some("8192"));
        assert_eq!(flag_value(&balanced_gpu, "--poll").as_deref(), Some("0"));
        assert!(flag_value(&balanced_gpu, "--mtmd-batch-max-tokens").is_none());
        #[cfg(unix)]
        assert!(flag_value(&balanced_gpu, "--prio").is_none());

        let max_gpu = arg_list(IndexingResources::Max, true, true);
        assert_eq!(flag_value(&max_gpu, "-np").as_deref(), Some("4"));
        assert_eq!(flag_value(&max_gpu, "-c").as_deref(), Some("16384"));
        assert_eq!(flag_value(&max_gpu, "-b").as_deref(), Some("8192"));
        assert!(flag_value(&max_gpu, "--poll").is_none());
        assert!(flag_value(&max_gpu, "-t").is_none());

        let cpu_max = arg_list(IndexingResources::Max, false, false);
        assert_eq!(flag_value(&cpu_max, "-ngl").as_deref(), Some("0"));
        assert_eq!(flag_value(&cpu_max, "-np").as_deref(), Some("2"));
        assert!(flag_value(&cpu_max, "-t").is_some());
    }
}
