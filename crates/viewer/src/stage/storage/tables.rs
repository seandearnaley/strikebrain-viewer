//! Virtualized, sortable Extensions and Top Files tables for the Storage view.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use explorer::{
    Direction, HiddenBucket, SizeMetric, SizePair, StorageFilter, StorageKind, StorageReport,
    TopFile, compare_names, format_size,
};
use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::Button;
use gpui_kit::component::empty::{
    Empty, EmptyContent, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle,
};
use gpui_kit::component::menu::ContextMenuExt as _;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, Div, Entity, FontWeight, IntoElement, ParentElement as _, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, UniformListScrollHandle,
    div, prelude::*, px, uniform_list,
};

use super::charts::{ClearFilterFn, hidden_tag, share_pct};
use crate::explorer_panel::grouped;
use crate::row::file_icon;
use crate::stage::render::path_key;
use crate::state::AppState;
use crate::theme::{StoragePalette, TABULAR_FIGURES};

pub(super) type OpenFileFn = Rc<dyn Fn(PathBuf, &mut App)>;
pub(super) type FilterExtFn = Rc<dyn Fn(String, &mut App)>;
pub(super) type ExtSortFn = Rc<dyn Fn(ExtSortKey, &mut App)>;
pub(super) type TopSortFn = Rc<dyn Fn(TopSortKey, &mut App)>;
/// A row, and whether the pointer came over it or left it.
pub(super) type RowHoverFn = Rc<dyn Fn(usize, bool, &mut App)>;

/// Sortable columns of the Extensions table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ExtSortKey {
    Name,
    Files,
    Hidden,
    #[default]
    Size,
}

/// Active sort column and direction for the Extensions table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ExtSort {
    pub(super) key: ExtSortKey,
    pub(super) direction: Direction,
}

impl Default for ExtSort {
    fn default() -> Self {
        Self {
            key: ExtSortKey::Size,
            direction: Direction::Descending,
        }
    }
}

impl ExtSort {
    pub(super) fn toggle(&mut self, key: ExtSortKey) {
        if self.key == key {
            self.direction = match self.direction {
                Direction::Ascending => Direction::Descending,
                Direction::Descending => Direction::Ascending,
            };
        } else {
            self.key = key;
            self.direction = match key {
                ExtSortKey::Name => Direction::Ascending,
                ExtSortKey::Files | ExtSortKey::Hidden | ExtSortKey::Size => Direction::Descending,
            };
        }
    }
}

/// Sortable columns of the Top Files table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum TopSortKey {
    Name,
    #[default]
    ActiveMetric,
    Logical,
    Allocated,
}

/// Active sort column and direction for the Top Files table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TopSort {
    pub(super) key: TopSortKey,
    pub(super) direction: Direction,
}

impl Default for TopSort {
    fn default() -> Self {
        Self {
            key: TopSortKey::ActiveMetric,
            direction: Direction::Descending,
        }
    }
}

impl TopSort {
    pub(super) fn toggle(&mut self, key: TopSortKey, metric: SizeMetric) {
        let effective = match self.key {
            TopSortKey::ActiveMetric => match metric {
                SizeMetric::Allocated => TopSortKey::Allocated,
                SizeMetric::Logical => TopSortKey::Logical,
            },
            other => other,
        };
        if effective == key {
            self.key = key;
            self.direction = match self.direction {
                Direction::Ascending => Direction::Descending,
                Direction::Descending => Direction::Ascending,
            };
        } else {
            self.key = key;
            self.direction = match key {
                TopSortKey::Name => Direction::Ascending,
                TopSortKey::ActiveMetric | TopSortKey::Logical | TopSortKey::Allocated => {
                    Direction::Descending
                }
            };
        }
    }
}

/// One pre-sorted extension row for virtualization and keyboard navigation.
#[derive(Clone, Debug)]
pub(super) struct ExtRow {
    pub(super) ext: Arc<str>,
    pub(super) size: SizePair,
    pub(super) hidden: SizePair,
    pub(super) files: u64,
}

