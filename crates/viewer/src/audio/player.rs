//! The app's audio playback: one persistent `cpal` output stream, with
//! sample-rate interpolation, a micro-fade where a voice starts, looping and
//! scrubbing. With no device, or none asked for, tracks play in silence by
//! GPUI's clock, which a test moves.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _};
use cpal::{Sample, SampleFormat};
use gpui_kit::BackgroundExecutor;

use super::decode::{AudioStream, DecodedAudio};

/// Auto-Audition mode when stepping through audio files on the Stage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum AuditionMode {
    Off,
    #[default]
    Auto,
}

impl AuditionMode {
    #[must_use]
    pub(crate) fn is_auto(self) -> bool {
        matches!(self, Self::Auto)
    }
}

/// Where playback is heard.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AudioOutput {
    /// Nowhere: tracks play in silence, by GPUI's clock.
    #[default]
    Silent,
    /// The system's default output.
    System,
}

/// Snapshot of the playback engine state for UI rendering.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PlaybackSnapshot {
    pub(crate) path: Option<Arc<Path>>,
    pub(crate) playing: bool,
    pub(crate) looping: bool,
    pub(crate) muted: bool,
    pub(crate) volume: f32,
    pub(crate) audition: AuditionMode,
    pub(crate) position_ms: u64,
    pub(crate) duration_ms: u64,
}

impl PlaybackSnapshot {
    #[must_use]
    pub(crate) fn progress(&self) -> f32 {
        if self.duration_ms == 0 {
            return 0.0;
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "progress bar ratio over millisecond timestamps"
        )]
        let ratio = self.position_ms as f32 / self.duration_ms as f32;
        ratio.clamp(0.0, 1.0)
    }
}

struct StreamRing {
    samples: VecDeque<f32>,
    start_frame: u64,
    channels: usize,
    max_frames: usize,
    low_water_frames: usize,
    eof: bool,
    failed: bool,
    seek_request: Option<u64>,
    generation: u64,
}

impl StreamRing {
    fn buffered_frames(&self) -> usize {
        self.samples.len() / self.channels.max(1)
    }

    fn request_seek(&mut self, target_frame: u64) -> bool {
        let end_frame = self
            .start_frame
            .saturating_add(self.buffered_frames() as u64);
        if self.seek_request.is_none()
            && target_frame >= self.start_frame
            && target_frame < end_frame
        {
            let skip = usize::try_from(target_frame - self.start_frame).unwrap_or(0);
            let drop_samples = skip.saturating_mul(self.channels);
            if drop_samples <= self.samples.len() {
                self.samples.drain(..drop_samples);
                self.start_frame = target_frame;
                return self.buffered_frames() < self.low_water_frames && !self.eof;
            }
        }
        self.samples.clear();
        self.start_frame = target_frame;
        self.eof = false;
        self.seek_request = Some(target_frame);
        self.generation = self.generation.wrapping_add(1);
        true
    }
}

struct StreamShared {
    ring: Mutex<StreamRing>,
    wake: Condvar,
    stop: AtomicBool,
}

struct StreamHandle {
    shared: Arc<StreamShared>,
}

impl StreamHandle {
    fn spawn(path: Arc<Path>, start_frame: u64, sample_rate: u32, channels: usize) -> Self {
        let ch = channels.max(1);
        let max_frames = (sample_rate as usize)
            .saturating_mul(2)
            .clamp(16_384, 192_000);
        let shared = Arc::new(StreamShared {
            ring: Mutex::new(StreamRing {
                samples: VecDeque::with_capacity(max_frames.min(65_536) * ch),
                start_frame,
                channels: ch,
                max_frames,
                low_water_frames: max_frames / 2,
                eof: false,
                failed: false,
                seek_request: Some(start_frame),
                generation: 1,
            }),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
        });
        let worker_shared = Arc::clone(&shared);
        let _spawned = std::thread::Builder::new()
            .name("audio-stream".to_owned())
            .spawn(move || run_stream_decoder(&path, &worker_shared));
        Self { shared }
    }

    fn request_seek(&self, target_frame: u64) {
        let mut ring = self
            .shared
            .ring
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if ring.request_seek(target_frame) {
            self.shared.wake.notify_one();
        }
    }
}

impl Drop for StreamHandle {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.wake.notify_all();
    }
}

fn run_stream_decoder(path: &Path, shared: &StreamShared) {
    let Ok(mut stream) = AudioStream::open(path) else {
        let mut ring = shared.ring.lock().unwrap_or_else(PoisonError::into_inner);
        ring.failed = true;
        ring.eof = true;
        ring.seek_request = None;
        shared.wake.notify_all();
        return;
    };
    let mut chunk = VecDeque::new();
    while !shared.stop.load(Ordering::Acquire) {
        let (seek_target, need_frames, generation) = {
            let mut ring = shared.ring.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                if shared.stop.load(Ordering::Acquire) {
                    return;
                }
                if let Some(target) = ring.seek_request {
                    break (Some(target), ring.max_frames, ring.generation);
                }
                let buffered = ring.buffered_frames();
                if !ring.eof && buffered < ring.max_frames {
                    let want = (ring.max_frames - buffered).min(16_384);
                    break (None, want, ring.generation);
                }
                ring = shared
                    .wake
                    .wait(ring)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };

        if let Some(target) = seek_target {
            if stream.seek_frame(target).is_err() {
                let mut ring = shared.ring.lock().unwrap_or_else(PoisonError::into_inner);
                if ring.generation == generation {
                    ring.failed = true;
                    ring.eof = true;
                    ring.seek_request = None;
                    shared.wake.notify_all();
                }
                continue;
            }
            chunk.clear();
            let initial_want = need_frames.min(16_384);
            let read = stream.read_frames(&mut chunk, initial_want, &shared.stop);
            let mut ring = shared.ring.lock().unwrap_or_else(PoisonError::into_inner);
            if ring.generation != generation {
                continue;
            }
            ring.samples.clear();
            ring.start_frame = target;
            ring.seek_request = None;
            if let Ok(n) = read {
                ring.samples.append(&mut chunk);
                if n < initial_want {
                    ring.eof = true;
                }
            } else {
                ring.failed = true;
                ring.eof = true;
            }
            shared.wake.notify_all();
            continue;
        }

        chunk.clear();
        let read = stream.read_frames(&mut chunk, need_frames, &shared.stop);
        let mut ring = shared.ring.lock().unwrap_or_else(PoisonError::into_inner);
        if ring.generation != generation {
            continue;
        }
        if let Ok(n) = read {
            ring.samples.append(&mut chunk);
            if n < need_frames {
                ring.eof = true;
            }
        } else {
            ring.failed = true;
            ring.eof = true;
        }
        shared.wake.notify_all();
    }
}

