use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use explorer::{Direction, HeldNode, Kind, KindFilter, NodeId, Sort, SortKey, Tree};
use gpui_kit::assets::IconName as Icons;
use gpui_kit::base::actions::Cancel;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::command::{Command, CommandGroup, CommandItem, CommandState};
use gpui_kit::component::dialog::DialogEntrance;
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, Size, WindowExt as _,
    h_flex,
};
use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, Styled as _, Task, TestSupportExt as _,
    Window, div, prelude::FluentBuilder as _, px,
};
use serde_json::{Value, json};

use super::frecency::FrecencyState;
use super::keymap::KeymapState;
use super::matcher::{SearchQuery, fuzzy_match, rank_commands};
use super::registry::{CommandCategory, CommandRegistry, CommandSpec};
use crate::state::AppState;
use crate::theme::TABULAR_FIGURES;

const MAX_QUICK_OPEN_FILES: usize = 80;
const SYNC_QUICK_OPEN_LIMIT: usize = 25_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PaletteMode {
    #[default]
    Commands,
    QuickOpen,
    Shortcuts,
}

#[derive(Clone, Debug)]
pub(crate) struct InvocationContextSnapshot {
    pub(crate) origin_focus: Option<FocusHandle>,
    pub(crate) available_actions: HashSet<&'static str>,
    pub(crate) shortcuts_by_action: HashMap<&'static str, String>,
    pub(crate) has_folders: bool,
    pub(crate) has_current: bool,
    pub(crate) selected_count: usize,
    pub(crate) active_folder_layout: Option<crate::FolderLayout>,
}

impl InvocationContextSnapshot {
    pub(crate) fn capture(state: &AppState, window: &Window, cx: &App) -> Self {
        let origin_focus = window.focused(cx);
        let available_actions: HashSet<&'static str> = window
            .available_actions(cx)
            .into_iter()
            .map(|a| a.name())
            .collect();
        let mut shortcuts_by_action = HashMap::new();
        for spec in CommandRegistry::global().all() {
            if let Some(action) = spec.build_gpui_action() {
                let binding = origin_focus
                    .as_ref()
                    .and_then(|fh| window.highest_precedence_binding_for_action_in(&*action, fh))
                    .or_else(|| window.highest_precedence_binding_for_action(&*action));
                if let Some(binding) = binding
                    && !binding.keystrokes().is_empty()
                {
                    let formatted = binding
                        .keystrokes()
                        .iter()
                        .map(|k| {
                            Kbd::format(&gpui_kit::Keystroke {
                                modifiers: *k.modifiers(),
                                key: k.key().into(),
                                key_char: None,
                            })
                        })
                        .collect::<Vec<_>>()
                        .join(" ");
                    shortcuts_by_action.insert(action.name(), formatted);
                }
            }
        }
        let active_folder_layout =
            (state.stage_view() == crate::StageView::Folder).then(|| state.folder_layout());
        Self {
            origin_focus,
            available_actions,
            shortcuts_by_action,
            has_folders: !state.is_empty(),
            has_current: state.current().is_some(),
            selected_count: state.selected_count(),
            active_folder_layout,
        }
    }

    pub(crate) fn is_command_available(&self, spec: &CommandSpec) -> bool {
        if let Some(action_name) = spec.gpui_action_name {
            if !self.available_actions.contains(action_name) {
                return false;
            }
            if matches!(
                spec.id,
                "search.open" | "nav.expand_all" | "nav.collapse_all" | "selection.select_all"
            ) {
                return self.has_folders;
            }
            if spec.id == "selection.deselect_all" {
                return self.selected_count > 0;
            }
            if spec.id == "selection.compare_selected" {
                return self.selected_count >= 2;
            }
            if spec.id == "view.start_presenting" {
                return self.has_current;
            }
            return true;
        }
        match spec.id {
            "view.set_folder_layout" | "filter.set_query" | "filter.set_kind" | "sort.set" => {
                self.has_folders
            }
            "atlas.set_compass_axes" | "atlas.clear_compass" => {
                self.active_folder_layout == Some(crate::FolderLayout::Atlas)
            }
            "storage.switch_tab" | "storage.set_chart_type" => {
                self.active_folder_layout == Some(crate::FolderLayout::Storage)
            }
            "search.find_similar" => self.has_current,
            _ => true,
        }
    }
}

#[derive(Clone, Debug)]
struct SubChoice {
    label: String,
    detail: Option<String>,
    params: Value,
}

#[derive(Clone, Debug)]
struct SubPrompt {
    command_id: &'static str,
    title: &'static str,
    placeholder: &'static str,
    choices: Vec<SubChoice>,
    free_text_key: Option<&'static str>,
}

#[derive(Clone, Debug)]
enum PaletteEntry {
    Command {
        spec_ix: usize,
        available: bool,
        has_sub_prompt: bool,
        title_indices: Vec<usize>,
    },
    QuickFile {
        node: HeldNode,
        name: String,
        parent: String,
        is_dir: bool,
        title_indices: Vec<usize>,
    },
    QuickSmartView {
        id: String,
        name: String,
        detail: String,
    },
    QuickConcept {
        id: String,
        name: String,
        detail: String,
    },
    SubChoice(SubChoice),
    SubFreeText {
        command_id: &'static str,
        key: &'static str,
        text: String,
    },
}

