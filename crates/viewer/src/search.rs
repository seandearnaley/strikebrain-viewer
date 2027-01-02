//! Local hybrid search (filename + SQLite FTS5 + semantic embeddings).
//! Workers own inference and storage; GPUI receives bounded result lists.
mod actor;
#[cfg(test)]
pub(crate) use actor::{pretend_loaded, unloads};
pub(crate) mod atlas;
pub(crate) mod backend;
pub(crate) mod cli;
pub(crate) mod concepts;
mod diagnostics;
pub(crate) mod diff;
use diagnostics::Journal;
pub(crate) use diagnostics::path as diagnostics_path;
use serde_json::json;
mod encoder;
pub(crate) mod filer;
pub(crate) mod fts;
pub(crate) mod geodesic;
pub(crate) mod graph;
pub(crate) mod hybrid;
mod index;
mod inventory;
pub(crate) mod issues;
pub(crate) mod library;
mod pack;
#[cfg(test)]
mod parity_bench;
mod policy;
mod results;
pub(crate) mod slab;
pub(crate) mod slab_cache;
pub(crate) mod throttle;

pub use cli::{CLI_SEARCH_SUBCOMMAND, run_cli_search};
pub(crate) use hybrid::{HybridRequest, SearchScope};
pub(crate) use index::{
    StoredIndex, cached_counts_by_kind, catalog, clear_folder_failures, delete_index, index_path,
    read_all_issues, score_file_heatmap,
};
use inventory::Inventory;
pub(crate) use inventory::estimate_source_counts;
pub(crate) use library::{BatchTiming, IndexPhase, PriorityFocus};
pub use pack::{
    ComputeMode, IndexingResources, MediaIndexing, ModelProfile, SearchSettings, VisionDetail,
};
pub(crate) use pack::{
    ModelStatus, core_total_for as core_total, discard_for as discard,
    discard_media_for as discard_media, installed_for as installed,
    media_installed_for as media_installed, media_partial_bytes_for as media_partial_bytes,
    media_status_for as media_status, media_total_for as media_total,
    partial_bytes_for as partial_bytes, resolve_profile, status_for as model_status,
    total_for as total, verify_media_for as verify_media, verify_model_for as verify_model,
};
pub use policy::FolderIndexPolicy;
pub(crate) use results::{
    Hit, KindCounts, MediaKind, ModifiedFilter, Order, Query, ResultLimit, SearchOptions,
    SeedTarget, SeedTerm, SegmentSpan, SemanticHeatmap, SizeFilter, Snippet,
};
pub use results::{SearchMode, SeedPolarity, Sensitivity};

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;

/// Unloads any resident shared encoders for `store` and removes the local model
/// weights for `profile`.
pub(crate) fn remove_model(store: &Path, profile: ModelProfile) -> Result<()> {
    actor::unload_store(store, None);
    pack::remove_model_for(store, profile)
}

/// Unloads any resident shared encoders for `store` and removes the multimodal
/// projector (`mmproj`) paired with `profile`.
pub(crate) fn remove_media(store: &Path, profile: ModelProfile) -> Result<()> {
    actor::unload_store(store, None);
    pack::remove_media_for(store, profile)
}

/// Unloads any resident shared encoders for `store` but the one for `settings`,
/// to which the app has switched.
pub(crate) fn unload_replaced(store: &Path, settings: SearchSettings) {
    actor::unload_store(store, Some(settings));
}

