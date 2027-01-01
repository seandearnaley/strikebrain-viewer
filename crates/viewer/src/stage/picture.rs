use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context as _, ensure};
use gpui_kit::{DevicePixels, ImageCacheError, RenderImage, Size, SvgRenderer, size};
use image::codecs::gif::GifDecoder;
use image::codecs::webp::WebPDecoder;
use image::error::{DecodingError, ImageFormatHint, LimitError, LimitErrorKind};
use image::metadata::Orientation;
use image::{
    AnimationDecoder, DynamicImage, Frame, ImageDecoder, ImageError, ImageFormat, ImageReader,
    ImageResult, Limits, Rgba, RgbaImage,
};
use roxmltree::{Document, ParsingOptions};

use super::color::SrgbConverter;
use super::gallery::disk_cache::{fit_dimensions, resize_bgra};
use super::{heif, load::read_whole_picture};

const GIB: u64 = 1024 * 1024 * 1024;

pub(crate) const STAGE_PIXEL_BYTES: u64 = GIB;

pub(crate) const THUMBNAIL_PIXEL_BYTES: u64 = GIB / 2;

const EMBEDDED_SVG_DEPTH: usize = 2;

const SVG_NODES: u32 = 2_000_000;

const PIXELS_GPUI_DRAWS_TO_ONE_OF_AN_SVG: i32 = 2;

const LARGEST_SVG_GPUI_DRAWS: i32 = 8191;

const LARGEST_TEXTURE_GPUI_DRAWS: u32 = 16_384;

#[derive(Clone, Debug)]
pub(crate) struct Picture {
    pub(crate) image: Arc<RenderImage>,
    pub(crate) vector: bool,
    size: Size<DevicePixels>,
}

pub(crate) type Decoded = Result<Picture, ImageCacheError>;

impl Picture {
    fn from_frames(frames: Vec<Frame>) -> anyhow::Result<Self> {
        let first = frames.first().context("The picture has no frames")?;
        let (width, height) = first.buffer().dimensions();
        let drawn: Option<Vec<Frame>> = frames.into_iter().map(within_a_texture).collect();
        let drawn = drawn.context("The picture could not be made smaller")?;
        Ok(Self {
            image: Arc::new(RenderImage::new(drawn)),
            vector: false,
            size: size(width.into(), height.into()),
        })
    }

    fn from_svg(image: Arc<RenderImage>) -> Self {
        let in_the_file =
            |side: DevicePixels| DevicePixels((side.0 / PIXELS_GPUI_DRAWS_TO_ONE_OF_AN_SVG).max(1));
        Self {
            size: image.size(0).map(in_the_file),
            image,
            vector: true,
        }
    }

    pub(crate) const fn size(&self) -> Size<DevicePixels> {
        self.size
    }

    pub(crate) fn is_drawn_at_its_own_scale(&self) -> bool {
        let drawn = self.image.size(0);
        !self.vector || drawn.width.0.max(drawn.height.0) < LARGEST_SVG_GPUI_DRAWS
    }

    pub(crate) fn bytes(&self) -> usize {
        (0..self.image.frame_count())
            .filter_map(|frame| self.image.as_bytes(frame))
            .map(<[u8]>::len)
            .sum()
    }
}

pub(crate) fn read(path: &Path, svg: &SvgRenderer) -> Decoded {
    let (_, bytes) = read_whole_picture(path)?;
    decode(&bytes, svg)
}

pub(crate) fn decode(bytes: &[u8], svg: &SvgRenderer) -> Decoded {
    if heif::is_heif(bytes) {
        let still = Frame::new(bgra(heif::decode(bytes, STAGE_PIXEL_BYTES)?));
        return Ok(Picture::from_frames(vec![still])?);
    }
    let Ok(format) = image::guess_format(bytes) else {
        check_svg(bytes)?;
        return Ok(Picture::from_svg(svg.render_single_frame(bytes, 1.)?));
    };
    let frames = if let Some(frames) = animated(bytes, format, STAGE_PIXEL_BYTES)? {
        frames
    } else {
        let image = decode_stage_still(bytes, format, STAGE_PIXEL_BYTES)?;
        vec![Frame::new(dynamic_to_bgra(image))]
    };
    Ok(Picture::from_frames(frames)?)
}

