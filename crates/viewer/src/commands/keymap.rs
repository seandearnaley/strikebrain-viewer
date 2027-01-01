use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;

use gpui_kit::{
    App, BorrowAppContext as _, Global, KeyBinding, KeyBindingContextPredicate,
    KeyBindingMetaIndex, Keystroke, NoAction, OperatingSystem, is_no_action, is_unbind,
};
use serde::{Deserialize, Serialize};

use super::registry::{CommandRegistry, ContextScope, SafetyTier};
use crate::keys::{
    self, INLINE_RENAME, PRESENTATION, PRESENTATION_EDITOR, PRESENTATION_TABLE, Quit,
};
use crate::persist::{StateStore, update_file};

pub const KEYMAP_FILE_VAR: &str = "STRIKEBRAIN_VIEWER_KEYMAP";

const KEYMAP_VERSION: u32 = 1;
const META_KIT_BASE: KeyBindingMetaIndex = KeyBindingMetaIndex(3);
const META_DEFAULT: KeyBindingMetaIndex = KeyBindingMetaIndex(2);
const META_USER: KeyBindingMetaIndex = KeyBindingMetaIndex(1);
const META_GUARD: KeyBindingMetaIndex = KeyBindingMetaIndex(0);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct KeymapOverride {
    pub(crate) command: String,
    pub(crate) keys: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) context: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct KeymapFile {
    version: u32,
    overrides: Vec<KeymapOverride>,
}

