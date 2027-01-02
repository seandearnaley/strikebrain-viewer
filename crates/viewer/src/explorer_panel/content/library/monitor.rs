//! Live Indexing Activity monitor popover and stable two-row footer trigger.
use std::path::PathBuf;
use std::time::Instant;

use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::popover::{Popover, PopoverState};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{ActiveTheme as _, Icon, Selectable, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Anchor, AnyElement, App, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, RenderOnce, Role, SharedString, StatefulInteractiveElement as _,
    StyleRefinement, Styled as _, TestSupportExt as _, Window, div, prelude::FluentBuilder as _,
    px,
};

use super::{
    ActivityBar, ExplorerPanel, QueueOverview, QueueState, Source, device, format_duration,
    format_percent, format_rate, percent,
};
use crate::explorer_panel::grouped;
use crate::keys::ManageContentSearch;
use crate::search::{IndexPhase, IndexingResources, SearchSettings, VisionDetail};
use crate::theme::TABULAR_FIGURES;

/// Hoverable two-row sidebar footer trigger for [`Popover`], preserving stable
/// vertical sizing and exposing the `library-activity` status element.
#[derive(IntoElement)]
struct ActivityTrigger {
    primary: SharedString,
    percent_label: Option<SharedString>,
    telemetry: Option<SharedString>,
    selected: bool,
    open: bool,
}

impl Selectable for ActivityTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }

    fn open(mut self, open: bool) -> Self {
        self.open = open;
        self
    }

    fn is_open(&self) -> bool {
        self.open
    }
}

impl RenderOnce for ActivityTrigger {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let active_bg = theme.tokens.sidebar_accent;
        let is_open = self.open || self.selected;
        v_flex()
            .id("indexing-monitor-trigger")
            .test_support()
            .w_full()
            .min_w_0()
            .px_1p5()
            .py_0p5()
            .gap_0p5()
            .rounded(theme.radius)
            .cursor_pointer()
            .when(is_open, |el| el.bg(active_bg))
            .hover(move |el| el.bg(active_bg))
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .gap_1p5()
                    .child(Spinner::new().xsmall().color(theme.muted_foreground))
                    .child(
                        div()
                            .id("library-activity")
                            .test_support()
                            .role(Role::Status)
                            .aria_label(self.primary.clone())
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .font_features(TABULAR_FIGURES.clone())
                            .text_color(theme.foreground)
                            .child(self.primary),
                    )
                    .when_some(self.percent_label, |row, pct| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .font_features(TABULAR_FIGURES.clone())
                                .text_color(theme.muted_foreground)
                                .child(pct),
                        )
                    }),
            )
            .when_some(self.telemetry, |col, line| {
                col.child(
                    div()
                        .id("library-telemetry")
                        .test_support()
                        .w_full()
                        .min_w_0()
                        .truncate()
                        .pl(px(18.))
                        .text_size(px(10.5))
                        .line_height(px(14.))
                        .font_features(TABULAR_FIGURES.clone())
                        .text_color(theme.muted_foreground)
                        .child(line),
                )
            })
    }
}

impl ExplorerPanel {
    /// Renders the clickable bottom-left live activity trigger + `Popover`
    /// monitor when an indexing pass is actively running.
    pub(in crate::explorer_panel) fn active_indexing_strip(
        &self,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let library = &self.content.library;
        let (_, source) = library.active_source().filter(|_| !library.paused)?;
        let now = Instant::now();
        let overview = library.overview(now, self.media_vectors_enabled())?;
        let primary = library.primary_status(&overview)?;
        let percent_label = overview.overall_percent.map(format_percent);
        let telemetry = source.telemetry_line_with(&overview);

        let trigger = ActivityTrigger {
            primary: primary.into(),
            percent_label: percent_label.map(Into::into),
            telemetry: telemetry.map(Into::into),
            selected: false,
            open: false,
        };
        let panel = cx.entity();
        let popover = Popover::new("indexing-monitor-popover")
            .anchor(Anchor::BottomLeft)
            .arrow(true)
            .w(px(340.))
            .trigger_style(StyleRefinement::default().w_full().min_w_0())
            .trigger(trigger)
            .content(move |_, _, cx| render_monitor_body(&panel, cx));

        let pause_btn = Button::new("pause-library-footer")
            .xsmall()
            .ghost()
            .icon(Icon::new(Icons::Pause).size_3())
            .accessibility_label("Pause indexing")
            .tooltip("Pause indexing")
            .on_click(cx.listener(|this, _, _, cx| this.set_automatic(false, cx)));

        Some(
            h_flex()
                .id("library-activity-row")
                .min_w_0()
                .flex_1()
                .items_center()
                .gap_0p5()
                .child(div().min_w_0().flex_1().child(popover))
                .child(pause_btn)
                .into_any_element(),
        )
    }

