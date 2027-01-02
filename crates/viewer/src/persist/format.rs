//! The state file's format: private serde types, so the rest of the app
//! sees only `Saved`.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use explorer::{Direction, KindFilter, SavedFolder, SavedSelection, Sort, SortKey};
use gpui_kit::{Bounds, Pixels, WindowBounds, point, px, size};
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};

use super::{Saved, SavedConcept, SavedSeed, SavedSmartView, SavedView, SavedWindow};
use crate::search::{
    ComputeMode, FolderIndexPolicy, IndexingResources, MediaIndexing, ModelProfile, SearchMode,
    SeedPolarity, Sensitivity, VisionDetail,
};
use crate::state::{StageView, WelcomeTips};
use crate::theme::Appearance;

const VERSION: u32 = 3;

fn enum_or_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        serde_json::Value::Null => Ok(T::default()),
        serde_json::Value::String(_) => Ok(serde_json::from_value(value).unwrap_or_default()),
        other => serde_json::from_value(other).map_err(serde::de::Error::custom),
    }
}

fn opt_enum_or_none<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::String(_) => Ok(serde_json::from_value(value).ok()),
        other => serde_json::from_value(other)
            .map(Some)
            .map_err(serde::de::Error::custom),
    }
}

fn checks_updates() -> bool {
    true
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if passes a reference to the field"
)]
const fn is_mcp_off(mode: &crate::McpAccessMode) -> bool {
    mode.is_off()
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct StateFile {
    version: u32,
    folders: Vec<FolderFile>,
    show_ignored: bool,
    current: Option<PathBuf>,
    #[serde(deserialize_with = "enum_or_default")]
    view: StageView,
    #[serde(deserialize_with = "enum_or_default")]
    folder_layout: crate::FolderLayout,
    #[serde(skip_serializing_if = "Option::is_none")]
    tile_size: Option<f32>,
    #[serde(deserialize_with = "enum_or_default")]
    tile_crop: crate::TileCrop,
    query: String,
    #[serde(deserialize_with = "enum_or_default")]
    kind: KindFile,
    sort: SortFile,
    first_visible_row: Option<PathBuf>,
    explorer_width: Option<f32>,
    explorer_hidden: bool,
    window: Option<WindowFile>,
    #[serde(default = "checks_updates")]
    check_updates: bool,
    #[serde(deserialize_with = "enum_or_default")]
    content_indexing: IndexingMode,
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "opt_enum_or_none"
    )]
    model_profile: Option<ModelProfile>,
    #[serde(deserialize_with = "enum_or_default")]
    compute_mode: ComputeMode,
    #[serde(deserialize_with = "enum_or_default")]
    indexing_resources: IndexingResources,
    #[serde(deserialize_with = "enum_or_default")]
    media_indexing: MediaIndexing,
    #[serde(deserialize_with = "enum_or_default")]
    vision_detail: VisionDetail,
    last_update_check: Option<u64>,
    #[serde(deserialize_with = "enum_or_default")]
    appearance: Appearance,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    smart_views: Vec<SmartViewFile>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    concepts: Vec<ConceptFile>,
    #[serde(deserialize_with = "enum_or_default")]
    welcome_tips: WelcomeTips,
    #[serde(
        deserialize_with = "enum_or_default",
        skip_serializing_if = "is_mcp_off"
    )]
    mcp_mode: crate::McpAccessMode,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct ConceptFile {
    id: String,
    name: String,
    positives: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    negatives: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    weights: Vec<f32>,
    bias: f32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    example_vectors: BTreeMap<PathBuf, Vec<f32>>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct SeedFile {
    path: PathBuf,
    #[serde(deserialize_with = "enum_or_default")]
    polarity: SeedPolarity,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct SmartViewFile {
    id: String,
    name: String,
    query: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    seeds: Vec<SeedFile>,
    #[serde(deserialize_with = "enum_or_default")]
    kind: KindFile,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<PathBuf>,
    #[serde(deserialize_with = "enum_or_default")]
    mode: SearchMode,
    #[serde(deserialize_with = "enum_or_default")]
    sensitivity: Sensitivity,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum IndexingMode {
    #[default]
    Automatic,
    OnDemand,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct FolderFile {
    root: PathBuf,
    expanded: Vec<String>,
    selected: SelectionFile,
    #[serde(default, skip_serializing_if = "FolderIndexPolicy::is_default")]
    index: FolderIndexPolicy,
}

#[derive(Deserialize)]
struct Versioned {
    version: u32,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct SelectionFile {
    folders: Vec<String>,
    files: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum KindFile {
    #[default]
    All,
    Images,
    Audio,
    Video,
    Text,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct SortFile {
    #[serde(deserialize_with = "enum_or_default")]
    key: KeyFile,
    #[serde(deserialize_with = "enum_or_default")]
    direction: DirectionFile,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum KeyFile {
    #[default]
    Name,
    Type,
    Size,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum DirectionFile {
    #[default]
    Ascending,
    Descending,
}

#[derive(Debug, Serialize, Deserialize)]
struct WindowFile {
    #[serde(deserialize_with = "enum_or_default")]
    state: WindowStateFile,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    display: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum WindowStateFile {
    #[default]
    Windowed,
    Maximized,
    Fullscreen,
}

/// Whether JSON can hold `path`. One it cannot would fail the whole save, so
/// it is left out.
fn utf8(path: &Path) -> bool {
    path.to_str().is_some()
}

pub(super) fn encode(saved: &Saved) -> io::Result<Vec<u8>> {
    let view = &saved.view;
    let file = StateFile {
        version: VERSION,
        folders: view
            .folders
            .iter()
            .filter(|folder| utf8(&folder.path))
            .map(|folder| {
                let index = saved
                    .folder_index_policies
                    .get(&folder.path)
                    .cloned()
                    .unwrap_or_default()
                    .sanitized();
                FolderFile {
                    root: folder.path.clone(),
                    expanded: folder.open.clone(),
                    selected: SelectionFile {
                        folders: folder.selection.folders.clone(),
                        files: folder.selection.files.clone(),
                    },
                    index,
                }
            })
            .collect(),
        show_ignored: view.show_ignored,
        current: view.current.clone().filter(|path| utf8(path)),
        view: match view.view {
            StageView::Search => StageView::File,
            shown => shown,
        },
        folder_layout: view.folder_layout,
        tile_size: view.tile_size.filter(|size| size.is_finite()),
        tile_crop: view.tile_crop,
        query: view.query.clone(),
        kind: kind_file(view.kind),
        sort: SortFile {
            key: match view.sort.key {
                SortKey::Name => KeyFile::Name,
                SortKey::Type => KeyFile::Type,
                SortKey::Size => KeyFile::Size,
            },
            direction: match view.sort.direction {
                Direction::Ascending => DirectionFile::Ascending,
                Direction::Descending => DirectionFile::Descending,
            },
        },
        first_visible_row: view.top_row.clone().filter(|path| utf8(path)),
        explorer_width: saved.explorer_width.filter(|width| width.is_finite()),
        explorer_hidden: saved.explorer_hidden,
        window: saved.window.as_ref().and_then(window_file),
        check_updates: saved.check_updates,
        content_indexing: if saved.indexing_paused {
            IndexingMode::OnDemand
        } else {
            IndexingMode::Automatic
        },
        model_profile: saved.model_profile,
        compute_mode: saved.compute_mode,
        indexing_resources: saved.indexing_resources,
        media_indexing: saved.media_indexing,
        vision_detail: saved.vision_detail,
        last_update_check: saved.last_update_check,
        appearance: saved.appearance,
        smart_views: encode_smart_views(&saved.smart_views),
        concepts: encode_concepts(&saved.concepts),
        welcome_tips: saved.welcome_tips,
        mcp_mode: saved.mcp_mode,
    };
    serde_json::to_vec_pretty(&file).map_err(io::Error::other)
}

fn encode_smart_views(views: &[SavedSmartView]) -> Vec<SmartViewFile> {
    views
        .iter()
        .map(|view| SmartViewFile {
            id: view.id.clone(),
            name: view.name.clone(),
            query: view.query.clone(),
            seeds: view
                .seeds
                .iter()
                .filter(|seed| seed.path.is_absolute() && utf8(&seed.path))
                .map(|seed| SeedFile {
                    path: seed.path.clone(),
                    polarity: seed.polarity,
                })
                .collect(),
            kind: kind_file(view.kind),
            scope: view.scope.clone().filter(|p| p.is_absolute() && utf8(p)),
            mode: view.mode,
            sensitivity: view.sensitivity,
        })
        .filter(|file| !file.query.trim().is_empty() || !file.seeds.is_empty())
        .collect()
}

fn encode_concepts(concepts: &[SavedConcept]) -> Vec<ConceptFile> {
    concepts
        .iter()
        .filter(|c| c.has_examples())
        .map(|c| {
            let positives: Vec<PathBuf> = c
                .positives
                .iter()
                .filter(|p| p.is_absolute() && utf8(p))
                .cloned()
                .collect();
            let negatives: Vec<PathBuf> = c
                .negatives
                .iter()
                .filter(|p| p.is_absolute() && utf8(p))
                .cloned()
                .collect();
            let example_vectors = c
                .example_vectors
                .iter()
                .filter(|(p, v)| {
                    p.is_absolute()
                        && utf8(p)
                        && (positives.contains(p) || negatives.contains(p))
                        && v.len() == crate::search::backend::WIDTH
                        && v.iter().all(|x| x.is_finite())
                })
                .map(|(p, v)| (p.clone(), v.clone()))
                .collect();
            ConceptFile {
                id: c.id.clone(),
                name: c.name.clone(),
                positives,
                negatives,
                weights: if c.weights.iter().all(|v| v.is_finite()) {
                    c.weights.clone()
                } else {
                    Vec::new()
                },
                bias: if c.bias.is_finite() { c.bias } else { 0.0 },
                example_vectors,
            }
        })
        .filter(|c| !c.positives.is_empty())
        .collect()
}

fn window_file(window: &SavedWindow) -> Option<WindowFile> {
    let (state, bounds) = match window.bounds {
        WindowBounds::Windowed(bounds) => (WindowStateFile::Windowed, bounds),
        WindowBounds::Maximized(bounds) => (WindowStateFile::Maximized, bounds),
        WindowBounds::Fullscreen(bounds) => (WindowStateFile::Fullscreen, bounds),
    };
    let numbers = [
        bounds.origin.x,
        bounds.origin.y,
        bounds.size.width,
        bounds.size.height,
    ]
    .map(Pixels::as_f32);
    numbers.iter().all(|n| n.is_finite()).then(|| WindowFile {
        state,
        x: numbers[0],
        y: numbers[1],
        width: numbers[2],
        height: numbers[3],
        display: window.display.clone(),
    })
}

/// The state in `bytes`, or `None` if they are not a state file of a
/// version this app reads. Values that cannot be used (a relative path, a
/// non-positive size) are dropped.
pub(super) fn decode(bytes: &[u8]) -> Option<Saved> {
    let Versioned { version } = serde_json::from_slice(bytes).ok()?;
    if version != VERSION {
        return None;
    }
    let file: StateFile = serde_json::from_slice(bytes).ok()?;
    let absolute = |path: Option<PathBuf>| path.filter(|path| path.is_absolute());
    let mut folder_index_policies = BTreeMap::new();
    let mut folders = Vec::new();
    for folder in file.folders {
        if !folder.root.is_absolute() {
            continue;
        }
        let policy = folder.index.sanitized();
        if !policy.is_default() {
            folder_index_policies.insert(folder.root.clone(), policy);
        }
        folders.push(SavedFolder {
            path: folder.root,
            open: folder.expanded,
            selection: SavedSelection {
                folders: folder.selected.folders,
                files: folder.selected.files,
            },
        });
    }
    let view = SavedView {
        folders,
        show_ignored: file.show_ignored,
        current: absolute(file.current),
        query: file.query,
        kind: kind_filter(file.kind),
        sort: Sort {
            key: match file.sort.key {
                KeyFile::Name => SortKey::Name,
                KeyFile::Type => SortKey::Type,
                KeyFile::Size => SortKey::Size,
            },
            direction: match file.sort.direction {
                DirectionFile::Ascending => Direction::Ascending,
                DirectionFile::Descending => Direction::Descending,
            },
        },
        top_row: absolute(file.first_visible_row),
        view: file.view,
        folder_layout: file.folder_layout,
        tile_size: file
            .tile_size
            .filter(|size| size.is_finite())
            .map(crate::state::clamp_tile_size),
        tile_crop: file.tile_crop,
    };
    Some(Saved {
        view,
        explorer_width: file
            .explorer_width
            .filter(|width| width.is_finite() && *width > 0.),
        explorer_hidden: file.explorer_hidden,
        window: file.window.and_then(saved_window),
        check_updates: file.check_updates,
        indexing_paused: matches!(file.content_indexing, IndexingMode::OnDemand),
        model_profile: file.model_profile,
        compute_mode: file.compute_mode,
        indexing_resources: file.indexing_resources,
        media_indexing: file.media_indexing,
        vision_detail: file.vision_detail,
        last_update_check: file.last_update_check,
        appearance: file.appearance,
        smart_views: decode_smart_views(file.smart_views),
        concepts: decode_concepts(file.concepts),
        folder_index_policies,
        welcome_tips: file.welcome_tips,
        mcp_mode: file.mcp_mode,
    })
}

fn decode_concepts(concepts: Vec<ConceptFile>) -> Vec<SavedConcept> {
    concepts
        .into_iter()
        .enumerate()
        .filter_map(|(ix, c)| {
            let positives: Vec<PathBuf> = c
                .positives
                .into_iter()
                .filter(|p| p.is_absolute())
                .collect();
            if positives.is_empty() {
                return None;
            }
            let negatives: Vec<PathBuf> = c
                .negatives
                .into_iter()
                .filter(|p| p.is_absolute())
                .collect();
            let id = if c.id.trim().is_empty() {
                format!("concept-{ix}")
            } else {
                c.id
            };
            let name = if c.name.trim().is_empty() {
                format!("Concept {}", ix + 1)
            } else {
                c.name
            };
            let valid_weights = c.weights.len() == crate::search::backend::WIDTH
                && c.weights.iter().all(|v| v.is_finite())
                && c.bias.is_finite();
            let example_vectors = c
                .example_vectors
                .into_iter()
                .filter(|(p, v)| {
                    p.is_absolute()
                        && (positives.contains(p) || negatives.contains(p))
                        && v.len() == crate::search::backend::WIDTH
                        && v.iter().all(|x| x.is_finite())
                })
                .collect();
            Some(SavedConcept {
                id,
                name,
                positives,
                negatives,
                weights: if valid_weights { c.weights } else { Vec::new() },
                bias: if valid_weights { c.bias } else { 0.0 },
                example_vectors,
            })
        })
        .collect()
}

fn decode_smart_views(views: Vec<SmartViewFile>) -> Vec<SavedSmartView> {
    views
        .into_iter()
        .enumerate()
        .filter_map(|(ix, sv)| {
            let seeds: Vec<SavedSeed> = sv
                .seeds
                .into_iter()
                .filter(|s| s.path.is_absolute())
                .map(|s| SavedSeed {
                    path: s.path,
                    polarity: s.polarity,
                })
                .collect();
            let query = sv.query.trim().to_owned();
            if query.is_empty() && seeds.is_empty() {
                return None;
            }
            let id = if sv.id.trim().is_empty() {
                format!("smart-view-{ix}")
            } else {
                sv.id
            };
            let name = if sv.name.trim().is_empty() {
                if query.is_empty() {
                    "Smart View".to_owned()
                } else {
                    query.clone()
                }
            } else {
                sv.name
            };
            Some(SavedSmartView {
                id,
                name,
                query,
                seeds,
                kind: kind_filter(sv.kind),
                scope: sv.scope.filter(|p| p.is_absolute()),
                mode: sv.mode,
                sensitivity: sv.sensitivity,
            })
        })
        .collect()
}

const fn kind_file(kind: KindFilter) -> KindFile {
    match kind {
        KindFilter::All => KindFile::All,
        KindFilter::Images => KindFile::Images,
        KindFilter::Audio => KindFile::Audio,
        KindFilter::Video => KindFile::Video,
        KindFilter::Text => KindFile::Text,
    }
}

const fn kind_filter(kind: KindFile) -> KindFilter {
    match kind {
        KindFile::All => KindFilter::All,
        KindFile::Images => KindFilter::Images,
        KindFile::Audio => KindFilter::Audio,
        KindFile::Video => KindFilter::Video,
        KindFile::Text => KindFilter::Text,
    }
}

fn saved_window(file: WindowFile) -> Option<SavedWindow> {
    let usable = [file.x, file.y].iter().all(|n| n.is_finite())
        && [file.width, file.height]
            .iter()
            .all(|n| n.is_finite() && *n > 0.);
    let bounds = Bounds::new(
        point(px(file.x), px(file.y)),
        size(px(file.width), px(file.height)),
    );
    usable.then_some(SavedWindow {
        bounds: match file.state {
            WindowStateFile::Windowed => WindowBounds::Windowed(bounds),
            WindowStateFile::Maximized => WindowBounds::Maximized(bounds),
            WindowStateFile::Fullscreen => WindowBounds::Fullscreen(bounds),
        },
        display: file.display,
    })
}
