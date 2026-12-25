//! What the stage shows for a file, which extensions are images or known
//! binary formats, and how the Size column writes a byte count. Pure
//! functions: the caller reads the file.

use crate::tree::extension_of;

/// How the stage shows a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Viewer {
    /// Decoded and drawn as a picture.
    Image,
    /// Decoded and played in the waveform audio player.
    Audio,
    /// Decoded and played in the video preview player.
    Video,
    /// Rendered as Markdown.
    Markdown,
    /// Shown as text in the read-only editor.
    Code,
    Pdf,
    /// Not shown: only the file's name and size.
    Unsupported,
}

/// Extensions shown as images and passed by the Images kind. Lowercase,
/// without the dot.
const IMAGE_EXTENSIONS: [&str; 25] = [
    "png", "jpg", "jpeg", "jpe", "jfif", "webp", "gif", "bmp", "tif", "tiff", "ico", "svg", "heic",
    "heif", "hif", "avif", "arw", "cr2", "cr3", "dng", "nef", "orf", "pef", "raf", "rw2",
];

/// Extensions decoded as audio and passed by the Audio kind. Lowercase,
/// without the dot.
const AUDIO_EXTENSIONS: [&str; 9] = [
    "wav", "aif", "aiff", "flac", "mp3", "ogg", "m4a", "opus", "aac",
];

/// Extensions decoded as video and passed by the Video kind. Lowercase,
/// without the dot.
const VIDEO_EXTENSIONS: [&str; 5] = ["mp4", "mov", "mkv", "webm", "m4v"];

/// Extensions of formats that are not text and not shown as images, audio, or
/// video, in alphabetical order: images the stage does not decode, legacy video
/// containers, office documents, archives and disk images, executables and
/// object code, fonts, databases and opaque data. The Text kind leaves them
/// out, and the stage never shows them as text. Lowercase, without the dot.
/// Brainstrike's list, without its search-index and lock-file entries
/// (`Cargo.lock` is text). Extensions that are often text, such as `obj`
/// (Wavefront meshes) and `dat`, are left to the NUL test in [`viewer_for`].
const BINARY_EXTENSIONS: &[&str] = &[
    "7z",
    "a",
    "appimage",
    "avi",
    "bin",
    "br",
    "bz2",
    "car",
    "class",
    "db",
    "deb",
    "dll",
    "dmg",
    "doc",
    "docx",
    "dylib",
    "eot",
    "exe",
    "flv",
    "gguf",
    "gz",
    "icns",
    "iso",
    "jar",
    "lz4",
    "lzma",
    "msi",
    "nib",
    "o",
    "odp",
    "ods",
    "odt",
    "onnx",
    "otf",
    "parquet",
    "pdf",
    "pkg",
    "ppt",
    "pptx",
    "psd",
    "pyc",
    "rar",
    "raw",
    "rpm",
    "safetensors",
    "scpt",
    "so",
    "sqlite",
    "sqlite3",
    "storedata",
    "streamdeckprofile",
    "tar",
    "tgz",
    "ttf",
    "war",
    "wasm",
    "wma",
    "wmv",
    "woff",
    "woff2",
    "xcf",
    "xcuserstate",
    "xls",
    "xlsx",
    "xz",
    "zip",
    "zst",
];

/// How many bytes of a file's start [`viewer_for`] expects.
pub const HEAD_LEN: usize = 8 * 1024;

/// Whether `ext`, without the dot and in any case, is an image the stage
/// decodes.
#[must_use]
pub fn is_image_extension(ext: &str) -> bool {
    IMAGE_EXTENSIONS.iter().any(|e| e.eq_ignore_ascii_case(ext))
}

/// Whether `ext`, without the dot and in any case, is an audio format the
/// stage decodes and plays.
#[must_use]
pub fn is_audio_extension(ext: &str) -> bool {
    AUDIO_EXTENSIONS.iter().any(|e| e.eq_ignore_ascii_case(ext))
}

/// Whether `ext`, without the dot and in any case, is a video format the
/// stage decodes and previews.
#[must_use]
pub fn is_video_extension(ext: &str) -> bool {
    VIDEO_EXTENSIONS.iter().any(|e| e.eq_ignore_ascii_case(ext))
}

/// Whether `ext`, without the dot and in any case, is a known binary format.
#[must_use]
pub fn is_binary_extension(ext: &str) -> bool {
    BINARY_EXTENSIONS
        .iter()
        .any(|e| e.eq_ignore_ascii_case(ext))
}

