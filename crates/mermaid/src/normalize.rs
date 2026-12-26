use crate::{DiagramError, MAX_SOURCE_BYTES};

pub(crate) fn normalize_source(raw: &str) -> Result<String, DiagramError> {
    if raw.len() > MAX_SOURCE_BYTES {
        return Err(DiagramError::TooLarge {
            bytes: raw.len(),
            max_bytes: MAX_SOURCE_BYTES,
        });
    }
    let stripped_bom = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut normalized = String::with_capacity(stripped_bom.len());
    let mut chars = stripped_bom.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                let _ = chars.next_if_eq(&'\n');
                normalized.push('\n');
            }
            '\n' | '\t' => normalized.push(ch),
            c if c.is_control() => {}
            c => normalized.push(c),
        }
    }
    let trimmed = unwrap_outer_fence(normalized.trim());
    if trimmed.is_empty() {
        return Err(DiagramError::Empty);
    }
    Ok(trimmed.to_owned())
}

fn unwrap_outer_fence(text: &str) -> &str {
    let Some((first, rest)) = text.split_once('\n') else {
        return text;
    };
    let opener = first.trim();
    let is_mermaid_fence = opener
        .strip_prefix("```")
        .or_else(|| opener.strip_prefix("~~~"))
        .is_some_and(|info| {
            let lang = info.trim();
            lang.is_empty() || lang.eq_ignore_ascii_case("mermaid")
        });
    if !is_mermaid_fence {
        return text;
    }
    let trimmed_rest = rest.trim_end();
    if let Some((body, last)) = trimmed_rest.rsplit_once('\n')
        && matches!(last.trim(), "```" | "~~~")
    {
        return body.trim();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_bom_crlf_control_chars_and_outer_fence() {
        let raw = "\u{feff}```mermaid\r\nflowchart LR\r\n  A --> B\x07\r\n```\r\n";
        assert_eq!(normalize_source(raw).unwrap(), "flowchart LR\n  A --> B");
    }

    #[test]
    fn rejects_empty_and_oversized_inputs() {
        assert_eq!(normalize_source("  \r\n\t "), Err(DiagramError::Empty));
        let huge = "a".repeat(MAX_SOURCE_BYTES + 1);
        assert!(matches!(
            normalize_source(&huge),
            Err(DiagramError::TooLarge { .. })
        ));
    }
}
