//! The Stage Video Preview Player (`ENG-17`): cinema-framed preview surface
//! with interactive scrubbable timeline, Space play/pause, synchronized audio
//! track playback via [`AudioEngine`] (or silent wall-clock frame playback),
//! mute/volume controls, and technical metadata pills.

use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use explorer::format_size;
use gpui_kit::assets::IconName as AssetIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    App, Bounds, Context, Corners, Entity, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, ObjectFit, PaintQuad, ParentElement as _, Pixels, Render, RenderImage, Role,
    SharedString, StatefulInteractiveElement as _, Styled as _, StyledImage as _, Subscription,
    Task, TestSupportExt as _, Window, canvas, div, img, point, prelude::*, px, size,
};

use crate::audio::{AudioEngine, DecodedAudio, format_duration_ms};
use crate::search::SemanticHeatmap;
use crate::state::AppState;
use crate::theme::TABULAR_FIGURES;
use crate::video::{FrameLookup, VideoPlayback, VideoStream};

/// Horizontal padding inside the timeline canvas so clicks map pixel-for-pixel
/// to the painted track and playhead.
const TIMELINE_PAD_X: f32 = 10.0;

/// Playhead redraw interval while playing (~60 fps; idle = 0 wakeups).
const PLAYHEAD_TICK: Duration = Duration::from_millis(16);

const SEEK_POLL_TICK: Duration = Duration::from_millis(16);

/// Video playback telemetry exposed through [`super::StageProbe`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct VideoProbe {
    pub(super) playing: bool,
    pub(super) looping: bool,
    pub(super) position_ms: u64,
    pub(super) duration_ms: u64,
    pub(super) frames: usize,
}

struct DisplayedFrame {
    timestamp_ms: u64,
    generation: u64,
    image: Arc<RenderImage>,
}

/// Stage entity that renders the active streaming video player.
pub(crate) struct VideoView {
    state: Entity<AppState>,
    engine: AudioEngine,
    quick_view: bool,
    path: Option<Arc<Path>>,
    name: SharedString,
    file_size: u64,
    playback: Option<VideoPlayback>,
    current_frame: Option<DisplayedFrame>,
    heatmap: Option<SemanticHeatmap>,
    /// Current playhead position in milliseconds (for silent videos, or
    /// mirrored from `AudioEngine` when an audio track is loaded).
    position_ms: u64,
    /// Anchor `(wall_time, start_position_ms)` while playing a silent video
    /// (active whenever `playback.audio` is `None` or finished early).
    silent_anchor: Option<(Instant, u64)>,
    stream_error: Option<SharedString>,
    looping: bool,
    timeline_bounds: Rc<Cell<Bounds<Pixels>>>,
    scrubbing: bool,
    volume: Entity<SliderState>,
    _volume_sub: Subscription,
    playhead_task: Option<Task<()>>,
    seek_task: Option<Task<()>>,
}

