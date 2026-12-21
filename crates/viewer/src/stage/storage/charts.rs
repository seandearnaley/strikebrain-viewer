//! Storage visualizations: interactive nested Treemap, `PieChart` donut
//! (with optional volume free space), horizontal `BarChart`, and clickable
//! breakdown list.

use std::path::PathBuf;
use std::rc::Rc;

use explorer::{
    HiddenBucket, HiddenFlags, SizeMetric, StorageId, StorageKind, StorageReport,
    format_storage_size,
};
use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::chart::{BarChart, PieChart};
use gpui_kit::component::menu::ContextMenuExt as _;
use gpui_kit::component::plot::shape::BarAlignment;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, h_flex, hsl, v_flex};
use gpui_kit::{
    AnyElement, App, Corners, Hsla, IntoElement, ParentElement as _, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, container_query, div,
    prelude::*, px,
};

use super::treemap::{self, HEADER_HEIGHT};
use super::volume::VolumeInfo;
use crate::theme::TABULAR_FIGURES;

/// Maximum top slices shown individually in Pie/Bar charts before folding into `Others`.
const MAX_CHART_SLICES: usize = 9;

/// Semantic palette for visibility buckets in both light and dark themes.
#[derive(Clone, Copy, Debug)]
pub(super) struct Palette {
    pub(super) visible: Hsla,
    pub(super) ignored: Hsla,
    pub(super) git: Hsla,
    pub(super) dotfile: Hsla,
    pub(super) free: Hsla,
    pub(super) other_volume: Hsla,
    series: [Hsla; 8],
}

impl Palette {
    pub(super) fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                visible: hsl(214., 62., 58.),
                ignored: hsl(32., 88., 56.),
                git: hsl(274., 54., 64.),
                dotfile: hsl(178., 46., 50.),
                free: hsl(146., 38., 48.),
                other_volume: hsl(30., 6., 34.),
                // Reserved hues stay off this series so visible items never masquerade
                // as Ignored (amber), .git (violet), or Hidden dotfiles (teal).
                series: [
                    hsl(214., 62., 58.),
                    hsl(200., 54., 52.),
                    hsl(228., 50., 62.),
                    hsl(12., 58., 58.),
                    hsl(206., 36., 54.),
                    hsl(344., 44., 58.),
                    hsl(218., 44., 48.),
                    hsl(48., 48., 52.),
                ],
            }
        } else {
            Self {
                visible: hsl(214., 58., 46.),
                ignored: hsl(30., 90., 45.),
                git: hsl(274., 50., 50.),
                dotfile: hsl(178., 50., 36.),
                free: hsl(146., 42., 38.),
                other_volume: hsl(30., 8., 72.),
                series: [
                    hsl(214., 58., 46.),
                    hsl(200., 56., 40.),
                    hsl(228., 46., 52.),
                    hsl(12., 56., 48.),
                    hsl(206., 34., 44.),
                    hsl(344., 42., 48.),
                    hsl(218., 48., 38.),
                    hsl(48., 52., 38.),
                ],
            }
        }
    }

    pub(super) fn bucket_color(self, bucket: HiddenBucket) -> Hsla {
        match bucket {
            HiddenBucket::Visible => self.visible,
            HiddenBucket::Ignored => self.ignored,
            HiddenBucket::Git => self.git,
            HiddenBucket::Dotfile => self.dotfile,
        }
    }

    /// Assigns semantic hue for hidden/`.git`/dotfile entries, otherwise cycles `series`.
    pub(super) fn item_color(self, flags: HiddenFlags, index: usize) -> Hsla {
        match flags.bucket() {
            HiddenBucket::Visible => self.series[index % self.series.len()],
            other => self.bucket_color(other),
        }
    }
}

