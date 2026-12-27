//! Bounded-memory cross-platform streaming video playback (`STR-155`, `STR-167`):
//! native pure-Rust `symphonia` + `rust_h264` (H.264/AVC with POC reordering) and
//! MJPEG decoding at full resolution and native frame rate, plus an optional
//! streaming `ffmpeg` pipe fallback for codecs beyond H.264 and MJPEG.

use std::collections::VecDeque;
use std::fmt;
use std::io::{BufRead as _, BufReader, Read as _};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, ensure};
use gpui_kit::RenderImage;
use image::{Frame, ImageFormat, RgbaImage};
use rust_h264::decoder::{ChromaFormat, Decoder as H264Decoder, Frame as H264Frame};
use rust_h264::nal::{NalUnitType, parse_annex_b, parse_avcc};
use symphonia::core::codecs::video::well_known::{self, extra_data};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatReader, SeekMode, SeekTo};
use symphonia::core::packet::Packet;
use symphonia::core::units::{Time, TimeBase, Timestamp};

use super::decode::external::{
    VSYNC_LEGACY, VSYNC_MODE, VSYNC_MODERN, VSYNC_UNKNOWN, local_input, resolve_media_tool,
};
use super::decode::{
    VideoMetadata, apply_rotation, make_h264_decoder, mp4_rotation_degrees, open_container,
    open_video, probe_video_metadata, read_container_info, resize_rgb_max, soundtrack, time_to_ms,
};
use crate::audio::DecodedAudio;

const MAX_STREAM_DIM: u32 = 3840;
const MAX_STREAM_BYTES: usize = 64 * 1024 * 1024;
const MAX_BUFFERED_FRAMES: usize = 48;
const MIN_BUFFERED_FRAMES: usize = 2;
const INITIAL_PREROLL_FRAMES: usize = 6;
const INITIAL_PREROLL_BUDGET: Duration = Duration::from_millis(150);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(12);
const FFMPEG_READ_TIMEOUT: Duration = Duration::from_secs(12);
const WAIT_SLICE: Duration = Duration::from_millis(20);
const REORDER_WINDOW: usize = 8;
const PPM_HEADER_LIMIT: usize = 64;

/// One decoded BGRA8 video frame queued in the streaming ring buffer.
#[derive(Clone)]
pub(crate) struct BufferedFrame {
    pub(crate) timestamp_ms: u64,
    pub(crate) width: u32,
    pub(crate) height: u32,
    bgra: Vec<u8>,
}

impl BufferedFrame {
    pub(crate) fn byte_len(&self) -> usize {
        self.bgra.len()
    }

    pub(crate) fn into_render_image(self) -> Arc<RenderImage> {
        let rgba = RgbaImage::from_raw(self.width, self.height, self.bgra)
            .expect("BGRA frame dimensions match buffer length");
        Arc::new(RenderImage::new(vec![Frame::new(rgba)]))
    }
}

pub(crate) enum FrameLookup {
    Unchanged,
    Ready {
        frame: BufferedFrame,
        generation: u64,
    },
    Pending,
    Failed(String),
}

/// Streaming video playback handle, container metadata, and optional soundtrack.
#[derive(Clone)]
pub(crate) struct VideoPlayback {
    pub(crate) metadata: VideoMetadata,
    pub(crate) stream: Arc<VideoStream>,
    pub(crate) audio: Option<DecodedAudio>,
}

impl PartialEq for VideoPlayback {
    fn eq(&self, other: &Self) -> bool {
        self.metadata == other.metadata
            && Arc::ptr_eq(&self.stream, &other.stream)
            && self.audio == other.audio
    }
}

impl fmt::Debug for VideoPlayback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VideoPlayback")
            .field("metadata", &self.metadata)
            .field("buffered_frames", &self.stream.buffered_count())
            .field("has_audio_decoded", &self.audio.is_some())
            .finish()
    }
}

/// Opens a video for full-resolution, bounded-memory streaming playback.
pub(crate) fn open_video_playback(path: &Path, cancel: &AtomicBool) -> Result<VideoPlayback> {
    ensure!(!cancel.load(Ordering::Relaxed), "Media request cancelled");
    let mut meta = probe_video_metadata(path, cancel)?;
    let rotation = mp4_rotation_degrees(path);
    let stream = VideoStream::open(path, meta.clone(), rotation, 0, cancel)?;
    if (meta.width == 0 || meta.height == 0)
        && let Some((w, h)) = stream.first_frame_size()
    {
        meta.width = w;
        meta.height = h;
    }
    if meta.duration_ms == 0 && stream.has_ended() {
        let seen_ms = stream.max_seen_ms();
        if seen_ms > 0 {
            meta.duration_ms = seen_ms;
        }
    }
    let audio = soundtrack(path, &meta, cancel);
    ensure!(!cancel.load(Ordering::Relaxed), "Media request cancelled");
    Ok(VideoPlayback {
        metadata: meta,
        stream: Arc::new(stream),
        audio,
    })
}

struct StreamRing {
    frames: VecDeque<BufferedFrame>,
    bytes: usize,
    max_frames: usize,
    max_bytes: usize,
    playhead_ms: u64,
    stream_start_ms: u64,
    popped_ts: Option<u64>,
    ended: bool,
    error: Option<String>,
    sought: Option<u64>,
    generation: u64,
    max_seen_ms: u64,
    first_frame_size: Option<(u32, u32)>,
}

impl StreamRing {
    fn new(start_ms: u64, max_frames: usize, max_bytes: usize) -> Self {
        Self {
            frames: VecDeque::with_capacity(max_frames.min(64)),
            bytes: 0,
            max_frames: max_frames.max(MIN_BUFFERED_FRAMES),
            max_bytes: max_bytes.max(1),
            playhead_ms: start_ms,
            stream_start_ms: start_ms,
            popped_ts: None,
            ended: false,
            error: None,
            sought: Some(start_ms),
            generation: 0,
            max_seen_ms: 0,
            first_frame_size: None,
        }
    }

    fn has_room(&self) -> bool {
        self.frames.len() < self.max_frames
            && (self.frames.len() < MIN_BUFFERED_FRAMES || self.bytes < self.max_bytes)
    }

    fn evict_behind_playhead(&mut self) -> bool {
        let mut evicted = false;
        while !self.has_room() && self.frames.len() > 1 {
            let due = self
                .frames
                .partition_point(|f| f.timestamp_ms <= self.playhead_ms);
            if due <= 1 {
                break;
            }
            if self.pop_front().is_some() {
                self.popped_ts = None;
                self.stream_start_ms = self
                    .frames
                    .front()
                    .map_or(self.playhead_ms, |f| f.timestamp_ms);
                evicted = true;
            } else {
                break;
            }
        }
        evicted
    }

    fn push(&mut self, frame: BufferedFrame) {
        self.max_seen_ms = self.max_seen_ms.max(frame.timestamp_ms);
        self.first_frame_size
            .get_or_insert((frame.width, frame.height));
        self.bytes += frame.byte_len();
        self.frames.push_back(frame);
    }

    fn pop_front(&mut self) -> Option<BufferedFrame> {
        let frame = self.frames.pop_front()?;
        self.bytes = self.bytes.saturating_sub(frame.byte_len());
        Some(frame)
    }

    fn clear_for_seek(&mut self, target_ms: u64) -> u64 {
        self.frames.clear();
        self.bytes = 0;
        self.playhead_ms = target_ms;
        self.stream_start_ms = target_ms;
        self.popped_ts = None;
        self.ended = false;
        self.error = None;
        self.sought = Some(target_ms);
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }
}

struct VideoFeed {
    ring: Mutex<StreamRing>,
    changed: Condvar,
    stop: AtomicBool,
    child_gen: AtomicU64,
    read_timeout: Duration,
    active_child: Mutex<Option<Child>>,
}

impl VideoFeed {
    fn new(start_ms: u64, max_frames: usize, max_bytes: usize, read_timeout: Duration) -> Self {
        Self {
            ring: Mutex::new(StreamRing::new(start_ms, max_frames, max_bytes)),
            changed: Condvar::new(),
            stop: AtomicBool::new(false),
            child_gen: AtomicU64::new(0),
            read_timeout,
            active_child: Mutex::new(None),
        }
    }

    fn lock(&self) -> MutexGuard<'_, StreamRing> {
        self.ring.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn is_cancelled(&self, expected_gen: u64) -> bool {
        self.is_stopped() || self.child_gen.load(Ordering::Acquire) != expected_gen
    }

    fn close(&self) {
        let _guard = self.lock();
        self.stop.store(true, Ordering::Release);
        self.kill_active_child();
        self.changed.notify_all();
    }

    fn set_active_child(&self, mut child: Child, expected_gen: u64) -> bool {
        let mut slot = self
            .active_child
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.is_stopped() || self.child_gen.load(Ordering::Acquire) != expected_gen {
            let _killed = child.kill();
            let _waited = child.wait();
            return false;
        }
        if let Some(mut old) = slot.replace(child) {
            let _killed = old.kill();
            let _waited = old.wait();
        }
        true
    }

    fn kill_active_child(&self) {
        let mut slot = self
            .active_child
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(child) = slot.as_mut() {
            let _killed = child.kill();
        }
    }

