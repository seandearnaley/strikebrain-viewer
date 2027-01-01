use roxmltree::Document;

use crate::DiagramError;

const MAX_SVG_NODES: usize = 200_000;

pub(crate) fn inspect_and_validate_svg(svg: &str) -> Result<(f32, f32), DiagramError> {
    let doc = Document::parse(svg)
        .map_err(|err| DiagramError::UnsafeSvg(format!("Invalid SVG output: {err}")))?;
    let root = doc.root_element();
    if root.tag_name().name() != "svg" {
        return Err(DiagramError::UnsafeSvg(
            "Output root element is not <svg>".to_owned(),
        ));
    }

    let mut nodes = 0_usize;
    for node in doc.descendants() {
        nodes += 1;
        if nodes > MAX_SVG_NODES {
            return Err(DiagramError::ResourceLimit(
                "Rendered SVG exceeded element limit".to_owned(),
            ));
        }
        if !node.is_element() {
            continue;
        }
        let tag = node.tag_name().name();
        if tag.eq_ignore_ascii_case("script")
            || tag.eq_ignore_ascii_case("foreignobject")
            || tag.eq_ignore_ascii_case("image")
        {
            return Err(DiagramError::UnsafeSvg(format!(
                "Disallowed SVG element <{tag}>"
            )));
        }
        // A link is for a reader to follow: nothing loads it.
        let is_link = tag == "a";
        for attr in node.attributes() {
            if !is_link && attr.name().eq_ignore_ascii_case("href") {
                let value = attr.value().trim();
                if !value.is_empty() && !value.starts_with('#') {
                    return Err(DiagramError::UnsafeSvg(format!(
                        "External SVG reference is disallowed: {value}"
                    )));
                }
            }
        }
    }

    let (width, height) = extract_dimensions(root).ok_or_else(|| {
        DiagramError::Render("Rendered SVG did not declare valid dimensions".to_owned())
    })?;
    Ok((width, height))
}

fn extract_dimensions(root: roxmltree::Node<'_, '_>) -> Option<(f32, f32)> {
    if let Some(view_box) = root.attribute("viewBox") {
        let mut parts = view_box
            .split(|ch: char| ch.is_ascii_whitespace() || ch == ',')
            .filter(|part| !part.is_empty())
            .filter_map(|part| part.parse::<f32>().ok());
        let (_x, _y, width, height) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
        if is_valid_dimension(width) && is_valid_dimension(height) {
            return Some((width, height));
        }
    }
    let width = root.attribute("width").and_then(parse_px_dimension)?;
    let height = root.attribute("height").and_then(parse_px_dimension)?;
    Some((width, height))
}

fn parse_px_dimension(raw: &str) -> Option<f32> {
    let trimmed = raw.trim();
    if trimmed.ends_with('%') {
        return None;
    }
    let numeric = trimmed.strip_suffix("px").unwrap_or(trimmed).trim();
    let value = numeric.parse::<f32>().ok()?;
    is_valid_dimension(value).then_some(value)
}

const fn is_valid_dimension(value: f32) -> bool {
    value.is_finite() && value > 0.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_clean_internal_svg_and_reads_viewbox() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 320.5 180"><defs><path id="a" d="M0 0"/></defs><use href="#a"/></svg>"##;
        let (w, h) = inspect_and_validate_svg(svg).unwrap();
        assert!((w - 320.5).abs() < 0.01);
        assert!((h - 180.0).abs() < 0.01);
    }

    #[test]
    fn rejects_scripts_foreign_objects_images_and_external_hrefs() {
        for bad in [
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><script>alert(1)</script></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><foreignObject width="10" height="10"/></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><image href="file:///etc/passwd"/></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="0 0 10 10"><use xlink:href="https://evil.example/a.svg#x"/></svg>"#,
        ] {
            assert!(
                matches!(
                    inspect_and_validate_svg(bad),
                    Err(DiagramError::UnsafeSvg(_))
                ),
                "{bad}"
            );
        }
    }
}
