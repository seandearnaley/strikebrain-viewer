use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;

use gpui_kit::SharedString;

const SEPARATORS: [u8; 3] = *b"\t;,";
const SAMPLED_ROWS: usize = 200;
const MAX_COLUMNS: usize = 1_000;
const LONGEST_MEASURED: usize = 200;
const MEASURED_CELLS: usize = 4;

pub(in crate::stage) fn is_table(path: &Path) -> bool {
    path.extension().is_some_and(|extension| {
        ["csv", "tsv"]
            .iter()
            .any(|table| extension.eq_ignore_ascii_case(table))
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Cells {
    text: SharedString,
    ends: Vec<u32>,
    rows: Vec<Row>,
    columns: Vec<Column>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Row {
    start: u32,
    first: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Column {
    pub(super) widest: Vec<usize>,
    pub(super) numeric: bool,
}

#[derive(Default)]
struct Scan {
    ends: Vec<u32>,
    rows: Vec<Row>,
}

impl Cells {
    pub(in crate::stage) fn parse(text: &SharedString) -> Option<Self> {
        let separator = separator(text)?;
        let Scan { ends, rows } = Scan::of(text, separator, usize::MAX)?;
        let mut cells = Self {
            text: text.clone(),
            ends,
            rows,
            columns: Vec::new(),
        };
        let columns = (0..cells.rows.len())
            .map(|row| cells.fields(row).len())
            .max()?;
        if columns > MAX_COLUMNS {
            return None;
        }
        cells.columns = cells.measured(columns);
        Some(cells)
    }

    pub(in crate::stage) fn text(&self) -> &SharedString {
        &self.text
    }

    pub(in crate::stage) fn bytes(&self) -> usize {
        size_of_val(self.ends.as_slice())
            + size_of_val(self.rows.as_slice())
            + size_of_val(self.columns.as_slice())
    }

    pub(super) fn columns(&self) -> &[Column] {
        &self.columns
    }

    pub(super) fn rows(&self) -> usize {
        self.rows.len()
    }

    pub(super) fn cell(&self, row: usize, column: usize) -> Cow<'_, str> {
        let fields = self.fields(row);
        let field = fields.start + column;
        if field >= fields.end {
            return Cow::Borrowed("");
        }
        unquoted(self.text.get(self.field(row, field)).unwrap_or_default())
    }

    pub(super) fn cell_at(&self, offset: usize) -> Option<(usize, usize)> {
        let row = self
            .rows
            .partition_point(|row| at(row.start) <= offset)
            .checked_sub(1)?;
        let fields = self.fields(row);
        let column = self.ends[fields.clone()].partition_point(|&end| at(end) < offset);
        Some((row, column.min(fields.len() - 1)))
    }

    pub(super) fn find(&self, is_match: impl Fn(&str) -> bool) -> Vec<(usize, usize)> {
        let mut found = Vec::new();
        for row in 0..self.rows.len() {
            for column in 0..self.fields(row).len() {
                if is_match(&self.cell(row, column)) {
                    found.push((row, column));
                }
            }
        }
        found
    }

    fn fields(&self, row: usize) -> Range<usize> {
        let end = self
            .rows
            .get(row + 1)
            .map_or(self.ends.len(), |next| at(next.first));
        at(self.rows[row].first)..end
    }

    fn field(&self, row: usize, field: usize) -> Range<usize> {
        let row = self.rows[row];
        let start = if field == at(row.first) {
            at(row.start)
        } else {
            at(self.ends[field - 1]) + 1
        };
        start..at(self.ends[field])
    }

    fn measured(&self, columns: usize) -> Vec<Column> {
        let mut seen = vec![Seen::default(); columns];
        for row in 1..self.rows.len() {
            for (column, seen) in seen.iter_mut().enumerate().take(self.fields(row).len()) {
                let cell = self.cell(row, column);
                seen.widen(row, estimated_width(&cell), |held| {
                    self.cell(held, column) == cell
                });
                if !is_blank(&cell) {
                    seen.filled += 1;
                    seen.numbers += usize::from(is_number(&cell));
                }
            }
        }
        seen.into_iter()
            .map(|seen| Column {
                widest: seen.widest.into_iter().map(|(_, row)| row).collect(),
                numeric: seen.numbers > 0 && seen.numbers * 10 >= seen.filled * 9,
            })
            .collect()
    }
}

#[derive(Clone, Default)]
struct Seen {
    widest: Vec<(usize, usize)>,
    filled: usize,
    numbers: usize,
}

impl Seen {
    fn widen(&mut self, row: usize, width: usize, same: impl Fn(usize) -> bool) {
        let full = self.widest.len() == MEASURED_CELLS;
        if width == 0
            || (full && self.widest.last().is_some_and(|&(held, _)| held >= width))
            || self
                .widest
                .iter()
                .any(|&(held, row)| held == width && same(row))
        {
            return;
        }
        if full {
            self.widest.pop();
        }
        let place = self.widest.partition_point(|&(held, _)| held >= width);
        self.widest.insert(place, (width, row));
    }
}

fn estimated_width(cell: &str) -> usize {
    cell.chars()
        .take(LONGEST_MEASURED)
        .map(|c| match c {
            'm' | 'w' | 'M' | 'W' | '%' | '@' => 8,
            'i' | 'j' | 'l' | 'f' | 't' | 'r' | 'I' | ' '..='/' | ':' | ';' | '|' => 3,
            'A'..='Z' => 6,
            c if c.is_ascii() => 5,
            '\u{1100}'.. => 9,
            _ => 6,
        })
        .sum()
}

impl Scan {
    fn of(text: &str, separator: u8, most_rows: usize) -> Option<Self> {
        let bytes = text.as_bytes();
        let position = |at: usize| u32::try_from(at).ok();
        let mut scan = Self::default();
        let mut at = if text.starts_with('\u{FEFF}') { 3 } else { 0 };
        while at < bytes.len() && scan.rows.len() < most_rows {
            let row = Row {
                start: position(at)?,
                first: position(scan.ends.len())?,
            };
            let start = at;
            loop {
                if bytes.get(at) == Some(&b'"') {
                    at = after_quotes(bytes, at + 1)?;
                }
                let rest = &bytes[at..];
                at += rest
                    .iter()
                    .position(|&byte| byte == separator || byte == b'\n' || byte == b'\r')
                    .unwrap_or(rest.len());
                scan.ends.push(position(at)?);
                if bytes.get(at) != Some(&separator) {
                    break;
                }
                at += 1;
            }
            if at == start {
                scan.ends.pop();
            } else {
                scan.rows.push(row);
            }
            at += if bytes[at..].starts_with(b"\r\n") {
                2
            } else {
                1
            };
        }
        Some(scan)
    }
}

fn at(offset: u32) -> usize {
    offset as usize
}

fn after_quotes(bytes: &[u8], mut at: usize) -> Option<usize> {
    loop {
        at += bytes.get(at..)?.iter().position(|&byte| byte == b'"')? + 1;
        if bytes.get(at) != Some(&b'"') {
            return Some(at);
        }
        at += 1;
    }
}

fn separator(text: &str) -> Option<u8> {
    let mut best = None;
    for separator in SEPARATORS {
        let fit = Scan::of(text, separator, SAMPLED_ROWS).and_then(|scan| fit(&scan));
        if fit.is_some() && best.is_none_or(|(held, _)| fit > held) {
            best = Some((fit, separator));
        }
    }
    best.map(|(_, separator)| separator)
}

fn fit(scan: &Scan) -> Option<(bool, usize)> {
    let starts = scan.rows.iter().map(|row| at(row.first));
    let ends = starts.clone().skip(1).chain([scan.ends.len()]);
    let widths: Vec<usize> = starts.zip(ends).map(|(start, end)| end - start).collect();
    let mut counts = HashMap::new();
    for &width in &widths {
        *counts.entry(width).or_insert(0_usize) += 1;
    }
    let (width, count) = counts
        .into_iter()
        .max_by_key(|&(width, count)| (count, width))?;
    let share = count * 100 / widths.len();
    (width > 1 && share >= 50).then(|| (widths.first() == Some(&width), share))
}

fn unquoted(field: &str) -> Cow<'_, str> {
    let Some(mut rest) = field.strip_prefix('"') else {
        return Cow::Borrowed(field);
    };
    if let Some(plain) = rest.strip_suffix('"').filter(|plain| !plain.contains('"')) {
        return Cow::Borrowed(plain);
    }
    let mut cell = String::with_capacity(rest.len());
    while let Some((before, after)) = rest.split_once('"') {
        cell.push_str(before);
        rest = after;
        let Some(after) = after.strip_prefix('"') else {
            break;
        };
        cell.push('"');
        rest = after;
    }
    cell.push_str(rest);
    Cow::Owned(cell)
}

fn is_blank(cell: &str) -> bool {
    let cell = cell.trim();
    ["", "-", "na", "n/a", "nan", "null", "none"]
        .iter()
        .any(|blank| cell.eq_ignore_ascii_case(blank))
}

fn is_number(cell: &str) -> bool {
    const CURRENCIES: [char; 4] = ['$', '€', '£', '¥'];
    let cell = cell.trim().trim_end_matches('%').trim_end();
    let cell = cell.strip_prefix(['-', '+', '−']).unwrap_or(cell);
    let cell = cell
        .trim_start_matches(CURRENCIES)
        .trim_end_matches(CURRENCIES)
        .trim();
    let (digits, exponent) = cell.split_once(['e', 'E']).unwrap_or((cell, "0"));
    let exponent = exponent.strip_prefix(['-', '+']).unwrap_or(exponent);
    let all_digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    all_digits(exponent)
        && digits.bytes().any(|byte| byte.is_ascii_digit())
        && digits
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'.' | b',' | b' '))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Option<Cells> {
        Cells::parse(&text.to_owned().into())
    }

    fn grid(text: &str) -> Vec<Vec<String>> {
        let cells = parse(text).expect("a table");
        (0..cells.rows())
            .map(|row| {
                (0..cells.fields(row).len())
                    .map(|column| cells.cell(row, column).into_owned())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn rows_and_fields_are_told_apart_with_and_without_quotes() {
        assert_eq!(
            grid("name,note\r\nAda,\"one, two\"\r\n\"B \"\"Bo\"\" C\",\"two\nlines\"\r\n"),
            [
                ["name", "note"],
                ["Ada", "one, two"],
                ["B \"Bo\" C", "two\nlines"]
            ]
        );
        assert_eq!(
            grid("\u{FEFF}a,b\n\n5\" pipe,\"x\"y\n\"\",\n"),
            [["a", "b"], ["5\" pipe", "xy"], ["", ""]]
        );
        assert_eq!(grid("a\tb\n1\t2"), [["a", "b"], ["1", "2"]]);
    }

    #[test]
    fn the_separator_is_the_one_the_header_and_rows_agree_on() {
        assert_eq!(
            grid("city;rent\nOslo;1,5\nBonn;2,5\n"),
            [["city", "rent"], ["Oslo", "1,5"], ["Bonn", "2,5"]]
        );
        assert_eq!(
            grid("a,b\n1;1,2\n2;2,3\n"),
            [["a", "b"], ["1;1", "2"], ["2;2", "3"]]
        );
        assert_eq!(
            grid("Sales for 2026\nregion,total\nnorth,4\nsouth,5\n")[1],
            ["region", "total"]
        );
    }

    #[test]
    fn uneven_rows_keep_their_fields_and_short_ones_end_blank() {
        let cells = parse("a,b,c\n1,2,3\n4\n5,6,7,8\n").unwrap();
        assert_eq!((cells.rows(), cells.columns().len()), (4, 4));
        assert_eq!(cells.cell(2, 0), "4");
        assert_eq!(cells.cell(2, 2), "");
        assert_eq!(cells.cell(3, 3), "8");
        assert_eq!(cells.cell(0, 3), "");
    }

    #[test]
    fn what_does_not_parse_as_a_table_is_none() {
        let wide = format!("{}\n", ",".repeat(MAX_COLUMNS));
        for text in [
            "",
            "\n\n",
            "one column\nonly\n",
            "a,b\n\"never closed,1\n",
            "Dear all,\nno table here\nat all\nregards\n",
            wide.as_str(),
        ] {
            assert_eq!(parse(text), None, "{text:.40}");
        }
    }

    #[test]
    fn an_offset_in_the_text_finds_its_cell() {
        let text = "ab,cd\nef,\"g,h\"\n";
        let cells = parse(text).unwrap();
        for (found, cell) in [
            ("ab", (0, 0)),
            ("cd", (0, 1)),
            ("ef", (1, 0)),
            ("h", (1, 1)),
        ] {
            assert_eq!(cells.cell_at(text.find(found).unwrap()), Some(cell));
        }
        assert_eq!(cells.cell_at(text.len() + 9), Some((1, 1)));
        assert_eq!(cells.find(|cell| cell.contains('g')), [(1, 1)]);
    }

    #[test]
    fn a_column_knows_its_widest_cells_and_whether_it_holds_numbers() {
        let cells =
            parse("id,price,day,mixed\n1,$4.50,x,1\n1,-3.5e-2,2026-12-25,a\n22,12%,2026-12-26,7\n")
                .unwrap();
        let numeric: Vec<bool> = cells
            .columns()
            .iter()
            .map(|column| column.numeric)
            .collect();
        assert_eq!(numeric, [true, true, false, false]);
        for number in ["7", "-1,204.50", "€3", "3 €", "12 %", "6.02e23", "−4"] {
            assert!(is_number(number), "{number}");
        }
        for other in ["", "e5", "2026-12-25", "10:30", "1a", "v1.2", "."] {
            assert!(!is_number(other), "{other}");
        }
        let cells = parse("four,b\n1000,ill lit\n22,Wow Mom\n1000,x\nN/A,Wow Mom\n").unwrap();
        assert_eq!(
            cells.columns(),
            [
                Column {
                    widest: vec![1, 4, 2],
                    numeric: true
                },
                Column {
                    widest: vec![2, 1, 3],
                    numeric: false
                }
            ]
        );
    }
}
