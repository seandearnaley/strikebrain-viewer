use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

use explorer::{Kind, NodeId, Tree};

use super::backend::WIDTH;
use super::slab::{VectorSlab, centroid_unit_f32, dot, similarity_pct};
use super::{SearchSettings, actor, encoder, pack};

pub(crate) const MAX_SUGGESTIONS: usize = 5;
pub(crate) const MAX_ON_DEMAND_SOURCES: usize = 8;
const MIN_SUGGESTION_SCORE: f32 = 0.25;
const CENTROID_WEIGHT: f32 = 0.55;
const TOP3_WEIGHT: f32 = 0.45;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CandidateDir {
    pub abs_path: PathBuf,
    pub name: String,
    pub parent_display: String,
    pub search_text: String,
    pub direct_files: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DestinationSuggestion {
    pub dir_index: usize,
    #[cfg(test)]
    pub score: f32,
    pub display_percent: u8,
    pub indexed_files: usize,
    pub top_exemplar: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct FilerOutcome {
    pub suggestions: Vec<DestinationSuggestion>,
    #[cfg(test)]
    pub analyzed_sources: usize,
    pub missing_sources: Vec<PathBuf>,
}

pub(crate) fn collect_candidate_dirs(tree: &Tree, sources: &[PathBuf]) -> Vec<CandidateDir> {
    let shared_parent = common_immediate_parent(sources);
    let source_set: HashSet<&Path> = sources.iter().map(PathBuf::as_path).collect();
    let mut out = Vec::new();
    let mut seen_dirs = HashSet::new();
    if tree.is_joined() {
        for &top in tree.children(NodeId::ROOT) {
            if tree.kind(top) != Kind::Dir {
                continue;
            }
            let root = tree.abs_path(top);
            if !root.is_absolute() {
                continue;
            }
            collect_subtree(
                tree,
                top,
                top,
                tree.name(top),
                &source_set,
                shared_parent,
                &mut seen_dirs,
                &mut out,
            );
        }
    } else if tree.kind(NodeId::ROOT) == Kind::Dir {
        let root = tree.abs_path(NodeId::ROOT);
        if root.is_absolute() {
            collect_subtree(
                tree,
                NodeId::ROOT,
                NodeId::ROOT,
                tree.name(NodeId::ROOT),
                &source_set,
                shared_parent,
                &mut seen_dirs,
                &mut out,
            );
        }
    }
    out
}

#[expect(
    clippy::too_many_arguments,
    reason = "recursive tree walk tracks root display name, exclusions, deduplication set, and output buffer"
)]
fn collect_subtree(
    tree: &Tree,
    top: NodeId<'_>,
    node: NodeId<'_>,
    root_name: &str,
    source_set: &HashSet<&Path>,
    shared_parent: Option<&Path>,
    seen_dirs: &mut HashSet<PathBuf>,
    out: &mut Vec<CandidateDir>,
) {
    let abs_path = tree.abs_path(node);
    if is_blocked_destination(&abs_path, source_set) {
        return;
    }
    if shared_parent != Some(abs_path.as_path()) && seen_dirs.insert(abs_path.clone()) {
        let name = tree.name(node).to_owned();
        let (parent_display, search_text) = if node == top {
            let parent = abs_path
                .parent()
                .map_or_default(|p| p.display().to_string());
            (parent, explorer::lowercase(&name))
        } else {
            let rel = tree.path_from(top, node);
            let parent_display = match rel.rsplit_once('/') {
                Some((prefix, _)) => format!("{root_name} / {}", prefix.replace('/', " / ")),
                None => root_name.to_owned(),
            };
            let search = explorer::lowercase(&format!("{root_name} {rel}"));
            (parent_display, search)
        };
        let direct_files = tree
            .children(node)
            .iter()
            .filter(|&&child| tree.is_file(child))
            .count();
        out.push(CandidateDir {
            abs_path,
            name,
            parent_display,
            search_text,
            direct_files,
        });
    }
    for &child in tree.children(node) {
        if tree.kind(child) == Kind::Dir {
            collect_subtree(
                tree,
                top,
                child,
                root_name,
                source_set,
                shared_parent,
                seen_dirs,
                out,
            );
        }
    }
}