impl VideoView {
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
        cx.on_release(|this, cx| {
            if let Some(path) = &this.path {
                this.engine.unload(path);
            }
            this.release_frames(cx);
        })
        .detach();
        Self {
            state,
            engine,
            quick_view,
            path: None,
            name: SharedString::default(),
            file_size: 0,
            playback: None,
            current_frame: None,
            heatmap: None,
            position_ms: 0,
            silent_anchor: None,
            stream_error: None,
            looping: false,
            timeline_bounds: Rc::new(Cell::new(Bounds::default())),
            scrubbing: false,
            volume,
            _volume_sub: volume_sub,
            playhead_task: None,
            seek_task: None,
        }
    }

    /// Loads a streaming [`VideoPlayback`] into the Stage player, positioning the
    /// playhead directly at `start_ms` (e.g. from a timestamped search hit).
    pub(crate) fn show(
        &mut self,
        path: Arc<Path>,
        name: SharedString,
        file_size: u64,
        playback: VideoPlayback,
        seek: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        let reloads = self.path.as_ref() == Some(&path) && seek.is_none();
        let resumes = reloads && self.is_playing();
        let start_ms = if reloads {
            self.current_position_ms()
        } else {
            seek.unwrap_or(0)
        };
        if let Some(prev) = &self.path {
            self.engine.unload(prev);
        }
        self.release_frames(cx);
        let duration_ms = effective_duration_ms(&playback);
        let clamped_ms = if has_known_duration(&playback) {
            start_ms.min(duration_ms)
        } else {
            start_ms
        };
        if let Some(audio) = &playback.audio
            && sounds_at(audio, audio.playable_ms(), clamped_ms)
        {
            self.engine
                .load_one_shot(Arc::clone(&path), audio, clamped_ms, false);
        }
        if clamped_ms > 0 {
            let _sought = playback.stream.seek(clamped_ms, None);
        }
        if self.path.as_deref() != Some(path.as_ref()) {
            self.heatmap = None;
        }
        self.path = Some(path);
        self.name = name;
        self.file_size = file_size;
        self.playback = Some(playback);
        self.position_ms = clamped_ms;
        self.silent_anchor = None;
        self.stream_error = None;
        self.scrubbing = false;
        self.playhead_task = None;
        self.seek_task = None;
        let pending = self.sync_frame(clamped_ms, None, cx);
        if resumes && self.stream_error.is_none() {
            self.toggle_play(cx);
        } else {
            self.wait_if_seeking(pending, clamped_ms, cx);
        }
        cx.notify();
    }

    /// Clears the video player, stopping playback and releasing decoded frame
    /// GPU textures.
    pub(crate) fn clear(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = &self.path {
            self.engine.unload(path);
        }
        self.release_frames(cx);
        self.path = None;
        self.heatmap = None;
        self.position_ms = 0;
        self.silent_anchor = None;
        self.stream_error = None;
        self.scrubbing = false;
        self.playhead_task = None;
        self.seek_task = None;
        cx.notify();
    }

    pub(crate) fn release_handles(&mut self, cx: &mut Context<Self>) -> Option<Arc<VideoStream>> {
        let stream = self.playback.take().map(|playback| {
            playback.stream.close();
            playback.stream
        });
        self.clear(cx);
        stream
    }

    pub(crate) fn set_heatmap(&mut self, heatmap: Option<SemanticHeatmap>, cx: &mut Context<Self>) {
        if self.heatmap != heatmap {
            self.heatmap = heatmap;
            cx.notify();
        }
    }

    pub(crate) fn active_playback_ms(&self) -> Option<(Arc<Path>, u64)> {
        let path = self.path.as_ref()?;
        Some((Arc::clone(path), self.current_position_ms()))
    }

    fn release_frames(&mut self, cx: &mut App) {
        if let Some(old) = self.current_frame.take() {
            cx.drop_image(old.image, None);
        }
        self.playback = None;
    }

    fn playback_error(&self) -> Option<SharedString> {
        let of_the_sound = || {
            let sound = self.engine.snapshot();
            let ours = sound.path == self.path;
            sound.error.filter(|_| ours).map(SharedString::from)
        };
        self.stream_error.clone().or_else(of_the_sound)
    }

    fn fail_stream(&mut self, msg: String) {
        self.position_ms = self.current_position_ms();
        if let Some(path) = &self.path
            && self.engine.is_playing_path(path)
        {
            self.engine.pause();
        }
        self.silent_anchor = None;
        self.playhead_task = None;
        self.seek_task = None;
        self.stream_error = Some(msg.into());
    }

    fn sync_frame(
        &mut self,
        position_ms: u64,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(playback) = self.playback.as_ref() else {
            return false;
        };
        let (cur_ts, cur_gen) = self
            .current_frame
            .as_ref()
            .map_or((None, u64::MAX), |f| (Some(f.timestamp_ms), f.generation));
        match playback.stream.frame_for(position_ms, cur_ts, cur_gen) {
            FrameLookup::Ready { frame, generation } => {
                let next = DisplayedFrame {
                    timestamp_ms: frame.timestamp_ms,
                    generation,
                    image: frame.into_render_image(),
                };
                if let Some(old) = self.current_frame.replace(next) {
                    cx.drop_image(old.image, window);
                }
                false
            }
            FrameLookup::Pending => true,
            FrameLookup::Failed(msg) => {
                self.fail_stream(msg);
                false
            }
            FrameLookup::Unchanged => false,
        }
    }

    fn wait_if_seeking(&mut self, pending: bool, position_ms: u64, cx: &mut Context<Self>) {
        if pending
            || self
                .playback
                .as_ref()
                .is_some_and(|p| p.stream.awaiting_frame(position_ms))
        {
            self.start_seek_waiter(cx);
        } else {
            self.seek_task = None;
        }
    }

    fn start_seek_waiter(&mut self, cx: &mut Context<Self>) {
        self.seek_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(SEEK_POLL_TICK).await;
                let keep_waiting = this.update(cx, |view, cx| {
                    let pos = view.current_position_ms();
                    let pending = view.sync_frame(pos, None, cx);
                    let still_waiting = pending
                        || view
                            .playback
                            .as_ref()
                            .is_some_and(|p| p.stream.awaiting_frame(pos));
                    if !still_waiting {
                        view.seek_task = None;
                    }
                    cx.notify();
                    still_waiting && !view.is_playing()
                });
                if !matches!(keep_waiting, Ok(true)) {
                    break;
                }
            }
        }));
    }

    /// Toggles playback (Space shortcut and Play button).
    pub(crate) fn toggle_play(&mut self, cx: &mut Context<Self>) {
        let Some(playback) = self.playback.as_ref() else {
            return;
        };
        let duration_ms = effective_duration_ms(playback);
        if self.is_playing() {
            let pos = self.current_position_ms();
            self.position_ms = pos;
            if let Some(path) = &self.path
                && self.engine.is_playing_path(path)
            {
                self.engine.pause();
            }
            self.silent_anchor = None;
            self.playhead_task = None;
            let pending = self.sync_frame(pos, None, cx);
            self.wait_if_seeking(pending, pos, cx);
            cx.notify();
            return;
        }
        let had_error = self.stream_error.take().is_some();
        let restarted =
            has_known_duration(playback) && duration_ms > 0 && self.position_ms >= duration_ms;
        let start = if restarted { 0 } else { self.position_ms };
        self.position_ms = start;
        if restarted || had_error {
            let cur_ts = self.current_frame.as_ref().map(|f| f.timestamp_ms);
            let _sought = playback.stream.seek(start, cur_ts);
        }
        let audio = playback.audio.clone();
        self.seek_task = None;
        let _pending = self.sync_frame(start, None, cx);
        if self.stream_error.is_some() {
            cx.notify();
            return;
        }
        if let Some(audio) = audio
            && sounds_at(&audio, self.soundtrack_ms(&audio), start)
            && let Some(path) = self.path.as_ref()
        {
            self.engine
                .load_one_shot(Arc::clone(path), &audio, start, true);
        }
        self.start_ticker(start, cx);
        cx.notify();
    }

    pub(crate) fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = &self.path
            && self.engine.snapshot().path.as_deref() == Some(path.as_ref())
        {
            self.engine.stop();
        }
        self.position_ms = 0;
        self.silent_anchor = None;
        self.stream_error = None;
        self.playhead_task = None;
        self.seek_task = None;
        if let Some(playback) = self.playback.as_ref() {
            let cur_ts = self.current_frame.as_ref().map(|f| f.timestamp_ms);
            let _sought = playback.stream.seek(0, cur_ts);
        }
        let pending = self.sync_frame(0, None, cx);
        self.wait_if_seeking(pending, 0, cx);
        cx.notify();
    }

    pub(crate) fn toggle_loop(&mut self, cx: &mut Context<Self>) {
        self.looping = !self.looping;
        cx.notify();
    }

    pub(crate) fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        if self.playback.as_ref().is_some_and(|p| p.audio.is_some()) {
            let _ = self.engine.toggle_mute();
            cx.notify();
        }
    }

    /// Seeks the video player directly to `ms` (updating both the streaming
    /// frame decoder and any synchronized audio track).
    pub(crate) fn seek_ms(&mut self, ms: u64, cx: &mut Context<Self>) {
        let Some(playback) = self.playback.as_ref() else {
            return;
        };
        let duration_ms = effective_duration_ms(playback);
        let clamped = ms.min(duration_ms);
        let was_playing = self.is_playing();
        self.stream_error = None;
        let cur_ts = self.current_frame.as_ref().map(|f| f.timestamp_ms);
        let _sought = playback.stream.seek(clamped, cur_ts);
        let audio = playback.audio.clone();
        self.position_ms = clamped;
        if let Some(audio) = audio
            && let Some(path) = self.path.as_ref()
        {
            if sounds_at(&audio, self.soundtrack_ms(&audio), clamped) {
                if self.engine.snapshot().path.as_deref() == Some(path.as_ref()) {
                    self.engine.seek_ms(clamped);
                    if was_playing && !self.engine.is_playing() {
                        self.engine.play();
                    }
                } else {
                    self.engine
                        .load_one_shot(Arc::clone(path), &audio, clamped, was_playing);
                }
            } else if self.engine.is_playing_path(path) {
                self.engine.pause();
            }
            if was_playing {
                self.start_ticker(clamped, cx);
            }
        } else if self.silent_anchor.is_some() {
            self.silent_anchor = Some((self.engine.now(), clamped));
        }
        let pending = self.sync_frame(clamped, None, cx);
        if was_playing {
            self.seek_task = None;
        } else {
            self.wait_if_seeking(pending, clamped, cx);
        }
        cx.notify();
    }

    pub(super) fn probe(&self) -> VideoProbe {
        let Some(playback) = self.playback.as_ref() else {
            return VideoProbe::default();
        };
        VideoProbe {
            playing: self.is_playing(),
            looping: self.looping,
            position_ms: self.current_position_ms(),
            duration_ms: effective_duration_ms(playback),
            frames: playback.stream.available_frames(),
        }
    }

    fn is_playing(&self) -> bool {
        self.silent_anchor.is_some()
            || self
                .path
                .as_deref()
                .is_some_and(|p| self.engine.is_playing_path(p))
    }

    fn soundtrack_ms(&self, audio: &DecodedAudio) -> u64 {
        let now = self.engine.snapshot();
        if now.path == self.path {
            now.duration_ms
        } else {
            audio.playable_ms()
        }
    }

    fn current_position_ms(&self) -> u64 {
        let Some(playback) = self.playback.as_ref() else {
            return 0;
        };
        let duration_ms = effective_duration_ms(playback);
        if playback.audio.is_some()
            && let Some(path) = self.path.as_deref()
        {
            let snap = self.engine.snapshot();
            if snap.playing && snap.path.as_deref() == Some(path) {
                return snap.position_ms.min(duration_ms.max(snap.duration_ms));
            }
        }
        if let Some((started, base)) = self.silent_anchor {
            let elapsed = self.engine.now().saturating_duration_since(started);
            let elapsed = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
            let next = base.saturating_add(elapsed);
            if has_known_duration(playback) {
                return next.min(duration_ms);
            }
            return next.min(playback.stream.max_seen_ms());
        }
        if has_known_duration(playback) {
            self.position_ms.min(duration_ms)
        } else {
            self.position_ms
        }
    }

    fn start_ticker(&mut self, from_ms: u64, cx: &mut Context<Self>) {
        let path = self.path.as_deref();
        if path.is_some_and(|path| self.engine.is_playing_path(path)) {
            self.silent_anchor = None;
            self.start_audio_ticker(cx);
        } else {
            self.silent_anchor = Some((self.engine.now(), from_ms));
            self.start_silent_ticker(cx);
        }
    }

    fn start_audio_ticker(&mut self, cx: &mut Context<Self>) {
        let engine = self.engine.clone();
        self.playhead_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(PLAYHEAD_TICK).await;
                let snap = engine.snapshot();
                let playing = snap.playing;
                let pos = snap.position_ms;
                let audio_dur = snap.duration_ms;
                let snap_path = snap.path;
                let keep_going = this.update(cx, |view, cx| {
                    let same_track = snap_path.as_deref() == view.path.as_deref();
                    if same_track {
                        view.position_ms = view.position_ms.max(pos);
                    }
                    let duration_ms = view.playback.as_ref().map_or(0, effective_duration_ms);
                    let pending = view.sync_frame(view.position_ms, None, cx);
                    if view.stream_error.is_some() {
                        cx.notify();
                        return false;
                    }
                    if !playing {
                        let continue_silently =
                            same_track && pos >= audio_dur && view.position_ms < duration_ms;
                        if continue_silently {
                            view.silent_anchor = Some((engine.now(), view.position_ms));
                            view.start_silent_ticker(cx);
                        } else if view.looping
                            && same_track
                            && duration_ms > 0
                            && pos >= audio_dur
                            && view.position_ms >= duration_ms
                        {
                            view.playhead_task = None;
                            view.position_ms = duration_ms;
                            view.toggle_play(cx);
                        } else {
                            view.playhead_task = None;
                            let pos = view.position_ms;
                            view.wait_if_seeking(pending, pos, cx);
                        }
                    }
                    cx.notify();
                    playing
                });
                if !matches!(keep_going, Ok(true)) {
                    break;
                }
            }
        }));
    }

    fn start_silent_ticker(&mut self, cx: &mut Context<Self>) {
        self.playhead_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(PLAYHEAD_TICK).await;
                let keep_going = this.update(cx, |view, cx| {
                    let Some(playback) = view.playback.as_ref() else {
                        view.silent_anchor = None;
                        view.playhead_task = None;
                        return false;
                    };
                    let known_duration = has_known_duration(playback);
                    let duration_ms = effective_duration_ms(playback);
                    let seen_ms = playback.stream.max_seen_ms();
                    let pos = view.current_position_ms();
                    view.position_ms = pos;
                    let pending = view.sync_frame(pos, None, cx);
                    if view.stream_error.is_some() {
                        cx.notify();
                        return false;
                    }
                    if !known_duration {
                        if pos >= seen_ms {
                            view.silent_anchor = Some((view.engine.now(), seen_ms));
                        }
                        cx.notify();
                        return true;
                    }
                    if duration_ms == 0 || pos >= duration_ms {
                        view.silent_anchor = None;
                        view.playhead_task = None;
                        if view.looping && duration_ms > 0 {
                            view.toggle_play(cx);
                        } else {
                            view.wait_if_seeking(pending, pos, cx);
                            cx.notify();
                        }
                        return false;
                    }
                    cx.notify();
                    true
                });
                if !matches!(keep_going, Ok(true)) {
                    break;
                }
            }
        }));
    }

    fn seek_at_x(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let Some(playback) = self.playback.as_ref() else {
            return;
        };
        let duration_ms = effective_duration_ms(playback);
        let bounds = self.timeline_bounds.get();
        let width: f32 = bounds.size.width.into();
        let draw_w = (width - TIMELINE_PAD_X * 2.0).max(1.0);
        if width <= 1.0 {
            return;
        }
        let origin: f32 = bounds.origin.x.into();
        let pos: f32 = x.into();
        let fraction = ((pos - (origin + TIMELINE_PAD_X)) / draw_w).clamp(0.0, 1.0);
        #[expect(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped 0..=1 fraction maps cleanly onto duration_ms"
        )]
        let target_ms = (fraction * duration_ms as f32).round() as u64;
        self.seek_ms(target_ms, cx);
    }
}

