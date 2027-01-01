//! Pure-Rust audio decoding, metadata extraction (ID3/Vorbis/MP4/RIFF `acid` &
//! `smpl` chunks + filename BPM/Key heuristics), and peak/RMS waveform analysis.

use std::fs::File;
use std::io::{ErrorKind, Read as _, Seek as _, SeekFrom};
use std::num::NonZero;
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use anyhow::{Context as _, Result, anyhow, ensure};
use symphonia::core::codecs::audio::{
    AudioCodecId, AudioCodecParameters, AudioDecoder, AudioDecoderOptions, well_known,
};
use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::common::Tier;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, Track, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::{MetadataOptions, MetadataRevision, StandardTag};
use symphonia::core::packet::Packet;
use symphonia::core::units::{Time, TimeBase, Timestamp};
use symphonia_opus::OpusDecoder;

fn open_audio_limited(path: &Path, limit: u64) -> Result<File> {
    let (file, meta) = crate::stage::load::open_regular(path)?
        .with_context(|| format!("Not a regular audio file: {}", path.display()))?;
    anyhow::ensure!(meta.len() <= limit, "audio file exceeds size limit");
    Ok(file)
}

fn open_audio(path: &Path) -> Result<File> {
    open_audio_limited(path, AUDIO_FILE_LIMIT)
}

/// Maximum audio file size opened by the Stage waveform player: 256 MB.
pub(crate) const AUDIO_FILE_LIMIT: u64 = 256 * 1024 * 1024;

/// Maximum interleaved `f32` samples kept in RAM for instant zero-latency
/// playback (~128 MB, ~5.5 min stereo at 48 kHz; covers every sample library
/// one-shot, loop, and full-length track).
const MAX_PLAYBACK_SAMPLES: usize = 32 * 1024 * 1024;

const MAX_AUDIO_SAMPLE_RATE: u32 = 384_000;
const MAX_INDEX_MONO_SAMPLES: usize = 16 * 1024 * 1024;
const MAX_INITIAL_RESERVE_SAMPLES: usize = 1024 * 1024;

/// Default horizontal waveform bin count for the full Stage Waveform Player.
pub(crate) const STAGE_WAVEFORM_BINS: usize = 240;

/// Technical and musical metadata extracted from an audio file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AudioMetadata {
    pub(crate) duration_ms: u64,
    pub(crate) sample_rate: u32,
    pub(crate) channels: u16,
    pub(crate) bits_per_sample: Option<u32>,
    pub(crate) codec: String,
    pub(crate) title: Option<String>,
    pub(crate) artist: Option<String>,
    pub(crate) album: Option<String>,
    pub(crate) bpm: Option<u32>,
    pub(crate) musical_key: Option<String>,
    /// Embedded RIFF `smpl` loop start and end sample frame indices, when valid.
    pub(crate) loop_frames: Option<(u64, u64)>,
}

impl AudioMetadata {
    /// Human-readable channel layout label.
    #[must_use]
    pub(crate) fn channel_label(&self) -> String {
        match self.channels {
            0 => "Unknown".to_owned(),
            1 => "Mono".to_owned(),
            2 => "Stereo".to_owned(),
            n => format!("{n} ch"),
        }
    }

    /// Formatted sample rate (`44.1 kHz`, `48 kHz`, `96 kHz`, etc.).
    #[must_use]
    pub(crate) fn sample_rate_label(&self) -> String {
        if self.sample_rate == 0 {
            return String::new();
        }
        if self.sample_rate.is_multiple_of(1000) {
            format!("{} kHz", self.sample_rate / 1000)
        } else {
            let tenths = (u64::from(self.sample_rate) + 50) / 100;
            format!("{}.{} kHz", tenths / 10, tenths % 10)
        }
    }

    /// Concatenated lexical metadata string for FTS5 indexing (`ENG-16`).
    #[must_use]
    pub(crate) fn fts_text(&self) -> String {
        let mut parts = Vec::new();
        if let Some(title) = &self.title {
            parts.push(title.clone());
        }
        if let Some(artist) = &self.artist {
            parts.push(artist.clone());
        }
        if let Some(album) = &self.album {
            parts.push(album.clone());
        }
        if let Some(bpm) = self.bpm {
            parts.push(format!("{bpm}bpm {bpm} bpm"));
        }
        if let Some(key) = &self.musical_key {
            parts.push(key.clone());
        }
        if !self.codec.is_empty() {
            parts.push(self.codec.clone());
        }
        parts.join(" ")
    }
}

/// Downsampled amplitude envelope (`peak` and `rms` in `0.0..=1.0`) for
/// crisp waveform rendering.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct WaveformPeaks {
    /// `(peak, rms)` per horizontal bin.
    pub(crate) buckets: Vec<(f32, f32)>,
}

/// Fully decoded audio ready for the Stage Waveform Player and zero-latency
/// playback.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DecodedAudio {
    pub(crate) metadata: AudioMetadata,
    pub(crate) peaks: WaveformPeaks,
    /// Interleaved `f32` PCM samples (`channels` samples per frame).
    pub(crate) samples: Arc<[f32]>,
    pub(crate) total_frames: u64,
    pub(crate) streamed: bool,
}

impl DecodedAudio {
    pub(crate) fn playable_ms(&self) -> u64 {
        if self.streamed {
            return self.metadata.duration_ms;
        }
        let frames = self.samples.len() / usize::from(self.metadata.channels).max(1);
        (frames as u64)
            .saturating_mul(1000)
            .checked_div(u64::from(self.metadata.sample_rate))
            .unwrap_or(0)
    }
}

/// Formats milliseconds as `M:SS` (or `H:MM:SS` for >= 1 hour, `0:00.X` for
/// short <10 s samples when `precise` is set).
#[must_use]
pub(crate) fn format_duration_ms(ms: u64, precise: bool) -> String {
    let total_secs = ms / 1000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else if precise && total_secs < 60 {
        let tenths = (ms % 1000) / 100;
        format!("{mins}:{secs:02}.{tenths}")
    } else {
        format!("{mins}:{secs:02}")
    }
}

fn codec_registry() -> &'static CodecRegistry {
    static REGISTRY: OnceLock<CodecRegistry> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        let mut codecs = CodecRegistry::new();
        symphonia::default::register_enabled_codecs(&mut codecs);
        codecs.register_audio_decoder_at_tier::<OpusDecoder>(Tier::Fallback);
        codecs
    })
}

fn header_params(track: &Track) -> Result<&AudioCodecParameters> {
    track
        .codec_params
        .as_ref()
        .and_then(symphonia::core::codecs::CodecParameters::audio)
        .ok_or_else(|| anyhow!("track missing audio codec parameters"))
}

/// A track's decoder, the format that comes out of it, which the header can
/// misstate, and the track's length in frames of that format.
fn decoder_for(
    track: &Track,
) -> Result<(Box<dyn AudioDecoder>, AudioCodecParameters, Option<u64>)> {
    let params = header_params(track)?;
    let length_is_a_guess = matches!(
        params.codec,
        well_known::CODEC_ID_MP1 | well_known::CODEC_ID_MP2 | well_known::CODEC_ID_MP3
    ) && track.delay.is_none()
        && track.padding.is_none();
    let decoder = codec_registry()
        .make_audio_decoder(
            params,
            &AudioDecoderOptions::default().gapless(!length_is_a_guess),
        )
        .map_err(|e| anyhow!("create audio decoder: {e}"))?;
    let sound = decoder.codec_params().clone();
    let frames = track.num_frames.filter(|&frames| frames > 0);
    let frames = match (params.sample_rate, sound.sample_rate) {
        (Some(stated), Some(real)) if stated > 0 && stated != real => {
            frames.map(|frames| frames.saturating_mul(u64::from(real)) / u64::from(stated))
        }
        _ => frames,
    };
    Ok((decoder, sound, frames))
}

fn metadata_of(params: &AudioCodecParameters, format: &mut dyn FormatReader) -> AudioMetadata {
    let mut meta = AudioMetadata {
        sample_rate: params.sample_rate.unwrap_or(0),
        channels: params
            .channels
            .as_ref()
            .map_or(0, |c| u16::try_from(c.count()).unwrap_or(u16::MAX)),
        bits_per_sample: params.bits_per_sample.or(params.bits_per_coded_sample),
        codec: codec_label(params.codec).to_owned(),
        ..AudioMetadata::default()
    };
    if let Some(rev) = format.metadata().current() {
        apply_metadata_revision(&mut meta, rev);
    }
    meta
}

fn length_ms(
    format: &dyn FormatReader,
    track: &Track,
    frames: Option<u64>,
    sample_rate: Option<u32>,
) -> u64 {
    if let Some(frames) = frames
        && let Some(sample_rate) = sample_rate.filter(|&rate| rate > 0)
    {
        return frames.saturating_mul(1000) / u64::from(sample_rate);
    }
    let media = format.media_info();
    let in_ms = |length: Option<_>, base: Option<TimeBase>| {
        let time = base?.calc_duration_saturating(length?);
        u64::try_from(time.as_millis()).ok().filter(|&ms| ms > 0)
    };
    in_ms(track.duration, track.time_base)
        .or_else(|| in_ms(media.duration, media.time_base))
        .unwrap_or(0)
}

fn codec_label(id: AudioCodecId) -> &'static str {
    if id == well_known::CODEC_ID_FLAC {
        "FLAC"
    } else if id == well_known::CODEC_ID_MP3
        || id == well_known::CODEC_ID_MP2
        || id == well_known::CODEC_ID_MP1
    {
        "MP3"
    } else if id == well_known::CODEC_ID_AAC {
        "AAC"
    } else if id == well_known::CODEC_ID_ALAC {
        "ALAC"
    } else if id == well_known::CODEC_ID_VORBIS {
        "Vorbis"
    } else if id == well_known::CODEC_ID_OPUS {
        "Opus"
    } else if id == well_known::CODEC_ID_ADPCM_MS
        || id == well_known::CODEC_ID_ADPCM_IMA_WAV
        || id == well_known::CODEC_ID_ADPCM_IMA_QT
    {
        "ADPCM"
    } else {
        "PCM"
    }
}

/// Fast header-only probe that reads container specs & tags without decoding
/// audio packets.
pub(crate) fn probe_audio_metadata(path: &Path) -> Result<AudioMetadata> {
    probe_audio_metadata_limited(path, AUDIO_FILE_LIMIT)
}