type ExecuteFn = Rc<dyn Fn(&'static str, Value, &mut Window, &mut App)>;

struct CommandPaletteView {
    state: Entity<AppState>,
    command_state: Entity<CommandState>,
    mode: PaletteMode,
    snapshot: InvocationContextSnapshot,
    sub_prompt: Option<SubPrompt>,
    entries: Vec<PaletteEntry>,
    execute: ExecuteFn,
    needs_focus: bool,
    quick_open_gen: u64,
    quick_open_cancel: Option<Arc<AtomicBool>>,
    quick_open_task: Option<Task<()>>,
}

impl Drop for CommandPaletteView {
    fn drop(&mut self) {
        if let Some(cancel) = self.quick_open_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

struct PaletteLaunch {
    mode: PaletteMode,
    initial_query: Option<String>,
}

impl CommandPaletteView {
    fn new(
        state: Entity<AppState>,
        launch: PaletteLaunch,
        snapshot: InvocationContextSnapshot,
        execute: ExecuteFn,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let command_state = cx.new(|cx| CommandState::new(window, cx));
        if let Some(q) = launch.initial_query
            && !q.is_empty()
        {
            command_state.update(cx, |cs, cx| cs.set_query(q, window, cx));
        }
        let mut view = Self {
            state,
            command_state,
            mode: launch.mode,
            snapshot,
            sub_prompt: None,
            entries: Vec::new(),
            execute,
            needs_focus: true,
            quick_open_gen: 0,
            quick_open_cancel: None,
            quick_open_task: None,
        };
        view.rebuild_entries(cx);
        view
    }

    fn cancel_quick_open(&mut self) {
        self.quick_open_gen = self.quick_open_gen.wrapping_add(1);
        if let Some(cancel) = self.quick_open_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.quick_open_task = None;
    }

    fn effective_mode_and_query<'a>(&self, raw: &'a str) -> (PaletteMode, &'a str) {
        if self.sub_prompt.is_some() {
            return (self.mode, raw.trim());
        }
        if let Some(rest) = raw.strip_prefix('>') {
            return (PaletteMode::Commands, rest.trim());
        }
        if let Some(rest) = raw.strip_prefix('?') {
            return (PaletteMode::Shortcuts, rest.trim());
        }
        (self.mode, raw.trim())
    }

    fn rebuild_entries(&mut self, cx: &mut Context<Self>) {
        self.cancel_quick_open();
        let raw_query = self.command_state.read(cx).query(cx);
        let (mode, query) = self.effective_mode_and_query(&raw_query);

        if let Some(sub) = &self.sub_prompt {
            let mut scored: Vec<(i64, usize, SubChoice)> = Vec::new();
            for (ix, choice) in sub.choices.iter().enumerate() {
                if query.is_empty() {
                    scored.push((0, ix, choice.clone()));
                } else if let Some(hit) = fuzzy_match(query, &choice.label) {
                    scored.push((hit.score.saturating_mul(2) + 50, ix, choice.clone()));
                } else if let Some(hit) =
                    choice.detail.as_deref().and_then(|d| fuzzy_match(query, d))
                {
                    scored.push((hit.score, ix, choice.clone()));
                }
            }
            scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            let mut out: Vec<PaletteEntry> = scored
                .into_iter()
                .map(|(_, _, choice)| PaletteEntry::SubChoice(choice))
                .collect();
            if let Some(key) = sub.free_text_key
                && !query.is_empty()
            {
                out.push(PaletteEntry::SubFreeText {
                    command_id: sub.command_id,
                    key,
                    text: query.to_owned(),
                });
            }
            self.entries = out;
            return;
        }

        match mode {
            PaletteMode::Commands => self.rebuild_commands(query, cx),
            PaletteMode::Shortcuts => self.rebuild_shortcuts(query, cx),
            PaletteMode::QuickOpen => self.rebuild_quick_open(query, cx),
        }
    }

    fn rebuild_commands(&mut self, query: &str, cx: &App) {
        let reg = CommandRegistry::global();
        let frecency = if cx.has_global::<FrecencyState>() {
            cx.global::<FrecencyState>().scores()
        } else {
            HashMap::new()
        };
        let ranked = rank_commands(
            reg.all(),
            &SearchQuery {
                text: query,
                include_hidden_internal: !query.is_empty(),
                limit: 80,
                ..SearchQuery::default()
            },
            &frecency,
            |spec| self.snapshot.is_command_available(spec),
        );
        self.entries = ranked
            .into_iter()
            .map(|hit| {
                let spec = &reg.all()[hit.command_index];
                PaletteEntry::Command {
                    spec_ix: hit.command_index,
                    available: self.snapshot.is_command_available(spec),
                    has_sub_prompt: supports_sub_prompt(spec.id),
                    title_indices: hit.title_indices,
                }
            })
            .collect();
    }

    fn rebuild_shortcuts(&mut self, query: &str, cx: &App) {
        let reg = CommandRegistry::global();
        let effective = if cx.has_global::<KeymapState>() {
            cx.global::<KeymapState>().effective_shortcuts()
        } else {
            Vec::new()
        };
        let mut out = Vec::new();
        for row in effective {
            let Some(display) = row.display_keys.as_deref() else {
                continue;
            };
            let matches = query.is_empty()
                || fuzzy_match(query, display).is_some()
                || row
                    .keys
                    .as_deref()
                    .is_some_and(|k| fuzzy_match(query, k).is_some())
                || fuzzy_match(query, &row.title).is_some();
            if !matches {
                continue;
            }
            if let Some(spec_ix) = reg.all().iter().position(|s| s.id == row.command_id) {
                let spec = &reg.all()[spec_ix];
                out.push(PaletteEntry::Command {
                    spec_ix,
                    available: self.snapshot.is_command_available(spec),
                    has_sub_prompt: false,
                    title_indices: Vec::new(),
                });
            }
        }
        self.entries = out;
    }

    fn rebuild_quick_open(&mut self, query: &str, cx: &mut Context<Self>) {
        let model = self.state.read(cx);
        let mut out = Vec::new();
        let trimmed = query.trim();
        let only_smart = trimmed.starts_with('@');
        let only_concepts = trimmed.starts_with('#');
        let needle = trimmed
            .strip_prefix('@')
            .or_else(|| trimmed.strip_prefix('#'))
            .unwrap_or(trimmed)
            .trim();

        if !only_concepts {
            for sv in model.smart_views() {
                if needle.is_empty()
                    || fuzzy_match(needle, &sv.name).is_some()
                    || fuzzy_match(needle, &sv.query).is_some()
                {
                    out.push(PaletteEntry::QuickSmartView {
                        id: sv.id.clone(),
                        name: sv.name.clone(),
                        detail: format!("Smart View · {}", sv.query),
                    });
                }
            }
        }
        if !only_smart {
            for concept in model.concepts() {
                if needle.is_empty() || fuzzy_match(needle, &concept.name).is_some() {
                    out.push(PaletteEntry::QuickConcept {
                        id: concept.id.clone(),
                        name: concept.name.clone(),
                        detail: format!("Concept · {} examples", concept.positives.len()),
                    });
                }
            }
        }
        let shared_tree = (!only_smart && !only_concepts)
            .then(|| model.explorer().map(|e| Arc::clone(e.tree())))
            .flatten();
        if let Some(tree) = shared_tree {
            if needle.is_empty() || tree.node_count() <= SYNC_QUICK_OPEN_LIMIT {
                let stop = AtomicBool::new(false);
                if let Some(files) = search_tree_quick_open(&tree, needle, &stop) {
                    out.extend(files);
                }
                self.entries = out;
                return;
            }
            let prefix_entries = out.clone();
            self.entries = out;
            let cancel = Arc::new(AtomicBool::new(false));
            self.quick_open_cancel = Some(Arc::clone(&cancel));
            let gen_id = self.quick_open_gen;
            let needle_owned = needle.to_owned();
            self.quick_open_task = Some(cx.spawn(async move |this, cx| {
                let found = cx
                    .background_spawn(async move {
                        search_tree_quick_open(&tree, &needle_owned, &cancel)
                    })
                    .await;
                if let Some(files) = found {
                    let _alive = this.update(cx, |this, cx| {
                        if this.quick_open_gen == gen_id {
                            let mut combined = prefix_entries;
                            combined.extend(files);
                            this.entries = combined;
                            this.quick_open_task = None;
                            this.quick_open_cancel = None;
                            cx.notify();
                        }
                    });
                }
            }));
            return;
        }
        self.entries = out;
    }

    fn set_mode(&mut self, mode: PaletteMode, window: &mut Window, cx: &mut Context<Self>) {
        self.mode = mode;
        self.sub_prompt = None;
        self.needs_focus = true;
        self.command_state
            .update(cx, |cs, cx| cs.set_query("", window, cx));
        self.rebuild_entries(cx);
        cx.notify();
    }

    fn open_sub_prompt(
        &mut self,
        command_id: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prompt = build_sub_prompt(command_id, self.state.read(cx));
        self.sub_prompt = Some(prompt);
        self.needs_focus = true;
        self.command_state
            .update(cx, |cs, cx| cs.set_query("", window, cx));
        self.rebuild_entries(cx);
        cx.notify();
    }

    fn confirm_entry(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.entries.get(row).cloned() else {
            return;
        };
        let origin_focus = self.snapshot.origin_focus.clone();
        match entry {
            PaletteEntry::Command {
                spec_ix,
                available,
                has_sub_prompt,
                ..
            } => {
                if !available {
                    return;
                }
                let spec = &CommandRegistry::global().all()[spec_ix];
                if has_sub_prompt {
                    self.open_sub_prompt(spec.id, window, cx);
                    return;
                }
                FrecencyState::record_global(spec.id, cx);
                window.close_dialog(cx);
                if let Some(focus) = origin_focus {
                    window.focus(&focus, cx);
                }
                if let Some(action) = spec.build_gpui_action() {
                    window.dispatch_action(action, cx);
                } else if spec.id == "search.find_similar" {
                    let staged = self
                        .state
                        .read(cx)
                        .current_node()
                        .map(|(e, id)| e.tree().abs_path(id));
                    if let Some(path) = staged {
                        (self.execute)(
                            spec.id,
                            json!({
                                "positive_paths": [path],
                                "open_in_stage": true,
                            }),
                            window,
                            cx,
                        );
                    }
                } else {
                    (self.execute)(spec.id, json!({}), window, cx);
                }
            }
            PaletteEntry::QuickFile { node, .. } => {
                window.close_dialog(cx);
                let state = self.state.clone();
                state.update(cx, |s, cx| s.navigate(node, cx));
                if let Some(focus) = origin_focus {
                    window.focus(&focus, cx);
                }
            }
            PaletteEntry::QuickSmartView { id, .. } => {
                window.close_dialog(cx);
                (self.execute)(
                    "search.open_smart_view",
                    json!({ "id_or_name": id }),
                    window,
                    cx,
                );
            }
            PaletteEntry::QuickConcept { id, .. } => {
                window.close_dialog(cx);
                (self.execute)(
                    "search.open_concept",
                    json!({ "id_or_name": id }),
                    window,
                    cx,
                );
            }
            PaletteEntry::SubChoice(choice) => {
                let Some(sub) = self.sub_prompt.take() else {
                    return;
                };
                FrecencyState::record_global(sub.command_id, cx);
                window.close_dialog(cx);
                if let Some(focus) = origin_focus {
                    window.focus(&focus, cx);
                }
                (self.execute)(sub.command_id, choice.params, window, cx);
            }
            PaletteEntry::SubFreeText {
                command_id,
                key,
                text,
            } => {
                self.sub_prompt = None;
                FrecencyState::record_global(command_id, cx);
                window.close_dialog(cx);
                if let Some(focus) = origin_focus {
                    window.focus(&focus, cx);
                }
                (self.execute)(command_id, json!({ key: text }), window, cx);
            }
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "maps palette entries across commands, Quick Open targets, and sub-prompts into CommandItem rows"
    )]
    fn build_items(&self) -> Vec<CommandItem> {
        let reg = CommandRegistry::global();
        self.entries
            .iter()
            .enumerate()
            .map(|(ix, entry)| match entry {
                PaletteEntry::Command {
                    spec_ix,
                    available,
                    has_sub_prompt,
                    title_indices,
                } => {
                    let spec = &reg.all()[*spec_ix];
                    let shortcut = spec
                        .gpui_action_name
                        .and_then(|name| self.snapshot.shortcuts_by_action.get(name))
                        .cloned();
                    let title = spec.title.to_owned();
                    let cat = spec.category.label().to_owned();
                    let icon = category_icon(spec.category);
                    let avail = *available;
                    let sub = *has_sub_prompt;
                    let indices = title_indices.clone();
                    CommandItem::new()
                        .label(spec.title)
                        .disabled(!avail)
                        .child(move |_, cx| {
                            let theme = cx.theme();
                            let fg = if avail {
                                theme.foreground
                            } else {
                                theme.muted_foreground
                            };
                            h_flex()
                                .id(("palette-item", ix))
                                .test_support()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .min_w_0()
                                        .flex_1()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            Icon::new(icon)
                                                .small()
                                                .text_color(theme.muted_foreground),
                                        )
                                        .child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_sm()
                                                .text_color(fg)
                                                .child(render_highlighted_title(
                                                    &title,
                                                    &indices,
                                                    theme.primary,
                                                )),
                                        )
                                        .when(sub, |row| {
                                            row.child(
                                                Icon::new(Icons::ChevronRight)
                                                    .xsmall()
                                                    .text_color(theme.muted_foreground),
                                            )
                                        }),
                                )
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .flex_shrink_0()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(cat.clone()),
                                        )
                                        .when_some(shortcut.clone(), |row, k| {
                                            row.child(Kbd::label(k).outline())
                                        }),
                                )
                        })
                }
                PaletteEntry::QuickFile {
                    name,
                    parent,
                    is_dir,
                    title_indices,
                    ..
                } => {
                    let name = name.clone();
                    let parent = parent.clone();
                    let icon = if *is_dir { Icons::Folder } else { Icons::File };
                    let indices = title_indices.clone();
                    CommandItem::new().label(name.clone()).child(move |_, cx| {
                        let theme = cx.theme();
                        h_flex()
                            .id(("palette-file", ix))
                            .test_support()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                h_flex()
                                    .min_w_0()
                                    .flex_1()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Icon::new(icon).small().text_color(theme.muted_foreground),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_sm()
                                            .text_color(theme.foreground)
                                            .child(render_highlighted_title(
                                                &name,
                                                &indices,
                                                theme.primary,
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .max_w(px(220.))
                                    .truncate()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(parent.clone()),
                            )
                    })
                }
                PaletteEntry::QuickSmartView { name, detail, .. } => {
                    let name = name.clone();
                    let detail = detail.clone();
                    CommandItem::new().label(name.clone()).child(move |_, cx| {
                        let theme = cx.theme();
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                h_flex()
                                    .min_w_0()
                                    .items_center()
                                    .gap_2()
                                    .child(Icon::new(Icons::Pin).small().text_color(theme.primary))
                                    .child(div().truncate().text_sm().child(name.clone())),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(detail.clone()),
                            )
                    })
                }
                PaletteEntry::QuickConcept { name, detail, .. } => {
                    let name = name.clone();
                    let detail = detail.clone();
                    CommandItem::new().label(name.clone()).child(move |_, cx| {
                        let theme = cx.theme();
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                h_flex()
                                    .min_w_0()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Icon::new(Icons::BrainCircuit)
                                            .small()
                                            .text_color(theme.primary),
                                    )
                                    .child(div().truncate().text_sm().child(name.clone())),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(detail.clone()),
                            )
                    })
                }
                PaletteEntry::SubChoice(choice) => {
                    let label = choice.label.clone();
                    let detail = choice.detail.clone();
                    CommandItem::new().label(label.clone()).child(move |_, cx| {
                        let theme = cx.theme();
                        h_flex()
                            .id(("palette-sub", ix))
                            .test_support()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.foreground)
                                    .child(label.clone()),
                            )
                            .when_some(detail.clone(), |row, d| {
                                row.child(
                                    div().text_xs().text_color(theme.muted_foreground).child(d),
                                )
                            })
                    })
                }
                PaletteEntry::SubFreeText { text, .. } => {
                    let label = format!("Apply \"{text}\"");
                    CommandItem::new().label(label.clone()).child(move |_, cx| {
                        let theme = cx.theme();
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(Icons::Check).small().text_color(theme.primary))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.foreground)
                                    .child(label.clone()),
                            )
                    })
                }
            })
            .collect()
    }
}