    fn reap_active_child(&self) {
        let child = self
            .active_child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(mut child) = child {
            let _killed = child.kill();
            let _waited = child.wait();
        }
    }

    fn wait_active_child_status(
        &self,
        expected_gen: u64,
        timeout: Duration,
    ) -> Result<Option<std::process::ExitStatus>> {
        let deadline = Instant::now() + timeout;
        loop {
            if self.is_stopped() || self.child_gen.load(Ordering::Acquire) != expected_gen {
                return Ok(None);
            }
            {
                let mut slot = self
                    .active_child
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let Some(child) = slot.as_mut() else {
                    return Ok(None);
                };
                if let Some(status) = child.try_wait()? {
                    let _ = slot.take();
                    if self.is_stopped() || self.child_gen.load(Ordering::Acquire) != expected_gen {
                        return Ok(None);
                    }
                    return Ok(Some(status));
                }
            }
            if Instant::now() >= deadline {
                self.reap_active_child();
                return Err(anyhow::Error::new(super::ToolTimeout));
            }
            std::thread::park_timeout(
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(WAIT_SLICE),
            );
        }
    }
}

/// Background streaming decoder backed by a bounded ring buffer.
pub(crate) struct VideoStream {
    feed: Arc<VideoFeed>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for VideoStream {
    fn drop(&mut self) {
        self.feed.close();
    }
}

impl VideoStream {
    pub(crate) fn open(
        path: &Path,
        meta: VideoMetadata,
        rotation: u16,
        start_ms: u64,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        Self::open_with_budget(
            path,
            meta,
            rotation,
            start_ms,
            MAX_BUFFERED_FRAMES,
            MAX_STREAM_BYTES,
            cancel,
        )
    }

    fn open_with_budget(
        path: &Path,
        meta: VideoMetadata,
        rotation: u16,
        start_ms: u64,
        max_frames: usize,
        max_bytes: usize,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        let feed = Arc::new(VideoFeed::new(
            start_ms,
            max_frames,
            max_bytes,
            FFMPEG_READ_TIMEOUT,
        ));
        let worker_feed = Arc::clone(&feed);
        let worker_path = path.to_path_buf();
        let handle = std::thread::Builder::new()
            .name("video-stream".to_owned())
            .spawn(move || {
                worker_loop(&worker_feed, |target_ms, prefer_ffmpeg, work_gen| {
                    DecodeBackend::open_initial(
                        &worker_path,
                        &meta,
                        rotation,
                        target_ms,
                        prefer_ffmpeg,
                        work_gen,
                        &worker_feed,
                    )
                });
            })
            .context("spawn video stream worker")?;
        let stream = Self {
            feed,
            worker: Mutex::new(Some(handle)),
        };
        stream.wait_initial_preroll(cancel)?;
        Ok(stream)
    }

    fn wait_initial_preroll(&self, cancel: &AtomicBool) -> Result<()> {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        let mut preroll_deadline: Option<Instant> = None;
        let mut ring = self.feed.lock();
        loop {
            if cancel.load(Ordering::Relaxed) {
                drop(ring);
                self.feed.close();
                anyhow::bail!("Media request cancelled");
            }
            if !ring.frames.is_empty() {
                let target = ring.max_frames.min(INITIAL_PREROLL_FRAMES);
                if ring.frames.len() >= target
                    || ring.ended
                    || ring.error.is_some()
                    || !ring.has_room()
                {
                    return Ok(());
                }
                let stop_at = *preroll_deadline
                    .get_or_insert_with(|| Instant::now() + INITIAL_PREROLL_BUDGET);
                if Instant::now() >= stop_at {
                    return Ok(());
                }
            } else if let Some(err) = ring.error.as_ref() {
                return Err(anyhow!("{err}"));
            } else if ring.ended && ring.sought.is_none() {
                return Err(anyhow!("No decodable video frames"));
            } else if Instant::now() >= deadline {
                drop(ring);
                self.feed.close();
                return Err(anyhow::Error::new(super::ToolTimeout));
            }
            let wait = preroll_deadline.map_or(WAIT_SLICE, |end| {
                end.saturating_duration_since(Instant::now())
                    .min(WAIT_SLICE)
            });
            let (guard, _) = self
                .feed
                .changed
                .wait_timeout(ring, wait)
                .unwrap_or_else(PoisonError::into_inner);
            ring = guard;
        }
    }

    pub(crate) fn close(&self) {
        self.feed.close();
    }

    pub(crate) fn close_and_join(&self) {
        self.feed.close();
        if let Some(handle) = self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _joined = handle.join();
        }
    }

    pub(crate) fn buffered_count(&self) -> usize {
        self.feed.lock().frames.len()
    }

    pub(crate) fn available_frames(&self) -> usize {
        let ring = self.feed.lock();
        ring.frames.len() + usize::from(ring.popped_ts.is_some())
    }

    #[cfg(test)]
    pub(crate) fn buffered_bytes(&self) -> usize {
        self.feed.lock().bytes
    }

    pub(crate) fn max_seen_ms(&self) -> u64 {
        self.feed.lock().max_seen_ms
    }

    pub(crate) fn first_frame_size(&self) -> Option<(u32, u32)> {
        self.feed.lock().first_frame_size
    }

    pub(crate) fn awaiting_frame(&self, position_ms: u64) -> bool {
        let ring = self.feed.lock();
        if ring.ended || ring.error.is_some() {
            return false;
        }
        if ring.sought.is_some() || ring.frames.is_empty() {
            return true;
        }
        ring.frames
            .back()
            .is_some_and(|last| last.timestamp_ms < position_ms)
    }

    pub(crate) fn has_ended(&self) -> bool {
        let ring = self.feed.lock();
        ring.ended && ring.sought.is_none()
    }

    #[cfg(test)]
    pub(crate) fn inject_error_for_test(&self, msg: &str) {
        let mut ring = self.feed.lock();
        ring.error = Some(msg.to_owned());
        self.feed.changed.notify_all();
    }

