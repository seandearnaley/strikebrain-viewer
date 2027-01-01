use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use image::metadata::Orientation;

use super::load::IMAGE_LIMIT;
use crate::metadata::{Endian, visit_ifd};

const MAX_IFDS: usize = 24;
const MAX_IFD_BYTES: usize = 4 * 1024;
const MAX_BOXES: usize = 64;
const MAX_BOX_DEPTH: usize = 5;
const MAX_MOOV_BYTES: u64 = 4 * 1024 * 1024;
const MAX_CAMERA_BYTES: u64 = 256 * 1024;
const MAX_JPEG_SEGMENTS: usize = 64;
const SEARCHED_BYTES: u64 = 16 * 1024 * 1024;
const MAX_JPEGS_TRIED: usize = 64;

const FUJI: &[u8] = b"FUJIFILMCCD-RAW ";
const START_OF_JPEG: [u8; 3] = [0xFF, 0xD8, 0xFF];

pub(crate) fn is_raw(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(explorer::is_camera_raw_extension)
}

pub(crate) struct Preview {
    pub(crate) jpeg: Vec<u8>,
    pub(crate) size: (u32, u32),
}

pub(crate) enum Camera {
    Tiff(Vec<u8>),
    Canon { main: Vec<u8>, exposure: Vec<u8> },
    InPreview,
}

pub(crate) fn preview(file: impl Read + Seek) -> io::Result<Option<Preview>> {
    let mut raw = Raw::open(file)?;
    let preview = raw.preview();
    raw.failed.map_or(Ok(preview), Err)
}

pub(crate) fn camera(file: impl Read + Seek) -> Option<Camera> {
    let contents = Raw::open(file).ok()?.contents()?;
    Some(contents.camera)
}

fn upright(jpeg: Vec<u8>, (width, height): (u32, u32), orientation: Option<u8>) -> Preview {
    let own = orientation_inside(&jpeg);
    let turn = own.or_else(|| orientation.and_then(Orientation::from_exif));
    let size = match turn {
        Some(
            Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH,
        ) => (height, width),
        _ => (width, height),
    };
    let jpeg = match turn {
        Some(turn) if own.is_none() && turn != Orientation::NoTransforms => turned(&jpeg, turn),
        _ => jpeg,
    };
    Preview { jpeg, size }
}

#[derive(Clone, Copy)]
struct Place {
    start: u64,
    len: u64,
}

type Found = ((u32, u32), Place);

struct Contents {
    places: Vec<Place>,
    orientation: Option<u8>,
    camera: Camera,
}

struct Raw<F> {
    file: F,
    len: u64,
    failed: Option<io::Error>,
}

impl<F: Read + Seek> Raw<F> {
    fn open(mut file: F) -> io::Result<Self> {
        let len = file.seek(SeekFrom::End(0))?;
        Ok(Self {
            file,
            len,
            failed: None,
        })
    }

    fn preview(&mut self) -> Option<Preview> {
        let Contents {
            places,
            orientation,
            ..
        } = self.contents()?;
        let mut largest = None;
        for place in places {
            self.keep_larger(&mut largest, place);
        }
        let (size, place) = largest.or_else(|| self.search())?;
        let jpeg = self.read(place.start, place.len)?;
        Some(upright(jpeg, size, orientation))
    }

    fn keep_larger(&mut self, largest: &mut Option<Found>, place: Place) {
        let pixels = |(width, height): (u32, u32)| u64::from(width) * u64::from(height);
        if let Some(size) = self.jpeg_size(place)
            && largest.is_none_or(|(held, _)| pixels(size) > pixels(held))
        {
            *largest = Some((size, place));
        }
    }

    fn read(&mut self, start: u64, len: u64) -> Option<Vec<u8>> {
        if len > IMAGE_LIMIT || start.checked_add(len)? > self.len {
            return None;
        }
        let mut bytes = vec![0; usize::try_from(len).ok()?];
        let read = self
            .file
            .seek(SeekFrom::Start(start))
            .and_then(|_| self.file.read_exact(&mut bytes));
        match read {
            Ok(()) => Some(bytes),
            Err(error) => {
                self.failed.get_or_insert(error);
                None
            }
        }
    }

