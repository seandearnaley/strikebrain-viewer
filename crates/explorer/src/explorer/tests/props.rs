//! Property tests: the explorer after random steps, against models that
//! share none of its state.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use proptest::prelude::*;

use super::folders::generated;
use crate::sort::DisplayOrder;
use crate::tree::tests::{path_sets, tree_of};
use crate::{
    Direction, Explorer, FilterJob, Kind, KindFilter, NodeId, Query, Sort, SortKey, Tree,
    Visibility, filter,
};

/// One step a user can take. Indices pick a node modulo the node count.
#[derive(Clone, Debug)]
enum Step {
    Folder(usize),
    SetOpen(usize, bool),
    Check(usize),
    Filter(&'static str, KindFilter),
    Sort(SortKey, Direction),
    ExpandAll,
    CollapseAll,
    SelectAll,
    Reveal(usize),
    /// Asks the gallery questions the stage asks on every render, so any
    /// cached answer is made mid-sequence and must not go stale.
    AskGallery(usize),
}

const KINDS: [KindFilter; 4] = [
    KindFilter::All,
    KindFilter::Images,
    KindFilter::Audio,
    KindFilter::Text,
];
const TEXTS: [&str; 9] = ["", "src", "a", ".md", "-src", "e b", "-x.d", "2", "k"];

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let kind = prop::sample::select(&KINDS[..]);
    let key = prop::sample::select(&[SortKey::Name, SortKey::Type, SortKey::Size][..]);
    let direction = prop::sample::select(&[Direction::Ascending, Direction::Descending][..]);
    let text = prop::sample::select(&TEXTS[..]);
    let step = prop_oneof![
        3 => (0_usize..80).prop_map(Step::Folder),
        2 => (0_usize..80, any::<bool>()).prop_map(|(i, open)| Step::SetOpen(i, open)),
        3 => (0_usize..80).prop_map(Step::Check),
        2 => (text, kind).prop_map(|(t, k)| Step::Filter(t, k)),
        1 => (key, direction).prop_map(|(k, d)| Step::Sort(k, d)),
        1 => Just(Step::ExpandAll),
        1 => Just(Step::CollapseAll),
        1 => Just(Step::SelectAll),
        1 => (0_usize..80).prop_map(Step::Reveal),
        2 => (0_usize..80).prop_map(Step::AskGallery),
    ];
    prop::collection::vec(step, 0..12)
}

fn node(tree: &Tree, index: usize) -> NodeId<'static> {
    NodeId::new(u32::try_from(index % tree.node_count()).unwrap())
}

/// The open state as the design words it, kept apart from the explorer:
/// the folders the user opened, the folders closed by hand under the
/// current filter, and the filter's result computed afresh.
struct Model {
    tree: Arc<Tree>,
    /// Folders the user opened; a filter leaves them alone.
    stored: BTreeSet<NodeId<'static>>,
    /// Folders closed by hand under the filter shown.
    collapsed: BTreeSet<NodeId<'static>>,
    /// The query text and kind shown.
    applied: (&'static str, KindFilter),
    visibility: Visibility,
}

impl Model {
    fn new(tree: Arc<Tree>) -> Self {
        Self {
            tree,
            stored: BTreeSet::new(),
            collapsed: BTreeSet::new(),
            applied: ("", KindFilter::All),
            visibility: Visibility::all(),
        }
    }

    fn filtered(&self) -> bool {
        self.visibility.is_active()
    }

    /// A readable folder; under a filter, one with something visible below.
    fn can_open(&self, id: NodeId) -> bool {
        if id == NodeId::ROOT {
            false
        } else if self.filtered() {
            self.visibility.opens(id)
        } else {
            self.tree.kind(id) == Kind::Dir
        }
    }

    /// The root always shows its children: they are the top rows.
    fn is_open(&self, id: NodeId) -> bool {
        if id == NodeId::ROOT {
            true
        } else if self.filtered() {
            self.visibility.opens(id) && !self.collapsed.contains(&id)
        } else {
            self.tree.kind(id) == Kind::Dir && self.stored.contains(&id)
        }
    }

