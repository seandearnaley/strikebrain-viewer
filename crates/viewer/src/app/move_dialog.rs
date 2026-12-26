use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogEntrance, DialogFooter};
use gpui_kit::component::input::{Input, InputEvent, InputState, MoveDown, MoveUp};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, FontWeight,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Render, Role,
    ScrollStrategy, SharedString, StatefulInteractiveElement, Styled as _, Subscription,
    TestSupportExt as _, UniformListScrollHandle, Window, div, prelude::FluentBuilder as _, px,
    uniform_list,
};

use crate::explorer_panel::grouped;
use crate::file_ops::display_name;
use crate::search::filer::{
    self, CandidateDir, DestinationSuggestion, FilerOutcome, collect_candidate_dirs,
    encode_unindexed_sources, fuzzy_filter_dirs, rank_from_slabs,
};
use crate::search::{SearchSettings, slab_cache};
use crate::theme::TABULAR_FIGURES;

use super::AppView;

const MAX_RECENT_ROWS: usize = 3;

#[derive(Clone, Debug)]
enum MoveRowKind {
    Suggested {
        percent: u8,
        indexed_files: usize,
        exemplar: Option<String>,
    },
    Recent,
    Folder,
}

#[derive(Clone, Debug)]
struct MoveRow {
    dir_index: usize,
    kind: MoveRowKind,
}

type ChooseDestFn = Rc<dyn Fn(PathBuf, &mut Window, &mut App)>;
type BrowseDestFn = Rc<dyn Fn(&mut Window, &mut App)>;

struct MoveDialogInit {
    sources: Vec<PathBuf>,
    candidates: Vec<CandidateDir>,
    recent: Vec<PathBuf>,
    roots: Vec<PathBuf>,
    store: Option<PathBuf>,
    settings: SearchSettings,
    model_ready: bool,
    on_choose: ChooseDestFn,
    on_browse: BrowseDestFn,
}

struct MoveDialogView {
    sources: Arc<[PathBuf]>,
    candidates: Arc<[CandidateDir]>,
    recent: Vec<PathBuf>,
    suggestions: Vec<DestinationSuggestion>,
    score_by_dir: HashMap<usize, u8>,
    rows: Vec<MoveRow>,
    active: usize,
    user_moved_cursor: bool,
    analyzing: bool,
    confirmed: bool,
    input: Entity<InputState>,
    list_focus: FocusHandle,
    scroll: UniformListScrollHandle,
    cancel: Arc<AtomicBool>,
    on_choose: ChooseDestFn,
    on_browse: BrowseDestFn,
    _sub: Subscription,
}

impl Drop for MoveDialogView {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl MoveDialogView {
    fn new(init: MoveDialogInit, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Filter folders…"));
        let sub =
            cx.subscribe_in(
                &input,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::PressEnter { .. } => this.confirm_active(window, cx),
                    InputEvent::Change => {
                        this.user_moved_cursor = false;
                        let query = this.input.read(cx).value().to_string();
                        this.rebuild_rows(&query);
                        this.scroll.scroll_to_item(0, ScrollStrategy::Top);
                        cx.notify();
                    }
                    InputEvent::Focus | InputEvent::Blur => {}
                },
            );

        let cancel = Arc::new(AtomicBool::new(false));
        let mut view = Self {
            sources: Arc::from(init.sources),
            candidates: Arc::from(init.candidates),
            recent: init.recent,
            suggestions: Vec::new(),
            score_by_dir: HashMap::new(),
            rows: Vec::new(),
            active: 0,
            user_moved_cursor: false,
            analyzing: false,
            confirmed: false,
            input,
            list_focus: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            cancel,
            on_choose: init.on_choose,
            on_browse: init.on_browse,
            _sub: sub,
        };
        view.rebuild_rows("");

        if let Some(store) = init.store
            && !view.candidates.is_empty()
            && !init.roots.is_empty()
        {
            view.spawn_suggestions(
                store,
                init.settings,
                init.roots,
                init.model_ready,
                window,
                cx,
            );
        }
        view
    }

