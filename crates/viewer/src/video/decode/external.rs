//! Optional local media tools. Each request shares one deadline across
//! metadata probing and all sampled frames, including separate long seeks.

use std::fmt;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub(in crate::video) const VSYNC_UNKNOWN: u8 = 0;
pub(in crate::video) const VSYNC_MODERN: u8 = 1;
pub(in crate::video) const VSYNC_LEGACY: u8 = 2;

pub(in crate::video) static VSYNC_MODE: AtomicU8 = AtomicU8::new(VSYNC_UNKNOWN);

#[derive(Debug)]
pub(crate) struct ToolTimeout;

impl fmt::Display for ToolTimeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Media tool timed out")
    }
}

impl std::error::Error for ToolTimeout {}

#[derive(Debug)]
struct ToolMissing(String);

impl fmt::Display for ToolMissing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Media tool not found: {}", self.0)
    }
}

impl std::error::Error for ToolMissing {}

fn find_media_tool(name: &str) -> Option<PathBuf> {
    let exe = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    };
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(&exe);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    #[cfg(target_os = "macos")]
    for dir in ["/opt/homebrew/bin", "/usr/local/bin"] {
        let cand = Path::new(dir).join(&exe);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// Size and mtime of the installed `ffmpeg` binary, used to retry cached video failures on install or upgrade.
pub(crate) fn ffmpeg_stamp() -> Option<(u64, i64)> {
    let path = find_media_tool("ffmpeg")?;
    let meta = std::fs::metadata(path).ok()?;
    let secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    Some((meta.len(), secs))
}

pub(in crate::video) fn resolve_media_tool(name: &'static str) -> PathBuf {
    find_media_tool(name).unwrap_or_else(|| PathBuf::from(name))
}

use anyhow::{Context as _, Result, anyhow, ensure};
use image::RgbImage;

use super::{
    DecodedVideoFrame, MAX_STAGE_DIM, VideoMetadata, stage_target_timestamps, target_timestamps,
};

const PROBE_TIME: Duration = Duration::from_secs(2);
const PROBE_BYTES: usize = 256 * 1024;
const CHECK_INTERVAL: Duration = Duration::from_millis(20);
const MAX_BATCH_MS: u64 = 15_000;
const FRAME_HEADER_BYTES: usize = 32;
#[cfg(windows)]
pub(in crate::video) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub(super) struct Request<'a> {
    cancel: &'a AtomicBool,
    deadline: Instant,
    max_threads: Option<usize>,
}

impl<'a> Request<'a> {
    pub(super) fn new(cancel: &'a AtomicBool, frames: usize) -> Self {
        Self::with_threads(cancel, frames, None)
    }

    pub(super) fn with_threads(
        cancel: &'a AtomicBool,
        frames: usize,
        max_threads: Option<usize>,
    ) -> Self {
        let seconds = if frames <= crate::video::thumb::CONTACT_FRAMES {
            4
        } else {
            12
        };
        Self {
            cancel,
            deadline: Instant::now() + Duration::from_secs(seconds),
            max_threads,
        }
    }

