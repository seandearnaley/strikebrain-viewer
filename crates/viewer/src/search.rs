//! On-demand local content search. The worker owns inference and storage.
//! GPUI receives bounded result lists and never opens source media here.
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
use results::Ranking;
pub(crate) use results::{Hit, Order, Query};
mod pack;
pub(crate) use index::{StoredIndex, catalog, delete_index, index_path};
pub(crate) use pack::{
    ModelStatus, discard, installed, partial_bytes, remove_model, status as model_status, total,
};

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
#[cfg(test)]
use explorer::KindFilter;
use explorer::{ScanOptions, scan};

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
    pub unavailable: Option<String>,
}

#[derive(Debug)]
pub(crate) enum Event {
    Status(String),
    Download(u64),
    Results(Results),
}

#[derive(Debug)]
pub(crate) struct Entry {
    hit: Hit,
    vectors: Vec<f32>,
}

pub(crate) struct Request {
    pub store: PathBuf,
    pub folder: Option<PathBuf>,
    pub owner: Option<PathBuf>,
    pub query: Query,
    pub show_ignored: bool,
    pub download: bool,
}

fn model_dir(
    request: &Request,
    cancel: &AtomicBool,
    emit: &mut impl FnMut(Event),
) -> Result<PathBuf> {
    if request.download {
        pack::install(&request.store, cancel, |p| {
            emit(match p {
                pack::Progress::Download(bytes) => Event::Download(bytes),
                pack::Progress::Verify => Event::Status("Verifying model…".into()),
            });
        })
    } else {
        ensure!(
            installed(&request.store),
            "Search model is missing. Open Content Search to download it."
        );
        Ok(request.store.join(pack::REVISION))
    }
}

pub(crate) fn run(
    request: Request,
    cancel: &AtomicBool,
    queries: &Receiver<Query>,
    mut emit: impl FnMut(Event),
) -> Result<()> {
    let store = request.store.clone();
    let folder = request.folder.clone();
    Journal::run(&store, "content_search", folder.as_deref(), cancel, |log| {
        run_logged(request, cancel, queries, &mut emit, log)
    })
}

fn run_logged(
    request: Request,
    cancel: &AtomicBool,
    queries: &Receiver<Query>,
    mut emit: impl FnMut(Event),
    log: &Journal,
) -> Result<()> {
    log.event("model_setup", json!({"download":request.download}))?;
    let dir = model_dir(&request, cancel, &mut emit)?;
    let Some(folder) = request.folder else {
        return Ok(());
    };
    emit(Event::Status("Preparing search…".into()));
    let _lease = pack::lease(&request.store)?;
    log.event("loading_model", json!({}))?;
    let mut encoder = encoder::Encoder::load(&dir)?;
    let mut ranking = Ranking::new(request.query, &mut encoder)?;
    emit(Event::Status("Finding files…".into()));
    let owner = request.owner.as_deref().unwrap_or(&folder);
    let existed = index_path(&request.store, owner).is_file();
    let mut index = Some(index::Index::open(&request.store, owner)?);
    let mut entries = Vec::new();
    let (tree, mut inventory, mut unavailable) = listing(
        &folder,
        &request.store,
        request.show_ignored,
        existed,
        cancel,
        log,
    )?;
    let mut publish_now = true;
    let mut last = Instant::now();
    loop {
        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
        if let Some(query) = queries.try_iter().last()
            && query != ranking.query
        {
            ranking.update(query, &mut encoder, &entries)?;
            publish_now = true;
        }
        if let Some(tree) = &tree
            && let Some((id, picture)) = inventory.next(ranking.query.kind)
        {
            let db = index.as_mut().expect("pending files have an open index");
            let path = tree.abs_path(id);
            let relative = path.strip_prefix(&folder)?;
            let outcome = log.processing(relative, || {
                db.checkpoint(&path, picture, true, |file| {
                    encoder.file(file, picture, cancel, relative, log, |done, total| {
                        if total == 0 || last.elapsed() >= Duration::from_millis(100) {
                            let mut r =
                                inventory.processing(&ranking.query, tree.name(id), done, total);
                            r.hits = ranking.hits(&entries);
                            emit(Event::Results(r));
                            last = Instant::now();
                        }
                    })
                })
                .map(|entry| entry.expect("manual searches request cached vectors"))
            })?;
            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
            if let Some(entry) = inventory.record_file(picture, outcome, || tree.path(id))? {
                ranking.add(entries.len(), &entry);
                entries.push(entry);
            }
            if publish_now || last.elapsed() >= Duration::from_millis(100) {
                let mut result = inventory.results(&ranking.query);
                // Confirm availability and reconcile the index before announcing completion.
                result.complete = false;
                result.hits = ranking.hits(&entries);
                emit(Event::Results(result));
                publish_now = false;
                last = Instant::now();
            }
            continue;
        }
        if let Some(db) = &mut index {
            if unavailable.is_none() {
                unavailable = std::fs::read_dir(&folder).err().map(|e| e.to_string());
            }
            if unavailable.is_some() {
                entries = index::library_entries(&request.store, owner, &folder)?;
                inventory = Inventory::from_cached(&entries);
                ranking.rebuild(&entries);
                index = None;
            } else if db.finish_scope(&folder, ranking.query.kind, &inventory)? {
                index = None;
            }
        }
        let mut result = inventory.results(&ranking.query);
        result.unavailable.clone_from(&unavailable);
        result.hits = ranking.hits(&entries);
        emit(Event::Results(result));
        let Ok(query) = queries.recv() else {
            break;
        };
        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
        let query = queries.try_iter().last().unwrap_or(query);
        if query != ranking.query {
            ranking.update(query, &mut encoder, &entries)?;
        }
        publish_now = true;
    }
    Ok(())
}

