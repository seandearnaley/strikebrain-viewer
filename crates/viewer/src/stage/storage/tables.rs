//! Extensions and Top Files tables for the Storage view.

use std::path::PathBuf;
use std::rc::Rc;

use explorer::{SizeMetric, StorageId, StorageKind, StorageReport, format_storage_size};
use gpui_kit::component::menu::ContextMenuExt as _;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, div, prelude::*, px,
};

use super::charts::{Palette, hidden_pill};
use crate::explorer_panel::grouped;
use crate::row::file_icon;
use crate::theme::TABULAR_FIGURES;

pub(super) type OpenFileFn = Rc<dyn Fn(PathBuf, &mut App)>;

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "share percentages need display precision only"
)]
fn pct(part: u64, total: u64) -> f32 {
    if total == 0 {
        0.0
    } else {
        ((part as f64 / total as f64) * 100.0) as f32
    }
}

/// Ranked breakdown of space consumed per file extension across the scanned root.
pub(super) fn render_extensions(
    report: &StorageReport,
    metric: SizeMetric,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let palette = Palette::for_mode(theme.is_dark());
    let total = report.node(StorageId::ROOT).size.get(metric);
    let exts = report.extensions_sorted(metric);

    let header = h_flex()
        .flex_shrink_0()
        .h_7()
        .px_3()
        .gap_2()
        .items_center()
        .border_b_1()
        .border_color(theme.border)
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(div().flex_1().min_w_0().child("Extension"))
        .child(div().w_20().flex().justify_end().child("Files"))
        .child(div().w_20().flex().justify_end().child("Hidden"))
        .child(div().w(px(56.)).flex().justify_end().child("Share"))
        .child(div().w_20().flex().justify_end().child("Size"));

    let rows: Vec<AnyElement> = exts
        .into_iter()
        .take(150)
        .enumerate()
        .map(|(ix, stat)| render_extension_row(ix, stat, total, metric, palette, cx))
        .collect();

    v_flex()
        .id("storage-extensions")
        .test_support()
        .size_full()
        .child(header)
        .child(
            div()
                .flex_1()
                .min_h_0()
                .overflow_y_scrollbar()
                .child(v_flex().p_1().gap_0p5().children(rows)),
        )
        .into_any_element()
}

fn render_extension_row(
    ix: usize,
    stat: &explorer::ExtensionStat,
    total: u64,
    metric: SizeMetric,
    palette: Palette,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let bytes = stat.size.get(metric);
    let hidden = stat.hidden.get(metric);
    let share = pct(bytes, total);
    let color = palette.item_color(explorer::HiddenFlags::NONE, ix);
    let ext_label: SharedString = if stat.ext.is_empty() {
        "(no ext)".into()
    } else {
        format!(".{}", stat.ext).into()
    };
    h_flex()
        .id(("storage-ext", ix))
        .relative()
        .w_full()
        .h_7()
        .px_3()
        .gap_2()
        .items_center()
        .rounded_sm()
        .overflow_hidden()
        .child(
            div()
                .absolute()
                .left_0()
                .top(px(1.))
                .bottom(px(1.))
                .w(gpui_kit::relative((share / 100.0).clamp(0.0, 1.0)))
                .bg(color.opacity(if theme.is_dark() { 0.14 } else { 0.10 })),
        )
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .gap_2()
                .items_center()
                .child(div().size_2p5().rounded_xs().flex_shrink_0().bg(color))
                .child(
                    Icon::new(file_icon(&stat.ext))
                        .size_3p5()
                        .flex_shrink_0()
                        .text_color(theme.muted_foreground),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(theme.foreground)
                        .child(ext_label),
                ),
        )
        .child(
            div()
                .w_20()
                .flex()
                .justify_end()
                .text_xs()
                .font_features(TABULAR_FIGURES.clone())
                .text_color(theme.muted_foreground)
                .child(grouped(usize::try_from(stat.files).unwrap_or(usize::MAX))),
        )
        .child(
            div()
                .w_20()
                .flex()
                .justify_end()
                .text_xs()
                .font_features(TABULAR_FIGURES.clone())
                .text_color(if hidden > 0 {
                    palette.ignored
                } else {
                    theme.muted_foreground
                })
                .child(if hidden > 0 {
                    format_storage_size(hidden)
                } else {
                    "—".into()
                }),
        )
        .child(
            div()
                .w(px(56.))
                .flex()
                .justify_end()
                .text_xs()
                .font_features(TABULAR_FIGURES.clone())
                .text_color(theme.muted_foreground)
                .child(format!("{share:.1}%")),
        )
        .child(
            div()
                .w_20()
                .flex()
                .justify_end()
                .text_xs()
                .font_features(TABULAR_FIGURES.clone())
                .text_color(theme.foreground)
                .child(format_storage_size(bytes)),
        )
        .into_any_element()
}

