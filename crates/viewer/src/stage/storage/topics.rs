//! **By Topic** semantic treemap mode inside [`super::StorageView`] (`STR-68`).
//!
//! Clusters indexed files in the active Storage scope via
//! [`crate::search::graph::cluster_topics`], weights every cluster by the live
//! [`SizeMetric`] bytes from the active [`StorageReport`], and folds any
//! unindexed remainder into an explicit **`Unindexed`** tile so total treemap
//! area strictly conserves 100% of the scope's bytes.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use explorer::{SizeMetric, StorageId, StorageKind, StorageReport, StorageSlice, format_size};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, h_flex, h_resizable, resizable_panel, v_flex,
};
use gpui_kit::{
    AnyElement, App, Context, FontWeight, Hsla, IntoElement, ParentElement as _, Role,
    SharedString, StatefulInteractiveElement as _, Styled as _, Task, TestSupportExt as _,
    UniformListScrollHandle, container_query, div, prelude::*, px, uniform_list,
};

use super::charts::{ClearFilterFn, empty_chart, share_pct};
use super::treemap;
use super::{
    IndexedFiles, NoFiles, StorageView, drop_in_background, file_name, is_left, render_no_files,
};
use crate::row::file_icon;
use crate::search::graph::cluster_topics;
use crate::search::slab::CentroidItem;
use crate::stage::Load;
use crate::theme::{StoragePalette, TABULAR_FIGURES};

const TOPIC_BREAKDOWN_ROW_HEIGHT: f32 = 30.0;

/// One file inside a semantic topic tile (or the `Unindexed` remainder tile).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TopicFileEntry {
    pub path: PathBuf,
    pub name: SharedString,
    pub bytes: u64,
}

/// One byte-conserving tile rendered in the By Topic treemap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TopicTile {
    pub id: usize,
    pub label: SharedString,
    pub bytes: u64,
    pub file_count: usize,
    pub files: Arc<[TopicFileEntry]>,
    pub is_unindexed: bool,
}

/// What tiles are made of. Finding the topics is slow: it is done again only
/// when one of these changes, and off the UI thread.
#[derive(Clone, Copy, PartialEq, Eq)]
struct TilesKey {
    times_shown: u64,
    times_read: u64,
    focus: StorageId,
    metric: SizeMetric,
}

struct Drawn {
    key: TilesKey,
    tiles: Arc<[TopicTile]>,
}

/// Owned state for the By Topic treemap mode inside [`StorageView`].
pub(super) struct TopicsState {
    indexed: Option<Result<Arc<[CentroidItem]>, NoFiles>>,
    times_read: u64,
    pub(super) selected_topic: usize,
    pub(super) hovered_topic: Option<usize>,
    pub(super) breakdown_scroll: UniformListScrollHandle,
    key: Option<IndexedFiles>,
    search: Option<Load>,
    drawn: Option<Drawn>,
    drawing: Option<Task<()>>,
}

impl TopicsState {
    pub(super) fn new() -> Self {
        Self {
            indexed: None,
            times_read: 0,
            selected_topic: 0,
            hovered_topic: None,
            breakdown_scroll: UniformListScrollHandle::new(),
            key: None,
            search: None,
            drawn: None,
            drawing: None,
        }
    }

    pub(super) fn stop_search(&mut self) {
        if self.search.take().is_some() {
            self.key = None;
        }
    }

    pub(super) fn forget_tiles(&mut self) {
        self.drawn = None;
        self.drawing = None;
    }

    #[cfg(test)]
    pub(super) fn tiles_drawn(&self) -> &Arc<[TopicTile]> {
        &self.drawn.as_ref().expect("topics were drawn").tiles
    }
}

