use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;

use anyhow::Result;
use explorer::{Kind, KindFilter, NodeId, ScanOptions, compare_names, is_binary_extension};
use serde::Serialize;

use super::backend::encode_query_read_only;
use super::backend::llama::sweep_killed_searches;
use super::fts::{self, FtsHit};
use super::hybrid::{
    EXACT_BASENAME_BONUS, FilenameHit, RRF_K, W_FILENAME, W_FTS, W_SEMANTIC, score_filename,
    token_mask,
};
use super::index::{self, ScopeIndexInventory};
use super::issues::is_bundle_dir_name;
use super::pack::{ComputeMode, IndexingResources, ModelProfile, SearchSettings, VisionDetail};
use super::policy::FolderIndexPolicy;
use super::results::{Hit, MatchProvenance, MediaKind, SearchMode, Sensitivity};
use super::slab::VectorSlab;
use crate::persist::{Saved, StateStore, resolve};

pub const CLI_SEARCH_SUBCOMMAND: &str = "search";

const DEFAULT_CLI_LIMIT: usize = 20;
const MAX_CLI_LIMIT: usize = 200;
const SCHEMA_VERSION: u32 = 1;

const SEARCH_USAGE: &str = "\
Usage: strikebrain-viewer search [OPTIONS] <QUERY>...

Read-only local search over folders already indexed in Strikebrain Viewer.
Writes structured JSON to stdout. Never modifies files, state, or indexes.

Options:
  --folder <PATH>          Restrict search to a folder (repeatable; defaults to open folders)
  --kind <KIND>            Filter by kind: all, image, audio, video, text (default: all)
  --mode <MODE>            Match mode: hybrid, semantic, exact (default: hybrid)
  --sensitivity <LEVEL>    Semantic threshold: broad, balanced, strict (default: balanced)
  --limit <N>              Maximum results to return, 1..=200 (default: 20)
  -h, --help               Print this help and exit