    fn focus_input(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    fn spawn_suggestions(
        &self,
        store: PathBuf,
        settings: SearchSettings,
        roots: Vec<PathBuf>,
        model_ready: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let sources = Arc::clone(&self.sources);
        let candidates = Arc::clone(&self.candidates);
        let cancel = Arc::clone(&self.cancel);
        cx.spawn_in(window, async move |this, cx| {
            let phase1_store = store.clone();
            let phase1_roots = roots.clone();
            let phase1_sources = Arc::clone(&sources);
            let phase1_cands = Arc::clone(&candidates);
            let (slabs, outcome) = cx
                .background_spawn(async move {
                    let slabs: Vec<_> = phase1_roots
                        .iter()
                        .filter_map(|root| {
                            slab_cache::get_or_load(&phase1_store, settings.profile, root).ok()
                        })
                        .collect();
                    let outcome = rank_from_slabs(&phase1_sources, &phase1_cands, &slabs, &[]);
                    (slabs, outcome)
                })
                .await;

            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let need_phase2 = model_ready
                && !slabs.is_empty()
                && !outcome.missing_sources.is_empty()
                && outcome.missing_sources.len() <= filer::MAX_ON_DEMAND_SOURCES;
            let missing = outcome.missing_sources.clone();

            let alive = this.update(cx, |this, cx| {
                this.apply_outcome(outcome, cx);
                if need_phase2 {
                    this.analyzing = true;
                    cx.notify();
                }
            });
            if alive.is_err() || !need_phase2 {
                return;
            }

            let phase2_cancel = Arc::clone(&cancel);
            let outcome2 = cx
                .background_spawn(async move {
                    let extra =
                        encode_unindexed_sources(&store, settings, &missing, &phase2_cancel);
                    if phase2_cancel.load(Ordering::Relaxed) || extra.is_empty() {
                        return None;
                    }
                    Some(rank_from_slabs(&sources, &candidates, &slabs, &extra))
                })
                .await;

            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let _alive = this.update(cx, |this, cx| {
                this.analyzing = false;
                if let Some(outcome) = outcome2 {
                    this.apply_outcome(outcome, cx);
                } else {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn apply_outcome(&mut self, outcome: FilerOutcome, cx: &mut Context<Self>) {
        self.suggestions = outcome.suggestions;
        self.score_by_dir = self
            .suggestions
            .iter()
            .map(|s| (s.dir_index, s.display_percent))
            .collect();
        let query = self.input.read(cx).value().to_string();
        self.rebuild_rows(&query);
        cx.notify();
    }

    fn rebuild_rows(&mut self, query: &str) {
        let prev_dir = self
            .user_moved_cursor
            .then(|| self.rows.get(self.active).map(|row| row.dir_index))
            .flatten();
        let mut rows = Vec::with_capacity(self.candidates.len());
        let suggestion_map: HashMap<usize, &DestinationSuggestion> =
            self.suggestions.iter().map(|s| (s.dir_index, s)).collect();
        let recent_set: HashSet<&Path> = self
            .recent
            .iter()
            .take(MAX_RECENT_ROWS)
            .map(PathBuf::as_path)
            .collect();

        if query.trim().is_empty() {
            let mut seen = HashSet::new();
            for suggestion in &self.suggestions {
                if seen.insert(suggestion.dir_index) {
                    rows.push(MoveRow {
                        dir_index: suggestion.dir_index,
                        kind: MoveRowKind::Suggested {
                            percent: suggestion.display_percent,
                            indexed_files: suggestion.indexed_files,
                            exemplar: suggestion.top_exemplar.clone(),
                        },
                    });
                }
            }
            let mut recent_added = 0_usize;
            for recent_path in &self.recent {
                if recent_added >= MAX_RECENT_ROWS {
                    break;
                }
                if let Some(ix) = self
                    .candidates
                    .iter()
                    .position(|c| c.abs_path == *recent_path)
                    && seen.insert(ix)
                {
                    rows.push(MoveRow {
                        dir_index: ix,
                        kind: MoveRowKind::Recent,
                    });
                    recent_added += 1;
                }
            }
            for ix in 0..self.candidates.len() {
                if seen.insert(ix) {
                    rows.push(MoveRow {
                        dir_index: ix,
                        kind: MoveRowKind::Folder,
                    });
                }
            }
        } else {
            for ix in fuzzy_filter_dirs(query, &self.candidates, &self.score_by_dir) {
                let kind = if let Some(s) = suggestion_map.get(&ix) {
                    MoveRowKind::Suggested {
                        percent: s.display_percent,
                        indexed_files: s.indexed_files,
                        exemplar: s.top_exemplar.clone(),
                    }
                } else if recent_set.contains(self.candidates[ix].abs_path.as_path()) {
                    MoveRowKind::Recent
                } else {
                    MoveRowKind::Folder
                };
                rows.push(MoveRow {
                    dir_index: ix,
                    kind,
                });
            }
        }

        self.rows = rows;
        if self.rows.is_empty() || !self.user_moved_cursor {
            self.active = 0;
        } else if let Some(dir_index) = prev_dir
            && let Some(pos) = self.rows.iter().position(|row| row.dir_index == dir_index)
        {
            self.active = pos;
            self.scroll.scroll_to_item(pos, ScrollStrategy::Nearest);
        } else if self.active >= self.rows.len() {
            self.active = self.rows.len() - 1;
        }
    }

    fn move_cursor(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.rows.is_empty() {
            return;
        }
        let next = if delta < 0 {
            self.active.saturating_sub(delta.unsigned_abs())
        } else {
            self.active
                .saturating_add(delta.unsigned_abs())
                .min(self.rows.len() - 1)
        };
        self.active = next;
        self.user_moved_cursor = true;
        self.scroll.scroll_to_item(next, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn confirm_row(
        &mut self,
        row_index: usize,
        close_dialog: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.confirmed {
            return false;
        }
        let Some(row) = self.rows.get(row_index) else {
            return false;
        };
        self.confirmed = true;
        let dest = self.candidates[row.dir_index].abs_path.clone();
        self.cancel.store(true, Ordering::Relaxed);
        if close_dialog {
            window.close_dialog(cx);
        }
        (self.on_choose)(dest, window, cx);
        true
    }

    fn confirm_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _confirmed = self.confirm_row(self.active, true, window, cx);
    }

    fn confirm_for_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.confirm_row(self.active, false, window, cx)
    }

    fn status_summary(&self, query: &str) -> (String, String) {
        let left = if self.analyzing {
            "Analyzing…".to_owned()
        } else if query.trim().is_empty() && !self.suggestions.is_empty() {
            format!("{} suggested", grouped(self.suggestions.len()))
        } else {
            let count = self.rows.len();
            format!(
                "{} {}",
                grouped(count),
                if count == 1 { "folder" } else { "folders" }
            )
        };
        let right = if self.sources.len() > 1 {
            format!("{} items", grouped(self.sources.len()))
        } else {
            self.sources
                .first()
                .and_then(|p| p.parent())
                .map_or_default(|p| format!("from {}", display_name(p)))
        };
        (left, right)
    }

    fn render_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        if self.rows.is_empty() {
            let empty_text = if self.candidates.is_empty() {
                "No other open folders"
            } else {
                "No matching folders"
            };
            return v_flex()
                .id("move-destinations-empty")
                .test_support()
                .size_full()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(empty_text)
                .into_any_element();
        }

        let count = self.rows.len();
        let scroll = self.scroll.clone();
        div()
            .id("move-destinations-listbox")
            .test_support()
            .role(Role::ListBox)
            .aria_label("Destination folders")
            .track_focus(&self.list_focus)
            .relative()
            .size_full()
            .min_h_0()
            .child(
                uniform_list(
                    "move-destinations-list",
                    count,
                    cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                        range.map(|ix| this.render_row(ix, cx)).collect::<Vec<_>>()
                    }),
                )
                .size_full()
                .track_scroll(&scroll)
                .pr_2(),
            )
            .vertical_scrollbar(&scroll)
            .into_any_element()
    }

    fn render_row(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let row = &self.rows[ix];
        let cand = &self.candidates[row.dir_index];
        let selected = ix == self.active;
        let (icon, icon_color, badge, tip) = row_presentation(&row.kind, cand, cx);

        let aria: SharedString = if cand.parent_display.is_empty() {
            cand.name.clone().into()
        } else {
            format!("{} · {}", cand.name, cand.parent_display).into()
        };
        let active_bg = theme.accent;
        let active_border = theme.primary.opacity(0.45);
        let hover_bg = theme.secondary;

        h_flex()
            .id(("move-dest", ix))
            .test_support()
            .role(Role::ListBoxOption)
            .aria_label(aria)
            .aria_selected(selected)
            .aria_position_in_set(ix + 1)
            .aria_size_of_set(self.rows.len())
            .when(selected, StatefulInteractiveElement::aria_active_descendant)
            .w_full()
            .h(px(48.))
            .px_2p5()
            .gap_2p5()
            .items_center()
            .rounded(theme.radius)
            .cursor_pointer()
            .border_1()
            .when(selected, |el| el.bg(active_bg).border_color(active_border))
            .when(!selected, |el| {
                el.border_color(theme.transparent)
                    .hover(move |s| s.bg(hover_bg))
            })
            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
            .on_click(cx.listener(move |this, _, window, cx| {
                let _confirmed = this.confirm_row(ix, true, window, cx);
            }))
            .child(Icon::new(icon).small().text_color(icon_color))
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
                            .child(cand.name.clone()),
                    )
                    .when(!cand.parent_display.is_empty(), |col| {
                        col.child(
                            div()
                                .truncate()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(cand.parent_display.clone()),
                        )
                    }),
            )
            .children(badge)
            .into_any_element()
    }
}

struct MoveDialogFooter {
    body: Entity<MoveDialogView>,
    _observe: Subscription,
}

impl MoveDialogFooter {
    fn new(body: Entity<MoveDialogView>, cx: &mut Context<Self>) -> Self {
        let observe = cx.observe(&body, |_, _, cx| cx.notify());
        Self {
            body,
            _observe: observe,
        }
    }
}

impl Render for MoveDialogFooter {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (can_confirm, on_browse, cancel_on_browse, cancel_on_close) = {
            let body = self.body.read(cx);
            (
                !body.rows.is_empty(),
                Rc::clone(&body.on_browse),
                Arc::clone(&body.cancel),
                Arc::clone(&body.cancel),
            )
        };
        let confirm_body = self.body.clone();
        h_flex()
            .w_full()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                Button::new("move-choose-folder")
                    .small()
                    .ghost()
                    .icon(Icons::FolderOpen)
                    .label("Choose Folder…")
                    .on_click(move |_, window, cx| {
                        cancel_on_browse.store(true, Ordering::Relaxed);
                        window.close_dialog(cx);
                        (on_browse)(window, cx);
                    }),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("move-cancel")
                            .small()
                            .outline()
                            .label("Cancel")
                            .on_click(move |_, window, cx| {
                                cancel_on_close.store(true, Ordering::Relaxed);
                                window.close_dialog(cx);
                            }),
                    )
                    .child(
                        Button::new("move-confirm")
                            .small()
                            .primary()
                            .label("Move")
                            .disabled(!can_confirm)
                            .on_click(move |_, window, cx| {
                                confirm_body.update(cx, |this, cx| this.confirm_active(window, cx));
                            }),
                    ),
            )
    }
}

