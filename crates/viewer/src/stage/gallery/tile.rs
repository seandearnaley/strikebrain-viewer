//! One tile: the file's picture, the top of its text, or its kind's icon,
//! in a 4:3 frame, its name under it.
//!
//! A picture is fitted inside the frame (`TileCrop::Fit`) or cropped edge-to-edge
//! (`TileCrop::Fill`). Text is the monospace font at 9 px on 12 px lines, clipped
//! to the frame at the last whole line, with no highlighting. A tile shows nothing
//! until its content is read. Quiet top-right quick-select checkboxes mirror the
//! sidebar's selection language (revealed on hover, selection, or focus ring), and
//! folder tiles carry subtle item-count badges.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use explorer::{Check, Kind};
use gpui_kit::assets::IconName as AssetIcon;
use gpui_kit::base::{Checkbox, CheckboxIndicator, CheckboxState};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenu};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, Bounds, ClickEvent, Context, IntoElement, KeyDownEvent, MouseButton,
    MouseMoveEvent, ObjectFit, ParentElement as _, Pixels, RenderImage, RenderOnce, Role,
    SharedString, Size, StatefulInteractiveElement, Styled as _, StyledImage as _,
    TestSupportExt as _, Window, canvas, div, img, prelude::*, px,
};

use super::grid::{NAME_GAP, NAME_LINE};
use super::thumbs::Look;
use crate::drag::DraggedItems;
use crate::row::file_icon;
use crate::state::TileCrop;
use crate::theme::TABULAR_FIGURES;

/// The text of a text tile: 9 px on 12 px lines.
const TEXT_SIZE: Pixels = px(9.);
const TEXT_LINE: Pixels = px(12.);

/// How far inside the frame its content sits: 8 px.
const INSET: Pixels = px(8.);

/// How far outside the frame the focus ring sits, and its width.
const RING_OFFSET: Pixels = px(3.);

type Handler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;
type ToggleHandler = Rc<dyn Fn(&mut Window, &mut App)>;
type HoverHandler = Rc<dyn Fn(&bool, &mut Window, &mut App)>;
type ScrubHandler = Rc<dyn Fn(usize, &mut Window, &mut App)>;
type MenuBuilder = Rc<dyn Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu>;

/// How the tile shows keyboard focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Focus {
    Elsewhere,
    /// The focused tile, before any key press: no ring.
    Here,
    /// The focused tile with its ring.
    Ringed,
}

struct TileAudition {
    playing: bool,
    on_toggle: ToggleHandler,
}

struct TileStackBadge {
    stack_id: usize,
    count: usize,
    expanded: bool,
    on_toggle: ToggleHandler,
}

enum TileStackRole {
    None,
    Leader(TileStackBadge),
    Member,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CutState {
    Normal,
    Cut,
}

/// One tile, built fresh each frame.
#[derive(IntoElement)]
pub(crate) struct Tile {
    index: usize,
    name: SharedString,
    /// The extension, for the kind's icon.
    ext: SharedString,
    folder_entry: Option<Kind>,
    folder_count: Option<usize>,
    look: Option<Look>,
    crop: TileCrop,
    size: Size<Pixels>,
    current: bool,
    cut: CutState,
    focus: Focus,
    check: Check,
    checkable: bool,
    reveal_check: bool,
    /// Where it sits in the grid: row, then column.
    at: (usize, usize),
    on_click: Handler,
    on_toggle_check: Option<ToggleHandler>,
    on_hover: Option<HoverHandler>,
    audition: Option<TileAudition>,
    stack_role: TileStackRole,
    scrub_index: Option<usize>,
    on_scrub: Option<ScrubHandler>,
    context_menu: Option<MenuBuilder>,
    drag: Option<DraggedItems>,
}

impl Tile {
    pub(crate) fn new(
        index: usize,
        name: &str,
        ext: &str,
        size: Size<Pixels>,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            index,
            name: name.to_owned().into(),
            ext: ext.to_owned().into(),
            look: None,
            folder_entry: None,
            folder_count: None,
            crop: TileCrop::Fit,
            size,
            current: false,
            cut: CutState::Normal,
            focus: Focus::Elsewhere,
            check: Check::Off,
            checkable: false,
            reveal_check: false,
            at: (0, 0),
            on_click: Rc::new(on_click),
            on_toggle_check: None,
            on_hover: None,
            audition: None,
            stack_role: TileStackRole::None,
            scrub_index: None,
            on_scrub: None,
            context_menu: None,
            drag: None,
        }
    }

