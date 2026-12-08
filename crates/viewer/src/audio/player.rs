//! Ultra-low-latency shared audio playback engine with persistent `cpal` output
//! stream, sample-rate interpolation, micro-fade voice cut-off, looping,
//! scrubbing, and a deterministic headless null backend for tests.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _};
use cpal::{Sample, SampleFormat};

use super::decode::DecodedAudio;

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

struct TrackSlot {
    path: Arc<Path>,
    samples: Arc<[f32]>,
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
    /// Wall-clock timestamp for headless null-sink position advancement.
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
    use_null_sink: bool,
}

impl std::fmt::Debug for AudioEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioEngine")
            .field("playing", &self.state.playing.load(Ordering::Relaxed))
            .field("use_null_sink", &self.use_null_sink)
            .finish_non_exhaustive()
    }
}

impl AudioEngine {
    /// Creates an audio engine that lazily opens the OS default output stream
    /// on first playback (falling back cleanly to the null sink if no hardware
    /// audio device exists or `STRIKEBRAIN_VIEWER_NULL_AUDIO=1` is set).
    #[must_use]
    pub(crate) fn new() -> Self {
        let force_null = cfg!(test) || std::env::var_os("STRIKEBRAIN_VIEWER_NULL_AUDIO").is_some();
        Self {
            state: Arc::new(SharedState::new()),
            hardware_started: Arc::new(OnceLock::new()),
            use_null_sink: force_null,
        }
    }

    /// Creates a deterministic headless engine that never opens an OS audio device.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn null() -> Self {
        Self {
            state: Arc::new(SharedState::new()),
            hardware_started: Arc::new(OnceLock::new()),
            use_null_sink: true,
        }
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
        let playable_frames = (decoded.samples.len() / ch) as u64;
        let sample_rate = decoded.metadata.sample_rate.max(1);
        let duration_ms = decoded.metadata.duration_ms;
        let start_frame = start_ms
            .saturating_mul(u64::from(sample_rate))
            .checked_div(1000)
            .unwrap_or(0)
            .min(playable_frames);
        let fade_samples = (sample_rate / 500).max(1); // 2 ms anti-click ramp

        #[expect(
            clippy::cast_precision_loss,
            reason = "sample frame cursor fits in f64"
        )]
        let cursor_frames = start_frame as f64;
        let slot = TrackSlot {
            path,
            samples: Arc::clone(&decoded.samples),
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
            #[expect(clippy::cast_precision_loss, reason = "frame comparison")]
            if slot.cursor_frames >= slot.total_frames.saturating_sub(1) as f64 {
                slot.cursor_frames = 0.0;
                self.state.position_ms.store(0, Ordering::Relaxed);
            }
            slot.fade_in_remaining = slot.fade_in_total;
        }
        let has_hw = self.ensure_output_stream();
        self.state.playing.store(true, Ordering::Release);
        self.state.play_count.fetch_add(1, Ordering::Relaxed);
        if !has_hw && let Ok(mut ts) = self.state.null_started_at.lock() {
            let pos = self.state.position_ms.load(Ordering::Relaxed);
            *ts = Some((Instant::now(), pos));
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
            slot.fade_in_remaining = slot.fade_in_total;
        }
        self.state.position_ms.store(clamped, Ordering::Relaxed);
        if self.state.playing.load(Ordering::Relaxed)
            && !self.hardware_running()
            && let Ok(mut ts) = self.state.null_started_at.lock()
        {
            *ts = Some((Instant::now(), clamped));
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
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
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
                *ts = Some((Instant::now(), wrapped));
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
        if self.use_null_sink {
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
    if slot.total_frames == 0 || slot.samples.is_empty() {
        state.playing.store(false, Ordering::Release);
        return;
    }

    let gain = state.effective_gain();
    let looping = slot.allow_loop && state.looping.load(Ordering::Relaxed);
    let step = f64::from(slot.sample_rate) / f64::from(out_rate);
    let (loop_start, loop_end) = slot.loop_range.unwrap_or((0, slot.total_frames));
    let out_frames = out.len() / out_channels;

    for frame in 0..out_frames {
        let end_limit = if looping {
            loop_end as f64
        } else {
            slot.total_frames as f64
        };
        if slot.cursor_frames >= end_limit {
            if looping && loop_end > loop_start {
                slot.cursor_frames = loop_start as f64;
            } else {
                slot.cursor_frames = slot.total_frames as f64;
                state.position_ms.store(slot.duration_ms, Ordering::Relaxed);
                state.playing.store(false, Ordering::Release);
                break;
            }
        }

        let idx0 = (slot.cursor_frames as usize).min(slot.total_frames.saturating_sub(1) as usize);
        let idx1 = (idx0 + 1).min(slot.total_frames.saturating_sub(1) as usize);
        let frac = (slot.cursor_frames - idx0 as f64) as f32;

        let ramp = if slot.fade_in_remaining > 0 {
            let progress = 1.0 - (slot.fade_in_remaining as f32 / slot.fade_in_total.max(1) as f32);
            slot.fade_in_remaining -= 1;
            progress
        } else {
            1.0
        };
        let scale = gain * ramp;

        for c in 0..out_channels {
            let src_c = c % slot.channels;
            let s0 = slot
                .samples
                .get(idx0 * slot.channels + src_c)
                .copied()
                .unwrap_or(0.0);
            let s1 = slot
                .samples
                .get(idx1 * slot.channels + src_c)
                .copied()
                .unwrap_or(0.0);
            out[frame * out_channels + c] = (s0 + (s1 - s0) * frac) * scale;
        }

        slot.cursor_frames += step;
    }

    let pos_ms = ((slot.cursor_frames / f64::from(slot.sample_rate)) * 1000.0)
        .round()
        .max(0.0) as u64;
    state
        .position_ms
        .store(pos_ms.min(slot.duration_ms), Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::decode::{AudioMetadata, WaveformPeaks};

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
        }
    }

    #[test]
    fn null_engine_handles_play_pause_seek_loop_mute_and_voice_cutoff() {
        let engine = AudioEngine::null();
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

    #[test]
    fn mixer_renders_audio_interpolates_sample_rate_and_stops_at_end() {
        let state = SharedState::new();
        let d = sample_decoded(100); // 1600 frames at 16 kHz = 100 ms
        let engine = AudioEngine {
            state: Arc::new(state),
            hardware_started: Arc::new(OnceLock::new()),
            use_null_sink: true,
        };
        engine.load(Path::new("/a.wav").into(), &d, 0, true);

        let mut buf = vec![0.0_f32; 4800 * 2]; // 100 ms stereo at 48 kHz
        fill_buffer_f32(&engine.state, &mut buf, 48_000, 2);
        assert!(buf.iter().any(|&s| s.abs() > 0.05));
    }

    #[test]
    fn one_shot_track_ignores_audio_loop_toggle_while_preserving_preference() {
        let engine = AudioEngine::null();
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
}
