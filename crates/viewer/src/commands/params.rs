use std::path::PathBuf;

use schemars::{JsonSchema, schema_for};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) fn json_schema_for<T: JsonSchema>() -> Value {
    serde_json::to_value(schema_for!(T)).unwrap_or_else(|_| serde_json::json!({ "type": "object" }))
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PathsParam {
    pub(crate) paths: Vec<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PathParam {
    pub(crate) path: PathBuf,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct OptionalPathParam {
    #[serde(default)]
    pub(crate) path: Option<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FilterQueryParam {
    pub(crate) query: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum KindArg {
    All,
    Images,
    Audio,
    Video,
    Text,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FilterKindParam {
    pub(crate) kind: KindArg,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SortKeyArg {
    Name,
    Type,
    Size,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SortDirectionArg {
    Ascending,
    Descending,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SortParam {
    pub(crate) key: SortKeyArg,
    #[serde(default)]
    pub(crate) direction: Option<SortDirectionArg>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FolderLayoutArg {
    Gallery,
    List,
    Storage,
    Atlas,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FolderLayoutParam {
    pub(crate) layout: FolderLayoutArg,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AppearanceArg {
    System,
    Light,
    Dark,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AppearanceParam {
    pub(crate) appearance: AppearanceArg,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TileSizeParam {
    pub(crate) pixels: f32,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TileCropArg {
    Fit,
    Fill,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TileCropParam {
    pub(crate) crop: TileCropArg,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SelectionPathsParam {
    pub(crate) paths: Vec<PathBuf>,
    #[serde(default = "default_true")]
    pub(crate) checked: bool,
    #[serde(default)]
    pub(crate) replace: bool,
}

const fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TransferParam {
    pub(crate) sources: Vec<PathBuf>,
    pub(crate) destination: PathBuf,
    #[serde(default)]
    pub(crate) overwrite_policy: Option<ConflictPolicyArg>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ConflictPolicyArg {
    Fail,
    Skip,
    KeepBoth,
    Replace,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RenameParam {
    pub(crate) path: PathBuf,
    pub(crate) new_name: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewFolderParam {
    pub(crate) parent: PathBuf,
    #[serde(default)]
    pub(crate) name: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UndoParam {
    #[serde(default)]
    pub(crate) undo_id: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SearchModeArg {
    Hybrid,
    Semantic,
    Exact,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SensitivityArg {
    Broad,
    Balanced,
    Strict,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SearchQueryParam {
    pub(crate) query: String,
    #[serde(default)]
    pub(crate) folders: Vec<PathBuf>,
    #[serde(default)]
    pub(crate) kind: Option<KindArg>,
    #[serde(default)]
    pub(crate) mode: Option<SearchModeArg>,
    #[serde(default)]
    pub(crate) sensitivity: Option<SensitivityArg>,
    #[serde(default)]
    pub(crate) limit: Option<usize>,
    #[serde(default)]
    pub(crate) open_in_stage: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FindSimilarParam {
    pub(crate) positive_paths: Vec<PathBuf>,
    #[serde(default)]
    pub(crate) negative_paths: Vec<PathBuf>,
    #[serde(default)]
    pub(crate) text: Option<String>,
    #[serde(default)]
    pub(crate) kind: Option<KindArg>,
    #[serde(default)]
    pub(crate) limit: Option<usize>,
    #[serde(default)]
    pub(crate) open_in_stage: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RelatedParam {
    #[serde(default)]
    pub(crate) path: Option<PathBuf>,
    #[serde(default)]
    pub(crate) limit: Option<usize>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct IdOrNameParam {
    pub(crate) id_or_name: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SaveSmartViewParam {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) query: String,
    #[serde(default)]
    pub(crate) positive_paths: Vec<PathBuf>,
    #[serde(default)]
    pub(crate) negative_paths: Vec<PathBuf>,
    #[serde(default)]
    pub(crate) kind: Option<KindArg>,
    #[serde(default)]
    pub(crate) scope: Option<PathBuf>,
    #[serde(default)]
    pub(crate) mode: Option<SearchModeArg>,
    #[serde(default)]
    pub(crate) sensitivity: Option<SensitivityArg>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompassAxesParam {
    pub(crate) x_neg: String,
    pub(crate) x_pos: String,
    #[serde(default)]
    pub(crate) y_neg: Option<String>,
    #[serde(default)]
    pub(crate) y_pos: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StorageTabArg {
    Charts,
    Extensions,
    TopFiles,
    Duplicates,
    Compare,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct StorageTabParam {
    pub(crate) tab: StorageTabArg,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StorageChartArg {
    Treemap,
    Pie,
    Bar,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct StorageChartParam {
    pub(crate) chart: StorageChartArg,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompareFoldersParam {
    pub(crate) folder_a: PathBuf,
    pub(crate) folder_b: PathBuf,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SeekParam {
    pub(crate) timestamp_ms: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FindTextParam {
    pub(crate) query: String,
    #[serde(default)]
    pub(crate) case_sensitive: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FolderPolicyParam {
    pub(crate) root: PathBuf,
    #[serde(default)]
    pub(crate) enabled: Option<bool>,
    #[serde(default)]
    pub(crate) images: Option<bool>,
    #[serde(default)]
    pub(crate) audio: Option<bool>,
    #[serde(default)]
    pub(crate) video: Option<bool>,
    #[serde(default)]
    pub(crate) text: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SubfolderPolicyParam {
    pub(crate) root: PathBuf,
    pub(crate) relative_path: String,
    pub(crate) excluded: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum IndexingResourcesArg {
    Low,
    Balanced,
    Max,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct IndexingResourcesParam {
    pub(crate) resources: IndexingResourcesArg,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RebindShortcutParam {
    pub(crate) command_id: String,
    pub(crate) keys: Option<String>,
    #[serde(default)]
    pub(crate) context: Option<String>,
    #[serde(default)]
    pub(crate) replace_conflicts: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResetShortcutParam {
    #[serde(default)]
    pub(crate) command_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PaneArg {
    Filter,
    Tree,
    Stage,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FocusPaneParam {
    pub(crate) pane: PaneArg,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PaletteModeArg {
    Commands,
    Files,
    Shortcuts,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct OpenPaletteParam {
    #[serde(default)]
    pub(crate) mode: Option<PaletteModeArg>,
    #[serde(default)]
    pub(crate) initial_query: Option<String>,
}