fn row_presentation(
    kind: &MoveRowKind,
    cand: &CandidateDir,
    cx: &App,
) -> (Icons, gpui_kit::Hsla, Option<AnyElement>, String) {
    let theme = cx.theme();
    match kind {
        MoveRowKind::Suggested {
            percent,
            indexed_files,
            exemplar,
        } => {
            let badge = div()
                .flex_shrink_0()
                .px_2()
                .py(px(1.))
                .rounded_full()
                .bg(theme.primary.opacity(0.14))
                .border_1()
                .border_color(theme.primary.opacity(0.35))
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .font_features(TABULAR_FIGURES.clone())
                .text_color(theme.primary)
                .child(format!("{percent}% match"))
                .into_any_element();
            let tip = match exemplar {
                Some(ex) => format!("{} indexed · similar to {ex}", grouped(*indexed_files)),
                None => format!("{} indexed", grouped(*indexed_files)),
            };
            (Icons::Sparkles, theme.primary, Some(badge), tip)
        }
        MoveRowKind::Recent => {
            let badge = div()
                .flex_shrink_0()
                .px_2()
                .py(px(1.))
                .rounded_full()
                .bg(theme.secondary)
                .border_1()
                .border_color(theme.border)
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("Recent")
                .into_any_element();
            (
                Icons::Clock,
                theme.muted_foreground,
                Some(badge),
                cand.abs_path.display().to_string(),
            )
        }
        MoveRowKind::Folder => {
            let badge = (cand.direct_files > 0).then(|| {
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .font_features(TABULAR_FIGURES.clone())
                    .text_color(theme.muted_foreground)
                    .child(format!(
                        "{} {}",
                        grouped(cand.direct_files),
                        if cand.direct_files == 1 {
                            "file"
                        } else {
                            "files"
                        }
                    ))
                    .into_any_element()
            });
            (
                Icons::Folder,
                theme.info,
                badge,
                cand.abs_path.display().to_string(),
            )
        }
    }
}

