use merman::theme::{Appearance as MermanAppearance, BuiltinPreset, ThemeCompiler, ThemeSelection};

use crate::DiagramError;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Appearance {
    Light,
    Dark,
}

impl Appearance {
    const fn to_merman(self) -> MermanAppearance {
        match self {
            Self::Light => MermanAppearance::Light,
            Self::Dark => MermanAppearance::Dark,
        }
    }

    const fn key(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DiagramPalette {
    pub canvas: String,
    pub surface: String,
    pub container: String,
    pub border: String,
    pub connector: String,
    pub ink: String,
    pub muted_ink: String,
    pub accent: String,
    pub info: String,
    pub success: String,
    pub warn: String,
    pub danger: String,
    pub radius_px: f64,
    pub sans_font: String,
    pub mono_font: String,
}

impl DiagramPalette {
    #[must_use]
    pub fn strikebrain_light() -> Self {
        Self {
            canvas: "#f7f5f2".to_owned(),
            surface: "#ffffff".to_owned(),
            container: "#efece6".to_owned(),
            border: "#d9d3ca".to_owned(),
            connector: "#756e65".to_owned(),
            ink: "#26221e".to_owned(),
            muted_ink: "#665f56".to_owned(),
            accent: "#2d60a3".to_owned(),
            info: "#2d60a3".to_owned(),
            success: "#2d7a53".to_owned(),
            warn: "#b57416".to_owned(),
            danger: "#bf3b30".to_owned(),
            radius_px: 6.0,
            sans_font: "IBM Plex Sans".to_owned(),
            mono_font: "Lilex".to_owned(),
        }
    }

    #[must_use]
    pub fn strikebrain_dark() -> Self {
        Self {
            canvas: "#1c1a17".to_owned(),
            surface: "#26231f".to_owned(),
            container: "#211e1b".to_owned(),
            border: "#3d3832".to_owned(),
            connector: "#9e968b".to_owned(),
            ink: "#ebe7e0".to_owned(),
            muted_ink: "#a8a095".to_owned(),
            accent: "#5e91d4".to_owned(),
            info: "#5e91d4".to_owned(),
            success: "#4ba676".to_owned(),
            warn: "#d99834".to_owned(),
            danger: "#e05c52".to_owned(),
            radius_px: 6.0,
            sans_font: "IBM Plex Sans".to_owned(),
            mono_font: "Lilex".to_owned(),
        }
    }

    fn to_theme_v2_json(&self, appearance: Appearance) -> Vec<u8> {
        let layer = serde_json::json!({
            "seed": {
                "canvas": self.canvas,
                "surface": self.surface,
                "ink": self.ink,
                "accent": self.accent,
                "info": self.info,
                "success": self.success,
                "warn": self.warn,
                "danger": self.danger,
            },
            "roles": {
                "surface.node": self.surface,
                "surface.container": self.container,
                "stroke.border": self.border,
                "stroke.connector": self.connector,
                "text.primary": self.ink,
                "text.muted": self.muted_ink,
            },
            "canvas": {
                "padding_px": 16.0,
            }
        });
        let mut appearances = serde_json::Map::new();
        appearances.insert(appearance.key().to_owned(), layer);

        let document = serde_json::json!({
            "schema_version": 2,
            "extends": "studio",
            "default_appearance": appearance.key(),
            "typography": {
                "sans": [self.sans_font, "sans-serif"],
                "mono": [self.mono_font, "monospace"],
                "code_family": "sans",
            },
            "form": {
                "radius": self.radius_px,
                "container_radius": self.radius_px + 2.0,
            },
            "appearances": appearances,
        });
        serde_json::to_vec(&document).expect("theme document serializes to JSON")
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum DiagramTheme {
    Palette {
        appearance: Appearance,
        palette: Box<DiagramPalette>,
    },
    Official(Appearance),
    Studio(Appearance),
}

impl DiagramTheme {
    #[must_use]
    pub fn strikebrain(appearance: Appearance) -> Self {
        let palette = match appearance {
            Appearance::Light => DiagramPalette::strikebrain_light(),
            Appearance::Dark => DiagramPalette::strikebrain_dark(),
        };
        Self::Palette {
            appearance,
            palette: Box::new(palette),
        }
    }

    pub(crate) fn compile(&self) -> Result<Option<ThemeSelection>, DiagramError> {
        match self {
            Self::Palette {
                appearance,
                palette,
            } => {
                let bytes = palette.to_theme_v2_json(*appearance);
                let compiled = ThemeCompiler::new()
                    .compile_json(&bytes, Some(appearance.to_merman()))
                    .map_err(|err| DiagramError::Theme(err.to_string()))?;
                Ok(Some(ThemeSelection::compiled(compiled)))
            }
            Self::Studio(appearance) => Ok(Some(ThemeSelection::preset(
                BuiltinPreset::Studio,
                Some(appearance.to_merman()),
            ))),
            Self::Official(_) => Ok(None),
        }
    }

    pub(crate) const fn official_mermaid_theme(&self) -> Option<&'static str> {
        match self {
            Self::Official(Appearance::Light) => Some("default"),
            Self::Official(Appearance::Dark) => Some("dark"),
            Self::Palette { .. } | Self::Studio(_) => None,
        }
    }

    pub(crate) fn font_family(&self) -> Option<&str> {
        match self {
            Self::Palette { palette, .. } => Some(palette.sans_font.as_str()),
            Self::Official(_) | Self::Studio(_) => None,
        }
    }
}