Exit codes:
  0  The search ran, even if it found nothing
  1  The search could not run; the error is on stderr
  2  No folder searched is indexed, or --mode semantic could not use the model";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CliSearchArgs {
    pub folders: Vec<PathBuf>,
    pub kind: KindFilter,
    pub mode: SearchMode,
    pub sensitivity: Sensitivity,
    pub limit: usize,
    pub query: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CliCommand {
    Help,
    Search(CliSearchArgs),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FolderStatus {
    Indexed,
    Stale,
    Incomplete,
    NotIndexed,
    Missing,
    NotADirectory,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct CliFolderReport {
    pub path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_root: Option<PathBuf>,
    pub status: FolderStatus,
    pub indexed_files: usize,
    pub new_files: usize,
    pub modified_files: usize,
    pub missing_files: usize,
    pub failed_files: usize,
    pub unreadable_entries: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct CliResultHit {
    pub path: PathBuf,
    pub kind: &'static str,
    pub score: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub similarity_pct: Option<u8>,
    pub matched_by: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_ms: Option<u64>,
    pub stale: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct CliSearchOutput {
    pub schema_version: u32,
    pub query: String,
    pub mode: &'static str,
    pub kind: &'static str,
    pub profile: &'static str,
    pub semantic_used: bool,
    pub up_to_date: bool,
    pub warnings: Vec<String>,
    pub folders: Vec<CliFolderReport>,
    pub results: Vec<CliResultHit>,
}

struct InspectedScope {
    root: PathBuf,
    scope: PathBuf,
    db: index::ReadOnlyDb,
    inventory: ScopeIndexInventory,
    stale_paths: HashSet<PathBuf>,
    missing_paths: HashSet<PathBuf>,
    report: CliFolderReport,
}

struct SearchSignals {
    filenames: Vec<FilenameHit>,
    fts_hits: Vec<FtsHit>,
    semantic: Vec<(f32, Hit)>,
}

struct FusionContext<'a> {
    mode: SearchMode,
    limit: usize,
    stale_paths: &'a HashSet<PathBuf>,
}

struct SearchRuntime<'a> {
    store: Option<&'a Path>,
    profile: ModelProfile,
    compute: ComputeMode,
    resources: IndexingResources,
    vision_detail: VisionDetail,
    show_ignored: bool,
    check_policy: index::CheckPolicy,
    policies: &'a BTreeMap<PathBuf, FolderIndexPolicy>,
}

#[expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "CLI search subcommand answers with JSON/help on stdout and usage errors on stderr"
)]
pub fn run_cli_search(args: &[OsString]) -> ExitCode {
    let parsed = match parse_args(args) {
        Ok(CliCommand::Help) => {
            println!("{SEARCH_USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(CliCommand::Search(parsed)) => parsed,
        Err(message) => {
            eprintln!("error: {message}");
            return ExitCode::from(1);
        }
    };
    sweep_killed_searches();
    let state_store = StateStore::in_config_dir();
    let saved = state_store.as_ref().and_then(StateStore::load);
    let store = super::store(state_store.as_ref());
    let (output, code) = execute_cli_search(
        &parsed,
        store.as_deref(),
        saved.as_ref(),
        encode_query_read_only,
    );
    match serde_json::to_string_pretty(&output) {
        Ok(json) => {
            println!("{json}");
            code
        }
        Err(err) => {
            eprintln!("error: failed to serialize search output: {err}");
            ExitCode::from(1)
        }
    }
}

fn parse_args(args: &[OsString]) -> Result<CliCommand, String> {
    let mut folders = Vec::new();
    let mut kind = KindFilter::All;
    let mut mode = SearchMode::Hybrid;
    let mut sensitivity = Sensitivity::Balanced;
    let mut limit = DEFAULT_CLI_LIMIT;
    let mut query_parts: Vec<String> = Vec::new();
    let mut positional_only = false;
    let mut ix = 0;

    while ix < args.len() {
        let arg = &args[ix];
        if positional_only {
            query_parts.push(arg.to_string_lossy().into_owned());
            ix += 1;
            continue;
        }
        let Some(text) = arg.to_str() else {
            query_parts.push(arg.to_string_lossy().into_owned());
            ix += 1;
            continue;
        };
        if text == "--" {
            positional_only = true;
            ix += 1;
            continue;
        }
        if text == "-h" || text == "--help" {
            return Ok(CliCommand::Help);
        }
        if let Some(value) = text.strip_prefix("--folder=") {
            folders.push(PathBuf::from(value));
            ix += 1;
        } else if text == "--folder" {
            let next = args
                .get(ix + 1)
                .ok_or_else(|| "missing path after --folder".to_owned())?;
            folders.push(PathBuf::from(next));
            ix += 2;
        } else if let Some(value) = take_flag_value(text, args, &mut ix, "--kind")? {
            kind = parse_kind(&value)?;
        } else if let Some(value) = take_flag_value(text, args, &mut ix, "--mode")? {
            mode = parse_mode(&value)?;
        } else if let Some(value) = take_flag_value(text, args, &mut ix, "--sensitivity")? {
            sensitivity = parse_sensitivity(&value)?;
        } else if let Some(value) = take_flag_value(text, args, &mut ix, "--limit")? {
            limit = parse_limit(&value)?;
        } else if text.starts_with('-') {
            return Err(format!(
                "unknown option '{text}' (use -- before a query starting with '-')"
            ));
        } else {
            query_parts.push(text.to_owned());
            ix += 1;
        }
    }

    let query = query_parts.join(" ").trim().to_owned();
    if query.is_empty() {
        return Err(
            "missing search query. Run 'strikebrain-viewer search --help' for usage.".to_owned(),
        );
    }

    Ok(CliCommand::Search(CliSearchArgs {
        folders,
        kind,
        mode,
        sensitivity,
        limit,
        query,
    }))
}

fn take_flag_value(
    text: &str,
    args: &[OsString],
    ix: &mut usize,
    flag: &str,
) -> Result<Option<String>, String> {
    if let Some(rest) = text.strip_prefix(flag)
        && let Some(value) = rest.strip_prefix('=')
    {
        *ix += 1;
        return Ok(Some(value.to_owned()));
    }
    if text == flag {
        let next = args
            .get(*ix + 1)
            .ok_or_else(|| format!("missing value after {flag}"))?
            .to_string_lossy()
            .into_owned();
        *ix += 2;
        return Ok(Some(next));
    }
    Ok(None)
}

fn parse_kind(value: &str) -> Result<KindFilter, String> {
    match value.to_ascii_lowercase().as_str() {
        "all" => Ok(KindFilter::All),
        "image" | "images" => Ok(KindFilter::Images),
        "audio" => Ok(KindFilter::Audio),
        "video" | "videos" => Ok(KindFilter::Video),
        "text" | "doc" | "docs" => Ok(KindFilter::Text),
        _ => Err(format!(
            "invalid --kind '{value}' (expected: all, image, audio, video, text)"
        )),
    }
}

fn parse_mode(value: &str) -> Result<SearchMode, String> {
    match value.to_ascii_lowercase().as_str() {
        "hybrid" => Ok(SearchMode::Hybrid),
        "semantic" => Ok(SearchMode::Semantic),
        "exact" => Ok(SearchMode::Exact),
        _ => Err(format!(
            "invalid --mode '{value}' (expected: hybrid, semantic, exact)"
        )),
    }
}

fn parse_sensitivity(value: &str) -> Result<Sensitivity, String> {
    match value.to_ascii_lowercase().as_str() {
        "broad" => Ok(Sensitivity::Broad),
        "balanced" => Ok(Sensitivity::Balanced),
        "strict" => Ok(Sensitivity::Strict),
        _ => Err(format!(
            "invalid --sensitivity '{value}' (expected: broad, balanced, strict)"
        )),
    }
}

fn parse_limit(value: &str) -> Result<usize, String> {
    let parsed: usize = value
        .parse()
        .map_err(|_| format!("invalid --limit '{value}' (expected integer 1..={MAX_CLI_LIMIT})"))?;
    if !(1..=MAX_CLI_LIMIT).contains(&parsed) {
        return Err(format!(
            "--limit {parsed} out of range (expected 1..={MAX_CLI_LIMIT})"
        ));
    }
    Ok(parsed)
}

impl<'a> SearchRuntime<'a> {
    fn build(
        store: Option<&'a Path>,
        saved: Option<&'a Saved>,
        empty_policies: &'a BTreeMap<PathBuf, FolderIndexPolicy>,
    ) -> Self {
        let profile = super::resolve_profile(store, saved.and_then(|s| s.model_profile));
        let compute = saved.map_or(ComputeMode::Auto, |s| s.compute_mode);
        let resources = saved.map_or(IndexingResources::default(), |s| s.indexing_resources);
        let vision_detail = saved.map_or(VisionDetail::default(), |s| s.vision_detail);
        let media_enabled = saved.is_none_or(|s| s.media_indexing.is_enabled());
        let media_vectors_enabled =
            media_enabled && store.is_some_and(|s| super::pack::media_installed_for(s, profile));
        let check_policy = index::CheckPolicy::from_settings(
            SearchSettings {
                profile,
                compute,
                resources,
                media_enabled,
                vision_detail,
            },
            media_vectors_enabled,
        );
        Self {
            store,
            profile,
            compute,
            resources,
            vision_detail,
            show_ignored: saved.is_some_and(|s| s.view.show_ignored),
            check_policy,
            policies: saved.map_or(empty_policies, |s| &s.folder_index_policies),
        }
    }
}

pub(crate) fn execute_cli_search<F>(
    args: &CliSearchArgs,
    store: Option<&Path>,
    saved: Option<&Saved>,
    encode_query: F,
) -> (CliSearchOutput, ExitCode)
where
    F: FnOnce(&Path, SearchSettings, &str) -> Result<Vec<f32>>,
{
    let empty_policies = BTreeMap::new();
    let runtime = SearchRuntime::build(store, saved, &empty_policies);
    let profile = runtime.profile;
    let mut warnings = Vec::new();
    let (targets, mut preopened, had_discovery_failures) =
        resolve_target_folders(args, store, profile, saved, &mut warnings);
    let (mut folder_reports, inspected) =
        collect_inspected_scopes(targets, &mut preopened, &runtime, &mut warnings);

    let any_indexed = !inspected.is_empty();
    let signal_limit = args.limit.saturating_mul(3).max(40);
    let semantic = run_semantic_signal(
        args,
        &runtime,
        &inspected,
        signal_limit,
        &mut warnings,
        encode_query,
    );
    mark_failed_scopes_incomplete(&mut folder_reports, &semantic.failed_scopes);

    let (missing_paths, stale_paths) = collect_stale_and_missing(&inspected);
    let (filenames, fts_hits, fts_failed_scopes) = if any_indexed && args.mode.includes_lexical() {
        let filenames = rank_indexed_filenames(
            &inspected,
            &args.query,
            args.kind,
            signal_limit,
            &missing_paths,
        );
        let (fts_hits, failed_scopes) = run_fts_signal(
            &inspected,
            &args.query,
            args.kind,
            signal_limit,
            &missing_paths,
            &mut warnings,
        );
        (filenames, fts_hits, failed_scopes)
    } else {
        (Vec::new(), Vec::new(), HashSet::new())
    };
    mark_failed_scopes_incomplete(&mut folder_reports, &fts_failed_scopes);

    let signals = SearchSignals {
        filenames,
        fts_hits,
        semantic: semantic.hits,
    };
    let fusion = FusionContext {
        mode: args.mode,
        limit: args.limit,
        stale_paths: &stale_paths,
    };
    let results = fuse_cli_results(signals, &fusion);

    let had_read_failure = had_discovery_failures
        || !semantic.failed_scopes.is_empty()
        || !fts_failed_scopes.is_empty();
    let up_to_date = !had_read_failure
        && !folder_reports.is_empty()
        && folder_reports
            .iter()
            .all(|f| f.status == FolderStatus::Indexed && f.unreadable_entries == 0);
    let failed_contract = !any_indexed || (args.mode == SearchMode::Semantic && !semantic.used);
    let code = if failed_contract {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    };

    let output = CliSearchOutput {
        schema_version: SCHEMA_VERSION,
        query: args.query.clone(),
        mode: mode_name(args.mode),
        kind: kind_filter_name(args.kind),
        profile: profile.id(),
        semantic_used: semantic.used,
        up_to_date,
        warnings,
        folders: folder_reports,
        results,
    };
    (output, code)
}

fn collect_inspected_scopes(
    targets: Vec<PathBuf>,
    preopened: &mut HashMap<PathBuf, index::ReadOnlyDb>,
    runtime: &SearchRuntime<'_>,
    warnings: &mut Vec<String>,
) -> (Vec<CliFolderReport>, Vec<InspectedScope>) {
    let mut folder_reports = Vec::new();
    let mut inspected = Vec::new();
    if targets.is_empty() {
        warnings.push(
            "No indexed folders found. Open and index a folder in Strikebrain Viewer first."
                .to_owned(),
        );
    }
    for folder in targets {
        match inspect_target_folder(&folder, preopened, runtime) {
            Ok(TargetOutcome::Indexed(scope)) => {
                push_folder_warning(&scope.report, warnings);
                folder_reports.push(scope.report.clone());
                inspected.push(*scope);
            }
            Ok(TargetOutcome::Unindexed(report)) => {
                push_folder_warning(&report, warnings);
                folder_reports.push(report);
            }
            Err(err) => {
                warnings.push(format!(
                    "{}: could not inspect index ({err})",
                    folder.display()
                ));
                folder_reports.push(empty_report(folder, FolderStatus::NotIndexed));
            }
        }
    }
    (folder_reports, inspected)
}

fn collect_stale_and_missing(inspected: &[InspectedScope]) -> (HashSet<PathBuf>, HashSet<PathBuf>) {
    let mut missing_paths = HashSet::new();
    let mut stale_paths = HashSet::new();
    for scope in inspected {
        missing_paths.extend(scope.missing_paths.iter().cloned());
        stale_paths.extend(scope.stale_paths.iter().cloned());
    }
    (missing_paths, stale_paths)
}

fn resolve_target_folders(
    args: &CliSearchArgs,
    store: Option<&Path>,
    profile: ModelProfile,
    saved: Option<&Saved>,
    warnings: &mut Vec<String>,
) -> (Vec<PathBuf>, HashMap<PathBuf, index::ReadOnlyDb>, bool) {
    let mut preopened = HashMap::new();
    let mut had_discovery_failures = false;
    let raw: Vec<PathBuf> = if !args.folders.is_empty() {
        args.folders.clone()
    } else if let Some(saved) = saved
        && !saved.view.folders.is_empty()
    {
        saved.view.folders.iter().map(|f| f.path.clone()).collect()
    } else if let Some(store) = store {
        let discovered = index::open_indexed_roots_read_only(store, profile);
        had_discovery_failures = !discovered.failures.is_empty();
        warnings.extend(discovered.failures);
        let mut paths = Vec::new();
        for (root, db) in discovered.roots {
            let resolved = resolve(&root);
            preopened.entry(resolved.clone()).or_insert(db);
            paths.push(resolved);
        }
        paths
    } else {
        Vec::new()
    };
    let mut deduped = Vec::new();
    let mut seen = HashSet::new();
    for path in raw {
        let resolved = resolve(&path);
        if seen.insert(resolved.clone()) {
            deduped.push(resolved);
        }
    }
    (deduped, preopened, had_discovery_failures)
}

enum TargetOutcome {
    Indexed(Box<InspectedScope>),
    Unindexed(CliFolderReport),
}

fn inspect_target_folder(
    scope: &Path,
    preopened: &mut HashMap<PathBuf, index::ReadOnlyDb>,
    runtime: &SearchRuntime<'_>,
) -> Result<TargetOutcome> {
    let Ok(meta) = fs::metadata(scope) else {
        return Ok(TargetOutcome::Unindexed(empty_report(
            scope.to_path_buf(),
            FolderStatus::Missing,
        )));
    };
    if !meta.is_dir() {
        return Ok(TargetOutcome::Unindexed(empty_report(
            scope.to_path_buf(),
            FolderStatus::NotADirectory,
        )));
    }
    let Some(store) = runtime.store else {
        return Ok(TargetOutcome::Unindexed(empty_report(
            scope.to_path_buf(),
            FolderStatus::NotIndexed,
        )));
    };
    let Some((root, db)) = find_owning_index(store, runtime.profile, scope, preopened)? else {
        return Ok(TargetOutcome::Unindexed(empty_report(
            scope.to_path_buf(),
            FolderStatus::NotIndexed,
        )));
    };
    let inventory =
        index::index_scope_inventory(&db, &root, scope, runtime.check_policy.ffmpeg_stamp)?;
    let policy = runtime.policies.get(&root).cloned().unwrap_or_default();
    let scope_inspection =
        compare_index_with_disk(scope, &root, db, store, runtime, &policy, inventory)?;
    Ok(TargetOutcome::Indexed(Box::new(scope_inspection)))
}

fn find_owning_index(
    store: &Path,
    profile: ModelProfile,
    scope: &Path,
    preopened: &mut HashMap<PathBuf, index::ReadOnlyDb>,
) -> Result<Option<(PathBuf, index::ReadOnlyDb)>> {
    for ancestor in scope.ancestors() {
        if let Some(db) = preopened.remove(ancestor) {
            return Ok(Some((ancestor.to_path_buf(), db)));
        }
        if let Some(db) = index::open_cli_reader(store, profile, ancestor)? {
            return Ok(Some((ancestor.to_path_buf(), db)));
        }
    }
    Ok(None)
}

#[derive(Default)]
struct DiskDrift {
    seen_keys: HashSet<String>,
    stale_paths: HashSet<PathBuf>,
    new_files: usize,
    modified_files: usize,
    unreadable_entries: usize,
}

struct DiskCheckContext<'a> {
    root: &'a Path,
    policy: &'a FolderIndexPolicy,
    check_policy: index::CheckPolicy,
    inventory: &'a ScopeIndexInventory,
}

fn check_indexed_rows(
    ctx: &DiskCheckContext<'_>,
    key: &str,
    abs_path: PathBuf,
    size: i64,
    mtime: i64,
    require_media_vectors: bool,
    drift: &mut DiskDrift,
) {
    let file_row = ctx.inventory.files.get(key);
    let text_row = ctx.inventory.text_docs.get(key);
    let failed_row = ctx.inventory.failed_files.get(key);
    let stale_file = file_row.is_some_and(|row| {
        (size, mtime) != (row.size, row.mtime)
            || (require_media_vectors
                && ctx.check_policy.media_vectors_enabled
                && row.kind != MediaKind::Text
                && !ctx.check_policy.accepts(row.kind, row.encoded_as)
                && failed_row.is_none_or(|&(fs, fm)| (size, mtime) != (fs, fm)))
    });
    let stale_text = text_row.is_some_and(|&(s, m, _)| (size, mtime) != (s, m));
    let missing_media_vectors = require_media_vectors
        && ctx.check_policy.media_vectors_enabled
        && file_row.is_none()
        && text_row.is_some_and(|&(_, _, kind)| kind != MediaKind::Text)
        && failed_row.is_none_or(|&(fs, fm)| (size, mtime) != (fs, fm));
    if stale_file || stale_text {
        drift.modified_files += 1;
        drift.stale_paths.insert(abs_path);
    } else if missing_media_vectors {
        drift.new_files += 1;
    }
}

fn check_disk_file_against_index(
    ctx: &DiskCheckContext<'_>,
    child_path: PathBuf,
    ext: &str,
    drift: &mut DiskDrift,
) {
    if ext.eq_ignore_ascii_case("svg") || is_binary_extension(ext) {
        return;
    }
    if !ext.is_empty() && !ctx.policy.includes_kind(MediaKind::from_ext(ext)) {
        return;
    }
    let Some(key) = relative_key(ctx.root, &child_path) else {
        return;
    };
    let Ok(meta) = fs::symlink_metadata(&child_path) else {
        return;
    };
    if !meta.file_type().is_file() {
        return;
    }
    if ext.is_empty()
        && !(ctx.policy.images && ctx.policy.audio && ctx.policy.video && ctx.policy.text)
    {
        let sniffed = if child_path.is_absolute() {
            super::inventory::sniff(&child_path).unwrap_or(MediaKind::Text)
        } else {
            MediaKind::Text
        };
        if !ctx.policy.includes_kind(sniffed) {
            return;
        }
    }
    let Ok(size) = i64::try_from(meta.len()) else {
        return;
    };
    let Ok(mtime) = index::stamp(&meta) else {
        return;
    };
    drift.seen_keys.insert(key.clone());
    if ctx.inventory.files.contains_key(&key) || ctx.inventory.text_docs.contains_key(&key) {
        check_indexed_rows(ctx, &key, child_path, size, mtime, true, drift);
    } else if let Some(&(fail_size, fail_mtime)) = ctx.inventory.failed_files.get(&key) {
        if (size, mtime) != (fail_size, fail_mtime) {
            drift.modified_files += 1;
        }
    } else if !ctx.check_policy.media_vectors_enabled
        && let Some(&(checked_size, checked_mtime)) = ctx.inventory.metadata_checked.get(&key)
    {
        if (size, mtime) != (checked_size, checked_mtime) {
            drift.modified_files += 1;
        }
    } else {
        drift.new_files += 1;
    }
}

fn regular_file_without_symlink_ancestors(
    root: &Path,
    key: &str,
    dir_cache: &mut HashMap<PathBuf, bool>,
) -> Option<fs::Metadata> {
    let mut parts = Path::new(key).components().peekable();
    parts.peek()?;
    let mut current = root.to_path_buf();
    while let Some(part) = parts.next() {
        let Component::Normal(segment) = part else {
            return None;
        };
        current.push(segment);
        if parts.peek().is_some() {
            let is_real_dir = *dir_cache.entry(current.clone()).or_insert_with(|| {
                fs::symlink_metadata(&current).is_ok_and(|meta| meta.file_type().is_dir())
            });
            if !is_real_dir {
                return None;
            }
        } else {
            let meta = fs::symlink_metadata(&current).ok()?;
            return meta.file_type().is_file().then_some(meta);
        }
    }
    None
}

fn check_unvisited_indexed_key(
    ctx: &DiskCheckContext<'_>,
    key: &str,
    dir_cache: &mut HashMap<PathBuf, bool>,
    drift: &mut DiskDrift,
    missing_paths: &mut HashSet<PathBuf>,
) {
    let abs_path = ctx.root.join(key);
    let Some(meta) = regular_file_without_symlink_ancestors(ctx.root, key, dir_cache) else {
        missing_paths.insert(abs_path);
        return;
    };
    let Ok(size) = i64::try_from(meta.len()) else {
        return;
    };
    let Ok(mtime) = index::stamp(&meta) else {
        return;
    };
    let policy_wants_kind = ctx
        .inventory
        .files
        .get(key)
        .map(|row| row.kind)
        .or_else(|| ctx.inventory.text_docs.get(key).map(|&(_, _, kind)| kind))
        .is_some_and(|kind| ctx.policy.includes_kind(kind));
    let require_media_vectors =
        policy_wants_kind && !is_scope_excluded(ctx.root, &abs_path, ctx.policy);
    check_indexed_rows(
        ctx,
        key,
        abs_path,
        size,
        mtime,
        require_media_vectors,
        drift,
    );
}

fn walk_scope_tree(
    tree: &explorer::Tree,
    scope: &Path,
    store_canon: Option<&Path>,
    ctx: &DiskCheckContext<'_>,
    drift: &mut DiskDrift,
) {
    if tree.kind(NodeId::ROOT) == Kind::Unreadable {
        drift.unreadable_entries += 1;
    }
    let mut stack = vec![(NodeId::ROOT, scope.to_path_buf())];
    while let Some((dir_id, dir_path)) = stack.pop() {
        for &child in tree.children(dir_id) {
            let child_path = dir_path.join(tree.name(child));
            if store_canon.is_some_and(|excluded| child_path.starts_with(excluded)) {
                continue;
            }
            match tree.kind(child) {
                Kind::Dir => {
                    if !is_bundle_dir_name(tree.name(child))
                        && !is_rel_excluded(ctx.root, &child_path, ctx.policy)
                    {
                        stack.push((child, child_path));
                    }
                }
                Kind::File => {
                    check_disk_file_against_index(ctx, child_path, tree.extension(child), drift);
                }
                Kind::Unreadable => {
                    if !is_bundle_dir_name(tree.name(child))
                        && !is_rel_excluded(ctx.root, &child_path, ctx.policy)
                    {
                        drift.unreadable_entries += 1;
                    }
                }
                Kind::Symlink => {}
            }
        }
    }
}

fn compare_index_with_disk(
    scope: &Path,
    root: &Path,
    db: index::ReadOnlyDb,
    store: &Path,
    runtime: &SearchRuntime<'_>,
    policy: &FolderIndexPolicy,
    inventory: ScopeIndexInventory,
) -> Result<InspectedScope> {
    let cancel = AtomicBool::new(false);
    let tree = explorer::scan(
        scope,
        ScanOptions {
            show_ignored: runtime.show_ignored,
        },
        &cancel,
    )?;
    let store_canon = explorer::canonical(store).ok();
    let scope_excluded = is_scope_excluded(root, scope, policy);
    let mut drift = DiskDrift::default();
    let check_ctx = DiskCheckContext {
        root,
        policy,
        check_policy: runtime.check_policy,
        inventory: &inventory,
    };

    if !scope_excluded
        && policy.any_kind_enabled()
        && !store_canon.as_ref().is_some_and(|s| scope.starts_with(s))
    {
        walk_scope_tree(&tree, scope, store_canon.as_deref(), &check_ctx, &mut drift);
    }

    let mut missing_paths = HashSet::new();
    let mut dir_cache = HashMap::new();
    let mut indexed_keys =
        HashSet::with_capacity(inventory.files.len() + inventory.text_docs.len());
    for key in inventory.files.keys().chain(inventory.text_docs.keys()) {
        if indexed_keys.insert(key.as_str()) && !drift.seen_keys.contains(key) {
            check_unvisited_indexed_key(
                &check_ctx,
                key,
                &mut dir_cache,
                &mut drift,
                &mut missing_paths,
            );
        }
    }

    let indexed_files = indexed_keys.len();
    let missing_files = missing_paths.len();
    let failed_files = inventory.failed_files.len();
    let status = if drift.new_files > 0 || drift.modified_files > 0 || missing_files > 0 {
        FolderStatus::Stale
    } else if drift.unreadable_entries > 0 {
        FolderStatus::Incomplete
    } else {
        FolderStatus::Indexed
    };

    let report = CliFolderReport {
        path: scope.to_path_buf(),
        index_root: Some(root.to_path_buf()),
        status,
        indexed_files,
        new_files: drift.new_files,
        modified_files: drift.modified_files,
        missing_files,
        failed_files,
        unreadable_entries: drift.unreadable_entries,
    };

    Ok(InspectedScope {
        root: root.to_path_buf(),
        scope: scope.to_path_buf(),
        db,
        inventory,
        stale_paths: drift.stale_paths,
        missing_paths,
        report,
    })
}

fn is_scope_excluded(root: &Path, scope: &Path, policy: &FolderIndexPolicy) -> bool {
    let Ok(rel) = scope.strip_prefix(root) else {
        return false;
    };
    let mut current = PathBuf::new();
    for component in rel.components() {
        let name = component.as_os_str().to_string_lossy();
        if is_bundle_dir_name(&name) {
            return true;
        }
        current.push(component);
        let slash = path_to_slash(&current);
        if policy.is_excluded_rel(&slash) {
            return true;
        }
    }
    false
}

fn is_rel_excluded(root: &Path, path: &Path, policy: &FolderIndexPolicy) -> bool {
    path.strip_prefix(root)
        .is_ok_and(|rel| policy.is_excluded_rel(&path_to_slash(rel)))
}

fn path_to_slash(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn relative_key(root: &Path, path: &Path) -> Option<String> {
    path.strip_prefix(root)
        .ok()
        .and_then(|rel| rel.to_str())
        .map(ToOwned::to_owned)
}

struct SemanticOutcome {
    used: bool,
    hits: Vec<(f32, Hit)>,
    failed_scopes: HashSet<PathBuf>,
}

fn mark_failed_scopes_incomplete(
    folder_reports: &mut [CliFolderReport],
    failed_scopes: &HashSet<PathBuf>,
) {
    for report in folder_reports {
        if report.status == FolderStatus::Indexed && failed_scopes.contains(&report.path) {
            report.status = FolderStatus::Incomplete;
        }
    }
}

fn run_semantic_signal<F>(
    args: &CliSearchArgs,
    runtime: &SearchRuntime<'_>,
    inspected: &[InspectedScope],
    signal_limit: usize,
    warnings: &mut Vec<String>,
    encode_query: F,
) -> SemanticOutcome
where
    F: FnOnce(&Path, SearchSettings, &str) -> Result<Vec<f32>>,
{
    let empty = || SemanticOutcome {
        used: false,
        hits: Vec::new(),
        failed_scopes: HashSet::new(),
    };
    if inspected.is_empty() || !args.mode.includes_semantic() {
        return empty();
    }
    let Some(store) = runtime.store else {
        warnings.push("Search index directory is unavailable; semantic search skipped.".to_owned());
        return empty();
    };
    let has_vectors = inspected.iter().any(|s| !s.inventory.files.is_empty());
    if !has_vectors {
        warnings.push(
            "Indexed folders hold no semantic embeddings yet; returning lexical matches only."
                .to_owned(),
        );
        return empty();
    }
    let settings = SearchSettings {
        profile: runtime.profile,
        compute: runtime.compute,
        resources: runtime.resources,
        media_enabled: false,
        vision_detail: runtime.vision_detail,
    };
    let query_vec = match encode_query(store, settings, &args.query) {
        Ok(vec) => vec,
        Err(err) => {
            warnings.push(format!(
                "Semantic search unavailable ({err}); returning lexical matches from existing indexes only."
            ));
            return empty();
        }
    };

    let mut entries = Vec::new();
    let mut seen_entry_paths = HashSet::new();
    let mut scopes_searched = 0usize;
    let mut failed_scopes = HashSet::new();
    for scope in inspected {
        if scope.inventory.files.is_empty() {
            continue;
        }
        match index::read_entries(&scope.db, &scope.root, &scope.scope) {
            Ok(loaded) => {
                scopes_searched += 1;
                for entry in loaded {
                    if !scope.missing_paths.contains(&entry.hit.path)
                        && seen_entry_paths.insert(entry.hit.path.clone())
                    {
                        entries.push(entry);
                    }
                }
            }
            Err(err) => {
                failed_scopes.insert(scope.scope.clone());
                warnings.push(format!(
                    "{}: could not read stored embeddings ({err})",
                    scope.scope.display()
                ));
            }
        }
    }
    if scopes_searched == 0 {
        return SemanticOutcome {
            used: false,
            hits: Vec::new(),
            failed_scopes,
        };
    }
    if entries.is_empty() {
        return SemanticOutcome {
            used: true,
            hits: Vec::new(),
            failed_scopes,
        };
    }
    let slab = VectorSlab::from_entries(entries);
    let ranked = slab.rank_semantic_scored(
        &query_vec,
        None,
        None,
        args.kind.into(),
        args.sensitivity.semantic_min_score(),
        signal_limit,
    );
    SemanticOutcome {
        used: true,
        hits: ranked,
        failed_scopes,
    }
}

fn run_fts_signal(
    inspected: &[InspectedScope],
    query: &str,
    kind: KindFilter,
    limit: usize,
    missing_paths: &HashSet<PathBuf>,
    warnings: &mut Vec<String>,
) -> (Vec<FtsHit>, HashSet<PathBuf>) {
    let mut lists = Vec::new();
    let mut failed_scopes = HashSet::new();
    for scope in inspected {
        if scope.inventory.text_docs.is_empty() {
            continue;
        }
        let allowed_live: Option<HashSet<String>> = (!scope.missing_paths.is_empty()).then(|| {
            scope
                .inventory
                .text_docs
                .keys()
                .filter(|key| !scope.missing_paths.contains(&scope.root.join(key)))
                .cloned()
                .collect()
        });
        match fts::every_word_else_any(query, kind.into(), limit, |search| {
            fts::query_connection(
                &scope.db,
                &scope.root,
                &scope.scope,
                search,
                allowed_live.as_ref(),
            )
        }) {
            Ok(hits) => {
                let live: Vec<FtsHit> = hits
                    .into_iter()
                    .filter(|h| !missing_paths.contains(&h.hit.path))
                    .collect();
                if !live.is_empty() {
                    lists.push(live);
                }
            }
            Err(err) => {
                failed_scopes.insert(scope.scope.clone());
                warnings.push(format!(
                    "{}: could not query text index ({err})",
                    scope.scope.display()
                ));
            }
        }
    }
    (fts::interleave_ranked_fts(lists, limit), failed_scopes)
}

fn rank_indexed_filenames(
    inspected: &[InspectedScope],
    raw_query: &str,
    kind: KindFilter,
    limit: usize,
    missing_paths: &HashSet<PathBuf>,
) -> Vec<FilenameHit> {
    let trimmed = raw_query.trim();
    if trimmed.is_empty() || limit == 0 {
        return Vec::new();
    }
    let needle = explorer::lowercase(trimmed);
    let tokens: Vec<&str> = needle
        .split(|c: char| c.is_whitespace() || c == '/' || c == '\\')
        .filter(|s| !s.is_empty())
        .take(64)
        .collect();
    if tokens.is_empty() {
        return Vec::new();
    }
    let all_mask: u64 = if tokens.len() >= 64 {
        u64::MAX
    } else {
        (1_u64 << tokens.len()) - 1
    };

    let mut seen = HashSet::new();
    let mut hits = Vec::new();
    for scope in inspected {
        for (rel, (size, mtime, media_kind)) in scope
            .inventory
            .files
            .iter()
            .map(|(rel, row)| (rel, (row.size, row.mtime, row.kind)))
            .chain(
                scope
                    .inventory
                    .text_docs
                    .iter()
                    .map(|(rel, &entry)| (rel, entry)),
            )
        {
            let full_path = scope.root.join(rel);
            if missing_paths.contains(&full_path) || !seen.insert(full_path.clone()) {
                continue;
            }
            if !media_kind.matches_filter(kind) {
                continue;
            }
            let name = full_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            let ext = full_path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            if kind == KindFilter::Text && is_binary_extension(ext) {
                continue;
            }
            let lower_name = explorer::lowercase(name);
            let lower_rel = explorer::lowercase(rel);
            let full_mask = token_mask(&lower_rel, &tokens);
            if full_mask != all_mask {
                continue;
            }
            let name_mask = token_mask(&lower_name, &tokens);
            let (score, exact_basename) = score_filename(
                name,
                &lower_name,
                ext,
                &needle,
                &tokens,
                name_mask,
                all_mask,
            );
            hits.push(FilenameHit {
                hit: Hit {
                    path: full_path,
                    kind: media_kind,
                    size: u64::try_from(size).unwrap_or(0),
                    modified: mtime,
                    provenance: MatchProvenance {
                        filename: true,
                        ..MatchProvenance::default()
                    },
                    snippet: None,
                    span: None,
                },
                score,
                exact_basename,
            });
        }
    }
    hits.sort_unstable_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| compare_names(file_name(&a.hit.path), file_name(&b.hit.path)))
            .then_with(|| a.hit.path.cmp(&b.hit.path))
    });
    hits.truncate(limit);
    hits
}