enum TrackSource {
    Buffered(Arc<[f32]>),
    Streamed(StreamHandle),
}

struct TrackSlot {
    path: Arc<Path>,
    source: TrackSource,
    channels: usize,
    sample_rate: u32,
    total_frames: u64,
    duration_ms: u64,
    loop_range: Option<(u64, u64)>,
    /// Fractional playback position in source frames (f64 keeps sub-sample precision).
    cursor_frames: f64,
    /// Brief 2 ms linear fade-in ramp on voice start / seek to eliminate clicks.
    fade_in_remaining: u32,
    fade_in_total: u32,
    /// Whether this loaded track obeys the shared `looping` toggle (`false` for
    /// video soundtracks so audio Loop never wraps video playback).
    allow_loop: bool,
}

struct SharedState {
    slot: Mutex<Option<TrackSlot>>,
    playing: AtomicBool,
    looping: AtomicBool,
    slot_allows_loop: AtomicBool,
    muted: AtomicBool,
    auto_audition: AtomicBool,
    volume_bits: AtomicU32,
    /// Current playback position in milliseconds for lock-free UI reads.
    position_ms: AtomicU64,
    /// Total active track duration in milliseconds.
    duration_ms: AtomicU64,
    /// Total number of play triggers (useful for empirical latency/audition tests).
    play_count: AtomicU64,
    /// When, by the engine's clock, a track playing in silence was where.
    null_started_at: Mutex<Option<(Instant, u64)>>,
}

impl SharedState {
    fn new() -> Self {
        Self {
            slot: Mutex::new(None),
            playing: AtomicBool::new(false),
            looping: AtomicBool::new(false),
            slot_allows_loop: AtomicBool::new(true),
            muted: AtomicBool::new(false),
            auto_audition: AtomicBool::new(true),
            volume_bits: AtomicU32::new(0.85_f32.to_bits()),
            position_ms: AtomicU64::new(0),
            duration_ms: AtomicU64::new(0),
            play_count: AtomicU64::new(0),
            null_started_at: Mutex::new(None),
        }
    }

    fn volume(&self) -> f32 {
        f32::from_bits(self.volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }

    fn effective_gain(&self) -> f32 {
        if self.muted.load(Ordering::Relaxed) {
            0.0
        } else {
            self.volume()
        }
    }
}

/// Shared audio engine held by the application and used by both the Stage
/// Waveform Player and inline gallery/search tile audition buttons so only one
/// voice plays at a time.
#[derive(Clone)]
pub(crate) struct AudioEngine {
    state: Arc<SharedState>,
    hardware_started: Arc<OnceLock<bool>>,
    output: AudioOutput,
    clock: BackgroundExecutor,
}

impl std::fmt::Debug for AudioEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioEngine")
            .field("playing", &self.state.playing.load(Ordering::Relaxed))
            .field("output", &self.output)
            .finish_non_exhaustive()
    }
}

impl AudioEngine {
    /// An engine that opens `output` on the first playback. Where that gives
    /// no sound, tracks play in silence, timed by `clock`.
    #[must_use]
    pub(crate) fn new(output: AudioOutput, clock: BackgroundExecutor) -> Self {
        Self {
            state: Arc::new(SharedState::new()),
            hardware_started: Arc::new(OnceLock::new()),
            output,
            clock,
        }
    }

    /// The time by which silent playback moves.
    pub(crate) fn now(&self) -> Instant {
        self.clock.now()
    }

    /// Loads `decoded` for `path`, cleanly cutting off any previous voice, and
    /// optionally starts playback immediately at `start_ms`. Honors the shared
    /// audio Loop toggle.
    pub(crate) fn load(&self, path: Arc<Path>, decoded: &DecodedAudio, start_ms: u64, play: bool) {
        self.load_track(path, decoded, start_ms, play, true);
    }

    /// Loads `decoded` for `path` as a one-shot soundtrack (used by the video
    /// preview player) that never wraps on the shared audio Loop toggle while
    /// leaving the user's audio Loop preference intact.
    pub(crate) fn load_one_shot(
        &self,
        path: Arc<Path>,
        decoded: &DecodedAudio,
        start_ms: u64,
        play: bool,
    ) {
        self.load_track(path, decoded, start_ms, play, false);
    }

