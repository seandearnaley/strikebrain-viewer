//! TreeSize-inspired storage analysis view inside the folder stage:
//! full disk-true scanning (including `.gitignore`d dirs, dotfiles, and `.git`),
//! logical vs allocated sizing, hidden-space partitioning, volume free/used
//! bar, Treemap / Pie / Bar charts, Extensions, and Top Files.

mod charts;
mod tables;
mod treemap;
mod volume;

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use explorer::{
    HiddenBucket, SizeMetric, StorageId, StorageKind, StorageProgress, StorageReport,
    format_storage_size, scan_storage_progressive,
};
use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::menu::ContextMenuExt as _;
use gpui_kit::component::progress::Progress;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render,
    Role, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task,
    TestSupportExt as _, Window, div, prelude::*, px,
};

use self::charts::Palette;
use self::volume::VolumeInfo;
use crate::explorer_panel::grouped;
use crate::stage::folder;
use crate::state::{AppState, FolderLayout};
use crate::theme::TABULAR_FIGURES;

/// Poll cadence for live progress and progressive snapshots while scanning.
const POLL_INTERVAL: Duration = Duration::from_millis(150);

/// Latest-wins handoff slot written by the scan thread and polled by the UI.
#[derive(Default)]
struct LiveScan {
    volume: Option<VolumeInfo>,
    progress: StorageProgress,
    latest: Option<StorageReport>,
}

/// Active visualization inside the Charts tab.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ChartMode {
    #[default]
    Treemap,
    Pie,
    Bar,
}

/// Active tab inside the Storage view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum StorageTab {
    #[default]
    Charts,
    Extensions,
    TopFiles,
}

/// Storage analysis view for the currently opened folder.
pub(crate) struct StorageView {
    state: Entity<AppState>,
    scan_root: Option<PathBuf>,
    target_path: Option<PathBuf>,
    target_rel: Option<String>,
    report: Option<Arc<StorageReport>>,
    volume: Option<VolumeInfo>,
    selected: StorageId,
    hovered: Option<StorageId>,
    tab: StorageTab,
    chart_mode: ChartMode,
    metric: SizeMetric,
    show_free_space: bool,
    scanning: bool,
    refreshing_same: bool,
    root_label: SharedString,
    error: Option<SharedString>,
    progress: Arc<AtomicU64>,
    live_progress: StorageProgress,
    cancel: Arc<AtomicBool>,
    scan_id: u64,
    scan_task: Option<Task<()>>,
    poll_task: Option<Task<()>>,
    _observe: Subscription,
}

impl std::fmt::Debug for StorageView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageView")
            .field("scan_root", &self.scan_root)
            .field("selected", &self.selected)
            .field("tab", &self.tab)
            .field("chart_mode", &self.chart_mode)
            .field("metric", &self.metric)
            .field("scanning", &self.scanning)
            .finish_non_exhaustive()
    }
}

impl Drop for StorageView {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl StorageView {
    pub(crate) fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let observe = cx.observe(&state, |this, _, cx| this.sync(cx));
        let mut this = Self {
            state,
            scan_root: None,
            target_path: None,
            target_rel: None,
            report: None,
            volume: None,
            selected: StorageId::ROOT,
            hovered: None,
            tab: StorageTab::default(),
            chart_mode: ChartMode::default(),
            metric: SizeMetric::Allocated,
            show_free_space: false,
            scanning: false,
            refreshing_same: false,
            root_label: SharedString::default(),
            error: None,
            progress: Arc::new(AtomicU64::new(0)),
            live_progress: StorageProgress::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            scan_id: 0,
            scan_task: None,
            poll_task: None,
            _observe: observe,
        };
        this.sync(cx);
        this
    }

