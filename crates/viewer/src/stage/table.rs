mod cells;

use std::path::Path;
use std::sync::Arc;

use gpui_kit::component::input::Copy;
use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableState};
use gpui_kit::component::{ActiveTheme as _, FocusableExt as _, Sizable as _, Size};
use gpui_kit::{
    App, AppContext as _, Background, ClipboardItem, Context, Entity, FontWeight, IntoElement,
    ParentElement as _, Pixels, ScrollStrategy, SharedString, Styled as _, TestSupportExt as _,
    TextRun, Window, div, font, point, prelude::*, px,
};

use super::find::find_ranges;
use super::load::Stamp;
use super::text::Scroll;
use crate::explorer_panel::grouped;
use crate::theme::TABULAR_FIGURES;

pub(crate) use cells::Cells;
pub(super) use cells::is_table;

const SIZE: Size = Size::Small;
const NARROWEST: Pixels = px(48.);
const WIDEST: Pixels = px(360.);
const LONGEST_SHOWN: usize = 400;

pub(super) struct TableView {
    state: Entity<TableState<Sheet>>,
    holds: Option<(Arc<Path>, Stamp)>,
}

struct Sheet {
    cells: Option<Arc<Cells>>,
    widths: Vec<Pixels>,
    found: Vec<(usize, usize)>,
    current: usize,
}

fn one_line(cell: &str) -> SharedString {
    cell.chars()
        .take(LONGEST_SHOWN)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .into()
}

impl Sheet {
    fn shown(&self, row: usize, column: usize) -> SharedString {
        self.cells
            .as_ref()
            .map_or_else(SharedString::default, |cells| {
                one_line(&cells.cell(row, column))
            })
    }

    fn is_numeric(&self, column: usize) -> bool {
        self.cells
            .as_ref()
            .and_then(|cells| cells.columns().get(column))
            .is_some_and(|column| column.numeric)
    }

    fn content_width(&self, column: usize, window: &Window, cx: &App) -> Pixels {
        let Some(cells) = &self.cells else {
            return px(0.);
        };
        let measure = |row: usize, weight: FontWeight| {
            let text = self.shown(row, column);
            let mut font = font(cx.theme().font_family.clone());
            font.features = TABULAR_FIGURES.clone();
            font.weight = weight;
            let run = TextRun {
                len: text.len(),
                font,
                color: cx.theme().foreground,
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            window
                .text_system()
                .shape_line(text, window.rem_size() * 0.875, &[run], None)
                .width
        };
        cells.columns()[column]
            .widest
            .iter()
            .map(|&row| measure(row, FontWeight::NORMAL))
            .fold(measure(0, FontWeight::MEDIUM), Pixels::max)
    }

    fn found_color(&self, row: usize, column: usize, cx: &App) -> Option<Background> {
        let ix = self.found.binary_search(&(row, column)).ok()?;
        let theme = cx.theme();
        let opacity = match (ix == self.current, theme.is_dark()) {
            (true, true) => 0.45,
            (true, false) => 0.5,
            (false, true) => 0.2,
            (false, false) => 0.24,
        };
        Some(theme.warning.opacity(opacity).into())
    }
}

impl TableDelegate for Sheet {
    fn columns_count(&self, _: &App) -> usize {
        self.widths.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.cells
            .as_ref()
            .map_or(0, |cells| cells.rows().saturating_sub(1))
    }

    fn column(&self, column: usize, _: &App) -> Column {
        let shown = Column::new(column.to_string(), self.shown(0, column))
            .width(self.widths[column])
            .movable(false);
        if self.is_numeric(column) {
            shown.text_right()
        } else {
            shown
        }
    }

