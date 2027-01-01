//! Background activity in the explorer's footer, and per-folder status in
//! Index Settings.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::progress::Progress;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Role, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _,
    div, prelude::FluentBuilder as _, px,
};

use super::{
    ActivityBar, ExplorerPanel, QueueState, Source, SourceEstimate, format_percent, format_rate,
    percent,
};
use crate::explorer_panel::content::storage::{Remove, SettingsTab};
use crate::explorer_panel::grouped;
use crate::search::issues::FolderIssueSummary;
use crate::search::{FolderIndexPolicy, IndexPhase, MediaKind, StoredIndex};
use crate::theme::TABULAR_FIGURES;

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

    pub(in crate::explorer_panel) fn library_progress_bar(&self) -> Option<ActivityBar> {
        self.content
            .library
            .progress_bar(self.media_vectors_enabled())
    }

    pub(in crate::explorer_panel) fn library_is_active(&self) -> bool {
        self.content.library.is_actively_indexing()
    }

    fn issue_summary(source: &Source) -> (String, String, bool) {
        let name = source
            .root
            .file_name()
            .unwrap_or(source.root.as_os_str())
            .to_string_lossy();
        if let Some(err) = &source.error {
            (
                format!("Couldn't index {name}"),
                format!("{name} — {err}"),
                true,
            )
        } else {
            let (errors, warnings) = source
                .counts
                .as_ref()
                .map_or((0, 0), |r| (r.errors, r.warnings));
            let label = if errors > 0 {
                format!(
                    "{} {} in {name}",
                    grouped(errors),
                    if errors == 1 { "error" } else { "errors" }
                )
            } else {
                format!(
                    "{} {} in {name}",
                    grouped(warnings),
                    if warnings == 1 { "warning" } else { "warnings" }
                )
            };
            (label.clone(), label, errors > 0)
        }
    }

    fn footer_retry_button(root: PathBuf, cx: &Context<Self>) -> Button {
        Button::new("retry-library-footer")
            .xsmall()
            .ghost()
            .icon(Icons::RefreshCw)
            .accessibility_label("Retry")
            .tooltip("Retry")
            .on_click(cx.listener(move |this, _, _, cx| {
                this.retry_folder(&root, cx);
            }))
    }

    pub(in crate::explorer_panel) fn library_notice(
        &self,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let library = &self.content.library;
        if library.paused {
            return self.paused_indexing_strip(cx);
        }
        let issue = library.sources.iter().find(|s| {
            !s.dismissed
                && (s.error.is_some()
                    || s.counts
                        .as_ref()
                        .is_some_and(|r| r.complete && (r.errors > 0 || r.warnings > 0)))
        })?;
        let retry_root = issue.error.as_ref().map(|_| issue.root.clone());
        let open_root = issue.root.clone();
        let dismiss = issue.root.clone();
        let (label, tip, is_error) = Self::issue_summary(issue);
        let theme = cx.theme();
        let text_color = if is_error {
            theme.danger
        } else {
            theme.warning
        };
        Some(
            h_flex()
                .id("library-activity-row")
                .min_w_0()
                .flex_1()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .id("library-activity")
                        .test_support()
                        .role(Role::Status)
                        .aria_label(label.clone())
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .cursor_pointer()
                        .text_xs()
                        .font_features(TABULAR_FIGURES.clone())
                        .text_color(text_color)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.manage_content_on_issues(Some(open_root.clone()), window, cx);
                        }))
                        .child(label),
                )
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .children(retry_root.map(|root| Self::footer_retry_button(root, cx)))
                .child(
                    Button::new("dismiss-library-notice")
                        .xsmall()
                        .ghost()
                        .icon(Icons::Close)
                        .accessibility_label("Dismiss notice")
                        .tooltip("Dismiss notice")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(source) = this.content.library.source(&dismiss) {
                                source.dismissed = true;
                            }
                            cx.notify();
                        })),
                )
                .into_any_element(),
        )
    }

    pub(in crate::explorer_panel::content) fn total_issue_counts(
        &self,
        indexes: &[StoredIndex],
        installed: bool,
    ) -> FolderIssueSummary {
        let mut stored: BTreeMap<&Path, &StoredIndex> = indexes
            .iter()
            .map(|entry| (Path::new(&entry.label), entry))
            .collect();
        let mut total = FolderIssueSummary::default();
        for source in &self.content.library.sources {
            if installed {
                let stored_entry = stored.remove(source.root.as_path());
                let summary = source_issue_summary(source, stored_entry);
                total.errors += summary.errors;
                total.warnings += summary.warnings;
            } else if source.error.is_some() {
                total.errors += 1;
            }
        }
        for (_, entry) in stored {
            total.errors += entry.issue_summary.errors;
            total.warnings += entry.issue_summary.warnings;
        }
        total
    }

    pub(in crate::explorer_panel::content) fn render_folders_tab(
        &self,
        panel: &Entity<Self>,
        indexes: &[StoredIndex],
        installed: bool,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        let mut stored: BTreeMap<&Path, (usize, &StoredIndex)> = indexes
            .iter()
            .enumerate()
            .map(|(i, entry)| (Path::new(&entry.label), (i, entry)))
            .collect();
        let has_sources = installed && !self.content.library.sources.is_empty();
        if !has_sources && stored.is_empty() {
            let model_panel = panel.clone();
            return v_flex()
                .id("index-folders-empty")
                .test_support()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2p5()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(if installed {
                            "No open folders"
                        } else {
                            "Model not installed"
                        }),
                )
                .when(!installed, |col| {
                    col.child(
                        Button::new("folders-open-model")
                            .small()
                            .primary()
                            .label("Set Up Model")
                            .on_click(move |_, _, cx| {
                                model_panel.update(cx, |this, cx| {
                                    this.select_settings_tab(SettingsTab::Model, cx);
                                });
                            }),
                    )
                })
                .into_any_element();
        }

        let mut list = v_flex()
            .id("index-folders-scroll")
            .size_full()
            .min_h_0()
            .overflow_y_scrollbar()
            .pr_1()
            .gap_2p5();

        if installed {
            for (i, source) in self.content.library.sources.iter().enumerate() {
                let stored_entry = stored.remove(source.root.as_path());
                let policy = self.folder_policy(&source.root);
                list = list.child(self.render_folder_card(
                    panel,
                    i,
                    source,
                    &policy,
                    stored_entry,
                    cx,
                ));
            }
        }

        if !stored.is_empty() {
            let mut section = v_flex()
                .w_full()
                .gap_2()
                .when(has_sources, |col| {
                    col.pt_2().border_t_1().border_color(theme.border)
                })
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.muted_foreground)
                        .child("Other saved indexes"),
                );
            for (root, (i, entry)) in stored {
                section = section.child(self.render_stored_only_row(panel, root, i, entry, cx));
            }
            list = list.child(section);
        }

        list.into_any_element()
    }

    fn render_folder_card(
        &self,
        panel: &Entity<Self>,
        index: usize,
        source: &Source,
        policy: &FolderIndexPolicy,
        stored: Option<(usize, &StoredIndex)>,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        let path = source.root.as_path();
        let is_active = self
            .content
            .library
            .active
            .as_ref()
            .is_some_and(|a| a.root.as_path() == path)
            && !self.indexing_paused()
            && source.counts.as_ref().is_none_or(|c| !c.complete);
        let detail = folder_status_detail(
            source,
            policy,
            stored.map(|(_, e)| e),
            self.indexing_paused(),
        );
        let issues = source_issue_summary(source, stored.map(|(_, e)| e));
        let top_row = h_flex()
            .w_full()
            .items_center()
            .justify_between()
            .gap_2()
            .child(render_folder_identity(index, source, policy, detail, cx))
            .child(self.render_folder_header_actions(
                panel, index, source, policy, stored, issues, is_active, cx,
            ));

        let mut card = v_flex()
            .w_full()
            .p_3()
            .gap_2()
            .rounded(theme.radius_lg)
            .bg(theme.secondary)
            .border_1()
            .border_color(theme.border)
            .child(top_row);

        if is_active {
            let bar = match source.percent_done() {
                Some(pct) => Progress::new(("folder-progress", index))
                    .value(pct)
                    .h(px(3.)),
                None => Progress::new(("folder-progress", index))
                    .loading(true)
                    .h(px(3.)),
            };
            card = card.child(bar);
        }

        let quiet_excluded = source.counts.as_ref().map_or(0, |r| r.excluded + r.ignored);
        card = card.child(render_modality_row(
            panel,
            index,
            &source.root,
            policy,
            self.content.search_settings.media_enabled,
            quiet_excluded,
            cx,
        ));

        if !policy.excluded_subfolders.is_empty() {
            card = card.child(render_excluded_chips(
                panel,
                index,
                &source.root,
                &policy.excluded_subfolders,
                cx,
            ));
        }

        card.into_any_element()
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "folder card header actions need panel, index, source state, policy, stored index, issues, and activity flag"
    )]
    fn render_folder_header_actions(
        &self,
        panel: &Entity<Self>,
        index: usize,
        source: &Source,
        policy: &FolderIndexPolicy,
        stored: Option<(usize, &StoredIndex)>,
        issues: FolderIssueSummary,
        is_active: bool,
        cx: &App,
    ) -> AnyElement {
        let auto_panel = panel.clone();
        let auto_root = source.root.clone();
        let auto_switch = Switch::new(("folder-auto", index))
            .xsmall()
            .checked(policy.enabled)
            .tooltip(if policy.enabled {
                "Auto-indexing enabled"
            } else {
                "Auto-indexing off"
            })
            .on_change(move |checked, _, cx| {
                auto_panel.update(cx, |this, cx| {
                    this.set_folder_enabled(&auto_root, *checked, cx);
                });
            });

        let mut actions = h_flex().flex_shrink_0().items_center().gap_1p5();
        if !issues.is_empty() {
            actions = actions.child(render_issue_pill(
                panel,
                ("folder-issues", index),
                source.root.clone(),
                issues,
                cx,
            ));
        }
        if source.error.is_some() && !self.indexing_paused() {
            actions = actions.child(Self::retry_source_button(panel, index, &source.root));
        } else if !policy.enabled && !self.indexing_paused() && !is_active {
            let run_panel = panel.clone();
            let run_root = source.root.clone();
            actions = actions.child(
                Button::new(("index-now", index))
                    .xsmall()
                    .ghost()
                    .label("Index")
                    .tooltip("Index this folder now")
                    .on_click(move |_, _, cx| {
                        run_panel.update(cx, |this, cx| this.reindex_folder(&run_root, cx));
                    }),
            );
        }
        if let Some((stored_ix, entry)) = stored {
            actions = actions.child(
                Self::confirm_remove(
                    panel,
                    Remove::Index(entry.path.clone()),
                    "Delete Folder Index",
                    entry.bytes,
                    ("remove-index", stored_ix),
                )
                .xsmall()
                .label("Delete…")
                .tooltip(format!("Delete the index for {}", entry.label)),
            );
        }
        actions.child(auto_switch).into_any_element()
    }

    fn render_stored_only_row(
        &self,
        panel: &Entity<Self>,
        root: &Path,
        index: usize,
        entry: &StoredIndex,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        let name = root
            .file_name()
            .unwrap_or(root.as_os_str())
            .to_string_lossy()
            .into_owned();
        let covered = self
            .content
            .library
            .roots()
            .filter(|owner| root.starts_with(owner))
            .max_by_key(|owner| owner.components().count())
            .map(|owner| {
                format!(
                    "Covered by {}",
                    owner
                        .file_name()
                        .unwrap_or(owner.as_os_str())
                        .to_string_lossy()
                )
            });
        let mut parts = Vec::new();
        if let Some(cov) = covered {
            parts.push(cov);
        } else if entry.indexed_count > 0 {
            parts.push(format!("{} indexed", grouped(entry.indexed_count)));
        }
        parts.push(explorer::format_size(entry.bytes));
        let detail = parts.join(" · ");
        let label = format!("{name} · {detail}");
        let full = root.display().to_string();

        h_flex()
            .w_full()
            .px_3()
            .py_2()
            .items_center()
            .justify_between()
            .gap_2()
            .rounded(theme.radius_lg)
            .bg(theme.secondary)
            .border_1()
            .border_color(theme.border)
            .child(
                v_flex()
                    .id(format!("stored-source-{index}"))
                    .test_support()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .aria_label(label)
                    .tooltip(move |window, cx| Tooltip::new(full.clone()).build(window, cx))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .min_w_0()
                            .child(
                                Icon::new(Icons::Folder)
                                    .small()
                                    .text_color(theme.muted_foreground),
                            )
                            .child(div().min_w_0().truncate().child(name)),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .font_features(TABULAR_FIGURES.clone())
                            .text_color(theme.muted_foreground)
                            .child(detail),
                    ),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_1p5()
                    .when(!entry.issue_summary.is_empty(), |row| {
                        row.child(render_issue_pill(
                            panel,
                            ("stored-issues", index),
                            root.to_path_buf(),
                            entry.issue_summary,
                            cx,
                        ))
                    })
                    .child(
                        Self::confirm_remove(
                            panel,
                            Remove::Index(entry.path.clone()),
                            "Delete Folder Index",
                            entry.bytes,
                            ("remove-index", index),
                        )
                        .xsmall()
                        .label("Delete…")
                        .tooltip(format!("Delete the index for {}", entry.label)),
                    ),
            )
            .into_any_element()
    }

    pub(in crate::explorer_panel::content) fn folder_pass_errors(&self) -> Vec<(PathBuf, String)> {
        self.content
            .library
            .sources
            .iter()
            .filter_map(|s| Some((s.root.clone(), s.error.clone()?)))
            .collect()
    }

    fn retry_source_button(panel: &Entity<Self>, index: usize, path: &Path) -> Button {
        let root = path.to_owned();
        let retry_panel = panel.clone();
        Button::new(("retry-library", index))
            .xsmall()
            .ghost()
            .label("Retry")
            .on_click(move |_, _, cx| {
                retry_panel.update(cx, |this, cx| this.retry_folder_issues(&root, cx));
            })
    }
}