fn within_a_texture(frame: Frame) -> Option<Frame> {
    let (width, height) = frame.buffer().dimensions();
    if width.max(height) <= LARGEST_TEXTURE_GPUI_DRAWS {
        return Some(frame);
    }
    let largest = (LARGEST_TEXTURE_GPUI_DRAWS, LARGEST_TEXTURE_GPUI_DRAWS);
    let (drawn_width, drawn_height) = fit_dimensions(width, height, largest);
    let delay = frame.delay();
    let pixels = frame.into_buffer().into_raw();
    let pixels = resize_bgra(width, height, pixels, drawn_width, drawn_height)?;
    let drawn = RgbaImage::from_raw(drawn_width, drawn_height, pixels)?;
    Some(Frame::from_parts(drawn, 0, 0, delay))
}

fn decoder(bytes: &[u8], format: ImageFormat) -> ImageResult<impl ImageDecoder> {
    ImageReader::with_format(Cursor::new(bytes), format).into_decoder()
}

pub(crate) fn decode_whole(bytes: &[u8], limit: u64) -> anyhow::Result<DynamicImage> {
    if heif::is_heif(bytes) {
        return Ok(heif::decode(bytes, limit)?.into());
    }
    Ok(decode_upright(bytes, image::guess_format(bytes)?, limit)?)
}

fn decode_stage_still(bytes: &[u8], format: ImageFormat, limit: u64) -> ImageResult<DynamicImage> {
    let mut decoder = decoder(bytes, format)?;
    ensure_within(&decoder, limit)?;
    let orientation = decoder.orientation()?;
    let icc = decoder.icc_profile().ok().flatten();
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    SrgbConverter::from_icc(icc.as_deref()).convert_dynamic(&mut image);
    Ok(image)
}

fn decode_upright(bytes: &[u8], format: ImageFormat, limit: u64) -> ImageResult<DynamicImage> {
    let mut decoder = decoder(bytes, format)?;
    let orientation = decoder.orientation()?;
    let icc = decoder.icc_profile().ok().flatten();
    let mut image = decode_within(decoder, limit)?;
    image.apply_orientation(orientation);
    SrgbConverter::from_icc(icc.as_deref()).convert_dynamic(&mut image);
    Ok(image)
}

pub(crate) fn decode_within(decoder: impl ImageDecoder, limit: u64) -> ImageResult<DynamicImage> {
    if decoder.total_bytes() > limit {
        return Err(over_the_limit());
    }
    DynamicImage::from_decoder(decoder)
}

fn ensure_within(decoder: &impl ImageDecoder, limit: u64) -> ImageResult<()> {
    if pixel_bytes(decoder) > limit {
        return Err(over_the_limit());
    }
    Ok(())
}

pub(crate) fn scales_within_limits(info: jpeg_decoder::ImageInfo) -> bool {
    let limit = match info.coding_process {
        jpeg_decoder::CodingProcess::DctProgressive => THUMBNAIL_PIXEL_BYTES,
        _ => STAGE_PIXEL_BYTES,
    };
    rgba_bytes((info.width.into(), info.height.into())) <= limit
}

fn pixel_bytes(decoder: &impl ImageDecoder) -> u64 {
    rgba_bytes(decoder.dimensions()).max(decoder.total_bytes())
}

fn rgba_bytes((width, height): (u32, u32)) -> u64 {
    (u64::from(width) * u64::from(height)).saturating_mul(4)
}

fn over_the_limit() -> ImageError {
    ImageError::Limits(LimitError::from_kind(LimitErrorKind::InsufficientMemory))
}

fn no_frames() -> ImageError {
    let gif_or_webp = ImageFormatHint::Unknown;
    ImageError::Decoding(DecodingError::new(
        gif_or_webp,
        "the animation has no frames",
    ))
}