    /// Quiet single-row resume prompt shown while indexing is paused with
    /// unfinished folders in the queue. Uses a distinct element ID from
    /// `library-activity` so paused runs stay silent to status probes.
    pub(super) fn paused_indexing_strip(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let library = &self.content.library;
        if !library.paused || !self.content.installed || !library.has_unfinished_sources() {
            return None;
        }
        let theme = cx.theme();
        Some(
            h_flex()
                .id("library-paused-row")
                .min_w_0()
                .flex_1()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Indexing paused"),
                )
                .child(
                    Button::new("resume-library-footer")
                        .xsmall()
                        .ghost()
                        .icon(Icon::new(Icons::Play).size_3())
                        .accessibility_label("Resume indexing")
                        .tooltip("Resume indexing")
                        .on_click(cx.listener(|this, _, _, cx| this.set_automatic(true, cx))),
                )
                .into_any_element(),
        )
    }
}

/// Drawn from the strip of the folder being indexed, so never while paused.
fn render_monitor_body(panel: &Entity<ExplorerPanel>, cx: &Context<PopoverState>) -> AnyElement {
    let this = panel.read(cx);
    let theme = cx.theme();
    let now = Instant::now();
    let settings = this.content.search_settings;

    let mut root = v_flex()
        .id("indexing-monitor-content")
        .test_support()
        .w_full()
        .gap_3();

    if let Some((_, source)) = this.content.library.active_source()
        && let Some(overview) = this
            .content
            .library
            .overview(now, this.media_vectors_enabled())
    {
        root = root
            .child(render_active_header(panel, source, &overview, cx))
            .child(render_progress_block(
                &this.content.library,
                source,
                &overview,
                this.media_vectors_enabled(),
                cx,
            ))
            .child(render_metrics_grid(source, &overview, now, cx));
        if let Some(current) = source.active_file_label() {
            root = root.child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Current"),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .font_family(theme.mono_font_family.clone())
                            .text_color(theme.foreground)
                            .child(current),
                    ),
            );
        }
    }

    root = root.child(render_quick_settings(panel, settings, cx));

    if !this.content.library.sources.is_empty() {
        root = root.child(render_folder_queue(
            panel,
            &this.content.library.sources,
            cx,
        ));
    }

    let popover_entity = cx.entity();
    root = root.child(
        h_flex()
            .w_full()
            .pt_2()
            .border_t_1()
            .border_color(theme.border)
            .justify_end()
            .child(
                Button::new("monitor-open-settings")
                    .xsmall()
                    .ghost()
                    .label("Index Settings…")
                    .on_click(move |_, window, cx| {
                        popover_entity.update(cx, |state, cx| state.dismiss(window, cx));
                        window.dispatch_action(Box::new(ManageContentSearch), cx);
                    }),
            ),
    );
    root.into_any_element()
}

fn render_active_header(
    panel: &Entity<ExplorerPanel>,
    source: &Source,
    overview: &QueueOverview,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let folder_name = source
        .root
        .file_name()
        .unwrap_or(source.root.as_os_str())
        .to_string_lossy()
        .into_owned();
    let phase_label = source.phase_summary();
    let folder_position = overview.is_multi_folder().then(|| {
        format!(
            "{} of {}",
            overview.active_folder_index, overview.total_folders
        )
    });
    let toggle_panel = panel.clone();
    h_flex()
        .w_full()
        .min_w_0()
        .items_center()
        .justify_between()
        .gap_2()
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
                            Icon::new(Icons::Folder)
                                .small()
                                .text_color(theme.muted_foreground),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(folder_name),
                        )
                        .when_some(folder_position, |row, pos| {
                            row.child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .font_features(TABULAR_FIGURES.clone())
                                    .text_color(theme.muted_foreground)
                                    .child(pos),
                            )
                        }),
                )
                .child(
                    div()
                        .truncate()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(phase_label),
                ),
        )
        .child(
            Button::new("monitor-toggle-pause")
                .xsmall()
                .outline()
                .icon(Icon::new(Icons::Pause).size_3())
                .label("Pause")
                .on_click(move |_, _, cx| {
                    toggle_panel.update(cx, |this, cx| this.set_automatic(false, cx));
                }),
        )
        .into_any_element()
}