/// Unloads every resident `llama-server` worker across all stores (called on quit).
pub(crate) fn unload_all() {
    actor::unload_all();
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Results {
    pub hits: Vec<Hit>,
    pub capped: bool,
    pub unscanned_images: usize,
    pub active_file: Option<String>,
    pub indexed: usize,
    pub ignored: usize,
    pub excluded: usize,
    pub total: usize,
    pub remaining_by_kind: KindCounts,
    pub total_by_kind: KindCounts,
    pub failed: usize,
    pub errors: usize,
    pub warnings: usize,
    pub details: Vec<String>,
    pub complete: bool,
    pub semantic_pending: bool,
    pub query: Query,
    /// Active normalized semantic query vector (`WIDTH` dims) that produced these
    /// results, carried forward to paint sub-file relevance sparklines (`STR-64`).
    pub query_vector: Option<std::sync::Arc<[f32]>>,
}

impl Results {
    pub(crate) const fn done(&self) -> usize {
        self.indexed + self.ignored + self.failed
    }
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
/// `store` (and its paired media projector when `include_media` is set),
/// reporting combined byte progress and verification status.
pub(crate) fn install_model(
    store: &Path,
    profile: ModelProfile,
    include_media: bool,
    cancel: &AtomicBool,
    mut emit: impl FnMut(DownloadEvent),
) -> Result<PathBuf> {
    unloading_encoders_after(store, "model_install", cancel, |log| {
        log.event(
            "model_setup",
            json!({"download": true, "profile": profile.id(), "include_media": include_media}),
        )?;
        pack::install_for(store, profile, include_media, cancel, |p| {
            emit(match p {
                pack::Progress::Download(bytes) => DownloadEvent::Progress(bytes),
                pack::Progress::Verify => DownloadEvent::Status("Verifying model…".into()),
            });
        })
    })
}

pub(crate) fn repair_model(
    store: &Path,
    profile: ModelProfile,
    include_media: bool,
    cancel: &AtomicBool,
    mut emit: impl FnMut(DownloadEvent),
) -> Result<PathBuf> {
    letting_encoders_go(store, cancel)?;
    unloading_encoders_after(store, "model_repair", cancel, |log| {
        log.event(
            "model_setup",
            json!({"repair": true, "profile": profile.id(), "include_media": include_media}),
        )?;
        pack::repair_for(store, profile, include_media, cancel, |p| {
            emit(match p {
                pack::Progress::Download(bytes) => DownloadEvent::Progress(bytes),
                pack::Progress::Verify => DownloadEvent::Status("Verifying model…".into()),
            });
        })
    })
}

pub(crate) fn repair_media(
    store: &Path,
    profile: ModelProfile,
    cancel: &AtomicBool,
    mut emit: impl FnMut(DownloadEvent),
) -> Result<PathBuf> {
    letting_encoders_go(store, cancel)?;
    unloading_encoders_after(store, "media_model_repair", cancel, |log| {
        log.event(
            "media_model_setup",
            json!({"repair": true, "profile": profile.id()}),
        )?;
        pack::repair_media(store, profile, cancel, |p| {
            emit(match p {
                pack::Progress::Download(bytes) => DownloadEvent::Progress(bytes),
                pack::Progress::Verify => DownloadEvent::Status("Verifying media encoder…".into()),
            });
        })
    })
}

/// Downloads and verifies the multimodal projector (`mmproj`) paired with
/// `profile` into `store`, reporting byte progress and verification status.
pub(crate) fn install_media(
    store: &Path,
    profile: ModelProfile,
    cancel: &AtomicBool,
    mut emit: impl FnMut(DownloadEvent),
) -> Result<PathBuf> {
    unloading_encoders_after(store, "media_model_install", cancel, |log| {
        log.event(
            "media_model_setup",
            json!({"download": true, "profile": profile.id()}),
        )?;
        pack::install_media(store, profile, cancel, |p| {
            emit(match p {
                pack::Progress::Download(bytes) => DownloadEvent::Progress(bytes),
                pack::Progress::Verify => DownloadEvent::Status("Verifying media encoder…".into()),
            });
        })
    })
}

fn letting_encoders_go(store: &Path, cancel: &AtomicBool) -> Result<()> {
    anyhow::ensure!(!cancel.load(Ordering::Relaxed), "Paused");
    actor::unload_store(store, None);
    Ok(())
}

/// Installs, then lets go of any encoder started before or meanwhile: it knows
/// only what was installed when it started. Until then indexing goes on with
/// the files it has, which `publish_target` alone replaces.
fn unloading_encoders_after(
    store: &Path,
    task: &str,
    cancel: &AtomicBool,
    install: impl FnOnce(&Journal) -> Result<PathBuf>,
) -> Result<PathBuf> {
    let installed = Journal::run(store, task, None, cancel, install)?;
    actor::unload_store(store, None);
    Ok(installed)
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
    let policy = index::CheckPolicy::default();
    for (path, vecs, spans) in entries {
        let kind = MediaKind::from_path(path);
        db.checkpoint(path, kind, policy, |_| {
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
pub(crate) fn seed_failure_for_test(store: &Path, root: &Path, path: &Path) -> Result<()> {
    index::Index::open(store, resolve_profile(Some(store), None), root)?.record_failure(
        path,
        MediaKind::from_path(path),
        "Identify image format: unknown",
        None,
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
        pack::install_for(
            Path::new(&base),
            ModelProfile::BalancedQ8,
            true,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
    }
}