    #[cfg(test)]
    pub(crate) fn from_test_frames(timestamps_ms: &[u64], ended: bool) -> Self {
        let feed = Arc::new(VideoFeed::new(0, 48, MAX_STREAM_BYTES, FFMPEG_READ_TIMEOUT));
        {
            let mut ring = feed.lock();
            ring.sought = None;
            ring.ended = ended;
            for &ts in timestamps_ms {
                ring.push(BufferedFrame {
                    timestamp_ms: ts,
                    width: 4,
                    height: 4,
                    bgra: vec![255; 4 * 4 * 4],
                });
            }
        }
        Self {
            feed,
            worker: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub(crate) fn push_test_frame(&self, timestamp_ms: u64, ended: bool) {
        let mut ring = self.feed.lock();
        ring.push(BufferedFrame {
            timestamp_ms,
            width: 4,
            height: 4,
            bgra: vec![255; 4 * 4 * 4],
        });
        ring.ended = ended;
        self.feed.changed.notify_all();
    }

    pub(crate) fn seek(&self, target_ms: u64, current_ts: Option<u64>) -> bool {
        let mut ring = self.feed.lock();
        let floor_ms = if ring.popped_ts.is_some() && ring.popped_ts != current_ts {
            ring.frames.front().map_or(u64::MAX, |f| f.timestamp_ms)
        } else {
            ring.stream_start_ms
        };
        let covered = ring.sought.is_none()
            && ring.error.is_none()
            && !ring.frames.is_empty()
            && target_ms >= floor_ms
            && (ring.ended
                || ring
                    .frames
                    .back()
                    .is_some_and(|last| target_ms <= last.timestamp_ms));
        if covered {
            ring.playhead_ms = target_ms;
            if ring.evict_behind_playhead() {
                self.feed.changed.notify_all();
            }
            return false;
        }
        let next_gen = ring.clear_for_seek(target_ms);
        self.feed.child_gen.store(next_gen, Ordering::Release);
        self.feed.kill_active_child();
        self.feed.changed.notify_all();
        true
    }

    pub(crate) fn frame_for(
        &self,
        position_ms: u64,
        current_ts: Option<u64>,
        current_gen: u64,
    ) -> FrameLookup {
        let mut ring = self.feed.lock();
        ring.playhead_ms = position_ms;
        if ring.sought.is_some() {
            return FrameLookup::Pending;
        }
        let generation = ring.generation;
        let last = ring.frames.back().map(|frame| frame.timestamp_ms);
        if let Some(err) = ring.error.as_ref()
            && last.is_none_or(|last| {
                position_ms >= last && current_gen == generation && current_ts == Some(last)
            })
        {
            return FrameLookup::Failed(err.clone());
        }
        if ring.frames.is_empty() {
            return if ring.ended {
                FrameLookup::Unchanged
            } else {
                FrameLookup::Pending
            };
        }
        let due = ring
            .frames
            .partition_point(|frame| frame.timestamp_ms <= position_ms);
        let idx = if due > 0 {
            due - 1
        } else if current_gen != generation || current_ts.is_none() {
            0
        } else {
            return FrameLookup::Unchanged;
        };
        let target_ts = ring.frames[idx].timestamp_ms;
        if current_gen == generation && current_ts == Some(target_ts) {
            if ring.evict_behind_playhead() {
                self.feed.changed.notify_all();
            }
            return FrameLookup::Unchanged;
        }
        let high_pressure = !ring.has_room() || ring.frames[idx].byte_len() >= ring.max_bytes / 4;
        if high_pressure {
            for _ in 0..idx {
                let _skipped = ring.pop_front();
            }
            if let Some(frame) = ring.pop_front() {
                ring.popped_ts = Some(target_ts);
                ring.stream_start_ms = target_ts;
                self.feed.changed.notify_all();
                return FrameLookup::Ready { frame, generation };
            }
            return FrameLookup::Unchanged;
        }
        let frame = ring.frames[idx].clone();
        if ring.popped_ts.take().is_some() {
            ring.stream_start_ms = ring.frames.front().map_or(target_ts, |f| f.timestamp_ms);
        }
        if ring.evict_behind_playhead() {
            self.feed.changed.notify_all();
        }
        FrameLookup::Ready { frame, generation }
    }
}

enum DecodeBackend {
    Mjpeg(MjpegSource),
    H264(Box<H264Source>),
    Ffmpeg(FfmpegSource),
}

impl DecodeBackend {
    fn open_initial(
        path: &Path,
        meta: &VideoMetadata,
        rotation: u16,
        target_ms: u64,
        prefer_ffmpeg: bool,
        work_gen: u64,
        feed: &Arc<VideoFeed>,
    ) -> Result<Self> {
        if !prefer_ffmpeg
            && let Ok(file) = open_video(path)
            && let Ok(mut format) = open_container(path, file)
            && let Ok((_, track_id, params, time_base)) = read_container_info(format.as_mut())
        {
            if params.codec == well_known::CODEC_ID_MJPEG {
                return Ok(Self::Mjpeg(MjpegSource::new(
                    path, format, track_id, time_base, rotation, target_ms,
                )?));
            }
            if params.codec == well_known::CODEC_ID_H264 {
                let avcc = params
                    .extra_data
                    .iter()
                    .find(|e| e.id == extra_data::VIDEO_EXTRA_DATA_ID_AVC_DECODER_CONFIG)
                    .or_else(|| params.extra_data.first())
                    .map(|e| e.data.as_ref());
                return Ok(Self::H264(Box::new(H264Source::new(
                    H264Open {
                        path,
                        format,
                        track_id,
                        avcc_bytes: avcc,
                        time_base,
                        rotation,
                        target_ms,
                    },
                    feed,
                    work_gen,
                )?)));
            }
        }
        Ok(Self::Ffmpeg(FfmpegSource::spawn(
            path, meta, target_ms, work_gen, feed,
        )?))
    }

    fn is_ffmpeg(&self) -> bool {
        matches!(self, Self::Ffmpeg(_))
    }

    fn next_frame(&mut self, feed: &VideoFeed, work_gen: u64) -> Result<Option<BufferedFrame>> {
        match self {
            Self::Mjpeg(src) => src.next_frame(feed, work_gen),
            Self::H264(src) => src.next_frame(feed, work_gen),
            Self::Ffmpeg(src) => src.next_frame(feed, work_gen),
        }
    }
}

fn wait_for_work(feed: &VideoFeed) -> Option<(Option<u64>, u64)> {
    let mut ring = feed.lock();
    loop {
        if feed.is_stopped() {
            return None;
        }
        if let Some(target_ms) = ring.sought {
            return Some((Some(target_ms), ring.generation));
        }
        if !ring.ended && ring.error.is_none() {
            let _evicted = ring.evict_behind_playhead();
            if ring.has_room() {
                return Some((None, ring.generation));
            }
        }
        ring = feed
            .changed
            .wait(ring)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

fn stream_error_message(err: &anyhow::Error) -> String {
    if err.downcast_ref::<super::ToolTimeout>().is_some() {
        "Video decoding timed out".to_owned()
    } else {
        "Video playback interrupted".to_owned()
    }
}

fn or_its_panic<T>(decode: impl FnOnce() -> Result<T>) -> Result<T> {
    catch_unwind(AssertUnwindSafe(decode))
        .unwrap_or_else(|_| Err(anyhow!("The decoder failed on this file")))
}

fn worker_loop(feed: &VideoFeed, open: impl Fn(u64, bool, u64) -> Result<DecodeBackend>) {
    let mut backend: Option<DecodeBackend> = None;
    let mut prefer_ffmpeg = false;
    let mut ever_emitted = false;
    let mut last_seek_ms = 0u64;

    while let Some((work_seek, work_gen)) = wait_for_work(feed) {
        if let Some(target_ms) = work_seek {
            last_seek_ms = target_ms;
            backend = None;
            feed.reap_active_child();
            if feed.is_stopped() {
                return;
            }
            let opened = or_its_panic(|| open(target_ms, prefer_ffmpeg, work_gen));
            let mut ring = feed.lock();
            if ring.generation != work_gen {
                drop(ring);
                drop(opened);
                feed.reap_active_child();
                continue;
            }
            ring.sought = None;
            match opened {
                Ok(src) => backend = Some(src),
                Err(err) => {
                    ring.error = Some(stream_error_message(&err));
                    feed.changed.notify_all();
                }
            }
            continue;
        }

        let next = match backend.as_mut() {
            Some(src) => or_its_panic(|| src.next_frame(feed, work_gen)),
            None => Err(anyhow!("decoder not initialized")),
        };
        if feed.is_stopped() {
            break;
        }
        if feed.is_cancelled(work_gen) {
            continue;
        }

        let fallback_needed = !ever_emitted
            && !prefer_ffmpeg
            && backend.as_ref().is_some_and(|src| !src.is_ffmpeg())
            && matches!(next, Ok(None) | Err(_));
        if fallback_needed {
            backend = None;
            feed.reap_active_child();
            prefer_ffmpeg = true;
            if let Ok(src) = or_its_panic(|| open(last_seek_ms, true, work_gen)) {
                backend = Some(src);
                continue;
            }
        }

        let mut ring = feed.lock();
        if ring.generation != work_gen {
            continue;
        }
        match next {
            Ok(Some(frame)) => {
                ever_emitted = true;
                ring.push(frame);
                feed.changed.notify_all();
            }
            Ok(None) => {
                ring.ended = true;
                drop(ring);
                backend = None;
                feed.reap_active_child();
                feed.changed.notify_all();
            }
            Err(err) => {
                ring.error = Some(stream_error_message(&err));
                drop(ring);
                backend = None;
                feed.reap_active_child();
                feed.changed.notify_all();
            }
        }
    }
    drop(backend);
    feed.reap_active_child();
}

fn next_container_packet(format: &mut dyn FormatReader) -> Result<Option<Packet>> {
    match format.next_packet() {
        Ok(packet) => Ok(packet),
        Err(SymphoniaError::IoError(err)) if err.kind() != std::io::ErrorKind::UnexpectedEof => {
            Err(err.into())
        }
        Err(_) => Ok(None),
    }
}

struct MjpegSource {
    format: Box<dyn FormatReader>,
    track_id: u32,
    time_base: Option<TimeBase>,
    rotation: u16,
    packet_idx: u64,
    skip_until_ms: Option<u64>,
    last_before: Option<(u64, Box<[u8]>)>,
    pending_after: Option<(u64, Box<[u8]>)>,
    eof: bool,
}

impl MjpegSource {
    fn new(
        path: &Path,
        mut format: Box<dyn FormatReader>,
        track_id: u32,
        time_base: Option<TimeBase>,
        rotation: u16,
        target_ms: u64,
    ) -> Result<Self> {
        let mut skip_until_ms = None;
        if target_ms > 0 {
            let sought = format.seek(
                SeekMode::Coarse,
                SeekTo::Time {
                    time: Time::from_millis_u64(target_ms),
                    track_id: Some(track_id),
                },
            );
            let landed_after = sought.ok().and_then(|s| {
                let tb = time_base?;
                let actual = time_to_ms(tb.calc_time_saturating(s.actual_ts));
                Some(actual > target_ms)
            });
            if landed_after != Some(false) {
                let file = open_video(path)?;
                format = open_container(path, file)?;
            }
            skip_until_ms = Some(target_ms);
        }
        Ok(Self {
            format,
            track_id,
            time_base,
            rotation,
            packet_idx: 0,
            skip_until_ms,
            last_before: None,
            pending_after: None,
            eof: false,
        })
    }

    fn decode_jpeg(&self, timestamp_ms: u64, data: &[u8]) -> Option<BufferedFrame> {
        let img = image::load_from_memory_with_format(data, ImageFormat::Jpeg).ok()?;
        let mut rgb = resize_rgb_max(img.into_rgb8(), MAX_STREAM_DIM);
        if self.rotation != 0 {
            rgb = apply_rotation(rgb, self.rotation);
        }
        Some(rgb_into_buffered_frame(timestamp_ms, &rgb))
    }

    fn next_frame(&mut self, feed: &VideoFeed, work_gen: u64) -> Result<Option<BufferedFrame>> {
        if let Some((ts, data)) = self.pending_after.take()
            && let Some(frame) = self.decode_jpeg(ts, &data)
        {
            return Ok(Some(frame));
        }
        while !self.eof && !feed.is_cancelled(work_gen) {
            let Some(packet) = next_container_packet(self.format.as_mut())? else {
                self.eof = true;
                break;
            };
            if packet.track_id != self.track_id {
                continue;
            }
            let ts_ms = self
                .time_base
                .map_or(self.packet_idx.saturating_mul(33), |tb| {
                    time_to_ms(tb.calc_time_saturating(packet.pts))
                });
            self.packet_idx += 1;
            if let Some(target) = self.skip_until_ms {
                if ts_ms < target {
                    self.last_before = Some((ts_ms, packet.data));
                    continue;
                }
                self.skip_until_ms = None;
                if ts_ms > target
                    && let Some((prev_ts, prev_data)) = self.last_before.take()
                {
                    self.pending_after = Some((ts_ms, packet.data));
                    if let Some(frame) = self.decode_jpeg(prev_ts, &prev_data) {
                        return Ok(Some(frame));
                    }
                    if let Some((next_ts, next_data)) = self.pending_after.take()
                        && let Some(frame) = self.decode_jpeg(next_ts, &next_data)
                    {
                        return Ok(Some(frame));
                    }
                    continue;
                }
                self.last_before = None;
            }
            if let Some(frame) = self.decode_jpeg(ts_ms, &packet.data) {
                return Ok(Some(frame));
            }
        }
        if !feed.is_cancelled(work_gen)
            && self.skip_until_ms.take().is_some()
            && let Some((prev_ts, prev_data)) = self.last_before.take()
        {
            return Ok(self.decode_jpeg(prev_ts, &prev_data));
        }
        Ok(None)
    }
}

struct H264Open<'a> {
    path: &'a Path,
    format: Box<dyn FormatReader>,
    track_id: u32,
    avcc_bytes: Option<&'a [u8]>,
    time_base: Option<TimeBase>,
    rotation: u16,
    target_ms: u64,
}

fn packet_has_idr(data: &[u8], length_size: Option<usize>) -> bool {
    let nals = if let Some(ls) = length_size {
        parse_avcc(data, ls)
    } else {
        parse_annex_b(data)
    };
    nals.iter()
        .any(|nal| nal.nal_unit_type == NalUnitType::SliceIdr)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal IDR seek helper keeps track parameters and cancellation handle explicit"
)]
fn seek_to_preceding_idr(
    path: &Path,
    format: &mut Box<dyn FormatReader>,
    track_id: u32,
    length_size: Option<usize>,
    time_base: Option<TimeBase>,
    target_ms: u64,
    feed: &VideoFeed,
    work_gen: u64,
) -> Result<(Option<Packet>, bool)> {
    let Some(tb) = time_base else {
        let file = open_video(path)?;
        *format = open_container(path, file)?;
        return Ok((None, true));
    };
    if format
        .seek(
            SeekMode::Coarse,
            SeekTo::Time {
                time: Time::from_millis_u64(target_ms),
                track_id: Some(track_id),
            },
        )
        .is_ok()
    {
        while !feed.is_cancelled(work_gen) {
            let Ok(Some(pkt)) = format.next_packet() else {
                break;
            };
            if pkt.track_id != track_id {
                continue;
            }
            let ts = time_to_ms(tb.calc_time_saturating(pkt.pts));
            if ts <= target_ms && packet_has_idr(&pkt.data, length_size) {
                return Ok((Some(pkt), true));
            }
            break;
        }
    }

    let mut upper_ms = target_ms;
    let mut backoff_ms = 2_000u64;
    let mut best_idr: Option<Timestamp> = None;

    loop {
        if feed.is_cancelled(work_gen) {
            return Ok((None, true));
        }
        let probe_ms = upper_ms.saturating_sub(backoff_ms);
        let sought_ok = if probe_ms == 0 {
            let file = open_video(path)?;
            *format = open_container(path, file)?;
            true
        } else {
            format
                .seek(
                    SeekMode::Coarse,
                    SeekTo::Time {
                        time: Time::from_millis_u64(probe_ms),
                        track_id: Some(track_id),
                    },
                )
                .is_ok()
        };
        if sought_ok {
            let mut saw_track_packet = false;
            while !feed.is_cancelled(work_gen) {
                let Ok(Some(pkt)) = format.next_packet() else {
                    break;
                };
                if pkt.track_id != track_id {
                    continue;
                }
                let ts = time_to_ms(tb.calc_time_saturating(pkt.pts));
                if ts > upper_ms && saw_track_packet {
                    break;
                }
                saw_track_packet = true;
                if ts <= target_ms && packet_has_idr(&pkt.data, length_size) {
                    best_idr = Some(pkt.pts);
                }
            }
        }
        if feed.is_cancelled(work_gen) {
            return Ok((None, true));
        }
        if let Some(idr_pts) = best_idr {
            if format
                .seek(
                    SeekMode::Coarse,
                    SeekTo::Timestamp {
                        ts: idr_pts,
                        track_id,
                    },
                )
                .is_ok()
            {
                return Ok((None, false));
            }
            let file = open_video(path)?;
            *format = open_container(path, file)?;
            return Ok((None, true));
        }
        if probe_ms == 0 {
            let file = open_video(path)?;
            *format = open_container(path, file)?;
            return Ok((None, true));
        }
        upper_ms = probe_ms.saturating_add(50);
        backoff_ms = backoff_ms.saturating_mul(2);
    }
}

struct PendingH264 {
    poc: i32,
    frame: H264Frame,
}

struct H264Source {
    format: Box<dyn FormatReader>,
    peeked: Option<Packet>,
    track_id: u32,
    time_base: Option<TimeBase>,
    decoder: H264Decoder,
    length_size: Option<usize>,
    rotation: u16,
    seen_idr: bool,
    prev_ts: Option<u64>,
    last_emitted_ts: u64,
    packets_read: u64,
    reorder: Vec<PendingH264>,
    reorder_ts: Vec<u64>,
    ready: VecDeque<BufferedFrame>,
    skip_until_ms: Option<u64>,
    last_skipped: Option<(u64, H264Frame)>,
    eof: bool,
}

impl H264Source {
    fn new(open: H264Open<'_>, feed: &VideoFeed, work_gen: u64) -> Result<Self> {
        let H264Open {
            path,
            mut format,
            track_id,
            avcc_bytes,
            time_base,
            rotation,
            target_ms,
        } = open;
        let (decoder, length_size) = make_h264_decoder(avcc_bytes);
        let (peeked, seen_idr, skip_until_ms) = if target_ms > 0 {
            let (peeked, seen_idr) = seek_to_preceding_idr(
                path,
                &mut format,
                track_id,
                length_size,
                time_base,
                target_ms,
                feed,
                work_gen,
            )?;
            (peeked, seen_idr, Some(target_ms))
        } else {
            (None, true, None)
        };
        Ok(Self {
            format,
            peeked,
            track_id,
            time_base,
            decoder,
            length_size,
            rotation,
            seen_idr,
            prev_ts: None,
            last_emitted_ts: 0,
            packets_read: 0,
            reorder: Vec::new(),
            reorder_ts: Vec::new(),
            ready: VecDeque::new(),
            skip_until_ms,
            last_skipped: None,
            eof: false,
        })
    }

    fn emit_decoded(&mut self, frame: H264Frame, raw_ts: u64) {
        let ts_ms = raw_ts.max(self.last_emitted_ts);
        self.last_emitted_ts = ts_ms;
        if let Some(target) = self.skip_until_ms {
            if ts_ms < target {
                self.last_skipped = Some((ts_ms, frame));
                return;
            }
            self.skip_until_ms = None;
            if ts_ms > target
                && let Some((prev_ts, prev_frame)) = self.last_skipped.take()
            {
                self.ready.push_back(yuv_frame_to_bgra(
                    &prev_frame,
                    prev_ts,
                    MAX_STREAM_DIM,
                    self.rotation,
                ));
            }
            self.last_skipped = None;
        }
        self.ready.push_back(yuv_frame_to_bgra(
            &frame,
            ts_ms,
            MAX_STREAM_DIM,
            self.rotation,
        ));
    }

    fn push_decoded(&mut self, frame: H264Frame, fallback_ts: u64) {
        self.reorder.push(PendingH264 {
            poc: frame.pic_order_cnt,
            frame,
        });
        self.reorder_ts.push(self.prev_ts.unwrap_or(fallback_ts));
    }

    fn flush_all_reorder(&mut self) {
        self.reorder.sort_by_key(|entry| entry.poc);
        self.reorder_ts.sort_unstable();
        let drained = std::mem::take(&mut self.reorder);
        let timestamps = std::mem::take(&mut self.reorder_ts);
        let mut ts_iter = timestamps.into_iter();
        for entry in drained {
            let ts = ts_iter.next().unwrap_or(self.last_emitted_ts);
            self.emit_decoded(entry.frame, ts);
        }
    }

    fn pop_lowest_poc(&mut self) {
        if let Some((idx, _)) = self
            .reorder
            .iter()
            .enumerate()
            .min_by_key(|(_, entry)| entry.poc)
        {
            let entry = self.reorder.remove(idx);
            let ts = if let Some((ts_idx, _)) = self
                .reorder_ts
                .iter()
                .enumerate()
                .min_by_key(|(_, ts)| **ts)
            {
                self.reorder_ts.remove(ts_idx)
            } else {
                self.last_emitted_ts
            };
            self.emit_decoded(entry.frame, ts);
        }
    }

    fn next_frame(&mut self, feed: &VideoFeed, work_gen: u64) -> Result<Option<BufferedFrame>> {
        loop {
            if let Some(frame) = self.ready.pop_front() {
                return Ok(Some(frame));
            }
            if self.eof || feed.is_cancelled(work_gen) {
                return Ok(None);
            }
            let packet = if let Some(pkt) = self.peeked.take() {
                pkt
            } else {
                let Some(pkt) = next_container_packet(self.format.as_mut())? else {
                    self.eof = true;
                    if let Some(frame) = self.decoder.flush() {
                        self.push_decoded(frame, self.last_emitted_ts);
                    }
                    self.flush_all_reorder();
                    if self.skip_until_ms.take().is_some()
                        && let Some((ts, frame)) = self.last_skipped.take()
                    {
                        self.ready.push_back(yuv_frame_to_bgra(
                            &frame,
                            ts,
                            MAX_STREAM_DIM,
                            self.rotation,
                        ));
                    }
                    continue;
                };
                pkt
            };
            if packet.track_id != self.track_id {
                continue;
            }
            let ts_ms = self
                .time_base
                .map_or(self.packets_read.saturating_mul(33), |tb| {
                    time_to_ms(tb.calc_time_saturating(packet.pts))
                });
            self.packets_read += 1;
            let nals = if let Some(ls) = self.length_size {
                parse_avcc(&packet.data, ls)
            } else {
                parse_annex_b(&packet.data)
            };
            let mut fed_slice = false;
            for nal in &nals {
                let is_idr = nal.nal_unit_type == NalUnitType::SliceIdr;
                if is_idr {
                    self.seen_idr = true;
                }
                if !self.seen_idr
                    && !matches!(
                        nal.nal_unit_type,
                        NalUnitType::Sps | NalUnitType::Pps | NalUnitType::Sei
                    )
                {
                    continue;
                }
                if matches!(
                    nal.nal_unit_type,
                    NalUnitType::Slice
                        | NalUnitType::SliceIdr
                        | NalUnitType::SliceDataA
                        | NalUnitType::SliceDataB
                        | NalUnitType::SliceDataC
                ) {
                    fed_slice = true;
                }
                if let Ok(Some(frame)) = self.decoder.decode_nal(nal) {
                    self.push_decoded(frame, ts_ms);
                    if !is_idr {
                        while self.reorder.len() > REORDER_WINDOW {
                            self.pop_lowest_poc();
                        }
                    }
                }
                if is_idr && !self.reorder.is_empty() {
                    self.flush_all_reorder();
                }
            }
            if fed_slice {
                self.prev_ts = Some(ts_ms);
            }
        }
    }
}

struct WatchdogState {
    armed: Option<Instant>,
    shutdown: bool,
}

struct FfmpegWatchdog {
    state: Arc<(Mutex<WatchdogState>, Condvar)>,
    timed_out: Arc<AtomicBool>,
    timeout: Duration,
    thread: Option<JoinHandle<()>>,
}

impl FfmpegWatchdog {
    fn new(feed: Arc<VideoFeed>, timeout: Duration) -> Result<Self> {
        let state = Arc::new((
            Mutex::new(WatchdogState {
                armed: None,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let timed_out = Arc::new(AtomicBool::new(false));
        let bg_state = Arc::clone(&state);
        let bg_timed_out = Arc::clone(&timed_out);
        let thread = std::thread::Builder::new()
            .name("video-ffmpeg-watchdog".to_owned())
            .spawn(move || {
                let (lock, cv) = &*bg_state;
                let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                loop {
                    if guard.shutdown {
                        return;
                    }
                    let Some(deadline) = guard.armed else {
                        guard = cv.wait(guard).unwrap_or_else(PoisonError::into_inner);
                        continue;
                    };
                    let now = Instant::now();
                    if now >= deadline {
                        guard.armed = None;
                        bg_timed_out.store(true, Ordering::Release);
                        drop(guard);
                        feed.kill_active_child();
                        guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                        continue;
                    }
                    let (next, _) = cv
                        .wait_timeout(guard, deadline.saturating_duration_since(now))
                        .unwrap_or_else(PoisonError::into_inner);
                    guard = next;
                }
            })
            .context("spawn ffmpeg read watchdog")?;
        Ok(Self {
            state,
            timed_out,
            timeout,
            thread: Some(thread),
        })
    }

    fn arm(&self) {
        let (lock, cv) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        guard.armed = Some(Instant::now() + self.timeout);
        cv.notify_all();
    }

    fn disarm(&self) {
        let (lock, cv) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        guard.armed = None;
        cv.notify_all();
    }

    fn timed_out(&self) -> bool {
        self.timed_out.load(Ordering::Acquire)
    }
}

impl Drop for FfmpegWatchdog {
    fn drop(&mut self) {
        let (lock, cv) = &*self.state;
        {
            let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
            guard.shutdown = true;
            guard.armed = None;
            cv.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _joined = handle.join();
        }
    }
}

struct FfmpegSource {
    path: PathBuf,
    fps: f32,
    start_ms: u64,
    frame_index: u64,
    legacy_vsync: bool,
    reader: BufReader<ChildStdout>,
    rgb_scratch: Vec<u8>,
    watchdog: FfmpegWatchdog,
    skip_until_ms: Option<u64>,
    last_skipped: Option<BufferedFrame>,
    pending: Option<BufferedFrame>,
    eof: bool,
}

impl FfmpegSource {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "positive clamped fps produces a small positive frame duration in ms"
    )]
    fn spawn(
        path: &Path,
        meta: &VideoMetadata,
        target_ms: u64,
        work_gen: u64,
        feed: &Arc<VideoFeed>,
    ) -> Result<Self> {
        let fps = meta
            .fps
            .filter(|f| f.is_finite() && *f >= 1.0)
            .unwrap_or(30.0)
            .clamp(1.0, 60.0);
        let tail_pad = 250u64.max(((1000.0 / f64::from(fps)).ceil() as u64).saturating_mul(2));
        let start_ms =
            if meta.duration_ms > 0 && target_ms >= meta.duration_ms.saturating_sub(tail_pad) {
                meta.duration_ms.saturating_sub(tail_pad)
            } else {
                target_ms
            };
        let skip_until_ms = (start_ms < target_ms).then_some(target_ms);
        let legacy = VSYNC_MODE.load(Ordering::Relaxed) == VSYNC_LEGACY;
        let watchdog = FfmpegWatchdog::new(Arc::clone(feed), feed.read_timeout)?;
        let reader = Self::spawn_process(path, fps, start_ms, legacy, work_gen, feed)?;
        Ok(Self {
            path: path.to_path_buf(),
            fps,
            start_ms,
            frame_index: 0,
            legacy_vsync: legacy,
            reader,
            rgb_scratch: Vec::new(),
            watchdog,
            skip_until_ms,
            last_skipped: None,
            pending: None,
            eof: false,
        })
    }

    fn spawn_process(
        path: &Path,
        fps: f32,
        start_ms: u64,
        legacy_vsync: bool,
        work_gen: u64,
        feed: &VideoFeed,
    ) -> Result<BufReader<ChildStdout>> {
        let mut cmd = Command::new(resolve_media_tool("ffmpeg"));
        cmd.args(["-nostdin", "-hide_banner", "-loglevel", "error"]);
        if start_ms > 0 {
            cmd.args([
                "-ss",
                &format!("{}.{:03}", start_ms / 1000, start_ms % 1000),
            ]);
        }
        local_input(&mut cmd, path)?;
        let scale = format!(
            "scale='min({MAX_STREAM_DIM},iw)':'min({MAX_STREAM_DIM},ih)':force_original_aspect_ratio=decrease"
        );
        let sync_flag = if legacy_vsync { "-vsync" } else { "-fps_mode" };
        cmd.args([
            "-map",
            "0:v:0",
            "-vf",
            &scale,
            "-r",
            &format!("{fps:.3}"),
            sync_flag,
            "cfr",
            "-f",
            "image2pipe",
            "-c:v",
            "ppm",
            "-pix_fmt",
            "rgb24",
            "pipe:1",
        ]);
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(
            &mut cmd,
            crate::video::decode::external::CREATE_NO_WINDOW,
        );
        let mut child = cmd
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .context("spawn streaming ffmpeg")?;
        let stdout = child.stdout.take().context("missing ffmpeg stdout pipe")?;
        ensure!(
            feed.set_active_child(child, work_gen),
            "video stream cancelled during ffmpeg spawn"
        );
        Ok(BufReader::with_capacity(256 * 1024, stdout))
    }

    fn read_ppm_frame(&mut self) -> Result<Option<(u32, u32)>> {
        let mut magic = [0u8; 3];
        match self.reader.read_exact(&mut magic) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(err) => return Err(err.into()),
        }
        ensure!(&magic == b"P6\n", "invalid PPM header");
        let mut dims_line = Vec::with_capacity(32);
        let read_dims = self
            .reader
            .by_ref()
            .take(PPM_HEADER_LIMIT as u64)
            .read_until(b'\n', &mut dims_line)?;
        ensure!(
            read_dims > 0 && dims_line.ends_with(b"\n"),
            "truncated PPM dimensions"
        );
        let dims_str = std::str::from_utf8(&dims_line)?.trim();
        let (w_str, h_str) = dims_str
            .split_once(' ')
            .context("malformed PPM dimensions")?;
        let (width, height) = (w_str.parse::<u32>()?, h_str.parse::<u32>()?);
        ensure!(
            (1..=MAX_STREAM_DIM).contains(&width) && (1..=MAX_STREAM_DIM).contains(&height),
            "PPM frame dimensions exceed stream limit"
        );
        let mut depth = [0u8; 4];
        self.reader.read_exact(&mut depth)?;
        ensure!(&depth == b"255\n", "unsupported PPM depth");
        let rgb_len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(3))
            .context("PPM frame size overflow")?;
        self.rgb_scratch.resize(rgb_len, 0);
        self.reader.read_exact(&mut self.rgb_scratch)?;
        Ok(Some((width, height)))
    }

    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "cfr frame index multiplied by positive frame period in ms"
    )]
    fn timestamp_for_index(&self, index: u64) -> u64 {
        let offset = (index as f64 * 1000.0 / f64::from(self.fps)).round() as u64;
        self.start_ms.saturating_add(offset)
    }