const CAMERA_RAW_EXTENSIONS: [&str; 10] = [
    "arw", "cr2", "cr3", "dng", "nef", "orf", "pef", "raf", "raw", "rw2",
];

#[must_use]
pub fn is_camera_raw_extension(ext: &str) -> bool {
    CAMERA_RAW_EXTENSIONS
        .iter()
        .any(|e| e.eq_ignore_ascii_case(ext))
}

/// How the stage shows the file called `name` whose first bytes are `head`
/// (up to [`HEAD_LEN`]; fewer for a shorter file). A camera RAW extension is
/// an image if `head` is a RAW file's. Otherwise media signatures come first,
/// then a media extension selects a decoder. A NUL byte in `head` or a known
/// binary extension then means [`Viewer::Unsupported`], `md` and `markdown`
/// are [`Viewer::Markdown`], and any other text is [`Viewer::Code`].
/// Extensions match in any case. The stage's own limits, such as the largest
/// text file it opens, are applied by the stage.
///
/// Learning exercise: Sean may rewrite this body; the tests below define it.
#[must_use]
pub fn viewer_for(name: &str, head: &[u8]) -> Viewer {
    let ext = extension_of(name);
    if is_camera_raw_extension(ext) {
        let raw = camera_raw_signature(head) || (head.is_empty() && is_image_extension(ext));
        return if raw {
            Viewer::Image
        } else {
            Viewer::Unsupported
        };
    }
    if raster_signature(head) {
        return Viewer::Image;
    }
    if audio_signature(head) {
        return Viewer::Audio;
    }
    // Some M4A files share a generic ISO base media brand with MP4 video.
    if video_signature(head)
        && !(ext.eq_ignore_ascii_case("m4a") && head.get(4..8) == Some(b"ftyp"))
    {
        return Viewer::Video;
    }
    if head.starts_with(b"%PDF-") || ext.eq_ignore_ascii_case("pdf") {
        Viewer::Pdf
    } else if is_image_extension(ext) {
        Viewer::Image
    } else if is_audio_extension(ext) {
        Viewer::Audio
    } else if is_video_extension(ext) {
        Viewer::Video
    } else if head.contains(&0) || is_binary_extension(ext) {
        Viewer::Unsupported
    } else if ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown") {
        Viewer::Markdown
    } else {
        Viewer::Code
    }
}

fn video_signature(head: &[u8]) -> bool {
    // Matroska / WebM EBML header.
    if head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return true;
    }
    // ISO Base Media File Format (`ftyp` box with common video major brands).
    if head.get(4..8) == Some(b"ftyp")
        && let Some(brand) = head.get(8..12)
    {
        return matches!(
            brand,
            b"isom" | b"iso2" | b"mp41" | b"mp42" | b"avc1" | b"qt  " | b"M4V "
        );
    }
    false
}

