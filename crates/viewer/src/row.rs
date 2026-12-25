//! One row of the explorer tree.
//!
//! Brainstrike's measurements, on the rem scale so they follow the theme's
//! base font (16 px, where every value below is exact): 28 px tall with no
//! rule between rows, the panel's 8 px inset, a 16 px checkbox in a rail
//! that does not indent, then a 20 px chevron target and a 16 px icon with
//! 4 px gaps, and the name at 14/16 px.
//! The Type and Size cells follow as the tree widens; see
//! [`crate::columns`]. A top-level row, a folder's or a file's opened on
//! its own, shows a remove button over the Size cell while it is hovered
//! or focused, and its full path as a tooltip.
//!
//! The indent is not brainstrike's: 12 px per level, where brainstrike has
//! 20 px. At the default 300 px width a name
//! five levels down keeps about 80 px, where 20 px left it 50 px: too few
//! characters to tell files apart.
//!
//! Hover is the sidebar's accent, faded. The focus ring is the theme's ring
//! colour (brainstrike's foreground at half strength), kept 4 px in from the
//! pane's edge and the divider.

use std::rc::Rc;

use explorer::{
    Check, Kind, RowView, format_size, is_audio_extension, is_binary_extension, is_image_extension,
    is_video_extension,
};
use gpui_kit::assets::IconName as AssetIcon;
use gpui_kit::base::{Checkbox, CheckboxIndicator, CheckboxState, RoleOverride};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenu};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex};
use gpui_kit::{
    AccessibleAction, AnyView, App, AppContext as _, Context, Empty, Entity, Font, FontWeight,
    Hsla, IntoElement, MouseButton, ParentElement as _, Pixels, Rems, Render, RenderOnce, Role,
    SharedString, StatefulInteractiveElement, Styled as _, TestSupportExt as _, Toggled, Window,
    container_query, div, font, prelude::*, px, rems,
};

use crate::columns::{self, Columns};
use crate::drag::DraggedItems;
use crate::state::RowAction;
use crate::theme::TABULAR_FIGURES;

/// Indent per level below the top: 12 px. See the module docs.
const INDENT: Rems = Rems(0.75);

/// Horizontal offset from an ancestor's indent edge to the centre of its
/// 20 px chevron, where its vertical indent guide sits: 10 px.
const GUIDE_OFFSET: Rems = Rems(0.625);

/// How far the focus ring stays in from the pane's edge and the divider:
/// 4 px, matching the row's rounded pill.
const RING_INSET: Rems = Rems(0.25);

/// What the chevron target holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Disclosure {
    /// Nothing: a file, or a folder that cannot open.
    Leaf,
    Closed,
    Open,
    /// A warning: a folder that could not be read.
    Unreadable,
}

/// Whether the row's quiet checkbox indicator is revealed externally.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckReveal {
    Hidden,
    Visible,
}

/// How the row shows keyboard focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Focus {
    Elsewhere,
    /// The focus row, before any key press: no ring.
    Here,
    /// The focus row with its ring.
    Ringed,
}

