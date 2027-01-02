//! Pure-Rust cross-platform video demuxing (`symphonia` ISO-MP4 & MKV/WebM)
//! and frame decoding (`rust_h264` H.264/AVC + MJPEG), with a safe optional
//! external `ffmpeg` CLI fallback for codecs not natively decoded in pure Rust
//! (HEVC, VP8, VP9, AV1, `ProRes`).

pub(super) mod external;

pub(crate) use external::{ToolTimeout, ffmpeg_stamp};

use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::ops::RangeInclusive;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, Result, anyhow, ensure};
use fast_image_resize::images::Image;
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::{ImageFormat, RgbImage};
use rust_h264::decoder::{ChromaFormat, Decoder as H264Decoder, Frame as H264Frame};
use rust_h264::nal::{NalUnitType, parse_annex_b, parse_avcc, parse_avcc_config};
use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::video::well_known::{self, extra_data};
use symphonia::core::codecs::video::{VideoCodecId, VideoCodecParameters};
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::{MetadataOptions, StandardTag};
use symphonia::core::units::{Time, TimeBase};

use crate::audio::{DecodedAudio, decode_video_soundtrack};

/// Maximum video file size inspected by the viewer: 4 GB.
pub(crate) const VIDEO_FILE_LIMIT: u64 = 4 * 1024 * 1024 * 1024;

/// Maximum frames held in RAM for the Stage Video Preview Player.
const MAX_STAGE_FRAMES: usize = 96;

/// Maximum keyframe seek samples across long videos for the Stage Video Preview Player.
const MAX_STAGE_SEEK_FRAMES: usize = 48;

/// Maximum display dimension (width or height) for decoded Stage preview frames.
const MAX_STAGE_DIM: u32 = 960;

/// Maximum bytes retained in RAM while collecting preview frames, decoded or still
/// compressed (96 MB), preventing 4K/high-fps streams from exhausting memory.
const MAX_PREVIEW_BYTES: usize = 96 * 1024 * 1024;

/// Maximum H.264 frames buffered in a single POC-reordering GOP before flushing.
const MAX_REORDER_GOP: usize = 32;

/// Maximum H.264 packets scanned after a coarse seek to locate the next picture.
const MAX_PACKETS_PER_SEEK: usize = 90;

/// Maximum sequential packets decoded for a short video clip: 15 s at 30
/// frames a second. A clip with more is sampled by seeking.
const MAX_SEQUENTIAL_PACKETS: usize = 450;

const MAX_TIMED_PACKETS: usize = 1024;
const MAX_TIMED_BYTES: usize = 16 * 1024 * 1024;
const TIMED_FRAMES: usize = 128;

const FRAME_RATES: RangeInclusive<f32> = 1.0..=1000.0;

/// Technical metadata extracted from a video container.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct VideoMetadata {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) duration_ms: u64,
    pub(crate) fps: Option<f32>,
    pub(crate) codec: String,
    pub(crate) has_audio: bool,
    pub(crate) title: Option<String>,
}

impl VideoMetadata {
    pub(super) fn turn(&mut self, degrees: u16) {
        if matches!(degrees, 90 | 270) {
            std::mem::swap(&mut self.width, &mut self.height);
        }
    }

    /// Resolution label (e.g. `1920 × 1080`), or empty when unknown.
    #[must_use]
    pub(crate) fn resolution_label(&self) -> String {
        if self.width > 0 && self.height > 0 {
            format!("{} × {}", self.width, self.height)
        } else {
            String::new()
        }
    }

    /// Rounded frame-rate label (e.g. `24 fps` or `29.97 fps`).
    #[must_use]
    pub(crate) fn fps_label(&self) -> Option<String> {
        let fps = self.fps?;
        if !fps.is_finite() || fps < 1.0 {
            return None;
        }
        let nearest = fps.round();
        if (fps - nearest).abs() < 0.05 {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "fps is verified in FRAME_RATES before rounding"
            )]
            Some(format!("{} fps", nearest as u32))
        } else {
            Some(format!("{fps:.2} fps"))
        }
    }

    /// Lexical metadata text for SQLite FTS5 indexing.
    #[must_use]
    pub(crate) fn fts_text(&self) -> String {
        let mut parts = Vec::new();
        if let Some(title) = &self.title {
            parts.push(title.clone());
        }
        if !self.codec.is_empty() {
            parts.push(self.codec.clone());
        }
        if self.width > 0 && self.height > 0 {
            parts.push(format!("{}x{}", self.width, self.height));
        }
        parts.join(" ")
    }
}

/// One decoded RGB8 video frame with its presentation timestamp in milliseconds.
#[derive(Clone, Debug)]
pub(crate) struct DecodedVideoFrame {
    pub(crate) timestamp_ms: u64,
    pub(crate) image: RgbImage,
}

fn codec_label(id: VideoCodecId) -> &'static str {
    if id == well_known::CODEC_ID_H264 {
        "H.264"
    } else if id == well_known::CODEC_ID_HEVC {
        "HEVC"
    } else if id == well_known::CODEC_ID_VP9 {
        "VP9"
    } else if id == well_known::CODEC_ID_VP8 {
        "VP8"
    } else if id == well_known::CODEC_ID_AV1 {
        "AV1"
    } else if id == well_known::CODEC_ID_MJPEG {
        "MJPEG"
    } else if id == well_known::CODEC_ID_MPEG4 {
        "MPEG-4"
    } else if id == well_known::CODEC_ID_THEORA {
        "Theora"
    } else {
        "Video"
    }
}

pub(super) fn time_to_ms(t: Time) -> u64 {
    u64::try_from(t.as_millis()).unwrap_or(0)
}

// A format probe may fall back to external tools. File eligibility never does.
pub(super) fn open_video(path: &Path) -> Result<File> {
    let (file, meta) = crate::stage::load::open_regular(path)?
        .with_context(|| format!("Not a regular video file: {}", path.display()))?;
    ensure!(
        meta.len() <= VIDEO_FILE_LIMIT,
        "video file exceeds size limit"
    );
    Ok(file)
}

pub(super) fn open_container(path: &Path, file: File) -> Result<Box<dyn FormatReader>> {
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let mss = MediaSourceStream::new(Box::new(file), MediaSourceStreamOptions::default());
    symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| anyhow!("probe video container: {e}"))
}

pub(super) fn read_container_info(
    format: &mut dyn FormatReader,
) -> Result<(VideoMetadata, u32, VideoCodecParameters, Option<TimeBase>)> {
    let track = format
        .default_track(TrackType::Video)
        .ok_or_else(|| anyhow!("no video track found"))?;
    let track_id = track.id;
    let time_base = track.time_base;
    let params = track
        .codec_params
        .as_ref()
        .and_then(CodecParameters::video)
        .ok_or_else(|| anyhow!("track missing video codec parameters"))?
        .clone();

    let track_dur_ms = match (track.duration, track.time_base) {
        (Some(dur), Some(tb)) => Some(time_to_ms(tb.calc_duration_saturating(dur))),
        _ => None,
    };
    let media = format.media_info();
    let media_dur_ms = match (media.duration, media.time_base) {
        (Some(dur), Some(tb)) => Some(time_to_ms(tb.calc_duration_saturating(dur))),
        _ => None,
    };
    let audio_dur_ms = format.default_track(TrackType::Audio).and_then(|a| {
        let dur = a.duration?;
        let tb = a.time_base?;
        Some(time_to_ms(tb.calc_duration_saturating(dur)))
    });
    let duration_ms = track_dur_ms
        .filter(|&d| d > 0)
        .or_else(|| media_dur_ms.filter(|&d| d > 0))
        .or(audio_dur_ms)
        .unwrap_or(0);

    let mut title = None;
    if let Some(rev) = format.metadata().current() {
        for tag in rev
            .media
            .tags
            .iter()
            .chain(rev.per_track.iter().flat_map(|t| t.metadata.tags.iter()))
        {
            if let Some(StandardTag::TrackTitle(v)) = &tag.std {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    title = Some(trimmed.to_owned());
                    break;
                }
            }
        }
    }

    let meta = VideoMetadata {
        width: u32::from(params.width.unwrap_or(0)),
        height: u32::from(params.height.unwrap_or(0)),
        duration_ms,
        fps: None,
        codec: codec_label(params.codec).to_owned(),
        has_audio: format.default_track(TrackType::Audio).is_some(),
        title,
    };
    Ok((meta, track_id, params, time_base))
}

/// The frames a second of a clip, or part of one, that holds this many.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "frame rate ratio for display metadata"
)]
fn frame_rate(frames: usize, over_ms: u64) -> Option<f32> {
    if frames < 2 || over_ms == 0 {
        return None;
    }
    let rate = (frames as f64 / (over_ms as f64 / 1000.0)) as f32;
    FRAME_RATES.contains(&rate).then_some(rate)
}

fn opening_frame_rate(
    format: &mut dyn FormatReader,
    track_id: u32,
    time_base: TimeBase,
    cancel: &AtomicBool,
) -> Option<f32> {
    let mut shown_ms = Vec::new();
    let mut bytes = 0;
    let mut ended = false;
    for _ in 0..MAX_TIMED_PACKETS {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let Ok(Some(packet)) = format.next_packet() else {
            ended = true;
            break;
        };
        bytes += packet.data.len();
        if packet.track_id == track_id {
            shown_ms.push(time_to_ms(time_base.calc_time_saturating(packet.pts)));
        }
        if shown_ms.len() == TIMED_FRAMES || bytes > MAX_TIMED_BYTES {
            break;
        }
    }
    shown_ms.sort_unstable();
    if !ended {
        // Frames shown among the last of these may not have been read yet.
        shown_ms.truncate(shown_ms.len() - shown_ms.len() / 8);
    }
    let over_ms = shown_ms.last()? - shown_ms.first()?;
    frame_rate(shown_ms.len() - 1, over_ms)
}

pub(super) fn mp4_rotation_degrees(path: &Path) -> u16 {
    mp4_picture(path).rotation
}

fn mp4_picture(path: &Path) -> Mp4Picture {
    let Ok(mut file) = open_video(path) else {
        return Mp4Picture::default();
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return Mp4Picture::default();
    };
    let mut boxes = Boxes {
        file: &mut file,
        left: MAX_BOXES,
    };
    boxes.picture(len).unwrap_or_default()
}

#[derive(Default)]
struct Mp4Picture {
    rotation: u16,
    frames: usize,
}

const MAX_BOXES: usize = 4096;
const BOX_TRACK: [u8; 4] = 0x7472_616B_u32.to_be_bytes();

struct Boxes<'a> {
    file: &'a mut File,
    left: usize,
}

struct FoundBox {
    kind: [u8; 4],
    body: u64,
    end: u64,
}