/// Builds byte-conserving [`TopicTile`]s for `focus` inside `report`/`slice`
/// using `metric` bytes and `centroids`.
///
/// Invariant: when `scope_total > 0`, `tiles.iter().map(|t| t.bytes).sum::<u64>() == scope_total`.
pub(super) fn build_topic_tiles(
    report: &StorageReport,
    slice: &StorageSlice,
    focus: StorageId,
    metric: SizeMetric,
    centroids: &[CentroidItem],
    deleted: &[PathBuf],
) -> Vec<TopicTile> {
    let scope_total = slice.size(report, focus).get(metric);
    let report_files = collect_scope_files(report, slice, focus, metric);
    let group_dirs = collect_file_group_dirs(report, slice, focus, metric);

    let eligible: Vec<CentroidItem> = centroids
        .iter()
        .filter(|item| {
            if let Some(&bytes) = report_files.get(&item.path) {
                bytes > 0
            } else {
                item.size > 0
                    && item
                        .path
                        .parent()
                        .is_some_and(|dir| group_dirs.contains_key(dir))
                    && is_left(&item.path, deleted)
            }
        })
        .cloned()
        .collect();

    if scope_total == 0 && eligible.is_empty() {
        return Vec::new();
    }

    let clusters = cluster_topics(&eligible, None);
    let mut assigned_paths: HashSet<PathBuf> = HashSet::new();
    let mut remaining_budget = scope_total;
    let mut tiles: Vec<TopicTile> = Vec::with_capacity(clusters.len() + 1);

    for cluster in clusters {
        let mut files: Vec<TopicFileEntry> = Vec::with_capacity(cluster.files.len());
        let mut cluster_bytes = 0_u64;
        for tf in cluster.files {
            if !assigned_paths.insert(tf.path.clone()) {
                continue;
            }
            let bytes = assign_topic_bytes(
                &tf.path,
                tf.size,
                metric,
                &report_files,
                &group_dirs,
                &mut remaining_budget,
            );
            cluster_bytes = cluster_bytes.saturating_add(bytes);
            files.push(TopicFileEntry {
                name: file_name(&tf.path),
                path: tf.path,
                bytes,
            });
        }
        if cluster_bytes == 0 {
            continue;
        }
        files.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
        tiles.push(TopicTile {
            id: 0,
            label: cluster.label.into(),
            bytes: cluster_bytes,
            file_count: files.len(),
            files: files.into(),
            is_unindexed: false,
        });
    }

    tiles.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| b.file_count.cmp(&a.file_count))
            .then_with(|| a.label.cmp(&b.label))
    });

    if remaining_budget > 0 {
        let folded = folded_unassigned(&report_files, &group_dirs, &assigned_paths);
        let mut unindexed_files: Vec<TopicFileEntry> = report_files
            .into_iter()
            .filter(|(path, _)| !assigned_paths.contains(path))
            .map(|(path, bytes)| TopicFileEntry {
                name: file_name(&path),
                path,
                bytes,
            })
            .collect();
        unindexed_files.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
        let file_count = unindexed_files.len() + folded;
        tiles.push(TopicTile {
            id: 0,
            label: "Unindexed".into(),
            bytes: remaining_budget,
            file_count,
            files: unindexed_files.into(),
            is_unindexed: true,
        });
    }

    for (ix, tile) in tiles.iter_mut().enumerate() {
        tile.id = ix;
    }
    tiles
}

fn resolve_grouped_file_bytes(path: &Path, logical_size: u64, metric: SizeMetric) -> u64 {
    match metric {
        SizeMetric::Logical => logical_size,
        SizeMetric::Allocated => std::fs::symlink_metadata(path)
            .ok()
            .map_or(logical_size, |meta| explorer::allocated_bytes(&meta)),
    }
}

/// Collects every concrete `StorageKind::File` node under `focus` mapped to its
/// positive byte size under `slice` and `metric`.
fn assign_topic_bytes(
    path: &Path,
    size: u64,
    metric: SizeMetric,
    report_files: &HashMap<PathBuf, u64>,
    group_dirs: &HashMap<PathBuf, u64>,
    remaining_budget: &mut u64,
) -> u64 {
    if let Some(&reported) = report_files.get(path) {
        let capped = reported.min(*remaining_budget);
        *remaining_budget = remaining_budget.saturating_sub(capped);
        return capped;
    }
    let resolved = resolve_grouped_file_bytes(path, size, metric);
    if files_counted_beside(path, group_dirs) > 0 {
        let capped = resolved.min(*remaining_budget);
        *remaining_budget = remaining_budget.saturating_sub(capped);
        capped
    } else {
        resolved
    }
}

fn folded_unassigned(
    report_files: &HashMap<PathBuf, u64>,
    group_dirs: &HashMap<PathBuf, u64>,
    assigned: &HashSet<PathBuf>,
) -> usize {
    let folded: u64 = group_dirs.values().sum();
    let assigned = assigned.iter().filter(|path| {
        !report_files.contains_key(*path) && files_counted_beside(path, group_dirs) > 0
    });
    usize::try_from(folded)
        .unwrap_or(usize::MAX)
        .saturating_sub(assigned.count())
}

fn files_counted_beside(path: &Path, group_dirs: &HashMap<PathBuf, u64>) -> u64 {
    let counted = path.parent().and_then(|dir| group_dirs.get(dir));
    counted.copied().unwrap_or(0)
}

fn collect_scope_files(
    report: &StorageReport,
    slice: &StorageSlice,
    focus: StorageId,
    metric: SizeMetric,
) -> HashMap<PathBuf, u64> {
    let mut out = HashMap::new();
    let mut stack = vec![focus];
    while let Some(id) = stack.pop() {
        let node = report.node(id);
        match node.kind {
            StorageKind::File => {
                let bytes = slice.size(report, id).get(metric);
                if bytes > 0 {
                    out.insert(report.abs_path(id), bytes);
                }
            }
            StorageKind::Dir => {
                for &child in report.children(id) {
                    if slice.size(report, child).get(metric) > 0 {
                        stack.push(child);
                    }
                }
            }
            StorageKind::FileGroup | StorageKind::Unreadable => {}
        }
    }
    out
}

