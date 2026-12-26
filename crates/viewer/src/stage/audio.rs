//! The Stage Waveform Player (`ENG-15`): high-DPI interactive peak/RMS waveform
//! canvas with click-and-drag scrubbing, low-latency playback, Space play/stop,
//! `L` loop toggle, Auto-Audition for zero-friction sample library browsing,
//! volume/mute controls, and technical + musical metadata display.

use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use explorer::format_size;
use gpui_kit::assets::IconName as AssetIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Bounds, Context, Corners, Entity, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent,
    PaintQuad, ParentElement as _, Pixels, Render, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, TestSupportExt as _, Window,
    canvas, div, point, prelude::*, px, size,
};

use crate::audio::resample::one_shot_frames;
use crate::audio::{AudioEngine, DecodedAudio, WaveformPeaks, format_duration_ms};
use crate::search::SemanticHeatmap;
use crate::state::AppState;
use crate::theme::TABULAR_FIGURES;

/// Horizontal padding inside the waveform canvas so click-to-seek aligns
/// pixel-for-pixel with the painted waveform bars and playhead.
const WAVEFORM_PAD_X: f32 = 14.0;

/// Playhead redraw interval while playing (~30 fps; idle = 0 wakeups).
const PLAYHEAD_TICK: Duration = Duration::from_millis(33);

const MAX_SLICE_MS: u64 = 30_000;

#[expect(
    clippy::cast_precision_loss,
    reason = "normalized waveform fraction over track duration"
)]
fn clamp_slice_range(anchor: f32, target: f32, duration_ms: u64) -> (f32, f32) {
    let a = anchor.clamp(0.0, 1.0);
    let mut b = target.clamp(0.0, 1.0);
    if duration_ms > MAX_SLICE_MS {
        let max_span = MAX_SLICE_MS as f32 / duration_ms as f32;
        if (b - a).abs() > max_span {
            b = if b >= a { a + max_span } else { a - max_span }.clamp(0.0, 1.0);
        }
    }
    (a.min(b), a.max(b))
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped audio slice bounds in milliseconds"
)]
fn slice_bounds_ms(start_frac: f32, end_frac: f32, duration_ms: u64) -> (u64, u64) {
    let start_ms = (start_frac.clamp(0.0, 1.0) * duration_ms as f32).round() as u64;
    let raw_end = (end_frac.clamp(0.0, 1.0) * duration_ms as f32).round() as u64;
    let end_ms = raw_end
        .min(duration_ms)
        .min(start_ms.saturating_add(MAX_SLICE_MS));
    (start_ms, end_ms)
}

/// Stage entity that renders the active audio file's waveform player and
/// synchronizes with the shared [`AudioEngine`].
pub(crate) struct AudioView {
    state: Entity<AppState>,
    engine: AudioEngine,
    quick_view: bool,
    path: Option<Arc<Path>>,
    name: SharedString,
    file_size: u64,
    decoded: Option<DecodedAudio>,
    heatmap: Option<SemanticHeatmap>,
    waveform_bounds: Rc<Cell<Bounds<Pixels>>>,
    scrubbing: bool,
    slice_mode: bool,
    slice_range: Option<(f32, f32)>,
    selecting_slice: Option<f32>,
    slice_task: Option<Task<()>>,
    volume: Entity<SliderState>,
    _volume_sub: Subscription,
    playhead_task: Option<Task<()>>,
}

impl AudioView {
    pub(crate) fn new(
        state: Entity<AppState>,
        engine: AudioEngine,
        volume: Entity<SliderState>,
        quick_view: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let volume_sub = cx.subscribe(&volume, |this, _, event: &SliderEvent, cx| {
            if let SliderEvent::Change(val) = *event {
                this.engine.set_volume(val.end());
                cx.notify();
            }
        });
        Self {
            state,
            engine,
            quick_view,
            path: None,
            name: SharedString::default(),
            file_size: 0,
            decoded: None,
            heatmap: None,
            waveform_bounds: Rc::new(Cell::new(Bounds::default())),
            scrubbing: false,
            slice_mode: false,
            slice_range: None,
            selecting_slice: None,
            slice_task: None,
            volume,
            _volume_sub: volume_sub,
            playhead_task: None,
        }
    }

    pub(crate) fn show(
        &mut self,
        path: Arc<Path>,
        name: SharedString,
        file_size: u64,
        decoded: DecodedAudio,
        seek: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        let reloads = self.path.as_ref() == Some(&path) && seek.is_none();
        let start = if reloads {
            let position = self.active_playback_ms().map_or(0, |(_, ms)| ms);
            (position, self.is_playing())
        } else {
            (seek.unwrap_or(0), self.engine.auto_audition())
        };
        self.load_track(path, name, file_size, decoded, start, cx);
    }