fn render_progress_block(
    library: &super::Library,
    source: &Source,
    overview: &QueueOverview,
    media_vectors: bool,
    cx: &App,
) -> AnyElement {
    let bar = match library.progress_bar(media_vectors) {
        Some(ActivityBar::Determinate(pct)) => {
            Progress::new("monitor-progress").value(pct).h(px(4.))
        }
        _ => Progress::new("monitor-progress").loading(true).h(px(4.)),
    };
    let (folder_left, folder_right) = folder_progress_labels(source);
    if !overview.is_multi_folder() {
        return v_flex()
            .w_full()
            .gap_1()
            .child(bar)
            .child(progress_caption_row(folder_left, folder_right, false, cx))
            .into_any_element();
    }

    let overall_left = overall_progress_label(overview);
    let overall_right = overview.overall_percent.map_or_default(format_percent);
    let folder_bar = match source.percent_done() {
        Some(pct) => Progress::new("monitor-folder-progress")
            .value(pct)
            .h(px(2.)),
        None => Progress::new("monitor-folder-progress")
            .loading(true)
            .h(px(2.)),
    };
    let folder_name = source
        .root
        .file_name()
        .unwrap_or(source.root.as_os_str())
        .to_string_lossy();
    let current_left = format!("{folder_name} · {folder_left}");

    v_flex()
        .w_full()
        .gap_2()
        .child(
            v_flex()
                .w_full()
                .gap_1()
                .child(bar)
                .child(progress_caption_row(overall_left, overall_right, false, cx)),
        )
        .child(
            v_flex()
                .w_full()
                .gap_1()
                .child(folder_bar)
                .child(progress_caption_row(current_left, folder_right, true, cx)),
        )
        .into_any_element()
}

fn folder_progress_labels(source: &Source) -> (String, String) {
    match source.counts.as_ref() {
        Some(counts) if counts.total > 0 => {
            let done = counts.done();
            let left = if counts.failed > 0 {
                format!(
                    "{} / {} files · {} skipped",
                    grouped(done),
                    grouped(counts.total),
                    grouped(counts.failed)
                )
            } else {
                format!("{} / {} files", grouped(done), grouped(counts.total))
            };
            (left, format_percent(percent(done, counts.total)))
        }
        _ => match source.phase.as_ref() {
            Some(IndexPhase::Scanning { scanned, total }) if *total > 0 => (
                format!("{} / {} entries", grouped(*scanned), grouped(*total)),
                format_percent(percent(*scanned, *total)),
            ),
            _ => ("Preparing…".into(), String::new()),
        },
    }
}

fn overall_progress_label(overview: &QueueOverview) -> String {
    if overview.overall_total > 0 {
        if overview.queued_folders > 0 {
            format!(
                "Overall · {} / {} files · {} queued",
                grouped(overview.overall_done),
                grouped(overview.overall_total),
                overview.queued_folders
            )
        } else {
            format!(
                "Overall · {} / {} files",
                grouped(overview.overall_done),
                grouped(overview.overall_total)
            )
        }
    } else if overview.queued_folders > 0 {
        format!("Overall · {} queued", overview.queued_folders)
    } else {
        "Overall · Preparing…".into()
    }
}

fn progress_caption_row(left: String, right: String, compact: bool, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let left_el = div()
        .min_w_0()
        .truncate()
        .font_features(TABULAR_FIGURES.clone())
        .text_color(theme.muted_foreground)
        .child(left);
    let right_el = div()
        .flex_shrink_0()
        .font_features(TABULAR_FIGURES.clone())
        .child(right);
    let (left_el, right_el) = if compact {
        (
            left_el.text_size(px(10.5)).line_height(px(14.)),
            right_el
                .text_size(px(10.5))
                .line_height(px(14.))
                .text_color(theme.muted_foreground),
        )
    } else {
        (
            left_el.text_xs(),
            right_el
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground),
        )
    };
    h_flex()
        .w_full()
        .justify_between()
        .items_center()
        .gap_2()
        .child(left_el)
        .child(right_el)
        .into_any_element()
}

