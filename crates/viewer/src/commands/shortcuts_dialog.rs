use std::rc::Rc;

use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogEntrance, DialogFooter};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, WindowExt as _,
    h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, FontWeight,
    InteractiveElement as _, IntoElement, Keystroke, Modifiers, ParentElement as _, Render, Role,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _,
    UniformListScrollHandle, Window, div, prelude::FluentBuilder as _, px, uniform_list,
};

use super::keymap::{EffectiveShortcut, KeymapState, RebindError, ShortcutConflict};
use super::matcher::fuzzy_match;
use crate::theme::TABULAR_FIGURES;

type OnChangedFn = Rc<dyn Fn(&mut App)>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum FilterTab {
    #[default]
    All,
    Modified,
    Bound,
    Unbound,
}

#[derive(Clone, Debug)]
struct RecordingState {
    command_id: String,
    context: Option<String>,
    strokes: Vec<String>,
    conflicts: Vec<ShortcutConflict>,
    error: Option<String>,
}

struct ShortcutsDialogView {
    search_input: Entity<InputState>,
    recorder_focus: FocusHandle,
    scroll: UniformListScrollHandle,
    filter_tab: FilterTab,
    all_rows: Vec<EffectiveShortcut>,
    filtered_rows: Vec<usize>,
    recording: Option<RecordingState>,
    recorder_subs: Vec<Subscription>,
    error: Option<String>,
    on_changed: OnChangedFn,
    _sub: Subscription,
}

