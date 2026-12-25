use std::collections::VecDeque;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError};

use image::{DynamicImage, RgbImage, RgbaImage};
use moxcms::{
    ColorProfile, DataColorSpace, InPlaceTransformExecutor, Layout, ParsingOptions, ToneReprCurve,
    TransformExecutor, TransformOptions,
};

const MAX_ICC_BYTES: usize = 4 * 1024 * 1024;
const MAX_CLUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_TRC_ENTRIES: usize = 40_000;
const CACHE_CAPACITY: usize = 32;
const CHUNK_PIXELS: usize = 4_096;

type Exec8 = Arc<dyn TransformExecutor<u8> + Send + Sync>;
type InPlace8 = Arc<dyn InPlaceTransformExecutor<u8> + Send + Sync>;
type Exec16 = Arc<dyn TransformExecutor<u16> + Send + Sync>;
type InPlace16 = Arc<dyn InPlaceTransformExecutor<u16> + Send + Sync>;

enum Step8 {
    InPlace(InPlace8),
    Chunked(Exec8),
}

enum Step16 {
    InPlace(InPlace16),
    Chunked(Exec16),
}

impl Step8 {
    fn apply(&self, pixels: &mut [u8], channels: usize) {
        match self {
            Self::InPlace(exec) => {
                let _ignored = exec.transform(pixels);
            }
            Self::Chunked(exec) => {
                let stride = CHUNK_PIXELS.saturating_mul(channels);
                let mut scratch = vec![0_u8; pixels.len().min(stride)];
                for chunk in pixels.chunks_mut(stride) {
                    let dst = &mut scratch[..chunk.len()];
                    if exec.transform(chunk, dst).is_ok() {
                        chunk.copy_from_slice(dst);
                    }
                }
            }
        }
    }
}

impl Step16 {
    fn apply(&self, pixels: &mut [u16], channels: usize) {
        match self {
            Self::InPlace(exec) => {
                let _ignored = exec.transform(pixels);
            }
            Self::Chunked(exec) => {
                let stride = CHUNK_PIXELS.saturating_mul(channels);
                let mut scratch = vec![0_u16; pixels.len().min(stride)];
                for chunk in pixels.chunks_mut(stride) {
                    let dst = &mut scratch[..chunk.len()];
                    if exec.transform(chunk, dst).is_ok() {
                        chunk.copy_from_slice(dst);
                    }
                }
            }
        }
    }
}

enum PreparedKind {
    Rgb {
        profile: ColorProfile,
        rgb8: Step8,
        rgba8: OnceLock<Option<Step8>>,
        rgb16: OnceLock<Option<Step16>>,
        rgba16: OnceLock<Option<Step16>>,
    },
    Gray {
        profile: ColorProfile,
        gray8: Step8,
        gray_a8: OnceLock<Option<Step8>>,
        gray16: OnceLock<Option<Step16>>,
        gray_a16: OnceLock<Option<Step16>>,
    },
}

#[derive(Clone)]
enum CachedEntry {
    Identity,
    Convert(Arc<PreparedKind>),
}

type ProfileCache = VecDeque<(Box<[u8]>, CachedEntry)>;

static PROFILE_CACHE: LazyLock<Mutex<ProfileCache>> =
    LazyLock::new(|| Mutex::new(VecDeque::with_capacity(CACHE_CAPACITY)));

static SRGB_PROFILE: LazyLock<ColorProfile> = LazyLock::new(ColorProfile::new_srgb);

static SRGB_GRAY_PROFILE: LazyLock<ColorProfile> = LazyLock::new(|| {
    let mut profile = ColorProfile::new_gray_with_gamma(2.2);
    profile.gray_trc = Some(ToneReprCurve::Parametric(vec![
        2.4,
        1.0 / 1.055,
        0.055 / 1.055,
        1.0 / 12.92,
        0.04045,
    ]));
    profile
});

fn build_step8(src: &ColorProfile, dst: &ColorProfile, layout: Layout) -> Option<Step8> {
    let options = TransformOptions::default();
    if let Ok(exec) = src.create_in_place_transform_8bit(layout, dst, options) {
        return Some(Step8::InPlace(exec));
    }
    src.create_transform_8bit(layout, dst, layout, options)
        .ok()
        .map(Step8::Chunked)
}

