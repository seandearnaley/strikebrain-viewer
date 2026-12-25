//! Storage visualizations: interactive area-conserving nested Treemap,
//! `PieChart` donut (with optional volume free space), horizontal `BarChart`,
//! and virtualized clickable breakdown list.

use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use explorer::{
    HiddenBucket, SizeMetric, StorageId, StorageKind, StorageReport, StorageSlice, format_size,
};
use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::Button;
use gpui_kit::component::chart::{BarChart, PieChart};
use gpui_kit::component::empty::{
    Empty, EmptyContent, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle,
};
use gpui_kit::component::menu::ContextMenuExt as _;
use gpui_kit::component::plot::shape::BarAlignment;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, Corners, Entity, Hsla, IntoElement, ParentElement as _, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, UniformListScrollHandle,
    container_query, div, prelude::*, px, uniform_list,
};

use super::treemap::{self, HEADER_HEIGHT, MAX_TILES, TreemapTarget};
use super::volume::VolumeInfo;
use crate::explorer_panel::grouped;
use crate::state::AppState;
use crate::theme::{StoragePalette, TABULAR_FIGURES};

/// Maximum top slices shown individually in Pie/Bar charts before folding into `Others`.
const MAX_CHART_SLICES: usize = 9;

/// Callback invoked when the user activates a node in a chart or breakdown list.
pub(super) type SelectFn = Rc<dyn Fn(StorageKind, &Path, &mut App)>;
/// Callback invoked when hovering a treemap tile or breakdown row.
/// A node, and whether the pointer came over it or left it.
pub(super) type HoverFn = Rc<dyn Fn(StorageId, bool, &mut App)>;
/// Callback invoked when clicking a top-level `Others` tile to scroll Breakdown to hidden tail.
pub(super) type JumpTailFn = Rc<dyn Fn(usize, &mut App)>;
/// Callback invoked to clear active filters from an empty-match state.
pub(super) type ClearFilterFn = Rc<dyn Fn(&mut App)>;

/// One slice shared by the Pie and Bar charts.
#[derive(Clone, Debug)]
struct ChartDatum {
    name: SharedString,
    bytes: f64,
    raw_bytes: u64,
    share_pct: f32,
    color: Hsla,
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "percentage formatting over byte counts needs display precision only"
)]
pub(super) fn share_pct(part: u64, total: u64) -> f32 {
    if total == 0 {
        0.0
    } else {
        ((part as f64 / total as f64) * 100.0) as f32
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "chart coordinates convert u64 bytes to floating-point scale values"
)]
fn build_chart_data(
    report: &StorageReport,
    slice: &StorageSlice,
    focus: StorageId,
    metric: SizeMetric,
    volume: Option<VolumeInfo>,
    include_free_space: bool,
    palette: &StoragePalette,
) -> Vec<ChartDatum> {
    let vol_total = if include_free_space {
        volume.map(|v| v.total).filter(|&t| t > 0)
    } else {
        None
    };
    let effective_metric = if vol_total.is_some() {
        SizeMetric::Allocated
    } else {
        metric
    };
    let children = slice.children_sorted(report, focus, effective_metric);
    let folder_bytes = slice.size(report, focus).get(effective_metric);
    let denom = vol_total.unwrap_or(folder_bytes);
    if denom == 0 {
        return Vec::new();
    }

    let limit = if vol_total.is_some() {
        MAX_CHART_SLICES.saturating_sub(2)
    } else {
        MAX_CHART_SLICES
    };
    let mut data = Vec::new();
    let mut rest = 0_u64;
    let mut shown = 0_usize;
    for (ix, &child_id) in children.iter().enumerate() {
        let node = report.node(child_id);
        let bytes = slice.size(report, child_id).get(effective_metric);
        if bytes == 0 {
            continue;
        }
        if shown < limit {
            data.push(ChartDatum {
                name: node.name.to_string().into(),
                bytes: bytes as f64,
                raw_bytes: bytes,
                share_pct: share_pct(bytes, denom),
                color: palette.item_color(node.flags, ix),
            });
            shown += 1;
        } else {
            rest = rest.saturating_add(bytes);
        }
    }
    if rest > 0 {
        data.push(ChartDatum {
            name: "Others".into(),
            bytes: rest as f64,
            raw_bytes: rest,
            share_pct: share_pct(rest, denom),
            color: palette.other_volume.opacity(0.65),
        });
    }
    if let (Some(vol), Some(total)) = (volume, vol_total) {
        let clamped_folder = folder_bytes.min(vol.used());
        let outside_folder = vol.other_used(clamped_folder);
        if outside_folder > 0 {
            data.push(ChartDatum {
                name: "Other on volume".into(),
                bytes: outside_folder as f64,
                raw_bytes: outside_folder,
                share_pct: share_pct(outside_folder, total),
                color: palette.other_volume,
            });
        }
        if vol.available > 0 {
            data.push(ChartDatum {
                name: "Free space".into(),
                bytes: vol.available as f64,
                raw_bytes: vol.available,
                share_pct: share_pct(vol.available, total),
                color: palette.free,
            });
        }
    }
    data
}

