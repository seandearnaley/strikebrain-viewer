//! A bounded local journal shared by indexing, model setup and retrieval workers.
//! Append before expensive operations so a terminated process leaves its last operation on disk.
use anyhow::{Context as _, Result};
use serde_json::{Value, json};
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const MAX_BYTES: u64 = 4 * 1024 * 1024;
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

pub(super) struct Journal {
    file: PathBuf,
    lock: File,
    run: String,
    start: Instant,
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
        let mut row = json!({"time_ms": timestamp()?, "elapsed_ms":self.start.elapsed().as_millis(), "run":self.run, "event":event});
        row["data"] = data;
        let mut bytes = serde_json::to_vec(&row)?;
        bytes.push(b'\n');
        self.lock.lock().context("Lock search diagnostics")?;
        let result = self.append(&bytes);
        self.lock.unlock().context("Unlock search diagnostics")?;
        result.context("Write local search diagnostics")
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

    pub(super) fn processing<T>(
        &self,
        path: &Path,
        work: impl FnOnce() -> Result<T>,
    ) -> Result<Result<T>> {
        self.event("checking_file", json!({"path":path.to_string_lossy()}))?;
        let started = Instant::now();
        let result = work();
        self.event(if result.is_ok() { "checked_file" } else { "file_error" }, json!({"path":path.to_string_lossy(),"ms":started.elapsed().as_millis(),"error":result.as_ref().err().map(|e|format!("{e:#}"))}))?;
        Ok(result)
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
}
