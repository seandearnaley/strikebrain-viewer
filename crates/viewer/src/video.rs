//! Pure-Rust video container probing, frame decoding (`symphonia` ISO-MP4/MKV +
//! `rust_h264` H.264/AVC + MJPEG, with optional external `ffmpeg` fallback for
//! HEVC/VP9/AV1), cached contact-strip thumbnails, and Stage preview preparation
//! (`ENG-17`).

pub(crate) mod decode;
pub(crate) mod thumb;

pub(crate) use decode::{
    VIDEO_FILE_LIMIT, VideoPreview, decode_video_preview, extract_index_frames,
    probe_video_metadata,
};
pub(crate) use thumb::video_contact_strip_cached;
