use std::collections::HashMap;
use std::io::{BufReader, Cursor, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use explorer::{HEAD_LEN, Viewer, viewer_for};
use image::metadata::Orientation;
use image::{ColorType, ImageDecoder as _, ImageFormat, ImageReader};
use serde_json::Value;

use crate::audio::decode::AudioMetadata;
use crate::stage::heif;
use crate::stage::load::{IMAGE_LIMIT, open_regular};
use crate::stage::raw::{self, Camera};
use crate::video::decode::VideoMetadata;

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
const MAX_PNG_CHUNKS: usize = 1024;
const MAX_CHUNK_BYTES: usize = 128 * 1024;
const MAX_TOTAL_TEXT_BYTES: usize = 256 * 1024;
const MAX_EXIF_BYTES: usize = 256 * 1024;
const MAX_IFD_ENTRIES: usize = 256;
const MAX_TEXT_INSPECT_BYTES: usize = 256 * 1024;
const MAX_PROMPT_CHARS: usize = 8_000;
const MAX_JPEG_SEGMENTS: usize = 256;
const MAX_JPEG_SCAN_BYTES: usize = 64 * 1024;
const MAX_WEBP_CHUNKS: usize = 128;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FileMetadata {
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    pub(crate) kind_label: &'static str,
    pub(crate) extension: String,
    pub(crate) size: u64,
    pub(crate) modified: Option<String>,
    pub(crate) detail: MediaDetail,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum MediaDetail {
    Image(Box<ImageMeta>),
    Audio(Box<AudioMetadata>),
    Video(Box<VideoMetadata>),
    Text(TextMeta),
    Other,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TextMeta {
    pub(crate) language: String,
    pub(crate) lines: usize,
    pub(crate) chars: usize,
    pub(crate) truncated: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ImageMeta {
    pub(crate) width: Option<u32>,
    pub(crate) height: Option<u32>,
    pub(crate) format: Option<String>,
    pub(crate) color: Option<String>,
    pub(crate) has_icc_profile: bool,
    pub(crate) exif: Option<ExifMeta>,
    pub(crate) generation: Option<GenerationMeta>,
    pub(crate) description: Option<String>,
    pub(crate) software: Option<String>,
}

impl ImageMeta {
    pub(crate) fn dimensions_label(&self) -> Option<String> {
        let (w, h) = (self.width?, self.height?);
        if w == 0 || h == 0 {
            return None;
        }
        let pixels = u64::from(w) * u64::from(h);
        if pixels >= 1_000_000 {
            #[expect(
                clippy::cast_precision_loss,
                reason = "megapixel display needs only one decimal place"
            )]
            let mp = pixels as f64 / 1_000_000.0;
            Some(format!("{w} × {h} ({mp:.1} MP)"))
        } else {
            Some(format!("{w} × {h}"))
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ExifMeta {
    pub(crate) camera: Option<String>,
    pub(crate) lens: Option<String>,
    pub(crate) taken_at: Option<String>,
    pub(crate) exposure: Option<String>,
    pub(crate) aperture: Option<String>,
    pub(crate) iso: Option<u32>,
    pub(crate) focal_length: Option<String>,
    pub(crate) software: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) user_comment: Option<String>,
}

impl ExifMeta {
    pub(crate) fn has_camera_info(&self) -> bool {
        self.camera.is_some()
            || self.lens.is_some()
            || self.taken_at.is_some()
            || self.exposure_summary().is_some()
    }

    pub(crate) fn exposure_summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(focal) = &self.focal_length {
            parts.push(focal.clone());
        }
        if let Some(aperture) = &self.aperture {
            parts.push(aperture.clone());
        }
        if let Some(exposure) = &self.exposure {
            parts.push(exposure.clone());
        }
        if let Some(iso) = self.iso {
            parts.push(format!("ISO {iso}"));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct GenerationMeta {
    pub(crate) source: &'static str,
    pub(crate) prompt: String,
    pub(crate) negative_prompt: Option<String>,
    pub(crate) params: Vec<(String, String)>,
}

pub(crate) fn inspect_file(path: &Path, stop: &AtomicBool) -> Option<FileMetadata> {
    if stop.load(Ordering::Relaxed) {
        return None;
    }
    let (mut file, fs_meta) = open_regular(path).ok()??;
    let size = fs_meta.len();
    let modified = fs_meta.modified().ok().and_then(format_system_time);
    let name = path
        .file_name()
        .map_or_default(|n| n.to_string_lossy().into_owned());
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .map_or_default(str::to_ascii_uppercase);

    let mut head = Vec::new();
    let _read = file.by_ref().take(HEAD_LEN as u64).read_to_end(&mut head);
    let viewer = viewer_for(&name, &head);
    let (kind_label, detail) = match viewer {
        Viewer::Image => {
            let image_meta = if size <= IMAGE_LIMIT || raw::is_raw(path) {
                let _rewound = file.seek(SeekFrom::Start(0));
                inspect_image(file, &head, &extension)
            } else {
                ImageMeta {
                    format: (!extension.is_empty()).then(|| extension.clone()),
                    ..ImageMeta::default()
                }
            };
            ("Image", MediaDetail::Image(Box::new(image_meta)))
        }
        Viewer::Audio => {
            let detail = crate::audio::probe_audio_metadata(path)
                .ok()
                .map_or(MediaDetail::Other, |m| MediaDetail::Audio(Box::new(m)));
            ("Audio", detail)
        }
        Viewer::Video => {
            let detail = crate::video::probe_video_metadata(path, stop)
                .ok()
                .map_or(MediaDetail::Other, |m| MediaDetail::Video(Box::new(m)));
            ("Video", detail)
        }
        Viewer::Markdown => (
            "Markdown",
            MediaDetail::Text(inspect_text(file, head, size, "Markdown")),
        ),
        Viewer::Code => {
            let lang = if extension.is_empty() {
                "Text".to_owned()
            } else {
                extension.clone()
            };
            (
                "Text",
                MediaDetail::Text(inspect_text(file, head, size, &lang)),
            )
        }
        Viewer::Pdf => ("PDF", MediaDetail::Other),
        Viewer::Unsupported => ("File", MediaDetail::Other),
    };

    Some(FileMetadata {
        name,
        path: path.to_path_buf(),
        kind_label,
        extension,
        size,
        modified,
        detail,
    })
}

pub(crate) fn extract_searchable_prompt_text(path: &Path) -> Option<String> {
    let (mut file, fs_meta) = open_regular(path).ok()??;
    if raw::is_raw(path) {
        let exif = raw_exif(&mut file)?;
        let (generation, description, _) = resolve_image_texts(&[], Some(&exif));
        return build_searchable_text(generation.as_ref(), Some(&exif), description.as_deref());
    }
    if fs_meta.len() > IMAGE_LIMIT {
        return None;
    }
    let mut reader = BufReader::new(file);
    extract_searchable_from_reader(&mut reader)
}

pub(crate) fn extract_searchable_prompt_bytes(bytes: &[u8]) -> Option<String> {
    let mut cursor = Cursor::new(bytes);
    extract_searchable_from_reader(&mut cursor)
}

fn extract_searchable_from_reader<R: std::io::Read + std::io::Seek>(
    reader: &mut R,
) -> Option<String> {
    let mut magic = [0u8; 12];
    let n = reader.read(&mut magic).ok()?;
    let head = &magic[..n];
    reader.seek(SeekFrom::Start(0)).ok()?;

    let (png_texts, exif_raw) = if head.starts_with(&PNG_SIGNATURE) {
        scan_png_chunks(reader)
    } else if head.len() >= 3 && head[0] == 0xFF && head[1] == 0xD8 && head[2] == 0xFF {
        (Vec::new(), scan_jpeg_exif(reader))
    } else if head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        (Vec::new(), scan_webp_exif(reader))
    } else if heif::is_heif(head) {
        (Vec::new(), heifer::read_metadata_reader(reader).ok()?.exif)
    } else {
        return None;
    };

    let exif = exif_raw.as_deref().and_then(parse_exif);
    let (generation, description, _) = resolve_image_texts(&png_texts, exif.as_ref());
    build_searchable_text(generation.as_ref(), exif.as_ref(), description.as_deref())
}

fn build_searchable_text(
    generation: Option<&GenerationMeta>,
    exif: Option<&ExifMeta>,
    description: Option<&str>,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(gen_meta) = generation {
        if !gen_meta.prompt.is_empty() {
            parts.push(gen_meta.prompt.clone());
        }
        for (k, v) in &gen_meta.params {
            if matches!(
                k.as_str(),
                "Model" | "Sampler" | "Seed" | "Scheduler" | "Checkpoint"
            ) && !v.is_empty()
            {
                parts.push(v.clone());
            }
        }
    }
    if let Some(desc) = description
        && !desc.is_empty()
    {
        parts.push(desc.to_owned());
    }
    if let Some(exif) = exif {
        if let Some(camera) = &exif.camera {
            parts.push(camera.clone());
        }
        if let Some(lens) = &exif.lens {
            parts.push(lens.clone());
        }
    }
    if parts.is_empty() {
        return None;
    }
    let combined = parts.join("\n");
    let trimmed = sanitize_text(&combined, MAX_PROMPT_CHARS);
    (!trimmed.is_empty()).then_some(trimmed)
}

fn inspect_text(
    mut file: std::fs::File,
    mut buf: Vec<u8>,
    total_size: u64,
    language: &str,
) -> TextMeta {
    let remaining = MAX_TEXT_INSPECT_BYTES.saturating_sub(buf.len());
    if remaining > 0 {
        let _read = file.by_ref().take(remaining as u64).read_to_end(&mut buf);
    }
    let truncated = total_size > buf.len() as u64;
    let decoded = String::from_utf8_lossy(&buf);
    let lines = if decoded.is_empty() {
        0
    } else {
        decoded.lines().count()
    };
    let chars = decoded.chars().count();
    TextMeta {
        language: language.to_owned(),
        lines,
        chars,
        truncated,
    }
}

fn inspect_image(mut file: std::fs::File, head: &[u8], ext: &str) -> ImageMeta {
    if ext == "SVG" || looks_like_svg(head) {
        return ImageMeta {
            format: Some("SVG".to_owned()),
            ..ImageMeta::default()
        };
    }
    if explorer::is_camera_raw_extension(ext) {
        return inspect_raw(&mut file, ext);
    }
    if heif::is_heif(head) {
        return inspect_heif(BufReader::new(file));
    }

    let mut buffered = BufReader::new(file);
    let mut png_texts = Vec::new();
    let mut png_exif = None;
    if head.starts_with(&PNG_SIGNATURE) {
        let (texts, exif) = scan_png_chunks(&mut buffered);
        png_texts = texts;
        png_exif = exif;
        let _rewound = buffered.seek(SeekFrom::Start(0));
    }

    let mut meta = ImageMeta::default();
    let mut exif_bytes = png_exif;

    if let Ok(reader) = ImageReader::new(buffered).with_guessed_format() {
        if let Some(fmt) = reader.format() {
            meta.format = Some(format_image_format(fmt).to_owned());
        }
        if let Ok(mut decoder) = reader.into_decoder() {
            let orientation = decoder.orientation().ok();
            let (raw_w, raw_h) = decoder.dimensions();
            let (w, h) = if matches!(
                orientation,
                Some(
                    Orientation::Rotate90
                        | Orientation::Rotate270
                        | Orientation::Rotate90FlipH
                        | Orientation::Rotate270FlipH
                )
            ) {
                (raw_h, raw_w)
            } else {
                (raw_w, raw_h)
            };
            if w > 0 && h > 0 {
                meta.width = Some(w);
                meta.height = Some(h);
            }
            meta.color = Some(format_color_type(decoder.color_type()).to_owned());
            meta.has_icc_profile = decoder.icc_profile().ok().flatten().is_some();
            if exif_bytes.is_none() {
                exif_bytes = decoder.exif_metadata().ok().flatten();
            }
        }
    }

    if meta.format.is_none() && !ext.is_empty() {
        meta.format = Some(ext.to_owned());
    }

    let exif = exif_bytes.as_deref().and_then(parse_exif);
    let (generation, description, software) = resolve_image_texts(&png_texts, exif.as_ref());
    meta.generation = generation;
    meta.description = description;
    meta.software = software;
    meta.exif = exif;
    meta
}

fn inspect_heif(mut file: BufReader<std::fs::File>) -> ImageMeta {
    let info = heifer::read_info_reader(&mut file).ok();
    let _rewound = file.seek(SeekFrom::Start(0));
    let metadata = heifer::read_metadata_reader(&mut file).unwrap_or_default();
    let exif = metadata.exif.as_deref().and_then(parse_exif);
    let (generation, description, software) = resolve_image_texts(&[], exif.as_ref());
    let format = match info.map(|info| info.kind) {
        Some(heifer::FileKind::Avif) => "AVIF",
        Some(heifer::FileKind::Heic) => "HEIC",
        _ => "HEIF",
    };
    ImageMeta {
        width: info.map(|info| info.width),
        height: info.map(|info| info.height),
        format: Some(format.to_owned()),
        color: info.map(|info| {
            let channels = if info.has_alpha { "RGBA" } else { "RGB" };
            format!("{}-bit {channels}", info.bit_depth)
        }),
        has_icc_profile: metadata.icc_profile.is_some(),
        exif,
        generation,
        description,
        software,
    }
}

fn inspect_raw(file: &mut std::fs::File, ext: &str) -> ImageMeta {
    let exif = raw_exif(file);
    let (generation, description, software) = resolve_image_texts(&[], exif.as_ref());
    let size = raw::preview(file)
        .ok()
        .flatten()
        .map(|preview| preview.size);
    ImageMeta {
        width: size.map(|(width, _)| width),
        height: size.map(|(_, height)| height),
        format: Some(size.map_or_else(|| ext.to_owned(), |_| format!("{ext} preview"))),
        exif,
        generation,
        description,
        software,
        ..ImageMeta::default()
    }
}

fn looks_like_svg(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(head);
    let trimmed = text.trim_start_matches(['\u{feff}', ' ', '\t', '\r', '\n']);
    trimmed.starts_with("<svg") || (trimmed.starts_with("<?xml") && trimmed.contains("<svg"))
}

fn format_image_format(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Png => "PNG",
        ImageFormat::Jpeg => "JPEG",
        ImageFormat::Gif => "GIF",
        ImageFormat::WebP => "WebP",
        ImageFormat::Tiff => "TIFF",
        ImageFormat::Bmp => "BMP",
        ImageFormat::Ico => "ICO",
        ImageFormat::Avif => "AVIF",
        ImageFormat::Qoi => "QOI",
        _ => "Image",
    }
}

fn format_color_type(color: ColorType) -> &'static str {
    match color {
        ColorType::L8 => "8-bit Grayscale",
        ColorType::La8 => "8-bit Grayscale + Alpha",
        ColorType::Rgb8 => "8-bit RGB",
        ColorType::Rgba8 => "8-bit RGBA",
        ColorType::L16 => "16-bit Grayscale",
        ColorType::La16 => "16-bit Grayscale + Alpha",
        ColorType::Rgb16 => "16-bit RGB",
        ColorType::Rgba16 => "16-bit RGBA",
        ColorType::Rgb32F => "32-bit Float RGB",
        ColorType::Rgba32F => "32-bit Float RGBA",
        _ => "Color",
    }
}

fn format_system_time(time: SystemTime) -> Option<String> {
    let ts = jiff::Timestamp::try_from(time).ok()?;
    let zoned = ts.to_zoned_datetime(jiff::tz::TimeZone::system());
    Some(zoned.strftime("%Y-%m-%d %H:%M").to_string())
}

fn scan_png_chunks<R: std::io::Read + std::io::Seek>(
    reader: &mut R,
) -> (Vec<(String, String)>, Option<Vec<u8>>) {
    let mut sig = [0u8; 8];
    if reader.read_exact(&mut sig).is_err() || sig != PNG_SIGNATURE {
        return (Vec::new(), None);
    }

    let mut texts = Vec::new();
    let mut exif = None;
    let mut total_text_bytes = 0usize;

    for _ in 0..MAX_PNG_CHUNKS {
        let mut header = [0u8; 8];
        if reader.read_exact(&mut header).is_err() {
            break;
        }
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let kind = &header[4..8];
        if kind == b"IEND" {
            break;
        }

        let want_text = (kind == b"tEXt" || kind == b"iTXt")
            && len <= MAX_CHUNK_BYTES
            && total_text_bytes.saturating_add(len) <= MAX_TOTAL_TEXT_BYTES;
        let want_exif = kind == b"eXIf" && exif.is_none() && len <= MAX_EXIF_BYTES;

        if want_text || want_exif {
            let mut payload = vec![0u8; len];
            if reader.read_exact(&mut payload).is_err() {
                break;
            }
            let mut crc = [0u8; 4];
            if reader.read_exact(&mut crc).is_err() {
                break;
            }
            if want_exif {
                exif = Some(payload);
            } else {
                total_text_bytes = total_text_bytes.saturating_add(len);
                let parsed = if kind == b"tEXt" {
                    parse_png_text_chunk(&payload)
                } else {
                    parse_png_itxt_chunk(&payload)
                };
                if let Some(pair) = parsed {
                    texts.push(pair);
                }
            }
        } else {
            let Some(skip) = i64::try_from(len).ok().and_then(|n| n.checked_add(4)) else {
                break;
            };
            if reader.seek(SeekFrom::Current(skip)).is_err() {
                break;
            }
        }
    }

    (texts, exif)
}

fn parse_png_text_chunk(payload: &[u8]) -> Option<(String, String)> {
    let nul = payload.iter().position(|&b| b == 0)?;
    let keyword = decode_latin1(&payload[..nul]);
    let value = decode_text_lossy(&payload[nul + 1..]);
    if keyword.is_empty() || value.is_empty() {
        return None;
    }
    Some((keyword, value))
}

fn parse_png_itxt_chunk(payload: &[u8]) -> Option<(String, String)> {
    let nul1 = payload.iter().position(|&b| b == 0)?;
    let keyword = decode_latin1(&payload[..nul1]);
    let rest = payload.get(nul1 + 1..)?;
    let &comp_flag = rest.first()?;
    if comp_flag != 0 {
        return None;
    }
    let after_comp = rest.get(2..)?;
    let nul2 = after_comp.iter().position(|&b| b == 0)?;
    let after_lang = after_comp.get(nul2 + 1..)?;
    let nul3 = after_lang.iter().position(|&b| b == 0)?;
    let text_bytes = after_lang.get(nul3 + 1..)?;
    let value = String::from_utf8_lossy(text_bytes).into_owned();
    if keyword.is_empty() || value.is_empty() {
        return None;
    }
    Some((keyword, value))
}

fn decode_latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| char::from(b)).collect()
}

fn decode_text_lossy(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_owned(),
        Err(_) => decode_latin1(bytes),
    }
}