/// Collects and sorts filtered extension rows for the active metric and sort order.
pub(super) fn sorted_extensions(
    report: &StorageReport,
    filter: &StorageFilter,
    metric: SizeMetric,
    sort: ExtSort,
) -> Vec<ExtRow> {
    let mut rows: Vec<ExtRow> = report
        .extensions_filtered(metric, filter)
        .into_iter()
        .map(|(stat, effective_size)| ExtRow {
            ext: Arc::clone(&stat.ext),
            size: effective_size,
            hidden: match filter.bucket {
                None => stat.buckets.hidden(),
                Some(HiddenBucket::Visible) => SizePair::default(),
                Some(_) => effective_size,
            },
            files: stat.files_for(filter.bucket),
        })
        .collect();
    rows.sort_by(|a, b| {
        let ord = match sort.key {
            ExtSortKey::Name => compare_names(&a.ext, &b.ext),
            ExtSortKey::Files => a
                .files
                .cmp(&b.files)
                .then_with(|| a.size.get(metric).cmp(&b.size.get(metric))),
            ExtSortKey::Hidden => a
                .hidden
                .get(metric)
                .cmp(&b.hidden.get(metric))
                .then_with(|| a.size.get(metric).cmp(&b.size.get(metric))),
            ExtSortKey::Size => a
                .size
                .get(metric)
                .cmp(&b.size.get(metric))
                .then_with(|| a.files.cmp(&b.files)),
        };
        let directed = match sort.direction {
            Direction::Ascending => ord,
            Direction::Descending => ord.reverse(),
        };
        directed.then_with(|| compare_names(&a.ext, &b.ext))
    });
    rows
}

/// Collects and sorts filtered top files for the active metric and sort order.
pub(super) fn sorted_top_files(
    report: &StorageReport,
    filter: &StorageFilter,
    metric: SizeMetric,
    sort: TopSort,
) -> Vec<TopFile> {
    let pool = match sort.key {
        TopSortKey::Logical => SizeMetric::Logical,
        TopSortKey::Allocated => SizeMetric::Allocated,
        TopSortKey::Name | TopSortKey::ActiveMetric => metric,
    };
    let mut rows: Vec<TopFile> = report
        .top_files_filtered(pool, filter)
        .into_iter()
        .cloned()
        .collect();
    rows.sort_by(|a, b| {
        let ord = match sort.key {
            TopSortKey::Name => compare_names(&a.name, &b.name),
            TopSortKey::ActiveMetric => a.size.get(metric).cmp(&b.size.get(metric)),
            TopSortKey::Logical => a.size.logical.cmp(&b.size.logical),
            TopSortKey::Allocated => a.size.allocated.cmp(&b.size.allocated),
        };
        let directed = match sort.direction {
            Direction::Ascending => ord,
            Direction::Descending => ord.reverse(),
        };
        directed.then_with(|| compare_names(&a.rel_path, &b.rel_path))
    });
    rows
}

/// Virtualized ranked breakdown of space consumed per file extension.
#[expect(
    clippy::too_many_arguments,
    reason = "passes pre-sorted rows, scroll handle, focus state, sort order, and callbacks"
)]
pub(super) fn render_extensions(
    state: Entity<AppState>,
    rows: Arc<[ExtRow]>,
    total: u64,
    metric: SizeMetric,
    sort: ExtSort,
    filtered: bool,
    focused_index: Option<usize>,
    show_ring: bool,
    scroll: &UniformListScrollHandle,
    on_sort: ExtSortFn,
    on_filter_ext: FilterExtFn,
    on_hover: RowHoverFn,
    on_clear_filter: Option<ClearFilterFn>,
    cx: &App,
) -> AnyElement {
    let header = render_extensions_header(sort, on_sort, cx);

    let body: AnyElement = if rows.is_empty() {
        empty_table(
            filtered,
            "No matching extensions",
            "No files",
            on_clear_filter,
            cx,
        )
    } else {
        let count = rows.len();
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(
                uniform_list("storage-extensions-list", count, move |range, _, cx| {
                    let palette = StoragePalette::of(cx);
                    range
                        .map(|ix| {
                            let row = &rows[ix];
                            let focused = show_ring && focused_index == Some(ix);
                            render_extension_row(
                                &state,
                                ix,
                                row,
                                total,
                                metric,
                                focused,
                                &palette,
                                &on_filter_ext,
                                &on_hover,
                                cx,
                            )
                        })
                        .collect()
                })
                .track_scroll(scroll)
                .size_full()
                .p_1(),
            )
            .vertical_scrollbar(scroll)
            .into_any_element()
    };

    v_flex()
        .id("storage-extensions")
        .test_support()
        .size_full()
        .child(header)
        .child(body)
        .into_any_element()
}