type RowHandler = Rc<dyn Fn(&RowAction, &mut Window, &mut App)>;
type HoverHandler = Rc<dyn Fn(&bool, &mut Window, &mut App)>;
type MenuBuilder = Rc<dyn Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CutState {
    Normal,
    Cut,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DropTarget {
    Normal,
    Highlight,
}

/// One row, built fresh each frame from the engine's row view.
#[derive(IntoElement)]
pub(crate) struct TreeRow {
    index: usize,
    depth: u16,
    kind: Kind,
    name: SharedString,
    /// The extension, for the Type cell; empty for folders.
    ext: SharedString,
    check: Check,
    checkable: bool,
    disclosure: Disclosure,
    size: Option<u64>,
    /// Share of parent size (or largest top-level folder), in basis points (`0..=10_000`).
    size_bps: Option<u16>,
    current: bool,
    cut: CutState,
    drop_target: DropTarget,
    rename_input: Option<Entity<InputState>>,
    /// Whether the checkbox indicator is revealed by hover or an active
    /// multi-selection (checked/mixed/ringed rows always reveal it).
    check_reveal: CheckReveal,
    focus: Focus,
    /// A top-level row's full path, and why it could not be read.
    tooltip: Option<SharedString>,
    /// Whether the remove button shows: a top-level row, hovered or
    /// focused.
    removable: bool,
    on_event: RowHandler,
    on_hover: Option<HoverHandler>,
    context_menu: Option<MenuBuilder>,
    drag: Option<DraggedItems>,
}

impl TreeRow {
    pub(crate) fn new(
        row: &RowView<'_>,
        on_event: impl Fn(&RowAction, &mut Window, &mut App) + 'static,
    ) -> Self {
        let disclosure = match (row.kind, row.can_open, row.open) {
            (Kind::Unreadable, ..) => Disclosure::Unreadable,
            (_, true, true) => Disclosure::Open,
            (_, true, false) => Disclosure::Closed,
            (_, false, _) => Disclosure::Leaf,
        };
        Self {
            index: row.id.index(),
            depth: row.depth,
            kind: row.kind,
            name: row.name.to_owned().into(),
            ext: row.ext.to_owned().into(),
            check: row.check,
            checkable: row.checkable,
            disclosure,
            size: row.size,
            size_bps: row.size_bps,
            current: false,
            cut: CutState::Normal,
            drop_target: DropTarget::Normal,
            rename_input: None,
            check_reveal: CheckReveal::Hidden,
            focus: Focus::Elsewhere,
            tooltip: None,
            removable: false,
            on_event: Rc::new(on_event),
            on_hover: None,
            context_menu: None,
            drag: None,
        }
    }

    /// Attaches drag-out and (for top-level folders) drag-reorder payload to the row.
    pub(crate) fn drag(mut self, drag: Option<DraggedItems>) -> Self {
        self.drag = drag;
        self
    }

    /// Attaches a right-click context menu builder to the row.
    pub(crate) fn context_menu(
        mut self,
        build: impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static,
    ) -> Self {
        self.context_menu = Some(Rc::new(build));
        self
    }

    /// Reveals the quiet checkbox indicator (for hover or active selection).
    pub(crate) fn reveal_check(mut self, reveal: bool) -> Self {
        self.check_reveal = if reveal {
            CheckReveal::Visible
        } else {
            CheckReveal::Hidden
        };
        self
    }

    /// The row's tooltip, which is also its accessible description: a
    /// top-level row's full path, and why it could not be read.
    pub(crate) fn tooltip(mut self, tooltip: Option<SharedString>) -> Self {
        self.tooltip = tooltip;
        self
    }

    /// Shows the remove button over the Size cell: a top-level row while it
    /// is hovered or focused.
    pub(crate) fn removable(mut self, removable: bool) -> Self {
        self.removable = removable;
        self
    }

    /// Hears the pointer enter and leave the row.
    pub(crate) fn on_hover(
        mut self,
        handler: impl Fn(&bool, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_hover = Some(Rc::new(handler));
        self
    }

    /// The row of the file on the stage: accent background.
    pub(crate) fn current(mut self, current: bool) -> Self {
        self.current = current;
        self
    }

    pub(crate) fn cut(mut self, cut: bool) -> Self {
        self.cut = if cut { CutState::Cut } else { CutState::Normal };
        self
    }

    pub(crate) fn drop_target(mut self, highlight: bool) -> Self {
        self.drop_target = if highlight {
            DropTarget::Highlight
        } else {
            DropTarget::Normal
        };
        self
    }

    pub(crate) fn inline_rename(mut self, input: Option<Entity<InputState>>) -> Self {
        self.rename_input = input;
        self
    }

    /// The keyboard focus row. `ring` draws the focus ring, which shows only
    /// after a key press.
    pub(crate) fn focused(mut self, focused: bool, ring: bool) -> Self {
        self.focus = match (focused, ring) {
            (false, _) => Focus::Elsewhere,
            (true, false) => Focus::Here,
            (true, true) => Focus::Ringed,
        };
        self
    }

    fn checkbox_state(&self) -> CheckboxState {
        match self.check {
            Check::Off => CheckboxState::Unchecked,
            Check::Mixed => CheckboxState::Indeterminate,
            Check::On => CheckboxState::Checked,
        }
    }
}

impl RenderOnce for TreeRow {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let (accent, ring, radius) = (theme.sidebar_accent, theme.ring, theme.radius);
        let hover = if theme.is_dark() {
            theme.sidebar_accent.opacity(0.6)
        } else {
            theme.sidebar_accent.opacity(0.55)
        };
        let toggled = match self.check {
            Check::Off => Toggled::False,
            Check::Mixed => Toggled::Mixed,
            Check::On => Toggled::True,
        };
        let on_click = Rc::clone(&self.on_event);
        let on_disclose = Rc::clone(&self.on_event);
        let (current, focus, disclosure) = (self.current, self.focus, self.disclosure);
        let tooltip = self.tooltip.clone();
        let on_hover = self.on_hover.clone();
        let context_menu = self.context_menu.clone();
        let drag = self
            .rename_input
            .is_none()
            .then(|| self.drag.clone())
            .flatten();
        let drop_highlight = self.drop_target == DropTarget::Highlight;

        let row = div()
            .id(("row", self.index))
            .test_support()
            .role(Role::TreeItem)
            .aria_label(self.name.clone())
            .aria_level(usize::from(self.depth))
            .when(self.checkable, |row| row.aria_toggled(toggled))
            .aria_selected(current)
            .when(
                focus != Focus::Elsewhere,
                StatefulInteractiveElement::aria_active_descendant,
            )
            .when(
                matches!(disclosure, Disclosure::Open | Disclosure::Closed),
                |row| {
                    let open = disclosure == Disclosure::Open;
                    row.aria_expanded(open).on_a11y_action(
                        if open {
                            AccessibleAction::Collapse
                        } else {
                            AccessibleAction::Expand
                        },
                        move |_, window, cx| on_disclose(&RowAction::ToggleOpen, window, cx),
                    )
                },
            )
            .relative()
            .w_full()
            .h_7()
            .on_click(move |event, window, cx| {
                on_click(&row_click_action(event, cx), window, cx);
            })
            .when_some(drag, |row, drag| {
                row.on_drag(drag, crate::drag::preview)
                    .external_drag_payload(crate::drag::external_payload)
            })
            .when_some(on_hover, |row, on_hover| {
                row.on_hover(move |hovered, window, cx| on_hover(hovered, window, cx))
            })
            .when_some(tooltip, |row, tooltip| {
                row.aria_description(tooltip.clone())
                    .tooltip(move |window, cx| build_tooltip(tooltip.clone(), window, cx))
            })
            .child(self.render_pill(current, accent, hover, radius))
            .when(drop_highlight, |row| {
                row.child(drop_folder_highlight(theme.primary, radius))
            })
            .when(focus == Focus::Ringed && !drop_highlight, |row| {
                row.child(focus_ring(ring, radius))
            });

        if let Some(build) = context_menu {
            row.context_menu(move |menu, window, cx| build(menu, window, cx))
                .into_any_element()
        } else {
            row.into_any_element()
        }
    }
}

impl TreeRow {
    fn render_pill(
        self,
        current: bool,
        accent: Hsla,
        hover: Hsla,
        radius: Pixels,
    ) -> impl IntoElement {
        div()
            .size_full()
            .child(container_query(move |size, window, cx| {
                let columns = Columns::for_width(size.width, window.rem_size());
                let shifts = BaselineShifts::new(window, cx);
                div().size_full().px_1().py(px(1.)).child(
                    div()
                        .relative()
                        .size_full()
                        .rounded(radius)
                        .overflow_hidden()
                        .map(|pill| {
                            if current {
                                pill.bg(accent)
                            } else {
                                pill.hover(|style| style.bg(hover))
                            }
                        })
                        .when_some(
                            columns
                                .size
                                .then_some(self.size_bps)
                                .flatten()
                                .filter(|&bps| bps >= 50 && !current),
                            |pill, bps| pill.child(size_bar(self.kind, bps, cx)),
                        )
                        .child(self.body(columns, shifts, cx)),
                )
            }))
    }
}

fn row_click_action(event: &gpui_kit::ClickEvent, cx: &App) -> RowAction {
    let modifiers = event.modifiers();
    if modifiers.shift {
        RowAction::RangeCheck
    } else if modifiers.secondary(cx) {
        RowAction::ToggleCheck
    } else if event.click_count() == 2 {
        RowAction::Open
    } else {
        RowAction::Show
    }
}

fn size_bar(kind: Kind, bps: u16, cx: &App) -> impl IntoElement + use<> {
    let dark = cx.theme().is_dark();
    let bar_color = if kind.is_folder() {
        cx.theme().info.opacity(if dark { 0.13 } else { 0.09 })
    } else {
        cx.theme()
            .muted_foreground
            .opacity(if dark { 0.08 } else { 0.06 })
    };
    div()
        .id("size-bar")
        .test_support()
        .absolute()
        .left_0()
        .top_0()
        .bottom_0()
        .w(gpui_kit::relative(f32::from(bps) / 10_000.0))
        .bg(bar_color)
}

fn render_name_slot(
    name: SharedString,
    rename_input: Option<Entity<InputState>>,
    current: bool,
    foreground: Hsla,
) -> gpui_kit::AnyElement {
    if let Some(input) = rename_input {
        div()
            .id("inline-rename-slot")
            .flex_1()
            .min_w_0()
            .key_context(crate::keys::INLINE_RENAME)
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(
                Input::new(&input)
                    .id("inline-rename-input")
                    .xsmall()
                    .h(px(22.))
                    .w_full(),
            )
            .into_any_element()
    } else {
        div()
            .flex_1()
            .min_w_0()
            .pl_0p5()
            .truncate()
            .text_sm()
            .line_height(rems(1.))
            .when(current, |label| label.font_weight(FontWeight::MEDIUM))
            .text_color(foreground)
            .child(name)
            .into_any_element()
    }
}

fn focus_ring(ring: Hsla, radius: Pixels) -> impl IntoElement {
    div()
        .id("ring")
        .test_support()
        .absolute()
        .top(px(1.))
        .bottom(px(1.))
        .left(RING_INSET)
        .right(RING_INSET)
        .rounded(radius)
        .border_2()
        .border_color(ring)
}

fn drop_folder_highlight(primary: Hsla, radius: Pixels) -> impl IntoElement {
    div()
        .id("drop-folder-target")
        .test_support()
        .absolute()
        .top(px(1.))
        .bottom(px(1.))
        .left(RING_INSET)
        .right(RING_INSET)
        .rounded(radius)
        .bg(primary.opacity(0.14))
        .border_2()
        .border_color(primary)
}

/// How far to move the 12 px Type and Size text down so it sits on the
/// 14 px name's baseline. Each is centred in the row in a 16 px line box,
/// where its baseline falls at half the box plus half of ascent minus
/// descent, so smaller text lands higher: about 0.7 px for the Type and a
/// pixel for the monospace Size. GPUI's layout has no baseline alignment,
/// so the gaps are measured from the fonts.
#[derive(Clone, Copy, Debug)]
struct BaselineShifts {
    extension: Pixels,
    size: Pixels,
}

impl BaselineShifts {
    fn new(window: &Window, cx: &App) -> Self {
        let rem = window.rem_size();
        let line = rems(1.).to_pixels(rem);
        let small = rems(0.75).to_pixels(rem);
        let text = window.text_system();
        let ui = window.text_style().font();
        let name = text.resolve_font(&ui);
        let baseline = text.baseline_offset(name, rems(0.875).to_pixels(rem), line);
        let below =
            |family: Font| baseline - text.baseline_offset(text.resolve_font(&family), small, line);
        Self {
            extension: below(ui),
            size: below(font(cx.theme().mono_font_family.clone())),
        }
    }
}

impl TreeRow {
    /// Fixed left selection rail, indented chevron, icon and name with
    /// vertical indent guides, then the Type and Size cells that `columns`
    /// shows.
    fn body(self, columns: Columns, shifts: BaselineShifts, cx: &App) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let levels = self.depth.saturating_sub(1);
        let indent = INDENT * f32::from(levels);
        let guide_color = theme.sidebar_border.opacity(0.7);
        let size = self.size;
        let mono = theme.mono_font_family.clone();
        let muted_foreground = theme.muted_foreground;
        let current = self.current;
        let cut = self.cut;
        let rename_input = self.rename_input.clone();
        let ext = self.ext.clone();
        let remove = (self.removable && rename_input.is_none()).then(|| self.remove_button(cx));

        // 4 px here + 4 px on the outer row = 8 px, matching `columns::line`.
        h_flex()
            .size_full()
            .px_1()
            .child(div().flex_shrink_0().mr_0p5().child(self.checkbox(cx)))
            .child(
                h_flex()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .pl(indent)
                    .gap_1()
                    .children((0..levels).map(move |level| {
                        div()
                            .absolute()
                            .top(px(-1.))
                            .bottom(px(-1.))
                            .left(INDENT * f32::from(level) + GUIDE_OFFSET)
                            .w(px(1.))
                            .bg(guide_color)
                    }))
                    .child(self.chevron(cx))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .gap_1()
                            .when(cut == CutState::Cut, |el| el.opacity(0.45))
                            .child(self.icon(cx))
                            .child(render_name_slot(
                                self.name,
                                rename_input,
                                current,
                                theme.foreground,
                            )),
                    ),
            )
            .when(columns.extension, |line| {
                line.child(
                    columns::extension_cell()
                        .id("type")
                        .test_support()
                        .text_xs()
                        .line_height(rems(1.))
                        .relative()
                        .top(shifts.extension)
                        .text_color(muted_foreground)
                        .child(ext),
                )
            })
            .map(|line| match (remove, columns.size) {
                // Over the Size cell, in place of the size.
                (Some(remove), true) => line.child(columns::size_cell().child(remove)),
                (Some(remove), false) => line.child(div().flex_shrink_0().child(remove)),
                (None, true) => line.child(
                    columns::size_cell()
                        .id("size")
                        .test_support()
                        .font_family(mono)
                        .font_features(TABULAR_FIGURES.clone())
                        .text_xs()
                        .line_height(rems(1.))
                        .relative()
                        .top(shifts.size)
                        .text_color(muted_foreground)
                        .when_some(size, |cell, bytes| cell.child(format_size(bytes))),
                ),
                (None, false) => line,
            })
    }

    /// The remove button of a top-level row, a folder's or a file's opened
    /// on its own: a 24 px ghost icon button, muted as the chevrons are. A
    /// press does not reach the row.
    fn remove_button(&self, cx: &App) -> Button {
        let on_event = Rc::clone(&self.on_event);
        Button::new("remove-folder")
            .icon(Icon::new(IconName::Close).text_color(cx.theme().muted_foreground))
            .ghost()
            .compact()
            .small()
            .tooltip("Remove from Sidebar")
            .accessibility_label("Remove from Sidebar")
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                on_event(&RowAction::Remove, window, cx);
            })
    }

    /// The 20 px chevron target.
    fn chevron(&self, cx: &App) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let target = div()
            .id("chevron")
            .test_support()
            .size_5()
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center();
        let chevron = match self.disclosure {
            Disclosure::Leaf => return target,
            Disclosure::Unreadable => {
                return target.child(
                    div().id("warning").test_support().child(
                        Icon::new(IconName::TriangleAlert)
                            .size_4()
                            .text_color(theme.warning),
                    ),
                );
            }
            Disclosure::Closed => IconName::ChevronRight,
            Disclosure::Open => IconName::ChevronDown,
        };
        let on_event = Rc::clone(&self.on_event);
        target
            .rounded(theme.radius)
            .hover(|style| style.bg(theme.sidebar_accent))
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                on_event(&RowAction::ToggleOpen, window, cx);
            })
            .child(
                Icon::new(chevron)
                    .size_3()
                    .text_color(theme.muted_foreground),
            )
    }

    /// Quiet selection checkbox in the left rail: invisible at rest when
    /// nothing is selected, revealed on hover, selection or keyboard focus
    /// without shifting row layout.
    fn checkbox(&self, cx: &App) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let state = self.checkbox_state();
        let mark = match state {
            CheckboxState::Checked => Some(IconName::Check),
            CheckboxState::Indeterminate => Some(IconName::Minus),
            CheckboxState::Unchecked => None,
        };
        let show = self.check != Check::Off
            || self.check_reveal == CheckReveal::Visible
            || self.focus == Focus::Ringed;
        let rest_border = if self.check == Check::Off {
            theme.muted_foreground.opacity(0.45)
        } else {
            theme.primary
        };
        let on_event = Rc::clone(&self.on_event);
        // The row carries the name and the checked state; the checkbox is
        // drawn, not announced a second time. Keep the hit target mounted at
        // full opacity and hide only the visual indicator at rest.
        Checkbox::new("check")
            .role(RoleOverride::Presentational)
            .state(state)
            .tab_stop(false)
            .disabled(!self.checkable)
            .when(show && !self.checkable, |check| check.opacity(0.45))
            .on_change(move |_, _, window, cx| {
                cx.stop_propagation();
                on_event(&RowAction::ToggleCheck, window, cx);
            })
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .flex_shrink_0()
            .child(
                CheckboxIndicator::new()
                    .state(state)
                    .size_4()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_sm()
                    .border_1()
                    .border_color(rest_border)
                    .bg(theme.background)
                    .when(!show, |indicator| indicator.opacity(0.))
                    .styles(|styles| {
                        styles
                            .checked(|style| style.bg(theme.primary).border_color(theme.primary))
                            .indeterminate(|style| {
                                style.bg(theme.primary).border_color(theme.primary)
                            })
                    })
                    .when_some(mark, |indicator, mark| {
                        indicator.child(
                            Icon::new(mark)
                                .size_3()
                                .text_color(theme.primary_foreground),
                        )
                    }),
            )
    }

    /// Folder, open folder, symlink, or a file by its kind, 16 px. Files
    /// stay quiet, in the muted colour.
    fn icon(&self, cx: &App) -> Icon {
        let theme = cx.theme();
        match self.kind {
            Kind::Dir | Kind::Unreadable => Icon::new(if self.disclosure == Disclosure::Open {
                IconName::FolderOpen
            } else {
                IconName::Folder
            })
            .text_color(theme.info),
            Kind::File => Icon::new(file_icon(&self.ext)).text_color(theme.muted_foreground),
            Kind::Symlink => Icon::new(AssetIcon::FileSymlink).text_color(theme.muted_foreground),
        }
        .size_4()
    }
}