    fn contents(&mut self) -> Option<Contents> {
        let head = self.read(0, 12)?;
        if FUJI.starts_with(&head) {
            let index = self.read(84, 8)?;
            return Some(Contents {
                places: vec![Place {
                    start: u64::from(big_u32(&index)?),
                    len: u64::from(big_u32(&index[4..])?),
                }],
                orientation: None,
                camera: Camera::InPreview,
            });
        }
        if head[4..] == *b"ftypcrx " {
            return self.canon();
        }
        self.tiff(&head)
    }

    fn tiff(&mut self, head: &[u8]) -> Option<Contents> {
        let endian = Endian::of(head)?;
        let mut camera = self.read(0, self.len.min(MAX_CAMERA_BYTES))?;
        camera[2..4].copy_from_slice(&endian.u16_bytes(42));
        let mut places = Vec::new();
        let mut orientation = None;
        let mut visited = Vec::new();
        let mut pending = vec![u64::from(endian.u32(&head[4..])?)];
        while let Some(offset) = pending.pop() {
            if offset == 0 || visited.contains(&offset) || visited.len() == MAX_IFDS {
                continue;
            }
            let Some(directory) = self.directory(endian, offset) else {
                continue;
            };
            if visited.is_empty() {
                orientation = directory.orientation;
            }
            visited.push(offset);
            pending.push(directory.next);
            pending.extend(self.children(endian, directory.children));
            places.extend(directory.places);
        }
        (!visited.is_empty()).then_some(Contents {
            places,
            orientation,
            camera: Camera::Tiff(camera),
        })
    }

    fn directory(&mut self, endian: Endian, offset: u64) -> Option<Directory> {
        let count = u64::from(endian.u16(&self.read(offset, 2)?)?);
        let entries = (2 + count * 12).min(MAX_IFD_BYTES as u64);
        let table = self.read(offset, entries)?;
        let next = self
            .read(offset + 2 + count * 12, 4)
            .and_then(|next| endian.u32(&next))
            .map_or(0, u64::from);
        Some(Directory::of(&table, endian, next))
    }

    fn children(&mut self, endian: Endian, (count, value): (u32, u32)) -> Vec<u64> {
        match count {
            0 => Vec::new(),
            1 => vec![u64::from(value)],
            _ => {
                let list = self.read(u64::from(value), u64::from(count.min(8)) * 4);
                list.unwrap_or_default()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .filter_map(|offset| endian.u32(offset).map(u64::from))
                    .collect()
            }
        }
    }

    fn canon(&mut self) -> Option<Contents> {
        let mut movie = Movie::default();
        let mut offset = 0;
        for _ in 0..MAX_BOXES {
            let left = self.len.saturating_sub(offset);
            let Some(header) = self
                .read(offset, left.min(16))
                .and_then(|bytes| BoxHeader::of(&bytes, left))
            else {
                break;
            };
            let body = Place {
                start: offset + header.len,
                len: header.whole - header.len,
            };
            match &header.kind {
                b"moov" if body.len <= MAX_MOOV_BYTES => {
                    movie.visit(&self.read(body.start, body.len)?, 0);
                }
                b"uuid" => movie.places.extend(self.canon_preview(body)),
                _ => {}
            }
            offset += header.whole;
        }
        let Movie {
            places,
            main,
            exposure,
        } = movie;
        Some(Contents {
            places,
            orientation: Endian::of(&main).and_then(|endian| {
                let first = usize::try_from(endian.u32(main.get(4..)?)?).ok()?;
                Directory::of(main.get(first..)?, endian, 0).orientation
            }),
            camera: Camera::Canon { main, exposure },
        })
    }

    fn canon_preview(&mut self, body: Place) -> Option<Place> {
        let start = self.read(body.start, body.len.min(64))?;
        start.windows(4).position(|at| at == b"PRVW")?;
        let jpeg = start.windows(3).position(|at| at == START_OF_JPEG)? as u64;
        Some(Place {
            start: body.start + jpeg,
            len: body.len - jpeg,
        })
    }

