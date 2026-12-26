use url::Url;

pub(crate) const MAX_NOTES_BYTES: usize = 64 * 1024;

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

pub(crate) fn is_safe_release_link(url: &str) -> bool {
    Url::parse(url).is_ok_and(|parsed| {
        parsed.scheme().eq_ignore_ascii_case("https")
            && parsed.host_str().is_some_and(|host| !host.is_empty())
            && parsed.username().is_empty()
            && parsed.password().is_none()
    })
}

pub(crate) fn format_published_date(iso: &str) -> Option<String> {
    let date = iso.get(..10)?;
    if let Some(next) = iso.get(10..11)
        && !matches!(next, "T" | "t" | " ")
    {
        return None;
    }
    let bytes = date.as_bytes();
    if bytes.get(4) != Some(&b'-') || bytes.get(7) != Some(&b'-') {
        return None;
    }
    let year: u16 = date.get(0..4)?.parse().ok()?;
    let month: u8 = date.get(5..7)?.parse().ok()?;
    let day: u8 = date.get(8..10)?.parse().ok()?;
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    let max_day = days_in_month(year, month);
    if day == 0 || day > max_day {
        return None;
    }
    let name = MONTHS.get(usize::from(month - 1))?;
    Some(format!("{name} {day}, {year}"))
}

const fn days_in_month(year: u16, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

pub(crate) fn format_release_notes(raw: &str) -> Option<String> {
    let (normalized, truncated) = normalize_and_cap(raw, MAX_NOTES_BYTES);
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut out = String::with_capacity(trimmed.len() + 32);
    let mut fence: Option<(char, usize)> = None;
    for (idx, line) in trimmed.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if let Some((marker, width)) = fence {
            out.push_str(line);
            if is_closing_fence(line, marker, width) {
                fence = None;
            }
            continue;
        }
        if let Some(opening) = opening_fence(line) {
            fence = Some(opening);
            out.push_str(line);
            continue;
        }
        if is_link_reference_definition(line) {
            out.push_str(line);
            continue;
        }
        format_markdown_line(line, &mut out);
    }

    if let Some((marker, width)) = fence {
        out.push('\n');
        for _ in 0..width {
            out.push(marker);
        }
    }

    let formatted = out.trim();
    if formatted.is_empty() {
        return None;
    }
    let mut result = formatted.to_owned();
    if truncated {
        result.push_str("\n\n…");
    }
    Some(result)
}

fn normalize_and_cap(raw: &str, max_bytes: usize) -> (String, bool) {
    let mut out = String::with_capacity(raw.len().min(max_bytes));
    let mut chars = raw.chars().peekable();
    let mut truncated = false;
    while let Some(ch) = chars.next() {
        let normalized = match ch {
            '\r' => {
                let _ = chars.next_if_eq(&'\n');
                '\n'
            }
            '\n' | '\t' => ch,
            c if c.is_control() => continue,
            c => c,
        };
        if out.len().saturating_add(normalized.len_utf8()) > max_bytes {
            truncated = true;
            break;
        }
        out.push(normalized);
    }
    if truncated {
        let cut = out
            .rfind('\n')
            .filter(|&pos| out.len().saturating_sub(pos) <= 512)
            .unwrap_or(out.len());
        out.truncate(cut);
    }
    (out, truncated)
}

fn leading_indent_and_rest(line: &str) -> Option<&str> {
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    if spaces > 3 {
        return None;
    }
    line.get(spaces..)
}

fn opening_fence(line: &str) -> Option<(char, usize)> {
    let rest = leading_indent_and_rest(line)?;
    let marker = rest.chars().next()?;
    if marker != '`' && marker != '~' {
        return None;
    }
    let width = rest.chars().take_while(|&c| c == marker).count();
    if width < 3 {
        return None;
    }
    let info = rest.get(width..)?;
    if marker == '`' && info.contains('`') {
        return None;
    }
    Some((marker, width))
}

fn is_closing_fence(line: &str, marker: char, min_width: usize) -> bool {
    let Some(rest) = leading_indent_and_rest(line) else {
        return false;
    };
    let width = rest.chars().take_while(|&c| c == marker).count();
    if width < min_width {
        return false;
    }
    rest.get(width..)
        .is_some_and(|tail| tail.bytes().all(|b| b == b' ' || b == b'\t'))
}