/// Interactive nested squarified treemap with area conservation, hover readout, and drill-down.
#[expect(
    clippy::too_many_arguments,
    reason = "passes pre-resolved report, slice, focus, callbacks, and state entity"
)]
pub(super) fn render_treemap(
    state: Entity<AppState>,
    report: Arc<StorageReport>,
    slice: Arc<StorageSlice>,
    focus_children: Arc<[StorageId]>,
    focus: StorageId,
    metric: SizeMetric,
    hovered: Option<StorageId>,
    on_select: SelectFn,
    on_hover: HoverFn,
    on_jump_tail: JumpTailFn,
    on_clear_filter: Option<ClearFilterFn>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let dark = theme.is_dark();
    let palette = StoragePalette::of(cx);
    let bg = theme.sidebar.opacity(if dark { 0.55 } else { 0.65 });
    let border = theme.border;
    let fg = theme.foreground;
    let muted = theme.muted_foreground;
    let muted_bg = theme.muted;
    let surface = theme.background;

    let canvas = div()
        .id("storage-treemap")
        .test_support()
        .role(Role::Group)
        .aria_label("Storage treemap")
        .flex_1()
        .min_h_0()
        .min_w_0()
        .rounded_md()
        .overflow_hidden()
        .border_1()
        .border_color(border)
        .bg(bg)
        .child(container_query(move |size, _, cx| {
            let style = TileStyle {
                dark,
                fg,
                muted,
                muted_bg,
                border,
                surface,
                palette,
            };
            render_treemap_contents(
                &state,
                &style,
                &report,
                &slice,
                &focus_children,
                focus,
                metric,
                hovered,
                size.width.as_f32(),
                size.height.as_f32(),
                &on_select,
                &on_hover,
                &on_jump_tail,
                on_clear_filter.clone(),
                cx,
            )
        }));

    canvas.into_any_element()
}

#[expect(
    clippy::too_many_arguments,
    reason = "renders laid-out treemap tiles inside container_query bounds"
)]
fn render_treemap_contents(
    state: &Entity<AppState>,
    style: &TileStyle,
    report: &StorageReport,
    slice: &StorageSlice,
    focus_children: &[StorageId],
    focus: StorageId,
    metric: SizeMetric,
    hovered: Option<StorageId>,
    width: f32,
    height: f32,
    on_select: &SelectFn,
    on_hover: &HoverFn,
    on_jump_tail: &JumpTailFn,
    on_clear_filter: Option<ClearFilterFn>,
    cx: &App,
) -> AnyElement {
    let rects =
        treemap::layout_with_children(report, slice, focus, focus_children, metric, width, height);
    if rects.is_empty() {
        return empty_chart(slice.is_filtered(), on_clear_filter, cx);
    }
    let direct_rank: std::collections::HashMap<StorageId, usize> = focus_children
        .iter()
        .copied()
        .enumerate()
        .map(|(ix, id)| (id, ix))
        .collect();
    let children: Vec<AnyElement> = rects
        .into_iter()
        .map(|rect| match rect.target {
            TreemapTarget::Node(id) => {
                let node = report.node(id);
                let rank = direct_rank
                    .get(&id)
                    .copied()
                    .or_else(|| node.parent.and_then(|p| direct_rank.get(&p).copied()))
                    .unwrap_or(id.index());
                let color_slot = if rect.depth == 1 {
                    rank + (id.index() % 3)
                } else {
                    rank
                };
                render_treemap_tile(
                    state, style, report, slice, id, rect, color_slot, metric, hovered, on_select,
                    on_hover,
                )
            }
            TreemapTarget::Others {
                parent,
                count,
                bytes,
            } => render_others_tile(
                style,
                report,
                focus,
                parent,
                count,
                bytes,
                rect,
                on_select,
                on_jump_tail,
            ),
        })
        .collect();
    div()
        .relative()
        .size_full()
        .children(children)
        .into_any_element()
}

