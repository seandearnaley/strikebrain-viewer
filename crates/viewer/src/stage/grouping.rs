//! Similar items grouped, for Stage Search and the galleries (`STR-68`):
//!
//! - [`ResultGrouping::Stacks`] folds near-duplicates (cosine at least
//!   [`STACK_THRESHOLD`]) behind the first of them, which a badge opens.
//! - [`ResultGrouping::Topics`] puts items under labelled topics, and those
//!   not indexed under a last one, "Other": none is ever left out.
//!
//! Three steps, each made from the one before. [`Arrangement::find`] finds
//! the groups, which is the slow part: a whole folder's is found off the UI
//! thread. [`Groups`] holds them with those a person opened or closed. A
//! [`GroupLayout`] is what that draws: its rows, and the item in each slot of
//! them. Tiles, clicks, thumbnail reads, keys and scrolling all go by the
//! layout, so none can disagree with what is on screen.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::AtomicBool;

use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::{ActiveTheme as _, Icon, VirtualListScrollHandle, h_flex};
use gpui_kit::{
    AnyElement, App, ElementId, FontWeight, IntoElement, KeyDownEvent, ParentElement as _, Pixels,
    Role, SharedString, Size, Styled as _, TestSupportExt as _, Window, div, point, prelude::*, px,
    size,
};

use crate::search::graph::{cluster_topics, detect_near_duplicates};
use crate::search::slab::CentroidItem;
use crate::state::TileMotion;
use crate::theme::TABULAR_FIGURES;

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

/// A topic's header row.
const HEADER_HEIGHT: Pixels = px(34.);

/// Near-duplicates, or one item alone, as indices into the items.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Stack {
    /// The first item's path, by which an open stack is known again after
    /// the items change. `None` for an item alone.
    lead: Option<PathBuf>,
    items: Vec<usize>,
}

/// One topic: its items, as indices into the items, in their order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Topic {
    pub label: String,
    items: Vec<usize>,
    /// Holds what no topic does.
    pub is_other: bool,
}

/// The groups found among some items. Every item is in one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Arrangement {
    Stacks(Vec<Stack>),
    Topics(Vec<Topic>),
}

impl Arrangement {
    /// Groups the items at `paths`, keeping their order. Stacks compare every
    /// two items of a kind, so a large folder takes a while.
    pub(crate) fn find(
        mode: ResultGrouping,
        paths: &[PathBuf],
        centroids: &HashMap<PathBuf, CentroidItem>,
    ) -> Option<Self> {
        match mode {
            ResultGrouping::None => None,
            ResultGrouping::Stacks => Some(Self::Stacks(find_stacks(paths, centroids))),
            ResultGrouping::Topics => Some(Self::Topics(find_topics(paths, centroids))),
        }
    }
}

fn find_stacks(paths: &[PathBuf], centroids: &HashMap<PathBuf, CentroidItem>) -> Vec<Stack> {
    let items = indexed_items(paths, centroids);
    let found = detect_near_duplicates(&items, STACK_THRESHOLD, &AtomicBool::new(false));
    let group_of: HashMap<&Path, usize> = found
        .iter()
        .enumerate()
        .flat_map(|(group, found)| found.members.iter().map(move |m| (m.path.as_path(), group)))
        .collect();
    let mut stacks: Vec<Stack> = Vec::with_capacity(paths.len());
    let mut stack_of_group: HashMap<usize, usize> = HashMap::new();
    for (item, path) in paths.iter().enumerate() {
        let group = group_of.get(path.as_path());
        if let Some(&at) = group.and_then(|group| stack_of_group.get(group)) {
            stacks[at].items.push(item);
            continue;
        }
        if let Some(&group) = group {
            stack_of_group.insert(group, stacks.len());
        }
        stacks.push(Stack {
            lead: group.map(|_| path.clone()),
            items: vec![item],
        });
    }
    stacks
}