fn common_immediate_parent(sources: &[PathBuf]) -> Option<&Path> {
    let first = sources.first()?.parent()?;
    sources
        .iter()
        .all(|p| p.parent() == Some(first))
        .then_some(first)
}

fn is_blocked_destination(dest: &Path, source_set: &HashSet<&Path>) -> bool {
    dest.ancestors()
        .any(|ancestor| source_set.contains(ancestor))
}

struct DirAccum {
    sum: [f32; WIDTH],
    count: usize,
    top3: [f32; 3],
    best_sim: f32,
    best_name: Option<String>,
}

impl Default for DirAccum {
    fn default() -> Self {
        Self {
            sum: [0.0; WIDTH],
            count: 0,
            top3: [f32::NEG_INFINITY; 3],
            best_sim: f32::NEG_INFINITY,
            best_name: None,
        }
    }
}

impl DirAccum {
    fn push(&mut self, vec: &[f32; WIDTH], sim: f32, file_name: Option<&str>) {
        for (acc, &v) in self.sum.iter_mut().zip(vec) {
            *acc += v;
        }
        self.count += 1;
        if sim > self.top3[0] {
            self.top3[2] = self.top3[1];
            self.top3[1] = self.top3[0];
            self.top3[0] = sim;
        } else if sim > self.top3[1] {
            self.top3[2] = self.top3[1];
            self.top3[1] = sim;
        } else if sim > self.top3[2] {
            self.top3[2] = sim;
        }
        if sim > self.best_sim {
            self.best_sim = sim;
            self.best_name = file_name.map(ToOwned::to_owned);
        }
    }
}

pub(crate) fn rank_from_slabs(
    sources: &[PathBuf],
    candidates: &[CandidateDir],
    slabs: &[Arc<RwLock<VectorSlab>>],
    extra_source_vecs: &[(PathBuf, Vec<f32>)],
) -> FilerOutcome {
    if sources.is_empty() || candidates.is_empty() || slabs.is_empty() {
        return FilerOutcome {
            suggestions: Vec::new(),
            #[cfg(test)]
            analyzed_sources: 0,
            missing_sources: sources.to_vec(),
        };
    }

    let (query_vec, analyzed_sources, missing_sources) =
        build_source_query(sources, slabs, extra_source_vecs);
    #[cfg(not(test))]
    let _ = analyzed_sources;
    let Some(query_vec) = query_vec else {
        return FilerOutcome {
            suggestions: Vec::new(),
            #[cfg(test)]
            analyzed_sources: 0,
            missing_sources,
        };
    };

    let candidate_index: HashMap<&Path, usize> = candidates
        .iter()
        .enumerate()
        .map(|(ix, cand)| (cand.abs_path.as_path(), ix))
        .collect();
    let source_set: HashSet<&Path> = sources.iter().map(PathBuf::as_path).collect();
    let mut accumulators: HashMap<usize, DirAccum> = HashMap::new();

    for slab_lock in slabs {
        let slab = slab_lock.read().unwrap_or_else(PoisonError::into_inner);
        slab.visit_centroids(|path, _kind, centroid| {
            if is_source_path(path, &source_set) {
                return;
            }
            let Some(parent) = path.parent() else {
                return;
            };
            let Some(&dir_index) = candidate_index.get(parent) else {
                return;
            };
            let sim = dot(&query_vec, centroid).clamp(-1.0, 1.0);
            let file_name = path.file_name().and_then(|n| n.to_str());
            accumulators
                .entry(dir_index)
                .or_default()
                .push(centroid, sim, file_name);
        });
    }

    let mut ranked: Vec<(f32, DestinationSuggestion)> = accumulators
        .into_iter()
        .filter_map(|(dir_index, mut acc)| {
            if acc.count == 0 || !normalize_in_place(&mut acc.sum) {
                return None;
            }
            let centroid_sim = dot(&query_vec, &acc.sum).clamp(0.0, 1.0);
            let top_k = acc.count.min(3);
            let top_sum: f32 = acc.top3[..top_k].iter().map(|&s| s.clamp(0.0, 1.0)).sum();
            #[expect(clippy::cast_precision_loss, reason = "top_k is at most 3")]
            let top_mean = top_sum / (top_k as f32);
            let score = (CENTROID_WEIGHT * centroid_sim + TOP3_WEIGHT * top_mean).clamp(0.0, 1.0);
            if score < MIN_SUGGESTION_SCORE {
                return None;
            }
            #[expect(
                clippy::cast_precision_loss,
                reason = "folder count is used only as a bounded smoothing weight"
            )]
            let count_f = acc.count as f32;
            let confidence = 0.90 + 0.10 * (count_f / (count_f + 2.0));
            let rank_key = score * confidence;
            Some((
                rank_key,
                DestinationSuggestion {
                    dir_index,
                    #[cfg(test)]
                    score,
                    display_percent: similarity_pct(score),
                    indexed_files: acc.count,
                    top_exemplar: acc.best_name,
                },
            ))
        })
        .collect();

    ranked.sort_by(|(a_rank, a), (b_rank, b)| {
        b_rank
            .total_cmp(a_rank)
            .then_with(|| b.indexed_files.cmp(&a.indexed_files))
            .then_with(|| {
                candidates[a.dir_index]
                    .abs_path
                    .cmp(&candidates[b.dir_index].abs_path)
            })
    });
    ranked.truncate(MAX_SUGGESTIONS);

    FilerOutcome {
        suggestions: ranked.into_iter().map(|(_, s)| s).collect(),
        #[cfg(test)]
        analyzed_sources,
        missing_sources,
    }
}