fn render_folder_identity(
    index: usize,
    source: &Source,
    policy: &FolderIndexPolicy,
    detail: String,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let path = source.root.as_path();
    let name = path
        .file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned();
    let full = path.display().to_string();
    let label = format!("{name} · {detail}");
    let status_color = if source.error.is_some() {
        theme.danger
    } else {
        theme.muted_foreground
    };
    let folder_icon_color = if policy.enabled {
        theme.info
    } else {
        theme.muted_foreground
    };
    v_flex()
        .id(format!("library-source-{index}"))
        .test_support()
        .flex_1()
        .min_w_0()
        .gap_0p5()
        .aria_label(label)
        .tooltip(move |window, cx| Tooltip::new(full.clone()).build(window, cx))
        .child(
            h_flex()
                .items_center()
                .gap_1p5()
                .min_w_0()
                .child(
                    Icon::new(Icons::Folder)
                        .small()
                        .text_color(folder_icon_color),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(name),
                ),
        )
        .child(
            div()
                .truncate()
                .text_xs()
                .font_features(TABULAR_FIGURES.clone())
                .text_color(status_color)
                .child(detail),
        )
        .into_any_element()
}

fn render_modality_row(
    panel: &Entity<ExplorerPanel>,
    folder_index: usize,
    root: &Path,
    policy: &FolderIndexPolicy,
    global_media_enabled: bool,
    quiet_excluded: usize,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let specs: [(MediaKind, &'static str, &'static str); 4] = [
        (MediaKind::Image, "Images", "folder-kind-images"),
        (MediaKind::Audio, "Audio", "folder-kind-audio"),
        (MediaKind::Video, "Video", "folder-kind-video"),
        (MediaKind::Text, "Text", "folder-kind-text"),
    ];
    let checks = specs.into_iter().map(|(kind, label, id_prefix)| {
        let active = policy.includes_kind(kind);
        let toggle_panel = panel.clone();
        let toggle_root = root.to_path_buf();
        let mut box_ = Checkbox::new((id_prefix, folder_index))
            .xsmall()
            .label(label)
            .checked(active)
            .on_change(move |checked, _, cx| {
                toggle_panel.update(cx, |this, cx| {
                    this.set_folder_kind(&toggle_root, kind, *checked, cx);
                });
            });
        if kind != MediaKind::Text && !global_media_enabled {
            box_ = box_.tooltip("Media indexing is off in Model & Cache");
        }
        box_
    });

    h_flex()
        .w_full()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            h_flex()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Include"),
                )
                .child(
                    h_flex()
                        .id(("folder-kinds", folder_index))
                        .items_center()
                        .gap_3()
                        .children(checks),
                ),
        )
        .when(quiet_excluded > 0, |row| {
            row.child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .font_features(TABULAR_FIGURES.clone())
                    .text_color(theme.muted_foreground)
                    .child(format!("{} excluded", grouped(quiet_excluded))),
            )
        })
        .into_any_element()
}