impl Boxes<'_> {
    fn at(&mut self, pos: u64, end: u64) -> Option<FoundBox> {
        self.left = self.left.checked_sub(1)?;
        let room = end.checked_sub(pos)?;
        if room < 8 {
            return None;
        }
        self.file.seek(SeekFrom::Start(pos)).ok()?;
        let size = u32::from_be_bytes(self.read()?);
        let kind = self.read()?;
        let (size, header) = match size {
            0 => (room, 8),
            1 => (u64::from_be_bytes(self.read()?), 16),
            size => (u64::from(size), 8),
        };
        (header..=room).contains(&size).then(|| FoundBox {
            kind,
            body: pos + header,
            end: pos + size,
        })
    }

    fn read<const N: usize>(&mut self) -> Option<[u8; N]> {
        let mut bytes = [0; N];
        self.file.read_exact(&mut bytes).ok()?;
        Some(bytes)
    }

    fn picture(&mut self, end: u64) -> Option<Mp4Picture> {
        let mut pos = 0;
        while let Some(found) = self.at(pos, end) {
            if &found.kind == b"moov"
                && let Some(picture) = self.movie_picture(found.body, found.end)
            {
                return Some(picture);
            }
            pos = found.end;
        }
        None
    }

    fn movie_picture(&mut self, mut pos: u64, end: u64) -> Option<Mp4Picture> {
        while let Some(found) = self.at(pos, end) {
            if found.kind == BOX_TRACK
                && let Some(picture) = self.track_picture(found.body, found.end)
            {
                return Some(picture);
            }
            pos = found.end;
        }
        None
    }

    fn track_picture(&mut self, mut pos: u64, end: u64) -> Option<Mp4Picture> {
        let mut rotation = None;
        let mut frames = None;
        while let Some(found) = self.at(pos, end) {
            if &found.kind == b"tkhd" {
                rotation = self.header_rotation(&found);
            } else if &found.kind == b"mdia" {
                frames = self.video_frames(found.body, found.end);
            }
            pos = found.end;
        }
        Some(Mp4Picture {
            rotation: rotation?,
            frames: frames?,
        })
    }

    fn header_rotation(&mut self, header: &FoundBox) -> Option<u16> {
        let [version, _flags @ ..] = self.read::<4>()?;
        let times_and_layout = if version == 1 { 48 } else { 36 };
        let matrix = header.body + 4 + times_and_layout;
        if matrix + 36 > header.end {
            return None;
        }
        self.file.seek(SeekFrom::Start(matrix)).ok()?;
        let mut cells = [0; 5];
        for cell in &mut cells {
            *cell = i32::from_be_bytes(self.read()?);
        }
        let [a, b, _, c, d] = cells;
        Some(rotation_from_matrix(a, b, c, d))
    }

    fn video_frames(&mut self, mut pos: u64, end: u64) -> Option<usize> {
        let mut is_video = false;
        let mut frames = 0;
        while let Some(found) = self.at(pos, end) {
            pos = found.end;
            match &found.kind {
                b"minf" | b"stbl" => pos = found.body,
                b"hdlr" => is_video |= self.read::<12>()?.ends_with(b"vide"),
                b"stsz" | b"stz2" => {
                    let [.., a, b, c, d] = self.read::<12>()?;
                    frames = u32::from_be_bytes([a, b, c, d]) as usize;
                }
                _ => {}
            }
        }
        is_video.then_some(frames)
    }
}

const fn rotation_from_matrix(a: i32, b: i32, c: i32, d: i32) -> u16 {
    if a == 0 && b > 0 && c < 0 && d == 0 {
        90
    } else if a < 0 && b == 0 && c == 0 && d < 0 {
        180
    } else if a == 0 && b < 0 && c > 0 && d == 0 {
        270
    } else {
        0
    }
}

pub(super) fn apply_rotation(img: RgbImage, degrees: u16) -> RgbImage {
    match degrees {
        90 => image::imageops::rotate90(&img),
        180 => image::imageops::rotate180(&img),
        270 => image::imageops::rotate270(&img),
        _ => img,
    }
}

pub(crate) fn probe_video_metadata(path: &Path, cancel: &AtomicBool) -> Result<VideoMetadata> {
    let picture = mp4_picture(path);
    let mut meta = if let Ok(mut format) = open_container(path, open_video(path)?)
        && let Ok((mut meta, track_id, _, time_base)) = read_container_info(format.as_mut())
    {
        meta.fps = frame_rate(picture.frames, meta.duration_ms)
            .or_else(|| opening_frame_rate(format.as_mut(), track_id, time_base?, cancel));
        meta
    } else {
        external::Request::new(cancel, 0).probe(path)?
    };
    meta.turn(picture.rotation);
    Ok(meta)
}

/// Extracts up to `max_frames` evenly sampled RGB8 frames (each bounded to
/// `max_dim` on its longest edge) along with container metadata.
pub(crate) fn extract_sampled_frames(
    path: &Path,
    max_frames: usize,
    max_dim: u32,
    cancel: &AtomicBool,
) -> Result<(VideoMetadata, Vec<DecodedVideoFrame>)> {
    extract_sampled_frames_with_threads(path, max_frames, max_dim, None, cancel)
}

fn extract_sampled_frames_with_threads(
    path: &Path,
    max_frames: usize,
    max_dim: u32,
    max_threads: Option<usize>,
    cancel: &AtomicBool,
) -> Result<(VideoMetadata, Vec<DecodedVideoFrame>)> {
    ensure!(!cancel.load(Ordering::Relaxed), "Media request cancelled");
    let target = max_frames.max(1);
    let native = open_container(path, open_video(path)?).and_then(|mut format| {
        let info = read_container_info(format.as_mut())?;
        Ok((format, info))
    });
    let (mut format, (mut meta, track_id, params, time_base)) = match native {
        Ok(native) => native,
        // A container, or a codec in one, that is not read here.
        Err(err) => {
            let tools = external::Request::with_threads(cancel, target, max_threads);
            let mut meta = tools.probe(path).with_context(|| err.to_string())?;
            meta.turn(mp4_rotation_degrees(path));
            let frames = tools.frames(path, meta.duration_ms, target, max_dim)?;
            return Ok((meta, frames));
        }
    };
    let request = Sampling {
        path,
        max_frames: target,
        max_dim,
        cancel,
    };
    let mut frames = if params.codec == well_known::CODEC_ID_MJPEG {
        decode_mjpeg_sampled(format.as_mut(), track_id, time_base, request, &mut meta)
    } else if params.codec == well_known::CODEC_ID_H264 {
        decode_h264_sampled(
            format.as_mut(),
            track_id,
            &params,
            time_base,
            request,
            &mut meta,
        )
    } else {
        Vec::new()
    };

    let mut used_external = false;
    let gap = largest_gap(&frames, meta.duration_ms);
    if frames.is_empty()
        || (target == MAX_STAGE_FRAMES && meta.duration_ms > 15_000 && gap > meta.duration_ms / 4)
    {
        let fallback = external::Request::with_threads(cancel, target, max_threads).frames(
            path,
            meta.duration_ms,
            target,
            max_dim,
        );
        if frames.is_empty() {
            frames = fallback?;
            used_external = true;
        } else if let Ok(samples) = fallback
            && largest_gap(&samples, meta.duration_ms) < gap
        {
            frames = samples;
            used_external = true;
        }
    }
    ensure!(!cancel.load(Ordering::Relaxed), "Media request cancelled");

    let rotation = mp4_rotation_degrees(path);
    if !used_external && rotation != 0 {
        for frame in &mut frames {
            let owned = std::mem::replace(&mut frame.image, RgbImage::new(0, 0));
            frame.image = apply_rotation(owned, rotation);
        }
    }
    meta.turn(rotation);

    if let Some(first) = frames.first()
        && (meta.width == 0 || meta.height == 0)
    {
        meta.width = first.image.width();
        meta.height = first.image.height();
    }
    if meta.duration_ms == 0
        && let Some(last) = frames.last()
    {
        meta.duration_ms = last.timestamp_ms;
    }

    Ok((meta, frames))
}

/// Adaptive keyframe budget based on video duration: short clips need fewer
/// frames while longer reels keep up to 12 distinct visual moments.
fn adaptive_frame_budget(duration_ms: u64) -> usize {
    if duration_ms == 0 {
        12
    } else if duration_ms <= 10_000 {
        4
    } else if duration_ms <= 60_000 {
        8
    } else {
        12
    }
}

/// Extracts representative frames for `EmbeddingGemma` 2 visual indexing (`ENG-17`),
/// scaling the frame budget to the clip's duration and filtering out
/// near-duplicate consecutive static frames so the budget focuses on distinct
/// visual moments across the clip.
pub(crate) fn extract_index_frames(
    path: &Path,
    max_frames: usize,
    cancel: &AtomicBool,
) -> Result<(VideoMetadata, Vec<DecodedVideoFrame>)> {
    extract_index_frames_with_threads(path, max_frames, None, cancel)
}

pub(crate) fn extract_index_frames_with_threads(
    path: &Path,
    max_frames: usize,
    max_threads: Option<usize>,
    cancel: &AtomicBool,
) -> Result<(VideoMetadata, Vec<DecodedVideoFrame>)> {
    let pool_size = max_frames.saturating_mul(2).min(24).max(max_frames);
    let (meta, pool) =
        extract_sampled_frames_with_threads(path, pool_size, 512, max_threads, cancel)?;
    if pool.len() <= 1 {
        return Ok((meta, pool));
    }
    let budget = max_frames.min(adaptive_frame_budget(meta.duration_ms));
    let mut kept: Vec<DecodedVideoFrame> = Vec::with_capacity(budget);
    for frame in pool {
        if kept
            .last()
            .is_none_or(|prev| mean_luma_diff(&prev.image, &frame.image) >= 6.0)
        {
            kept.push(frame);
        }
    }
    if kept.len() > budget {
        kept = pick_evenly(kept, budget);
    }
    Ok((meta, kept))
}

pub(super) fn soundtrack(
    path: &Path,
    meta: &VideoMetadata,
    cancel: &AtomicBool,
) -> Option<DecodedAudio> {
    if !meta.has_audio {
        return None;
    }
    decode_video_soundtrack(path, cancel)
        .ok()
        .filter(|track| track.streamed || track.playable_ms() > 0)
}

/// Returns true when sequential packet decoding would truncate a long or
/// high-frame-rate video before its end, so seek-based sampling across the
/// full container duration should be used instead.
fn should_use_seek_sampling(meta: &VideoMetadata) -> bool {
    if meta.duration_ms == 0 {
        return false;
    }
    if meta.duration_ms > 15_000 {
        return true;
    }
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "bounded video duration and fps estimate total packet count"
    )]
    let estimated_packets = meta.fps.map_or_else(
        || usize::try_from(meta.duration_ms / 33).unwrap_or(usize::MAX),
        |fps| ((meta.duration_ms as f64 / 1000.0) * f64::from(fps)).ceil() as usize,
    );
    estimated_packets > MAX_SEQUENTIAL_PACKETS
}

/// Includes gaps before the first frame and after the last one.
fn largest_gap(frames: &[DecodedVideoFrame], duration_ms: u64) -> u64 {
    let mut previous = 0;
    let mut gap = 0;
    for frame in frames {
        gap = gap.max(frame.timestamp_ms.saturating_sub(previous));
        previous = frame.timestamp_ms;
    }
    gap.max(duration_ms.saturating_sub(previous))
}

trait Picture {
    fn timestamp_ms(&self) -> u64;
    fn bytes(&self) -> usize;
}

impl Picture for DecodedVideoFrame {
    fn timestamp_ms(&self) -> u64 {
        self.timestamp_ms
    }

    fn bytes(&self) -> usize {
        self.image.as_raw().len()
    }
}

struct JpegPacket {
    timestamp_ms: u64,
    data: Box<[u8]>,
}

impl Picture for JpegPacket {
    fn timestamp_ms(&self) -> u64 {
        self.timestamp_ms
    }

    fn bytes(&self) -> usize {
        self.data.len()
    }
}

/// Incrementally retains evenly spaced pictures of a video, decoded or not,
/// under both a count limit and a strict byte budget.
struct BoundedCollector<P> {
    pictures: Vec<P>,
    max_pictures: usize,
    max_bytes: usize,
    retained_bytes: usize,
}

impl<P: Picture> BoundedCollector<P> {
    fn new(max_pictures: usize, max_bytes: usize) -> Self {
        Self {
            pictures: Vec::new(),
            max_pictures: max_pictures.max(1),
            max_bytes: max_bytes.max(1),
            retained_bytes: 0,
        }
    }