fn build_source_query(
    sources: &[PathBuf],
    slabs: &[Arc<RwLock<VectorSlab>>],
    extra_source_vecs: &[(PathBuf, Vec<f32>)],
) -> (Option<[f32; WIDTH]>, usize, Vec<PathBuf>) {
    let extra_map: HashMap<&Path, &[f32]> = extra_source_vecs
        .iter()
        .map(|(p, v)| (p.as_path(), v.as_slice()))
        .collect();

    let mut pooled = [0.0_f32; WIDTH];
    let mut analyzed = 0_usize;
    let mut unresolved_indices = Vec::new();

    for (ix, src) in sources.iter().enumerate() {
        let direct = slabs.iter().find_map(|lock| {
            let slab = lock.read().unwrap_or_else(PoisonError::into_inner);
            slab.centroid_for(src)
        });
        if let Some(vec) = direct {
            add_vec(&mut pooled, &vec);
            analyzed += 1;
            continue;
        }
        if let Some(&raw) = extra_map.get(src.as_path())
            && let Some(unit) = unit_from_packed(raw)
        {
            add_vec(&mut pooled, &unit);
            analyzed += 1;
            continue;
        }
        unresolved_indices.push(ix);
    }

    let mut missing = Vec::new();
    if !unresolved_indices.is_empty() {
        let unresolved_map: HashMap<&Path, usize> = unresolved_indices
            .iter()
            .map(|&ix| (sources[ix].as_path(), ix))
            .collect();
        let mut dir_sums: HashMap<usize, ([f32; WIDTH], usize)> = HashMap::new();
        for slab_lock in slabs {
            let slab = slab_lock.read().unwrap_or_else(PoisonError::into_inner);
            slab.visit_centroids(|path, _kind, centroid| {
                for ancestor in path.ancestors() {
                    if let Some(&ix) = unresolved_map.get(ancestor) {
                        let entry = dir_sums.entry(ix).or_insert(([0.0; WIDTH], 0));
                        add_vec(&mut entry.0, centroid);
                        entry.1 += 1;
                    }
                }
            });
        }
        for ix in unresolved_indices {
            if let Some((mut sum, count)) = dir_sums.remove(&ix)
                && count > 0
                && normalize_in_place(&mut sum)
            {
                add_vec(&mut pooled, &sum);
                analyzed += 1;
            } else {
                missing.push(sources[ix].clone());
            }
        }
    }

    if analyzed == 0 || !normalize_in_place(&mut pooled) {
        return (None, 0, missing);
    }
    (Some(pooled), analyzed, missing)
}

