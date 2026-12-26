use std::io::{self, Read as _, Write as _};

use strikebrain_mermaid::{Appearance, CancelToken, DiagramTheme, MermaidRenderer, RenderOptions};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let theme_arg = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "light".to_owned());
    let theme = match theme_arg.as_str() {
        "light" => DiagramTheme::strikebrain(Appearance::Light),
        "dark" => DiagramTheme::strikebrain(Appearance::Dark),
        "official-light" => DiagramTheme::Official(Appearance::Light),
        "official-dark" => DiagramTheme::Official(Appearance::Dark),
        other => return Err(format!("unknown theme '{other}'").into()),
    };

    let mut source = String::new();
    io::stdin().read_to_string(&mut source)?;
    let renderer = MermaidRenderer::new(theme)?;
    let diagram = renderer.render(&source, &RenderOptions::default(), &CancelToken::new())?;
    io::stdout().write_all(diagram.svg.as_bytes())?;
    Ok(())
}