    fn fit_column(
        &mut self,
        column: usize,
        window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> Option<Pixels> {
        Some(self.content_width(column, window, cx))
    }

    fn th_bg(&self, column: usize, cx: &App) -> Option<Background> {
        self.found_color(0, column, cx)
    }

    fn render_th(
        &mut self,
        column: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        div()
            .w_full()
            .truncate()
            .font_weight(FontWeight::MEDIUM)
            .child(self.shown(0, column))
    }

    fn render_td(
        &mut self,
        row: usize,
        column: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        div()
            .w_full()
            .truncate()
            .font_features(TABULAR_FIGURES.clone())
            .when_some(self.found_color(row + 1, column, cx), |cell, color| {
                cell.bg(color)
            })
            .child(self.shown(row + 1, column))
    }

    fn cell_label(&self, row: usize, column: usize, _: &App) -> Option<SharedString> {
        Some(self.shown(row + 1, column))
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        div()
    }
}

impl TableView {
    pub(super) fn new<T: 'static>(window: &mut Window, cx: &mut Context<T>) -> Self {
        let sheet = Sheet {
            cells: None,
            widths: Vec::new(),
            found: Vec::new(),
            current: 0,
        };
        let state = cx.new(|cx| {
            TableState::new(sheet, window, cx)
                .sortable(false)
                .col_movable(false)
                .col_selectable(false)
                .row_selectable(false)
                .cell_selectable(true)
                .row_header(false)
                .loop_selection(false)
        });
        Self { state, holds: None }
    }

    pub(super) fn show<T: 'static>(
        &mut self,
        path: &Arc<Path>,
        stamp: Stamp,
        cells: &Arc<Cells>,
        window: &mut Window,
        cx: &mut Context<T>,
    ) {
        let holds = Some((Arc::clone(path), stamp));
        if self.holds == holds {
            return;
        }
        self.holds = holds;
        self.state.update(cx, |table, cx| {
            table.clear_selection(cx);
            table
                .vertical_scroll_handle
                .scroll_to_item(0, ScrollStrategy::Top);
            table
                .horizontal_scroll_handle
                .set_offset(point(px(0.), px(0.)));
            let sheet = table.delegate_mut();
            sheet.found.clear();
            sheet.cells = Some(Arc::clone(cells));
            let padding = SIZE.table_cell_padding();
            sheet.widths = (0..cells.columns().len())
                .map(|column| {
                    let content = sheet.content_width(column, window, cx).ceil();
                    (content + padding.left + padding.right + px(2.)).clamp(NARROWEST, WIDEST)
                })
                .collect();
            table.refresh(cx);
        });
    }

    fn cells(&self, cx: &App) -> Option<Arc<Cells>> {
        self.state.read(cx).delegate().cells.clone()
    }

    pub(super) fn size_label(&self, cx: &App) -> SharedString {
        let (rows, columns) = self.cells(cx).map_or((0, 0), |cells| {
            (cells.rows().saturating_sub(1), cells.columns().len())
        });
        format_table_size(rows, columns)
    }