fn scan_jpeg_exif<R: std::io::Read + std::io::Seek>(reader: &mut R) -> Option<Vec<u8>> {
    let mut soi = [0u8; 2];
    reader.read_exact(&mut soi).ok()?;
    if soi != [0xFF, 0xD8] {
        return None;
    }

    let mut scanned_bytes = 0_usize;
    for _ in 0..MAX_JPEG_SEGMENTS {
        let mut byte = [0u8; 1];
        loop {
            if scanned_bytes >= MAX_JPEG_SCAN_BYTES {
                return None;
            }
            reader.read_exact(&mut byte).ok()?;
            scanned_bytes += 1;
            if byte[0] == 0xFF {
                break;
            }
        }
        let mut marker = [0u8; 1];
        loop {
            if scanned_bytes >= MAX_JPEG_SCAN_BYTES {
                return None;
            }
            reader.read_exact(&mut marker).ok()?;
            scanned_bytes += 1;
            if marker[0] != 0xFF {
                break;
            }
        }
        let code = marker[0];
        if code == 0xD9 || code == 0xDA {
            return None;
        }
        if (0xD0..=0xD8).contains(&code) || code == 0x01 {
            continue;
        }
        let mut len_buf = [0u8; 2];
        reader.read_exact(&mut len_buf).ok()?;
        let seg_len = usize::from(u16::from_be_bytes(len_buf));
        let payload_len = seg_len.checked_sub(2)?;
        if code == 0xE1 && (6..=MAX_EXIF_BYTES).contains(&payload_len) {
            let mut prefix = [0u8; 6];
            reader.read_exact(&mut prefix).ok()?;
            let remain = payload_len - 6;
            if &prefix == b"Exif\0\0" {
                let mut exif = vec![0u8; remain];
                reader.read_exact(&mut exif).ok()?;
                return Some(exif);
            }
            let skip = i64::try_from(remain).ok()?;
            reader.seek(SeekFrom::Current(skip)).ok()?;
        } else {
            let skip = i64::try_from(payload_len).ok()?;
            reader.seek(SeekFrom::Current(skip)).ok()?;
        }
    }
    None
}