fn probe_audio_metadata_limited(path: &Path, limit: u64) -> Result<AudioMetadata> {
    let mut file = open_audio_limited(path, limit)?;
    let riff_meta = inspect_riff(&mut file)?;
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let mss = MediaSourceStream::new(Box::new(file), MediaSourceStreamOptions::default());
    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| anyhow!("probe audio header: {e}"))?;

    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| anyhow!("no audio track found"))?;
    let (params, frames) = if let Ok((_, params, frames)) = decoder_for(track) {
        (params, frames)
    } else {
        let frames = track.num_frames.filter(|&frames| frames > 0);
        (header_params(track)?.clone(), frames)
    };
    let duration_ms = length_ms(format.as_ref(), track, frames, params.sample_rate);
    let mut meta = metadata_of(&params, format.as_mut());
    meta.duration_ms = duration_ms;
    complete_metadata(&mut meta, &riff_meta, path);
    Ok(meta)
}

/// Fills in what the tags leave out: from the RIFF chunks, then from the
/// file's name.
fn complete_metadata(meta: &mut AudioMetadata, riff: &AudioMetadata, path: &Path) {
    meta.bpm = meta.bpm.or(riff.bpm);
    meta.loop_frames = riff.loop_frames;
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        apply_filename_fallbacks(name, meta);
    }
}

#[cfg(test)]
pub(crate) fn decode_audio(path: &Path, bins: usize) -> Result<DecodedAudio> {
    decode_audio_cancellable(path, bins, &AtomicBool::new(false))
}

pub(crate) fn decode_audio_cancellable(
    path: &Path,
    bins: usize,
    cancel: &AtomicBool,
) -> Result<DecodedAudio> {
    decode_for_playback(path, bins, MAX_PLAYBACK_SAMPLES, cancel)
}

pub(crate) fn decode_video_soundtrack(path: &Path, cancel: &AtomicBool) -> Result<DecodedAudio> {
    ensure!(!cancel.load(Ordering::Relaxed), "Audio decode cancelled");
    let limit = crate::video::VIDEO_FILE_LIMIT;
    let file_len = open_audio_limited(path, limit)?.metadata()?.len();
    if file_len <= AUDIO_FILE_LIMIT {
        return decode_for_playback(path, 0, MAX_PLAYBACK_SAMPLES, cancel);
    }
    let mut metadata = probe_audio_metadata_limited(path, limit)?;
    let mut stream = AudioStream::open_limited(path, limit)?;
    if metadata.sample_rate == 0 || metadata.channels == 0 {
        let mut probe_buf = std::collections::VecDeque::new();
        let _read = stream.read_frames(&mut probe_buf, 1, cancel)?;
        metadata.sample_rate = stream.sample_rate();
        metadata.channels = u16::try_from(stream.channels()).unwrap_or(u16::MAX);
    }
    ensure!(
        metadata.sample_rate > 0 && metadata.channels > 0,
        "video soundtrack missing sample format"
    );
    Ok(DecodedAudio {
        total_frames: frames_in(&metadata),
        metadata,
        peaks: WaveformPeaks::default(),
        samples: Arc::from([]),
        streamed: true,
    })
}

pub(crate) fn decode_without_waveform(path: &Path, cancel: &AtomicBool) -> Result<DecodedAudio> {
    decode_for_playback(path, 0, MAX_PLAYBACK_SAMPLES, cancel)
}

pub(crate) fn decode_for_playback(
    path: &Path,
    bins: usize,
    sample_limit: usize,
    cancel: &AtomicBool,
) -> Result<DecodedAudio> {
    ensure!(!cancel.load(Ordering::Relaxed), "Audio decode cancelled");
    let probed = probe_audio_metadata(path).unwrap_or_default();
    let samples = frames_in(&probed).saturating_mul(u64::from(probed.channels.max(1)));
    let fits = samples <= sample_limit as u64;
    if fits && let Some(decoded) = decode_bounded(path, bins, sample_limit, cancel)? {
        return Ok(decoded);
    }
    let (metadata, peaks) = if fits || bins > 0 || probed.channels == 0 {
        decode_waveform_peaks_streaming(path, bins, cancel)?
    } else {
        (probed, WaveformPeaks::default())
    };
    AudioStream::open(path)?;
    Ok(DecodedAudio {
        total_frames: frames_in(&metadata),
        metadata,
        peaks,
        samples: Arc::from([]),
        streamed: true,
    })
}

fn frames_in(metadata: &AudioMetadata) -> u64 {
    metadata
        .duration_ms
        .saturating_mul(u64::from(metadata.sample_rate))
        / 1000
}

pub(crate) struct AudioStream {
    path: std::path::PathBuf,
    file_limit: u64,
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    first_ts: i64,
    sample_rate: u32,
    channels: usize,
    next_frame: u64,
    wanted_frame: u64,
    placed: bool,
    ended: bool,
    /// Its reader may hold packets from before a seek.
    used: bool,
    scratch: Vec<f32>,
}

impl AudioStream {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        Self::open_limited(path, AUDIO_FILE_LIMIT)
    }

    pub(crate) fn open_limited(path: &Path, limit: u64) -> Result<Self> {
        let file = open_audio_limited(path, limit)?;
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let mss = MediaSourceStream::new(Box::new(file), MediaSourceStreamOptions::default());
        let format = symphonia::default::get_probe()
            .probe(
                &hint,
                mss,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .map_err(|e| anyhow!("probe audio stream: {e}"))?;
        let track = format
            .default_track(TrackType::Audio)
            .ok_or_else(|| anyhow!("no audio track found"))?;
        let track_id = track.id;
        let time_base = track.time_base;
        let first_ts = track.start_ts.get().max(0);
        let (decoder, params, _) = decoder_for(track)?;
        let sample_rate = params.sample_rate.unwrap_or(0);
        let channels = params
            .channels
            .as_ref()
            .map_or(0, symphonia::core::audio::Channels::count)
            .max(1);
        Ok(Self {
            path: path.to_path_buf(),
            file_limit: limit,
            format,
            decoder,
            track_id,
            time_base,
            first_ts,
            sample_rate,
            channels,
            next_frame: 0,
            wanted_frame: 0,
            placed: false,
            ended: false,
            used: false,
            scratch: Vec::new(),
        })
    }

    pub(crate) fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub(crate) fn channels(&self) -> usize {
        self.channels
    }

    pub(crate) fn next_frame(&self) -> u64 {
        self.next_frame
    }

    pub(crate) fn ended(&self) -> bool {
        self.ended
    }

    pub(crate) fn seek_frame(&mut self, target: u64) -> Result<()> {
        if self.used {
            *self = Self::open_limited(&self.path, self.file_limit)?;
        }
        if target > 0 && !self.move_reader_before(target) {
            *self = Self::open_limited(&self.path, self.file_limit)?;
        }
        self.wanted_frame = target;
        Ok(())
    }

    fn warm_up_frames(&self) -> u64 {
        u64::from(self.sample_rate) / 2
    }

    fn move_reader_before(&mut self, target: u64) -> bool {
        let Some(ts) = self.timestamp_at(target.saturating_sub(self.warm_up_frames())) else {
            return false;
        };
        self.used = true;
        let track_id = self.track_id;
        let to = || SeekTo::Timestamp { ts, track_id };
        let sought = self
            .format
            .seek(SeekMode::Accurate, to())
            .or_else(|_| self.format.seek(SeekMode::Coarse, to()));
        self.decoder.reset();
        self.next_frame = 0;
        self.placed = false;
        sought
            .ok()
            .and_then(|sought| self.frame_at(sought.actual_ts))
            .is_some_and(|frame| frame <= target)
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "a frame number is far below 2^52"
    )]
    fn timestamp_at(&self, frame: u64) -> Option<Timestamp> {
        let secs = frame as f64 / f64::from(NonZero::new(self.sample_rate)?.get());
        let since_first = self
            .time_base?
            .calc_timestamp(Time::try_from_secs_f64(secs)?)?;
        let ts = since_first.get().checked_add(self.first_ts)?;
        Some(Timestamp::new(ts))
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a time from the first frame on, in frames"
    )]
    fn frame_at(&self, ts: Timestamp) -> Option<u64> {
        let since_first = Timestamp::new(ts.get().saturating_sub(self.first_ts));
        let secs = self
            .time_base?
            .calc_time_saturating(since_first)
            .as_secs_f64();
        (self.sample_rate > 0).then(|| (secs * f64::from(self.sample_rate)).round().max(0.0) as u64)
    }

    fn frames_of(&self, packet: &Packet) -> Option<Range<u64>> {
        let start = packet.pts.saturating_add(packet.trim_start);
        Some(self.frame_at(start)?..self.frame_at(start.saturating_add(packet.dur))?)
    }

    pub(crate) fn read_frames(
        &mut self,
        out: &mut std::collections::VecDeque<f32>,
        min_frames: usize,
        cancel: &AtomicBool,
    ) -> Result<usize> {
        self.used = true;
        let mut produced = 0_usize;
        while produced < min_frames && !self.ended && !cancel.load(Ordering::Relaxed) {
            let packet = match self.format.next_packet() {
                Ok(Some(packet)) => packet,
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(SymphoniaError::IoError(err)) if err.kind() != ErrorKind::UnexpectedEof => {
                    if produced > 0 {
                        break;
                    }
                    return Err(anyhow!("read stream packet: {err}"));
                }
                Err(SymphoniaError::DecodeError(err)) if !self.placed => {
                    return Err(anyhow!("read stream packet: {err}"));
                }
                Ok(None) | Err(_) => {
                    self.ended = true;
                    break;
                }
            };
            if packet.track_id != self.track_id {
                continue;
            }
            let moved = !self.placed && self.wanted_frame > 0;
            let place = if moved { self.frames_of(&packet) } else { None };
            if let Some(place) = &place
                && !place.is_empty()
                && place.end.saturating_add(self.warm_up_frames()) <= self.wanted_frame
            {
                self.next_frame = place.end;
                continue;
            }
            let audio_buf = match self.decoder.decode(&packet) {
                Ok(buf) => buf,
                Err(SymphoniaError::DecodeError(_)) => continue,
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(err) => return Err(anyhow!("decode stream packet: {err}")),
            };
            let frames = audio_buf.frames();
            if frames == 0 {
                continue;
            }
            let spec = audio_buf.spec();
            if self.sample_rate == 0 {
                self.sample_rate = spec.rate();
            }
            let ch = spec.channels().count().max(1);
            self.channels = ch;
            self.scratch.clear();
            audio_buf.copy_to_vec_interleaved::<f32>(&mut self.scratch);
            if let Some(place) = place {
                self.next_frame = place.start;
            }
            self.placed = true;
            let avail_frames = self.scratch.len() / ch;
            let drop_frames = usize::try_from(self.wanted_frame.saturating_sub(self.next_frame))
                .unwrap_or(usize::MAX)
                .min(avail_frames);
            self.next_frame += avail_frames as u64;
            out.extend(&self.scratch[drop_frames * ch..avail_frames * ch]);
            produced += avail_frames - drop_frames;
        }
        Ok(produced)
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "channel count averages bounded audio frames"
)]
pub(crate) fn decode_mono_slice(
    path: &Path,
    start_ms: u64,
    end_ms: u64,
) -> Result<(u32, Vec<f32>)> {
    if end_ms <= start_ms {
        return Ok((0, Vec::new()));
    }
    let mut stream = AudioStream::open(path)?;
    let sr = stream.sample_rate();
    if sr == 0 {
        return Ok((0, Vec::new()));
    }
    let start_frame = start_ms.saturating_mul(u64::from(sr)) / 1000;
    let end_frame = end_ms.saturating_mul(u64::from(sr)) / 1000;
    let want_frames = usize::try_from(end_frame.saturating_sub(start_frame))
        .unwrap_or(0)
        .min(super::resample::one_shot_frames(sr));
    if want_frames == 0 {
        return Ok((sr, Vec::new()));
    }
    stream.seek_frame(start_frame)?;
    let cancel = AtomicBool::new(false);
    let mut buf = std::collections::VecDeque::new();
    let _ = stream.read_frames(&mut buf, want_frames, &cancel)?;
    let ch = stream.channels().max(1);
    let inv_ch = 1.0 / (ch as f32);
    let frames = (buf.len() / ch).min(want_frames);
    let mut mono = Vec::with_capacity(frames);
    let slice = buf.make_contiguous();
    for frame in slice[..frames * ch].chunks_exact(ch) {
        let sum: f32 = frame.iter().copied().filter(|s| s.is_finite()).sum();
        mono.push(sum * inv_ch);
    }
    Ok((sr, mono))
}

