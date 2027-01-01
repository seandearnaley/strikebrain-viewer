use std::collections::HashMap;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use explorer::{KindFilter, SizeMetric, StorageFilter, scan_storage};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::commands::dispatch::{issues_under, metadata_to_json, validate_workspace_path};
use crate::commands::matcher::{SearchQuery, rank_commands};
use crate::commands::registry::{CommandCategory, CommandRegistry, SafetyTier};
use crate::metadata;
use crate::persist::{Saved, StateStore};
use crate::search::cli::{CliSearchArgs, execute_cli_search};
use crate::search::{self, SearchMode, Sensitivity};
use crate::stage::load::open_regular;

const MAX_PREVIEW_BYTES: usize = 65_536;
const MAX_PREVIEW_SKIP_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SearchCommandsArgs {
    #[serde(default)]
    pub(crate) query: String,
    #[serde(default)]
    pub(crate) category: Option<String>,
    #[serde(default)]
    pub(crate) max_tier: Option<String>,
    #[serde(default)]
    pub(crate) available_only: bool,
    #[serde(default)]
    pub(crate) limit: Option<usize>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DescribeCommandArgs {
    pub(crate) ids: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReadPreviewArgs {
    pub(crate) path: PathBuf,
    #[serde(default = "default_true")]
    pub(crate) include_text: bool,
    #[serde(default)]
    pub(crate) max_bytes: Option<usize>,
    #[serde(default)]
    pub(crate) start_line: Option<usize>,
}

const fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct QueryLibraryArgs {
    pub(crate) operation: String,
    #[serde(default)]
    pub(crate) query: Option<String>,
    #[serde(default)]
    pub(crate) path: Option<PathBuf>,
    #[serde(default)]
    pub(crate) folder_a: Option<PathBuf>,
    #[serde(default)]
    pub(crate) folder_b: Option<PathBuf>,
    #[serde(default)]
    pub(crate) folders: Vec<PathBuf>,
    #[serde(default)]
    pub(crate) kind: Option<String>,
    #[serde(default)]
    pub(crate) mode: Option<String>,
    #[serde(default)]
    pub(crate) sensitivity: Option<String>,
    #[serde(default)]
    pub(crate) limit: Option<usize>,
}

#[must_use]
pub(crate) fn handle_search_commands(
    args: &SearchCommandsArgs,
    gui_attached: bool,
    allowed_tier: SafetyTier,
) -> Value {
    let reg = CommandRegistry::global();
    let category = args.category.as_deref().and_then(CommandCategory::from_id);
    let requested_max = args
        .max_tier
        .as_deref()
        .and_then(SafetyTier::from_str)
        .unwrap_or(SafetyTier::ReversibleFilesystem);
    let limit = args.limit.unwrap_or(15).clamp(1, 50);

    let is_avail = |spec: &crate::commands::registry::CommandSpec| -> bool {
        if !spec.mcp_exposed || spec.safety_tier > allowed_tier {
            return false;
        }
        gui_attached || spec.offline_capable
    };

    let hits = rank_commands(
        reg.all(),
        &SearchQuery {
            text: &args.query,
            category,
            max_tier: Some(requested_max),
            include_hidden_internal: true,
            mcp_only: true,
            limit: if args.available_only { 200 } else { limit },
        },
        &HashMap::new(),
        is_avail,
    );

    let mut matches = Vec::new();
    for hit in hits {
        let spec = &reg.all()[hit.command_index];
        let avail = is_avail(spec);
        if args.available_only && !avail {
            continue;
        }
        let unavailable_reason = if avail {
            None
        } else if !gui_attached && !spec.offline_capable {
            Some("GUI window is not running (offline read-only mode)".to_owned())
        } else if spec.safety_tier > allowed_tier {
            Some(format!(
                "Requires MCP access tier '{}' (current policy: '{}')",
                spec.safety_tier.as_str(),
                allowed_tier.as_str()
            ))
        } else {
            Some("Interactive only".to_owned())
        };
        let default_key = spec
            .active_default_bindings()
            .first()
            .map(|b| b.keys.to_owned());
        matches.push(json!({
            "id": spec.id,
            "title": spec.title,
            "category": spec.category.id(),
            "summary": spec.summary,
            "safety_tier": spec.safety_tier.as_str(),
            "available_now": avail,
            "unavailable_reason": unavailable_reason,
            "has_params": spec.has_params(),
            "supports_dry_run": spec.supports_dry_run,
            "supports_undo": spec.supports_undo,
            "shortcut": default_key,
        }));
        if matches.len() >= limit {
            break;
        }
    }

    let categories: Vec<Value> = reg
        .category_counts(true)
        .into_iter()
        .map(|(c, count)| json!({ "id": c.id(), "label": c.label(), "count": count }))
        .collect();

    json!({
        "query": args.query,
        "mode": if gui_attached { "live_gui" } else { "offline_read_only" },
        "allowed_tier": allowed_tier.as_str(),
        "total_mcp_commands": reg.all().iter().filter(|s| s.mcp_exposed).count(),
        "returned": matches.len(),
        "categories": categories,
        "matches": matches,
    })
}

#[must_use]
pub(crate) fn handle_describe_command(
    ids: &[String],
    gui_attached: bool,
    allowed_tier: SafetyTier,
) -> Value {
    let reg = CommandRegistry::global();
    let mut described = Vec::new();
    let mut not_found = Vec::new();

    for id in ids.iter().take(10) {
        let Some(spec) = reg.get(id) else {
            not_found.push(id.clone());
            continue;
        };
        let schema = spec.params_schema.map_or_else(
            || json!({ "type": "object", "properties": {}, "additionalProperties": false }),
            |f| f(),
        );
        let avail = spec.mcp_exposed
            && spec.safety_tier <= allowed_tier
            && (gui_attached || spec.offline_capable);
        let bindings: Vec<Value> = spec
            .active_default_bindings()
            .into_iter()
            .map(|b| {
                json!({
                    "keys": b.keys,
                    "context": b.context.label(),
                })
            })
            .collect();
        described.push(json!({
            "id": spec.id,
            "title": spec.title,
            "category": spec.category.id(),
            "summary": spec.summary,
            "keywords": spec.keywords,
            "safety_tier": spec.safety_tier.as_str(),
            "mcp_exposed": spec.mcp_exposed,
            "offline_capable": spec.offline_capable,
            "available_now": avail,
            "supports_undo": spec.supports_undo,
            "supports_dry_run": spec.supports_dry_run,
            "default_bindings": bindings,
            "params_schema": schema,
        }));
    }

    json!({
        "commands": described,
        "not_found": not_found,
    })
}

#[must_use]
pub(crate) fn catalog_resource(gui_attached: bool, allowed_tier: SafetyTier) -> Value {
    let reg = CommandRegistry::global();
    let mut by_category = serde_json::Map::new();
    for cat in CommandCategory::all() {
        let list: Vec<Value> = reg
            .all()
            .iter()
            .filter(|s| s.mcp_exposed && s.category == *cat)
            .map(|s| {
                json!({
                    "id": s.id,
                    "title": s.title,
                    "safety_tier": s.safety_tier.as_str(),
                    "has_params": s.has_params(),
                    "available_now": s.safety_tier <= allowed_tier && (gui_attached || s.offline_capable),
                })
            })
            .collect();
        if !list.is_empty() {
            by_category.insert(cat.id().to_owned(), Value::Array(list));
        }
    }
    json!({
        "mode": if gui_attached { "live_gui" } else { "offline_read_only" },
        "allowed_tier": allowed_tier.as_str(),
        "categories": by_category,
    })
}

fn read_text_from_line(
    file: std::fs::File,
    start_line: usize,
    max_bytes: usize,
    cancel: &AtomicBool,
) -> Result<Option<(String, bool)>, String> {
    let mut reader = BufReader::new(file);
    let mut lines_before = start_line - 1;
    let mut skipped = 0;
    let mut bytes = Vec::new();
    while bytes.len() <= max_bytes {
        if cancel.load(Ordering::Relaxed) {
            return Err("Request cancelled".to_owned());
        }
        if skipped > MAX_PREVIEW_SKIP_BYTES {
            return Err(format!(
                "Line {start_line} is too far into the file to preview"
            ));
        }
        let buffered = reader
            .fill_buf()
            .map_err(|err| format!("Read error: {err}"))?;
        if buffered.is_empty() {
            break;
        }
        let used = if lines_before > 0 {
            let newline = buffered.iter().position(|&byte| byte == b'\n');
            lines_before -= usize::from(newline.is_some());
            let line = newline.map_or(buffered.len(), |at| at + 1);
            skipped += line;
            line
        } else {
            let wanted = buffered.len().min(max_bytes + 1 - bytes.len());
            bytes.extend_from_slice(&buffered[..wanted]);
            wanted
        };
        if buffered[..used].contains(&0) {
            return Ok(None);
        }
        reader.consume(used);
    }
    let truncated = bytes.len() > max_bytes;
    bytes.truncate(max_bytes);
    if let Err(err) = std::str::from_utf8(&bytes)
        && truncated
        && err.error_len().is_none()
    {
        bytes.truncate(err.valid_up_to());
    }
    Ok(String::from_utf8(bytes).ok().map(|text| (text, truncated)))
}

pub(crate) fn handle_read_file_preview(
    args: &ReadPreviewArgs,
    allowed_roots: &[PathBuf],
    cancel: &AtomicBool,
) -> Result<Value, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Request cancelled".to_owned());
    }
    let target =
        validate_workspace_path(&args.path, allowed_roots, false).map_err(|e| e.to_string())?;

    let meta_link = std::fs::symlink_metadata(&target)
        .map_err(|e| format!("Could not stat '{}': {e}", target.display()))?;
    if !meta_link.file_type().is_file() {
        return Err(format!(
            "Target '{}' is not a regular file",
            target.display()
        ));
    }

    let inspected = metadata::inspect_file(&target, cancel).map(|m| metadata_to_json(&m));
    if cancel.load(Ordering::Relaxed) {
        return Err("Request cancelled".to_owned());
    }

    let max_bytes = args
        .max_bytes
        .unwrap_or(16_384)
        .clamp(256, MAX_PREVIEW_BYTES);
    let start_line = args.start_line.unwrap_or(1).max(1);
    let mut text_preview: Option<Value> = None;

    if args.include_text {
        let Some((file, _)) = open_regular(&target)
            .map_err(|e| format!("Could not open regular file '{}': {e}", target.display()))?
        else {
            return Err(format!(
                "Target '{}' is not a regular file",
                target.display()
            ));
        };
        if let Some((text, truncated)) = read_text_from_line(file, start_line, max_bytes, cancel)? {
            let lines: Vec<&str> = text.lines().collect();
            text_preview = Some(json!({
                "start_line": start_line,
                "line_count": lines.len(),
                "truncated": truncated,
                "content": lines.join("\n"),
            }));
        }
    }

    Ok(json!({
        "path": target,
        "size_bytes": meta_link.len(),
        "metadata": inspected,
        "text": text_preview,
    }))
}