    fn set_open(&mut self, id: NodeId, open: bool) {
        if !self.can_open(id) {
            return;
        }
        let (set, add) = if self.filtered() {
            (&mut self.collapsed, !open)
        } else {
            (&mut self.stored, open)
        };
        if add {
            set.insert(id.detach());
        } else {
            set.remove(&id.detach());
        }
    }

    fn step(&mut self, step: &Step) {
        let tree = Arc::clone(&self.tree);
        let at = |i| node(&tree, i);
        match *step {
            Step::Folder(i) => {
                let open = self.is_open(at(i));
                self.set_open(at(i), !open);
            }
            Step::SetOpen(i, open) => self.set_open(at(i), open),
            Step::Filter(text, kind) => {
                self.visibility = filter(&tree, &Query::parse(text), kind);
                if (text, kind) != self.applied {
                    self.collapsed.clear();
                    self.applied = (text, kind);
                }
            }
            Step::ExpandAll if self.filtered() => self.collapsed.clear(),
            Step::ExpandAll => {
                self.stored = tree
                    .ids()
                    .filter(|&id| id != NodeId::ROOT && tree.kind(id) == Kind::Dir)
                    .map(NodeId::detach)
                    .collect();
            }
            Step::CollapseAll if self.filtered() => {
                self.collapsed = tree
                    .ids()
                    .filter(|&id| tree.kind(id).is_folder())
                    .map(NodeId::detach)
                    .collect();
            }
            Step::CollapseAll => self.stored.clear(),
            Step::Reveal(i) => {
                let target = at(i);
                if target != NodeId::ROOT && self.visibility.is_visible(target) {
                    let mut above = tree.parent(target);
                    while let Some(folder) = above.filter(|&p| p != NodeId::ROOT) {
                        if self.filtered() {
                            self.collapsed.remove(&folder.detach());
                        } else {
                            self.stored.insert(folder.detach());
                        }
                        above = tree.parent(folder);
                    }
                }
            }
            Step::Check(_) | Step::Sort(..) | Step::SelectAll | Step::AskGallery(_) => {}
        }
    }

    /// The rows by recursion: a child shows when visible, and its children
    /// follow when the model says it is open.
    fn rows(&self, order: &DisplayOrder, folder: NodeId, out: &mut Vec<NodeId>) {
        for &child in order.children(&self.tree, folder) {
            if self.visibility.is_visible(child) {
                out.push(child);
                if self.is_open(child) {
                    self.rows(order, child, out);
                }
            }
        }
    }
}

/// A view of one folder per set, `/r/f0` first, all closed.
fn joined(sets: &[BTreeMap<String, u64>]) -> Explorer {
    let mut explorer = Explorer::empty();
    for (ix, set) in sets.iter().enumerate() {
        explorer
            .add_folder(&generated(&format!("f{ix}"), set), ix, None)
            .unwrap();
    }
    explorer.collapse_all();
    explorer
}

/// Plays `steps` on the explorer and on a model of its open state.
fn play(explorer: &mut Explorer, steps: &[Step]) -> Model {
    let tree = Arc::clone(explorer.tree());
    let mut model = Model::new(Arc::clone(&tree));
    for step in steps {
        let at = |i| node(&tree, i);
        match *step {
            Step::Folder(i) => explorer.toggle_folder(at(i)),
            Step::SetOpen(i, open) => explorer.set_open(at(i), open),
            Step::Check(i) => explorer.toggle_check(at(i)),
            Step::Filter(text, kind) => explorer.set_filter(text, kind),
            Step::Sort(key, direction) => explorer.set_sort(Sort { key, direction }),
            Step::ExpandAll => explorer.expand_all(),
            Step::CollapseAll => explorer.collapse_all(),
            Step::SelectAll => explorer.select_all(),
            Step::Reveal(i) => {
                if let Some(row) = explorer.reveal(at(i)) {
                    assert_eq!(explorer.rows()[row], at(i));
                }
            }
            Step::AskGallery(i) => {
                std::hint::black_box((
                    explorer.gallery_position(at(i)),
                    explorer.gallery_next(at(i)),
                    explorer.gallery_previous(at(i)),
                    explorer.gallery().count(),
                ));
            }
        }
        model.step(step);
    }
    model
}

/// Every checked file, depth first over the display order.
fn naive_gallery<'t>(
    explorer: &'t Explorer,
    order: &'t DisplayOrder,
    node: NodeId<'t>,
    out: &mut Vec<NodeId<'t>>,
) {
    if explorer.is_selected(node) {
        out.push(node);
    }
    for &child in order.children(explorer.tree(), node) {
        naive_gallery(explorer, order, child, out);
    }
}

