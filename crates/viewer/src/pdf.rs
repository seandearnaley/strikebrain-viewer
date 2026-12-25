mod document;
mod helper;
mod links;
#[cfg(test)]
#[path = "../tests/support/pdf.rs"]
mod support;
mod wire;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

pub(crate) use document::{Document, Refused, first_page};
pub(crate) use wire::{Drawn, Link, PageSize, Target, Tile};

pub const DRAW_PDF_PAGES: &str = "--draw-pdf-pages";

pub(crate) const DOCUMENT_LIMIT: u64 = 512 * 1024 * 1024;

const LONGEST_DRAW: Duration = Duration::from_secs(10);

pub fn draw_pdf_pages() -> ExitCode {
    helper::run()
}

pub fn draw_pdf_pages_with(program: PathBuf) {
    document::use_program(program);
}