fn build_step16(src: &ColorProfile, dst: &ColorProfile, layout: Layout) -> Option<Step16> {
    let options = TransformOptions::default();
    if let Ok(exec) = src.create_in_place_transform_16bit(layout, dst, options) {
        return Some(Step16::InPlace(exec));
    }
    src.create_transform_16bit(layout, dst, layout, options)
        .ok()
        .map(Step16::Chunked)
}

fn rgb_transform_is_identity(step: &Step8) -> bool {
    let levels = [0_u8, 128, 255];
    let mut probe = Vec::with_capacity((27 + 4) * 3);
    for r in levels {
        for g in levels {
            for b in levels {
                probe.extend_from_slice(&[r, g, b]);
            }
        }
    }
    for v in [16_u8, 32, 64, 192] {
        probe.extend_from_slice(&[v, v, v]);
    }
    let original = probe.clone();
    step.apply(&mut probe, 3);
    probe
        .iter()
        .zip(&original)
        .all(|(&after, &before)| after.abs_diff(before) <= 1)
}

fn gray_transform_is_identity(step: &Step8) -> bool {
    let original: Vec<u8> = (0..16).map(|i| i * 17).collect();
    let mut probe = original.clone();
    step.apply(&mut probe, 1);
    probe
        .iter()
        .zip(&original)
        .all(|(&after, &before)| after.abs_diff(before) <= 1)
}

fn prepare_profile(icc: &[u8]) -> CachedEntry {
    let options = ParsingOptions {
        max_profile_size: MAX_ICC_BYTES,
        max_allowed_clut_size: MAX_CLUT_BYTES,
        max_allowed_trc_size: MAX_TRC_ENTRIES,
    };
    let Ok(profile) = ColorProfile::new_from_slice_with_options(icc, options) else {
        return CachedEntry::Identity;
    };
    match profile.color_space {
        DataColorSpace::Rgb => {
            let Some(rgb8) = build_step8(&profile, &SRGB_PROFILE, Layout::Rgb) else {
                return CachedEntry::Identity;
            };
            if rgb_transform_is_identity(&rgb8) {
                return CachedEntry::Identity;
            }
            CachedEntry::Convert(Arc::new(PreparedKind::Rgb {
                profile,
                rgb8,
                rgba8: OnceLock::new(),
                rgb16: OnceLock::new(),
                rgba16: OnceLock::new(),
            }))
        }
        DataColorSpace::Gray => {
            let Some(gray8) = build_step8(&profile, &SRGB_GRAY_PROFILE, Layout::Gray) else {
                return CachedEntry::Identity;
            };
            if gray_transform_is_identity(&gray8) {
                return CachedEntry::Identity;
            }
            CachedEntry::Convert(Arc::new(PreparedKind::Gray {
                profile,
                gray8,
                gray_a8: OnceLock::new(),
                gray16: OnceLock::new(),
                gray_a16: OnceLock::new(),
            }))
        }
        _ => CachedEntry::Identity,
    }
}

#[derive(Clone, Default)]
pub(crate) struct SrgbConverter(Option<Arc<PreparedKind>>);

impl SrgbConverter {
    pub(crate) fn from_icc(icc: Option<&[u8]>) -> Self {
        let Some(icc) = icc.filter(|bytes| !bytes.is_empty() && bytes.len() <= MAX_ICC_BYTES)
        else {
            return Self(None);
        };
        {
            let mut cache = PROFILE_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(pos) = cache.iter().position(|(key, _)| key.as_ref() == icc)
                && let Some((key, entry)) = cache.remove(pos)
            {
                let found = entry.clone();
                cache.push_front((key, entry));
                return match found {
                    CachedEntry::Identity => Self(None),
                    CachedEntry::Convert(prepared) => Self(Some(prepared)),
                };
            }
        }
        let prepared = prepare_profile(icc);
        let result = match &prepared {
            CachedEntry::Identity => Self(None),
            CachedEntry::Convert(kind) => Self(Some(Arc::clone(kind))),
        };
        let mut cache = PROFILE_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(pos) = cache.iter().position(|(key, _)| key.as_ref() == icc) {
            cache.remove(pos);
        } else if cache.len() >= CACHE_CAPACITY {
            cache.pop_back();
        }
        cache.push_front((Box::from(icc), prepared));
        result
    }

    pub(crate) fn is_active(&self) -> bool {
        self.0.is_some()
    }