    fn jpeg_size(&mut self, place: Place) -> Option<(u32, u32)> {
        let end = place.start.checked_add(place.len)?;
        if place.len > IMAGE_LIMIT || end > self.len || self.read(place.start, 3)? != START_OF_JPEG
        {
            return None;
        }
        let mut offset = place.start + 2;
        for _ in 0..MAX_JPEG_SEGMENTS {
            if offset >= end {
                return None;
            }
            let segment = self.read(offset, 9)?;
            match JpegSegment::of(&segment)? {
                JpegSegment::Frame(size) => return Some(size),
                JpegSegment::Other(len) => offset += len,
            }
        }
        None
    }

    fn search(&mut self) -> Option<Found> {
        let head = self.read(0, self.len.min(SEARCHED_BYTES))?;
        let mut largest = None;
        let mut from = 0;
        for _ in 0..MAX_JPEGS_TRIED {
            let next = head[from..].windows(3).position(|at| at == START_OF_JPEG);
            let Some(start) = next.map(|found| from + found) else {
                break;
            };
            from = start + 3;
            let Some(len) = jpeg_len(&head[start..]) else {
                continue;
            };
            from = start + len;
            let place = Place {
                start: start as u64,
                len: len as u64,
            };
            self.keep_larger(&mut largest, place);
        }
        largest
    }
}

#[derive(Default)]
struct Directory {
    places: Vec<Place>,
    orientation: Option<u8>,
    children: (u32, u32),
    next: u64,
}

impl Directory {
    fn of(table: &[u8], endian: Endian, next: u64) -> Self {
        const LONG: u16 = 4;
        const DIRECTORY: u16 = 13;
        let mut read = Self {
            next,
            ..Self::default()
        };
        let mut compression = None;
        let (mut strip, mut strip_len) = (None, None);
        let (mut jpeg, mut jpeg_len) = (None, None);
        visit_ifd(table, endian, 0, |tag, ty, count, value| {
            let number = match ty {
                3 => endian.u16(value).map(u32::from),
                LONG | DIRECTORY => endian.u32(value),
                _ => None,
            };
            let single = number.filter(|_| count == 1).map(u64::from);
            match tag {
                0x002E => {
                    read.places.extend(endian.u32(value).map(|start| Place {
                        start: u64::from(start),
                        len: u64::from(count),
                    }));
                }
                0x0103 => compression = single,
                0x0111 => strip = single,
                0x0112 => read.orientation = single.and_then(|turn| u8::try_from(turn).ok()),
                0x0117 => strip_len = single,
                0x014A => read.children = (count, number.unwrap_or(0)),
                0x0201 => jpeg = single,
                0x0202 => jpeg_len = single,
                _ => {}
            }
        });
        let place = |(start, len)| Place { start, len };
        read.places.extend(jpeg.zip(jpeg_len).map(place));
        if matches!(compression, Some(6 | 7)) {
            read.places.extend(strip.zip(strip_len).map(place));
        }
        read
    }
}

struct BoxHeader {
    kind: [u8; 4],
    len: u64,
    whole: u64,
}

impl BoxHeader {
    fn of(bytes: &[u8], left: u64) -> Option<Self> {
        let kind = bytes.get(4..8)?.try_into().ok()?;
        let (len, whole) = match big_u32(bytes)? {
            0 => (8, left),
            1 => (16, u64::from_be_bytes(bytes.get(8..16)?.try_into().ok()?)),
            whole => (8, u64::from(whole)),
        };
        (len..=left)
            .contains(&whole)
            .then_some(Self { kind, len, whole })
    }
}

#[derive(Default)]
struct Movie {
    places: Vec<Place>,
    main: Vec<u8>,
    exposure: Vec<u8>,
}

