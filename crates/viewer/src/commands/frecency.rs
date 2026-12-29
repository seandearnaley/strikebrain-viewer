use std::collections::HashMap;
use std::fs;
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui_kit::{App, BorrowAppContext as _, Global};
use serde::{Deserialize, Serialize};

use crate::persist::project_dirs;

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

impl FrecencyStore {
    #[must_use]
    pub(crate) fn in_data_dir() -> Option<Self> {
        Some(Self {
            path: project_dirs()?
                .data_local_dir()
                .join("command-frecency.json"),
        })
    }

    #[must_use]
    fn load(&self) -> HashMap<String, FrecencyEntry> {
        let Ok(bytes) = fs::read(&self.path) else {
            return HashMap::new();
        };
        serde_json::from_slice::<FrecencyFile>(&bytes).map_or_default(|f| f.entries)
    }

    fn save(&self, entries: &HashMap<String, FrecencyEntry>) -> io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let payload = FrecencyFile {
            entries: entries.clone(),
        };
        let bytes = serde_json::to_vec(&payload).map_err(io::Error::other)?;
        let tmp = self.path.with_extension("json.tmp");
        {
            let mut file = fs::File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        fs::rename(&tmp, &self.path)
    }
}

#[derive(Debug, Default)]
pub(crate) struct FrecencyState {
    entries: HashMap<String, FrecencyEntry>,
    store: Option<FrecencyStore>,
}

impl Global for FrecencyState {}

impl FrecencyState {
    pub(crate) fn init(store: Option<FrecencyStore>, cx: &mut App) {
        let entries = store
            .as_ref()
            .map_or_else(HashMap::new, FrecencyStore::load);
        cx.set_global(Self { entries, store });
    }

    pub(crate) fn set_store(&mut self, store: Option<FrecencyStore>) {
        self.entries = store
            .as_ref()
            .map_or_else(HashMap::new, FrecencyStore::load);
        self.store = store;
    }

    pub(crate) fn record_global(command_id: &str, cx: &mut App) {
        if !cx.has_global::<Self>() {
            return;
        }
        let now = now_secs();
        let save_args = cx
            .update_global::<Self, Option<(FrecencyStore, HashMap<String, FrecencyEntry>)>>(
                |state, _| {
                    let decayed = state
                        .entries
                        .get(command_id)
                        .map_or(0.0, |e| decay(e.score, e.last_used, now));
                    state.entries.insert(
                        command_id.to_owned(),
                        FrecencyEntry {
                            score: (decayed + 10.0).min(100.0),
                            last_used: now,
                        },
                    );
                    if state.entries.len() > MAX_ENTRIES {
                        prune_lowest(&mut state.entries, now);
                    }
                    state
                        .store
                        .as_ref()
                        .map(|store| (store.clone(), state.entries.clone()))
                },
            );
        if let Some((store, snapshot)) = save_args {
            let _saved = store.save(&snapshot);
        }
    }

    #[must_use]
    pub(crate) fn scores(&self) -> HashMap<String, f64> {
        let now = now_secs();
        self.entries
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

    use super::FrecencyState;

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