pub(crate) fn decode_waveform_peaks_streaming(
    path: &Path,
    bins: usize,
    cancel: &AtomicBool,
) -> Result<(AudioMetadata, WaveformPeaks)> {
    ensure!(!cancel.load(Ordering::Relaxed), "Audio decode cancelled");
    let bins = bins.max(1);
    let mut file = open_audio(path)?;
    let riff_meta = inspect_riff(&mut file)?;

    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let mss = MediaSourceStream::new(Box::new(file), MediaSourceStreamOptions::default());
    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| anyhow!("probe audio: {e}"))?;

    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| anyhow!("no audio track found"))?;
    let track_id = track.id;
    let (mut decoder, params, hinted_frames) = decoder_for(track)?;
    let mut meta = metadata_of(&params, format.as_mut());

    let hinted_ms = match (hinted_frames, meta.sample_rate) {
        (Some(frames), sr) if sr > 0 => frames.saturating_mul(1000) / u64::from(sr),
        _ => 0,
    };

    if hinted_ms > 30_000
        && let Some(total_frames) = hinted_frames
        && total_frames > bins as u64 * 256
    {
        if let Some(peaks) = sample_peaks_by_seek(
            format.as_mut(),
            decoder.as_mut(),
            track_id,
            total_frames,
            bins,
            &mut meta,
            cancel,
        )? {
            if let Some(rev) = format.metadata().current() {
                apply_metadata_revision(&mut meta, rev);
            }
            complete_metadata(&mut meta, &riff_meta, path);
            if meta.sample_rate > 0 {
                meta.duration_ms = total_frames.saturating_mul(1000) / u64::from(meta.sample_rate);
            }
            return Ok((meta, peaks));
        }
        rewind_or_reopen_audio(path, &hint, track_id, &mut format, &mut decoder)?;
    }

    let (peaks, total_frames) = stream_peaks_all_packets(
        format.as_mut(),
        decoder.as_mut(),
        track_id,
        hinted_frames,
        bins,
        &mut meta,
        cancel,
    )?;

    if let Some(rev) = format.metadata().current() {
        apply_metadata_revision(&mut meta, rev);
    }
    complete_metadata(&mut meta, &riff_meta, path);
    let final_frames = if total_frames > 0 {
        total_frames
    } else {
        hinted_frames.unwrap_or(0)
    };
    if meta.sample_rate > 0 {
        meta.duration_ms = final_frames.saturating_mul(1000) / u64::from(meta.sample_rate);
    }
    Ok((meta, peaks))
}

fn rewind_or_reopen_audio(
    path: &Path,
    hint: &Hint,
    track_id: u32,
    format: &mut Box<dyn FormatReader>,
    decoder: &mut Box<dyn AudioDecoder>,
) -> Result<()> {
    if format
        .seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time: Time::try_new(0, 0).expect("zero time is valid"),
                track_id: Some(track_id),
            },
        )
        .is_ok()
    {
        decoder.reset();
        return Ok(());
    }
    let reopened = open_audio(path)?;
    let mss = MediaSourceStream::new(Box::new(reopened), MediaSourceStreamOptions::default());
    *format = symphonia::default::get_probe()
        .probe(
            hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| anyhow!("re-probe audio after seek fallback: {e}"))?;
    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| anyhow!("no audio track found"))?;
    (*decoder, ..) = decoder_for(track)?;
    Ok(())
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "stratified waveform peak sampling over bounded thumbnail bins"
)]
fn sample_peaks_by_seek(
    format: &mut dyn FormatReader,
    decoder: &mut dyn AudioDecoder,
    track_id: u32,
    total_frames: u64,
    bins: usize,
    meta: &mut AudioMetadata,
    cancel: &AtomicBool,
) -> Result<Option<WaveformPeaks>> {
    let mut buckets = Vec::with_capacity(bins);
    let mut scratch = Vec::new();
    let window_frames = (total_frames / bins as u64).clamp(512, 4096) as usize;
    let max_failed_seeks = (bins / 8).max(1);
    let mut failed_seeks = 0_usize;

    for bin in 0..bins {
        ensure!(!cancel.load(Ordering::Relaxed), "Audio decode cancelled");
        let secs = if meta.sample_rate > 0 {
            (bin as f64 / bins as f64) * (total_frames as f64 / f64::from(meta.sample_rate))
        } else {
            return Ok(None);
        };
        let Some(time) = Time::try_from_secs_f64(secs) else {
            return Ok(None);
        };
        if format
            .seek(
                SeekMode::Coarse,
                SeekTo::Time {
                    time,
                    track_id: Some(track_id),
                },
            )
            .is_err()
        {
            failed_seeks += 1;
            if bin == 0 || failed_seeks > max_failed_seeks {
                return Ok(None);
            }
            buckets.push((0.0, 0.0));
            continue;
        }
        decoder.reset();

        let mut peak = 0.0_f32;
        let mut sum_sq = 0.0_f64;
        let mut count = 0_usize;
        let mut matched_packets = 0_usize;
        for _ in 0..64 {
            if matched_packets >= 8 {
                break;
            }
            if cancel.load(Ordering::Relaxed) {
                anyhow::bail!("Audio decode cancelled");
            }
            let Ok(Some(packet)) = format.next_packet() else {
                break;
            };
            if packet.track_id != track_id {
                continue;
            }
            matched_packets += 1;
            let Ok(audio_buf) = decoder.decode(&packet) else {
                continue;
            };
            if audio_buf.frames() == 0 {
                continue;
            }
            let spec = audio_buf.spec();
            if meta.sample_rate == 0 {
                meta.sample_rate = spec.rate();
            }
            let ch = spec.channels().count().max(1);
            if meta.channels == 0 {
                meta.channels = u16::try_from(ch).unwrap_or(u16::MAX);
            }
            scratch.clear();
            audio_buf.copy_to_vec_interleaved::<f32>(&mut scratch);
            let inv_ch = 1.0 / (ch as f32);
            for frame in scratch.chunks_exact(ch) {
                let mut mono = 0.0_f32;
                for &s in frame {
                    let abs = s.abs();
                    if abs > peak {
                        peak = abs;
                    }
                    mono += s;
                }
                mono *= inv_ch;
                sum_sq += f64::from(mono) * f64::from(mono);
                count += 1;
                if count >= window_frames {
                    break;
                }
            }
            if count >= window_frames {
                break;
            }
        }
        if count == 0 && bin == 0 {
            return Ok(None);
        }
        let rms = if count > 0 {
            (sum_sq / count as f64).sqrt() as f32
        } else {
            0.0
        };
        buckets.push((peak.clamp(0.0, 1.0), rms.clamp(0.0, 1.0)));
    }
    Ok(Some(WaveformPeaks { buckets }))
}

