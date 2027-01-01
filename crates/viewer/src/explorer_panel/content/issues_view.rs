use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, ClipboardItem, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Role, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _,
    UniformListScrollHandle, div, prelude::FluentBuilder as _, px, uniform_list,
};

use super::ExplorerPanel;
use super::storage::Storage;
use crate::explorer_panel::grouped;
use crate::menus::{REVEAL, REVEAL_SHORT};
use crate::search::issues::{IndexIssue, IssueCategory, IssueSeverity, format_issue_report};
use crate::theme::TABULAR_FIGURES;

impl ExplorerPanel {
    pub(super) fn render_issues_tab(
        &self,
        panel: &Entity<Self>,
        storage: &Storage,
        scroll: &UniformListScrollHandle,
        cx: &App,
    ) -> AnyElement {
        let pass_errors = self.folder_pass_issue_rows();
        if pass_errors.is_empty() && storage.issues.is_empty() {
            return empty_issues_state(panel, false, cx);
        }

        let folder_filter = self.content.issues_folder_filter.as_deref();
        let severity_filter = self.content.issues_severity_filter;
        let category_filter = self.content.issues_category_filter;

        let folders_with_issues =
            collect_issue_folders(pass_errors.iter().chain(storage.issues.iter()));
        let folder_scoped: Vec<(usize, &IndexIssue)> = pass_errors
            .iter()
            .chain(storage.issues.iter())
            .enumerate()
            .filter(|(_, issue)| folder_filter.is_none_or(|root| issue.root.as_path() == root))
            .collect();

        let error_count = folder_scoped
            .iter()
            .filter(|(_, i)| i.severity == IssueSeverity::Error)
            .count();
        let issue_count = folder_scoped.len();
        let warning_count = issue_count.saturating_sub(error_count);

        let severity_scoped: Vec<(usize, &IndexIssue)> = folder_scoped
            .iter()
            .copied()
            .filter(|(_, issue)| severity_filter.is_none_or(|sev| issue.severity == sev))
            .collect();

        let category_counts = collect_category_counts(&severity_scoped);
        let shown = severity_scoped
            .into_iter()
            .filter(|(_, issue)| category_filter.is_none_or(|cat| issue.category == cat))
            .map(|(ix, _)| ix)
            .collect();
        let filtered = Rc::new(ShownIssues {
            stored: Arc::clone(&storage.issues),
            shown,
            pass_errors,
        });

        let retry_roots: Vec<PathBuf> = folder_filter
            .map_or_else(
                || folders_with_issues.clone(),
                |root| vec![root.to_path_buf()],
            )
            .into_iter()
            .filter(|root| self.content.library.has_source(root))
            .collect();

        let toolbar = render_issues_toolbar(
            panel,
            &folders_with_issues,
            folder_filter,
            severity_filter,
            issue_count,
            error_count,
            warning_count,
            retry_roots,
            Rc::clone(&filtered),
            cx,
        );

        let has_active_filter =
            folder_filter.is_some() || severity_filter.is_some() || category_filter.is_some();
        let show_folder_name = folder_filter.is_none() && folders_with_issues.len() > 1;

        let body = if filtered.shown.is_empty() {
            empty_issues_state(panel, has_active_filter, cx)
        } else {
            render_virtualized_issues(panel, filtered, show_folder_name, scroll)
        };

        v_flex()
            .id("index-issues-panel")
            .test_support()
            .size_full()
            .min_h_0()
            .gap_2()
            .child(toolbar)
            .when(category_counts.len() > 1, |col| {
                col.child(render_category_pills(
                    panel,
                    &category_counts,
                    category_filter,
                    cx,
                ))
            })
            .child(body)
            .into_any_element()
    }

    fn folder_pass_issue_rows(&self) -> Vec<IndexIssue> {
        self.folder_pass_errors()
            .into_iter()
            .map(|(root, err)| IndexIssue {
                root: root.clone(),
                rel_path: String::new(),
                abs_path: root,
                severity: IssueSeverity::Error,
                category: IssueCategory::ReadError,
                summary: "Folder indexing failed".into(),
                detail: err,
            })
            .collect()
    }
}