pub(crate) fn encode_unindexed_sources(
    store: &Path,
    settings: SearchSettings,
    paths: &[PathBuf],
    cancel: &Arc<AtomicBool>,
) -> Vec<(PathBuf, Vec<f32>)> {
    if paths.is_empty()
        || cancel.load(Ordering::Relaxed)
        || !pack::installed_for(store, settings.profile)
    {
        return Vec::new();
    }
    let Ok(_lease) = pack::lease(store) else {
        return Vec::new();
    };
    let actor = actor::for_store(store, settings);
    let media_enabled =
        settings.media_enabled && pack::media_installed_for(store, settings.profile);
    let mut encoded = Vec::new();
    for path in paths.iter().take(MAX_ON_DEMAND_SOURCES) {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if let Ok(vecs) =
            encoder::encode_seed_vectors(&actor, path, settings, media_enabled, cancel)
            && !vecs.is_empty()
        {
            encoded.push((path.clone(), vecs));
        }
    }
    encoded
}

pub(crate) fn fuzzy_filter_dirs(
    query: &str,
    candidates: &[CandidateDir],
    semantic_scores: &HashMap<usize, u8>,
) -> Vec<usize> {
    let trimmed = explorer::lowercase(query.trim());
    if trimmed.is_empty() {
        return (0..candidates.len()).collect();
    }
    let terms: Vec<&str> = trimmed.split_ascii_whitespace().collect();
    let first = terms[0];
    let mut matches: Vec<(u8, u8, usize, usize)> = candidates
        .iter()
        .enumerate()
        .filter_map(|(ix, cand)| {
            let lower_name = explorer::lowercase(&cand.name);
            let all_in_search = terms
                .iter()
                .all(|term| cand.search_text.contains(term) || lower_name.contains(term));
            if !all_in_search {
                return None;
            }
            let tier = if lower_name == trimmed {
                3
            } else if lower_name.starts_with(first) && terms.iter().all(|t| lower_name.contains(t))
            {
                2
            } else {
                u8::from(terms.iter().all(|t| lower_name.contains(t)))
            };
            let sem = semantic_scores.get(&ix).copied().unwrap_or(0);
            Some((tier, sem, cand.search_text.len(), ix))
        })
        .collect();

    matches.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| candidates[a.3].abs_path.cmp(&candidates[b.3].abs_path))
    });
    matches.into_iter().map(|(_, _, _, ix)| ix).collect()
}

fn is_source_path(path: &Path, source_set: &HashSet<&Path>) -> bool {
    path.ancestors()
        .any(|ancestor| source_set.contains(ancestor))
}

fn unit_from_packed(raw: &[f32]) -> Option<[f32; WIDTH]> {
    if raw.len() < WIDTH {
        return None;
    }
    let centroid = centroid_unit_f32(raw);
    let mut arr = [0.0_f32; WIDTH];
    arr.copy_from_slice(&centroid[..WIDTH]);
    normalize_in_place(&mut arr).then_some(arr)
}

fn add_vec(acc: &mut [f32; WIDTH], vec: &[f32; WIDTH]) {
    for (a, &v) in acc.iter_mut().zip(vec) {
        *a += v;
    }
}

