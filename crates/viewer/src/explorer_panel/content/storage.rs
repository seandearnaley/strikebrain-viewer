//! Index & model settings, presented in a native GPUI Kit `Dialog` with
//! destructive confirmations in `AlertDialog`. Filesystem work stays on the
//! background executor, including deletion of a large model.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::component::WindowExt as _;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogEntrance, DialogFooter};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, FontWeight, Hsla, InteractiveElement as _,
    IntoElement, ParentElement as _, Pixels, Render, Role, StatefulInteractiveElement as _,
    Styled as _, Subscription, TestSupportExt as _, UniformListScrollHandle, Window, div, px,
};

use super::ExplorerPanel;
use crate::explorer_panel::grouped;
use crate::search::{
    self, ComputeMode, IndexingResources, ModelProfile, ModelStatus, SearchSettings, VisionDetail,
};
use crate::stage::gallery::disk_cache;
use crate::theme::TABULAR_FIGURES;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::explorer_panel::content) enum SettingsTab {
    Folders,
    Issues,
    Model,
}

impl SettingsTab {
    const fn index(self) -> usize {
        match self {
            Self::Folders => 0,
            Self::Issues => 1,
            Self::Model => 2,
        }
    }

    const fn from_index(index: usize) -> Self {
        match index {
            0 => Self::Folders,
            1 => Self::Issues,
            _ => Self::Model,
        }
    }
}

#[derive(Clone)]
pub(super) enum Remove {
    Model,
    Partial,
    Media,
    MediaPartial,
    Index(PathBuf),
    Thumbnails,
}

pub(super) enum Settings {
    Reading,
    ReadingStale,
    Storage(Storage),
    Error(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum VerifyState {
    #[default]
    Idle,
    Verifying,
    Verified,
    Corrupted,
    Error(String),
}

#[derive(Default)]
pub(super) struct FileChecks {
    model: VerifyState,
    media: VerifyState,
    running: Option<Arc<AtomicBool>>,
}

impl FileChecks {
    const fn of(&mut self, is_media: bool) -> &mut VerifyState {
        if is_media {
            &mut self.media
        } else {
            &mut self.model
        }
    }

    fn start(&mut self, is_media: bool) -> Arc<AtomicBool> {
        self.stop();
        *self.of(is_media) = VerifyState::Verifying;
        let cancel = Arc::new(AtomicBool::new(false));
        self.running = Some(Arc::clone(&cancel));
        cancel
    }

    fn stop(&mut self) {
        if let Some(cancel) = self.running.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        for state in [&mut self.model, &mut self.media] {
            if *state == VerifyState::Verifying {
                *state = VerifyState::Idle;
            }
        }
    }

    fn let_go_of(&mut self, is_media: bool) {
        if *self.of(is_media) == VerifyState::Verifying {
            self.stop();
        }
    }

    pub(super) fn forget(&mut self, is_media: bool) {
        self.let_go_of(is_media);
        *self.of(is_media) = VerifyState::Idle;
    }
}

pub(super) struct Storage {
    settings: SearchSettings,
    model: ModelStatus,
    partial: u64,
    media: ModelStatus,
    media_partial: u64,
    indexes: Vec<search::StoredIndex>,
    pub(super) issues: Arc<[search::issues::IndexIssue]>,
    log: Option<PathBuf>,
    thumbnails: Option<u64>,
}

impl Storage {
    fn read(
        dir: &Path,
        settings: SearchSettings,
        thumb_dir: Option<&Path>,
    ) -> anyhow::Result<Self> {
        let profile = settings.profile;
        Ok(Self {
            settings,
            log: search::diagnostics_path(dir)
                .try_exists()?
                .then(|| search::diagnostics_path(dir)),
            model: search::model_status(dir, profile),
            partial: search::partial_bytes(dir, profile)?,
            media: search::media_status(dir, profile),
            media_partial: search::media_partial_bytes(dir, profile)?,
            indexes: search::catalog(dir, profile)?,
            issues: search::read_all_issues(dir, profile)
                .unwrap_or_default()
                .into(),
            thumbnails: thumb_dir.map(disk_cache::disk_usage),
        })
    }
}

/// Reactive body rendered inside the native Index Settings `Dialog`. Observing
/// `ExplorerPanel` keeps the dialog live as background reads, deletions,
/// settings switches, and indexing progress complete without reopening the overlay.
struct IndexSettingsView {
    panel: Entity<ExplorerPanel>,
    issues_scroll: UniformListScrollHandle,
    _observe: Subscription,
}

impl IndexSettingsView {
    fn new(panel: Entity<ExplorerPanel>, cx: &mut Context<Self>) -> Self {
        let observe = cx.observe(&panel, |_, _, cx| cx.notify());
        Self {
            panel,
            issues_scroll: UniformListScrollHandle::new(),
            _observe: observe,
        }
    }
}

impl Render for IndexSettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body_height = (window.viewport_size().height - px(160.)).clamp(px(340.), px(470.));
        let panel = self.panel.clone();
        let this = panel.read(cx);
        match this.content.settings.as_ref() {
            Some(Settings::Storage(storage)) => {
                this.storage_controls(&panel, storage, body_height, &self.issues_scroll, cx)
            }
            Some(Settings::Reading | Settings::ReadingStale) | None => v_flex()
                .id("search-storage")
                .test_support()
                .w_full()
                .h(body_height)
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child("Reading index settings…")
                .into_any_element(),
            Some(Settings::Error(message)) => v_flex()
                .id("search-storage")
                .test_support()
                .w_full()
                .h(body_height)
                .py_2()
                .text_sm()
                .text_color(cx.theme().danger)
                .child(message.clone())
                .into_any_element(),
        }
    }
}

