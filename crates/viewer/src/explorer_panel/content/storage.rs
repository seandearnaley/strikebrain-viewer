//! Index & model settings, presented in a native GPUI Kit `Dialog` with
//! destructive confirmations in `AlertDialog`. Filesystem work stays on the
//! background executor, including deletion of a large model.
use std::path::{Path, PathBuf};

use gpui_kit::component::WindowExt as _;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogEntrance, DialogFooter};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, StatefulInteractiveElement as _, Styled as _, Subscription,
    TestSupportExt as _, Window, div, px,
};

use super::ExplorerPanel;
use crate::search::{self, ModelStatus};
use crate::stage::gallery::disk_cache;

#[derive(Clone)]
pub(super) enum Remove {
    Model,
    Partial,
    Index(PathBuf),
    Thumbnails,
}

pub(super) enum Settings {
    Reading,
    Storage(Storage),
    Error(String),
}

pub(super) struct Storage {
    model: ModelStatus,
    partial: u64,
    indexes: Vec<search::StoredIndex>,
    log: Option<PathBuf>,
    thumbnails: Option<u64>,
}

impl Storage {
    fn read(dir: &Path, thumb_dir: Option<&Path>) -> anyhow::Result<Self> {
        Ok(Self {
            log: search::diagnostics_path(dir)
                .try_exists()?
                .then(|| search::diagnostics_path(dir)),
            model: search::model_status(dir),
            partial: search::partial_bytes(dir)?,
            indexes: search::catalog(dir)?,
            thumbnails: thumb_dir.map(disk_cache::disk_usage),
        })
    }
}

/// Reactive body rendered inside the native Index Settings `Dialog`. Observing
/// `ExplorerPanel` keeps the dialog live as background reads, deletions and
/// indexing progress complete without reopening the overlay.
struct IndexSettingsView {
    panel: Entity<ExplorerPanel>,
    _observe: Subscription,
}

impl IndexSettingsView {
    fn new(panel: Entity<ExplorerPanel>, cx: &mut Context<Self>) -> Self {
        let observe = cx.observe(&panel, |_, _, cx| cx.notify());
        Self {
            panel,
            _observe: observe,
        }
    }
}