impl Render for MoveDialogView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body_height = (window.viewport_size().height - px(200.)).clamp(px(290.), px(385.));
        let muted_fg = cx.theme().muted_foreground;
        let query = self.input.read(cx).value().to_string();
        let (left_status, right_status) = self.status_summary(&query);
        let input_aria: SharedString = self
            .rows
            .get(self.active)
            .map(|row| &self.candidates[row.dir_index])
            .map_or_else(
                || "Filter folders".into(),
                |cand| {
                    if cand.parent_display.is_empty() {
                        format!("Filter folders · {}", cand.name).into()
                    } else {
                        format!("Filter folders · {} · {}", cand.name, cand.parent_display).into()
                    }
                },
            );
        let list = self.render_list(cx);

        v_flex()
            .id("move-to-dialog")
            .test_support()
            .w_full()
            .h(body_height)
            .gap_2()
            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
                this.move_cursor(1, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
                this.move_cursor(-1, cx);
                cx.stop_propagation();
            }))
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                match event.keystroke.key.as_str() {
                    "down" => {
                        this.move_cursor(1, cx);
                        cx.stop_propagation();
                    }
                    "up" => {
                        this.move_cursor(-1, cx);
                        cx.stop_propagation();
                    }
                    "enter" if this.list_focus.is_focused(window) => {
                        this.confirm_active(window, cx);
                        cx.stop_propagation();
                    }
                    _ => {}
                }
            }))
            .child(
                Input::new(&self.input)
                    .id("move-filter-input")
                    .role(Role::ComboBox)
                    .aria_label(input_aria)
                    .small()
                    .cleanable(true),
            )
            .child(
                h_flex()
                    .w_full()
                    .h_5()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .id("move-status-summary")
                            .test_support()
                            .role(Role::Status)
                            .aria_label(left_status.clone())
                            .text_xs()
                            .font_features(TABULAR_FIGURES.clone())
                            .text_color(muted_fg)
                            .child(left_status),
                    )
                    .when(!right_status.is_empty(), |row| {
                        row.child(
                            div()
                                .truncate()
                                .text_xs()
                                .font_features(TABULAR_FIGURES.clone())
                                .text_color(muted_fg)
                                .child(right_status),
                        )
                    }),
            )
            .child(div().flex_1().min_h_0().w_full().child(list))
    }
}