impl Render for CommandPaletteView {
    #[expect(
        clippy::too_many_lines,
        reason = "renders palette mode tabs, search input, grouped results, and footer hints"
    )]
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.needs_focus {
            self.needs_focus = false;
            let cs = self.command_state.clone();
            window.defer(cx, move |window, cx| {
                cs.update(cx, |cs, cx| cs.focus(window, cx));
            });
        }
        let placeholder: SharedString = match &self.sub_prompt {
            Some(sub) => sub.placeholder.into(),
            None => match self.mode {
                PaletteMode::Commands => "Type a command…".into(),
                PaletteMode::QuickOpen => "Jump to file, @Smart View, or #Concept…".into(),
                PaletteMode::Shortcuts => "Filter commands by shortcut…".into(),
            },
        };
        let items = self.build_items();
        let item_count = items.len();
        let active_mode = self.mode;
        let sub_title = self.sub_prompt.as_ref().map(|s| s.title);
        let view_for_query = cx.weak_entity();
        let view_for_confirm = cx.weak_entity();
        let view_for_header = cx.weak_entity();

        div()
            .id("command-palette")
            .test_support()
            .w_full()
            .on_action(cx.listener(|this, _: &Cancel, window, cx| {
                if this.sub_prompt.take().is_some() {
                    this.needs_focus = true;
                    this.command_state
                        .update(cx, |cs, cx| cs.set_query("", window, cx));
                    this.rebuild_entries(cx);
                    cx.notify();
                } else {
                    if let Some(focus) = this.snapshot.origin_focus.clone() {
                        window.focus(&focus, cx);
                    }
                    cx.propagate();
                }
            }))
            .child(
                Command::new(&self.command_state)
                    .bordered(false)
                    .filterable(false)
                    .with_size(Size::Large)
                    .max_h(px(360.))
                    .placeholder(placeholder)
                    .aria_label("Command Palette")
                    .header(move |_, _, cx| {
                        let theme = cx.theme();
                        let v_cmd = view_for_header.clone();
                        let v_files = view_for_header.clone();
                        let v_keys = view_for_header.clone();
                        let v_back = view_for_header.clone();
                        h_flex()
                            .w_full()
                            .px_3()
                            .py_1p5()
                            .border_b_1()
                            .border_color(theme.border)
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(if let Some(title) = sub_title {
                                h_flex()
                                    .id("palette-sub-prompt")
                                    .test_support()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        Button::new("palette-sub-back")
                                            .xsmall()
                                            .ghost()
                                            .icon(Icons::ChevronLeft)
                                            .tooltip("Back")
                                            .accessibility_label("Back")
                                            .on_click(move |_, window, cx| {
                                                let _alive = v_back.update(cx, |this, cx| {
                                                    this.sub_prompt = None;
                                                    this.needs_focus = true;
                                                    this.command_state.update(cx, |cs, cx| {
                                                        cs.set_query("", window, cx);
                                                    });
                                                    this.rebuild_entries(cx);
                                                    cx.notify();
                                                });
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.foreground)
                                            .child(title),
                                    )
                                    .into_any_element()
                            } else {
                                h_flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        Button::new("palette-mode-commands")
                                            .xsmall()
                                            .ghost()
                                            .selected(active_mode == PaletteMode::Commands)
                                            .label("Commands")
                                            .on_click(move |_, window, cx| {
                                                let _alive = v_cmd.update(cx, |this, cx| {
                                                    this.set_mode(
                                                        PaletteMode::Commands,
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            }),
                                    )
                                    .child(
                                        Button::new("palette-mode-files")
                                            .xsmall()
                                            .ghost()
                                            .selected(active_mode == PaletteMode::QuickOpen)
                                            .label("Quick Open")
                                            .on_click(move |_, window, cx| {
                                                let _alive = v_files.update(cx, |this, cx| {
                                                    this.set_mode(
                                                        PaletteMode::QuickOpen,
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            }),
                                    )
                                    .child(
                                        Button::new("palette-mode-shortcuts")
                                            .xsmall()
                                            .ghost()
                                            .selected(active_mode == PaletteMode::Shortcuts)
                                            .label("Shortcuts")
                                            .on_click(move |_, window, cx| {
                                                let _alive = v_keys.update(cx, |this, cx| {
                                                    this.set_mode(
                                                        PaletteMode::Shortcuts,
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            }),
                                    )
                                    .into_any_element()
                            })
                            .child(
                                div()
                                    .text_xs()
                                    .font_features(TABULAR_FIGURES.clone())
                                    .text_color(theme.muted_foreground)
                                    .child(format!("{item_count}")),
                            )
                    })
                    .group(CommandGroup::new().items(items))
                    .on_query(move |_, _, cx| {
                        let _alive = view_for_query.update(cx, |this, cx| {
                            this.rebuild_entries(cx);
                            cx.notify();
                        });
                    })
                    .on_confirm(move |index_path, window, cx| {
                        let _alive = view_for_confirm.update(cx, |this, cx| {
                            this.confirm_entry(index_path.row, window, cx);
                        });
                    }),
            )
    }
}

fn render_highlighted_title(
    title: &str,
    indices: &[usize],
    accent: gpui_kit::Hsla,
) -> gpui_kit::AnyElement {
    if indices.is_empty() {
        return title.to_owned().into_any_element();
    }
    let set: HashSet<usize> = indices.iter().copied().collect();
    let mut row = h_flex().min_w_0();
    let mut buf = String::new();
    let mut current_hl = false;
    for (ix, ch) in title.chars().enumerate() {
        let hl = set.contains(&ix);
        if ix == 0 {
            current_hl = hl;
            buf.push(ch);
            continue;
        }
        if hl == current_hl {
            buf.push(ch);
        } else {
            row = push_span(row, std::mem::take(&mut buf), current_hl, accent);
            current_hl = hl;
            buf.push(ch);
        }
    }
    if !buf.is_empty() {
        row = push_span(row, buf, current_hl, accent);
    }
    row.into_any_element()
}

fn push_span(
    row: gpui_kit::Div,
    text: String,
    highlighted: bool,
    accent: gpui_kit::Hsla,
) -> gpui_kit::Div {
    if highlighted {
        row.child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(accent)
                .child(text),
        )
    } else {
        row.child(text)
    }
}

fn category_icon(cat: CommandCategory) -> Icons {
    match cat {
        CommandCategory::Workspace => Icons::Folder,
        CommandCategory::Navigation => Icons::Compass,
        CommandCategory::View => Icons::LayoutGrid,
        CommandCategory::FilterAndSort => Icons::ListFilter,
        CommandCategory::Selection => Icons::Check,
        CommandCategory::Organize => Icons::FolderInput,
        CommandCategory::Search => Icons::Search,
        CommandCategory::Atlas => Icons::Orbit,
        CommandCategory::Storage => Icons::HardDrive,
        CommandCategory::MediaAndDoc => Icons::Play,
        CommandCategory::IndexAndAi => Icons::Database,
        CommandCategory::System => Icons::Sparkles,
    }
}

fn supports_sub_prompt(command_id: &str) -> bool {
    matches!(
        command_id,
        "view.set_folder_layout"
            | "view.set_appearance"
            | "sort.set"
            | "filter.set_kind"
            | "filter.set_query"
            | "view.set_tile_crop"
            | "view.set_tile_size"
            | "storage.switch_tab"
            | "storage.set_chart_type"
            | "search.open_smart_view"
            | "search.open_concept"
    )
}

#[expect(
    clippy::too_many_lines,
    reason = "declarative sub-prompt option tables for parameterized palette commands"
)]
fn build_sub_prompt(command_id: &'static str, state: &AppState) -> SubPrompt {
    match command_id {
        "view.set_folder_layout" => SubPrompt {
            command_id,
            title: "Switch Folder Layout",
            placeholder: "Choose folder layout…",
            free_text_key: None,
            choices: vec![
                SubChoice {
                    label: "Gallery".to_owned(),
                    detail: Some("Thumbnails and previews".to_owned()),
                    params: json!({ "layout": "gallery" }),
                },
                SubChoice {
                    label: "List".to_owned(),
                    detail: Some("Sortable columns".to_owned()),
                    params: json!({ "layout": "list" }),
                },
                SubChoice {
                    label: "Storage".to_owned(),
                    detail: Some("Disk usage and duplicates".to_owned()),
                    params: json!({ "layout": "storage" }),
                },
                SubChoice {
                    label: "Semantic Atlas".to_owned(),
                    detail: Some("2D embedding map & Compass".to_owned()),
                    params: json!({ "layout": "atlas" }),
                },
            ],
        },
        "view.set_appearance" => SubPrompt {
            command_id,
            title: "Switch Appearance Theme",
            placeholder: "Choose appearance…",
            free_text_key: None,
            choices: vec![
                SubChoice {
                    label: "System".to_owned(),
                    detail: Some("Follow OS light/dark".to_owned()),
                    params: json!({ "appearance": "system" }),
                },
                SubChoice {
                    label: "Light".to_owned(),
                    detail: None,
                    params: json!({ "appearance": "light" }),
                },
                SubChoice {
                    label: "Dark".to_owned(),
                    detail: None,
                    params: json!({ "appearance": "dark" }),
                },
            ],
        },
        "sort.set" => SubPrompt {
            command_id,
            title: "Sort Files",
            placeholder: "Choose sort key and order…",
            free_text_key: None,
            choices: vec![
                sort_choice("Name (A → Z)", SortKey::Name, Direction::Ascending),
                sort_choice("Name (Z → A)", SortKey::Name, Direction::Descending),
                sort_choice("Size (Largest First)", SortKey::Size, Direction::Descending),
                sort_choice("Size (Smallest First)", SortKey::Size, Direction::Ascending),
                sort_choice("Type (A → Z)", SortKey::Type, Direction::Ascending),
                sort_choice("Type (Z → A)", SortKey::Type, Direction::Descending),
            ],
        },
        "filter.set_kind" => SubPrompt {
            command_id,
            title: "Filter by File Kind",
            placeholder: "Choose kind filter…",
            free_text_key: None,
            choices: [
                ("All Files", "all", KindFilter::All),
                ("Images", "images", KindFilter::Images),
                ("Audio", "audio", KindFilter::Audio),
                ("Video", "video", KindFilter::Video),
                ("Text", "text", KindFilter::Text),
            ]
            .into_iter()
            .map(|(label, arg, kind)| SubChoice {
                label: label.to_owned(),
                detail: (state.kind() == kind).then(|| "Active".to_owned()),
                params: json!({ "kind": arg }),
            })
            .collect(),
        },
        "filter.set_query" => SubPrompt {
            command_id,
            title: "Set Sidebar Filter Query",
            placeholder: "Type filter terms (-exclude)…",
            free_text_key: Some("query"),
            choices: vec![SubChoice {
                label: "Clear Filter".to_owned(),
                detail: None,
                params: json!({ "query": "" }),
            }],
        },
        "view.set_tile_crop" => SubPrompt {
            command_id,
            title: "Gallery Tile Crop",
            placeholder: "Choose tile crop mode…",
            free_text_key: None,
            choices: vec![
                SubChoice {
                    label: "Fit".to_owned(),
                    detail: Some("Show full uncropped frame".to_owned()),
                    params: json!({ "crop": "fit" }),
                },
                SubChoice {
                    label: "Fill".to_owned(),
                    detail: Some("Fill tile edge-to-edge".to_owned()),
                    params: json!({ "crop": "fill" }),
                },
            ],
        },
        "view.set_tile_size" => SubPrompt {
            command_id,
            title: "Gallery Tile Size",
            placeholder: "Choose tile width…",
            free_text_key: None,
            choices: [
                ("Compact", 140.0),
                ("Default", 180.0),
                ("Comfortable", 240.0),
                ("Large", 300.0),
            ]
            .into_iter()
            .map(|(label, px_val)| SubChoice {
                label: format!("{label} ({px_val:.0} px)"),
                detail: None,
                params: json!({ "pixels": px_val }),
            })
            .collect(),
        },
        "storage.switch_tab" => SubPrompt {
            command_id,
            title: "Storage Tab",
            placeholder: "Choose Storage tab…",
            free_text_key: None,
            choices: [
                ("Charts", "charts"),
                ("Extensions", "extensions"),
                ("Top Files", "top_files"),
                ("Duplicates", "duplicates"),
                ("Compare", "compare"),
            ]
            .into_iter()
            .map(|(label, arg)| SubChoice {
                label: label.to_owned(),
                detail: None,
                params: json!({ "tab": arg }),
            })
            .collect(),
        },
        "storage.set_chart_type" => SubPrompt {
            command_id,
            title: "Storage Chart Type",
            placeholder: "Choose chart type…",
            free_text_key: None,
            choices: [("Treemap", "treemap"), ("Pie", "pie"), ("Bar", "bar")]
                .into_iter()
                .map(|(label, arg)| SubChoice {
                    label: label.to_owned(),
                    detail: None,
                    params: json!({ "chart": arg }),
                })
                .collect(),
        },
        "search.open_smart_view" => SubPrompt {
            command_id,
            title: "Open Smart View",
            placeholder: "Filter pinned Smart Views…",
            free_text_key: None,
            choices: state
                .smart_views()
                .iter()
                .map(|sv| SubChoice {
                    label: sv.name.clone(),
                    detail: Some(sv.query.clone()),
                    params: json!({ "id_or_name": sv.id }),
                })
                .collect(),
        },
        "search.open_concept" => SubPrompt {
            command_id,
            title: "Open Personal Concept",
            placeholder: "Filter saved Concepts…",
            free_text_key: None,
            choices: state
                .concepts()
                .iter()
                .map(|c| SubChoice {
                    label: c.name.clone(),
                    detail: Some(format!("{} examples", c.positives.len())),
                    params: json!({ "id_or_name": c.id }),
                })
                .collect(),
        },
        _ => SubPrompt {
            command_id,
            title: command_id,
            placeholder: "Select option…",
            free_text_key: None,
            choices: Vec::new(),
        },
    }
}

fn sort_choice(label: &str, key: SortKey, direction: Direction) -> SubChoice {
    let sort = Sort { key, direction };
    let key_str = match sort.key {
        SortKey::Name => "name",
        SortKey::Type => "type",
        SortKey::Size => "size",
    };
    let dir_str = match sort.direction {
        Direction::Ascending => "ascending",
        Direction::Descending => "descending",
    };
    SubChoice {
        label: label.to_owned(),
        detail: None,
        params: json!({ "key": key_str, "direction": dir_str }),
    }
}

fn search_tree_quick_open(
    tree: &Tree,
    needle: &str,
    cancel: &AtomicBool,
) -> Option<Vec<PaletteEntry>> {
    let mut scored: Vec<(i64, NodeId<'_>, Vec<usize>)> = Vec::new();
    let mut min_kept_score: Option<i64> = None;
    let mut stack = vec![(NodeId::ROOT, String::new())];
    let mut combined = String::new();
    let mut visited = 0_usize;

    while let Some((dir_id, prefix)) = stack.pop() {
        for &child in tree.children(dir_id) {
            visited += 1;
            if visited.is_multiple_of(2048) && cancel.load(Ordering::Relaxed) {
                return None;
            }
            let is_dir = tree.kind(child) == Kind::Dir;
            let name = tree.name(child);
            if needle.is_empty() {
                if scored.len() < MAX_QUICK_OPEN_FILES {
                    scored.push((1, child, Vec::new()));
                }
                if scored.len() >= MAX_QUICK_OPEN_FILES {
                    stack.clear();
                    break;
                }
            } else if let Some(hit) = fuzzy_match(needle, name) {
                let score = hit.score + 40;
                if min_kept_score.is_none_or(|floor| score >= floor) {
                    scored.push((score, child, hit.indices));
                }
            } else if !prefix.is_empty() {
                combined.clear();
                combined.push_str(&prefix);
                combined.push('/');
                combined.push_str(name);
                if let Some(hit) = fuzzy_match(needle, &combined)
                    && min_kept_score.is_none_or(|floor| hit.score >= floor)
                {
                    scored.push((hit.score, child, Vec::new()));
                }
            }
            if scored.len() >= MAX_QUICK_OPEN_FILES * 16 {
                scored.sort_by(|a, b| {
                    b.0.cmp(&a.0)
                        .then_with(|| tree.name(a.1).cmp(tree.name(b.1)))
                });
                scored.truncate(MAX_QUICK_OPEN_FILES);
                min_kept_score = scored.last().map(|item| item.0);
            }
            if is_dir {
                let next_prefix = if prefix.is_empty() {
                    name.to_owned()
                } else {
                    format!("{prefix}/{name}")
                };
                stack.push((child, next_prefix));
            }
        }
    }

    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| tree.name(a.1).cmp(tree.name(b.1)))
    });
    scored.truncate(MAX_QUICK_OPEN_FILES);

    let out = scored
        .into_iter()
        .map(|(_, id, title_indices)| {
            let name = tree.name(id).to_owned();
            let parent = tree
                .abs_path(id)
                .parent()
                .map_or_default(|p| p.display().to_string());
            let is_dir = tree.kind(id) == Kind::Dir;
            PaletteEntry::QuickFile {
                node: tree.hold(id),
                name,
                parent,
                is_dir,
                title_indices,
            }
        })
        .collect();
    Some(out)
}

pub(crate) fn open(
    state: Entity<AppState>,
    mode: PaletteMode,
    initial_query: Option<String>,
    execute: impl Fn(&'static str, Value, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    if window.has_active_dialog(cx) {
        return;
    }
    let snapshot = InvocationContextSnapshot::capture(state.read(cx), window, cx);
    let execute: ExecuteFn = Rc::new(execute);
    let body = cx.new(|cx| {
        CommandPaletteView::new(
            state,
            PaletteLaunch {
                mode,
                initial_query,
            },
            snapshot,
            execute,
            window,
            cx,
        )
    });
    window.open_dialog(cx, move |dialog, _, _| {
        let body = body.clone();
        dialog
            .w(px(580.))
            .margin_top(px(64.))
            .close_button(false)
            .overlay_closable(true)
            .entrance(DialogEntrance::None)
            .p_0()
            .child(body)
    });
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use explorer::Tree;

    use super::{PaletteEntry, search_tree_quick_open};

    #[test]
    fn quick_open_searches_complete_tree_past_25000_entries() {
        let mut owned = Vec::with_capacity(26_005);
        for bucket in 0..260_u32 {
            for item in 0..100_u32 {
                owned.push(format!("dir_{bucket:03}/file_{item:03}.txt"));
            }
        }
        owned.push("zzz_final_bucket/needle_at_26000.txt".to_owned());
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        let tree = Tree::from_paths(&refs).unwrap();
        assert!(tree.node_count() > 26_000);

        let stop = AtomicBool::new(false);
        let hits = search_tree_quick_open(&tree, "needle_at_26000", &stop).unwrap();
        assert!(hits.iter().any(|entry| matches!(
            entry,
            PaletteEntry::QuickFile { name, .. } if name == "needle_at_26000.txt"
        )));
    }
}