fn scan_webp_exif<R: std::io::Read + std::io::Seek>(reader: &mut R) -> Option<Vec<u8>> {
    let mut header = [0u8; 12];
    reader.read_exact(&mut header).ok()?;
    if &header[0..4] != b"RIFF" || &header[8..12] != b"WEBP" {
        return None;
    }
    for _ in 0..MAX_WEBP_CHUNKS {
        let mut chunk_hdr = [0u8; 8];
        if reader.read_exact(&mut chunk_hdr).is_err() {
            break;
        }
        let size =
            u32::from_le_bytes([chunk_hdr[4], chunk_hdr[5], chunk_hdr[6], chunk_hdr[7]]) as usize;
        let padded = size.saturating_add(size & 1);
        if &chunk_hdr[0..4] == b"EXIF" && size <= MAX_EXIF_BYTES {
            let mut buf = vec![0u8; size];
            reader.read_exact(&mut buf).ok()?;
            return Some(buf);
        }
        let skip = i64::try_from(padded).ok()?;
        if reader.seek(SeekFrom::Current(skip)).is_err() {
            break;
        }
    }
    None
}

fn resolve_image_texts(
    png_texts: &[(String, String)],
    exif: Option<&ExifMeta>,
) -> (Option<GenerationMeta>, Option<String>, Option<String>) {
    let mut generation = None;
    let mut description = None;
    let mut software = None;

    for (key, value) in png_texts {
        let lower = key.to_ascii_lowercase();
        match lower.as_str() {
            "parameters" if generation.is_none() => {
                generation = parse_a1111_parameters(value);
            }
            "prompt" if generation.is_none() => {
                generation = parse_comfyui_prompt(value).or_else(|| parse_plain_prompt(value));
            }
            "comment" => {
                if generation.is_none() {
                    generation = parse_novelai_comment(value)
                        .or_else(|| parse_a1111_parameters(value))
                        .or_else(|| parse_comfyui_prompt(value));
                }
                if generation.is_none() && description.is_none() {
                    let clean = sanitize_text(value, MAX_PROMPT_CHARS);
                    if !clean.is_empty() {
                        description = Some(clean);
                    }
                }
            }
            "description" if description.is_none() => {
                let clean = sanitize_text(value, MAX_PROMPT_CHARS);
                if !clean.is_empty() {
                    description = Some(clean);
                }
            }
            "software" if software.is_none() => {
                let clean = sanitize_text(value, 200);
                if !clean.is_empty() {
                    software = Some(clean);
                }
            }
            _ => {}
        }
    }

    if generation.is_none()
        && let Some(comment) = exif.and_then(|e| e.user_comment.as_deref())
    {
        generation = parse_a1111_parameters(comment)
            .or_else(|| parse_comfyui_prompt(comment))
            .or_else(|| parse_novelai_comment(comment));
        if generation.is_none() && description.is_none() {
            let clean = sanitize_text(comment, MAX_PROMPT_CHARS);
            if !clean.is_empty() {
                description = Some(clean);
            }
        }
    }

    if description.is_none() {
        description = exif
            .and_then(|e| e.description.as_deref())
            .map(|d| sanitize_text(d, MAX_PROMPT_CHARS))
            .filter(|d| !d.is_empty());
    }
    if software.is_none() {
        software = exif
            .and_then(|e| e.software.as_deref())
            .map(|s| sanitize_text(s, 200))
            .filter(|s| !s.is_empty());
    }

    (generation, description, software)
}