fn collect_file_group_dirs(
    report: &StorageReport,
    slice: &StorageSlice,
    focus: StorageId,
    metric: SizeMetric,
) -> HashMap<PathBuf, u64> {
    let mut dirs = HashMap::new();
    let mut stack = vec![focus];
    while let Some(id) = stack.pop() {
        let node = report.node(id);
        match node.kind {
            StorageKind::FileGroup if node.size.get(metric) > 0 => {
                *dirs.entry(report.abs_path(id)).or_default() += slice.group_files(report, id);
            }
            StorageKind::Dir => {
                for &child in report.children(id) {
                    if report.node(child).size.get(metric) > 0 {
                        stack.push(child);
                    }
                }
            }
            StorageKind::File | StorageKind::FileGroup | StorageKind::Unreadable => {}
        }
    }
    dirs
}

impl StorageView {
    fn ensure_topics_loaded(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.indexed_files(cx) else {
            return;
        };
        let was = self.topics.key.as_ref();
        if was == Some(&key) {
            return;
        }
        if !was.is_some_and(|was| key.is_newer(was)) {
            self.topics.forget_tiles();
            self.topics.search = None;
            self.topics.key = None;
            self.topics.indexed = None;
            self.topics.selected_topic = 0;
            self.topics.hovered_topic = None;
        } else if self.topics.search.is_some() {
            return;
        }
        if self.waits_to_sort() {
            return;
        }
        let report = self.report().cloned();
        self.topics.key = Some(key.clone());
        self.topics.search = Some(self.search_index(
            move |store, _| match key.load(store, report.as_deref()) {
                Err(NoFiles::NoneMatch) => Ok(Arc::default()),
                read => read.map(Arc::from),
            },
            |this, indexed, _| {
                let topics = &mut this.topics;
                topics.search = None;
                topics.indexed = Some(indexed);
                topics.times_read += 1;
            },
            cx,
        ));
    }

    fn ensure_topics_drawn(
        &mut self,
        report: &Arc<StorageReport>,
        slice: &Arc<StorageSlice>,
        cx: &Context<Self>,
    ) {
        let Some(Ok(indexed)) = &self.topics.indexed else {
            return;
        };
        let key = TilesKey {
            times_shown: self.times_shown,
            times_read: self.topics.times_read,
            focus: self.selected,
            metric: self.metric,
        };
        let is_drawn = self.topics.drawn.as_ref().is_some_and(|d| d.key == key);
        if is_drawn || self.topics.drawing.is_some() {
            return;
        }
        let (report, slice, indexed) = (Arc::clone(report), Arc::clone(slice), Arc::clone(indexed));
        let deleted = self.applied_deleted.clone();
        self.topics.drawing = Some(cx.spawn(async move |this, cx| {
            let tiles = cx
                .background_spawn(async move {
                    build_topic_tiles(&report, &slice, key.focus, key.metric, &indexed, &deleted)
                        .into()
                })
                .await;
            let _alive = this.update(cx, |this, cx| {
                this.topics.drawing = None;
                let was = this.topics.drawn.replace(Drawn { key, tiles });
                drop_in_background(was.map(|was| was.tiles), cx);
                cx.notify();
            });
        }));
    }

    pub(super) fn render_topic_treemap_split(
        &mut self,
        report: &Arc<StorageReport>,
        slice: &Arc<StorageSlice>,
        on_clear_filter: ClearFilterFn,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.ensure_topics_loaded(cx);
        if let Some(Err(why)) = self.topics.indexed {
            return render_no_files(why, "No indexed files in this folder", on_clear_filter, cx);
        }
        self.ensure_topics_drawn(report, slice, cx);
        let drawn = self.topics.drawn.as_ref();
        let tiles = drawn.map_or_else(Arc::default, |drawn| Arc::clone(&drawn.tiles));
        let scope_total = tiles.iter().map(|tile| tile.bytes).sum();
        self.topics.selected_topic = self
            .topics
            .selected_topic
            .min(tiles.len().saturating_sub(1));
        let selected_topic = self.topics.selected_topic;
        let hovered_topic = self.topics.hovered_topic;

        let viz = if self.topics.drawn.is_none() {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(Spinner::new().small().color(cx.theme().primary))
                .into_any_element()
        } else {
            div()
                .size_full()
                .p_2()
                .flex()
                .child(render_topic_treemap(
                    Arc::clone(&tiles),
                    scope_total,
                    slice.is_filtered(),
                    selected_topic,
                    hovered_topic,
                    on_clear_filter,
                    cx,
                ))
                .into_any_element()
        };

        let breakdown = render_topic_breakdown(
            tiles.get(selected_topic).cloned(),
            scope_total,
            &self.topics.breakdown_scroll,
            cx,
        );

        h_resizable("storage-split")
            .with_state(&self.split)
            .child(resizable_panel().child(viz))
            .child(
                resizable_panel()
                    .size(px(340.))
                    .size_range(px(220.)..px(560.))
                    .child(breakdown),
            )
            .into_any_element()
    }
}