fn audio_signature(head: &[u8]) -> bool {
    (head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WAVE"))
        || (head.starts_with(b"FORM") && matches!(head.get(8..12), Some(b"AIFF" | b"AIFC")))
        || head.starts_with(b"fLaC")
        || head.starts_with(b"OggS")
}

fn is_ico_signature(head: &[u8]) -> bool {
    head.len() >= 22
        && head.starts_with(&[0, 0, 1, 0])
        && u16::from_le_bytes([head[4], head[5]]) > 0
        && head[9] == 0
        && head.get(4..8) != Some(b"ftyp")
}

fn raster_signature(head: &[u8]) -> bool {
    head.starts_with(b"\xff\xd8\xff")
        || head.starts_with(b"\x89PNG\r\n\x1a\n")
        || head.starts_with(b"GIF87a")
        || head.starts_with(b"GIF89a")
        || (head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP"))
        || head.starts_with(b"II*\0")
        || head.starts_with(b"MM\0*")
        || is_ico_signature(head)
        || (head.starts_with(b"BM") && head.get(6..10) == Some(&[0; 4]))
        || heif_signature(head)
}

fn camera_raw_signature(head: &[u8]) -> bool {
    let tiff = [b"II*\0", b"MM\0*", b"IIRO", b"IIRS", b"MMOR", b"IIU\0"];
    tiff.iter().any(|magic| head.starts_with(*magic))
        || head.starts_with(b"FUJIFILMCCD")
        || head.get(4..12) == Some(b"ftypcrx ")
}

fn heif_signature(head: &[u8]) -> bool {
    head.get(4..8) == Some(b"ftyp")
        && head.get(8..12).is_some_and(|brand| {
            matches!(
                brand,
                b"heic"
                    | b"heix"
                    | b"heim"
                    | b"heis"
                    | b"hevc"
                    | b"hevx"
                    | b"mif1"
                    | b"msf1"
                    | b"avif"
                    | b"avis"
            )
        })
}

/// A byte count as the Size column shows it: whole bytes under 1 KB, then
/// KB, MB, GB or TB (powers of 1,024) with one decimal, rounded half up.
///
/// ```
/// # use explorer::format_size;
/// assert_eq!(format_size(512), "512 B");
/// assert_eq!(format_size(1536), "1.5 KB");
/// assert_eq!(format_size(3 * 1024 * 1024 * 1024), "3.0 GB");
/// assert_eq!(format_size(2 * 1024 * 1024 * 1024 * 1024), "2.0 TB");
/// ```
#[must_use]
pub fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let tenths = |scale: u128| (u128::from(bytes) * 10 + scale / 2) / scale;
    let mut scale: u128 = 1024;
    for unit in ["KB", "MB", "GB"] {
        let t = tenths(scale);
        if t < 10_240 {
            return format!("{}.{} {unit}", t / 10, t % 10);
        }
        scale *= 1024;
    }
    let t = tenths(scale);
    format!("{}.{} TB", t / 10, t % 10)
}

#[cfg(test)]
mod tests {
    use super::{
        AUDIO_EXTENSIONS, BINARY_EXTENSIONS, CAMERA_RAW_EXTENSIONS, IMAGE_EXTENSIONS,
        VIDEO_EXTENSIONS, Viewer, format_size, is_audio_extension, is_binary_extension,
        is_image_extension, is_video_extension, viewer_for,
    };
    use crate::KindFilter;

    const TEXT: &[u8] = b"fn main() {}\n";
    const BINARY: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    #[test]
    fn an_image_extension_is_an_image_even_with_nul_bytes() {
        assert_eq!(viewer_for("photo.png", BINARY), Viewer::Image);
        assert_eq!(viewer_for("Photo.JPEG", BINARY), Viewer::Image);
        assert_eq!(viewer_for("icon.svg", b"<svg/>"), Viewer::Image);
        for ext in IMAGE_EXTENSIONS {
            assert_eq!(viewer_for(&format!("x.{ext}"), b""), Viewer::Image, "{ext}");
        }
    }

    #[test]
    fn recognized_signatures_correct_misleading_extensions() {
        assert_eq!(viewer_for("photo.mp4", BINARY), Viewer::Image);
        assert_eq!(viewer_for("beat.png", b"RIFF\0\0\0\0WAVE"), Viewer::Audio);
        assert_eq!(viewer_for("movie.txt", b"\x1aE\xdf\xa3"), Viewer::Video);
        assert_eq!(viewer_for("song.m4a", b"\0\0\0\x18ftypisom"), Viewer::Audio);
    }

    #[test]
    fn a_heif_brand_is_an_image_whatever_the_name() {
        for brand in ["heic", "heix", "mif1", "msf1", "avif", "avis"] {
            let head = [b"\0\0\0\x18ftyp", brand.as_bytes()].concat();
            assert_eq!(viewer_for("untitled", &head), Viewer::Image, "{brand}");
            assert_eq!(viewer_for("photo.mp4", &head), Viewer::Image, "{brand}");
        }
        assert_eq!(
            viewer_for("untitled", b"\0\0\0\x18ftypcrx "),
            Viewer::Unsupported
        );
    }

    #[test]
    fn a_nul_byte_makes_any_other_file_unsupported() {
        assert_eq!(viewer_for("notes.txt", b"abc\0def"), Viewer::Unsupported);
        assert_eq!(viewer_for("README.md", b"# hi\0"), Viewer::Unsupported);
        assert_eq!(viewer_for("blob", b"unknown\0"), Viewer::Unsupported);
        assert_eq!(viewer_for("untitled", BINARY), Viewer::Image);
        assert_eq!(viewer_for("untitled", b"\xff\xd8\xff\xe0"), Viewer::Image);
    }

    #[test]
    fn an_audio_extension_or_signature_is_audio_even_with_nul_bytes() {
        assert_eq!(viewer_for("kick.wav", b"RIFF\0\0\0\0WAVE"), Viewer::Audio);
        assert_eq!(viewer_for("Pad.FLAC", b"fLaC\0\0"), Viewer::Audio);
        assert_eq!(viewer_for("untitled", b"RIFF\0\0\0\0WAVE"), Viewer::Audio);
        assert_eq!(viewer_for("untitled", b"FORM\0\0\0\0AIFF"), Viewer::Audio);
        assert_eq!(viewer_for("untitled", b"fLaC\0\0\0\0"), Viewer::Audio);
        assert_eq!(viewer_for("untitled", b"OggS\0\0\0\0"), Viewer::Audio);
        for ext in AUDIO_EXTENSIONS {
            assert_eq!(viewer_for(&format!("x.{ext}"), b""), Viewer::Audio, "{ext}");
            assert!(KindFilter::Audio.passes(ext), "{ext}");
            assert!(!KindFilter::Text.passes(ext), "{ext}");
            assert!(!KindFilter::Images.passes(ext), "{ext}");
        }
    }

    #[test]
    fn a_video_extension_or_signature_is_video_even_with_nul_bytes() {
        assert_eq!(viewer_for("clip.mp4", b"\0\0\0\x18ftypisom"), Viewer::Video);
        assert_eq!(viewer_for("Reel.MOV", b"\0\0\0\x14ftypqt  "), Viewer::Video);
        assert_eq!(
            viewer_for("untitled", b"\x1A\x45\xDF\xA3\0\0\0\0"),
            Viewer::Video
        );
        assert_eq!(viewer_for("untitled", b"\0\0\0\x18ftypmp42"), Viewer::Video);
        assert_eq!(
            viewer_for("untitled", b"\0\0\0\x18ftypM4A "),
            Viewer::Unsupported
        );
        for ext in VIDEO_EXTENSIONS {
            assert_eq!(viewer_for(&format!("x.{ext}"), b""), Viewer::Video, "{ext}");
            assert!(KindFilter::Video.passes(ext), "{ext}");
            assert!(!KindFilter::Text.passes(ext), "{ext}");
            assert!(!KindFilter::Images.passes(ext), "{ext}");
            assert!(!KindFilter::Audio.passes(ext), "{ext}");
        }
    }

    #[test]
    fn a_known_binary_extension_is_unsupported_without_a_nul() {
        assert_eq!(viewer_for("paper.pdf", b"%PDF-1.7\0"), Viewer::Pdf);
        assert_eq!(viewer_for("Paper.PDF", b""), Viewer::Pdf);
        assert_eq!(viewer_for("logo.ai", b"%PDF-1.5"), Viewer::Pdf);
        assert_eq!(viewer_for("archive.tar.GZ", TEXT), Viewer::Unsupported);
        assert_eq!(viewer_for("legacy.avi", b""), Viewer::Unsupported);
        for ext in [
            "appimage",
            "deb",
            "gguf",
            "msi",
            "onnx",
            "parquet",
            "pkg",
            "rpm",
            "safetensors",
        ] {
            assert!(is_binary_extension(ext), "{ext}");
            assert!(!KindFilter::Text.passes(ext), "{ext}");
            assert_eq!(viewer_for(&format!("item.{ext}"), b""), Viewer::Unsupported);
        }
        assert!(BINARY_EXTENSIONS.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn obj_and_dat_are_text_unless_their_bytes_say_otherwise() {
        assert!(!is_binary_extension("obj"));
        assert!(!is_binary_extension("DAT"));
        assert!(KindFilter::Text.passes("obj"));
        assert_eq!(viewer_for("model.obj", b"v 0 0 0\n"), Viewer::Code);
        assert_eq!(viewer_for("table.dat", b"1 2 3\n"), Viewer::Code);
        assert_eq!(viewer_for("model.obj", b"\x01\0"), Viewer::Unsupported);
    }

    #[test]
    fn markdown_extensions_are_markdown() {
        assert_eq!(viewer_for("README.md", b"# Title\n"), Viewer::Markdown);
        assert_eq!(viewer_for("notes.MARKDOWN", b""), Viewer::Markdown);
        assert_eq!(viewer_for("page.mdx", b"# x"), Viewer::Code);
    }

    #[test]
    fn other_text_is_code() {
        assert_eq!(viewer_for("main.rs", TEXT), Viewer::Code);
        assert_eq!(viewer_for("Makefile", b"all:\n"), Viewer::Code);
        assert_eq!(viewer_for(".gitignore", b"target/\n"), Viewer::Code);
        assert_eq!(viewer_for("Cargo.lock", b"version = 4\n"), Viewer::Code);
        assert_eq!(viewer_for("empty.txt", b""), Viewer::Code);
        // A dotfile's name is not its extension.
        assert_eq!(viewer_for(".png", TEXT), Viewer::Code);
    }

    #[test]
    fn extension_lists_match_in_any_case_and_do_not_overlap() {
        assert!(is_image_extension("PNG"));
        assert!(is_image_extension("tif"));
        assert!(is_image_extension("HEIC"));
        assert!(is_image_extension("NEF"));
        assert!(!is_image_extension("raw"));
        assert!(!is_image_extension(""));
        assert!(is_audio_extension("WAV"));
        assert!(is_audio_extension("opus"));
        assert!(!is_audio_extension("png"));
        assert!(!is_audio_extension(""));
        assert!(is_video_extension("MP4"));
        assert!(is_video_extension("webm"));
        assert!(!is_video_extension("avi"));
        assert!(!is_video_extension(""));
        assert!(is_binary_extension("Zip"));
        assert!(!is_binary_extension("rs"));
        assert!(!is_binary_extension(""));
        for &ext in BINARY_EXTENSIONS {
            assert!(!is_image_extension(ext), "{ext}");
            assert!(!is_audio_extension(ext), "{ext}");
            assert!(!is_video_extension(ext), "{ext}");
            assert_eq!(ext, ext.to_lowercase(), "{ext}");
        }
        for ext in AUDIO_EXTENSIONS {
            assert!(!is_image_extension(ext), "{ext}");
            assert!(!is_video_extension(ext), "{ext}");
            assert!(!is_binary_extension(ext), "{ext}");
        }
        for ext in VIDEO_EXTENSIONS {
            assert!(!is_image_extension(ext), "{ext}");
            assert!(!is_audio_extension(ext), "{ext}");
            assert!(!is_binary_extension(ext), "{ext}");
        }
    }

    #[test]
    fn sizes_use_bytes_then_one_decimal() {
        for (bytes, text) in [
            (0, "0 B"),
            (1, "1 B"),
            (1023, "1023 B"),
            (1024, "1.0 KB"),
            (1075, "1.0 KB"),
            (1076, "1.1 KB"),
            (1536, "1.5 KB"),
            (10 * 1024 + 512, "10.5 KB"),
            (1024 * 1024 - 1, "1.0 MB"),
            (1024 * 1024, "1.0 MB"),
            (5 * 1024 * 1024 + 300 * 1024, "5.3 MB"),
            (1024 * 1024 * 1024, "1.0 GB"),
            (2048 * 1024 * 1024 * 1024, "2.0 TB"),
            (u64::MAX, "16777216.0 TB"),
        ] {
            assert_eq!(format_size(bytes), text, "{bytes}");
        }
    }

    #[test]
    fn a_camera_raw_file_is_an_image_by_its_name_and_signature() {
        let signatures: [&[u8]; 8] = [
            b"II*\0\x08\0\0\0",
            b"MM\0*\0\0\0\x08",
            b"IIRO\x08\0\0\0",
            b"IIRS\x08\0\0\0",
            b"MMOR\0\0\0\x08",
            b"IIU\0\x18\0\0\0",
            b"FUJIFILMCCD-RAW 0201",
            b"\0\0\0\x18ftypcrx ",
        ];
        for ext in CAMERA_RAW_EXTENSIONS {
            let name = format!("shot.{ext}");
            for head in signatures {
                assert_eq!(viewer_for(&name, head), Viewer::Image, "{ext}");
            }
            assert_eq!(viewer_for(&name, b"RIFF\0\0\0\0WAVE"), Viewer::Unsupported);
            assert_eq!(viewer_for(&name, b"plain text"), Viewer::Unsupported);
        }
        assert_eq!(viewer_for("scan.tif", b"II*\0\x08\0\0\0"), Viewer::Image);
        assert_eq!(viewer_for("scan", b"IIRO\x08\0\0\0"), Viewer::Unsupported);
    }

    #[test]
    fn ico_signature_rejects_256_byte_ftyp_mp4_and_short_headers() {
        let mut mp4_256 = vec![0_u8; 32];
        mp4_256[..12].copy_from_slice(b"\x00\x00\x01\x00ftypmp42");
        assert_eq!(viewer_for("clip.bin", &mp4_256), Viewer::Video);
        assert_eq!(
            viewer_for("short.bin", b"\x00\x00\x01\x00\x01\x00"),
            Viewer::Unsupported
        );
        let mut bad_zero_count = [0_u8; 22];
        bad_zero_count[..4].copy_from_slice(&[0, 0, 1, 0]);
        assert_eq!(viewer_for("zero.bin", &bad_zero_count), Viewer::Unsupported);
        let mut valid_ico = [0_u8; 22];
        valid_ico[..6].copy_from_slice(&[0, 0, 1, 0, 1, 0]);
        assert_eq!(viewer_for("icon.bin", &valid_ico), Viewer::Image);
    }
}