/// A file's icon by its lowercase extension: images, plain text/prose,
/// known binaries, and source/config code.
pub(crate) fn file_icon(extension: &str) -> AssetIcon {
    if is_image_extension(extension) {
        AssetIcon::FileImage
    } else if is_audio_extension(extension) {
        AssetIcon::FileMusic
    } else if is_video_extension(extension) {
        AssetIcon::FilePlay
    } else if matches!(
        extension,
        "" | "txt"
            | "text"
            | "md"
            | "markdown"
            | "mdx"
            | "rst"
            | "adoc"
            | "org"
            | "rtf"
            | "log"
            | "csv"
            | "tsv"
            | "pdf"
    ) {
        AssetIcon::FileText
    } else if is_binary_extension(extension) {
        AssetIcon::File
    } else {
        AssetIcon::FileCode
    }
}

struct HiddenTooltip;

impl Render for HiddenTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

/// Builds a tooltip unless a popup menu currently holds focus, preventing
/// a delayed hover tooltip from painting over an open context menu.
pub(crate) fn build_tooltip(
    text: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut App,
) -> AnyView {
    if window
        .context_stack()
        .iter()
        .any(|ctx| ctx.contains("PopupMenu"))
    {
        return cx.new(|_| HiddenTooltip).into();
    }
    Tooltip::new(text.into()).build(window, cx)
}