    fn push(&mut self, picture: P) {
        let bytes = picture.bytes();
        if bytes > self.max_bytes {
            return;
        }
        // Keep presentation order even across reordered H.264 packets. A pair
        // of coarse seeks may return the same picture.
        let Err(index) = self
            .pictures
            .binary_search_by_key(&picture.timestamp_ms(), P::timestamp_ms)
        else {
            return;
        };
        self.pictures.insert(index, picture);
        self.retained_bytes += bytes;
        while self.pictures.len() > self.max_pictures || self.retained_bytes > self.max_bytes {
            let index = least_spaced(&self.pictures);
            self.retained_bytes -= self.pictures.remove(index).bytes();
        }
    }

    fn finish(self) -> Vec<P> {
        self.pictures
    }
}

/// Preserve both endpoints and discard the picture whose removal leaves the
/// smallest gap. Resampling a full buffer by index on every push instead keeps
/// its first N-1 pictures forever and only advances the final picture.
fn least_spaced(pictures: &[impl Picture]) -> usize {
    pictures
        .windows(3)
        .enumerate()
        .min_by_key(|(_, triple)| {
            triple[2]
                .timestamp_ms()
                .saturating_sub(triple[0].timestamp_ms())
        })
        .map_or(1, |(i, _)| i + 1)
}

fn decode_mjpeg_at_seek(
    format: &mut dyn FormatReader,
    track_id: u32,
    time_base: Option<TimeBase>,
    target_ms: u64,
    max_dim: u32,
) -> Option<DecodedVideoFrame> {
    format
        .seek(
            SeekMode::Coarse,
            SeekTo::Time {
                time: Time::from_millis_u64(target_ms),
                track_id: Some(track_id),
            },
        )
        .ok()?;
    for _ in 0..MAX_PACKETS_PER_SEEK {
        let Ok(Some(packet)) = format.next_packet() else {
            break;
        };
        if packet.track_id != track_id {
            continue;
        }
        let ts_ms = time_base.map_or(target_ms, |tb| {
            time_to_ms(tb.calc_time_saturating(packet.pts))
        });
        if let Ok(img) = image::load_from_memory_with_format(&packet.data, ImageFormat::Jpeg) {
            return Some(DecodedVideoFrame {
                timestamp_ms: ts_ms,
                image: resize_rgb_max(img.into_rgb8(), max_dim),
            });
        }
    }
    None
}

#[derive(Clone, Copy)]
struct Sampling<'a> {
    path: &'a Path,
    max_frames: usize,
    max_dim: u32,
    cancel: &'a AtomicBool,
}

fn decode_mjpeg_sampled(
    format: &mut dyn FormatReader,
    track_id: u32,
    time_base: Option<TimeBase>,
    request: Sampling<'_>,
    meta: &mut VideoMetadata,
) -> Vec<DecodedVideoFrame> {
    let Sampling {
        max_frames,
        max_dim,
        cancel,
        ..
    } = request;
    if should_use_seek_sampling(meta) {
        let seek_targets = seek_targets_for_request(meta.duration_ms, max_frames);
        let mut collector = BoundedCollector::new(max_frames, MAX_PREVIEW_BYTES);
        let mut last_ts = None;
        for ts_ms in seek_targets {
            if cancel.load(Ordering::Relaxed) {
                return Vec::new();
            }
            if let Some(frame) = decode_mjpeg_at_seek(format, track_id, time_base, ts_ms, max_dim) {
                if last_ts == Some(frame.timestamp_ms) {
                    continue;
                }
                last_ts = Some(frame.timestamp_ms);
                collector.push(frame);
            }
        }
        let frames = collector.finish();
        if !frames.is_empty() {
            return frames;
        }
        let _rewound = format.seek(
            SeekMode::Coarse,
            SeekTo::Time {
                time: Time::from_millis_u64(0),
                track_id: Some(track_id),
            },
        );
    }

    let mut packets = BoundedCollector::new(max_frames, MAX_PREVIEW_BYTES);
    let mut last_end_ms = 0u64;
    let mut packet_idx = 0u64;

    while let Ok(Some(packet)) = format.next_packet() {
        if cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }
        if packet.track_id != track_id {
            continue;
        }
        let ts_ms = time_base.map_or(packet_idx.saturating_mul(33), |tb| {
            time_to_ms(tb.calc_time_saturating(packet.pts))
        });
        let dur_ms = time_base.map_or(33, |tb| time_to_ms(tb.calc_duration_saturating(packet.dur)));
        last_end_ms = last_end_ms.max(ts_ms.saturating_add(dur_ms));
        packet_idx += 1;
        packets.push(JpegPacket {
            timestamp_ms: ts_ms,
            data: packet.data,
        });
        if packet_idx >= (MAX_SEQUENTIAL_PACKETS as u64) * 4 {
            break;
        }
    }

    if meta.duration_ms == 0 && last_end_ms > 0 {
        meta.duration_ms = last_end_ms;
    }
    if meta.fps.is_none() {
        meta.fps = frame_rate(
            usize::try_from(packet_idx).unwrap_or(usize::MAX),
            last_end_ms,
        );
    }

    let mut collector = BoundedCollector::new(max_frames, MAX_PREVIEW_BYTES);
    for JpegPacket { timestamp_ms, data } in packets.finish() {
        if cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }
        if let Ok(img) = image::load_from_memory_with_format(&data, ImageFormat::Jpeg) {
            collector.push(DecodedVideoFrame {
                timestamp_ms,
                image: resize_rgb_max(img.into_rgb8(), max_dim),
            });
        }
    }
    collector.finish()
}

fn seek_targets_for_request(duration_ms: u64, max_frames: usize) -> Vec<u64> {
    if max_frames > 24 {
        stage_target_timestamps(duration_ms, max_frames.min(MAX_STAGE_SEEK_FRAMES))
    } else {
        target_timestamps(duration_ms, max_frames)
    }
}

fn decode_h264_sampled(
    format: &mut dyn FormatReader,
    track_id: u32,
    params: &VideoCodecParameters,
    time_base: Option<TimeBase>,
    request: Sampling<'_>,
    meta: &mut VideoMetadata,
) -> Vec<DecodedVideoFrame> {
    let Sampling {
        max_frames, cancel, ..
    } = request;
    let avcc_bytes = params
        .extra_data
        .iter()
        .find(|e| e.id == extra_data::VIDEO_EXTRA_DATA_ID_AVC_DECODER_CONFIG)
        .or_else(|| params.extra_data.first())
        .map(|e| e.data.as_ref());

    let covers = |frames: &[DecodedVideoFrame]| largest_gap(frames, meta.duration_ms);
    // For long videos, where sequential decoding would stop before the end,
    // seek directly across the full container duration for thumbnails,
    // indexing, and Stage previews alike.
    if should_use_seek_sampling(meta) {
        let sought = h264_by_seeking(
            format,
            track_id,
            avcc_bytes,
            time_base,
            request,
            meta.duration_ms,
        );
        if cancel.load(Ordering::Relaxed)
            || !sought.is_empty()
                && (max_frames != MAX_STAGE_FRAMES || covers(&sought) <= meta.duration_ms / 4)
        {
            return sought;
        }
        // After a seek reaches EOF the MP4 reader can report a successful
        // rewind and still yield no packets. Start a fresh bounded pass.
        if let Ok(mut fresh) =
            open_video(request.path).and_then(|file| open_container(request.path, file))
        {
            let gap = covers(&sought);
            let (sequential, _) = decode_h264_sequential(
                fresh.as_mut(),
                track_id,
                avcc_bytes,
                time_base,
                request,
                meta,
            );
            if sought.is_empty() || largest_gap(&sequential, meta.duration_ms) < gap {
                return sequential;
            }
        }
        return sought;
    }

    let (sequential, whole) =
        decode_h264_sequential(format, track_id, avcc_bytes, time_base, request, meta);
    if whole || cancel.load(Ordering::Relaxed) {
        return sequential;
    }
    // A short clip of many frames, as at 60 a second and more: the pass
    // stopped partway, and only seeking reaches the rest. That finds
    // keyframes alone, so what the pass had stays.
    let reached = sequential.last().map(|frame| frame.timestamp_ms);
    let later = h264_by_seeking(
        format,
        track_id,
        avcc_bytes,
        time_base,
        request,
        meta.duration_ms,
    )
    .into_iter()
    .filter(|frame| Some(frame.timestamp_ms) > reached);
    let mut collector = BoundedCollector::new(max_frames, MAX_PREVIEW_BYTES);
    for frame in sequential.into_iter().chain(later) {
        collector.push(frame);
    }
    collector.finish()
}

const MAX_H264_SEEK_SAMPLE_BYTES: usize = 8 * 1024 * 1024;

struct H264SeekSample {
    idr_ts: u64,
    bytes: usize,
    packets: Vec<(u64, Box<[u8]>)>,
}

const fn max_decoded_frame_bytes(max_dim: u32) -> usize {
    (max_dim as usize)
        .saturating_mul(max_dim as usize)
        .saturating_mul(3)
}

const fn h264_seek_wave_has_room(
    retained_bytes: usize,
    wave_len: usize,
    wave_bytes: usize,
    max_dim: u32,
    max_workers: usize,
) -> bool {
    if wave_len == 0 {
        return true;
    }
    if wave_len >= max_workers {
        return false;
    }
    let projected = retained_bytes
        .saturating_add(wave_bytes)
        .saturating_add(MAX_H264_SEEK_SAMPLE_BYTES)
        .saturating_add(max_decoded_frame_bytes(max_dim).saturating_mul(wave_len + 1));
    projected <= MAX_PREVIEW_BYTES
}

fn collect_h264_seek_sample(
    format: &mut dyn FormatReader,
    track_id: u32,
    length_size: Option<usize>,
    time_base: Option<TimeBase>,
    target_ms: u64,
    max_bytes: usize,
) -> Option<H264SeekSample> {
    format
        .seek(
            SeekMode::Coarse,
            SeekTo::Time {
                time: Time::from_millis_u64(target_ms),
                track_id: Some(track_id),
            },
        )
        .ok()?;
    let mut packets = Vec::new();
    let mut sample_bytes = 0usize;
    let mut idr_ts = None;

    for _ in 0..MAX_PACKETS_PER_SEEK {
        let Ok(Some(packet)) = format.next_packet() else {
            break;
        };
        if packet.track_id != track_id {
            continue;
        }
        let ts_ms = time_base.map_or(target_ms, |tb| {
            time_to_ms(tb.calc_time_saturating(packet.pts))
        });
        if let Some(first_idr_ts) = idr_ts {
            if ts_ms != first_idr_ts {
                break;
            }
            let next_bytes = sample_bytes.checked_add(packet.data.len())?;
            if next_bytes > max_bytes {
                return None;
            }
            sample_bytes = next_bytes;
            packets.push((ts_ms, packet.data));
            continue;
        }
        let nals = if let Some(ls) = length_size {
            parse_avcc(&packet.data, ls)
        } else {
            parse_annex_b(&packet.data)
        };
        let has_idr = nals
            .iter()
            .any(|nal| nal.nal_unit_type == NalUnitType::SliceIdr);
        let has_meta = nals.iter().any(|nal| {
            matches!(
                nal.nal_unit_type,
                NalUnitType::Sps | NalUnitType::Pps | NalUnitType::Sei
            )
        });
        if has_idr || has_meta {
            let next_bytes = sample_bytes.checked_add(packet.data.len())?;
            if next_bytes > max_bytes {
                return None;
            }
            sample_bytes = next_bytes;
            if has_idr {
                idr_ts = Some(ts_ms);
            }
            packets.push((ts_ms, packet.data));
        }
    }
    let idr_ts = idr_ts?;
    Some(H264SeekSample {
        idr_ts,
        bytes: sample_bytes,
        packets,
    })
}