fn normalize_in_place(vec: &mut [f32; WIDTH]) -> bool {
    let norm = vec.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm <= 1e-6 || !norm.is_finite() {
        return false;
    }
    let inv = 1.0 / norm;
    for v in vec.iter_mut() {
        *v *= inv;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::results::MatchProvenance;
    use crate::search::{Entry, Hit, MediaKind};
    use half::f16;

    fn make_entry(path: PathBuf, axis: usize, weight_primary: f32, axis_b: usize) -> Entry {
        let mut vec = vec![f16::ZERO; WIDTH];
        let secondary = (1.0 - weight_primary * weight_primary).max(0.0).sqrt();
        vec[axis] = f16::from_f32(weight_primary);
        vec[axis_b] = f16::from_f32(secondary);
        Entry {
            hit: Hit {
                path,
                kind: MediaKind::Image,
                size: 1024,
                modified: 1,
                provenance: MatchProvenance::default(),
                snippet: None,
                span: None,
            },
            vectors: vec,
            spans: Vec::new(),
        }
    }

    fn dir(root: &Path, rel: &str) -> CandidateDir {
        let abs_path = if rel.is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        let name = abs_path.file_name().unwrap().to_string_lossy().into_owned();
        CandidateDir {
            abs_path,
            name: name.clone(),
            parent_display: "root".to_owned(),
            search_text: format!("{name} {rel}").to_lowercase(),
            direct_files: 3,
        }
    }

    #[test]
    fn a_folder_is_found_however_its_accents_are_stored() {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("Rene\u{301}/2026")).unwrap();
        let options = explorer::ScanOptions::default();
        let tree = explorer::scan(&root, options, &false.into()).unwrap();
        let found = collect_candidate_dirs(&tree, &[]);
        for typed in ["ren\u{e9}", "rene\u{301}"] {
            assert_eq!(fuzzy_filter_dirs(typed, &found, &HashMap::new()).len(), 2);
        }
    }

    #[test]
    fn ranks_semantically_matching_folder_first_and_excludes_source_bias() {
        let root = PathBuf::from("/library");
        let downloads = root.join("Downloads");
        let portraits = root.join("Portraits");
        let landscapes = root.join("Landscapes");

        let source = downloads.join("new_portrait.png");
        let slab = VectorSlab::from_entries([
            make_entry(source.clone(), 0, 0.98, 1),
            make_entry(portraits.join("p1.png"), 0, 0.96, 1),
            make_entry(portraits.join("p2.png"), 0, 0.95, 2),
            make_entry(portraits.join("p3.png"), 0, 0.97, 3),
            make_entry(landscapes.join("l1.png"), 10, 0.99, 11),
            make_entry(landscapes.join("l2.png"), 10, 0.98, 12),
        ]);
        let slabs = vec![Arc::new(RwLock::new(slab))];
        let candidates = vec![dir(&root, "Portraits"), dir(&root, "Landscapes")];

        let outcome = rank_from_slabs(&[source], &candidates, &slabs, &[]);
        assert_eq!(outcome.analyzed_sources, 1);
        assert_eq!(outcome.missing_sources, Vec::<PathBuf>::new());
        assert_eq!(outcome.suggestions.len(), 1);
        assert_eq!(outcome.suggestions[0].dir_index, 0);
        assert!(outcome.suggestions[0].display_percent >= 90);
        assert!(outcome.suggestions[0].display_percent <= 99);
        assert_eq!(outcome.suggestions[0].indexed_files, 3);
        assert!(outcome.suggestions[0].top_exemplar.is_some());
    }

    #[test]
    fn coherent_folder_beats_noisy_single_match_folder() {
        let root = PathBuf::from("/library");
        let source = root.join("Inbox").join("kick_808.wav");
        let drums = root.join("Drums");
        let misc = root.join("Misc");

        let slab = VectorSlab::from_entries([
            make_entry(source.clone(), 0, 1.0, 1),
            make_entry(drums.join("k1.wav"), 0, 0.92, 1),
            make_entry(drums.join("k2.wav"), 0, 0.91, 2),
            make_entry(drums.join("k3.wav"), 0, 0.90, 3),
            make_entry(misc.join("lucky.wav"), 0, 0.92, 1),
            make_entry(misc.join("tax.pdf"), 20, 1.0, 21),
            make_entry(misc.join("cat.png"), 30, 1.0, 31),
            make_entry(misc.join("video.mp4"), 40, 1.0, 41),
        ]);
        let slabs = vec![Arc::new(RwLock::new(slab))];
        let candidates = vec![dir(&root, "Drums"), dir(&root, "Misc")];

        let outcome = rank_from_slabs(&[source], &candidates, &slabs, &[]);
        assert_eq!(outcome.suggestions.len(), 2);
        assert_eq!(outcome.suggestions[0].dir_index, 0);
        assert!(outcome.suggestions[0].score > outcome.suggestions[1].score);
    }

    #[test]
    fn folder_source_pools_descendant_vectors_and_uses_extra_vectors_for_unindexed_files() {
        let root = PathBuf::from("/library");
        let folder_src = root.join("DropBatch");
        let unindexed = root.join("Inbox").join("fresh.png");
        let target = root.join("Renders");

        let slab = VectorSlab::from_entries([
            make_entry(folder_src.join("a.png"), 4, 0.98, 5),
            make_entry(target.join("r1.png"), 4, 0.97, 5),
            make_entry(target.join("r2.png"), 4, 0.96, 6),
        ]);
        let slabs = vec![Arc::new(RwLock::new(slab))];
        let candidates = vec![dir(&root, "Renders")];

        let mut extra_vec = vec![0.0_f32; WIDTH];
        extra_vec[4] = 1.0;

        let outcome = rank_from_slabs(
            &[folder_src, unindexed.clone()],
            &candidates,
            &slabs,
            &[(unindexed, extra_vec)],
        );
        assert_eq!(outcome.analyzed_sources, 2);
        assert_eq!(outcome.missing_sources, Vec::<PathBuf>::new());
        assert_eq!(outcome.suggestions.len(), 1);
        assert_eq!(outcome.suggestions[0].dir_index, 0);
    }

    #[test]
    fn collect_candidate_dirs_excludes_self_descendants_and_shared_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let art = tmp.path().join("art");
        let sub = art.join("CLASSIC").join("3D");
        let child = sub.join("nested");
        let other = art.join("Portraits");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(sub.join("a.png"), "a").unwrap();
        std::fs::write(other.join("b.png"), "b").unwrap();

        let root = explorer::canonical(&art).unwrap();
        let cancel = AtomicBool::new(false);
        let tree = explorer::scan(&root, explorer::ScanOptions::default(), &cancel).unwrap();

        let file_src = root.join("CLASSIC").join("3D").join("a.png");
        let file_cands = collect_candidate_dirs(&tree, &[file_src]);
        let paths: Vec<&Path> = file_cands.iter().map(|c| c.abs_path.as_path()).collect();
        assert!(!paths.contains(&root.join("CLASSIC").join("3D").as_path()));
        assert!(paths.contains(&root.join("Portraits").as_path()));
        assert!(paths.contains(&root.as_path()));

        let dir_src = root.join("CLASSIC").join("3D");
        let dir_cands = collect_candidate_dirs(&tree, &[dir_src]);
        let dir_paths: Vec<&Path> = dir_cands.iter().map(|c| c.abs_path.as_path()).collect();
        assert!(!dir_paths.contains(&root.join("CLASSIC").join("3D").as_path()));
        assert!(!dir_paths.contains(&root.join("CLASSIC").join("3D").join("nested").as_path()));
        assert!(!dir_paths.contains(&root.join("CLASSIC").as_path()));
        assert!(dir_paths.contains(&root.join("Portraits").as_path()));
    }

    #[test]
    fn fuzzy_filter_prioritizes_name_prefix_then_semantic_score() {
        let root = PathBuf::from("/library");
        let candidates = vec![
            dir(&root, "archive/3d_old"),
            dir(&root, "3D_7"),
            dir(&root, "3D_8"),
            dir(&root, "Portraits"),
        ];
        let mut scores = HashMap::new();
        scores.insert(2, 91);
        scores.insert(1, 60);

        let filtered = fuzzy_filter_dirs("3d", &candidates, &scores);
        assert_eq!(filtered, vec![2, 1, 0]);
    }
}