    fn load_track(
        &mut self,
        path: Arc<Path>,
        name: SharedString,
        file_size: u64,
        decoded: DecodedAudio,
        (start_ms, should_play): (u64, bool),
        cx: &mut Context<Self>,
    ) {
        self.engine
            .load(Arc::clone(&path), &decoded, start_ms, should_play);
        if self.path.as_deref() != Some(path.as_ref()) {
            self.heatmap = None;
        }
        self.path = Some(path);
        self.name = name;
        self.file_size = file_size;
        self.decoded = Some(decoded);
        self.scrubbing = false;
        self.slice_mode = false;
        self.slice_range = None;
        self.selecting_slice = None;
        self.slice_task = None;
        if should_play {
            self.start_playhead_ticker(cx);
        } else {
            self.playhead_task = None;
        }
        cx.notify();
    }

    /// Clears the Stage player and stops playback if this view's file was
    /// playing.
    pub(crate) fn clear(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = &self.path {
            self.engine.unload(path);
        }
        self.path = None;
        self.decoded = None;
        self.heatmap = None;
        self.scrubbing = false;
        self.slice_mode = false;
        self.slice_range = None;
        self.selecting_slice = None;
        self.slice_task = None;
        self.playhead_task = None;
        cx.notify();
    }

    pub(crate) fn set_heatmap(&mut self, heatmap: Option<SemanticHeatmap>, cx: &mut Context<Self>) {
        if self.heatmap != heatmap {
            self.heatmap = heatmap;
            cx.notify();
        }
    }

    /// Toggles play/pause (Space shortcut and Play button).
    pub(crate) fn toggle_play(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.path.as_ref() else {
            return;
        };
        let snap = self.engine.snapshot();
        if snap.path.as_deref() == Some(path.as_ref()) {
            self.engine.toggle_play();
            if self.engine.is_playing() {
                self.start_playhead_ticker(cx);
            } else {
                self.playhead_task = None;
            }
        } else if let Some(decoded) = &self.decoded {
            self.engine.load(Arc::clone(path), decoded, 0, true);
            self.start_playhead_ticker(cx);
        }
        cx.notify();
    }

    pub(crate) fn stop(&mut self, cx: &mut Context<Self>) {
        self.engine.stop();
        self.playhead_task = None;
        cx.notify();
    }

    pub(crate) fn toggle_loop(&mut self, cx: &mut Context<Self>) {
        let _ = self.engine.toggle_loop();
        cx.notify();
    }

    pub(crate) fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        let _ = self.engine.toggle_mute();
        cx.notify();
    }

    pub(crate) fn toggle_auto_audition(&mut self, cx: &mut Context<Self>) {
        let _ = self.engine.toggle_auto_audition();
        cx.notify();
    }

    pub(crate) fn is_playing(&self) -> bool {
        self.path
            .as_deref()
            .is_some_and(|p| self.engine.is_playing_path(p))
    }

    pub(crate) fn active_playback_ms(&self) -> Option<(Arc<Path>, u64)> {
        let path = self.path.as_ref()?;
        let snap = self.engine.snapshot();
        if snap.path.as_deref() == Some(path.as_ref()) {
            Some((Arc::clone(path), snap.position_ms))
        } else {
            None
        }
    }

    /// Seeks the currently displayed track directly to `ms` (e.g., when opening
    /// a timestamped audio search hit while the file is already on the Stage).
    pub(crate) fn seek_ms(&mut self, ms: u64, cx: &mut Context<Self>) {
        if let Some(path) = self.path.as_ref()
            && self.engine.snapshot().path.as_deref() != Some(path.as_ref())
            && let Some(decoded) = &self.decoded
        {
            let should_play = self.engine.auto_audition();
            self.engine.load(Arc::clone(path), decoded, ms, should_play);
            if should_play {
                self.start_playhead_ticker(cx);
            }
        } else {
            self.engine.seek_ms(ms);
        }
        cx.notify();
    }

    fn duration_ms(&self, decoded: &DecodedAudio) -> u64 {
        let now = self.engine.snapshot();
        if now.path == self.path {
            now.duration_ms
        } else {
            decoded.playable_ms()
        }
    }

    fn start_playhead_ticker(&mut self, cx: &mut Context<Self>) {
        let engine = self.engine.clone();
        self.playhead_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(PLAYHEAD_TICK).await;
                let playing = engine.is_playing();
                let updated = this.update(cx, |view, cx| {
                    if !playing {
                        view.playhead_task = None;
                    }
                    cx.notify();
                });
                if !playing || updated.is_err() {
                    break;
                }
            }
        }));
    }

    fn fraction_at_x(&self, x: Pixels) -> Option<f32> {
        let bounds = self.waveform_bounds.get();
        let width: f32 = bounds.size.width.into();
        let draw_w = (width - WAVEFORM_PAD_X * 2.0).max(1.0);
        if width <= 1.0 {
            return None;
        }
        let origin: f32 = bounds.origin.x.into();
        let pos: f32 = x.into();
        Some(((pos - (origin + WAVEFORM_PAD_X)) / draw_w).clamp(0.0, 1.0))
    }

    fn seek_at_x(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let Some(fraction) = self.fraction_at_x(x) else {
            return;
        };
        if let Some(path) = self.path.as_ref()
            && self.engine.snapshot().path.as_deref() != Some(path.as_ref())
            && let Some(decoded) = &self.decoded
        {
            self.engine.load(Arc::clone(path), decoded, 0, false);
        }
        self.engine.seek_fraction(fraction);
        cx.notify();
    }

    fn search_selected_slice(&mut self, cx: &mut Context<Self>) {
        let Some((s_frac, e_frac)) = self.slice_range else {
            return;
        };
        let Some(decoded) = self.decoded.clone() else {
            return;
        };
        let path = self.path.clone();
        let duration_ms = self.duration_ms(&decoded);
        let (start_ms, end_ms) = slice_bounds_ms(s_frac, e_frac, duration_ms);
        let label = format!(
            "{} ({}–{})",
            self.name,
            format_duration_ms(start_ms, false),
            format_duration_ms(end_ms, false),
        );
        self.slice_task = Some(cx.spawn(async move |this, cx| {
            let pcm = cx
                .background_spawn(async move {
                    extract_audio_slice_16k_i16(
                        path.as_deref(),
                        &decoded,
                        s_frac,
                        e_frac,
                        start_ms,
                        end_ms,
                    )
                })
                .await;
            drop(this.update(cx, |view, cx| {
                view.slice_task = None;
                if let Ok(pcm_16k) = pcm
                    && !pcm_16k.is_empty()
                {
                    let seed = crate::search::SeedTerm::audio_slice(label, pcm_16k);
                    view.state
                        .update(cx, |s, cx| s.find_similar_with_seeds(vec![seed], cx));
                }
                cx.notify();
            }));
        }));
    }
}