impl ExplorerPanel {
    pub(crate) fn manage_content(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) && self.content.settings.is_none() {
            return;
        }
        self.content.settings_tab = None;
        self.content.initial_settings_tab = None;
        self.content.issues_folder_filter = None;
        self.open_settings_dialog(window, cx);
    }

    pub(in crate::explorer_panel::content) fn manage_content_on_issues(
        &mut self,
        root: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) && self.content.settings.is_none() {
            return;
        }
        self.content.settings_tab = Some(SettingsTab::Issues);
        self.content.initial_settings_tab = Some(SettingsTab::Issues);
        self.content.issues_folder_filter = root;
        self.open_settings_dialog(window, cx);
    }

    fn open_settings_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            if self.content.settings.is_some() {
                self.storage_operation(None, cx);
            }
            return;
        }
        self.storage_operation(None, cx);
        let panel = cx.entity();
        let body = cx.new(|cx| IndexSettingsView::new(panel.clone(), cx));
        let on_close = panel.downgrade();
        let on_done = panel.downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let on_close = on_close.clone();
            let on_done = on_done.clone();
            let body = body.clone();
            dialog
                .title("Index Settings")
                .width(px(660.))
                .centered()
                .entrance(DialogEntrance::None)
                .on_close(move |_, _, cx| {
                    let _alive = on_close.update(cx, ExplorerPanel::close_settings);
                })
                .content(move |content, _, _| {
                    content
                        .min_h_0()
                        .overflow_hidden()
                        .gap_0()
                        .child(body.clone())
                })
                .footer(DialogFooter::new().child(
                    Button::new("search-done").small().label("Done").on_click(
                        move |_, window, cx| {
                            let _alive = on_done.update(cx, ExplorerPanel::close_settings);
                            window.close_dialog(cx);
                        },
                    ),
                ))
        });
    }

    pub(in crate::explorer_panel::content) fn select_settings_tab(
        &mut self,
        tab: SettingsTab,
        cx: &mut Context<Self>,
    ) {
        self.content.settings_tab = Some(tab);
        cx.notify();
    }

    pub(in crate::explorer_panel::content) fn open_issues_for(
        &mut self,
        root: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        self.content.settings_tab = Some(SettingsTab::Issues);
        self.content.issues_folder_filter = root;
        self.content.issues_category_filter = None;
        cx.notify();
    }

    pub(super) fn set_issues_severity(
        &mut self,
        severity: Option<search::issues::IssueSeverity>,
        cx: &mut Context<Self>,
    ) {
        self.content.issues_severity_filter = severity;
        self.content.issues_category_filter = None;
        cx.notify();
    }

    pub(super) fn set_issues_category(
        &mut self,
        category: Option<search::issues::IssueCategory>,
        cx: &mut Context<Self>,
    ) {
        self.content.issues_category_filter = category;
        cx.notify();
    }

    pub(super) fn clear_issue_filters(&mut self, cx: &mut Context<Self>) {
        self.content.issues_folder_filter = None;
        self.content.issues_severity_filter = None;
        self.content.issues_category_filter = None;
        cx.notify();
    }

    pub(super) fn open_issue_in_stage(
        &mut self,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_settings(cx);
        window.close_dialog(cx);
        self.state.update(cx, |state, cx| {
            state.open_search_hit(path, None, None, None, false, cx);
        });
    }

    fn close_settings(&mut self, cx: &mut Context<Self>) {
        self.content.checks.stop();
        self.content.checks = FileChecks::default();
        self.content.settings = None;
        self.content.settings_tab = None;
        self.content.initial_settings_tab = None;
        self.content.issues_folder_filter = None;
        self.content.issues_severity_filter = None;
        self.content.issues_category_filter = None;
        cx.notify();
    }

    fn default_tab_for(&self, storage: &Storage) -> SettingsTab {
        let corrupted = self.content.checks.model == VerifyState::Corrupted;
        if storage.model == ModelStatus::Installed && !corrupted {
            SettingsTab::Folders
        } else {
            SettingsTab::Model
        }
    }

    fn resolved_tab(&self, storage: &Storage) -> SettingsTab {
        if let Some(tab) = self.content.settings_tab {
            return tab;
        }
        if self.content.checks.model == VerifyState::Corrupted {
            return SettingsTab::Model;
        }
        self.content
            .initial_settings_tab
            .unwrap_or_else(|| self.default_tab_for(storage))
    }

    fn apply_loaded_storage(&mut self, storage: Storage, cx: &mut Context<Self>) {
        self.content.installed = storage.model == ModelStatus::Installed;
        self.content.media_installed =
            self.content.installed && storage.media == ModelStatus::Installed;
        if self.content.initial_settings_tab.is_none() {
            self.content.initial_settings_tab = Some(self.default_tab_for(&storage));
        }
        self.emit_model_state(cx);
        let read = self.content.settings.replace(Settings::Storage(storage));
        if matches!(read, Some(Settings::ReadingStale)) {
            self.refresh_storage_quiet(cx);
        }
    }

    fn verify_installed_asset(&mut self, is_media: bool, cx: &mut Context<Self>) {
        let Some(dir) = self.content.store.clone() else {
            return;
        };
        let profile = self.content.search_settings.profile;
        let cancel = self.content.checks.start(is_media);
        cx.notify();
        let bg_cancel = Arc::clone(&cancel);
        let task = cx.background_spawn(async move {
            if is_media {
                search::verify_media(&dir, profile, &bg_cancel)
            } else {
                search::verify_model(&dir, profile, &bg_cancel)
            }
        });
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            let _alive = this.update(cx, |this, cx| {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                this.content.checks.running = None;
                *this.content.checks.of(is_media) = match outcome {
                    Ok(true) => VerifyState::Verified,
                    Ok(false) => VerifyState::Corrupted,
                    Err(err) => VerifyState::Error(format!("{err:#}")),
                };
                cx.notify();
            });
        })
        .detach();
    }

    /// Switches the active `EmbeddingGemma` 2 precision profile, unloads any
    /// resident worker, persists the selection, and reloads Index Settings.
    pub(super) fn select_model_profile(&mut self, profile: ModelProfile, cx: &mut Context<Self>) {
        if self.content.search_settings.profile == profile {
            return;
        }
        self.content.stop_download();
        let barrier = Self::stop_search(cx);
        self.reset_library_for_profile_switch();
        for is_media in [false, true] {
            self.content.checks.forget(is_media);
        }
        self.content.search_settings.profile = profile;
        self.content.configured_profile = Some(profile);
        self.content.read_installed();
        self.state.update(cx, |_, cx| cx.notify());
        self.emit_model_state(cx);
        cx.emit(super::IndexEvent::Reconciled(
            search::library::ReconcileDelta::ReloadAll,
        ));
        self.reload_after_settings_change(barrier, cx);
    }

    /// Switches hardware compute (`Auto (GPU)` / `CPU`) without invalidating
    /// folder indexes: GPU and CPU share identical vector namespaces.
    pub(super) fn select_compute_mode(&mut self, compute: ComputeMode, cx: &mut Context<Self>) {
        if self.content.search_settings.compute == compute {
            return;
        }
        let barrier = Self::stop_search(cx);
        self.stop_active_library();
        self.content.search_settings.compute = compute;
        self.state.update(cx, |_, cx| cx.notify());
        self.emit_model_state(cx);
        self.reload_after_settings_change(barrier, cx);
    }

    pub(crate) fn select_indexing_resources(
        &mut self,
        resources: IndexingResources,
        cx: &mut Context<Self>,
    ) {
        if self.content.search_settings.resources == resources {
            return;
        }
        let barrier = Self::stop_search(cx);
        self.stop_active_library();
        self.content.search_settings.resources = resources;
        self.state.update(cx, |_, cx| cx.notify());
        self.emit_model_state(cx);
        self.reload_after_settings_change(barrier, cx);
    }

    /// Switches vision soft-token detail (`Fast` / `Balanced` / `Detailed`),
    /// restarting the worker and re-queuing folders so only affected media
    /// re-encodes while text and audio stay cached.
    pub(super) fn select_vision_detail(&mut self, detail: VisionDetail, cx: &mut Context<Self>) {
        if self.content.search_settings.vision_detail == detail {
            return;
        }
        let barrier = Self::stop_search(cx);
        self.content.search_settings.vision_detail = detail;
        self.requeue_library_for_settings();
        self.state.update(cx, |_, cx| cx.notify());
        self.emit_model_state(cx);
        self.reload_after_settings_change(barrier, cx);
    }

    /// Toggles multimodal media indexing (images, audio, and video).
    pub(super) fn set_media_indexing(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.content.search_settings.media_enabled == enabled {
            return;
        }
        let barrier = Self::stop_search(cx);
        self.content.search_settings.media_enabled = enabled;
        self.requeue_library_for_settings();
        self.state.update(cx, |_, cx| cx.notify());
        self.emit_model_state(cx);
        self.reload_after_settings_change(barrier, cx);
    }

    fn reload_after_settings_change(
        &mut self,
        barrier: super::WorkerBarrier,
        cx: &mut Context<Self>,
    ) {
        let Some(dir) = self.content.store.clone() else {
            cx.notify();
            return;
        };
        self.content.library.begin_reload();
        let settings = self.content.search_settings;
        let thumb_dir = self.content.thumbnail_cache_dir.clone();
        let changes = Arc::clone(&self.content.settings_changes);
        let change = changes.fetch_add(1, Ordering::Relaxed) + 1;
        self.content.settings_generation += 1;
        let generation = self.content.settings_generation;
        if self.content.settings.is_some() {
            self.content.settings = Some(Settings::Reading);
        }
        cx.notify();

        let task = cx.background_spawn(async move {
            barrier.wait_all();
            if changes.load(Ordering::Relaxed) == change {
                search::unload_replaced(&dir, settings);
            }
            Storage::read(&dir, settings, thumb_dir.as_deref())
        });
        cx.spawn(async move |this, cx| {
            let storage = task.await;
            let _alive = this.update(cx, |this, cx| {
                this.content.library.end_reload();
                this.schedule_library(cx);
                if this.content.settings.is_none() || this.content.settings_generation != generation
                {
                    return;
                }
                match storage {
                    Ok(storage) => this.apply_loaded_storage(storage, cx),
                    Err(e) => this.content.settings = Some(Settings::Error(e.to_string())),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn refresh_storage_quiet(&mut self, cx: &mut Context<Self>) {
        if self.content.settings.is_none() || self.content.library.is_removing() {
            return;
        }
        if let Some(settings @ (Settings::Reading | Settings::ReadingStale)) =
            &mut self.content.settings
        {
            *settings = Settings::ReadingStale;
            return;
        }
        let Some(dir) = self.content.store.clone() else {
            return;
        };
        let settings = self.content.search_settings;
        let thumb_dir = self.content.thumbnail_cache_dir.clone();
        self.content.settings_generation += 1;
        let generation = self.content.settings_generation;
        let task =
            cx.background_spawn(async move { Storage::read(&dir, settings, thumb_dir.as_deref()) });
        cx.spawn(async move |this, cx| {
            let storage = task.await;
            let _alive = this.update(cx, |this, cx| {
                if this.content.settings.is_none()
                    || this.content.settings_generation != generation
                    || this.content.library.is_removing()
                {
                    return;
                }
                if let Ok(storage) = storage {
                    this.apply_loaded_storage(storage, cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn storage_operation(&mut self, remove: Option<Remove>, cx: &mut Context<Self>) {
        let Some(dir) = self.content.store.clone() else {
            self.content.settings = Some(Settings::Error(
                "Local search storage is unavailable".into(),
            ));
            cx.notify();
            return;
        };
        if remove.is_none() && self.content.library.is_removing() {
            self.content.settings = Some(Settings::Reading);
            cx.notify();
            return;
        }
        match &remove {
            Some(Remove::Model) => self.content.checks.let_go_of(false),
            Some(Remove::Media) => self.content.checks.let_go_of(true),
            _ => {}
        }
        let settings = self.content.search_settings;
        let profile = settings.profile;
        let thumb_dir = self.content.thumbnail_cache_dir.clone();
        let mut barrier = super::WorkerBarrier::sealed();
        if let Some(action) = &remove
            && !matches!(action, Remove::Thumbnails)
        {
            // An index holds no model file: a download goes on beside it.
            if !matches!(action, Remove::Index(_)) {
                self.content.stop_download();
            }
            if matches!(action, Remove::Model | Remove::Media | Remove::Index(_)) {
                barrier = Self::stop_search(cx);
            }
            if !matches!(action, Remove::Index(_)) {
                for done in self.content.downloads_in_the_way_of(None) {
                    barrier.register(done);
                }
            }
            if self.suspend_for_removal(action) {
                self.content.settings = Some(Settings::Reading);
                cx.notify();
                return;
            }
        }
        let action = remove.clone();
        self.content.settings_generation += 1;
        let generation = self.content.settings_generation;
        self.content.settings = Some(Settings::Reading);
        cx.notify();
        let task = cx.background_spawn(async move {
            barrier.wait_all();
            match remove {
                Some(Remove::Model) => search::remove_model(&dir, profile)?,
                Some(Remove::Media) => search::remove_media(&dir, profile)?,
                Some(Remove::Index(path)) => search::delete_index(&path)?,
                Some(Remove::Partial) => search::discard(&dir, profile)?,
                Some(Remove::MediaPartial) => search::discard_media(&dir, profile)?,
                Some(Remove::Thumbnails) => {
                    if let Some(thumb_dir) = &thumb_dir {
                        disk_cache::clear(thumb_dir)?;
                    }
                }
                None => {}
            }
            Storage::read(&dir, settings, thumb_dir.as_deref())
        });
        cx.spawn(async move |this, cx| {
            let storage = task.await;
            let _alive = this.update(cx, |this, cx| {
                if let Some(action) = &action
                    && !matches!(action, Remove::Thumbnails)
                {
                    this.removal_finished(action, storage.is_ok());
                    this.emit_model_state(cx);
                    if matches!(action, Remove::Index(_)) && storage.is_ok() {
                        cx.emit(super::IndexEvent::Reconciled(
                            search::library::ReconcileDelta::ReloadAll,
                        ));
                    }
                    this.next_removal_or_index(cx);
                }
                if this.content.settings.is_none() || this.content.settings_generation != generation
                {
                    return;
                }
                match storage {
                    Ok(storage) => this.apply_loaded_storage(storage, cx),
                    Err(e) => this.content.settings = Some(Settings::Error(e.to_string())),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn confirm_remove(
        panel: &Entity<Self>,
        action: Remove,
        label: &str,
        bytes: u64,
        id: impl Into<gpui_kit::ElementId>,
    ) -> Button {
        let title = if bytes > 0 {
            format!("{label} ({})?", explorer::format_size(bytes))
        } else {
            format!("{label}?")
        };
        let panel = panel.clone();
        Button::new(id)
            .ghost()
            .small()
            .label(format!("{label}…"))
            .on_click(move |_, window, cx| {
                open_confirm_dialog(panel.clone(), action.clone(), title.clone(), window, cx);
            })
    }

    fn storage_controls(
        &self,
        panel: &Entity<Self>,
        storage: &Storage,
        body_height: Pixels,
        issues_scroll: &UniformListScrollHandle,
        cx: &App,
    ) -> AnyElement {
        let installed = storage.model == ModelStatus::Installed;
        let active_tab = self.resolved_tab(storage);
        let issues_summary = self.total_issue_counts(&storage.indexes, installed);
        let theme = cx.theme();

        let tab_panel = panel.clone();
        let mut issues_tab = Tab::new().label("Issues").aria_label("Issues");
        if !issues_summary.is_empty() {
            let badge_color = if issues_summary.errors > 0 {
                theme.danger
            } else {
                theme.warning
            };
            issues_tab = issues_tab.suffix(
                div()
                    .px_1p5()
                    .py(px(1.))
                    .rounded_full()
                    .bg(badge_color.opacity(0.14))
                    .text_size(px(10.))
                    .font_weight(FontWeight::MEDIUM)
                    .font_features(TABULAR_FIGURES.clone())
                    .text_color(badge_color)
                    .child(grouped(issues_summary.total())),
            );
        }

        let tabs = TabBar::new("index-settings-tabs")
            .segmented()
            .small()
            .selected_index(active_tab.index())
            .child(Tab::new().label("Folders").aria_label("Folders"))
            .child(issues_tab)
            .child(
                Tab::new()
                    .label("Model & Cache")
                    .aria_label("Model & Cache"),
            )
            .on_click(move |ix, _, cx| {
                let next = SettingsTab::from_index(*ix);
                tab_panel.update(cx, |this, cx| this.select_settings_tab(next, cx));
            });

        let header = h_flex()
            .w_full()
            .items_center()
            .justify_between()
            .gap_3()
            .pb_2p5()
            .border_b_1()
            .border_color(theme.border)
            .child(tabs)
            .child(self.automatic_control(panel));

        let body = match active_tab {
            SettingsTab::Folders => self.render_folders_tab(panel, &storage.indexes, installed, cx),
            SettingsTab::Issues => self.render_issues_tab(panel, storage, issues_scroll, cx),
            SettingsTab::Model => self.render_model_tab(panel, storage, cx),
        };

        v_flex()
            .id("search-storage")
            .test_support()
            .w_full()
            .h(body_height)
            .min_h_0()
            .gap_2p5()
            .text_sm()
            .child(header)
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(body),
            )
            .into_any_element()
    }

    fn render_model_tab(&self, panel: &Entity<Self>, storage: &Storage, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let settings = storage.settings;
        let show_media_row = storage.model == ModelStatus::Installed
            && (settings.media_enabled
                || storage.media != ModelStatus::Missing
                || storage.media_partial > 0);
        let has_cache_card = storage.thumbnails.is_some() || storage.log.is_some();

        let model_card = v_flex()
            .w_full()
            .px_3()
            .py_2()
            .gap_1p5()
            .rounded(theme.radius_lg)
            .bg(theme.secondary)
            .border_1()
            .border_color(theme.border)
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .child("Local model"),
            )
            .child(Self::setting_row(
                "Model",
                Self::profile_switcher(panel, settings.profile),
                cx,
            ))
            .child(Self::setting_row(
                "Compute",
                Self::compute_switcher(panel, settings.compute),
                cx,
            ))
            .child(Self::setting_row(
                "Resources",
                Self::resources_switcher(panel, settings.resources),
                cx,
            ))
            .child(Self::setting_row(
                "Image detail",
                Self::vision_switcher(panel, settings.vision_detail),
                cx,
            ))
            .child(Self::media_toggle(panel, settings.media_enabled))
            .child(
                v_flex()
                    .gap_1p5()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(self.model_controls(panel, storage, cx))
                    .children(show_media_row.then(|| self.media_controls(panel, storage, cx))),
            );

        let mut list = v_flex()
            .id("index-model-scroll")
            .size_full()
            .min_h_0()
            .overflow_y_scrollbar()
            .pr_1()
            .gap_2()
            .child(model_card);

        if has_cache_card {
            let mut card = v_flex()
                .w_full()
                .px_3()
                .py_2()
                .gap_1p5()
                .rounded(theme.radius_lg)
                .bg(theme.secondary)
                .border_1()
                .border_color(theme.border)
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.muted_foreground)
                        .child("Cache & diagnostics"),
                );
            if let Some(bytes) = storage.thumbnails {
                card = card.child(Self::thumbnail_controls(panel, bytes, cx));
            }
            if let Some(path) = storage.log.clone() {
                card = card.child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(div().text_sm().child("Diagnostic log"))
                        .child(
                            Button::new("search-diagnostics")
                                .small()
                                .ghost()
                                .label(crate::menus::REVEAL_DIAGNOSTIC_LOG)
                                .on_click(move |_, _, cx| cx.reveal_path(&path)),
                        ),
                );
            }
            list = list.child(card);
        }

        list.into_any_element()
    }

    fn setting_row(label: &'static str, control: AnyElement, cx: &App) -> AnyElement {
        h_flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(label),
            )
            .child(control)
            .into_any_element()
    }

    fn profile_switcher(panel: &Entity<Self>, active: ModelProfile) -> AnyElement {
        let buttons = ModelProfile::ALL.map(|profile| {
            let id = match profile {
                ModelProfile::CompactQ4 => "profile-compact-q4",
                ModelProfile::BalancedQ8 => "profile-balanced-q8",
                ModelProfile::FullBf16 => "profile-full-bf16",
            };
            let switch_panel = panel.clone();
            Button::new(id)
                .label(profile.label())
                .selected(profile == active)
                .on_click(move |_, _, cx| {
                    switch_panel.update(cx, |this, cx| {
                        this.select_model_profile(profile, cx);
                    });
                })
        });
        ButtonGroup::new("model-profile")
            .small()
            .compact()
            .children(buttons)
            .into_any_element()
    }

    fn compute_switcher(panel: &Entity<Self>, active: ComputeMode) -> AnyElement {
        let buttons = ComputeMode::ALL.map(|mode| {
            let id = match mode {
                ComputeMode::Auto => "compute-auto",
                ComputeMode::Cpu => "compute-cpu",
            };
            let switch_panel = panel.clone();
            Button::new(id)
                .label(mode.label())
                .selected(mode == active)
                .on_click(move |_, _, cx| {
                    switch_panel.update(cx, |this, cx| {
                        this.select_compute_mode(mode, cx);
                    });
                })
        });
        ButtonGroup::new("compute-mode")
            .small()
            .compact()
            .children(buttons)
            .into_any_element()
    }

    fn resources_switcher(panel: &Entity<Self>, active: IndexingResources) -> AnyElement {
        let buttons = IndexingResources::ALL.map(|resources| {
            let id = match resources {
                IndexingResources::Low => "resources-low",
                IndexingResources::Balanced => "resources-balanced",
                IndexingResources::Max => "resources-max",
            };
            let switch_panel = panel.clone();
            Button::new(id)
                .label(resources.label())
                .selected(resources == active)
                .on_click(move |_, _, cx| {
                    switch_panel.update(cx, |this, cx| {
                        this.select_indexing_resources(resources, cx);
                    });
                })
        });
        ButtonGroup::new("indexing-resources")
            .small()
            .compact()
            .children(buttons)
            .into_any_element()
    }

    fn vision_switcher(panel: &Entity<Self>, active: VisionDetail) -> AnyElement {
        let buttons = VisionDetail::ALL.map(|detail| {
            let id = match detail {
                VisionDetail::Fast => "vision-fast",
                VisionDetail::Balanced => "vision-balanced",
                VisionDetail::Detailed => "vision-detailed",
            };
            let switch_panel = panel.clone();
            Button::new(id)
                .label(detail.label())
                .selected(detail == active)
                .on_click(move |_, _, cx| {
                    switch_panel.update(cx, |this, cx| {
                        this.select_vision_detail(detail, cx);
                    });
                })
        });
        ButtonGroup::new("vision-detail")
            .small()
            .compact()
            .children(buttons)
            .into_any_element()
    }

    fn media_toggle(panel: &Entity<Self>, enabled: bool) -> AnyElement {
        let panel = panel.clone();
        Switch::new("media-indexing-toggle")
            .small()
            .checked(enabled)
            .label("Images, audio & video")
            .on_change(move |checked, _, cx| {
                panel.update(cx, |this, cx| this.set_media_indexing(*checked, cx));
            })
            .into_any_element()
    }

    fn thumbnail_controls(panel: &Entity<Self>, bytes: u64, cx: &App) -> AnyElement {
        let detail = if bytes == 0 {
            "Empty".to_owned()
        } else {
            explorer::format_size(bytes)
        };
        let action = if bytes > 0 {
            Self::confirm_remove(
                panel,
                Remove::Thumbnails,
                "Clear Thumbnail Cache",
                bytes,
                "clear-thumbnails",
            )
        } else {
            Button::new("clear-thumbnails")
                .ghost()
                .small()
                .disabled(true)
                .label("Clear Thumbnail Cache")
        };
        h_flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .gap_0p5()
                    .child("Cached thumbnails")
                    .child(
                        div()
                            .text_xs()
                            .font_features(TABULAR_FIGURES.clone())
                            .text_color(cx.theme().muted_foreground)
                            .child(detail),
                    ),
            )
            .child(action)
            .into_any_element()
    }

    fn file_status(id: &'static str, status: String, color: Hsla) -> impl IntoElement {
        div()
            .id(id)
            .test_support()
            .role(Role::Status)
            .aria_label(status.clone())
            .text_xs()
            .font_features(TABULAR_FIGURES.clone())
            .text_color(color)
            .child(status)
    }

    fn model_controls(&self, panel: &Entity<Self>, storage: &Storage, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let profile = storage.settings.profile;
        let core_bytes = search::core_total(profile);
        let downloading = self.content.is_downloading_core(profile);
        let download_err = self.content.download_error_for_core(profile);
        let media_active =
            storage.settings.media_enabled && storage.media == ModelStatus::Installed;
        let installed_bytes = core_bytes;
        let download_bytes = search::total(
            profile,
            storage.settings.media_enabled && storage.media != ModelStatus::Installed,
        );
        let active_modalities = if media_active {
            "Text, Images, Audio, Video"
        } else {
            "Text only"
        };
        let planned_modalities = if storage.settings.media_enabled {
            "Text, Images, Audio, Video"
        } else {
            "Text only"
        };
        let (detail, detail_color) = if downloading {
            ("Downloading…".to_owned(), theme.muted_foreground)
        } else if let Some(err) = download_err {
            (err.to_owned(), theme.danger)
        } else {
            match storage.model {
                ModelStatus::Installed => match &self.content.checks.model {
                    VerifyState::Corrupted => (
                        "Checksum mismatch — repair required".to_owned(),
                        theme.warning,
                    ),
                    VerifyState::Error(err) => (err.clone(), theme.warning),
                    VerifyState::Verified => (
                        format!(
                            "Installed · {} · {active_modalities} · Verified",
                            explorer::format_size(installed_bytes)
                        ),
                        theme.muted_foreground,
                    ),
                    VerifyState::Verifying => {
                        ("Verifying model…".to_owned(), theme.muted_foreground)
                    }
                    VerifyState::Idle => (
                        format!(
                            "Installed · {} · {active_modalities}",
                            explorer::format_size(installed_bytes)
                        ),
                        theme.muted_foreground,
                    ),
                },
                ModelStatus::Damaged => ("Model files incomplete or damaged".into(), theme.warning),
                ModelStatus::Missing => (
                    format!(
                        "{} download · {planned_modalities}",
                        explorer::format_size(download_bytes)
                    ),
                    theme.muted_foreground,
                ),
            }
        };
        let actions = self.model_actions(panel, storage, core_bytes, downloading);
        h_flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .gap_0p5()
                    .child(format!("EmbeddingGemma 2 · {}", profile.label()))
                    .child(Self::file_status("model-status", detail, detail_color)),
            )
            .child(actions)
            .into_any_element()
    }

    fn close_and_download_button(
        &self,
        panel: &Entity<Self>,
        id: &'static str,
        label: &'static str,
        start: fn(&mut Self, &mut Context<Self>),
    ) -> Button {
        let panel = panel.clone();
        Button::new(id)
            .small()
            .label(label)
            .disabled(self.content.is_downloading())
            .on_click(move |_, window, cx| {
                panel.update(cx, |this, cx| {
                    this.close_settings(cx);
                    start(this, cx);
                });
                window.close_dialog(cx);
            })
    }

    fn repair_button(&self, panel: &Entity<Self>, is_media: bool) -> Button {
        let (id, label, start): (_, _, fn(&mut Self, &mut Context<Self>)) = if is_media {
            (
                "repair-media",
                "Repair Media Encoder",
                Self::start_media_repair,
            )
        } else {
            ("repair-model", "Repair Model", Self::start_model_repair)
        };
        self.close_and_download_button(panel, id, label, start)
            .primary()
    }

    fn verify_or_repair_button(
        &self,
        panel: &Entity<Self>,
        state: &VerifyState,
        is_media: bool,
    ) -> Option<Button> {
        let verify = Button::new(if is_media {
            "verify-media"
        } else {
            "verify-model"
        })
        .ghost()
        .small();
        match state {
            VerifyState::Corrupted => Some(self.repair_button(panel, is_media)),
            VerifyState::Verifying => Some(verify.disabled(true).label("Verifying…")),
            VerifyState::Idle | VerifyState::Error(_) => {
                let verify_panel = panel.clone();
                Some(verify.label("Verify").on_click(move |_, _, cx| {
                    verify_panel.update(cx, |this, cx| {
                        this.verify_installed_asset(is_media, cx);
                    });
                }))
            }
            VerifyState::Verified => None,
        }
    }

    fn pause_download_button(panel: &Entity<Self>, id: &'static str) -> Button {
        let pause_panel = panel.clone();
        Button::new(id)
            .small()
            .outline()
            .label("Pause")
            .on_click(move |_, _, cx| {
                pause_panel.update(cx, Self::cancel_model_download);
            })
    }

    fn model_actions(
        &self,
        panel: &Entity<Self>,
        storage: &Storage,
        core_bytes: u64,
        downloading: bool,
    ) -> AnyElement {
        let mut actions = h_flex().items_center().gap_2().flex_wrap();
        if downloading {
            return actions
                .child(Self::pause_download_button(panel, "pause-model-download"))
                .into_any_element();
        }
        match storage.model {
            ModelStatus::Installed => {
                actions = actions
                    .children(self.verify_or_repair_button(
                        panel,
                        &self.content.checks.model,
                        false,
                    ))
                    .child(Self::confirm_remove(
                        panel,
                        Remove::Model,
                        "Remove Model",
                        core_bytes,
                        "remove-model",
                    ));
            }
            ModelStatus::Damaged => {
                actions =
                    actions
                        .child(self.repair_button(panel, false))
                        .child(Self::confirm_remove(
                            panel,
                            Remove::Model,
                            "Remove Damaged Files",
                            0,
                            "remove-model",
                        ));
            }
            ModelStatus::Missing => {
                let label = if storage.partial == 0 {
                    "Download Model"
                } else {
                    "Resume Download"
                };
                let start = Self::start_model_download;
                actions = actions.child(
                    self.close_and_download_button(panel, "search-start", label, start)
                        .primary(),
                );
                if storage.partial > 0 {
                    actions = actions.child(Self::confirm_remove(
                        panel,
                        Remove::Partial,
                        "Discard Download",
                        storage.partial,
                        "discard-part",
                    ));
                }
            }
        }
        actions.into_any_element()
    }

    fn media_actions(
        &self,
        panel: &Entity<Self>,
        storage: &Storage,
        total: u64,
        downloading: bool,
    ) -> AnyElement {
        let mut actions = h_flex().items_center().gap_2().flex_wrap();
        if downloading {
            return actions
                .child(Self::pause_download_button(panel, "pause-media-download"))
                .into_any_element();
        }
        match storage.media {
            ModelStatus::Installed => {
                actions = actions
                    .children(self.verify_or_repair_button(panel, &self.content.checks.media, true))
                    .child(Self::confirm_remove(
                        panel,
                        Remove::Media,
                        "Remove Media Encoder",
                        total,
                        "remove-media",
                    ));
            }
            ModelStatus::Damaged => {
                actions =
                    actions
                        .child(self.repair_button(panel, true))
                        .child(Self::confirm_remove(
                            panel,
                            Remove::Media,
                            "Remove Damaged Files",
                            0,
                            "remove-media",
                        ));
            }
            ModelStatus::Missing => {
                let label = if storage.media_partial == 0 {
                    "Download Media Encoder"
                } else {
                    "Resume Download"
                };
                let start = Self::start_media_download;
                actions = actions.child(
                    self.close_and_download_button(panel, "download-media", label, start)
                        .ghost(),
                );
                if storage.media_partial > 0 {
                    actions = actions.child(Self::confirm_remove(
                        panel,
                        Remove::MediaPartial,
                        "Discard Download",
                        storage.media_partial,
                        "discard-media-part",
                    ));
                }
            }
        }
        actions.into_any_element()
    }

    fn media_controls(&self, panel: &Entity<Self>, storage: &Storage, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let profile = storage.settings.profile;
        let total = search::media_total(profile);
        let downloading = self.content.is_downloading_media(profile);
        let download_err = self.content.download_error_for_media(profile);
        let (detail, detail_color) = if downloading {
            ("Downloading…".to_owned(), theme.muted_foreground)
        } else if let Some(err) = download_err {
            (err.to_owned(), theme.danger)
        } else {
            match storage.media {
                ModelStatus::Installed => match &self.content.checks.media {
                    VerifyState::Corrupted => (
                        "Checksum mismatch — repair required".to_owned(),
                        theme.warning,
                    ),
                    VerifyState::Error(err) => (err.clone(), theme.warning),
                    VerifyState::Verified => (
                        format!("Installed · {} · Verified", explorer::format_size(total)),
                        theme.muted_foreground,
                    ),
                    VerifyState::Verifying => (
                        "Verifying media encoder…".to_owned(),
                        theme.muted_foreground,
                    ),
                    VerifyState::Idle => (
                        format!("Installed · {}", explorer::format_size(total)),
                        theme.muted_foreground,
                    ),
                },
                ModelStatus::Damaged => {
                    ("Media encoder incomplete or damaged".into(), theme.warning)
                }
                ModelStatus::Missing => (
                    format!("{} download", explorer::format_size(total)),
                    theme.muted_foreground,
                ),
            }
        };
        let actions = self.media_actions(panel, storage, total, downloading);
        h_flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .gap_0p5()
                    .child("Media Encoder")
                    .child(Self::file_status("media-status", detail, detail_color)),
            )
            .child(actions)
            .into_any_element()
    }
}

/// Opens a native confirmation `AlertDialog` above the current window/dialog
/// before running a destructive removal on the background executor.
pub(super) fn open_confirm_dialog(
    panel: Entity<ExplorerPanel>,
    action: Remove,
    title: String,
    window: &mut Window,
    cx: &mut App,
) {
    let (description, ok_text): (&'static str, &'static str) = match action {
        Remove::Model => (
            "Semantic search needs the model downloaded again. Folder indexes are kept.",
            "Remove",
        ),
        Remove::Media => (
            "Image, audio, and video indexing will require downloading the media encoder again.",
            "Remove",
        ),
        Remove::Index(_) => (
            "Automatic indexing resumes when this folder is reopened.",
            "Delete",
        ),
        Remove::Partial | Remove::MediaPartial => {
            ("Saved download progress will be discarded.", "Discard")
        }
        Remove::Thumbnails => ("Thumbnails regenerate when folders are browsed.", "Clear"),
    };
    window.open_alert_dialog(cx, move |alert, _, _| {
        let panel = panel.clone();
        let action = action.clone();
        alert
            .confirm()
            .centered()
            .entrance(DialogEntrance::None)
            .title(title.clone())
            .description(description)
            .ok_text(ok_text)
            .ok_variant(ButtonVariant::Danger)
            .cancel_text("Cancel")
            .on_ok(move |_, _, cx| {
                panel.update(cx, |this, cx| {
                    this.storage_operation(Some(action.clone()), cx);
                });
                true
            })
    });
}

#[cfg(test)]
mod tests {
    use gpui_kit::TestAppContext;
    use gpui_kit::test::TestWindowExt as _;

    use super::super::tests::{MEDIA, MODEL_AND_MEDIA, Opened, REPAIR, download_nothing};
    use super::*;

    type Cause = fn(&mut ExplorerPanel, &Path, &mut Context<ExplorerPanel>);

    fn shown(panel: &mut ExplorerPanel) -> &mut Storage {
        match &mut panel.content.settings {
            Some(Settings::Storage(storage)) => storage,
            _ => panic!("Index Settings holds what it read"),
        }
    }

    fn open_settings(app: &Opened, cx: &mut TestAppContext) {
        cx.update_window(app.handle, |_, window, cx| {
            window.render_frame(cx);
            window.click("index-settings", cx);
        })
        .unwrap();
        cx.run_until_parked();
        app.render(cx);
    }

    #[gpui_kit::test]
    fn index_settings_follow_a_download_that_ends_or_pauses(cx: &mut TestAppContext) {
        let app = Opened::downloading(cx, MODEL_AND_MEDIA);
        open_settings(&app, cx);
        app.panel.update(cx, |panel, cx| {
            panel.content.library.paused = true;
            assert_eq!(shown(panel).model, ModelStatus::Missing);
            app.install_model();
            let generation = panel.content.download_generation;
            panel.download_event(generation, Ok(None), cx);
        });
        cx.run_until_parked();
        app.panel.update(cx, |panel, _| {
            assert_eq!(shown(panel).model, ModelStatus::Installed);
        });

        let app = Opened::downloading(cx, MODEL_AND_MEDIA);
        open_settings(&app, cx);
        app.panel.update(cx, |panel, cx| {
            assert_eq!(shown(panel).partial, 0);
            let partial = app.store.path().join("gguf-q8-6ea3e3a3.partial");
            std::fs::create_dir(&partial).unwrap();
            std::fs::write(partial.join("embeddinggemma-2-Q8_0.gguf.part"), "123").unwrap();
            panel.cancel_model_download(cx);
        });
        cx.run_until_parked();
        app.panel
            .update(cx, |panel, _| assert_eq!(shown(panel).partial, 3));
    }

    #[gpui_kit::test]
    fn a_model_has_one_size_before_and_after_its_download(cx: &mut TestAppContext) {
        let app = Opened::new(cx);
        app.panel.update(cx, |panel, _| {
            panel.content.search_settings.media_enabled = false;
        });
        let status = |app: &Opened, cx: &mut TestAppContext| {
            app.panel
                .update(cx, |panel, cx| panel.storage_operation(None, cx));
            cx.run_until_parked();
            cx.update_window(app.handle, |_, window, cx| {
                window.render_frame(cx);
                window.find("model-status").label().map(str::to_owned)
            })
            .unwrap()
        };
        open_settings(&app, cx);
        let before = "295.5 MB download · Text only";
        assert_eq!(status(&app, cx).as_deref(), Some(before));
        app.install_model();
        let after = "Installed · 295.5 MB · Text only";
        assert_eq!(status(&app, cx).as_deref(), Some(after));
    }

    #[gpui_kit::test]
    fn installed_model_size_does_not_double_count_media_encoder(cx: &mut TestAppContext) {
        let app = Opened::new(cx);
        app.install_model();
        app.install_media_encoder();
        open_settings(&app, cx);
        cx.update_window(app.handle, |_, window, cx| {
            window.within("index-settings-tabs").click(2usize, cx);
            window.render_frame(cx);
            assert_eq!(
                window.find("model-status").label(),
                Some("Installed · 295.5 MB · Text, Images, Audio, Video")
            );
            assert_eq!(
                window.find("media-status").label(),
                Some("Installed · 529.1 MB")
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn one_model_file_is_verified_at_a_time(cx: &mut TestAppContext) {
        let app = Opened::new(cx);
        app.install_model();
        app.install_media_encoder();
        open_settings(&app, cx);
        app.panel.update(cx, |panel, cx| {
            panel.verify_installed_asset(false, cx);
            assert_eq!(*check_of(panel, false), VerifyState::Verifying);
            panel.verify_installed_asset(true, cx);
            assert_eq!(*check_of(panel, false), VerifyState::Idle);
            assert_eq!(*check_of(panel, true), VerifyState::Verifying);

            let hashing = panel.content.checks.running.clone().unwrap();
            panel.storage_operation(Some(Remove::Media), cx);
            assert!(hashing.load(Ordering::Relaxed), "its file is going");
        });
    }

    #[gpui_kit::test]
    fn a_check_of_a_file_outlives_the_end_of_an_indexing_pass(cx: &mut TestAppContext) {
        let app = Opened::new(cx);
        app.install_model();
        open_settings(&app, cx);
        app.panel.update(cx, |panel, cx| {
            *check_of(panel, false) = VerifyState::Corrupted;
            panel.verify_installed_asset(true, cx);
            panel.refresh_storage_quiet(cx);
        });
        cx.run_until_parked();
        app.panel.update(cx, |panel, _| {
            assert_eq!(*check_of(panel, false), VerifyState::Corrupted);
            assert_eq!(*check_of(panel, true), VerifyState::Corrupted);
        });
    }

    #[gpui_kit::test]
    fn a_pass_that_ends_during_a_read_leaves_the_read_to_finish(cx: &mut TestAppContext) {
        let app = Opened::new(cx);
        open_settings(&app, cx);
        let index = search::index_path(app.store.path(), ModelProfile::default(), app.root());
        let indexes = index.parent().unwrap();
        std::fs::create_dir_all(indexes.parent().unwrap()).unwrap();
        std::fs::write(indexes, "not a folder").unwrap();
        app.panel.update(cx, |panel, cx| {
            panel.storage_operation(Some(Remove::Thumbnails), cx);
            panel.refresh_storage_quiet(cx);
        });
        cx.run_until_parked();
        let reads = app.panel.update(cx, |panel, cx| {
            assert!(matches!(panel.content.settings, Some(Settings::Error(_))));
            std::fs::remove_file(indexes).unwrap();
            panel.storage_operation(None, cx);
            panel.refresh_storage_quiet(cx);
            panel.content.settings_generation
        });
        cx.run_until_parked();
        app.panel.update(cx, |panel, _| {
            assert!(matches!(panel.content.settings, Some(Settings::Storage(_))));
            assert_eq!(panel.content.settings_generation, reads + 1, "read again");
        });
    }

    const fn check_of(panel: &mut ExplorerPanel, media: bool) -> &mut VerifyState {
        panel.content.checks.of(media)
    }

    #[gpui_kit::test]
    fn a_file_found_corrupted_stays_so_until_it_is_replaced(cx: &mut TestAppContext) {
        let app = Opened::new(cx);
        app.install_model();
        app.install_media_encoder();
        app.panel.update(cx, |panel, _| {
            panel.content.library.paused = true;
        });
        open_settings(&app, cx);
        app.panel.update(cx, |panel, _| {
            for media in [false, true] {
                *check_of(panel, media) = VerifyState::Corrupted;
            }
        });
        let index = app.store.path().join("gone.sqlite");
        let causes: [(&str, Cause); 7] = [
            ("thumbnails cleared", |panel, _, cx| {
                panel.storage_operation(Some(Remove::Thumbnails), cx);
            }),
            ("an index deleted", |panel, index, cx| {
                panel.storage_operation(Some(Remove::Index(index.to_owned())), cx);
            }),
            ("a partial download discarded", |panel, _, cx| {
                panel.storage_operation(Some(Remove::Partial), cx);
            }),
            ("opened again", |panel, _, cx| {
                panel.storage_operation(None, cx);
            }),
            ("another setting", |panel, _, cx| {
                panel.select_compute_mode(ComputeMode::Cpu, cx);
            }),
            ("a repair that failed", |panel, _, cx| {
                download_nothing(panel, REPAIR);
                let generation = panel.content.download_generation;
                panel.download_event(generation, Err("offline".into()), cx);
            }),
            ("a repair paused", |panel, _, cx| {
                download_nothing(panel, REPAIR);
                panel.cancel_model_download(cx);
            }),
        ];
        for (cause, act) in causes {
            app.panel.update(cx, |panel, cx| act(panel, &index, cx));
            cx.run_until_parked();
            app.panel.update(cx, |panel, _| {
                for media in [false, true] {
                    let found = check_of(panel, media);
                    assert_eq!(*found, VerifyState::Corrupted, "{cause}, media: {media}");
                }
            });
        }

        app.panel.update(cx, |panel, cx| {
            download_nothing(panel, REPAIR);
            let generation = panel.content.download_generation;
            panel.download_event(generation, Ok(None), cx);
        });
        cx.run_until_parked();
        app.panel.update(cx, |panel, cx| {
            assert_eq!(*check_of(panel, false), VerifyState::Idle, "repaired");
            assert_eq!(*check_of(panel, true), VerifyState::Corrupted);
            panel.storage_operation(Some(Remove::Media), cx);
        });
        cx.run_until_parked();
        app.panel.update(cx, |panel, _| {
            assert_eq!(*check_of(panel, true), VerifyState::Idle, "removed");
        });
    }

    #[gpui_kit::test]
    fn a_setting_changed_and_changed_back_keeps_its_encoder(cx: &mut TestAppContext) {
        let app = Opened::new(cx);
        let settings = app.panel.read_with(cx, |panel, _| panel.search_settings());
        search::pretend_loaded(app.store.path(), settings);
        app.panel.update(cx, |panel, cx| {
            panel.select_compute_mode(ComputeMode::Cpu, cx);
            panel.select_compute_mode(settings.compute, cx);
        });
        cx.run_until_parked();
        assert_eq!(search::unloads(app.store.path(), settings), 0);
        app.panel.update(cx, |panel, cx| {
            panel.select_compute_mode(ComputeMode::Cpu, cx);
        });
        cx.run_until_parked();
        assert_eq!(search::unloads(app.store.path(), settings), 1);
    }

    #[gpui_kit::test]
    fn discarding_waits_for_the_download_it_cancels(cx: &mut TestAppContext) {
        for (kind, remove) in [
            (MODEL_AND_MEDIA, Remove::Partial),
            (MEDIA, Remove::MediaPartial),
            (MEDIA, Remove::Model),
        ] {
            let app = Opened::new(cx);
            app.stalled_download(cx, kind);
            app.panel.update(cx, |panel, cx| {
                panel.content.settings = Some(Settings::Reading);
                panel.storage_operation(Some(remove), cx);
            });
            cx.run_until_parked();
            app.panel.update(cx, |panel, _| {
                assert!(
                    matches!(panel.content.settings, Some(Settings::Storage(_))),
                    "{:?}",
                    match &panel.content.settings {
                        Some(Settings::Error(error)) => error,
                        _ => "still reading",
                    }
                );
            });
        }
    }

    #[gpui_kit::test]
    fn no_repair_is_offered_while_another_file_downloads(cx: &mut TestAppContext) {
        let app = Opened::new(cx);
        app.install_model();
        open_settings(&app, cx);
        let repairable = |app: &Opened, cx: &mut TestAppContext| {
            app.panel.update(cx, |panel, cx| {
                *check_of(panel, false) = VerifyState::Corrupted;
                cx.notify();
            });
            cx.update_window(app.handle, |_, window, cx| {
                window.render_frame(cx);
                window.find("repair-model").disabled() != Some(true)
            })
            .unwrap()
        };
        assert!(repairable(&app, cx));
        app.panel
            .update(cx, |panel, _| download_nothing(panel, MEDIA));
        assert!(!repairable(&app, cx));
    }
}