/// Callback invoked when the user activates a node in a chart or breakdown list.
pub(super) type SelectFn = Rc<dyn Fn(StorageId, StorageKind, PathBuf, &mut App)>;
/// Callback invoked when hovering a treemap node.
pub(super) type HoverFn = Rc<dyn Fn(Option<StorageId>, &mut App)>;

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
fn share_pct(part: u64, total: u64) -> f32 {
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
    focus: StorageId,
    metric: SizeMetric,
    volume: Option<VolumeInfo>,
    include_free_space: bool,
    palette: Palette,
) -> Vec<ChartDatum> {
    let children = report.children_sorted(focus, metric);
    let folder_bytes = report.node(focus).size.get(metric);
    let root_bytes = report.node(StorageId::ROOT).size.get(metric);
    let vol_total = if include_free_space {
        volume.map(|v| v.total).filter(|&t| t > 0)
    } else {
        None
    };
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
    for (ix, &child_id) in children.iter().enumerate() {
        let node = report.node(child_id);
        let bytes = node.size.get(metric);
        if bytes == 0 {
            continue;
        }
        if ix < limit {
            data.push(ChartDatum {
                name: node.name.to_string().into(),
                bytes: bytes as f64,
                raw_bytes: bytes,
                share_pct: share_pct(bytes, denom),
                color: palette.item_color(node.flags, ix),
            });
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
        let outside_folder = if focus == StorageId::ROOT {
            vol.other_used(root_bytes)
        } else {
            vol.used().saturating_sub(folder_bytes)
        };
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

/// Interactive nested squarified treemap with hover readout and drill-down.
pub(super) fn render_treemap(
    report: std::sync::Arc<StorageReport>,
    focus: StorageId,
    metric: SizeMetric,
    hovered: Option<StorageId>,
    on_select: SelectFn,
    on_hover: HoverFn,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let dark = theme.is_dark();
    let palette = Palette::for_mode(dark);
    let bg = theme.sidebar.opacity(if dark { 0.55 } else { 0.65 });
    let border = theme.border;
    let fg = theme.foreground;
    let muted = theme.muted_foreground;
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
        .child(container_query(move |size, _, _| {
            let rects = treemap::layout(
                &report,
                focus,
                metric,
                size.width.as_f32(),
                size.height.as_f32(),
            );
            if rects.is_empty() {
                return div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_sm()
                    .text_color(muted)
                    .child("Empty folder")
                    .into_any_element();
            }
            let direct_rank: std::collections::HashMap<StorageId, usize> = report
                .children_sorted(focus, metric)
                .into_iter()
                .enumerate()
                .map(|(ix, id)| (id, ix))
                .collect();
            let children: Vec<AnyElement> = rects
                .into_iter()
                .map(|rect| {
                    let node = report.node(rect.id);
                    let rank = direct_rank
                        .get(&rect.id)
                        .copied()
                        .or_else(|| node.parent.and_then(|p| direct_rank.get(&p).copied()))
                        .unwrap_or(rect.id.index());
                    let color_slot = if rect.depth == 1 {
                        rank + (rect.id.index() % 3)
                    } else {
                        rank
                    };
                    render_treemap_tile(
                        &TileStyle {
                            dark,
                            fg,
                            muted,
                            surface,
                            palette,
                        },
                        &report,
                        rect,
                        color_slot,
                        metric,
                        hovered,
                        &on_select,
                        &on_hover,
                    )
                })
                .collect();
            div()
                .relative()
                .size_full()
                .children(children)
                .into_any_element()
        }));

    canvas.into_any_element()
}

struct TileStyle {
    dark: bool,
    fg: Hsla,
    muted: Hsla,
    surface: Hsla,
    palette: Palette,
}

#[expect(
    clippy::too_many_arguments,
    reason = "passes pre-resolved tile layout, colors, and callbacks without allocating"
)]
fn render_treemap_tile(
    style: &TileStyle,
    report: &StorageReport,
    rect: treemap::TreemapRect,
    color_slot: usize,
    metric: SizeMetric,
    hovered: Option<StorageId>,
    on_select: &SelectFn,
    on_hover: &HoverFn,
) -> AnyElement {
    let node = report.node(rect.id);
    let base = style.palette.item_color(node.flags, color_slot);
    let is_hovered = hovered == Some(rect.id);
    let abs = report.abs_path(rect.id);
    let kind = node.kind;
    let id = rect.id;
    let name: SharedString = node.name.to_string().into();
    let size_label = format_storage_size(node.size.get(metric));
    let pct = format!("{:.1}%", rect.share * 100.0);
    let tip = tile_tooltip(
        &name,
        node.flags.label(),
        &size_label,
        &pct,
        node.size.logical,
    );
    let select = Rc::clone(on_select);
    let can_open = matches!(kind, StorageKind::Dir | StorageKind::File);
    let open_handler = storage_open_handler(can_open, on_select, id, kind, &abs);
    let menu_abs = abs.clone();
    let hover = Rc::clone(on_hover);

    let fill = if rect.container {
        base.opacity(if style.dark { 0.24 } else { 0.16 })
    } else if rect.depth == 1 {
        base.opacity(if style.dark { 0.72 } else { 0.76 })
    } else {
        base.opacity(if style.dark { 0.80 } else { 0.84 })
    };
    let stroke = if is_hovered {
        style.fg
    } else if rect.container {
        base.opacity(0.65)
    } else {
        style.surface.opacity(if style.dark { 0.55 } else { 0.72 })
    };
    let show_header = rect.container && rect.w >= 48.0 && rect.h >= HEADER_HEIGHT;
    let show_label = !rect.container && rect.w >= 54.0 && rect.h >= 24.0;
    let show_size = !rect.container && rect.w >= 96.0 && rect.h >= 44.0;
    let tile_text = if rect.container {
        style.fg
    } else {
        hsl(0., 0., 100.)
    };

    div()
        .id(("treemap-tile", id.index()))
        .test_support()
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
                .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
                .on_hover(move |&entered, _, cx| {
                    hover(entered.then_some(id), cx);
                })
                .when(can_open, |el| {
                    let abs = abs.clone();
                    el.on_click(move |_, _, cx| {
                        select(id, kind, abs.clone(), cx);
                    })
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
                        tile_text,
                    ))
                })
                .context_menu(move |menu, _, _| {
                    crate::context_menu::build_storage_menu(
                        menu,
                        kind,
                        menu_abs.clone(),
                        open_handler.clone(),
                    )
                }),
        )
        .into_any_element()
}