impl Movie {
    fn visit(&mut self, mut bytes: &[u8], depth: usize) {
        if depth == MAX_BOX_DEPTH {
            return;
        }
        while let Some(header) = BoxHeader::of(bytes, bytes.len() as u64) {
            let (Ok(start), Ok(end)) = (usize::try_from(header.len), usize::try_from(header.whole))
            else {
                return;
            };
            let body = &bytes[start..end];
            match &header.kind {
                b"trak" | b"mdia" | b"minf" => self.visit(body, depth + 1),
                b"uuid" => self.visit(body.get(16..).unwrap_or_default(), depth + 1),
                b"stbl" if self.places.len() < MAX_BOXES => self.places.extend(only_sample(body)),
                b"CMT1" => self.main = body.to_vec(),
                b"CMT2" => self.exposure = body.to_vec(),
                _ => {}
            }
            bytes = &bytes[end..];
        }
    }
}

fn only_sample(mut table: &[u8]) -> Option<Place> {
    let (mut start, mut len) = (None, None);
    while let Some(header) = BoxHeader::of(table, table.len() as u64) {
        let end = usize::try_from(header.whole).ok()?;
        let body = &table[usize::try_from(header.len).ok()?..end];
        match &header.kind {
            b"stsz" => {
                len = body
                    .get(4..)
                    .and_then(big_u32)
                    .filter(|&every| every > 0)
                    .or_else(|| body.get(12..).and_then(big_u32));
            }
            b"co64" => {
                start = body
                    .get(8..16)
                    .and_then(|bytes| Some(u64::from_be_bytes(bytes.try_into().ok()?)));
            }
            _ => {}
        }
        table = &table[end..];
    }
    Some(Place {
        start: start?,
        len: u64::from(len?),
    })
}

enum JpegSegment {
    Frame((u32, u32)),
    Other(u64),
}

impl JpegSegment {
    fn of(segment: &[u8]) -> Option<Self> {
        const EIGHT_BITS: u8 = 8;
        let &[0xFF, marker, high, low, depth, h1, h0, w1, w0] = segment.first_chunk::<9>()? else {
            return None;
        };
        match marker {
            0xC0..=0xC2 if depth == EIGHT_BITS => {
                let size = (
                    u32::from(u16::from_be_bytes([w1, w0])),
                    u32::from(u16::from_be_bytes([h1, h0])),
                );
                (size.0 > 0 && size.1 > 0).then_some(Self::Frame(size))
            }
            0xC4 | 0xDB | 0xDD | 0xE0..=0xEF | 0xFE => {
                Some(Self::Other(2 + u64::from(u16::from_be_bytes([high, low]))))
            }
            _ => None,
        }
    }
}

fn jpeg_len(bytes: &[u8]) -> Option<usize> {
    const START_OF_SCAN: u8 = 0xDA;
    const END_OF_IMAGE: u8 = 0xD9;
    let mut at = 2;
    loop {
        let &[0xFF, marker] = bytes.get(at..)?.first_chunk()? else {
            return None;
        };
        at += 2;
        match marker {
            END_OF_IMAGE => return Some(at),
            0xC0..=0xCF | START_OF_SCAN..=0xDD | 0xE0..=0xEF | 0xFE => {
                at += usize::from(u16::from_be_bytes(*bytes.get(at..)?.first_chunk()?));
            }
            _ => return None,
        }
        if marker == START_OF_SCAN {
            at += bytes
                .get(at..)?
                .windows(2)
                .position(|pair| pair[0] == 0xFF && !matches!(pair[1], 0 | 0xD0..=0xD7 | 0xFF))?;
        }
    }
}

fn orientation_inside(jpeg: &[u8]) -> Option<Orientation> {
    crate::metadata::jpeg_exif(jpeg).and_then(|exif| Orientation::from_exif_chunk(&exif))
}

fn turned(jpeg: &[u8], turn: Orientation) -> Vec<u8> {
    let mut exif =
        *b"\xFF\xE1\0\x22Exif\0\0MM\0\x2A\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\0\0\0\0\0\0\0";
    exif[29] = turn.to_exif();
    let mut after_its_own_exif = 2;
    while let Some(JpegSegment::Other(len)) =
        jpeg.get(after_its_own_exif..).and_then(JpegSegment::of)
        && let Ok(len) = usize::try_from(len)
        && after_its_own_exif + len <= jpeg.len()
    {
        after_its_own_exif += len;
    }
    let (before, rest) = jpeg.split_at(after_its_own_exif);
    [before, &exif, rest].concat()
}