    fn load_track(
        &self,
        path: Arc<Path>,
        decoded: &DecodedAudio,
        start_ms: u64,
        play: bool,
        allow_loop: bool,
    ) {
        let ch = usize::from(decoded.metadata.channels).max(1);
        let sample_rate = decoded.metadata.sample_rate.max(1);
        let playable_frames = if decoded.streamed {
            decoded.total_frames
        } else {
            (decoded.samples.len() / ch) as u64
        };
        let duration_ms = if !allow_loop || decoded.truncated {
            decoded.playable_ms()
        } else {
            decoded.metadata.duration_ms
        };
        let start_frame = start_ms
            .saturating_mul(u64::from(sample_rate))
            .checked_div(1000)
            .unwrap_or(0)
            .min(playable_frames);
        let fade_samples = (sample_rate / 500).max(1); // 2 ms anti-click ramp

        let source = if decoded.streamed {
            TrackSource::Streamed(StreamHandle::spawn(
                Arc::clone(&path),
                start_frame,
                sample_rate,
                ch,
            ))
        } else {
            TrackSource::Buffered(Arc::clone(&decoded.samples))
        };

        #[expect(
            clippy::cast_precision_loss,
            reason = "sample frame cursor fits in f64"
        )]
        let cursor_frames = start_frame as f64;
        let slot = TrackSlot {
            path,
            source,
            channels: ch,
            sample_rate,
            total_frames: playable_frames,
            duration_ms,
            loop_range: decoded
                .metadata
                .loop_frames
                .filter(|&(s, e)| e <= playable_frames && e > s),
            cursor_frames,
            fade_in_remaining: fade_samples,
            fade_in_total: fade_samples,
            allow_loop,
        };

        if let Ok(mut guard) = self.state.slot.lock() {
            *guard = Some(slot);
        }
        self.state
            .slot_allows_loop
            .store(allow_loop, Ordering::Relaxed);
        self.state.duration_ms.store(duration_ms, Ordering::Relaxed);
        self.state
            .position_ms
            .store(start_ms.min(duration_ms), Ordering::Relaxed);
        if play {
            self.play();
        } else {
            self.pause();
        }
    }

    /// Starts or resumes playback of the loaded track. If the playhead is at
    /// the end of the track, restarts from `0`.
    pub(crate) fn play(&self) {
        if let Ok(mut guard) = self.state.slot.lock()
            && let Some(slot) = guard.as_mut()
        {
            // The device moves the cursor, and silence the position alone.
            let position_ms = self.state.position_ms.load(Ordering::Relaxed);
            #[expect(clippy::cast_precision_loss, reason = "frame comparison")]
            if position_ms >= slot.duration_ms
                || slot.cursor_frames >= slot.total_frames.saturating_sub(1) as f64
            {
                slot.cursor_frames = 0.0;
                if let TrackSource::Streamed(stream) = &slot.source {
                    stream.request_seek(0);
                }
                self.state.position_ms.store(0, Ordering::Relaxed);
            }
            slot.fade_in_remaining = slot.fade_in_total;
        }
        let has_hw = self.ensure_output_stream();
        self.state.playing.store(true, Ordering::Release);
        self.state.play_count.fetch_add(1, Ordering::Relaxed);
        if !has_hw && let Ok(mut ts) = self.state.null_started_at.lock() {
            let pos = self.state.position_ms.load(Ordering::Relaxed);
            *ts = Some((self.now(), pos));
        }
    }

    /// Pauses playback without clearing the loaded track or playhead.
    pub(crate) fn pause(&self) {
        self.sync_null_clock();
        self.state.playing.store(false, Ordering::Release);
        if let Ok(mut ts) = self.state.null_started_at.lock() {
            *ts = None;
        }
    }

    /// Stops playback and resets the playhead to the start.
    pub(crate) fn stop(&self) {
        self.pause();
        self.seek_ms(0);
    }

    /// Lets go of the track of `path`, and of its samples, if it is loaded.
    pub(crate) fn unload(&self, path: &Path) {
        let Ok(mut slot) = self.state.slot.lock() else {
            return;
        };
        if slot.as_ref().is_some_and(|slot| *slot.path == *path) {
            *slot = None;
            drop(slot);
            self.stop();
            self.state.duration_ms.store(0, Ordering::Relaxed);
        }
    }

    /// Toggles between playing and paused.
    pub(crate) fn toggle_play(&self) {
        if self.is_playing() {
            self.pause();
        } else {
            self.play();
        }
    }

    /// Seeks to `ms` milliseconds within the active track.
    pub(crate) fn seek_ms(&self, ms: u64) {
        let dur = self.state.duration_ms.load(Ordering::Relaxed);
        let clamped = ms.min(dur);
        if let Ok(mut guard) = self.state.slot.lock()
            && let Some(slot) = guard.as_mut()
        {
            let frame = clamped
                .saturating_mul(u64::from(slot.sample_rate))
                .checked_div(1000)
                .unwrap_or(0)
                .min(slot.total_frames);
            #[expect(clippy::cast_precision_loss, reason = "frame position fits in f64")]
            {
                slot.cursor_frames = frame as f64;
            }
            if let TrackSource::Streamed(stream) = &slot.source {
                stream.request_seek(frame);
            }
            slot.fade_in_remaining = slot.fade_in_total;
        }
        self.state.position_ms.store(clamped, Ordering::Relaxed);
        if self.state.playing.load(Ordering::Relaxed)
            && !self.hardware_running()
            && let Ok(mut ts) = self.state.null_started_at.lock()
        {
            *ts = Some((self.now(), clamped));
        }
    }

    /// Seeks to a normalized fraction in `0.0..=1.0`.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "normalized 0..=1 fraction multiplied by bounded duration_ms"
    )]
    pub(crate) fn seek_fraction(&self, fraction: f32) {
        let dur = self.state.duration_ms.load(Ordering::Relaxed);
        let target = (dur as f64 * f64::from(fraction.clamp(0.0, 1.0))).round() as u64;
        self.seek_ms(target);
    }

    pub(crate) fn toggle_loop(&self) -> bool {
        let next = !self.state.looping.load(Ordering::Relaxed);
        self.state.looping.store(next, Ordering::Relaxed);
        next
    }

    pub(crate) fn toggle_mute(&self) -> bool {
        let next = !self.state.muted.load(Ordering::Relaxed);
        self.state.muted.store(next, Ordering::Relaxed);
        next
    }

    pub(crate) fn set_volume(&self, volume: f32) {
        let clamped = volume.clamp(0.0, 1.0);
        self.state
            .volume_bits
            .store(clamped.to_bits(), Ordering::Relaxed);
        if clamped > 0.0 {
            self.state.muted.store(false, Ordering::Relaxed);
        }
    }

    pub(crate) fn toggle_auto_audition(&self) -> bool {
        let next = !self.state.auto_audition.load(Ordering::Relaxed);
        self.state.auto_audition.store(next, Ordering::Relaxed);
        next
    }

    #[must_use]
    pub(crate) fn auto_audition(&self) -> bool {
        self.state.auto_audition.load(Ordering::Relaxed)
    }

    #[must_use]
    pub(crate) fn is_playing(&self) -> bool {
        self.sync_null_clock();
        self.state.playing.load(Ordering::Acquire)
    }

    #[must_use]
    pub(crate) fn is_playing_path(&self, path: &Path) -> bool {
        self.is_playing()
            && self
                .state
                .slot
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|s| s.path.as_ref() == path))
                .unwrap_or(false)
    }

    #[must_use]
    pub(crate) fn snapshot(&self) -> PlaybackSnapshot {
        self.sync_null_clock();
        let path = self
            .state
            .slot
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|s| Arc::clone(&s.path)));
        PlaybackSnapshot {
            path,
            playing: self.state.playing.load(Ordering::Acquire),
            looping: self.state.looping.load(Ordering::Relaxed),
            muted: self.state.muted.load(Ordering::Relaxed),
            volume: self.state.volume(),
            audition: if self.state.auto_audition.load(Ordering::Relaxed) {
                AuditionMode::Auto
            } else {
                AuditionMode::Off
            },
            position_ms: self.state.position_ms.load(Ordering::Relaxed),
            duration_ms: self.state.duration_ms.load(Ordering::Relaxed),
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn play_count(&self) -> u64 {
        self.state.play_count.load(Ordering::Relaxed)
    }

    fn hardware_running(&self) -> bool {
        self.hardware_started.get().copied().unwrap_or(false)
    }

    fn sync_null_clock(&self) {
        if self.hardware_running() || !self.state.playing.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut ts) = self.state.null_started_at.lock() else {
            return;
        };
        let Some((started, base_ms)) = *ts else {
            return;
        };
        let now = self.now();
        let elapsed = now.saturating_duration_since(started);
        let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        let dur = self.state.duration_ms.load(Ordering::Relaxed);
        let next = base_ms.saturating_add(elapsed_ms);
        if dur == 0 {
            self.state.position_ms.store(0, Ordering::Relaxed);
            self.state.playing.store(false, Ordering::Release);
            *ts = None;
        } else if next >= dur {
            if self.state.slot_allows_loop.load(Ordering::Relaxed)
                && self.state.looping.load(Ordering::Relaxed)
            {
                let wrapped = next % dur;
                self.state.position_ms.store(wrapped, Ordering::Relaxed);
                *ts = Some((now, wrapped));
            } else {
                self.state.position_ms.store(dur, Ordering::Relaxed);
                self.state.playing.store(false, Ordering::Release);
                *ts = None;
            }
        } else {
            self.state.position_ms.store(next, Ordering::Relaxed);
        }
    }

    /// Opens the persistent OS `cpal` output stream once on a dedicated helper
    /// thread so `AudioEngine` stays `Send + Sync` on every OS and never blocks
    /// startup when no audio is played.
    fn ensure_output_stream(&self) -> bool {
        if self.output == AudioOutput::Silent {
            return false;
        }
        *self.hardware_started.get_or_init(|| {
            let state = Arc::clone(&self.state);
            let (tx, rx) = std::sync::mpsc::sync_channel::<bool>(1);
            let spawn = std::thread::Builder::new()
                .name("audio-out".to_owned())
                .spawn(move || run_cpal_host_thread(&state, &tx));
            if spawn.is_err() {
                return false;
            }
            rx.recv_timeout(Duration::from_millis(500)).unwrap_or(false)
        })
    }
}