fn tile_tooltip(
    name: &SharedString,
    tag: Option<&'static str>,
    size_label: &str,
    pct: &str,
    logical: u64,
) -> SharedString {
    match tag {
        Some(tag) => format!(
            "{name} ({tag})\n{size_label} ({pct}) · {} logical",
            format_storage_size(logical)
        ),
        None => format!(
            "{name}\n{size_label} ({pct}) · {} logical",
            format_storage_size(logical)
        ),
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
    tile_text: Hsla,
) -> impl IntoElement + use<> {
    v_flex()
        .size_full()
        .p_1p5()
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
                    .opacity(0.88)
                    .font_features(TABULAR_FIGURES.clone())
                    .child(format!("{size_label} · {pct}")),
            )
        })
}

/// Interactive `PieChart` donut with leader lines and optional volume free space.
pub(super) fn render_pie(
    report: &StorageReport,
    focus: StorageId,
    metric: SizeMetric,
    volume: Option<VolumeInfo>,
    include_free_space: bool,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let palette = Palette::for_mode(theme.is_dark());
    let data = build_chart_data(report, focus, metric, volume, include_free_space, palette);
    if data.is_empty() {
        return empty_chart("Empty folder", cx);
    }
    let label_color = theme.foreground;
    let line_color = theme.border;
    let total_label = if include_free_space {
        volume.map_or_else(
            || format_storage_size(report.node(focus).size.get(metric)),
            |v| format_storage_size(v.total),
        )
    } else {
        format_storage_size(report.node(focus).size.get(metric))
    };
    let center_sub = if include_free_space && volume.is_some() {
        "Volume"
    } else {
        match metric {
            SizeMetric::Allocated => "Allocated",
            SizeMetric::Logical => "Logical",
        }
    };

    div()
        .id("storage-pie")
        .test_support()
        .relative()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .h_full()
        .px_6()
        .py_2()
        .child(container_query(move |size, _, _| {
            let radius = (size.width.as_f32() * 0.22)
                .min(size.height.as_f32() * 0.36)
                .max(48.0);
            PieChart::new(data.clone())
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
                    format!("{} ({:.1}%)", format_storage_size(d.raw_bytes), d.share_pct).into()
                })
        }))
        .child(
            v_flex()
                .absolute()
                .inset_0()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_sm()
                        .font_features(TABULAR_FIGURES.clone())
                        .text_color(theme.foreground)
                        .child(total_label),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(center_sub),
                ),
        )
        .into_any_element()
}

/// Interactive horizontal `BarChart` ranking top children of `focus`.
pub(super) fn render_bar(
    report: &StorageReport,
    focus: StorageId,
    metric: SizeMetric,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let palette = Palette::for_mode(theme.is_dark());
    let data = build_chart_data(report, focus, metric, None, false, palette);
    if data.is_empty() {
        return empty_chart("Empty folder", cx);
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
                .label(|d| format!("{} ({:.1}%)", format_storage_size(d.raw_bytes), d.share_pct))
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
                    format_storage_size(bytes)
                })
                .tooltip_title(|d| d.name.clone())
                .tooltip_value(|d, _| {
                    format!("{} ({:.1}%)", format_storage_size(d.raw_bytes), d.share_pct).into()
                }),
        )
        .into_any_element()
}

