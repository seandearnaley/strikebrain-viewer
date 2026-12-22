//! Shared semantic grouping engine for Stage Search and Folder Gallery (`STR-68`):
//!
//! - [`ResultGrouping::Stacks`]: collapses near-duplicate bursts (cosine ≥ [`STACK_THRESHOLD`])
//!   into their highest-ranked leader with an inline expand/collapse toggle (`×N`).
//! - [`ResultGrouping::Topics`]: partitions items into zero-LLM auto-labeled semantic
//!   topic sections with a trailing `"Other"` section for unindexed items so zero
//!   items are ever dropped.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use crate::search::graph::{cluster_topics, detect_near_duplicates};
use crate::search::slab::CentroidItem;

/// Cosine similarity threshold used to collapse burst/variant shots into a stack.
pub(crate) const STACK_THRESHOLD: f32 = 0.93;

/// Visual grouping mode shared by Stage Search and Folder Gallery.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ResultGrouping {
    #[default]
    None,
    Stacks,
    Topics,
}

impl ResultGrouping {
    pub(crate) const ALL: [Self; 3] = [Self::None, Self::Stacks, Self::Topics];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::None => "Group",
            Self::Stacks => "Stacks",
            Self::Topics => "Topics",
        }
    }

    pub(crate) const fn menu_label(self) -> &'static str {
        match self {
            Self::None => "No Grouping",
            Self::Stacks => "Similarity Stacks",
            Self::Topics => "Topic Clusters",
        }
    }
}

/// One displayed slot when [`ResultGrouping::Stacks`] is active.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StackEntry {
    /// Original index into the ungrouped slice (`visible` hits or folder children).
    pub item_index: usize,
    /// Stable stack identifier (`Some` for stacked leaders and expanded members).
    pub stack_id: Option<usize>,
    /// Total number of items in this stack (`1` for singletons).
    pub stack_size: usize,
    /// Whether this stack is currently expanded.
    pub expanded: bool,
    /// `true` for non-leader members rendered inline after an expanded leader.
    pub is_member: bool,
}

/// One semantic topic section when [`ResultGrouping::Topics`] is active.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TopicSection {
    pub id: usize,
    pub label: String,
    /// Original indices into the ungrouped slice, preserving caller ranking order.
    pub indices: Vec<usize>,
    pub is_other: bool,
}

/// Collapses near-duplicate paths into similarity stacks while preserving caller
/// order so the highest-ranked item always leads its stack.
pub(crate) fn build_stacked_order(
    paths: &[PathBuf],
    centroids: &HashMap<PathBuf, CentroidItem>,
    expanded_stacks: &HashSet<usize>,
) -> Vec<StackEntry> {
    if paths.is_empty() {
        return Vec::new();
    }
    let matched = unique_matched_centroids(paths, centroids);
    if matched.len() < 2 {
        return singleton_entries(paths.len());
    }
    let groups = detect_near_duplicates(&matched, STACK_THRESHOLD);
    if groups.is_empty() {
        return singleton_entries(paths.len());
    }

    let mut path_to_group: HashMap<&PathBuf, usize> = HashMap::new();
    for group in &groups {
        for member in &group.members {
            path_to_group.insert(&member.path, group.id);
        }
    }

    let mut group_members: HashMap<usize, Vec<usize>> = HashMap::new();
    for (idx, path) in paths.iter().enumerate() {
        if let Some(&gid) = path_to_group.get(path) {
            group_members.entry(gid).or_default().push(idx);
        }
    }

    let mut emitted_groups: HashSet<usize> = HashSet::new();
    let mut out = Vec::with_capacity(paths.len());
    for (idx, path) in paths.iter().enumerate() {
        if let Some(&gid) = path_to_group.get(path)
            && let Some(members) = group_members.get(&gid)
            && members.len() >= 2
        {
            if !emitted_groups.insert(gid) {
                continue;
            }
            let expanded = expanded_stacks.contains(&gid);
            let stack_size = members.len();
            out.push(StackEntry {
                item_index: members[0],
                stack_id: Some(gid),
                stack_size,
                expanded,
                is_member: false,
            });
            if expanded {
                for &member_idx in &members[1..] {
                    out.push(StackEntry {
                        item_index: member_idx,
                        stack_id: Some(gid),
                        stack_size,
                        expanded: true,
                        is_member: true,
                    });
                }
            }
        } else {
            out.push(StackEntry {
                item_index: idx,
                stack_id: None,
                stack_size: 1,
                expanded: false,
                is_member: false,
            });
        }
    }
    out
}

/// Partitions `paths` into deterministic semantic [`TopicSection`]s, placing
/// any unindexed paths into a trailing `"Other"` section so zero items are lost.
pub(crate) fn build_topic_sections(
    paths: &[PathBuf],
    centroids: &HashMap<PathBuf, CentroidItem>,
) -> Vec<TopicSection> {
    if paths.is_empty() {
        return Vec::new();
    }
    let matched = unique_matched_centroids(paths, centroids);
    if matched.is_empty() {
        return vec![TopicSection {
            id: 0,
            label: "Other".to_owned(),
            indices: (0..paths.len()).collect(),
            is_other: true,
        }];
    }
    let clusters = cluster_topics(&matched, None);
    let mut path_to_cluster: HashMap<&PathBuf, usize> = HashMap::new();
    for (c_ix, cluster) in clusters.iter().enumerate() {
        for file in &cluster.files {
            path_to_cluster.insert(&file.path, c_ix);
        }
    }

    let mut per_cluster: Vec<Vec<usize>> = vec![Vec::new(); clusters.len()];
    let mut other: Vec<usize> = Vec::new();
    for (idx, path) in paths.iter().enumerate() {
        if let Some(&c_ix) = path_to_cluster.get(path) {
            per_cluster[c_ix].push(idx);
        } else {
            other.push(idx);
        }
    }

    let mut sections: Vec<TopicSection> = clusters
        .into_iter()
        .zip(per_cluster)
        .filter(|(_, indices)| !indices.is_empty())
        .map(|(cluster, indices)| TopicSection {
            id: 0,
            label: cluster.label,
            indices,
            is_other: false,
        })
        .collect();

    if !other.is_empty() {
        sections.push(TopicSection {
            id: 0,
            label: "Other".to_owned(),
            indices: other,
            is_other: true,
        });
    }
    for (id, section) in sections.iter_mut().enumerate() {
        section.id = id;
    }
    sections
}