fn decode_h264_seek_sample(
    sample: H264SeekSample,
    avcc_bytes: Option<&[u8]>,
    max_dim: u32,
) -> Option<DecodedVideoFrame> {
    let (mut decoder, length_size) = make_h264_decoder(avcc_bytes);
    let mut seen_idr = false;
    let mut last_ts = sample.idr_ts;

    for (ts_ms, data) in sample.packets {
        let nals = if let Some(ls) = length_size {
            parse_avcc(&data, ls)
        } else {
            parse_annex_b(&data)
        };
        for nal in &nals {
            if nal.nal_unit_type == NalUnitType::SliceIdr {
                seen_idr = true;
                last_ts = ts_ms;
            }
            if !seen_idr
                && !matches!(
                    nal.nal_unit_type,
                    NalUnitType::Sps | NalUnitType::Pps | NalUnitType::Sei
                )
            {
                continue;
            }
            if let Ok(Some(frame)) = decoder.decode_nal(nal) {
                return Some(DecodedVideoFrame {
                    timestamp_ms: last_ts,
                    image: yuv_frame_to_rgb_scaled(&frame, max_dim),
                });
            }
        }
    }
    seen_idr
        .then(|| decoder.flush())
        .flatten()
        .map(|frame| DecodedVideoFrame {
            timestamp_ms: last_ts,
            image: yuv_frame_to_rgb_scaled(&frame, max_dim),
        })
}

fn decode_h264_seek_wave(
    wave: Vec<H264SeekSample>,
    avcc_bytes: Option<&[u8]>,
    max_dim: u32,
    cancel: &AtomicBool,
) -> Vec<Option<DecodedVideoFrame>> {
    let mut iter = wave.into_iter();
    let Some(first) = iter.next() else {
        return Vec::new();
    };
    if iter.len() == 0 {
        return vec![
            (!cancel.load(Ordering::Relaxed))
                .then(|| decode_h264_seek_sample(first, avcc_bytes, max_dim))
                .flatten(),
        ];
    }
    std::thread::scope(|scope| {
        let handles: Vec<_> = iter
            .map(|sample| {
                scope.spawn(move || {
                    (!cancel.load(Ordering::Relaxed))
                        .then(|| decode_h264_seek_sample(sample, avcc_bytes, max_dim))
                        .flatten()
                })
            })
            .collect();
        let first_frame = (!cancel.load(Ordering::Relaxed))
            .then(|| decode_h264_seek_sample(first, avcc_bytes, max_dim))
            .flatten();
        let mut frames = Vec::with_capacity(handles.len() + 1);
        frames.push(first_frame);
        for handle in handles {
            match handle.join() {
                Ok(frame) => frames.push(frame),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
        frames
    })
}

fn flush_h264_seek_wave(
    wave: &mut Vec<H264SeekSample>,
    wave_bytes: &mut usize,
    avcc_bytes: Option<&[u8]>,
    max_dim: u32,
    cancel: &AtomicBool,
    collector: &mut BoundedCollector<DecodedVideoFrame>,
) -> bool {
    let batch = std::mem::take(wave);
    *wave_bytes = 0;
    if batch.is_empty() {
        return !cancel.load(Ordering::Relaxed);
    }
    let decoded = decode_h264_seek_wave(batch, avcc_bytes, max_dim, cancel);
    if cancel.load(Ordering::Relaxed) {
        return false;
    }
    for frame in decoded.into_iter().flatten() {
        collector.push(frame);
    }
    true
}

/// Frames from all over the clip, each reached by a seek of its own.
fn h264_by_seeking(
    format: &mut dyn FormatReader,
    track_id: u32,
    avcc_bytes: Option<&[u8]>,
    time_base: Option<TimeBase>,
    request: Sampling<'_>,
    duration_ms: u64,
) -> Vec<DecodedVideoFrame> {
    let Sampling {
        max_frames,
        max_dim,
        cancel,
        ..
    } = request;
    let length_size = avcc_bytes
        .and_then(|raw| parse_avcc_config(raw).ok())
        .map(|cfg| cfg.length_size);
    let cores = std::thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get);
    let workers = cores.saturating_sub(2).clamp(1, 4);
    let mut collector = BoundedCollector::new(max_frames, MAX_PREVIEW_BYTES);
    let mut wave = Vec::with_capacity(workers);
    let mut wave_bytes = 0usize;
    let mut last_idr_ts = None;

    for ts_ms in seek_targets_for_request(duration_ms, max_frames) {
        if cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }
        if !h264_seek_wave_has_room(
            collector.retained_bytes,
            wave.len(),
            wave_bytes,
            max_dim,
            workers,
        ) && !flush_h264_seek_wave(
            &mut wave,
            &mut wave_bytes,
            avcc_bytes,
            max_dim,
            cancel,
            &mut collector,
        ) {
            return Vec::new();
        }
        if let Some(sample) = collect_h264_seek_sample(
            format,
            track_id,
            length_size,
            time_base,
            ts_ms,
            MAX_H264_SEEK_SAMPLE_BYTES,
        ) {
            if last_idr_ts == Some(sample.idr_ts) {
                continue;
            }
            last_idr_ts = Some(sample.idr_ts);
            wave_bytes = wave_bytes.saturating_add(sample.bytes);
            wave.push(sample);
        }
    }
    if !flush_h264_seek_wave(
        &mut wave,
        &mut wave_bytes,
        avcc_bytes,
        max_dim,
        cancel,
        &mut collector,
    ) {
        return Vec::new();
    }
    collector.finish()
}

pub(super) fn make_h264_decoder(avcc_bytes: Option<&[u8]>) -> (H264Decoder, Option<usize>) {
    let mut decoder = H264Decoder::new();
    let mut length_size = None;
    if let Some(raw) = avcc_bytes
        && let Ok(cfg) = parse_avcc_config(raw)
    {
        length_size = Some(cfg.length_size);
        for nal in cfg.sps_nals.iter().chain(cfg.pps_nals.iter()) {
            let _ok = decoder.decode_nal(nal);
        }
    }
    (decoder, length_size)
}

/// Frames from the start on, as far as [`MAX_SEQUENTIAL_PACKETS`] go, and
/// whether that was to the end.
fn decode_h264_sequential(
    format: &mut dyn FormatReader,
    track_id: u32,
    avcc_bytes: Option<&[u8]>,
    time_base: Option<TimeBase>,
    request: Sampling<'_>,
    meta: &mut VideoMetadata,
) -> (Vec<DecodedVideoFrame>, bool) {
    let Sampling {
        max_frames,
        max_dim,
        cancel,
        ..
    } = request;
    let (mut decoder, length_size) = make_h264_decoder(avcc_bytes);
    let mut gop: Vec<(i32, u64, RgbImage)> = Vec::new();
    let mut collector = BoundedCollector::new(max_frames, MAX_PREVIEW_BYTES);
    let mut decoded_count = 0usize;
    let mut prev_ts = 0u64;
    let mut last_end_ms = 0u64;
    let mut packets_read = 0usize;

    let flush_gop = |gop: &mut Vec<(i32, u64, RgbImage)>,
                     collector: &mut BoundedCollector<DecodedVideoFrame>| {
        gop.sort_by_key(|(poc, _, _)| *poc);
        for (_, timestamp_ms, image) in gop.drain(..) {
            collector.push(DecodedVideoFrame {
                timestamp_ms,
                image,
            });
        }
    };

    while packets_read < MAX_SEQUENTIAL_PACKETS {
        if cancel.load(Ordering::Relaxed) {
            return (Vec::new(), false);
        }
        let Ok(Some(packet)) = format.next_packet() else {
            break;
        };
        if packet.track_id != track_id {
            continue;
        }
        let ts_ms = time_base.map_or((packets_read as u64).saturating_mul(33), |tb| {
            time_to_ms(tb.calc_time_saturating(packet.pts))
        });
        let dur_ms = time_base.map_or(33, |tb| time_to_ms(tb.calc_duration_saturating(packet.dur)));
        last_end_ms = last_end_ms.max(ts_ms.saturating_add(dur_ms));
        packets_read += 1;

        let nals = if let Some(ls) = length_size {
            parse_avcc(&packet.data, ls)
        } else {
            parse_annex_b(&packet.data)
        };
        for nal in &nals {
            let is_idr = nal.nal_unit_type == NalUnitType::SliceIdr;
            if let Ok(Some(frame)) = decoder.decode_nal(nal) {
                // Convert and downscale immediately so full-resolution YUV planes
                // are dropped before retaining the picture.
                let poc = frame.pic_order_cnt;
                let scaled = yuv_frame_to_rgb_scaled(&frame, max_dim);
                drop(frame);
                gop.push((poc, prev_ts, scaled));
                decoded_count += 1;
            }
            if !gop.is_empty() && (is_idr || gop.len() >= MAX_REORDER_GOP) {
                flush_gop(&mut gop, &mut collector);
            }
        }
        prev_ts = ts_ms;
    }
    if let Some(frame) = decoder.flush() {
        let poc = frame.pic_order_cnt;
        let scaled = yuv_frame_to_rgb_scaled(&frame, max_dim);
        drop(frame);
        gop.push((poc, prev_ts, scaled));
        decoded_count += 1;
    }
    flush_gop(&mut gop, &mut collector);

    if meta.duration_ms == 0 && last_end_ms > 0 {
        meta.duration_ms = last_end_ms;
    }
    if meta.fps.is_none() {
        meta.fps = frame_rate(decoded_count, last_end_ms);
    }

    (collector.finish(), packets_read < MAX_SEQUENTIAL_PACKETS)
}