/// A soundtrack may exist in the container but use an unsupported codec.
/// Only decoded soundtracks have working volume controls.
fn soundtrack_spec(playback: &VideoPlayback) -> Option<String> {
    match &playback.audio {
        Some(_) => None,
        None if !playback.metadata.has_audio => Some("Silent".into()),
        None => Some("Audio unavailable".into()),
    }
}

const fn sounds_at(audio: &DecodedAudio, length_ms: u64, ms: u64) -> bool {
    ms < length_ms || (length_ms == 0 && audio.streamed)
}

fn has_known_duration(playback: &VideoPlayback) -> bool {
    playback.metadata.duration_ms > 0
        || playback
            .audio
            .as_ref()
            .is_some_and(|a| a.metadata.duration_ms > 0)
        || playback.stream.has_ended()
}

fn effective_duration_ms(playback: &VideoPlayback) -> u64 {
    playback
        .metadata
        .duration_ms
        .max(
            playback
                .audio
                .as_ref()
                .map_or(0, |a| a.metadata.duration_ms),
        )
        .max(playback.stream.max_seen_ms())
}

impl Render for VideoView {
    #[expect(
        clippy::too_many_lines,
        reason = "structured single-screen cinema video player layout: header, frame surface, timeline, transport"
    )]
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let position_ms = self.current_position_ms();
        let _pending = self.sync_frame(position_ms, Some(window), cx);
        let theme = cx.theme();
        let Some(playback) = self.playback.as_ref() else {
            return div().size_full().into_any_element();
        };
        let meta = &playback.metadata;
        let duration_ms = effective_duration_ms(playback);
        let playing = self.is_playing();
        #[expect(clippy::cast_precision_loss, reason = "normalized timeline progress")]
        let progress = if duration_ms > 0 {
            (position_ms as f32 / duration_ms as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let active_frame = self.current_frame.as_ref().map(|f| Arc::clone(&f.image));

        let precise = duration_ms < 60_000;
        let elapsed_label: SharedString = format_duration_ms(position_ms, precise).into();
        let total_label: SharedString = format_duration_ms(duration_ms, precise).into();

        let mut specs: Vec<SharedString> = Vec::new();
        let res = meta.resolution_label();
        if !res.is_empty() {
            specs.push(res.into());
        }
        if let Some(fps) = meta.fps_label() {
            specs.push(fps.into());
        }
        if !meta.codec.is_empty() {
            specs.push(meta.codec.clone().into());
        }
        if duration_ms > 0 {
            specs.push(format_duration_ms(duration_ms, precise).into());
        }
        let audio_status = soundtrack_spec(playback);
        let full_audio = audio_status.is_none();
        if let Some(spec) = audio_status {
            specs.push(spec.into());
        }
        if self.file_size > 0 {
            specs.push(format_size(self.file_size).into());
        }

        let bounds_cell = Rc::clone(&self.timeline_bounds);
        let primary = theme.primary;
        let warning = theme.warning;
        let muted = theme.muted_foreground;
        let fg = theme.foreground;
        let heatmap_for_paint = self.heatmap.clone();

        let timeline_canvas = canvas(
            move |bounds, _, _| {
                bounds_cell.set(bounds);
                bounds
            },
            move |bounds, _, window, _| {
                paint_timeline(
                    window,
                    bounds,
                    progress,
                    heatmap_for_paint.as_ref(),
                    primary,
                    warning,
                    muted,
                    fg,
                );
            },
        )
        .size_full();

        let semantic_strip = self.heatmap.as_ref().map(|hm| {
            super::render::render_semantic_heatmap_strip(
                "video-semantic-heatmap",
                "video-heatmap-span",
                hm,
                TIMELINE_PAD_X,
                warning,
                cx,
                Self::seek_ms,
            )
        });

        let timeline_box = div()
            .id("video-timeline")
            .test_support()
            .role(Role::Slider)
            .aria_label(format!("Timeline {}", self.name))
            .aria_value(elapsed_label.clone())
            .relative()
            .w_full()
            .h(px(28.))
            .rounded(theme.radius)
            .bg(theme
                .secondary
                .opacity(if theme.is_dark() { 0.45 } else { 0.55 }))
            .border_1()
            .border_color(theme.border.opacity(0.6))
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                    this.scrubbing = true;
                    this.seek_at_x(ev.position.x, cx);
                }),
            )
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                if !this.scrubbing {
                    return;
                }
                if ev.pressed_button == Some(MouseButton::Left) {
                    this.seek_at_x(ev.position.x, cx);
                } else {
                    this.scrubbing = false;
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| {
                    this.scrubbing = false;
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _| {
                    this.scrubbing = false;
                }),
            )
            .child(timeline_canvas);

        let play_icon = if playing {
            AssetIcon::Pause
        } else {
            AssetIcon::Play
        };
        let play_tip = match (playing, self.quick_view) {
            (true, true) => "Pause",
            (false, true) => "Play",
            (true, false) => "Pause (Space)",
            (false, false) => "Play (Space)",
        };
        let play_btn = Button::new("video-play-toggle")
            .icon(Icon::new(play_icon))
            .primary()
            .tooltip(play_tip)
            .accessibility_label(if playing { "Pause" } else { "Play" })
            .on_click(cx.listener(|this, _, _, cx| this.toggle_play(cx)));

        let stop_btn = Button::new("video-stop")
            .icon(Icon::new(AssetIcon::Square))
            .ghost()
            .compact()
            .tooltip("Stop")
            .accessibility_label("Stop")
            .on_click(cx.listener(|this, _, _, cx| this.stop(cx)));

        let loop_btn = {
            let btn = Button::new("video-loop-toggle")
                .icon(Icon::new(AssetIcon::Repeat))
                .compact()
                .tooltip("Loop (L)")
                .accessibility_label("Loop")
                .on_click(cx.listener(|this, _, _, cx| this.toggle_loop(cx)));
            if self.looping {
                btn.primary()
            } else {
                btn.ghost()
            }
        };

        let has_audio = playback.audio.is_some();
        let snap = self.engine.snapshot();
        let audio_controls = has_audio.then(|| {
            let mute_icon = if snap.muted || snap.volume <= 0.001 {
                AssetIcon::VolumeX
            } else {
                AssetIcon::Volume2
            };
            let mute_btn = Button::new("video-mute-toggle")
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
            h_flex()
                .items_center()
                .gap_2()
                .child(mute_btn)
                .child(div().w(px(96.)).child(Slider::new(&self.volume)))
        });

        let specs_row = h_flex()
            .id("video-specs")
            .test_support()
            .role(Role::Group)
            .aria_label(
                specs
                    .iter()
                    .map(SharedString::as_ref)
                    .collect::<Vec<_>>()
                    .join(" · "),
            )
            .flex_wrap()
            .items_center()
            .gap_1p5()
            .children(specs.into_iter().map(|spec| {
                div()
                    .px_2()
                    .py_0p5()
                    .rounded_full()
                    .bg(theme.secondary.opacity(0.75))
                    .text_xs()
                    .font_features(TABULAR_FIGURES.clone())
                    .text_color(theme.muted_foreground)
                    .child(spec)
            }))
            .when(full_audio, |row| {
                row.child(
                    div()
                        .px_2()
                        .py_0p5()
                        .rounded_full()
                        .bg(theme.primary.opacity(0.14))
                        .text_xs()
                        .text_color(theme.primary)
                        .child("Audio"),
                )
            });

        let playback_error = self.playback_error().map(|label| {
            h_flex()
                .id("video-playback-error")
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

        let cinema_frame = div()
            .id("video-frame")
            .test_support()
            .role(Role::Image)
            .aria_label(self.name.clone())
            .flex_1()
            .min_h(px(220.))
            .w_full()
            .rounded(theme.radius_lg)
            .bg(crate::theme::video_backdrop())
            .border_1()
            .border_color(theme.border.opacity(0.6))
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center()
            .when_some(active_frame, |box_el, frame| {
                box_el.child(img(frame).size_full().object_fit(ObjectFit::Contain))
            });

        v_flex()
            .id("stage-video")
            .test_support()
            .role(Role::Group)
            .aria_label(self.name.clone())
            .size_full()
            .items_center()
            .justify_center()
            .px_6()
            .py_5()
            .child(
                v_flex()
                    .size_full()
                    .max_w(px(920.))
                    .gap_3()
                    .child(
                        v_flex()
                            .flex_shrink_0()
                            .gap_1p5()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Icon::new(AssetIcon::Film)
                                            .size_5()
                                            .text_color(theme.primary),
                                    )
                                    .child(
                                        div()
                                            .id("video-title")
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
                                        (!self.quick_view)
                                            .then(|| self.path.as_ref().filter(|p| p.is_absolute()))
                                            .flatten()
                                            .cloned(),
                                        |row, path| {
                                            row.child(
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
                            .child(specs_row),
                    )
                    .child(cinema_frame)
                    .child(
                        v_flex()
                            .flex_shrink_0()
                            .gap_1p5()
                            .children(semantic_strip)
                            .child(timeline_box)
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
                                            .id("video-elapsed")
                                            .test_support()
                                            .role(Role::Label)
                                            .aria_label(elapsed_label.clone())
                                            .child(elapsed_label),
                                    )
                                    .child(
                                        div()
                                            .id("video-duration")
                                            .test_support()
                                            .role(Role::Label)
                                            .aria_label(total_label.clone())
                                            .child(total_label),
                                    ),
                            ),
                    )
                    .children(playback_error)
                    .child(
                        h_flex()
                            .flex_shrink_0()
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
                                    .child(loop_btn),
                            )
                            .children(audio_controls),
                    ),
            )
            .into_any_element()
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "canvas paint helper receives palette colors, heatmap, and layout bounds directly"
)]
fn paint_timeline(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    progress: f32,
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
    let draw_w = (w - TIMELINE_PAD_X * 2.0).max(1.0);
    let track_h = 4.0_f32;
    let track_y = oy + (h - track_h) * 0.5;
    let track_x = ox + TIMELINE_PAD_X;

    // Optional semantic relevance glow bands along the timeline rail.
    if let Some(hm) = heatmap {
        for (ix, span) in hm.spans.iter().enumerate() {
            if span.intensity <= 0.04 {
                continue;
            }
            let sx = track_x + span.start_frac * draw_w;
            let sw = ((span.end_frac - span.start_frac) * draw_w).max(2.0);
            let bar_h = if ix == hm.peak_index {
                10.0
            } else {
                3.0 + 6.0 * span.intensity
            };
            window.paint_quad(PaintQuad {
                bounds: Bounds::new(
                    point(px(sx), px(track_y - bar_h + track_h * 0.5)),
                    size(px(sw), px(bar_h)),
                ),
                corner_radii: Corners::all(px(1.5)),
                background: warning.opacity(0.24 + 0.68 * span.intensity).into(),
                border_widths: (0.).into(),
                border_color: gpui_kit::transparent_black(),
                border_style: gpui_kit::BorderStyle::default(),
            });
        }
    }

    window.paint_quad(PaintQuad {
        bounds: Bounds::new(
            point(px(track_x), px(track_y)),
            size(px(draw_w), px(track_h)),
        ),
        corner_radii: Corners::all(px(2.0)),
        background: muted.opacity(0.28).into(),
        border_widths: (0.).into(),
        border_color: gpui_kit::transparent_black(),
        border_style: gpui_kit::BorderStyle::default(),
    });

    let fill_w = (progress.clamp(0.0, 1.0) * draw_w).max(0.0);
    if fill_w > 0.5 {
        window.paint_quad(PaintQuad {
            bounds: Bounds::new(
                point(px(track_x), px(track_y)),
                size(px(fill_w), px(track_h)),
            ),
            corner_radii: Corners::all(px(2.0)),
            background: primary.into(),
            border_widths: (0.).into(),
            border_color: gpui_kit::transparent_black(),
            border_style: gpui_kit::BorderStyle::default(),
        });
    }

    let head_x = track_x + fill_w;
    window.paint_quad(PaintQuad {
        bounds: Bounds::new(
            point(px(head_x - 3.0), px(oy + (h - 14.0) * 0.5)),
            size(px(6.0), px(14.0)),
        ),
        corner_radii: Corners::all(px(3.0)),
        background: if progress > 0.0 { foreground } else { primary }.into(),
        border_widths: (0.).into(),
        border_color: gpui_kit::transparent_black(),
        border_style: gpui_kit::BorderStyle::default(),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soundtrack_availability_keeps_the_video_timeline_intact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("track.mkv");
        let frames = [
            (0, image::RgbImage::new(16, 16)),
            (2000, image::RgbImage::new(16, 16)),
        ];
        crate::video::decode::write_test_mkv(&path, &frames, Some(&[0; 1600])).unwrap();
        let mut playback = crate::video::open_video_playback(&path, &false.into()).unwrap();
        assert_eq!(soundtrack_spec(&playback), None);
        let track = playback.audio.as_mut().unwrap();
        track.metadata.duration_ms = 4000;
        assert_eq!(effective_duration_ms(&playback), 4000);
        playback.audio = None;
        assert_eq!(
            soundtrack_spec(&playback).as_deref(),
            Some("Audio unavailable")
        );
        playback.metadata.has_audio = false;
        assert_eq!(soundtrack_spec(&playback).as_deref(), Some("Silent"));
        assert_eq!(effective_duration_ms(&playback), 4000);
        playback.stream.close_and_join();
    }

    fn soundtrack(cx: &mut gpui_kit::TestAppContext, engine: AudioEngine) -> Entity<VideoView> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mkv");
        let frames = [
            (0, image::RgbImage::new(32, 32)),
            (900, image::RgbImage::new(32, 32)),
        ];
        crate::video::decode::write_test_mkv(&path, &frames, Some(&vec![0; 16_000])).unwrap();
        let playback = crate::video::open_video_playback(&path, &false.into()).unwrap();
        cx.update(|cx| {
            let state = cx.new(|cx| AppState::new(crate::Launch::Empty, cx));
            let volume = cx.new(|_| SliderState::new());
            cx.new(|cx| {
                let mut view = VideoView::new(state, engine, volume, false, cx);
                view.show(path.into(), "clip.mkv".into(), 0, playback, None, cx);
                view.toggle_play(cx);
                view
            })
        })
    }

    #[gpui_kit::test]
    fn a_soundtrack_ends_with_its_view(cx: &mut gpui_kit::TestAppContext) {
        let engine = AudioEngine::new(crate::audio::AudioOutput::Silent, cx.executor());
        let view = soundtrack(cx, engine.clone());
        assert!(engine.is_playing());
        cx.update(|_| drop(view));
        cx.run_until_parked();
        assert!(!engine.is_playing());
        assert_eq!(engine.snapshot().path, None);
    }

    #[gpui_kit::test]
    fn a_video_says_when_its_sound_has_no_device(cx: &mut gpui_kit::TestAppContext) {
        let engine = AudioEngine::without_output(cx.executor());
        let view = soundtrack(cx, engine.clone());
        let said = |cx: &mut gpui_kit::TestAppContext| {
            view.read_with(cx, |view, _| view.playback_error().map(String::from))
        };
        assert_eq!(said(cx).as_deref(), Some("No audio output device"));
        let other = engine.snapshot().path.unwrap();
        engine.unload(&other);
        assert_eq!(said(cx), None, "it plays another file, or none");
        view.update(cx, VideoView::clear);
    }

    #[gpui_kit::test]
    fn pausing_mid_seek_keeps_seek_waiter_alive_until_frame_lands(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long_seek.mkv");
        let frames: Vec<(u64, image::RgbImage)> = (0..64u64)
            .map(|i| {
                let c = u8::try_from((i * 4) % 256).unwrap();
                (
                    i * 40,
                    image::RgbImage::from_pixel(160, 120, image::Rgb([c, 255 - c, 64])),
                )
            })
            .collect();
        crate::video::decode::write_test_mkv(&path, &frames, None).unwrap();
        let playback = crate::video::open_video_playback(&path, &false.into()).unwrap();

        let video = cx.update(|cx| {
            let state = cx.new(|cx| {
                AppState::new(
                    crate::Launch::Tree(Arc::new(explorer::Tree::from_paths(&[]).unwrap())),
                    cx,
                )
            });
            let engine = AudioEngine::new(
                crate::audio::AudioOutput::Silent,
                cx.background_executor().clone(),
            );
            let volume = cx.new(|_| SliderState::new().min(0.0).max(1.0).default_value(1.0));
            cx.new(|cx| VideoView::new(state, engine, volume, false, cx))
        });

        let target_ms = 63 * 40;
        video.update(cx, |view, cx| {
            view.show(
                Arc::from(path.as_path()),
                "long_seek.mkv".into(),
                0,
                playback,
                None,
                cx,
            );
            view.toggle_play(cx);
            assert!(view.is_playing());
            view.seek_ms(target_ms, cx);
            assert!(view.seek_task.is_none());
            view.toggle_play(cx);
            assert!(!view.is_playing());
            assert!(
                view.seek_task.is_some(),
                "pausing while seek is pending must start seek_task"
            );
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            cx.executor().advance_clock(SEEK_POLL_TICK);
            cx.run_until_parked();
            let settled = cx.read_entity(&video, |view, _| view.seek_task.is_none());
            if settled {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "seek_task should settle after frame arrives"
            );
            std::thread::yield_now();
        }
        cx.read_entity(&video, |view, _| {
            let shown_ts = view.current_frame.as_ref().map(|f| f.timestamp_ms);
            assert!(
                shown_ts.is_some_and(|ts| ts >= target_ms - 40),
                "expected post-seek frame near {target_ms} ms, got {shown_ts:?}"
            );
            assert!(view.seek_task.is_none());
        });
        video.update(cx, VideoView::clear);
    }

    #[gpui_kit::test]
    fn mid_stream_decoder_failure_stops_playback_and_surfaces_error(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mkv");
        let frames = [
            (0, image::RgbImage::new(32, 32)),
            (1_000, image::RgbImage::new(32, 32)),
        ];
        let audio_samples = vec![0i16; 16_000];
        crate::video::decode::write_test_mkv(&path, &frames, Some(&audio_samples)).unwrap();
        let mut playback = crate::video::open_video_playback(&path, &false.into()).unwrap();
        let stream = Arc::new(VideoStream::from_test_frames(&[0, 40], false));
        playback.stream = Arc::clone(&stream);

        let video = cx.update(|cx| {
            let state = cx.new(|cx| {
                AppState::new(
                    crate::Launch::Tree(Arc::new(explorer::Tree::from_paths(&[]).unwrap())),
                    cx,
                )
            });
            let engine = AudioEngine::new(
                crate::audio::AudioOutput::Silent,
                cx.background_executor().clone(),
            );
            let volume = cx.new(|_| SliderState::new().min(0.0).max(1.0).default_value(1.0));
            cx.new(|cx| VideoView::new(state, engine, volume, false, cx))
        });

        video.update(cx, |view, cx| {
            view.show(
                Arc::from(path.as_path()),
                "clip.mkv".into(),
                0,
                playback,
                None,
                cx,
            );
            view.toggle_play(cx);
            assert!(view.is_playing());
        });

        stream.inject_error_for_test("Video decoding timed out");
        cx.executor().advance_clock(PLAYHEAD_TICK);
        cx.run_until_parked();
        cx.read_entity(&video, |view, _| {
            assert!(view.is_playing(), "a frame it has is still to be shown");
        });
        for _ in 0..4 {
            cx.executor().advance_clock(PLAYHEAD_TICK);
            cx.run_until_parked();
        }

        cx.read_entity(&video, |view, _| {
            assert!(
                !view.is_playing(),
                "playback must stop on mid-stream failure"
            );
            assert!(view.playhead_task.is_none());
            assert_eq!(
                view.stream_error.as_deref(),
                Some("Video decoding timed out")
            );
        });
        video.update(cx, VideoView::clear);
    }

    #[gpui_kit::test]
    fn unknown_duration_stream_buffers_until_eof_instead_of_stopping_early(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let stream = Arc::new(VideoStream::from_test_frames(&[0, 200], false));
        let playback = VideoPlayback {
            metadata: crate::video::decode::VideoMetadata {
                width: 4,
                height: 4,
                duration_ms: 0,
                fps: Some(25.0),
                codec: "H.264".to_owned(),
                has_audio: false,
                title: None,
            },
            stream: Arc::clone(&stream),
            audio: None,
        };
        let video = cx.update(|cx| {
            let state = cx.new(|cx| {
                AppState::new(
                    crate::Launch::Tree(Arc::new(explorer::Tree::from_paths(&[]).unwrap())),
                    cx,
                )
            });
            let engine = AudioEngine::new(
                crate::audio::AudioOutput::Silent,
                cx.background_executor().clone(),
            );
            let volume = cx.new(|_| SliderState::new().min(0.0).max(1.0).default_value(1.0));
            cx.new(|cx| VideoView::new(state, engine, volume, false, cx))
        });

        let fake_path: Arc<Path> = Arc::from(Path::new("stream.mkv"));
        video.update(cx, |view, cx| {
            view.show(fake_path, "stream.mkv".into(), 0, playback, None, cx);
            view.toggle_play(cx);
            assert!(view.is_playing());
        });

        for _ in 0..8 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        cx.read_entity(&video, |view, _| {
            assert!(
                view.is_playing(),
                "unknown-duration video must keep playing while decoder has not reached EOF"
            );
            assert_eq!(view.position_ms, 200);
        });

        stream.push_test_frame(600, true);
        for _ in 0..6 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        cx.read_entity(&video, |view, _| {
            assert!(
                !view.is_playing(),
                "playback must stop once EOF is confirmed and reached"
            );
            assert_eq!(view.position_ms, 600);
        });
        video.update(cx, VideoView::clear);
    }

    #[gpui_kit::test]
    fn sound_of_no_stated_length_plays_or_leaves_the_video_to_its_own_clock(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let heard = AudioEngine::without_output(cx.executor());
        let silent = AudioEngine::new(crate::audio::AudioOutput::Silent, cx.executor());
        for (engine, sounds) in [(heard, true), (silent, false)] {
            let playback = VideoPlayback {
                metadata: crate::video::decode::VideoMetadata {
                    has_audio: true,
                    ..Default::default()
                },
                stream: Arc::new(VideoStream::from_test_frames(&[0, 200, 400], false)),
                audio: Some(DecodedAudio {
                    metadata: crate::audio::decode::AudioMetadata {
                        sample_rate: 16_000,
                        channels: 1,
                        ..Default::default()
                    },
                    peaks: crate::audio::WaveformPeaks::default(),
                    samples: Arc::from([]),
                    total_frames: 0,
                    streamed: true,
                }),
            };
            let video = cx.update(|cx| {
                let state = cx.new(|cx| AppState::new(crate::Launch::Empty, cx));
                let volume = cx.new(|_| SliderState::new());
                let engine = engine.clone();
                cx.new(|cx| VideoView::new(state, engine, volume, false, cx))
            });
            video.update(cx, |view, cx| {
                let path = Arc::from(Path::new("cut_short.mkv"));
                view.show(path, "cut_short.mkv".into(), 0, playback, Some(100), cx);
                view.toggle_play(cx);
                assert!(view.is_playing());
                assert_eq!(engine.is_playing(), sounds);
                assert_eq!(view.current_position_ms(), 100);
                view.seek_ms(200, cx);
                assert!(view.is_playing());
                assert_eq!(engine.is_playing(), sounds);
            });
            cx.executor().advance_clock(Duration::from_millis(100));
            video.update(cx, |view, cx| {
                let position = view.current_position_ms();
                assert_eq!(position, if sounds { 200 } else { 300 });
                view.clear(cx);
            });
        }
    }

    #[gpui_kit::test]
    fn slow_decoder_trailing_end_of_known_duration_converges_to_final_frame(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let stream = Arc::new(VideoStream::from_test_frames(&[0, 400], false));
        let playback = VideoPlayback {
            metadata: crate::video::decode::VideoMetadata {
                width: 4,
                height: 4,
                duration_ms: 1_000,
                fps: Some(25.0),
                codec: "H.264".to_owned(),
                has_audio: false,
                title: None,
            },
            stream: Arc::clone(&stream),
            audio: None,
        };
        let video = cx.update(|cx| {
            let state = cx.new(|cx| {
                AppState::new(
                    crate::Launch::Tree(Arc::new(explorer::Tree::from_paths(&[]).unwrap())),
                    cx,
                )
            });
            let engine = AudioEngine::new(
                crate::audio::AudioOutput::Silent,
                cx.background_executor().clone(),
            );
            let volume = cx.new(|_| SliderState::new().min(0.0).max(1.0).default_value(1.0));
            cx.new(|cx| VideoView::new(state, engine, volume, false, cx))
        });

        let fake_path: Arc<Path> = Arc::from(Path::new("slow.mkv"));
        video.update(cx, |view, cx| {
            view.show(fake_path, "slow.mkv".into(), 0, playback, None, cx);
            view.toggle_play(cx);
        });

        for _ in 0..12 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        cx.read_entity(&video, |view, _| {
            assert!(!view.is_playing());
            assert_eq!(view.position_ms, 1_000);
            assert!(
                view.seek_task.is_some(),
                "waiter must remain active until decoder catches up to final frame"
            );
            assert_eq!(
                view.current_frame.as_ref().map(|f| f.timestamp_ms),
                Some(400)
            );
        });

        stream.push_test_frame(960, true);
        cx.executor().advance_clock(SEEK_POLL_TICK);
        cx.run_until_parked();
        cx.read_entity(&video, |view, _| {
            assert_eq!(
                view.current_frame.as_ref().map(|f| f.timestamp_ms),
                Some(960)
            );
            assert!(
                view.seek_task.is_none(),
                "waiter must stop once EOF and final frame arrive"
            );
        });
        video.update(cx, VideoView::clear);
    }
}