    fn remaining(&self) -> Result<Duration> {
        ensure!(
            !self.cancel.load(Ordering::Relaxed),
            "Media request cancelled"
        );
        self.deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| anyhow::Error::new(ToolTimeout))
    }

    pub(super) fn run(&self, command: &mut Command, limit: usize) -> Result<Vec<u8>> {
        self.remaining()?;
        // Without this each tool opens a console window over the app.
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(command, CREATE_NO_WINDOW);
        let mut child = command
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|err| {
                if err.kind() == io::ErrorKind::NotFound {
                    anyhow::Error::new(ToolMissing(
                        command.get_program().to_string_lossy().into_owned(),
                    ))
                } else {
                    err.into()
                }
            })?;
        self.finish(&mut child, limit)
    }

    fn finish(&self, child: &mut Child, limit: usize) -> Result<Vec<u8>> {
        let result = self.collect(child, limit);
        if result.is_err() {
            // Even if the tool just exited, wait to release the process handle.
            let _killed = child.kill();
            let _waited = child.wait();
        }
        result
    }

    fn collect(&self, child: &mut Child, limit: usize) -> Result<Vec<u8>> {
        let stdout = child.stdout.take().context("Missing media pipe")?;
        let (tx, rx) = mpsc::sync_channel(1);
        // Drain concurrently so a full pipe cannot stall the tool. Read one
        // extra byte to distinguish an exact fit from an overrun.
        let _reader = std::thread::Builder::new()
            .name("media output".into())
            .spawn(move || {
                let mut bytes = Vec::new();
                let result = stdout
                    .take(limit as u64 + 1)
                    .read_to_end(&mut bytes)
                    .map(|_| bytes);
                let _sent = tx.send(result);
            })?;
        let bytes = loop {
            match rx.recv_timeout(self.remaining()?.min(CHECK_INTERVAL)) {
                Ok(result) => break result?,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => anyhow::bail!("Media pipe closed"),
            }
        };
        ensure!(bytes.len() <= limit, "Media output exceeds limit");
        // The tool may close stdout long before exiting.
        loop {
            let remaining = self.remaining()?;
            if let Some(status) = child.try_wait()? {
                ensure!(status.success(), "Media tool exited with {status}");
                return Ok(bytes);
            }
            std::thread::park_timeout(remaining.min(CHECK_INTERVAL));
        }
    }

    pub(super) fn probe(&self, path: &Path) -> Result<VideoMetadata> {
        let mut command = Command::new(resolve_media_tool("ffprobe"));
        command.args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,width,height,codec_name,avg_frame_rate:format=duration",
            "-of",
            "json",
        ]);
        local_input(&mut command, path)?;
        let probe = Self {
            cancel: self.cancel,
            deadline: self.deadline.min(Instant::now() + PROBE_TIME),
            max_threads: self.max_threads,
        };
        let bytes = probe
            .run(&mut command, PROBE_BYTES)
            .context("run ffprobe fallback")?;
        parse_metadata(&bytes)
    }

    pub(super) fn frames(
        &self,
        path: &Path,
        duration_ms: u64,
        count: usize,
        max_dim: u32,
    ) -> Result<Vec<DecodedVideoFrame>> {
        // Bound the entire RGB batch, including the output buffer, to under
        // 96 MiB at the largest 960 × 960 preview resolution.
        let preview = count > 24;
        let targets = if preview {
            stage_target_timestamps(duration_ms, 16)
        } else {
            target_timestamps(duration_ms, count.min(16))
        };
        let max_dim = max_dim.clamp(1, MAX_STAGE_DIM);
        // Decode short clips in one pass. For long recordings seek directly
        // to each target to avoid walking every packet to the end of the file.
        let batch = if duration_ms <= MAX_BATCH_MS {
            targets.len()
        } else {
            1
        };
        self.gather(targets.chunks(batch.max(1)), max_dim, preview, |times| {
            let mode = VSYNC_MODE.load(Ordering::Relaxed);
            let legacy = mode == VSYNC_LEGACY;
            match self.run_ffmpeg_batch(path, times, max_dim, legacy) {
                Ok(bytes) => {
                    if mode == VSYNC_UNKNOWN {
                        VSYNC_MODE.store(VSYNC_MODERN, Ordering::Relaxed);
                    }
                    Ok(bytes)
                }
                Err(err)
                    if mode == VSYNC_UNKNOWN
                        && !self.cancel.load(Ordering::Relaxed)
                        && err.downcast_ref::<ToolMissing>().is_none()
                        && err.downcast_ref::<ToolTimeout>().is_none() =>
                {
                    let retry = self.run_ffmpeg_batch(path, times, max_dim, true)?;
                    VSYNC_MODE.store(VSYNC_LEGACY, Ordering::Relaxed);
                    Ok(retry)
                }
                Err(err) => Err(err),
            }
        })
    }

    fn run_ffmpeg_batch(
        &self,
        path: &Path,
        times: &[u64],
        max_dim: u32,
        legacy_vsync: bool,
    ) -> Result<Vec<u8>> {
        let mut cmd = Command::new(resolve_media_tool("ffmpeg"));
        cmd.args(["-nostdin", "-hide_banner", "-loglevel", "error"]);
        if let Some(threads) = self.max_threads {
            cmd.args(["-threads", &threads.max(1).to_string()]);
        }
        let mut filter = String::new();
        let start = times[0];
        if times.len() == 1 {
            cmd.args(["-ss", &format!("{}.{:03}", start / 1000, start % 1000)]);
        } else {
            let span = times[times.len() - 1] - start;
            filter = format!(
                "select='gte(t,({start}+selected_n*{span}/{})/1000)',",
                times.len() - 1
            );
        }
        local_input(&mut cmd, path)?;
        let scale = format!(
            "{filter}scale='min({max_dim},iw)':'min({max_dim},ih)':force_original_aspect_ratio=decrease"
        );
        let sync_flag = if legacy_vsync { "-vsync" } else { "-fps_mode" };
        if let Some(threads) = self.max_threads {
            cmd.args(["-threads", &threads.max(1).to_string()]);
        }
        cmd.args([
            "-map",
            "0:v:0",
            "-frames:v",
            &times.len().to_string(),
            "-vf",
            &scale,
            sync_flag,
            "passthrough",
            "-f",
            "image2pipe",
            "-c:v",
            "ppm",
            "-pix_fmt",
            "rgb24",
            "pipe:1",
        ]);
        let frame_bytes = (max_dim as usize).pow(2) * 3 + FRAME_HEADER_BYTES;
        self.run(&mut cmd, frame_bytes * times.len())
    }

    /// The frames `extract` gets for each group of times. When a tool fails or
    /// runs out of time, a `preview` makes do with those had by then, which
    /// show more of the clip than nothing does. What is kept, a thumbnail or
    /// an index, does not: it would never be made whole.
    fn gather<'t>(
        &self,
        groups: impl Iterator<Item = &'t [u64]>,
        max_dim: u32,
        preview: bool,
        mut extract: impl FnMut(&[u64]) -> Result<Vec<u8>>,
    ) -> Result<Vec<DecodedVideoFrame>> {
        let mut frames = Vec::new();
        for times in groups {
            let extracted = extract(times)
                .and_then(|output| append_frames(&output, times, max_dim, &mut frames));
            if let Err(error) = extracted {
                if !preview || frames.is_empty() || self.cancel.load(Ordering::Relaxed) {
                    return Err(error);
                }
                break;
            }
        }
        ensure!(!frames.is_empty(), "No decodable video frames");
        Ok(frames)
    }
}