fn format_markdown_line(line: &str, out: &mut String) {
    let mut rest = line;
    let mut prev_char: Option<char> = None;
    while !rest.is_empty() {
        if rest.starts_with('`') {
            let ticks = rest.bytes().take_while(|&b| b == b'`').count();
            let delimiter = rest.get(..ticks).unwrap_or("`");
            if let Some(after_open) = rest.get(ticks..)
                && let Some(close_rel) = find_closing_ticks(after_open, ticks)
            {
                let span_len = ticks + close_rel + ticks;
                if let Some(span) = rest.get(..span_len) {
                    out.push_str(span);
                    prev_char = Some('`');
                    rest = rest.get(span_len..).unwrap_or("");
                    continue;
                }
            }
            out.push_str(delimiter);
            prev_char = Some('`');
            rest = rest.get(ticks..).unwrap_or("");
            continue;
        }

        if rest.starts_with("![")
            && let Some((alt, consumed)) = parse_inline_image(rest)
        {
            out.push_str(alt);
            prev_char = alt.chars().last().or(prev_char);
            rest = rest.get(consumed..).unwrap_or("");
            continue;
        }

        if rest.starts_with("https://github.com/")
            && is_bare_url_boundary(prev_char)
            && let Some((replacement, consumed)) = compact_github_url(rest)
        {
            out.push_str(&replacement);
            prev_char = replacement.chars().last();
            rest = rest.get(consumed..).unwrap_or("");
            continue;
        }

        let Some(ch) = rest.chars().next() else {
            break;
        };
        out.push(ch);
        prev_char = Some(ch);
        rest = rest.get(ch.len_utf8()..).unwrap_or("");
    }
}

fn find_closing_ticks(after_open: &str, ticks: usize) -> Option<usize> {
    let bytes = after_open.as_bytes();
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes.get(idx) == Some(&b'`') {
            let mut end = idx;
            while bytes.get(end) == Some(&b'`') {
                end += 1;
            }
            if end - idx == ticks {
                return Some(idx);
            }
            idx = end;
        } else {
            idx += 1;
        }
    }
    None
}

fn is_link_reference_definition(line: &str) -> bool {
    let Some(rest) = leading_indent_and_rest(line) else {
        return false;
    };
    let Some(after_open) = rest.strip_prefix('[') else {
        return false;
    };
    let Some((label, _)) = after_open.split_once("]:") else {
        return false;
    };
    !label.trim().is_empty() && !label.contains('[') && !label.contains(']')
}

fn parse_inline_image(input: &str) -> Option<(&str, usize)> {
    let after_bang = input.strip_prefix("![")?;
    let mut alt_end = None;
    let mut escaped = false;
    let mut bracket_depth = 1_usize;
    for (idx, ch) in after_bang.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '[' => bracket_depth += 1,
            ']' => {
                bracket_depth -= 1;
                if bracket_depth == 0 {
                    alt_end = Some(idx);
                    break;
                }
            }
            _ => {}
        }
    }
    let alt_end = alt_end?;
    let alt = after_bang.get(..alt_end)?;
    let after_bracket = after_bang.get(alt_end + 1..)?;
    let after_paren = after_bracket.strip_prefix('(')?;
    let mut depth = 1_usize;
    let mut close_rel = None;
    let mut in_escape = false;
    for (idx, ch) in after_paren.char_indices() {
        if in_escape {
            in_escape = false;
            continue;
        }
        match ch {
            '\\' => in_escape = true,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    close_rel = Some(idx);
                    break;
                }
            }
            _ => {}
        }
    }
    let close_rel = close_rel?;
    let consumed = 2 + alt_end + 2 + close_rel + 1;
    Some((alt, consumed))
}

const fn is_bare_url_boundary(prev: Option<char>) -> bool {
    !matches!(prev, Some('(' | '<' | '[' | '"' | '\'' | '='))
}

fn compact_github_url(input: &str) -> Option<(String, usize)> {
    let raw_end = input
        .find(|ch: char| ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '\''))
        .unwrap_or(input.len());
    let mut candidate = input.get(..raw_end)?;
    while let Some(trimmed) = candidate.strip_suffix(['.', ',', ';', ':', ')', ']']) {
        candidate = trimmed;
    }
    if !is_safe_release_link(candidate) {
        return None;
    }
    let path = candidate.strip_prefix("https://github.com/")?;
    let mut segments = path.split('/');
    let owner = segments.next()?;
    let repo = segments.next()?;
    let kind = segments.next()?;
    let target = segments.next()?;
    if segments.next().is_some() || !is_slug(owner) || !is_slug(repo) {
        return None;
    }
    let label = match kind {
        "pull" | "issues" if !target.is_empty() && target.bytes().all(|b| b.is_ascii_digit()) => {
            format!("#{target}")
        }
        "compare" => {
            let (from, to) = target.split_once("...")?;
            if !is_ref_slug(from) || !is_ref_slug(to) {
                return None;
            }
            format!("{from}…{to}")
        }
        _ => return None,
    };
    Some((format!("[{label}]({candidate})"), candidate.len()))
}