fn big_u32(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(*bytes.first_chunk()?))
}

#[cfg(test)]
pub(crate) mod fixtures {
    use std::io::Cursor;

    use image::{DynamicImage, ImageFormat, Rgb, RgbImage};

    pub(crate) type Entry = (u16, u16, u32, u32);

    pub(crate) const TURNED_RIGHT: u32 = 6;

    pub(crate) fn red_then_blue(width: u32, height: u32) -> Vec<u8> {
        let picture = RgbImage::from_fn(width, height, |x, _| {
            Rgb(if x < width / 2 {
                [220, 20, 20]
            } else {
                [20, 20, 220]
            })
        });
        let mut jpeg = Cursor::new(Vec::new());
        DynamicImage::from(picture)
            .write_to(&mut jpeg, ImageFormat::Jpeg)
            .unwrap();
        jpeg.into_inner()
    }

    pub(crate) fn directory(entries: &[Entry], next: u32) -> Vec<u8> {
        let mut bytes = u16::try_from(entries.len()).unwrap().to_le_bytes().to_vec();
        for &(tag, ty, count, value) in entries {
            bytes.extend(tag.to_le_bytes());
            bytes.extend(ty.to_le_bytes());
            bytes.extend(count.to_le_bytes());
            bytes.extend(value.to_le_bytes());
        }
        bytes.extend(next.to_le_bytes());
        bytes
    }