fn render_extensions_header(
    sort: ExtSort,
    on_sort: ExtSortFn,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    h_flex()
        .flex_shrink_0()
        .h_7()
        .px_3()
        .gap_2()
        .items_center()
        .border_b_1()
        .border_color(theme.border)
        .child(sort_header_cell(
            div().flex_1().min_w_0(),
            "storage-ext-sort-name",
            "Extension",
            false,
            sort.key == ExtSortKey::Name,
            sort.direction,
            {
                let on_sort = Rc::clone(&on_sort);
                Rc::new(move |cx| on_sort(ExtSortKey::Name, cx))
            },
            cx,
        ))
        .child(sort_header_cell(
            div().w_20(),
            "storage-ext-sort-files",
            "Files",
            true,
            sort.key == ExtSortKey::Files,
            sort.direction,
            {
                let on_sort = Rc::clone(&on_sort);
                Rc::new(move |cx| on_sort(ExtSortKey::Files, cx))
            },
            cx,
        ))
        .child(sort_header_cell(
            div().w_20(),
            "storage-ext-sort-hidden",
            "Hidden",
            true,
            sort.key == ExtSortKey::Hidden,
            sort.direction,
            {
                let on_sort = Rc::clone(&on_sort);
                Rc::new(move |cx| on_sort(ExtSortKey::Hidden, cx))
            },
            cx,
        ))
        .child(
            div()
                .w(px(56.))
                .flex()
                .justify_end()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .child("Share"),
        )
        .child(sort_header_cell(
            div().w_20(),
            "storage-ext-sort-size",
            "Size",
            true,
            sort.key == ExtSortKey::Size,
            sort.direction,
            Rc::new(move |cx| on_sort(ExtSortKey::Size, cx)),
            cx,
        ))
}

#[expect(
    clippy::too_many_arguments,
    reason = "maps one extension row directly from pre-sorted table data"
)]
fn render_extension_row(
    state: &Entity<AppState>,
    ix: usize,
    stat: &ExtRow,
    total: u64,
    metric: SizeMetric,
    focused: bool,
    palette: &StoragePalette,
    on_filter_ext: &FilterExtFn,
    on_hover: &RowHoverFn,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let bytes = stat.size.get(metric);
    let hidden = stat.hidden.get(metric);
    let share = share_pct(bytes, total);
    let color = palette.item_color(explorer::HiddenFlags::NONE, ix);
    let ext_label: SharedString = if stat.ext.is_empty() {
        "(no ext)".into()
    } else {
        format!(".{}", stat.ext).into()
    };
    let ext_key = ext_hash(&stat.ext);
    let filter_ext = Rc::clone(on_filter_ext);
    let hover = Rc::clone(on_hover);
    let can_filter = !stat.ext.is_empty();
    let click_ext = stat.ext.to_string();
    let menu_ext = stat.ext.to_string();
    let menu_state = state.clone();

    div()
        .w_full()
        .h(px(30.))
        .py(px(1.))
        .child(
            h_flex()
                .id(("storage-ext", ext_key))
                .test_support()
                .role(Role::ListItem)
                .aria_label(ext_label.clone())
                .relative()
                .size_full()
                .px_3()
                .gap_2()
                .items_center()
                .rounded_sm()
                .overflow_hidden()
                .when(focused, |row| {
                    row.bg(theme.accent).border_1().border_color(theme.ring)
                })
                .when(can_filter, Styled::cursor_pointer)
                .hover(|s| s.bg(theme.muted))
                .on_hover(move |&entered, _, cx| hover(ix, entered, cx))
                .when(can_filter, |row| {
                    row.on_click(move |event, _, cx| {
                        if event.click_count() >= 2 {
                            filter_ext(click_ext.clone(), cx);
                        }
                    })
                })
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .top(px(1.))
                        .bottom(px(1.))
                        .w(gpui_kit::relative((share / 100.0).clamp(0.0, 1.0)))
                        .bg(color.opacity(if theme.is_dark() { 0.14 } else { 0.10 })),
                )
                .child(ext_name_cell(&stat.ext, ext_label, color, cx))
                .child(right_tabular_cell(
                    div().w_20(),
                    grouped(usize::try_from(stat.files).unwrap_or(usize::MAX)),
                    theme.muted_foreground,
                ))
                .child(right_tabular_cell(
                    div().w_20(),
                    if hidden > 0 {
                        format_size(hidden)
                    } else {
                        "—".into()
                    },
                    if hidden > 0 {
                        palette.ignored_text
                    } else {
                        theme.muted_foreground
                    },
                ))
                .child(right_tabular_cell(
                    div().w(px(56.)),
                    format!("{share:.1}%"),
                    theme.muted_foreground,
                ))
                .child(right_tabular_cell(
                    div().w_20(),
                    format_size(bytes),
                    theme.foreground,
                ))
                .context_menu(move |menu, _, _| {
                    crate::context_menu::build_storage_extension_menu(menu, &menu_state, &menu_ext)
                }),
        )
        .into_any_element()
}