fn render_metrics_grid(
    source: &Source,
    overview: &QueueOverview,
    now: Instant,
    cx: &App,
) -> AnyElement {
    let elapsed = overview
        .session_elapsed
        .map_or_else(|| "—".into(), |d| format_duration(d.as_secs_f64().max(1.0)));
    let elapsed_sub = overview
        .is_multi_folder()
        .then(|| {
            let folder = overview
                .folder_elapsed
                .map(|d| format_duration(d.as_secs_f64().max(1.0)))?;
            (folder != elapsed).then(|| format!("{folder} this folder"))
        })
        .flatten();
    let eta = overview
        .overall_eta
        .as_deref()
        .map_or_else(|| "—".into(), |s| format!("~{s}"));
    let eta_sub = overview
        .is_multi_folder()
        .then(|| {
            let folder = overview.folder_eta.as_deref()?;
            (overview.overall_eta.as_deref() != Some(folder))
                .then(|| format!("~{folder} this folder"))
        })
        .flatten();
    let speed = overview.live_rate.map_or_else(|| "—".into(), format_rate);
    let speed_sub = overview
        .live_rate
        .and_then(|_| overview.active_kind.map(|k| k.plural().to_owned()));
    let pipeline = format_pipeline_split(source, now);

    v_flex()
        .w_full()
        .gap_1p5()
        .child(
            h_flex()
                .w_full()
                .gap_1p5()
                .child(metric_tile("Elapsed", elapsed, elapsed_sub, cx))
                .child(metric_tile("Est. remaining", eta, eta_sub, cx)),
        )
        .child(
            h_flex()
                .w_full()
                .gap_1p5()
                .child(metric_tile("Throughput", speed, speed_sub, cx))
                .child(metric_tile("Pipeline", pipeline.0, pipeline.1, cx)),
        )
        .into_any_element()
}

fn format_pipeline_split(source: &Source, now: Instant) -> (String, Option<String>) {
    let Some((io_ms, infer_ms)) = source.stage_ms_per_file(now) else {
        return ("—".into(), None);
    };
    let total = io_ms.saturating_add(infer_ms);
    if total == 0 {
        return ("—".into(), None);
    }
    let device = device(source.gpu);
    if io_ms == 0 {
        return (format!("{device} {infer_ms} ms/file"), None);
    }
    let io_pct = io_ms.saturating_mul(100) / total;
    let infer_pct = 100_u64.saturating_sub(io_pct);
    (
        format!("I/O {io_pct}% · {device} {infer_pct}%"),
        Some(format!("{io_ms} ms · {infer_ms} ms/file")),
    )
}

fn metric_tile(label: &'static str, value: String, sub: Option<String>, cx: &App) -> AnyElement {
    let theme = cx.theme();
    v_flex()
        .flex_1()
        .min_w_0()
        .px_2()
        .py_1p5()
        .gap_0p5()
        .rounded(theme.radius)
        .bg(theme.secondary)
        .border_1()
        .border_color(theme.border)
        .child(
            div()
                .text_size(px(10.))
                .line_height(px(12.))
                .text_color(theme.muted_foreground)
                .child(label),
        )
        .child(
            div()
                .truncate()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .font_family(theme.mono_font_family.clone())
                .font_features(TABULAR_FIGURES.clone())
                .text_color(theme.foreground)
                .child(value),
        )
        .when_some(sub, |col, detail| {
            col.child(
                div()
                    .truncate()
                    .text_size(px(10.))
                    .line_height(px(12.))
                    .font_family(theme.mono_font_family.clone())
                    .font_features(TABULAR_FIGURES.clone())
                    .text_color(theme.muted_foreground)
                    .child(detail),
            )
        })
        .into_any_element()
}

fn render_quick_settings(
    panel: &Entity<ExplorerPanel>,
    settings: SearchSettings,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    v_flex()
        .w_full()
        .gap_1p5()
        .pt_2()
        .border_t_1()
        .border_color(theme.border)
        .child(render_resources_quick_row(panel, settings.resources, cx))
        .when(settings.media_enabled, |col| {
            col.child(render_vision_quick_row(panel, settings.vision_detail, cx))
        })
        .into_any_element()
}

fn render_resources_quick_row(
    panel: &Entity<ExplorerPanel>,
    active: IndexingResources,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let buttons = IndexingResources::ALL.map(|resources| {
        let id = match resources {
            IndexingResources::Low => "monitor-resources-low",
            IndexingResources::Balanced => "monitor-resources-balanced",
            IndexingResources::Max => "monitor-resources-max",
        };
        let switch_panel = panel.clone();
        Button::new(id)
            .label(resources.label())
            .selected(resources == active)
            .on_click(move |_, _, cx| {
                switch_panel.update(cx, |this, cx| this.select_indexing_resources(resources, cx));
            })
    });
    h_flex()
        .w_full()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("Resources"),
        )
        .child(
            ButtonGroup::new("monitor-indexing-resources")
                .xsmall()
                .outline()
                .children(buttons),
        )
        .into_any_element()
}