fn find_topics(paths: &[PathBuf], centroids: &HashMap<PathBuf, CentroidItem>) -> Vec<Topic> {
    let clusters = cluster_topics(&indexed_items(paths, centroids), None);
    let topic_of: HashMap<&Path, usize> = clusters
        .iter()
        .enumerate()
        .flat_map(|(topic, found)| found.files.iter().map(move |f| (f.path.as_path(), topic)))
        .collect();
    let mut items = vec![Vec::new(); clusters.len()];
    let mut other = Vec::new();
    for (item, path) in paths.iter().enumerate() {
        match topic_of.get(path.as_path()) {
            Some(&topic) => items[topic].push(item),
            None => other.push(item),
        }
    }
    let other = Topic {
        label: "Other".to_owned(),
        items: other,
        is_other: true,
    };
    clusters
        .iter()
        .zip(items)
        .map(|(cluster, items)| Topic {
            label: cluster.label.clone(),
            items,
            is_other: false,
        })
        .chain(std::iter::once(other))
        .filter(|topic| !topic.items.is_empty())
        .collect()
}

/// The vectors of those `paths` that have one, each once.
fn indexed_items(
    paths: &[PathBuf],
    centroids: &HashMap<PathBuf, CentroidItem>,
) -> Vec<CentroidItem> {
    let mut seen = HashSet::new();
    paths
        .iter()
        .filter(|path| seen.insert(*path))
        .filter_map(|path| centroids.get(path).cloned())
        .collect()
}

/// A place for one tile, and what it draws there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Slot {
    /// The item's index among the ungrouped items.
    pub item: usize,
    pub role: SlotRole,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SlotRole {
    Alone,
    /// The first of a stack of this many, with the badge that opens it.
    Leader {
        stack: usize,
        size: usize,
        open: bool,
    },
    /// Another of a stack that is open.
    Member,
}

impl SlotRole {
    /// The badge a stack's first item wears: the stack, its size, and
    /// whether it is open.
    pub(crate) fn badge(self) -> Option<(usize, usize, bool)> {
        match self {
            Self::Leader { stack, size, open } => Some((stack, size, open)),
            Self::Alone | Self::Member => None,
        }
    }
}

/// One row of a grouped view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum GroupRow {
    /// The header of the topic at this index.
    Topic(usize),
    /// The tiles in these slots.
    Tiles(Range<usize>),
}

/// How wide and how tall a view's rows are.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct RowMetrics {
    pub columns: usize,
    pub width: Pixels,
    pub tiles_height: Pixels,
}

/// What a grouped view draws, top to bottom.
#[derive(Debug, Default)]
pub(crate) struct GroupLayout {
    pub slots: Vec<Slot>,
    pub rows: Vec<GroupRow>,
    /// Each row's size, as the Kit's virtual list takes them.
    pub sizes: Rc<Vec<Size<Pixels>>>,
    /// The rows that hold tiles.
    tile_rows: Vec<usize>,
    /// Each item's slot: its own, or that of the stack it is folded behind.
    /// `None` in a closed topic.
    places: Vec<Option<usize>>,
}

impl GroupLayout {
    /// Rows of tiles for the slots from `first` on.
    fn add_rows(&mut self, first: usize, columns: usize) {
        let (columns, end) = (columns.max(1), self.slots.len());
        for start in (first..end).step_by(columns) {
            self.tile_rows.push(self.rows.len());
            self.rows
                .push(GroupRow::Tiles(start..(start + columns).min(end)));
        }
    }

    fn add_slot(&mut self, item: usize, role: SlotRole) {
        let slot = self.slots.len();
        self.slots.push(Slot { item, role });
        self.place(item, slot);
    }

    fn place(&mut self, item: usize, slot: usize) {
        if self.places.len() <= item {
            self.places.resize(item + 1, None);
        }
        self.places[item] = Some(slot);
    }

    fn sized(mut self, metrics: RowMetrics) -> Self {
        let sizes = self.rows.iter().map(|row| match row {
            GroupRow::Topic(_) => size(metrics.width, HEADER_HEIGHT),
            GroupRow::Tiles(_) => size(metrics.width, metrics.tiles_height),
        });
        self.sizes = Rc::new(sizes.collect());
        self
    }

    /// The row at this height down the list, and how far into it that is, as
    /// a share of the row.
    fn row_at(&self, down: Pixels) -> (usize, f32) {
        let mut top = px(0.);
        for (row, size) in self.sizes.iter().enumerate() {
            if down < top + size.height {
                return (row, (down - top) / size.height);
            }
            top += size.height;
        }
        (self.rows.len().saturating_sub(1), 0.)
    }