    fn read_ppm_frame_timed(&mut self) -> Result<Option<(u32, u32)>> {
        self.watchdog.arm();
        let result = self.read_ppm_frame();
        self.watchdog.disarm();
        if self.watchdog.timed_out() {
            return Err(anyhow::Error::new(super::ToolTimeout));
        }
        result
    }

    fn check_eof_status(&self, feed: &VideoFeed, work_gen: u64) -> Result<()> {
        if let Some(status) = feed.wait_active_child_status(work_gen, self.watchdog.timeout)? {
            ensure!(status.success(), "ffmpeg exited with {status}");
        }
        Ok(())
    }

    fn next_raw_frame(&mut self, feed: &VideoFeed, work_gen: u64) -> Result<Option<BufferedFrame>> {
        if feed.is_cancelled(work_gen) {
            return Ok(None);
        }
        let mut dims = match self.read_ppm_frame_timed() {
            Ok(Some(dims)) => {
                if VSYNC_MODE.load(Ordering::Relaxed) == VSYNC_UNKNOWN {
                    VSYNC_MODE.store(
                        if self.legacy_vsync {
                            VSYNC_LEGACY
                        } else {
                            VSYNC_MODERN
                        },
                        Ordering::Relaxed,
                    );
                }
                Some(dims)
            }
            Ok(None)
                if self.frame_index == 0
                    && !self.legacy_vsync
                    && !self.watchdog.timed_out()
                    && VSYNC_MODE.load(Ordering::Relaxed) == VSYNC_UNKNOWN
                    && !feed.is_cancelled(work_gen) =>
            {
                feed.reap_active_child();
                self.legacy_vsync = true;
                self.reader =
                    Self::spawn_process(&self.path, self.fps, self.start_ms, true, work_gen, feed)?;
                let retried = self.read_ppm_frame_timed()?;
                if retried.is_some() {
                    VSYNC_MODE.store(VSYNC_LEGACY, Ordering::Relaxed);
                }
                retried
            }
            Ok(None) => None,
            Err(err) => return Err(err),
        };
        if dims.is_none() {
            self.check_eof_status(feed, work_gen)?;
        }
        if dims.is_none()
            && self.frame_index == 0
            && self.start_ms > 0
            && !self.watchdog.timed_out()
            && !feed.is_cancelled(work_gen)
        {
            self.skip_until_ms.get_or_insert(self.start_ms);
            let mut backoff = 1_000u64;
            while self.start_ms > 0 && !feed.is_cancelled(work_gen) {
                feed.reap_active_child();
                self.start_ms = self.start_ms.saturating_sub(backoff);
                self.reader = Self::spawn_process(
                    &self.path,
                    self.fps,
                    self.start_ms,
                    self.legacy_vsync,
                    work_gen,
                    feed,
                )?;
                let retried = self.read_ppm_frame_timed()?;
                if retried.is_some() {
                    dims = retried;
                    break;
                }
                self.check_eof_status(feed, work_gen)?;
                backoff = backoff.saturating_mul(2);
            }
        }
        let Some((width, height)) = dims else {
            return Ok(None);
        };
        let ts_ms = self.timestamp_for_index(self.frame_index);
        self.frame_index += 1;
        let mut bgra = Vec::with_capacity((width as usize) * (height as usize) * 4);
        for rgb in self.rgb_scratch.as_chunks::<3>().0 {
            bgra.extend_from_slice(&[rgb[2], rgb[1], rgb[0], 255]);
        }
        Ok(Some(BufferedFrame {
            timestamp_ms: ts_ms,
            width,
            height,
            bgra,
        }))
    }