pub(in crate::video) fn local_input(cmd: &mut Command, path: &Path) -> io::Result<()> {
    cmd.args(["-protocol_whitelist", "file", "-i"])
        .arg(std::path::absolute(path)?);
    Ok(())
}

// FFmpeg's PPM encoder writes P6, dimensions, 255 and tightly packed RGB.
// Validate the small header before allocating and reject partial batches.
fn append_frames(
    mut bytes: &[u8],
    times: &[u64],
    max_dim: u32,
    frames: &mut Vec<DecodedVideoFrame>,
) -> Result<()> {
    for &timestamp_ms in times {
        if bytes.is_empty() {
            break;
        }
        let header = bytes.strip_prefix(b"P6\n").context("Invalid media frame")?;
        let end = header
            .iter()
            .take(FRAME_HEADER_BYTES - 8)
            .position(|&b| b == b'\n')
            .context("Missing frame dimensions")?;
        let (width, height) = std::str::from_utf8(&header[..end])?
            .split_once(' ')
            .context("Invalid dimensions")?;
        let (width, height) = (width.parse::<u32>()?, height.parse::<u32>()?);
        ensure!(
            (1..=max_dim).contains(&width) && (1..=max_dim).contains(&height),
            "Oversize media frame"
        );
        let pixels = header[end..]
            .strip_prefix(b"\n255\n")
            .context("Invalid RGB depth")?;
        let (rgb, rest) = pixels
            .split_at_checked(width as usize * height as usize * 3)
            .context("Truncated frame")?;
        let image = RgbImage::from_raw(width, height, rgb.to_vec()).context("Invalid RGB frame")?;
        frames.push(DecodedVideoFrame {
            timestamp_ms,
            image,
        });
        bytes = rest;
    }
    ensure!(bytes.is_empty(), "Excess media frames");
    Ok(())
}