fn listing(
    folder: &std::path::Path,
    store: &std::path::Path,
    show_ignored: bool,
    existed: bool,
    cancel: &AtomicBool,
    log: &Journal,
) -> Result<(Option<explorer::Tree>, Inventory, Option<String>)> {
    let mut unavailable = None;
    log.event("listing", json!({}))?;
    let tree = match scan(folder, ScanOptions { show_ignored }, cancel) {
        Ok(tree) => Some(tree),
        Err(explorer::ScanError::Root(error)) if existed => {
            unavailable = Some(error.to_string());
            None
        }
        Err(error) => return Err(error.into()),
    };
    let inventory = match &tree {
        Some(tree) => Inventory::for_source(tree, explorer::NodeId::ROOT, store, log, cancel)?,
        None => Inventory::default(),
    };
    Ok((tree, inventory, unavailable))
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

    /// Measures a real source through the same worker that serves the explorer.
    #[test]
    #[ignore = "requires an explicit local model store and a mounted benchmark folder"]
    fn time_scoped_index() {
        let folder = std::env::var_os("EXPLORER_SCAN_ROOT").unwrap();
        let store = std::env::var_os("STRIKEBRAIN_VIEWER_SEARCH_DIR").unwrap();
        let kind = match std::env::var("STRIKEBRAIN_BENCH_KIND").unwrap().as_str() {
            "images" => KindFilter::Images,
            "text" => KindFilter::Text,
            "all" => KindFilter::All,
            _ => panic!("choose all, images or text"),
        };
        let request = Request {
            folder: Some(folder.into()),
            owner: None,
            store: store.into(),
            query: Query {
                text: "album artwork".into(),
                kind,
            },
            show_ignored: false,
            download: false,
        };
        let (sender, rx) = std::sync::mpsc::channel();
        drop(sender);
        let start = Instant::now();
        let mut summary = None;
        run(request, &AtomicBool::new(false), &rx, |event| {
            if let Event::Results(r) = event
                && r.complete
            {
                summary = Some((r.indexed, r.failed, start.elapsed().as_secs_f64()));
            }
        })
        .unwrap();
        let (indexed, skipped, seconds) = summary.unwrap();
        let out = serde_json::json!({"indexed":indexed,"skipped":skipped,"seconds":seconds});
        std::fs::write(
            std::env::var_os("STRIKEBRAIN_BENCH_RESULT").unwrap(),
            out.to_string(),
        )
        .unwrap();
    }

    #[test]
    #[ignore = "downloads the pinned real model into an explicit benchmark store"]
    fn install_benchmark_model() {
        let base =
            std::env::var_os("STRIKEBRAIN_VIEWER_SEARCH_DIR").expect("set an isolated model store");
        pack::install(std::path::Path::new(&base), &AtomicBool::new(false), |_| {}).unwrap();
    }
}
