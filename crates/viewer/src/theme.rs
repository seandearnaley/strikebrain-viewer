//! Brainstrike's colours, installed as the Kit's light and dark themes.
//!
//! The Kit derives every other colour (hover and active shades, button,
//! list and scrollbar colours) from the ones set here. The app follows the
//! system appearance: [`install`] picks the theme for it at launch and
//! [`follow_system`] switches when it changes.

use std::rc::Rc;
use std::sync::{Arc, LazyLock};

use explorer::{HiddenBucket, HiddenFlags};
use gpui_kit::component::highlighter::{HighlightTheme, HighlightThemeStyle, ThemeStyle};
use gpui_kit::component::{
    ActiveTheme as _, Colorize as _, Theme, ThemeConfig, ThemeConfigColors, ThemeMode, hsl,
};
use gpui_kit::{App, FontFeatures, Global, Hsla, SharedString, Window};
use serde::{Deserialize, Serialize};

/// The whole app's colour appearance: follow the operating system, or force
/// light or dark mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

impl Global for Appearance {}

impl Appearance {
    #[must_use]
    pub fn current(cx: &App) -> Self {
        cx.try_global().copied().unwrap_or_default()
    }
}

/// Tabular figures, so numbers line up digit under digit: sizes in the
/// tree, the stage's size and position. Made once; each use clones the
/// `Arc`.
pub(crate) static TABULAR_FIGURES: LazyLock<FontFeatures> =
    LazyLock::new(|| FontFeatures(Arc::new(vec![("tnum".into(), 1)])));

/// One colour as `(hue, saturation %, lightness %)`, light then dark.
type Pair = ((f32, f32, f32), (f32, f32, f32));

// The six tokens the design spec lists, plus the sidebar's recessed surface
// so the explorer reads as chrome beside the brighter stage canvas.
const BACKGROUND: Pair = ((30., 25., 99.), (30., 8., 9.));
const SIDEBAR: Pair = ((30., 18., 95.5), (30., 7., 12.));
const SIDEBAR_ACCENT: Pair = ((30., 14., 89.), (30., 7., 20.));
const SIDEBAR_BORDER: Pair = ((30., 10., 88.), (30., 5., 19.));
const PRIMARY: Pair = ((215., 55., 45.), (215., 50., 58.));
const MUTED: Pair = ((30., 15., 94.), (30., 5., 18.));
const ACCENT: Pair = ((30., 12., 90.), (30., 5., 22.));
const BORDER: Pair = ((30., 10., 90.), (30., 5., 20.));
/// Folder icons.
const INFO: Pair = ((215., 50., 38.), (215., 45., 74.));

// The rest of brainstrike's theme file (`packages/ui/src/themes/brainstrike.css`),
// so text, rings and warnings match the six above.
const FOREGROUND: Pair = ((25., 20., 14.), (30., 10., 93.));
const PRIMARY_FOREGROUND: Pair = ((0., 0., 100.), (0., 0., 100.));
const SECONDARY: Pair = ((30., 20., 97.), (30., 5., 15.));
const MUTED_FOREGROUND: Pair = ((25., 8., 42.), (30., 6., 59.));
/// How strong the focus colour is: brainstrike outlines a focused row in
/// its foreground at half strength (`outline-foreground/50`). The ring token
/// is that colour, with its alpha. The Kit draws a focused input as a border
/// in the ring colour plus a 3 px band in the same colour at alpha 0.5, which
/// replaces the colour's own alpha; at 0.5 the two bands are one colour, so
/// the input's ring reads as one soft ring, the tree's ring's twin.
/// Brainstrike's opaque `hsl(25 12% 38%)` made a heavy double ring.
const RING_ALPHA: f32 = 0.5;
/// The kind control's track on the sidebar surface. The Kit draws the
/// chosen segment in the background colour, so the track sits slightly
/// recessed below the sidebar in both modes.
const SEGMENTED_TRACK: Pair = ((30., 14., 90.5), (30., 8., 7.));
const WARNING: Pair = ((30., 90., 29.), (38., 88., 60.));
const DANGER: Pair = ((8., 55., 39.), (8., 50., 75.));
const SUCCESS: Pair = ((146., 52., 30.), (146., 48., 58.));
const POPOVER: Pair = ((0., 0., 100.), (30., 6., 14.));