#[expect(
    clippy::too_many_lines,
    reason = "dispatches the library query operations across search, similarity, storage, and index status"
)]
pub(crate) fn run_library_query(
    args: &QueryLibraryArgs,
    allowed_roots: &[PathBuf],
    store_dir: Option<&Path>,
    saved: Option<&Saved>,
    mode_label: &str,
    cancel: &AtomicBool,
) -> Result<Value, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Request cancelled".to_owned());
    }
    let profile = search::resolve_profile(store_dir, saved.and_then(|s| s.model_profile));
    let limit = args.limit.unwrap_or(20).clamp(1, 200);

    match args.operation.as_str() {
        "hybrid_search" | "search" => {
            let query = args
                .query
                .as_deref()
                .map(str::trim)
                .filter(|q| !q.is_empty())
                .ok_or_else(|| "hybrid_search requires a non-empty `query`".to_owned())?;
            let folders = if args.folders.is_empty() {
                allowed_roots.to_vec()
            } else {
                args.folders
                    .iter()
                    .map(|p| validate_workspace_path(p, allowed_roots, false))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| e.to_string())?
            };
            if folders.is_empty() {
                return Err("No workspace folders are currently open".to_owned());
            }
            let cli_args = CliSearchArgs {
                folders,
                kind: parse_kind_opt(args.kind.as_deref())?,
                mode: parse_mode_opt(args.mode.as_deref())?,
                sensitivity: parse_sensitivity_opt(args.sensitivity.as_deref())?,
                limit,
                query: query.to_owned(),
            };
            if cancel.load(Ordering::Relaxed) {
                return Err("Request cancelled".to_owned());
            }
            let (output, _) = execute_cli_search(
                &cli_args,
                store_dir,
                saved,
                search::backend::encode_query_read_only,
            );
            if cancel.load(Ordering::Relaxed) {
                return Err("Request cancelled".to_owned());
            }
            let mut val = serde_json::to_value(output).map_err(|e| e.to_string())?;
            if let Some(obj) = val.as_object_mut() {
                obj.insert("server_mode".to_owned(), json!(mode_label));
            }
            Ok(val)
        }
        "find_similar" | "related" => {
            let raw = args
                .path
                .as_deref()
                .ok_or_else(|| format!("{} requires `path`", args.operation))?;
            let target =
                validate_workspace_path(raw, allowed_roots, false).map_err(|e| e.to_string())?;
            let store = store_dir.ok_or_else(|| "No search index store configured".to_owned())?;
            if cancel.load(Ordering::Relaxed) {
                return Err("Request cancelled".to_owned());
            }
            let hits = search::slab_cache::related_hits(
                store,
                profile,
                allowed_roots,
                &target,
                Sensitivity::Balanced.similar_min_score(),
                limit,
            )
            .unwrap_or_default();
            if cancel.load(Ordering::Relaxed) {
                return Err("Request cancelled".to_owned());
            }
            Ok(json!({
                "server_mode": mode_label,
                "target": target,
                "profile": profile.id(),
                "results": hits.into_iter().map(|h| json!({
                    "path": h.path,
                    "kind": format!("{:?}", h.kind).to_ascii_lowercase(),
                    "similarity_pct": h.provenance.score_pct,
                })).collect::<Vec<_>>(),
            }))
        }
        "storage_summary" => {
            let target = match args.path.as_deref() {
                Some(p) => {
                    validate_workspace_path(p, allowed_roots, false).map_err(|e| e.to_string())?
                }
                None => allowed_roots.first().cloned().ok_or_else(|| {
                    "No workspace folder available for storage analysis".to_owned()
                })?,
            };
            let report = scan_storage(&target, cancel, None).map_err(|e| e.to_string())?;
            let root = report.node(explorer::StorageId::ROOT);
            let exts = report.extensions_filtered(SizeMetric::Allocated, &StorageFilter::default());
            Ok(json!({
                "server_mode": mode_label,
                "folder": target,
                "logical_bytes": root.size.logical,
                "allocated_bytes": root.size.allocated,
                "file_count": root.files,
                "dir_count": root.folders,
                "unreadable_entries": report.unreadable_count(),
                "top_extensions": exts.into_iter().take(15).map(|(e, sz)| json!({
                    "extension": e.ext,
                    "files": e.files,
                    "logical_bytes": sz.logical,
                    "allocated_bytes": sz.allocated,
                })).collect::<Vec<_>>(),
                "top_files": report.top_files(SizeMetric::Allocated).iter().take(15).map(|f| json!({
                    "path": report.top_file_path(f),
                    "logical_bytes": f.size.logical,
                    "allocated_bytes": f.size.allocated,
                })).collect::<Vec<_>>(),
            }))
        }
        "compare_folders" => {
            let raw_a = args
                .folder_a
                .as_deref()
                .ok_or_else(|| "compare_folders requires `folder_a`".to_owned())?;
            let raw_b = args
                .folder_b
                .as_deref()
                .ok_or_else(|| "compare_folders requires `folder_b`".to_owned())?;
            let a =
                validate_workspace_path(raw_a, allowed_roots, false).map_err(|e| e.to_string())?;
            let b =
                validate_workspace_path(raw_b, allowed_roots, false).map_err(|e| e.to_string())?;
            let store = store_dir.ok_or_else(|| "No search index store configured".to_owned())?;
            if cancel.load(Ordering::Relaxed) {
                return Err("Request cancelled".to_owned());
            }
            let items_a =
                search::slab_cache::centroids_for_scope(store, profile, allowed_roots, &a)
                    .map_err(|e| e.to_string())?;
            if cancel.load(Ordering::Relaxed) {
                return Err("Request cancelled".to_owned());
            }
            let items_b =
                search::slab_cache::centroids_for_scope(store, profile, allowed_roots, &b)
                    .map_err(|e| e.to_string())?;
            if items_a.is_empty() || items_b.is_empty() {
                return Err("Both folders must be semantically indexed to compare".to_owned());
            }
            let diff = search::diff::compare_folder_centroids(
                a,
                &items_a,
                b,
                &items_b,
                limit.min(25),
                cancel,
            )
            .ok_or_else(|| "Comparison cancelled".to_owned())?;
            Ok(json!({
                "server_mode": mode_label,
                "folder_a": diff.folder_a,
                "folder_b": diff.folder_b,
                "overlap_pct": diff.overlap_pct,
                "gaps_in_b_total": diff.gaps_in_b.total,
                "gaps_in_a_total": diff.gaps_in_a.total,
            }))
        }
        "index_status" => {
            let store = store_dir;
            let model_installed = store.is_some_and(|s| search::installed(s, profile));
            let media_installed = store.is_some_and(|s| search::media_installed(s, profile));
            let stored: Vec<_> = store
                .and_then(|s| search::catalog(s, profile).ok())
                .unwrap_or_default()
                .into_iter()
                .filter(|entry| {
                    let entry_canon =
                        explorer::canonical(&entry.path).unwrap_or_else(|_| entry.path.clone());
                    allowed_roots.iter().any(|root| {
                        let root_canon = explorer::canonical(root).unwrap_or_else(|_| root.clone());
                        entry_canon.starts_with(&root_canon)
                    })
                })
                .collect();
            Ok(json!({
                "server_mode": mode_label,
                "profile": profile.id(),
                "model_installed": model_installed,
                "media_installed": media_installed,
                "workspace_roots": allowed_roots,
                "stored_indexes": stored.into_iter().map(|entry| json!({
                    "root": entry.path,
                    "label": entry.label,
                    "bytes": entry.bytes,
                    "indexed_count": entry.indexed_count,
                })).collect::<Vec<_>>(),
            }))
        }
        "index_issues" => {
            let store = store_dir.ok_or_else(|| "No search index store configured".to_owned())?;
            let targets: Vec<PathBuf> = match args.path.as_deref() {
                Some(p) => vec![
                    validate_workspace_path(p, allowed_roots, false).map_err(|e| e.to_string())?,
                ],
                None => allowed_roots.to_vec(),
            };
            let out = issues_under(store, profile, &targets, limit)?;
            Ok(json!({
                "server_mode": mode_label,
                "count": out.len(),
                "issues": out,
            }))
        }
        "smart_views" => {
            let views = saved.map_or(&[][..], |s| s.smart_views.as_slice());
            Ok(json!({
                "server_mode": mode_label,
                "smart_views": views.iter().map(|sv| json!({
                    "id": sv.id,
                    "name": sv.name,
                    "query": sv.query,
                    "mode": sv.mode,
                    "sensitivity": sv.sensitivity,
                })).collect::<Vec<_>>(),
            }))
        }
        "concepts" => {
            let concepts = saved.map_or(&[][..], |s| s.concepts.as_slice());
            Ok(json!({
                "server_mode": mode_label,
                "concepts": concepts.iter().map(|c| json!({
                    "id": c.id,
                    "name": c.name,
                    "positives": c.positives.len(),
                    "negatives": c.negatives.len(),
                    "trained": !c.weights.is_empty(),
                })).collect::<Vec<_>>(),
            }))
        }
        other => Err(format!("Unsupported query_library operation: '{other}'")),
    }
}

