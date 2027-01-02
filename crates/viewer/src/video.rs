//! Pure-Rust video container probing, frame decoding (`symphonia` ISO-MP4/MKV +
//! `rust_h264` H.264/AVC + MJPEG, with optional external `ffmpeg` fallback for
//! HEVC/VP9/AV1), cached contact-strip thumbnails, and Stage preview preparation
//! (`ENG-17`).

pub(crate) mod decode;
pub(crate) mod stream;
pub(crate) mod thumb;

pub(crate) use decode::{
    ToolTimeout, VIDEO_FILE_LIMIT, extract_index_frames, extract_index_frames_with_threads,
    ffmpeg_stamp, probe_video_metadata,
};
pub(crate) use stream::{FrameLookup, VideoPlayback, VideoStream, open_video_playback};
pub(crate) use thumb::{video_contact_strip_cached, video_poster_cached};
