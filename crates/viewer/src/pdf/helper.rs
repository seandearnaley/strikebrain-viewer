use std::io::{self, BufReader, BufWriter, Read, Write};
use std::process::ExitCode;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use hayro::hayro_interpret::{InterpreterSettings, TransformExt as _};
use hayro::hayro_syntax::page::Page;
use hayro::hayro_syntax::{DecryptionError, LoadPdfError, Pdf};
use hayro::kurbo::Affine;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::vello_cpu::peniko::ImageAlphaType;
use hayro::vello_cpu::{Pixmap, RasterizerSettings, RenderContext, Resources, TargetInit};
use hayro::{RenderCache, RenderSettings, render_into};

use super::links::Links;
use super::wire::{self, Drawn, MOST_PAGES, Opened, PageSize, Tile};
use super::{DOCUMENT_LIMIT, LONGEST_DRAW};

const MOST_MEMORY: u64 = 1024 * 1024 * 1024;
const MEMORY_CHECK: Duration = Duration::from_millis(10);
const STACK: usize = 64 * 1024 * 1024;

pub(super) fn run() -> ExitCode {
    let serve = || {
        let (guard, watched) = Guard::new();
        thread::Builder::new().spawn(move || watch(&watched))?;
        let mut input = BufReader::new(io::stdin().lock());
        let mut output = BufWriter::new(io::stdout().lock());
        answer(&mut input, &mut output, &guard)
    };
    let served = thread::Builder::new().stack_size(STACK).spawn(serve);
    match served.map(thread::JoinHandle::join) {
        Ok(Ok(Ok(()))) => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    }
}

#[derive(Clone, Copy)]
struct Work {
    since: Instant,
    most_memory: u64,
}

struct Guard(Sender<Option<Work>>);

impl Guard {
    fn new() -> (Self, Receiver<Option<Work>>) {
        let (sender, receiver) = mpsc::channel();
        (Self(sender), receiver)
    }

    fn during<T>(&self, document: usize, work: impl FnOnce() -> T) -> T {
        let started = Work {
            since: Instant::now(),
            most_memory: MOST_MEMORY + document as u64,
        };
        self.0.send(Some(started)).unwrap_or_default();
        let done = work();
        self.0.send(None).unwrap_or_default();
        done
    }
}

fn memory() -> u64 {
    memory_stats::memory_stats().map_or(0, |stats| stats.physical_mem as u64)
}

fn is_past_a_limit(work: Work, memory: u64) -> bool {
    work.since.elapsed() > LONGEST_DRAW || memory > work.most_memory
}

fn watch(watched: &Receiver<Option<Work>>) {
    while let Ok(mut work) = watched.recv() {
        while let Some(current) = work {
            if is_past_a_limit(current, memory()) {
                std::process::exit(1);
            }
            work = match watched.recv_timeout(MEMORY_CHECK) {
                Ok(next) => next,
                Err(RecvTimeoutError::Timeout) => work,
                Err(RecvTimeoutError::Disconnected) => return,
            };
        }
    }
}

fn answer(input: &mut impl Read, output: &mut impl Write, guard: &Guard) -> io::Result<()> {
    let document = wire::take_document(input, DOCUMENT_LIMIT)?;
    let len = document.len();
    let (pdf, opened) = guard.during(len, || open(document));
    wire::put_opened(output, &opened)?;
    let (Some(pdf), Opened::Pages(_)) = (pdf, opened) else {
        return Ok(());
    };
    let (cache, links) = (RenderCache::new(), Links::new(&pdf));
    loop {
        let tile = match wire::take_tile(input) {
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            tile => tile?,
        };
        let page = pdf
            .pages()
            .get(tile.page as usize)
            .ok_or(io::ErrorKind::InvalidInput)?;
        let drawn = guard.during(len, || Drawn {
            bgra: draw(page, tile, &cache),
            links: links.on(page),
        });
        wire::put_drawn(output, &drawn)?;
    }
}

fn open(document: Vec<u8>) -> (Option<Pdf>, Opened) {
    let pdf = match Pdf::new(document) {
        Ok(pdf) => pdf,
        Err(LoadPdfError::Decryption(
            DecryptionError::PasswordProtected | DecryptionError::UnsupportedAlgorithm,
        )) => return (None, Opened::PasswordProtected),
        Err(_) => return (None, Opened::Damaged),
    };
    let sizes: Vec<PageSize> = pdf
        .pages()
        .iter()
        .take(MOST_PAGES as usize + 1)
        .map(|page| {
            let (width, height) = page.render_dimensions();
            PageSize::new(width, height)
        })
        .collect();
    let opened = match sizes.len() {
        0 => Opened::Damaged,
        count if count > MOST_PAGES as usize => Opened::TooLong,
        _ => Opened::Pages(sizes),
    };
    (Some(pdf), opened)
}