struct MergedAcc {
    hit: Hit,
    score: f32,
}

fn fuse_cli_results(signals: SearchSignals, ctx: &FusionContext<'_>) -> Vec<CliResultHit> {
    if ctx.limit == 0 {
        return Vec::new();
    }
    if ctx.mode == SearchMode::Semantic {
        return signals
            .semantic
            .into_iter()
            .take(ctx.limit)
            .map(|(score, mut hit)| {
                hit.provenance.semantic = true;
                hit_to_cli_result(hit, score, ctx.stale_paths)
            })
            .collect();
    }

    let mut merged: HashMap<PathBuf, MergedAcc> = HashMap::new();
    for (idx, item) in signals.filenames.iter().enumerate() {
        #[expect(
            clippy::cast_precision_loss,
            reason = "ranked candidate indices are bounded by signal_limit (<= 600)"
        )]
        let rank = (idx + 1) as f32;
        let boost = if item.exact_basename {
            EXACT_BASENAME_BONUS
        } else {
            0.0
        };
        add_signal(
            &mut merged,
            &item.hit,
            W_FILENAME / (RRF_K + rank) + boost,
            |p| {
                p.filename = true;
            },
        );
    }
    for (idx, item) in signals.fts_hits.iter().enumerate() {
        #[expect(
            clippy::cast_precision_loss,
            reason = "ranked candidate indices are bounded by signal_limit (<= 600)"
        )]
        let rank = (idx + 1) as f32;
        add_signal(&mut merged, &item.hit, W_FTS / (RRF_K + rank), |p| {
            p.lexical = true;
        });
    }
    for (idx, (_, item)) in signals.semantic.iter().enumerate() {
        #[expect(
            clippy::cast_precision_loss,
            reason = "ranked candidate indices are bounded by signal_limit (<= 600)"
        )]
        let rank = (idx + 1) as f32;
        add_signal(&mut merged, item, W_SEMANTIC / (RRF_K + rank), |p| {
            p.semantic = true;
        });
    }

    let mut ranked: Vec<MergedAcc> = merged.into_values().collect();
    ranked.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(Ordering::Equal)
            .then_with(|| compare_names(file_name(&a.hit.path), file_name(&b.hit.path)))
            .then_with(|| a.hit.path.cmp(&b.hit.path))
    });
    ranked.truncate(ctx.limit);
    ranked
        .into_iter()
        .map(|acc| hit_to_cli_result(acc.hit, acc.score, ctx.stale_paths))
        .collect()
}