    /// Synchronizes with `AppState`: starts a storage scan when switching to a
    /// different top-level folder, or jumps immediately within the cached report.
    pub(crate) fn sync(&mut self, cx: &mut Context<Self>) {
        let target = {
            let state = self.state.read(cx);
            if state.stage_view() != crate::StageView::Folder
                || state.folder_layout() != FolderLayout::Storage
            {
                return;
            }
            let Some((explorer, id)) = state.explorer().zip(state.current()) else {
                return;
            };
            let tree = explorer.tree();
            if !tree.kind(id).is_folder() {
                return;
            }
            let folder_abs = tree.abs_path(id);
            if !folder_abs.is_absolute() {
                return;
            }
            let root_abs = tree
                .folder_of(id)
                .map_or_else(|| folder_abs.clone(), |top| tree.abs_path(top));
            (root_abs, folder_abs)
        };

        let (root_abs, folder_abs) = target;
        if self.scan_root.as_deref() == Some(root_abs.as_path()) {
            if let Some(report) = &self.report
                && let Some(node_id) = report.node_for_abs(&folder_abs)
            {
                if self.selected != node_id
                    && self.target_path.as_deref() != Some(folder_abs.as_path())
                {
                    self.selected = node_id;
                    self.hovered = None;
                    self.target_rel = None;
                    self.target_path = Some(folder_abs);
                    cx.notify();
                }
            } else if self.scanning {
                self.target_rel = None;
                self.target_path = Some(folder_abs);
            }
            return;
        }
        self.start_scan(root_abs, Some(folder_abs), None, cx);
    }

    /// Rescans the active root folder, preserving the drilled-in subfolder if present.
    pub(crate) fn rescan(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.scan_root.clone() else {
            return;
        };
        let keep_rel = self
            .report
            .as_ref()
            .map(|r| r.node(self.selected).rel_path.to_string());
        self.start_scan(root, None, keep_rel, cx);
    }