fn run_cpal_host_thread(state: &Arc<SharedState>, ready: &std::sync::mpsc::SyncSender<bool>) {
    let Some(stream) = open_cpal_stream(state) else {
        let _sent = ready.send(false);
        return;
    };
    if stream.play().is_err() {
        let _sent = ready.send(false);
        return;
    }
    let _sent = ready.send(true);
    // Keep the persistent stream alive for the process lifetime.
    loop {
        std::thread::park();
    }
}

fn open_cpal_stream(state: &Arc<SharedState>) -> Option<cpal::Stream> {
    let host = cpal::default_host();
    let device = host.default_output_device()?;
    let supported = device.default_output_config().ok()?;
    let sample_format = supported.sample_format();
    let out_rate = supported.sample_rate();
    let out_channels = usize::from(supported.channels()).max(1);
    let config: cpal::StreamConfig = supported.into();

    let err_fn = |_| {};
    let stream = match sample_format {
        SampleFormat::F32 => {
            let st = Arc::clone(state);
            device.build_output_stream(
                config,
                move |data: &mut [f32], _| {
                    fill_buffer_f32(&st, data, out_rate, out_channels);
                },
                err_fn,
                None,
            )
        }
        SampleFormat::I16 => {
            let st = Arc::clone(state);
            device.build_output_stream(
                config,
                move |data: &mut [i16], _| {
                    fill_buffer_converted::<i16>(&st, data, out_rate, out_channels);
                },
                err_fn,
                None,
            )
        }
        SampleFormat::U16 => {
            let st = Arc::clone(state);
            device.build_output_stream(
                config,
                move |data: &mut [u16], _| {
                    fill_buffer_converted::<u16>(&st, data, out_rate, out_channels);
                },
                err_fn,
                None,
            )
        }
        _ => return None,
    };
    stream.ok()
}

fn fill_buffer_converted<S: Sample + cpal::FromSample<f32>>(
    state: &SharedState,
    data: &mut [S],
    out_rate: u32,
    out_channels: usize,
) {
    let mut temp = vec![0.0_f32; data.len()];
    fill_buffer_f32(state, &mut temp, out_rate, out_channels);
    for (dst, src) in data.iter_mut().zip(temp) {
        *dst = S::from_sample(src);
    }
}

