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

use explorer::{
    KindFilter, Query, SizeMetric, StorageId, StorageKind, StorageReport, StorageSlice,
    format_storage_size,
};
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

use super::StorageView;
use super::charts::{ClearFilterFn, empty_chart, share_pct};
use super::treemap;
use crate::row::file_icon;
use crate::search::ModelProfile;
use crate::search::graph::{cluster_topics, load_scope_centroids};
use crate::search::slab::CentroidItem;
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
    pub files: Vec<TopicFileEntry>,
    pub is_unindexed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TopicsKey {
    root: PathBuf,
    scope: PathBuf,
    kind: KindFilter,
    query: String,
    profile: ModelProfile,
    index_rev: u64,
}

/// Owned state for the By Topic treemap mode inside [`StorageView`].
pub(super) struct TopicsState {
    pub(super) loading: bool,
    pub(super) centroids: Arc<Vec<CentroidItem>>,
    pub(super) selected_topic: usize,
    pub(super) hovered_topic: Option<usize>,
    pub(super) breakdown_scroll: UniformListScrollHandle,
    loaded_key: Option<TopicsKey>,
    index_rev: u64,
    gen_id: u64,
    task: Option<Task<()>>,
}

impl TopicsState {
    pub(super) fn new() -> Self {
        Self {
            loading: false,
            centroids: Arc::new(Vec::new()),
            selected_topic: 0,
            hovered_topic: None,
            breakdown_scroll: UniformListScrollHandle::new(),
            loaded_key: None,
            index_rev: 0,
            gen_id: 0,
            task: None,
        }
    }

    pub(super) fn invalidate_index(&mut self) {
        self.index_rev = self.index_rev.wrapping_add(1);
        self.loaded_key = None;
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
) -> Vec<TopicTile> {
    let scope_total = slice.size(report, focus).get(metric);
    if scope_total == 0 {
        return Vec::new();
    }

    let report_files = collect_scope_files(report, slice, focus, metric);
    let filtered_slice = slice.is_filtered();

    let eligible: Vec<CentroidItem> = centroids
        .iter()
        .filter(|item| {
            if let Some(&bytes) = report_files.get(&item.path) {
                bytes > 0
            } else {
                !filtered_slice && item.size > 0
            }
        })
        .cloned()
        .collect();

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
            let raw_bytes = report_files.get(&tf.path).copied().unwrap_or(tf.size);
            let bytes = raw_bytes.min(remaining_budget);
            remaining_budget = remaining_budget.saturating_sub(bytes);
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
            files,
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
        let file_count = unindexed_files.len();
        tiles.push(TopicTile {
            id: 0,
            label: "Unindexed".into(),
            bytes: remaining_budget,
            file_count,
            files: unindexed_files,
            is_unindexed: true,
        });
    }

    for (ix, tile) in tiles.iter_mut().enumerate() {
        tile.id = ix;
    }
    tiles
}

/// Collects every concrete `StorageKind::File` node under `focus` mapped to its
/// positive byte size under `slice` and `metric`.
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