    pub(crate) fn convert_rgb8(&self, image: &mut RgbImage) {
        let Some(PreparedKind::Rgb { rgb8, .. }) = self.0.as_deref() else {
            return;
        };
        rgb8.apply(image.as_mut(), 3);
    }

    pub(crate) fn convert_rgba8(&self, image: &mut RgbaImage) {
        let Some(PreparedKind::Rgb { profile, rgba8, .. }) = self.0.as_deref() else {
            return;
        };
        if let Some(step) = rgba8
            .get_or_init(|| build_step8(profile, &SRGB_PROFILE, Layout::Rgba))
            .as_ref()
        {
            step.apply(image.as_mut(), 4);
        }
    }

    pub(crate) fn convert_dynamic(&self, image: &mut DynamicImage) {
        let Some(prepared) = self.0.as_deref() else {
            return;
        };
        match (prepared, image) {
            (PreparedKind::Rgb { rgb8, .. }, DynamicImage::ImageRgb8(img)) => {
                rgb8.apply(img.as_mut(), 3);
            }
            (PreparedKind::Rgb { profile, rgba8, .. }, DynamicImage::ImageRgba8(img)) => {
                if let Some(step) = rgba8
                    .get_or_init(|| build_step8(profile, &SRGB_PROFILE, Layout::Rgba))
                    .as_ref()
                {
                    step.apply(img.as_mut(), 4);
                }
            }
            (PreparedKind::Rgb { profile, rgb16, .. }, DynamicImage::ImageRgb16(img)) => {
                if let Some(step) = rgb16
                    .get_or_init(|| build_step16(profile, &SRGB_PROFILE, Layout::Rgb))
                    .as_ref()
                {
                    step.apply(img.as_mut(), 3);
                }
            }
            (
                PreparedKind::Rgb {
                    profile, rgba16, ..
                },
                DynamicImage::ImageRgba16(img),
            ) => {
                if let Some(step) = rgba16
                    .get_or_init(|| build_step16(profile, &SRGB_PROFILE, Layout::Rgba))
                    .as_ref()
                {
                    step.apply(img.as_mut(), 4);
                }
            }
            (PreparedKind::Gray { gray8, .. }, DynamicImage::ImageLuma8(img)) => {
                gray8.apply(img.as_mut(), 1);
            }
            (
                PreparedKind::Gray {
                    profile, gray_a8, ..
                },
                DynamicImage::ImageLumaA8(img),
            ) => {
                if let Some(step) = gray_a8
                    .get_or_init(|| build_step8(profile, &SRGB_GRAY_PROFILE, Layout::GrayAlpha))
                    .as_ref()
                {
                    step.apply(img.as_mut(), 2);
                }
            }
            (
                PreparedKind::Gray {
                    profile, gray16, ..
                },
                DynamicImage::ImageLuma16(img),
            ) => {
                if let Some(step) = gray16
                    .get_or_init(|| build_step16(profile, &SRGB_GRAY_PROFILE, Layout::Gray))
                    .as_ref()
                {
                    step.apply(img.as_mut(), 1);
                }
            }
            (
                PreparedKind::Gray {
                    profile, gray_a16, ..
                },
                DynamicImage::ImageLumaA16(img),
            ) => {
                if let Some(step) = gray_a16
                    .get_or_init(|| build_step16(profile, &SRGB_GRAY_PROFILE, Layout::GrayAlpha))
                    .as_ref()
                {
                    step.apply(img.as_mut(), 2);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::Cursor;

    use image::codecs::jpeg::JpegEncoder;
    use image::codecs::png::PngEncoder;
    use image::{ImageEncoder as _, Luma, Rgb, Rgba};

    use super::*;

    pub(crate) fn display_p3_icc() -> Vec<u8> {
        ColorProfile::new_display_p3().encode().unwrap()
    }

    pub(crate) fn adobe_rgb_icc() -> Vec<u8> {
        ColorProfile::new_adobe_rgb().encode().unwrap()
    }

    pub(crate) fn srgb_icc() -> Vec<u8> {
        ColorProfile::new_srgb().encode().unwrap()
    }

    pub(crate) fn png_with_icc(image: &DynamicImage, icc: Option<&[u8]>) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = PngEncoder::new(&mut out);
        if let Some(icc) = icc {
            encoder.set_icc_profile(icc.to_vec()).unwrap();
        }
        image.write_with_encoder(encoder).unwrap();
        out
    }

    pub(crate) fn jpeg_with_icc(image: &RgbImage, icc: Option<&[u8]>) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        let mut encoder = JpegEncoder::new_with_quality(&mut out, 100);
        if let Some(icc) = icc {
            encoder.set_icc_profile(icc.to_vec()).unwrap();
        }
        encoder.encode_image(image).unwrap();
        out.into_inner()
    }

    #[test]
    fn display_p3_and_adobe_rgb_convert_to_srgb_accurately() {
        let p3 = SrgbConverter::from_icc(Some(&display_p3_icc()));
        assert!(p3.is_active());
        let mut img = DynamicImage::ImageRgb8(RgbImage::from_pixel(4, 4, Rgb([234, 51, 35])));
        p3.convert_dynamic(&mut img);
        let px = img.into_rgb8().get_pixel(0, 0).0;
        assert!(
            px[0] >= 250 && px[1] <= 12 && px[2] <= 12,
            "p3->srgb: {px:?}"
        );

        let adobe = SrgbConverter::from_icc(Some(&adobe_rgb_icc()));
        assert!(adobe.is_active());
        let mut green =
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(4, 4, Rgba([86, 179, 55, 180])));
        adobe.convert_dynamic(&mut green);
        let px = green.into_rgba8().get_pixel(0, 0).0;
        assert!(
            px[0] <= 10 && (176..=186).contains(&px[1]) && px[2] <= 45 && px[3] == 180,
            "adobe->srgb: {px:?}"
        );
    }

    #[test]
    fn untagged_and_srgb_profiles_are_no_ops() {
        assert!(!SrgbConverter::from_icc(None).is_active());
        assert!(!SrgbConverter::from_icc(Some(&[])).is_active());
        assert!(!SrgbConverter::from_icc(Some(&srgb_icc())).is_active());

        let pixel = Rgb([123, 45, 67]);
        let mut img = DynamicImage::ImageRgb8(RgbImage::from_pixel(2, 2, pixel));
        SrgbConverter::from_icc(Some(&srgb_icc())).convert_dynamic(&mut img);
        assert_eq!(img.into_rgb8().get_pixel(0, 0).0, pixel.0);
    }

    #[test]
    fn malformed_and_oversized_profiles_fall_back_safely() {
        assert!(!SrgbConverter::from_icc(Some(b"not an icc profile")).is_active());
        let mut oversized = display_p3_icc();
        oversized.resize(MAX_ICC_BYTES + 1, 0);
        assert!(!SrgbConverter::from_icc(Some(&oversized)).is_active());
    }

    #[test]
    fn linear_gray_and_16bit_profiles_convert_accurately() {
        let linear_gray = ColorProfile::new_gray_with_gamma(1.0).encode().unwrap();
        let gray_conv = SrgbConverter::from_icc(Some(&linear_gray));
        assert!(gray_conv.is_active());
        let mut luma = DynamicImage::ImageLuma8(image::GrayImage::from_pixel(2, 2, Luma([128])));
        gray_conv.convert_dynamic(&mut luma);
        let y = luma.into_luma8().get_pixel(0, 0).0[0];
        assert!((180..=195).contains(&y), "linear 0.5 -> sRGB ~188, got {y}");

        let p3 = SrgbConverter::from_icc(Some(&display_p3_icc()));
        let mut rgb16 = DynamicImage::ImageRgb16(image::ImageBuffer::from_pixel(
            2,
            2,
            Rgb([234 * 257, 51 * 257, 35 * 257]),
        ));
        p3.convert_dynamic(&mut rgb16);
        let px = rgb16.into_rgb16().get_pixel(0, 0).0;
        assert!(
            px[0] >= 64_000 && px[1] <= 3_500 && px[2] <= 3_500,
            "{px:?}"
        );
    }

    #[test]
    fn large_display_p3_photo_converts_within_budget() {
        let p3 = SrgbConverter::from_icc(Some(&display_p3_icc()));
        let mut photo = RgbImage::from_pixel(4032, 3024, Rgb([234, 51, 35]));
        let started = std::time::Instant::now();
        p3.convert_rgb8(&mut photo);
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "12 MP conversion took {elapsed:?}"
        );
        let px = photo.get_pixel(2016, 1512).0;
        assert!(px[0] >= 250 && px[1] <= 12 && px[2] <= 12, "{px:?}");
    }
}
