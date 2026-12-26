//! Pure-Rust audio decoding, waveform analysis, cached waveform thumbnails, and
//! low-latency sample-library playback (`ENG-15`).

mod audition;
pub(crate) mod decode;
pub(crate) mod player;
pub(crate) mod resample;
pub(crate) mod thumb;

pub(crate) use audition::Audition;
#[cfg(test)]
pub(crate) use decode::decode_audio;
pub(crate) use decode::{
    AUDIO_FILE_LIMIT, DecodedAudio, WaveformPeaks, decode_audio_cancellable,
    decode_video_soundtrack, decode_without_waveform, format_duration_ms, probe_audio_metadata,
};
pub(crate) use player::AudioEngine;
pub use player::AudioOutput;
pub(crate) use thumb::waveform_thumbnail_cached;
