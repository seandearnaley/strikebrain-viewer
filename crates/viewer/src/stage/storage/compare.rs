use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use explorer::{SizeMetric, format_size, scan_storage};
use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::Button;
use gpui_kit::component::empty::{Empty, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Anchor, AnyElement, Context, FontWeight, IntoElement, ParentElement as _, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, div, prelude::*, px,
};

use super::charts::ClearFilterFn;
use super::volume::VolumeInfo;
use super::{
    CachedReport, IndexedFiles, NoFiles, StorageView, file_name, is_left, render_no_files,
};
use crate::explorer_panel::grouped;
use crate::row::file_icon;
use crate::search::diff::{DiffItem, FolderDiffReport, Gaps, compare_folder_centroids};
use crate::search::slab::similarity_pct;
use crate::stage::Load;
use crate::theme::TABULAR_FIGURES;

const DIFF_LIMIT: usize = 25;

#[derive(Clone, Debug, PartialEq, Eq)]
struct CompareKey {
    a: IndexedFiles,
    b: IndexedFiles,
    deleted: Vec<PathBuf>,
}

struct CompareResult {
    report: FolderDiffReport,
    allocated: HashMap<PathBuf, u64>,
}

#[derive(Default)]
pub(super) struct CompareState {
    pub(super) other_folder: Option<PathBuf>,
    found: Option<Result<CompareResult, NoFiles>>,
    key: Option<CompareKey>,
    search: Option<Load>,
    folder_rev: u64,
}

impl CompareState {
    pub(super) fn stop_search(&mut self) {
        if self.search.take().is_some() {
            self.key = None;
        }
    }

    fn report(&self) -> Option<&FolderDiffReport> {
        Some(&self.found.as_ref()?.as_ref().ok()?.report)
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
        let chosen = self.compare.other_folder.take();
        let folder_b = chosen.filter(|chosen| others.contains(chosen));
        let Some(folder_b) = folder_b.or_else(|| others.first().cloned()) else {
            return;
        };
        let mut b = self.indexed_files_in(&folder_b, folder_b.clone(), cx);
        b.sorted_by = self.bucket_filter.map(|_| self.compare.folder_rev);
        let key = CompareKey {
            a: self.indexed_files_in(&folder_a, folder_a.clone(), cx),
            b,
            deleted: self.state.read(cx).deleted_paths(),
        };
        self.compare.other_folder = Some(folder_b.clone());
        let was = self.compare.key.as_ref();
        if was == Some(&key) {
            return;
        }
        if !was.is_some_and(|was| key.a.is_newer(&was.a) && key.b.is_newer(&was.b)) {
            self.compare.found = None;
            self.compare.stop_search();
        } else if self.compare.search.is_some() {
            return;
        }
        if self.waits_to_sort() {
            return;
        }
        let report_a = self.report().cloned();
        let cached = self.cached_report(&folder_b);
        let sorts = self.bucket_filter.is_some();
        let folder_rev = self.compare.folder_rev;
        self.compare.key = Some(key.clone());
        self.compare.search = Some(self.search_index(
            move |store, stop| {
                let scanned = (sorts && cached.is_none())
                    .then(|| scan_storage(&folder_b, stop, None).ok().map(Arc::new))
                    .flatten();
                let report_b = cached.or_else(|| scanned.clone());
                let visit = scanned.map(|report| CachedReport {
                    root: folder_b.clone(),
                    report,
                    volume: VolumeInfo::query(&folder_b),
                });
                let find = || {
                    let load =
                        |files: IndexedFiles, rep: Option<&explorer::StorageReport>| match files
                            .load(store, rep)
                        {
                            Err(NoFiles::NoneMatch) => Ok(Vec::new()),
                            read => read.map(|mut files| {
                                files.retain(|file| is_left(&file.path, &key.deleted));
                                files
                            }),
                        };
                    let (a, b) = (
                        load(key.a, report_a.as_deref())?,
                        load(key.b, report_b.as_deref())?,
                    );
                    if a.is_empty() && b.is_empty() {
                        return Err(NoFiles::NoneMatch);
                    }
                    let report =
                        compare_folder_centroids(folder_a, &a, folder_b, &b, DIFF_LIMIT, stop)
                            .ok_or(NoFiles::NoneMatch)?;
                    let mut allocated = HashMap::new();
                    for item in report
                        .gaps_in_b
                        .least_like
                        .iter()
                        .chain(&report.gaps_in_a.least_like)
                        .chain(&report.outliers_a)
                    {
                        if let Ok(meta) = std::fs::symlink_metadata(&item.path) {
                            allocated.insert(item.path.clone(), explorer::allocated_bytes(&meta));
                        }
                    }
                    Ok(CompareResult { report, allocated })
                };
                (find(), visit)
            },
            move |this, (found, visit), cx| {
                this.compare.search = None;
                this.compare.found = Some(found);
                if let Some(visit) = visit.filter(|_| this.compare.folder_rev == folder_rev) {
                    this.cache_report(visit, cx);
                }
            },
            cx,
        ));
    }