impl Render for AudioView {
    #[expect(
        clippy::too_many_lines,
        reason = "structured single-screen audio player layout: header, waveform canvas, transport"
    )]
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let Some(decoded) = self.decoded.as_ref() else {
            return div().size_full().into_any_element();
        };
        let meta = &decoded.metadata;
        let snap = self.engine.snapshot();
        let is_active_track = self
            .path
            .as_deref()
            .is_some_and(|p| snap.path.as_deref() == Some(p));
        let playing = is_active_track && snap.playing;
        let position_ms = if is_active_track { snap.position_ms } else { 0 };
        let duration_ms = self.duration_ms(decoded);
        let progress = if is_active_track {
            snap.progress()
        } else {
            0.0
        };

        let precise = duration_ms < 60_000;
        let elapsed_label: SharedString = format_duration_ms(position_ms, precise).into();
        let total_label: SharedString = format_duration_ms(duration_ms, precise).into();

        // Embedded title / artist subtitle only when real tags exist.
        let tag_subtitle: Option<SharedString> = match (&meta.title, &meta.artist, &meta.album) {
            (Some(t), Some(a), _) => Some(format!("{t} · {a}").into()),
            (Some(t), None, Some(al)) => Some(format!("{t} · {al}").into()),
            (Some(t), None, None) => Some(t.clone().into()),
            (None, Some(a), Some(al)) => Some(format!("{a} · {al}").into()),
            (None, Some(a), None) => Some(a.clone().into()),
            (None, None, Some(al)) => Some(al.clone().into()),
            (None, None, None) => None,
        };

        let mut tech_specs: Vec<SharedString> = Vec::new();
        if duration_ms > 0 {
            tech_specs.push(format_duration_ms(duration_ms, precise).into());
        }
        let sr = meta.sample_rate_label();
        if !sr.is_empty() {
            tech_specs.push(sr.into());
        }
        if let Some(bits) = meta.bits_per_sample {
            tech_specs.push(format!("{bits}-bit").into());
        }
        if meta.channels > 0 {
            tech_specs.push(meta.channel_label().into());
        }
        if !meta.codec.is_empty() {
            tech_specs.push(meta.codec.clone().into());
        }
        if self.file_size > 0 {
            tech_specs.push(format_size(self.file_size).into());
        }

        let mut musical_badges: Vec<(&'static str, SharedString)> = Vec::new();
        if let Some(bpm) = meta.bpm {
            musical_badges.push(("audio-bpm", format!("{bpm} BPM").into()));
        }
        if let Some(key) = &meta.musical_key {
            musical_badges.push(("audio-key", key.clone().into()));
        }
        if meta.loop_frames.is_some() {
            musical_badges.push(("audio-smpl-loop", "Loop Markers".into()));
        }

        let peaks = decoded.peaks.clone();
        let bounds_cell = Rc::clone(&self.waveform_bounds);
        let loop_range_norm = meta.loop_frames.and_then(|(s, e)| {
            if decoded.total_frames > 0 && e > s {
                #[expect(clippy::cast_precision_loss, reason = "normalized loop overlay")]
                let total = decoded.total_frames as f32;
                #[expect(clippy::cast_precision_loss, reason = "normalized loop overlay")]
                Some((
                    (s as f32 / total).clamp(0.0, 1.0),
                    (e as f32 / total).clamp(0.0, 1.0),
                ))
            } else {
                None
            }
        });
        let primary = theme.primary;
        let warning = theme.warning;
        let muted_fg = theme.muted_foreground;
        let fg = theme.foreground;
        let border = theme.border;
        let heatmap_for_paint = self.heatmap.clone();
        let slice_for_paint = self.slice_range;

        let waveform_canvas = canvas(
            move |bounds, _, _| {
                bounds_cell.set(bounds);
                bounds
            },
            move |bounds, _, window, _| {
                paint_waveform(
                    window,
                    bounds,
                    &peaks,
                    progress,
                    loop_range_norm,
                    slice_for_paint,
                    heatmap_for_paint.as_ref(),
                    primary,
                    warning,
                    muted_fg,
                    fg,
                );
            },
        )
        .size_full();

        let semantic_strip = self.heatmap.as_ref().map(|hm| {
            render_media_heatmap_strip(
                "audio-semantic-heatmap",
                "audio-heatmap-span",
                hm,
                warning,
                cx,
            )
        });

        let waveform_box = div()
            .id("audio-waveform")
            .test_support()
            .role(Role::Slider)
            .aria_label(format!("Waveform {}", self.name))
            .aria_value(elapsed_label.clone())
            .relative()
            .w_full()
            .h(px(164.))
            .rounded(theme.radius_lg)
            .bg(theme
                .secondary
                .opacity(if theme.is_dark() { 0.45 } else { 0.55 }))
            .border_1()
            .border_color(border.opacity(0.65))
            .cursor_pointer()
            .overflow_hidden()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                    if !this.quick_view && (this.slice_mode || ev.modifiers.shift) {
                        if let Some(frac) = this.fraction_at_x(ev.position.x) {
                            this.scrubbing = false;
                            this.selecting_slice = Some(frac);
                            this.slice_range = Some((frac, frac));
                            cx.notify();
                        }
                        return;
                    }
                    this.slice_range = None;
                    this.scrubbing = true;
                    this.seek_at_x(ev.position.x, cx);
                }),
            )
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                if ev.pressed_button != Some(MouseButton::Left) {
                    this.scrubbing = false;
                    this.selecting_slice = None;
                    return;
                }
                if let Some(anchor) = this.selecting_slice {
                    if let Some(frac) = this.fraction_at_x(ev.position.x) {
                        let duration = this.decoded.as_ref().map_or(0, |d| this.duration_ms(d));
                        this.slice_range = Some(clamp_slice_range(anchor, frac, duration));
                        cx.notify();
                    }
                    return;
                }
                if this.scrubbing {
                    this.seek_at_x(ev.position.x, cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.scrubbing = false;
                    if this.selecting_slice.take().is_some() {
                        this.slice_mode = false;
                        if this.slice_range.is_some_and(|(s, e)| (e - s) < 0.005) {
                            this.slice_range = None;
                        }
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.scrubbing = false;
                    if this.selecting_slice.take().is_some() {
                        this.slice_mode = false;
                        if this.slice_range.is_some_and(|(s, e)| (e - s) < 0.005) {
                            this.slice_range = None;
                        }
                        cx.notify();
                    }
                }),
            )
            .child(waveform_canvas);

        let play_icon = if playing {
            AssetIcon::Pause
        } else {
            AssetIcon::Play
        };
        let play_label = match (playing, self.quick_view) {
            (true, true) => "Pause",
            (false, true) => "Play",
            (true, false) => "Pause (Space)",
            (false, false) => "Play (Space)",
        };

        let play_btn = Button::new("audio-play-toggle")
            .icon(Icon::new(play_icon))
            .primary()
            .tooltip(play_label)
            .accessibility_label(if playing { "Pause" } else { "Play" })
            .on_click(cx.listener(|this, _, _, cx| this.toggle_play(cx)));

        let stop_btn = Button::new("audio-stop")
            .icon(Icon::new(AssetIcon::Square))
            .ghost()
            .compact()
            .tooltip("Stop")
            .accessibility_label("Stop")
            .on_click(cx.listener(|this, _, _, cx| this.stop(cx)));

        let loop_btn = {
            let btn = Button::new("audio-loop-toggle")
                .icon(Icon::new(AssetIcon::Repeat))
                .compact()
                .tooltip("Loop (L)")
                .accessibility_label("Loop")
                .on_click(cx.listener(|this, _, _, cx| this.toggle_loop(cx)));
            if snap.looping {
                btn.primary()
            } else {
                btn.ghost()
            }
        };

        let auto_btn = {
            let btn = Button::new("audio-auto-audition")
                .icon(Icon::new(AssetIcon::Headphones))
                .label("Auto")
                .small()
                .tooltip("Auto-Audition")
                .accessibility_label("Auto-Audition")
                .on_click(cx.listener(|this, _, _, cx| this.toggle_auto_audition(cx)));
            if snap.audition.is_auto() {
                btn.primary()
            } else {
                btn.ghost()
            }
        };

        let mute_icon = if snap.muted || snap.volume <= 0.001 {
            AssetIcon::VolumeX
        } else {
            AssetIcon::Volume2
        };
        let mute_btn = Button::new("audio-mute-toggle")
            .icon(Icon::new(mute_icon).text_color(if snap.muted {
                theme.muted_foreground
            } else {
                theme.foreground
            }))
            .ghost()
            .compact()
            .tooltip(if snap.muted { "Unmute (M)" } else { "Mute (M)" })
            .accessibility_label(if snap.muted { "Unmute" } else { "Mute" })
            .on_click(cx.listener(|this, _, _, cx| this.toggle_mute(cx)));

        let playback_error = is_active_track
            .then(|| snap.error.clone())
            .flatten()
            .map(|msg| {
                let label: SharedString = msg.into();
                h_flex()
                    .id("audio-playback-error")
                    .test_support()
                    .role(Role::Status)
                    .aria_label(label.clone())
                    .px_2p5()
                    .py_1()
                    .gap_1p5()
                    .items_center()
                    .rounded(theme.radius)
                    .bg(theme.warning.opacity(0.14))
                    .border_1()
                    .border_color(theme.warning.opacity(0.45))
                    .child(
                        Icon::new(AssetIcon::TriangleAlert)
                            .size_3p5()
                            .text_color(theme.warning),
                    )
                    .child(div().text_xs().text_color(theme.warning).child(label))
            });

        let transport = h_flex()
            .w_full()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .child(play_btn)
                    .child(stop_btn)
                    .child(loop_btn)
                    .when(!self.quick_view, |row| row.child(auto_btn)),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(mute_btn)
                    .child(div().w(px(96.)).child(Slider::new(&self.volume))),
            );

        let specs_row = h_flex()
            .id("audio-specs")
            .test_support()
            .role(Role::Group)
            .aria_label(
                tech_specs
                    .iter()
                    .map(SharedString::as_ref)
                    .collect::<Vec<_>>()
                    .join(" · "),
            )
            .flex_wrap()
            .items_center()
            .gap_1p5()
            .children(musical_badges.into_iter().map(|(id, text)| {
                div()
                    .id(id)
                    .test_support()
                    .role(Role::Label)
                    .aria_label(text.clone())
                    .px_2()
                    .py_0p5()
                    .rounded_full()
                    .bg(theme.primary.opacity(0.14))
                    .text_xs()
                    .font_features(TABULAR_FIGURES.clone())
                    .text_color(theme.primary)
                    .child(text)
            }))
            .children(tech_specs.into_iter().map(|spec| {
                div()
                    .px_2()
                    .py_0p5()
                    .rounded_full()
                    .bg(theme.secondary.opacity(0.75))
                    .text_xs()
                    .font_features(TABULAR_FIGURES.clone())
                    .text_color(theme.muted_foreground)
                    .child(spec)
            }));

        v_flex()
            .id("stage-audio")
            .test_support()
            .role(Role::Group)
            .aria_label(self.name.clone())
            .size_full()
            .items_center()
            .justify_center()
            .px_8()
            .py_6()
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(760.))
                    .gap_4()
                    .child(
                        v_flex()
                            .gap_1p5()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Icon::new(AssetIcon::AudioWaveform)
                                            .size_5()
                                            .text_color(theme.primary),
                                    )
                                    .child(
                                        div()
                                            .id("audio-title")
                                            .test_support()
                                            .role(Role::Label)
                                            .aria_label(self.name.clone())
                                            .min_w_0()
                                            .flex_1()
                                            .truncate()
                                            .text_base()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(theme.foreground)
                                            .child(self.name.clone()),
                                    )
                                    .when_some(
                                        self.slice_range.filter(|&(s, e)| (e - s) >= 0.005),
                                        |row, (s, e)| {
                                            let (start_ms, end_ms) =
                                                slice_bounds_ms(s, e, duration_ms);
                                            let slice_label: SharedString = format!(
                                                "Slice {}–{}",
                                                format_duration_ms(start_ms, false),
                                                format_duration_ms(end_ms, false),
                                            )
                                            .into();
                                            row.child(
                                                Button::new("audio-slice-search")
                                                    .icon(Icon::new(AssetIcon::Sparkles))
                                                    .label(slice_label)
                                                    .small()
                                                    .primary()
                                                    .tooltip("Find Similar")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.search_selected_slice(cx);
                                                    })),
                                            )
                                        },
                                    )
                                    .when_some(
                                        (!self.quick_view)
                                            .then(|| self.path.as_ref().filter(|p| p.is_absolute()))
                                            .flatten()
                                            .cloned(),
                                        |row, path| {
                                            let slice_btn = {
                                                let btn = Button::new("audio-slice-toggle")
                                                    .icon(Icon::new(AssetIcon::Scissors))
                                                    .small()
                                                    .compact()
                                                    .tooltip("Select audio slice")
                                                    .accessibility_label("Select audio slice")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.slice_mode = !this.slice_mode;
                                                        cx.notify();
                                                    }));
                                                if self.slice_mode {
                                                    btn.primary()
                                                } else {
                                                    btn.ghost()
                                                }
                                            };
                                            row.child(slice_btn).child(
                                                Button::new("stage-find-similar")
                                                    .icon(Icon::new(AssetIcon::Sparkles))
                                                    .label("Find Similar")
                                                    .small()
                                                    .ghost()
                                                    .tooltip("Find Similar")
                                                    .accessibility_label("Find Similar")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.state.update(cx, |s, cx| {
                                                                s.find_similar(
                                                                    path.to_path_buf(),
                                                                    cx,
                                                                );
                                                            });
                                                        },
                                                    )),
                                            )
                                        },
                                    ),
                            )
                            .when_some(tag_subtitle, |col, sub| {
                                col.child(
                                    div()
                                        .truncate()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(sub),
                                )
                            })
                            .child(specs_row),
                    )
                    .child(
                        v_flex()
                            .gap_1p5()
                            .children(semantic_strip)
                            .child(waveform_box)
                            .child(
                                h_flex()
                                    .w_full()
                                    .justify_between()
                                    .font_family(theme.mono_font_family.clone())
                                    .font_features(TABULAR_FIGURES.clone())
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(
                                        div()
                                            .id("audio-elapsed")
                                            .test_support()
                                            .role(Role::Label)
                                            .aria_label(elapsed_label.clone())
                                            .child(elapsed_label),
                                    )
                                    .child(
                                        div()
                                            .id("audio-duration")
                                            .test_support()
                                            .role(Role::Label)
                                            .aria_label(total_label.clone())
                                            .child(total_label),
                                    ),
                            ),
                    )
                    .children(playback_error)
                    .child(transport),
            )
            .into_any_element()
    }
}