/// `shown` holds places in `pass_errors` followed by `stored`.
struct ShownIssues {
    pass_errors: Vec<IndexIssue>,
    stored: Arc<[IndexIssue]>,
    shown: Vec<usize>,
}

impl ShownIssues {
    fn get(&self, row: usize) -> Option<&IndexIssue> {
        let place = *self.shown.get(row)?;
        place.checked_sub(self.pass_errors.len()).map_or_else(
            || self.pass_errors.get(place),
            |stored| self.stored.get(stored),
        )
    }

    fn iter(&self) -> impl Iterator<Item = &IndexIssue> {
        (0..self.shown.len()).filter_map(|row| self.get(row))
    }
}

fn collect_issue_folders<'a>(issues: impl Iterator<Item = &'a IndexIssue>) -> Vec<PathBuf> {
    let mut seen = Vec::new();
    for issue in issues {
        if !seen.contains(&issue.root) {
            seen.push(issue.root.clone());
        }
    }
    seen
}

fn collect_category_counts(issues: &[(usize, &IndexIssue)]) -> Vec<(IssueCategory, usize)> {
    let mut counts: BTreeMap<IssueCategory, usize> = BTreeMap::new();
    for (_, issue) in issues {
        *counts.entry(issue.category).or_insert(0) += 1;
    }
    let mut pairs: Vec<(IssueCategory, usize)> = counts.into_iter().collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    pairs
}

#[expect(
    clippy::too_many_arguments,
    reason = "issues toolbar coordinates folder filter, severity counts, retry roots, and report export"
)]
fn render_issues_toolbar(
    panel: &Entity<ExplorerPanel>,
    folders: &[PathBuf],
    folder_filter: Option<&Path>,
    severity_filter: Option<IssueSeverity>,
    total_count: usize,
    error_count: usize,
    warning_count: usize,
    retry_roots: Vec<PathBuf>,
    filtered: Rc<ShownIssues>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let severity_group = render_severity_group(
        panel,
        severity_filter,
        total_count,
        error_count,
        warning_count,
    );

    let copy_disabled = filtered.shown.is_empty();
    let retry_panel = panel.clone();
    let retry_disabled = retry_roots.is_empty();

    let actions = h_flex()
        .flex_shrink_0()
        .items_center()
        .gap_1p5()
        .child(
            Button::new("issues-retry-all")
                .xsmall()
                .outline()
                .icon(Icons::RefreshCw)
                .label("Retry")
                .disabled(retry_disabled)
                .tooltip("Clear cached failures and retry indexing")
                .on_click(move |_, _, cx| {
                    retry_panel.update(cx, |this, cx| {
                        for root in &retry_roots {
                            this.retry_folder_issues(root, cx);
                        }
                    });
                }),
        )
        .child(
            Button::new("issues-copy-report")
                .xsmall()
                .ghost()
                .icon(Icons::Copy)
                .label("Copy Report")
                .disabled(copy_disabled)
                .tooltip("Copy filtered issues as tab-separated text")
                .on_click(move |_, _, cx| {
                    let report_text = format_issue_report(filtered.iter());
                    cx.write_to_clipboard(ClipboardItem::new_string(report_text));
                }),
        );

    let mut top = h_flex()
        .w_full()
        .items_center()
        .justify_between()
        .gap_2()
        .child(severity_group)
        .child(actions);

    if folder_filter.is_some() || folders.len() > 1 {
        let folder_bar = render_folder_filter_bar(panel, folders, folder_filter, cx);
        top = v_flex().w_full().gap_1p5().child(folder_bar).child(top);
    }

    div()
        .w_full()
        .pb_2()
        .border_b_1()
        .border_color(theme.border)
        .child(top)
        .into_any_element()
}

