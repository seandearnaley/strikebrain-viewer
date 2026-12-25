use std::io::{self, Read, Write};

pub(super) const MOST_PAGES: u32 = 20_000;
pub(super) const LARGEST_TILE: u32 = 4096;
const LONGEST_SIDE: f32 = 20_000.;
const LARGEST_PAGE: u32 = 1 << 20;
const MOST_LINKS: u32 = 1_000;
const LONGEST_ADDRESS: u32 = 2_048;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PageSize {
    pub(crate) width: f32,
    pub(crate) height: f32,
}

impl PageSize {
    pub(super) fn new(width: f32, height: f32) -> Self {
        let side = |side: f32| {
            if side.is_finite() {
                side.clamp(1., LONGEST_SIDE)
            } else {
                1.
            }
        };
        Self {
            width: side(width),
            height: side(height),
        }
    }

    pub(super) fn fitted(self, (width, height): (u32, u32)) -> Tile {
        let scale = (f64::from(width) / f64::from(self.width))
            .min(f64::from(height) / f64::from(self.height));
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a side of the box at most, and never less than a pixel"
        )]
        let side = |side: f32, most: u32| {
            ((f64::from(side) * scale).round() as u32).clamp(1, most.clamp(1, LARGEST_TILE))
        };
        let (width, height) = (side(self.width, width), side(self.height, height));
        Tile {
            page: 0,
            page_width: width,
            page_height: height,
            left: 0,
            top: 0,
            width,
            height,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Opened {
    Pages(Vec<PageSize>),
    PasswordProtected,
    Damaged,
    TooLong,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Tile {
    pub(crate) page: u32,
    pub(crate) page_width: u32,
    pub(crate) page_height: u32,
    pub(crate) left: u32,
    pub(crate) top: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl Tile {
    fn is_drawable(self) -> bool {
        let within = |start: u32, len: u32, whole: u32| {
            (1..=LARGEST_TILE).contains(&len)
                && whole <= LARGEST_PAGE
                && start.checked_add(len).is_some_and(|end| end <= whole)
        };
        within(self.left, self.width, self.page_width)
            && within(self.top, self.height, self.page_height)
    }

    pub(super) fn bytes(self) -> usize {
        self.width as usize * self.height as usize * 4
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Target {
    Address(String),
    Page { page: u32, down: f32 },
}

impl Link {
    pub(crate) const fn bytes(&self) -> usize {
        size_of::<Self>()
            + match &self.target {
                Target::Address(address) => address.len(),
                Target::Page { .. } => 0,
            }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Link {
    pub(crate) left: f32,
    pub(crate) top: f32,
    pub(crate) right: f32,
    pub(crate) bottom: f32,
    pub(crate) target: Target,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Drawn {
    pub(crate) bgra: Vec<u8>,
    pub(crate) links: Vec<Link>,
}

fn invalid(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

fn put(output: &mut impl Write, number: u32) -> io::Result<()> {
    output.write_all(&number.to_le_bytes())
}

fn take(input: &mut impl Read) -> io::Result<u32> {
    let mut bytes = [0; 4];
    input.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

fn take_share(input: &mut impl Read) -> io::Result<f32> {
    let share = f32::from_bits(take(input)?);
    if share.is_finite() {
        Ok(share.clamp(0., 1.))
    } else {
        Err(invalid("a place outside the page"))
    }
}

pub(super) fn put_document(
    output: &mut impl Write,
    document: &mut impl Read,
    len: u64,
    stopped: impl Fn() -> bool,
) -> io::Result<()> {
    output.write_all(&len.to_le_bytes())?;
    let mut left = len;
    let mut chunk = vec![0; 1 << 20];
    while left > 0 {
        if stopped() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let wanted = usize::try_from(left).map_or(chunk.len(), |left| left.min(chunk.len()));
        let chunk = &mut chunk[..wanted];
        document.read_exact(chunk)?;
        output.write_all(chunk)?;
        left -= wanted as u64;
    }
    output.flush()
}

pub(super) fn take_document(input: &mut impl Read, limit: u64) -> io::Result<Vec<u8>> {
    let mut len = [0; 8];
    input.read_exact(&mut len)?;
    let len = u64::from_le_bytes(len);
    if len > limit {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    let mut document = Vec::new();
    input.take(len).read_to_end(&mut document)?;
    if document.len() as u64 == len {
        Ok(document)
    } else {
        Err(io::ErrorKind::UnexpectedEof.into())
    }
}

pub(super) fn put_opened(output: &mut impl Write, opened: &Opened) -> io::Result<()> {
    match opened {
        Opened::Pages(pages) => {
            put(output, 0)?;
            put(output, u32::try_from(pages.len()).unwrap_or(u32::MAX))?;
            for page in pages {
                put(output, page.width.to_bits())?;
                put(output, page.height.to_bits())?;
            }
        }
        Opened::PasswordProtected => put(output, 1)?,
        Opened::Damaged => put(output, 2)?,
        Opened::TooLong => put(output, 3)?,
    }
    output.flush()
}

pub(super) fn take_opened(input: &mut impl Read) -> io::Result<Opened> {
    Ok(match take(input)? {
        0 => {
            let count = take(input)?;
            if count == 0 || count > MOST_PAGES {
                return Err(invalid("an impossible number of pages"));
            }
            let mut pages = Vec::new();
            for _ in 0..count {
                let width = f32::from_bits(take(input)?);
                pages.push(PageSize::new(width, f32::from_bits(take(input)?)));
            }
            Opened::Pages(pages)
        }
        1 => Opened::PasswordProtected,
        2 => Opened::Damaged,
        3 => Opened::TooLong,
        _ => return Err(invalid("an unknown answer")),
    })
}

pub(super) fn put_tile(output: &mut impl Write, tile: Tile) -> io::Result<()> {
    for number in [
        tile.page,
        tile.page_width,
        tile.page_height,
        tile.left,
        tile.top,
        tile.width,
        tile.height,
    ] {
        put(output, number)?;
    }
    output.flush()
}

pub(super) fn take_tile(input: &mut impl Read) -> io::Result<Tile> {
    let tile = Tile {
        page: take(input)?,
        page_width: take(input)?,
        page_height: take(input)?,
        left: take(input)?,
        top: take(input)?,
        width: take(input)?,
        height: take(input)?,
    };
    if tile.is_drawable() {
        Ok(tile)
    } else {
        Err(invalid("a tile outside its page"))
    }
}

pub(super) fn put_drawn(output: &mut impl Write, drawn: &Drawn) -> io::Result<()> {
    let fits = |link: &&Link| match &link.target {
        Target::Address(address) => address.len() <= LONGEST_ADDRESS as usize,
        Target::Page { .. } => true,
    };
    let links: Vec<&Link> = drawn
        .links
        .iter()
        .filter(fits)
        .take(MOST_LINKS as usize)
        .collect();
    put(output, u32::try_from(links.len()).unwrap_or(u32::MAX))?;
    for link in links {
        for edge in [link.left, link.top, link.right, link.bottom] {
            put(output, edge.to_bits())?;
        }
        match &link.target {
            Target::Address(address) => {
                put(output, 0)?;
                put(output, u32::try_from(address.len()).unwrap_or(u32::MAX))?;
                output.write_all(address.as_bytes())?;
            }
            Target::Page { page, down } => {
                put(output, 1)?;
                put(output, *page)?;
                put(output, down.to_bits())?;
            }
        }
    }
    output.write_all(&drawn.bgra)?;
    output.flush()
}

pub(super) fn take_drawn(input: &mut impl Read, bytes: usize) -> io::Result<Drawn> {
    let count = take(input)?;
    if count > MOST_LINKS {
        return Err(invalid("too many links"));
    }
    let mut links = Vec::new();
    for _ in 0..count {
        let [left, top, right, bottom] = [
            take_share(input)?,
            take_share(input)?,
            take_share(input)?,
            take_share(input)?,
        ];
        let target = match take(input)? {
            0 => {
                let len = take(input)?;
                if len > LONGEST_ADDRESS {
                    return Err(invalid("too long an address"));
                }
                let mut address = vec![0; len as usize];
                input.read_exact(&mut address)?;
                let address = String::from_utf8(address);
                Target::Address(address.map_err(|_| invalid("an address that is not text"))?)
            }
            1 => Target::Page {
                page: take(input)?,
                down: take_share(input)?,
            },
            _ => return Err(invalid("an unknown link")),
        };
        links.push(Link {
            left,
            top,
            right,
            bottom,
            target,
        });
    }
    let mut bgra = vec![0; bytes];
    input.read_exact(&mut bgra)?;
    Ok(Drawn { bgra, links })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TILE: Tile = Tile {
        page: 7,
        page_width: 5000,
        page_height: 3000,
        left: 4096,
        top: 0,
        width: 904,
        height: 2048,
    };

    fn sent(put: impl FnOnce(&mut Vec<u8>) -> io::Result<()>) -> Vec<u8> {
        let mut bytes = Vec::new();
        put(&mut bytes).expect("write to memory");
        bytes
    }

    fn link(target: Target) -> Link {
        Link {
            left: 0.1,
            top: 0.2,
            right: 0.3,
            bottom: 0.4,
            target,
        }
    }

    #[test]
    fn every_message_arrives_as_it_was_sent() {
        let document = b"a document".to_vec();
        let bytes = sent(|out| put_document(out, &mut document.as_slice(), 10, || false));
        let taken = take_document(&mut bytes.as_slice(), 10).expect("take a document");
        assert_eq!(taken, document);

        for opened in [
            Opened::Pages(vec![PageSize::new(612., 792.), PageSize::new(1., 20_000.)]),
            Opened::PasswordProtected,
            Opened::Damaged,
            Opened::TooLong,
        ] {
            let bytes = sent(|out| put_opened(out, &opened));
            assert_eq!(take_opened(&mut bytes.as_slice()).ok(), Some(opened));
        }

        let bytes = sent(|out| put_tile(out, TILE));
        assert_eq!(take_tile(&mut bytes.as_slice()).ok(), Some(TILE));

        let drawn = Drawn {
            bgra: vec![1, 2, 3, 4],
            links: vec![
                link(Target::Address("https://example.com/é".to_owned())),
                link(Target::Page { page: 3, down: 0.5 }),
            ],
        };
        let bytes = sent(|out| put_drawn(out, &drawn));
        assert_eq!(take_drawn(&mut bytes.as_slice(), 4).ok(), Some(drawn));
    }

    #[test]
    fn a_document_over_the_limit_cut_short_or_stopped_is_refused() {
        let bytes = sent(|out| put_document(out, &mut [0; 10].as_slice(), 10, || false));
        let kind = |bytes: &[u8], limit| {
            let mut bytes = bytes;
            take_document(&mut bytes, limit).map_err(|error| error.kind())
        };
        assert_eq!(kind(&bytes, 9), Err(io::ErrorKind::FileTooLarge));
        assert_eq!(kind(&bytes[..15], 10), Err(io::ErrorKind::UnexpectedEof));
        assert_eq!(
            kind(&u64::MAX.to_le_bytes(), 10),
            Err(io::ErrorKind::FileTooLarge)
        );

        let stopped = put_document(&mut Vec::new(), &mut [0; 10].as_slice(), 10, || true);
        let stopped = stopped.map_err(|error| error.kind());
        assert_eq!(stopped, Err(io::ErrorKind::Interrupted));
        let short = put_document(&mut Vec::new(), &mut [0; 9].as_slice(), 10, || false);
        let short = short.map_err(|error| error.kind());
        assert_eq!(short, Err(io::ErrorKind::UnexpectedEof));
    }

    #[test]
    fn an_answer_that_makes_no_sense_is_refused() {
        let numbers = |numbers: &[u32]| -> Vec<u8> {
            numbers
                .iter()
                .flat_map(|number| number.to_le_bytes())
                .collect()
        };
        for opened in [&[0, 0][..], &[0, MOST_PAGES + 1], &[0, 1, 0], &[4], &[]] {
            assert!(
                take_opened(&mut numbers(opened).as_slice()).is_err(),
                "{opened:?}"
            );
        }
        let nan = f32::NAN.to_bits();
        for drawn in [
            &[MOST_LINKS + 1][..],
            &[1, nan, 0, 0, 0, 1, 0, 0],
            &[1, 0, 0, 0, 0, 0, LONGEST_ADDRESS + 1],
            &[1, 0, 0, 0, 0, 0, 4, u32::MAX],
            &[1, 0, 0, 0, 0, 2],
            &[0],
        ] {
            assert!(
                take_drawn(&mut numbers(drawn).as_slice(), 4).is_err(),
                "{drawn:?}"
            );
        }
        let odd = PageSize::new(f32::NAN, 1e9);
        assert_eq!((odd.width, odd.height), (1., LONGEST_SIDE));
    }

    #[test]
    fn a_tile_stays_inside_its_page_and_its_limits() {
        for tile in [
            Tile { width: 905, ..TILE },
            Tile { width: 0, ..TILE },
            Tile {
                left: u32::MAX,
                ..TILE
            },
            Tile {
                height: LARGEST_TILE + 1,
                page_height: 9000,
                ..TILE
            },
            Tile {
                page_width: LARGEST_PAGE + 1,
                ..TILE
            },
        ] {
            let bytes = sent(|out| put_tile(out, tile));
            assert!(take_tile(&mut bytes.as_slice()).is_err(), "{tile:?}");
        }
    }

    #[test]
    fn links_past_the_limits_are_left_out() {
        let long = "a".repeat(LONGEST_ADDRESS as usize + 1);
        let mut links = vec![link(Target::Address(long))];
        links.resize(
            MOST_LINKS as usize + 9,
            link(Target::Page { page: 0, down: 0. }),
        );
        let bytes = sent(|out| {
            put_drawn(
                out,
                &Drawn {
                    bgra: Vec::new(),
                    links,
                },
            )
        });
        let taken = take_drawn(&mut bytes.as_slice(), 0).expect("take the links");
        assert_eq!(taken.links.len(), MOST_LINKS as usize);
        assert!(
            taken
                .links
                .iter()
                .all(|link| matches!(link.target, Target::Page { .. }))
        );
    }

    #[test]
    fn a_first_page_fits_its_box_whatever_its_shape() {
        let fitted = |width, height| {
            let tile = PageSize::new(width, height).fitted((256, 256));
            assert!(tile.is_drawable());
            (tile.width, tile.height)
        };
        assert_eq!(fitted(612., 792.), (198, 256));
        assert_eq!(fitted(960., 540.), (256, 144));
        assert_eq!(fitted(1., 20_000.), (1, 256));
        assert_eq!(
            PageSize::new(1., 1.).fitted((9000, 9000)).width,
            LARGEST_TILE
        );
    }
}
