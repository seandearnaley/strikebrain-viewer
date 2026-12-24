//! Pure-Rust audio decoding, metadata extraction (ID3/Vorbis/MP4/RIFF `acid` &
//! `smpl` chunks + filename BPM/Key heuristics), and peak/RMS waveform analysis.

use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use anyhow::{Context as _, Result, anyhow, ensure};
use symphonia::core::codecs::audio::{AudioCodecId, AudioDecoderOptions, well_known};
use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::common::Tier;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::{MetadataOptions, MetadataRevision, StandardTag};
use symphonia::core::units::Time;
use symphonia_opus::OpusDecoder;

fn open_audio(path: &Path) -> Result<File> {
    let (file, meta) = crate::stage::load::open_regular(path)?
        .with_context(|| format!("Not a regular audio file: {}", path.display()))?;
    anyhow::ensure!(
        meta.len() <= AUDIO_FILE_LIMIT,
        "audio file exceeds size limit"
    );
    Ok(file)
}

/// Maximum audio file size opened by the Stage waveform player: 256 MB.
pub(crate) const AUDIO_FILE_LIMIT: u64 = 256 * 1024 * 1024;

/// Maximum interleaved `f32` samples kept in RAM for instant zero-latency
/// playback (~128 MB, ~5.5 min stereo at 48 kHz; covers every sample library
/// one-shot, loop, and full-length track).
const MAX_PLAYBACK_SAMPLES: usize = 32 * 1024 * 1024;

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
    pub(crate) truncated: bool,
    pub(crate) streamed: bool,
}

impl DecodedAudio {
    /// The media timeline can be longer than the interleaved PCM we retained.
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
        .map_err(|e| anyhow!("probe audio header: {e}"))?;

    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| anyhow!("no audio track found"))?;
    let params = track
        .codec_params
        .as_ref()
        .and_then(symphonia::core::codecs::CodecParameters::audio)
        .ok_or_else(|| anyhow!("track missing audio codec parameters"))?
        .clone();

    let sample_rate = params.sample_rate.unwrap_or(0);
    let channels = params
        .channels
        .as_ref()
        .map_or(0, |c| u16::try_from(c.count()).unwrap_or(u16::MAX));
    let duration_ms = match (track.num_frames, sample_rate) {
        (Some(frames), sr) if sr > 0 => frames.saturating_mul(1000) / u64::from(sr),
        _ => 0,
    };

    let mut meta = AudioMetadata {
        duration_ms,
        sample_rate,
        channels,
        bits_per_sample: params.bits_per_sample.or(params.bits_per_coded_sample),
        codec: codec_label(params.codec).to_owned(),
        ..AudioMetadata::default()
    };

    if let Some(rev) = format.metadata().current() {
        apply_metadata_revision(&mut meta, rev);
    }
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

pub(crate) fn decode_audio(path: &Path, bins: usize) -> Result<DecodedAudio> {
    let never = AtomicBool::new(false);
    decode_for_playback(path, bins, MAX_PLAYBACK_SAMPLES, &never)
}

pub(crate) fn decode_audio_cancellable(
    path: &Path,
    bins: usize,
    cancel: &AtomicBool,
) -> Result<DecodedAudio> {
    decode_for_playback(path, bins, MAX_PLAYBACK_SAMPLES, cancel)
}

pub(crate) fn decode_for_playback(
    path: &Path,
    bins: usize,
    sample_limit: usize,
    cancel: &AtomicBool,
) -> Result<DecodedAudio> {
    ensure!(!cancel.load(Ordering::Relaxed), "Audio decode cancelled");
    if let Ok(probed) = probe_audio_metadata(path) {
        let ch = u64::from(probed.channels.max(1));
        let est_frames = probed
            .duration_ms
            .saturating_mul(u64::from(probed.sample_rate))
            / 1000;
        if est_frames.saturating_mul(ch) > sample_limit as u64 && AudioStream::open(path).is_ok() {
            return decode_streamed_summary(path, bins, cancel);
        }
    }
    let decoded = decode_bounded(path, bins, sample_limit, cancel)?;
    if decoded.truncated && AudioStream::open(path).is_ok() {
        return decode_streamed_summary(path, bins, cancel);
    }
    Ok(decoded)
}

