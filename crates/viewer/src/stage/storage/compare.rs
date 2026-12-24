use std::path::{Path, PathBuf};

use explorer::format_storage_size;
use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::Button;
use gpui_kit::component::empty::{Empty, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Anchor, AnyElement, Context, FontWeight, IntoElement, ParentElement as _, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, Task, TestSupportExt as _, div, prelude::*, px,
};

use super::{StorageTab, StorageView};
use crate::row::file_icon;
use crate::search::diff::{DiffItem, FolderDiffReport, compare_folder_centroids};
use crate::search::graph::load_scope_centroids;
use crate::theme::TABULAR_FIGURES;

const DIFF_LIMIT: usize = 25;

#[derive(Clone, Debug, PartialEq, Eq)]
struct CompareKey {
    folder_a: PathBuf,
    folder_b: PathBuf,
    profile: crate::ModelProfile,
    index_rev: u64,
}

#[derive(Default)]
pub(super) struct CompareState {
    pub(super) other_folder: Option<PathBuf>,
    pub(super) report: Option<FolderDiffReport>,
    pub(super) loading: bool,
    loaded_key: Option<CompareKey>,
    index_rev: u64,
    gen_id: u64,
    task: Option<Task<()>>,
}

impl CompareState {
    pub(super) fn invalidate_index(&mut self) {
        self.index_rev = self.index_rev.wrapping_add(1);
    }
}

impl StorageView {
    pub(super) fn other_roots(&self, cx: &Context<Self>) -> Vec<PathBuf> {
        let Some(current) = self.scan_root.as_ref() else {
            return Vec::new();
        };
        self.state
            .read(cx)
            .root_folders()
            .into_iter()
            .filter(|r| r != current)
            .collect()
    }

    pub(super) fn ensure_compare_loaded(&mut self, cx: &mut Context<Self>) {
        let Some(folder_a) = self.scan_root.clone() else {
            return;
        };
        let others = self.other_roots(cx);
        if others.is_empty() {
            self.compare.other_folder = None;
            self.compare.report = None;
            self.compare.loading = false;
            return;
        }
        let folder_b = match &self.compare.other_folder {
            Some(chosen) if others.contains(chosen) => chosen.clone(),
            _ => {
                let first = others[0].clone();
                self.compare.other_folder = Some(first.clone());
                first
            }
        };
        let key = CompareKey {
            folder_a: folder_a.clone(),
            folder_b: folder_b.clone(),
            profile: self.search_profile,
            index_rev: self.compare.index_rev,
        };
        if self.compare.loaded_key.as_ref() == Some(&key) {
            return;
        }
        let Some(store) = self.search_store.clone() else {
            return;
        };
        let profile = self.search_profile;
        self.compare.gen_id = self.compare.gen_id.wrapping_add(1);
        let gen_id = self.compare.gen_id;
        self.compare.loading = true;
        self.compare.task = Some(cx.spawn(async move |this, cx| {
            let report = cx
                .background_spawn(async move {
                    let a = load_scope_centroids(
                        &store,
                        profile,
                        std::slice::from_ref(&folder_a),
                        &folder_a,
                    )
                    .unwrap_or_default();
                    let b = load_scope_centroids(
                        &store,
                        profile,
                        std::slice::from_ref(&folder_b),
                        &folder_b,
                    )
                    .unwrap_or_default();
                    compare_folder_centroids(folder_a, &a, folder_b, &b, DIFF_LIMIT)
                })
                .await;
            drop(this.update(cx, |this, cx| {
                if this.compare.gen_id != gen_id {
                    return;
                }
                this.compare.loading = false;
                this.compare.loaded_key = Some(key);
                this.compare.report = Some(report);
                cx.notify();
            }));
        }));
        cx.notify();
    }

    pub(super) fn set_compare_folder(&mut self, folder: PathBuf, cx: &mut Context<Self>) {
        if self.compare.other_folder.as_ref() != Some(&folder) {
            self.compare.other_folder = Some(folder);
            self.compare.loaded_key = None;
            if self.tab == StorageTab::Compare {
                self.ensure_compare_loaded(cx);
            }
            cx.notify();
        }
    }