fn naive_pre_order<'t>(
    explorer: &'t Explorer,
    order: &'t DisplayOrder,
    node: NodeId<'t>,
    out: &mut Vec<NodeId<'t>>,
) {
    out.push(node);
    for &child in order.children(explorer.tree(), node) {
        naive_pre_order(explorer, order, child, out);
    }
}

/// What happens to filter jobs and trees, in any order.
#[derive(Clone, Debug)]
enum Op {
    /// Starts a job and keeps it.
    Job(&'static str, KindFilter),
    /// Runs a kept job, possibly again, and applies its result.
    Run(usize),
    SetFilter(&'static str, KindFilter),
    /// Rescans the folder, which now holds one of the generated sets.
    Replace(usize),
    /// Applies a result made by another explorer.
    Foreign(&'static str),
}

fn ops() -> impl Strategy<Value = Vec<Op>> {
    let kind = prop::sample::select(&KINDS[..]);
    let text = prop::sample::select(&TEXTS[..]);
    let op = prop_oneof![
        3 => (text.clone(), kind.clone()).prop_map(|(t, k)| Op::Job(t, k)),
        4 => (0_usize..8).prop_map(Op::Run),
        1 => (text.clone(), kind).prop_map(|(t, k)| Op::SetFilter(t, k)),
        2 => (0_usize..3).prop_map(Op::Replace),
        1 => text.prop_map(Op::Foreign),
    ];
    prop::collection::vec(op, 0..16)
}

/// A kept job: the filter it runs and the step that made it.
struct Kept {
    text: &'static str,
    kind: KindFilter,
    made_at: usize,
    job: FilterJob,
}

proptest! {
    #[test]
    fn rows_match_a_model_of_the_open_folders(set in path_sets(), steps in steps()) {
        let mut explorer = Explorer::new(Arc::new(tree_of(&set)));
        let model = play(&mut explorer, &steps);
        let order = DisplayOrder::new(explorer.tree(), explorer.sort());
        let mut expected = Vec::new();
        model.rows(&order, NodeId::ROOT, &mut expected);
        prop_assert_eq!(explorer.rows(), &expected[..]);
        for id in explorer.tree().ids() {
            prop_assert_eq!(explorer.is_open(id), model.is_open(id), "{:?}", id);
            prop_assert_eq!(explorer.can_open(id), model.can_open(id), "{:?}", id);
        }
        let stored: Vec<String> = model.stored.iter().map(|&id| model.tree.path(id)).collect();
        prop_assert_eq!(explorer.snapshot().folder(NodeId::ROOT).open, stored);
        for (index, &id) in explorer.rows().iter().enumerate() {
            let row = explorer.row(index).unwrap();
            prop_assert_eq!(
                (row.id, row.open, row.can_open, row.check),
                (id, model.is_open(id), model.can_open(id), explorer.check(id))
            );
        }
    }

    #[test]
    fn the_gallery_matches_a_naive_walk(set in path_sets(), steps in steps()) {
        let mut explorer = Explorer::new(Arc::new(tree_of(&set)));
        play(&mut explorer, &steps);
        let order = DisplayOrder::new(explorer.tree(), explorer.sort());
        let mut expected = Vec::new();
        naive_gallery(&explorer, &order, NodeId::ROOT, &mut expected);
        let got: Vec<NodeId> = explorer.gallery().collect();
        prop_assert_eq!(&got, &expected);
        prop_assert_eq!(explorer.gallery_len(), expected.len());
        for start in 0..=expected.len() + 1 {
            let from: Vec<NodeId> = explorer.gallery_from(start).collect();
            prop_assert_eq!(&from[..], expected.get(start..).unwrap_or_default(), "{}", start);
        }
        let mut all = Vec::new();
        naive_pre_order(&explorer, &order, NodeId::ROOT, &mut all);
        for (at, &node) in all.iter().enumerate() {
            prop_assert_eq!(
                explorer.gallery_position(node),
                expected.iter().position(|&file| file == node)
            );
            let after = all[at + 1..].iter().copied().find(|&n| explorer.is_selected(n));
            let before = all[..at].iter().rev().copied().find(|&n| explorer.is_selected(n));
            prop_assert_eq!(explorer.gallery_next(node), after);
            prop_assert_eq!(explorer.gallery_previous(node), before);
        }
    }

    #[test]
    fn a_rescan_carries_checks_and_open_folders_by_path(
        sets in prop::collection::vec(path_sets(), 1..4),
        rescanned in (0_usize..3, path_sets()),
        picks in prop::collection::vec(any::<bool>(), 200),
        (text, kind) in (prop::sample::select(&TEXTS[..]), prop::sample::select(&KINDS[..])),
    ) {
        let mut explorer = joined(&sets);
        let old = Arc::clone(explorer.tree());
        for id in old.ids().filter(|id| picks.get(id.index()).copied().unwrap_or(false)) {
            if old.kind(id).is_folder() {
                explorer.set_open(id, true);
            } else {
                explorer.toggle_check(id);
            }
        }
        // A filter shown at the time leaves the stored state alone.
        explorer.set_filter(text, kind);
        let mut expected = explorer.snapshot().folders();
        let (pick, set) = rescanned;
        let pick = pick % sets.len();
        let rescan = generated(&format!("f{pick}"), &set);
        let top = old.folders().nth(pick).unwrap();
        explorer.replace_folder(top, &rescan, None).unwrap();

        // What is still there, by its path in the new scan, and every file now
        // in a folder that was fully checked. The other folders are untouched.
        let still = |path: &str, wanted: fn(Kind) -> bool| {
            rescan.find(path).filter(|&id| wanted(rescan.kind(id)))
        };
        let before = expected.remove(pick);
        let open: Vec<NodeId> = before
            .open
            .iter()
            .filter_map(|path| still(path, |kind| kind == Kind::Dir))
            .collect();
        let mut checked: BTreeSet<NodeId> = before
            .selection
            .files
            .iter()
            .filter_map(|path| still(path, Kind::is_file))
            .collect();
        for folder in before.selection.folders.iter().filter_map(|path| still(path, Kind::is_folder)) {
            checked.extend(rescan.subtree(folder).map(NodeId::from_index).filter(|&id| rescan.is_file(id)));
        }
        let tree = explorer.tree();
        let top = tree.folders().nth(pick).unwrap();
        for id in rescan.ids() {
            let node = NodeId::from_index(top.index() + id.index());
            prop_assert_eq!(explorer.is_selected(node), checked.contains(&id), "{}", tree.path(node));
        }
        let mut after = explorer.snapshot().folders();
        let rescanned = after.remove(pick);
        prop_assert_eq!(
            rescanned.open.iter().map(|path| rescan.find(path).unwrap()).collect::<BTreeSet<_>>(),
            open.into_iter().collect::<BTreeSet<_>>()
        );
        prop_assert_eq!(after, expected);
        prop_assert_eq!(
            explorer.visibility(),
            &filter(tree, &Query::parse(text), kind)
        );
    }

    #[test]
    fn saved_folders_restore_the_same_view(
        sets in prop::collection::vec(path_sets(), 1..4),
        steps in steps(),
    ) {
        let mut explorer = joined(&sets);
        play(&mut explorer, &steps);
        let saved = explorer.snapshot().folders();
        explorer.set_filter("", KindFilter::All);
        let mut restored = joined(&sets);
        restored.set_sort(explorer.sort());
        for folder in &saved {
            prop_assert!(restored.restore_folder(folder));
        }
        prop_assert_eq!(restored.rows(), explorer.rows());
        prop_assert_eq!(restored.selection(), explorer.selection());
        prop_assert_eq!(
            restored.gallery().collect::<Vec<_>>(),
            explorer.gallery().collect::<Vec<_>>()
        );
        // Canonical: no entry lies inside a saved folder, and a folder is
        // listed only when every one of its files is checked.
        let tree = restored.tree();
        for (top, saved) in tree.folders().zip(&saved) {
            let find = |path: &str| tree.find_from(top, path).unwrap();
            let checks = &saved.selection;
            for folder in &checks.folders {
                let range = tree.subtree(find(folder));
                prop_assert!(
                    range
                        .clone()
                        .map(NodeId::from_index)
                        .all(|id| !tree.is_file(id) || explorer.is_selected(id))
                );
                for other in checks.folders.iter().chain(&checks.files).filter(|&p| p != folder) {
                    prop_assert!(!range.contains(&find(other).index()), "{other} lies inside {folder}");
                }
            }
        }
    }

    #[test]
    fn filter_jobs_and_tree_swaps_interleave_without_stale_results(
        sets in prop::collection::vec(path_sets(), 1..4),
        ops in ops(),
    ) {
        let scans: Vec<Arc<Tree>> = sets.iter().map(|set| generated("f0", set)).collect();
        let mut explorer = joined(&sets[..1]);
        let mut other = Explorer::new(Arc::new(Tree::from_paths(&["x/1.txt", "y.txt"]).unwrap()));
        let mut kept: Vec<Kept> = Vec::new();
        // The step after which only the newest job's result may apply.
        let mut newest = 0;
        for (at, op) in ops.iter().enumerate() {
            match *op {
                Op::Job(text, kind) => {
                    newest = at;
                    let job = explorer.filter_job(text, kind);
                    kept.push(Kept { text, kind, made_at: at, job });
                }
                Op::Run(k) if !kept.is_empty() => {
                    let run = &kept[k % kept.len()];
                    let current = run.made_at == newest;
                    match run.job.run() {
                        None => prop_assert!(!current, "a current job gave up"),
                        Some(result) => {
                            prop_assert_eq!(explorer.apply_filter(result), current);
                            if current {
                                let expected =
                                    filter(explorer.tree(), &Query::parse(run.text), run.kind);
                                prop_assert_eq!(explorer.visibility(), &expected);
                            }
                        }
                    }
                }
                Op::Run(_) => {}
                Op::SetFilter(text, kind) => {
                    newest = at;
                    explorer.set_filter(text, kind);
                }
                Op::Replace(k) => {
                    newest = at;
                    let tree = Arc::clone(explorer.tree());
                    let top = tree.folders().next().unwrap();
                    explorer.replace_folder(top, &scans[k % scans.len()], None).unwrap();
                }
                Op::Foreign(text) => {
                    if let Some(result) = other.filter_job(text, KindFilter::All).run() {
                        prop_assert!(!explorer.apply_filter(result));
                    }
                }
            }
            // Everything the explorer shows belongs to its current tree.
            let n = explorer.tree().node_count();
            prop_assert!(explorer.visibility().universe().is_none_or(|u| u.len() == n));
            for index in 0..explorer.rows().len() {
                std::hint::black_box(explorer.row(index));
            }
        }
    }
}