fn draw<'a>(page: &'a Page<'a>, tile: Tile, cache: &RenderCache<'a>) -> Vec<u8> {
    let side = |side: u32| u16::try_from(side).expect("a tile's sides are checked as it arrives");
    let (width, height) = page.render_dimensions();
    let transform = Affine::translate((-f64::from(tile.left), -f64::from(tile.top)))
        * Affine::scale_non_uniform(
            f64::from(tile.page_width) / f64::from(width),
            f64::from(tile.page_height) / f64::from(height),
        )
        * page.initial_transform(true).to_kurbo();
    let mut context = RenderContext::new(side(tile.width), side(tile.height));
    render_into(
        page,
        cache,
        &InterpreterSettings::default(),
        &RenderSettings::default(),
        &mut context,
        transform,
    );
    context.flush();
    let mut pixels = Pixmap::new(side(tile.width), side(tile.height));
    let settings = RasterizerSettings {
        target_init: TargetInit::Clear(WHITE),
        ..RasterizerSettings::default()
    };
    context.render_with(&mut pixels, &mut Resources::default(), settings);
    let mut bgra = pixels.take_rgba8(ImageAlphaType::AlphaPremultiplied);
    for pixel in bgra.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    bgra
}

#[cfg(test)]
mod tests {
    use super::super::support::{locked_pdf, pdf_with, plain_pdf};
    use super::super::wire::{Link, Target};
    use super::*;

    const LETTER: Tile = Tile {
        page: 0,
        page_width: 306,
        page_height: 396,
        left: 0,
        top: 0,
        width: 306,
        height: 396,
    };

    fn ask(document: &[u8], tiles: &[Tile]) -> io::Result<(Opened, Vec<Drawn>)> {
        let mut requests = Vec::new();
        let len = document.len() as u64;
        wire::put_document(&mut requests, &mut &*document, len, || false)?;
        for &tile in tiles {
            wire::put_tile(&mut requests, tile)?;
        }
        let (mut answers, (guard, _watched)) = (Vec::new(), Guard::new());
        answer(&mut requests.as_slice(), &mut answers, &guard)?;
        let mut answers = answers.as_slice();
        let opened = wire::take_opened(&mut answers)?;
        let drawn = tiles
            .iter()
            .map(|tile| wire::take_drawn(&mut answers, tile.bytes()))
            .collect::<io::Result<_>>()?;
        Ok((opened, drawn))
    }

    fn pixel(drawn: &Drawn, tile: Tile, x: u32, y: u32) -> &[u8] {
        let at = ((y * tile.width + x) * 4) as usize;
        &drawn.bgra[at..at + 4]
    }

    #[test]
    fn a_page_is_drawn_the_right_way_up_in_blue_green_red_order() {
        let (opened, drawn) = ask(&plain_pdf(2), &[LETTER]).expect("draw a page");
        assert_eq!(opened, Opened::Pages(vec![PageSize::new(612., 792.); 2]));
        assert_eq!(pixel(&drawn[0], LETTER, 60, 60), [255, 0, 0, 255]);
        assert_eq!(pixel(&drawn[0], LETTER, 190, 140), [255, 0, 0, 255]);
        assert_eq!(pixel(&drawn[0], LETTER, 60, 40), [255; 4]);
        assert_eq!(pixel(&drawn[0], LETTER, 60, 330), [255; 4]);
    }

    #[test]
    fn tiles_are_pieces_of_the_same_page() {
        let tile = Tile {
            left: 100,
            top: 90,
            width: 150,
            height: 80,
            ..LETTER
        };
        let (_, drawn) = ask(&plain_pdf(1), &[LETTER, tile]).expect("draw a page and a piece");
        for (x, y) in [(0, 0), (99, 59), (110, 30), (50, 70), (149, 79)] {
            assert_eq!(
                pixel(&drawn[1], tile, x, y),
                pixel(&drawn[0], LETTER, x + tile.left, y + tile.top),
                "{x}, {y}"
            );
        }
    }

    #[test]
    fn a_turned_page_has_its_sides_swapped() {
        let turned = pdf_with("", 1, |_| ("/Rotate 90".to_owned(), String::new()));
        let (opened, _) = ask(&turned, &[]).expect("open a page");
        assert_eq!(opened, Opened::Pages(vec![PageSize::new(792., 612.)]));
    }