impl ShortcutsDialogView {
    fn new(on_changed: OnChangedFn, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search_input = cx
            .new(|cx| InputState::new(window, cx).placeholder("Filter shortcuts by name or key…"));
        let sub = cx.subscribe_in(
            &search_input,
            window,
            |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.rebuild_filtered(cx);
                    cx.notify();
                }
            },
        );
        let all_rows = if cx.has_global::<KeymapState>() {
            cx.global::<KeymapState>().effective_shortcuts()
        } else {
            Vec::new()
        };
        let mut view = Self {
            search_input,
            recorder_focus: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            filter_tab: FilterTab::All,
            all_rows,
            filtered_rows: Vec::new(),
            recording: None,
            recorder_subs: Vec::new(),
            error: None,
            on_changed,
            _sub: sub,
        };
        view.rebuild_filtered(cx);
        view
    }

    fn reload_rows(&mut self, cx: &App) {
        self.all_rows = if cx.has_global::<KeymapState>() {
            cx.global::<KeymapState>().effective_shortcuts()
        } else {
            Vec::new()
        };
        self.rebuild_filtered(cx);
    }

    fn rebuild_filtered(&mut self, cx: &App) {
        let query = self.search_input.read(cx).value().to_string();
        let trimmed = query.trim();
        let mut indices = Vec::with_capacity(self.all_rows.len());
        for (ix, row) in self.all_rows.iter().enumerate() {
            let tab_ok = match self.filter_tab {
                FilterTab::All => true,
                FilterTab::Modified => row.customized,
                FilterTab::Bound => row.keys.is_some(),
                FilterTab::Unbound => row.keys.is_none(),
            };
            if !tab_ok {
                continue;
            }
            if trimmed.is_empty() {
                indices.push(ix);
                continue;
            }
            let matches = fuzzy_match(trimmed, &row.title).is_some()
                || fuzzy_match(trimmed, &row.command_id).is_some()
                || fuzzy_match(trimmed, &row.category).is_some()
                || row
                    .display_keys
                    .as_deref()
                    .is_some_and(|k| fuzzy_match(trimmed, k).is_some())
                || row
                    .keys
                    .as_deref()
                    .is_some_and(|k| fuzzy_match(trimmed, k).is_some());
            if matches {
                indices.push(ix);
            }
        }
        self.filtered_rows = indices;
    }

    fn begin_recording(
        &mut self,
        command_id: String,
        context: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.recording = Some(RecordingState {
            command_id,
            context,
            strokes: Vec::new(),
            conflicts: Vec::new(),
            error: None,
        });
        self.error = None;
        let view = cx.weak_entity();
        self.recorder_subs = vec![
            cx.intercept_keystrokes(move |event, window, cx| {
                let taken =
                    view.update(cx, |this, cx| this.record_key(&event.keystroke, window, cx));
                if taken.unwrap_or(false) {
                    cx.stop_propagation();
                }
            }),
            cx.on_focus_out(&self.recorder_focus, window, |this, _, _, cx| {
                this.end_recording();
                cx.notify();
            }),
        ];
        window.focus(&self.recorder_focus, cx);
        cx.notify();
    }

    fn end_recording(&mut self) {
        self.recording = None;
        self.recorder_subs.clear();
    }

    fn cancel_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.end_recording();
        self.search_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    fn record_key(
        &mut self,
        keystroke: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.recorder_focus.is_focused(window) {
            return false;
        }
        let Some(rec) = self.recording.as_mut() else {
            return false;
        };
        let key = keystroke.key.as_str();
        if matches!(
            key,
            "control" | "shift" | "alt" | "platform" | "function" | "super" | "meta" | "cmd"
        ) {
            return true;
        }
        if key == "escape" && !keystroke.modifiers.modified() {
            self.cancel_recording(window, cx);
            return true;
        }
        let without_shift = Modifiers {
            shift: false,
            ..keystroke.modifiers
        };
        if key == "tab" && !without_shift.modified() && !rec.strokes.is_empty() {
            return false;
        }
        let unparsed = keystroke.unparse(cx.platform_info().os);
        if rec.strokes.len() >= 2 {
            rec.strokes.clear();
        }
        rec.strokes.push(unparsed);
        let sequence = rec.strokes.join(" ");
        let cmd_id = rec.command_id.clone();
        let ctx = rec.context.clone();
        rec.error = None;
        rec.conflicts.clear();
        if cx.has_global::<KeymapState>() {
            match cx
                .global::<KeymapState>()
                .detect_conflicts(&cmd_id, &sequence, ctx.as_deref())
            {
                Ok(conflicts) => rec.conflicts = conflicts,
                Err(err) => rec.error = Some(err.to_string()),
            }
        }
        cx.notify();
        true
    }

    fn commit_recording(
        &mut self,
        replace_conflicts: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(rec) = self.recording.clone() else {
            return;
        };
        if rec.strokes.is_empty() {
            return;
        }
        let sequence = rec.strokes.join(" ");
        match KeymapState::rebind_global(
            &rec.command_id,
            Some(&sequence),
            rec.context.as_deref(),
            replace_conflicts,
            cx,
        ) {
            Ok(_) => {
                self.cancel_recording(window, cx);
                self.show_change(Ok(()), cx);
            }
            Err(err @ RebindError::NotSaved(_)) => self.show_change(Err(err), cx),
            Err(RebindError::Conflicts(conflicts)) => {
                if let Some(active) = self.recording.as_mut() {
                    active.conflicts = conflicts;
                    active.error = None;
                }
                cx.notify();
            }
            Err(err) => {
                if let Some(active) = self.recording.as_mut() {
                    active.error = Some(err.to_string());
                }
                cx.notify();
            }
        }
    }

    fn unbind_command(&mut self, command_id: &str, context: Option<&str>, cx: &mut Context<Self>) {
        let unbound = KeymapState::rebind_global(command_id, None, context, true, cx);
        self.show_change(unbound.map(|_| ()), cx);
    }

    fn reset_command(&mut self, command_id: Option<&str>, cx: &mut Context<Self>) {
        self.end_recording();
        let reset = KeymapState::reset_global(command_id, cx);
        self.show_change(reset, cx);
    }

    fn show_change(&mut self, changed: Result<(), RebindError>, cx: &mut Context<Self>) {
        self.error = changed.err().map(|err| err.to_string());
        if self.error.is_none() {
            self.reload_rows(cx);
            (self.on_changed)(cx);
        }
        cx.notify();
    }

    fn render_filter_tabs(&self, cx: &mut Context<Self>) -> AnyElement {
        let tabs = [
            (FilterTab::All, "shortcuts-tab-all", "All"),
            (FilterTab::Modified, "shortcuts-tab-modified", "Modified"),
            (FilterTab::Bound, "shortcuts-tab-bound", "Bound"),
            (FilterTab::Unbound, "shortcuts-tab-unbound", "Unbound"),
        ];
        h_flex()
            .gap_1()
            .items_center()
            .children(tabs.into_iter().map(|(tab, id, label)| {
                let active = self.filter_tab == tab;
                Button::new(id)
                    .xsmall()
                    .ghost()
                    .selected(active)
                    .label(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.filter_tab = tab;
                        this.rebuild_filtered(cx);
                        cx.notify();
                    }))
            }))
            .into_any_element()
    }

    fn render_recorder_banner(&self, rec: &RecordingState, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let preview = if rec.strokes.is_empty() {
            "Press shortcut or 2-key chord (Esc to cancel)".to_owned()
        } else {
            KeymapState::format_for_platform(&rec.strokes.join(" "))
        };
        let has_conflicts = !rec.conflicts.is_empty();
        let conflict_text = format_conflict_summary(&rec.conflicts);
        v_flex()
            .id("shortcut-recorder")
            .test_support()
            .track_focus(&self.recorder_focus)
            .w_full()
            .p_2p5()
            .gap_2()
            .rounded(theme.radius)
            .border_1()
            .border_color(if has_conflicts || rec.error.is_some() {
                theme.warning
            } else {
                theme.primary
            })
            .bg(theme.sidebar)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .min_w_0()
                            .child(Icon::new(Icons::Radio).small().text_color(theme.primary))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .truncate()
                                    .child(preview),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                Button::new("shortcut-record-cancel")
                                    .xsmall()
                                    .outline()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.cancel_recording(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("shortcut-record-save")
                                    .xsmall()
                                    .primary()
                                    .label(if has_conflicts { "Replace" } else { "Save" })
                                    .disabled(rec.strokes.is_empty() || rec.error.is_some())
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.commit_recording(has_conflicts, window, cx);
                                    })),
                            ),
                    ),
            )
            .when_some(conflict_text, |col, text| {
                col.child(
                    div()
                        .id("shortcut-conflict-warning")
                        .test_support()
                        .text_xs()
                        .text_color(theme.warning)
                        .child(text),
                )
            })
            .when_some(rec.error.clone(), |col, err| {
                col.child(
                    div()
                        .id("shortcut-record-error")
                        .test_support()
                        .text_xs()
                        .text_color(theme.danger)
                        .child(err),
                )
            })
            .into_any_element()
    }

    #[expect(
        clippy::too_many_lines,
        reason = "renders shortcut row with binding badges, live recorder, and conflict controls"
    )]
    fn render_row(&self, list_ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let row = &self.all_rows[self.filtered_rows[list_ix]];
        let is_recording = self
            .recording
            .as_ref()
            .is_some_and(|r| r.command_id == row.command_id);
        let cmd_id = row.command_id.clone();
        let cmd_id_unbind = cmd_id.clone();
        let cmd_id_reset = cmd_id.clone();
        let ctx_opt = row.context.clone();
        let ctx_opt_unbind = ctx_opt.clone();
        let context_label = row.context.as_deref().unwrap_or("Global");

        h_flex()
            .id(("shortcut-row", list_ix))
            .test_support()
            .role(Role::ListBoxOption)
            .aria_label(SharedString::from(format!(
                "{} · {}",
                row.title,
                row.display_keys.as_deref().unwrap_or("Unbound")
            )))
            .w_full()
            .h(px(44.))
            .px_2p5()
            .gap_2()
            .items_center()
            .rounded(theme.radius)
            .border_1()
            .border_color(if is_recording {
                theme.primary
            } else {
                theme.transparent
            })
            .when(is_recording, |el| el.bg(theme.accent))
            .when(!is_recording, |el| {
                let hover = theme.secondary;
                el.hover(move |s| s.bg(hover))
            })
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        div()
                            .truncate()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child(row.title.clone()),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!(
                                "{} · {} · {}",
                                row.category, context_label, row.command_id
                            )),
                    ),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .flex_shrink_0()
                    .child(match &row.display_keys {
                        Some(label) => Kbd::label(label.clone()).outline().into_any_element(),
                        None => div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Unbound")
                            .into_any_element(),
                    })
                    .when(row.rebindable, |actions| {
                        actions.child(
                            Button::new(("shortcut-edit", list_ix))
                                .xsmall()
                                .ghost()
                                .label("Edit")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.begin_recording(
                                        cmd_id.clone(),
                                        ctx_opt.clone(),
                                        window,
                                        cx,
                                    );
                                })),
                        )
                    })
                    .when(row.rebindable && row.keys.is_some(), |actions| {
                        actions.child(
                            Button::new(("shortcut-clear", list_ix))
                                .xsmall()
                                .ghost()
                                .icon(Icons::Close)
                                .tooltip("Unbind")
                                .accessibility_label("Unbind")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.unbind_command(
                                        &cmd_id_unbind,
                                        ctx_opt_unbind.as_deref(),
                                        cx,
                                    );
                                })),
                        )
                    })
                    .when(row.customized, |actions| {
                        actions.child(
                            Button::new(("shortcut-reset", list_ix))
                                .xsmall()
                                .ghost()
                                .icon(Icons::RefreshCw)
                                .tooltip("Reset to Default")
                                .accessibility_label("Reset to Default")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.reset_command(Some(&cmd_id_reset), cx);
                                })),
                        )
                    }),
            )
            .into_any_element()
    }
}