fn ext_name_cell(
    ext: &str,
    label: SharedString,
    swatch: gpui_kit::Hsla,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    h_flex()
        .flex_1()
        .min_w_0()
        .gap_2()
        .items_center()
        .child(div().size_2p5().rounded_xs().flex_shrink_0().bg(swatch))
        .child(
            Icon::new(file_icon(ext))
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
                .child(label),
        )
}

fn right_tabular_cell(cell: Div, text: String, color: gpui_kit::Hsla) -> impl IntoElement + use<> {
    cell.flex()
        .justify_end()
        .text_xs()
        .font_features(TABULAR_FIGURES.clone())
        .text_color(color)
        .child(text)
}

/// Virtualized top largest files across the scanned root, clickable to open or reveal.
#[expect(
    clippy::too_many_arguments,
    reason = "passes pre-sorted files, scroll handle, focus state, sort order, and callbacks"
)]
pub(super) fn render_top_files(
    state: Entity<AppState>,
    report: Arc<StorageReport>,
    rows: Arc<[TopFile]>,
    total: u64,
    metric: SizeMetric,
    sort: TopSort,
    filtered: bool,
    focused_index: Option<usize>,
    show_ring: bool,
    scroll: &UniformListScrollHandle,
    on_sort: TopSortFn,
    on_open: OpenFileFn,
    on_hover: RowHoverFn,
    on_clear_filter: Option<ClearFilterFn>,
    cx: &App,
) -> AnyElement {
    let header = render_top_files_header(sort, metric, on_sort, cx);

    let body: AnyElement = if rows.is_empty() {
        empty_table(
            filtered,
            "No matching files",
            "No files",
            on_clear_filter,
            cx,
        )
    } else {
        let count = rows.len();
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(
                uniform_list("storage-top-files-list", count, move |range, _, cx| {
                    let palette = StoragePalette::of(cx);
                    range
                        .map(|ix| {
                            let file = &rows[ix];
                            let focused = show_ring && focused_index == Some(ix);
                            render_top_file_row(
                                &state, &report, ix, file, total, metric, focused, &palette,
                                &on_open, &on_hover, cx,
                            )
                        })
                        .collect()
                })
                .track_scroll(scroll)
                .size_full()
                .p_1(),
            )
            .vertical_scrollbar(scroll)
            .into_any_element()
    };

    v_flex()
        .id("storage-top-files")
        .test_support()
        .size_full()
        .child(header)
        .child(body)
        .into_any_element()
}