    pub(super) fn render_compare_controls(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let others = self.other_roots(cx);
        let current = self.compare.other_folder.clone();
        let label: SharedString = current
            .as_deref()
            .map_or_else(|| "Select folder".into(), folder_label);
        let entity = cx.entity();
        let overlap = self.compare.report.as_ref().map(|r| {
            let text: SharedString = format!("{}% overlap", r.overlap_pct).into();
            div()
                .id("storage-compare-overlap")
                .test_support()
                .role(Role::Status)
                .aria_label(text.clone())
                .px_2()
                .py_0p5()
                .rounded_full()
                .bg(cx.theme().primary.opacity(0.14))
                .font_features(TABULAR_FIGURES.clone())
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(cx.theme().primary)
                .child(text)
        });

        h_flex().items_center().gap_2().children(overlap).child(
            Button::new("storage-compare-picker")
                .xsmall()
                .outline()
                .icon(Icons::GitCompareArrows)
                .label(label)
                .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, _| {
                    for dir in &others {
                        let target = entity.clone();
                        let path = dir.clone();
                        let checked = current.as_ref() == Some(dir);
                        menu = menu.item(
                            PopupMenuItem::new(folder_label(dir))
                                .checked(checked)
                                .on_click(move |_, _, cx| {
                                    target.update(cx, |this, cx| {
                                        this.set_compare_folder(path.clone(), cx);
                                    });
                                }),
                        );
                    }
                    menu
                }),
        )
    }

    pub(super) fn render_compare_tab(&self, cx: &Context<Self>) -> AnyElement {
        if self.compare.loading && self.compare.report.is_none() {
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(Spinner::new().small())
                .into_any_element();
        }
        let Some(report) = self.compare.report.as_ref() else {
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    Empty::new().header(
                        EmptyHeader::new()
                            .media(
                                EmptyMedia::new()
                                    .with_variant(EmptyMediaVariant::Icon)
                                    .child(Icon::new(Icons::GitCompareArrows).size_4()),
                            )
                            .title(EmptyTitle::new().child("Open two indexed folders to compare")),
                    ),
                )
                .into_any_element();
        };
        if report.count_a == 0 && report.count_b == 0 {
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    Empty::new().header(
                        EmptyHeader::new()
                            .media(
                                EmptyMedia::new()
                                    .with_variant(EmptyMediaVariant::Icon)
                                    .child(Icon::new(Icons::GitCompareArrows).size_4()),
                            )
                            .title(EmptyTitle::new().child("Index both folders to compare")),
                    ),
                )
                .into_any_element();
        }

        let name_a = folder_label(&report.folder_a);
        let name_b = folder_label(&report.folder_b);
        v_flex()
            .id("storage-compare-view")
            .test_support()
            .size_full()
            .overflow_y_scrollbar()
            .p_3()
            .gap_4()
            .child(render_diff_section(
                "compare-gaps-b",
                format!("In {name_a}, missing from {name_b}"),
                &report.gaps_in_b,
                cx,
            ))
            .child(render_diff_section(
                "compare-gaps-a",
                format!("Unique to {name_b}"),
                &report.gaps_in_a,
                cx,
            ))
            .when(!report.outliers_a.is_empty(), |col| {
                col.child(render_diff_section(
                    "compare-outliers",
                    format!("Off-theme in {name_a}"),
                    &report.outliers_a,
                    cx,
                ))
            })
            .into_any_element()
    }
}

fn render_diff_section(
    id: &'static str,
    title: String,
    items: &[DiffItem],
    cx: &Context<StorageView>,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let hover_bg = theme.muted;
    v_flex()
        .id(id)
        .test_support()
        .w_full()
        .gap_1()
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.muted_foreground)
                .child(title),
        )
        .children(items.iter().take(12).enumerate().map(|(ix, item)| {
            let open_path = item.path.clone();
            let name: SharedString = item
                .path
                .file_name()
                .unwrap_or(item.path.as_os_str())
                .to_string_lossy()
                .into_owned()
                .into();
            let ext = item
                .path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default();
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "clamped cosine similarity percentage"
            )]
            let pct: SharedString =
                format!("{}%", (item.score.clamp(0.0, 1.0) * 100.0).round() as u8).into();
            let size_text: SharedString = format_storage_size(item.size).into();
            h_flex()
                .id((id, ix))
                .test_support()
                .role(Role::Button)
                .aria_label(name.clone())
                .w_full()
                .px_2()
                .py_1()
                .rounded_md()
                .items_center()
                .gap_2()
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_file(&open_path, cx);
                }))
                .child(
                    Icon::new(file_icon(ext))
                        .size_3p5()
                        .flex_shrink_0()
                        .text_color(theme.muted_foreground),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(theme.foreground)
                        .child(name),
                )
                .child(
                    div()
                        .font_family(theme.mono_font_family.clone())
                        .font_features(TABULAR_FIGURES.clone())
                        .text_size(px(10.))
                        .text_color(theme.muted_foreground)
                        .child(size_text),
                )
                .child(
                    div()
                        .px_1p5()
                        .py_0p5()
                        .rounded_full()
                        .bg(theme.secondary)
                        .font_family(theme.mono_font_family.clone())
                        .font_features(TABULAR_FIGURES.clone())
                        .text_size(px(10.))
                        .text_color(theme.muted_foreground)
                        .child(pct),
                )
        }))
}

fn folder_label(path: &Path) -> SharedString {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
        .into()
}