    /// Attaches an outbound OS drag payload to the tile (`STR-52`).
    pub(crate) fn drag(mut self, drag: Option<DraggedItems>) -> Self {
        self.drag = drag;
        self
    }

    /// Attaches horizontal hover-scrubbing state for video contact-strip tiles.
    pub(crate) fn scrub(
        mut self,
        index: Option<usize>,
        on_scrub: impl Fn(usize, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.scrub_index = index;
        self.on_scrub = Some(Rc::new(on_scrub));
        self
    }

    /// Attaches an inline hover audition toggle callback for audio tiles.
    pub(crate) fn audition(
        mut self,
        playing: bool,
        on_audition: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        self.audition = Some(TileAudition {
            playing,
            on_toggle: Rc::new(on_audition),
        });
        self
    }

    /// Attaches a clickable `×N` similarity-stack toggle badge on the tile frame.
    pub(crate) fn stack_badge(
        mut self,
        stack_id: usize,
        count: usize,
        expanded: bool,
        on_toggle: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        self.stack_role = TileStackRole::Leader(TileStackBadge {
            stack_id,
            count,
            expanded,
            on_toggle: Rc::new(on_toggle),
        });
        self
    }

    /// Marks this tile as an inline expanded member of a similarity stack.
    pub(crate) fn stack_member(mut self) -> Self {
        self.stack_role = TileStackRole::Member;
        self
    }

    pub(crate) fn context_menu(
        mut self,
        build: impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static,
    ) -> Self {
        self.context_menu = Some(Rc::new(build));
        self
    }

    pub(crate) fn folder_entry(mut self, kind: Option<Kind>) -> Self {
        self.folder_entry = kind;
        self
    }

    pub(crate) fn folder_count(mut self, count: Option<usize>) -> Self {
        self.folder_count = count;
        self
    }

    /// What the tile shows: `None` until it is read.
    pub(crate) fn look(mut self, look: Option<Look>) -> Self {
        self.look = look;
        self
    }

    /// How a picture thumbnail fits inside the 4:3 frame.
    pub(crate) fn crop(mut self, crop: TileCrop) -> Self {
        self.crop = crop;
        self
    }

    /// Quiet selection checkbox state and toggle callback.
    pub(crate) fn selection(
        mut self,
        check: Check,
        checkable: bool,
        reveal: bool,
        on_toggle: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        self.check = check;
        self.checkable = checkable;
        self.reveal_check = reveal;
        self.on_toggle_check = Some(Rc::new(on_toggle));
        self
    }

    pub(crate) fn on_hover(
        mut self,
        handler: impl Fn(&bool, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_hover = Some(Rc::new(handler));
        self
    }

    /// The tile of the file on the stage.
    pub(crate) fn current(mut self, current: bool) -> Self {
        self.current = current;
        self
    }

    pub(crate) fn cut(mut self, cut: bool) -> Self {
        self.cut = if cut { CutState::Cut } else { CutState::Normal };
        self
    }

    pub(crate) fn focus(mut self, focus: Focus) -> Self {
        self.focus = focus;
        self
    }

    /// Its row and column in the grid, for assistive technology.
    pub(crate) fn at(mut self, row: usize, column: usize) -> Self {
        self.at = (row, column);
        self
    }
}

impl Tile {
    /// What the frame holds: the picture, the text or the icon, or nothing
    /// before the tile is read.
    fn content(&self, cx: &App) -> Option<AnyElement> {
        let theme = cx.theme();
        Some(match self.look.clone()? {
            Look::Picture(image) => {
                let (inset, fit) = match self.crop {
                    TileCrop::Fit => (INSET, ObjectFit::ScaleDown),
                    TileCrop::Fill => (px(0.), ObjectFit::Cover),
                };
                div()
                    .id("tile-image")
                    .test_support()
                    .role(Role::Image)
                    .aria_label(self.name.clone())
                    .absolute()
                    .inset(inset)
                    .flex()
                    .child(img(image).size_full().object_fit(fit))
                    .into_any_element()
            }
            Look::Audio {
                image,
                duration_ms,
                bpm,
                musical_key,
            } => self.render_audio_content(image, duration_ms, bpm, musical_key, cx),
            Look::Video {
                frames,
                duration_ms,
            } => self.render_video_content(&frames, duration_ms, cx),
            Look::Text(head) => div()
                .id("tile-text")
                .test_support()
                .role(Role::Label)
                .aria_value(head.clone())
                .absolute()
                .top(INSET)
                .left(INSET)
                .right(INSET)
                // Whole lines only: none cut through at the bottom.
                .h(TEXT_LINE
                    * ((self.size.height - INSET * 2.) / TEXT_LINE)
                        .floor()
                        .max(0.))
                .overflow_hidden()
                .font_family(theme.mono_font_family.clone())
                .text_size(TEXT_SIZE)
                .line_height(TEXT_LINE)
                .whitespace_nowrap()
                .text_color(theme.foreground)
                .child(head)
                .into_any_element(),
            Look::Icon => {
                let count_badge = self.folder_count.map(|n| {
                    let label: SharedString = if n == 1 {
                        "1 item".into()
                    } else {
                        format!("{} items", crate::explorer_panel::grouped(n)).into()
                    };
                    div()
                        .id(("folder-count", self.index))
                        .test_support()
                        .role(Role::Label)
                        .aria_label(label.clone())
                        .px_1p5()
                        .py_0p5()
                        .rounded_full()
                        .bg(theme.background.opacity(0.7))
                        .text_xs()
                        .font_features(TABULAR_FIGURES.clone())
                        .text_color(theme.muted_foreground)
                        .child(label)
                });
                v_flex()
                    .id("tile-icon")
                    .test_support()
                    .absolute()
                    .inset_0()
                    .items_center()
                    .justify_center()
                    .gap_1p5()
                    .child(
                        match self.folder_entry {
                            Some(Kind::Dir | Kind::Unreadable) => {
                                Icon::new(gpui_kit::assets::IconName::Folder).text_color(theme.info)
                            }
                            Some(Kind::Symlink) => {
                                Icon::new(gpui_kit::assets::IconName::FileSymlink)
                                    .text_color(theme.muted_foreground)
                            }
                            _ => Icon::new(file_icon(&self.ext)).text_color(theme.muted_foreground),
                        }
                        .size_8(),
                    )
                    .children(count_badge)
                    .into_any_element()
            }
        })
    }

    fn quick_checkbox(&self, cx: &App) -> Option<AnyElement> {
        let on_toggle = self.on_toggle_check.as_ref().map(Rc::clone)?;
        // In Checked Gallery every tile is already checked, so keep tiles quiet
        // at rest and reveal the checkbox on hover or focus ring. In Folder
        // Gallery also keep checked tiles visibly marked.
        let show = if self.folder_entry.is_some() {
            self.check != Check::Off || self.reveal_check || self.focus == Focus::Ringed
        } else {
            self.reveal_check || self.focus == Focus::Ringed
        };
        if !show || !self.checkable {
            return None;
        }
        let theme = cx.theme();
        let state = match self.check {
            Check::Off => CheckboxState::Unchecked,
            Check::Mixed => CheckboxState::Indeterminate,
            Check::On => CheckboxState::Checked,
        };
        let mark = match state {
            CheckboxState::Checked => Some(IconName::Check),
            CheckboxState::Indeterminate => Some(IconName::Minus),
            CheckboxState::Unchecked => None,
        };
        let rest_border = if self.check == Check::Off {
            theme.foreground.opacity(0.45)
        } else {
            theme.primary
        };
        Some(
            div()
                .absolute()
                .top_2()
                .right_2()
                .child(
                    Checkbox::new(("tile-check", self.index))
                        .state(state)
                        .tab_stop(false)
                        .accessibility_label(format!("Select {}", self.name))
                        .on_mouse_down(MouseButton::Left, |_, window, cx| {
                            window.prevent_default();
                            cx.stop_propagation();
                        })
                        .on_change(move |_, _, window, cx| {
                            cx.stop_propagation();
                            on_toggle(window, cx);
                        })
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
                                .bg(theme.background.opacity(0.9))
                                .shadow_xs()
                                .styles(|styles| {
                                    styles
                                        .checked(|style| {
                                            style.bg(theme.primary).border_color(theme.primary)
                                        })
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
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_audio_content(
        &self,
        image: Arc<RenderImage>,
        duration_ms: u64,
        bpm: Option<u32>,
        musical_key: Option<String>,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        let duration: SharedString =
            crate::audio::format_duration_ms(duration_ms, duration_ms < 10_000).into();
        let meta_tag: Option<SharedString> = match (bpm, musical_key) {
            (Some(b), Some(k)) => Some(format!("{b} · {k}").into()),
            (Some(b), None) => Some(format!("{b} BPM").into()),
            (None, Some(k)) => Some(k.into()),
            (None, None) => None,
        };
        div()
            .id("tile-audio")
            .test_support()
            .role(Role::Image)
            .aria_label(format!("Waveform {}", self.name))
            .absolute()
            .inset_0()
            .child(
                div()
                    .absolute()
                    .inset(INSET)
                    .flex()
                    .child(img(image).size_full().object_fit(ObjectFit::ScaleDown)),
            )
            .child(
                h_flex()
                    .absolute()
                    .bottom_1p5()
                    .left_1p5()
                    .right_1p5()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(div().min_w_0().when_some(meta_tag, |slot, tag| {
                        slot.child(
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .bg(theme.background.opacity(0.84))
                                .text_size(px(10.))
                                .line_height(px(12.))
                                .font_features(TABULAR_FIGURES.clone())
                                .text_color(theme.primary)
                                .truncate()
                                .child(tag),
                        )
                    }))
                    .child(
                        div()
                            .flex_shrink_0()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .bg(theme.background.opacity(0.84))
                            .font_family(theme.mono_font_family.clone())
                            .text_size(px(10.))
                            .line_height(px(12.))
                            .font_features(TABULAR_FIGURES.clone())
                            .text_color(theme.foreground)
                            .child(duration),
                    ),
            )
            .into_any_element()
    }

    fn render_video_content(
        &self,
        frames: &[Arc<RenderImage>],
        duration_ms: u64,
        cx: &App,
    ) -> AnyElement {
        let count = frames.len().max(1);
        let active_idx = self.scrub_index.unwrap_or(0).min(count - 1);
        let image = frames.get(active_idx).cloned();
        let (inset, fit) = match self.crop {
            TileCrop::Fit => (px(0.), ObjectFit::Contain),
            TileCrop::Fill => (px(0.), ObjectFit::Cover),
        };
        let bounds_cell = Rc::new(Cell::new(Bounds::default()));
        let bounds_paint = Rc::clone(&bounds_cell);
        let on_scrub = self.on_scrub.clone();
        let current_scrub = self.scrub_index;

        div()
            .id("tile-video")
            .test_support()
            .role(Role::Image)
            .aria_label(format!("Video {}", self.name))
            .absolute()
            .inset_0()
            .bg(crate::theme::video_backdrop())
            .when_some(image, |slot, frame| {
                slot.child(
                    div()
                        .absolute()
                        .inset(inset)
                        .flex()
                        .child(img(frame).size_full().object_fit(fit)),
                )
            })
            .child(
                canvas(
                    move |bounds, _, _| bounds_paint.set(bounds),
                    |_, (), _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .when_some(on_scrub, |el, handler| {
                el.on_mouse_move(move |ev: &MouseMoveEvent, window, cx| {
                    if let Some(idx) = scrub_frame_index(bounds_cell.get(), ev.position.x, count)
                        && current_scrub != Some(idx)
                    {
                        handler(idx, window, cx);
                    }
                })
            })
            .child(render_video_badges(duration_ms, cx))
            .children(render_video_scrub_bar(self.scrub_index, count, cx))
            .into_any_element()
    }

    fn quick_audition(&self, cx: &App) -> Option<AnyElement> {
        let audition = self.audition.as_ref()?;
        let playing = audition.playing;
        let on_audition = Rc::clone(&audition.on_toggle);
        if !playing && !self.reveal_check && self.focus != Focus::Ringed {
            return None;
        }
        let theme = cx.theme();
        let icon = if playing {
            AssetIcon::Pause
        } else {
            AssetIcon::Play
        };
        let label: SharedString = if playing {
            format!("Stop {}", self.name)
        } else {
            format!("Play {}", self.name)
        }
        .into();
        let tip = label.clone();
        let on_audition_key = Rc::clone(&on_audition);
        Some(
            div()
                .id(("tile-audition", self.index))
                .test_support()
                .role(Role::Button)
                .aria_label(label)
                .tab_index(0)
                .absolute()
                .top_2()
                .left_2()
                .size_6()
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .cursor_pointer()
                .shadow_xs()
                .bg(if playing {
                    theme.primary
                } else {
                    theme.background.opacity(0.92)
                })
                .border_1()
                .border_color(if playing { theme.primary } else { theme.border })
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                })
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    on_audition(window, cx);
                })
                .on_key_down(move |ev: &KeyDownEvent, window, cx| {
                    if !ev.keystroke.modifiers.modified()
                        && matches!(ev.keystroke.key.as_str(), "enter" | "space")
                    {
                        cx.stop_propagation();
                        on_audition_key(window, cx);
                    }
                })
                .child(Icon::new(icon).size_3().text_color(if playing {
                    theme.primary_foreground
                } else {
                    theme.foreground
                }))
                .into_any_element(),
        )
    }

    /// On the first of a stack, how many it holds: a press opens the stack.
    fn quick_stack_badge(&self, cx: &App) -> Option<AnyElement> {
        let TileStackRole::Leader(badge) = &self.stack_role else {
            return None;
        };
        let on_toggle = Rc::clone(&badge.on_toggle);
        let on_toggle_key = Rc::clone(&badge.on_toggle);
        let theme = cx.theme();
        let label: SharedString = if badge.expanded {
            format!("− ×{}", badge.count).into()
        } else {
            format!("×{}", badge.count).into()
        };
        let aria: SharedString = if badge.expanded {
            format!("Collapse stack of {} items", badge.count).into()
        } else {
            format!("Expand stack of {} similar items", badge.count).into()
        };
        let tip = aria.clone();
        let left = if self.audition.is_some() {
            px(36.)
        } else {
            px(8.)
        };
        Some(
            h_flex()
                .id(("gallery-stack-badge", badge.stack_id))
                .test_support()
                .role(Role::Button)
                .aria_label(aria)
                .aria_expanded(badge.expanded)
                .tab_index(0)
                .absolute()
                .top_2()
                .left(left)
                .px_1p5()
                .py_0p5()
                .gap_1()
                .items_center()
                .rounded_full()
                .bg(if badge.expanded {
                    theme.primary
                } else {
                    theme.background.opacity(0.92)
                })
                .border_1()
                .border_color(theme.primary.opacity(0.65))
                .cursor_pointer()
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    on_toggle(window, cx);
                })
                .on_key_down(move |ev: &KeyDownEvent, window, cx| {
                    if !ev.keystroke.modifiers.modified()
                        && matches!(ev.keystroke.key.as_str(), "enter" | "space")
                    {
                        cx.stop_propagation();
                        on_toggle_key(window, cx);
                    }
                })
                .child(
                    Icon::new(AssetIcon::Layers)
                        .size_3()
                        .text_color(if badge.expanded {
                            theme.primary_foreground
                        } else {
                            theme.primary
                        }),
                )
                .child(
                    div()
                        .font_family(theme.mono_font_family.clone())
                        .font_features(TABULAR_FIGURES.clone())
                        .text_size(px(10.))
                        .text_color(if badge.expanded {
                            theme.primary_foreground
                        } else {
                            theme.primary
                        })
                        .child(label),
                )
                .into_any_element(),
        )
    }

    fn frame(&self, cx: &App) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (muted, accent) = (theme.muted, theme.accent);
        let hover = theme
            .accent
            .opacity(if theme.is_dark() { 0.6 } else { 0.7 });
        let current = self.current;
        div()
            .relative()
            .w_full()
            .h(self.size.height)
            .child(
                div()
                    .id("tile-frame")
                    .relative()
                    .size_full()
                    .overflow_hidden()
                    .rounded(theme.radius)
                    .map(|frame| {
                        if current {
                            frame.bg(accent)
                        } else {
                            frame.bg(muted).hover(|style| style.bg(hover))
                        }
                    })
                    .when(matches!(self.stack_role, TileStackRole::Member), |frame| {
                        frame.border_1().border_color(theme.primary.opacity(0.55))
                    })
                    .children(self.content(cx))
                    .children(self.quick_audition(cx))
                    .children(self.quick_stack_badge(cx))
                    .children(self.quick_checkbox(cx)),
            )
            .when(self.focus == Focus::Ringed, |frame| {
                frame.child(
                    div()
                        .id("tile-ring")
                        .test_support()
                        .absolute()
                        .top(-RING_OFFSET)
                        .bottom(-RING_OFFSET)
                        .left(-RING_OFFSET)
                        .right(-RING_OFFSET)
                        .rounded(theme.radius + RING_OFFSET)
                        .border_2()
                        .border_color(theme.ring),
                )
            })
    }
}

impl RenderOnce for Tile {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let name_color = if self.current {
            theme.foreground
        } else {
            theme.muted_foreground
        };
        let frame = self.frame(cx);
        let on_click = Rc::clone(&self.on_click);
        let on_hover = self.on_hover.clone();
        let context_menu = self.context_menu.clone();
        let drag = self.drag.clone();

        let tile = v_flex()
            .id((
                if self.folder_entry.is_some() {
                    "folder-entry"
                } else {
                    "tile"
                },
                self.index,
            ))
            .test_support()
            .role(Role::GridCell)
            .aria_label(self.name.clone())
            .aria_selected(self.current)
            .aria_row_index(self.at.0)
            .aria_column_index(self.at.1)
            .when(
                self.focus != Focus::Elsewhere,
                StatefulInteractiveElement::aria_active_descendant,
            )
            .flex_shrink_0()
            .w(self.size.width)
            .gap(NAME_GAP)
            .when(self.cut == CutState::Cut, |tile| tile.opacity(0.45))
            .on_click(move |event, window, cx| on_click(event, window, cx))
            .when_some(drag, |tile, drag| {
                tile.on_drag(drag, crate::drag::preview)
                    .external_drag_payload(crate::drag::external_payload)
            })
            .when_some(on_hover, |tile, on_hover| {
                tile.on_hover(move |hovered, window, cx| on_hover(hovered, window, cx))
            })
            .child(frame)
            .child(
                div()
                    .h(NAME_LINE)
                    .w_full()
                    .text_xs()
                    .line_height(NAME_LINE)
                    .truncate()
                    .text_color(name_color)
                    .child(self.name),
            );

        if let Some(build) = context_menu {
            tile.context_menu(move |menu, window, cx| build(menu, window, cx))
                .into_any_element()
        } else {
            tile.into_any_element()
        }
    }
}

fn scrub_frame_index(bounds: Bounds<Pixels>, x: Pixels, count: usize) -> Option<usize> {
    if count <= 1 {
        return None;
    }
    let width: f32 = bounds.size.width.into();
    if width <= 1.0 {
        return None;
    }
    let ox: f32 = bounds.origin.x.into();
    let mx: f32 = x.into();
    let frac = ((mx - ox) / width).clamp(0.0, 0.9999);
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped fraction maps into 0..count frame index"
    )]
    let idx = (frac * count as f32).floor() as usize;
    Some(idx.min(count - 1))
}