    /// How far down this list shows at its top what `was` shows at `down`:
    /// the same groups, in rows of other sizes.
    fn same_place(&self, was: &Self, down: Pixels) -> Pixels {
        let (row, into) = was.row_at(down);
        let now = match was.rows.get(row) {
            Some(GroupRow::Tiles(slots)) => self.row_of(slots.start),
            Some(header) => self.rows.iter().position(|row| row == header).unwrap_or(0),
            None => return px(0.),
        };
        let above = self.sizes.iter().take(now).map(|size| size.height);
        let height = self.sizes.get(now).map_or(px(0.), |size| size.height);
        above.sum::<Pixels>() + height * into
    }

    /// Where the item is drawn, or the stack it is folded behind.
    pub(crate) fn slot_of(&self, item: usize) -> Option<usize> {
        self.places.get(item).copied().flatten()
    }

    /// The row holding `slot`.
    pub(crate) fn row_of(&self, slot: usize) -> usize {
        self.tile_rows
            .get(self.tile_row_of(slot))
            .copied()
            .unwrap_or_default()
    }

    /// Whether `slot` is in the first row of tiles.
    pub(crate) fn is_in_first_row(&self, slot: usize) -> bool {
        self.tile_row_of(slot) == 0
    }

    /// The slots of the rows in `rows`, then of the row below and the row
    /// above: the order to read thumbnails in.
    pub(crate) fn slots_around(&self, rows: Range<usize>) -> impl Iterator<Item = &Slot> {
        let end = rows.end.min(self.rows.len());
        let start = rows.start.min(end);
        let below = end..(end + 1).min(self.rows.len());
        let above = start.saturating_sub(1)..start;
        [start..end, below, above]
            .into_iter()
            .flat_map(|rows| &self.rows[rows])
            .filter_map(|row| match row {
                GroupRow::Tiles(slots) => Some(&self.slots[slots.clone()]),
                GroupRow::Topic(_) => None,
            })
            .flatten()
    }

    /// Where `motion` goes from `slot`, by the rows as drawn: up and down
    /// keep the column, and cross from one topic to the next.
    pub(crate) fn step(&self, motion: TileMotion, slot: usize) -> usize {
        let last = self.slots.len().saturating_sub(1);
        let last_row = self.tile_rows.len().saturating_sub(1);
        let row = self.tile_row_of(slot);
        let column = slot - self.tiles_in(row).start.min(slot);
        let on_row = |row: usize| {
            let slots = self.tiles_in(row);
            (slots.start + column).min(slots.end.saturating_sub(1))
        };
        match motion {
            TileMotion::Previous => slot.saturating_sub(1),
            TileMotion::Next => (slot + 1).min(last),
            TileMotion::Up => row.checked_sub(1).map_or(slot, on_row),
            TileMotion::Down if row == last_row => slot,
            TileMotion::Down => on_row(row + 1),
            TileMotion::PageUp(rows) => row.checked_sub(rows.max(1)).map_or(0, on_row),
            TileMotion::PageDown(rows) if row + rows.max(1) > last_row => last,
            TileMotion::PageDown(rows) => on_row(row + rows.max(1)),
            TileMotion::First => 0,
            TileMotion::Last => last,
        }
    }

    fn tiles_in(&self, tile_row: usize) -> Range<usize> {
        match self.tile_rows.get(tile_row).map(|&row| &self.rows[row]) {
            Some(GroupRow::Tiles(slots)) => slots.clone(),
            _ => 0..0,
        }
    }

    fn tile_row_of(&self, slot: usize) -> usize {
        self.tile_rows
            .partition_point(|&row| match &self.rows[row] {
                GroupRow::Tiles(slots) => slots.end <= slot,
                GroupRow::Topic(_) => true,
            })
    }
}

/// One view's grouping: the mode chosen, the groups found among its items,
/// and those a person opened or closed.
#[derive(Default)]
pub(crate) struct Groups {
    mode: ResultGrouping,
    found: Option<Arrangement>,
    /// Open stacks, by the path of the first item.
    open_stacks: HashSet<PathBuf>,
    /// Closed topics, by label.
    closed_topics: HashSet<String>,
    layout: Option<(RowMetrics, Rc<GroupLayout>)>,
    scroll: Option<VirtualListScrollHandle>,
}