    fn next_frame(&mut self, feed: &VideoFeed, work_gen: u64) -> Result<Option<BufferedFrame>> {
        if let Some(frame) = self.pending.take() {
            return Ok(Some(frame));
        }
        if self.eof || feed.is_cancelled(work_gen) {
            return Ok(None);
        }
        loop {
            let Some(frame) = self.next_raw_frame(feed, work_gen)? else {
                self.eof = true;
                if self.skip_until_ms.take().is_some()
                    && let Some(last) = self.last_skipped.take()
                {
                    return Ok(Some(last));
                }
                return Ok(None);
            };
            if let Some(target) = self.skip_until_ms {
                if frame.timestamp_ms < target {
                    self.last_skipped = Some(frame);
                    continue;
                }
                self.skip_until_ms = None;
                if frame.timestamp_ms > target
                    && let Some(prev) = self.last_skipped.take()
                {
                    self.pending = Some(frame);
                    return Ok(Some(prev));
                }
                self.last_skipped = None;
            }
            return Ok(Some(frame));
        }
    }
}

fn rgb_into_buffered_frame(timestamp_ms: u64, rgb: &image::RgbImage) -> BufferedFrame {
    let (width, height) = rgb.dimensions();
    let mut bgra = Vec::with_capacity((width as usize) * (height as usize) * 4);
    for px in rgb.pixels() {
        bgra.extend_from_slice(&[px[2], px[1], px[0], 255]);
    }
    BufferedFrame {
        timestamp_ms,
        width,
        height,
        bgra,
    }
}

