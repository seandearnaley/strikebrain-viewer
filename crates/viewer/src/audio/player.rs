//! The app's audio playback: one `cpal` output stream, with
//! sample-rate interpolation, a micro-fade where a voice starts, looping and
//! scrubbing. With no device, or none asked for, tracks play in silence by
//! GPUI's clock, which a test moves.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{self, Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use cpal::traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _};
use cpal::{ErrorKind, FromSample, SampleFormat, SizedSample};
use gpui_kit::BackgroundExecutor;

use super::decode::{AudioStream, DecodedAudio};

mod feed;
#[cfg(test)]
mod feed_model;
use feed::{Chunk, Feed, Ring, Work};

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
    pub(crate) error: Option<String>,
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

struct StreamHandle {
    feed: Arc<Feed>,
}

impl StreamHandle {
    fn spawn(
        path: Arc<Path>,
        start_frame: u64,
        sample_rate: u32,
        channels: usize,
        file_limit: u64,
    ) -> Self {
        let max_frames = (sample_rate as usize)
            .saturating_mul(2)
            .clamp(16_384, 192_000);
        let feed = Arc::new(Feed::new(start_frame, channels, max_frames));
        let shared = Arc::clone(&feed);
        let spawned = std::thread::Builder::new()
            .name("audio-stream".to_owned())
            .spawn(move || feed_from_file(&path, file_limit, &shared));
        if spawned.is_err() {
            feed.abandon();
        }
        Self { feed }
    }

    fn request_seek(&self, target_frame: u64) {
        self.feed.seek(&mut self.feed.lock(), target_frame);
    }
}

impl Drop for StreamHandle {
    fn drop(&mut self) {
        self.feed.close();
    }
}

fn feed_from_file(path: &Path, file_limit: u64, feed: &Feed) {
    let mut stream = None;
    serve(feed, |work| {
        let mut reading = stream.take();
        let chunk = read_chunk(path, file_limit, &mut reading, work, feed.stopped())?;
        stream = reading;
        Ok(chunk)
    });
}

fn serve(feed: &Feed, mut read: impl FnMut(&Work) -> Result<Chunk>) {
    let mut read = |work: &Work| {
        catch_unwind(AssertUnwindSafe(|| read(work)))
            .unwrap_or_else(|_| Err(anyhow!("The decoder failed on this file")))
    };
    while let Some(work) = feed.next_work() {
        let chunk = read(&work).or_else(|_| read(&work));
        feed.deliver(&work, chunk.ok());
    }
}

fn read_chunk(
    path: &Path,
    file_limit: u64,
    stream: &mut Option<AudioStream>,
    work: &Work,
    stop: &AtomicBool,
) -> Result<Chunk> {
    let must_seek = work.seek || stream.is_none();
    let stream = match stream {
        Some(stream) => stream,
        None => stream.insert(AudioStream::open_limited(path, file_limit)?),
    };
    if must_seek {
        stream.seek_frame(work.frame)?;
    }
    let mut samples = VecDeque::new();
    stream.read_frames(&mut samples, work.frames, stop)?;
    let first_frame = if samples.is_empty() {
        work.frame.min(stream.next_frame())
    } else {
        work.frame
    };
    Ok(Chunk {
        samples,
        first_frame,
        ended: stream.ended(),
    })
}

enum TrackSource {
    Buffered(Arc<[f32]>),
    Streamed(StreamHandle),
}

/// How far a track may be sought. A streamed one of length 0 states none, and
/// its end is not known until the stream reaches it.
const fn farthest(streamed: bool, length: u64) -> u64 {
    if streamed && length == 0 {
        u64::MAX
    } else {
        length
    }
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
    fade: Fade,
    /// Whether this loaded track obeys the shared `looping` toggle (`false` for
    /// video soundtracks so audio Loop never wraps video playback).
    allow_loop: bool,
}

impl TrackSlot {
    fn ms_at(&self, frame: u64) -> u64 {
        frame.saturating_mul(1000) / u64::from(self.sample_rate)
    }
}

/// Brief 2 ms linear fade-in ramp on voice start / seek to eliminate clicks.
struct Fade {
    remaining: u32,
    total: u32,
}

impl Fade {
    fn new(sample_rate: u32) -> Self {
        let total = (sample_rate / 500).max(1);
        Self {
            remaining: total,
            total,
        }
    }

    fn restart(&mut self) {
        self.remaining = self.total;
    }

    #[expect(clippy::cast_precision_loss, reason = "short fade-in ramp ratio")]
    fn next_gain(&mut self) -> f32 {
        if self.remaining == 0 {
            return 1.0;
        }
        let progress = 1.0 - (self.remaining as f32 / self.total as f32);
        self.remaining -= 1;
        progress
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Device {
    #[default]
    Closed,
    Opening,
    Open,
    Missing,
}

const OUTPUT_OPEN_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Default)]
struct OutputDeviceState {
    device: Device,
    opened_at: Option<Instant>,
    generation: u64,
}