/// Top largest files across the scanned root, clickable to open or reveal.
pub(super) fn render_top_files(
    report: &StorageReport,
    metric: SizeMetric,
    on_open: &OpenFileFn,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let palette = Palette::for_mode(theme.is_dark());
    let total = report.node(StorageId::ROOT).size.get(metric);

    let header = h_flex()
        .flex_shrink_0()
        .h_7()
        .px_3()
        .gap_2()
        .items_center()
        .border_b_1()
        .border_color(theme.border)
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(div().flex_1().min_w_0().child("File"))
        .child(div().w(px(56.)).flex().justify_end().child("Share"))
        .child(div().w_20().flex().justify_end().child("Logical"))
        .child(div().w_20().flex().justify_end().child("Allocated"));

    let rows: Vec<AnyElement> = report
        .top_files(metric)
        .iter()
        .enumerate()
        .map(|(ix, file)| {
            render_top_file_row(report, ix, file, total, metric, palette, on_open, cx)
        })
        .collect();

    v_flex()
        .id("storage-top-files")
        .test_support()
        .size_full()
        .child(header)
        .child(
            div()
                .flex_1()
                .min_h_0()
                .overflow_y_scrollbar()
                .child(v_flex().p_1().gap_0p5().children(rows)),
        )
        .into_any_element()
}

#[expect(
    clippy::too_many_arguments,
    reason = "maps one top-file row directly from report state and callback"
)]
fn render_top_file_row(
    report: &StorageReport,
    ix: usize,
    file: &explorer::TopFile,
    total: u64,
    metric: SizeMetric,
    palette: Palette,
    on_open: &OpenFileFn,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let share = pct(file.size.get(metric), total);
    let abs = top_file_abs(report, &file.rel_path);
    let badge = file.flags.label();
    let open = Rc::clone(on_open);
    let menu_open = Rc::clone(on_open);
    let menu_abs = abs.clone();
    let open_handler: crate::context_menu::ReindexHandler =
        Rc::new(move |cx: &mut App| menu_open(menu_abs.clone(), cx));
    let ctx_abs = abs.clone();
    let bar_color = palette.item_color(file.flags, ix);
    h_flex()
        .id(("storage-top-file", ix))
        .test_support()
        .relative()
        .w_full()
        .h_10()
        .px_3()
        .gap_2()
        .items_center()
        .rounded_sm()
        .overflow_hidden()
        .cursor_pointer()
        .hover(|s| s.bg(theme.muted))
        .on_click(move |_, _, cx| open(abs.clone(), cx))
        .child(
            div()
                .absolute()
                .left_0()
                .top(px(1.))
                .bottom(px(1.))
                .w(gpui_kit::relative((share / 100.0).clamp(0.0, 1.0)))
                .bg(bar_color.opacity(if theme.is_dark() { 0.12 } else { 0.08 })),
        )
        .child(
            Icon::new(file_icon(&file.ext))
                .size_4()
                .flex_shrink_0()
                .text_color(theme.muted_foreground),
        )
        .child(top_file_label(file, badge, palette, cx))
        .child(
            div()
                .w(px(56.))
                .flex()
                .justify_end()
                .text_xs()
                .font_features(TABULAR_FIGURES.clone())
                .text_color(theme.muted_foreground)
                .child(format!("{share:.1}%")),
        )
        .child(size_cell(
            file.size.logical,
            metric == SizeMetric::Logical,
            cx,
        ))
        .child(size_cell(
            file.size.allocated,
            metric == SizeMetric::Allocated,
            cx,
        ))
        .context_menu(move |menu, _, _| {
            crate::context_menu::build_storage_menu(
                menu,
                StorageKind::File,
                ctx_abs.clone(),
                Some(open_handler.clone()),
            )
        })
        .into_any_element()
}

fn top_file_abs(report: &StorageReport, rel_path: &str) -> PathBuf {
    let mut path = report.root().to_path_buf();
    for part in rel_path.split('/').filter(|p| !p.is_empty()) {
        path.push(part);
    }
    path
}

fn top_file_label(
    file: &explorer::TopFile,
    badge: Option<&'static str>,
    palette: Palette,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let parent_rel = file
        .rel_path
        .rsplit_once('/')
        .map_or("", |(parent, _)| parent)
        .to_owned();
    v_flex()
        .flex_1()
        .min_w_0()
        .gap_0()
        .child(
            h_flex()
                .min_w_0()
                .gap_1p5()
                .items_center()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(theme.foreground)
                        .child(file.name.to_string()),
                )
                .when_some(badge, |row, label| {
                    row.child(hidden_pill(label, file.flags.bucket(), palette, cx))
                }),
        )
        .when(!parent_rel.is_empty(), |col| {
            col.child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(parent_rel),
            )
        })
}

fn size_cell(bytes: u64, active: bool, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    div()
        .w_20()
        .flex()
        .justify_end()
        .text_xs()
        .font_features(TABULAR_FIGURES.clone())
        .text_color(if active {
            theme.foreground
        } else {
            theme.muted_foreground
        })
        .child(format_storage_size(bytes))
}