fn render_top_files_header(
    sort: TopSort,
    metric: SizeMetric,
    on_sort: TopSortFn,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let logical_active = sort.key == TopSortKey::Logical
        || (sort.key == TopSortKey::ActiveMetric && metric == SizeMetric::Logical);
    let allocated_active = sort.key == TopSortKey::Allocated
        || (sort.key == TopSortKey::ActiveMetric && metric == SizeMetric::Allocated);
    h_flex()
        .flex_shrink_0()
        .h_7()
        .px_3()
        .gap_2()
        .items_center()
        .border_b_1()
        .border_color(theme.border)
        .child(sort_header_cell(
            div().flex_1().min_w_0(),
            "storage-top-sort-name",
            "File",
            false,
            sort.key == TopSortKey::Name,
            sort.direction,
            {
                let on_sort = Rc::clone(&on_sort);
                Rc::new(move |cx| on_sort(TopSortKey::Name, cx))
            },
            cx,
        ))
        .child(
            div()
                .w(px(56.))
                .flex()
                .justify_end()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .child("Share"),
        )
        .child(sort_header_cell(
            div().w_20(),
            "storage-top-sort-logical",
            "Logical",
            true,
            logical_active,
            sort.direction,
            {
                let on_sort = Rc::clone(&on_sort);
                Rc::new(move |cx| on_sort(TopSortKey::Logical, cx))
            },
            cx,
        ))
        .child(sort_header_cell(
            div().w_20(),
            "storage-top-sort-allocated",
            "Allocated",
            true,
            allocated_active,
            sort.direction,
            Rc::new(move |cx| on_sort(TopSortKey::Allocated, cx)),
            cx,
        ))
}

#[expect(
    clippy::too_many_arguments,
    reason = "maps one top-file row directly from report state and callbacks"
)]
fn render_top_file_row(
    state: &Entity<AppState>,
    report: &StorageReport,
    ix: usize,
    file: &TopFile,
    total: u64,
    metric: SizeMetric,
    focused: bool,
    palette: &StoragePalette,
    on_open: &OpenFileFn,
    on_hover: &RowHoverFn,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let share = share_pct(file.size.get(metric), total);
    let abs = report.top_file_path(file);
    let key = path_key(&abs);
    let badge = file.flags.label();
    let open = Rc::clone(on_open);
    let menu_open = Rc::clone(on_open);
    let hover = Rc::clone(on_hover);
    let menu_abs = abs.clone();
    let open_handler: crate::context_menu::MenuHandler =
        Rc::new(move |cx: &mut App| menu_open(menu_abs.clone(), cx));
    let ctx_abs = abs.clone();
    let menu_state = state.clone();
    let bar_color = palette.item_color(file.flags, ix);

    div()
        .w_full()
        .h(px(42.))
        .py(px(1.))
        .child(
            h_flex()
                .id(("storage-top-file", key))
                .test_support()
                .role(Role::ListItem)
                .aria_label(file.name.to_string())
                .relative()
                .size_full()
                .px_3()
                .gap_2()
                .items_center()
                .rounded_sm()
                .overflow_hidden()
                .when(focused, |row| {
                    row.bg(theme.accent).border_1().border_color(theme.ring)
                })
                .cursor_pointer()
                .hover(|s| s.bg(theme.muted))
                .on_hover(move |&entered, _, cx| hover(ix, entered, cx))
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
                .context_menu(move |menu, _, cx| {
                    crate::context_menu::build_storage_menu(
                        menu,
                        &menu_state,
                        StorageKind::File,
                        ctx_abs.clone(),
                        Some(open_handler.clone()),
                        cx,
                    )
                }),
        )
        .into_any_element()
}

fn top_file_label(
    file: &TopFile,
    badge: Option<&'static str>,
    palette: &StoragePalette,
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
                    row.child(hidden_tag(label, file.flags.bucket(), palette, cx))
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
        .child(format_size(bytes))
}