#[cfg(test)]
mod tests {
    use gpui_kit::assets::IconName as AssetIcon;

    use super::file_icon;

    #[test]
    fn a_file_icon_says_its_kind() {
        assert_eq!(file_icon("png"), AssetIcon::FileImage);
        assert_eq!(file_icon("svg"), AssetIcon::FileImage);
        assert_eq!(file_icon("wav"), AssetIcon::FileMusic);
        assert_eq!(file_icon("flac"), AssetIcon::FileMusic);
        assert_eq!(file_icon("opus"), AssetIcon::FileMusic);
        assert_eq!(file_icon("mp4"), AssetIcon::FilePlay);
        assert_eq!(file_icon("mkv"), AssetIcon::FilePlay);
        assert_eq!(file_icon("mov"), AssetIcon::FilePlay);
        assert_eq!(file_icon("md"), AssetIcon::FileText);
        assert_eq!(file_icon("txt"), AssetIcon::FileText);
        assert_eq!(file_icon(""), AssetIcon::FileText);
        assert_eq!(file_icon("csv"), AssetIcon::FileText);
        assert_eq!(file_icon("pdf"), AssetIcon::FileText);
        assert_eq!(file_icon("rs"), AssetIcon::FileCode);
        assert_eq!(file_icon("toml"), AssetIcon::FileCode);
        assert_eq!(file_icon("zip"), AssetIcon::File);
    }
}