/// Interactive child breakdown list beside the active chart.
pub(super) fn render_breakdown_list(
    report: &StorageReport,
    focus: StorageId,
    metric: SizeMetric,
    hovered: Option<StorageId>,
    on_select: &SelectFn,
    on_hover: &HoverFn,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let palette = Palette::for_mode(theme.is_dark());
    let total = report.node(focus).size.get(metric);
    let rows: Vec<AnyElement> = report
        .children_sorted(focus, metric)
        .into_iter()
        .take(40)
        .enumerate()
        .map(|(ix, id)| {
            render_breakdown_row(
                report, id, ix, total, metric, hovered, palette, on_select, on_hover, cx,
            )
        })
        .collect();

    div()
        .id("storage-breakdown")
        .test_support()
        .w(px(320.))
        .flex_shrink_0()
        .h_full()
        .border_l_1()
        .border_color(theme.border)
        .child(
            div()
                .size_full()
                .overflow_y_scrollbar()
                .child(v_flex().p_1p5().gap_0p5().children(rows)),
        )
        .into_any_element()
}

#[expect(
    clippy::too_many_arguments,
    reason = "maps one breakdown row directly from report state and callbacks"
)]
fn render_breakdown_row(
    report: &StorageReport,
    id: StorageId,
    ix: usize,
    total: u64,
    metric: SizeMetric,
    hovered: Option<StorageId>,
    palette: Palette,
    on_select: &SelectFn,
    on_hover: &HoverFn,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let node = report.node(id);
    let bytes = node.size.get(metric);
    let pct = share_pct(bytes, total);
    let swatch = palette.item_color(node.flags, ix);
    let can_open = matches!(node.kind, StorageKind::Dir | StorageKind::File);
    let abs = report.abs_path(id);
    let kind = node.kind;
    let select = Rc::clone(on_select);
    let open_handler = storage_open_handler(can_open, on_select, id, kind, &abs);
    let menu_abs = abs.clone();
    let hover = Rc::clone(on_hover);
    let badge = node.flags.label();
    let icon = match node.kind {
        StorageKind::Dir => Icons::Folder,
        StorageKind::Unreadable => Icons::TriangleAlert,
        StorageKind::FileGroup => Icons::List,
        StorageKind::File => Icons::File,
    };
    h_flex()
        .id(("storage-item", id.index()))
        .test_support()
        .relative()
        .w_full()
        .h_7()
        .px_2()
        .gap_1p5()
        .items_center()
        .rounded_sm()
        .overflow_hidden()
        .bg(if hovered == Some(id) {
            theme.accent
        } else {
            theme.background
        })
        .when(can_open, Styled::cursor_pointer)
        .hover(|s| s.bg(theme.muted))
        .on_hover(move |&entered, _, cx| hover(entered.then_some(id), cx))
        .when(can_open, |row| {
            row.on_click(move |_, _, cx| select(id, kind, abs.clone(), cx))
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
            row.child(hidden_pill(label, node.flags.bucket(), palette, cx))
        })
        .child(pct_cell(pct, cx))
        .child(size_cell_right(bytes, cx))
        .context_menu(move |menu, _, _| {
            crate::context_menu::build_storage_menu(
                menu,
                kind,
                menu_abs.clone(),
                open_handler.clone(),
            )
        })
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
        .child(format_storage_size(bytes))
}

fn storage_open_handler(
    can_open: bool,
    on_select: &SelectFn,
    id: StorageId,
    kind: StorageKind,
    abs: &std::path::Path,
) -> Option<crate::context_menu::ReindexHandler> {
    can_open.then(|| {
        let select = Rc::clone(on_select);
        let abs = abs.to_path_buf();
        Rc::new(move |cx: &mut App| select(id, kind, abs.clone(), cx))
            as crate::context_menu::ReindexHandler
    })
}

pub(super) fn hidden_pill(
    label: &'static str,
    bucket: HiddenBucket,
    palette: Palette,
    cx: &App,
) -> impl IntoElement + use<> {
    let color = palette.bucket_color(bucket);
    div()
        .flex_shrink_0()
        .px_1p5()
        .py(px(1.))
        .rounded_sm()
        .bg(color.opacity(if cx.theme().is_dark() { 0.22 } else { 0.14 }))
        .text_xs()
        .text_color(color)
        .child(label)
}

fn empty_chart(label: &'static str, cx: &App) -> AnyElement {
    div()
        .flex_1()
        .min_h_0()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(label)
        .into_any_element()
}