fn animated(bytes: &[u8], format: ImageFormat, limit: u64) -> ImageResult<Option<Vec<Frame>>> {
    match format {
        ImageFormat::Gif => frames(
            GifDecoder::new(Cursor::new(bytes))?,
            limit,
            &SrgbConverter::default(),
        )
        .map(Some),
        ImageFormat::WebP => {
            let mut decoder = WebPDecoder::new(Cursor::new(bytes))?;
            if !decoder.has_animation() {
                return Ok(None);
            }
            let converter =
                SrgbConverter::from_icc(decoder.icc_profile().ok().flatten().as_deref());
            decoder.set_background_color(Rgba([0; 4]))?;
            frames(decoder, limit, &converter).map(Some)
        }
        _ => Ok(None),
    }
}

fn frames<'a>(
    mut decoder: impl ImageDecoder + AnimationDecoder<'a>,
    limit: u64,
    converter: &SrgbConverter,
) -> ImageResult<Vec<Frame>> {
    ensure_within(&decoder, limit)?;
    let each = pixel_bytes(&decoder);
    let canvas_and_result = each.saturating_mul(2);
    let mut limits = Limits::no_limits();
    limits.max_alloc = Some(canvas_and_result.saturating_add(limit));
    decoder.set_limits(limits)?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut room = limit;
    let mut frames = Vec::new();
    for frame in decoder.into_frames() {
        let frame = match frame {
            Ok(frame) => frame,
            Err(err) if frames.is_empty() => return Err(err),
            Err(_) => break,
        };
        room = room.checked_sub(each).ok_or_else(over_the_limit)?;
        let delay = frame.delay();
        let mut image = DynamicImage::from(frame.into_buffer());
        image.apply_orientation(orientation);
        let mut buffer = image.into_rgba8();
        converter.convert_rgba8(&mut buffer);
        frames.push(Frame::from_parts(bgra(buffer), 0, 0, delay));
    }
    if frames.is_empty() {
        return Err(no_frames());
    }
    Ok(frames)
}

fn dynamic_to_bgra(image: DynamicImage) -> RgbaImage {
    match image {
        DynamicImage::ImageRgb8(rgb) => {
            let (width, height) = rgb.dimensions();
            let raw = rgb.into_raw();
            let mut out = Vec::with_capacity(raw.len() / 3 * 4);
            for px in raw.as_chunks::<3>().0 {
                out.extend_from_slice(&[px[2], px[1], px[0], 255]);
            }
            RgbaImage::from_raw(width, height, out).expect("BGRA8 buffer matches image dimensions")
        }
        DynamicImage::ImageLuma8(gray) => {
            let (width, height) = gray.dimensions();
            let raw = gray.into_raw();
            let mut out = Vec::with_capacity(raw.len() * 4);
            for y in raw {
                out.extend_from_slice(&[y, y, y, 255]);
            }
            RgbaImage::from_raw(width, height, out).expect("BGRA8 buffer matches image dimensions")
        }
        other => bgra(other.into_rgba8()),
    }
}

fn bgra(mut image: RgbaImage) -> RgbaImage {
    for pixel in image.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    image
}

pub(crate) fn check_svg(bytes: &[u8]) -> anyhow::Result<()> {
    ensure!(!is_gzip(bytes), "The SVG is compressed");
    check_links(&parse(std::str::from_utf8(bytes)?)?, 0)
}

fn is_gzip(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x1f, 0x8b])
}

fn parse(text: &str) -> Result<Document<'_>, roxmltree::Error> {
    let as_usvg_does_within_a_limit = ParsingOptions {
        allow_dtd: true,
        nodes_limit: SVG_NODES,
        ..ParsingOptions::default()
    };
    Document::parse_with_options(text, as_usvg_does_within_a_limit)
}