fn parse_metadata(bytes: &[u8]) -> Result<VideoMetadata> {
    let json: serde_json::Value = serde_json::from_slice(bytes)?;
    let streams = json
        .get("streams")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| anyhow!("ffprobe returned no streams"))?;
    let stream = streams
        .iter()
        .find(|s| s.get("codec_type").and_then(serde_json::Value::as_str) == Some("video"))
        .ok_or_else(|| anyhow!("ffprobe returned no video stream"))?;
    let has_audio = streams
        .iter()
        .any(|s| s.get("codec_type").and_then(serde_json::Value::as_str) == Some("audio"));
    let width = u32::try_from(
        stream
            .get("width")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0),
    )
    .unwrap_or(0);
    let height = u32::try_from(
        stream
            .get("height")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0),
    )
    .unwrap_or(0);
    let codec = stream
        .get("codec_name")
        .and_then(serde_json::Value::as_str)
        .map_or_else(|| "Video".to_owned(), str::to_uppercase);
    let fps = stream
        .get("avg_frame_rate")
        .and_then(serde_json::Value::as_str)
        .and_then(parse_fraction);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "duration seconds clamped non-negative before ms conversion"
    )]
    let duration_ms = json
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(serde_json::Value::as_str)
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|d| d.is_finite() && *d >= 0.0)
        .map_or(0, |secs| (secs * 1000.0).round() as u64);

    Ok(VideoMetadata {
        width,
        height,
        duration_ms,
        fps,
        codec,
        has_audio,
        title: None,
    })
}

