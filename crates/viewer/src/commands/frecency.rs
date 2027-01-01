use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui_kit::{App, AppContext as _, BorrowAppContext as _, Global};
use serde::{Deserialize, Serialize};

use crate::persist::update_file;

const HALF_LIFE_SECS: f64 = 7.0 * 24.0 * 3600.0;
const MAX_ENTRIES: usize = 256;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct FrecencyEntry {
    score: f64,
    last_used: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct FrecencyFile {
    entries: HashMap<String, FrecencyEntry>,
}

#[derive(Clone, Debug)]
pub(crate) struct FrecencyStore {
    path: PathBuf,
}

impl FrecencyFile {
    fn read(bytes: &[u8]) -> Self {
        serde_json::from_slice(bytes).unwrap_or_default()
    }

    fn record(&mut self, command_id: &str, now: u64) {
        let decayed = self
            .entries
            .get(command_id)
            .map_or(0.0, |e| decay(e.score, e.last_used, now));
        self.entries.insert(
            command_id.to_owned(),
            FrecencyEntry {
                score: (decayed + 10.0).min(100.0),
                last_used: now,
            },
        );
        if self.entries.len() > MAX_ENTRIES {
            prune_lowest(&mut self.entries, now);
        }
    }
}

impl FrecencyStore {
    #[must_use]
    pub(crate) const fn at(path: PathBuf) -> Self {
        Self { path }
    }

    #[must_use]
    fn load(&self) -> FrecencyFile {
        fs::read(&self.path).map_or_default(|bytes| FrecencyFile::read(&bytes))
    }

    fn record(&self, command_id: &str, now: u64) -> io::Result<()> {
        update_file(&self.path, |bytes| {
            let mut history = bytes.map_or_default(|bytes| FrecencyFile::read(&bytes));
            history.record(command_id, now);
            serde_json::to_vec(&history).map_err(io::Error::other)
        })
    }
}

#[derive(Debug, Default)]
pub(crate) struct FrecencyState {
    history: FrecencyFile,
    store: Option<FrecencyStore>,
}

impl Global for FrecencyState {}

impl FrecencyState {
    pub(crate) fn init(store: Option<FrecencyStore>, cx: &mut App) {
        let history = store.as_ref().map_or_default(FrecencyStore::load);
        cx.set_global(Self { history, store });
    }

    pub(crate) fn set_store(&mut self, store: Option<FrecencyStore>) {
        self.history = store.as_ref().map_or_default(FrecencyStore::load);
        self.store = store;
    }

    pub(crate) fn record_global(command_id: &str, cx: &mut App) {
        if !cx.has_global::<Self>() {
            return;
        }
        let now = now_secs();
        let store = cx.update_global::<Self, _>(|state, _| {
            state.history.record(command_id, now);
            state.store.clone()
        });
        if let Some(store) = store {
            let command_id = command_id.to_owned();
            cx.background_spawn(async move {
                let _saved = store.record(&command_id, now);
            })
            .detach();
        }
    }

    #[must_use]
    pub(crate) fn scores(&self) -> HashMap<String, f64> {
        let now = now_secs();
        self.history
            .entries
            .iter()
            .filter_map(|(k, v)| {
                let s = decay(v.score, v.last_used, now);
                (s > 0.05).then(|| (k.clone(), s))
            })
            .collect()
    }
}

fn decay(score: f64, last_used: u64, now: u64) -> f64 {
    let elapsed = now.saturating_sub(last_used);
    #[expect(
        clippy::cast_precision_loss,
        reason = "elapsed seconds for half-life decay"
    )]
    let exponent = -(elapsed as f64) / HALF_LIFE_SECS;
    score * (2.0_f64).powf(exponent)
}

fn prune_lowest(entries: &mut HashMap<String, FrecencyEntry>, now: u64) {
    let mut ranked: Vec<(String, f64)> = entries
        .iter()
        .map(|(k, v)| (k.clone(), decay(v.score, v.last_used, now)))
        .collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
    ranked.truncate(MAX_ENTRIES);
    let keep: std::collections::HashSet<String> = ranked.into_iter().map(|(k, _)| k).collect();
    entries.retain(|k, _| keep.contains(k));
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use gpui_kit::TestAppContext;

    use super::{FrecencyState, FrecencyStore, now_secs};

    #[gpui_kit::test]
    fn a_use_is_saved_off_the_ui_thread_beside_what_another_copy_saved(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let store = FrecencyStore::at(dir.path().join("command-frecency.json"));
        cx.update(|cx| {
            FrecencyState::init(Some(store.clone()), cx);
            let now = now_secs();
            let theirs = format!(r#"{{"entries":{{"theirs":{{"score":10,"last_used":{now}}}}}}}"#);
            std::fs::write(&store.path, theirs).unwrap();
            FrecencyState::record_global("ours", cx);
            assert!(cx.global::<FrecencyState>().scores().contains_key("ours"));
        });
        assert!(!store.load().entries.contains_key("ours"));
        cx.run_until_parked();
        let saved = store.load().entries;
        assert!(saved.contains_key("ours") && saved.contains_key("theirs"));
    }

    #[gpui_kit::test]
    fn frecency_records_and_accumulates_command_usage(cx: &mut TestAppContext) {
        cx.update(|cx| {
            FrecencyState::init(None, cx);
            FrecencyState::record_global("view.toggle_sidebar", cx);
            FrecencyState::record_global("view.toggle_sidebar", cx);
            FrecencyState::record_global("view.folder_atlas", cx);
            let scores = cx.global::<FrecencyState>().scores();
            assert!(scores["view.toggle_sidebar"] > scores["view.folder_atlas"]);
        });
    }
}