#[must_use]
pub(crate) fn offline_state_snapshot(
    saved: Option<&Saved>,
    store_dir: Option<&Path>,
    roots: &[PathBuf],
) -> Value {
    let profile = search::resolve_profile(store_dir, saved.and_then(|s| s.model_profile));
    json!({
        "capabilities": {
            "mode": "offline_read_only",
            "gui_attached": false,
            "available_tiers": ["read_only"],
            "note": "GUI window is not running. query_library, read_file_preview, command directory discovery, and index resources are active; UI navigation and file organization commands require the running GUI with MCP enabled.",
            "total_commands": CommandRegistry::global().all().len(),
        },
        "workspace": {
            "open_folders": roots,
            "show_ignored": saved.is_some_and(|s| s.view.show_ignored),
        },
        "indexes": {
            "profile": profile.id(),
            "model_installed": store_dir.is_some_and(|s| search::installed(s, profile)),
            "media_installed": store_dir.is_some_and(|s| search::media_installed(s, profile)),
        },
    })
}

#[must_use]
pub(crate) fn offline_roots(saved: Option<&Saved>, store_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(s) = saved {
        for f in &s.view.folders {
            roots.push(explorer::canonical(&f.path).unwrap_or_else(|_| f.path.clone()));
        }
    }
    if roots.is_empty()
        && let Some(store) = store_dir
    {
        let profile = search::resolve_profile(Some(store), saved.and_then(|s| s.model_profile));
        if let Ok(entries) = search::catalog(store, profile) {
            for entry in entries {
                roots.push(explorer::canonical(&entry.path).unwrap_or(entry.path));
            }
        }
    }
    roots.sort();
    roots.dedup();
    roots
}