    fn start_scan(
        &mut self,
        root: PathBuf,
        target_path: Option<PathBuf>,
        target_rel: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.cancel.store(true, Ordering::Relaxed);
        let same_root = self.scan_root.as_deref() == Some(root.as_path());
        if !same_root {
            // Never display the previous folder's charts under a new folder title.
            self.report = None;
            self.volume = None;
            self.selected = StorageId::ROOT;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicU64::new(0));
        let live = Arc::new(Mutex::new(LiveScan::default()));
        self.cancel = Arc::clone(&cancel);
        self.progress = Arc::clone(&progress);
        self.live_progress = StorageProgress::default();
        self.scan_id += 1;
        let scan_id = self.scan_id;
        self.root_label = root
            .file_name()
            .unwrap_or(root.as_os_str())
            .to_string_lossy()
            .into_owned()
            .into();
        self.scan_root = Some(root.clone());
        self.target_path = target_path;
        self.target_rel = target_rel;
        self.scanning = true;
        self.refreshing_same = same_root && self.report.is_some();
        self.error = None;
        self.hovered = None;

        let worker_cancel = Arc::clone(&cancel);
        let worker_progress = Arc::clone(&progress);
        let worker_live = Arc::clone(&live);
        self.scan_task = Some(cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn(async move {
                    let volume = VolumeInfo::query(&root);
                    {
                        let mut slot = worker_live.lock().unwrap_or_else(PoisonError::into_inner);
                        slot.volume = volume;
                    }
                    let report = scan_storage_progressive(
                        &root,
                        &worker_cancel,
                        Some(&worker_progress),
                        |snapshot, stats| {
                            let mut slot =
                                worker_live.lock().unwrap_or_else(PoisonError::into_inner);
                            slot.progress = stats;
                            slot.latest = Some(snapshot);
                        },
                    );
                    (volume, report)
                })
                .await;
            let _alive = this.update(cx, |this, cx| {
                this.finish_scan(scan_id, outcome.0, outcome.1, cx);
            });
        }));

        self.poll_task = Some(Self::spawn_poll_task(scan_id, progress, live, cx));
        cx.notify();
    }

    fn finish_scan(
        &mut self,
        scan_id: u64,
        volume: Option<VolumeInfo>,
        report: Result<StorageReport, explorer::ScanError>,
        cx: &mut Context<Self>,
    ) {
        if self.scan_id != scan_id {
            return;
        }
        self.scanning = false;
        self.refreshing_same = false;
        self.poll_task = None;
        self.volume = volume;
        match report {
            Ok(report) => {
                let prev_rel = self
                    .report
                    .as_ref()
                    .map(|r| r.node(self.selected).rel_path.to_string());
                let next_selected = resolve_selected(
                    &report,
                    self.target_rel.take().as_deref(),
                    self.target_path.take().as_deref(),
                    prev_rel.as_deref(),
                );
                self.report = Some(Arc::new(report));
                self.selected = next_selected;
                self.error = None;
            }
            Err(explorer::ScanError::Cancelled) => {}
            Err(err) => {
                self.error = Some(err.to_string().into());
            }
        }
        cx.notify();
    }

    fn spawn_poll_task(
        scan_id: u64,
        poll_progress: Arc<AtomicU64>,
        poll_live: Arc<Mutex<LiveScan>>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let mut last_items = 0_u64;
            let mut last_finalizing = false;
            loop {
                cx.background_executor().timer(POLL_INTERVAL).await;
                let alive = this.update(cx, |this, cx| {
                    if this.scan_id != scan_id || !this.scanning {
                        return false;
                    }
                    let (volume, stats, snapshot) = {
                        let mut slot = poll_live.lock().unwrap_or_else(PoisonError::into_inner);
                        (slot.volume, slot.progress, slot.latest.take())
                    };
                    let mut changed = false;
                    if this.volume.is_none() && volume.is_some() {
                        this.volume = volume;
                        changed = true;
                    }
                    let seen = stats.items_seen.max(poll_progress.load(Ordering::Relaxed));
                    if seen != last_items || stats.finalizing != last_finalizing {
                        last_items = seen;
                        last_finalizing = stats.finalizing;
                        this.live_progress = StorageProgress {
                            items_seen: seen,
                            ..stats
                        };
                        changed = true;
                    }
                    if let Some(snapshot) = snapshot {
                        let prev_rel = this
                            .report
                            .as_ref()
                            .map(|r| r.node(this.selected).rel_path.to_string());
                        let next_selected = resolve_selected(
                            &snapshot,
                            this.target_rel.as_deref(),
                            this.target_path.as_deref(),
                            prev_rel.as_deref(),
                        );
                        this.report = Some(Arc::new(snapshot));
                        this.selected = next_selected;
                        this.hovered = None;
                        changed = true;
                    }
                    if changed {
                        cx.notify();
                    }
                    true
                });
                if !matches!(alive, Ok(true)) {
                    break;
                }
            }
        })
    }

    fn select_node(
        &mut self,
        id: StorageId,
        kind: StorageKind,
        abs: PathBuf,
        cx: &mut Context<Self>,
    ) {
        match kind {
            StorageKind::Dir => {
                self.selected = id;
                self.hovered = None;
                self.target_rel = None;
                self.target_path = Some(abs);
                cx.notify();
            }
            StorageKind::File => self.open_file(&abs, cx),
            StorageKind::FileGroup | StorageKind::Unreadable => {}
        }
    }

    fn open_file(&mut self, abs: &std::path::Path, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            state.open_search_hit(abs, None, None, false, cx);
        });
    }

    fn set_hover(&mut self, id: Option<StorageId>, cx: &mut Context<Self>) {
        if self.hovered != id {
            self.hovered = id;
            cx.notify();
        }
    }

    fn toolbar_count(&self) -> String {
        let seen = self
            .live_progress
            .items_seen
            .max(self.progress.load(Ordering::Relaxed));
        if self.scanning && self.report.is_none() {
            return scanning_label(seen, self.live_progress.size.get(self.metric));
        }
        if let Some(report) = &self.report {
            let node = report.node(self.selected);
            let files = grouped(usize::try_from(node.files).unwrap_or(usize::MAX));
            let folders = grouped(usize::try_from(node.folders).unwrap_or(usize::MAX));
            if self.scanning {
                let verb = if self.live_progress.finalizing {
                    "Finalizing…".to_owned()
                } else if self.refreshing_same {
                    if seen > 0 {
                        format!(
                            "Refreshing {} items…",
                            grouped(usize::try_from(seen).unwrap_or(usize::MAX))
                        )
                    } else {
                        "Refreshing…".to_owned()
                    }
                } else {
                    scanning_label(seen, self.live_progress.size.get(self.metric))
                };
                return format!("{files} files · {folders} folders · {verb}");
            }
            return format!("{files} files · {folders} folders");
        }
        "Storage".into()
    }

    fn render_controls(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let metric = self.metric;
        let report = self.report.as_ref();
        let breadcrumbs = report.map(|r| self.render_breadcrumbs(r, cx));

        let metric_toggle = ButtonGroup::new("storage-metric")
            .xsmall()
            .compact()
            .child(
                Button::new("metric-allocated")
                    .label("Allocated")
                    .selected(metric == SizeMetric::Allocated)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.metric = SizeMetric::Allocated;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("metric-logical")
                    .label("Logical")
                    .selected(metric == SizeMetric::Logical)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.metric = SizeMetric::Logical;
                        cx.notify();
                    })),
            );

        let refresh_btn = Button::new("storage-refresh")
            .ghost()
            .xsmall()
            .icon(Icon::new(IconName::RefreshCw).size_3p5())
            .tooltip("Rescan Storage")
            .accessibility_label("Rescan Storage")
            .on_click(cx.listener(|this, _, _, cx| this.rescan(cx)));

        h_flex()
            .flex_shrink_0()
            .h_9()
            .w_full()
            .px_3()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(theme.border.opacity(0.6))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .children(breadcrumbs),
            )
            .child(metric_toggle)
            .child(refresh_btn)
    }

    fn render_breadcrumbs(&self, report: &StorageReport, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let ancestors = report.ancestors(self.selected);
        let parent_id = report.node(self.selected).parent;
        let mut items: Vec<AnyElement> = Vec::new();
        if let Some(pid) = parent_id {
            let abs = report.abs_path(pid);
            items.push(
                Button::new("storage-up")
                    .ghost()
                    .xsmall()
                    .compact()
                    .icon(Icon::new(Icons::FolderUp).size_3p5())
                    .tooltip("Parent folder")
                    .accessibility_label("Parent folder")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_node(pid, StorageKind::Dir, abs.clone(), cx);
                    }))
                    .into_any_element(),
            );
        }
        let last = ancestors.len().saturating_sub(1);
        for (ix, id) in ancestors.into_iter().enumerate() {
            if ix > 0 {
                items.push(
                    Icon::new(Icons::ChevronRight)
                        .size_3()
                        .flex_shrink_0()
                        .text_color(theme.muted_foreground)
                        .into_any_element(),
                );
            }
            let node = report.node(id);
            let name = node.name.to_string();
            let abs = report.abs_path(id);
            if ix == last {
                items.push(
                    div()
                        .id(("storage-crumb-current", id.index()))
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(theme.foreground)
                        .child(name)
                        .context_menu(move |menu, _, _| {
                            crate::context_menu::build_storage_menu(
                                menu,
                                StorageKind::Dir,
                                abs.clone(),
                                None,
                            )
                        })
                        .into_any_element(),
                );
            } else {
                let menu_abs = abs.clone();
                items.push(
                    div()
                        .id(("storage-crumb", id.index()))
                        .min_w_0()
                        .max_w(px(140.))
                        .truncate()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .cursor_pointer()
                        .hover(|s| s.text_color(theme.foreground))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_node(id, StorageKind::Dir, abs.clone(), cx);
                        }))
                        .child(name)
                        .context_menu(move |menu, _, _| {
                            crate::context_menu::build_storage_menu(
                                menu,
                                StorageKind::Dir,
                                menu_abs.clone(),
                                None,
                            )
                        })
                        .into_any_element(),
                );
            }
        }
        h_flex().min_w_0().items_center().gap_1().children(items)
    }

    fn render_summary(&self, report: &StorageReport, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let palette = Palette::for_mode(theme.is_dark());
        let node = report.node(self.selected);
        let root_size = report.node(StorageId::ROOT).size.get(self.metric);
        let total = node.size.get(self.metric);
        let hidden = node.buckets.hidden().get(self.metric);

        let metrics = h_flex()
            .w_full()
            .gap_4()
            .flex_wrap()
            .items_center()
            .child(stat_chip(
                "Allocated",
                format_storage_size(node.size.allocated),
                self.metric == SizeMetric::Allocated,
                theme.foreground,
                theme.muted_foreground,
            ))
            .child(stat_chip(
                "Logical",
                format_storage_size(node.size.logical),
                self.metric == SizeMetric::Logical,
                theme.foreground,
                theme.muted_foreground,
            ))
            .child(stat_chip(
                "Hidden",
                format!(
                    "{} ({})",
                    format_storage_size(hidden),
                    fmt_pct(hidden, total)
                ),
                false,
                if hidden > 0 {
                    palette.ignored
                } else {
                    theme.muted_foreground
                },
                theme.muted_foreground,
            ))
            .when(report.unreadable_count() > 0, |row| {
                row.child(stat_chip(
                    "Unreadable",
                    grouped(usize::try_from(report.unreadable_count()).unwrap_or(usize::MAX)),
                    false,
                    theme.warning,
                    theme.muted_foreground,
                ))
            });

        let folder_bar = render_folder_bar(node.buckets, self.metric, total, palette, cx);
        let volume_strip = self
            .volume
            .map(|vol| render_volume_strip(vol, root_size, palette, cx));

        v_flex()
            .flex_shrink_0()
            .w_full()
            .px_3()
            .py_2()
            .gap_2()
            .border_b_1()
            .border_color(theme.border.opacity(0.6))
            .bg(theme
                .sidebar
                .opacity(if theme.is_dark() { 0.35 } else { 0.45 }))
            .child(metrics)
            .child(folder_bar)
            .children(volume_strip)
    }

    fn render_tabs(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let tab_ix = match self.tab {
            StorageTab::Charts => 0,
            StorageTab::Extensions => 1,
            StorageTab::TopFiles => 2,
        };
        let tabs = div().id("storage-tabs-wrap").test_support().child(
            TabBar::new("storage-tabs")
                .segmented()
                .xsmall()
                .selected_index(tab_ix)
                .on_click(cx.listener(|this, ix: &usize, _, cx| {
                    this.tab = match *ix {
                        1 => StorageTab::Extensions,
                        2 => StorageTab::TopFiles,
                        _ => StorageTab::Charts,
                    };
                    cx.notify();
                }))
                .children([
                    Tab::new().label("Charts"),
                    Tab::new().label("Extensions"),
                    Tab::new().label("Top Files"),
                ]),
        );

        let chart_controls = (self.tab == StorageTab::Charts).then(|| {
            h_flex()
                .gap_1p5()
                .items_center()
                .when(
                    self.chart_mode == ChartMode::Pie && self.volume.is_some(),
                    |row| {
                        row.child(
                            Button::new("storage-free-space")
                                .ghost()
                                .xsmall()
                                .compact()
                                .label("Free space")
                                .selected(self.show_free_space)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_free_space = !this.show_free_space;
                                    cx.notify();
                                })),
                        )
                    },
                )
                .child(
                    ButtonGroup::new("storage-chart-mode")
                        .xsmall()
                        .compact()
                        .children(
                            [
                                (
                                    "chart-treemap",
                                    "Treemap",
                                    Icons::LayoutDashboard,
                                    ChartMode::Treemap,
                                ),
                                ("chart-pie", "Pie", Icons::ChartPie, ChartMode::Pie),
                                (
                                    "chart-bar",
                                    "Bar",
                                    Icons::ChartBarDecreasing,
                                    ChartMode::Bar,
                                ),
                            ]
                            .map(|(id, label, icon, mode)| {
                                Button::new(id)
                                    .icon(icon)
                                    .tooltip(label)
                                    .accessibility_label(label)
                                    .selected(self.chart_mode == mode)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.chart_mode = mode;
                                        cx.notify();
                                    }))
                            }),
                        ),
                )
        });

        h_flex()
            .flex_shrink_0()
            .h_9()
            .w_full()
            .px_3()
            .gap_2()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(theme.border.opacity(0.6))
            .child(tabs)
            .children(chart_controls)
    }

    fn render_body(&self, report: &Arc<StorageReport>, cx: &Context<Self>) -> AnyElement {
        let on_select: charts::SelectFn = {
            let entity = cx.weak_entity();
            Rc::new(move |id, kind, abs: PathBuf, cx: &mut App| {
                let _alive = entity.update(cx, |this, cx| this.select_node(id, kind, abs, cx));
            })
        };
        let on_hover: charts::HoverFn = {
            let entity = cx.weak_entity();
            Rc::new(move |id: Option<StorageId>, cx: &mut App| {
                let _alive = entity.update(cx, |this, cx| this.set_hover(id, cx));
            })
        };
        let on_open_file: tables::OpenFileFn = {
            let entity = cx.weak_entity();
            Rc::new(move |abs: PathBuf, cx: &mut App| {
                let _alive = entity.update(cx, |this, cx| this.open_file(&abs, cx));
            })
        };

        match self.tab {
            StorageTab::Charts => {
                let viz =
                    match self.chart_mode {
                        ChartMode::Treemap => div().flex_1().min_w_0().h_full().p_2().flex().child(
                            charts::render_treemap(
                                Arc::clone(report),
                                self.selected,
                                self.metric,
                                self.hovered,
                                Rc::clone(&on_select),
                                Rc::clone(&on_hover),
                                cx,
                            ),
                        ),
                        ChartMode::Pie => div().flex_1().min_w_0().h_full().p_2().flex().child(
                            charts::render_pie(
                                report,
                                self.selected,
                                self.metric,
                                self.volume,
                                self.show_free_space,
                                cx,
                            ),
                        ),
                        ChartMode::Bar => div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .p_2()
                            .flex()
                            .child(charts::render_bar(report, self.selected, self.metric, cx)),
                    };
                let breakdown = charts::render_breakdown_list(
                    report,
                    self.selected,
                    self.metric,
                    self.hovered,
                    &on_select,
                    &on_hover,
                    cx,
                );
                let hover_bar = self.render_hover_bar(report, cx);
                v_flex()
                    .size_full()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .child(viz)
                            .child(breakdown),
                    )
                    .child(hover_bar)
                    .into_any_element()
            }
            StorageTab::Extensions => tables::render_extensions(report, self.metric, cx),
            StorageTab::TopFiles => {
                tables::render_top_files(report, self.metric, &on_open_file, cx)
            }
        }
    }

    fn render_hover_bar(&self, report: &StorageReport, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let palette = Palette::for_mode(theme.is_dark());
        let id = self.hovered.unwrap_or(self.selected);
        let node = report.node(id);
        let parent_total = node.parent.map_or_else(
            || node.size.get(self.metric),
            |p| report.node(p).size.get(self.metric),
        );
        let label = if node.rel_path.is_empty() {
            node.name.to_string()
        } else {
            node.rel_path.to_string()
        };
        let badge = node.flags.label();
        h_flex()
            .flex_shrink_0()
            .h_6()
            .w_full()
            .px_3()
            .gap_2()
            .items_center()
            .border_t_1()
            .border_color(theme.border.opacity(0.6))
            .text_xs()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(theme.muted_foreground)
                    .child(label),
            )
            .when_some(badge, |row, text| {
                row.child(charts::hidden_pill(text, node.flags.bucket(), palette, cx))
            })
            .child(
                div()
                    .flex_shrink_0()
                    .font_features(TABULAR_FIGURES.clone())
                    .text_color(theme.foreground)
                    .child(format_storage_size(node.size.get(self.metric))),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .font_features(TABULAR_FIGURES.clone())
                    .text_color(theme.muted_foreground)
                    .child(fmt_pct(node.size.get(self.metric), parent_total)),
            )
    }

    fn clear_stale_for_root(&mut self, cx: &App) {
        let Some(root) = current_storage_root(self.state.read(cx)) else {
            return;
        };
        if self.scan_root.as_deref() == Some(root.as_path()) {
            return;
        }
        // Never flash the previous folder's report before `observe` fires.
        self.report = None;
        self.volume = None;
        self.selected = StorageId::ROOT;
        self.hovered = None;
        self.scanning = true;
        self.progress = Arc::new(AtomicU64::new(0));
        self.live_progress = StorageProgress::default();
        self.root_label = root
            .file_name()
            .unwrap_or(root.as_os_str())
            .to_string_lossy()
            .into_owned()
            .into();
    }

    fn render_toolbar(&self, cx: &Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);
        let total = state
            .explorer()
            .zip(state.current())
            .map_or(0, |(e, id)| e.children(id).len());
        let filtered = state
            .explorer()
            .is_some_and(explorer::Explorer::is_filter_active);
        let toolbar = folder::Toolbar {
            sort: state.sort(),
            crop: state.tile_crop(),
            count: total,
            count_override: Some(self.toolbar_count()),
            folder: Some(folder::FolderToolbar {
                layout: FolderLayout::Storage,
                total,
                filtered,
            }),
            state: self.state.clone(),
            density: None,
        };
        folder::toolbar(toolbar, cx)
    }
}