fn decode_streamed_summary(path: &Path, bins: usize, cancel: &AtomicBool) -> Result<DecodedAudio> {
    let (metadata, peaks) = decode_waveform_peaks_streaming(path, bins, cancel)?;
    let total_frames = metadata
        .duration_ms
        .saturating_mul(u64::from(metadata.sample_rate))
        / 1000;
    Ok(DecodedAudio {
        metadata,
        peaks,
        samples: Arc::from([]),
        total_frames,
        truncated: false,
        streamed: true,
    })
}

pub(crate) struct AudioStream {
    path: std::path::PathBuf,
    format: Box<dyn symphonia::core::formats::FormatReader>,
    decoder: Box<dyn symphonia::core::codecs::audio::AudioDecoder>,
    track_id: u32,
    time_base: Option<symphonia::core::units::TimeBase>,
    sample_rate: u32,
    channels: usize,
    skip_frames: u64,
    scratch: Vec<f32>,
}

impl AudioStream {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let file = open_audio(path)?;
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
        let params = track
            .codec_params
            .as_ref()
            .and_then(symphonia::core::codecs::CodecParameters::audio)
            .ok_or_else(|| anyhow!("track missing audio codec parameters"))?
            .clone();
        let sample_rate = params.sample_rate.unwrap_or(0);
        let channels = params
            .channels
            .as_ref()
            .map_or(0, symphonia::core::audio::Channels::count)
            .max(1);
        let decoder = codec_registry()
            .make_audio_decoder(&params, &AudioDecoderOptions::default())
            .map_err(|e| anyhow!("create stream decoder: {e}"))?;
        Ok(Self {
            path: path.to_path_buf(),
            format,
            decoder,
            track_id,
            time_base,
            sample_rate,
            channels,
            skip_frames: 0,
            scratch: Vec::new(),
        })
    }

    pub(crate) fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub(crate) fn channels(&self) -> usize {
        self.channels
    }

    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "frame index to Time conversion for streaming seek"
    )]
    pub(crate) fn seek_frame(&mut self, target_frame: u64) -> Result<()> {
        if target_frame == 0 {
            if self
                .format
                .seek(
                    SeekMode::Accurate,
                    SeekTo::Time {
                        time: Time::default(),
                        track_id: Some(self.track_id),
                    },
                )
                .is_ok()
            {
                self.decoder.reset();
                self.skip_frames = 0;
                return Ok(());
            }
            *self = Self::open(&self.path)?;
            return Ok(());
        }
        let sr = self.sample_rate.max(1);
        let secs = target_frame as f64 / f64::from(sr);
        let time = Time::try_from_secs_f64(secs)
            .ok_or_else(|| anyhow!("invalid seek timestamp: {secs}"))?;
        let sought = self
            .format
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time,
                    track_id: Some(self.track_id),
                },
            )
            .or_else(|_| {
                self.format.seek(
                    SeekMode::Coarse,
                    SeekTo::Time {
                        time,
                        track_id: Some(self.track_id),
                    },
                )
            })
            .map_err(|e| anyhow!("seek audio stream: {e}"))?;
        self.decoder.reset();
        let actual_frame = self.time_base.map_or(target_frame, |tb| {
            let actual_secs = tb.calc_time_saturating(sought.actual_ts).as_secs_f64();
            (actual_secs * f64::from(sr)).round().max(0.0) as u64
        });
        self.skip_frames = target_frame.saturating_sub(actual_frame);
        Ok(())
    }

    pub(crate) fn read_frames(
        &mut self,
        out: &mut std::collections::VecDeque<f32>,
        min_frames: usize,
        cancel: &AtomicBool,
    ) -> Result<usize> {
        let mut produced = 0_usize;
        while produced < min_frames {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let packet = match self.format.next_packet() {
                Ok(Some(packet)) => packet,
                Ok(None) => break,
                Err(SymphoniaError::IoError(err))
                    if err.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    break;
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(err) => {
                    if produced > 0 {
                        break;
                    }
                    return Err(anyhow!("read stream packet: {err}"));
                }
            };
            if packet.track_id != self.track_id {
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
            let avail_frames = self.scratch.len() / ch;
            let drop_frames = usize::try_from(self.skip_frames)
                .unwrap_or(usize::MAX)
                .min(avail_frames);
            self.skip_frames = self.skip_frames.saturating_sub(drop_frames as u64);
            if drop_frames < avail_frames {
                out.extend(
                    self.scratch[drop_frames * ch..avail_frames * ch]
                        .iter()
                        .copied(),
                );
                produced += avail_frames - drop_frames;
            }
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
        .min((sr as usize).saturating_mul(60));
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
    let hinted_frames = track.num_frames;
    let params = track
        .codec_params
        .as_ref()
        .and_then(symphonia::core::codecs::CodecParameters::audio)
        .ok_or_else(|| anyhow!("track missing audio codec parameters"))?
        .clone();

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

    let mut decoder = codec_registry()
        .make_audio_decoder(&params, &AudioDecoderOptions::default())
        .map_err(|e| anyhow!("create audio decoder: {e}"))?;

    let hinted_ms = match (hinted_frames, meta.sample_rate) {
        (Some(frames), sr) if sr > 0 => frames.saturating_mul(1000) / u64::from(sr),
        _ => 0,
    };

    if hinted_ms > 30_000
        && let Some(total_frames) = hinted_frames
        && total_frames > bins as u64 * 256
        && let Some(peaks) = sample_peaks_by_seek(
            format.as_mut(),
            decoder.as_mut(),
            track_id,
            total_frames,
            bins,
            &mut meta,
            cancel,
        )?
    {
        if let Some(rev) = format.metadata().current() {
            apply_metadata_revision(&mut meta, rev);
        }
        complete_metadata(&mut meta, &riff_meta, path);
        if meta.sample_rate > 0 {
            meta.duration_ms = total_frames.saturating_mul(1000) / u64::from(meta.sample_rate);
        }
        return Ok((meta, peaks));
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

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "stratified waveform peak sampling over bounded thumbnail bins"
)]
fn sample_peaks_by_seek(
    format: &mut dyn symphonia::core::formats::FormatReader,
    decoder: &mut dyn symphonia::core::codecs::audio::AudioDecoder,
    track_id: u32,
    total_frames: u64,
    bins: usize,
    meta: &mut AudioMetadata,
    cancel: &AtomicBool,
) -> Result<Option<WaveformPeaks>> {
    let mut buckets = Vec::with_capacity(bins);
    let mut scratch = Vec::new();
    let window_frames = (total_frames / bins as u64).clamp(512, 4096) as usize;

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
            if bin == 0 {
                return Ok(None);
            }
            buckets.push((0.0, 0.0));
            continue;
        }
        decoder.reset();

        let mut peak = 0.0_f32;
        let mut sum_sq = 0.0_f64;
        let mut count = 0_usize;
        for _ in 0..8 {
            if cancel.load(Ordering::Relaxed) {
                anyhow::bail!("Audio decode cancelled");
            }
            let Ok(Some(packet)) = format.next_packet() else {
                break;
            };
            if packet.track_id != track_id {
                continue;
            }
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
    format: &mut dyn symphonia::core::formats::FormatReader,
    decoder: &mut dyn symphonia::core::codecs::audio::AudioDecoder,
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
            Err(SymphoniaError::IoError(err))
                if err.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(err) => {
                if total_frames > 0 {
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
) -> Result<DecodedAudio> {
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
    let hinted_frames = track.num_frames;
    let params = track
        .codec_params
        .as_ref()
        .and_then(symphonia::core::codecs::CodecParameters::audio)
        .ok_or_else(|| anyhow!("track missing audio codec parameters"))?
        .clone();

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

    let mut decoder = codec_registry()
        .make_audio_decoder(&params, &AudioDecoderOptions::default())
        .map_err(|e| anyhow!("create audio decoder: {e}"))?;

    let (samples, total_frames, truncated) = decode_track_packets(
        format.as_mut(),
        decoder.as_mut(),
        track_id,
        hinted_frames,
        &mut meta,
        sample_limit,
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

    let ch = usize::from(meta.channels).max(1);
    let peaks = compute_peaks(&samples, ch, bins.max(1));

    Ok(DecodedAudio {
        metadata: meta,
        peaks,
        samples: samples.into(),
        total_frames: final_frames,
        truncated,
        streamed: false,
    })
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
    let hinted_frames = track.num_frames;
    let params = track
        .codec_params
        .as_ref()
        .and_then(symphonia::core::codecs::CodecParameters::audio)
        .ok_or_else(|| anyhow!("track missing audio codec parameters"))?
        .clone();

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

    let mut decoder = codec_registry()
        .make_audio_decoder(&params, &AudioDecoderOptions::default())
        .map_err(|e| anyhow!("create audio decoder: {e}"))?;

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
    complete_metadata(&mut meta, &riff_meta, path);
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

#[expect(
    clippy::cast_precision_loss,
    reason = "channel count is a small integer (<= 32) used for mono downmix averaging"
)]
fn decode_track_mono(
    format: &mut dyn symphonia::core::formats::FormatReader,
    decoder: &mut dyn symphonia::core::codecs::audio::AudioDecoder,
    track_id: u32,
    hinted_frames: Option<u64>,
    max_seconds: u64,
    meta: &mut AudioMetadata,
) -> Result<(Vec<f32>, u64)> {
    let mut mono = Vec::new();
    let mut scratch = Vec::new();
    let mut total_frames: u64 = 0;

    if let Some(n_frames) = hinted_frames
        && meta.sample_rate > 0
    {
        let cap = max_seconds.saturating_mul(u64::from(meta.sample_rate));
        if let Ok(est) = usize::try_from(n_frames.min(cap)) {
            mono.reserve(est);
        }
    }

    loop {
        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            Err(SymphoniaError::IoError(err))
                if err.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(err) => {
                if total_frames > 0 {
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
        if meta.channels == 0 {
            meta.channels = u16::try_from(ch).unwrap_or(u16::MAX);
        }

        let max_frames =
            usize::try_from(max_seconds.saturating_mul(u64::from(meta.sample_rate.max(1))))
                .unwrap_or(usize::MAX);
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
    format: &mut dyn symphonia::core::formats::FormatReader,
    decoder: &mut dyn symphonia::core::codecs::audio::AudioDecoder,
    track_id: u32,
    hinted_frames: Option<u64>,
    meta: &mut AudioMetadata,
    sample_limit: usize,
    cancel: &AtomicBool,
) -> Result<(Vec<f32>, u64, bool)> {
    let mut samples = Vec::new();
    let mut scratch = Vec::new();
    let mut total_frames: u64 = 0;
    let mut truncated = false;
    let mut channels = usize::from(meta.channels);

    if let Some(n_frames) = hinted_frames
        && channels > 0
        && let Ok(est) = usize::try_from(n_frames.saturating_mul(channels as u64))
    {
        samples.reserve(est.min(sample_limit));
    }

    loop {
        ensure!(!cancel.load(Ordering::Relaxed), "Audio decode cancelled");
        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            Err(SymphoniaError::IoError(err))
                if err.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(err) => {
                if total_frames > 0 {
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
        if !truncated {
            scratch.clear();
            audio_buf.copy_to_vec_interleaved::<f32>(&mut scratch);
            let remaining = sample_limit.saturating_sub(samples.len());
            if scratch.len() <= remaining {
                samples.extend_from_slice(&scratch);
            } else {
                let usable = (remaining / ch) * ch;
                samples.extend_from_slice(&scratch[..usable]);
                truncated = true;
            }
        }
    }
    Ok((samples, total_frames, truncated))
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
                        meta.loop_frames = Some((u64::from(start), u64::from(end)));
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
mod tests {
    use super::*;
    use std::f32::consts::PI;

    #[test]
    fn buffered_audio_keeps_whole_frames_and_reports_the_full_duration() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stereo.wav");
        write_test_wav(&path, 16_000, 2, &[0; 3200], None, None).unwrap();
        for (limit, duration, truncated) in
            [(1601, 50, true), (3200, 100, false), (3201, 100, false)]
        {
            let decoded = decode_bounded(&path, 8, limit, &AtomicBool::new(false)).unwrap();
            assert_eq!(decoded.metadata.duration_ms, 100);
            assert_eq!(decoded.playable_ms(), duration);
            assert_eq!(decoded.truncated, truncated);
            assert!(decoded.samples.len() <= limit);
            assert!(decoded.samples.len().is_multiple_of(2));
        }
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
        assert_eq!(probed.loop_frames, Some((1000, 20_000)));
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
        assert!(!decoded.truncated);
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
}