impl Groups {
    pub(crate) fn mode(&self) -> ResultGrouping {
        self.mode
    }

    /// Chooses how items are grouped. Returns whether that changed.
    pub(crate) fn set_mode(&mut self, mode: ResultGrouping) -> bool {
        let changed = self.mode != mode;
        if changed {
            self.forget();
            self.mode = mode;
        }
        changed
    }

    /// Other items altogether: none of their groups is known, opened or
    /// closed, and the view starts at the top.
    pub(crate) fn forget(&mut self) {
        *self = Self {
            mode: self.mode,
            ..Self::default()
        };
    }

    /// The groups of the items as they are now. A stack or topic found again
    /// stays open or closed.
    pub(crate) fn set_found(&mut self, found: Option<Arrangement>) {
        self.found = found;
        self.layout = None;
    }

    pub(crate) fn found(&self) -> Option<&Arrangement> {
        self.found.as_ref()
    }

    pub(crate) fn scroll(&mut self) -> &VirtualListScrollHandle {
        self.scroll.get_or_insert_with(VirtualListScrollHandle::new)
    }

    pub(crate) fn shows_row(&self, row: usize, viewport: Pixels) -> bool {
        let Some(((_, layout), scroll)) = self.layout.as_ref().zip(self.scroll.as_ref()) else {
            return false;
        };
        let above = layout.sizes.iter().take(row);
        let top = above.fold(scroll.offset().y, |top, size| top + size.height);
        let height = layout.sizes.get(row).map(|size| size.height);
        height.is_some_and(|height| top + height > px(0.) && top < viewport)
    }

    pub(crate) fn scroll_to_top(&mut self) {
        self.scroll = None;
    }

    /// The first slot in view, wholly or in part.
    #[cfg(test)]
    pub(crate) fn first_in_view(&self) -> Option<usize> {
        let (_, layout) = self.layout.as_ref()?;
        let (row, _) = layout.row_at(-self.scroll.as_ref()?.offset().y);
        match &layout.rows[row] {
            GroupRow::Tiles(slots) => Some(slots.start),
            GroupRow::Topic(_) => None,
        }
    }

    /// Opens the stack at this index, or closes it.
    pub(crate) fn toggle_stack(&mut self, stack: usize) {
        if let Some(Arrangement::Stacks(stacks)) = &self.found
            && let Some(lead) = stacks.get(stack).and_then(|stack| stack.lead.as_ref())
        {
            if !self.open_stacks.remove(lead) {
                self.open_stacks.insert(lead.clone());
            }
            self.layout = None;
        }
    }

    /// Closes the topic at this index, or opens it.
    pub(crate) fn toggle_topic(&mut self, topic: usize) {
        if let Some((topic, _)) = self.topic(topic) {
            let label = topic.label.clone();
            if !self.closed_topics.remove(&label) {
                self.closed_topics.insert(label);
            }
            self.layout = None;
        }
    }

    /// The topic at this index, and whether it is closed.
    pub(crate) fn topic(&self, topic: usize) -> Option<(&Topic, bool)> {
        match &self.found {
            Some(Arrangement::Topics(topics)) => topics
                .get(topic)
                .map(|topic| (topic, self.closed_topics.contains(&topic.label))),
            _ => None,
        }
    }

    /// The layout last drawn, while its groups still stand.
    pub(crate) fn layout(&self) -> Option<&Rc<GroupLayout>> {
        self.layout.as_ref().map(|(_, layout)| layout)
    }

    /// Lays the groups out for rows of these sizes; `None` with none found.
    /// When the rows alone changed, as when the window is resized, the row at
    /// the top of the view stays there.
    pub(crate) fn lay_out(&mut self, metrics: RowMetrics) -> Option<Rc<GroupLayout>> {
        if let Some((was, layout)) = &self.layout
            && *was == metrics
        {
            return Some(Rc::clone(layout));
        }
        let mut layout = GroupLayout::default();
        match self.found.as_ref()? {
            Arrangement::Stacks(stacks) => {
                for (ix, stack) in stacks.iter().enumerate() {
                    self.lay_out_stack(&mut layout, ix, stack);
                }
                layout.add_rows(0, metrics.columns);
            }
            Arrangement::Topics(topics) => {
                for (ix, topic) in topics.iter().enumerate() {
                    layout.rows.push(GroupRow::Topic(ix));
                    if self.closed_topics.contains(&topic.label) {
                        continue;
                    }
                    let start = layout.slots.len();
                    for &item in &topic.items {
                        layout.add_slot(item, SlotRole::Alone);
                    }
                    layout.add_rows(start, metrics.columns);
                }
            }
        }
        let layout = Rc::new(layout.sized(metrics));
        if let Some((_, was)) = &self.layout
            && let Some(scroll) = &self.scroll
        {
            let offset = scroll.offset();
            let scrolled = layout.same_place(was, (-offset.y).max(px(0.)));
            scroll.set_offset(point(offset.x, -scrolled));
        }
        self.layout = Some((metrics, Rc::clone(&layout)));
        Some(layout)
    }