#[must_use]
pub(crate) fn load_offline_context() -> (Option<Saved>, Option<PathBuf>, Vec<PathBuf>) {
    let state_store = StateStore::in_config_dir();
    let saved = state_store.as_ref().and_then(StateStore::peek);
    let search_dir = search::store(state_store.as_ref());
    let roots = offline_roots(saved.as_ref(), search_dir.as_deref());
    (saved, search_dir, roots)
}

fn parse_kind_opt(raw: Option<&str>) -> Result<KindFilter, String> {
    match raw.map(str::to_ascii_lowercase).as_deref() {
        None | Some("all") => Ok(KindFilter::All),
        Some("image" | "images") => Ok(KindFilter::Images),
        Some("audio") => Ok(KindFilter::Audio),
        Some("video" | "videos") => Ok(KindFilter::Video),
        Some("text" | "doc" | "docs") => Ok(KindFilter::Text),
        Some(other) => Err(format!("Invalid kind '{other}'")),
    }
}

fn parse_mode_opt(raw: Option<&str>) -> Result<SearchMode, String> {
    match raw.map(str::to_ascii_lowercase).as_deref() {
        None | Some("hybrid") => Ok(SearchMode::Hybrid),
        Some("semantic") => Ok(SearchMode::Semantic),
        Some("exact") => Ok(SearchMode::Exact),
        Some(other) => Err(format!("Invalid mode '{other}'")),
    }
}