fn parse_plain_prompt(raw: &str) -> Option<GenerationMeta> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('{') {
        return None;
    }
    Some(GenerationMeta {
        source: "Metadata",
        prompt: sanitize_text(trimmed, MAX_PROMPT_CHARS),
        negative_prompt: None,
        params: Vec::new(),
    })
}

pub(crate) fn parse_a1111_parameters(raw: &str) -> Option<GenerationMeta> {
    let cleaned = raw.replace("\r\n", "\n");
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }

    let lines: Vec<&str> = trimmed.lines().collect();
    let last_line = lines.last().copied().unwrap_or_default().trim();
    let has_params_line = last_line.starts_with("Steps:")
        || (last_line.contains("Sampler:") && last_line.contains("Seed:"));
    let has_neg_marker = trimmed.contains("Negative prompt:");

    if !has_params_line && !has_neg_marker {
        return None;
    }

    let (body, params) = if has_params_line {
        let body_lines = &lines[..lines.len().saturating_sub(1)];
        (body_lines.join("\n"), parse_a1111_param_line(last_line))
    } else {
        (trimmed.to_owned(), Vec::new())
    };

    let (prompt_raw, neg_raw) = if let Some((before, after)) = body.split_once("Negative prompt:") {
        let neg = after.trim();
        (before.trim(), (!neg.is_empty()).then_some(neg))
    } else {
        (body.trim(), None)
    };

    let prompt = sanitize_text(prompt_raw, MAX_PROMPT_CHARS);
    let negative_prompt = neg_raw
        .map(|s| sanitize_text(s, MAX_PROMPT_CHARS))
        .filter(|s| !s.is_empty());
    if prompt.is_empty() && negative_prompt.is_none() && params.is_empty() {
        return None;
    }

    Some(GenerationMeta {
        source: "Automatic1111",
        prompt,
        negative_prompt,
        params,
    })
}

fn parse_a1111_param_line(line: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut brace_depth = 0usize;

    for ch in line.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                current.push(ch);
            }
            '{' | '[' => {
                brace_depth += 1;
                current.push(ch);
            }
            '}' | ']' => {
                brace_depth = brace_depth.saturating_sub(1);
                current.push(ch);
            }
            ',' if !in_quotes && brace_depth == 0 => {
                push_a1111_kv(&current, &mut out);
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    push_a1111_kv(&current, &mut out);
    out
}

fn push_a1111_kv(segment: &str, out: &mut Vec<(String, String)>) {
    let Some((k, v)) = segment.split_once(':') else {
        return;
    };
    let key = normalize_param_key(k.trim());
    let val = sanitize_text(v.trim().trim_matches('"'), 160);
    if !key.is_empty() && !val.is_empty() && out.len() < 16 {
        out.push((key, val));
    }
}

fn normalize_param_key(raw: &str) -> String {
    match raw {
        "CFG scale" => "CFG".to_owned(),
        "Schedule type" => "Scheduler".to_owned(),
        "Denoising strength" => "Denoise".to_owned(),
        other => sanitize_text(other, 40),
    }
}

fn parse_novelai_comment(raw: &str) -> Option<GenerationMeta> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') || trimmed.len() > MAX_TOTAL_TEXT_BYTES {
        return None;
    }
    let obj = serde_json::from_str::<Value>(trimmed).ok()?;
    let prompt = obj.get("prompt")?.as_str()?;
    let prompt = sanitize_text(prompt, MAX_PROMPT_CHARS);
    if prompt.is_empty() {
        return None;
    }
    let negative_prompt = obj
        .get("uc")
        .and_then(Value::as_str)
        .map(|s| sanitize_text(s, MAX_PROMPT_CHARS))
        .filter(|s| !s.is_empty());
    let mut params = Vec::new();
    for (field, label) in [
        ("steps", "Steps"),
        ("sampler", "Sampler"),
        ("scale", "CFG"),
        ("seed", "Seed"),
    ] {
        if let Some(val) = json_scalar_string(obj.get(field)) {
            params.push((label.to_owned(), val));
        }
    }
    Some(GenerationMeta {
        source: "NovelAI",
        prompt,
        negative_prompt,
        params,
    })
}

pub(crate) fn parse_comfyui_prompt(raw: &str) -> Option<GenerationMeta> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') || trimmed.len() > MAX_TOTAL_TEXT_BYTES {
        return None;
    }
    let root = serde_json::from_str::<Value>(trimmed).ok()?;
    let nodes = root.as_object()?;
    if nodes.is_empty() {
        return None;
    }

    let mut by_id: HashMap<&str, (&str, &serde_json::Map<String, Value>)> = HashMap::new();
    for (id, node) in nodes {
        let Some(class_type) = node.get("class_type").and_then(Value::as_str) else {
            continue;
        };
        let Some(inputs) = node.get("inputs").and_then(Value::as_object) else {
            continue;
        };
        by_id.insert(id.as_str(), (class_type, inputs));
    }
    if by_id.is_empty() {
        return None;
    }

    let mut prompt = None;
    let mut negative = None;
    let mut params = Vec::new();

    if let Some((sampler_id, _)) = find_comfy_sampler(&by_id) {
        let (_, inputs) = by_id[sampler_id];
        prompt = follow_comfy_text(&by_id, inputs.get("positive"), 0);
        negative = follow_comfy_text(&by_id, inputs.get("negative"), 0);
        collect_comfy_sampler_params(inputs, &mut params);
    }

    if let Some(model) = find_comfy_model(&by_id) {
        params.insert(0, ("Model".to_owned(), model));
    }

    if prompt.is_none() {
        let mut texts: Vec<(&str, String)> = by_id
            .iter()
            .filter(|(_, (class, _))| class.contains("CLIPTextEncode") || class.contains("Prompt"))
            .filter_map(|(&id, (_, inputs))| extract_node_text(inputs).map(|t| (id, t)))
            .collect();
        texts.sort_by_key(|(id, _)| *id);
        let mut iter = texts.into_iter().map(|(_, t)| t);
        prompt = iter.next();
        if negative.is_none() {
            negative = iter.next();
        }
    }

    let prompt = prompt.map_or_default(|s| sanitize_text(&s, MAX_PROMPT_CHARS));
    let negative_prompt = negative
        .map(|s| sanitize_text(&s, MAX_PROMPT_CHARS))
        .filter(|s| !s.is_empty());

    if prompt.is_empty() && negative_prompt.is_none() && params.is_empty() {
        return None;
    }

    Some(GenerationMeta {
        source: "ComfyUI",
        prompt,
        negative_prompt,
        params,
    })
}

fn find_comfy_sampler<'a>(
    by_id: &HashMap<&'a str, (&'a str, &'a serde_json::Map<String, Value>)>,
) -> Option<(&'a str, &'a str)> {
    let mut candidates: Vec<(&'a str, &'a str)> = by_id
        .iter()
        .filter(|(_, (class, _))| {
            matches!(
                *class,
                "KSampler" | "KSamplerAdvanced" | "SamplerCustom" | "SamplerCustomAdvanced"
            ) || class.contains("KSampler")
        })
        .map(|(&id, &(class, _))| (id, class))
        .collect();
    candidates.sort_by_key(|(id, _)| *id);
    candidates.into_iter().next()
}

