//! Local hybrid search (filename + SQLite FTS5 + semantic embeddings).
//! Workers own inference and storage; GPUI receives bounded result lists.
mod diagnostics;
use diagnostics::Journal;
pub(crate) use diagnostics::path as diagnostics_path;
use serde_json::json;
mod encoder;
pub(crate) mod fts;
pub(crate) mod hybrid;
mod index;
mod inventory;
pub(crate) mod library;
mod results;
pub(crate) use hybrid::{HybridRequest, SearchScope};
use inventory::Inventory;
pub(crate) use results::{Hit, Order, Query};
mod pack;
pub(crate) use index::{StoredIndex, catalog, delete_index, index_path};
pub(crate) use pack::{
    ModelStatus, discard, installed, partial_bytes, remove_model, status as model_status, total,
};

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::Result;

#[derive(Clone, Debug, Default)]
pub(crate) struct Results {
    pub hits: Vec<Hit>,
    pub active_file: Option<String>,
    pub indexed: usize,
    pub total: usize,
    pub failed: usize,
    pub details: Vec<String>,
    pub complete: bool,
    pub semantic_pending: bool,
    pub query: Query,
}

#[derive(Debug)]
pub(crate) enum DownloadEvent {
    Status(String),
    Progress(u64),
}

#[derive(Clone, Debug)]
pub(crate) struct Entry {
    hit: Hit,
    vectors: Vec<f32>,
}

/// Downloads and verifies the pinned semantic model pack into `store`,
/// reporting byte progress and verification status.
pub(crate) fn install_model(
    store: &Path,
    cancel: &AtomicBool,
    mut emit: impl FnMut(DownloadEvent),
) -> Result<PathBuf> {
    Journal::run(store, "model_install", None, cancel, |log| {
        log.event("model_setup", json!({"download": true}))?;
        pack::install(store, cancel, |p| {
            emit(match p {
                pack::Progress::Download(bytes) => DownloadEvent::Progress(bytes),
                pack::Progress::Verify => DownloadEvent::Status("Verifying model…".into()),
            });
        })
    })
}

pub(crate) fn store(state: Option<&crate::StateStore>) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("STRIKEBRAIN_VIEWER_SEARCH_DIR") {
        return Some(path.into());
    }
    if let Some(state) = state {
        return Some(state.search_dir.clone());
    }
    Some(
        crate::persist::project_dirs()?
            .data_local_dir()
            .join("content-search"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "downloads the pinned real model into an explicit benchmark store"]
    fn install_benchmark_model() {
        let base =
            std::env::var_os("STRIKEBRAIN_VIEWER_SEARCH_DIR").expect("set an isolated model store");
        pack::install(Path::new(&base), &AtomicBool::new(false), |_| {}).unwrap();
    }
}