struct TileStyle {
    dark: bool,
    fg: Hsla,
    muted: Hsla,
    muted_bg: Hsla,
    border: Hsla,
    surface: Hsla,
    palette: StoragePalette,
}

#[expect(
    clippy::too_many_arguments,
    reason = "passes pre-resolved tile layout, colors, and callbacks without allocating"
)]
fn render_treemap_tile(
    state: &Entity<AppState>,
    style: &TileStyle,
    report: &StorageReport,
    slice: &StorageSlice,
    id: StorageId,
    rect: treemap::TreemapRect,
    color_slot: usize,
    metric: SizeMetric,
    hovered: Option<StorageId>,
    on_select: &SelectFn,
    on_hover: &HoverFn,
) -> AnyElement {
    let node = report.node(id);
    let base = style.palette.item_color(node.flags, color_slot);
    let abs = report.abs_path(id);
    let kind = node.kind;
    let name: SharedString = node.name.to_string().into();
    let size_pair = slice.size(report, id);
    let size_label = format_size(size_pair.get(metric));
    let pct = format!("{:.1}%", rect.share * 100.0);
    let tip = tile_tooltip(
        &name,
        node.flags.label(),
        &size_label,
        &pct,
        metric,
        size_pair,
    );
    let select = Rc::clone(on_select);
    let can_open = matches!(kind, StorageKind::Dir | StorageKind::File);
    let open_handler = storage_open_handler(can_open, on_select, kind, &abs);
    let menu_abs = abs.clone();
    let menu_state = state.clone();
    let hover = Rc::clone(on_hover);

    let (fill, stroke, tile_text) = tile_colors(style, base, rect, hovered == Some(id));
    let show_header = rect.container && rect.w >= 48.0 && rect.h >= HEADER_HEIGHT;
    let show_label = !rect.container && rect.w >= 42.0 && rect.h >= 22.0;
    let show_size = !rect.container && rect.w >= 96.0 && rect.h >= 44.0;

    div()
        .id(("treemap-tile", id.index()))
        .test_support()
        .role(if can_open { Role::Button } else { Role::Group })
        .aria_label(name.clone())
        .absolute()
        .left(px(rect.x))
        .top(px(rect.y))
        .w(px(rect.w))
        .h(px(rect.h))
        .p(px(1.))
        .child(
            div()
                .id(("treemap-body", id.index()))
                .size_full()
                .rounded(px(3.))
                .border_1()
                .border_color(stroke)
                .bg(fill)
                .overflow_hidden()
                .when(can_open, Styled::cursor_pointer)
                .tooltip(move |w, cx| crate::row::build_tooltip(tip.clone(), w, cx))
                .on_hover(move |&entered, _, cx| hover(id, entered, cx))
                .when(can_open, |el| {
                    let abs = abs.clone();
                    el.on_click(move |_, _, cx| select(kind, &abs, cx))
                })
                .when(show_header, |el| {
                    el.child(treemap_header(
                        name.clone(),
                        size_label.clone(),
                        rect.w,
                        tile_text,
                        style.muted,
                    ))
                })
                .when(show_label, |el| {
                    el.child(treemap_label(
                        name.clone(),
                        &size_label,
                        &pct,
                        show_size,
                        rect.depth > 0,
                        tile_text,
                    ))
                })
                .context_menu(move |menu, _, cx| {
                    crate::context_menu::build_storage_menu(
                        menu,
                        &menu_state,
                        kind,
                        menu_abs.clone(),
                        open_handler.clone(),
                        cx,
                    )
                }),
        )
        .into_any_element()
}