fn render_excluded_chips(
    panel: &Entity<ExplorerPanel>,
    folder_index: usize,
    root: &Path,
    excluded: &[String],
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let chips = excluded.iter().enumerate().map(|(sub_ix, rel)| {
        let include_panel = panel.clone();
        let include_root = root.to_path_buf();
        let rel_owned = rel.clone();
        Button::new(("include-subfolder", folder_index * 1024 + sub_ix))
            .xsmall()
            .outline()
            .label(format!("{rel} ×"))
            .tooltip(format!("Include {rel} in index"))
            .on_click(move |_, _, cx| {
                include_panel.update(cx, |this, cx| {
                    this.include_subfolder_in_index(&include_root, &rel_owned, cx);
                });
            })
    });
    h_flex()
        .w_full()
        .flex_wrap()
        .items_center()
        .gap_1p5()
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("Excluded"),
        )
        .children(chips)
        .into_any_element()
}

fn render_issue_pill(
    panel: &Entity<ExplorerPanel>,
    id: (&'static str, usize),
    root: PathBuf,
    summary: FolderIssueSummary,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let color = if summary.errors > 0 {
        theme.danger
    } else {
        theme.warning
    };
    let text = format_issue_badge_text(summary);
    let click_panel = panel.clone();
    div()
        .id(id)
        .test_support()
        .role(Role::Button)
        .aria_label(text.clone())
        .cursor_pointer()
        .px_2()
        .py(px(2.))
        .rounded_full()
        .bg(color.opacity(0.12))
        .border_1()
        .border_color(color.opacity(0.35))
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .font_features(TABULAR_FIGURES.clone())
        .text_color(color)
        .hover(move |s| s.bg(color.opacity(0.2)))
        .on_click(move |_, _, cx| {
            click_panel.update(cx, |this, cx| this.open_issues_for(Some(root.clone()), cx));
        })
        .child(text)
        .into_any_element()
}

fn format_issue_badge_text(summary: FolderIssueSummary) -> String {
    match (summary.errors, summary.warnings) {
        (0, 0) => String::new(),
        (e, 0) => format!("{} {}", grouped(e), if e == 1 { "error" } else { "errors" }),
        (0, w) => format!(
            "{} {}",
            grouped(w),
            if w == 1 { "warning" } else { "warnings" }
        ),
        (e, w) => format!(
            "{} {} · {} {}",
            grouped(e),
            if e == 1 { "error" } else { "errors" },
            grouped(w),
            if w == 1 { "warning" } else { "warnings" }
        ),
    }
}

fn source_issue_summary(source: &Source, stored: Option<&StoredIndex>) -> FolderIssueSummary {
    let mut summary = stored.map_or_default(|entry| entry.issue_summary);
    match &source.counts {
        Some(r) if r.complete => {
            (summary.errors, summary.warnings) = (r.errors, r.warnings);
        }
        // A pass counts from nothing: until it completes, what is stored stands.
        Some(r) => {
            summary.errors = summary.errors.max(r.errors);
            summary.warnings = summary.warnings.max(r.warnings);
        }
        None => {}
    }
    summary.errors += usize::from(source.error.is_some());
    summary
}

fn folder_status_detail(
    source: &Source,
    policy: &FolderIndexPolicy,
    stored: Option<&StoredIndex>,
    global_paused: bool,
) -> String {
    let mut parts = Vec::new();
    if !policy.enabled {
        parts.push("Auto-index off".to_owned());
        if let Some(entry) = stored
            && entry.indexed_count > 0
        {
            parts.push(format!("{} indexed", grouped(entry.indexed_count)));
        }
    } else if !policy.any_kind_enabled() {
        parts.push("No file types selected".to_owned());
    } else if source.counts.is_none()
        && source.error.is_none()
        && !source.offline
        && source.queue != QueueState::Current
        && let Some(entry) = stored
        && entry.indexed_count > 0
    {
        if global_paused {
            parts.push("Paused".to_owned());
        }
        parts.push(format!("{} indexed", grouped(entry.indexed_count)));
    } else {
        parts.push(source.status(global_paused));
    }
    if let Some(entry) = stored {
        parts.push(explorer::format_size(entry.bytes));
    }
    parts.join(" · ")
}

impl Source {
    pub(super) fn status(&self, paused: bool) -> String {
        if self.offline {
            "Unavailable".into()
        } else if self.queue == QueueState::Excluded {
            "On demand".into()
        } else if let Some(err) = &self.error {
            err.clone()
        } else if paused && self.counts.as_ref().is_none_or(|r| !r.complete) {
            "Paused".into()
        } else if let Some(r) = &self.counts {
            if r.complete {
                format!("{} indexed", grouped(r.indexed))
            } else {
                let done = r.done();
                let phase_prefix = match self.phase.as_ref() {
                    Some(IndexPhase::Scanning { total: 0, .. }) => return "Scanning…".into(),
                    Some(IndexPhase::Scanning { scanned, total }) => {
                        return format!("Scanning {} / {}", grouped(*scanned), grouped(*total));
                    }
                    Some(IndexPhase::LoadingModel { .. }) => return self.phase_summary(),
                    Some(IndexPhase::Finalizing) => return "Finalizing…".into(),
                    Some(IndexPhase::Reading { .. } | IndexPhase::Embedding { .. }) => {
                        format!("{} · ", self.phase_summary())
                    }
                    Some(IndexPhase::Checking) => "Checking · ".into(),
                    None => String::new(),
                };
                let mut text = format!(
                    "{phase_prefix}{} / {} ({})",
                    grouped(done),
                    grouped(r.total),
                    format_percent(percent(done, r.total))
                );
                if let Some(rate) = self.files_per_sec() {
                    text.push_str(" · ");
                    text.push_str(&format_rate(rate));
                } else if let Some(name) = r.active_file.as_deref() {
                    text.push_str(" · ");
                    text.push_str(name);
                }
                text
            }
        } else if self.queue == QueueState::Current {
            "Preparing…".into()
        } else {
            self.estimate
                .map_or_else(|| "Queued".into(), SourceEstimate::queued_label)
        }
    }
}
