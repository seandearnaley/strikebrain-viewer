//! Storage management is opened explicitly from More. Filesystem work stays
//! on the background executor, including deletion of a large model.
use super::{Content, ExplorerPanel, Phase};
use crate::search;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, AppContext as _, Context, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _,
};
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub(super) enum Remove {
    Model,
    Partial,
    Index(PathBuf),
}

pub(super) enum Settings {
    Reading,
    Storage(Storage),
    Confirm(Remove, String),
    Error(String),
}

pub(super) struct Storage {
    installed: bool,
    partial: u64,
    indexes: Vec<search::StoredIndex>,
    log: Option<PathBuf>,
}

impl Storage {
    fn read(dir: &Path) -> anyhow::Result<Self> {
        Ok(Self {
            log: search::diagnostics_path(dir)
                .try_exists()?
                .then(|| search::diagnostics_path(dir)),
            installed: search::installed(dir),
            partial: search::partial_bytes(dir)?,
            indexes: search::catalog(dir)?,
        })
    }
}

impl ExplorerPanel {
    pub(in crate::explorer_panel) fn managing_storage(&self) -> bool {
        self.content.settings.is_some()
    }

    pub(crate) fn manage_content(&mut self, cx: &mut Context<Self>) {
        self.storage_operation(None, cx);
    }

    pub(super) fn storage_operation(&mut self, remove: Option<Remove>, cx: &mut Context<Self>) {
        let Some(dir) = self.content.store.clone() else {
            self.content.settings = Some(Settings::Error(
                "Local search storage is unavailable".into(),
            ));
            cx.notify();
            return;
        };
        if let Some(action) = &remove {
            self.content.stop();
            self.content.phase = Phase::Idle;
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
            match remove {
                Some(Remove::Model) => search::remove_model(&dir)?,
                Some(Remove::Index(path)) => search::delete_index(&path)?,
                Some(Remove::Partial) => search::discard(&dir)?,
                None => {}
            }
            Storage::read(&dir)
        });
        cx.spawn(async move |this, cx| {
            let storage = task.await;
            let _alive = this.update(cx, |this, cx| {
                if let Some(action) = &action {
                    this.removal_finished(action, storage.is_ok());
                    this.schedule_library(cx);
                }
                if this.content.settings.is_none() || this.content.settings_generation != generation
                {
                    return;
                }
                this.content.settings = Some(match storage {
                    Ok(storage) => {
                        this.content.installed = storage.installed;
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
        action: Remove,
        label: &str,
        bytes: u64,
        id: impl Into<gpui_kit::ElementId>,
        cx: &Context<Self>,
    ) -> Button {
        let title = format!("{label} ({})?", explorer::format_size(bytes));
        Button::new(id)
            .ghost()
            .small()
            .label(format!("{label}…"))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.content.settings = Some(Settings::Confirm(action.clone(), title.clone()));
                cx.notify();
            }))
    }

    pub(super) fn remove_controls(action: &Remove, title: &str, cx: &Context<Self>) -> AnyElement {
        let removal = action.clone();
        v_flex()
            .p_2()
            .gap_1()
            .child(title.to_owned())
            .children(
                matches!(action, Remove::Model)
                    .then_some("Search will need a new download. Folder indexes are kept."),
            )
            .children(
                matches!(action, Remove::Index(_))
                    .then_some("Automatic indexing resumes when this folder is reopened."),
            )
            .child(
                Button::new("confirm-remove")
                    .small()
                    .label("Remove")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.storage_operation(Some(removal.clone()), cx);
                    })),
            )
            .child(
                Button::new("cancel-remove")
                    .small()
                    .ghost()
                    .label("Cancel")
                    .on_click(cx.listener(|this, _, _, cx| this.manage_content(cx))),
            )
            .into_any_element()
    }

    pub(super) fn storage_controls(&self, storage: &Storage, cx: &Context<Self>) -> AnyElement {
        let header = h_flex()
            .justify_between()
            .items_center()
            .child(
                gpui_kit::div()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child("Index Settings"),
            )
            .child(
                Button::new("search-done")
                    .ghost()
                    .small()
                    .label("Done")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.content.settings = None;
                        if this.state.read(cx).is_empty() {
                            this.content.enabled = false;
                        }
                        cx.notify();
                    })),
            );
        v_flex()
            .id("search-storage")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_3()
            .gap_3()
            .text_sm()
            .child(header)
            .child(self.automatic_control(cx))
            .children(storage.log.clone().map(|path| {
                Button::new("search-diagnostics")
                    .small()
                    .ghost()
                    .label("Show Diagnostic Log")
                    .tooltip("Local indexing and search activity")
                    .on_click(move |_, _, cx| cx.reveal_path(&path))
            }))
            .child(self.source_states(&storage.indexes, storage.installed, cx))
            .child(
                v_flex()
                    .gap_1()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .pt_2()
                    .child(
                        gpui_kit::div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("Local model"),
                    )
                    .child(Self::model_controls(storage, cx)),
            )
            .into_any_element()
    }
    fn model_controls(storage: &Storage, cx: &Context<Self>) -> AnyElement {
        let detail = if storage.installed {
            format!("Installed · {}", explorer::format_size(search::total()))
        } else {
            format!("{} MB download", search::total().div_ceil(1_000_000))
        };
        let mut model = v_flex().gap_1().child("EmbeddingGemma 2").child(
            gpui_kit::div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(detail),
        );
        if storage.installed {
            model = model.child(h_flex().child(Self::confirm_remove(
                Remove::Model,
                "Remove Model",
                search::total(),
                "remove-model",
                cx,
            )));
        } else {
            model = model.child(
                h_flex().child(
                    Button::new("search-start")
                        .small()
                        .primary()
                        .label(if storage.partial == 0 {
                            "Download Model"
                        } else {
                            "Resume Download"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.content.settings = None;
                            this.content.enabled = true;
                            this.content.folder = None;
                            this.start_content(cx);
                        })),
                ),
            );
            if storage.partial > 0 {
                model = model.child(Self::confirm_remove(
                    Remove::Partial,
                    "Discard Download",
                    storage.partial,
                    "discard-part",
                    cx,
                ));
            }
        }
        model.into_any_element()
    }
}

impl Content {
    pub(super) fn stop(&mut self) {
        self.generation += 1;
        self.library.stop_listening();
        self.job = None;
    }
}