fn add_signal(
    merged: &mut HashMap<PathBuf, MergedAcc>,
    hit: &Hit,
    contribution: f32,
    mark: fn(&mut MatchProvenance),
) {
    merged
        .entry(hit.path.clone())
        .and_modify(|acc| {
            acc.score += contribution;
            mark(&mut acc.hit.provenance);
            acc.hit.provenance.score_pct =
                acc.hit.provenance.score_pct.max(hit.provenance.score_pct);
            if acc.hit.snippet.is_none() && hit.snippet.is_some() {
                acc.hit.snippet.clone_from(&hit.snippet);
            }
            if acc.hit.span.is_none() && hit.span.is_some() {
                acc.hit.span = hit.span;
            }
        })
        .or_insert_with(|| {
            let mut copy = hit.clone();
            mark(&mut copy.provenance);
            MergedAcc {
                hit: copy,
                score: contribution,
            }
        });
}

fn hit_to_cli_result(hit: Hit, score: f32, stale_paths: &HashSet<PathBuf>) -> CliResultHit {
    let mut matched_by = Vec::new();
    if hit.provenance.semantic {
        matched_by.push("semantic");
    }
    if hit.provenance.lexical {
        matched_by.push("text");
    }
    if hit.provenance.filename {
        matched_by.push("filename");
    }
    let stale = stale_paths.contains(&hit.path);
    CliResultHit {
        path: hit.path,
        kind: media_kind_name(hit.kind),
        score,
        similarity_pct: hit.provenance.score_pct,
        matched_by,
        snippet: hit.snippet.as_ref().map(|s| s.text.clone()),
        line: hit.snippet.as_ref().map(|s| s.line),
        timestamp_ms: hit.span.map(|s| s.start_ms),
        end_ms: hit.span.map(|s| s.end_ms),
        stale,
    }
}