/// Converts a decoded `rust_h264` YUV frame directly into a display-sized
/// `RgbImage` bounded by `max_dim`, avoiding a full-resolution RGB allocation
/// on 4K/8K frames.
#[expect(
    clippy::cast_sign_loss,
    clippy::cast_possible_truncation,
    reason = "clamped 0..=255 RGB channel values and bounded target dimensions"
)]
pub(crate) fn yuv_frame_to_rgb_scaled(frame: &H264Frame, max_dim: u32) -> RgbImage {
    let src_w = frame.width;
    let src_h = frame.height;
    if max_dim == 0 || (src_w <= max_dim && src_h <= max_dim) || src_w == 0 || src_h == 0 {
        return yuv_frame_to_rgb(frame);
    }
    let scale = f64::from(max_dim) / f64::from(src_w.max(src_h));
    let dst_w = ((f64::from(src_w) * scale).round() as u32).max(1);
    let dst_h = ((f64::from(src_h) * scale).round() as u32).max(1);
    let src_width = src_w as usize;
    let src_height = src_h as usize;
    let dst_width = dst_w as usize;
    let dst_height = dst_h as usize;
    let bps = frame.bytes_per_sample();
    if frame.y.len() < src_width.saturating_mul(src_height).saturating_mul(bps) {
        return RgbImage::new(dst_w, dst_h);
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
    let mut rgb = vec![0u8; dst_width.saturating_mul(dst_height).saturating_mul(3)];

    for dst_row in 0..dst_height {
        let src_row = (((dst_row * 2 + 1) * src_height) / (dst_height * 2)).min(src_height - 1);
        let chroma_row = if has_chroma {
            (src_row >> shift_y).min(chroma_h - 1) * chroma_w
        } else {
            0
        };
        let luma_row = src_row * src_width;
        for dst_col in 0..dst_width {
            let src_col = (((dst_col * 2 + 1) * src_width) / (dst_width * 2)).min(src_width - 1);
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

            let out = (dst_row * dst_width + dst_col) * 3;
            rgb[out] = red;
            rgb[out + 1] = green;
            rgb[out + 2] = blue;
        }
    }
    RgbImage::from_raw(dst_w, dst_h, rgb).unwrap_or_else(|| RgbImage::new(dst_w, dst_h))
}

/// Converts a decoded `rust_h264` YUV (8-bit or 10-bit, 4:2:0 or 4:2:2) frame
/// into an `RgbImage` using ITU-R BT.709 coefficients.
#[expect(
    clippy::cast_sign_loss,
    reason = "clamped 0..=255 RGB channel values convert cleanly to u8"
)]
pub(crate) fn yuv_frame_to_rgb(frame: &H264Frame) -> RgbImage {
    let width = frame.width as usize;
    let height = frame.height as usize;
    let bps = frame.bytes_per_sample();
    if width == 0 || height == 0 || frame.y.len() < width.saturating_mul(height).saturating_mul(bps)
    {
        return RgbImage::new(frame.width.max(1), frame.height.max(1));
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
    let mut rgb = vec![0u8; width.saturating_mul(height).saturating_mul(3)];

    for row in 0..height {
        let chroma_row = if has_chroma {
            (row >> shift_y).min(chroma_h - 1) * chroma_w
        } else {
            0
        };
        let luma_row = row * width;
        for col in 0..width {
            let luma_sample = i32::from(frame.sample(&frame.y, luma_row + col) >> bit_shift);
            let (blue_diff, red_diff) = if has_chroma {
                let chroma_col = (col >> 1).min(chroma_w - 1);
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

            // Fixed-point BT.709 limited-range YCbCr -> RGB.
            let red = ((298 * luma + 459 * chroma_v + 128) >> 8).clamp(0, 255) as u8;
            let green =
                ((298 * luma - 55 * chroma_u - 136 * chroma_v + 128) >> 8).clamp(0, 255) as u8;
            let blue = ((298 * luma + 541 * chroma_u + 128) >> 8).clamp(0, 255) as u8;

            let out = (luma_row + col) * 3;
            rgb[out] = red;
            rgb[out + 1] = green;
            rgb[out + 2] = blue;
        }
    }
    RgbImage::from_raw(frame.width, frame.height, rgb)
        .unwrap_or_else(|| RgbImage::new(frame.width.max(1), frame.height.max(1)))
}

fn target_timestamps(duration_ms: u64, count: usize) -> Vec<u64> {
    if count == 0 {
        return Vec::new();
    }
    if duration_ms == 0 || count == 1 {
        return vec![duration_ms / 10];
    }
    // Span 5%..95% of duration so black fade-in/fade-out endpoints are avoided.
    let start = duration_ms / 20;
    let span = duration_ms.saturating_sub(start.saturating_mul(2)).max(1);
    (0..count)
        .map(|i| start + span.saturating_mul(i as u64) / ((count - 1) as u64))
        .collect()
}

/// Full-range target timestamps for the Stage Video Preview Player (`0%..98%`)
/// so playback starts at frame 0 and scrubbing reaches the end of long videos.
fn stage_target_timestamps(duration_ms: u64, count: usize) -> Vec<u64> {
    if count == 0 {
        return Vec::new();
    }
    if duration_ms == 0 || count == 1 {
        return vec![0];
    }
    let end = duration_ms.saturating_mul(98) / 100;
    (0..count)
        .map(|i| end.saturating_mul(i as u64) / ((count - 1) as u64))
        .collect()
}

fn pick_evenly<T>(mut items: Vec<T>, count: usize) -> Vec<T> {
    if items.len() <= count || count == 0 {
        return items;
    }
    if count == 1 {
        return items.into_iter().take(1).collect();
    }
    let total = items.len();
    let mut keep = vec![false; total];
    for i in 0..count {
        let idx = i * (total - 1) / (count - 1);
        keep[idx] = true;
    }
    let mut out = Vec::with_capacity(count);
    for (idx, item) in items.drain(..).enumerate() {
        if keep[idx] {
            out.push(item);
        }
    }
    out
}

/// Downscales `rgb` proportionally if either edge exceeds `max_dim`.
pub(crate) fn resize_rgb_max(rgb: RgbImage, max_dim: u32) -> RgbImage {
    let (w, h) = rgb.dimensions();
    if max_dim == 0 || (w <= max_dim && h <= max_dim) || w == 0 || h == 0 {
        return rgb;
    }
    let scale = f64::from(max_dim) / f64::from(w.max(h));
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "scale <= 1.0 preserves positive u32 bounds"
    )]
    let (dst_w, dst_h) = (
        (f64::from(w) * scale).round().max(1.0) as u32,
        (f64::from(h) * scale).round().max(1.0) as u32,
    );
    let Ok(src) = Image::from_vec_u8(w, h, rgb.into_raw(), PixelType::U8x3) else {
        return RgbImage::new(dst_w, dst_h);
    };
    let mut dst = Image::new(dst_w, dst_h, PixelType::U8x3);
    let mut resizer = Resizer::new();
    let opts = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));
    if resizer.resize(&src, &mut dst, Some(&opts)).is_err() {
        return RgbImage::new(dst_w, dst_h);
    }
    RgbImage::from_raw(dst_w, dst_h, dst.into_vec()).unwrap_or_else(|| RgbImage::new(dst_w, dst_h))
}

fn mean_luma_diff(a: &RgbImage, b: &RgbImage) -> f32 {
    if a.dimensions() != b.dimensions() {
        return 255.0;
    }
    let a_raw = a.as_raw();
    let b_raw = b.as_raw();
    // Sample every 16th pixel for fast scene-change estimation.
    let mut sum = 0u64;
    let mut count = 0u64;
    for idx in (0..a_raw.len().saturating_sub(2)).step_by(48) {
        let la =
            (u32::from(a_raw[idx]) + u32::from(a_raw[idx + 1]) * 2 + u32::from(a_raw[idx + 2])) / 4;
        let lb =
            (u32::from(b_raw[idx]) + u32::from(b_raw[idx + 1]) * 2 + u32::from(b_raw[idx + 2])) / 4;
        sum += u64::from(la.abs_diff(lb));
        count += 1;
    }
    if count == 0 {
        return 0.0;
    }
    #[expect(clippy::cast_precision_loss, reason = "luma diff average")]
    {
        sum as f32 / count as f32
    }
}

/// Writes a valid Matroska (`.mkv`) video container with a `V_MJPEG` video
/// track (real JPEG-encoded RGB frames at exact timestamps) and an optional
/// 16-bit mono PCM audio track (`A_PCM/INT/LIT`).
///
/// Used by deterministic cross-platform tests and offscreen `just shot`
/// renders without requiring external `ffmpeg` binaries or GPU hardware.
#[cfg(test)]
pub(crate) fn write_test_mkv(
    path: &Path,
    frames: &[(u64, RgbImage)],
    audio_pcm_16k: Option<&[i16]>,
) -> Result<()> {
    use image::codecs::jpeg::JpegEncoder;
    use std::io::Cursor;

    ensure!(!frames.is_empty(), "test mkv requires at least one frame");
    let (width, height) = frames[0].1.dimensions();
    let last_ts = frames.last().map_or(0, |(ts, _)| *ts);
    let step_ms = if frames.len() > 1 {
        frames[1].0.saturating_sub(frames[0].0).max(33)
    } else {
        100
    };
    let duration_ms = last_ts.saturating_add(step_ms);

    let mut jpegs: Vec<(u64, Vec<u8>)> = Vec::with_capacity(frames.len());
    for (ts, img) in frames {
        let mut buf = Cursor::new(Vec::new());
        JpegEncoder::new_with_quality(&mut buf, 85).encode_image(img)?;
        jpegs.push((*ts, buf.into_inner()));
    }

    let tracks_body = build_test_mkv_tracks(width, height, audio_pcm_16k.map(|_| 100));

    // Clusters: one cluster per 25 s keeps SimpleBlock i16 relative timestamps in range.
    let mut clusters = Vec::new();
    let mut cur_cluster_start: Option<u64> = None;
    let mut cur_cluster = Vec::new();

    let flush_cluster = |clusters: &mut Vec<u8>, body: &mut Vec<u8>| {
        if !body.is_empty() {
            ebml_element(clusters, &[0x1F, 0x43, 0xB6, 0x75], body);
            body.clear();
        }
    };

    for (ts_ms, jpeg) in &jpegs {
        if cur_cluster_start.is_none_or(|start| ts_ms.saturating_sub(start) > 25_000) {
            flush_cluster(&mut clusters, &mut cur_cluster);
            cur_cluster_start = Some(*ts_ms);
            ebml_uint(&mut cur_cluster, &[0xE7], *ts_ms); // Cluster Timestamp
        }
        let rel = i16::try_from(ts_ms.saturating_sub(cur_cluster_start.unwrap_or(0))).unwrap_or(0);
        let mut block = Vec::with_capacity(4 + jpeg.len());
        block.push(0x81); // track 1 as VINT
        block.extend_from_slice(&rel.to_be_bytes());
        block.push(0x80); // keyframe flag
        block.extend_from_slice(jpeg);
        ebml_bytes(&mut cur_cluster, &[0xA3], &block); // SimpleBlock
    }
    flush_cluster(&mut clusters, &mut cur_cluster);

    if let Some(pcm) = audio_pcm_16k {
        // Emit PCM audio in 100 ms blocks (1600 samples = 3200 bytes) starting at t=0.
        let mut audio_cluster = Vec::new();
        ebml_uint(&mut audio_cluster, &[0xE7], 0);
        for (idx, chunk) in pcm.chunks(1600).enumerate() {
            let rel = i16::try_from((idx as u64).saturating_mul(100)).unwrap_or(i16::MAX);
            let mut block = Vec::with_capacity(4 + chunk.len() * 2);
            block.push(0x82); // track 2 as VINT
            block.extend_from_slice(&rel.to_be_bytes());
            block.push(0x80);
            for &sample in chunk {
                block.extend_from_slice(&sample.to_le_bytes());
            }
            ebml_bytes(&mut audio_cluster, &[0xA3], &block);
        }
        ebml_element(&mut clusters, &[0x1F, 0x43, 0xB6, 0x75], &audio_cluster);
    }

    std::fs::write(path, test_mkv(duration_ms, &tracks_body, |_| clusters))?;
    Ok(())
}

#[cfg(test)]
fn test_mkv(
    duration_ms: u64,
    tracks: &[u8],
    after_tracks: impl FnOnce(usize) -> Vec<u8>,
) -> Vec<u8> {
    // EBML Header
    let mut ebml_body = Vec::new();
    ebml_uint(&mut ebml_body, &[0x42, 0x86], 1); // EBMLVersion
    ebml_uint(&mut ebml_body, &[0x42, 0xF7], 1); // EBMLReadVersion
    ebml_uint(&mut ebml_body, &[0x42, 0xF2], 4); // EBMLMaxIDLength
    ebml_uint(&mut ebml_body, &[0x42, 0xF3], 8); // EBMLMaxSizeLength
    ebml_bytes(&mut ebml_body, &[0x42, 0x82], b"matroska"); // DocType
    ebml_uint(&mut ebml_body, &[0x42, 0x87], 4); // DocTypeVersion
    ebml_uint(&mut ebml_body, &[0x42, 0x85], 2); // DocTypeReadVersion

    // Segment Info
    let mut info_body = Vec::new();
    ebml_uint(&mut info_body, &[0x2A, 0xD7, 0xB1], 1_000_000); // TimestampScale = 1 ms
    #[expect(clippy::cast_precision_loss, reason = "test fixture duration in ms")]
    ebml_f64(&mut info_body, &[0x44, 0x89], duration_ms as f64);
    ebml_bytes(&mut info_body, &[0x4D, 0x80], b"strikebrain"); // MuxingApp
    ebml_bytes(&mut info_body, &[0x57, 0x41], b"strikebrain"); // WritingApp

    let mut segment = Vec::new();
    ebml_element(&mut segment, &[0x15, 0x49, 0xA9, 0x66], &info_body);
    ebml_element(&mut segment, &[0x16, 0x54, 0xAE, 0x6B], tracks);
    let rest = after_tracks(segment.len());
    segment.extend(rest);

    let mut out = Vec::new();
    ebml_element(&mut out, &[0x1A, 0x45, 0xDF, 0xA3], &ebml_body);
    ebml_element(&mut out, &[0x18, 0x53, 0x80, 0x67], &segment);
    out
}