fn collect_comfy_sampler_params(
    inputs: &serde_json::Map<String, Value>,
    params: &mut Vec<(String, String)>,
) {
    for (field, label) in [
        ("steps", "Steps"),
        ("sampler_name", "Sampler"),
        ("scheduler", "Scheduler"),
        ("cfg", "CFG"),
        ("seed", "Seed"),
        ("noise_seed", "Seed"),
        ("denoise", "Denoise"),
    ] {
        if params.iter().any(|(k, _)| k == label) {
            continue;
        }
        if let Some(val) = json_scalar_string(inputs.get(field)) {
            params.push((label.to_owned(), val));
        }
    }
}

fn find_comfy_model(
    by_id: &HashMap<&str, (&str, &serde_json::Map<String, Value>)>,
) -> Option<String> {
    let mut ids: Vec<&str> = by_id.keys().copied().collect();
    ids.sort_unstable();
    for id in ids {
        let (_, inputs) = by_id[id];
        for key in ["ckpt_name", "unet_name", "model_name", "diffusion_model"] {
            if let Some(name) = inputs.get(key).and_then(Value::as_str) {
                let clean = sanitize_text(name, 140);
                if !clean.is_empty() {
                    return Some(clean);
                }
            }
        }
    }
    None
}

fn follow_comfy_text(
    by_id: &HashMap<&str, (&str, &serde_json::Map<String, Value>)>,
    link: Option<&Value>,
    depth: usize,
) -> Option<String> {
    if depth >= 6 {
        return None;
    }
    let arr = link?.as_array()?;
    let target_id = arr.first()?.as_str()?;
    let (_, inputs) = by_id.get(target_id)?;
    if let Some(text) = extract_node_text(inputs) {
        return Some(text);
    }
    for key in ["conditioning", "positive", "text", "string"] {
        if let Some(found) = follow_comfy_text(by_id, inputs.get(key), depth + 1) {
            return Some(found);
        }
    }
    None
}