#[expect(
    clippy::too_many_arguments,
    reason = "renders one clickable sortable header cell matching columns/header.rs"
)]
fn sort_header_cell(
    cell: Div,
    id: &'static str,
    label: &'static str,
    align_right: bool,
    active: bool,
    direction: Direction,
    on_click: Rc<dyn Fn(&mut App)>,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let (fg, muted) = (theme.foreground, theme.muted_foreground);
    let (arrow, aria): (_, SharedString) = if active {
        let (icon, said) = match direction {
            Direction::Ascending => (IconName::ArrowUp, "ascending"),
            Direction::Descending => (IconName::ArrowDown, "descending"),
        };
        (
            Some(Icon::new(icon).size_3().flex_shrink_0()),
            format!("{label}, sorted {said}").into(),
        )
    } else {
        (None, label.into())
    };
    let (before, after) = if align_right {
        (arrow, None)
    } else {
        (None, arrow)
    };
    cell.id(id)
        .test_support()
        .role(Role::Button)
        .aria_label(aria)
        .h_full()
        .flex()
        .items_center()
        .when(align_right, Styled::justify_end)
        .gap_1()
        .cursor_pointer()
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(if active { fg } else { muted })
        .hover(move |s| s.text_color(fg))
        .on_click(move |_, _, cx| on_click(cx))
        .children(before)
        .child(div().min_w_0().truncate().child(label))
        .children(after)
}

fn empty_table(
    filtered: bool,
    filtered_title: &'static str,
    empty_title: &'static str,
    on_clear_filter: Option<ClearFilterFn>,
    cx: &App,
) -> AnyElement {
    let (icon, title) = if filtered {
        (Icons::ListFilter, filtered_title)
    } else {
        (Icons::File, empty_title)
    };
    let action = filtered.then_some(on_clear_filter).flatten().map(|clear| {
        Button::new("storage-table-clear-filter")
            .outline()
            .small()
            .label("Clear filter")
            .on_click(move |_, _, cx| clear(cx))
    });
    Empty::new()
        .flex_1()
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

fn ext_hash(ext: &str) -> usize {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    ext.hash(&mut hasher);
    #[expect(
        clippy::cast_possible_truncation,
        reason = "element key only; truncating high bits on 32-bit targets is safe"
    )]
    let key = hasher.finish() as usize;
    key
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::AtomicBool;

    use explorer::scan_storage;

    use super::*;

    #[cfg(unix)]
    #[test]
    fn each_size_column_sorts_the_largest_files_by_that_size() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..101 {
            fs::write(dir.path().join(format!("{i:03}.bin")), vec![1_u8; 4096]).unwrap();
        }
        let sparse = fs::File::create(dir.path().join("disk.img")).unwrap();
        sparse.set_len(10 << 20).unwrap();
        let report = scan_storage(dir.path(), &AtomicBool::new(false), None).unwrap();
        let largest = |key| {
            let sort = TopSort {
                key,
                direction: Direction::Descending,
            };
            let filter = StorageFilter::default();
            let rows = sorted_top_files(&report, &filter, SizeMetric::Allocated, sort);
            rows[0].name.to_string()
        };
        assert_eq!(largest(TopSortKey::Logical), "disk.img");
        assert_eq!(largest(TopSortKey::Allocated), "000.bin");
        assert_eq!(largest(TopSortKey::ActiveMetric), "000.bin");
    }

    #[test]
    fn the_hidden_column_counts_the_files_the_chip_lets_through() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".gitignore"), "target/\n").unwrap();
        fs::create_dir(dir.path().join("target")).unwrap();
        for (name, len) in [("main.rs", 10), (".hidden.rs", 20), ("target/built.rs", 40)] {
            fs::write(dir.path().join(name), vec![b'x'; len]).unwrap();
        }
        let report = scan_storage(dir.path(), &AtomicBool::new(false), None).unwrap();
        let hidden = |bucket| {
            let filter = StorageFilter {
                bucket,
                ..StorageFilter::default()
            };
            let rows = sorted_extensions(&report, &filter, SizeMetric::Logical, ExtSort::default());
            let row = rows.iter().find(|row| &*row.ext == "rs").unwrap();
            (row.size.logical, row.hidden.logical)
        };
        assert_eq!(hidden(None), (70, 60));
        assert_eq!(hidden(Some(HiddenBucket::Visible)), (10, 0));
        assert_eq!(hidden(Some(HiddenBucket::Ignored)), (40, 40));
        assert_eq!(hidden(Some(HiddenBucket::Dotfile)), (20, 20));
    }
}