fn stream_peaks_all_packets(
    format: &mut dyn FormatReader,
    decoder: &mut dyn AudioDecoder,
    track_id: u32,
    hinted_frames: Option<u64>,
    bins: usize,
    meta: &mut AudioMetadata,
    cancel: &AtomicBool,
) -> Result<(WaveformPeaks, u64)> {
    const STREAM_CHUNKS: usize = 512;
    let target_bins = hinted_frames
        .filter(|&n| n > 0)
        .map_or(STREAM_CHUNKS, |_| bins);
    let mut peaks = vec![0.0_f32; target_bins];
    let mut sum_sqs = vec![0.0_f64; target_bins];
    let mut counts = vec![0_u64; target_bins];
    let mut scratch = Vec::new();
    let mut total_frames: u64 = 0;
    let mut dynamic = DynamicPeakStream::new(STREAM_CHUNKS);

    loop {
        ensure!(!cancel.load(Ordering::Relaxed), "Audio decode cancelled");
        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => {
                break;
            }
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(err) => {
                if total_frames > 0 && is_packet_damage(&err) {
                    break;
                }
                return Err(anyhow!("read audio packet: {err}"));
            }
        };
        if packet.track_id != track_id {
            continue;
        }
        let audio_buf = match decoder.decode(&packet) {
            Ok(buf) => buf,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(err) => return Err(anyhow!("decode audio packet: {err}")),
        };
        if audio_buf.frames() == 0 {
            continue;
        }
        let spec = audio_buf.spec();
        if meta.sample_rate == 0 {
            meta.sample_rate = spec.rate();
        }
        let ch = spec.channels().count().max(1);
        if meta.channels == 0 {
            meta.channels = u16::try_from(ch).unwrap_or(u16::MAX);
        }
        scratch.clear();
        audio_buf.copy_to_vec_interleaved::<f32>(&mut scratch);

        if let Some(known_total) = hinted_frames.filter(|&n| n > 0) {
            accumulate_known_total_peaks(
                &scratch,
                ch,
                bins,
                known_total,
                &mut peaks,
                &mut sum_sqs,
                &mut counts,
                &mut total_frames,
            );
        } else {
            dynamic.push(&scratch, ch, &mut total_frames);
        }
    }

    let chunk_peaks = dynamic.finish();
    Ok((
        finalize_streamed_peaks(
            hinted_frames.is_some_and(|n| n > 0),
            bins,
            &peaks,
            &sum_sqs,
            &counts,
            &chunk_peaks,
        ),
        total_frames,
    ))
}

struct DynamicPeakStream {
    cap: usize,
    chunks: Vec<(f32, f64, u64)>,
    cur_peak: f32,
    cur_sq: f64,
    cur_count: u64,
    chunk_span: u64,
}

impl DynamicPeakStream {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            chunks: Vec::new(),
            cur_peak: 0.0,
            cur_sq: 0.0,
            cur_count: 0,
            chunk_span: 256,
        }
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "channel count averages bounded audio frames"
    )]
    fn push(&mut self, scratch: &[f32], ch: usize, total_frames: &mut u64) {
        let inv_ch = 1.0 / (ch as f32);
        for frame in scratch.chunks_exact(ch) {
            let mut mono = 0.0_f32;
            for &s in frame {
                let abs = s.abs();
                if abs > self.cur_peak {
                    self.cur_peak = abs;
                }
                mono += s;
            }
            mono *= inv_ch;
            self.cur_sq += f64::from(mono) * f64::from(mono);
            self.cur_count += 1;
            *total_frames = total_frames.saturating_add(1);
            if self.cur_count >= self.chunk_span {
                self.chunks
                    .push((self.cur_peak, self.cur_sq, self.cur_count));
                self.cur_peak = 0.0;
                self.cur_sq = 0.0;
                self.cur_count = 0;
                if self.chunks.len() >= self.cap * 2 {
                    self.chunks = collapse_peak_chunks(&self.chunks, self.cap);
                    self.chunk_span = self.chunk_span.saturating_mul(2);
                }
            }
        }
    }

    fn finish(mut self) -> Vec<(f32, f64, u64)> {
        if self.cur_count > 0 {
            self.chunks
                .push((self.cur_peak, self.cur_sq, self.cur_count));
        }
        self.chunks
    }
}

#[expect(
    clippy::cast_precision_loss,
    clippy::too_many_arguments,
    reason = "tight streaming peak accumulator updating caller-owned bins"
)]
fn accumulate_known_total_peaks(
    scratch: &[f32],
    ch: usize,
    bins: usize,
    known_total: u64,
    peaks: &mut [f32],
    sum_sqs: &mut [f64],
    counts: &mut [u64],
    total_frames: &mut u64,
) {
    let inv_ch = 1.0 / (ch as f32);
    for frame in scratch.chunks_exact(ch) {
        let idx = ((u128::from(*total_frames) * bins as u128) / u128::from(known_total))
            .min((bins - 1) as u128) as usize;
        let mut mono = 0.0_f32;
        for &s in frame {
            let abs = s.abs();
            if abs > peaks[idx] {
                peaks[idx] = abs;
            }
            mono += s;
        }
        mono *= inv_ch;
        sum_sqs[idx] += f64::from(mono) * f64::from(mono);
        counts[idx] += 1;
        *total_frames = total_frames.saturating_add(1);
    }
}

fn collapse_peak_chunks(chunks: &[(f32, f64, u64)], cap: usize) -> Vec<(f32, f64, u64)> {
    let mut merged = Vec::with_capacity(cap);
    for pair in chunks.chunks(2) {
        let (p0, s0, c0) = pair[0];
        let (p1, s1, c1) = pair.get(1).copied().unwrap_or((0.0, 0.0, 0));
        merged.push((p0.max(p1), s0 + s1, c0 + c1));
    }
    merged
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "finalizing normalized per-bin RMS waveform amplitudes"
)]
fn finalize_streamed_peaks(
    has_known_total: bool,
    bins: usize,
    peaks: &[f32],
    sum_sqs: &[f64],
    counts: &[u64],
    chunk_peaks: &[(f32, f64, u64)],
) -> WaveformPeaks {
    if has_known_total {
        let buckets = (0..bins)
            .map(|i| {
                let rms = if counts[i] > 0 {
                    (sum_sqs[i] / counts[i] as f64).sqrt() as f32
                } else {
                    0.0
                };
                (peaks[i].clamp(0.0, 1.0), rms.clamp(0.0, 1.0))
            })
            .collect();
        return WaveformPeaks { buckets };
    }
    if chunk_peaks.is_empty() {
        return WaveformPeaks {
            buckets: vec![(0.0, 0.0); bins],
        };
    }
    let m = chunk_peaks.len();
    let buckets = (0..bins)
        .map(|b| {
            let start = (b * m) / bins;
            let end = (((b + 1) * m) / bins).max(start + 1).min(m);
            let mut pk = 0.0_f32;
            let mut sq = 0.0_f64;
            let mut cnt = 0_u64;
            for &(p, s, c) in &chunk_peaks[start..end] {
                pk = pk.max(p);
                sq += s;
                cnt += c;
            }
            let rms = if cnt > 0 {
                (sq / cnt as f64).sqrt() as f32
            } else {
                0.0
            };
            (pk.clamp(0.0, 1.0), rms.clamp(0.0, 1.0))
        })
        .collect();
    WaveformPeaks { buckets }
}

fn decode_bounded(
    path: &Path,
    bins: usize,
    sample_limit: usize,
    cancel: &AtomicBool,
) -> Result<Option<DecodedAudio>> {
    ensure!(!cancel.load(Ordering::Relaxed), "Audio decode cancelled");
    let mut file = open_audio(path)?;
    let riff_meta = inspect_riff(&mut file)?;

    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let mss = MediaSourceStream::new(Box::new(file), MediaSourceStreamOptions::default());
    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| anyhow!("probe audio: {e}"))?;

    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| anyhow!("no audio track found"))?;
    let track_id = track.id;
    let (mut decoder, params, hinted_frames) = decoder_for(track)?;
    let mut meta = metadata_of(&params, format.as_mut());

    let Some((samples, total_frames)) = decode_track_packets(
        format.as_mut(),
        decoder.as_mut(),
        track_id,
        hinted_frames,
        &mut meta,
        sample_limit,
        cancel,
    )?
    else {
        return Ok(None);
    };

    if let Some(rev) = format.metadata().current() {
        apply_metadata_revision(&mut meta, rev);
    }
    complete_metadata(&mut meta, &riff_meta, path);

    let final_frames = if total_frames > 0 {
        total_frames
    } else {
        hinted_frames.unwrap_or(0)
    };
    if meta.sample_rate > 0 {
        meta.duration_ms = final_frames.saturating_mul(1000) / u64::from(meta.sample_rate);
    }

    let ch = usize::from(meta.channels).max(1);
    let peaks = compute_peaks(&samples, ch, bins);

    Ok(Some(DecodedAudio {
        metadata: meta,
        peaks,
        samples: samples.into(),
        total_frames: final_frames,
        streamed: false,
    }))
}

/// Decodes an already-opened audio file directly into mono `f32` PCM samples
/// plus extracted metadata, stopping after `max_seconds` of audio to bound RAM
/// and CPU on multi-hour recordings during semantic indexing.
pub(crate) fn decode_mono_from_file(
    mut file: File,
    path: &Path,
    max_seconds: u64,
) -> Result<(AudioMetadata, Vec<f32>)> {
    let len = file.metadata()?.len();
    anyhow::ensure!(len <= AUDIO_FILE_LIMIT, "audio file exceeds size limit");

    let riff_meta = inspect_riff(&mut file)?;
    let (mut meta, mono) = decode_mono_from_source(Box::new(file), path, max_seconds)?;
    complete_metadata(&mut meta, &riff_meta, path);
    Ok((meta, mono))
}

fn decode_mono_from_source(
    source: Box<dyn MediaSource>,
    path: &Path,
    max_seconds: u64,
) -> Result<(AudioMetadata, Vec<f32>)> {
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let mss = MediaSourceStream::new(source, MediaSourceStreamOptions::default());
    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .context("probe audio")?;

    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| anyhow!("no audio track found"))?;
    let track_id = track.id;
    let (mut decoder, params, hinted_frames) = decoder_for(track)?;
    let mut meta = metadata_of(&params, format.as_mut());

    let (mono, total_frames) = decode_track_mono(
        format.as_mut(),
        decoder.as_mut(),
        track_id,
        hinted_frames,
        max_seconds,
        &mut meta,
    )?;

    if let Some(rev) = format.metadata().current() {
        apply_metadata_revision(&mut meta, rev);
    }
    let final_frames = if total_frames > 0 {
        total_frames
    } else {
        hinted_frames.unwrap_or(0)
    };
    if meta.sample_rate > 0 {
        meta.duration_ms = final_frames.saturating_mul(1000) / u64::from(meta.sample_rate);
    }
    Ok((meta, mono))
}