fn render_media_heatmap_strip(
    group_id: &'static str,
    span_prefix: &'static str,
    heatmap: &SemanticHeatmap,
    accent: gpui_kit::Hsla,
    cx: &Context<AudioView>,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let aria: SharedString = format!("{} semantic segments", heatmap.spans.len()).into();
    div()
        .id(group_id)
        .test_support()
        .role(Role::Group)
        .aria_label(aria)
        .relative()
        .w_full()
        .h(px(12.))
        .rounded_sm()
        .bg(theme
            .secondary
            .opacity(if theme.is_dark() { 0.35 } else { 0.45 }))
        .overflow_hidden()
        .children(heatmap.spans.iter().enumerate().map(|(ix, span)| {
            let width_frac = (span.end_frac - span.start_frac).max(0.02);
            let is_peak = ix == heatmap.peak_index;
            let bar_h = if is_peak {
                1.0_f32
            } else {
                (0.22 + 0.78 * span.intensity).clamp(0.22, 1.0)
            };
            let opacity = (0.14 + 0.82 * span.intensity).clamp(0.14, 0.96);
            let start_ms = span.start_ms.unwrap_or(0);
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "cosine score clamped to 0..=1 maps to percentage"
            )]
            let pct = (span.score.clamp(0.0, 1.0) * 100.0).round() as u8;
            let tip: SharedString =
                format!("{} · {pct}%", format_duration_ms(start_ms, false)).into();
            div()
                .id((span_prefix, ix))
                .test_support()
                .role(Role::Button)
                .aria_label(tip.clone())
                .absolute()
                .top_0()
                .bottom_0()
                .left(gpui_kit::relative(span.start_frac))
                .w(gpui_kit::relative(width_frac))
                .flex()
                .items_end()
                .cursor_pointer()
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.seek_ms(start_ms, cx);
                }))
                .child(
                    div()
                        .w_full()
                        .h(gpui_kit::relative(bar_h))
                        .rounded_t(px(1.5))
                        .bg(accent.opacity(opacity)),
                )
        }))
}

