use anyhow::{Context as _, Result, ensure};
use heifer::{Options, PreviewOptions};
use image::{DynamicImage, RgbaImage};

const PIXEL_BYTES: u64 = 4;

pub(crate) fn is_heif(bytes: &[u8]) -> bool {
    bytes.get(4..8) == Some(b"ftyp")
}

pub(crate) fn size(bytes: &[u8]) -> Result<(u32, u32)> {
    let info = heifer::read_info(bytes)?;
    ensure!(info.width > 0 && info.height > 0, "The picture is empty");
    Ok((info.width, info.height))
}

pub(crate) fn decode(bytes: &[u8], limit: u64) -> Result<RgbaImage> {
    pixels(heifer::decode_srgb_rgba8(bytes, &options(limit))?)
}

pub(crate) fn decode_fitting(
    bytes: &[u8],
    (width, height): (u32, u32),
    limit: u64,
) -> Result<DynamicImage> {
    let fitting = PreviewOptions::new(width, height).with_decode_options(options(limit));
    Ok(pixels(heifer::decode_preview_rgba8(bytes, &fitting)?)?.into())
}

const fn options(limit: u64) -> Options {
    Options::new()
        .with_max_pixels(limit / PIXEL_BYTES)
        .with_fallback_to_coded_color(true)
}

fn pixels(image: heifer::Image<u8>) -> Result<RgbaImage> {
    RgbaImage::from_raw(image.width, image.height, image.data).context("The picture is cut short")
}

#[cfg(test)]
pub(crate) mod fixtures {
    pub(crate) const TURNED_HEIC: &[u8] =
        include_bytes!("../../tests/fixture-pictures/turned.heic");
    pub(crate) const CLEAR_AVIF: &[u8] = include_bytes!("../../tests/fixture-pictures/clear.avif");

    pub(crate) const RED: [u8; 3] = [220, 30, 30];
    pub(crate) const GREEN: [u8; 3] = [30, 190, 60];
    pub(crate) const BLUE: [u8; 3] = [30, 60, 210];
    pub(crate) const WHITE: [u8; 3] = [240, 240, 240];

    pub(crate) fn has_quarters(image: &image::RgbImage, quarters: [[u8; 3]; 4]) -> bool {
        let (right, bottom) = (image.width() - 5, image.height() - 5);
        let corners = [(4, 4), (right, 4), (4, bottom), (right, bottom)];
        corners.into_iter().zip(quarters).all(|((x, y), wanted)| {
            let found = image.get_pixel(x, y).0;
            found.iter().zip(wanted).all(|(a, b)| a.abs_diff(b) < 8)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{BLUE, CLEAR_AVIF, GREEN, RED, TURNED_HEIC, WHITE, has_quarters};
    use super::*;

    const ROOMY: u64 = 64 * 64 * PIXEL_BYTES;
    const CRAMPED: u64 = 32 * 32 * PIXEL_BYTES;

    #[test]
    fn a_photo_is_turned_once() {
        assert_eq!(size(TURNED_HEIC).unwrap(), (48, 64));
        let photo = DynamicImage::from(decode(TURNED_HEIC, ROOMY).unwrap()).into_rgb8();
        assert_eq!(photo.dimensions(), (48, 64));
        assert!(has_quarters(&photo, [BLUE, RED, WHITE, GREEN]));
    }

    #[test]
    fn an_avif_keeps_its_transparency() {
        let picture = decode(CLEAR_AVIF, ROOMY).unwrap();
        assert_eq!(picture.dimensions(), (64, 48));
        assert_eq!(picture.get_pixel(4, 4).0[3], 255);
        assert_eq!(picture.get_pixel(59, 43).0[3], 0);
    }

    #[test]
    fn a_picture_over_the_limit_is_refused() {
        for bytes in [TURNED_HEIC, CLEAR_AVIF] {
            decode(bytes, ROOMY).unwrap();
            decode(bytes, CRAMPED).unwrap_err();
        }
    }

    #[test]
    fn a_preview_fits_its_box_and_is_never_larger_than_the_picture() {
        let fitted = |fit| {
            let image = decode_fitting(TURNED_HEIC, fit, ROOMY).unwrap();
            (image.width(), image.height())
        };
        assert_eq!(fitted((32, 32)), (24, 32));
        assert_eq!(fitted((500, 500)), (48, 64));
    }

    #[test]
    fn a_damaged_file_is_an_error() {
        for whole in [TURNED_HEIC, CLEAR_AVIF] {
            for len in (0..whole.len()).step_by(7) {
                assert!(decode(&whole[..len], ROOMY).is_err(), "{len}");
            }
        }
    }
}