fn is_packet_damage(err: &SymphoniaError) -> bool {
    !matches!(err, SymphoniaError::IoError(io) if io.kind() != ErrorKind::InvalidData)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "channel count is a small integer (<= 32) used for mono downmix averaging"
)]
fn decode_track_mono(
    format: &mut dyn FormatReader,
    decoder: &mut dyn AudioDecoder,
    track_id: u32,
    hinted_frames: Option<u64>,
    max_seconds: u64,
    meta: &mut AudioMetadata,
) -> Result<(Vec<f32>, u64)> {
    ensure!(
        meta.sample_rate <= MAX_AUDIO_SAMPLE_RATE,
        "Audio sample rate exceeds supported limit: {} Hz",
        meta.sample_rate
    );
    let mut mono = Vec::new();
    let mut scratch = Vec::new();
    let mut total_frames: u64 = 0;

    if let Some(n_frames) = hinted_frames
        && meta.sample_rate > 0
    {
        let cap = max_seconds
            .saturating_mul(u64::from(meta.sample_rate))
            .min(MAX_INDEX_MONO_SAMPLES as u64);
        if let Ok(est) = usize::try_from(n_frames.min(cap)) {
            mono.reserve(est.min(MAX_INITIAL_RESERVE_SAMPLES));
        }
    }

    loop {
        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => {
                break;
            }
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(err) => {
                if total_frames > 0 && is_packet_damage(&err) {
                    break;
                }
                return Err(err).context("read audio packet");
            }
        };
        if packet.track_id != track_id {
            continue;
        }
        let audio_buf = match decoder.decode(&packet) {
            Ok(buf) => buf,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(err) => return Err(anyhow!("decode audio packet: {err}")),
        };
        let frames = audio_buf.frames();
        if frames == 0 {
            continue;
        }
        let spec = audio_buf.spec();
        if meta.sample_rate == 0 {
            meta.sample_rate = spec.rate();
        }
        ensure!(
            meta.sample_rate <= MAX_AUDIO_SAMPLE_RATE,
            "Audio sample rate exceeds supported limit: {} Hz",
            meta.sample_rate
        );
        let ch = spec.channels().count().max(1);
        if meta.channels == 0 {
            meta.channels = u16::try_from(ch).unwrap_or(u16::MAX);
        }

        let max_frames =
            usize::try_from(max_seconds.saturating_mul(u64::from(meta.sample_rate.max(1))))
                .unwrap_or(usize::MAX)
                .min(MAX_INDEX_MONO_SAMPLES);
        let remaining = max_frames.saturating_sub(mono.len());
        if remaining == 0 {
            break;
        }

        scratch.clear();
        audio_buf.copy_to_vec_interleaved::<f32>(&mut scratch);
        let avail_frames = (scratch.len() / ch).min(remaining);
        let inv_ch = 1.0 / (ch as f32);
        for frame in scratch[..avail_frames * ch].chunks_exact(ch) {
            let mut sum = 0.0_f32;
            for &s in frame {
                if s.is_finite() {
                    sum += s;
                }
            }
            mono.push(sum * inv_ch);
        }
        total_frames = total_frames.saturating_add(avail_frames as u64);
        if mono.len() >= max_frames {
            break;
        }
    }
    Ok((mono, total_frames))
}

fn decode_track_packets(
    format: &mut dyn FormatReader,
    decoder: &mut dyn AudioDecoder,
    track_id: u32,
    hinted_frames: Option<u64>,
    meta: &mut AudioMetadata,
    sample_limit: usize,
    cancel: &AtomicBool,
) -> Result<Option<(Vec<f32>, u64)>> {
    let mut samples = Vec::new();
    let mut scratch = Vec::new();
    let mut total_frames: u64 = 0;
    let mut channels = usize::from(meta.channels);

    if let Some(n_frames) = hinted_frames
        && channels > 0
        && let Ok(est) = usize::try_from(n_frames.saturating_mul(channels as u64))
    {
        samples.reserve(est.min(sample_limit).min(MAX_INITIAL_RESERVE_SAMPLES));
    }

    loop {
        ensure!(!cancel.load(Ordering::Relaxed), "Audio decode cancelled");
        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => {
                break;
            }
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(err) => {
                if total_frames > 0 && is_packet_damage(&err) {
                    break;
                }
                return Err(anyhow!("read audio packet: {err}"));
            }
        };
        if packet.track_id != track_id {
            continue;
        }
        let audio_buf = match decoder.decode(&packet) {
            Ok(buf) => buf,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(err) => return Err(anyhow!("decode audio packet: {err}")),
        };
        let frames = audio_buf.frames();
        if frames == 0 {
            continue;
        }
        let spec = audio_buf.spec();
        if meta.sample_rate == 0 {
            meta.sample_rate = spec.rate();
        }
        let ch = spec.channels().count().max(1);
        if channels == 0 {
            channels = ch;
            meta.channels = u16::try_from(ch).unwrap_or(u16::MAX);
        }

        total_frames = total_frames.saturating_add(frames as u64);
        scratch.clear();
        audio_buf.copy_to_vec_interleaved::<f32>(&mut scratch);
        if samples.len() + scratch.len() > sample_limit {
            return Ok(None);
        }
        samples.extend_from_slice(&scratch);
    }
    Ok(Some((samples, total_frames)))
}

/// Computes `bins` `(peak, rms)` buckets from interleaved `f32` PCM samples.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "per-bin frame counts and 0..=1 RMS values convert cleanly for waveform display"
)]
pub(crate) fn compute_peaks(samples: &[f32], channels: usize, bins: usize) -> WaveformPeaks {
    let ch = channels.max(1);
    let total_frames = samples.len() / ch;
    if total_frames == 0 || bins == 0 {
        return WaveformPeaks {
            buckets: vec![(0.0, 0.0); bins],
        };
    }

    let mut buckets = Vec::with_capacity(bins);
    for bin in 0..bins {
        let start = (bin * total_frames) / bins;
        let end = (((bin + 1) * total_frames) / bins)
            .max(start + 1)
            .min(total_frames);
        let mut peak = 0.0_f32;
        let mut sum_sq = 0.0_f64;
        let mut count = 0_usize;
        for frame in start..end {
            let base = frame * ch;
            let mut mono = 0.0_f32;
            for c in 0..ch {
                let s = samples.get(base + c).copied().unwrap_or(0.0);
                let abs = s.abs();
                if abs > peak {
                    peak = abs;
                }
                mono += s;
            }
            mono /= ch as f32;
            sum_sq += f64::from(mono) * f64::from(mono);
            count += 1;
        }
        let rms = if count > 0 {
            (sum_sq / count as f64).sqrt() as f32
        } else {
            0.0
        };
        buckets.push((peak.clamp(0.0, 1.0), rms.clamp(0.0, 1.0)));
    }
    WaveformPeaks { buckets }
}

fn apply_metadata_revision(meta: &mut AudioMetadata, rev: &MetadataRevision) {
    let all_tags = rev
        .media
        .tags
        .iter()
        .chain(rev.per_track.iter().flat_map(|t| t.metadata.tags.iter()));
    for tag in all_tags {
        if let Some(std_tag) = &tag.std {
            match std_tag {
                StandardTag::TrackTitle(v) if meta.title.is_none() => {
                    meta.title = non_empty(v);
                }
                StandardTag::Artist(v) if meta.artist.is_none() => {
                    meta.artist = non_empty(v);
                }
                StandardTag::Album(v) if meta.album.is_none() => {
                    meta.album = non_empty(v);
                }
                StandardTag::Bpm(v) if meta.bpm.is_none() => {
                    if let Ok(bpm) = u32::try_from(*v)
                        && (30..=300).contains(&bpm)
                    {
                        meta.bpm = Some(bpm);
                    }
                }
                StandardTag::InitialKey(v) if meta.musical_key.is_none() => {
                    meta.musical_key = normalize_key_text(v);
                }
                _ => {}
            }
        }
        let key_upper = tag.raw.key.to_ascii_uppercase();
        if meta.bpm.is_none() && matches!(key_upper.as_str(), "BPM" | "TBPM" | "TEMPO") {
            let text = tag.raw.value.to_string();
            if let Some(bpm) = parse_bpm_number(&text) {
                meta.bpm = Some(bpm);
            }
        } else if meta.musical_key.is_none()
            && matches!(
                key_upper.as_str(),
                "KEY" | "TKEY" | "INITIALKEY" | "MUSICALKEY"
            )
        {
            let text = tag.raw.value.to_string();
            meta.musical_key = normalize_key_text(&text);
        }
    }
}

fn non_empty(s: &str) -> Option<String> {
    let trimmed = s.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "BPM is explicitly range-checked to 30.0..=300.0 before rounding to u32"
)]
fn parse_bpm_number(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    let val: f32 = trimmed.parse().ok()?;
    if (30.0..=300.0).contains(&val) {
        Some(val.round() as u32)
    } else {
        None
    }
}

/// Scans RIFF WAV sub-chunks for optional `acid` (BPM) and `smpl` (loop points)
/// chunks commonly embedded in commercial sample libraries.
fn inspect_riff(file: &mut File) -> Result<AudioMetadata> {
    let mut meta = AudioMetadata::default();
    apply_riff_chunks_reader(file, &mut meta);
    file.rewind().context("rewind audio file after RIFF scan")?;
    Ok(meta)
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "RIFF acid tempo float is checked in 30.0..=300.0 before rounding"
)]
fn apply_riff_chunks_reader(file: &mut File, meta: &mut AudioMetadata) {
    let mut header = [0u8; 12];
    if file.read_exact(&mut header).is_err()
        || &header[0..4] != b"RIFF"
        || &header[8..12] != b"WAVE"
    {
        return;
    }
    let mut chunks_seen = 0_usize;
    while chunks_seen < 64 {
        chunks_seen += 1;
        let mut chunk_hdr = [0u8; 8];
        if file.read_exact(&mut chunk_hdr).is_err() {
            break;
        }
        let id = &chunk_hdr[0..4];
        let size = u32::from_le_bytes([chunk_hdr[4], chunk_hdr[5], chunk_hdr[6], chunk_hdr[7]]);
        let padded = u64::from(size) + u64::from(size & 1);
        if id == b"acid" && size >= 24 && meta.bpm.is_none() {
            let mut buf = [0u8; 24];
            if file.read_exact(&mut buf).is_ok() {
                let tempo = f32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]);
                if tempo.is_finite() && (30.0..=300.0).contains(&tempo) {
                    meta.bpm = Some(tempo.round() as u32);
                }
                drop(file.seek(SeekFrom::Current(
                    i64::try_from(padded.saturating_sub(24)).unwrap_or(0),
                )));
                continue;
            }
        } else if id == b"smpl" && size >= 60 && meta.loop_frames.is_none() {
            let mut buf = [0u8; 60];
            if file.read_exact(&mut buf).is_ok() {
                let num_loops = u32::from_le_bytes([buf[28], buf[29], buf[30], buf[31]]);
                if num_loops > 0 {
                    // Loop entry starts at byte 36: cue_id(4), type(4), start(4), end(4).
                    let start = u32::from_le_bytes([buf[44], buf[45], buf[46], buf[47]]);
                    let end = u32::from_le_bytes([buf[48], buf[49], buf[50], buf[51]]);
                    if end > start {
                        let last_included = u64::from(end) + 1;
                        meta.loop_frames = Some((u64::from(start), last_included));
                    }
                }
                drop(file.seek(SeekFrom::Current(
                    i64::try_from(padded.saturating_sub(60)).unwrap_or(0),
                )));
                continue;
            }
        }
        if file
            .seek(SeekFrom::Current(i64::try_from(padded).unwrap_or(i64::MAX)))
            .is_err()
        {
            break;
        }
    }
}