#[derive(Default)]
struct OutputDevice(Mutex<OutputDeviceState>);

impl OutputDevice {
    fn get(&self) -> Device {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).device
    }

    #[cfg(test)]
    fn set(&self, device: Device) {
        let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        guard.device = device;
        guard.opened_at = None;
        guard.generation = guard.generation.wrapping_add(1);
    }

    fn must_open(&self, now: Instant) -> Option<u64> {
        let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let idle = matches!(guard.device, Device::Closed | Device::Missing);
        if idle {
            guard.device = Device::Opening;
            guard.opened_at = Some(now);
            guard.generation = guard.generation.wrapping_add(1);
            Some(guard.generation)
        } else {
            None
        }
    }

    fn finish_open(&self, generation: u64, succeeded: bool) -> bool {
        let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.generation != generation || guard.device != Device::Opening {
            return false;
        }
        guard.device = if succeeded {
            Device::Open
        } else {
            Device::Missing
        };
        guard.opened_at = None;
        succeeded
    }

    fn mark_lost(&self, generation: u64) -> bool {
        let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.generation != generation {
            return false;
        }
        guard.device = Device::Closed;
        guard.opened_at = None;
        true
    }

    fn expire_opening(&self, now: Instant) -> bool {
        let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.device == Device::Opening
            && guard.opened_at.is_some_and(|started| {
                now.saturating_duration_since(started) >= OUTPUT_OPEN_TIMEOUT
            })
        {
            guard.device = Device::Missing;
            guard.opened_at = None;
            guard.generation = guard.generation.wrapping_add(1);
            true
        } else {
            false
        }
    }
}

struct SharedState {
    device: OutputDevice,
    output_error: Mutex<Option<String>>,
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
    /// When, by the engine's clock, a track playing in silence was where.
    null_started_at: Mutex<Option<(Instant, u64)>>,
}

impl SharedState {
    fn new() -> Self {
        Self {
            device: OutputDevice::default(),
            output_error: Mutex::new(None),
            slot: Mutex::new(None),
            playing: AtomicBool::new(false),
            looping: AtomicBool::new(false),
            slot_allows_loop: AtomicBool::new(true),
            muted: AtomicBool::new(false),
            auto_audition: AtomicBool::new(true),
            volume_bits: AtomicU32::new(0.85_f32.to_bits()),
            position_ms: AtomicU64::new(0),
            duration_ms: AtomicU64::new(0),
            null_started_at: Mutex::new(None),
        }
    }