impl AppView {
    pub(super) fn open_move_dialog(
        &self,
        sources: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let state = self.state.read(cx);
        let sources: Vec<PathBuf> = sources
            .into_iter()
            .filter(|path| path.is_absolute() && !state.is_top_level_path(path))
            .collect();
        if sources.is_empty() {
            return;
        }
        let candidates = state
            .explorer()
            .map_or_default(|ex| collect_candidate_dirs(ex.tree(), &sources));
        let recent = state.recent_move_destinations().to_vec();
        let roots = state.open_folder_roots();
        let panel = self.explorer.read(cx);
        let store = panel.search_store();
        let settings = panel.search_settings();
        let model_ready = panel.has_installed_model();

        let title: SharedString = if sources.len() == 1 {
            format!("Move '{}'", display_name(&sources[0])).into()
        } else {
            format!("Move {} Items", grouped(sources.len())).into()
        };

        let view_choose = cx.weak_entity();
        let sources_choose = sources.clone();
        let on_choose: ChooseDestFn = Rc::new(move |dest_dir, window, cx| {
            let _alive = view_choose.update(cx, |this, cx| {
                this.start_transfer(sources_choose.clone(), dest_dir, true, None, window, cx);
            });
        });

        let view_browse = cx.weak_entity();
        let sources_browse = sources.clone();
        let on_browse: BrowseDestFn = Rc::new(move |window, cx| {
            let _alive = view_browse.update(cx, |_, cx| {
                Self::prompt_move_destination(sources_browse.clone(), window, cx);
            });
        });

        let body = cx.new(|cx| {
            MoveDialogView::new(
                MoveDialogInit {
                    sources,
                    candidates,
                    recent,
                    roots,
                    store,
                    settings,
                    model_ready,
                    on_choose,
                    on_browse,
                },
                window,
                cx,
            )
        });

        let body_focus = body.clone();
        let footer = cx.new(|cx| MoveDialogFooter::new(body.clone(), cx));
        window.open_dialog(cx, move |dialog, _, _| {
            let body = body.clone();
            let confirm_body = body.clone();
            let footer = footer.clone();
            dialog
                .title(title.clone())
                .width(px(540.))
                .centered()
                .entrance(DialogEntrance::None)
                .on_ok(move |_, window, cx| {
                    confirm_body.update(cx, |this, cx| this.confirm_for_dialog(window, cx))
                })
                .content(move |content, _, _| {
                    content
                        .min_h_0()
                        .overflow_hidden()
                        .gap_0()
                        .child(body.clone())
                })
                .footer(DialogFooter::new().w_full().child(footer))
        });
        body_focus.update(cx, |this, cx| this.focus_input(window, cx));
    }

