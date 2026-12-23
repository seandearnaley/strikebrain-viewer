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
    ActivityBar, ExplorerPanel, QueueState, Source, format_duration, format_rate, percent,
};
use crate::explorer_panel::grouped;
use crate::search::{IndexPhase, VisionDetail};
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
    pub(super) fn active_indexing_strip(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let library = &self.content.library;
        let (_, source) = library.active_source()?;
        let now = Instant::now();
        let primary = library.primary_status()?;
        let percent_label = source.percent_done().map(format_percent);
        let telemetry = source.telemetry_line(now);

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
            .content(move |state, window, cx| render_monitor_body(&panel, state, window, cx));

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

fn format_percent(pct: f32) -> String {
    if pct > 0.0 && pct < 10.0 {
        format!("{pct:.1}%")
    } else {
        format!("{pct:.0}%")
    }
}

fn render_monitor_body(
    panel: &Entity<ExplorerPanel>,
    popover: &mut PopoverState,
    _window: &mut Window,
    cx: &mut Context<PopoverState>,
) -> AnyElement {
    let this = panel.read(cx);
    let theme = cx.theme();
    let now = Instant::now();
    let paused = this.content.library.paused;
    let settings = this.content.search_settings;

    let mut root = v_flex()
        .id("indexing-monitor-content")
        .test_support()
        .w_full()
        .gap_3();

    if let Some((_, source)) = this.content.library.active_source() {
        root = root
            .child(render_active_header(panel, source, paused, cx))
            .child(render_progress_block(&this.content.library, source, cx))
            .child(render_metrics_grid(source, now, cx));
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
    } else {
        root = root.child(
            div()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(if paused {
                    "Indexing paused"
                } else {
                    "Indexing idle"
                }),
        );
    }

    if settings.media_enabled {
        root = root.child(render_vision_quick_row(panel, settings.vision_detail, cx));
    }

    if !this.content.library.sources.is_empty() {
        root = root.child(render_folder_queue(
            panel,
            &this.content.library.sources,
            paused,
            cx,
        ));
    }

    let settings_panel = panel.clone();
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
                        settings_panel.update(cx, |this, cx| this.manage_content(window, cx));
                    }),
            ),
    );
    let _ = popover;
    root.into_any_element()
}

fn render_active_header(
    panel: &Entity<ExplorerPanel>,
    source: &Source,
    paused: bool,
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
    let toggle_panel = panel.clone();
    let next_auto = paused;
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
                        ),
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
                .icon(Icon::new(if paused { Icons::Play } else { Icons::Pause }).size_3())
                .label(if paused { "Resume" } else { "Pause" })
                .on_click(move |_, _, cx| {
                    toggle_panel.update(cx, |this, cx| this.set_automatic(next_auto, cx));
                }),
        )
        .into_any_element()
}

fn render_progress_block(library: &super::Library, source: &Source, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let bar = match library.progress_bar() {
        Some(ActivityBar::Determinate(pct)) => {
            Progress::new("monitor-progress").value(pct).h(px(4.))
        }
        _ => Progress::new("monitor-progress").loading(true).h(px(4.)),
    };
    let (left_text, right_text) = match source.counts.as_ref() {
        Some(counts) if counts.total > 0 => {
            let done = counts.indexed + counts.failed;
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
    };
    v_flex()
        .w_full()
        .gap_1()
        .child(bar)
        .child(
            h_flex()
                .w_full()
                .justify_between()
                .items_center()
                .child(
                    div()
                        .text_xs()
                        .font_features(TABULAR_FIGURES.clone())
                        .text_color(theme.muted_foreground)
                        .child(left_text),
                )
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .font_features(TABULAR_FIGURES.clone())
                        .text_color(theme.foreground)
                        .child(right_text),
                ),
        )
        .into_any_element()
}

fn render_metrics_grid(source: &Source, now: Instant, cx: &App) -> AnyElement {
    let elapsed = source
        .elapsed_at(now)
        .map_or_else(|| "—".into(), |d| format_duration(d.as_secs_f64().max(1.0)));
    let eta = source
        .eta_at(now)
        .map_or_else(|| "—".into(), |s| format!("~{s}"));
    let speed = source
        .files_per_sec_at(now)
        .map_or_else(|| "—".into(), format_rate);
    let pipeline = format_pipeline_split(source, now);

    v_flex()
        .w_full()
        .gap_1p5()
        .child(
            h_flex()
                .w_full()
                .gap_1p5()
                .child(metric_tile("Elapsed", elapsed, None, cx))
                .child(metric_tile("Est. remaining", eta, None, cx)),
        )
        .child(
            h_flex()
                .w_full()
                .gap_1p5()
                .child(metric_tile("Throughput", speed, None, cx))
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
    let device = match source.phase.as_ref() {
        Some(IndexPhase::Embedding { gpu: false, .. }) => "CPU",
        _ => "GPU",
    };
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
        .pt_2()
        .border_t_1()
        .border_color(theme.border)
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

fn render_folder_queue(
    panel: &Entity<ExplorerPanel>,
    sources: &[Source],
    paused: bool,
    cx: &App,
) -> AnyElement {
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
        let status = source.status(paused);
        let can_prioritize = !paused
            && !source.offline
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
    use std::collections::VecDeque;
    use std::time::Duration;

    #[test]
    fn percent_and_pipeline_split_format_measured_values_cleanly() {
        assert_eq!(format_percent(0.0), "0%");
        assert_eq!(format_percent(1.24), "1.2%");
        assert_eq!(format_percent(42.6), "43%");

        let t0 = Instant::now();
        let mut src = Source {
            root: PathBuf::from("/tmp/art"),
            offline: false,
            dismissed: false,
            encoding: true,
            queue: QueueState::Current,
            phase: Some(IndexPhase::Embedding {
                kind: crate::search::MediaKind::Image,
                gpu: true,
            }),
            run_started: Some(t0),
            recent_completions: VecDeque::new(),
            recent_timings: VecDeque::new(),
            counts: None,
            error: None,
        };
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
    }
}