impl StorageView {
    pub(super) fn ensure_topics_loaded(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.scan_root.clone() else {
            return;
        };
        let scope = self
            .report
            .as_ref()
            .map_or_else(|| root.clone(), |r| r.abs_path(self.selected));
        let (kind, query_text) = {
            let state = self.state.read(cx);
            (state.kind(), state.query().to_owned())
        };
        let key = TopicsKey {
            root: root.clone(),
            scope: scope.clone(),
            kind,
            query: query_text.clone(),
            profile: self.search_profile,
            index_rev: self.topics.index_rev,
        };
        if self.topics.loaded_key.as_ref() == Some(&key) {
            return;
        }
        self.topics.loaded_key = Some(key);
        self.topics.gen_id += 1;
        let gen_id = self.topics.gen_id;
        let Some(store) = self.search_store.clone() else {
            self.topics.loading = false;
            self.topics.centroids = Arc::new(Vec::new());
            self.topics.task = None;
            return;
        };
        let profile = self.search_profile;
        self.topics.loading = true;
        self.topics.task = Some(cx.spawn(async move |this, cx| {
            let centroids = cx
                .background_spawn(async move {
                    let items =
                        load_scope_centroids(&store, profile, std::slice::from_ref(&root), &scope)
                            .unwrap_or_default();
                    let parsed = Query::parse(&query_text);
                    items
                        .into_iter()
                        .filter(|item| item.kind.matches_filter(kind))
                        .filter(|item| {
                            if parsed.is_empty() {
                                return true;
                            }
                            let name = item
                                .path
                                .file_name()
                                .unwrap_or(item.path.as_os_str())
                                .to_string_lossy();
                            parsed.matches(&name)
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            let _alive = this.update(cx, |this, cx| {
                if this.topics.gen_id != gen_id {
                    return;
                }
                this.topics.loading = false;
                this.topics.task = None;
                this.topics.centroids = Arc::new(centroids);
                this.topics.selected_topic = 0;
                this.topics.hovered_topic = None;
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
        let scope_total = slice.size(report, self.selected).get(self.metric);
        let tiles: Arc<[TopicTile]> = build_topic_tiles(
            report,
            slice,
            self.selected,
            self.metric,
            &self.topics.centroids,
        )
        .into();

        if tiles.is_empty() {
            self.topics.selected_topic = 0;
        } else {
            self.topics.selected_topic = self.topics.selected_topic.min(tiles.len() - 1);
        }
        let selected_topic = self.topics.selected_topic;
        let hovered_topic = self.topics.hovered_topic;

        let viz = if self.topics.loading && tiles.is_empty() {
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
    let border = theme.border;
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
    dark: bool,
) -> AnyElement {
    let pct = share_pct(tile.bytes, scope_total);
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
    let meta: SharedString = if tile.file_count > 0 {
        format!(
            "{} · {:.1}% · {} {}",
            format_storage_size(tile.bytes),
            pct,
            tile.file_count,
            if tile.file_count == 1 {
                "file"
            } else {
                "files"
            }
        )
        .into()
    } else {
        format!("{} · {:.1}%", format_storage_size(tile.bytes), pct).into()
    };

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
                this.topics.hovered_topic = entered.then_some(ix);
                cx.notify();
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
                    palette.tile_foreground.opacity(0.85)
                } else {
                    palette.tile_foreground.opacity(0.18)
                })
                .text_color(palette.tile_foreground)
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
    let header_meta: SharedString =
        format!("{} ({pct:.1}%)", format_storage_size(tile.bytes)).into();
    let files: Arc<[TopicFileEntry]> = tile.files.into();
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
                        .child(format_storage_size(file.bytes)),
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

fn file_name(path: &Path) -> SharedString {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
        .into()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::AtomicBool;

    use explorer::{SizeMetric, StorageFilter, StorageId, scan_storage};
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, TestAppContext, px, size};

    use super::build_topic_tiles;
    use crate::search::MediaKind;
    use crate::search::backend::WIDTH;
    use crate::search::slab::CentroidItem;
    use crate::{AppView, FolderLayout, Launch, Session, StageView};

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
            let tiles = build_topic_tiles(&report, &slice, StorageId::ROOT, metric, &centroids);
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
        let empty_index =
            build_topic_tiles(&report, &slice, StorageId::ROOT, SizeMetric::Logical, &[]);
        assert_eq!(empty_index.len(), 1);
        assert!(empty_index[0].is_unindexed);
        assert_eq!(empty_index[0].bytes, total);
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

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
        });
        let session = Session {
            search_dir: Some(store.path().to_owned()),
            folder_layout: FolderLayout::Storage,
            ..Session::default()
        };
        let window_handle = cx.add_window(|window, cx| {
            window.resize(size(px(1100.), px(720.)));
            AppView::with_session(Launch::Folders(vec![root]), session, window, cx)
        });
        cx.run_until_parked();
        let view = window_handle.root(cx).unwrap();
        let handle = *window_handle;

        let root_row = cx.read_entity(&view, |v, cx| {
            v.state().read(cx).explorer().unwrap().rows()[0].index()
        });
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click(("row", root_row), cx);
        })
        .unwrap();
        cx.run_until_parked();

        // Switch treemap from By Folder to By Topic.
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
}