    pub(crate) fn place(parts: &mut Vec<u8>, at: usize, bytes: &[u8]) {
        if parts.len() < at + bytes.len() {
            parts.resize(at + bytes.len(), 0);
        }
        parts[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn len(bytes: &[u8]) -> u32 {
        u32::try_from(bytes.len()).unwrap()
    }

    pub(crate) fn nikon(large: &[u8], small: &[u8]) -> Vec<u8> {
        let mut file = b"II*\0\x08\0\0\0".to_vec();
        let main = [
            (0x010F, 2, 6, 300),
            (0x0110, 2, 11, 320),
            (0x0112, 3, 1, TURNED_RIGHT),
            (0x014A, 4, 2, 200),
            (0x8769, 4, 1, 400),
        ];
        place(&mut file, 8, &directory(&main, 0));
        place(
            &mut file,
            200,
            &[&500_u32.to_le_bytes()[..], &600_u32.to_le_bytes()].concat(),
        );
        place(&mut file, 300, b"NIKON\0");
        place(&mut file, 320, b"NIKON D850\0");
        place(&mut file, 400, &directory(&[(0x8827, 3, 1, 640)], 0));
        let small_at = 1000 + len(large);
        let in_a_strip = [
            (0x0103, 3, 1, 7),
            (0x0111, 4, 1, small_at),
            (0x0117, 4, 1, len(small)),
        ];
        place(&mut file, 500, &directory(&in_a_strip, 0));
        let as_a_jpeg = [(0x0201, 4, 1, 1000), (0x0202, 4, 1, len(large))];
        place(&mut file, 600, &directory(&as_a_jpeg, 0));
        place(&mut file, 1000, &[large, small].concat());
        file
    }

    pub(crate) fn boxed(kind: [u8; 4], body: &[u8]) -> Vec<u8> {
        [&(len(body) + 8).to_be_bytes()[..], &kind, body].concat()
    }

    pub(crate) fn canon(full: &[u8], preview: &[u8]) -> Vec<u8> {
        let tiff = |entries: &[Entry], text: &[u8]| {
            let mut block = b"II*\0\x08\0\0\0".to_vec();
            place(&mut block, 8, &directory(entries, 0));
            place(&mut block, 100, text);
            block
        };
        let main = [(0x0110, 2, 13, 100), (0x0112, 3, 1, TURNED_RIGHT)];
        let blocks = [
            &[0_u8; 16][..],
            &boxed(*b"CMT1", &tiff(&main, b"Canon EOS R6\0")),
            &boxed(*b"CMT2", &tiff(&[(0x8827, 3, 1, 800)], b"")),
        ]
        .concat();
        let track = |start: u64| {
            let sizes = [&[0_u8; 11][..], &[1], &len(full).to_be_bytes()].concat();
            let starts = [&[0, 0, 0, 0, 0, 0, 0, 1][..], &start.to_be_bytes()].concat();
            let table = [boxed(*b"stsz", &sizes), boxed(*b"co64", &starts)].concat();
            let media = boxed(*b"mdia", &boxed(*b"minf", &boxed(*b"stbl", &table)));
            boxed(*b"trak", &media)
        };
        let before = |start: u64| {
            let movie = [boxed(*b"uuid", &blocks), track(start)].concat();
            let preview = [
                &[0_u8; 24][..],
                &boxed(*b"PRVW", &[&[0; 16], preview].concat()),
            ]
            .concat();
            [
                boxed(*b"ftyp", b"crx \0\0\0\x01crx isom"),
                boxed(*b"moov", &movie),
                boxed(*b"uuid", &preview),
            ]
            .concat()
        };
        let start = before(0).len() as u64 + 8;
        [before(start), boxed(*b"mdat", full)].concat()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::fixtures::{canon, directory, nikon, place, red_then_blue};
    use super::*;
    use crate::stage::picture::{STAGE_PIXEL_BYTES, decode_whole};

    fn preview_of(file: &[u8]) -> Option<Preview> {
        preview(Cursor::new(file)).unwrap()
    }

    fn shown(file: &[u8]) -> ((u32, u32), image::RgbImage) {
        let found = preview_of(file).unwrap();
        let picture = decode_whole(&found.jpeg, STAGE_PIXEL_BYTES).unwrap();
        (found.size, picture.into_rgb8())
    }

    fn assert_turned_right(file: &[u8], size: (u32, u32)) {
        let (told, picture) = shown(file);
        assert_eq!(told, size);
        assert_eq!(picture.dimensions(), size);
        let (top, bottom) = (picture.get_pixel(5, 5), picture.get_pixel(5, size.1 - 5));
        assert!(top[0] > 150 && bottom[2] > 150, "{top:?} {bottom:?}");
    }

    #[test]
    fn the_largest_preview_shows_turned_as_the_camera_was() {
        let (large, small) = (red_then_blue(160, 80), red_then_blue(32, 16));
        assert_turned_right(&nikon(&large, &small), (80, 160));
        assert_turned_right(&nikon(&small, &large), (80, 160));
        assert_turned_right(&canon(&large, &small), (80, 160));
        assert_turned_right(&canon(&small, &large), (80, 160));
    }

    #[test]
    fn a_canon_file_cut_short_keeps_its_smaller_preview() {
        let (large, small) = (red_then_blue(160, 80), red_then_blue(32, 16));
        let file = canon(&large, &small);
        assert_turned_right(&file[..file.len() - 1], (16, 32));
    }

    #[test]
    fn the_sensor_data_is_never_the_preview() {
        const LOSSLESS: u8 = 0xC3;
        let mut sensor = red_then_blue(160, 80);
        let frame = sensor.windows(2).position(|at| at == [0xFF, 0xC0]).unwrap();
        sensor[frame + 1] = LOSSLESS;
        let file = nikon(&sensor, &red_then_blue(32, 16));
        assert_turned_right(&file, (16, 32));
        assert!(preview_of(&nikon(&sensor, &sensor)).is_none());
    }

    #[test]
    fn a_preview_that_knows_its_turn_is_not_turned_again() {
        let upright = turned(&red_then_blue(160, 80), Orientation::NoTransforms);
        let (size, picture) = shown(&nikon(&upright, &red_then_blue(32, 16)));
        assert_eq!((size, picture.dimensions()), ((160, 80), (160, 80)));
    }

    #[test]
    fn a_preview_whose_own_exif_names_no_turn_is_turned() {
        let mut preview = turned(&red_then_blue(160, 80), Orientation::NoTransforms);
        let orientation = preview.windows(2).position(|tag| tag == [0x01, 0x12]);
        preview[orientation.unwrap() + 1] = 0x31;
        assert_turned_right(&nikon(&preview, &red_then_blue(32, 16)), (80, 160));
    }

    #[test]
    fn a_fuji_file_points_to_its_preview() {
        let jpeg = turned(&red_then_blue(160, 80), Orientation::Rotate90);
        let mut file = b"FUJIFILMCCD-RAW 0201".to_vec();
        place(&mut file, 84, &148_u32.to_be_bytes());
        let len = u32::try_from(jpeg.len()).unwrap();
        place(&mut file, 88, &len.to_be_bytes());
        place(&mut file, 148, &jpeg);
        assert_turned_right(&file, (80, 160));
        assert!(matches!(
            camera(Cursor::new(&file)),
            Some(Camera::InPreview)
        ));
    }

    #[test]
    fn a_panasonic_file_holds_its_preview_in_one_entry() {
        let jpeg = red_then_blue(160, 80);
        let mut file = b"IIU\0\x18\0\0\0".to_vec();
        let len = u32::try_from(jpeg.len()).unwrap();
        let entries = [(0x002E, 7, len, 512), (0x0112, 3, 1, 6)];
        place(&mut file, 24, &directory(&entries, 0));
        place(&mut file, 512, &jpeg);
        assert_turned_right(&file, (80, 160));
    }

    #[test]
    fn a_preview_only_the_maker_note_knows_is_searched_for() {
        let mut file = b"IIRO\x08\0\0\0".to_vec();
        place(&mut file, 8, &directory(&[(0x0112, 3, 1, 6)], 0));
        place(&mut file, 700, &red_then_blue(32, 16));
        place(&mut file, 3000, &[0xFF, 0xD8, 0xFF, 0xDA, 0, 2, 1, 2, 3]);
        place(&mut file, 5000, &red_then_blue(160, 80));
        file.resize(file.len() + 999, 0xAA);
        assert_turned_right(&file, (80, 160));
    }

    #[test]
    fn directories_that_point_at_each_other_end() {
        let mut file = b"II*\0\x08\0\0\0".to_vec();
        place(&mut file, 8, &directory(&[(0x014A, 4, 1, 100)], 100));
        place(&mut file, 100, &directory(&[(0x014A, 4, 1, 8)], 100));
        assert!(preview_of(&file).is_none());
    }

    #[test]
    fn a_damaged_file_has_a_whole_preview_or_none() {
        let (large, small) = (red_then_blue(160, 80), red_then_blue(32, 16));
        for file in [nikon(&large, &small), canon(&large, &small)] {
            for len in (0..file.len()).step_by(13) {
                drop(preview_of(&file[..len]));
            }
            for at in 0..file.len().min(1200) {
                for value in [0, 1, 0x7F, 0xFF] {
                    let mut damaged = file.clone();
                    damaged[at] = value;
                    drop(preview_of(&damaged));
                    drop(camera(Cursor::new(&damaged)));
                }
            }
        }
    }

    #[test]
    fn a_read_that_fails_is_told_apart_from_a_file_with_no_preview() {
        struct Unplugged(Cursor<Vec<u8>>);
        impl Read for Unplugged {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                if self.0.position() >= 1000 {
                    return Err(io::ErrorKind::NotConnected.into());
                }
                self.0.read(buffer)
            }
        }
        impl Seek for Unplugged {
            fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
                self.0.seek(to)
            }
        }
        let file = nikon(&red_then_blue(160, 80), &red_then_blue(32, 16));
        let failed = preview(Unplugged(Cursor::new(file))).err().unwrap();
        assert_eq!(failed.kind(), io::ErrorKind::NotConnected);
        assert!(preview_of(b"II*\0\x08\0\0\0").is_none());
    }
}