fn parse_sensitivity_opt(raw: Option<&str>) -> Result<Sensitivity, String> {
    match raw.map(str::to_ascii_lowercase).as_deref() {
        None | Some("balanced") => Ok(Sensitivity::Balanced),
        Some("broad") => Ok(Sensitivity::Broad),
        Some("strict") => Ok(Sensitivity::Strict),
        Some(other) => Err(format!("Invalid sensitivity '{other}'")),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::{
        QueryLibraryArgs, ReadPreviewArgs, SearchCommandsArgs, handle_describe_command,
        handle_read_file_preview, handle_search_commands, run_library_query,
    };
    use crate::commands::registry::SafetyTier;

    #[test]
    fn search_and_describe_expose_schemas_and_respect_offline_availability() {
        let search = handle_search_commands(
            &SearchCommandsArgs {
                query: "atlas compass".to_owned(),
                category: None,
                max_tier: None,
                available_only: false,
                limit: Some(5),
            },
            false,
            SafetyTier::ReadOnly,
        );
        let matches = search["matches"].as_array().unwrap();
        assert_ne!(matches.len(), 0);
        assert_eq!(matches[0]["id"], "atlas.set_compass_axes");
        assert_eq!(matches[0]["available_now"], false);

        let desc = handle_describe_command(
            &[
                "atlas.set_compass_axes".to_owned(),
                "missing.cmd".to_owned(),
            ],
            true,
            SafetyTier::UiNavigation,
        );
        assert_eq!(desc["commands"].as_array().unwrap().len(), 1);
        assert_eq!(desc["commands"][0]["available_now"], true);
        assert!(desc["commands"][0]["params_schema"]["properties"]["x_neg"].is_object());
        assert_eq!(desc["not_found"][0], "missing.cmd");
    }

    fn preview(text: &str, start_line: usize, max_bytes: usize) -> serde_json::Value {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let path = root.join("notes.txt");
        std::fs::write(&path, text).unwrap();
        handle_read_file_preview(
            &ReadPreviewArgs {
                path,
                include_text: true,
                max_bytes: Some(max_bytes),
                start_line: Some(start_line),
            },
            &[root],
            &AtomicBool::new(false),
        )
        .unwrap()["text"]
            .clone()
    }

    #[test]
    fn a_preview_cut_inside_a_character_keeps_the_text_before_it() {
        let text = preview(&format!("a{}", "é".repeat(400)), 1, 256);
        assert_eq!(text["content"], format!("a{}", "é".repeat(127)));
        assert_eq!(text["truncated"], true);
    }

    #[test]
    fn a_preview_starts_at_a_line_past_its_byte_limit() {
        let lines: Vec<String> = (1..=2_000).map(|n| format!("line {n}")).collect();
        let text = preview(&lines.join("\n"), 1_999, 256);
        assert_eq!(text["content"], "line 1999\nline 2000");
        assert_eq!(text["truncated"], false);

        let past_the_end = preview("one\ntwo\n", 9, 256);
        assert_eq!(past_the_end["line_count"], 0);

        let binary_before_the_line = preview("a\0b\ntwo\n", 2, 256);
        assert!(binary_before_the_line.is_null());
    }

    fn issue_query(path: Option<std::path::PathBuf>) -> QueryLibraryArgs {
        QueryLibraryArgs {
            operation: "index_issues".to_owned(),
            query: None,
            path,
            folder_a: None,
            folder_b: None,
            folders: Vec::new(),
            kind: None,
            mode: None,
            sensitivity: None,
            limit: None,
        }
    }

    #[test]
    fn index_issues_answer_for_a_subfolder_and_report_a_broken_store() {
        let files = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let root = explorer::canonical(files.path()).unwrap();
        let broken = root.join("sub").join("broken.png");
        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::create_dir(root.join("other")).unwrap();
        std::fs::write(&broken, "not a picture").unwrap();
        crate::search::seed_failure_for_test(store.path(), &root, &broken).unwrap();

        let issues = |store: &std::path::Path, path| {
            run_library_query(
                &issue_query(path),
                std::slice::from_ref(&root),
                Some(store),
                None,
                "live_gui",
                &AtomicBool::new(false),
            )
        };
        let count = |path| issues(store.path(), path).unwrap()["count"].clone();
        assert_eq!(count(None), 1);
        assert_eq!(count(Some(root.join("sub"))), 1);
        assert_eq!(count(Some(broken.clone())), 1);
        assert_eq!(count(Some(root.join("other"))), 0);

        let unreadable = tempfile::tempdir().unwrap();
        let profile = crate::search::resolve_profile(Some(unreadable.path()), None);
        let index = crate::search::index_path(unreadable.path(), profile, &root);
        let folder = index.parent().unwrap();
        std::fs::create_dir_all(folder.parent().unwrap()).unwrap();
        std::fs::write(folder, "a file where the folder goes").unwrap();
        issues(unreadable.path(), None).unwrap_err();
    }

    #[test]
    fn read_file_preview_blocks_paths_outside_workspace_roots() {
        let root_dir = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(root_dir.path()).unwrap();
        let inside = root.join("hello.txt");
        let outside = explorer::canonical(outside_dir.path())
            .unwrap()
            .join("secret.txt");
        std::fs::write(&inside, "line 1\nline 2\nline 3\n").unwrap();
        std::fs::write(&outside, "secret").unwrap();

        let stop = AtomicBool::new(false);
        let ok = handle_read_file_preview(
            &ReadPreviewArgs {
                path: inside.clone(),
                include_text: true,
                max_bytes: Some(4096),
                start_line: Some(2),
            },
            std::slice::from_ref(&root),
            &stop,
        )
        .unwrap();
        assert_eq!(ok["text"]["content"], "line 2\nline 3");

        let denied = handle_read_file_preview(
            &ReadPreviewArgs {
                path: outside,
                include_text: true,
                max_bytes: Some(4096),
                start_line: Some(1),
            },
            std::slice::from_ref(&root),
            &stop,
        )
        .unwrap_err();
        assert!(denied.contains("outside currently open workspace folders"));

        let cancelled = AtomicBool::new(true);
        let preview_cancelled = handle_read_file_preview(
            &ReadPreviewArgs {
                path: inside,
                include_text: true,
                max_bytes: Some(4096),
                start_line: Some(1),
            },
            std::slice::from_ref(&root),
            &cancelled,
        )
        .unwrap_err();
        assert!(preview_cancelled.contains("cancelled"));

        let query_cancelled = run_library_query(
            &QueryLibraryArgs {
                operation: "storage_summary".to_owned(),
                query: None,
                path: Some(root.clone()),
                folder_a: None,
                folder_b: None,
                folders: Vec::new(),
                kind: None,
                mode: None,
                sensitivity: None,
                limit: Some(10),
            },
            &[root],
            None,
            None,
            "live_gui",
            &cancelled,
        )
        .unwrap_err();
        assert!(query_cancelled.to_ascii_lowercase().contains("cancel"));

        let empty_search = run_library_query(
            &QueryLibraryArgs {
                operation: "hybrid_search".to_owned(),
                query: Some("anything".to_owned()),
                path: None,
                folder_a: None,
                folder_b: None,
                folders: Vec::new(),
                kind: None,
                mode: None,
                sensitivity: None,
                limit: Some(10),
            },
            &[],
            None,
            None,
            "live_gui",
            &stop,
        )
        .unwrap_err();
        assert!(empty_search.contains("No workspace folders"));
    }
}