impl Render for IndexSettingsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let panel = self.panel.clone();
        let this = panel.read(cx);
        match this.content.settings.as_ref() {
            Some(Settings::Storage(storage)) => this.storage_controls(&panel, storage, cx),
            Some(Settings::Reading) | None => div()
                .id("search-storage")
                .test_support()
                .py_4()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child("Reading index settings…")
                .into_any_element(),
            Some(Settings::Error(message)) => div()
                .id("search-storage")
                .test_support()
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
        self.storage_operation(None, cx);
        if window.has_active_dialog(cx) {
            return;
        }
        let panel = cx.entity();
        let body = cx.new(|cx| IndexSettingsView::new(panel.clone(), cx));
        let on_close = panel.downgrade();
        let on_done = panel.downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let on_close = on_close.clone();
            let on_done = on_done.clone();
            dialog
                .title("Index Settings")
                .width(px(480.))
                .centered()
                .entrance(DialogEntrance::None)
                .on_close(move |_, _, cx| {
                    let _alive = on_close.update(cx, ExplorerPanel::close_settings);
                })
                .child(body.clone())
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

    fn close_settings(&mut self, cx: &mut Context<Self>) {
        self.content.settings = None;
        cx.notify();
    }

    pub(super) fn storage_operation(&mut self, remove: Option<Remove>, cx: &mut Context<Self>) {
        let Some(dir) = self.content.store.clone() else {
            self.content.settings = Some(Settings::Error(
                "Local search storage is unavailable".into(),
            ));
            cx.notify();
            return;
        };
        let thumb_dir = self.content.thumbnail_cache_dir.clone();
        let mut barrier = super::WorkerBarrier::sealed();
        if let Some(action) = &remove
            && !matches!(action, Remove::Thumbnails)
        {
            self.content.stop_download();
            if matches!(action, Remove::Model | Remove::Index(_)) {
                barrier = Self::stop_search(cx);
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
                Some(Remove::Model) => search::remove_model(&dir)?,
                Some(Remove::Index(path)) => search::delete_index(&path)?,
                Some(Remove::Partial) => search::discard(&dir)?,
                Some(Remove::Thumbnails) => {
                    if let Some(thumb_dir) = &thumb_dir {
                        disk_cache::clear(thumb_dir)?;
                    }
                }
                None => {}
            }
            Storage::read(&dir, thumb_dir.as_deref())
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
                    this.schedule_library(cx);
                }
                if this.content.settings.is_none() || this.content.settings_generation != generation
                {
                    return;
                }
                this.content.settings = Some(match storage {
                    Ok(storage) => {
                        this.content.installed = storage.model == ModelStatus::Installed;
                        this.emit_model_state(cx);
                        Settings::Storage(storage)
                    }
                    Err(e) => Settings::Error(e.to_string()),
                });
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

    fn storage_controls(&self, panel: &Entity<Self>, storage: &Storage, cx: &App) -> AnyElement {
        let installed = storage.model == ModelStatus::Installed;
        let top_row = h_flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(self.automatic_control(panel))
            .children(storage.log.clone().map(|path| {
                Button::new("search-diagnostics")
                    .small()
                    .ghost()
                    .label("Show Diagnostic Log")
                    .tooltip("Local indexing and search activity")
                    .on_click(move |_, _, cx| cx.reveal_path(&path))
            }));

        v_flex()
            .id("search-storage")
            .test_support()
            .max_h(px(420.))
            .overflow_y_scroll()
            .gap_3()
            .text_sm()
            .child(top_row)
            .children(self.source_states(panel, &storage.indexes, installed, cx))
            .child(
                v_flex()
                    .gap_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .pt_3()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("Local model"),
                    )
                    .child(Self::model_controls(panel, storage, cx)),
            )
            .children(storage.thumbnails.map(|bytes| {
                v_flex()
                    .gap_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .pt_3()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("Thumbnail cache"),
                    )
                    .child(Self::thumbnail_controls(panel, bytes, cx))
            }))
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
                            .text_color(cx.theme().muted_foreground)
                            .child(detail),
                    ),
            )
            .child(action)
            .into_any_element()
    }

    fn model_controls(panel: &Entity<Self>, storage: &Storage, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let (detail, detail_color) = match storage.model {
            ModelStatus::Installed => (
                format!("Installed · {}", explorer::format_size(search::total())),
                theme.muted_foreground,
            ),
            ModelStatus::Damaged => ("Model files incomplete or damaged".into(), theme.warning),
            ModelStatus::Missing => (
                format!("{} MB download", search::total().div_ceil(1_000_000)),
                theme.muted_foreground,
            ),
        };
        let mut actions = h_flex().items_center().gap_2().flex_wrap();
        match storage.model {
            ModelStatus::Installed => {
                actions = actions.child(Self::confirm_remove(
                    panel,
                    Remove::Model,
                    "Remove Model",
                    search::total(),
                    "remove-model",
                ));
            }
            ModelStatus::Damaged => {
                let repair_panel = panel.clone();
                actions = actions
                    .child(
                        Button::new("repair-model")
                            .small()
                            .primary()
                            .label("Repair Model")
                            .on_click(move |_, window, cx| {
                                repair_panel.update(cx, |this, cx| {
                                    this.content.settings = None;
                                    this.start_model_download(cx);
                                });
                                window.close_dialog(cx);
                            }),
                    )
                    .child(Self::confirm_remove(
                        panel,
                        Remove::Model,
                        "Remove Damaged Files",
                        0,
                        "remove-model",
                    ));
            }
            ModelStatus::Missing => {
                let start_panel = panel.clone();
                actions = actions.child(
                    Button::new("search-start")
                        .small()
                        .primary()
                        .label(if storage.partial == 0 {
                            "Download Model"
                        } else {
                            "Resume Download"
                        })
                        .on_click(move |_, window, cx| {
                            start_panel.update(cx, |this, cx| {
                                this.content.settings = None;
                                this.start_model_download(cx);
                            });
                            window.close_dialog(cx);
                        }),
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
        h_flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .gap_0p5()
                    .child("EmbeddingGemma 2")
                    .child(div().text_xs().text_color(detail_color).child(detail)),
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
            "Search will need a new download. Folder indexes are kept.",
            "Remove",
        ),
        Remove::Index(_) => (
            "Automatic indexing resumes when this folder is reopened.",
            "Remove",
        ),
        Remove::Partial => ("Saved download progress will be discarded.", "Remove"),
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