fn paint_waveform_heatmap(
    window: &mut Window,
    heatmap: &SemanticHeatmap,
    ox: f32,
    oy: f32,
    draw_w: f32,
    h: f32,
    warning: gpui_kit::Hsla,
) {
    for (ix, span) in heatmap.spans.iter().enumerate() {
        if span.intensity <= 0.04 {
            continue;
        }
        let sx = ox + WAVEFORM_PAD_X + span.start_frac * draw_w;
        let sw = ((span.end_frac - span.start_frac) * draw_w).max(2.0);
        window.paint_quad(gpui_kit::fill(
            Bounds::new(point(px(sx), px(oy)), size(px(sw), px(h))),
            warning.opacity(0.04 + 0.14 * span.intensity),
        ));
        let ribbon_h = if ix == heatmap.peak_index { 4.0 } else { 2.5 };
        window.paint_quad(gpui_kit::fill(
            Bounds::new(point(px(sx), px(oy)), size(px(sw), px(ribbon_h))),
            warning.opacity(0.32 + 0.64 * span.intensity),
        ));
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "canvas paint helper receives palette colors and layout bounds directly"
)]
fn paint_waveform(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    peaks: &WaveformPeaks,
    progress: f32,
    loop_range: Option<(f32, f32)>,
    slice_range: Option<(f32, f32)>,
    heatmap: Option<&SemanticHeatmap>,
    primary: gpui_kit::Hsla,
    warning: gpui_kit::Hsla,
    muted: gpui_kit::Hsla,
    foreground: gpui_kit::Hsla,
) {
    let w: f32 = bounds.size.width.into();
    let h: f32 = bounds.size.height.into();
    if w <= 4.0 || h <= 4.0 {
        return;
    }
    let ox: f32 = bounds.origin.x.into();
    let oy: f32 = bounds.origin.y.into();

    let pad_x = WAVEFORM_PAD_X;
    let pad_y = 14.0_f32;
    let draw_w = (w - pad_x * 2.0).max(1.0);
    let draw_h = (h - pad_y * 2.0).max(2.0);
    let mid_y = oy + h * 0.5;
    let half_h = draw_h * 0.5;

    // Optional semantic relevance glow bands across matching segments.
    if let Some(hm) = heatmap {
        paint_waveform_heatmap(window, hm, ox, oy, draw_w, h, warning);
    }

    if let Some((ls, le)) = loop_range {
        paint_waveform_band(
            window,
            ox + pad_x,
            oy,
            draw_w,
            h,
            ls,
            le,
            primary.opacity(0.08),
            None,
        );
    }
    if let Some((ss, se)) = slice_range.filter(|&(s, e)| (e - s) >= 0.002) {
        paint_waveform_band(
            window,
            ox + pad_x,
            oy,
            draw_w,
            h,
            ss,
            se,
            primary.opacity(0.20),
            Some(primary),
        );
    }

    // Center baseline.
    window.paint_quad(gpui_kit::fill(
        Bounds::new(
            point(px(ox + pad_x), px(mid_y - 0.5)),
            size(px(draw_w), px(1.0)),
        ),
        muted.opacity(0.22),
    ));

    if peaks.buckets.is_empty() {
        return;
    }

    let playhead_x = ox + pad_x + progress.clamp(0.0, 1.0) * draw_w;
    paint_waveform_bars(
        window,
        peaks,
        ox + pad_x,
        mid_y,
        draw_w,
        half_h,
        playhead_x,
        progress,
        primary,
        muted,
    );

    window.paint_quad(gpui_kit::fill(
        Bounds::new(
            point(px(playhead_x - 1.0), px(oy + 6.0)),
            size(px(2.0), px((h - 12.0).max(2.0))),
        ),
        if progress > 0.0 {
            foreground
        } else {
            primary.opacity(0.75)
        },
    ));
}