fn tile_colors(
    style: &TileStyle,
    base: Hsla,
    rect: treemap::TreemapRect,
    is_hovered: bool,
) -> (Hsla, Hsla, Hsla) {
    let fill = if rect.container {
        base.opacity(if style.dark { 0.24 } else { 0.14 })
    } else if rect.depth == 1 {
        base.opacity(if style.dark { 0.80 } else { 0.88 })
    } else {
        base.opacity(if style.dark { 0.88 } else { 0.94 })
    };
    let stroke = if is_hovered {
        style.fg
    } else if rect.container {
        base.opacity(0.65)
    } else {
        style.surface.opacity(if style.dark { 0.55 } else { 0.72 })
    };
    let text = if rect.container {
        style.fg
    } else {
        style.palette.tile_foreground
    };
    (fill, stroke, text)
}

#[expect(
    clippy::too_many_arguments,
    reason = "renders an area-conserving Others tile with drill-in or tail-scroll action"
)]
fn render_others_tile(
    style: &TileStyle,
    report: &StorageReport,
    focus: StorageId,
    parent: StorageId,
    count: usize,
    bytes: u64,
    rect: treemap::TreemapRect,
    on_select: &SelectFn,
    on_jump_tail: &JumpTailFn,
) -> AnyElement {
    let label: SharedString = if count == 1 {
        "1 other".into()
    } else {
        format!("{} others", grouped(count)).into()
    };
    let size_label = format_size(bytes);
    let pct = format!("{:.1}%", rect.share * 100.0);
    let tip: SharedString = format!("{label}\n{size_label} ({pct})").into();
    let show_label = rect.w >= 48.0 && rect.h >= 22.0;
    let show_size = rect.w >= 92.0 && rect.h >= 42.0;

    let drill_parent = parent != focus;
    let parent_abs = report.abs_path(parent);
    let select = Rc::clone(on_select);
    let jump_tail = Rc::clone(on_jump_tail);

    div()
        .id(("treemap-others", parent.index()))
        .test_support()
        .absolute()
        .left(px(rect.x))
        .top(px(rect.y))
        .w(px(rect.w))
        .h(px(rect.h))
        .p(px(1.))
        .child(
            div()
                .id(("treemap-others-body", parent.index()))
                .role(Role::Button)
                .aria_label(label.clone())
                .size_full()
                .rounded(px(3.))
                .border_1()
                .border_color(style.border)
                .bg(style.muted_bg)
                .overflow_hidden()
                .cursor_pointer()
                .tooltip(move |w, cx| crate::row::build_tooltip(tip.clone(), w, cx))
                .on_click(move |_, _, cx| {
                    if drill_parent {
                        select(StorageKind::Dir, &parent_abs, cx);
                    } else {
                        jump_tail(MAX_TILES - 1, cx);
                    }
                })
                .when(show_label, |el| {
                    el.child(treemap_label(
                        label,
                        &size_label,
                        &pct,
                        show_size,
                        rect.depth > 0,
                        style.fg,
                    ))
                }),
        )
        .into_any_element()
}

fn tile_tooltip(
    name: &SharedString,
    tag: Option<&'static str>,
    size_label: &str,
    pct: &str,
    metric: SizeMetric,
    size: explorer::SizePair,
) -> SharedString {
    let secondary = match metric {
        SizeMetric::Allocated => format!("{} logical", format_size(size.logical)),
        SizeMetric::Logical => format!("{} on disk", format_size(size.allocated)),
    };
    match tag {
        Some(tag) => format!("{name} ({tag})\n{size_label} ({pct}) · {secondary}"),
        None => format!("{name}\n{size_label} ({pct}) · {secondary}"),
    }
    .into()
}