fn extract_node_text(inputs: &serde_json::Map<String, Value>) -> Option<String> {
    for key in ["text", "t5xxl", "clip_l", "text_g", "text_l", "prompt"] {
        if let Some(s) = inputs.get(key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn json_scalar_string(value: Option<&Value>) -> Option<String> {
    let value = value?;
    match value {
        Value::String(s) if !s.trim().is_empty() => Some(sanitize_text(s.trim(), 120)),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Endian {
    Little,
    Big,
}

impl Endian {
    pub(crate) fn of(tiff: &[u8]) -> Option<Self> {
        match tiff.get(..2)? {
            b"II" => Some(Self::Little),
            b"MM" => Some(Self::Big),
            _ => None,
        }
    }

    pub(crate) const fn u16_bytes(self, value: u16) -> [u8; 2] {
        match self {
            Self::Little => value.to_le_bytes(),
            Self::Big => value.to_be_bytes(),
        }
    }

    pub(crate) fn u16(self, bytes: &[u8]) -> Option<u16> {
        let arr: [u8; 2] = bytes.get(..2)?.try_into().ok()?;
        Some(match self {
            Self::Little => u16::from_le_bytes(arr),
            Self::Big => u16::from_be_bytes(arr),
        })
    }

    pub(crate) fn u32(self, bytes: &[u8]) -> Option<u32> {
        let arr: [u8; 4] = bytes.get(..4)?.try_into().ok()?;
        Some(match self {
            Self::Little => u32::from_le_bytes(arr),
            Self::Big => u32::from_be_bytes(arr),
        })
    }
}

pub(crate) fn parse_exif(raw: &[u8]) -> Option<ExifMeta> {
    let tiff = raw.strip_prefix(b"Exif\0\0").unwrap_or(raw);
    if tiff.len() < 8 || tiff.len() > MAX_EXIF_BYTES {
        return None;
    }
    let endian = match tiff.get(..4)? {
        [0x49, 0x49, 42, 0] => Endian::Little,
        [0x4D, 0x4D, 0, 42] => Endian::Big,
        _ => return None,
    };
    let ifd0_offset = usize::try_from(endian.u32(tiff.get(4..8)?)?).ok()?;
    let mut meta = ExifMeta::default();
    let mut make = None;
    let mut model = None;
    let mut fallback_date = None;
    let mut exif_ifd_offset = None;

    visit_ifd(tiff, endian, ifd0_offset, |tag, ty, count, val| match tag {
        0x010E => meta.description = read_exif_ascii(tiff, ty, count, val),
        0x010F => make = read_exif_ascii(tiff, ty, count, val),
        0x0110 => model = read_exif_ascii(tiff, ty, count, val),
        0x0131 => meta.software = read_exif_ascii(tiff, ty, count, val),
        0x0132 => fallback_date = read_exif_ascii(tiff, ty, count, val).map(normalize_exif_date),
        0x8769 => exif_ifd_offset = read_exif_u32(tiff, endian, ty, count, val),
        _ => {}
    });

    if let Some(offset) = exif_ifd_offset.and_then(|o| usize::try_from(o).ok()) {
        read_exposure(tiff, endian, offset, &mut meta);
    }

    if meta.taken_at.is_none() {
        meta.taken_at = fallback_date;
    }
    meta.camera = combine_camera(make.as_deref(), model.as_deref());

    let any = meta.has_camera_info()
        || meta.software.is_some()
        || meta.description.is_some()
        || meta.user_comment.is_some();
    any.then_some(meta)
}

fn read_exposure(tiff: &[u8], endian: Endian, offset: usize, meta: &mut ExifMeta) {
    visit_ifd(tiff, endian, offset, |tag, ty, count, val| match tag {
        0x829A => {
            meta.exposure =
                read_exif_rational(tiff, endian, ty, count, val).and_then(format_exposure);
        }
        0x829D => {
            meta.aperture =
                read_exif_rational(tiff, endian, ty, count, val).and_then(format_aperture);
        }
        0x8827 => meta.iso = read_exif_u32(tiff, endian, ty, count, val),
        0x9003 => {
            meta.taken_at = read_exif_ascii(tiff, ty, count, val).map(normalize_exif_date);
        }
        0x920A => {
            meta.focal_length =
                read_exif_rational(tiff, endian, ty, count, val).and_then(format_focal_length);
        }
        0x9286 => meta.user_comment = read_exif_user_comment(tiff, ty, count, val),
        0xA434 => meta.lens = read_exif_ascii(tiff, ty, count, val),
        _ => {}
    });
}

pub(crate) fn jpeg_exif(jpeg: &[u8]) -> Option<Vec<u8>> {
    scan_jpeg_exif(&mut Cursor::new(jpeg))
}

fn raw_exif(file: &mut std::fs::File) -> Option<ExifMeta> {
    match raw::camera(&mut *file)? {
        Camera::Tiff(tiff) => parse_exif(&tiff),
        Camera::Canon { main, exposure } => {
            let mut meta = parse_exif(&main)?;
            if let Some(endian) = Endian::of(&exposure)
                && let Some(first) = exposure.get(4..).and_then(|at| endian.u32(at))
                && let Ok(first) = usize::try_from(first)
            {
                read_exposure(&exposure, endian, first, &mut meta);
            }
            Some(meta)
        }
        Camera::InPreview => parse_exif(&jpeg_exif(&raw::preview(file).ok()??.jpeg)?),
    }
}

pub(crate) fn visit_ifd<F>(tiff: &[u8], endian: Endian, offset: usize, mut on_entry: F)
where
    F: FnMut(u16, u16, u32, &[u8]),
{
    let Some(count_bytes) = tiff.get(offset..offset.saturating_add(2)) else {
        return;
    };
    let Some(entry_count) = endian.u16(count_bytes) else {
        return;
    };
    let count = usize::from(entry_count).min(MAX_IFD_ENTRIES);
    for i in 0..count {
        let Some(pos) = offset.checked_add(2).and_then(|p| p.checked_add(i * 12)) else {
            break;
        };
        let Some(entry) = tiff.get(pos..pos.saturating_add(12)) else {
            break;
        };
        let (Some(tag), Some(ty), Some(cnt)) = (
            endian.u16(&entry[0..2]),
            endian.u16(&entry[2..4]),
            endian.u32(&entry[4..8]),
        ) else {
            break;
        };
        on_entry(tag, ty, cnt, &entry[8..12]);
    }
}

fn exif_value_slice<'a>(
    tiff: &'a [u8],
    endian: Endian,
    byte_len: usize,
    inline: &'a [u8],
) -> Option<&'a [u8]> {
    if byte_len == 0 || byte_len > MAX_EXIF_BYTES {
        return None;
    }
    if byte_len <= 4 {
        inline.get(..byte_len)
    } else {
        let offset = usize::try_from(endian.u32(inline)?).ok()?;
        let end = offset.checked_add(byte_len)?;
        tiff.get(offset..end)
    }
}

fn read_exif_ascii(tiff: &[u8], ty: u16, count: u32, inline: &[u8]) -> Option<String> {
    if ty != 2 {
        return None;
    }
    let endian = Endian::of(tiff)?;
    let len = usize::try_from(count).ok()?;
    let raw = exif_value_slice(tiff, endian, len, inline)?;
    let trimmed = raw.split(|&b| b == 0).next().unwrap_or(raw);
    let text = sanitize_text(&String::from_utf8_lossy(trimmed), 400);
    (!text.is_empty()).then_some(text)
}

fn read_exif_u32(tiff: &[u8], endian: Endian, ty: u16, count: u32, inline: &[u8]) -> Option<u32> {
    let elem_size = match ty {
        3 => 2_usize,
        4 => 4_usize,
        _ => return None,
    };
    let byte_len = usize::try_from(count).ok()?.checked_mul(elem_size)?;
    let slice = exif_value_slice(tiff, endian, byte_len, inline)?;
    match ty {
        3 => endian.u16(slice).map(u32::from),
        4 => endian.u32(slice),
        _ => None,
    }
}

fn read_exif_rational(
    tiff: &[u8],
    endian: Endian,
    ty: u16,
    count: u32,
    inline: &[u8],
) -> Option<(u32, u32)> {
    if count == 0 || (ty != 5 && ty != 10) {
        return None;
    }
    let slice = exif_value_slice(tiff, endian, 8, inline)?;
    if ty == 10 {
        let num = match endian {
            Endian::Little => i32::from_le_bytes(slice[0..4].try_into().ok()?),
            Endian::Big => i32::from_be_bytes(slice[0..4].try_into().ok()?),
        };
        let den = match endian {
            Endian::Little => i32::from_le_bytes(slice[4..8].try_into().ok()?),
            Endian::Big => i32::from_be_bytes(slice[4..8].try_into().ok()?),
        };
        if num <= 0 || den <= 0 {
            return None;
        }
        return Some((num.cast_unsigned(), den.cast_unsigned()));
    }
    let num = endian.u32(&slice[0..4])?;
    let den = endian.u32(&slice[4..8])?;
    (den > 0).then_some((num, den))
}

fn read_exif_user_comment(tiff: &[u8], ty: u16, count: u32, inline: &[u8]) -> Option<String> {
    if ty != 7 && ty != 2 {
        return None;
    }
    let endian = match tiff.get(..2)? {
        [0x49, 0x49] => Endian::Little,
        [0x4D, 0x4D] => Endian::Big,
        _ => return None,
    };
    let len = usize::try_from(count).ok()?;
    let raw = exif_value_slice(tiff, endian, len, inline)?;
    let text = if let Some(rest) = raw.strip_prefix(b"ASCII\0\0\0") {
        decode_text_lossy(rest.trim_ascii_end())
    } else if let Some(rest) = raw.strip_prefix(b"UNICODE\0") {
        decode_utf16_comment(rest, endian)
    } else if let Some(rest) = raw.strip_prefix(b"\0\0\0\0\0\0\0\0") {
        decode_text_lossy(rest)
    } else {
        decode_text_lossy(raw)
    };
    let cleaned = sanitize_text(text.trim_matches('\0'), MAX_PROMPT_CHARS);
    (!cleaned.is_empty()).then_some(cleaned)
}

fn decode_utf16_comment(bytes: &[u8], default_endian: Endian) -> String {
    let (endian, payload) = if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        (Endian::Big, rest)
    } else if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        (Endian::Little, rest)
    } else {
        let even_zeros = bytes
            .iter()
            .step_by(2)
            .take(16)
            .filter(|&&b| b == 0)
            .count();
        let odd_zeros = bytes
            .iter()
            .skip(1)
            .step_by(2)
            .take(16)
            .filter(|&&b| b == 0)
            .count();
        match even_zeros.cmp(&odd_zeros) {
            std::cmp::Ordering::Greater => (Endian::Big, bytes),
            std::cmp::Ordering::Less => (Endian::Little, bytes),
            std::cmp::Ordering::Equal => (default_endian, bytes),
        }
    };
    let units: Vec<u16> = payload
        .as_chunks::<2>()
        .0
        .iter()
        .filter_map(|c| endian.u16(c))
        .take_while(|&u| u != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

fn combine_camera(make: Option<&str>, model: Option<&str>) -> Option<String> {
    match (make.map(str::trim), model.map(str::trim)) {
        (Some(mk), Some(md)) if !mk.is_empty() && !md.is_empty() => {
            let maker = mk.split_whitespace().next().unwrap_or(mk);
            if md
                .to_ascii_lowercase()
                .starts_with(&maker.to_ascii_lowercase())
            {
                Some(md.to_owned())
            } else {
                Some(format!("{mk} {md}"))
            }
        }
        (_, Some(md)) if !md.is_empty() => Some(md.to_owned()),
        (Some(mk), _) if !mk.is_empty() => Some(mk.to_owned()),
        _ => None,
    }
}

fn normalize_exif_date(raw: String) -> String {
    let bytes = raw.as_bytes();
    if bytes.len() >= 10 && bytes[4] == b':' && bytes[7] == b':' {
        let mut s = raw;
        s.replace_range(4..5, "-");
        s.replace_range(7..8, "-");
        s
    } else {
        raw
    }
}

fn format_exposure((num, den): (u32, u32)) -> Option<String> {
    if num == 0 || den == 0 {
        return None;
    }
    let secs = f64::from(num) / f64::from(den);
    if num < den {
        let denom = secs.recip().round();
        let is_right = (secs.recip() - denom).abs() < 0.05;
        if denom >= 2.0 && (is_right || secs < 0.3) {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "shutter denominator is positive and bounded by u32::MAX"
            )]
            return Some(format!("1/{} s", denom as u64));
        }
    }
    if (secs - secs.round()).abs() < 0.05 {
        Some(format!("{:.0} s", secs.round()))
    } else {
        Some(format!("{secs:.1} s"))
    }
}

fn format_aperture((num, den): (u32, u32)) -> Option<String> {
    if num == 0 || den == 0 {
        return None;
    }
    let f = f64::from(num) / f64::from(den);
    if (f - f.round()).abs() < 0.05 {
        Some(format!("f/{:.0}", f.round()))
    } else {
        Some(format!("f/{f:.1}"))
    }
}

fn format_focal_length((num, den): (u32, u32)) -> Option<String> {
    if num == 0 || den == 0 {
        return None;
    }
    let mm = f64::from(num) / f64::from(den);
    if (mm - mm.round()).abs() < 0.05 {
        Some(format!("{:.0} mm", mm.round()))
    } else {
        Some(format!("{mm:.1} mm"))
    }
}

fn sanitize_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_chars));
    let mut count = 0usize;
    for ch in raw.chars() {
        if ch == '\0' || (ch.is_control() && ch != '\n' && ch != '\t') {
            continue;
        }
        out.push(ch);
        count += 1;
        if count >= max_chars {
            break;
        }
    }
    out.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stage::raw::fixtures as raw_file;

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFF_u32;
        for &b in bytes {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    fn png_chunk(kind: [u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + data.len());
        out.extend_from_slice(&u32::try_from(data.len()).expect("len").to_be_bytes());
        out.extend_from_slice(&kind);
        out.extend_from_slice(data);
        let mut crc_input = Vec::with_capacity(4 + data.len());
        crc_input.extend_from_slice(&kind);
        crc_input.extend_from_slice(data);
        out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
        out
    }

    fn png_with_text_chunk(keyword: &str, value: &str, use_itxt: bool) -> Vec<u8> {
        let mut base = Vec::new();
        let img = image::RgbImage::from_pixel(16, 12, image::Rgb([40, 80, 120]));
        img.write_to(&mut Cursor::new(&mut base), ImageFormat::Png)
            .expect("encode png");
        let iend_pos = base.len() - 12;
        let mut payload = Vec::new();
        payload.extend_from_slice(keyword.as_bytes());
        payload.push(0);
        if use_itxt {
            payload.extend_from_slice(&[0, 0, 0, 0]);
        }
        payload.extend_from_slice(value.as_bytes());
        let chunk = png_chunk(if use_itxt { *b"iTXt" } else { *b"tEXt" }, &payload);
        let mut out = Vec::with_capacity(base.len() + chunk.len());
        out.extend_from_slice(&base[..iend_pos]);
        out.extend_from_slice(&chunk);
        out.extend_from_slice(&base[iend_pos..]);
        out
    }

    fn build_tiff_exif(little: bool) -> Vec<u8> {
        let w16 = |buf: &mut Vec<u8>, v: u16| {
            buf.extend_from_slice(&if little {
                v.to_le_bytes()
            } else {
                v.to_be_bytes()
            });
        };
        let w32 = |buf: &mut Vec<u8>, v: u32| {
            buf.extend_from_slice(&if little {
                v.to_le_bytes()
            } else {
                v.to_be_bytes()
            });
        };

        let make = b"Sony\0";
        let model = b"Sony A7 IV\0";
        let lens = b"FE 50mm F1.4 GM\0";
        let dt = b"2026:12:24 18:30:00\0";
        let comment = b"ASCII\0\0\0cinematic neon street\nNegative prompt: blurry\nSteps: 28, Sampler: Euler a, CFG scale: 7, Seed: 424242, Model: flux1-dev";

        let mut buf = Vec::new();
        if little {
            buf.extend_from_slice(&[0x49, 0x49, 42, 0]);
        } else {
            buf.extend_from_slice(&[0x4D, 0x4D, 0, 42]);
        }
        w32(&mut buf, 8);

        let ifd0_entries = 3u16;
        w16(&mut buf, ifd0_entries);
        let ifd0_end = 8 + 2 + usize::from(ifd0_entries) * 12 + 4;
        let exif_ifd_off = ifd0_end;
        let exif_entries = 6u16;
        let data_start = exif_ifd_off + 2 + usize::from(exif_entries) * 12 + 4;

        let make_off = u32::try_from(data_start).expect("offset");
        let model_off = make_off + u32::try_from(make.len()).expect("len");
        let lens_off = model_off + u32::try_from(model.len()).expect("len");
        let dt_off = lens_off + u32::try_from(lens.len()).expect("len");
        let exp_off = dt_off + u32::try_from(dt.len()).expect("len");
        let fnum_off = exp_off + 8;
        let focal_off = fnum_off + 8;
        let comment_off = focal_off + 8;

        w16(&mut buf, 0x010F);
        w16(&mut buf, 2);
        w32(&mut buf, u32::try_from(make.len()).expect("len"));
        w32(&mut buf, make_off);

        w16(&mut buf, 0x0110);
        w16(&mut buf, 2);
        w32(&mut buf, u32::try_from(model.len()).expect("len"));
        w32(&mut buf, model_off);

        w16(&mut buf, 0x8769);
        w16(&mut buf, 4);
        w32(&mut buf, 1);
        w32(&mut buf, u32::try_from(exif_ifd_off).expect("off"));
        w32(&mut buf, 0);

        w16(&mut buf, exif_entries);
        w16(&mut buf, 0x829A);
        w16(&mut buf, 5);
        w32(&mut buf, 1);
        w32(&mut buf, exp_off);

        w16(&mut buf, 0x829D);
        w16(&mut buf, 5);
        w32(&mut buf, 1);
        w32(&mut buf, fnum_off);

        w16(&mut buf, 0x8827);
        w16(&mut buf, 3);
        w32(&mut buf, 1);
        w16(&mut buf, 400);
        w16(&mut buf, 0);

        w16(&mut buf, 0x9003);
        w16(&mut buf, 2);
        w32(&mut buf, u32::try_from(dt.len()).expect("len"));
        w32(&mut buf, dt_off);

        w16(&mut buf, 0x920A);
        w16(&mut buf, 5);
        w32(&mut buf, 1);
        w32(&mut buf, focal_off);

        w16(&mut buf, 0x9286);
        w16(&mut buf, 7);
        w32(&mut buf, u32::try_from(comment.len()).expect("len"));
        w32(&mut buf, comment_off);
        w32(&mut buf, 0);

        buf.extend_from_slice(make);
        buf.extend_from_slice(model);
        buf.extend_from_slice(lens);
        buf.extend_from_slice(dt);
        w32(&mut buf, 1);
        w32(&mut buf, 250);
        w32(&mut buf, 28);
        w32(&mut buf, 10);
        w32(&mut buf, 50);
        w32(&mut buf, 1);
        buf.extend_from_slice(comment);
        buf
    }

    #[test]
    fn parses_png_a1111_parameters_and_extracts_searchable_prompt() {
        let params = "bioluminescent crystal cathedral, volumetric light\nNegative prompt: lowres, blurry\nSteps: 30, Sampler: DPM++ 2M, Schedule type: Karras, CFG scale: 6.5, Seed: 987654321, Size: 1024x1024, Model: juggernautXL_v9";
        let bytes = png_with_text_chunk("parameters", params, false);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("render.png");
        std::fs::write(&path, &bytes).unwrap();

        let meta = inspect_file(&path, &AtomicBool::new(false)).unwrap();
        assert_eq!(meta.kind_label, "Image");
        let MediaDetail::Image(img) = meta.detail else {
            panic!("expected image detail");
        };
        assert_eq!(img.width, Some(16));
        assert_eq!(img.height, Some(12));
        assert_eq!(img.format.as_deref(), Some("PNG"));
        let gen_meta = img.generation.expect("generation meta");
        assert_eq!(gen_meta.source, "Automatic1111");
        assert_eq!(
            gen_meta.prompt,
            "bioluminescent crystal cathedral, volumetric light"
        );
        assert_eq!(gen_meta.negative_prompt.as_deref(), Some("lowres, blurry"));
        assert!(
            gen_meta
                .params
                .iter()
                .any(|(k, v)| k == "Model" && v == "juggernautXL_v9")
        );
        assert!(
            gen_meta
                .params
                .iter()
                .any(|(k, v)| k == "CFG" && v == "6.5")
        );

        let searchable = extract_searchable_prompt_text(&path).expect("searchable");
        assert!(searchable.contains("bioluminescent crystal cathedral"));
        assert!(searchable.contains("juggernautXL_v9"));
        assert_eq!(extract_searchable_prompt_bytes(&bytes), Some(searchable));
    }

    #[test]
    fn parses_png_itxt_comfyui_workflow_graph() {
        let graph = r#"{
            "3": {"class_type": "KSampler", "inputs": {"seed": 777123, "steps": 24, "cfg": 7.5, "sampler_name": "euler", "scheduler": "normal", "positive": ["6", 0], "negative": ["7", 0]}},
            "4": {"class_type": "CheckpointLoaderSimple", "inputs": {"ckpt_name": "flux1-dev.safetensors"}},
            "6": {"class_type": "CLIPTextEncode", "inputs": {"text": "obsidian samurai standing in mist"}},
            "7": {"class_type": "CLIPTextEncode", "inputs": {"text": "watermark, deformed"}}
        }"#;
        let bytes = png_with_text_chunk("prompt", graph, true);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("comfy.png");
        std::fs::write(&path, &bytes).unwrap();

        let meta = inspect_file(&path, &AtomicBool::new(false)).unwrap();
        let MediaDetail::Image(img) = meta.detail else {
            panic!("expected image");
        };
        let gen_meta = img.generation.expect("comfy generation");
        assert_eq!(gen_meta.source, "ComfyUI");
        assert_eq!(gen_meta.prompt, "obsidian samurai standing in mist");
        assert_eq!(
            gen_meta.negative_prompt.as_deref(),
            Some("watermark, deformed")
        );
        assert!(
            gen_meta
                .params
                .iter()
                .any(|(k, v)| k == "Model" && v == "flux1-dev.safetensors")
        );
        assert!(
            gen_meta
                .params
                .iter()
                .any(|(k, v)| k == "Steps" && v == "24")
        );
    }

    #[test]
    fn parses_little_and_big_endian_exif_including_user_comment() {
        for little in [true, false] {
            let raw = build_tiff_exif(little);
            let exif = parse_exif(&raw).expect("valid exif");
            assert_eq!(exif.camera.as_deref(), Some("Sony A7 IV"));
            assert_eq!(exif.taken_at.as_deref(), Some("2026-12-24 18:30:00"));
            assert_eq!(exif.exposure.as_deref(), Some("1/250 s"));
            assert_eq!(exif.aperture.as_deref(), Some("f/2.8"));
            assert_eq!(exif.iso, Some(400));
            assert_eq!(exif.focal_length.as_deref(), Some("50 mm"));
            assert_eq!(
                exif.exposure_summary().as_deref(),
                Some("50 mm · f/2.8 · 1/250 s · ISO 400")
            );
            let comment = exif.user_comment.as_deref().expect("user comment");
            let gen_meta = parse_a1111_parameters(comment).expect("parsed prompt from EXIF");
            assert_eq!(gen_meta.prompt, "cinematic neon street");
        }
    }

    #[test]
    fn a_heif_photo_tells_its_size_format_and_camera() {
        let dir = tempfile::tempdir().unwrap();
        let inspect = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            let meta = inspect_file(&path, &AtomicBool::new(false)).unwrap();
            let MediaDetail::Image(image) = meta.detail else {
                panic!("expected image");
            };
            image
        };
        let photo = inspect("photo.heic", heif::fixtures::TURNED_HEIC);
        assert_eq!((photo.width, photo.height), (Some(48), Some(64)));
        assert_eq!(photo.format.as_deref(), Some("HEIC"));
        assert_eq!(photo.color.as_deref(), Some("8-bit RGB"));
        let camera = photo.exif.and_then(|exif| exif.camera);
        assert_eq!(camera.as_deref(), Some("Brainstrike Fixture 1"));

        let picture = inspect("picture.avif", heif::fixtures::CLEAR_AVIF);
        assert_eq!(picture.format.as_deref(), Some("AVIF"));
        assert_eq!(picture.color.as_deref(), Some("8-bit RGBA"));

        let cut_short = inspect("cut.heic", &heif::fixtures::TURNED_HEIC[..200]);
        assert_eq!(cut_short.format.as_deref(), Some("HEIF"));
        assert_eq!(cut_short.width, None);
    }

    #[test]
    fn a_camera_raw_file_tells_its_camera_and_its_previews_size() {
        let dir = tempfile::tempdir().unwrap();
        let (large, small) = (
            raw_file::red_then_blue(160, 80),
            raw_file::red_then_blue(32, 16),
        );
        for (name, file, camera, iso) in [
            ("a.NEF", raw_file::nikon(&large, &small), "NIKON D850", 640),
            (
                "b.cr3",
                raw_file::canon(&large, &small),
                "Canon EOS R6",
                800,
            ),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, file).unwrap();
            let grown = std::fs::File::options().write(true).open(&path).unwrap();
            grown.set_len(IMAGE_LIMIT + 1).unwrap();
            let meta = inspect_file(&path, &AtomicBool::new(false)).unwrap();
            let MediaDetail::Image(image) = meta.detail else {
                panic!("expected image");
            };
            assert_eq!((image.width, image.height), (Some(80), Some(160)));
            assert_eq!(image.format, Some(format!("{} preview", meta.extension)));
            let exif = image.exif.unwrap();
            assert_eq!(exif.camera.as_deref(), Some(camera));
            assert_eq!(exif.iso, Some(iso));
            assert!(
                extract_searchable_prompt_text(&path)
                    .unwrap()
                    .contains(camera)
            );
        }
    }

    #[test]
    fn a_camera_names_its_maker_once() {
        for (make, model, camera) in [
            ("NIKON CORPORATION", "NIKON D850", "NIKON D850"),
            ("Leica Camera AG", "LEICA M10", "LEICA M10"),
            ("Canon", "Canon EOS R6", "Canon EOS R6"),
            ("SONY", "ILCE-7M3", "SONY ILCE-7M3"),
            ("LG Electronics", "LG-H870", "LG-H870"),
            ("", "ILCE-7M3", "ILCE-7M3"),
        ] {
            assert_eq!(combine_camera(Some(make), Some(model)).unwrap(), camera);
        }
    }

    #[test]
    fn an_exposure_is_a_fraction_only_where_one_is_right() {
        for (time, label) in [
            ((1, 250), "1/250 s"),
            ((10, 2_994), "1/299 s"),
            ((10, 30), "1/3 s"),
            ((4, 10), "0.4 s"),
            ((1, 2), "1/2 s"),
            ((6, 10), "0.6 s"),
            ((2, 1), "2 s"),
        ] {
            assert_eq!(format_exposure(time).as_deref(), Some(label), "{time:?}");
        }
    }

    #[test]
    fn a_heif_photo_is_found_by_its_camera() {
        let text = extract_searchable_prompt_bytes(heif::fixtures::TURNED_HEIC).unwrap();
        assert!(text.contains("Brainstrike Fixture 1"), "{text}");
    }

    #[test]
    fn corrupt_and_truncated_exif_or_png_never_panics() {
        assert!(parse_exif(b"").is_none());
        assert!(parse_exif(b"II*\0\xFF\xFF\xFF\xFF").is_none());
        assert!(parse_exif(b"MM\0*\0\0\0\x08\xFF\xFF").is_none());
        assert!(parse_comfyui_prompt("{not valid json").is_none());
        assert!(
            extract_searchable_prompt_bytes(b"\x89PNG\r\n\x1a\n\xFF\xFF\xFF\xFFtEXt").is_none()
        );
    }

    #[test]
    fn exif_out_of_line_u32_and_signed_rational_and_bounded_jpeg_scan() {
        let mut tiff = b"II\x2A\x00\x08\x00\x00\x00".to_vec();
        tiff.extend_from_slice(&0_u16.to_le_bytes());
        let data_offset = u32::try_from(tiff.len()).unwrap();
        tiff.extend_from_slice(
            &[
                800_u16.to_le_bytes(),
                1600_u16.to_le_bytes(),
                3200_u16.to_le_bytes(),
            ]
            .concat(),
        );
        let inline = data_offset.to_le_bytes();
        assert_eq!(
            read_exif_u32(&tiff, Endian::Little, 3, 3, &inline),
            Some(800)
        );

        let neg_offset = u32::try_from(tiff.len()).unwrap();
        tiff.extend_from_slice(&(-10_i32).to_le_bytes());
        tiff.extend_from_slice(&2_i32.to_le_bytes());
        assert_eq!(
            read_exif_rational(&tiff, Endian::Little, 10, 1, &neg_offset.to_le_bytes()),
            None
        );

        let mut garbage_jpeg = vec![0xFF, 0xD8];
        garbage_jpeg.resize(MAX_JPEG_SCAN_BYTES + 1024, 0x00);
        assert!(scan_jpeg_exif(&mut Cursor::new(&garbage_jpeg)).is_none());
    }
}