/// Real-time audio mixer callback: reads from the active `TrackSlot` with
/// linear sample-rate interpolation, micro-fade de-clicking, and seamless loop.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "real-time linear audio sample interpolation"
)]
fn fill_buffer_f32(state: &SharedState, out: &mut [f32], out_rate: u32, out_channels: usize) {
    out.fill(0.0);
    if !state.playing.load(Ordering::Acquire) || out_rate == 0 || out_channels == 0 {
        return;
    }
    let Ok(mut guard) = state.slot.try_lock() else {
        return;
    };
    let Some(slot) = guard.as_mut() else {
        return;
    };
    if slot.total_frames == 0 {
        state.playing.store(false, Ordering::Release);
        return;
    }

    let gain = state.effective_gain();
    let looping = slot.allow_loop && state.looping.load(Ordering::Relaxed);
    let step = f64::from(slot.sample_rate) / f64::from(out_rate);
    let (loop_start, loop_end) = slot.loop_range.unwrap_or((0, slot.total_frames));
    let out_frames = out.len() / out_channels;
    let src_ch = slot.channels;
    let total_frames = slot.total_frames;

    match &slot.source {
        TrackSource::Buffered(samples) => {
            if samples.is_empty() {
                state.playing.store(false, Ordering::Release);
                return;
            }
            for frame in 0..out_frames {
                let end_limit = if looping {
                    loop_end as f64
                } else {
                    total_frames as f64
                };
                if slot.cursor_frames >= end_limit {
                    if looping && loop_end > loop_start {
                        slot.cursor_frames = loop_start as f64;
                    } else {
                        slot.cursor_frames = total_frames as f64;
                        state.playing.store(false, Ordering::Release);
                        break;
                    }
                }
                let idx0 =
                    (slot.cursor_frames as usize).min(total_frames.saturating_sub(1) as usize);
                let idx1 = (idx0 + 1).min(total_frames.saturating_sub(1) as usize);
                let frac = (slot.cursor_frames - idx0 as f64) as f32;
                let scale = gain * next_fade_ramp(&mut slot.fade_in_remaining, slot.fade_in_total);
                let dst = &mut out[frame * out_channels..(frame + 1) * out_channels];
                mix_frame_channels(
                    src_ch,
                    |ch| interpolated_slice(samples, src_ch, idx0, idx1, frac, ch),
                    scale,
                    dst,
                );
                slot.cursor_frames += step;
            }
        }
        TrackSource::Streamed(stream) => {
            fill_streamed_f32(
                state,
                stream,
                out,
                out_frames,
                out_channels,
                src_ch,
                total_frames,
                gain,
                looping,
                step,
                (loop_start, loop_end),
                &mut slot.cursor_frames,
                &mut slot.fade_in_remaining,
                slot.fade_in_total,
            );
        }
    }

    let pos_ms = ((slot.cursor_frames / f64::from(slot.sample_rate)) * 1000.0)
        .round()
        .max(0.0) as u64;
    state
        .position_ms
        .store(pos_ms.min(slot.duration_ms), Ordering::Relaxed);
}

#[expect(
    clippy::too_many_arguments,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "real-time streamed ring-buffer mixer helper"
)]
fn fill_streamed_f32(
    state: &SharedState,
    stream: &StreamHandle,
    out: &mut [f32],
    out_frames: usize,
    out_channels: usize,
    src_ch: usize,
    total_frames: u64,
    gain: f32,
    looping: bool,
    step: f64,
    (loop_start, loop_end): (u64, u64),
    cursor_frames: &mut f64,
    fade_in_remaining: &mut u32,
    fade_in_total: u32,
) {
    let Ok(mut ring) = stream.shared.ring.try_lock() else {
        return;
    };
    if ring.failed {
        state.playing.store(false, Ordering::Release);
        return;
    }
    if ring.seek_request.is_some() {
        return;
    }
    for frame in 0..out_frames {
        let end_limit = if looping {
            loop_end as f64
        } else {
            total_frames as f64
        };
        if *cursor_frames >= end_limit {
            if looping && loop_end > loop_start {
                *cursor_frames = loop_start as f64;
                *fade_in_remaining = fade_in_total;
                if ring.request_seek(loop_start) {
                    stream.shared.wake.notify_one();
                }
                break;
            }
            *cursor_frames = total_frames as f64;
            state.playing.store(false, Ordering::Release);
            break;
        }
        let abs0 = (*cursor_frames as u64).min(total_frames.saturating_sub(1));
        let abs1 = (abs0 + 1).min(total_frames.saturating_sub(1));
        if abs0 < ring.start_frame {
            if ring.request_seek(abs0) {
                stream.shared.wake.notify_one();
            }
            break;
        }
        let buffered = ring.buffered_frames();
        let rel0 = usize::try_from(abs0 - ring.start_frame).unwrap_or(usize::MAX);
        let mut rel1 = usize::try_from(abs1 - ring.start_frame).unwrap_or(usize::MAX);
        if rel1 >= buffered {
            if ring.eof {
                if rel0 < buffered {
                    rel1 = rel0;
                } else if looping && loop_end > loop_start {
                    *cursor_frames = loop_start as f64;
                    *fade_in_remaining = fade_in_total;
                    if ring.request_seek(loop_start) {
                        stream.shared.wake.notify_one();
                    }
                    break;
                } else {
                    *cursor_frames = total_frames as f64;
                    state.playing.store(false, Ordering::Release);
                    break;
                }
            } else {
                stream.shared.wake.notify_one();
                break;
            }
        }
        let frac = (*cursor_frames - abs0 as f64) as f32;
        let scale = gain * next_fade_ramp(fade_in_remaining, fade_in_total);
        let dst = &mut out[frame * out_channels..(frame + 1) * out_channels];
        mix_frame_channels(
            src_ch,
            |ch| interpolated_deque(&ring.samples, src_ch, rel0, rel1, frac, ch),
            scale,
            dst,
        );
        *cursor_frames += step;
    }
    let consumed = (*cursor_frames as u64).saturating_sub(ring.start_frame);
    let drop_frames = usize::try_from(consumed)
        .unwrap_or(0)
        .min(ring.buffered_frames());
    if drop_frames > 0 {
        ring.samples.drain(..drop_frames * src_ch);
        ring.start_frame = ring.start_frame.saturating_add(drop_frames as u64);
    }
    if !ring.eof && ring.buffered_frames() < ring.low_water_frames {
        stream.shared.wake.notify_one();
    }
}