fn treemap_header(
    name: SharedString,
    size_label: String,
    width: f32,
    tile_text: Hsla,
    muted: Hsla,
) -> impl IntoElement + use<> {
    h_flex()
        .h(px(HEADER_HEIGHT - 2.0))
        .px_1p5()
        .gap_1()
        .items_center()
        .justify_between()
        .text_xs()
        .text_color(tile_text)
        .child(div().min_w_0().flex_1().truncate().child(name))
        .when(width >= 120.0, |row| {
            row.child(
                div()
                    .flex_shrink_0()
                    .font_features(TABULAR_FIGURES.clone())
                    .text_color(muted)
                    .child(size_label),
            )
        })
}

fn treemap_label(
    name: SharedString,
    size_label: &str,
    pct: &str,
    show_size: bool,
    compact: bool,
    tile_text: Hsla,
) -> impl IntoElement + use<> {
    v_flex()
        .size_full()
        .map(|el| if compact { el.p_1() } else { el.p_1p5() })
        .gap_0p5()
        .overflow_hidden()
        .text_color(tile_text)
        .child(
            div()
                .flex_shrink_0()
                .w_full()
                .truncate()
                .text_xs()
                .child(name),
        )
        .when(show_size, |col| {
            col.child(
                div()
                    .flex_shrink_0()
                    .w_full()
                    .truncate()
                    .text_xs()
                    .opacity(0.90)
                    .font_features(TABULAR_FIGURES.clone())
                    .child(format!("{size_label} · {pct}")),
            )
        })
}

/// Interactive `PieChart` donut with leader lines and optional volume free space.
#[expect(
    clippy::too_many_arguments,
    reason = "passes pre-resolved report, slice, focus, volume, and filter handler"
)]
pub(super) fn render_pie(
    report: &StorageReport,
    slice: &StorageSlice,
    focus: StorageId,
    metric: SizeMetric,
    volume: Option<VolumeInfo>,
    include_free_space: bool,
    on_clear_filter: Option<ClearFilterFn>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let palette = StoragePalette::of(cx);
    let data = build_chart_data(
        report,
        slice,
        focus,
        metric,
        volume,
        include_free_space,
        &palette,
    );
    if data.is_empty() {
        return empty_chart(slice.is_filtered(), on_clear_filter, cx);
    }
    let label_color = theme.foreground;
    let muted_color = theme.muted_foreground;
    let line_color = theme.border;
    let total_label: SharedString = if include_free_space {
        volume.map_or_else(
            || format_size(slice.size(report, focus).get(metric)),
            |v| format_size(v.total),
        )
    } else {
        format_size(slice.size(report, focus).get(metric))
    }
    .into();
    let center_sub: SharedString = if include_free_space && volume.is_some() {
        "Volume"
    } else {
        match metric {
            SizeMetric::Allocated => "Allocated",
            SizeMetric::Logical => "Logical",
        }
    }
    .into();

    div()
        .id("storage-pie")
        .test_support()
        .relative()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .h_full()
        .px_4()
        .py_2()
        .child(container_query(move |size, _, _| {
            render_pie_canvas(
                data.clone(),
                size.width.as_f32(),
                size.height.as_f32(),
                label_color,
                muted_color,
                line_color,
                total_label.clone(),
                center_sub.clone(),
            )
        }))
        .into_any_element()
}