    pub(super) fn scroll<T: 'static>(&self, scroll: Scroll, cx: &mut Context<T>) {
        self.state.update(cx, |table, cx| {
            let handle = table.vertical_scroll_handle.0.borrow().base_handle.clone();
            let offset = handle.offset();
            let y = scroll.from(offset.y, handle.bounds().size.height);
            handle.set_offset(point(offset.x, y.max(-handle.max_offset().y)));
            cx.notify();
        });
    }

    pub(super) fn scrolled(&self, cx: &App) -> Pixels {
        let table = self.state.read(cx);
        -table
            .vertical_scroll_handle
            .0
            .borrow()
            .base_handle
            .offset()
            .y
    }

    fn reveal<T: 'static>(&self, (row, column): (usize, usize), cx: &mut Context<T>) {
        self.state.update(cx, |table, cx| {
            if let Some(row) = row.checked_sub(1) {
                table.set_selected_cell(row, column, cx);
                table
                    .vertical_scroll_handle
                    .scroll_to_item(row, ScrollStrategy::Center);
            } else {
                table.clear_selection(cx);
            }
            table.scroll_to_col(column, cx);
        });
    }

    pub(super) fn jump_to_byte<T: 'static>(&self, offset: usize, cx: &mut Context<T>) {
        if let Some(cell) = self.cells(cx).and_then(|cells| cells.cell_at(offset)) {
            self.reveal(cell, cx);
        }
    }

    pub(super) fn find<T: 'static>(
        &self,
        query: &str,
        case_insensitive: bool,
        scroll: bool,
        cx: &mut Context<T>,
    ) {
        let cells = self.cells(cx).filter(|_| !query.is_empty());
        let found = cells.map_or_else(Vec::new, |cells| {
            cells.find(|cell| !find_ranges(cell, query, case_insensitive).is_empty())
        });
        let current = self.state.update(cx, |table, cx| {
            let sheet = table.delegate_mut();
            let was = sheet.found.get(sheet.current).copied().unwrap_or_default();
            let next = found.partition_point(|&cell| cell < was);
            sheet.current = if next < found.len() { next } else { 0 };
            sheet.found = found;
            cx.notify();
            sheet.found.get(sheet.current).copied()
        });
        if scroll && let Some(cell) = current {
            self.reveal(cell, cx);
        }
    }

    pub(super) fn step_find<T: 'static>(&self, forward: bool, cx: &mut Context<T>) {
        let current = self.state.update(cx, |table, _| {
            let sheet = table.delegate_mut();
            let last = sheet.found.len().checked_sub(1)?;
            sheet.current = match (forward, sheet.current) {
                (true, current) if current >= last => 0,
                (true, current) => current + 1,
                (false, 0) => last,
                (false, current) => current - 1,
            };
            sheet.found.get(sheet.current).copied()
        });
        if let Some(cell) = current {
            self.reveal(cell, cx);
        }
    }

    pub(super) fn find_counts(&self, cx: &App) -> (usize, usize) {
        let sheet = self.state.read(cx).delegate();
        match sheet.found.len() {
            0 => (0, 0),
            total => (sheet.current + 1, total),
        }
    }

    pub(super) fn close_find<T: 'static>(&self, cx: &mut Context<T>) {
        self.state.update(cx, |table, cx| {
            let sheet = table.delegate_mut();
            sheet.found.clear();
            sheet.current = 0;
            cx.notify();
        });
    }

    pub(super) fn render(&self, name: SharedString, find_open: bool) -> impl IntoElement + use<> {
        let state = self.state.clone();
        div()
            .id("stage-table")
            .test_support()
            .size_full()
            .when(find_open, |el| el.pt(px(56.)))
            .on_action(move |_: &Copy, _, cx| {
                let table = state.read(cx);
                let cell = table
                    .selected_cell()
                    .zip(table.delegate().cells.as_ref())
                    .map(|((row, column), cells)| cells.cell(row + 1, column).into_owned());
                if let Some(cell) = cell {
                    cx.write_to_clipboard(ClipboardItem::new_string(cell));
                } else {
                    cx.propagate();
                }
            })
            .child(
                DataTable::new(&self.state)
                    .with_size(SIZE)
                    .bordered(false)
                    .focus_ring(false)
                    .accessibility_label(name),
            )
    }
}

fn format_table_size(rows: usize, columns: usize) -> SharedString {
    let row_word = if rows == 1 { "row" } else { "rows" };
    let col_word = if columns == 1 { "column" } else { "columns" };
    format!(
        "{} {row_word} × {} {col_word}",
        grouped(rows),
        grouped(columns)
    )
    .into()
}

#[cfg(test)]
mod tests {
    use super::format_table_size;

    #[test]
    fn table_size_pluralizes_rows_and_columns_singularly() {
        assert_eq!(format_table_size(1, 1), "1 row × 1 column");
        assert_eq!(format_table_size(1, 3), "1 row × 3 columns");
        assert_eq!(format_table_size(1_200, 1), "1,200 rows × 1 column");
    }
}