fn check_links(document: &Document<'_>, depth: usize) -> anyhow::Result<()> {
    let links = document
        .descendants()
        .filter(|node| matches!(node.tag_name().name(), "image" | "feImage"))
        .flat_map(|node| node.attributes())
        .filter(|attribute| attribute.name() == "href")
        .map(|attribute| attribute.value());
    for link in links {
        if let Ok(url) = data_url::DataUrl::process(link) {
            if let Ok((embedded, _)) = url.decode_to_vec() {
                check_embedded(&embedded, depth + 1)?;
            }
        } else {
            let usvg_ignores_it = depth > 0;
            ensure!(
                usvg_ignores_it || names_no_file(link),
                "The SVG links to another file"
            );
        }
    }
    Ok(())
}

/// usvg takes a link for a path, and leaves the picture out where there is
/// no such file.
fn names_no_file(link: &str) -> bool {
    let scheme = link.split_once("://").map(|(scheme, _)| scheme);
    let on_the_web = scheme.is_some_and(|scheme| {
        ["http", "https"]
            .iter()
            .any(|web| scheme.eq_ignore_ascii_case(web))
    });
    (link.is_empty() || link.starts_with('#') || on_the_web) && !Path::new(link).exists()
}

fn check_embedded(bytes: &[u8], depth: usize) -> anyhow::Result<()> {
    if let Ok(
        format @ (ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::WebP),
    ) = image::guess_format(bytes)
    {
        return Ok(ensure_within(
            &decoder(bytes, format)?,
            THUMBNAIL_PIXEL_BYTES,
        )?);
    }
    ensure!(!is_gzip(bytes), "The SVG holds a compressed one");
    match std::str::from_utf8(bytes).map(parse) {
        Ok(Ok(document)) => {
            ensure!(
                depth <= EMBEDDED_SVG_DEPTH,
                "The SVG holds too many others, one inside the other"
            );
            check_links(&document, depth)
        }
        Ok(Err(err @ roxmltree::Error::NodesLimitReached)) => Err(err.into()),
        Ok(Err(_)) | Err(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_over_the_limit<T>(result: &ImageResult<T>) -> bool {
        matches!(result, Err(ImageError::Limits(_)))
    }

    fn png_claiming(side: u32) -> Vec<u8> {
        let mut header = b"IHDR".to_vec();
        header.extend(side.to_be_bytes());
        header.extend(side.to_be_bytes());
        header.extend([8, 6, 0, 0, 0]);
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0d".to_vec();
        bytes.extend(&header);
        bytes.extend(fixtures::crc32(&header).to_be_bytes());
        bytes.extend(b"\0\0\0\0IDAT");
        bytes.extend(fixtures::crc32(b"IDAT").to_be_bytes());
        bytes
    }

    #[test]
    fn a_still_is_refused_by_its_header_before_it_is_decoded() {
        let decode = |side, limit| decode_upright(&png_claiming(side), ImageFormat::Png, limit);
        assert!(is_over_the_limit(&decode(200_000, STAGE_PIXEL_BYTES)));
        assert!(is_over_the_limit(&decode(17, 16 * 16 * 4)));
        assert!(!is_over_the_limit(&decode(16, 16 * 16 * 4)));
    }

    #[test]
    fn every_frame_of_an_animation_counts() {
        let frame = || Frame::new(RgbaImage::new(16, 8));
        let mut gif = Vec::new();
        image::codecs::gif::GifEncoder::new(&mut gif)
            .encode_frames([frame(), frame(), frame()])
            .unwrap();
        let decode = |limit| animated(&gif, ImageFormat::Gif, limit);
        assert_eq!(decode(3 * 16 * 8 * 4).unwrap().unwrap().len(), 3);
        assert!(is_over_the_limit(&decode(3 * 16 * 8 * 4 - 1)));
        let first_frame = gif.iter().position(|&byte| byte == b',').unwrap();
        let no_pixels = &gif[..first_frame + 10];
        let too_large = animated(no_pixels, ImageFormat::Gif, 16 * 8 * 4 - 1);
        assert!(is_over_the_limit(&too_large));
    }

    fn gif(canvas: u16, frame: u16) -> Vec<u8> {
        let [canvas, frame] = [canvas, frame].map(u16::to_le_bytes);
        let mut bytes = b"GIF89a".to_vec();
        bytes.extend([canvas, canvas].concat());
        bytes.extend([0x80, 0, 0, 0, 0, 0, 255, 255, 255]);
        bytes.extend(b",\0\0\0\0");
        bytes.extend([frame, frame].concat());
        bytes.extend([0, 2, 2, 0x44, 1, 0, b';']);
        bytes
    }

    #[test]
    fn a_frame_larger_than_its_gif_is_within_the_limit_too() {
        let decode = |frame| animated(&gif(1, frame), ImageFormat::Gif, 64 * 64 * 4);
        assert_eq!(decode(1).unwrap().unwrap().len(), 1);
        assert!(!is_over_the_limit(&decode(64)));
        assert!(is_over_the_limit(&decode(65)));
    }

    #[test]
    fn a_gif_without_a_frame_is_not_a_picture() {
        for end in [&b";"[..], b";\0", b";;;;;;;;;;;;"] {
            let empty = [&b"GIF89a\x01\0\x01\0\0\0\0"[..], end].concat();
            assert!(animated(&empty, ImageFormat::Gif, STAGE_PIXEL_BYTES).is_err());
        }
    }

    #[test]
    fn a_picture_costs_what_its_format_decodes_to() {
        let mut grey = Cursor::new(Vec::new());
        DynamicImage::new_luma8(64, 64)
            .write_to(&mut grey, ImageFormat::Png)
            .unwrap();
        let decode = |limit| decode_upright(grey.get_ref(), ImageFormat::Png, limit);
        decode(64 * 64).unwrap();
        assert!(is_over_the_limit(&decode(64 * 64 - 1)));
    }

    #[test]
    fn a_picture_costs_the_pixels_of_every_frame() {
        let frame = || Frame::new(RgbaImage::new(16, 8));
        let picture = Picture::from_frames(vec![frame(), frame(), frame()]).unwrap();
        assert_eq!(picture.bytes(), 3 * 16 * 8 * 4);
    }

    #[test]
    fn a_jpeg_is_scaled_as_it_decodes_only_within_limits() {
        const BASELINE: u8 = 0xC0;
        const PROGRESSIVE: u8 = 0xC2;
        let mut plain = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(16, 16)
            .write_to(&mut plain, ImageFormat::Jpeg)
            .unwrap();
        let scales = |process: u8, side: u16| {
            let mut jpeg = plain.get_ref().clone();
            let frame = jpeg.windows(2).position(|at| at == [0xFF, BASELINE]);
            let frame = frame.unwrap();
            jpeg[frame + 1] = process;
            jpeg[frame + 5..frame + 7].copy_from_slice(&side.to_be_bytes());
            jpeg[frame + 7..frame + 9].copy_from_slice(&side.to_be_bytes());
            let mut decoder = jpeg_decoder::Decoder::new(Cursor::new(jpeg));
            decoder.read_info().unwrap();
            scales_within_limits(decoder.info().unwrap())
        };
        assert!(scales(BASELINE, 14_142));
        assert!(!scales(BASELINE, 17_000));
        assert!(scales(PROGRESSIVE, 10_000));
        assert!(!scales(PROGRESSIVE, 14_142));
    }

    #[test]
    fn an_svg_may_hold_pictures_within_limits() {
        let holds = |mime: &str, bytes: &[u8]| {
            let link = format!(r#"<image href="{}"/>"#, fixtures::data_url(mime, bytes));
            fixtures::svg_of(&link).into_bytes()
        };
        let accepts = |svg: &[u8]| check_svg(svg).is_ok();
        let nested = |inner: &[u8]| holds("image/svg+xml", inner);

        assert!(accepts(&holds("image/png", &png_claiming(100))));
        assert!(!accepts(&holds("image/png", &png_claiming(20_000))));
        assert!(accepts(&holds("image/png", b"not a picture")));
        assert!(accepts(b"<svg><filter><feImage href='#a'/></filter></svg>"));
        assert!(!accepts(b"<svg><image href='data:'/></svg>"));
        for left_out in ["", "https://example.com/a.png", "HTTP://example.com/a.png"] {
            let link = fixtures::svg_of(&format!("<image href='{left_out}'/>"));
            assert!(accepts(link.as_bytes()), "{left_out:?} is no file");
        }
        for file in [
            "a.png",
            "file:///a.png",
            "//example.com/a.png",
            "https:a.png",
        ] {
            let link = fixtures::svg_of(&format!("<image href='{file}'/>"));
            assert!(!accepts(link.as_bytes()), "{file:?} may be a file");
        }

        let plain = fixtures::svg_of("");
        let one = nested(plain.as_bytes());
        let two = nested(&one);
        assert!(accepts(&one) && accepts(&two));
        assert!(!accepts(&nested(&two)));
        assert!(!accepts(&nested(&fixtures::gzip(plain.as_bytes()))));
        assert!(!accepts(&nested(&holds(
            "image/png",
            &png_claiming(20_000)
        ))));
    }

    fn bands(width: u32, height: u32) -> RgbaImage {
        RgbaImage::from_fn(width, height, |x, y| {
            let first = x < width.div_ceil(2) && y < height.div_ceil(2);
            Rgba(if first {
                [200, 10, 20, 255]
            } else {
                [20, 10, 200, 255]
            })
        })
    }

    #[gpui_kit::test]
    fn a_picture_past_the_largest_texture_is_drawn_smaller_and_keeps_its_size(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let svg = cx.update(|cx| cx.svg_renderer());
        let mut png = Cursor::new(Vec::new());
        bands(8, 20_000)
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();
        let mut gif = Vec::new();
        let delay = image::Delay::from_saturating_duration(std::time::Duration::from_millis(50));
        let frame = || Frame::from_parts(bands(20_000, 8), 0, 0, delay);
        image::codecs::gif::GifEncoder::new(&mut gif)
            .encode_frames([frame(), frame()])
            .unwrap();
        for (bytes, size, texture, frames) in [
            (png.get_ref(), (8, 20_000), (7, 16_384), 1),
            (&gif, (20_000, 8), (16_384, 7), 2),
        ] {
            let picture = decode(bytes, &svg).unwrap();
            let sides = |size: Size<DevicePixels>| (size.width.0, size.height.0);
            assert_eq!(sides(picture.size()), size);
            assert_eq!(picture.image.frame_count(), frames);
            for frame in 0..frames {
                assert_eq!(sides(picture.image.size(frame)), texture);
                let pixels = picture.image.as_bytes(frame).unwrap().as_chunks::<4>().0;
                let (first, last) = (pixels[0], pixels[pixels.len() - 1]);
                assert!(first[2] > 150 && last[0] > 150, "{first:?} {last:?}");
            }
            if frames > 1 {
                assert_eq!(picture.image.delay(1), delay);
            }
        }
    }

    #[gpui_kit::test]
    fn an_animated_webp_is_turned_as_its_exif_says(cx: &mut gpui_kit::TestAppContext) {
        let svg = cx.update(|cx| cx.svg_renderer());
        let picture = decode(&fixtures::turned_webp(8, 4), &svg).unwrap();
        assert_eq!(picture.image.frame_count(), 2);
        for frame in 0..2 {
            let size = picture.image.size(frame);
            assert_eq!((size.width.0, size.height.0), (4, 8));
            let pixels = picture.image.as_bytes(frame).unwrap().as_chunks::<4>().0;
            assert_eq!((pixels[0], pixels[31]), (fixtures::RED, [200, 10, 20, 255]));
        }
    }

    #[gpui_kit::test]
    fn an_svg_inside_an_svg_reads_no_file(cx: &mut gpui_kit::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let target = fixtures::red_png(dir.path());
        let svg = cx.update(|cx| cx.svg_renderer());
        let (_, linked) = fixtures::svgs_linked_to(&target).swap_remove(0);
        let data = fixtures::data_url("image/svg+xml", &linked);
        let outer = fixtures::svg_of(&format!(r#"<image width="8" height="8" href="{data}"/>"#));
        let drawn = decode(outer.as_bytes(), &svg).unwrap();
        assert!(!fixtures::has_red(&drawn.image));
    }

    #[gpui_kit::test]
    fn embedded_icc_profiles_convert_to_srgb_and_untagged_stay_unchanged(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use crate::stage::color::tests::{display_p3_icc, jpeg_with_icc, png_with_icc};
        let svg = cx.update(|cx| cx.svg_renderer());
        let p3 = display_p3_icc();
        let red_p3 = image::RgbImage::from_pixel(16, 16, image::Rgb([234, 51, 35]));

        let p3_png = png_with_icc(&DynamicImage::ImageRgb8(red_p3.clone()), Some(&p3));
        let plain_png = png_with_icc(&DynamicImage::ImageRgb8(red_p3.clone()), None);
        let p3_jpg = jpeg_with_icc(&red_p3, Some(&p3));

        let stage_png = decode(&p3_png, &svg).unwrap();
        let stage_bgra = &stage_png.image.as_bytes(0).unwrap()[..4];
        assert!(
            stage_bgra[2] >= 250 && stage_bgra[1] <= 12 && stage_bgra[0] <= 12,
            "stage PNG BGRA: {stage_bgra:?}"
        );

        let whole_png = decode_whole(&p3_png, STAGE_PIXEL_BYTES)
            .unwrap()
            .into_rgb8();
        let whole_rgb = whole_png.get_pixel(0, 0).0;
        assert_eq!([whole_rgb[2], whole_rgb[1], whole_rgb[0], 255], stage_bgra);

        let stage_jpg = decode(&p3_jpg, &svg).unwrap();
        let jpg_bgra = &stage_jpg.image.as_bytes(0).unwrap()[..4];
        assert!(
            jpg_bgra[2] >= 248 && jpg_bgra[1] <= 16 && jpg_bgra[0] <= 16,
            "stage JPEG BGRA: {jpg_bgra:?}"
        );

        let untagged = decode(&plain_png, &svg).unwrap();
        assert_eq!(
            &untagged.image.as_bytes(0).unwrap()[..4],
            &[35, 51, 234, 255]
        );
    }
}

#[cfg(test)]
pub(crate) mod fixtures {
    use std::fmt::Write as _;
    use std::fs::File;
    use std::io::Cursor;
    use std::path::{Path, PathBuf};

    pub(crate) const RED: [u8; 4] = [20, 10, 200, 255];

    pub(crate) fn red_png(dir: &Path) -> PathBuf {
        let path = dir.join("red.png");
        image::RgbaImage::from_pixel(8, 8, image::Rgba([200, 10, 20, 255]))
            .save(&path)
            .unwrap();
        path
    }

    pub(crate) fn data_url(mime: &str, bytes: &[u8]) -> String {
        let mut url = format!("data:{mime},");
        for byte in bytes {
            write!(url, "%{byte:02X}").unwrap();
        }
        url
    }

    pub(crate) fn svg_of(body: &str) -> String {
        format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="8" height="8">{body}</svg>"#
        )
    }

    pub(crate) fn svgs_linked_to(target: &Path) -> Vec<(&'static str, Vec<u8>)> {
        let link = target.to_str().unwrap();
        let image = |link: &str| format!(r#"<image width="8" height="8" href="{link}"/>"#);
        let entity = format!(
            r#"<!DOCTYPE svg [<!ENTITY hidden "{link}">]>{}"#,
            svg_of(&image("&hidden;"))
        );
        let filter = format!(
            r#"<filter id="f" x="0" y="0" width="1" height="1"><feImage href="{link}"/></filter><rect width="8" height="8" filter="url(#f)"/>"#
        );
        let old = format!(r#"<image width="8" height="8" xlink:href="{link}"/>"#);
        vec![
            ("plain", svg_of(&image(link)).into_bytes()),
            ("xlink", svg_of(&old).into_bytes()),
            ("entity", entity.into_bytes()),
            ("filter", svg_of(&filter).into_bytes()),
            ("gzip", gzip(svg_of(&image(link)).as_bytes())),
        ]
    }

    pub(crate) fn gzip(bytes: &[u8]) -> Vec<u8> {
        let len = u16::try_from(bytes.len()).unwrap();
        let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff, 1];
        out.extend(len.to_le_bytes());
        out.extend((!len).to_le_bytes());
        out.extend(bytes);
        out.extend(crc32(bytes).to_le_bytes());
        out.extend(u32::from(len).to_le_bytes());
        out
    }

    pub(crate) fn crc32(bytes: &[u8]) -> u32 {
        !bytes.iter().fold(!0, |crc, &byte| {
            (0..8).fold(crc ^ u32::from(byte), |crc, _| {
                (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg())
            })
        })
    }

    pub(crate) fn sparse_bitmap(path: &Path, side: u32) {
        let row = u64::from(side.div_ceil(32)) * 4;
        let mut head = b"BM\0\0\0\0\0\0\0\0\x3e\0\0\0\x28\0\0\0".to_vec();
        head.extend(side.to_le_bytes());
        head.extend(side.to_le_bytes());
        head.extend([1, 0, 1, 0]);
        head.extend([0; 24]);
        head.extend([0, 0, 0, 0, 255, 255, 255, 0]);
        std::fs::write(path, &head).unwrap();
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_len(head.len() as u64 + row * u64::from(side))
            .unwrap();
    }

    /// A JPEG of `width` x `height` whose EXIF orientation says to turn it
    /// a quarter clockwise (6), its left half red.
    pub(crate) fn turned_jpeg(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbImage::from_fn(width, height, |x, _| {
            if x < width / 2 {
                image::Rgb([220, 20, 20])
            } else {
                image::Rgb([20, 20, 220])
            }
        });
        let mut plain = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut plain), image::ImageFormat::Jpeg)
            .unwrap();
        // APP1: "Exif", a big-endian TIFF header, one entry: Orientation
        // (0x0112), a SHORT, one of it, 6; then no next IFD.
        let exif: &[u8] =
            b"Exif\0\0MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
        let len = u16::try_from(exif.len() + 2).unwrap().to_be_bytes();
        let mut bytes = plain[..2].to_vec();
        bytes.extend([0xFF, 0xE1]);
        bytes.extend(len);
        bytes.extend(exif);
        bytes.extend(&plain[2..]);
        bytes
    }

    pub(crate) fn turned_webp(width: u32, height: u32) -> Vec<u8> {
        let chunk = |kind: &[u8; 4], body: &[u8]| {
            let len = u32::try_from(body.len()).unwrap().to_le_bytes();
            let padding = &[0][..body.len() % 2];
            [&kind[..], &len, body, padding].concat()
        };
        let image = image::RgbaImage::from_fn(width, height, |x, _| {
            image::Rgba(if x < width / 2 {
                [200, 10, 20, 255]
            } else {
                [20, 10, 200, 255]
            })
        });
        let mut still = Cursor::new(Vec::new());
        image
            .write_to(&mut still, image::ImageFormat::WebP)
            .unwrap();
        let pixels = &still.get_ref()[12..];
        let size = [width - 1, height - 1]
            .map(u32::to_le_bytes)
            .map(|side| [side[0], side[1], side[2]])
            .concat();
        let frame = [&[0; 6], &size[..], &[50, 0, 0, 0], pixels].concat();
        let (animated, with_exif) = (0x02, 0x08);
        let header = [&[animated | with_exif, 0, 0, 0], &size[..]].concat();
        let exif = b"MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
        let body = [
            b"WEBP".to_vec(),
            chunk(b"VP8X", &header),
            chunk(b"ANIM", &[0; 6]),
            chunk(b"ANMF", &frame),
            chunk(b"ANMF", &frame),
            chunk(b"EXIF", exif),
        ]
        .concat();
        chunk(b"RIFF", &body)
    }

    pub(crate) fn has_red(image: &gpui_kit::RenderImage) -> bool {
        let pixels = image.as_bytes(0).unwrap().as_chunks::<4>().0;
        pixels.contains(&RED)
    }
}
