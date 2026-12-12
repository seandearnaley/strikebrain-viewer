//! Local hybrid search (filename + SQLite FTS5 + semantic embeddings).
//! Workers own inference and storage; GPUI receives bounded result lists.
mod actor;
pub(crate) mod audio_features;
pub(crate) mod backend;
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
mod pack;
#[cfg(test)]
mod parity_bench;
mod results;

pub(crate) use hybrid::{HybridRequest, SearchScope};
pub(crate) use index::{StoredIndex, catalog, delete_index, index_path};
use inventory::Inventory;
pub use pack::ModelProfile;
pub(crate) use pack::{
    ModelStatus, audio_installed, audio_partial_bytes, audio_status, audio_total, discard_audio,
    discard_for as discard, installed_for as installed, partial_bytes_for as partial_bytes,
    resolve_profile, status_for as model_status, total_for as total,
};
pub(crate) use results::{Hit, MediaKind, Order, Query, SegmentSpan, Snippet};

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::Result;

/// Unloads any resident shared encoders for `store` and removes the local model
/// weights for `profile`.
pub(crate) fn remove_model(store: &Path, profile: ModelProfile) -> Result<()> {
    actor::unload_store(store);
    pack::remove_model_for(store, profile)
}

/// Unloads any resident shared encoders for `store` and removes the optional
/// Compact (Q8) audio encoder module.
pub(crate) fn remove_audio(store: &Path) -> Result<()> {
    actor::unload_store(store);
    pack::remove_audio(store)
}

/// Unloads any resident shared encoders for `store` (used when switching profiles).
pub(crate) fn unload_store(store: &Path) {
    actor::unload_store(store);
}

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
    vectors: Vec<half::f16>,
    spans: Vec<SegmentSpan>,
}

/// Downloads and verifies the pinned semantic model pack for `profile` into
/// `store`, reporting byte progress and verification status.
pub(crate) fn install_model(
    store: &Path,
    profile: ModelProfile,
    cancel: &AtomicBool,
    mut emit: impl FnMut(DownloadEvent),
) -> Result<PathBuf> {
    actor::unload_store(store);
    Journal::run(store, "model_install", None, cancel, |log| {
        log.event(
            "model_setup",
            json!({"download": true, "profile": profile.id()}),
        )?;
        pack::install_for(store, profile, cancel, |p| {
            emit(match p {
                pack::Progress::Download(bytes) => DownloadEvent::Progress(bytes),
                pack::Progress::Verify => DownloadEvent::Status("Verifying model…".into()),
            });
        })
    })
}

/// Downloads and verifies the optional Compact (Q8) audio encoder module into
/// `store`, reporting byte progress and verification status.
pub(crate) fn install_audio(
    store: &Path,
    cancel: &AtomicBool,
    mut emit: impl FnMut(DownloadEvent),
) -> Result<PathBuf> {
    actor::unload_store(store);
    Journal::run(store, "audio_model_install", None, cancel, |log| {
        log.event("audio_model_setup", json!({"download": true}))?;
        pack::install_audio(store, cancel, |p| {
            emit(match p {
                pack::Progress::Download(bytes) => DownloadEvent::Progress(bytes),
                pack::Progress::Verify => DownloadEvent::Status("Verifying audio encoder…".into()),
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
pub(crate) fn seed_fts_for_test(store: &Path, root: &Path, entries: &[(&str, &str)]) -> Result<()> {
    let profile = resolve_profile(Some(store), None);
    let mut db = index::Index::open(store, profile, root)?;
    for (key, body) in entries {
        db.upsert_text_for_test(key, i64::try_from(body.len())?, 1, body)?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn seed_vectors_for_test(
    store: &Path,
    root: &Path,
    entries: &[(&Path, Vec<f32>, Vec<SegmentSpan>)],
) -> Result<()> {
    let profile = resolve_profile(Some(store), None);
    let mut db = index::Index::open(store, profile, root)?;
    for (path, vecs, spans) in entries {
        let kind = MediaKind::from_path(path);
        db.checkpoint(path, kind, false, false, |_| {
            Ok(encoder::EncodedFile {
                vectors: vecs.clone(),
                text: None,
                spans: spans.clone(),
                soundtrack: encoder::Soundtrack::Pending,
            })
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "downloads the pinned real model into an explicit benchmark store"]
    fn install_benchmark_model() {
        let base =
            std::env::var_os("STRIKEBRAIN_VIEWER_SEARCH_DIR").expect("set an isolated model store");
        pack::install_for(
            Path::new(&base),
            ModelProfile::CompactQ8,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
    }
}