#[expect(
    clippy::too_many_arguments,
    clippy::cast_precision_loss,
    reason = "paints peak and RMS waveform bars from precomputed buckets"
)]
fn paint_waveform_bars(
    window: &mut Window,
    peaks: &WaveformPeaks,
    x0: f32,
    mid_y: f32,
    draw_w: f32,
    half_h: f32,
    playhead_x: f32,
    progress: f32,
    primary: gpui_kit::Hsla,
    muted: gpui_kit::Hsla,
) {
    let max_peak = peaks
        .buckets
        .iter()
        .map(|(p, _)| *p)
        .fold(0.0_f32, f32::max);
    let norm = if max_peak > 0.02 && max_peak < 0.88 {
        0.88 / max_peak
    } else {
        1.0
    };
    let stride = draw_w / peaks.buckets.len() as f32;
    let bar_w = (stride * 0.65).clamp(1.5, 5.0);
    let radius = Corners::all(px((bar_w * 0.4).min(2.0)));

    for (i, &(peak, rms)) in peaks.buckets.iter().enumerate() {
        let x = x0 + i as f32 * stride;
        let played = x + bar_w * 0.5 <= playhead_x && progress > 0.0;
        let p_norm = (peak * norm).clamp(0.0, 1.0);
        let r_norm = (rms * norm).clamp(0.0, p_norm);
        let p_half = (p_norm.powf(0.85) * half_h).max(1.5);
        let r_half = (r_norm.powf(0.85) * half_h).max(1.0);
        let (peak_color, rms_color) = if played {
            (primary.opacity(0.42), primary.opacity(0.95))
        } else {
            (muted.opacity(0.32), muted.opacity(0.72))
        };
        for (half, color) in [(p_half, peak_color), (r_half, rms_color)] {
            window.paint_quad(PaintQuad {
                bounds: Bounds::new(
                    point(px(x), px(mid_y - half)),
                    size(px(bar_w), px(half * 2.0)),
                ),
                corner_radii: radius,
                background: color.into(),
                border_widths: (0.).into(),
                border_color: gpui_kit::transparent_black(),
                border_style: gpui_kit::BorderStyle::default(),
            });
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "paints an overlaid waveform range tint and optional edge handles"
)]
fn paint_waveform_band(
    window: &mut Window,
    x0: f32,
    oy: f32,
    draw_w: f32,
    h: f32,
    start_frac: f32,
    end_frac: f32,
    fill_color: gpui_kit::Hsla,
    edge_color: Option<gpui_kit::Hsla>,
) {
    let sx = x0 + start_frac * draw_w;
    let sw = ((end_frac - start_frac) * draw_w).max(2.0);
    window.paint_quad(gpui_kit::fill(
        Bounds::new(point(px(sx), px(oy)), size(px(sw), px(h))),
        fill_color,
    ));
    if let Some(edge) = edge_color {
        window.paint_quad(gpui_kit::fill(
            Bounds::new(point(px(sx), px(oy)), size(px(2.0), px(h))),
            edge,
        ));
        window.paint_quad(gpui_kit::fill(
            Bounds::new(point(px(sx + sw - 2.0), px(oy)), size(px(2.0), px(h))),
            edge,
        ));
    }
}

/// Extracts and resamples a normalized audio selection into 16 kHz mono 16-bit PCM.
#[expect(
    clippy::cast_possible_truncation,
    reason = "16-bit quantization of clamped samples"
)]
fn extract_audio_slice_16k_i16(
    path: Option<&Path>,
    decoded: &DecodedAudio,
    start_frac: f32,
    end_frac: f32,
    start_ms: u64,
    end_ms: u64,
) -> anyhow::Result<Vec<i16>> {
    let (sr, mono) = if decoded.streamed {
        let Some(path) = path else {
            return Ok(Vec::new());
        };
        crate::audio::decode::decode_mono_slice(path, start_ms, end_ms)?
    } else {
        let mono = mix_slice_to_mono(decoded, start_frac, end_frac);
        (decoded.metadata.sample_rate, mono)
    };
    if mono.is_empty() || sr == 0 {
        return Ok(Vec::new());
    }
    let resampled = crate::audio::resample::resample_mono_to_16k(&mono, sr)?;
    let cap = resampled
        .len()
        .min(crate::audio::resample::ONE_SHOT_MAX_SAMPLES);
    Ok(resampled[..cap]
        .iter()
        .map(|&v| (v.clamp(-1.0, 1.0) * 32767.0).round() as i16)
        .collect())
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "audio slice frame indexing"
)]
fn mix_slice_to_mono(decoded: &DecodedAudio, start_frac: f32, end_frac: f32) -> Vec<f32> {
    let ch = usize::from(decoded.metadata.channels.max(1));
    let total_frames = decoded.samples.len() / ch;
    let start = (start_frac.clamp(0.0, 1.0) * total_frames as f32).floor() as usize;
    let end = (end_frac.clamp(0.0, 1.0) * total_frames as f32).ceil() as usize;
    let used = one_shot_frames(decoded.metadata.sample_rate);
    let inv_ch = 1.0 / (ch as f32);
    decoded
        .samples
        .chunks_exact(ch)
        .take(end)
        .skip(start)
        .take(used)
        .map(|frame| frame.iter().sum::<f32>() * inv_ch)
        .collect()
}