fn render_folder_filter_bar(
    panel: &Entity<ExplorerPanel>,
    folders: &[PathBuf],
    active: Option<&Path>,
    cx: &App,
) -> AnyElement {
    let all_panel = panel.clone();
    let mut row = h_flex()
        .w_full()
        .flex_wrap()
        .items_center()
        .gap_1()
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child("Folder"),
        )
        .child(
            Button::new("issues-clear-filter")
                .xsmall()
                .when(active.is_none(), ButtonVariants::primary)
                .outline()
                .label("All")
                .selected(active.is_none())
                .on_click(move |_, _, cx| {
                    all_panel.update(cx, |this, cx| this.open_issues_for(None, cx));
                }),
        );
    for (ix, root) in folders.iter().enumerate() {
        let name = root
            .file_name()
            .unwrap_or(root.as_os_str())
            .to_string_lossy()
            .into_owned();
        let selected = active == Some(root.as_path());
        let pick_panel = panel.clone();
        let pick_root = root.clone();
        row = row.child(
            Button::new(("issues-folder", ix))
                .xsmall()
                .when(selected, ButtonVariants::primary)
                .outline()
                .label(name)
                .selected(selected)
                .on_click(move |_, _, cx| {
                    pick_panel.update(cx, |this, cx| {
                        this.open_issues_for(Some(pick_root.clone()), cx);
                    });
                }),
        );
    }
    row.into_any_element()
}