// Storage visualization tokens: visibility buckets, volume free/other bars,
// and an 8-hue visible series that stays clear of amber (Ignored), violet
// (.git), and teal (Hidden dotfiles).
const STORAGE_VISIBLE: Pair = ((214., 58., 44.), (214., 56., 48.));
const STORAGE_IGNORED: Pair = ((28., 86., 41.), (30., 84., 46.));
const STORAGE_GIT: Pair = ((274., 52., 48.), (274., 52., 54.));
const STORAGE_DOTFILE: Pair = ((178., 54., 34.), (178., 48., 40.));
const STORAGE_FREE: Pair = ((146., 46., 34.), (146., 44., 44.));
const STORAGE_OTHER_VOLUME: Pair = ((30., 8., 72.), (30., 6., 34.));

pub(crate) const AUDIO_THUMB_BASELINE_BGRA: [u8; 4] = [138, 146, 158, 52];
pub(crate) const AUDIO_THUMB_PEAK_BGRA: [u8; 4] = [235, 145, 72, 118];
pub(crate) const AUDIO_THUMB_RMS_BGRA: [u8; 4] = [245, 158, 79, 232];

// Accessible foreground text tokens for storage badges, volume free callout,
// and extension hidden-bytes column (all >= 4.5:1 WCAG AA on background/sidebar).
const STORAGE_VISIBLE_TEXT: Pair = ((214., 58., 40.), (214., 70., 72.));
const STORAGE_IGNORED_TEXT: Pair = ((28., 88., 31.), (34., 90., 66.));
const STORAGE_GIT_TEXT: Pair = ((274., 56., 43.), (274., 72., 76.));
const STORAGE_DOTFILE_TEXT: Pair = ((178., 62., 27.), (178., 58., 62.));
const STORAGE_FREE_TEXT: Pair = ((146., 56., 27.), (146., 54., 62.));

const STORAGE_SERIES: [Pair; 8] = [
    STORAGE_VISIBLE,
    ((200., 56., 38.), (200., 54., 44.)),
    ((228., 48., 48.), (228., 50., 54.)),
    ((12., 56., 44.), (12., 56., 48.)),
    ((206., 36., 42.), (206., 38., 46.)),
    ((344., 44., 45.), (344., 46., 50.)),
    ((218., 48., 36.), (218., 46., 42.)),
    ((44., 58., 34.), (44., 56., 35.)),
];

/// Semantic colour tokens for Storage charts, summary bars, badges, and tables.
/// Centralised here so UI modules contain no raw colour literals.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StoragePalette {
    pub(crate) visible: Hsla,
    pub(crate) ignored: Hsla,
    pub(crate) git: Hsla,
    pub(crate) dotfile: Hsla,
    pub(crate) free: Hsla,
    pub(crate) other_volume: Hsla,
    visible_text: Hsla,
    pub(crate) ignored_text: Hsla,
    pub(crate) git_text: Hsla,
    pub(crate) dotfile_text: Hsla,
    pub(crate) free_text: Hsla,
    pub(crate) tile_foreground: Hsla,
    series: [Hsla; 8],
}

impl StoragePalette {
    /// Returns the storage palette for the active theme.
    pub(crate) fn of(cx: &App) -> Self {
        Self::for_mode(if cx.theme().is_dark() {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        })
    }

    /// Returns the storage palette for `mode`.
    pub(crate) fn for_mode(mode: ThemeMode) -> Self {
        let pick = |(light, dark): Pair| -> Hsla {
            let (h, s, l) = if mode.is_dark() { dark } else { light };
            hsl(h, s, l)
        };
        Self {
            visible: pick(STORAGE_VISIBLE),
            ignored: pick(STORAGE_IGNORED),
            git: pick(STORAGE_GIT),
            dotfile: pick(STORAGE_DOTFILE),
            free: pick(STORAGE_FREE),
            other_volume: pick(STORAGE_OTHER_VOLUME),
            visible_text: pick(STORAGE_VISIBLE_TEXT),
            ignored_text: pick(STORAGE_IGNORED_TEXT),
            git_text: pick(STORAGE_GIT_TEXT),
            dotfile_text: pick(STORAGE_DOTFILE_TEXT),
            free_text: pick(STORAGE_FREE_TEXT),
            tile_foreground: pick(PRIMARY_FOREGROUND),
            series: STORAGE_SERIES.map(pick),
        }
    }

    /// Fill colour for one visibility bucket (bars, slices, swatches).
    pub(crate) const fn bucket_color(self, bucket: HiddenBucket) -> Hsla {
        match bucket {
            HiddenBucket::Visible => self.visible,
            HiddenBucket::Ignored => self.ignored,
            HiddenBucket::Git => self.git,
            HiddenBucket::Dotfile => self.dotfile,
        }
    }