    fn volume(&self) -> f32 {
        f32::from_bits(self.volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }

    fn set_output_error(&self, message: Option<&str>) {
        *self
            .output_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = message.map(ToOwned::to_owned);
    }

    fn output_error(&self) -> Option<String> {
        self.output_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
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
    output: AudioOutput,
    clock: BackgroundExecutor,
    speaker: Arc<Speaker>,
}

#[derive(Default)]
struct Speaker(Mutex<Option<mpsc::Sender<()>>>);

impl Drop for Speaker {
    fn drop(&mut self) {
        let end = self.0.get_mut().unwrap_or_else(PoisonError::into_inner);
        if let Some(end) = end.take() {
            end.send(()).unwrap_or_default();
        }
    }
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
            output,
            clock,
            speaker: Arc::default(),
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
        let duration_ms = decoded.playable_ms();
        let start_frame = start_ms
            .saturating_mul(u64::from(sample_rate))
            .checked_div(1000)
            .unwrap_or(0)
            .min(farthest(decoded.streamed, playable_frames));

        let file_limit = if allow_loop {
            super::AUDIO_FILE_LIMIT
        } else {
            crate::video::VIDEO_FILE_LIMIT
        };
        let source = if decoded.streamed {
            TrackSource::Streamed(StreamHandle::spawn(
                Arc::clone(&path),
                start_frame,
                sample_rate,
                ch,
                file_limit,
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
                .map(|(start, end)| (start, end.min(playable_frames)))
                .filter(|(start, end)| end > start),
            cursor_frames,
            fade: Fade::new(sample_rate),
            allow_loop,
        };

        let previous = self.state.slot.lock().map(|mut held| held.replace(slot));
        drop(previous);
        self.state
            .slot_allows_loop
            .store(allow_loop, Ordering::Relaxed);
        self.state.duration_ms.store(duration_ms, Ordering::Relaxed);
        self.state.position_ms.store(
            start_ms.min(farthest(decoded.streamed, duration_ms)),
            Ordering::Relaxed,
        );
        if play {
            self.play();
        } else {
            self.pause();
        }
    }

    /// Starts or resumes playback of the loaded track. If the playhead is at
    /// the end of the track, restarts from `0`.
    pub(crate) fn play(&self) {
        self.sync_null_clock();
        if self.is_silent() {
            self.seek_ms(self.state.position_ms.load(Ordering::Relaxed));
        }
        if let Ok(mut guard) = self.state.slot.lock()
            && let Some(slot) = guard.as_mut()
        {
            if self.is_at_end(slot) {
                slot.cursor_frames = 0.0;
                if let TrackSource::Streamed(stream) = &slot.source {
                    stream.request_seek(0);
                }
                self.state.position_ms.store(0, Ordering::Relaxed);
            } else if let TrackSource::Streamed(stream) = &slot.source
                && stream.feed.lock().failed()
            {
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "the cursor is a frame of the track"
                )]
                stream.request_seek(slot.cursor_frames as u64);
            }
            slot.fade.restart();
        }
        self.open_output();
        self.state.playing.store(true, Ordering::Release);
        self.restart_null_clock();
    }

    #[expect(clippy::cast_precision_loss, reason = "frame comparison")]
    fn is_at_end(&self, slot: &TrackSlot) -> bool {
        // The device moves the cursor, and silence the position alone.
        let position_ms = self.state.position_ms.load(Ordering::Relaxed);
        if let TrackSource::Streamed(stream) = &slot.source
            && (slot.total_frames == 0 || !self.is_silent())
        {
            let end = stream.feed.lock().end_frame();
            return end.is_some_and(|end| position_ms >= slot.ms_at(end));
        }
        position_ms >= slot.duration_ms
            || slot.cursor_frames >= slot.total_frames.saturating_sub(1) as f64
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
            let track = slot.take();
            drop(slot);
            drop(track);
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
        let mut clamped = ms.min(dur);
        if let Ok(mut guard) = self.state.slot.lock()
            && let Some(slot) = guard.as_mut()
        {
            let streamed = matches!(slot.source, TrackSource::Streamed(_));
            clamped = ms.min(farthest(streamed, dur));
            let frame = clamped
                .saturating_mul(u64::from(slot.sample_rate))
                .checked_div(1000)
                .unwrap_or(0)
                .min(farthest(streamed, slot.total_frames));
            #[expect(clippy::cast_precision_loss, reason = "frame position fits in f64")]
            {
                slot.cursor_frames = frame as f64;
            }
            if let TrackSource::Streamed(stream) = &slot.source {
                stream.request_seek(frame);
            }
            slot.fade.restart();
        }
        self.state.position_ms.store(clamped, Ordering::Relaxed);
        self.restart_null_clock();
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
        let (path, stream_failed) = self
            .state
            .slot
            .lock()
            .ok()
            .and_then(|g| {
                g.as_ref().map(|s| {
                    let failed =
                        matches!(&s.source, TrackSource::Streamed(st) if st.feed.lock().failed());
                    (Arc::clone(&s.path), failed)
                })
            })
            .map_or((None, false), |(p, f)| (Some(p), f));
        let error = if self.output == AudioOutput::System {
            self.state.output_error()
        } else {
            None
        }
        .or_else(|| stream_failed.then(|| "Couldn't read audio".to_owned()));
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
            error,
        }
    }

    fn is_silent(&self) -> bool {
        self.output == AudioOutput::Silent || self.state.device.get() == Device::Missing
    }

    fn restart_null_clock(&self) {
        if let Ok(mut ts) = self.state.null_started_at.lock() {
            *ts = None;
        }
        self.sync_null_clock();
    }