fn render_severity_group(
    panel: &Entity<ExplorerPanel>,
    active: Option<IssueSeverity>,
    total: usize,
    errors: usize,
    warnings: usize,
) -> AnyElement {
    let specs: [(Option<IssueSeverity>, &'static str, String); 3] = [
        (None, "issues-sev-all", format!("All ({})", grouped(total))),
        (
            Some(IssueSeverity::Error),
            "issues-sev-errors",
            format!("Errors ({})", grouped(errors)),
        ),
        (
            Some(IssueSeverity::Warning),
            "issues-sev-warnings",
            format!("Warnings ({})", grouped(warnings)),
        ),
    ];
    let buttons = specs.into_iter().map(|(sev, id, label)| {
        let sev_panel = panel.clone();
        Button::new(id)
            .label(label)
            .font_features(TABULAR_FIGURES.clone())
            .selected(active == sev)
            .on_click(move |_, _, cx| {
                sev_panel.update(cx, |this, cx| this.set_issues_severity(sev, cx));
            })
    });
    ButtonGroup::new("issues-severity")
        .xsmall()
        .compact()
        .children(buttons)
        .into_any_element()
}

fn render_category_pills(
    panel: &Entity<ExplorerPanel>,
    counts: &[(IssueCategory, usize)],
    active: Option<IssueCategory>,
    cx: &App,
) -> AnyElement {
    let chips = counts.iter().enumerate().map(|(ix, &(category, count))| {
        let selected = active == Some(category);
        let cat_panel = panel.clone();
        Button::new(("issues-category", ix))
            .xsmall()
            .when(selected, ButtonVariants::primary)
            .outline()
            .selected(selected)
            .label(format!("{} · {}", category.label(), grouped(count)))
            .on_click(move |_, _, cx| {
                let next = (!selected).then_some(category);
                cat_panel.update(cx, |this, cx| this.set_issues_category(next, cx));
            })
    });
    h_flex()
        .w_full()
        .flex_wrap()
        .items_center()
        .gap_1()
        .font_features(TABULAR_FIGURES.clone())
        .text_color(cx.theme().muted_foreground)
        .children(chips)
        .into_any_element()
}

fn render_virtualized_issues(
    panel: &Entity<ExplorerPanel>,
    issues: Rc<ShownIssues>,
    show_folder_name: bool,
    scroll: &UniformListScrollHandle,
) -> AnyElement {
    let count = issues.shown.len();
    let list_panel = panel.clone();
    div()
        .relative()
        .flex_1()
        .min_h_0()
        .w_full()
        .child(
            uniform_list("index-issues-list", count, move |range, _, cx| {
                range
                    .filter_map(|ix| {
                        let issue = issues.get(ix)?;
                        Some(render_issue_row(
                            &list_panel,
                            ix,
                            issue,
                            show_folder_name,
                            cx,
                        ))
                    })
                    .collect()
            })
            .track_scroll(scroll)
            .size_full()
            .pr_2(),
        )
        .vertical_scrollbar(scroll)
        .into_any_element()
}

fn render_issue_row(
    panel: &Entity<ExplorerPanel>,
    index: usize,
    issue: &IndexIssue,
    show_folder_name: bool,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let dot_color = match issue.severity {
        IssueSeverity::Error => theme.danger,
        IssueSeverity::Warning => theme.warning,
    };
    let folder_name = issue
        .root
        .file_name()
        .unwrap_or(issue.root.as_os_str())
        .to_string_lossy()
        .into_owned();
    let path_display = if issue.rel_path.is_empty() {
        issue.root.display().to_string()
    } else {
        issue.rel_path.clone()
    };
    let detail_tip = format!(
        "{} ({})\n{}\n{}",
        issue.severity.label(),
        issue.category.label(),
        issue.abs_path.display(),
        issue.detail
    );
    let aria = format!("{} · {}", issue.summary, path_display);
    let actions = render_issue_row_actions(panel, index, issue);

    div()
        .w_full()
        .h(px(50.))
        .pb_1()
        .child(
            h_flex()
                .id(("issue-row", index))
                .test_support()
                .role(Role::ListItem)
                .aria_label(aria)
                .w_full()
                .h(px(46.))
                .px_2p5()
                .items_center()
                .justify_between()
                .gap_2()
                .rounded(theme.radius)
                .bg(theme.secondary)
                .border_1()
                .border_color(theme.border)
                .tooltip(move |window, cx| Tooltip::new(detail_tip.clone()).build(window, cx))
                .child(
                    v_flex()
                        .min_w_0()
                        .flex_1()
                        .gap_0p5()
                        .child(
                            h_flex()
                                .min_w_0()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .w(px(6.))
                                        .h(px(6.))
                                        .rounded_full()
                                        .bg(dot_color),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.foreground)
                                        .child(issue.summary.clone()),
                                )
                                .when(show_folder_name, |row| {
                                    row.child(
                                        div()
                                            .flex_shrink_0()
                                            .text_size(px(11.))
                                            .text_color(theme.muted_foreground)
                                            .child(format!("· {folder_name}")),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .truncate()
                                .text_size(px(11.))
                                .font_family(theme.mono_font_family.clone())
                                .text_color(theme.muted_foreground)
                                .child(path_display),
                        ),
                )
                .child(actions),
        )
        .into_any_element()
}

fn render_issue_row_actions(
    panel: &Entity<ExplorerPanel>,
    index: usize,
    issue: &IndexIssue,
) -> AnyElement {
    let open_path = issue.abs_path.clone();
    let reveal_path = issue.abs_path.clone();
    let open_panel = panel.clone();
    let can_open = !issue.rel_path.is_empty();
    h_flex()
        .flex_shrink_0()
        .items_center()
        .gap_1()
        .when(can_open, |row| {
            row.child(
                Button::new(("issue-open", index))
                    .xsmall()
                    .ghost()
                    .label("Open")
                    .tooltip("Open in Viewer")
                    .on_click(move |_, window, cx| {
                        open_panel.update(cx, |this, cx| {
                            this.open_issue_in_stage(&open_path, window, cx);
                        });
                    }),
            )
        })
        .child(
            Button::new(("issue-reveal", index))
                .xsmall()
                .ghost()
                .label(REVEAL_SHORT)
                .tooltip(REVEAL)
                .on_click(move |_, _, cx| cx.reveal_path(&reveal_path)),
        )
        .into_any_element()
}

fn empty_issues_state(panel: &Entity<ExplorerPanel>, filtered: bool, cx: &App) -> AnyElement {
    let clear_panel = panel.clone();
    v_flex()
        .id("index-issues-empty")
        .test_support()
        .flex_1()
        .size_full()
        .items_center()
        .justify_center()
        .gap_2()
        .child(
            div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(if filtered {
                    "No matching issues"
                } else {
                    "No indexing issues"
                }),
        )
        .when(filtered, |col| {
            col.child(
                Button::new("issues-reset-filters")
                    .xsmall()
                    .outline()
                    .label("Clear filters")
                    .on_click(move |_, _, cx| {
                        clear_panel.update(cx, ExplorerPanel::clear_issue_filters);
                    }),
            )
        })
        .into_any_element()
}