    fn lay_out_stack(&self, layout: &mut GroupLayout, ix: usize, stack: &Stack) {
        let Some((&first, others)) = stack.items.split_first() else {
            return;
        };
        let leader = layout.slots.len();
        let open = stack
            .lead
            .as_ref()
            .is_some_and(|lead| self.open_stacks.contains(lead));
        let role = if others.is_empty() {
            SlotRole::Alone
        } else {
            SlotRole::Leader {
                stack: ix,
                size: stack.items.len(),
                open,
            }
        };
        layout.add_slot(first, role);
        for &item in others {
            if open {
                layout.add_slot(item, SlotRole::Member);
            } else {
                layout.place(item, leader);
            }
        }
    }
}

type ToggleFn = Rc<dyn Fn(&mut Window, &mut App)>;

/// A topic's header: a press closes the topic, or opens it.
pub(crate) fn topic_header(
    id: impl Into<ElementId>,
    topic: &Topic,
    closed: bool,
    on_toggle: impl Fn(&mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let muted_hover = theme.muted.opacity(0.5);
    let label: SharedString = topic.label.clone().into();
    let on_toggle: ToggleFn = Rc::new(on_toggle);
    let on_key = Rc::clone(&on_toggle);
    let (badge, ink, title) = if topic.is_other {
        (theme.muted, theme.muted_foreground, theme.muted_foreground)
    } else {
        let tint = theme.primary.opacity(0.14);
        (tint, theme.primary, theme.foreground)
    };
    h_flex()
        .id(id)
        .test_support()
        .role(Role::Button)
        .aria_label(label.clone())
        .aria_expanded(!closed)
        .tab_index(0)
        .w_full()
        .h(HEADER_HEIGHT)
        .px_4()
        .gap_2()
        .items_center()
        .border_b_1()
        .border_color(theme.border.opacity(0.6))
        .cursor_pointer()
        .hover(move |s| s.bg(muted_hover))
        .on_click(move |_, window, cx| on_toggle(window, cx))
        .on_key_down(move |ev: &KeyDownEvent, window, cx| {
            if matches!(ev.keystroke.key.as_str(), "enter" | "space") {
                cx.stop_propagation();
                on_key(window, cx);
            }
        })
        .child(
            Icon::new(if closed {
                Icons::ChevronRight
            } else {
                Icons::ChevronDown
            })
            .size_3p5()
            .text_color(theme.muted_foreground),
        )
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(title)
                .child(label),
        )
        .child(
            div()
                .px_1p5()
                .py_0p5()
                .rounded_full()
                .bg(badge)
                .font_features(TABULAR_FIGURES.clone())
                .text_size(px(10.))
                .text_color(ink)
                .child(crate::explorer_panel::grouped(topic.items.len())),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::MediaKind;
    use crate::search::backend::WIDTH;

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

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    const ROWS: RowMetrics = RowMetrics {
        columns: 2,
        width: px(400.),
        tiles_height: px(100.),
    };

    /// Three shots of a burst, the first, third and fourth items, and one
    /// picture unlike them.
    fn burst() -> Groups {
        let paths = paths(&["/b1.jpg", "/unique.jpg", "/b2.jpg", "/b3.jpg"]);
        let centroids = [
            item("/b1.jpg", MediaKind::Image, &vec_in_plane(1.0, 1)),
            item("/b2.jpg", MediaKind::Image, &vec_in_plane(0.98, 1)),
            item("/b3.jpg", MediaKind::Image, &vec_in_plane(0.97, 2)),
            item("/unique.jpg", MediaKind::Image, &axis(3)),
        ]
        .into_iter()
        .collect();
        let mut groups = Groups::default();
        assert!(groups.set_mode(ResultGrouping::Stacks));
        groups.set_found(Arrangement::find(groups.mode(), &paths, &centroids));
        groups
    }

    fn items(layout: &GroupLayout) -> Vec<usize> {
        layout.slots.iter().map(|slot| slot.item).collect()
    }

    /// Topics of these many items each, numbered on.
    fn topics(counts: &[usize]) -> Groups {
        let mut next = 0;
        let topics = counts.iter().enumerate().map(|(ix, &count)| {
            next += count;
            Topic {
                label: format!("Topic {ix}"),
                items: (next - count..next).collect(),
                is_other: false,
            }
        });
        let found = Some(Arrangement::Topics(topics.collect()));
        Groups {
            mode: ResultGrouping::Topics,
            found,
            ..Groups::default()
        }
    }

    #[test]
    fn a_stack_shows_its_first_item_until_it_is_opened() {
        let mut groups = burst();
        let folded = groups.lay_out(ROWS).unwrap();
        assert_eq!(items(&folded), [0, 1]);
        let leader = SlotRole::Leader {
            stack: 0,
            size: 3,
            open: false,
        };
        assert_eq!(folded.slots[0].role, leader);
        assert_eq!(folded.slots[1].role, SlotRole::Alone);
        // A folded item is found where its stack is.
        assert_eq!(
            [0, 1, 2, 3].map(|item| folded.slot_of(item)),
            [Some(0), Some(1), Some(0), Some(0)]
        );

        groups.toggle_stack(0);
        let open = groups.lay_out(ROWS).unwrap();
        assert_eq!(items(&open), [0, 2, 3, 1], "the others follow the first");
        assert_eq!(open.slots[1].role, SlotRole::Member);
        assert_eq!(open.rows, [GroupRow::Tiles(0..2), GroupRow::Tiles(2..4)]);
    }

    #[test]
    fn a_stack_stays_open_when_found_again_and_not_among_other_items() {
        let mut groups = burst();
        groups.toggle_stack(0);
        let found = groups.found().cloned();
        groups.set_found(found.clone());
        assert_eq!(groups.lay_out(ROWS).unwrap().slots.len(), 4);
        groups.forget();
        groups.set_found(found);
        assert_eq!(groups.lay_out(ROWS).unwrap().slots.len(), 2);
    }

    #[test]
    fn topics_hold_every_item_and_other_those_not_indexed() {
        let paths = paths(&[
            "/lib/beach_sunset.jpg",
            "/lib/synth_lead.wav",
            "/lib/beach_waves.jpg",
            "/lib/unindexed.bin",
            "/lib/synth_bass.wav",
        ]);
        let centroids: HashMap<_, _> = [
            item("/lib/beach_sunset.jpg", MediaKind::Image, &axis(0)),
            item("/lib/beach_waves.jpg", MediaKind::Image, &axis(0)),
            item("/lib/synth_lead.wav", MediaKind::Audio, &axis(1)),
            item("/lib/synth_bass.wav", MediaKind::Audio, &axis(1)),
        ]
        .into_iter()
        .collect();
        let found = find_topics(&paths, &centroids);
        assert_eq!(found.len(), 3, "two topics and Other");
        let mut held: Vec<usize> = found.iter().flat_map(|t| t.items.clone()).collect();
        held.sort_unstable();
        assert_eq!(held, [0, 1, 2, 3, 4]);
        let other = found.last().unwrap();
        assert!(other.is_other);
        assert_eq!((other.label.as_str(), &other.items), ("Other", &vec![3]));

        let none = find_topics(&paths, &HashMap::new());
        assert_eq!((none.len(), none[0].items.len()), (1, 5));
    }

    #[test]
    fn a_closed_topic_keeps_its_header_and_hides_its_items() {
        let mut groups = topics(&[3, 2]);
        groups.toggle_topic(0);
        assert!(groups.topic(0).unwrap().1);
        let layout = groups.lay_out(ROWS).unwrap();
        assert_eq!(
            layout.rows,
            [
                GroupRow::Topic(0),
                GroupRow::Topic(1),
                GroupRow::Tiles(0..2)
            ]
        );
        assert_eq!((layout.slot_of(0), layout.slot_of(3)), (None, Some(0)));
        assert_eq!(
            layout.sizes.iter().map(|s| s.height).collect::<Vec<_>>(),
            [HEADER_HEIGHT, HEADER_HEIGHT, px(100.)]
        );
    }

    #[test]
    fn keys_move_by_the_rows_drawn_across_topics_of_any_length() {
        // Slots:  0 1 | 2      3      4 5 | 6 7 | 8
        let mut groups = topics(&[3, 1, 5]);
        let layout = groups.lay_out(ROWS).unwrap();
        let step = |motion, from| layout.step(motion, from);
        assert_eq!(
            [0, 1, 2, 3].map(|s| step(TileMotion::Down, s)),
            [2, 2, 3, 4]
        );
        assert_eq!(
            [8, 7, 5, 4, 3, 2].map(|s| step(TileMotion::Up, s)),
            [6, 5, 3, 3, 2, 0]
        );
        assert_eq!((step(TileMotion::Up, 1), step(TileMotion::Down, 8)), (1, 8));
        assert_eq!(
            (step(TileMotion::Next, 2), step(TileMotion::Previous, 3)),
            (3, 2)
        );
        assert_eq!(
            (step(TileMotion::Next, 8), step(TileMotion::Previous, 0)),
            (8, 0)
        );
        assert_eq!(
            (
                step(TileMotion::PageDown(2), 1),
                step(TileMotion::PageUp(2), 5)
            ),
            (3, 2)
        );
        assert_eq!(
            (
                step(TileMotion::PageDown(9), 1),
                step(TileMotion::PageUp(9), 5)
            ),
            (8, 0)
        );
        assert_eq!(
            (step(TileMotion::First, 4), step(TileMotion::Last, 4)),
            (0, 8)
        );
        assert_eq!((layout.row_of(3), layout.is_in_first_row(1)), (4, true));
        assert!(!layout.is_in_first_row(2));
    }

    #[test]
    fn thumbnails_are_read_for_the_rows_drawn_then_below_then_above() {
        let mut groups = topics(&[3, 1, 5]);
        let layout = groups.lay_out(ROWS).unwrap();
        // Rows: header, 0-1, 2, header, 3, header, 4-5, 6-7, 8.
        let around = |rows| {
            layout
                .slots_around(rows)
                .map(|s| s.item)
                .collect::<Vec<_>>()
        };
        assert_eq!(around(3..7), [3, 4, 5, 6, 7, 2]);
        assert_eq!(around(8..20), [8, 6, 7]);
        assert_eq!(around(40..50), [8]);
    }

    #[test]
    fn rows_of_other_sizes_keep_the_place_in_the_list() {
        let mut groups = topics(&[5, 6]);
        let narrow = groups.lay_out(ROWS).unwrap();
        // Rows: header, 0-1, 2-3, 4, header, 5-6, 7-8, 9-10.
        let wide = RowMetrics {
            columns: 3,
            tiles_height: px(200.),
            ..ROWS
        };
        let wide = groups.lay_out(wide).unwrap();
        // Rows: header, 0-2, 3-4, header, 5-7, 8-10.
        let header = HEADER_HEIGHT;
        let place = |down| wide.same_place(&narrow, down);
        assert_eq!(place(px(0.)), px(0.));
        assert_eq!(place(header + px(50.)), header + px(100.), "half of slot 0");
        assert_eq!(
            place(header + px(300.)),
            header + px(400.),
            "the second header"
        );
        let (seven, down) = (header + header + px(400.), header + header + px(400.));
        assert_eq!(place(down), seven, "slots 7-8, in the row of 5-7");
        assert_eq!(place(px(10_000.)), header + header + px(600.));
    }

    #[test]
    fn a_view_with_every_topic_closed_still_takes_keys() {
        let mut groups = topics(&[2]);
        groups.toggle_topic(0);
        let layout = groups.lay_out(ROWS).unwrap();
        assert_eq!(layout.slots, []);
        for motion in [TileMotion::Down, TileMotion::PageUp(1), TileMotion::Last] {
            assert_eq!(layout.step(motion, 0), 0);
        }
        assert_eq!(layout.row_of(0), 0);
    }
}