/// Extracts BPM and Musical Key hints from standard sample-pack filenames such
/// as `Kick_128bpm_Fm.wav`, `Pad-120_BPM-C#min.flac`, or `Bass_95bpm_Amaj.wav`.
fn apply_filename_fallbacks(filename: &str, meta: &mut AudioMetadata) {
    let stem = Path::new(filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(filename);
    let tokens: Vec<&str> = stem
        .split(['_', '-', ' ', '(', ')', '[', ']', '.'])
        .filter(|t| !t.is_empty())
        .collect();

    if meta.bpm.is_none() {
        for (i, tok) in tokens.iter().enumerate() {
            let lower = tok.to_ascii_lowercase();
            if let Some(num) = lower
                .strip_suffix("bpm")
                .or_else(|| lower.strip_prefix("bpm"))
                && let Some(bpm) = parse_bpm_number(num)
            {
                meta.bpm = Some(bpm);
                break;
            }
            if lower == "bpm" {
                if let Some(prev) = i.checked_sub(1).and_then(|j| tokens.get(j))
                    && let Some(bpm) = parse_bpm_number(prev)
                {
                    meta.bpm = Some(bpm);
                    break;
                }
                if let Some(next) = tokens.get(i + 1)
                    && let Some(bpm) = parse_bpm_number(next)
                {
                    meta.bpm = Some(bpm);
                    break;
                }
            }
        }
    }

    if meta.musical_key.is_none() {
        for (i, tok) in tokens.iter().enumerate() {
            if let Some(key) = parse_filename_key_token(tok, tokens.get(i + 1).copied()) {
                meta.musical_key = Some(key);
                break;
            }
        }
    }
}

fn normalize_key_text(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 12 {
        return None;
    }
    let mut chars = trimmed.chars();
    let first = chars.next()?;
    if !matches!(first, 'A'..='G' | 'a'..='g') {
        return None;
    }
    let note = first.to_ascii_uppercase();
    let rest = chars.as_str();
    let (acc, qual) = if let Some(r) = rest.strip_prefix('#') {
        ("#", r)
    } else if let Some(r) = rest.strip_prefix('b') {
        ("b", r)
    } else {
        ("", rest)
    };
    let q = qual.trim().to_ascii_lowercase();
    let suffix = match q.as_str() {
        "" | "maj" | "major" => "",
        "m" | "min" | "minor" => "m",
        _ => return None,
    };
    Some(format!("{note}{acc}{suffix}"))
}

/// Strict filename-token key parser: requires either an accidental (`#`/`b`) or
/// an explicit quality suffix (`m`/`min`/`maj`/`minor`/`major`) so ordinary
/// words like `"a"`, `"am"`, or `"c"` never false-positive. The lone `m` is
/// lowercase: `AM` is the time of day.
fn parse_filename_key_token(tok: &str, next: Option<&str>) -> Option<String> {
    let mut chars = tok.chars();
    let note = chars.next()?;
    if !matches!(note, 'A'..='G') {
        return None;
    }
    let rest = chars.as_str();
    let (acc, qual) = if let Some(r) = rest.strip_prefix('#') {
        ("#", r)
    } else if let Some(r) = rest.strip_prefix('b') {
        ("b", r)
    } else {
        ("", rest)
    };
    let q = qual.to_ascii_lowercase();
    match q.as_str() {
        // As in "AM", the time of day.
        "m" if qual == "M" && acc.is_empty() => None,
        "m" | "min" | "minor" => Some(format!("{note}{acc}m")),
        "maj" | "major" => Some(format!("{note}{acc}")),
        "" if !acc.is_empty() => {
            if let Some(follow) = next {
                match follow.to_ascii_lowercase().as_str() {
                    "min" | "minor" => return Some(format!("{note}{acc}m")),
                    "maj" | "major" => return Some(format!("{note}{acc}")),
                    _ => {}
                }
            }
            Some(format!("{note}{acc}"))
        }
        "" => {
            let follow = next?.to_ascii_lowercase();
            match follow.as_str() {
                "min" | "minor" => Some(format!("{note}m")),
                "maj" | "major" => Some(format!("{note}")),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Writes a valid 16-bit PCM RIFF WAV file with optional `acid` BPM and `smpl`
/// loop chunks. Used by unit tests.
#[cfg(test)]
#[expect(
    clippy::cast_possible_truncation,
    reason = "synthetic test WAV payloads fit well within u32 RIFF chunk lengths"
)]
pub(crate) fn write_test_wav(
    path: &Path,
    sample_rate: u32,
    channels: u16,
    samples_i16: &[i16],
    acid_bpm: Option<f32>,
    smpl_loop: Option<(u32, u32)>,
) -> std::io::Result<()> {
    let data_bytes = (samples_i16.len() * 2) as u32;
    let byte_rate = sample_rate * u32::from(channels) * 2;
    let block_align = channels * 2;

    let mut body = Vec::new();
    body.extend_from_slice(b"WAVE");
    // fmt chunk
    body.extend_from_slice(b"fmt ");
    body.extend_from_slice(&16u32.to_le_bytes());
    body.extend_from_slice(&1u16.to_le_bytes()); // PCM
    body.extend_from_slice(&channels.to_le_bytes());
    body.extend_from_slice(&sample_rate.to_le_bytes());
    body.extend_from_slice(&byte_rate.to_le_bytes());
    body.extend_from_slice(&block_align.to_le_bytes());
    body.extend_from_slice(&16u16.to_le_bytes()); // bits per sample

    if let Some(bpm) = acid_bpm {
        body.extend_from_slice(b"acid");
        body.extend_from_slice(&24u32.to_le_bytes());
        body.extend_from_slice(&[0u8; 20]);
        body.extend_from_slice(&bpm.to_le_bytes());
    }

    if let Some((start, end)) = smpl_loop {
        body.extend_from_slice(b"smpl");
        body.extend_from_slice(&60u32.to_le_bytes());
        body.extend_from_slice(&[0u8; 28]);
        body.extend_from_slice(&1u32.to_le_bytes()); // 1 loop
        body.extend_from_slice(&0u32.to_le_bytes()); // sampler data
        body.extend_from_slice(&0u32.to_le_bytes()); // cue id
        body.extend_from_slice(&0u32.to_le_bytes()); // forward loop
        body.extend_from_slice(&start.to_le_bytes());
        body.extend_from_slice(&end.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes()); // fraction
        body.extend_from_slice(&0u32.to_le_bytes()); // play count
    }

    body.extend_from_slice(b"data");
    body.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples_i16 {
        body.extend_from_slice(&s.to_le_bytes());
    }

    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    std::fs::write(path, out)
}

#[cfg(test)]
pub(crate) fn mp4_box(kind: [u8; 4], body: &[&[u8]]) -> Vec<u8> {
    let body = body.concat();
    let size = u32::try_from(body.len() + 8).expect("test boxes are small");
    [&size.to_be_bytes(), &kind, &*body].concat()
}

#[cfg(test)]
pub(crate) fn write_test_mp4(path: &Path, sample_rate: u32, pcm: &[i16]) {
    let packet = sample_rate as usize / 10;
    let whole = pcm.chunks_exact(packet).flatten();
    let track = TestTrack {
        codec: *b"sowt",
        channels: 1,
        sample_rate,
        frames_a_packet: packet,
        bytes_a_packet: packet * 2,
        data: whole.flat_map(|sample| sample.to_le_bytes()).collect(),
        config: Vec::new(),
    };
    std::fs::write(path, track.in_mp4()).expect("the test folder can be written");
}

#[cfg(test)]
struct TestTrack {
    codec: [u8; 4],
    channels: u32,
    sample_rate: u32,
    frames_a_packet: usize,
    bytes_a_packet: usize,
    data: Vec<u8>,
    config: Vec<u8>,
}

#[cfg(test)]
impl TestTrack {
    fn in_mp4(&self) -> Vec<u8> {
        let small = |n: usize| u32::try_from(n).expect("test sounds are short");
        let (block, packet_bytes) = (small(self.frames_a_packet), small(self.bytes_a_packet));
        let blocks = small(self.data.len()) / packet_bytes;
        let frames = blocks * block;
        let sample_rate = self.sample_rate;
        let words = |words: &[u32]| {
            words
                .iter()
                .flat_map(|w| w.to_be_bytes())
                .collect::<Vec<u8>>()
        };
        let unity = words(&[0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000]);
        let movie = |data_at: u32| {
            let sample_rate_fixed = sample_rate << 16;
            let entry = mp4_box(
                self.codec,
                &[
                    &words(&[0, 1, 0, 0]),
                    &words(&[self.channels << 16 | 16, 0, sample_rate_fixed]),
                    &self.config,
                ],
            );
            let table = mp4_box(
                *b"stbl",
                &[
                    &mp4_box(*b"stsd", &[&words(&[0, 1]), &entry]),
                    &mp4_box(*b"stts", &[&words(&[0, 1, blocks, block])]),
                    &mp4_box(*b"stsc", &[&words(&[0, 1, 1, blocks, 1])]),
                    &mp4_box(*b"stsz", &[&words(&[0, packet_bytes, blocks])]),
                    &mp4_box(*b"stco", &[&words(&[0, 1, data_at])]),
                ],
            );
            let media = mp4_box(
                *b"mdia",
                &[
                    &mp4_box(*b"mdhd", &[&words(&[0, 0, 0, sample_rate, frames, 0])]),
                    &mp4_box(*b"hdlr", &[&words(&[0, 0]), b"soun", &[0; 13]]),
                    &mp4_box(*b"minf", &[&mp4_box(*b"smhd", &[&words(&[0, 0])]), &table]),
                ],
            );
            let track = mp4_box(
                0x7472_616B_u32.to_be_bytes(),
                &[
                    &mp4_box(
                        *b"tkhd",
                        &[
                            &words(&[1, 0, 0, 1, 0, frames, 0, 0, 0, 0]),
                            &unity,
                            &[0; 8],
                        ],
                    ),
                    &media,
                ],
            );
            let header = mp4_box(
                *b"mvhd",
                &[
                    &words(&[0, 0, 0, sample_rate, frames, 0x0001_0000, 0, 0, 0]),
                    &unity,
                    &[0; 24],
                    &words(&[2]),
                ],
            );
            mp4_box(*b"moov", &[&header, &track])
        };
        let kind = mp4_box(*b"ftyp", &[b"M4A ", &[0; 4], b"M4A "]);
        let data_at =
            u32::try_from(kind.len() + movie(0).len() + 8).expect("test headers are small");
        [kind, movie(data_at), mp4_box(*b"mdat", &[&self.data])].concat()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    #[test]
    fn audio_is_kept_whole_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stereo.wav");
        write_test_wav(&path, 16_000, 2, &[0; 3200], None, None).unwrap();
        for (limit, kept) in [(3199, None), (3200, Some(3200)), (3201, Some(3200))] {
            let decoded = decode_bounded(&path, 8, limit, &AtomicBool::new(false)).unwrap();
            assert_eq!(decoded.as_ref().map(|d| d.samples.len()), kept);
            assert_eq!(decoded.map(|d| d.playable_ms()), kept.map(|_| 100));
        }
    }

    struct GoesAway {
        file: std::io::Cursor<Vec<u8>>,
        lost: Range<u64>,
    }

    impl std::io::Read for GoesAway {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let at = self.file.position();
            if self.lost.contains(&at) {
                return Err(ErrorKind::TimedOut.into());
            }
            let room = self.lost.start.checked_sub(at).filter(|&room| room > 0);
            let wanted = room.map_or(buf.len(), |room| {
                buf.len().min(usize::try_from(room).unwrap())
            });
            self.file.read(&mut buf[..wanted])
        }
    }

    impl std::io::Seek for GoesAway {
        fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
            self.file.seek(to)
        }
    }

    impl MediaSource for GoesAway {
        fn is_seekable(&self) -> bool {
            true
        }

        fn byte_len(&self) -> Option<u64> {
            Some(self.file.get_ref().len() as u64)
        }
    }

    #[test]
    fn a_disk_that_goes_away_midway_is_not_the_end_of_the_sound() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.wav");
        write_test_wav(&path, 16_000, 1, &vec![900; 400_000], None, None).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let read = |lost: Range<u64>| {
            let source = GoesAway {
                file: std::io::Cursor::new(bytes.clone()),
                lost,
            };
            decode_mono_from_source(Box::new(source), &path, 60).map(|(_, mono)| mono.len())
        };
        assert_eq!(read(0..0).unwrap(), 400_000);
        let error = read(400_000..700_000).unwrap_err();
        assert!(
            error.chain().any(|cause| matches!(
                cause.downcast_ref(),
                Some(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::TimedOut
            )),
            "{error:#}"
        );
    }

    #[test]
    fn a_long_soundtrack_in_a_video_is_not_read_through_before_it_plays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.mkv");
        let pictures = [0, 1_500].map(|ms| (ms, image::RgbImage::new(16, 16)));
        let pcm = rising(16_000);
        crate::video::decode::write_test_mkv(&path, &pictures, Some(&pcm)).unwrap();
        assert_eq!(probe_audio_metadata(&path).unwrap().duration_ms, 3_000);

        let never = AtomicBool::new(false);
        let track = decode_for_playback(&path, 0, 4_000, &never).unwrap();
        assert!(track.streamed && track.peaks.buckets.is_empty());
        assert_eq!(
            track.playable_ms(),
            3_000,
            "the video's length, not counted"
        );
        let seen = decode_for_playback(&path, 16, 4_000, &never).unwrap();
        assert_eq!((seen.playable_ms(), seen.peaks.buckets.len()), (1_000, 16));
    }

    #[test]
    fn decodes_wav_with_acid_bpm_smpl_loop_and_filename_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("808_Kick_F#m.wav");
        let sr = 48_000u32;
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_precision_loss,
            reason = "test tone"
        )]
        let pcm: Vec<i16> = (0..24_000)
            .map(|i| {
                let t = i as f32 / sr as f32;
                let s = (2.0 * PI * 110.0 * t).sin() * (-t * 4.0).exp();
                (s * 28_000.0) as i16
            })
            .collect();
        write_test_wav(&path, sr, 1, &pcm, Some(128.0), Some((1000, 20_000))).unwrap();

        let probed = probe_audio_metadata(&path).unwrap();
        assert_eq!(probed.sample_rate, 48_000);
        assert_eq!(probed.channels, 1);
        assert_eq!(probed.bits_per_sample, Some(16));
        assert_eq!(probed.duration_ms, 500);
        assert_eq!(probed.bpm, Some(128));
        assert_eq!(probed.musical_key.as_deref(), Some("F#m"));
        assert_eq!(probed.loop_frames, Some((1000, 20_001)));
        assert_eq!(probed.sample_rate_label(), "48 kHz");
        assert_eq!(probed.channel_label(), "Mono");

        let decoded = decode_audio(&path, 64).unwrap();
        assert_eq!(decoded.total_frames, 24_000);
        assert_eq!(decoded.samples.len(), 24_000);
        assert_eq!(decoded.peaks.buckets.len(), 64);
        assert!(decoded.peaks.buckets[0].0 > 0.5);
        assert!(decoded.peaks.buckets[63].0 < decoded.peaks.buckets[0].0);
        assert!(decoded.metadata.fts_text().contains("128bpm"));
        assert!(decoded.metadata.fts_text().contains("F#m"));
    }

    #[test]
    fn a_loop_over_one_cycle_keeps_its_last_sample() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cycle.wav");
        write_test_wav(&path, 16_000, 1, &[0; 100], None, Some((0, 99))).unwrap();
        let probed = probe_audio_metadata(&path).unwrap();
        assert_eq!(probed.loop_frames, Some((0, 100)));
    }

    #[test]
    fn filename_heuristics_extract_bpm_and_key_without_false_positives() {
        let mut meta = AudioMetadata::default();
        apply_filename_fallbacks("Synth_Pad_120bpm_Cmin.flac", &mut meta);
        assert_eq!(meta.bpm, Some(120));
        assert_eq!(meta.musical_key.as_deref(), Some("Cm"));

        let mut clean = AudioMetadata::default();
        apply_filename_fallbacks("drum_loop_am_clean_take.wav", &mut clean);
        assert_eq!(clean.bpm, None);
        assert_eq!(clean.musical_key, None);

        let key = |name: &str| {
            let mut meta = AudioMetadata::default();
            apply_filename_fallbacks(name, &mut meta);
            meta.musical_key
        };
        assert_eq!(key("Recording at 9.41 AM.m4a"), None);
        assert_eq!(key("Pad Am.wav").as_deref(), Some("Am"));
        assert_eq!(key("Pad_AMIN.wav").as_deref(), Some("Am"));
        assert_eq!(key("BASS_F#M_128BPM.WAV").as_deref(), Some("F#m"));
    }

    #[test]
    fn tags_come_before_riff_chunks_and_those_before_the_name() {
        let bpm = |tag, riff| {
            let mut meta = AudioMetadata {
                bpm: tag,
                ..AudioMetadata::default()
            };
            let riff = AudioMetadata {
                bpm: riff,
                ..AudioMetadata::default()
            };
            complete_metadata(&mut meta, &riff, Path::new("/x/loop_90bpm.wav"));
            meta.bpm
        };
        assert_eq!(bpm(Some(120), Some(128)), Some(120));
        assert_eq!(bpm(None, Some(128)), Some(128));
        assert_eq!(bpm(None, None), Some(90));
    }

    #[test]
    fn duration_formatting_handles_short_standard_and_long_clips() {
        assert_eq!(format_duration_ms(450, true), "0:00.4");
        assert_eq!(format_duration_ms(450, false), "0:00");
        assert_eq!(format_duration_ms(84_000, false), "1:24");
        assert_eq!(format_duration_ms(3_661_000, false), "1:01:01");
    }

    #[test]
    fn streaming_waveform_peaks_matches_full_decode_and_honours_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("tone.wav");
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_precision_loss,
            reason = "test waveform signal"
        )]
        let pcm: Vec<i16> = (0..16_000)
            .map(|i| {
                let env = if i < 8_000 { 0.25 } else { 0.9 };
                ((2.0 * PI * 440.0 * i as f32 / 16_000.0).sin() * 30_000.0 * env) as i16
            })
            .collect();
        write_test_wav(&wav, 16_000, 1, &pcm, None, None).unwrap();

        let full = decode_audio(&wav, 32).unwrap();
        let (meta, streamed) =
            decode_waveform_peaks_streaming(&wav, 32, &AtomicBool::new(false)).unwrap();
        assert_eq!(meta.duration_ms, full.metadata.duration_ms);
        assert_eq!(streamed.buckets.len(), 32);
        assert!(streamed.buckets[24].0 > streamed.buckets[4].0 * 2.0);
        for (a, b) in streamed.buckets.iter().zip(&full.peaks.buckets) {
            assert!((a.0 - b.0).abs() < 0.05);
            assert!((a.1 - b.1).abs() < 0.05);
        }

        decode_waveform_peaks_streaming(&wav, 32, &AtomicBool::new(true)).unwrap_err();
    }

    const RATE: u32 = 16_000;

    fn rising(frames: i16) -> Vec<i16> {
        (0..frames).collect()
    }

    fn as_wav_mp4_and_mkv(dir: &Path, pcm: &[i16]) -> [std::path::PathBuf; 3] {
        let [wav, mp4, mkv] = ["a.wav", "a.m4a", "a.mkv"].map(|name| dir.join(name));
        write_test_wav(&wav, RATE, 1, pcm, None, None).unwrap();
        write_test_mp4(&mp4, RATE, pcm);
        let picture = [(0, image::RgbImage::new(16, 16))];
        crate::video::decode::write_test_mkv(&mkv, &picture, Some(pcm)).unwrap();
        [wav, mp4, mkv]
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "16-bit samples come back as they went in"
    )]
    fn read(stream: &mut AudioStream, frames: usize) -> Vec<i16> {
        let mut out = std::collections::VecDeque::new();
        let never = AtomicBool::new(false);
        while out.len() < frames && stream.read_frames(&mut out, frames, &never).unwrap() > 0 {}
        out.iter()
            .take(frames)
            .map(|s| (s * 32_768.0).round() as i16)
            .collect()
    }

    fn run_of(samples: &[i16]) -> Option<Range<i16>> {
        let first = *samples.first()?;
        let unbroken = samples.iter().zip(first..).all(|(a, b)| *a == b);
        unbroken.then(|| first..first + i16::try_from(samples.len()).unwrap())
    }

    #[test]
    fn a_stream_read_to_its_end_can_be_sought_again() {
        let dir = tempfile::tempdir().unwrap();
        for path in as_wav_mp4_and_mkv(dir.path(), &rising(16_000)) {
            let mut stream = AudioStream::open(&path).unwrap();
            let mut rest = |target| {
                stream.seek_frame(target).unwrap();
                run_of(&read(&mut stream, usize::MAX))
            };
            assert_eq!(rest(0), Some(0..16_000), "{path:?}");
            for target in [8_000_i16, 0, 12_345, 15_999, 1] {
                let from = rest(target.unsigned_abs().into());
                assert_eq!(from, Some(target..16_000), "{path:?}");
            }
        }
    }

    #[test]
    fn a_seek_back_plays_what_is_there_without_an_index() {
        let dir = tempfile::tempdir().unwrap();
        for path in as_wav_mp4_and_mkv(dir.path(), &rising(32_000)) {
            let mut stream = AudioStream::open(&path).unwrap();
            for target in [24_000_i16, 4_800, 4_000, 16_000, 0] {
                stream.seek_frame(target.unsigned_abs().into()).unwrap();
                let there = run_of(&read(&mut stream, 2_000));
                assert_eq!(there, Some(target..target + 2_000), "{path:?}");
            }
        }
    }

    #[test]
    fn a_seek_to_the_end_or_past_it_is_the_end() {
        let dir = tempfile::tempdir().unwrap();
        for path in as_wav_mp4_and_mkv(dir.path(), &rising(16_000)) {
            let mut stream = AudioStream::open(&path).unwrap();
            for target in [16_000, 40_000] {
                stream.seek_frame(target).unwrap();
                assert_eq!(read(&mut stream, 100), [0_i16; 0], "{path:?} at {target}");
            }
            stream.seek_frame(4_000).unwrap();
            assert_eq!(read(&mut stream, 1), [4_000], "{path:?}");
        }
    }

    #[test]
    fn a_scrub_ahead_in_a_laced_video_plays_what_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("laced.mkv");
        let pcm = rising(30_720);
        std::fs::write(&path, crate::video::decode::laced_test_mkv(&pcm)).unwrap();
        for read_to in (20_000..23_000).step_by(320) {
            let mut stream = AudioStream::open(&path).unwrap();
            read(&mut stream, read_to);
            stream.seek_frame(30_000).unwrap();
            assert_eq!(run_of(&read(&mut stream, 700)), Some(30_000..30_700));
        }
    }

    #[test]
    fn a_track_whose_header_names_no_channels_is_heard_as_it_decodes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stereo.m4a");
        let stereo_frame = silent_mp3_frame(1, 0);
        let track = TestTrack {
            codec: *b".mp3",
            channels: 2,
            sample_rate: 44_100,
            frames_a_packet: 1_152,
            bytes_a_packet: stereo_frame.len(),
            data: stereo_frame.repeat(20),
            config: Vec::new(),
        };
        std::fs::write(&path, track.in_mp4()).unwrap();
        let never = AtomicBool::new(false);
        let long = decode_for_playback(&path, 0, 4_000, &never).unwrap();
        assert!(long.streamed);
        let sound = &long.metadata;
        assert_eq!((sound.channels, sound.duration_ms), (2, 522));
    }

    #[test]
    fn sound_that_decodes_at_half_its_headers_rate_keeps_its_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remuxed.m4a");
        let aac_lc_mono_at_24_khz = [5, 2, 0x13, 0x08];
        let decoder = [&[4, 17, 0x40, 0x15][..], &[0; 11], &aac_lc_mono_at_24_khz].concat();
        let stream = [&[3, 25, 0, 0, 0][..], &decoder, &[6, 1, 2]].concat();
        let silent_frame = [0, 0, 0, 7];
        let track = TestTrack {
            codec: *b"mp4a",
            channels: 2,
            sample_rate: 48_000,
            frames_a_packet: 2_048,
            bytes_a_packet: silent_frame.len(),
            data: silent_frame.repeat(75),
            config: mp4_box(*b"esds", &[&[0; 4], &stream]),
        };
        std::fs::write(&path, track.in_mp4()).unwrap();
        let heard = |sound: &AudioMetadata| (sound.sample_rate, sound.channels, sound.duration_ms);
        let as_it_decodes = (24_000, 1, 3_200);
        assert_eq!(heard(&probe_audio_metadata(&path).unwrap()), as_it_decodes);
        let file = File::open(&path).unwrap();
        let (indexed, _) = decode_mono_from_file(file, &path, 60).unwrap();
        assert_eq!(heard(&indexed), as_it_decodes);
        let never = AtomicBool::new(false);
        for (bins, limit) in [(8, 100_000), (8, 1_000), (0, 1_000)] {
            let sound = decode_for_playback(&path, bins, limit, &never).unwrap();
            assert_eq!(sound.streamed, limit == 1_000);
            assert_eq!(heard(&sound.metadata), as_it_decodes);
            assert_eq!(sound.playable_ms(), 3_200);
        }
        let mut stream = AudioStream::open(&path).unwrap();
        assert_eq!((stream.sample_rate(), stream.channels()), (24_000, 1));
        for from in [0, 48_000] {
            stream.seek_frame(from).unwrap();
            let left = read(&mut stream, usize::MAX).len() as u64;
            assert_eq!(left, 76_800 - from);
        }
    }

    #[test]
    fn a_length_of_no_frames_is_not_a_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.m4a");
        write_test_mp4(&path, RATE, &rising(16_000));
        let mut bytes = std::fs::read(&path).unwrap();
        let header = bytes.windows(4).position(|kind| kind == b"stts").unwrap();
        bytes[header + 16..header + 20].fill(0);
        std::fs::write(&path, bytes).unwrap();
        let probed = probe_audio_metadata(&path).unwrap();
        assert_eq!(probed.duration_ms, 1_000, "the movie's");
    }

    fn silent_mp3_frame(bit_rate: u8, channel_mode: u8) -> Vec<u8> {
        let kbps = if bit_rate == 14 { 320 } else { 32 };
        let mut frame = vec![0; 144_000 * kbps / 44_100];
        frame[..4].copy_from_slice(&[0xFF, 0xFB, bit_rate << 4, channel_mode]);
        frame
    }

    fn write_silent_mp3(path: &Path, frames_at: &[(u8, usize)]) {
        let bytes: Vec<u8> = frames_at
            .iter()
            .flat_map(|&(bit_rate, count)| silent_mp3_frame(bit_rate, 0xC0).repeat(count))
            .collect();
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn an_mp3_whose_length_was_guessed_is_read_to_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vbr.mp3");
        for (first, then) in [(14, 1), (1, 14)] {
            write_silent_mp3(&path, &[(first, 20), (then, 200)]);
            let never = AtomicBool::new(false);
            let whole = decode_for_playback(&path, 8, usize::MAX, &never).unwrap();
            assert_eq!(whole.total_frames, 220 * 1_152);
            let mut stream = AudioStream::open(&path).unwrap();
            for from in [0, 200, 100, 219] {
                stream.seek_frame(from * 1_152).unwrap();
                let left = (220 - from) * 1_152;
                assert_eq!(read(&mut stream, usize::MAX).len() as u64, left, "{from}");
            }
        }
    }

    #[test]
    fn long_audio_switches_to_streaming_and_slices_past_the_ram_limit() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("long.wav");
        let sr = 16_000u32;
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_precision_loss,
            reason = "two-tone synthetic test audio"
        )]
        let pcm: Vec<i16> = (0..16_000)
            .map(|i| {
                let amp = if i < 8_000 { 6_000.0 } else { 24_000.0 };
                ((2.0 * PI * 440.0 * i as f32 / sr as f32).sin() * amp) as i16
            })
            .collect();
        write_test_wav(&wav, sr, 1, &pcm, None, None).unwrap();

        let decoded = decode_for_playback(&wav, 16, 4_000, &AtomicBool::new(false)).unwrap();
        assert!(decoded.streamed);
        assert!(decoded.samples.is_empty());
        assert_eq!(decoded.metadata.duration_ms, 1000);
        assert_eq!(decoded.playable_ms(), 1000);
        assert_eq!(decoded.peaks.buckets.len(), 16);
        assert!(decoded.peaks.buckets[12].0 > decoded.peaks.buckets[2].0 * 2.0);

        let (slice_sr, tail) = decode_mono_slice(&wav, 600, 900).unwrap();
        assert_eq!(slice_sr, sr);
        assert_eq!(tail.len(), 4800);
        let tail_peak = tail.iter().map(|s| s.abs()).fold(0.0_f32, f32::max);
        assert!(
            tail_peak > 0.65,
            "expected loud tail slice, got {tail_peak}"
        );
    }

    #[test]
    fn forged_huge_sample_rate_header_is_rejected_without_oom() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("forged.wav");
        write_test_wav(&wav, 44_100, 1, &[0_i16; 64], None, None).unwrap();
        let mut bytes = std::fs::read(&wav).unwrap();
        bytes[24..28].copy_from_slice(&1_000_000_000_u32.to_le_bytes());
        std::fs::write(&wav, &bytes).unwrap();
        let file = File::open(&wav).unwrap();
        let _err = decode_mono_from_file(file, &wav, 30).unwrap_err();
    }
}
