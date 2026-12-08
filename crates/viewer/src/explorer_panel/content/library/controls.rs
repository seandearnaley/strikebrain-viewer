//! Background activity and per-folder status in the Content Search panel.
use super::{ExplorerPanel, QueueState};
use crate::explorer_panel::content::storage::Remove;
use crate::search::StoredIndex;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, TestSupportExt as _,
};
use std::collections::BTreeMap;
use std::path::Path;

impl ExplorerPanel {
    pub(in crate::explorer_panel::content) fn automatic_control(
        &self,
        panel: &Entity<Self>,
    ) -> Switch {
        let panel = panel.clone();
        Switch::new("automatic-indexing")
            .small()
            .checked(!self.indexing_paused())
            .label("Index folders automatically")
            .on_change(move |enabled, _, cx| {
                panel.update(cx, |this, cx| this.set_automatic(*enabled, cx));
            })
    }

    pub(in crate::explorer_panel) fn library_activity(
        &self,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let library = &self.content.library;
        if library.paused {
            return None;
        }
        let issue = library.sources.iter().find(|s| {
            !s.dismissed
                && (s.error.is_some()
                    || s.counts
                        .as_ref()
                        .is_some_and(|r| r.complete && r.failed > 0))
        });
        let activity = library.status();
        let dismiss = activity
            .is_none()
            .then(|| issue.map(|s| s.root.clone()))
            .flatten();
        let label = activity.or_else(|| {
            issue.map(|source| {
                let name = source
                    .root
                    .file_name()
                    .unwrap_or(source.root.as_os_str())
                    .to_string_lossy();
                if source.error.is_some() {
                    format!("Couldn’t index {name}")
                } else {
                    format!(
                        "{} skipped in {name}",
                        source.counts.as_ref().map_or(0, |r| r.failed)
                    )
                }
            })
        })?;
        Some(
            h_flex()
                .min_w_0()
                .flex_1()
                .items_center()
                .gap_1()
                .child(crate::title_bar::activity_label(
                    "library-activity",
                    label.into(),
                    cx,
                ))
                .children(dismiss.map(|root| {
                    Button::new("dismiss-library-notice")
                        .xsmall()
                        .ghost()
                        .icon(gpui_kit::component::IconName::Close)
                        .accessibility_label("Dismiss indexing notice")
                        .tooltip("Dismiss notice")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(source) = this.content.library.source(&root) {
                                source.dismissed = true;
                            }
                            cx.notify();
                        }))
                }))
                .into_any_element(),
        )
    }

    pub(in crate::explorer_panel::content) fn source_states(
        &self,
        panel: &Entity<Self>,
        indexes: &[StoredIndex],
        installed: bool,
        cx: &App,
    ) -> Option<AnyElement> {
        let mut stored: BTreeMap<_, _> = indexes
            .iter()
            .enumerate()
            .map(|(i, entry)| (Path::new(&entry.label), (i, entry)))
            .collect();
        if stored.is_empty() && (!installed || self.content.library.sources.is_empty()) {
            return None;
        }
        let mut list = v_flex()
            .gap_2()
            .border_t_1()
            .border_color(cx.theme().border)
            .pt_3()
            .child(
                gpui_kit::div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("Folder indexes"),
            );
        for (i, source) in self
            .content
            .library
            .sources
            .iter()
            .enumerate()
            .filter(|_| installed)
        {
            let path = source.root.as_path();
            let status = source.status(self.indexing_paused());
            list = list.child(Self::index_row(
                panel,
                path,
                Some(&status),
                stored.remove(path),
                format!("library-source-{i}"),
                cx,
            ));
            if source.error.is_some() && !self.indexing_paused() {
                let root = path.to_owned();
                let retry_panel = panel.clone();
                list = list.child(
                    Button::new(("retry-library", i))
                        .small()
                        .ghost()
                        .label("Retry")
                        .on_click(move |_, _, cx| {
                            retry_panel.update(cx, |this, cx| {
                                if let Some(source) = this.content.library.source(&root)
                                    && source.queue != QueueState::Excluded
                                {
                                    source.queue = QueueState::Pending;
                                }
                                this.schedule_library(cx);
                            });
                        }),
                );
            }
            if let Some(r) = &source.counts
                && r.failed > 0
            {
                list = list.child(format!("{} skipped", r.failed));
                for detail in &r.details {
                    list = list.child(gpui_kit::div().text_xs().child(detail.clone()));
                }
                if r.failed > r.details.len() {
                    list = list.child(format!("{} more", r.failed - r.details.len()));
                }
            }
        }
        for (root, (i, entry)) in stored {
            let covered = self
                .content
                .library
                .roots()
                .filter(|owner| root.starts_with(owner))
                .max_by_key(|owner| owner.components().count())
                .map(|owner| {
                    format!(
                        "Previous subfolder index · covered by {}",
                        owner
                            .file_name()
                            .unwrap_or(owner.as_os_str())
                            .to_string_lossy()
                    )
                });
            list = list.child(Self::index_row(
                panel,
                root,
                covered.as_deref(),
                Some((i, entry)),
                format!("stored-source-{i}"),
                cx,
            ));
        }
        Some(list.into_any_element())
    }

    fn index_row(
        panel: &Entity<Self>,
        path: &Path,
        status: Option<&str>,
        stored: Option<(usize, &StoredIndex)>,
        id: String,
        cx: &App,
    ) -> AnyElement {
        let name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .into_owned();
        let label = status.map_or_else(|| name.clone(), |s| format!("{name} · {s}"));
        let size = stored.map(|(_, entry)| explorer::format_size(entry.bytes));
        let detail = status
            .into_iter()
            .chain(size.as_deref())
            .collect::<Vec<_>>()
            .join(" · ");
        let full = path.display().to_string();
        let folder = h_flex()
            .gap_1()
            .items_center()
            .child(
                Icon::new(gpui_kit::assets::IconName::Folder)
                    .small()
                    .text_color(cx.theme().muted_foreground),
            )
            .child(gpui_kit::div().truncate().child(name));
        h_flex()
            .items_center()
            .justify_between()
            .gap_1()
            .child(
                v_flex()
                    .id(id)
                    .flex_1()
                    .min_w_0()
                    .test_support()
                    .aria_label(label)
                    .tooltip(move |window, cx| Tooltip::new(full.clone()).build(window, cx))
                    .child(folder)
                    .child(
                        gpui_kit::div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(detail),
                    ),
            )
            .children(stored.map(|(i, entry)| {
                Self::confirm_remove(
                    panel,
                    Remove::Index(entry.path.clone()),
                    "Delete Folder Index",
                    entry.bytes,
                    ("remove-index", i),
                )
                .xsmall()
                .label("Delete…")
                .tooltip(format!("Delete the index for {}", entry.label))
            }))
            .into_any_element()
    }
}

impl super::Source {
    fn status(&self, paused: bool) -> String {
        if self.offline {
            "Unavailable".into()
        } else if self.queue == QueueState::Excluded {
            "On demand".into()
        } else if paused && self.counts.as_ref().is_none_or(|r| !r.complete) {
            "Paused".into()
        } else if let Some(err) = &self.error {
            err.clone()
        } else if let Some(r) = &self.counts {
            if r.complete {
                format!("{} indexed", r.indexed)
            } else {
                let count = format!("{} of {}", r.indexed + r.failed, r.total);
                r.active_file
                    .as_ref()
                    .map_or_else(|| count.clone(), |name| format!("{count} · {name}"))
            }
        } else {
            "Queued".into()
        }
    }
}