#[cfg(test)]
mod slice_tests {
    use super::*;
    use crate::audio::decode::{
        decode_audio, decode_for_playback, decode_mono_slice, write_test_wav,
    };

    #[test]
    fn no_more_of_a_slice_is_read_than_is_searched_for() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.wav");
        write_test_wav(&path, 1_000, 1, &vec![900; 40_000], None, None).unwrap();
        let (_, streamed) = decode_mono_slice(&path, 0, 40_000).unwrap();
        assert_eq!(streamed.len(), 30_000);
        let decoded = decode_audio(&path, 32).unwrap();
        assert_eq!(mix_slice_to_mono(&decoded, 0.0, 1.0).len(), 30_000);
        assert_eq!(mix_slice_to_mono(&decoded, 0.5, 0.75).len(), 10_000);
        assert_eq!(mix_slice_to_mono(&decoded, 0.5, 0.5).len(), 0);
    }

    #[test]
    fn slice_selection_clamps_to_thirty_seconds_matching_search_window() {
        let ten_min = 600_000;
        let (s, e) = clamp_slice_range(0.1, 0.9, ten_min);
        let (start_ms, end_ms) = slice_bounds_ms(s, e, ten_min);
        assert_eq!(start_ms, 60_000);
        assert_eq!(end_ms, 90_000);

        let (bs, be) = clamp_slice_range(0.5, 0.0, ten_min);
        let (b_start, b_end) = slice_bounds_ms(bs, be, ten_min);
        assert_eq!(b_start, 270_000);
        assert_eq!(b_end, 300_000);

        let (short_s, short_e) = clamp_slice_range(0.0, 1.0, 12_000);
        assert_eq!(slice_bounds_ms(short_s, short_e, 12_000), (0, 12_000));
    }

    #[test]
    fn extract_audio_slice_resamples_selected_window_to_16k_mono() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stereo.wav");
        let pcm: Vec<i16> = (0..48_000 * 2)
            .map(|i| if i % 4 < 2 { 10_000 } else { -10_000 })
            .collect();
        write_test_wav(&path, 48_000, 2, &pcm, None, None).unwrap();
        let decoded = decode_audio(&path, 32).unwrap();
        let sliced =
            extract_audio_slice_16k_i16(Some(&path), &decoded, 0.25, 0.75, 250, 750).unwrap();
        assert!(
            sliced.len() > 7_000 && sliced.len() < 9_000,
            "got {}",
            sliced.len()
        );

        let streamed =
            decode_for_playback(&path, 32, 4_000, &std::sync::atomic::AtomicBool::new(false))
                .unwrap();
        assert!(streamed.streamed);
        let streamed_slice =
            extract_audio_slice_16k_i16(Some(&path), &streamed, 0.25, 0.75, 250, 750).unwrap();
        assert!(
            streamed_slice.len() > 7_000 && streamed_slice.len() < 9_000,
            "got {}",
            streamed_slice.len()
        );
    }
}