    pub(super) fn compare_folder_changed(
        &mut self,
        changed: impl FnOnce(&Path) -> bool,
        cx: &mut Context<Self>,
    ) {
        if self.compare.other_folder.as_deref().is_some_and(changed) {
            self.compare.folder_rev += 1;
            cx.notify();
        }
    }

    fn set_compare_folder(&mut self, folder: PathBuf, cx: &mut Context<Self>) {
        self.compare.other_folder = Some(folder);
        cx.notify();
    }

    pub(super) fn render_compare_controls(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let others = self.other_roots(cx);
        let current = self.compare.other_folder.clone();
        let label: SharedString = current
            .as_deref()
            .map_or_else(|| "Select folder".into(), file_name);
        let entity = cx.entity();
        let overlap = self.compare.report().map(|r| {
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
                            PopupMenuItem::new(file_name(dir))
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

    pub(super) fn render_compare_tab(
        &self,
        on_clear_filter: ClearFilterFn,
        cx: &Context<Self>,
    ) -> AnyElement {
        let compared = match &self.compare.found {
            Some(Ok(compared)) => compared,
            Some(Err(why)) => {
                let not_indexed = "Index both folders to compare";
                return render_no_files(*why, not_indexed, on_clear_filter, cx);
            }
            None => {
                return div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Spinner::new().small())
                    .into_any_element();
            }
        };
        let report = &compared.report;
        let allocated = &compared.allocated;
        let metric = self.metric;

        if report.gaps_in_b.total == 0
            && report.gaps_in_a.total == 0
            && report.outliers_a.is_empty()
        {
            let theme = cx.theme();
            let header = EmptyHeader::new()
                .media(
                    EmptyMedia::new()
                        .with_variant(EmptyMediaVariant::Icon)
                        .child(
                            Icon::new(Icons::Check)
                                .text_color(theme.muted_foreground)
                                .size_4(),
                        ),
                )
                .title(EmptyTitle::new().child("No differences found"));
            return div()
                .id("storage-compare-view")
                .test_support()
                .size_full()
                .flex()
                .child(Empty::new().header(header))
                .into_any_element();
        }

        let name_a = file_name(&report.folder_a);
        let name_b = file_name(&report.folder_b);
        let gaps = |id, title: String, gaps: &Gaps| {
            let title = format!("{title} · {}", grouped(gaps.total));
            (gaps.total > 0)
                .then(|| render_diff_section(id, title, &gaps.least_like, allocated, metric, cx))
        };
        v_flex()
            .id("storage-compare-view")
            .test_support()
            .size_full()
            .overflow_y_scrollbar()
            .p_3()
            .gap_4()
            .children(gaps(
                "compare-gaps-b",
                format!("In {name_a}, missing from {name_b}"),
                &report.gaps_in_b,
            ))
            .children(gaps(
                "compare-gaps-a",
                format!("Unique to {name_b}"),
                &report.gaps_in_a,
            ))
            .when(!report.outliers_a.is_empty(), |col| {
                col.child(render_diff_section(
                    "compare-outliers",
                    format!(
                        "Off-theme in {name_a} · {}",
                        grouped(report.outliers_a.len())
                    ),
                    &report.outliers_a,
                    allocated,
                    metric,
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
    allocated: &HashMap<PathBuf, u64>,
    metric: SizeMetric,
    cx: &Context<StorageView>,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let hover_bg = theme.muted;
    v_flex()
        .id(id)
        .test_support()
        .role(Role::Group)
        .aria_label(title.clone())
        .w_full()
        .gap_1()
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.muted_foreground)
                .child(title),
        )
        .children(items.iter().enumerate().map(|(ix, item)| {
            let open_path = item.path.clone();
            let name = file_name(&item.path);
            let ext = item
                .path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default();
            let pct: SharedString = format!("{}%", similarity_pct(item.score)).into();
            let display_size = match metric {
                SizeMetric::Logical => item.size,
                SizeMetric::Allocated => allocated.get(&item.path).copied().unwrap_or(item.size),
            };
            let size_text: SharedString = format_size(display_size).into();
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

#[cfg(test)]
mod tests {
    use gpui_kit::TestAppContext;
    use gpui_kit::test::TestWindowExt as _;

    use super::*;
    use crate::explorer_panel::IndexEvent;
    use crate::stage::storage::tests::{Dashboard, text_files};
    use crate::state::{DeleteVerb, LibraryChange};
    use crate::testing::{Indexed, along, click_row};

    fn beside(
        cx: &mut TestAppContext,
        second: &[(&str, Vec<f32>)],
    ) -> (Dashboard, PathBuf, Indexed) {
        let dashboard = Dashboard::open(cx, &text_files());
        let other = Indexed::new(second);
        std::fs::write(other.root.join("not-indexed.txt"), "x").unwrap();
        let entries: Vec<_> = second
            .iter()
            .map(|(name, vector)| (other.root.join(name), vector.clone()))
            .collect();
        let entries: Vec<_> = entries
            .iter()
            .map(|(path, vector)| (path.as_path(), vector.clone(), Vec::new()))
            .collect();
        crate::search::seed_vectors_for_test(dashboard.files.store.path(), &other.root, &entries)
            .unwrap();
        dashboard.open_beside(cx, &other.root);
        (dashboard, other.root.clone(), other)
    }

    fn missing(dashboard: &Dashboard, cx: &mut TestAppContext) -> Vec<String> {
        dashboard.update(cx, |storage, _| {
            let gaps = &storage.compare.report().unwrap().gaps_in_b;
            let names = gaps.least_like.iter().map(|item| file_name(&item.path));
            names.map(|name| name.to_string()).collect()
        })
    }

    #[gpui_kit::test]
    fn a_folder_that_is_not_indexed_is_not_said_to_miss_files(cx: &mut TestAppContext) {
        let (dashboard, ..) = beside(cx, &[]);
        dashboard.click_tab(cx, 4);
        assert!(!dashboard.shows(cx, "compare-gaps-b"));
        assert!(!dashboard.shows(cx, "storage-compare-overlap"));
    }

    #[gpui_kit::test]
    fn a_deleted_file_is_no_difference_before_the_index_forgets_it(cx: &mut TestAppContext) {
        let (dashboard, second, _other) = beside(
            cx,
            &[("x.txt", along(4, 5, 1.0)), ("y.txt", along(6, 7, 1.0))],
        );
        dashboard.click_tab(cx, 4);
        let differences = |cx: &mut TestAppContext| {
            dashboard.settle(cx);
            dashboard.settle(cx);
            dashboard.update(cx, |storage, _| {
                let report = storage.compare.report().unwrap();
                [&report.gaps_in_b, &report.gaps_in_a].map(|gaps| {
                    let files = gaps.least_like.iter();
                    let mut names: Vec<_> = files
                        .map(|item| file_name(&item.path).to_string())
                        .collect();
                    names.sort();
                    (gaps.total, names)
                })
            })
        };
        let named = |names: &[&str]| {
            let names: Vec<_> = names.iter().map(|&name| name.to_owned()).collect();
            (names.len(), names)
        };
        let all = [
            named(&["a.txt", "b.txt", "c.txt"]),
            named(&["x.txt", "y.txt"]),
        ];
        assert_eq!(differences(cx), all);

        let left = [named(&["a.txt", "b.txt"]), named(&["y.txt"])];
        let gone = [
            dashboard.files.root.join("songs/c.txt"),
            second.join("x.txt"),
        ];
        let ops = gone.clone().map(|path| {
            dashboard.state(cx, |state, cx| {
                state.begin_optimistic_delete(vec![path], DeleteVerb::Trash, cx)
            })
        });
        assert_eq!(differences(cx), left, "as the deletes begin");

        for (op, path) in ops.into_iter().zip(&gone) {
            std::fs::remove_file(path).unwrap();
            dashboard.state(cx, |state, cx| {
                state.commit_optimistic_delete(op, std::slice::from_ref(path), &[], cx);
                state.refresh(cx);
            });
        }
        cx.run_until_parked();
        assert!(dashboard.state(cx, |state, _| state.deleted_paths().is_empty()));
        assert_eq!(differences(cx), left, "once they are gone");
    }

    #[gpui_kit::test]
    fn the_other_folders_ignored_files_are_known_before_it_is_visited(cx: &mut TestAppContext) {
        let (dashboard, second, _other) = beside(cx, &[("out/x.txt", along(0, 1, 1.0))]);
        std::fs::create_dir(second.join(".git")).unwrap();
        std::fs::write(second.join(".gitignore"), "out/\n").unwrap();
        dashboard.update(cx, |storage, cx| {
            storage.toggle_bucket_filter(explorer::HiddenBucket::Ignored, cx);
        });
        dashboard.click_tab(cx, 4);
        dashboard.update(cx, |storage, _| {
            let report = storage.compare.report().unwrap();
            let names = report.gaps_in_a.least_like.iter();
            let names: Vec<_> = names.map(|item| file_name(&item.path)).collect();
            assert_eq!(names, ["x.txt"]);
        });
    }

    #[gpui_kit::test]
    fn a_report_whose_folder_changed_while_it_was_read_is_not_kept(cx: &mut TestAppContext) {
        type Change = fn(&mut StorageView, &Path, &mut Context<StorageView>);

        let (dashboard, second, _other) = beside(cx, &[("out/x.txt", along(0, 1, 1.0))]);
        dashboard.update(cx, |storage, cx| {
            storage.toggle_bucket_filter(explorer::HiddenBucket::Visible, cx);
        });
        dashboard.settle(cx);
        let ways: [(&str, Change, bool); 4] = [
            ("nothing", |_, _, _| {}, true),
            (
                "listed again",
                |storage, folder, cx| {
                    let listed = LibraryChange::Listed(folder.to_owned());
                    storage.handle_library_change(&listed, cx);
                },
                false,
            ),
            (
                "a file operation",
                |storage, folder, cx| {
                    storage.rescan_for_mutation(&[folder.join("out")], 1, &[], cx);
                },
                false,
            ),
            (
                "all folders",
                |storage, _, cx| storage.rescan_all_for_mutation(1, cx),
                false,
            ),
        ];
        for (way, change, kept) in ways {
            dashboard.update(cx, |storage, cx| {
                storage.forget_cached(&second, cx);
                storage.compare.key = None;
                storage.ensure_compare_loaded(cx);
                change(storage, &second, cx);
            });
            cx.run_until_parked();
            dashboard.update(cx, |storage, _| {
                assert_eq!(storage.cached_report(&second).is_some(), kept, "{way}");
            });
        }
    }

    #[gpui_kit::test]
    fn compare_follows_the_folder_in_view_the_index_and_the_sidebar(cx: &mut TestAppContext) {
        let (dashboard, second, _other) = beside(cx, &[("x.txt", along(0, 1, 1.0))]);
        dashboard.click_tab(cx, 4);
        assert_eq!(missing(&dashboard, cx), ["c.txt"]);

        dashboard.files.add(&[("songs/d.txt", along(4, 5, 1.0))]);
        dashboard.update(cx, |storage, cx| {
            storage.handle_index_event(&IndexEvent::IndexMoved, cx);
        });
        dashboard.settle(cx);
        assert_eq!(missing(&dashboard, cx), ["c.txt", "d.txt"]);

        dashboard.state(cx, |state, cx| state.set_query("d.txt", cx));
        dashboard.settle(cx);
        assert_eq!(missing(&dashboard, cx), ["d.txt"]);
        dashboard.state(cx, |state, cx| state.set_query("", cx));

        click_row(cx, dashboard.handle, &dashboard.view, &second);
        assert!(
            !dashboard.shows(cx, "storage-compare-overlap"),
            "the old pair's"
        );
        cx.run_until_parked();
        dashboard.settle(cx);
        dashboard.update(cx, |storage, _| {
            assert_eq!(storage.compare.report().unwrap().folder_a, second);
        });
    }

    #[gpui_kit::test]
    fn compare_does_its_work_again_for_the_index_alone(cx: &mut TestAppContext) {
        let (dashboard, second, _other) = beside(cx, &[("x.txt", along(0, 1, 1.0))]);
        dashboard.click_tab(cx, 4);
        let compared = |cx: &mut TestAppContext| {
            dashboard.settle(cx);
            dashboard.update(cx, |storage, _| storage.compare.key.clone())
        };
        let before = compared(cx);
        for listed in [&dashboard.files.root, &second] {
            let listed = LibraryChange::Listed(listed.clone());
            dashboard.update(cx, |storage, cx| storage.handle_library_change(&listed, cx));
        }
        assert_eq!(compared(cx), before, "it reads nothing but the index");
    }

    #[gpui_kit::test]
    fn compare_says_how_many_files_are_missing_when_it_lists_a_few(cx: &mut TestAppContext) {
        let (dashboard, second, _other) = beside(cx, &[("x.txt", along(0, 1, 1.0))]);
        let names: Vec<String> = (0..30).map(|n| format!("songs/{n:02}.txt")).collect();
        let songs: Vec<_> = names
            .iter()
            .map(|name| (&**name, along(2, 3, 1.0)))
            .collect();
        dashboard.files.add(&songs);
        dashboard.click_tab(cx, 4);
        let (first, second) = (file_name(&dashboard.files.root), file_name(&second));
        cx.update_window(dashboard.handle, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find("compare-gaps-b").label(),
                Some(&*format!("In {first}, missing from {second} · 31"))
            );
            assert!(
                window.try_find("compare-gaps-a").is_none(),
                "nothing to list"
            );
            assert!(window.find("storage-compare-overlap").visible());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn compare_makes_way_when_the_other_folder_is_closed(cx: &mut TestAppContext) {
        let (dashboard, second, _other) = beside(cx, &[("x.txt", along(0, 1, 1.0))]);
        dashboard.click_tab(cx, 4);
        assert!(dashboard.shows(cx, "compare-gaps-b"));
        let node = crate::testing::node_at(cx, &dashboard.view, &second);
        dashboard.state(cx, |state, cx| state.remove_folder(node, cx));
        cx.run_until_parked();
        assert!(!dashboard.shows(cx, "compare-gaps-b"));
        assert!(dashboard.shows(cx, "storage-treemap"));
    }

    #[gpui_kit::test]
    fn compare_points_at_the_folder_in_view(cx: &mut TestAppContext) {
        let (dashboard, ..) = beside(cx, &[("x.txt", along(0, 1, 1.0))]);
        dashboard.click_tab(cx, 4);
        let pointed = dashboard.update(cx, |storage, _| storage.pointed_path());
        assert_eq!(pointed, Some(dashboard.files.root.clone()));
    }

    #[gpui_kit::test]
    fn compare_shows_empty_state_when_folders_match_with_no_outliers(cx: &mut TestAppContext) {
        let same = [("a.txt", along(0, 1, 1.0)), ("b.txt", along(0, 1, 1.0))];
        let dashboard = Dashboard::open(cx, &same);
        let other = Indexed::new(&same);
        let entries: Vec<_> = same
            .iter()
            .map(|(name, vector)| (other.root.join(name), vector.clone()))
            .collect();
        let refs: Vec<_> = entries
            .iter()
            .map(|(path, vector)| (path.as_path(), vector.clone(), Vec::new()))
            .collect();
        crate::search::seed_vectors_for_test(dashboard.files.store.path(), &other.root, &refs)
            .unwrap();
        dashboard.open_beside(cx, &other.root);
        dashboard.click_tab(cx, 4);
        cx.update_window(dashboard.handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("compare-gaps-b").is_none());
            assert!(window.try_find("compare-gaps-a").is_none());
            assert!(window.try_find("compare-outliers").is_none());
            assert!(window.find("storage-compare-view").visible());
        })
        .unwrap();
    }
}