impl Render for ShortcutsDialogView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted_fg = cx.theme().muted_foreground;
        let danger = cx.theme().danger;
        let body_height = (window.viewport_size().height - px(220.)).clamp(px(320.), px(480.));
        let count = self.filtered_rows.len();
        let total = self.all_rows.len();
        let scroll = self.scroll.clone();
        let tabs = self.render_filter_tabs(cx);
        let recorder = self
            .recording
            .clone()
            .map(|rec| self.render_recorder_banner(&rec, cx));

        v_flex()
            .id("shortcuts-dialog")
            .test_support()
            .w_full()
            .h(body_height)
            .gap_2p5()
            .child(
                Input::new(&self.search_input)
                    .id("shortcuts-filter-input")
                    .small()
                    .cleanable(true),
            )
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(tabs)
                    .child(
                        div()
                            .text_xs()
                            .font_features(TABULAR_FIGURES.clone())
                            .text_color(muted_fg)
                            .child(format!("{count} / {total}")),
                    ),
            )
            .children(recorder)
            .when_some(self.error.clone(), |col, err| {
                col.child(
                    div()
                        .id("shortcuts-error")
                        .test_support()
                        .text_xs()
                        .text_color(danger)
                        .child(err),
                )
            })
            .child(
                div()
                    .id("shortcuts-list-wrap")
                    .test_support()
                    .role(Role::ListBox)
                    .aria_label("Keyboard shortcuts")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(if count == 0 {
                        v_flex()
                            .size_full()
                            .items_center()
                            .justify_center()
                            .text_sm()
                            .text_color(muted_fg)
                            .child("No matching shortcuts")
                            .into_any_element()
                    } else {
                        uniform_list(
                            "shortcuts-list",
                            count,
                            cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                                range.map(|ix| this.render_row(ix, cx)).collect::<Vec<_>>()
                            }),
                        )
                        .size_full()
                        .track_scroll(&scroll)
                        .pr_2()
                        .into_any_element()
                    })
                    .vertical_scrollbar(&scroll),
            )
    }
}