#[expect(
    clippy::too_many_arguments,
    reason = "draws the sized donut and optional center label inside container_query"
)]
fn render_pie_canvas(
    data: Vec<ChartDatum>,
    width: f32,
    height: f32,
    label_color: Hsla,
    muted_color: Hsla,
    line_color: Hsla,
    total_label: SharedString,
    center_sub: SharedString,
) -> impl IntoElement + use<> {
    let radius = (width * 0.25).min(height * 0.39).max(44.0);
    let show_center = radius * 0.54 >= 34.0;
    div()
        .relative()
        .size_full()
        .child(
            PieChart::new(data)
                .id("storage-pie-chart")
                .appear(false)
                .outer_radius(radius)
                .inner_radius_ratio(0.54)
                .pad_angle(0.015)
                .label_gap(12.)
                .label_color(label_color)
                .label_line_color(move |_| line_color)
                .value(|d| {
                    #[expect(
                        clippy::cast_possible_truncation,
                        reason = "PieChart API takes f32 values; relative proportions remain exact"
                    )]
                    let v = d.bytes as f32;
                    v
                })
                .color(|d| d.color)
                .label(|d| format!("{}  {:.1}%", d.name, d.share_pct).into())
                .tooltip_name(|d| d.name.clone())
                .tooltip_value(|d, _, _| {
                    format!("{} ({:.1}%)", format_size(d.raw_bytes), d.share_pct).into()
                }),
        )
        .when(show_center, |wrap| {
            wrap.child(
                v_flex()
                    .absolute()
                    .inset_0()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .text_sm()
                            .font_features(TABULAR_FIGURES.clone())
                            .text_color(label_color)
                            .child(total_label),
                    )
                    .child(div().text_xs().text_color(muted_color).child(center_sub)),
            )
        })
}

/// Interactive horizontal `BarChart` ranking top children of `focus`.
pub(super) fn render_bar(
    report: &StorageReport,
    slice: &StorageSlice,
    focus: StorageId,
    metric: SizeMetric,
    on_clear_filter: Option<ClearFilterFn>,
    cx: &App,
) -> AnyElement {
    let palette = StoragePalette::of(cx);
    let data = build_chart_data(report, slice, focus, metric, None, false, &palette);
    if data.is_empty() {
        return empty_chart(slice.is_filtered(), on_clear_filter, cx);
    }
    div()
        .id("storage-bar")
        .test_support()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .h_full()
        .p_2()
        .child(
            BarChart::new(data)
                .id("storage-bar-chart")
                .appear(false)
                .alignment(BarAlignment::Left)
                .band(|d| d.name.clone())
                .value(|d| d.bytes)
                .fill(|d, _, _, _| d.color)
                .label(|d| format!("{} ({:.1}%)", format_size(d.raw_bytes), d.share_pct))
                .corner_radii(Corners {
                    top_left: px(0.),
                    top_right: px(4.),
                    bottom_right: px(4.),
                    bottom_left: px(0.),
                })
                .max_band_width(px(28.))
                .value_axis(true)
                .value_tick_format(|v| {
                    #[expect(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "axis ticks represent non-negative byte counts"
                    )]
                    let bytes = v.max(0.0) as u64;
                    format_size(bytes)
                })
                .tooltip_title(|d| d.name.clone())
                .tooltip_value(|d, _| {
                    format!("{} ({:.1}%)", format_size(d.raw_bytes), d.share_pct).into()
                }),
        )
        .into_any_element()
}

/// Virtualized, clickable child breakdown list beside the active chart.
#[expect(
    clippy::too_many_arguments,
    reason = "passes pre-resolved report, slice, scroll handle, focus state, and callbacks"
)]
pub(super) fn render_breakdown_list(
    state: Entity<AppState>,
    report: Arc<StorageReport>,
    slice: Arc<StorageSlice>,
    children: Arc<[StorageId]>,
    focus: StorageId,
    metric: SizeMetric,
    hovered: Option<StorageId>,
    focused_index: Option<usize>,
    show_ring: bool,
    scroll: &UniformListScrollHandle,
    on_select: SelectFn,
    on_hover: HoverFn,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let total = slice.size(&report, focus).get(metric);
    let count = children.len();

    div()
        .id("storage-breakdown")
        .test_support()
        .relative()
        .size_full()
        .border_l_1()
        .border_color(theme.border)
        .child(
            uniform_list("storage-breakdown-list", count, move |range, _, cx| {
                let palette = StoragePalette::of(cx);
                range
                    .map(|ix| {
                        let id = children[ix];
                        let is_focused = show_ring && focused_index == Some(ix);
                        render_breakdown_row(
                            &state, &report, &slice, id, ix, total, metric, hovered, is_focused,
                            &palette, &on_select, &on_hover, cx,
                        )
                    })
                    .collect()
            })
            .track_scroll(scroll)
            .size_full()
            .p_1p5(),
        )
        .vertical_scrollbar(scroll)
        .into_any_element()
}