#[expect(
    clippy::cast_sign_loss,
    clippy::cast_possible_truncation,
    reason = "clamped 0..=255 BGRA channels and bounded display dimensions"
)]
fn yuv_frame_to_bgra(
    frame: &H264Frame,
    timestamp_ms: u64,
    max_dim: u32,
    rotation: u16,
) -> BufferedFrame {
    let src_w = frame.width;
    let src_h = frame.height;
    let (dst_w, dst_h) = if src_w == 0 || src_h == 0 {
        (1, 1)
    } else if max_dim == 0 || (src_w <= max_dim && src_h <= max_dim) {
        (src_w, src_h)
    } else {
        let scale = f64::from(max_dim) / f64::from(src_w.max(src_h));
        (
            ((f64::from(src_w) * scale).round() as u32).max(1),
            ((f64::from(src_h) * scale).round() as u32).max(1),
        )
    };
    let (out_w, out_h) = if matches!(rotation, 90 | 270) {
        (dst_h, dst_w)
    } else {
        (dst_w, dst_h)
    };
    let (src_width, src_height) = (src_w as usize, src_h as usize);
    let (dst_width, dst_height) = (dst_w as usize, dst_h as usize);
    let out_width = out_w as usize;
    let mut bgra = vec![0u8; out_width.saturating_mul(out_h as usize).saturating_mul(4)];
    let bps = frame.bytes_per_sample();
    if src_width == 0
        || src_height == 0
        || frame.y.len() < src_width.saturating_mul(src_height).saturating_mul(bps)
    {
        return BufferedFrame {
            timestamp_ms,
            width: out_w,
            height: out_h,
            bgra,
        };
    }
    let chroma_w = frame.chroma_width() as usize;
    let chroma_h = frame.chroma_height() as usize;
    let chroma_bytes = chroma_w.saturating_mul(chroma_h).saturating_mul(bps);
    let has_chroma = chroma_w > 0
        && chroma_h > 0
        && frame.u.len() >= chroma_bytes
        && frame.v.len() >= chroma_bytes;
    let shift_y = usize::from(frame.chroma_format == ChromaFormat::Yuv420);
    let bit_shift = frame.bit_depth.saturating_sub(8);
    let scaled = dst_width != src_width || dst_height != src_height;

    for dst_row in 0..dst_height {
        let src_row = if scaled {
            (((dst_row * 2 + 1) * src_height) / (dst_height * 2)).min(src_height - 1)
        } else {
            dst_row
        };
        let chroma_row = if has_chroma {
            (src_row >> shift_y).min(chroma_h - 1) * chroma_w
        } else {
            0
        };
        let luma_row = src_row * src_width;
        for dst_col in 0..dst_width {
            let src_col = if scaled {
                (((dst_col * 2 + 1) * src_width) / (dst_width * 2)).min(src_width - 1)
            } else {
                dst_col
            };
            let luma_sample = i32::from(frame.sample(&frame.y, luma_row + src_col) >> bit_shift);
            let (blue_diff, red_diff) = if has_chroma {
                let chroma_col = (src_col >> 1).min(chroma_w - 1);
                (
                    i32::from(frame.sample(&frame.u, chroma_row + chroma_col) >> bit_shift),
                    i32::from(frame.sample(&frame.v, chroma_row + chroma_col) >> bit_shift),
                )
            } else {
                (128, 128)
            };
            let luma = (luma_sample - 16).max(0);
            let chroma_u = blue_diff - 128;
            let chroma_v = red_diff - 128;
            let red = ((298 * luma + 459 * chroma_v + 128) >> 8).clamp(0, 255) as u8;
            let green =
                ((298 * luma - 55 * chroma_u - 136 * chroma_v + 128) >> 8).clamp(0, 255) as u8;
            let blue = ((298 * luma + 541 * chroma_u + 128) >> 8).clamp(0, 255) as u8;

            let (out_r, out_c) = match rotation {
                90 => (dst_col, dst_height - 1 - dst_row),
                180 => (dst_height - 1 - dst_row, dst_width - 1 - dst_col),
                270 => (dst_width - 1 - dst_col, dst_row),
                _ => (dst_row, dst_col),
            };
            let out = (out_r * out_width + out_c) * 4;
            bgra[out] = blue;
            bgra[out + 1] = green;
            bgra[out + 2] = red;
            bgra[out + 3] = 255;
        }
    }
    BufferedFrame {
        timestamp_ms,
        width: out_w,
        height: out_h,
        bgra,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use image::{Rgb, RgbImage};

    use super::*;
    use crate::video::decode::write_test_mkv;

    #[test]
    fn a_decoder_that_panics_fails_the_stream_and_can_be_tried_again() {
        let stream = VideoStream::from_test_frames(&[], false);
        let feed = Arc::clone(&stream.feed);
        let (asked, tries) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            worker_loop(&feed, |target_ms, _, _| -> Result<DecodeBackend> {
                asked.send(target_ms).unwrap();
                panic!("a damaged file")
            });
        });
        let soon = Duration::from_secs(5);
        for target_ms in [40, 80] {
            assert!(stream.seek(target_ms, None));
            assert_eq!(tries.recv_timeout(soon), Ok(target_ms));
            let changed = &stream.feed.changed;
            let (ring, waited) = changed
                .wait_timeout_while(stream.feed.lock(), soon, |ring| ring.sought.is_some())
                .unwrap();
            assert!(!waited.timed_out(), "it waits for ever");
            assert!(ring.error.is_some());
        }
        drop(stream);
        worker.join().unwrap();
    }

    #[test]
    fn frames_decoded_before_an_error_are_shown_first() {
        let stream = VideoStream::from_test_frames(&[0, 40, 80], false);
        stream.inject_error_for_test("Video playback interrupted");
        let mut shown = Vec::new();
        let (mut current, mut seen) = (None, u64::MAX);
        for position in (0..=120).step_by(20) {
            match stream.frame_for(position, current, seen) {
                FrameLookup::Ready { frame, generation } => {
                    shown.push(frame.timestamp_ms);
                    (current, seen) = (Some(frame.timestamp_ms), generation);
                }
                FrameLookup::Failed(_) => break,
                _ => {}
            }
        }
        assert_eq!(shown, [0, 40, 80]);
        let after = stream.frame_for(140, current, seen);
        assert!(matches!(after, FrameLookup::Failed(_)));
    }

    #[test]
    fn streams_more_than_96_frames_at_full_resolution_with_bounded_memory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long_clip.mkv");
        let frames: Vec<(u64, RgbImage)> = (0..120u64)
            .map(|i| {
                let c = u8::try_from((i * 2) % 256).unwrap();
                (i * 40, RgbImage::from_pixel(64, 48, Rgb([c, 255 - c, 80])))
            })
            .collect();
        write_test_mkv(&path, &frames, None).unwrap();

        let meta = probe_video_metadata(&path, &AtomicBool::new(false)).unwrap();
        let cap_frames = 12;
        let cap_bytes = 64 * 48 * 4 * 8;
        let stream = VideoStream::open_with_budget(
            &path,
            meta,
            0,
            0,
            cap_frames,
            cap_bytes,
            &AtomicBool::new(false),
        )
        .unwrap();

        assert!(stream.buffered_count() <= cap_frames);
        assert!(stream.buffered_bytes() <= cap_bytes + 64 * 48 * 4);

        let mut seen = Vec::new();
        let mut current_ts = None;
        let mut current_gen = u64::MAX;
        for i in 0..120u64 {
            let target_ms = i * 40;
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match stream.frame_for(target_ms, current_ts, current_gen) {
                    FrameLookup::Ready { frame, generation } => {
                        assert_eq!((frame.width, frame.height), (64, 48));
                        current_ts = Some(frame.timestamp_ms);
                        current_gen = generation;
                        seen.push(frame.timestamp_ms);
                        assert!(stream.buffered_count() <= cap_frames);
                        break;
                    }
                    FrameLookup::Pending => {
                        assert!(Instant::now() < deadline, "timed out waiting for frame {i}");
                        std::thread::yield_now();
                    }
                    FrameLookup::Unchanged => {
                        if current_ts == Some(target_ms) {
                            break;
                        }
                        assert!(Instant::now() < deadline, "stalled at frame {i}");
                        std::thread::yield_now();
                    }
                    FrameLookup::Failed(err) => panic!("unexpected stream failure: {err}"),
                }
            }
        }
        assert_eq!(seen.len(), 120);
        assert_eq!(seen.first(), Some(&0));
        assert_eq!(seen.last(), Some(&(119 * 40)));
        stream.close_and_join();
    }

    #[test]
    fn seeks_backward_and_forward_cleanly_on_streaming_video() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seek_clip.mkv");
        let frames = [
            (0, RgbImage::from_pixel(40, 30, Rgb([220, 20, 20]))),
            (1_000, RgbImage::from_pixel(40, 30, Rgb([20, 220, 20]))),
            (2_000, RgbImage::from_pixel(40, 30, Rgb([20, 20, 220]))),
            (3_000, RgbImage::from_pixel(40, 30, Rgb([220, 220, 20]))),
        ];
        write_test_mkv(&path, &frames, None).unwrap();

        let playback = open_video_playback(&path, &AtomicBool::new(false)).unwrap();
        let FrameLookup::Ready {
            frame: f0,
            generation: mut cur_gen,
        } = playback.stream.frame_for(0, None, u64::MAX)
        else {
            panic!("expected initial frame 0");
        };
        assert_eq!(f0.timestamp_ms, 0);

        let _ = playback.stream.seek(2_500, Some(0));
        let deadline = Instant::now() + Duration::from_secs(5);
        let f2 = loop {
            if let FrameLookup::Ready { frame, generation } =
                playback.stream.frame_for(2_500, Some(0), cur_gen)
            {
                cur_gen = generation;
                break frame;
            }
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        };
        assert_eq!(f2.timestamp_ms, 2_000);

        let sought = playback.stream.seek(0, Some(2_000));
        assert!(
            !sought,
            "short clip stays resident for instant backward scrub"
        );
        let FrameLookup::Ready { frame: back, .. } =
            playback.stream.frame_for(0, Some(2_000), cur_gen)
        else {
            panic!("expected instant backward scrub to frame 0");
        };
        assert_eq!(back.timestamp_ms, 0);
        playback.stream.close_and_join();
    }

    #[test]
    fn yuv_to_bgra_rotates_all_four_orientations() {
        let frame = H264Frame {
            width: 4,
            height: 2,
            y: vec![235; 8],
            u: vec![128; 2],
            v: vec![128; 2],
            chroma_format: ChromaFormat::Yuv420,
            bit_depth: 8,
            pic_order_cnt: 0,
        };
        let r0 = yuv_frame_to_bgra(&frame, 10, 3840, 0);
        assert_eq!((r0.width, r0.height), (4, 2));
        let r90 = yuv_frame_to_bgra(&frame, 10, 3840, 90);
        assert_eq!((r90.width, r90.height), (2, 4));
        let r180 = yuv_frame_to_bgra(&frame, 10, 3840, 180);
        assert_eq!((r180.width, r180.height), (4, 2));
        let r270 = yuv_frame_to_bgra(&frame, 10, 3840, 270);
        assert_eq!((r270.width, r270.height), (2, 4));
    }

    fn has_ffmpeg() -> bool {
        let ok = Command::new(resolve_media_tool("ffmpeg"))
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            assert!(
                std::env::var_os("CI").is_none(),
                "ffmpeg is required in CI for streaming video tests"
            );
        }
        ok
    }

    fn wait_frame(
        stream: &VideoStream,
        target_ms: u64,
        cur_ts: Option<u64>,
        cur_gen: u64,
    ) -> (BufferedFrame, u64) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let FrameLookup::Ready { frame, generation } =
                stream.frame_for(target_ms, cur_ts, cur_gen)
            {
                return (frame, generation);
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for frame at {target_ms} ms"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn streams_full_resolution_h264_mp4_beyond_96_frames_and_seeks() {
        if !has_ffmpeg() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hd_120f.mp4");
        let status = Command::new(resolve_media_tool("ffmpeg"))
            .args([
                "-nostdin",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=1280x720:rate=30:duration=4",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "30",
            ])
            .arg(&path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "generate H.264 fixture");

        let playback = open_video_playback(&path, &AtomicBool::new(false)).unwrap();
        assert_eq!(playback.metadata.codec, "H.264");
        assert_eq!(
            (playback.metadata.width, playback.metadata.height),
            (1280, 720)
        );

        let (f0, mut cur_gen) = wait_frame(&playback.stream, 0, None, u64::MAX);
        assert_eq!((f0.width, f0.height), (1280, 720));
        assert!(playback.stream.buffered_bytes() <= MAX_STREAM_BYTES + 1280 * 720 * 4 * 2);

        let _ = playback.stream.seek(3_500, Some(f0.timestamp_ms));
        let (f_late, next_gen) =
            wait_frame(&playback.stream, 3_500, Some(f0.timestamp_ms), cur_gen);
        cur_gen = next_gen;
        assert_eq!((f_late.width, f_late.height), (1280, 720));
        assert!(
            f_late.timestamp_ms >= 3_400,
            "expected seek near 3500 ms, got {} ms",
            f_late.timestamp_ms
        );

        let _ = playback.stream.seek(0, Some(f_late.timestamp_ms));
        let (f_back, _) = wait_frame(&playback.stream, 0, Some(f_late.timestamp_ms), cur_gen);
        assert!(f_back.timestamp_ms <= 100);
        playback.stream.close_and_join();
    }

    #[test]
    fn streams_and_seeks_non_h264_codec_via_ffmpeg_pipe_fallback() {
        if !has_ffmpeg() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mpeg4_clip.mp4");
        let status = Command::new(resolve_media_tool("ffmpeg"))
            .args([
                "-nostdin",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=15:duration=3",
                "-c:v",
                "mpeg4",
            ])
            .arg(&path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "generate MPEG-4 fixture");

        let playback = open_video_playback(&path, &AtomicBool::new(false)).unwrap();
        let (f0, cur_gen) = wait_frame(&playback.stream, 0, None, u64::MAX);
        assert_eq!((f0.width, f0.height), (320, 180));
        assert_eq!(f0.timestamp_ms, 0);

        let _ = playback.stream.seek(1_500, Some(0));
        let (f_mid, mid_gen) = wait_frame(&playback.stream, 1_500, Some(0), cur_gen);
        assert_eq!((f_mid.width, f_mid.height), (320, 180));
        assert!(
            (1_400..=1_700).contains(&f_mid.timestamp_ms),
            "expected ffmpeg stream seek near 1500 ms, got {} ms",
            f_mid.timestamp_ms
        );

        let end_ms = playback.metadata.duration_ms.max(3_000);
        let _ = playback.stream.seek(end_ms, Some(f_mid.timestamp_ms));
        let (f_end, _) = wait_frame(&playback.stream, end_ms, Some(f_mid.timestamp_ms), mid_gen);
        assert_eq!((f_end.width, f_end.height), (320, 180));
        assert!(
            f_end.timestamp_ms >= end_ms.saturating_sub(300),
            "expected final frame near {end_ms} ms, got {} ms",
            f_end.timestamp_ms
        );
        playback.stream.close_and_join();
    }

    #[test]
    fn ffmpeg_read_watchdog_kills_stalled_child_and_marks_timeout() {
        let feed = Arc::new(VideoFeed::new(0, 4, 1024, Duration::from_millis(80)));
        let watchdog = FfmpegWatchdog::new(Arc::clone(&feed), Duration::from_millis(80)).unwrap();
        assert!(!watchdog.timed_out());
        watchdog.arm();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !watchdog.timed_out() {
            assert!(Instant::now() < deadline, "watchdog should fire promptly");
            std::thread::yield_now();
        }
        watchdog.disarm();
        assert!(watchdog.timed_out());
    }

    #[test]
    fn stalled_ffmpeg_pipe_read_times_out_reaps_child_and_fails_stream() {
        if !has_ffmpeg() {
            return;
        }
        let feed = Arc::new(VideoFeed::new(
            0,
            4,
            1024 * 1024,
            Duration::from_millis(120),
        ));
        let mut cmd = Command::new(resolve_media_tool("ffmpeg"));
        cmd.args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-re",
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=32x32:r=0.2:d=15",
            "-f",
            "image2pipe",
            "-c:v",
            "ppm",
            "-pix_fmt",
            "rgb24",
            "pipe:1",
        ]);
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(
            &mut cmd,
            crate::video::decode::external::CREATE_NO_WINDOW,
        );
        let mut child = cmd
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        assert!(feed.set_active_child(child, 0));
        let watchdog = FfmpegWatchdog::new(Arc::clone(&feed), Duration::from_secs(5)).unwrap();
        let mut src = FfmpegSource {
            path: PathBuf::new(),
            fps: 1.0,
            start_ms: 0,
            frame_index: 0,
            legacy_vsync: false,
            reader: BufReader::new(stdout),
            rgb_scratch: Vec::new(),
            watchdog,
            skip_until_ms: None,
            last_skipped: None,
            pending: None,
            eof: false,
        };
        let first = src.next_frame(&feed, 0).unwrap();
        assert!(first.is_some(), "initial frame arrives immediately");
        src.watchdog.timeout = Duration::from_millis(150);
        let stalled = src.next_frame(&feed, 0);
        let err = stalled.err().expect("stalled second frame must time out");
        assert!(
            err.downcast_ref::<crate::video::ToolTimeout>().is_some(),
            "expected ToolTimeout, got {err:#}"
        );
        drop(src);
        feed.reap_active_child();
    }

    #[test]
    fn ffmpeg_nonzero_exit_after_frames_reports_stream_error() {
        let feed = Arc::new(VideoFeed::new(0, 4, 1024 * 1024, Duration::from_secs(5)));
        #[cfg(unix)]
        let mut cmd = {
            let mut c = Command::new("sh");
            c.args(["-c", r"printf 'P6\n1 1\n255\nABC'; exit 2"]);
            c
        };
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("powershell");
            c.args([
                "-NoProfile",
                "-Command",
                "[Console]::OpenStandardOutput().Write([byte[]]@(80,54,10,49,32,49,10,50,53,53,10,255,0,0),0,14); exit 2",
            ]);
            std::os::windows::process::CommandExt::creation_flags(
                &mut c,
                crate::video::decode::external::CREATE_NO_WINDOW,
            );
            c
        };
        let mut child = cmd
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        assert!(feed.set_active_child(child, 0));
        let watchdog = FfmpegWatchdog::new(Arc::clone(&feed), Duration::from_secs(5)).unwrap();
        let mut src = FfmpegSource {
            path: PathBuf::new(),
            fps: 10.0,
            start_ms: 0,
            frame_index: 0,
            legacy_vsync: false,
            reader: BufReader::new(stdout),
            rgb_scratch: Vec::new(),
            watchdog,
            skip_until_ms: None,
            last_skipped: None,
            pending: None,
            eof: false,
        };
        let first = src.next_frame(&feed, 0).unwrap();
        assert!(first.is_some(), "valid leading frame decodes cleanly");
        let after = src.next_frame(&feed, 0);
        assert!(
            after.is_err(),
            "non-zero ffmpeg exit after pipe EOF must surface as stream error"
        );
        drop(src);
        feed.reap_active_child();
    }

    #[test]
    fn superseded_seek_cancels_in_flight_native_scan_via_generation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scan_cancel.mkv");
        let frames: Vec<(u64, RgbImage)> = (0..32u64)
            .map(|i| (i * 50, RgbImage::from_pixel(32, 24, Rgb([100, 120, 140]))))
            .collect();
        write_test_mkv(&path, &frames, None).unwrap();

        let file = open_video(&path).unwrap();
        let mut format = open_container(&path, file).unwrap();
        let (_, track_id, _, time_base) = read_container_info(format.as_mut()).unwrap();
        let mut src = MjpegSource::new(&path, format, track_id, time_base, 0, 1_500).unwrap();

        let feed = VideoFeed::new(0, 8, 1024 * 1024, FFMPEG_READ_TIMEOUT);
        feed.child_gen.store(1, Ordering::Release);
        assert!(
            src.next_frame(&feed, 0).unwrap().is_none(),
            "superseded generation must abort native forward scan immediately"
        );
    }

    #[test]
    fn clearing_popped_frame_marker_advances_seek_floor() {
        let feed = Arc::new(VideoFeed::new(0, 3, MAX_STREAM_BYTES, FFMPEG_READ_TIMEOUT));
        {
            let mut ring = feed.lock();
            ring.sought = None;
            ring.ended = true;
            for ts in [0u64, 100, 200] {
                ring.push(BufferedFrame {
                    timestamp_ms: ts,
                    width: 4,
                    height: 4,
                    bgra: vec![255; 4 * 4 * 4],
                });
            }
        }
        let stream = VideoStream {
            feed,
            worker: Mutex::new(None),
        };
        let FrameLookup::Ready {
            frame: f0,
            generation: gen0,
        } = stream.frame_for(0, None, u64::MAX)
        else {
            panic!("expected high-pressure pop of frame 0");
        };
        assert_eq!(f0.timestamp_ms, 0);

        let FrameLookup::Ready { frame: f1, .. } = stream.frame_for(100, Some(0), gen0) else {
            panic!("expected low-pressure clone of frame 100");
        };
        assert_eq!(f1.timestamp_ms, 100);

        assert!(
            stream.seek(0, Some(100)),
            "seeking back to popped frame 0 after moving to frame 100 must request a new decode"
        );
    }
}