/// Sound as `mkvmerge` lays it out: packets of 20 ms, eight laced into a
/// block, a cluster every 960 ms and a cue for each.
#[cfg(test)]
pub(crate) fn laced_test_mkv(pcm_16k: &[i16]) -> Vec<u8> {
    const PACKET: usize = 320;
    const LACE: usize = 8;
    const CLUSTER_MS: u64 = 960;
    let clusters = pcm_16k.chunks(PACKET * LACE * 6).zip(0_u64..);
    let clusters = clusters.map(|(sound, n)| {
        let mut body = Vec::new();
        ebml_uint(&mut body, &[0xE7], n * CLUSTER_MS);
        let laces = sound.as_chunks::<{ PACKET * LACE }>().0.iter();
        for (lace, start_ms) in laces.zip((0_i16..).step_by(160)) {
            let mut block = vec![0x82];
            block.extend(start_ms.to_be_bytes());
            block.extend([0x84, 7]);
            block.extend(lace.iter().flat_map(|sample| sample.to_le_bytes()));
            ebml_bytes(&mut body, &[0xA3], &block);
        }
        let mut cluster = Vec::new();
        ebml_element(&mut cluster, &[0x1F, 0x43, 0xB6, 0x75], &body);
        cluster
    });
    let clusters: Vec<Vec<u8>> = clusters.collect();
    let cues_at = |first: usize| {
        let mut points = Vec::new();
        let mut at = first as u64;
        for (cluster, n) in clusters.iter().zip(0_u64..) {
            let mut place = Vec::new();
            ebml_uint(&mut place, &[0xF7], 2);
            ebml_bytes(&mut place, &[0xF1], &at.to_be_bytes());
            let mut point = Vec::new();
            ebml_uint(&mut point, &[0xB3], n * CLUSTER_MS);
            ebml_element(&mut point, &[0xB7], &place);
            ebml_element(&mut points, &[0xBB], &point);
            at += cluster.len() as u64;
        }
        let mut cues = Vec::new();
        ebml_element(&mut cues, &[0x1C, 0x53, 0xBB, 0x6B], &points);
        cues
    };
    let tracks = build_test_mkv_tracks(16, 16, Some(20));
    let duration_ms = clusters.len() as u64 * CLUSTER_MS;
    test_mkv(duration_ms, &tracks, |from| {
        let cues = cues_at(from + cues_at(from).len());
        [cues, clusters.concat()].concat()
    })
}

#[cfg(test)]
fn build_test_mkv_tracks(width: u32, height: u32, audio_packet_ms: Option<u64>) -> Vec<u8> {
    let mut video_settings = Vec::new();
    ebml_uint(&mut video_settings, &[0xB0], u64::from(width));
    ebml_uint(&mut video_settings, &[0xBA], u64::from(height));

    let mut video_track = Vec::new();
    ebml_uint(&mut video_track, &[0xD7], 1);
    ebml_uint(&mut video_track, &[0x73, 0xC5], 1);
    ebml_uint(&mut video_track, &[0x83], 1);
    ebml_bytes(&mut video_track, &[0x86], b"V_MJPEG");
    ebml_element(&mut video_track, &[0xE0], &video_settings);

    let mut tracks_body = Vec::new();
    ebml_element(&mut tracks_body, &[0xAE], &video_track);

    if let Some(packet_ms) = audio_packet_ms {
        let mut audio_settings = Vec::new();
        ebml_f64(&mut audio_settings, &[0xB5], 16_000.0);
        ebml_uint(&mut audio_settings, &[0x9F], 1);
        ebml_uint(&mut audio_settings, &[0x62, 0x64], 16);

        let mut audio_track = Vec::new();
        ebml_uint(&mut audio_track, &[0xD7], 2);
        ebml_uint(&mut audio_track, &[0x73, 0xC5], 2);
        ebml_uint(&mut audio_track, &[0x83], 2);
        ebml_bytes(&mut audio_track, &[0x86], b"A_PCM/INT/LIT");
        ebml_uint(&mut audio_track, &[0x23, 0xE3, 0x83], packet_ms * 1_000_000);
        ebml_element(&mut audio_track, &[0xE1], &audio_settings);
        ebml_element(&mut tracks_body, &[0xAE], &audio_track);
    }
    tracks_body
}

#[cfg(test)]
fn ebml_vint_size(out: &mut Vec<u8>, len: usize) {
    let val = len as u64;
    if val < 0x7F {
        out.push(0x80 | u8::try_from(val).expect("val < 127"));
    } else if val < 0x3FFF {
        let v = 0x4000 | u16::try_from(val).expect("val < 16383");
        out.extend_from_slice(&v.to_be_bytes());
    } else if val < 0x001F_FFFF {
        let v = 0x0020_0000 | u32::try_from(val).expect("val < 2^21");
        let b = v.to_be_bytes();
        out.extend_from_slice(&b[1..4]);
    } else {
        let v = 0x1000_0000 | u32::try_from(val).expect("test mkv < 256MB");
        out.extend_from_slice(&v.to_be_bytes());
    }
}

#[cfg(test)]
fn ebml_element(out: &mut Vec<u8>, id: &[u8], payload: &[u8]) {
    out.extend_from_slice(id);
    ebml_vint_size(out, payload.len());
    out.extend_from_slice(payload);
}

#[cfg(test)]
fn ebml_bytes(out: &mut Vec<u8>, id: &[u8], data: &[u8]) {
    ebml_element(out, id, data);
}

#[cfg(test)]
fn ebml_uint(out: &mut Vec<u8>, id: &[u8], val: u64) {
    let raw = val.to_be_bytes();
    let first_nz = raw.iter().position(|&b| b != 0).unwrap_or(7);
    ebml_element(out, id, &raw[first_nz..]);
}