fn render_topic_treemap(
    tiles: Arc<[TopicTile]>,
    scope_total: u64,
    filtered: bool,
    selected_topic: usize,
    hovered_topic: Option<usize>,
    on_clear_filter: ClearFilterFn,
    cx: &Context<StorageView>,
) -> AnyElement {
    let theme = cx.theme();
    let dark = theme.is_dark();
    let palette = StoragePalette::of(cx);
    let bg = theme.sidebar.opacity(if dark { 0.55 } else { 0.65 });
    let (border, foreground) = (theme.border, theme.foreground);
    let entity = cx.entity();

    div()
        .id("storage-topic-treemap")
        .test_support()
        .role(Role::Group)
        .aria_label("Storage treemap by topic")
        .flex_1()
        .min_h_0()
        .min_w_0()
        .rounded_md()
        .overflow_hidden()
        .border_1()
        .border_color(border)
        .bg(bg)
        .child(container_query(move |size, _, cx| {
            if tiles.is_empty() || scope_total == 0 {
                return empty_chart(filtered, Some(on_clear_filter.clone()), cx);
            }
            render_topic_treemap_canvas(
                &entity,
                &tiles,
                scope_total,
                selected_topic,
                hovered_topic,
                &palette,
                foreground,
                dark,
                size.width.as_f32(),
                size.height.as_f32(),
            )
        }))
        .into_any_element()
}

#[expect(
    clippy::too_many_arguments,
    clippy::cast_precision_loss,
    reason = "draws squarified topic tiles inside container_query bounds"
)]
fn render_topic_treemap_canvas(
    entity: &gpui_kit::Entity<StorageView>,
    tiles: &[TopicTile],
    scope_total: u64,
    selected_topic: usize,
    hovered_topic: Option<usize>,
    palette: &StoragePalette,
    foreground: Hsla,
    dark: bool,
    width: f32,
    height: f32,
) -> AnyElement {
    let weights: Vec<f64> = tiles.iter().map(|t| t.bytes as f64).collect();
    let rects = treemap::squarify_weights(&weights, (0.0, 0.0, width, height));
    let children: Vec<AnyElement> = rects
        .into_iter()
        .map(|(ix, bounds)| {
            render_topic_tile(
                entity,
                &tiles[ix],
                ix,
                bounds,
                scope_total,
                ix == selected_topic,
                hovered_topic == Some(ix),
                palette,
                foreground,
                dark,
            )
        })
        .collect();

    div()
        .relative()
        .size_full()
        .children(children)
        .into_any_element()
}

#[expect(
    clippy::too_many_arguments,
    reason = "draws one squarified topic tile with hover and selection state"
)]
fn render_topic_tile(
    entity: &gpui_kit::Entity<StorageView>,
    tile: &TopicTile,
    ix: usize,
    (x, y, w, h): (f32, f32, f32, f32),
    scope_total: u64,
    is_selected: bool,
    is_hovered: bool,
    palette: &StoragePalette,
    foreground: Hsla,
    dark: bool,
) -> AnyElement {
    let pct = share_pct(tile.bytes, scope_total);
    let text = if tile.is_unindexed {
        foreground
    } else {
        palette.tile_foreground
    };
    let fill = topic_color(tile, ix, palette);
    let tile_bg = fill.opacity(if is_selected {
        if dark { 0.96 } else { 0.94 }
    } else if is_hovered {
        if dark { 0.88 } else { 0.86 }
    } else if dark {
        0.76
    } else {
        0.78
    });
    let click_entity = entity.clone();
    let hover_entity = entity.clone();
    let show_label = w >= 46.0 && h >= 22.0;
    let show_meta = w >= 72.0 && h >= 42.0;
    let meta = topic_tile_meta(tile, pct);

    div()
        .id(("topic-tile", ix))
        .test_support()
        .role(Role::Button)
        .aria_label(tile.label.clone())
        .aria_selected(is_selected)
        .absolute()
        .left(px(x))
        .top(px(y))
        .w(px(w))
        .h(px(h))
        .p(px(1.5))
        .cursor_pointer()
        .on_hover(move |&entered, _, cx| {
            hover_entity.update(cx, |this, cx| {
                if super::point(&mut this.topics.hovered_topic, ix, entered) {
                    cx.notify();
                }
            });
        })
        .on_click(move |_, _, cx| {
            click_entity.update(cx, |this, cx| {
                this.topics.selected_topic = ix;
                this.focused_index = None;
                cx.notify();
            });
        })
        .child(
            v_flex()
                .size_full()
                .p_1p5()
                .gap_0p5()
                .overflow_hidden()
                .rounded_sm()
                .bg(tile_bg)
                .border_1()
                .border_color(if is_selected {
                    text.opacity(0.85)
                } else {
                    text.opacity(0.18)
                })
                .text_color(text)
                .when(show_label, |card| {
                    card.child(
                        div()
                            .flex_shrink_0()
                            .w_full()
                            .truncate()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(tile.label.clone()),
                    )
                })
                .when(show_meta, |card| {
                    card.child(
                        div()
                            .flex_shrink_0()
                            .w_full()
                            .truncate()
                            .text_size(px(10.))
                            .opacity(0.9)
                            .font_features(TABULAR_FIGURES.clone())
                            .child(meta),
                    )
                }),
        )
        .into_any_element()
}