impl KeymapFile {
    fn read(bytes: &[u8]) -> Option<Vec<KeymapOverride>> {
        let file = serde_json::from_slice::<Self>(bytes).ok()?;
        (file.version == KEYMAP_VERSION).then_some(file.overrides)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct KeymapStore {
    path: PathBuf,
}

impl KeymapStore {
    #[must_use]
    pub(crate) fn of(state: Option<&StateStore>) -> Option<Self> {
        if let Some(env_path) = std::env::var_os(KEYMAP_FILE_VAR)
            && !env_path.is_empty()
        {
            return Some(Self::at(PathBuf::from(env_path)));
        }
        Some(Self::at(state?.keymap.clone()))
    }

    #[must_use]
    pub(crate) const fn at(path: PathBuf) -> Self {
        Self { path }
    }

    #[must_use]
    pub(crate) fn load(&self) -> Vec<KeymapOverride> {
        let Ok(bytes) = fs::read(&self.path) else {
            return Vec::new();
        };
        KeymapFile::read(&bytes).unwrap_or_else(|| {
            let _renamed = self.backup_unreadable();
            Vec::new()
        })
    }

    fn update(
        &self,
        known: &[KeymapOverride],
        change: impl FnOnce(&mut Vec<KeymapOverride>),
    ) -> io::Result<Vec<KeymapOverride>> {
        let mut overrides = known.to_vec();
        update_file(&self.path, |bytes| {
            match bytes.as_deref().map(KeymapFile::read) {
                Some(Some(saved)) => overrides = saved,
                Some(None) => self.backup_unreadable()?,
                None => {}
            }
            change(&mut overrides);
            let file = KeymapFile {
                version: KEYMAP_VERSION,
                overrides: overrides.clone(),
            };
            serde_json::to_vec_pretty(&file).map_err(io::Error::other)
        })?;
        Ok(overrides)
    }

    fn backup_unreadable(&self) -> io::Result<()> {
        fs::rename(&self.path, self.path.with_added_extension("bak"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ConflictKind {
    Exact,
    ChordPrefix,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ShortcutConflict {
    pub(crate) kind: ConflictKind,
    pub(crate) command_id: String,
    pub(crate) command_title: String,
    pub(crate) keys: String,
    pub(crate) context: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct EffectiveShortcut {
    pub(crate) command_id: String,
    pub(crate) title: String,
    pub(crate) category: String,
    pub(crate) keys: Option<String>,
    pub(crate) display_keys: Option<String>,
    pub(crate) default_keys: Option<String>,
    pub(crate) context: Option<String>,
    pub(crate) customized: bool,
    pub(crate) rebindable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RebindError {
    UnknownCommand(String),
    NotRebindable(String),
    InvalidKeystroke(String),
    InvalidContext(String),
    UnsafeBinding(String),
    Conflicts(Vec<ShortcutConflict>),
    NotSaved(String),
}

impl std::fmt::Display for RebindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownCommand(id) => write!(f, "Unknown command: {id}"),
            Self::NotRebindable(id) => write!(f, "Command cannot be rebound: {id}"),
            Self::InvalidKeystroke(err) => write!(f, "Invalid shortcut: {err}"),
            Self::InvalidContext(ctx) => write!(f, "Unknown key context: {ctx}"),
            Self::UnsafeBinding(msg) => write!(f, "{msg}"),
            Self::NotSaved(err) => write!(f, "Couldn't save shortcuts: {err}"),
            Self::Conflicts(list) => {
                let mut names: Vec<&str> = Vec::with_capacity(list.len());
                for conflict in list {
                    if !names.contains(&conflict.command_title.as_str()) {
                        names.push(conflict.command_title.as_str());
                    }
                }
                write!(f, "Shortcut conflicts with: {}", names.join(", "))
            }
        }
    }
}

pub(crate) struct KeymapState {
    kit_base: Vec<KeyBinding>,
    overrides: Vec<KeymapOverride>,
    store: Option<KeymapStore>,
    version: u64,
}

impl std::fmt::Debug for KeymapState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeymapState")
            .field("kit_base", &self.kit_base.len())
            .field("overrides", &self.overrides.len())
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

impl Global for KeymapState {}

impl KeymapState {
    pub(crate) fn init(store: Option<KeymapStore>, cx: &mut App) {
        let kit_base = cx.try_global::<Self>().map_or_else(
            || {
                let keymap = cx.key_bindings();
                let keymap = keymap.borrow();
                let bound = keymap.bindings().cloned();
                bound.map(|b| b.with_meta(META_KIT_BASE)).collect()
            },
            |before| before.kit_base.clone(),
        );
        let overrides = store.as_ref().map_or_else(Vec::new, KeymapStore::load);
        let state = Self {
            kit_base,
            overrides,
            store,
            version: 1,
        };
        cx.set_global(state);
        Self::apply_global(cx);
    }

    #[must_use]
    pub(crate) fn version(&self) -> u64 {
        self.version
    }

    #[must_use]
    pub(crate) fn overrides(&self) -> &[KeymapOverride] {
        &self.overrides
    }

    pub(crate) fn set_store(&mut self, store: Option<KeymapStore>) {
        self.overrides = store.as_ref().map_or_else(Vec::new, KeymapStore::load);
        self.store = store;
    }

    pub(crate) fn parse_keystrokes(keys: &str) -> Result<Vec<Keystroke>, String> {
        let parts: Vec<&str> = keys.split_whitespace().collect();
        if parts.is_empty() {
            return Err("Shortcut cannot be empty".to_owned());
        }
        if parts.len() > 2 {
            return Err("Chords support at most two keystrokes".to_owned());
        }
        let mut parsed = Vec::with_capacity(parts.len());
        for part in parts {
            let stroke = Keystroke::parse_with_os(part, host_os())
                .map_err(|err| format!("'{part}' is not a valid keystroke ({err})"))?;
            parsed.push(stroke);
        }
        Ok(parsed)
    }

    #[must_use]
    pub(crate) fn format_for_platform(keys: &str) -> String {
        let Ok(strokes) = Self::parse_keystrokes(keys) else {
            return keys.to_owned();
        };
        strokes
            .iter()
            .map(gpui_kit::component::kbd::Kbd::format)
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[must_use]
    pub(crate) fn effective_shortcuts(&self) -> Vec<EffectiveShortcut> {
        let reg = CommandRegistry::global();
        let override_map: HashMap<(&str, Option<&str>), &KeymapOverride> = self
            .overrides
            .iter()
            .map(|o| ((o.command.as_str(), o.context.as_deref()), o))
            .collect();

        let mut rows = Vec::with_capacity(reg.all().len());
        for spec in reg.all() {
            if spec.gpui_action.is_none() {
                continue;
            }
            let defaults = spec.active_default_bindings();
            let primary_default = defaults.first();
            let default_ctx = primary_default.and_then(|b| b.context.gpui_context());
            let default_keys = primary_default.map(|b| resolve_secondary_sequence(b.keys));

            let matched_override = override_map
                .get(&(spec.id, default_ctx))
                .copied()
                .filter(|o| o.keys.is_some())
                .or_else(|| {
                    self.overrides
                        .iter()
                        .find(|o| o.command == spec.id && o.keys.is_some())
                })
                .or_else(|| override_map.get(&(spec.id, default_ctx)).copied())
                .or_else(|| self.overrides.iter().find(|o| o.command == spec.id));

            let (keys, context, customized) = if let Some(ov) = matched_override {
                (
                    ov.keys.as_deref().map(resolve_secondary_sequence),
                    ov.context
                        .clone()
                        .or_else(|| default_ctx.map(str::to_owned)),
                    true,
                )
            } else {
                (default_keys.clone(), default_ctx.map(str::to_owned), false)
            };

            let display_keys = keys.as_deref().map(Self::format_for_platform);
            rows.push(EffectiveShortcut {
                command_id: spec.id.to_owned(),
                title: spec.title.to_owned(),
                category: spec.category.label().to_owned(),
                keys,
                display_keys,
                default_keys,
                context,
                customized,
                rebindable: spec.rebindable,
            });
        }
        rows
    }

    fn active_bindings(&self) -> Vec<ActiveBinding> {
        let reg = CommandRegistry::global();
        let overridden_commands: HashSet<&str> =
            self.overrides.iter().map(|o| o.command.as_str()).collect();
        let mut active = Vec::new();
        push_default_key_bindings(reg, &overridden_commands, &mut active);
        push_override_bindings(reg, &self.overrides, &mut active);
        active
    }

    pub(crate) fn detect_conflicts(
        &self,
        command_id: &str,
        keys: &str,
        context: Option<&str>,
    ) -> Result<Vec<ShortcutConflict>, RebindError> {
        let proposed_strokes =
            Self::parse_keystrokes(keys).map_err(RebindError::InvalidKeystroke)?;
        let proposed_scope = ContextScope::parse_gpui_context(context)
            .ok_or_else(|| RebindError::InvalidContext(context.unwrap_or_default().to_owned()))?;

        let mut conflicts = Vec::new();
        for binding in self.active_bindings() {
            if binding.command_id == command_id {
                continue;
            }
            if !proposed_scope.overlaps(binding.scope) {
                continue;
            }

            if keystrokes_equal(&proposed_strokes, &binding.strokes) {
                conflicts.push(ShortcutConflict {
                    kind: ConflictKind::Exact,
                    command_id: binding.command_id,
                    command_title: binding.command_title,
                    keys: binding.keys,
                    context: binding.context,
                });
            } else if is_strict_prefix(&proposed_strokes, &binding.strokes)
                || is_strict_prefix(&binding.strokes, &proposed_strokes)
            {
                conflicts.push(ShortcutConflict {
                    kind: ConflictKind::ChordPrefix,
                    command_id: binding.command_id,
                    command_title: binding.command_title,
                    keys: binding.keys,
                    context: binding.context,
                });
            }
        }
        Ok(conflicts)
    }

    pub(crate) fn rebind_global(
        command_id: &str,
        keys: Option<&str>,
        context: Option<&str>,
        replace_conflicts: bool,
        cx: &mut App,
    ) -> Result<Vec<ShortcutConflict>, RebindError> {
        let reg = CommandRegistry::global();
        let spec = reg
            .get(command_id)
            .ok_or_else(|| RebindError::UnknownCommand(command_id.to_owned()))?;
        if !spec.rebindable || spec.gpui_action.is_none() {
            return Err(RebindError::NotRebindable(command_id.to_owned()));
        }
        let target_scope = ContextScope::parse_gpui_context(context)
            .ok_or_else(|| RebindError::InvalidContext(context.unwrap_or_default().to_owned()))?;

        let normalized_keys = match keys {
            Some(raw) if !raw.trim().is_empty() => {
                let strokes = Self::parse_keystrokes(raw).map_err(RebindError::InvalidKeystroke)?;
                if strokes.len() == 1
                    && strokes[0].key == "enter"
                    && !strokes[0].modifiers.modified()
                    && matches!(
                        spec.safety_tier,
                        SafetyTier::ReversibleFilesystem | SafetyTier::InteractiveOnly
                    )
                {
                    return Err(RebindError::UnsafeBinding(
                        "Bare Enter cannot be bound to destructive or file-mutating commands"
                            .to_owned(),
                    ));
                }
                Some(resolve_secondary_sequence(raw.trim()))
            }
            _ => None,
        };

        let resolved_ctx = target_scope.gpui_context().map(str::to_owned);
        let mut replaced = Vec::new();
        if let Some(ref k) = normalized_keys {
            let conflicts =
                cx.global::<Self>()
                    .detect_conflicts(command_id, k, resolved_ctx.as_deref())?;
            if !conflicts.is_empty() && !replace_conflicts {
                return Err(RebindError::Conflicts(conflicts));
            }
            let fixed = conflicts.iter().find(|conflict| {
                reg.get(&conflict.command_id)
                    .is_some_and(|spec| !spec.rebindable)
            });
            if let Some(fixed) = fixed {
                return Err(RebindError::NotRebindable(fixed.command_title.clone()));
            }
            replaced = conflicts;
        }

        Self::change_global(cx, |overrides| {
            for conflict in &replaced {
                upsert_override(
                    overrides,
                    KeymapOverride {
                        command: conflict.command_id.clone(),
                        keys: None,
                        context: conflict.context.clone(),
                    },
                );
            }
            upsert_override(
                overrides,
                KeymapOverride {
                    command: command_id.to_owned(),
                    keys: normalized_keys,
                    context: resolved_ctx,
                },
            );
        })?;
        Ok(replaced)
    }

    pub(crate) fn reset_global(command_id: Option<&str>, cx: &mut App) -> Result<(), RebindError> {
        Self::change_global(cx, |overrides| match command_id {
            Some(id) => overrides.retain(|o| o.command != id),
            None => overrides.clear(),
        })
    }

    fn change_global(
        cx: &mut App,
        change: impl FnOnce(&mut Vec<KeymapOverride>),
    ) -> Result<(), RebindError> {
        cx.update_global::<Self, _>(|state, _| {
            if let Some(store) = &state.store {
                state.overrides = store
                    .update(&state.overrides, change)
                    .map_err(|err| RebindError::NotSaved(err.to_string()))?;
            } else {
                change(&mut state.overrides);
            }
            state.version = state.version.saturating_add(1);
            Ok(())
        })?;
        Self::apply_global(cx);
        Ok(())
    }

    pub(crate) fn apply_global(cx: &mut App) {
        if !cx.has_global::<Self>() {
            return;
        }
        let (kit_base, overrides) = {
            let state = cx.global::<Self>();
            (state.kit_base.clone(), state.overrides.clone())
        };
        let compiled = compile_bindings(&kit_base, &overrides, cx);
        cx.clear_key_bindings();
        cx.bind_keys(compiled);
    }
}

struct ActiveBinding {
    command_id: String,
    command_title: String,
    keys: String,
    strokes: Vec<Keystroke>,
    context: Option<String>,
    scope: ContextScope,
}

fn push_default_key_bindings(
    reg: &CommandRegistry,
    overridden_commands: &HashSet<&str>,
    active: &mut Vec<ActiveBinding>,
) {
    let action_to_spec: HashMap<&'static str, _> = reg
        .all()
        .iter()
        .filter_map(|spec| Some((spec.gpui_action_name?, spec)))
        .collect();

    for binding in keys::bindings() {
        if is_no_action(binding.action()) || is_unbind(binding.action()) {
            continue;
        }
        let Some(&spec) = action_to_spec.get(binding.action().name()) else {
            continue;
        };
        if overridden_commands.contains(spec.id) {
            continue;
        }
        let strokes: Vec<Keystroke> = binding
            .keystrokes()
            .iter()
            .map(|k| Keystroke {
                modifiers: *k.modifiers(),
                key: k.key().into(),
                key_char: None,
            })
            .collect();
        if strokes.is_empty() {
            continue;
        }
        let raw_ctx = binding.predicate().map(|p| p.to_string());
        let Some((scope, context)) = scope_and_context_for_predicate(raw_ctx.as_deref()) else {
            continue;
        };
        if has_redundant_binding(active, spec.id, &strokes, scope) {
            continue;
        }
        let keys = strokes
            .iter()
            .map(|s| s.unparse(host_os()))
            .collect::<Vec<_>>()
            .join(" ");
        active.push(ActiveBinding {
            command_id: spec.id.to_owned(),
            command_title: spec.title.to_owned(),
            keys,
            strokes,
            context,
            scope,
        });
    }

    for spec in reg.all() {
        if spec.gpui_action.is_none() || overridden_commands.contains(spec.id) {
            continue;
        }
        for default_binding in spec.active_default_bindings() {
            let resolved = resolve_secondary_sequence(default_binding.keys);
            let Ok(strokes) = KeymapState::parse_keystrokes(&resolved) else {
                continue;
            };
            let scope = default_binding.context;
            if has_redundant_binding(active, spec.id, &strokes, scope) {
                continue;
            }
            active.push(ActiveBinding {
                command_id: spec.id.to_owned(),
                command_title: spec.title.to_owned(),
                keys: resolved,
                strokes,
                context: scope.gpui_context().map(str::to_owned),
                scope,
            });
        }
    }
}

fn push_override_bindings(
    reg: &CommandRegistry,
    overrides: &[KeymapOverride],
    active: &mut Vec<ActiveBinding>,
) {
    for ov in overrides {
        let Some(spec) = reg.get(&ov.command) else {
            continue;
        };
        if spec.gpui_action.is_none() {
            continue;
        }
        let Some(keys_str) = ov.keys.as_deref() else {
            continue;
        };
        let resolved = resolve_secondary_sequence(keys_str);
        let Ok(strokes) = KeymapState::parse_keystrokes(&resolved) else {
            continue;
        };
        let Some((scope, context)) = scope_and_context_for_predicate(ov.context.as_deref()) else {
            continue;
        };
        if has_redundant_binding(active, spec.id, &strokes, scope) {
            continue;
        }
        active.push(ActiveBinding {
            command_id: spec.id.to_owned(),
            command_title: spec.title.to_owned(),
            keys: resolved,
            strokes,
            context,
            scope,
        });
    }
}

fn scope_and_context_for_predicate(raw: Option<&str>) -> Option<(ContextScope, Option<String>)> {
    match raw.map(str::trim) {
        None | Some("" | "Global" | "global") => Some((ContextScope::Global, None)),
        Some(PRESENTATION | PRESENTATION_EDITOR | PRESENTATION_TABLE) => {
            Some((ContextScope::Presentation, Some(PRESENTATION.to_owned())))
        }
        Some(keys::QUICK_STAGE | keys::QUICK_STAGE_EDITOR | keys::QUICK_STAGE_TABLE) => {
            Some((ContextScope::QuickStage, Some(keys::QUICK_STAGE.to_owned())))
        }
        other => ContextScope::parse_gpui_context(other)
            .map(|scope| (scope, scope.gpui_context().map(str::to_owned))),
    }
}

fn has_redundant_binding(
    existing: &[ActiveBinding],
    command_id: &str,
    strokes: &[Keystroke],
    scope: ContextScope,
) -> bool {
    existing.iter().any(|entry| {
        if entry.command_id != command_id || !keystrokes_equal(&entry.strokes, strokes) {
            return false;
        }
        entry.scope == scope
            || (entry.scope == ContextScope::Stage
                && matches!(scope, ContextScope::StageEditor | ContextScope::StageTable))
            || (entry.scope == ContextScope::StageFind && scope == ContextScope::StageFindInput)
    })
}

fn upsert_override(overrides: &mut Vec<KeymapOverride>, entry: KeymapOverride) {
    if let Some(existing) = overrides
        .iter_mut()
        .find(|o| o.command == entry.command && o.context == entry.context)
    {
        existing.keys = entry.keys;
    } else {
        overrides.push(entry);
    }
}

fn compile_bindings(
    kit_base: &[KeyBinding],
    overrides: &[KeymapOverride],
    cx: &App,
) -> Vec<KeyBinding> {
    let reg = CommandRegistry::global();
    let overridden_actions: HashSet<&'static str> = overrides
        .iter()
        .filter_map(|o| reg.get(&o.command).and_then(|s| s.gpui_action_name))
        .collect();

    let mut out = Vec::with_capacity(kit_base.len() + 200);
    out.extend(kit_base.iter().cloned());

    let mut modal_guards = Vec::new();
    for binding in keys::bindings() {
        let predicate_str = binding.predicate().map(|p| p.to_string());
        let is_modal_shield = is_no_action(binding.action())
            && matches!(
                predicate_str.as_deref(),
                Some(PRESENTATION | PRESENTATION_EDITOR | PRESENTATION_TABLE | INLINE_RENAME)
            );
        if is_modal_shield {
            modal_guards.push(binding.with_meta(META_GUARD));
            continue;
        }
        if !is_no_action(binding.action())
            && !is_unbind(binding.action())
            && overridden_actions.contains(binding.action().name())
        {
            continue;
        }
        out.push(binding.with_meta(META_DEFAULT));
    }

    let mut user_global_keys = Vec::new();
    for ov in overrides {
        let Some(spec) = reg.get(&ov.command) else {
            continue;
        };
        let Some(keys_str) = ov.keys.as_deref() else {
            continue;
        };
        let Some(action) = spec.build_gpui_action() else {
            continue;
        };
        let predicate = ov
            .context
            .as_deref()
            .and_then(|ctx| KeyBindingContextPredicate::parse(ctx).ok().map(Rc::new));
        let resolved = resolve_secondary_sequence(keys_str);
        let is_quit = action.partial_eq(&Quit);
        if let Ok(binding) = KeyBinding::load(&resolved, action, predicate.clone(), false, None, cx)
        {
            if predicate.is_none() && !is_quit {
                user_global_keys.push(resolved);
            }
            out.push(binding.with_meta(META_USER));
        }
    }

    out.extend(modal_guards);

    for global_key in user_global_keys {
        for pres_ctx in [PRESENTATION, PRESENTATION_EDITOR, PRESENTATION_TABLE] {
            if let Ok(pred) = KeyBindingContextPredicate::parse(pres_ctx)
                && let Ok(guard) = KeyBinding::load(
                    &global_key,
                    Box::new(NoAction),
                    Some(Rc::new(pred)),
                    false,
                    None,
                    cx,
                )
            {
                out.push(guard.with_meta(META_GUARD));
            }
        }
    }
    out
}

const fn host_os() -> OperatingSystem {
    if cfg!(target_os = "macos") {
        OperatingSystem::Mac
    } else if cfg!(target_os = "windows") {
        OperatingSystem::Windows
    } else {
        OperatingSystem::Linux
    }
}

#[must_use]
pub(crate) fn resolve_secondary_sequence(keys: &str) -> String {
    keys.split_whitespace()
        .map(resolve_secondary_token)
        .collect::<Vec<_>>()
        .join(" ")
}

fn resolve_secondary_token(token: &str) -> String {
    let modifier = if cfg!(target_os = "macos") {
        "cmd-"
    } else {
        "ctrl-"
    };
    token.replace("secondary-", modifier)
}

fn keystrokes_equal(a: &[Keystroke], b: &[Keystroke]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(x, y)| x.key == y.key && x.modifiers == y.modifiers)
}

fn is_strict_prefix(prefix: &[Keystroke], full: &[Keystroke]) -> bool {
    prefix.len() < full.len() && keystrokes_equal(prefix, &full[..prefix.len()])
}

#[cfg(test)]
mod tests {
    use gpui_kit::TestAppContext;
    use gpui_kit::component::input::Copy;

    use super::{
        CommandRegistry, ConflictKind, KeymapOverride, KeymapState, KeymapStore, Keystroke,
        RebindError, is_no_action, is_unbind, keystrokes_equal, scope_and_context_for_predicate,
    };
    use crate::keys::{self, OpenCommandPalette, ToggleSidebar};

    #[gpui_kit::test]
    fn conflict_checks_know_every_default_key(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            KeymapState::init(None, cx);
            let active = cx.global::<KeymapState>().active_bindings();
            let missed: Vec<String> = keys::bindings()
                .into_iter()
                .filter(|binding| !is_no_action(binding.action()) && !is_unbind(binding.action()))
                .filter_map(|binding| {
                    let name = binding.action().name();
                    let command = CommandRegistry::global()
                        .all()
                        .iter()
                        .find(|spec| spec.gpui_action_name == Some(name));
                    let strokes: Vec<Keystroke> = binding
                        .keystrokes()
                        .iter()
                        .map(|stroke| Keystroke {
                            modifiers: *stroke.modifiers(),
                            key: stroke.key().into(),
                            key_char: None,
                        })
                        .collect();
                    let context = binding.predicate().map(|predicate| predicate.to_string());
                    let scope = scope_and_context_for_predicate(context.as_deref());
                    let known = active.iter().any(|entry| {
                        command.is_some_and(|spec| spec.id == entry.command_id)
                            && keystrokes_equal(&entry.strokes, &strokes)
                            && scope
                                .as_ref()
                                .is_some_and(|(scope, _)| scope.overlaps(entry.scope))
                    });
                    (!known).then(|| format!("{name} {strokes:?} {context:?}"))
                })
                .collect();
            assert_eq!(missed, Vec::<String>::new());
        });
    }

    #[gpui_kit::test]
    fn a_rebind_keeps_what_another_copy_saved(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keymap.json");
        cx.update(|cx| {
            gpui_kit::init(cx);
            KeymapState::init(Some(KeymapStore::at(path.clone())), cx);
            let theirs = r#"{"version":1,"overrides":[{"command":"nav.go_back","keys":"f7"}]}"#;
            std::fs::write(&path, theirs).unwrap();
            KeymapState::rebind_global("palette.open", Some("secondary-j"), None, false, cx)
                .unwrap();
            let commands = |overrides: &[KeymapOverride]| {
                let names = overrides.iter().map(|entry| entry.command.clone());
                names.collect::<Vec<_>>()
            };
            let both = ["nav.go_back", "palette.open"];
            assert_eq!(commands(&KeymapStore::at(path).load()), both);
            assert_eq!(commands(cx.global::<KeymapState>().overrides()), both);
        });
    }

    #[gpui_kit::test]
    fn a_rebind_that_cannot_be_saved_fails_and_changes_nothing(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("a file");
        std::fs::write(&blocked, "").unwrap();
        cx.update(|cx| {
            gpui_kit::init(cx);
            let store = KeymapStore::at(blocked.join("keymap.json"));
            KeymapState::init(Some(store), cx);
            KeymapState::rebind_global("palette.open", Some("secondary-j"), None, false, cx)
                .unwrap_err();
            assert_eq!(cx.global::<KeymapState>().overrides(), []);
        });
    }

    #[gpui_kit::test]
    fn replace_leaves_a_command_that_cannot_be_rebound(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            KeymapState::init(None, cx);
            let copies = |cx: &gpui_kit::App| {
                let bindings = cx.key_bindings();
                let bindings = bindings.borrow();
                bindings.bindings_for_action(&Copy).count()
            };
            let before = copies(cx);
            assert!(before > 0);
            let keys = Some("secondary-c");
            let replaced =
                KeymapState::rebind_global("view.toggle_sidebar", keys, Some("Stage"), true, cx);
            assert!(matches!(replaced, Err(RebindError::NotRebindable(_))));
            assert_eq!(copies(cx), before);
        });
    }

    #[gpui_kit::test]
    fn keymap_rebind_persists_detects_conflicts_and_preserves_kit_base(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let store = KeymapStore::at(dir.path().join("keymap.json"));
        cx.update(|cx| {
            gpui_kit::init(cx);
            let kit_count = cx.key_bindings().borrow().bindings().len();
            assert!(kit_count > 10, "gpui-kit registers base bindings");
            KeymapState::init(Some(store.clone()), cx);
            assert!(cx.key_bindings().borrow().bindings().len() > kit_count);

            let err =
                KeymapState::rebind_global("palette.open", Some("secondary-o"), None, false, cx)
                    .unwrap_err();
            let RebindError::Conflicts(conflicts) = err else {
                panic!("expected conflict with workspace.add_folder, got {err:?}");
            };
            assert_eq!(conflicts[0].kind, ConflictKind::Exact);
            assert_eq!(conflicts[0].command_id, "workspace.add_folder");

            let chord_err = KeymapState::rebind_global(
                "shortcuts.open_manager",
                Some("secondary-k secondary-s"),
                None,
                false,
                cx,
            )
            .unwrap_err();
            let RebindError::Conflicts(chord_conflicts) = chord_err else {
                panic!("expected chord prefix conflict with search.open, got {chord_err:?}");
            };
            assert_eq!(chord_conflicts[0].kind, ConflictKind::ChordPrefix);
            assert_eq!(chord_conflicts[0].command_id, "search.open");

            let unsafe_err = KeymapState::rebind_global(
                "file.move_to_trash",
                Some("enter"),
                Some("Explorer"),
                true,
                cx,
            )
            .unwrap_err();
            assert!(matches!(unsafe_err, RebindError::UnsafeBinding(_)));

            let replaced =
                KeymapState::rebind_global("palette.open", Some("secondary-j"), None, false, cx)
                    .unwrap();
            assert_eq!(replaced.len(), 0);

            let km = cx.key_bindings();
            let bound = km.borrow().bindings_for_action(&OpenCommandPalette).count();
            assert_eq!(bound, 1);

            KeymapState::reset_global(Some("palette.open"), cx).unwrap();
            assert_eq!(cx.global::<KeymapState>().overrides(), []);
            assert!(
                cx.key_bindings()
                    .borrow()
                    .bindings_for_action(&ToggleSidebar)
                    .count()
                    >= 1
            );
        });

        let saved = store.load();
        assert_eq!(saved.len(), 0);
    }

    #[test]
    fn keymap_store_backs_up_corrupted_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keymap.json");
        std::fs::write(&path, "{not valid json").unwrap();
        let store = KeymapStore::at(path.clone());
        assert_eq!(store.load().len(), 0);
        assert!(dir.path().join("keymap.json.bak").exists());

        store
            .update(&[], |overrides| {
                overrides.push(KeymapOverride {
                    command: "palette.open".to_owned(),
                    keys: Some("secondary-j".to_owned()),
                    context: None,
                });
            })
            .unwrap();
        let reloaded = store.load();
        assert_eq!(reloaded.len(), 1);
        assert_eq!(reloaded[0].command, "palette.open");
    }

    #[gpui_kit::test]
    fn detects_conflicts_against_secondary_and_alternate_context_defaults(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            KeymapState::init(None, cx);

            let err = KeymapState::rebind_global(
                "view.toggle_sidebar",
                Some("secondary-shift-f"),
                None,
                false,
                cx,
            )
            .unwrap_err();
            let RebindError::Conflicts(conflicts) = err else {
                panic!("expected secondary default conflict with search.open, got {err:?}");
            };
            assert!(
                conflicts
                    .iter()
                    .any(|c| c.command_id == "search.open" && c.kind == ConflictKind::Exact)
            );

            let f1_err =
                KeymapState::rebind_global("view.toggle_sidebar", Some("f1"), None, false, cx)
                    .unwrap_err();
            let RebindError::Conflicts(f1_conflicts) = f1_err else {
                panic!("expected secondary default conflict with palette.open, got {f1_err:?}");
            };
            assert!(
                f1_conflicts
                    .iter()
                    .any(|c| c.command_id == "palette.open" && c.kind == ConflictKind::Exact)
            );

            let alt_ctx_err = KeymapState::rebind_global(
                "doc.toggle_table_or_source",
                Some("x"),
                Some("Stage"),
                false,
                cx,
            )
            .unwrap_err();
            let RebindError::Conflicts(alt_conflicts) = alt_ctx_err else {
                panic!(
                    "expected alternate-context default conflict with selection.toggle_check, got {alt_ctx_err:?}"
                );
            };
            assert!(alt_conflicts.iter().any(|c| {
                c.command_id == "selection.toggle_check"
                    && c.context.as_deref() == Some("Stage")
                    && c.kind == ConflictKind::Exact
            }));

            let replaced = KeymapState::rebind_global(
                "view.toggle_sidebar",
                Some("secondary-shift-f"),
                None,
                true,
                cx,
            )
            .unwrap();
            assert!(replaced.iter().any(|c| c.command_id == "search.open"));
            assert_eq!(
                cx.key_bindings()
                    .borrow()
                    .bindings_for_action(&keys::OpenSearch)
                    .count(),
                0
            );
        });
    }

    #[gpui_kit::test]
    fn detects_conflicts_against_multiple_context_overrides(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            KeymapState::init(None, cx);

            KeymapState::rebind_global(
                "view.toggle_sidebar",
                Some("secondary-j"),
                Some("Explorer"),
                false,
                cx,
            )
            .unwrap();
            KeymapState::rebind_global(
                "view.toggle_sidebar",
                Some("secondary-u"),
                Some("Stage"),
                false,
                cx,
            )
            .unwrap();

            let multi_ov_err = KeymapState::rebind_global(
                "nav.go_back",
                Some("secondary-u"),
                Some("Stage"),
                false,
                cx,
            )
            .unwrap_err();
            let RebindError::Conflicts(multi_ov_conflicts) = multi_ov_err else {
                panic!(
                    "expected conflict against second context override on view.toggle_sidebar, got {multi_ov_err:?}"
                );
            };
            assert!(multi_ov_conflicts.iter().any(|c| {
                c.command_id == "view.toggle_sidebar"
                    && c.context.as_deref() == Some("Stage")
                    && c.kind == ConflictKind::Exact
            }));
        });
    }
}