#[cfg(test)]
fn ebml_f64(out: &mut Vec<u8>, id: &[u8], val: f64) {
    ebml_element(out, id, &val.to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::decode::mp4_box;
    use image::Rgb;
    use std::process::{Command, Stdio};

    fn solid_rgb(w: u32, h: u32, color: [u8; 3]) -> RgbImage {
        RgbImage::from_pixel(w, h, Rgb(color))
    }

    #[test]
    fn oversized_video_is_rejected_before_external_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.mkv");
        File::create(&path)
            .unwrap()
            .set_len(VIDEO_FILE_LIMIT + 1)
            .unwrap();
        let err = probe_video_metadata(&path, &AtomicBool::new(false)).unwrap_err();
        assert!(err.to_string().contains("size limit"), "{err}");
    }

    #[test]
    fn probes_and_decodes_mjpeg_mkv_frames_and_embedded_audio_track() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scene_reel.mkv");
        let frames = vec![
            (0_u64, solid_rgb(160, 90, [220, 40, 40])),
            (1_000_u64, solid_rgb(160, 90, [40, 210, 50])),
            (2_000_u64, solid_rgb(160, 90, [40, 60, 230])),
            (3_000_u64, solid_rgb(160, 90, [230, 210, 40])),
        ];
        // 1 second of 16 kHz mono 440 Hz tone.
        let pcm: Vec<i16> = (0..16_000)
            .map(|i| {
                #[expect(
                    clippy::cast_precision_loss,
                    clippy::cast_possible_truncation,
                    reason = "test audio tone"
                )]
                let sample =
                    ((std::f32::consts::TAU * 440.0 * i as f32 / 16_000.0).sin() * 14_000.0) as i16;
                sample
            })
            .collect();
        write_test_mkv(&path, &frames, Some(&pcm)).unwrap();

        // Must demux cleanly through pure-Rust symphonia without external ffprobe/ffmpeg.
        open_container(&path, open_video(&path).unwrap()).unwrap();

        let meta = probe_video_metadata(&path, &AtomicBool::new(false)).unwrap();
        assert_eq!((meta.width, meta.height), (160, 90));
        assert_eq!(meta.codec, "MJPEG");
        assert!(meta.has_audio);
        assert_eq!(meta.duration_ms, 4_000);

        let (sampled_meta, decoded) =
            extract_sampled_frames(&path, 4, 160, &AtomicBool::new(false)).unwrap();
        assert_eq!(sampled_meta.width, 160);
        assert_eq!(decoded.len(), 4);
        assert_eq!(decoded[0].timestamp_ms, 0);
        assert_eq!(decoded[2].timestamp_ms, 2_000);
        // Frame 0 is predominantly red, frame 1 green, frame 2 blue.
        let p0 = decoded[0].image.get_pixel(80, 45);
        let p1 = decoded[1].image.get_pixel(80, 45);
        let p2 = decoded[2].image.get_pixel(80, 45);
        assert!(p0[0] > 180 && p0[1] < 80);
        assert!(p1[1] > 170 && p1[0] < 80);
        assert!(p2[2] > 180 && p2[0] < 80);

        assert!(soundtrack(&path, &meta, &AtomicBool::new(true)).is_none());
        // Full Stage preview also decodes the embedded audio track cleanly.
        let playback = super::super::open_video_playback(&path, &AtomicBool::new(false)).unwrap();
        assert_eq!(playback.stream.buffered_count(), 4);
        assert!(playback.audio.is_some());
        assert_eq!(playback.audio.unwrap().metadata.sample_rate, 16_000);
    }

    #[test]
    fn yuv_bt709_conversion_maps_luma_and_chroma_accurately() {
        for (yuv, rgb) in [
            ([235, 128, 128], [255, 255, 255]),
            ([16, 128, 128], [0, 0, 0]),
            ([63, 102, 240], [255, 0, 0]),
            ([173, 42, 26], [0, 255, 0]),
            ([32, 240, 118], [0, 0, 255]),
        ] {
            let [y, u, v] = yuv;
            let frame = H264Frame {
                width: 4,
                height: 4,
                y: vec![y; 16],
                u: vec![u; 4],
                v: vec![v; 4],
                pic_order_cnt: 0,
                chroma_format: ChromaFormat::Yuv420,
                bit_depth: 8,
            };
            for image in [yuv_frame_to_rgb(&frame), yuv_frame_to_rgb_scaled(&frame, 2)] {
                let shown = image.get_pixel(1, 1).0;
                let off = shown.iter().zip(rgb).map(|(a, b)| a.abs_diff(b)).max();
                assert!(off <= Some(3), "{yuv:?} shows as {shown:?}, not {rgb:?}");
            }
        }
    }

    #[test]
    fn decodes_real_h264_mp4_via_pure_rust_when_ffmpeg_generates_fixture() {
        let dir = tempfile::tempdir().unwrap();
        let mp4 = dir.path().join("real_h264.mp4");
        let generated = Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=128x96:d=1:r=10",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=128x96:d=1:r=10",
                "-filter_complex",
                "[0:v][1:v]concat=n=2:v=1:a=0[v]",
                "-map",
                "[v]",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "10",
            ])
            .arg(&mp4)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let Ok(status) = generated else {
            require_ffmpeg_in_ci("failed to launch ffmpeg");
            return;
        };
        if !status.success() {
            require_ffmpeg_in_ci("ffmpeg returned non-zero status");
            return;
        }
        // Directly exercise the pure-Rust symphonia isomp4 + rust_h264 decoder
        // (without the external fallback).
        let mut format =
            open_container(&mp4, open_video(&mp4).unwrap()).expect("isomp4 opens real H.264 MP4");
        let (mut meta, track_id, params, time_base) =
            read_container_info(format.as_mut()).expect("read H.264 metadata");
        assert_eq!((meta.width, meta.height), (128, 96));
        assert_eq!(meta.codec, "H.264");
        assert!(meta.duration_ms >= 1_800);
        let frames = decode_h264_sampled(
            format.as_mut(),
            track_id,
            &params,
            time_base,
            Sampling {
                path: &mp4,
                max_frames: 4,
                max_dim: 128,
                cancel: &AtomicBool::new(false),
            },
            &mut meta,
        );
        assert!(
            frames.len() >= 2,
            "expected multiple pure-Rust H.264 frames"
        );
        // First frame is red, last frame is blue.
        let first = frames.first().unwrap().image.get_pixel(64, 48);
        let last = frames.last().unwrap().image.get_pixel(64, 48);
        assert!(
            first[0] > 180 && first[2] < 80,
            "first frame should be red: {first:?}"
        );
        assert!(
            last[2] > 180 && last[0] < 80,
            "last frame should be blue: {last:?}"
        );
    }

    #[test]
    fn bounded_frame_collector_enforces_frame_and_byte_budgets_incrementally() {
        // Each 100×100 RGB frame is 30,000 bytes; budget 150,000 bytes caps at 5 frames.
        let mut collector = BoundedCollector::new(96, 150_000);
        for i in 0..450u64 {
            collector.push(DecodedVideoFrame {
                timestamp_ms: i * 33,
                image: RgbImage::new(100, 100),
            });
            assert!(
                collector.retained_bytes <= 150_000,
                "retained bytes exceeded budget mid-stream: {}",
                collector.retained_bytes
            );
        }
        let frames = collector.finish();
        assert!(frames.len() <= 5);
        assert_eq!(frames.first().unwrap().timestamp_ms, 0);
        assert!(frames.last().unwrap().timestamp_ms >= 10_000);
        // A full collector must keep updating the middle of the timeline.
        // Keeping the opening samples plus one last frame looks frozen.
        assert!(
            frames
                .windows(2)
                .all(|pair| pair[1].timestamp_ms - pair[0].timestamp_ms < 7_500),
            "gaps in playback at {:?}",
            frames.iter().map(|f| f.timestamp_ms).collect::<Vec<_>>()
        );
    }

    #[test]
    fn packets_kept_for_a_preview_stay_within_the_byte_budget() {
        let mut collector = BoundedCollector::new(96, 1_000);
        let packet = |timestamp_ms, len| JpegPacket {
            timestamp_ms,
            data: vec![0; len].into(),
        };
        for i in 0..90 {
            collector.push(packet(i * 33, 300));
            assert!(collector.retained_bytes <= 1_000);
        }
        collector.push(packet(5_000, 1_001));
        let kept: Vec<_> = collector.finish().iter().map(|p| p.timestamp_ms).collect();
        assert_eq!((kept.len(), kept[0], kept[2]), (3, 0, 89 * 33));
    }

    #[test]
    fn yuv_frame_to_rgb_scaled_downscales_directly_preserving_aspect_and_color() {
        let frame = H264Frame {
            width: 320,
            height: 180,
            y: vec![235; 320 * 180],
            u: vec![128; 160 * 90],
            v: vec![128; 160 * 90],
            pic_order_cnt: 0,
            chroma_format: ChromaFormat::Yuv420,
            bit_depth: 8,
        };
        let scaled = yuv_frame_to_rgb_scaled(&frame, 80);
        assert_eq!(scaled.dimensions(), (80, 45));
        let p = scaled.get_pixel(40, 22);
        assert!(p[0] >= 250 && p[1] >= 250 && p[2] >= 250, "got {p:?}");
    }

    #[test]
    fn should_use_seek_sampling_covers_long_videos_and_high_fps_clips() {
        let short_30fps = VideoMetadata {
            duration_ms: 8_000,
            fps: Some(30.0),
            ..VideoMetadata::default()
        };
        assert!(!should_use_seek_sampling(&short_30fps));

        let long_60s = VideoMetadata {
            duration_ms: 60_000,
            fps: Some(30.0),
            ..VideoMetadata::default()
        };
        assert!(should_use_seek_sampling(&long_60s));

        let high_fps_10s = VideoMetadata {
            duration_ms: 10_000,
            fps: Some(60.0),
            ..VideoMetadata::default()
        };
        assert!(should_use_seek_sampling(&high_fps_10s));

        // Stage preview requests (`MAX_STAGE_FRAMES`) span 0%..98% across long videos.
        let targets = seek_targets_for_request(60_000, MAX_STAGE_FRAMES);
        assert_eq!(targets.len(), MAX_STAGE_SEEK_FRAMES);
        assert_eq!(targets[0], 0);
        assert!(*targets.last().unwrap() >= 58_000);
    }

    /// Fails in CI when ffmpeg is missing or errors; local machines without ffmpeg skip.
    fn require_ffmpeg_in_ci(context: &str) {
        assert!(
            std::env::var_os("CI").is_none(),
            "ffmpeg is required in CI: {context}"
        );
    }

    /// Makes a clip with ffmpeg; `false` where there is none to make it.
    fn generate(path: &Path, args: &[&str]) -> bool {
        let mut command = Command::new("ffmpeg");
        command.args(["-nostdin", "-y"]).args(args).arg(path);
        let cancel = AtomicBool::new(false);
        match external::Request::new(&cancel, 96).run(&mut command, 0) {
            Ok(_) => true,
            Err(err) => {
                require_ffmpeg_in_ci(&err.to_string());
                false
            }
        }
    }

    #[test]
    fn a_short_clip_of_many_frames_plays_to_its_end_when_ffmpeg_available() {
        let dir = tempfile::tempdir().unwrap();
        let mp4 = dir.path().join("sixty.mp4");
        let source = "testsrc2=size=96x64:rate=60:duration=12";
        // A keyframe each second, and the encoder's usual one in 250 frames,
        // the last of them at 8.3 s.
        for (keys, end) in [("60", 9_000), ("250", 8_300)] {
            let codec = ["-c:v", "libx264", "-preset", "ultrafast", "-g", keys];
            if !generate(&mp4, &[&["-f", "lavfi", "-i", source][..], &codec].concat()) {
                return;
            }
            let cancel = AtomicBool::new(false);
            for count in [6, MAX_STAGE_FRAMES] {
                let (meta, frames) = extract_sampled_frames(&mp4, count, 96, &cancel).unwrap();
                assert_eq!(frames.len(), count, "keyframes every {keys}");
                let last = frames.last().unwrap().timestamp_ms;
                assert!(last >= end, "{count} frames end at {last} ms");
                let fps = meta.fps.unwrap();
                assert!((59.0..=61.0).contains(&fps), "{fps}");
            }
        }
    }

    #[test]
    fn a_codec_the_container_reader_does_not_know_goes_to_ffmpeg_when_available() {
        let dir = tempfile::tempdir().unwrap();
        let mov = dir.path().join("master.mov");
        let source = "testsrc2=size=96x64:rate=10:duration=2";
        let args = ["-f", "lavfi", "-i", source, "-c:v", "prores_ks"];
        if !generate(&mov, &args) {
            return;
        }
        let cancel = AtomicBool::new(false);
        let (meta, frames) = extract_sampled_frames(&mov, 4, 96, &cancel).unwrap();
        assert_eq!((meta.width, meta.height), (96, 64));
        assert!(!frames.is_empty());
    }

    #[test]
    fn a_turned_clip_read_by_ffmpeg_has_the_size_it_shows_when_available() {
        let dir = tempfile::tempdir().unwrap();
        let level = dir.path().join("level.mov");
        let turned = dir.path().join("turned.mov");
        let source = "testsrc2=size=96x64:rate=10:duration=1";
        let copied = level.to_string_lossy().into_owned();
        let turn = ["-display_rotation", "90", "-i", &copied, "-c", "copy"];
        if !generate(&level, &["-f", "lavfi", "-i", source, "-c:v", "prores_ks"])
            || !generate(&turned, &turn)
        {
            return;
        }
        let cancel = AtomicBool::new(false);
        let probed = probe_video_metadata(&turned, &cancel).unwrap();
        assert_eq!((probed.width, probed.height), (64, 96));
        let (meta, frames) = extract_sampled_frames(&turned, 1, 96, &cancel).unwrap();
        assert_eq!((meta.width, meta.height), (64, 96));
        assert_eq!(frames[0].image.dimensions(), (64, 96));
    }

    #[test]
    fn a_large_video_that_states_no_length_keeps_its_sound() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cut_short.mkv");
        let pictures = [0, 500].map(|ms| (ms, solid_rgb(16, 16, [200, 40, 40])));
        write_test_mkv(&path, &pictures, Some(&vec![900; 16_000])).unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        let length = bytes.windows(3).position(|at| at == [0x44, 0x89, 0x88]);
        bytes[length.unwrap() + 3..][..8].fill(0);
        std::fs::write(&path, bytes).unwrap();
        let grown = File::options().write(true).open(&path).unwrap();
        grown.set_len(crate::audio::AUDIO_FILE_LIMIT + 1).unwrap();
        let never = AtomicBool::new(false);
        let meta = probe_video_metadata(&path, &never).unwrap();
        assert_eq!((meta.has_audio, meta.duration_ms), (true, 0));
        let sound = soundtrack(&path, &meta, &never).expect("its sound");
        assert!(sound.streamed);
        assert_eq!(sound.metadata.sample_rate, 16_000);
    }

    #[test]
    fn the_frame_rate_of_a_clip_is_known_before_it_plays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mkv");
        let even = |n: u64| n * 1000 / 60;
        let uneven = |n: u64| n / 2 * 50 + n % 2 * 10;
        // Pictures in the order they decode: I P B B, a picture each 20 ms.
        let reordered = |n: u64| {
            20 * (n + [0, 2, 0, 0][usize::try_from(n % 4).unwrap()]) - 20 * u64::from(n % 4 > 1)
        };
        let picture = solid_rgb(16, 16, [200, 40, 40]);
        let rate = |times: Vec<u64>| {
            let frames: Vec<_> = times.into_iter().map(|ms| (ms, picture.clone())).collect();
            write_test_mkv(&path, &frames, None).unwrap();
            probe_video_metadata(&path, &AtomicBool::new(false))
                .unwrap()
                .fps
        };
        let near = |fps: Option<f32>, expected: f32| {
            let fps = fps.expect("a rate");
            assert!((fps - expected).abs() < 0.5, "{fps}, not {expected}");
        };
        near(rate((0..90).map(even).collect()), 60.0);
        near(rate((0..91).map(uneven).collect()), 40.0);
        near(rate((0..200).map(reordered).collect()), 50.0);
        assert_eq!(rate(vec![0]), None);
    }

    #[test]
    fn the_frame_rate_of_an_mp4_is_its_whole_clips_when_ffmpeg_available() {
        let dir = tempfile::tempdir().unwrap();
        let source = "testsrc2=size=96x64:rate=60:duration=4";
        let slowing = "select='lt(t,2)+not(mod(n,2))'";
        let encode = ["-c:v", "libx264", "-fps_mode", "vfr", "-vf"];
        for (name, args, expected) in [
            ("steady.mp4", &["null"][..], 60.0),
            ("slowing.mov", &[slowing], 45.0),
            (
                "live.mp4",
                &["null", "-movflags", "frag_keyframe+empty_moov"],
                60.0,
            ),
        ] {
            let path = dir.path().join(name);
            if !generate(
                &path,
                &[&["-f", "lavfi", "-i", source][..], &encode, args].concat(),
            ) {
                return;
            }
            let meta = probe_video_metadata(&path, &AtomicBool::new(false)).unwrap();
            let fps = meta.fps.expect(name);
            assert!((fps - expected).abs() < 1.0, "{name}: {fps}");
        }
    }

    #[test]
    fn a_frame_rate_is_of_the_part_that_was_read() {
        assert_eq!(frame_rate(2_401, 10_000), Some(240.1), "slow motion");
        assert_eq!(frame_rate(450, 7_500), Some(60.0));
        assert_eq!(frame_rate(1, 7_500), None);
        assert_eq!(frame_rate(450, 0), None);
        assert_eq!(frame_rate(450, 10), None, "faster than any clip");
    }

    #[test]
    fn a_single_keyframe_does_not_freeze_a_long_mp4_when_ffmpeg_generates_fixture() {
        let dir = tempfile::tempdir().unwrap();
        let mp4 = dir.path().join("single-keyframe.mp4");
        let mut generate = Command::new("ffmpeg");
        generate
            .args([
                "-nostdin",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=96x64:rate=10:duration=20",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "300",
                "-sc_threshold",
                "0",
            ])
            .arg(&mp4);
        let cancel = AtomicBool::new(false);
        if let Err(err) = external::Request::new(&cancel, 6).run(&mut generate, 0) {
            require_ffmpeg_in_ci(&err.to_string());
            return;
        }
        let mut format = open_container(&mp4, open_video(&mp4).unwrap()).unwrap();
        let (mut meta, id, params, tb) = read_container_info(format.as_mut()).unwrap();
        let frames = decode_h264_sampled(
            format.as_mut(),
            id,
            &params,
            tb,
            Sampling {
                path: &mp4,
                max_frames: MAX_STAGE_FRAMES,
                max_dim: MAX_STAGE_DIM,
                cancel: &AtomicBool::new(false),
            },
            &mut meta,
        );
        assert!(
            frames
                .iter()
                .any(|f| (9_000..11_000).contains(&f.timestamp_ms)),
            "missing middle in {:?}",
            frames.iter().map(|f| f.timestamp_ms).collect::<Vec<_>>()
        );
        assert!(frames.last().unwrap().timestamp_ms >= 19_000);
        assert_ne!(frames.first().unwrap().image, frames.last().unwrap().image);
    }

    #[test]
    fn decodes_long_h264_stage_preview_across_full_duration_when_ffmpeg_available() {
        let dir = tempfile::tempdir().unwrap();
        let mp4 = dir.path().join("long_h264.mp4");
        // 20-second 30-fps H.264 clip (600 frames > MAX_SEQUENTIAL_PACKETS):
        // first 10 s red, final 10 s blue.
        let generated = Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=64x64:d=10:r=30",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=64x64:d=10:r=30",
                "-filter_complex",
                "[0:v][1:v]concat=n=2:v=1:a=0[v]",
                "-map",
                "[v]",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "30",
            ])
            .arg(&mp4)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let Ok(status) = generated else {
            require_ffmpeg_in_ci("failed to launch ffmpeg");
            return;
        };
        if !status.success() {
            require_ffmpeg_in_ci("ffmpeg returned non-zero status");
            return;
        }
        let mut format =
            open_container(&mp4, open_video(&mp4).unwrap()).expect("isomp4 opens long H.264 MP4");
        let (mut meta, track_id, params, time_base) =
            read_container_info(format.as_mut()).expect("read long H.264 metadata");
        assert!(meta.duration_ms >= 19_000);
        let frames = decode_h264_sampled(
            format.as_mut(),
            track_id,
            &params,
            time_base,
            Sampling {
                path: &mp4,
                max_frames: MAX_STAGE_FRAMES,
                max_dim: MAX_STAGE_DIM,
                cancel: &AtomicBool::new(false),
            },
            &mut meta,
        );
        let first = frames.first().expect("first frame");
        let last = frames.last().expect("last frame");
        assert!(
            last.timestamp_ms >= 16_000,
            "expected Stage preview to sample past 16s of 20s video, last ts was {} ms",
            last.timestamp_ms
        );
        let p0 = first.image.get_pixel(32, 32);
        let p_end = last.image.get_pixel(32, 32);
        assert!(p0[0] > 180 && p0[2] < 80, "start should be red: {p0:?}");
        assert!(
            p_end[2] > 180 && p_end[0] < 80,
            "end should be blue: {p_end:?}"
        );
        assert!(
            frames
                .windows(2)
                .all(|pair| pair[0].timestamp_ms < pair[1].timestamp_ms),
            "parallel H.264 seek decode must keep strictly increasing timestamps"
        );
        assert_h264_seek_cancel_and_sample_budget(&mp4);
    }

    fn assert_h264_seek_cancel_and_sample_budget(mp4: &Path) {
        let mut format =
            open_container(mp4, open_video(mp4).unwrap()).expect("reopen long H.264 MP4");
        let (mut meta, track_id, params, time_base) =
            read_container_info(format.as_mut()).expect("reread long H.264 metadata");
        let cancelled = decode_h264_sampled(
            format.as_mut(),
            track_id,
            &params,
            time_base,
            Sampling {
                path: mp4,
                max_frames: MAX_STAGE_FRAMES,
                max_dim: MAX_STAGE_DIM,
                cancel: &AtomicBool::new(true),
            },
            &mut meta,
        );
        assert!(cancelled.is_empty());

        let length_size = params
            .extra_data
            .iter()
            .find(|e| e.id == extra_data::VIDEO_EXTRA_DATA_ID_AVC_DECODER_CONFIG)
            .and_then(|e| parse_avcc_config(&e.data).ok())
            .map(|cfg| cfg.length_size);
        let rejected =
            collect_h264_seek_sample(format.as_mut(), track_id, length_size, time_base, 0, 1);
        assert!(rejected.is_none());
        let accepted = collect_h264_seek_sample(
            format.as_mut(),
            track_id,
            length_size,
            time_base,
            0,
            MAX_H264_SEEK_SAMPLE_BYTES,
        )
        .expect("bounded H.264 seek sample");
        assert!(accepted.bytes > 0 && accepted.bytes <= MAX_H264_SEEK_SAMPLE_BYTES);
    }

    #[test]
    fn h264_seek_wave_budget_bounds_buffered_compressed_and_decoded_bytes() {
        assert!(h264_seek_wave_has_room(MAX_PREVIEW_BYTES, 0, 0, 960, 4));
        assert!(h264_seek_wave_has_room(0, 3, 2 * 1024 * 1024, 960, 4));
        assert!(!h264_seek_wave_has_room(0, 4, 2 * 1024 * 1024, 960, 4));
        assert!(!h264_seek_wave_has_room(
            MAX_PREVIEW_BYTES - MAX_H264_SEEK_SAMPLE_BYTES,
            1,
            1024 * 1024,
            960,
            4
        ));
        assert!(!h264_seek_wave_has_room(0, 1, 0, 4_096, 4));
    }

    fn turned_movie(quarter_turns: usize) -> Vec<u8> {
        const ONE: i32 = 0x0001_0000;
        let [a, b, c, d] = [
            [ONE, 0, 0, ONE],
            [0, ONE, -ONE, 0],
            [-ONE, 0, 0, -ONE],
            [0, -ONE, ONE, 0],
        ][quarter_turns];
        let matrix = [a, b, 0, c, d, 0, 0, 0, 0x4000_0000].map(i32::to_be_bytes);
        let header = mp4_box(*b"tkhd", &[&[0; 40], matrix.as_flattened(), &[0; 8]]);
        let handler = mp4_box(*b"hdlr", &[&[0; 8], b"vide", &[0; 13]]);
        let media = mp4_box(*b"mdia", &[&handler]);
        mp4_box(*b"moov", &[&mp4_box(BOX_TRACK, &[&header, &media])])
    }

    #[test]
    fn a_turn_is_read_from_the_boxes_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("phone.mov");
        for (quarter_turns, degrees) in [(0, 0), (1, 90), (2, 180), (3, 270)] {
            let file = [mp4_box(*b"free", &[&[0; 5]]), turned_movie(quarter_turns)].concat();
            std::fs::write(&path, file).unwrap();
            assert_eq!(mp4_rotation_degrees(&path), degrees);
        }
    }

    #[test]
    fn a_box_whose_size_wraps_around_ends_the_search_for_a_turn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crafted.mkv");
        let frames = [(0, solid_rgb(64, 48, [200, 40, 40]))];
        write_test_mkv(&path, &frames, None).unwrap();
        let wrapping = (u64::MAX - 15).to_be_bytes();
        let crafted = [
            &*mp4_box(*b"free", &[&[0; 8]]),
            &1u32.to_be_bytes(),
            b"free",
            &wrapping,
            &std::fs::read(&path).unwrap(),
        ]
        .concat();
        std::fs::write(&path, crafted).unwrap();
        let (_, decoded) = extract_sampled_frames(&path, 1, 64, &AtomicBool::new(false)).unwrap();
        assert_eq!(decoded.len(), 1);
    }

    #[test]
    fn boxes_beyond_any_real_file_end_the_search_for_a_turn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("boxes.mov");
        let empty = mp4_box(*b"free", &[]);
        let turned = |boxes: usize| [empty.repeat(boxes), turned_movie(1)].concat();
        std::fs::write(&path, turned(200)).unwrap();
        assert_eq!(mp4_rotation_degrees(&path), 90);
        std::fs::write(&path, turned(200_000)).unwrap();
        assert_eq!(mp4_rotation_degrees(&path), 0);
    }

    #[test]
    fn mp4_tkhd_rotation_matrix_detects_phone_orientations() {
        assert_eq!(rotation_from_matrix(0x0001_0000, 0, 0, 0x0001_0000), 0);
        assert_eq!(rotation_from_matrix(0, 0x0001_0000, -0x0001_0000, 0), 90);
        assert_eq!(rotation_from_matrix(-0x0001_0000, 0, 0, -0x0001_0000), 180);
        assert_eq!(rotation_from_matrix(0, -0x0001_0000, 0x0001_0000, 0), 270);

        let img = RgbImage::from_fn(4, 2, |x, y| {
            Rgb([u8::try_from(x).unwrap(), u8::try_from(y).unwrap(), 0])
        });
        let rot90 = apply_rotation(img.clone(), 90);
        assert_eq!((rot90.width(), rot90.height()), (2, 4));
        let rot270 = apply_rotation(img, 270);
        assert_eq!((rot270.width(), rot270.height()), (2, 4));
    }

    #[test]
    fn yuv_conversion_handles_odd_dimension_monochrome_and_short_chroma() {
        let odd = H264Frame {
            width: 15,
            height: 15,
            y: vec![128; 15 * 15],
            u: vec![128; 7 * 7],
            v: vec![128; 7 * 7],
            pic_order_cnt: 0,
            chroma_format: ChromaFormat::Yuv420,
            bit_depth: 8,
        };
        let full = yuv_frame_to_rgb(&odd);
        assert_eq!((full.width(), full.height()), (15, 15));
        let scaled = yuv_frame_to_rgb_scaled(&odd, 8);
        assert_eq!((scaled.width(), scaled.height()), (8, 8));

        let tiny = H264Frame {
            width: 1,
            height: 1,
            y: vec![235],
            u: Vec::new(),
            v: Vec::new(),
            pic_order_cnt: 0,
            chroma_format: ChromaFormat::Yuv420,
            bit_depth: 8,
        };
        let tiny_rgb = yuv_frame_to_rgb(&tiny);
        assert_eq!((tiny_rgb.width(), tiny_rgb.height()), (1, 1));
    }
}