fn parse_fraction(raw: &str) -> Option<f32> {
    let (num, den) = raw.split_once('/')?;
    let n: f64 = num.parse().ok()?;
    let d: f64 = den.parse().ok()?;
    if d <= 0.0 {
        return None;
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "frame rate fraction converts to f32 for metadata"
    )]
    let rate = (n / d) as f32;
    super::FRAME_RATES.contains(&rate).then_some(rate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    // Spawn this test binary directly so process lifetime tests run on all
    // three platforms without a shell or an installed FFmpeg.
    #[test]
    fn tool_fixture() {
        match std::env::var("VIEWER_TEST_MEDIA_TOOL").as_deref() {
            Ok("stall") => loop {
                std::thread::park();
            },
            Ok("overflow") => io::stdout().write_all(&vec![0; 128 * 1024]).unwrap(),
            Ok("broken") => {
                io::stdout().write_all(b"P6\n1 1\n255\nabc").unwrap();
                std::process::exit(7);
            }
            _ => {}
        }
    }

    fn helper(mode: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "video::decode::external::tests::tool_fixture",
                "--nocapture",
            ])
            .env("VIEWER_TEST_MEDIA_TOOL", mode)
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        command
    }

    #[test]
    fn timeout_and_cancellation_reap_a_stalled_tool_and_release_the_worker() {
        for cancelled in [false, true] {
            let mut child = helper("stall").spawn().unwrap();
            let stop = AtomicBool::new(cancelled);
            let request = Request {
                cancel: &stop,
                deadline: Instant::now() + Duration::from_millis(200),
                max_threads: None,
            };
            let err = request.finish(&mut child, 4096).unwrap_err();
            let expected = if cancelled { "cancelled" } else { "timed out" };
            assert!(err.to_string().contains(expected), "{err}");
            assert!(!child.try_wait().unwrap().unwrap().success());
        }
        let stop = AtomicBool::new(false);
        Request::new(&stop, 6).run(&mut helper("ok"), 4096).unwrap();
    }

    #[test]
    fn oversized_and_failed_tool_output_is_discarded() {
        let stop = AtomicBool::new(false);
        for (mode, expected) in [("overflow", "exceeds limit"), ("broken", "exited")] {
            let mut child = helper(mode).spawn().unwrap();
            let err = Request::new(&stop, 6).finish(&mut child, 4096).unwrap_err();
            assert!(err.to_string().contains(expected), "{err}");
            assert!(child.try_wait().unwrap().is_some());
        }
    }

    #[test]
    fn a_tool_that_runs_out_of_time_leaves_a_preview_the_frames_it_gave() {
        let gather = |preview: bool, cancelled: bool, works: usize| {
            let stop = AtomicBool::new(cancelled);
            let mut calls = 0;
            let targets = [0, 100, 200, 300];
            let frames = Request::new(&stop, 6).gather(targets.chunks(1), 1, preview, |_| {
                calls += 1;
                ensure!(calls <= works, "Media tool timed out");
                Ok(b"P6\n1 1\n255\nabc".to_vec())
            });
            frames.map(|frames| frames.iter().map(|f| f.timestamp_ms).collect::<Vec<_>>())
        };
        assert_eq!(gather(true, false, 9).unwrap(), [0, 100, 200, 300]);
        assert_eq!(gather(true, false, 2).unwrap(), [0, 100]);
        gather(true, false, 0).unwrap_err();
        gather(true, true, 2).unwrap_err();
        // A thumbnail or an index would keep a part as if it were the whole.
        assert_eq!(gather(false, false, 9).unwrap(), [0, 100, 200, 300]);
        gather(false, false, 2).unwrap_err();
    }

    #[test]
    fn a_frame_cannot_overrun_its_batch_or_pixel_budget() {
        let frame = b"P6\n1 1\n255\nabc";
        let mut frames = Vec::new();
        append_frames(&frame.repeat(2), &[10, 100], 1, &mut frames).unwrap();
        assert_eq!(frames[1].timestamp_ms, 100);
        assert_eq!(frames[1].image.as_raw(), b"abc");
        append_frames(b"P6\n2 2\n255\nabc", &[1], 1, &mut Vec::new()).unwrap_err();
        append_frames(
            &[frame.as_slice(), b"P6\n1 1\n255\na"].concat(),
            &[1, 2],
            1,
            &mut Vec::new(),
        )
        .unwrap_err();
        append_frames(&frame.repeat(2), &[1], 1, &mut Vec::new()).unwrap_err();
    }

    #[test]
    fn local_tools_sample_short_and_long_clips_when_installed() {
        let stop = AtomicBool::new(false);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("local sample.mp4");
        for program in ["ffmpeg", "ffprobe"] {
            if let Err(err) =
                Request::new(&stop, 6).run(Command::new(program).arg("-version"), PROBE_BYTES)
            {
                assert!(
                    std::env::var_os("CI").is_none(),
                    "{program} is required in CI: {err}"
                );
                return;
            }
        }
        for seconds in [6, 20] {
            let mut generate = Command::new("ffmpeg");
            generate
                .args([
                    "-nostdin",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("testsrc2=size=96x64:rate=10:duration={seconds}"),
                    "-c:v",
                    "mpeg4",
                ])
                .arg(&path);
            Request::new(&stop, 6).run(&mut generate, 0).unwrap();
            let tools = Request::new(&stop, 6);
            let metadata = tools.probe(&path).unwrap();
            assert_eq!(metadata.duration_ms, seconds * 1000);
            let frames = tools.frames(&path, metadata.duration_ms, 6, 64).unwrap();
            assert_eq!(frames.len(), 6);
            assert!(frames[5].timestamp_ms >= seconds * 900);
            assert_ne!(frames[0].image, frames[5].image);
            assert!(
                frames
                    .iter()
                    .all(|f| f.image.width() <= 64 && f.image.height() <= 64)
            );
        }
    }

    #[test]
    fn media_input_is_always_an_absolute_file_with_local_protocols_only() {
        let mut command = Command::new("ffmpeg");
        local_input(&mut command, Path::new("-file.mp4")).unwrap();
        let args = command.get_args().collect::<Vec<_>>();
        assert_eq!(&args[..3], ["-protocol_whitelist", "file", "-i"]);
        assert!(Path::new(args[3]).is_absolute());
    }
}