    #[test]
    fn a_document_that_cannot_be_shown_says_why() {
        let opened = |document: &[u8]| ask(document, &[]).expect("an answer").0;
        assert_eq!(opened(&locked_pdf()), Opened::PasswordProtected);
        assert_eq!(opened(b""), Opened::Damaged);
        assert_eq!(opened(b"%PDF-1.7\n%%EOF"), Opened::Damaged);
        assert_eq!(opened(&plain_pdf(0)), Opened::Damaged);
    }

    #[test]
    fn a_page_that_is_not_there_ends_the_conversation() {
        let missing = Tile { page: 2, ..LETTER };
        let asked = ask(&plain_pdf(2), &[missing]).map_err(|error| error.kind());
        assert_eq!(asked, Err(io::ErrorKind::InvalidInput));
    }

    #[test]
    fn work_ends_at_its_time_or_its_memory() {
        let (guard, watched) = Guard::new();
        guard.during(5, || ());
        let work = watched.recv().ok().flatten().expect("the work is watched");
        assert_eq!(work.most_memory, MOST_MEMORY + 5);
        assert!(matches!(watched.recv(), Ok(None)));
        assert!(!is_past_a_limit(work, work.most_memory));
        assert!(is_past_a_limit(work, work.most_memory + 1));
        let long_ago = Instant::now().checked_sub(LONGEST_DRAW + MEMORY_CHECK);
        let since = long_ago.expect("the clock started before that");
        assert!(is_past_a_limit(Work { since, ..work }, 0));
        assert!(memory() > 0);
    }

    fn links_with(catalog: &str, page: &str) -> Vec<Link> {
        let document = pdf_with(catalog, 3, |ix| {
            let keys = if ix == 0 {
                page.to_owned()
            } else {
                String::new()
            };
            (keys, String::new())
        });
        let (_, mut drawn) = ask(&document, &[LETTER]).expect("draw a page");
        drawn.remove(0).links
    }

    fn targets(catalog: &str, destination: &str) -> Vec<Target> {
        let annotation = format!("/Annots[<</Subtype/Link/Rect[61.2 79.2 306 396]{destination}>>]");
        let links = links_with(catalog, &annotation);
        links.into_iter().map(|link| link.target).collect()
    }

    #[test]
    fn a_link_covers_its_place_on_the_page_turned_or_not() {
        let link = "/Annots[<</Subtype/Link/Rect[306 396 61.2 79.2]/Dest[1/Fit]>>]";
        for (turn, area) in [
            ("", [0.1, 0.5, 0.5, 0.9]),
            ("/Rotate 90", [0.1, 0.1, 0.5, 0.5]),
        ] {
            let links = links_with("", &format!("{link}{turn}"));
            let found = &links[0];
            let places = [found.left, found.top, found.right, found.bottom];
            for (place, wanted) in places.iter().zip(area) {
                assert!((place - wanted).abs() < 0.001, "{turn}: {places:?}");
            }
        }
    }

    #[test]
    fn a_link_finds_its_page_however_it_is_written() {
        let top = [Target::Page { page: 2, down: 0. }];
        let half = [Target::Page { page: 2, down: 0.5 }];
        assert_eq!(targets("", "/Dest[8 0 R/Fit]"), top);
        assert_eq!(targets("", "/Dest[2/FitH 396]"), half);
        assert_eq!(targets("", "/Dest[8 0 R/FitR 0 0 100 396]"), half);
        assert_eq!(
            targets("", "/A<</S/GoTo/D[8 0 R/XYZ null 396 null]>>"),
            half
        );
        let plain = "/Dests<</there[8 0 R/XYZ 0 396 0]>>";
        assert_eq!(targets(plain, "/Dest/there"), half);
        let tree = "/Names<</Dests<</Kids[<</Names[(there)<</D[8 0 R/FitH 396]>>]>>]>>>>";
        assert_eq!(targets(tree, "/A<</S/GoTo/D(there)>>"), half);
        assert_eq!(
            targets("", "/A<</S/URI/URI(mailto:a@example.com)>>"),
            [Target::Address("mailto:a@example.com".to_owned())]
        );
    }

    #[test]
    fn a_link_to_anything_else_is_no_link() {
        for action in [
            "/A<</S/Launch/F(calc.exe)>>",
            "/A<</S/JavaScript/JS(app.alert)>>",
            "/A<</S/SubmitForm/F(https://example.com)>>",
            "/A<</S/GoToR/F(other.pdf)/D[0/Fit]>>",
            "/Dest[3/Fit]",
            "/Dest[-1/Fit]",
            "/Dest/nowhere",
            "",
        ] {
            assert_eq!(targets("", action), [], "{action}");
        }
    }
}