impl Render for StorageView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        self.clear_stale_for_root(cx);
        let toolbar = self.render_toolbar(cx);
        let content: AnyElement = if let Some(err) = &self.error {
            div()
                .flex_1()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .px_6()
                .text_sm()
                .text_color(theme.danger)
                .child(err.clone())
                .into_any_element()
        } else if let Some(report) = &self.report {
            v_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .when(self.scanning, |col| {
                    col.child(
                        Progress::new("storage-rescan-progress")
                            .loading(true)
                            .xsmall(),
                    )
                })
                .child(self.render_controls(cx))
                .child(self.render_summary(report, cx))
                .child(self.render_tabs(cx))
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .child(self.render_body(report, cx)),
                )
                .into_any_element()
        } else if self.scanning {
            v_flex()
                .id("storage-scanning")
                .test_support()
                .flex_1()
                .size_full()
                .items_center()
                .justify_center()
                .gap_3()
                .when(!self.root_label.is_empty(), |col| {
                    col.child(
                        div()
                            .text_sm()
                            .text_color(theme.foreground)
                            .child(self.root_label.clone()),
                    )
                })
                .child(
                    div().w_48().child(
                        Progress::new("storage-scan-progress")
                            .loading(true)
                            .xsmall(),
                    ),
                )
                .child(
                    div()
                        .text_xs()
                        .font_features(TABULAR_FIGURES.clone())
                        .text_color(theme.muted_foreground)
                        .child(self.toolbar_count()),
                )
                .into_any_element()
        } else {
            div()
                .flex_1()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("Open a folder on disk")
                .into_any_element()
        };

        v_flex()
            .id("folder-storage")
            .test_support()
            .role(Role::Region)
            .aria_label("Storage usage")
            .size_full()
            .bg(theme.background)
            .child(toolbar)
            .child(content)
    }
}