    /// Contrast-checked foreground text colour for one visibility bucket.
    pub(crate) const fn bucket_text(self, bucket: HiddenBucket) -> Hsla {
        match bucket {
            HiddenBucket::Visible => self.visible_text,
            HiddenBucket::Ignored => self.ignored_text,
            HiddenBucket::Git => self.git_text,
            HiddenBucket::Dotfile => self.dotfile_text,
        }
    }

    /// Semantic hue for hidden/`.git`/dotfile entries, otherwise cycles the visible series.
    pub(crate) const fn item_color(self, flags: HiddenFlags, index: usize) -> Hsla {
        match flags.bucket() {
            HiddenBucket::Visible => self.series[index % self.series.len()],
            other => self.bucket_color(other),
        }
    }
}

pub(crate) fn video_backdrop() -> Hsla {
    gpui_kit::black().opacity(0.85)
}

pub(crate) const fn presentation_backdrop() -> Hsla {
    gpui_kit::black()
}

pub(crate) const fn page_paper() -> Hsla {
    gpui_kit::white()
}

pub(crate) fn page_ink() -> Hsla {
    gpui_kit::black().opacity(0.6)
}

pub(crate) fn popover_shadow_ink(alpha: f32) -> Hsla {
    gpui_kit::black().opacity(alpha)
}

pub(crate) fn mermaid_palette(mode: ThemeMode) -> strikebrain_mermaid::DiagramPalette {
    let pick = |(light, dark): Pair| -> String {
        let (h, s, l) = if mode.is_dark() { dark } else { light };
        hsl(h, s, l).to_hex()
    };
    let (surface, container, border) = if mode.is_dark() {
        (pick(MUTED), pick(SECONDARY), pick(ACCENT))
    } else {
        (pick(POPOVER), pick(MUTED), pick(SIDEBAR_BORDER))
    };
    strikebrain_mermaid::DiagramPalette {
        canvas: pick(SIDEBAR),
        surface,
        container,
        border,
        connector: pick(MUTED_FOREGROUND),
        ink: pick(FOREGROUND),
        muted_ink: pick(MUTED_FOREGROUND),
        accent: pick(PRIMARY),
        info: pick(INFO),
        success: pick(SUCCESS),
        warn: pick(WARNING),
        danger: pick(DANGER),
        radius_px: 6.0,
        sans_font: "IBM Plex Sans".to_owned(),
        mono_font: "Lilex".to_owned(),
    }
}

/// The primary button: white text on primary blue at 4.5:1 or more. Dark
/// mode's primary is too light for white text (3.7:1), so its buttons take
/// light mode's blue, a step darker on hover and press.
const BUTTON_PRIMARY: Pair = ((215., 55., 45.), (215., 55., 45.));
const BUTTON_PRIMARY_HOVER: Pair = ((215., 55., 40.), (215., 55., 40.));
const BUTTON_PRIMARY_ACTIVE: Pair = ((215., 55., 36.), (215., 55., 36.));

// Code, in the stage's code view and in Markdown code blocks: quiet colours
// on brainstrike's warm neutrals, the keywords in its primary blue. The Kit's
// default light palette puts comments in a bright blue.
const COMMENT: Pair = ((30., 8., 50.), (30., 6., 52.));
const KEYWORD: Pair = ((215., 55., 42.), (215., 60., 72.));
const STRING: Pair = ((135., 35., 30.), (105., 30., 66.));
const FUNCTION: Pair = ((260., 32., 45.), (255., 50., 80.));
const TYPE: Pair = ((185., 45., 30.), (180., 35., 66.));
const NUMBER: Pair = ((25., 70., 40.), (32., 70., 66.));
const SPECIAL: Pair = ((8., 50., 45.), (8., 55., 72.));
const ATTRIBUTE: Pair = ((38., 45., 35.), (38., 45., 62.));

/// Installs brainstrike's light and dark themes and applies the one that
/// matches the system appearance. Call once, after `gpui_kit::init`.
pub(crate) fn install(cx: &mut App) {
    Theme::update(cx, |theme| {
        theme.light_theme = Rc::new(config(ThemeMode::Light));
        theme.dark_theme = Rc::new(config(ThemeMode::Dark));
    });
    Theme::change(cx.window_appearance(), None, cx);
}

/// Switches to the theme for the window's current appearance.
pub(crate) fn follow_system(window: &mut Window, cx: &mut App) {
    Theme::sync_system_appearance(Some(window), cx);
}