fn is_slug(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn is_ref_slug(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_github_generated_notes_into_compact_links() {
        let raw = "## What's Changed\r\n\
            * STR-158 Show photos in their correct colours by @seandearnaley in https://github.com/seandearnaley/strikebrain-viewer/pull/134\r\n\
            * Fixes https://github.com/seandearnaley/strikebrain-viewer/issues/42.\r\n\r\n\
            **Full Changelog**: https://github.com/seandearnaley/strikebrain-viewer/compare/v0.12.0...v0.13.0\r\n";
        let formatted = format_release_notes(raw).unwrap();
        assert_eq!(
            formatted,
            "## What's Changed\n\
            * STR-158 Show photos in their correct colours by @seandearnaley in [#134](https://github.com/seandearnaley/strikebrain-viewer/pull/134)\n\
            * Fixes [#42](https://github.com/seandearnaley/strikebrain-viewer/issues/42).\n\n\
            **Full Changelog**: [v0.12.0…v0.13.0](https://github.com/seandearnaley/strikebrain-viewer/compare/v0.12.0...v0.13.0)"
        );
    }

    #[test]
    fn preserves_existing_markdown_links_and_code_blocks() {
        let raw = "See [PR](https://github.com/a/b/pull/9), [ref][1], and `https://github.com/a/b/pull/10`.\n\
            [1]: https://github.com/a/b/pull/12\n\
            ```text\n\
            https://github.com/a/b/pull/11\n\
            ![keep](https://example.com/img.png)\n\
            ```";
        let formatted = format_release_notes(raw).unwrap();
        assert_eq!(formatted, raw);
    }

    #[test]
    fn closes_fenced_code_block_when_truncated() {
        let huge = format!("```text\n{}", "a".repeat(MAX_NOTES_BYTES + 100));
        let formatted = format_release_notes(&huge).unwrap();
        assert!(formatted.ends_with("\n```\n\n…"));
    }

    #[test]
    fn strips_inline_markdown_images_outside_code_and_keeps_alt_text() {
        let raw = "Header\n\n![Screenshot](https://evil.example/track.png)\n\n[![Build](https://img.shields.io/a.svg)](https://github.com/a/b)";
        let formatted = format_release_notes(raw).unwrap();
        assert_eq!(
            formatted,
            "Header\n\nScreenshot\n\n[Build](https://github.com/a/b)"
        );
        assert_eq!(
            format_release_notes("![](https://evil.example/pixel.gif)"),
            None
        );
    }

    #[test]
    fn empty_or_whitespace_body_returns_none() {
        assert_eq!(format_release_notes(""), None);
        assert_eq!(format_release_notes(" \r\n\t \x07 "), None);
    }

    #[test]
    fn caps_oversized_notes_cleanly_on_utf8_boundary() {
        let line = format!("* {}\n", "é".repeat(40));
        let huge = line.repeat(2_000);
        let formatted = format_release_notes(&huge).unwrap();
        assert!(formatted.ends_with("\n\n…"));
        assert!(formatted.len() <= MAX_NOTES_BYTES + "\n\n…".len());
    }

    #[test]
    fn parses_iso_published_dates_and_rejects_invalid_ones() {
        assert_eq!(
            format_published_date("2026-12-26T06:07:29Z").as_deref(),
            Some("Dec 26, 2026")
        );
        assert_eq!(
            format_published_date("2024-02-29T00:00:00Z").as_deref(),
            Some("Feb 29, 2024")
        );
        assert_eq!(format_published_date("2025-02-29T00:00:00Z"), None);
        assert_eq!(format_published_date("2026-13-01T00:00:00Z"), None);
        assert_eq!(format_published_date("2026-01-01garbage"), None);
        assert_eq!(format_published_date("not-a-date"), None);
    }

    #[test]
    fn allows_only_credential_free_https_links() {
        for url in [
            "https://github.com/seandearnaley/strikebrain-viewer/pull/134",
            "HTTPS://EXAMPLE.COM/notes",
        ] {
            assert!(is_safe_release_link(url), "{url}");
        }
        for url in [
            "http://example.com/notes",
            "http://127.0.0.1:8080/latest",
            "file:///Applications/Calculator.app",
            "javascript:alert(1)",
            "mailto:user@example.com",
            "vscode://file/etc/passwd",
            "https://github.com@evil.example/phish",
            "https://user:pass@example.com",
            "relative/path.md",
            "",
        ] {
            assert!(!is_safe_release_link(url), "{url}");
        }
    }
}