fn push_folder_warning(report: &CliFolderReport, warnings: &mut Vec<String>) {
    let path = report.path.display();
    match report.status {
        FolderStatus::Indexed => {}
        FolderStatus::NotIndexed => {
            warnings.push(format!("{path} is not indexed in Strikebrain Viewer."));
        }
        FolderStatus::Missing => {
            warnings.push(format!("{path} does not exist."));
        }
        FolderStatus::NotADirectory => {
            warnings.push(format!("{path} is not a directory."));
        }
        FolderStatus::Stale => {
            warnings.push(format!(
                "{path} index is out of date ({} new, {} modified, {} missing).",
                report.new_files, report.modified_files, report.missing_files
            ));
        }
        FolderStatus::Incomplete => {
            warnings.push(format!(
                "{path} could not be fully scanned ({} unreadable folder(s)); freshness could not be confirmed.",
                report.unreadable_entries
            ));
        }
    }
    if report.status == FolderStatus::Stale && report.unreadable_entries > 0 {
        warnings.push(format!(
            "{path} also has {} unreadable folder(s) that could not be checked.",
            report.unreadable_entries
        ));
    }
}

const fn empty_report(path: PathBuf, status: FolderStatus) -> CliFolderReport {
    CliFolderReport {
        path,
        index_root: None,
        status,
        indexed_files: 0,
        new_files: 0,
        modified_files: 0,
        missing_files: 0,
        failed_files: 0,
        unreadable_entries: 0,
    }
}

fn file_name(path: &Path) -> &str {
    path.file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
}

const fn media_kind_name(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Text => "text",
        MediaKind::Image => "image",
        MediaKind::Audio => "audio",
        MediaKind::Video => "video",
    }
}

const fn mode_name(mode: SearchMode) -> &'static str {
    match mode {
        SearchMode::Hybrid => "hybrid",
        SearchMode::Semantic => "semantic",
        SearchMode::Exact => "exact",
    }
}