    fn prompt_move_destination(sources: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        let picker = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Move".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picker.await else {
                return;
            };
            let Some(dest_dir) = paths.into_iter().next() else {
                return;
            };
            let _alive = this.update_in(cx, |this, window, cx| {
                this.start_transfer(sources, dest_dir, true, None, window, cx);
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::TestAppContext;

    #[gpui_kit::test]
    fn rebuild_rows_preserves_user_selected_destination_when_suggestions_arrive(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let candidates = vec![
            CandidateDir {
                abs_path: PathBuf::from("/lib/Alpha"),
                name: "Alpha".into(),
                parent_display: "lib".into(),
                search_text: "alpha lib".into(),
                direct_files: 2,
            },
            CandidateDir {
                abs_path: PathBuf::from("/lib/Beta"),
                name: "Beta".into(),
                parent_display: "lib".into(),
                search_text: "beta lib".into(),
                direct_files: 4,
            },
            CandidateDir {
                abs_path: PathBuf::from("/lib/Portraits"),
                name: "Portraits".into(),
                parent_display: "lib".into(),
                search_text: "portraits lib".into(),
                direct_files: 6,
            },
        ];
        let window = cx.add_window(|window, cx| {
            MoveDialogView::new(
                MoveDialogInit {
                    sources: vec![PathBuf::from("/lib/inbox.png")],
                    candidates,
                    recent: Vec::new(),
                    roots: Vec::new(),
                    store: None,
                    settings: SearchSettings::default(),
                    model_ready: false,
                    on_choose: Rc::new(|_, _, _| {}),
                    on_browse: Rc::new(|_, _| {}),
                },
                window,
                cx,
            )
        });
        cx.update_window(window.into(), |view, _, cx| {
            let dialog = view.downcast::<MoveDialogView>().unwrap();
            dialog.update(cx, |this, cx| {
                assert_eq!(this.rows[this.active].dir_index, 0);
                this.move_cursor(1, cx);
                assert_eq!(this.rows[this.active].dir_index, 1);

                this.apply_outcome(
                    FilerOutcome {
                        suggestions: vec![DestinationSuggestion {
                            dir_index: 2,
                            score: 0.95,
                            display_percent: 95,
                            indexed_files: 6,
                            top_exemplar: Some("p1.png".into()),
                        }],
                        analyzed_sources: 1,
                        missing_sources: Vec::new(),
                    },
                    cx,
                );
                assert_eq!(this.rows[0].dir_index, 2);
                assert_eq!(this.rows[this.active].dir_index, 1);
            });
        })
        .unwrap();
    }
}