fn unique_matched_centroids(
    paths: &[PathBuf],
    centroids: &HashMap<PathBuf, CentroidItem>,
) -> Vec<CentroidItem> {
    let mut seen = HashSet::new();
    let mut matched = Vec::new();
    for path in paths {
        if seen.insert(path)
            && let Some(item) = centroids.get(path)
        {
            matched.push(item.clone());
        }
    }
    matched
}

fn singleton_entries(len: usize) -> Vec<StackEntry> {
    (0..len)
        .map(|item_index| StackEntry {
            item_index,
            stack_id: None,
            stack_size: 1,
            expanded: false,
            is_member: false,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::path::PathBuf;

    use super::{build_stacked_order, build_topic_sections};
    use crate::search::MediaKind;
    use crate::search::backend::WIDTH;
    use crate::search::slab::CentroidItem;

    fn vec_in_plane(cos: f32, axis: usize) -> [f32; WIDTH] {
        let mut v = [0.0_f32; WIDTH];
        v[0] = cos;
        v[axis] = (1.0 - cos * cos).max(0.0).sqrt();
        v
    }

    fn axis(a: usize) -> [f32; WIDTH] {
        let mut v = [0.0_f32; WIDTH];
        v[a] = 1.0;
        v
    }

    fn item(path: &str, kind: MediaKind, centroid: &[f32; WIDTH]) -> (PathBuf, CentroidItem) {
        let p = PathBuf::from(path);
        (
            p.clone(),
            CentroidItem {
                path: p,
                kind,
                size: 1_000,
                modified: 100,
                centroid: *centroid,
            },
        )
    }

    #[test]
    fn stacks_collapse_near_duplicates_and_expand_inline() {
        let paths = vec![
            PathBuf::from("/shot/burst_01.jpg"),
            PathBuf::from("/shot/unique.jpg"),
            PathBuf::from("/shot/burst_02.jpg"),
            PathBuf::from("/shot/burst_03.jpg"),
        ];
        let centroids: HashMap<_, _> = [
            item(
                "/shot/burst_01.jpg",
                MediaKind::Image,
                &vec_in_plane(1.0, 1),
            ),
            item(
                "/shot/burst_02.jpg",
                MediaKind::Image,
                &vec_in_plane(0.98, 1),
            ),
            item(
                "/shot/burst_03.jpg",
                MediaKind::Image,
                &vec_in_plane(0.97, 2),
            ),
            item("/shot/unique.jpg", MediaKind::Image, &axis(3)),
        ]
        .into_iter()
        .collect();

        let collapsed = build_stacked_order(&paths, &centroids, &HashSet::new());
        assert_eq!(collapsed.len(), 2, "3 burst shots collapse to 1 + 1 unique");
        assert_eq!(collapsed[0].item_index, 0);
        assert_eq!(collapsed[0].stack_size, 3);
        assert!(!collapsed[0].expanded);
        assert!(!collapsed[0].is_member);
        assert_eq!(collapsed[1].item_index, 1);
        assert_eq!(collapsed[1].stack_size, 1);

        let stack_id = collapsed[0].stack_id.unwrap();
        let expanded = build_stacked_order(&paths, &centroids, &HashSet::from([stack_id]));
        assert_eq!(expanded.len(), 4);
        assert_eq!(
            expanded.iter().map(|e| e.item_index).collect::<Vec<_>>(),
            vec![0, 2, 3, 1],
            "expanded stack inserts members immediately after leader"
        );
        assert!(!expanded[0].is_member);
        assert!(expanded[1].is_member);
        assert!(expanded[2].is_member);
        assert!(!expanded[3].is_member);
    }

    #[test]
    fn topic_sections_partition_all_items_and_keep_unindexed_in_other() {
        let paths = vec![
            PathBuf::from("/lib/beach_sunset.jpg"),
            PathBuf::from("/lib/beach_waves.jpg"),
            PathBuf::from("/lib/synth_lead.wav"),
            PathBuf::from("/lib/synth_bass.wav"),
            PathBuf::from("/lib/unindexed.bin"),
        ];
        let centroids: HashMap<_, _> = [
            item("/lib/beach_sunset.jpg", MediaKind::Image, &axis(0)),
            item("/lib/beach_waves.jpg", MediaKind::Image, &axis(0)),
            item("/lib/synth_lead.wav", MediaKind::Audio, &axis(1)),
            item("/lib/synth_bass.wav", MediaKind::Audio, &axis(1)),
        ]
        .into_iter()
        .collect();

        let sections = build_topic_sections(&paths, &centroids);
        assert_eq!(sections.len(), 3, "2 semantic topics + 1 Other section");
        let total_items: usize = sections.iter().map(|s| s.indices.len()).sum();
        assert_eq!(total_items, paths.len());
        let other = sections.last().unwrap();
        assert!(other.is_other);
        assert_eq!(other.label, "Other");
        assert_eq!(other.indices, vec![4]);
    }
}