    fn sync_null_clock(&self) {
        if self.output == AudioOutput::System && self.state.device.expire_opening(self.now()) {
            self.state.set_output_error(Some("No audio output device"));
        }
        if !self.state.playing.load(Ordering::Acquire) || !self.is_silent() {
            return;
        }
        let Ok(mut ts) = self.state.null_started_at.lock() else {
            return;
        };
        let now = self.now();
        let position_ms = self.state.position_ms.load(Ordering::Relaxed);
        let (started, base_ms) = *ts.get_or_insert((now, position_ms));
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

    #[cfg(test)]
    pub(crate) fn without_output(clock: BackgroundExecutor) -> Self {
        let engine = Self::new(AudioOutput::System, clock);
        engine.state.device.set(Device::Opening);
        let why = "No audio output device";
        engine.state.set_output_error(Some(why));
        engine
    }

    fn stream_end(&self) -> (mpsc::Sender<()>, mpsc::Receiver<()>) {
        let (end, ends) = mpsc::channel();
        let mut speaker = self
            .speaker
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *speaker = Some(end.clone());
        (end, ends)
    }

    /// Opens the OS `cpal` output stream on a dedicated helper thread, unless
    /// one is open, so `AudioEngine` stays `Send + Sync` on every OS and never
    /// blocks startup when no audio is played.
    fn open_output(&self) {
        if self.output == AudioOutput::Silent {
            return;
        }
        let Some(generation) = self.state.device.must_open(self.now()) else {
            return;
        };
        let state = Arc::clone(&self.state);
        let (lost, ends) = self.stream_end();
        let spawned = std::thread::Builder::new()
            .name("audio-out".to_owned())
            .spawn(move || run_output(&state, generation, lost, &ends));
        if spawned.is_err() {
            let _ = self.state.device.finish_open(generation, false);
            self.state.set_output_error(Some("No audio output device"));
        }
    }
}

fn run_output(
    state: &Arc<SharedState>,
    generation: u64,
    lost: mpsc::Sender<()>,
    ends: &mpsc::Receiver<()>,
) {
    let stream = open_cpal_stream(state, lost).filter(|stream| stream.play().is_ok());
    if stream.is_none() {
        if state.device.finish_open(generation, false) || state.device.get() == Device::Missing {
            state.set_output_error(Some("No audio output device"));
        }
        return;
    }
    if !state.device.finish_open(generation, true) {
        drop(stream);
        return;
    }
    state.set_output_error(None);
    let _ended = ends.recv();
    if state.device.mark_lost(generation) {
        state.playing.store(false, Ordering::Release);
        state.set_output_error(Some("Audio output lost"));
    }
}

fn loses_the_device(error: ErrorKind) -> bool {
    !matches!(
        error,
        ErrorKind::DeviceChanged
            | ErrorKind::RealtimeDenied
            | ErrorKind::ResourceExhausted
            | ErrorKind::Xrun
    )
}

fn open_cpal_stream(state: &Arc<SharedState>, lost: mpsc::Sender<()>) -> Option<cpal::Stream> {
    let host = cpal::default_host();
    let device = host.default_output_device()?;
    let supported = device.default_output_config().ok()?;
    let sample_format = supported.sample_format();
    let out_rate = supported.sample_rate();
    let out_channels = usize::from(supported.channels()).max(1);
    let write = writer_for(sample_format)?;
    let state = Arc::clone(state);
    let mut mixed = Vec::new();
    device
        .build_output_stream_raw(
            supported.into(),
            sample_format,
            move |data, _| {
                mixed.resize(data.len(), 0.0);
                fill_buffer_f32(&state, &mut mixed, out_rate, out_channels);
                write(&mixed, data);
            },
            move |error| {
                if loses_the_device(error.kind()) {
                    let _sent = lost.send(());
                }
            },
            None,
        )
        .ok()
}

type Writer = fn(&[f32], &mut cpal::Data);

fn writer_for(format: SampleFormat) -> Option<Writer> {
    Some(match format {
        SampleFormat::F32 => write_as::<f32>,
        SampleFormat::F64 => write_as::<f64>,
        SampleFormat::I8 => write_as::<i8>,
        SampleFormat::I16 => write_as::<i16>,
        SampleFormat::I24 => write_as::<cpal::I24>,
        SampleFormat::I32 => write_as::<i32>,
        SampleFormat::I64 => write_as::<i64>,
        SampleFormat::U8 => write_as::<u8>,
        SampleFormat::U16 => write_as::<u16>,
        SampleFormat::U24 => write_as::<cpal::U24>,
        SampleFormat::U32 => write_as::<u32>,
        SampleFormat::U64 => write_as::<u64>,
        _ => return None,
    })
}

fn write_as<S: SizedSample + FromSample<f32>>(mixed: &[f32], data: &mut cpal::Data) {
    if let Some(out) = data.as_slice_mut::<S>() {
        for (out, &sample) in out.iter_mut().zip(mixed) {
            *out = S::from_sample(sample);
        }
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
    let Ok(mut guard) = state.slot.lock() else {
        return;
    };
    let Some(slot) = guard.as_mut() else {
        return;
    };
    let looping = slot.allow_loop && state.looping.load(Ordering::Relaxed);
    let voice = Voice {
        channels: slot.channels,
        out_channels,
        gain: state.effective_gain(),
        step: f64::from(slot.sample_rate) / f64::from(out_rate),
        loop_range: looping.then(|| slot.loop_range.unwrap_or((0, u64::MAX))),
    };
    let total_frames = slot.total_frames;

    match &slot.source {
        TrackSource::Buffered(samples) => {
            if total_frames == 0 {
                state.playing.store(false, Ordering::Release);
                return;
            }
            for dst in out.chunks_exact_mut(out_channels) {
                let (loop_start, loop_end) = voice.loop_range.unwrap_or((0, total_frames));
                if slot.cursor_frames >= loop_end.min(total_frames) as f64 {
                    if looping {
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
                mix_frame_channels(
                    voice.channels,
                    |ch| interpolated_slice(samples, voice.channels, idx0, idx1, frac, ch),
                    voice.gain * slot.fade.next_gain(),
                    dst,
                );
                slot.cursor_frames += voice.step;
            }
        }
        TrackSource::Streamed(stream) => {
            let Some(mut ring) = stream.feed.to_play() else {
                return;
            };
            let mixed = mix_from_ring(
                &mut ring,
                out,
                &voice,
                &mut slot.cursor_frames,
                &mut slot.fade,
            );
            match mixed {
                Mixed::Seek(frame) => stream.feed.seek(&mut ring, frame),
                Mixed::Stopped => state.playing.store(false, Ordering::Release),
                Mixed::On => {}
            }
            let reached = slot.cursor_frames as u64;
            ring.consume_to(reached);
            stream.feed.refill(&ring);
            if let Some(end) = ring.end_frame() {
                slot.total_frames = end;
                slot.duration_ms = slot.ms_at(end);
            } else if slot.total_frames > 0 {
                slot.total_frames = slot.total_frames.max(reached);
                slot.duration_ms = slot.duration_ms.max(slot.ms_at(reached));
            }
            state.duration_ms.store(slot.duration_ms, Ordering::Relaxed);
        }
    }

    let pos_ms = ((slot.cursor_frames / f64::from(slot.sample_rate)) * 1000.0)
        .round()
        .max(0.0) as u64;
    let streamed = matches!(slot.source, TrackSource::Streamed(_));
    state.position_ms.store(
        pos_ms.min(farthest(streamed, slot.duration_ms)),
        Ordering::Relaxed,
    );
}

struct Voice {
    channels: usize,
    out_channels: usize,
    gain: f32,
    step: f64,
    loop_range: Option<(u64, u64)>,
}

enum Mixed {
    On,
    Seek(u64),
    Stopped,
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "real-time streamed ring-buffer mixer helper"
)]
fn mix_from_ring(
    ring: &mut Ring,
    out: &mut [f32],
    voice: &Voice,
    cursor_frames: &mut f64,
    fade: &mut Fade,
) -> Mixed {
    let buffered = ring.buffered_frames();
    let ends = ring.end_frame().is_some();
    for dst in out.chunks_exact_mut(voice.out_channels) {
        let frame = *cursor_frames as u64;
        let Some(ahead) = frame.checked_sub(ring.start_frame) else {
            return Mixed::Seek(frame);
        };
        let rel0 = usize::try_from(ahead).unwrap_or(usize::MAX);
        let at_end = ends && rel0 >= buffered;
        if let Some((loop_start, loop_end)) = voice.loop_range
            && (at_end || frame >= loop_end)
        {
            *cursor_frames = loop_start as f64;
            fade.restart();
            return Mixed::Seek(loop_start);
        }
        if at_end {
            *cursor_frames = (ring.start_frame + buffered as u64) as f64;
            return Mixed::Stopped;
        }
        let rel1 = if rel0 + 1 < buffered {
            rel0 + 1
        } else if ends || ring.failed() && rel0 < buffered {
            rel0
        } else if ring.failed() {
            return Mixed::Stopped;
        } else {
            return Mixed::On;
        };
        let frac = (*cursor_frames - frame as f64) as f32;
        mix_frame_channels(
            voice.channels,
            |ch| interpolated_deque(&ring.samples, voice.channels, rel0, rel1, frac, ch),
            voice.gain * fade.next_gain(),
            dst,
        );
        *cursor_frames += voice.step;
    }
    Mixed::On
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
    use std::time::Duration;

    use crate::audio::decode::{
        AudioMetadata, WaveformPeaks, decode_for_playback, write_test_mp4, write_test_wav,
    };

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
            streamed: false,
        }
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

        engine.stop();
        assert!(!engine.is_playing());
        assert_eq!(engine.snapshot().position_ms, 0);
    }

    #[gpui_kit::test]
    fn mixer_renders_audio_interpolates_sample_rate_and_stops_at_end(cx: &mut TestAppContext) {
        let mut rising = sample_decoded(100);
        rising.samples = (0_u16..1_600).map(|i| f32::from(i) / 1_600.0).collect();
        let engine = silent(cx);
        engine.set_volume(0.5);
        engine.load(Path::new("/a.wav").into(), &rising, 0, true);

        let mut buf = vec![0.0_f32; 5_000 * 2];
        fill_buffer_f32(&engine.state, &mut buf, 48_000, 2);
        for (frame, heard) in (0_u16..).zip(buf.as_chunks::<2>().0) {
            let source = f32::from(frame) / 3.0;
            let expected = match frame {
                0..32 | 4_800 => continue,
                32..4_800 => source.min(1_599.0) / 1_600.0 * 0.5,
                _ => 0.0,
            };
            for sample in heard {
                assert!((sample - expected).abs() < 1e-4, "{sample} at {frame}");
            }
        }
        assert!(!engine.is_playing());
        assert_eq!(engine.snapshot().position_ms, 100);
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

    const RATE: u32 = 16_000;

    fn feed_of(engine: &AudioEngine) -> Arc<Feed> {
        let guard = engine.state.slot.lock().unwrap();
        let TrackSource::Streamed(stream) = &guard.as_ref().unwrap().source else {
            panic!("expected streamed track");
        };
        Arc::clone(&stream.feed)
    }

    fn hear(engine: &AudioEngine, frames: usize) -> Vec<f32> {
        let feed = feed_of(engine);
        let mut ring = feed.lock();
        while ring.is_seeking() || ring.runs_low() {
            ring = feed.wait(ring);
        }
        drop(ring);
        let mut out = vec![0.0; frames];
        fill_buffer_f32(&engine.state, &mut out, RATE, 1);
        out
    }

    fn loudest(heard: &[f32]) -> f32 {
        heard.iter().fold(0.0, |peak, s| s.abs().max(peak))
    }

    fn quiet_then_loud() -> Vec<i16> {
        [vec![3_277; 8_000], vec![26_214; 8_000]].concat()
    }

    fn streamed(path: &Path) -> DecodedAudio {
        let never = AtomicBool::new(false);
        let decoded = decode_for_playback(path, 16, 4_000, &never).unwrap();
        assert!(decoded.streamed);
        decoded
    }

    fn assert_quiet(heard: &[f32]) {
        assert!((0.09..0.11).contains(&loudest(heard)), "{}", loudest(heard));
    }

    fn assert_loud(heard: &[f32]) {
        assert!((0.79..0.81).contains(&loudest(heard)), "{}", loudest(heard));
    }

    #[gpui_kit::test]
    fn a_streamed_track_plays_seeks_ends_and_loops(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let [wav, mp4, mkv] = ["a.wav", "a.m4a", "a.mkv"].map(|name| dir.path().join(name));
        write_test_wav(&wav, RATE, 1, &quiet_then_loud(), None, None).unwrap();
        write_test_mp4(&mp4, RATE, &quiet_then_loud());
        let pictures = [0, 500].map(|ms| (ms, image::RgbImage::new(16, 16)));
        crate::video::decode::write_test_mkv(&mkv, &pictures, Some(&quiet_then_loud())).unwrap();
        for path in [wav, mp4, mkv] {
            let engine = silent(cx);
            engine.set_volume(1.0);
            engine.load(Arc::from(path.as_path()), &streamed(&path), 0, true);
            assert_quiet(&hear(&engine, 2_000));
            engine.seek_ms(650);
            assert_loud(&hear(&engine, 2_000));
            engine.seek_ms(100);
            assert_quiet(&hear(&engine, 2_000));

            engine.seek_ms(950);
            assert_loud(&hear(&engine, 2_000));
            let ended = engine.snapshot();
            assert_eq!((ended.playing, ended.position_ms), (false, 1_000));
            engine.play();
            assert_eq!(engine.snapshot().position_ms, 0);
            assert_quiet(&hear(&engine, 2_000));

            engine.toggle_loop();
            engine.seek_ms(950);
            assert_loud(&hear(&engine, 2_000));
            assert!(engine.is_playing());
            assert_quiet(&hear(&engine, 2_000));
        }
    }

    #[gpui_kit::test]
    fn a_streamed_track_ends_with_its_sound_and_not_with_its_header(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("a.wav");
        write_test_wav(&wav, RATE, 1, &quiet_then_loud(), None, None).unwrap();
        for claimed_ms in [500, 2_000] {
            let mut decoded = streamed(&wav);
            decoded.metadata.duration_ms = claimed_ms;
            decoded.total_frames = claimed_ms * 16;
            let engine = silent(cx);
            engine.set_volume(1.0);
            engine.load(Arc::from(wav.as_path()), &decoded, 0, true);
            assert_quiet(&hear(&engine, 7_900));
            assert_loud(&hear(&engine, 8_000));
            assert!(engine.is_playing());
            hear(&engine, 200);
            let ended = engine.snapshot();
            assert_eq!(
                (ended.playing, ended.position_ms, ended.duration_ms),
                (false, 1_000, 1_000)
            );
        }
    }

    #[gpui_kit::test]
    fn a_track_whose_length_is_not_known_yet_goes_on_where_it_was_paused(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("a.wav");
        let long: Vec<i16> = std::iter::repeat_n(3_277, 64_000).collect();
        write_test_wav(&wav, RATE, 1, &long, None, None).unwrap();
        let mut decoded = streamed(&wav);
        decoded.metadata.duration_ms = 100;
        decoded.total_frames = 1_600;
        let engine = AudioEngine::new(AudioOutput::System, cx.executor());
        engine.state.device.set(Device::Open);
        engine.load(Arc::from(wav.as_path()), &decoded, 0, true);
        hear(&engine, 4_000);
        assert_eq!(engine.snapshot().duration_ms, 250, "as far as it was heard");
        engine.pause();
        engine.play();
        assert_eq!(engine.snapshot().position_ms, 250);
    }

    #[gpui_kit::test]
    fn a_track_that_states_no_length_plays_to_the_end_of_its_sound(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("a.wav");
        let long = [vec![3_277; 32_000], vec![26_214; 32_000]].concat();
        write_test_wav(&wav, RATE, 1, &long, None, None).unwrap();
        let mut decoded = streamed(&wav);
        decoded.metadata.duration_ms = 0;
        decoded.total_frames = 0;
        let engine = AudioEngine::new(AudioOutput::System, cx.executor());
        engine.state.device.set(Device::Open);
        engine.set_volume(1.0);
        let at = |engine: &AudioEngine| {
            let now = engine.snapshot();
            (now.playing, now.position_ms, now.duration_ms)
        };
        engine.load_one_shot(Arc::from(wav.as_path()), &decoded, 100, true);
        assert_eq!(at(&engine), (true, 100, 0));
        assert_quiet(&hear(&engine, 1_600));
        assert_eq!(at(&engine), (true, 200, 0));
        engine.seek_ms(3_900);
        assert_eq!(at(&engine), (true, 3_900, 0));
        assert_loud(&hear(&engine, 1_500));
        hear(&engine, 200);
        assert_eq!(at(&engine), (false, 4_000, 4_000));
    }

    #[gpui_kit::test]
    fn a_stream_that_failed_plays_again_once_its_file_is_back(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let [wav, away] = ["a.wav", "away.wav"].map(|name| dir.path().join(name));
        let long: Vec<i16> = std::iter::repeat_n(26_214, 64_000).collect();
        write_test_wav(&wav, RATE, 1, &long, None, None).unwrap();
        let decoded = streamed(&wav);
        for retry in [AudioEngine::play, |engine: &AudioEngine| {
            engine.seek_ms(650);
            engine.play();
        }] {
            std::fs::rename(&wav, &away).unwrap();
            let engine = silent(cx);
            engine.set_volume(1.0);
            engine.load(Arc::from(wav.as_path()), &decoded, 600, true);
            assert!(loudest(&hear(&engine, 100)) < 0.01);
            assert!(!engine.is_playing());
            assert_eq!(
                engine.snapshot().error.as_deref(),
                Some("Couldn't read audio")
            );
            assert_eq!(engine.snapshot().position_ms, 600, "its place is kept");
            std::fs::rename(&away, &wav).unwrap();
            retry(&engine);
            for _ in 0..10 {
                assert_loud(&hear(&engine, 4_000));
            }
            assert_eq!(engine.snapshot().error, None);
        }
    }

    #[gpui_kit::test]
    fn no_buffer_is_silent_while_the_track_is_looked_at(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("a.wav");
        write_test_wav(&wav, RATE, 1, &vec![26_214; 64_000], None, None).unwrap();
        let engine = silent(cx);
        engine.set_volume(1.0);
        engine.load(Arc::from(wav.as_path()), &streamed(&wav), 0, true);
        hear(&engine, 100);
        let feed = feed_of(&engine);
        let done = AtomicBool::new(false);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    drop(engine.state.slot.lock().unwrap());
                    drop(feed.lock());
                }
            });
            let mut silent = 0;
            for _ in 0..2_000 {
                let mut out = [0.0; 4];
                fill_buffer_f32(&engine.state, &mut out, RATE, 1);
                silent += usize::from(loudest(&out) < 0.7);
            }
            done.store(true, Ordering::Relaxed);
            assert_eq!(silent, 0, "of 2,000 buffers");
        });
    }

    #[gpui_kit::test]
    fn a_seek_past_the_sound_is_its_end(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("a.wav");
        write_test_wav(&wav, RATE, 1, &quiet_then_loud(), None, None).unwrap();
        let engine = silent(cx);
        engine.set_volume(1.0);
        engine.load(Arc::from(wav.as_path()), &streamed(&wav), 0, true);
        feed_of(&engine).seek(&mut feed_of(&engine).lock(), 99_000);
        hear(&engine, 100);
        engine.seek_ms(0);
        engine.play();
        assert_quiet(&hear(&engine, 2_000));
    }

    #[gpui_kit::test]
    fn a_device_that_comes_back_goes_on_from_where_silence_was(cx: &mut TestAppContext) {
        let mut rising = sample_decoded(1_000);
        rising.samples = (0_u16..16_000).map(|i| f32::from(i) / 16_000.0).collect();
        let engine = silent(cx);
        engine.set_volume(1.0);
        engine.load(Path::new("/a.wav").into(), &rising, 0, true);
        cx.executor().advance_clock(Duration::from_millis(500));
        engine.pause();
        engine.play();
        let mut heard = [0.0; 100];
        fill_buffer_f32(&engine.state, &mut heard, RATE, 1);
        assert!((0.5..0.51).contains(&heard[99]), "{}", heard[99]);
    }

    #[test]
    fn a_lost_device_is_opened_again_and_an_open_one_is_not() {
        let device = OutputDevice::default();
        let now = Instant::now();
        for lost in [Device::Closed, Device::Missing] {
            device.set(lost);
            let gen_id = device.must_open(now).expect("must open");
            assert!(device.must_open(now).is_none(), "it is being opened");
            assert!(device.finish_open(gen_id, true));
            assert!(device.must_open(now).is_none());
        }
        device.set(Device::Closed);
        let stale_gen = device.must_open(now).expect("start slow open");
        assert!(device.expire_opening(now + OUTPUT_OPEN_TIMEOUT));
        assert_eq!(device.get(), Device::Missing);
        assert!(!device.finish_open(stale_gen, true));
        assert_eq!(device.get(), Device::Missing);
        assert!(!device.mark_lost(stale_gen));
        assert!(loses_the_device(ErrorKind::DeviceNotAvailable));
        assert!(loses_the_device(ErrorKind::StreamInvalidated));
        assert!(loses_the_device(ErrorKind::HostUnavailable));
        assert!(loses_the_device(ErrorKind::BackendError));
        assert!(!loses_the_device(ErrorKind::DeviceChanged));
        assert!(!loses_the_device(ErrorKind::RealtimeDenied));
        assert!(!loses_the_device(ErrorKind::Xrun));
    }

    #[gpui_kit::test]
    fn the_device_is_let_go_with_the_last_engine(cx: &mut TestAppContext) {
        let engine = AudioEngine::new(AudioOutput::Silent, cx.executor());
        let (_lost, ends) = engine.stream_end();
        let other = engine.clone();
        drop(engine);
        assert!(ends.try_recv().is_err(), "another view still plays");
        drop(other);
        assert_eq!(ends.try_recv(), Ok(()));
    }

    #[test]
    fn a_decoder_that_panics_fails_and_can_be_tried_again() {
        let feed = Arc::new(Feed::new(0, 1, 16));
        let shared = Arc::clone(&feed);
        let mut reads = 0;
        let decoder = std::thread::spawn(move || {
            serve(&shared, |work| {
                reads += 1;
                assert!(reads > 2, "a damaged file");
                Ok(Chunk {
                    samples: vec![0.0; work.frames].into(),
                    first_frame: work.frame,
                    ended: true,
                })
            });
        });
        let settled = || {
            let mut ring = feed.lock();
            while ring.is_seeking() {
                ring = feed.wait(ring);
            }
            ring.failed()
        };
        assert!(settled());
        feed.seek(&mut feed.lock(), 0);
        assert!(!settled());
        feed.close();
        decoder.join().unwrap();
    }

    #[gpui_kit::test]
    fn a_track_waits_for_the_device_and_plays_in_silence_without_one(cx: &mut TestAppContext) {
        let engine = AudioEngine::new(AudioOutput::System, cx.executor());
        engine.state.device.set(Device::Opening);
        engine.load(Path::new("/a.wav").into(), &sample_decoded(1000), 0, true);
        let position_in_100_ms = |cx: &mut TestAppContext| {
            cx.executor().advance_clock(Duration::from_millis(100));
            let now = engine.snapshot();
            assert!(now.playing);
            now.position_ms
        };
        assert_eq!(position_in_100_ms(cx), 0);
        engine.state.device.set(Device::Missing);
        assert_eq!(engine.snapshot().position_ms, 0);
        assert_eq!(position_in_100_ms(cx), 100);

        let hung = AudioEngine::new(AudioOutput::System, cx.executor());
        assert!(hung.state.device.must_open(hung.now()).is_some());
        hung.load(Path::new("/b.wav").into(), &sample_decoded(1000), 0, true);
        cx.executor().advance_clock(Duration::from_secs(2));
        let snap = hung.snapshot();
        assert_eq!(snap.error.as_deref(), Some("No audio output device"));
        cx.executor().advance_clock(Duration::from_millis(100));
        assert_eq!(hung.snapshot().position_ms, 100);
    }

    #[test]
    fn every_pcm_format_a_device_can_ask_for_is_written() {
        for format in [
            SampleFormat::I8,
            SampleFormat::I16,
            SampleFormat::I24,
            SampleFormat::I32,
            SampleFormat::I64,
            SampleFormat::U8,
            SampleFormat::U16,
            SampleFormat::U24,
            SampleFormat::U32,
            SampleFormat::U64,
            SampleFormat::F32,
            SampleFormat::F64,
        ] {
            assert!(writer_for(format).is_some(), "{format}");
        }
        assert!(writer_for(SampleFormat::DsdU8).is_none());
    }
}