const fn kind_filter_name(kind: KindFilter) -> &'static str {
    match kind {
        KindFilter::All => "all",
        KindFilter::Images => "image",
        KindFilter::Audio => "audio",
        KindFilter::Video => "video",
        KindFilter::Text => "text",
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::path::PathBuf;
    use std::process::ExitCode;

    use explorer::KindFilter;

    use super::{CliCommand, CliSearchArgs, FolderStatus, execute_cli_search, parse_args};
    use crate::search::encoder::WIDTH;
    use crate::search::{
        SearchMode, SegmentSpan, Sensitivity, seed_fts_for_test, seed_vectors_for_test,
    };

    fn os_args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    fn unit_vec(axis: usize) -> Vec<f32> {
        let mut v = vec![0.0; WIDTH];
        v[axis] = 1.0;
        v
    }

    #[test]
    fn parses_search_flags_and_positional_query() {
        let parsed = parse_args(&os_args(&[
            "--folder",
            "/tmp/photos",
            "--folder=/tmp/audio",
            "--kind",
            "image",
            "--mode=semantic",
            "--sensitivity",
            "strict",
            "--limit",
            "15",
            "red",
            "sneakers",
        ]))
        .unwrap();
        assert_eq!(
            parsed,
            CliCommand::Search(CliSearchArgs {
                folders: vec![PathBuf::from("/tmp/photos"), PathBuf::from("/tmp/audio")],
                kind: KindFilter::Images,
                mode: SearchMode::Semantic,
                sensitivity: Sensitivity::Strict,
                limit: 15,
                query: "red sneakers".to_owned(),
            })
        );
        assert_eq!(parse_args(&os_args(&["--help"])).unwrap(), CliCommand::Help);
        let _err = parse_args(&os_args(&[])).unwrap_err();
        let _err = parse_args(&os_args(&["--unknown", "q"])).unwrap_err();
        let _err = parse_args(&os_args(&["--limit", "0", "q"])).unwrap_err();

        let dash_query = parse_args(&os_args(&["--", "-V"])).unwrap();
        assert!(matches!(dash_query, CliCommand::Search(a) if a.query == "-V"));
    }

    #[test]
    fn semantic_search_returns_ranked_media_and_timestamps_without_writing_store() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root = tmp.path().join("library");
        fs::create_dir_all(&root).unwrap();
        let root = explorer::canonical(&root).unwrap();

        let sneakers = root.join("IMG_4021.jpg");
        let ocean = root.join("IMG_4022.jpg");
        let drum = root.join("kit_take.wav");
        fs::write(&sneakers, b"jpg-a").unwrap();
        fs::write(&ocean, b"jpg-b").unwrap();
        fs::write(&drum, b"wav-a").unwrap();

        seed_vectors_for_test(
            &store,
            &root,
            &[
                (&sneakers, unit_vec(0), Vec::new()),
                (&ocean, unit_vec(1), Vec::new()),
                (
                    &drum,
                    {
                        let mut v = vec![0.0; WIDTH];
                        v[0] = 0.6;
                        v[2] = 0.8;
                        v
                    },
                    vec![SegmentSpan {
                        start_ms: 4_500,
                        end_ms: 8_500,
                    }],
                ),
            ],
        )
        .unwrap();

        let before_entries: Vec<PathBuf> = fs::read_dir(&store)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();

        let args = CliSearchArgs {
            folders: vec![root.clone()],
            kind: KindFilter::All,
            mode: SearchMode::Hybrid,
            sensitivity: Sensitivity::Balanced,
            limit: 10,
            query: "red sneakers".to_owned(),
        };
        let (out, code) = execute_cli_search(&args, Some(&store), None, |_, _, _| Ok(unit_vec(0)));
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(out.semantic_used);
        assert!(out.up_to_date);
        assert_eq!(out.warnings, Vec::<String>::new());
        assert_eq!(out.folders.len(), 1);
        assert_eq!(out.folders[0].status, FolderStatus::Indexed);
        assert_eq!(out.folders[0].indexed_files, 3);
        assert_eq!(out.results.len(), 2);
        assert_eq!(out.results[0].path, sneakers);
        assert_eq!(out.results[0].kind, "image");
        assert_eq!(out.results[0].matched_by, vec!["semantic"]);
        assert_eq!(out.results[0].similarity_pct, Some(100));
        assert!(!out.results[0].stale);
        assert_eq!(out.results[1].path, drum);
        assert_eq!(out.results[1].kind, "audio");
        assert_eq!(out.results[1].timestamp_ms, Some(4_500));
        assert_eq!(out.results[1].end_ms, Some(8_500));

        let after_entries: Vec<PathBuf> = fs::read_dir(&store)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(before_entries, after_entries);
        assert!(!store.join("diagnostics").exists());
        assert!(!store.join("runtime").exists());
    }

    #[test]
    fn reports_unindexed_folders_and_does_not_create_any_index() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let folder = tmp.path().join("unindexed");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("photo.jpg"), b"data").unwrap();

        let args = CliSearchArgs {
            folders: vec![folder.clone()],
            kind: KindFilter::All,
            mode: SearchMode::Hybrid,
            sensitivity: Sensitivity::Balanced,
            limit: 10,
            query: "photo".to_owned(),
        };
        let (out, code) = execute_cli_search(&args, Some(&store), None, |_, _, _| Ok(unit_vec(0)));
        assert_eq!(code, ExitCode::from(2));
        assert!(!out.up_to_date);
        assert!(!out.semantic_used);
        assert_eq!(out.results.len(), 0);
        assert_eq!(out.folders[0].status, FolderStatus::NotIndexed);
        assert!(out.warnings.iter().any(|w| w.contains("not indexed")));
        assert!(
            !store.exists(),
            "must never create store directory on read-only search"
        );
    }

    #[test]
    fn detects_new_modified_and_missing_files_as_stale_and_scopes_subfolders() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root = tmp.path().join("docs");
        let sub_a = root.join("alpha");
        let sub_b = root.join("beta");
        fs::create_dir_all(&sub_a).unwrap();
        fs::create_dir_all(&sub_b).unwrap();
        let root = explorer::canonical(&root).unwrap();
        let sub_a = root.join("alpha");
        let sub_b = root.join("beta");

        let keep = sub_a.join("notes.txt");
        let gone = sub_a.join("deleted.txt");
        let other = sub_b.join("other.txt");
        fs::write(&keep, "vintage red sneakers catalog").unwrap();
        fs::write(&gone, "vintage red sneakers archive").unwrap();
        fs::write(&other, "vintage red sneakers elsewhere").unwrap();

        let keep_key = keep.strip_prefix(&root).unwrap().to_str().unwrap();
        let gone_key = gone.strip_prefix(&root).unwrap().to_str().unwrap();
        let other_key = other.strip_prefix(&root).unwrap().to_str().unwrap();

        seed_fts_for_test(
            &store,
            &root,
            &[
                (keep_key, "vintage red sneakers catalog"),
                (gone_key, "vintage red sneakers archive"),
                (other_key, "vintage red sneakers elsewhere"),
            ],
        )
        .unwrap();

        fs::write(
            &keep,
            "vintage red sneakers catalog revised with extra words",
        )
        .unwrap();
        fs::remove_file(&gone).unwrap();
        fs::write(sub_a.join("fresh.txt"), "brand new unindexed file").unwrap();

        let args = CliSearchArgs {
            folders: vec![sub_a.clone()],
            kind: KindFilter::Text,
            mode: SearchMode::Exact,
            sensitivity: Sensitivity::Balanced,
            limit: 10,
            query: "red sneakers".to_owned(),
        };
        let (out, code) = execute_cli_search(&args, Some(&store), None, |_, _, _| {
            unreachable!("exact mode must not invoke semantic encoder")
        });
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(!out.up_to_date);
        assert_eq!(out.folders.len(), 1);
        assert_eq!(out.folders[0].index_root.as_deref(), Some(root.as_path()));
        assert_eq!(out.folders[0].status, FolderStatus::Stale);
        assert_eq!(out.folders[0].indexed_files, 2);
        assert_eq!(out.folders[0].new_files, 1);
        assert_eq!(out.folders[0].modified_files, 1);
        assert_eq!(out.folders[0].missing_files, 1);
        assert!(out.warnings.iter().any(|w| w.contains("out of date")));

        assert_eq!(out.results.len(), 1);
        assert_eq!(out.results[0].path, keep);
        assert!(out.results[0].stale);
        assert_eq!(out.results[0].matched_by, vec!["text"]);
        assert!(out.results[0].snippet.is_some());
    }

    #[test]
    fn semantic_mode_returns_exit_2_when_model_unavailable_while_hybrid_falls_back_honestly() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root = tmp.path().join("media");
        fs::create_dir_all(&root).unwrap();
        let root = explorer::canonical(&root).unwrap();
        let pic = root.join("red_sneakers.jpg");
        fs::write(&pic, b"img").unwrap();
        seed_vectors_for_test(&store, &root, &[(&pic, unit_vec(0), Vec::new())]).unwrap();

        let semantic_args = CliSearchArgs {
            folders: vec![root.clone()],
            kind: KindFilter::All,
            mode: SearchMode::Semantic,
            sensitivity: Sensitivity::Balanced,
            limit: 10,
            query: "red sneakers".to_owned(),
        };
        let (sem_out, sem_code) =
            execute_cli_search(&semantic_args, Some(&store), None, |_, _, _| {
                anyhow::bail!("model not installed")
            });
        assert_eq!(sem_code, ExitCode::from(2));
        assert!(!sem_out.semantic_used);
        assert_eq!(sem_out.results.len(), 0);
        assert!(
            sem_out
                .warnings
                .iter()
                .any(|w| w.contains("Semantic search unavailable"))
        );

        let hybrid_args = CliSearchArgs {
            mode: SearchMode::Hybrid,
            ..semantic_args
        };
        let (hyb_out, hyb_code) =
            execute_cli_search(&hybrid_args, Some(&store), None, |_, _, _| {
                anyhow::bail!("model not installed")
            });
        assert_eq!(hyb_code, ExitCode::SUCCESS);
        assert!(!hyb_out.semantic_used);
        assert_eq!(hyb_out.results.len(), 1);
        assert_eq!(hyb_out.results[0].path, pic);
        assert_eq!(hyb_out.results[0].matched_by, vec!["filename"]);
        assert!(
            hyb_out
                .warnings
                .iter()
                .any(|w| w.contains("Semantic search unavailable"))
        );
    }

    #[test]
    fn omits_folder_flag_discovers_existing_indexes_and_respects_policy_exclusions() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root = tmp.path().join("workspace");
        let excluded_dir = root.join("drafts");
        fs::create_dir_all(&excluded_dir).unwrap();
        let root = explorer::canonical(&root).unwrap();

        let kept = root.join("hero.jpg");
        fs::write(&kept, b"jpg").unwrap();
        fs::write(root.join("drafts").join("skip.jpg"), b"skip").unwrap();
        fs::write(root.join("notes.txt"), "text skipped by policy").unwrap();
        seed_vectors_for_test(&store, &root, &[(&kept, unit_vec(0), Vec::new())]).unwrap();

        let mut policies = std::collections::BTreeMap::new();
        policies.insert(
            root.clone(),
            crate::FolderIndexPolicy {
                text: false,
                excluded_subfolders: vec!["drafts".to_owned()],
                ..crate::FolderIndexPolicy::default()
            },
        );
        let saved = crate::persist::Saved {
            folder_index_policies: policies,
            ..crate::persist::Saved::default()
        };

        let args = CliSearchArgs {
            folders: Vec::new(),
            kind: KindFilter::All,
            mode: SearchMode::Hybrid,
            sensitivity: Sensitivity::Balanced,
            limit: 10,
            query: "hero".to_owned(),
        };
        let (out, code) =
            execute_cli_search(&args, Some(&store), Some(&saved), |_, _, _| Ok(unit_vec(0)));
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(out.up_to_date);
        assert_eq!(out.folders.len(), 1);
        assert_eq!(out.folders[0].path, root);
        assert_eq!(out.folders[0].status, FolderStatus::Indexed);
        assert_eq!(out.folders[0].new_files, 0);
        assert_eq!(out.results.len(), 1);
        assert_eq!(out.results[0].path, kept);
        assert_eq!(out.results[0].matched_by, vec!["semantic", "filename"]);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_ignored_during_staleness_check() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root = tmp.path().join("lib");
        let outside = tmp.path().join("outside.txt");
        fs::create_dir_all(&root).unwrap();
        fs::write(&outside, "secret outside").unwrap();
        let root = explorer::canonical(&root).unwrap();
        let pic = root.join("pic.jpg");
        fs::write(&pic, b"jpg").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link.txt")).unwrap();
        seed_vectors_for_test(&store, &root, &[(&pic, unit_vec(0), Vec::new())]).unwrap();

        let args = CliSearchArgs {
            folders: vec![root],
            kind: KindFilter::All,
            mode: SearchMode::Hybrid,
            sensitivity: Sensitivity::Balanced,
            limit: 10,
            query: "pic".to_owned(),
        };
        let (out, code) = execute_cli_search(&args, Some(&store), None, |_, _, _| Ok(unit_vec(0)));
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(out.up_to_date);
        assert_eq!(out.folders[0].new_files, 0);
    }

    #[test]
    fn indexed_ignored_files_are_preserved_and_searchable() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root = tmp.path().join("repo");
        fs::create_dir_all(&root).unwrap();
        let root = explorer::canonical(&root).unwrap();
        fs::write(root.join(".gitignore"), "*.log\n").unwrap();
        let ignored = root.join("build.log");
        fs::write(&ignored, "critical sneaker error").unwrap();

        seed_vectors_for_test(&store, &root, &[(&ignored, unit_vec(0), Vec::new())]).unwrap();

        let args = CliSearchArgs {
            folders: vec![root],
            kind: KindFilter::All,
            mode: SearchMode::Hybrid,
            sensitivity: Sensitivity::Balanced,
            limit: 10,
            query: "sneaker".to_owned(),
        };
        let (out, code) = execute_cli_search(&args, Some(&store), None, |_, _, _| Ok(unit_vec(0)));
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(out.folders[0].missing_files, 0);
        assert_eq!(out.results.len(), 1);
        assert_eq!(out.results[0].path, ignored);
        assert!(!out.results[0].stale);
    }

    #[test]
    fn a_filename_is_found_however_its_accents_are_stored() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root = explorer::canonical(tmp.path()).unwrap().join("notes");
        fs::create_dir(&root).unwrap();
        let name = "rene\u{301}.txt";
        fs::write(root.join(name), "plain").unwrap();
        seed_fts_for_test(&store, &root, &[(name, "plain")]).unwrap();

        for query in ["ren\u{e9}", name] {
            let args = CliSearchArgs {
                folders: vec![root.clone()],
                kind: KindFilter::All,
                mode: SearchMode::Exact,
                sensitivity: Sensitivity::Balanced,
                limit: 5,
                query: query.to_owned(),
            };
            let (out, _) = execute_cli_search(&args, Some(&store), None, |_, _, _| {
                unreachable!("exact mode must not invoke semantic encoder")
            });
            assert_eq!(out.results.len(), 1, "{query:?}");
        }
    }

    #[test]
    fn deleted_fts_matches_do_not_exhaust_candidate_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root = tmp.path().join("notes");
        fs::create_dir_all(&root).unwrap();
        let root = explorer::canonical(&root).unwrap();

        let mut seeded: Vec<(String, String)> = Vec::new();
        for ix in 0..50 {
            let name = format!("deleted_{ix:02}.txt");
            let body = "red sneakers red sneakers red sneakers";
            fs::write(root.join(&name), body).unwrap();
            seeded.push((name, body.to_owned()));
        }
        let live = root.join("survivor.txt");
        fs::write(&live, "one mention of red sneakers").unwrap();
        seeded.push((
            "survivor.txt".to_owned(),
            "one mention of red sneakers".to_owned(),
        ));

        let refs: Vec<(&str, &str)> = seeded
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        seed_fts_for_test(&store, &root, &refs).unwrap();

        for ix in 0..50 {
            fs::remove_file(root.join(format!("deleted_{ix:02}.txt"))).unwrap();
        }

        let args = CliSearchArgs {
            folders: vec![root],
            kind: KindFilter::Text,
            mode: SearchMode::Exact,
            sensitivity: Sensitivity::Balanced,
            limit: 5,
            query: "red sneakers".to_owned(),
        };
        let (out, code) = execute_cli_search(&args, Some(&store), None, |_, _, _| {
            unreachable!("exact mode must not invoke semantic encoder")
        });
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(out.folders[0].missing_files, 50);
        assert_eq!(out.results.len(), 1);
        assert_eq!(out.results[0].path, live);
    }

    #[test]
    fn quiescent_index_creates_no_wal_or_shm_sidecars_and_works_read_only() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root = tmp.path().join("gallery");
        fs::create_dir_all(&root).unwrap();
        let root = explorer::canonical(&root).unwrap();
        let pic = root.join("sneakers.jpg");
        fs::write(&pic, b"img").unwrap();
        seed_vectors_for_test(&store, &root, &[(&pic, unit_vec(0), Vec::new())]).unwrap();

        let profile = crate::search::resolve_profile(Some(&store), None);
        let db_path = crate::search::index_path(&store, profile, &root);
        let mut wal_os = db_path.as_os_str().to_os_string();
        wal_os.push("-wal");
        let wal_path = PathBuf::from(wal_os);
        let mut shm_os = db_path.as_os_str().to_os_string();
        shm_os.push("-shm");
        let shm_path = PathBuf::from(shm_os);
        assert!(!wal_path.exists());
        assert!(!shm_path.exists());

        #[cfg(unix)]
        let index_dir = {
            use std::os::unix::fs::PermissionsExt as _;
            let dir = db_path.parent().unwrap().to_path_buf();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
            dir
        };

        let args = CliSearchArgs {
            folders: Vec::new(),
            kind: KindFilter::All,
            mode: SearchMode::Hybrid,
            sensitivity: Sensitivity::Balanced,
            limit: 10,
            query: "sneakers".to_owned(),
        };
        let (out, code) = execute_cli_search(&args, Some(&store), None, |_, _, _| Ok(unit_vec(0)));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&index_dir, fs::Permissions::from_mode(0o755)).unwrap();
        }

        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(out.results.len(), 1);
        assert_eq!(out.results[0].path, pic);
        assert!(!wal_path.exists(), "must not create -wal sidecar");
        assert!(!shm_path.exists(), "must not create -shm sidecar");
    }

    #[test]
    fn active_wal_writer_changes_are_visible_consistently_in_cli_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root = tmp.path().join("live");
        fs::create_dir_all(&root).unwrap();
        let root = explorer::canonical(&root).unwrap();
        let doc = root.join("live_note.txt");
        let body = "uncheckpointed wal red sneakers";
        fs::write(&doc, body).unwrap();

        let profile = crate::search::resolve_profile(Some(&store), None);
        let mut live_writer = crate::search::index::Index::open(&store, profile, &root).unwrap();
        let meta = fs::symlink_metadata(&doc).unwrap();
        let stamp = crate::search::index::stamp(&meta).unwrap();
        live_writer
            .upsert_text_for_test(
                "live_note.txt",
                i64::try_from(body.len()).unwrap(),
                stamp,
                body,
            )
            .unwrap();

        let args = CliSearchArgs {
            folders: vec![root],
            kind: KindFilter::Text,
            mode: SearchMode::Exact,
            sensitivity: Sensitivity::Balanced,
            limit: 10,
            query: "red sneakers".to_owned(),
        };
        let (out, code) = execute_cli_search(&args, Some(&store), None, |_, _, _| {
            unreachable!("exact mode must not invoke semantic encoder")
        });
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(out.up_to_date);
        assert_eq!(out.results.len(), 1);
        assert_eq!(out.results[0].path, doc);
        drop(live_writer);
    }

    #[cfg(unix)]
    #[test]
    fn replaced_symlink_subdirectory_marks_indexed_files_missing_and_excludes_results() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root = tmp.path().join("lib");
        let sub = root.join("sub");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let root = explorer::canonical(&root).unwrap();
        let outside = explorer::canonical(&outside).unwrap();

        let body = "red sneakers inside secret directory";
        let secret = root.join("sub").join("secret.txt");
        fs::write(&secret, body).unwrap();
        seed_vectors_for_test(&store, &root, &[(&secret, unit_vec(0), Vec::new())]).unwrap();
        seed_fts_for_test(&store, &root, &[("sub/secret.txt", body)]).unwrap();

        let moved = outside.join("secret.txt");
        fs::rename(&secret, &moved).unwrap();
        fs::remove_dir(root.join("sub")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("sub")).unwrap();

        let args = CliSearchArgs {
            folders: vec![root],
            kind: KindFilter::All,
            mode: SearchMode::Hybrid,
            sensitivity: Sensitivity::Balanced,
            limit: 10,
            query: "secret".to_owned(),
        };
        let (out, code) = execute_cli_search(&args, Some(&store), None, |_, _, _| Ok(unit_vec(0)));
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(!out.up_to_date);
        assert_eq!(out.folders[0].status, FolderStatus::Stale);
        assert_eq!(out.folders[0].missing_files, 1);
        assert_eq!(out.results.len(), 0);
    }

    #[test]
    fn extensionless_image_is_sniffed_under_image_only_policy() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root = tmp.path().join("photos");
        fs::create_dir_all(&root).unwrap();
        let root = explorer::canonical(&root).unwrap();
        let profile = crate::search::resolve_profile(Some(&store), None);
        crate::search::pack::create_sparse_installed_for(&store, profile);
        crate::search::pack::create_sparse_media_for(&store, profile);

        let existing = root.join("existing.jpg");
        fs::write(&existing, b"\xff\xd8\xff\xe0existing").unwrap();
        seed_vectors_for_test(&store, &root, &[(&existing, unit_vec(0), Vec::new())]).unwrap();

        fs::write(root.join("fresh_photo"), b"\xff\xd8\xff\xe0fresh-jpeg").unwrap();
        fs::write(root.join("plain_notes"), b"just plain text").unwrap();

        let mut policies = std::collections::BTreeMap::new();
        policies.insert(
            root.clone(),
            crate::FolderIndexPolicy {
                enabled: true,
                images: true,
                audio: false,
                video: false,
                text: false,
                excluded_subfolders: Vec::new(),
            },
        );
        let saved = crate::persist::Saved {
            folder_index_policies: policies,
            ..crate::persist::Saved::default()
        };

        let args = CliSearchArgs {
            folders: vec![root],
            kind: KindFilter::Images,
            mode: SearchMode::Exact,
            sensitivity: Sensitivity::Balanced,
            limit: 10,
            query: "existing".to_owned(),
        };
        let (out, code) = execute_cli_search(&args, Some(&store), Some(&saved), |_, _, _| {
            unreachable!("exact mode must not invoke semantic encoder")
        });
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(!out.up_to_date);
        assert_eq!(out.folders[0].status, FolderStatus::Stale);
        assert_eq!(out.folders[0].new_files, 1);
        assert_eq!(out.results.len(), 1);
    }

    #[test]
    fn metadata_only_media_without_stored_rows_is_not_reported_stale() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root = tmp.path().join("album");
        fs::create_dir_all(&root).unwrap();
        let root = explorer::canonical(&root).unwrap();

        let note = root.join("notes.txt");
        let photo = root.join("plain.jpg");
        fs::write(&note, "red sneakers memo").unwrap();
        fs::write(&photo, b"\xff\xd8\xff\xe0plain-jpeg-without-prompt").unwrap();

        let profile = crate::search::resolve_profile(Some(&store), None);
        let note_body = "red sneakers memo";
        let note_meta = fs::symlink_metadata(&note).unwrap();
        let note_stamp = crate::search::index::stamp(&note_meta).unwrap();
        let mut idx = crate::search::index::Index::open(&store, profile, &root).unwrap();
        idx.upsert_text_for_test(
            "notes.txt",
            i64::try_from(note_body.len()).unwrap(),
            note_stamp,
            note_body,
        )
        .unwrap();
        idx.index_media_metadata_only(&photo, crate::search::MediaKind::Image)
            .unwrap();
        drop(idx);

        let args = CliSearchArgs {
            folders: vec![root.clone()],
            kind: KindFilter::All,
            mode: SearchMode::Exact,
            sensitivity: Sensitivity::Balanced,
            limit: 10,
            query: "sneakers".to_owned(),
        };
        let (no_pack, code) = execute_cli_search(&args, Some(&store), None, |_, _, _| {
            unreachable!("exact mode must not invoke semantic encoder")
        });
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(no_pack.up_to_date);
        assert_eq!(no_pack.folders[0].status, FolderStatus::Indexed);
        assert_eq!(no_pack.folders[0].new_files, 0);

        let unprocessed = root.join("unprocessed_prompt.png");
        fs::write(&unprocessed, b"\x89PNG\r\n\x1a\nnew").unwrap();
        let (new_media, code) = execute_cli_search(&args, Some(&store), None, |_, _, _| {
            unreachable!("exact mode must not invoke semantic encoder")
        });
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(!new_media.up_to_date);
        assert_eq!(new_media.folders[0].status, FolderStatus::Stale);
        assert_eq!(new_media.folders[0].new_files, 1);
        fs::remove_file(&unprocessed).unwrap();

        fs::write(&photo, b"\xff\xd8\xff\xe0modified-jpeg-now-larger").unwrap();
        let (modified_media, code) = execute_cli_search(&args, Some(&store), None, |_, _, _| {
            unreachable!("exact mode must not invoke semantic encoder")
        });
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(!modified_media.up_to_date);
        assert_eq!(modified_media.folders[0].status, FolderStatus::Stale);
        assert_eq!(modified_media.folders[0].modified_files, 1);

        let mut idx = crate::search::index::Index::open(&store, profile, &root).unwrap();
        idx.index_media_metadata_only(&photo, crate::search::MediaKind::Image)
            .unwrap();
        drop(idx);

        crate::search::pack::create_sparse_installed_for(&store, profile);
        crate::search::pack::create_sparse_media_for(&store, profile);

        let disabled = crate::persist::Saved {
            media_indexing: crate::MediaIndexing::Disabled,
            ..crate::persist::Saved::default()
        };
        let (disabled_out, code) =
            execute_cli_search(&args, Some(&store), Some(&disabled), |_, _, _| {
                unreachable!("exact mode must not invoke semantic encoder")
            });
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(disabled_out.up_to_date);
        assert_eq!(disabled_out.folders[0].status, FolderStatus::Indexed);
        assert_eq!(disabled_out.folders[0].new_files, 0);

        let (enabled_out, code) = execute_cli_search(&args, Some(&store), None, |_, _, _| {
            unreachable!("exact mode must not invoke semantic encoder")
        });
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(!enabled_out.up_to_date);
        assert_eq!(enabled_out.folders[0].status, FolderStatus::Stale);
        assert_eq!(enabled_out.folders[0].new_files, 1);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_subdirectory_marks_comparison_incomplete_with_warning() {
        use std::os::unix::fs::PermissionsExt as _;

        struct DirLock(PathBuf);
        impl Drop for DirLock {
            fn drop(&mut self) {
                let _restored = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root = tmp.path().join("library");
        let locked = root.join("restricted");
        fs::create_dir_all(&locked).unwrap();
        let root = explorer::canonical(&root).unwrap();
        let locked = root.join("restricted");

        let pic = root.join("sneakers.jpg");
        fs::write(&pic, b"img").unwrap();
        fs::write(locked.join("hidden.jpg"), b"unindexed").unwrap();
        seed_vectors_for_test(&store, &root, &[(&pic, unit_vec(0), Vec::new())]).unwrap();

        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let _guard = DirLock(locked.clone());
        if fs::read_dir(&locked).is_ok() {
            return;
        }

        let args = CliSearchArgs {
            folders: vec![root],
            kind: KindFilter::All,
            mode: SearchMode::Exact,
            sensitivity: Sensitivity::Balanced,
            limit: 10,
            query: "sneakers".to_owned(),
        };
        let (out, code) = execute_cli_search(&args, Some(&store), None, |_, _, _| {
            unreachable!("exact mode must not invoke semantic encoder")
        });
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(!out.up_to_date);
        assert_eq!(out.folders[0].status, FolderStatus::Incomplete);
        assert_eq!(out.folders[0].unreadable_entries, 1);
        assert!(out.warnings.iter().any(|w| w.contains("unreadable folder")));
        assert_eq!(out.results.len(), 1);
        assert_eq!(out.results[0].path, pic);
    }

    #[test]
    fn metadata_only_tagged_image_reports_missing_vectors_when_media_enabled() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root = tmp.path().join("renders");
        fs::create_dir_all(&root).unwrap();
        let root = explorer::canonical(&root).unwrap();

        let prompt_png = root.join("render.png");
        let mut png_bytes = Vec::from(&b"\x89PNG\r\n\x1a\n"[..]);
        let payload = b"Description\0vintage red sneakers studio lighting";
        png_bytes.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_be_bytes());
        png_bytes.extend_from_slice(b"tEXt");
        png_bytes.extend_from_slice(payload);
        png_bytes.extend_from_slice(&[0; 4]);
        png_bytes.extend_from_slice(&0_u32.to_be_bytes());
        png_bytes.extend_from_slice(b"IEND");
        png_bytes.extend_from_slice(&[0; 4]);
        fs::write(&prompt_png, &png_bytes).unwrap();

        let profile = crate::search::resolve_profile(Some(&store), None);
        let mut idx = crate::search::index::Index::open(&store, profile, &root).unwrap();
        idx.index_media_metadata_only(&prompt_png, crate::search::MediaKind::Image)
            .unwrap();
        drop(idx);

        let args = CliSearchArgs {
            folders: vec![root.clone()],
            kind: KindFilter::Images,
            mode: SearchMode::Exact,
            sensitivity: Sensitivity::Balanced,
            limit: 10,
            query: "red sneakers".to_owned(),
        };
        let (no_pack, code) = execute_cli_search(&args, Some(&store), None, |_, _, _| {
            unreachable!("exact mode must not invoke semantic encoder")
        });
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(no_pack.up_to_date);
        assert_eq!(no_pack.folders[0].status, FolderStatus::Indexed);
        assert_eq!(no_pack.folders[0].new_files, 0);
        assert_eq!(no_pack.results.len(), 1);
        assert_eq!(no_pack.results[0].path, prompt_png);

        crate::search::pack::create_sparse_installed_for(&store, profile);
        crate::search::pack::create_sparse_media_for(&store, profile);

        let (enabled, code) = execute_cli_search(&args, Some(&store), None, |_, _, _| {
            unreachable!("exact mode must not invoke semantic encoder")
        });
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(!enabled.up_to_date);
        assert_eq!(enabled.folders[0].status, FolderStatus::Stale);
        assert_eq!(enabled.folders[0].new_files, 1);

        let idx = crate::search::index::Index::open(&store, profile, &root).unwrap();
        idx.record_failure(
            &prompt_png,
            crate::search::MediaKind::Image,
            "Invalid PNG image stream",
            None,
        )
        .unwrap();
        drop(idx);

        let (failed_recorded, code) = execute_cli_search(&args, Some(&store), None, |_, _, _| {
            unreachable!("exact mode must not invoke semantic encoder")
        });
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(failed_recorded.up_to_date);
        assert_eq!(failed_recorded.folders[0].status, FolderStatus::Indexed);
        assert_eq!(failed_recorded.folders[0].new_files, 0);
        assert_eq!(failed_recorded.folders[0].failed_files, 1);
    }

    #[test]
    fn vision_detail_change_marks_existing_image_vectors_stale() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root = tmp.path().join("studio");
        fs::create_dir_all(&root).unwrap();
        let root = explorer::canonical(&root).unwrap();

        let profile = crate::search::resolve_profile(Some(&store), None);
        crate::search::pack::create_sparse_installed_for(&store, profile);
        crate::search::pack::create_sparse_media_for(&store, profile);

        let photo = root.join("sneakers.jpg");
        fs::write(&photo, b"\xff\xd8\xff\xe0photo").unwrap();
        seed_vectors_for_test(&store, &root, &[(&photo, unit_vec(0), Vec::new())]).unwrap();

        let args = CliSearchArgs {
            folders: vec![root],
            kind: KindFilter::Images,
            mode: SearchMode::Hybrid,
            sensitivity: Sensitivity::Balanced,
            limit: 10,
            query: "sneakers".to_owned(),
        };
        let (balanced, code) =
            execute_cli_search(&args, Some(&store), None, |_, _, _| Ok(unit_vec(0)));
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(balanced.up_to_date);
        assert_eq!(balanced.folders[0].status, FolderStatus::Indexed);
        assert_eq!(balanced.results.len(), 1);
        assert!(!balanced.results[0].stale);

        let detailed_saved = crate::persist::Saved {
            vision_detail: crate::search::pack::VisionDetail::Detailed,
            ..crate::persist::Saved::default()
        };
        let (detailed, code) =
            execute_cli_search(&args, Some(&store), Some(&detailed_saved), |_, _, _| {
                Ok(unit_vec(0))
            });
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(!detailed.up_to_date);
        assert_eq!(detailed.folders[0].status, FolderStatus::Stale);
        assert_eq!(detailed.folders[0].modified_files, 1);
        assert_eq!(detailed.results.len(), 1);
        assert!(detailed.results[0].stale);
    }

    #[test]
    fn corrupt_index_during_discovery_surfaces_warning_and_marks_not_up_to_date() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root = tmp.path().join("healthy");
        fs::create_dir_all(&root).unwrap();
        let root = explorer::canonical(&root).unwrap();

        let pic = root.join("sneakers.jpg");
        fs::write(&pic, b"\xff\xd8\xff\xe0healthy").unwrap();
        seed_vectors_for_test(&store, &root, &[(&pic, unit_vec(0), Vec::new())]).unwrap();

        let profile = crate::search::resolve_profile(Some(&store), None);
        let healthy_db = crate::search::index::index_path(&store, profile, &root);
        let index_dir = healthy_db.parent().unwrap();

        let incompatible = index_dir.join("legacy-schema.sqlite");
        let legacy_conn = rusqlite::Connection::open(&incompatible).unwrap();
        legacy_conn
            .execute_batch(
                "CREATE TABLE files(path TEXT PRIMARY KEY);
                 CREATE TABLE index_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO index_meta(key, value) VALUES('schema_version', '2');",
            )
            .unwrap();
        drop(legacy_conn);

        let args = CliSearchArgs {
            folders: Vec::new(),
            kind: KindFilter::All,
            mode: SearchMode::Exact,
            sensitivity: Sensitivity::Balanced,
            limit: 10,
            query: "sneakers".to_owned(),
        };
        let (with_legacy, code) = execute_cli_search(&args, Some(&store), None, |_, _, _| {
            unreachable!("exact mode must not invoke semantic encoder")
        });
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(with_legacy.up_to_date);
        assert_eq!(with_legacy.warnings.len(), 0);
        assert_eq!(with_legacy.results.len(), 1);

        let corrupt = index_dir.join("broken.sqlite");
        fs::write(&corrupt, b"not a valid sqlite database").unwrap();
        let (with_corrupt, code) = execute_cli_search(&args, Some(&store), None, |_, _, _| {
            unreachable!("exact mode must not invoke semantic encoder")
        });
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(!with_corrupt.up_to_date);
        assert_eq!(with_corrupt.results.len(), 1);
        assert!(
            with_corrupt
                .warnings
                .iter()
                .any(|w| w.contains("broken.sqlite"))
        );
        assert!(
            !with_corrupt
                .warnings
                .iter()
                .any(|w| w.contains("legacy-schema.sqlite"))
        );
    }

    #[test]
    fn corrupt_embedding_blob_fails_semantic_contract_and_marks_not_up_to_date() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let root = tmp.path().join("damaged");
        fs::create_dir_all(&root).unwrap();
        let root = explorer::canonical(&root).unwrap();

        let pic = root.join("sneakers.jpg");
        fs::write(&pic, b"\xff\xd8\xff\xe0img").unwrap();
        seed_vectors_for_test(&store, &root, &[(&pic, unit_vec(0), Vec::new())]).unwrap();

        let profile = crate::search::resolve_profile(Some(&store), None);
        let db_path = crate::search::index::index_path(&store, profile, &root);
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute("UPDATE files SET vectors = X'010203'", [])
            .unwrap();
        drop(conn);

        let semantic_args = CliSearchArgs {
            folders: vec![root],
            kind: KindFilter::Images,
            mode: SearchMode::Semantic,
            sensitivity: Sensitivity::Balanced,
            limit: 10,
            query: "sneakers".to_owned(),
        };
        let (sem_out, sem_code) =
            execute_cli_search(&semantic_args, Some(&store), None, |_, _, _| {
                Ok(unit_vec(0))
            });
        assert_eq!(sem_code, ExitCode::from(2));
        assert!(!sem_out.semantic_used);
        assert!(!sem_out.up_to_date);
        assert_eq!(sem_out.folders[0].status, FolderStatus::Incomplete);
        assert!(
            sem_out
                .warnings
                .iter()
                .any(|w| w.contains("could not read stored embeddings"))
        );

        let hybrid_args = CliSearchArgs {
            mode: SearchMode::Hybrid,
            ..semantic_args
        };
        let (hyb_out, hyb_code) =
            execute_cli_search(&hybrid_args, Some(&store), None, |_, _, _| Ok(unit_vec(0)));
        assert_eq!(hyb_code, ExitCode::SUCCESS);
        assert!(!hyb_out.semantic_used);
        assert!(!hyb_out.up_to_date);
        assert_eq!(hyb_out.folders[0].status, FolderStatus::Incomplete);
        assert_eq!(hyb_out.results.len(), 1);
        assert_eq!(hyb_out.results[0].path, pic);
    }
}