fn topic_tile_meta(tile: &TopicTile, pct: f32) -> SharedString {
    if tile.file_count > 0 {
        format!(
            "{} · {:.1}% · {}",
            format_size(tile.bytes),
            pct,
            crate::explorer_panel::counted(tile.file_count as u64, "file"),
        )
        .into()
    } else {
        format!("{} · {:.1}%", format_size(tile.bytes), pct).into()
    }
}

fn render_topic_breakdown(
    tile: Option<TopicTile>,
    scope_total: u64,
    scroll: &UniformListScrollHandle,
    cx: &Context<StorageView>,
) -> AnyElement {
    let theme = cx.theme();
    let Some(tile) = tile else {
        return div()
            .id("storage-topic-breakdown")
            .test_support()
            .size_full()
            .border_l_1()
            .border_color(theme.border)
            .into_any_element();
    };
    let palette = StoragePalette::of(cx);
    let swatch = topic_color(&tile, tile.id, &palette);
    let pct = share_pct(tile.bytes, scope_total);
    let header_meta: SharedString = format!("{} ({pct:.1}%)", format_size(tile.bytes)).into();
    let files = Arc::clone(&tile.files);
    let count = files.len();
    let entity = cx.entity();
    let tile_total = tile.bytes;

    v_flex()
        .id("storage-topic-breakdown")
        .test_support()
        .role(Role::Region)
        .aria_label(tile.label.clone())
        .size_full()
        .border_l_1()
        .border_color(theme.border)
        .child(
            h_flex()
                .flex_shrink_0()
                .w_full()
                .px_2p5()
                .py_2()
                .gap_2()
                .items_center()
                .justify_between()
                .border_b_1()
                .border_color(theme.border.opacity(0.6))
                .child(
                    h_flex()
                        .min_w_0()
                        .flex_1()
                        .items_center()
                        .gap_1p5()
                        .child(div().size_2p5().rounded_xs().flex_shrink_0().bg(swatch))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(tile.label),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .font_features(TABULAR_FIGURES.clone())
                        .text_color(theme.muted_foreground)
                        .child(header_meta),
                ),
        )
        .child(
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(
                    uniform_list("topic-breakdown-rows", count, move |range, _, cx| {
                        range
                            .map(|ix| {
                                render_topic_file_row(
                                    &entity, &files[ix], ix, tile_total, swatch, cx,
                                )
                            })
                            .collect()
                    })
                    .track_scroll(scroll)
                    .size_full()
                    .p_1p5(),
                )
                .vertical_scrollbar(scroll),
        )
        .into_any_element()
}

fn render_topic_file_row(
    entity: &gpui_kit::Entity<StorageView>,
    file: &TopicFileEntry,
    ix: usize,
    tile_total: u64,
    swatch: Hsla,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let pct = share_pct(file.bytes, tile_total);
    let ext = file
        .path
        .extension()
        .and_then(|e| e.to_str())
        .map_or_default(str::to_lowercase);
    let click_entity = entity.clone();
    let open_path = file.path.clone();

    div()
        .w_full()
        .h(px(TOPIC_BREAKDOWN_ROW_HEIGHT))
        .py(px(1.))
        .child(
            h_flex()
                .id(("topic-file-row", ix))
                .test_support()
                .role(Role::ListItem)
                .aria_label(file.name.clone())
                .relative()
                .size_full()
                .px_2()
                .gap_1p5()
                .items_center()
                .rounded_sm()
                .overflow_hidden()
                .cursor_pointer()
                .hover(|s| s.bg(theme.muted))
                .on_click(move |_, _, cx| {
                    click_entity.update(cx, |this, cx| this.open_file(&open_path, cx));
                })
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .bottom_0()
                        .w(gpui_kit::relative((pct / 100.0).clamp(0.0, 1.0)))
                        .bg(swatch.opacity(if theme.is_dark() { 0.16 } else { 0.11 })),
                )
                .child(
                    Icon::new(file_icon(&ext))
                        .size_3p5()
                        .flex_shrink_0()
                        .text_color(theme.muted_foreground),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .text_xs()
                        .text_color(theme.foreground)
                        .child(file.name.clone()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .font_features(TABULAR_FIGURES.clone())
                        .text_color(theme.foreground)
                        .child(format_size(file.bytes)),
                ),
        )
        .into_any_element()
}