fn render_vision_quick_row(
    panel: &Entity<ExplorerPanel>,
    active: VisionDetail,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let buttons = VisionDetail::ALL.map(|detail| {
        let id = match detail {
            VisionDetail::Fast => "monitor-vision-fast",
            VisionDetail::Balanced => "monitor-vision-balanced",
            VisionDetail::Detailed => "monitor-vision-detailed",
        };
        let switch_panel = panel.clone();
        Button::new(id)
            .label(detail.label())
            .selected(detail == active)
            .on_click(move |_, _, cx| {
                switch_panel.update(cx, |this, cx| this.select_vision_detail(detail, cx));
            })
    });
    h_flex()
        .w_full()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("Image detail"),
        )
        .child(
            ButtonGroup::new("monitor-vision-detail")
                .xsmall()
                .outline()
                .children(buttons),
        )
        .into_any_element()
}

fn render_folder_queue(panel: &Entity<ExplorerPanel>, sources: &[Source], cx: &App) -> AnyElement {
    let theme = cx.theme();
    let mut list = v_flex()
        .w_full()
        .gap_1()
        .pt_2()
        .border_t_1()
        .border_color(theme.border)
        .child(
            div()
                .text_size(px(10.))
                .line_height(px(12.))
                .text_color(theme.muted_foreground)
                .child("Folders"),
        );

    for (ix, source) in sources.iter().enumerate() {
        let name = source
            .root
            .file_name()
            .unwrap_or(source.root.as_os_str())
            .to_string_lossy()
            .into_owned();
        let policy = panel.read(cx).folder_policy(&source.root);
        let status = if !policy.enabled {
            "Auto-index off".to_owned()
        } else if !policy.any_kind_enabled() {
            "No file types selected".to_owned()
        } else {
            source.status(false)
        };
        let can_prioritize = !source.offline
            && policy.enabled
            && policy.any_kind_enabled()
            && source.queue != QueueState::Excluded
            && (source.queue == QueueState::Pending || source.error.is_some());
        let root_path: PathBuf = source.root.clone();
        let prio_panel = panel.clone();
        list = list.child(
            h_flex()
                .w_full()
                .min_w_0()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    v_flex()
                        .min_w_0()
                        .flex_1()
                        .child(
                            div()
                                .truncate()
                                .text_xs()
                                .text_color(theme.foreground)
                                .child(name),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(10.5))
                                .font_features(TABULAR_FIGURES.clone())
                                .text_color(theme.muted_foreground)
                                .child(status),
                        ),
                )
                .when(can_prioritize, |row| {
                    row.child(
                        Button::new(("monitor-prioritize", ix))
                            .xsmall()
                            .ghost()
                            .label(if source.error.is_some() {
                                "Retry"
                            } else {
                                "Index next"
                            })
                            .on_click(move |_, _, cx| {
                                prio_panel.update(cx, |this, cx| {
                                    this.prioritize_folder(&root_path, cx);
                                });
                            }),
                    )
                }),
        );
    }
    list.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn percent_and_pipeline_split_format_measured_values_cleanly() {
        assert_eq!(format_percent(0.0), "0%");
        assert_eq!(format_percent(1.24), "1.2%");
        assert_eq!(format_percent(42.6), "43%");

        let t0 = Instant::now();
        let kind = crate::search::MediaKind::Image;
        let mut src = Source {
            run_started: Some(t0),
            ..Source::new(PathBuf::from("/tmp/art"))
        };
        src.enter_phase(IndexPhase::Embedding { kind, gpu: true });
        assert_eq!(format_pipeline_split(&src, t0), ("—".into(), None));
        src.record_timing(
            t0,
            crate::search::BatchTiming {
                kind: Some(crate::search::MediaKind::Image),
                files: 4,
                io_ms: 200,
                infer_ms: 800,
            },
        );
        assert_eq!(
            format_pipeline_split(&src, t0 + Duration::from_secs(1)),
            (
                "I/O 20% · GPU 80%".into(),
                Some("50 ms · 200 ms/file".into())
            )
        );

        // Reading the next batch says nothing of the device: it is the last one's.
        src.enter_phase(IndexPhase::Embedding { kind, gpu: false });
        src.enter_phase(IndexPhase::Reading { kind, file: None });
        let (split, _) = format_pipeline_split(&src, t0 + Duration::from_secs(1));
        assert_eq!(split, "I/O 20% · CPU 80%");
    }
}