fn stat_chip(
    label: &'static str,
    value: String,
    active: bool,
    value_color: gpui_kit::Hsla,
    muted: gpui_kit::Hsla,
) -> impl IntoElement + use<> {
    h_flex()
        .gap_1p5()
        .items_baseline()
        .child(div().text_xs().text_color(muted).child(label))
        .child(
            div()
                .text_xs()
                .font_features(TABULAR_FIGURES.clone())
                .text_color(if active {
                    value_color
                } else {
                    value_color.opacity(0.85)
                })
                .child(value),
        )
}

fn render_folder_bar(
    buckets: explorer::StorageBuckets,
    metric: SizeMetric,
    total: u64,
    palette: Palette,
    cx: &App,
) -> impl IntoElement + use<> {
    let visible = buckets.visible.get(metric);
    let ignored = buckets.ignored.get(metric);
    let git = buckets.git.get(metric);
    let dotfile = buckets.dotfile.get(metric);
    v_flex()
        .w_full()
        .gap_1()
        .child(
            h_flex()
                .w_full()
                .h_2()
                .rounded_sm()
                .overflow_hidden()
                .bg(cx.theme().muted)
                .children([
                    segment(visible, total, palette.visible),
                    segment(ignored, total, palette.ignored),
                    segment(git, total, palette.git),
                    segment(dotfile, total, palette.dotfile),
                ]),
        )
        .child(
            h_flex()
                .w_full()
                .gap_3()
                .flex_wrap()
                .items_center()
                .text_xs()
                .child(bucket_key(
                    "Visible",
                    visible,
                    total,
                    HiddenBucket::Visible,
                    palette,
                    cx,
                ))
                .child(bucket_key(
                    "Ignored",
                    ignored,
                    total,
                    HiddenBucket::Ignored,
                    palette,
                    cx,
                ))
                .child(bucket_key(
                    ".git",
                    git,
                    total,
                    HiddenBucket::Git,
                    palette,
                    cx,
                ))
                .child(bucket_key(
                    "Hidden",
                    dotfile,
                    total,
                    HiddenBucket::Dotfile,
                    palette,
                    cx,
                )),
        )
}