pub(crate) fn set_appearance(appearance: Appearance, window: &mut Window, cx: &mut App) {
    if cx.try_global() == Some(&appearance) {
        return;
    }
    cx.set_global(appearance);
    match appearance {
        Appearance::System => follow_system(window, cx),
        Appearance::Light => Theme::change(ThemeMode::Light, Some(window), cx),
        Appearance::Dark => Theme::change(ThemeMode::Dark, Some(window), cx),
    }
}

fn config(mode: ThemeMode) -> ThemeConfig {
    let pick_alpha = |(light, dark): Pair, alpha: f32| -> Option<SharedString> {
        let (h, s, l) = if mode.is_dark() { dark } else { light };
        Some(hsl(h, s, l).opacity(alpha).to_hex().into())
    };
    let pick = |pair: Pair| pick_alpha(pair, 1.);

    let mut colors = ThemeConfigColors::default();
    colors.background = pick(BACKGROUND);
    colors.foreground = pick(FOREGROUND);
    colors.sidebar = pick(SIDEBAR);
    colors.sidebar_foreground = pick(FOREGROUND);
    colors.sidebar_accent = pick(SIDEBAR_ACCENT);
    colors.sidebar_accent_foreground = pick(FOREGROUND);
    colors.sidebar_border = pick(SIDEBAR_BORDER);
    colors.primary = pick(PRIMARY);
    colors.primary_foreground = pick(PRIMARY_FOREGROUND);
    colors.secondary = pick(SECONDARY);
    colors.secondary_foreground = pick(FOREGROUND);
    colors.muted = pick(MUTED);
    colors.muted_foreground = pick(MUTED_FOREGROUND);
    colors.accent = pick(ACCENT);
    colors.accent_foreground = pick(FOREGROUND);
    colors.border = pick(BORDER);
    colors.input = pick(BORDER);
    colors.ring = pick_alpha(FOREGROUND, RING_ALPHA);
    colors.tab_bar_segmented = pick(SEGMENTED_TRACK);
    // Unchosen segments muted, the chosen one in the text colour.
    colors.tab_foreground = pick(MUTED_FOREGROUND);
    colors.tab_active_foreground = pick(FOREGROUND);
    colors.info = pick(INFO);
    colors.warning = pick(WARNING);
    colors.danger = pick(DANGER);
    colors.success = pick(SUCCESS);
    colors.chart_1 = pick(STORAGE_SERIES[0]);
    colors.chart_2 = pick(STORAGE_SERIES[1]);
    colors.chart_3 = pick(STORAGE_SERIES[2]);
    colors.chart_4 = pick(STORAGE_SERIES[3]);
    colors.chart_5 = pick(STORAGE_SERIES[4]);
    colors.popover = pick(POPOVER);
    colors.popover_foreground = pick(FOREGROUND);
    if mode.is_dark() {
        // Light mode derives the same colours from its own primary.
        colors.button_primary = pick(BUTTON_PRIMARY);
        colors.button_primary_hover = pick(BUTTON_PRIMARY_HOVER);
        colors.button_primary_active = pick(BUTTON_PRIMARY_ACTIVE);
        colors.button_primary_foreground = pick(PRIMARY_FOREGROUND);
    }

    let mut config = ThemeConfig::default();
    config.highlight = Some(highlight(mode));
    config.name = if mode.is_dark() {
        "Brainstrike Dark".into()
    } else {
        "Brainstrike Light".into()
    };
    config.mode = mode;
    config.colors = colors;
    config
}