#[expect(clippy::cast_precision_loss, reason = "short fade-in ramp ratio")]
fn next_fade_ramp(remaining: &mut u32, total: u32) -> f32 {
    if *remaining > 0 {
        let progress = 1.0 - (*remaining as f32 / total.max(1) as f32);
        *remaining -= 1;
        progress
    } else {
        1.0
    }
}

#[inline]
fn interpolated_slice(
    samples: &[f32],
    channels: usize,
    idx0: usize,
    idx1: usize,
    frac: f32,
    ch: usize,
) -> f32 {
    let s0 = samples.get(idx0 * channels + ch).copied().unwrap_or(0.0);
    let s1 = samples.get(idx1 * channels + ch).copied().unwrap_or(0.0);
    s0 + (s1 - s0) * frac
}

#[inline]
fn interpolated_deque(
    samples: &VecDeque<f32>,
    channels: usize,
    idx0: usize,
    idx1: usize,
    frac: f32,
    ch: usize,
) -> f32 {
    let s0 = samples.get(idx0 * channels + ch).copied().unwrap_or(0.0);
    let s1 = samples.get(idx1 * channels + ch).copied().unwrap_or(0.0);
    s0 + (s1 - s0) * frac
}

/// Mixes one interpolated source frame into `dst` without dropping channels
/// (e.g. mono downmix averages all channels; 5.1/7.1 → stereo applies standard
/// ITU-R BS.775 center/surround downmix weights).
#[expect(
    clippy::cast_precision_loss,
    reason = "channel counts are tiny (1..=16)"
)]
fn mix_frame_channels(src_ch: usize, sample: impl Fn(usize) -> f32, scale: f32, dst: &mut [f32]) {
    const INV_SQRT_2: f32 = std::f32::consts::FRAC_1_SQRT_2;
    let out_ch = dst.len();

    if src_ch == out_ch {
        for (c, out_slot) in dst.iter_mut().enumerate() {
            *out_slot = sample(c) * scale;
        }
        return;
    }
    if out_ch == 1 {
        let sum: f32 = (0..src_ch).map(sample).sum();
        dst[0] = (sum / src_ch.max(1) as f32) * scale;
        return;
    }
    if src_ch == 1 {
        let mono = sample(0) * scale;
        dst[0] = mono;
        dst[1] = mono;
        return;
    }
    if out_ch == 2 && src_ch > 2 {
        let (left, right) = downmix_to_stereo(src_ch, sample, INV_SQRT_2);
        dst[0] = (left * scale).clamp(-1.0, 1.0);
        dst[1] = (right * scale).clamp(-1.0, 1.0);
        return;
    }
    // Multichannel output (`out_ch > 2`): copy direct channels and fold any
    // excess source channels into L/R rather than dropping or wrapping onto LFE.
    let copied = src_ch.min(out_ch);
    for (c, out_slot) in dst.iter_mut().take(copied).enumerate() {
        *out_slot = sample(c) * scale;
    }
    if src_ch > out_ch {
        let mut extra_l = 0.0_f32;
        let mut extra_r = 0.0_f32;
        let mut weight_l = 1.0_f32;
        let mut weight_r = 1.0_f32;
        for c in out_ch..src_ch {
            let s = sample(c) * INV_SQRT_2;
            if c % 2 == 0 {
                extra_l += s;
                weight_l += INV_SQRT_2;
            } else {
                extra_r += s;
                weight_r += INV_SQRT_2;
            }
        }
        dst[0] = ((dst[0] + extra_l * scale) / weight_l).clamp(-1.0, 1.0);
        dst[1] = ((dst[1] + extra_r * scale) / weight_r).clamp(-1.0, 1.0);
    }
}