fn render_volume_strip(
    vol: VolumeInfo,
    root_size: u64,
    palette: Palette,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let folder_on_vol = root_size.min(vol.total);
    let other_used = vol.other_used(folder_on_vol);
    let free = vol.available;
    v_flex()
        .id("storage-volume")
        .test_support()
        .w_full()
        .gap_1()
        .pt_1()
        .border_t_1()
        .border_color(theme.border.opacity(0.45))
        .child(
            h_flex()
                .w_full()
                .gap_2()
                .items_center()
                .text_xs()
                .child(
                    Icon::new(Icons::HardDrive)
                        .size_3p5()
                        .text_color(theme.muted_foreground),
                )
                .child(
                    div()
                        .text_color(theme.foreground)
                        .font_features(TABULAR_FIGURES.clone())
                        .child(format!(
                            "{} / {}",
                            format_storage_size(vol.used()),
                            format_storage_size(vol.total)
                        )),
                )
                .child(div().flex_1())
                .child(
                    div()
                        .text_color(palette.free)
                        .font_features(TABULAR_FIGURES.clone())
                        .child(format!(
                            "{} free ({:.0}%)",
                            format_storage_size(free),
                            vol.free_percent()
                        )),
                ),
        )
        .child(
            h_flex()
                .w_full()
                .h_1p5()
                .rounded_sm()
                .overflow_hidden()
                .bg(theme.muted)
                .children([
                    segment(folder_on_vol, vol.total, palette.visible),
                    segment(other_used, vol.total, palette.other_volume),
                    segment(free, vol.total, palette.free.opacity(0.55)),
                ]),
        )
}

