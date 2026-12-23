//! A bounded local journal shared by indexing, model setup and retrieval workers.
//! High-frequency telemetry buffers in memory and flushes in coalesced writes,
//! while crash-boundary operations (`started`, `encoding`, `file_error`, terminal
//! states) flush immediately so a terminated process leaves its last operation
//! on disk.
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use serde_json::{Value, json};

const MAX_BYTES: u64 = 4 * 1024 * 1024;
const FLUSH_THRESHOLD: usize = 8 * 1024;
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub(crate) fn path(store: &Path) -> PathBuf {
    store.join("diagnostics").join("search.jsonl")
}

#[derive(Debug)]
pub(super) struct JournalError;

impl std::fmt::Display for JournalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Could not write local search diagnostics")
    }
}

struct BufferState {
    bytes: Vec<u8>,
    flushes: u64,
}

pub(super) struct Journal {
    file: PathBuf,
    lock: File,
    run: String,
    start: Instant,
    buffer: Mutex<BufferState>,
}

/// Whether an event may wait in memory for others. `"encoding"` may not: it
/// names the file a crash of this process would be on.
fn is_buffered_event(event: &str) -> bool {
    matches!(
        event,
        "text_progress" | "hybrid_phase1" | "hybrid_phase2" | "document_encoded"
    )
}

impl Journal {
    pub(super) fn run<T>(
        store: &Path,
        task: &str,
        folder: Option<&Path>,
        cancel: &AtomicBool,
        work: impl FnOnce(&Self) -> Result<T>,
    ) -> Result<T> {
        let file = path(store);
        let mut directory = std::fs::DirBuilder::new();
        directory.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut directory, 0o700);
        directory.create(file.parent().context("Missing diagnostics directory")?)?;
        let lock = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(file.with_extension("lock"))?;
        let journal = Self {
            file,
            lock,
            start: Instant::now(),
            run: format!(
                "{}-{}-{}",
                std::process::id(),
                timestamp()?,
                SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ),
            buffer: Mutex::new(BufferState {
                bytes: Vec::with_capacity(FLUSH_THRESHOLD),
                flushes: 0,
            }),
        };
        journal.event(
            "started",
            json!({"task":task, "folder":folder.map(Path::to_string_lossy),"version":env!("CARGO_PKG_VERSION")}),
        )?;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&journal)))
            .unwrap_or_else(|p| {
                let message = p
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| p.downcast_ref::<&str>().copied())
                    .unwrap_or("Unknown panic");
                Err(anyhow::anyhow!("Search worker panicked: {message}"))
            });
        let event = if cancel.load(Ordering::Relaxed) {
            "cancelled"
        } else if result.is_err() {
            "failed"
        } else {
            "finished"
        };
        journal.event(
            event,
            json!({"error":result.as_ref().err().map(|e|format!("{e:#}"))}),
        )?;
        result
    }

    pub(super) fn event(&self, event: &str, data: Value) -> Result<()> {
        self.write_event(event, data).context(JournalError)
    }

    fn write_event(&self, event: &str, data: Value) -> Result<()> {
        let mut row = json!({
            "time_ms": timestamp()?,
            "elapsed_ms": self.start.elapsed().as_millis(),
            "run": self.run,
            "event": event,
        });
        row["data"] = data;
        let mut state = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
        serde_json::to_writer(&mut state.bytes, &row)?;
        state.bytes.push(b'\n');
        if !is_buffered_event(event) || state.bytes.len() >= FLUSH_THRESHOLD {
            self.flush_locked(&mut state)?;
        }
        Ok(())
    }

    fn flush_locked(&self, state: &mut BufferState) -> Result<()> {
        if state.bytes.is_empty() {
            return Ok(());
        }
        self.lock.lock().context("Lock search diagnostics")?;
        let result = self.append(&state.bytes);
        self.lock.unlock().context("Unlock search diagnostics")?;
        result.context("Write local search diagnostics")?;
        state.bytes.clear();
        state.flushes += 1;
        Ok(())
    }

    fn append(&self, bytes: &[u8]) -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.file)?;
        if file.metadata()?.len() + bytes.len() as u64 > MAX_BYTES {
            drop(file);
            std::fs::rename(&self.file, self.file.with_extension("previous.jsonl"))?;
            file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.file)?;
        }
        file.write_all(bytes)
    }

    /// Runs `work` for `path`, skipping per-file journal I/O on warm cache hits
    /// while still recording and immediately flushing any per-file failure.
    /// Cold encodes log their own crash-boundary `"encoding"` event before ML work.
    pub(super) fn processing<T>(
        &self,
        path: &Path,
        work: impl FnOnce() -> Result<T>,
    ) -> Result<Result<T>> {
        let started = Instant::now();
        let result = work();
        if let Err(error) = &result {
            self.event(
                "file_error",
                json!({
                    "path": path.to_string_lossy(),
                    "ms": started.elapsed().as_millis(),
                    "error": format!("{error:#}"),
                }),
            )?;
        }
        Ok(result)
    }

    #[cfg(test)]
    fn flushes(&self) -> u64 {
        self.buffer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .flushes
    }
}

fn timestamp() -> Result<u128> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotating_keeps_the_previous_log_and_continues_in_a_fresh_file() {
        let tmp = tempfile::tempdir().unwrap();
        Journal::run(tmp.path(), "index", None, &false.into(), |log| {
            let file = path(tmp.path());
            OpenOptions::new()
                .write(true)
                .open(&file)?
                .set_len(MAX_BYTES)?;
            log.event("rotated", json!({}))?;
            assert_eq!(
                file.with_extension("previous.jsonl").metadata()?.len(),
                MAX_BYTES
            );
            assert!(std::fs::read_to_string(file)?.contains("rotated"));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_panicking_worker_leaves_its_operation_and_failure_in_the_journal() {
        let tmp = tempfile::tempdir().unwrap();
        let result = Journal::run(
            tmp.path(),
            "index",
            None,
            &false.into(),
            |log| -> Result<()> {
                log.event("encoding", json!({"path":"photo"}))?;
                panic!("interrupted inference");
            },
        );
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("interrupted inference")
        );
        let rows: Vec<Value> = std::fs::read_to_string(path(tmp.path()))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            rows.iter()
                .map(|r| r["event"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["started", "encoding", "failed"]
        );
        assert_eq!(rows[0]["run"], rows[2]["run"]);
    }

    #[test]
    fn warm_processing_performs_zero_per_file_journal_flushes_and_buffers_telemetry() {
        let tmp = tempfile::tempdir().unwrap();
        Journal::run(tmp.path(), "background_index", None, &false.into(), |log| {
            assert_eq!(log.flushes(), 1, "started flushes once");
            for i in 0..500 {
                let rel = format!("dir/file_{i}.md");
                let ok = log.processing(Path::new(&rel), || Ok(()))?;
                ok?;
            }
            assert_eq!(
                log.flushes(),
                1,
                "warm cache hits must perform zero per-file flushes"
            );
            for step in 0..10 {
                log.event("text_progress", json!({"step": step}))?;
            }
            assert_eq!(
                log.flushes(),
                1,
                "small telemetry events coalesce in memory until threshold or finish"
            );
            log.event("encoding", json!({"path": "photo"}))?;
            assert_eq!(log.flushes(), 2, "a crash from here on names the file");
            Ok(())
        })
        .unwrap();

        let rows: Vec<Value> = std::fs::read_to_string(path(tmp.path()))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows.len(), 13); // started + 10 text_progress + encoding + finished
        assert_eq!(rows[0]["event"], "started");
        assert_eq!(rows[12]["event"], "finished");
    }
}