const fn topic_color(tile: &TopicTile, ix: usize, palette: &StoragePalette) -> Hsla {
    if tile.is_unindexed {
        palette.other_volume
    } else {
        palette.item_color(explorer::HiddenFlags::NONE, ix)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use explorer::{HiddenBucket, KindFilter, SizeMetric, StorageFilter, StorageId, scan_storage};
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, TestAppContext};

    use super::super::tests::Dashboard;
    use super::build_topic_tiles;
    use crate::explorer_panel::IndexEvent;
    use crate::search::MediaKind;
    use crate::search::backend::WIDTH;
    use crate::search::slab::CentroidItem;
    use crate::state::{DeleteVerb, LibraryChange};
    use crate::testing::{Indexed, along};
    use crate::{FolderLayout, Session, StageView};

    fn axis_vec(axis: usize) -> [f32; WIDTH] {
        let mut v = [0.0_f32; WIDTH];
        v[axis] = 1.0;
        v
    }

    #[test]
    fn topic_tiles_strictly_conserve_scope_bytes_with_unindexed_remainder() {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let beach_a = root.join("beach_dawn.txt");
        let beach_b = root.join("beach_sunset.txt");
        let synth_a = root.join("synth_pad.txt");
        let unindexed = root.join("archive_raw.bin");
        fs::write(&beach_a, vec![b'a'; 4_000]).unwrap();
        fs::write(&beach_b, vec![b'b'; 2_000]).unwrap();
        fs::write(&synth_a, vec![b'c'; 3_000]).unwrap();
        fs::write(&unindexed, vec![0_u8; 5_000]).unwrap();

        let report = scan_storage(&root, &AtomicBool::new(false), None).unwrap();
        let slice = report.slice(&StorageFilter::default());
        let centroids = vec![
            CentroidItem {
                path: beach_a,
                kind: MediaKind::Text,
                size: 4_000,
                modified: 100,
                centroid: axis_vec(0),
            },
            CentroidItem {
                path: beach_b,
                kind: MediaKind::Text,
                size: 2_000,
                modified: 100,
                centroid: axis_vec(0),
            },
            CentroidItem {
                path: synth_a,
                kind: MediaKind::Text,
                size: 3_000,
                modified: 100,
                centroid: axis_vec(1),
            },
        ];

        for metric in [SizeMetric::Logical, SizeMetric::Allocated] {
            let scope_total = slice.size(&report, StorageId::ROOT).get(metric);
            let tiles =
                build_topic_tiles(&report, &slice, StorageId::ROOT, metric, &centroids, &[]);
            let summed: u64 = tiles.iter().map(|t| t.bytes).sum();
            assert_eq!(summed, scope_total, "metric {metric:?} must conserve 100%");
            assert!(
                tiles
                    .iter()
                    .any(|t| t.is_unindexed && t.label.as_ref() == "Unindexed"),
                "unindexed bytes must appear in explicit Unindexed tile"
            );
            assert!(
                tiles.iter().filter(|t| !t.is_unindexed).count() >= 1,
                "indexed files must form semantic topic tiles"
            );
        }

        // With zero centroids, 100% of scope bytes land in Unindexed.
        let total = slice
            .size(&report, StorageId::ROOT)
            .get(SizeMetric::Logical);
        let empty_index = build_topic_tiles(
            &report,
            &slice,
            StorageId::ROOT,
            SizeMetric::Logical,
            &[],
            &[],
        );
        assert_eq!(empty_index.len(), 1);
        assert!(empty_index[0].is_unindexed);
        assert_eq!(empty_index[0].bytes, total);
    }

    #[gpui_kit::test]
    fn the_topic_in_view_stays_when_the_files_or_the_index_change(cx: &mut TestAppContext) {
        let files = ["a", "b", "c", "d"].map(|name| format!("{name}.txt"));
        let beach_or_studio = |n: usize| along(n / 2, 4 + n, 0.99);
        let files: Vec<_> = files
            .iter()
            .enumerate()
            .map(|(n, name)| (&**name, beach_or_studio(n)))
            .collect();
        let dashboard = Dashboard::open(cx, &files);
        dashboard.click(cx, "treemap-by-topic");
        dashboard.settle(cx);
        let last = dashboard.update(cx, |storage, _| {
            let last = storage.topics.drawn.as_ref().unwrap().tiles.len() - 1;
            storage.topics.selected_topic = last;
            last
        });
        assert!(last > 0, "one topic alone cannot be left");
        let reads_and_topic = |cx: &mut TestAppContext| {
            dashboard.settle(cx);
            dashboard.update(cx, |storage, _| {
                (storage.topics.times_read, storage.topics.selected_topic)
            })
        };
        assert_eq!(reads_and_topic(cx), (1, last));
        let listed = LibraryChange::Listed(dashboard.files.root.clone());
        dashboard.update(cx, |storage, cx| storage.handle_library_change(&listed, cx));
        assert_eq!(reads_and_topic(cx), (1, last), "the index is as it was");
        dashboard.update(cx, |storage, cx| {
            storage.handle_index_event(&IndexEvent::IndexMoved, cx);
        });
        assert_eq!(reads_and_topic(cx), (2, last));
    }

    #[gpui_kit::test]
    fn topics_are_sorted_into_buckets_by_the_whole_report(cx: &mut TestAppContext) {
        let files = Indexed::new(&[
            ("out/a.txt", along(0, 1, 1.0)),
            ("out/b.txt", along(0, 1, 0.99)),
        ]);
        fs::create_dir(files.root.join(".git")).unwrap();
        fs::write(files.root.join(".gitignore"), "out/\n").unwrap();
        let scan = || Arc::new(scan_storage(&files.root, &AtomicBool::new(false), None).unwrap());
        let whole = scan();
        let (out, aside) = (files.root.join("out"), files.store.path().join("aside"));
        fs::rename(&out, &aside).unwrap();
        let partial = scan();
        fs::rename(&aside, &out).unwrap();
        let dashboard = Dashboard::open_on(cx, files);
        dashboard.click(cx, "treemap-by-topic");
        dashboard.settle(cx);
        let indexed = |cx: &mut TestAppContext| {
            dashboard.settle(cx);
            dashboard.update(cx, |storage, _| {
                let read = storage.topics.indexed.as_ref();
                read.map(|read| read.as_ref().unwrap().len())
            })
        };
        assert_eq!(indexed(cx), Some(2));
        dashboard.update(cx, |storage, cx| {
            storage.toggle_bucket_filter(HiddenBucket::Ignored, cx);
            storage.report_arrived(partial, false, cx);
        });
        assert_eq!(indexed(cx), None, "it waits");
        dashboard.update(cx, |storage, cx| storage.report_arrived(whole, true, cx));
        assert_eq!(indexed(cx), Some(2));
    }

    #[gpui_kit::test]
    fn storage_treemap_by_topic_conserves_bytes_and_opens_file(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let store = tempfile::tempdir().unwrap();

        let beach_a = root.join("beach_dawn.txt");
        let beach_b = root.join("beach_noon.txt");
        let studio_a = root.join("studio_mix.txt");
        let studio_b = root.join("studio_master.txt");
        let unindexed = root.join("unindexed_blob.bin");
        fs::write(&beach_a, vec![b'a'; 4_000]).unwrap();
        fs::write(&beach_b, vec![b'b'; 3_000]).unwrap();
        fs::write(&studio_a, vec![b'c'; 2_500]).unwrap();
        fs::write(&studio_b, vec![b'd'; 2_000]).unwrap();
        fs::write(&unindexed, vec![0_u8; 6_000]).unwrap();

        crate::search::seed_vectors_for_test(
            store.path(),
            &root,
            &[
                (&beach_a, axis_vec(0).to_vec(), Vec::new()),
                (&beach_b, axis_vec(0).to_vec(), Vec::new()),
                (&studio_a, axis_vec(1).to_vec(), Vec::new()),
                (&studio_b, axis_vec(1).to_vec(), Vec::new()),
            ],
        )
        .unwrap();

        let session = Session {
            search_dir: Some(store.path().to_owned()),
            folder_layout: FolderLayout::Storage,
            ..Session::default()
        };
        let (handle, view) = crate::testing::open_app(cx, root, session);

        let root_row = cx.read_entity(&view, |v, cx| {
            v.state().read(cx).explorer().unwrap().rows()[0].index()
        });
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click(("row", root_row), cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("storage-treemap").visible());
            w.click("treemap-by-topic", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("storage-topic-treemap").visible());
            assert!(w.find("storage-topic-breakdown").visible());
            assert!(w.find(("topic-tile", 0usize)).visible());
            assert!(w.find(("topic-tile", 1usize)).visible());
            // Click first topic tile and open its first file in Viewer.
            w.click(("topic-tile", 0usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click(("topic-file-row", 0usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            cx.read_entity(&view, |v, cx| v.state().read(cx).stage_view()),
            StageView::FolderFile
        );
    }

    #[gpui_kit::test]
    fn a_deleted_file_leaves_its_topic_before_the_index_forgets_it(cx: &mut TestAppContext) {
        let names: Vec<String> = (0..20).map(|n| format!("note_{n:02}.txt")).collect();
        let files: Vec<_> = names
            .iter()
            .map(|name| (name.as_str(), along(0, 1, 1.0)))
            .collect();
        let dashboard = Dashboard::open(cx, &files);
        let gone = dashboard.files.root.join("note_19.txt");
        let report = dashboard.report(cx);
        assert_eq!(report.node_for_abs(&gone), None, "folded into a group");
        dashboard.click(cx, "treemap-by-topic");
        let in_topics = |cx: &mut TestAppContext| {
            dashboard.settle(cx);
            dashboard.update(cx, |storage, _| {
                let topics = storage.topics.tiles_drawn().iter();
                let topics = topics.filter(|tile| !tile.is_unindexed);
                let files = topics.flat_map(|tile| tile.files.iter());
                let mut names: Vec<_> = files.map(|file| file.name.to_string()).collect();
                names.sort();
                names
            })
        };
        assert_eq!(in_topics(cx), names);

        let op = dashboard.state(cx, |state, cx| {
            state.begin_optimistic_delete(vec![gone.clone()], DeleteVerb::Trash, cx)
        });
        assert_eq!(in_topics(cx), names[..19], "as the delete begins");

        fs::remove_file(&gone).unwrap();
        dashboard.state(cx, |state, cx| {
            state.commit_optimistic_delete(op, std::slice::from_ref(&gone), &[], cx);
            state.refresh(cx);
        });
        dashboard.update(cx, |storage, cx| storage.rescan_all_for_mutation(1, cx));
        cx.run_until_parked();
        assert!(dashboard.update(cx, |storage, _| storage.applied_deleted.is_empty()));
        assert_eq!(in_topics(cx), names[..19], "once it is gone");
    }

    #[test]
    fn the_unindexed_count_covers_files_folded_into_a_group() {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        fs::write(root.join("huge.bin"), vec![0_u8; 200_000]).unwrap();
        let notes: Vec<_> = (0..20)
            .map(|n| root.join(format!("note_{n:02}.txt")))
            .collect();
        for note in &notes {
            fs::write(note, vec![b'n'; 128]).unwrap();
        }
        let indexed = [0, 18, 19].map(|n| CentroidItem {
            path: notes[n].clone(),
            kind: MediaKind::Text,
            size: 128,
            modified: 100,
            centroid: axis_vec(0),
        });
        let report = scan_storage(&root, &AtomicBool::new(false), None).unwrap();
        let (all, text) = (KindFilter::All, KindFilter::Text);
        let (visible, git) = (Some(HiddenBucket::Visible), Some(HiddenBucket::Git));
        for (kind, bucket, expected) in [
            (all, None, Some(18)),
            (text, None, Some(17)),
            (text, visible, Some(17)),
            (all, git, None),
        ] {
            let slice = report.slice(&StorageFilter {
                kind,
                bucket,
                ..StorageFilter::default()
            });
            let metric = SizeMetric::Logical;
            let tiles = build_topic_tiles(&report, &slice, StorageId::ROOT, metric, &indexed, &[]);
            let unindexed = tiles.iter().find(|tile| tile.is_unindexed);
            let count = unindexed.map(|tile| tile.file_count);
            assert_eq!(count, expected, "{kind:?} {bucket:?}");
        }
    }

    #[test]
    fn indexed_files_in_small_file_groups_keep_their_semantic_topic() {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let huge = root.join("huge.bin");
        fs::write(&huge, vec![0_u8; 200_000]).unwrap();
        let mut centroids = Vec::new();
        for i in 0..8 {
            let path = root.join(format!("note_{i}.txt"));
            fs::write(&path, vec![b'n'; 128]).unwrap();
            centroids.push(CentroidItem {
                path,
                kind: MediaKind::Text,
                size: 128,
                modified: 100,
                centroid: axis_vec(0),
            });
        }
        let report = scan_storage(&root, &AtomicBool::new(false), None).unwrap();
        let slice = report.slice(&StorageFilter::default());
        let tiles = build_topic_tiles(
            &report,
            &slice,
            StorageId::ROOT,
            SizeMetric::Logical,
            &centroids,
            &[],
        );
        let semantic_bytes: u64 = tiles
            .iter()
            .filter(|t| !t.is_unindexed)
            .map(|t| t.bytes)
            .sum();
        assert_eq!(semantic_bytes, 8 * 128);
        let filtered = report.slice(&StorageFilter {
            query: explorer::Query::parse("note_0"),
            ..StorageFilter::default()
        });
        let filtered_tiles = build_topic_tiles(
            &report,
            &filtered,
            StorageId::ROOT,
            SizeMetric::Logical,
            &centroids[..1],
            &[],
        );
        assert_eq!(filtered_tiles.len(), 1);
        assert!(!filtered_tiles[0].is_unindexed);
        assert_eq!(filtered_tiles[0].bytes, 128);

        let filtered_alloc_tiles = build_topic_tiles(
            &report,
            &filtered,
            StorageId::ROOT,
            SizeMetric::Allocated,
            &centroids[..1],
            &[],
        );
        let expected_alloc =
            explorer::allocated_bytes(&fs::symlink_metadata(&centroids[0].path).unwrap());
        assert_eq!(filtered_alloc_tiles.len(), 1);
        assert!(!filtered_alloc_tiles[0].is_unindexed);
        assert_eq!(filtered_alloc_tiles[0].bytes, expected_alloc);
    }
}