fn render_video_badges(duration_ms: u64, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let duration: SharedString = crate::audio::format_duration_ms(duration_ms, false).into();
    h_flex()
        .absolute()
        .bottom_1p5()
        .left_1p5()
        .right_1p5()
        .items_center()
        .justify_between()
        .gap_1()
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .px_1()
                .py_0p5()
                .rounded_sm()
                .bg(theme.background.opacity(0.84))
                .child(
                    Icon::new(AssetIcon::Film)
                        .size_3()
                        .text_color(theme.foreground),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .px_1p5()
                .py_0p5()
                .rounded_sm()
                .bg(theme.background.opacity(0.84))
                .font_family(theme.mono_font_family.clone())
                .text_size(px(10.))
                .line_height(px(12.))
                .font_features(TABULAR_FIGURES.clone())
                .text_color(theme.foreground)
                .child(duration),
        )
}

fn render_video_scrub_bar(
    scrub_index: Option<usize>,
    count: usize,
    cx: &App,
) -> Option<impl IntoElement + use<>> {
    let idx = scrub_index.filter(|_| count > 1)?;
    let theme = cx.theme();
    #[expect(clippy::cast_precision_loss, reason = "scrub bar progress ratio")]
    let pct = ((idx + 1) as f32 / count as f32).clamp(0.0, 1.0);
    Some(
        div()
            .absolute()
            .bottom_0()
            .left_0()
            .right_0()
            .h(px(2.5))
            .bg(theme.background.opacity(0.45))
            .child(div().h_full().w(gpui_kit::relative(pct)).bg(theme.primary)),
    )
}