fn segment(part: u64, total: u64, color: gpui_kit::Hsla) -> impl IntoElement + use<> {
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "segment widths convert u64 byte ratios to flex percentages"
    )]
    let ratio = if total == 0 {
        0.0
    } else {
        (part as f64 / total as f64).clamp(0.0, 1.0) as f32
    };
    div()
        .h_full()
        .w(gpui_kit::relative(ratio))
        .when(part > 0, |bar| bar.min_w(px(2.)))
        .bg(color)
}

fn bucket_key(
    label: &'static str,
    bytes: u64,
    total: u64,
    bucket: HiddenBucket,
    palette: Palette,
    cx: &App,
) -> impl IntoElement + use<> {
    let color = palette.bucket_color(bucket);
    h_flex()
        .gap_1()
        .items_center()
        .child(div().size_2().rounded_xs().bg(color))
        .child(div().text_color(cx.theme().muted_foreground).child(label))
        .child(
            div()
                .font_features(TABULAR_FIGURES.clone())
                .text_color(cx.theme().foreground)
                .child(format!(
                    "{} ({})",
                    format_storage_size(bytes),
                    fmt_pct(bytes, total)
                )),
        )
}

#[expect(
    clippy::cast_precision_loss,
    reason = "display percentage formatting over byte counts"
)]
fn fmt_pct(part: u64, total: u64) -> String {
    if total == 0 {
        "0.0%".into()
    } else {
        format!("{:.1}%", (part as f64 / total as f64) * 100.0)
    }
}