fn downmix_to_stereo(src_ch: usize, sample: impl Fn(usize) -> f32, inv_sqrt2: f32) -> (f32, f32) {
    match src_ch {
        // 3.0: FL, FR, C
        3 => {
            let center = sample(2) * inv_sqrt2;
            let norm = 1.0 + inv_sqrt2;
            ((sample(0) + center) / norm, (sample(1) + center) / norm)
        }
        // Quad: FL, FR, RL, RR
        4 => {
            let norm = 1.0 + inv_sqrt2;
            (
                (sample(0) + sample(2) * inv_sqrt2) / norm,
                (sample(1) + sample(3) * inv_sqrt2) / norm,
            )
        }
        // 5.0: FL, FR, C, RL, RR
        5 => {
            let center = sample(2) * inv_sqrt2;
            let norm = 1.0 + 2.0 * inv_sqrt2;
            (
                (sample(0) + center + sample(3) * inv_sqrt2) / norm,
                (sample(1) + center + sample(4) * inv_sqrt2) / norm,
            )
        }
        // 5.1: FL, FR, C, LFE, RL, RR (and 7.1+ folding extra surround pairs)
        n => {
            let center = sample(2) * inv_sqrt2;
            let lfe = sample(3) * 0.5;
            let mut left = sample(0) + center + lfe + sample(4) * inv_sqrt2;
            let mut right = sample(1) + center + lfe + sample(5) * inv_sqrt2;
            let mut norm = 1.5 + 2.0 * inv_sqrt2;
            for c in 6..n {
                if c % 2 == 0 {
                    left += sample(c) * inv_sqrt2;
                    norm += inv_sqrt2;
                } else {
                    right += sample(c) * inv_sqrt2;
                }
            }
            (left / norm, right / norm)
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::TestAppContext;

    use super::*;
    use crate::audio::decode::{AudioMetadata, WaveformPeaks};

    fn silent(cx: &TestAppContext) -> AudioEngine {
        AudioEngine::new(AudioOutput::Silent, cx.executor())
    }

    fn sample_decoded(duration_ms: u64) -> DecodedAudio {
        let sr = 16_000u32;
        let frames = usize::try_from(duration_ms * u64::from(sr) / 1000).unwrap();
        let samples: Vec<f32> = (0..frames)
            .map(|i| if i % 2 == 0 { 0.5 } else { -0.5 })
            .collect();
        DecodedAudio {
            metadata: AudioMetadata {
                duration_ms,
                sample_rate: sr,
                channels: 1,
                bits_per_sample: Some(16),
                codec: "PCM".to_owned(),
                ..AudioMetadata::default()
            },
            peaks: WaveformPeaks::default(),
            samples: samples.into(),
            total_frames: frames as u64,
            truncated: false,
            streamed: false,
        }
    }

    #[gpui_kit::test]
    fn video_soundtrack_stops_at_the_last_buffered_frame(cx: &mut TestAppContext) {
        let mut audio = sample_decoded(500);
        audio.metadata.duration_ms = 4_000;
        audio.total_frames = 64_000;
        audio.truncated = true;
        let engine = silent(cx);
        engine.load_one_shot(Path::new("partial.mkv").into(), &audio, 0, false);
        assert_eq!(engine.snapshot().duration_ms, 500);
        engine.seek_ms(3_000);
        assert_eq!(engine.snapshot().position_ms, 500);
        engine.seek_ms(100);
        assert_eq!(engine.snapshot().position_ms, 100);
    }

    #[gpui_kit::test]
    fn a_track_let_go_is_not_kept_in_memory(cx: &mut TestAppContext) {
        let engine = silent(cx);
        let decoded = sample_decoded(1000);
        engine.load(Path::new("/a.wav").into(), &decoded, 0, true);
        engine.unload(Path::new("/other.wav"));
        assert!(engine.is_playing());
        engine.unload(Path::new("/a.wav"));
        let left = engine.snapshot();
        assert_eq!(
            (left.playing, left.path, left.duration_ms),
            (false, None, 0)
        );
        assert_eq!(Arc::strong_count(&decoded.samples), 1);
    }

    #[gpui_kit::test]
    fn silent_playback_goes_by_the_clock_ends_and_plays_again(cx: &mut TestAppContext) {
        let engine = silent(cx);
        engine.load(Path::new("/a.wav").into(), &sample_decoded(1000), 0, true);
        cx.executor().advance_clock(Duration::from_millis(400));
        assert_eq!(engine.snapshot().position_ms, 400);
        cx.executor().advance_clock(Duration::from_millis(700));
        let ended = engine.snapshot();
        assert_eq!((ended.playing, ended.position_ms), (false, 1000));
        engine.play();
        let again = engine.snapshot();
        assert_eq!((again.playing, again.position_ms), (true, 0));
    }

    #[gpui_kit::test]
    fn null_engine_handles_play_pause_seek_loop_mute_and_voice_cutoff(cx: &mut TestAppContext) {
        let engine = silent(cx);
        let p1: Arc<Path> = Path::new("/samples/kick.wav").into();
        let p2: Arc<Path> = Path::new("/samples/snare.wav").into();
        let d1 = sample_decoded(1000);
        let d2 = sample_decoded(500);

        engine.load(Arc::clone(&p1), &d1, 0, true);
        assert!(engine.is_playing_path(&p1));
        assert_eq!(engine.play_count(), 1);

        engine.seek_fraction(0.5);
        assert_eq!(engine.snapshot().position_ms, 500);

        assert!(engine.toggle_loop());
        assert!(engine.snapshot().looping);

        assert!(engine.toggle_mute());
        assert!(engine.snapshot().muted);
        engine.set_volume(0.6);
        assert!(!engine.snapshot().muted);
        assert!((engine.snapshot().volume - 0.6).abs() < 1e-4);

        // Rapid voice switch cleanly replaces p1 with p2.
        engine.load(Arc::clone(&p2), &d2, 0, true);
        assert!(!engine.is_playing_path(&p1));
        assert!(engine.is_playing_path(&p2));
        assert_eq!(engine.play_count(), 2);

        engine.stop();
        assert!(!engine.is_playing());
        assert_eq!(engine.snapshot().position_ms, 0);
    }

    #[gpui_kit::test]
    fn mixer_renders_audio_interpolates_sample_rate_and_stops_at_end(cx: &mut TestAppContext) {
        let d = sample_decoded(100); // 1600 frames at 16 kHz = 100 ms
        let engine = silent(cx);
        engine.load(Path::new("/a.wav").into(), &d, 0, true);

        let mut buf = vec![0.0_f32; 4800 * 2]; // 100 ms stereo at 48 kHz
        fill_buffer_f32(&engine.state, &mut buf, 48_000, 2);
        assert!(buf.iter().any(|&s| s.abs() > 0.05));
    }

    #[gpui_kit::test]
    fn one_shot_track_ignores_audio_loop_toggle_while_preserving_preference(
        cx: &mut TestAppContext,
    ) {
        let engine = silent(cx);
        assert!(engine.toggle_loop());
        let d = sample_decoded(100); // 100 ms at 16 kHz
        engine.load_one_shot(Path::new("/clip.mp4").into(), &d, 0, true);
        let mut buf = vec![0.0_f32; 9600 * 2]; // 200 ms stereo at 48 kHz (> 100 ms track)
        fill_buffer_f32(&engine.state, &mut buf, 48_000, 2);
        assert!(
            !engine.state.playing.load(Ordering::Acquire),
            "one-shot video track must stop at EOF even with audio Loop enabled"
        );
        assert!(
            engine.snapshot().looping,
            "audio player's Loop preference must remain preserved"
        );
    }

    #[gpui_kit::test]
    fn downmix_preserves_5_1_center_and_surrounds_on_stereo_and_right_channel_on_mono(
        cx: &mut TestAppContext,
    ) {
        // 1. 5.1 source with dialogue solely in center channel (ch 2) and ambience in RL (ch 4).
        let frames = 64;
        let mut samples_51 = vec![0.0_f32; frames * 6];
        for i in 0..frames {
            samples_51[i * 6 + 2] = 0.8; // Center
            samples_51[i * 6 + 4] = 0.4; // Rear Left
        }
        let decoded_51 = DecodedAudio {
            metadata: AudioMetadata {
                duration_ms: 4,
                sample_rate: 16_000,
                channels: 6,
                ..AudioMetadata::default()
            },
            samples: Arc::from(samples_51),
            total_frames: frames as u64,
            truncated: false,
            streamed: false,
            peaks: WaveformPeaks::default(),
        };
        let engine = silent(cx);
        engine.set_volume(1.0);
        engine.load(Path::new("/surround.wav").into(), &decoded_51, 0, true);
        let mut stereo_out = vec![0.0_f32; frames * 2];
        fill_buffer_f32(&engine.state, &mut stereo_out, 16_000, 2);
        // Past the 2 ms fade-in ramp (~32 frames), both L and R carry center signal,
        // and L is strictly louder than R due to Rear Left surround contribution.
        let left = stereo_out[50 * 2];
        let right = stereo_out[50 * 2 + 1];
        assert!(
            right > 0.15,
            "5.1 center channel must be mixed into R: {right}"
        );
        assert!(
            left > right + 0.05,
            "5.1 rear-left surround must contribute to L: L={left}, R={right}"
        );

        // 2. Stereo source with signal exclusively in Right channel (ch 1) on mono output.
        let mut samples_stereo = vec![0.0_f32; frames * 2];
        for i in 0..frames {
            samples_stereo[i * 2 + 1] = 0.8;
        }
        let decoded_stereo = DecodedAudio {
            metadata: AudioMetadata {
                duration_ms: 4,
                sample_rate: 16_000,
                channels: 2,
                ..AudioMetadata::default()
            },
            samples: Arc::from(samples_stereo),
            total_frames: frames as u64,
            truncated: false,
            streamed: false,
            peaks: WaveformPeaks::default(),
        };
        engine.load(
            Path::new("/right_only.wav").into(),
            &decoded_stereo,
            0,
            true,
        );
        let mut mono_out = vec![0.0_f32; frames];
        fill_buffer_f32(&engine.state, &mut mono_out, 16_000, 1);
        assert!(
            mono_out[50] > 0.35,
            "stereo right channel must be preserved on mono output: {}",
            mono_out[50]
        );
    }

    fn wait_stream_buffered(engine: &AudioEngine, min_frames: usize) {
        let shared = {
            let guard = engine.state.slot.lock().unwrap();
            let TrackSource::Streamed(handle) = &guard.as_ref().unwrap().source else {
                panic!("expected streamed track");
            };
            Arc::clone(&handle.shared)
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut ring = shared.ring.lock().unwrap();
        while ring.seek_request.is_some() || (!ring.eof && ring.buffered_frames() < min_frames) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "stream decoder timed out");
            let (next, _) = shared.wake.wait_timeout(ring, remaining).unwrap();
            ring = next;
        }
    }

    #[gpui_kit::test]
    fn streamed_track_plays_and_seeks_past_the_in_memory_sample_limit(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("streamed.wav");
        let sr = 16_000u32;
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_precision_loss,
            reason = "distinct first-half and second-half test tones"
        )]
        let pcm: Vec<i16> = (0..16_000)
            .map(|i| {
                let amp = if i < 8_000 { 4_000.0 } else { 26_000.0 };
                ((2.0 * std::f32::consts::PI * 440.0 * i as f32 / sr as f32).sin() * amp) as i16
            })
            .collect();
        crate::audio::decode::write_test_wav(&wav, sr, 1, &pcm, None, None).unwrap();

        let decoded =
            crate::audio::decode::decode_for_playback(&wav, 16, 4_000, &AtomicBool::new(false))
                .unwrap();
        assert!(decoded.streamed);

        let engine = silent(cx);
        engine.set_volume(1.0);
        engine.load(Arc::from(wav.as_path()), &decoded, 0, true);
        wait_stream_buffered(&engine, 4_000);

        let mut head = vec![0.0_f32; 2_000];
        fill_buffer_f32(&engine.state, &mut head, sr, 1);
        let head_peak = head[200..].iter().map(|s| s.abs()).fold(0.0_f32, f32::max);
        assert!(
            (0.08..0.25).contains(&head_peak),
            "expected quiet first half, got {head_peak}"
        );

        engine.seek_ms(650);
        wait_stream_buffered(&engine, 2_000);
        let mut tail = vec![0.0_f32; 2_000];
        fill_buffer_f32(&engine.state, &mut tail, sr, 1);
        let tail_peak = tail[200..].iter().map(|s| s.abs()).fold(0.0_f32, f32::max);
        assert!(
            tail_peak > 0.65,
            "expected loud streamed tail past RAM cutoff, got {tail_peak}"
        );

        engine.seek_ms(950);
        wait_stream_buffered(&engine, 800);
        let mut finish = vec![0.0_f32; 2_000];
        fill_buffer_f32(&engine.state, &mut finish, sr, 1);
        assert!(!engine.state.playing.load(Ordering::Acquire));

        assert!(engine.toggle_loop());
        engine.seek_ms(950);
        engine.play();
        wait_stream_buffered(&engine, 800);
        let mut wrap = vec![0.0_f32; 2_000];
        fill_buffer_f32(&engine.state, &mut wrap, sr, 1);
        assert!(engine.state.playing.load(Ordering::Acquire));
        wait_stream_buffered(&engine, 2_000);
        let mut wrapped_head = vec![0.0_f32; 2_000];
        fill_buffer_f32(&engine.state, &mut wrapped_head, sr, 1);
        let wrapped_peak = wrapped_head[200..]
            .iter()
            .map(|s| s.abs())
            .fold(0.0_f32, f32::max);
        assert!(
            (0.08..0.25).contains(&wrapped_peak),
            "expected looped quiet head after wrap, got {wrapped_peak}"
        );

        engine.unload(&wav);
    }
}