#[expect(
    clippy::too_many_arguments,
    reason = "maps one breakdown row directly from report state and callbacks"
)]
fn render_breakdown_row(
    state: &Entity<AppState>,
    report: &StorageReport,
    slice: &StorageSlice,
    id: StorageId,
    ix: usize,
    total: u64,
    metric: SizeMetric,
    hovered: Option<StorageId>,
    focused: bool,
    palette: &StoragePalette,
    on_select: &SelectFn,
    on_hover: &HoverFn,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let node = report.node(id);
    let bytes = slice.size(report, id).get(metric);
    let pct = share_pct(bytes, total);
    let swatch = palette.item_color(node.flags, ix);
    let can_open = matches!(node.kind, StorageKind::Dir | StorageKind::File);
    let abs = report.abs_path(id);
    let kind = node.kind;
    let select = Rc::clone(on_select);
    let open_handler = storage_open_handler(can_open, on_select, kind, &abs);
    let menu_abs = abs.clone();
    let menu_state = state.clone();
    let hover = Rc::clone(on_hover);
    let badge = node.flags.label();
    let icon = match node.kind {
        StorageKind::Dir => Icons::Folder,
        StorageKind::Unreadable => Icons::TriangleAlert,
        StorageKind::FileGroup => Icons::List,
        StorageKind::File => crate::row::file_icon(
            node.name
                .rsplit_once('.')
                .map_or("", |(_, ext)| ext)
                .to_ascii_lowercase()
                .as_str(),
        ),
    };

    // Outer fixed-height wrapper keeps uniform_list item cadence exact.
    div()
        .w_full()
        .h(px(30.))
        .py(px(1.))
        .child(
            h_flex()
                .id(("storage-item", id.index()))
                .test_support()
                .role(Role::ListItem)
                .aria_label(node.name.to_string())
                .relative()
                .size_full()
                .px_2()
                .gap_1p5()
                .items_center()
                .rounded_sm()
                .overflow_hidden()
                .bg(if hovered == Some(id) || focused {
                    theme.accent
                } else {
                    theme.background
                })
                .when(focused, |row| row.border_1().border_color(theme.ring))
                .when(can_open, Styled::cursor_pointer)
                .hover(|s| s.bg(theme.muted))
                .on_hover(move |&entered, _, cx| hover(id, entered, cx))
                .when(can_open, |row| {
                    row.on_click(move |_, _, cx| select(kind, &abs, cx))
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
                .child(div().size_2p5().rounded_xs().flex_shrink_0().bg(swatch))
                .child(Icon::new(icon).size_3p5().flex_shrink_0().text_color(
                    if node.kind == StorageKind::Dir {
                        theme.info
                    } else if node.kind == StorageKind::Unreadable {
                        theme.warning
                    } else {
                        theme.muted_foreground
                    },
                ))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .text_xs()
                        .text_color(theme.foreground)
                        .child(node.name.to_string()),
                )
                .when_some(badge, |row, label| {
                    row.child(hidden_tag(label, node.flags.bucket(), palette, cx))
                })
                .child(pct_cell(pct, cx))
                .child(size_cell_right(bytes, cx))
                .context_menu(move |menu, _, cx| {
                    crate::context_menu::build_storage_menu(
                        menu,
                        &menu_state,
                        kind,
                        menu_abs.clone(),
                        open_handler.clone(),
                        cx,
                    )
                }),
        )
        .into_any_element()
}

fn pct_cell(pct: f32, cx: &App) -> impl IntoElement + use<> {
    div()
        .flex_shrink_0()
        .w(px(38.))
        .flex()
        .justify_end()
        .text_xs()
        .font_features(TABULAR_FIGURES.clone())
        .text_color(cx.theme().muted_foreground)
        .child(format!("{pct:.1}%"))
}

fn size_cell_right(bytes: u64, cx: &App) -> impl IntoElement + use<> {
    div()
        .flex_shrink_0()
        .w(px(62.))
        .flex()
        .justify_end()
        .text_xs()
        .font_features(TABULAR_FIGURES.clone())
        .text_color(cx.theme().foreground)
        .child(format_size(bytes))
}

fn storage_open_handler(
    can_open: bool,
    on_select: &SelectFn,
    kind: StorageKind,
    abs: &Path,
) -> Option<crate::context_menu::MenuHandler> {
    can_open.then(|| {
        let select = Rc::clone(on_select);
        let abs = abs.to_path_buf();
        Rc::new(move |cx: &mut App| select(kind, &abs, cx)) as crate::context_menu::MenuHandler
    })
}

/// Canonical `Tag` pill for hidden/`.git`/ignored visibility categories with WCAG AA contrast.
pub(super) fn hidden_tag(
    label: &'static str,
    bucket: HiddenBucket,
    palette: &StoragePalette,
    cx: &App,
) -> impl IntoElement + use<> {
    let dark = cx.theme().is_dark();
    let fill = palette.bucket_color(bucket);
    let bg = fill.opacity(if dark { 0.22 } else { 0.12 });
    let fg = palette.bucket_text(bucket);
    let border = fill.opacity(if dark { 0.34 } else { 0.22 });
    Tag::custom(bg, fg, border)
        .xsmall()
        .flex_shrink_0()
        .child(label)
}

pub(super) fn empty_chart(
    filtered: bool,
    on_clear_filter: Option<ClearFilterFn>,
    cx: &App,
) -> AnyElement {
    let (icon, title) = if filtered {
        (Icons::ListFilter, "No matching items")
    } else {
        (Icons::Folder, "Empty folder")
    };
    let action = filtered.then_some(on_clear_filter).flatten().map(|clear| {
        Button::new("storage-empty-clear-filter")
            .outline()
            .small()
            .label("Clear filter")
            .on_click(move |_, _, cx| clear(cx))
    });
    Empty::new()
        .size_full()
        .header(
            EmptyHeader::new()
                .media(
                    EmptyMedia::new()
                        .with_variant(EmptyMediaVariant::Icon)
                        .child(Icon::new(icon).text_color(cx.theme().muted_foreground)),
                )
                .title(EmptyTitle::new().child(title)),
        )
        .when_some(action, |empty, btn| {
            empty.content(EmptyContent::new().child(btn))
        })
        .into_any_element()
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::sync::atomic::AtomicBool;

    use explorer::{StorageFilter, scan_storage};
    use gpui_kit::component::ThemeMode;

    use super::*;

    #[test]
    fn a_pie_with_free_space_is_of_the_disks_own_bytes() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("notes.txt"), vec![b'x'; 5_000]).unwrap();
        let sparse = fs::File::create(dir.path().join("disk.img")).unwrap();
        sparse.set_len(10 << 20).unwrap();
        let report = scan_storage(dir.path(), &AtomicBool::new(false), None).unwrap();
        let slice = report.slice(&StorageFilter::default());
        let volume = VolumeInfo {
            total: 1_000_000,
            available: 400_000,
        };
        let slices = |free_space| -> Vec<(String, u64)> {
            let palette = StoragePalette::for_mode(ThemeMode::Light);
            let (metric, volume) = (SizeMetric::Logical, Some(volume));
            let root = StorageId::ROOT;
            build_chart_data(&report, &slice, root, metric, volume, free_space, &palette)
                .iter()
                .map(|datum| (datum.name.to_string(), datum.raw_bytes))
                .collect()
        };
        let on_disk = report.node(StorageId::ROOT).size.allocated;
        assert_eq!(
            slices(true),
            [
                ("notes.txt".to_owned(), on_disk),
                ("Other on volume".to_owned(), 600_000 - on_disk),
                ("Free space".to_owned(), 400_000),
            ]
        );
        assert_eq!(
            slices(false),
            [
                ("disk.img".to_owned(), 10 << 20),
                ("notes.txt".to_owned(), 5_000),
            ]
        );
    }
}