fn scanning_label(seen: u64, bytes: u64) -> String {
    if seen == 0 {
        return "Scanning…".into();
    }
    let count = grouped(usize::try_from(seen).unwrap_or(usize::MAX));
    if bytes > 0 {
        format!("Scanning {count} items · {}…", format_storage_size(bytes))
    } else {
        format!("Scanning {count} items…")
    }
}

fn resolve_selected(
    report: &StorageReport,
    target_rel: Option<&str>,
    target_path: Option<&std::path::Path>,
    prev_rel: Option<&str>,
) -> StorageId {
    target_rel
        .and_then(|rel| report.find_rel(rel))
        .or_else(|| target_path.and_then(|path| report.node_for_abs(path)))
        .or_else(|| prev_rel.and_then(|rel| report.find_rel(rel)))
        .unwrap_or(StorageId::ROOT)
}

fn current_storage_root(state: &AppState) -> Option<PathBuf> {
    let (explorer, id) = state.explorer().zip(state.current())?;
    let tree = explorer.tree();
    if !tree.kind(id).is_folder() {
        return None;
    }
    let folder_abs = tree.abs_path(id);
    if !folder_abs.is_absolute() {
        return None;
    }
    Some(
        tree.folder_of(id)
            .map_or(folder_abs, |top| tree.abs_path(top)),
    )
}