fn format_conflict_summary(conflicts: &[ShortcutConflict]) -> Option<String> {
    if conflicts.is_empty() {
        return None;
    }
    let mut names: Vec<&str> = Vec::with_capacity(conflicts.len());
    for conflict in conflicts {
        if !names.contains(&conflict.command_title.as_str()) {
            names.push(conflict.command_title.as_str());
        }
    }
    Some(format!("Conflicts with: {}", names.join(", ")))
}

pub(crate) fn open(on_changed: impl Fn(&mut App) + 'static, window: &mut Window, cx: &mut App) {
    if window.has_active_dialog(cx) {
        return;
    }
    let on_changed: OnChangedFn = Rc::new(on_changed);
    let body = cx.new(|cx| ShortcutsDialogView::new(Rc::clone(&on_changed), window, cx));
    body.update(cx, |view, cx| {
        view.search_input
            .update(cx, |input, cx| input.focus(window, cx));
    });
    let reset_body = body.clone();

    window.open_dialog(cx, move |dialog, _, _| {
        let body = body.clone();
        let reset_body = reset_body.clone();
        dialog
            .title("Keyboard Shortcuts")
            .w(px(620.))
            .entrance(DialogEntrance::None)
            .child(body)
            .footer(
                DialogFooter::new()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .child(
                        Button::new("shortcuts-reset-all")
                            .small()
                            .ghost()
                            .label("Reset All Defaults")
                            .on_click(move |_, _, cx| {
                                reset_body.update(cx, |view, cx| view.reset_command(None, cx));
                            }),
                    )
                    .child(
                        Button::new("shortcuts-close")
                            .small()
                            .primary()
                            .label("Done")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
            )
    });
}