/// The syntax colours for `mode`, over the Kit's defaults for it. Each
/// theme carries its own, so code turns dark with the rest of the window;
/// a theme without one keeps whichever palette came before.
fn highlight(mode: ThemeMode) -> HighlightThemeStyle {
    let pick = |(light, dark): Pair| -> Hsla {
        let (h, s, l) = if mode.is_dark() { dark } else { light };
        hsl(h, s, l)
    };
    let defaults = if mode.is_dark() {
        HighlightTheme::default_dark()
    } else {
        HighlightTheme::default_light()
    };
    let mut style = defaults.style.clone();
    // The editor sits on the stage's own background, gutter included.
    style.editor_background = Some(pick(BACKGROUND));
    style.editor_gutter_background = Some(pick(BACKGROUND));
    style.editor_foreground = Some(pick(FOREGROUND));
    // A viewer has no line being edited: no band behind the caret's line.
    style.editor_active_line = None;
    // The Kit takes the line numbers' colours from the editor, not from
    // here: see `TextViews::render_code`.

    let syntax = &mut style.syntax;
    // `ThemeStyle` cannot be made outside the Kit, so a style the defaults
    // leave out starts as a copy of one they set.
    syntax.comment_doc = syntax.comment_doc.or(syntax.comment);
    syntax.boolean = syntax.boolean.or(syntax.number);
    syntax.string_escape = syntax.string_escape.or(syntax.number);
    syntax.preproc = syntax.preproc.or(syntax.attribute);
    let paint = |style: &mut Option<ThemeStyle>, pair: Pair| {
        if let Some(style) = style {
            style.color = Some(pick(pair));
        }
    };
    paint(&mut syntax.comment, COMMENT);
    paint(&mut syntax.comment_doc, COMMENT);
    paint(&mut syntax.keyword, KEYWORD);
    paint(&mut syntax.tag, KEYWORD);
    paint(&mut syntax.string, STRING);
    paint(&mut syntax.string_escape, NUMBER);
    paint(&mut syntax.function, FUNCTION);
    paint(&mut syntax.type_, TYPE);
    paint(&mut syntax.number, NUMBER);
    paint(&mut syntax.boolean, NUMBER);
    paint(&mut syntax.constant, NUMBER);
    paint(&mut syntax.variable_special, SPECIAL);
    paint(&mut syntax.attribute, ATTRIBUTE);
    paint(&mut syntax.preproc, ATTRIBUTE);
    paint(&mut syntax.property, FOREGROUND);
    paint(&mut syntax.title, FOREGROUND);
    style
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_mode_takes_its_own_half_of_a_pair() {
        let light = config(ThemeMode::Light);
        let dark = config(ThemeMode::Dark);

        assert_eq!(light.colors.background.as_deref(), Some("#FDFCFC"));
        assert_eq!(
            dark.colors.background,
            Some(hsl(30., 8., 9.).to_hex().into())
        );
        assert!(dark.mode.is_dark());
        assert!(!light.mode.is_dark());
    }

    #[test]
    fn the_ring_is_the_foreground_at_half_strength() {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let colors = config(mode).colors;
            let parse = |hex: Option<SharedString>| {
                Hsla::parse_hex(&hex.expect("a colour")).expect("a hex colour")
            };
            let (ring, foreground) = (parse(colors.ring), parse(colors.foreground));
            assert!((ring.a - RING_ALPHA).abs() < 0.01, "{mode:?}: {ring:?}");
            assert_eq!(ring.alpha(1.).to_hex(), foreground.to_hex(), "{mode:?}");
        }
    }

    /// WCAG 2 contrast between two opaque colours.
    fn contrast(a: Hsla, b: Hsla) -> f32 {
        let luminance = |color: Hsla| {
            let rgb = color.to_rgb();
            let linear = |c: f32| {
                if c <= 0.039_28 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * linear(rgb.r) + 0.7152 * linear(rgb.g) + 0.0722 * linear(rgb.b)
        };
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn a_primary_button_reads_at_four_and_a_half_to_one() {
        let parse = |hex: Option<SharedString>| {
            Hsla::parse_hex(&hex.expect("a colour")).expect("a hex colour")
        };
        // Light mode: the button is primary, its label primary foreground.
        let light = config(ThemeMode::Light).colors;
        let ratio = contrast(parse(light.primary_foreground), parse(light.primary));
        assert!(ratio >= 4.5, "light: {ratio:.2}");
        // Dark mode: primary is too light for white text, so the button has
        // colours of its own, at rest, hovered and pressed.
        let dark = config(ThemeMode::Dark).colors;
        let label = parse(dark.button_primary_foreground);
        assert!(contrast(label, parse(dark.primary)) < 4.5);
        for (state, fill) in [
            ("rest", dark.button_primary),
            ("hover", dark.button_primary_hover),
            ("press", dark.button_primary_active),
        ] {
            let ratio = contrast(label, parse(fill));
            assert!(ratio >= 4.5, "dark {state}: {ratio:.2}");
        }
    }

    #[test]
    fn code_takes_quiet_colours_from_its_own_mode() {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let config = config(mode);
            let style = config
                .highlight
                .expect("each theme carries its code colours");
            let pick = |(light, dark): Pair| {
                let (h, s, l) = if mode.is_dark() { dark } else { light };
                hsl(h, s, l)
            };
            let color = |style: Option<ThemeStyle>| style.and_then(|style| style.color);
            assert_eq!(color(style.syntax.comment), Some(pick(COMMENT)), "{mode:?}");
            assert_eq!(color(style.syntax.comment_doc), Some(pick(COMMENT)));
            assert_eq!(color(style.syntax.keyword), Some(pick(KEYWORD)));
            assert_eq!(color(style.syntax.boolean), Some(pick(NUMBER)));
            // The editor and its gutter sit on the stage's background, and
            // no line is marked as being edited.
            assert_eq!(style.editor_background, Some(pick(BACKGROUND)));
            assert_eq!(style.editor_gutter_background, Some(pick(BACKGROUND)));
            assert_eq!(style.editor_active_line, None);
        }
    }

    #[test]
    fn the_sidebar_surface_is_distinct_from_the_stage_and_keeps_text_contrast() {
        let parse = |hex: Option<SharedString>| {
            Hsla::parse_hex(&hex.expect("a colour")).expect("a hex colour")
        };
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let colors = config(mode).colors;
            assert_ne!(colors.sidebar, colors.background, "{mode:?}");
            assert_ne!(colors.sidebar_accent, colors.sidebar, "{mode:?}");
            let fg = parse(colors.sidebar_foreground);
            let surface = parse(colors.sidebar);
            let selected = parse(colors.sidebar_accent);
            assert!(
                contrast(fg, surface) >= 7.0,
                "{mode:?} sidebar contrast: {:.2}",
                contrast(fg, surface)
            );
            assert!(
                contrast(fg, selected) >= 7.0,
                "{mode:?} selected sidebar contrast: {:.2}",
                contrast(fg, selected)
            );
        }
    }

    #[test]
    fn storage_palette_text_tokens_meet_wcag_aa_on_both_surfaces() {
        let parse = |hex: Option<SharedString>| {
            Hsla::parse_hex(&hex.expect("a colour")).expect("a hex colour")
        };
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let colors = config(mode).colors;
            let bg = parse(colors.background);
            let sidebar = parse(colors.sidebar);
            let palette = StoragePalette::for_mode(mode);
            for (name, text) in [
                ("visible", palette.bucket_text(HiddenBucket::Visible)),
                ("ignored", palette.bucket_text(HiddenBucket::Ignored)),
                ("git", palette.bucket_text(HiddenBucket::Git)),
                ("dotfile", palette.bucket_text(HiddenBucket::Dotfile)),
                ("free", palette.free_text),
            ] {
                assert!(
                    contrast(text, bg) >= 4.5,
                    "{mode:?} {name} on background: {:.2}",
                    contrast(text, bg)
                );
                assert!(
                    contrast(text, sidebar) >= 4.5,
                    "{mode:?} {name} on sidebar: {:.2}",
                    contrast(text, sidebar)
                );
            }
            for (ix, fill) in palette.series.iter().enumerate() {
                assert!(
                    contrast(palette.tile_foreground, *fill) >= 4.0,
                    "{mode:?} series[{ix}] tile contrast: {:.2}",
                    contrast(palette.tile_foreground, *fill)
                );
            }
        }
    }

    #[test]
    fn mermaid_palettes_compile_and_keep_high_contrast() {
        for (mode, appearance) in [
            (ThemeMode::Light, strikebrain_mermaid::Appearance::Light),
            (ThemeMode::Dark, strikebrain_mermaid::Appearance::Dark),
        ] {
            let palette = mermaid_palette(mode);
            let ink = Hsla::parse_hex(&palette.ink).expect("ink hex");
            let canvas = Hsla::parse_hex(&palette.canvas).expect("canvas hex");
            let surface = Hsla::parse_hex(&palette.surface).expect("surface hex");
            assert!(
                contrast(ink, canvas) >= 7.0,
                "{mode:?} ink on canvas: {:.2}",
                contrast(ink, canvas)
            );
            assert!(
                contrast(ink, surface) >= 7.0,
                "{mode:?} ink on surface: {:.2}",
                contrast(ink, surface)
            );
            let theme = strikebrain_mermaid::DiagramTheme::Palette {
                appearance,
                palette: Box::new(palette),
            };
            let renderer = strikebrain_mermaid::MermaidRenderer::new(theme)
                .expect("app mermaid palette compiles");
            let diagram = renderer
                .render(
                    "flowchart LR\nA[Start] --> B[End]",
                    &strikebrain_mermaid::RenderOptions::default(),
                    &strikebrain_mermaid::CancelToken::new(),
                )
                .expect("sample diagram renders");
            assert!(diagram.width > 0.0 && diagram.height > 0.0);
        }
    }
}
