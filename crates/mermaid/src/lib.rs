#![forbid(unsafe_code)]

mod normalize;
mod theme;
mod validate;

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use merman::svg::{
    LayoutOptions, RenderResourcePolicy, SvgOutputProfile, SvgPipeline, TextMeasurementPolicy,
};
use merman::{
    MermaidEngine, OperationControl, RenderError, RenderOutput, RenderRequest, Renderer,
    SourcePresentationConfig, SvgEnvironment, SvgRequest,
};

pub use theme::{Appearance, DiagramPalette, DiagramTheme};

pub const MAX_SOURCE_BYTES: usize = 256 * 1024;
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_CONTAINER_WIDTH: f32 = 720.0;

#[derive(Clone, Copy, Debug)]
pub struct TextFont<'a> {
    pub family: &'a str,
    pub size: f32,
    pub weight: &'a str,
    pub style: &'a str,
}

pub trait TextMetrics: Send + Sync + 'static {
    fn measure_width(&self, text: &str, font: TextFont<'_>) -> Option<f32>;
}

#[derive(Clone, Debug)]
pub struct CancelToken {
    control: OperationControl,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    #[must_use]
    pub fn new() -> Self {
        Self {
            control: OperationControl::new(),
        }
    }

    pub fn cancel(&self) {
        self.control.cancel();
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.control.is_cancelled()
    }

    fn operation_control(&self, timeout: Duration) -> OperationControl {
        self.control.clone().with_deadline(timeout)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputProfile {
    NativeCompact,
    ParityResvgSafe,
}

#[derive(Clone, Debug)]
pub struct RenderOptions {
    pub diagram_id: Option<String>,
    pub container_width: f32,
    pub timeout: Duration,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            diagram_id: None,
            container_width: DEFAULT_CONTAINER_WIDTH,
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RenderedDiagram {
    pub svg: String,
    pub width: f32,
    pub height: f32,
    pub family: String,
    pub profile: OutputProfile,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiagramError {
    Empty,
    TooLarge { bytes: usize, max_bytes: usize },
    Syntax(String),
    Unsupported(String),
    ResourceLimit(String),
    Cancelled,
    Theme(String),
    UnsafeSvg(String),
    Render(String),
}

impl fmt::Display for DiagramError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("Mermaid diagram is empty"),
            Self::TooLarge { bytes, max_bytes } => {
                write!(
                    f,
                    "Mermaid diagram is too large ({bytes} bytes, max {max_bytes})"
                )
            }
            Self::Syntax(msg)
            | Self::Unsupported(msg)
            | Self::ResourceLimit(msg)
            | Self::Theme(msg)
            | Self::UnsafeSvg(msg)
            | Self::Render(msg) => f.write_str(msg),
            Self::Cancelled => f.write_str("Mermaid render cancelled"),
        }
    }
}

impl std::error::Error for DiagramError {}

pub struct MermaidRenderer {
    theme: DiagramTheme,
    compiled_theme: Option<merman::theme::ThemeSelection>,
    text_metrics: Option<Arc<dyn TextMetrics>>,
}

impl fmt::Debug for MermaidRenderer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MermaidRenderer")
            .field("theme", &self.theme)
            .field("has_text_metrics", &self.text_metrics.is_some())
            .finish_non_exhaustive()
    }
}

impl MermaidRenderer {
    /// # Errors
    /// Returns [`DiagramError::Theme`] if the theme palette fails to compile.
    pub fn new(theme: DiagramTheme) -> Result<Self, DiagramError> {
        let compiled_theme = theme.compile()?;
        Ok(Self {
            theme,
            compiled_theme,
            text_metrics: None,
        })
    }

    #[must_use]
    pub fn with_text_metrics(mut self, metrics: Arc<dyn TextMetrics>) -> Self {
        self.text_metrics = Some(metrics);
        self
    }

    #[must_use]
    pub const fn theme(&self) -> &DiagramTheme {
        &self.theme
    }

    /// # Errors
    /// Returns [`DiagramError`] if the input is empty, oversized, invalid, unsupported, cancelled, or produces unsafe SVG.
    pub fn render(
        &self,
        source: &str,
        options: &RenderOptions,
        cancel: &CancelToken,
    ) -> Result<RenderedDiagram, DiagramError> {
        if cancel.is_cancelled() {
            return Err(DiagramError::Cancelled);
        }
        let clean = normalize::normalize_source(source)?;
        let renderer = self.build_merman_renderer();
        let request = self.build_svg_request(options);
        let control = cancel.operation_control(options.timeout);

        let output = match renderer.render(RenderRequest::svg(&clean, control, request)) {
            Ok(RenderOutput::Svg(Some(svg))) => svg,
            Ok(_) => {
                return Err(DiagramError::Syntax(
                    "No Mermaid diagram detected".to_owned(),
                ));
            }
            Err(err) if should_retry_with_parity(&err) && !cancel.is_cancelled() => {
                let fallback_request = self.build_parity_fallback_request(options);
                let fallback_control = cancel.operation_control(options.timeout);
                match renderer.render(RenderRequest::svg(
                    &clean,
                    fallback_control,
                    fallback_request,
                )) {
                    Ok(RenderOutput::Svg(Some(svg))) => svg,
                    Ok(_) => {
                        return Err(DiagramError::Syntax(
                            "No Mermaid diagram detected".to_owned(),
                        ));
                    }
                    Err(fallback_err) => return Err(map_render_error(fallback_err)),
                }
            }
            Err(err) => return Err(map_render_error(err)),
        };

        let profile = match output.output_profile() {
            SvgOutputProfile::NativeCompact => OutputProfile::NativeCompact,
            SvgOutputProfile::MermaidV12Parity => OutputProfile::ParityResvgSafe,
        };
        let family = output.evidence().family_id().to_string();
        let (svg, _) = output.into_parts();
        let (width, height) = validate::inspect_and_validate_svg(&svg)?;

        Ok(RenderedDiagram {
            svg,
            width,
            height,
            family,
            profile,
        })
    }

    fn build_merman_renderer(&self) -> Renderer {
        let mut site = serde_json::Map::new();
        site.insert("htmlLabels".to_owned(), serde_json::Value::Bool(false));
        let mut flowchart = serde_json::Map::new();
        flowchart.insert("htmlLabels".to_owned(), serde_json::Value::Bool(false));
        site.insert("flowchart".to_owned(), serde_json::Value::Object(flowchart));

        if let Some(mermaid_theme) = self.theme.official_mermaid_theme() {
            site.insert(
                "theme".to_owned(),
                serde_json::Value::String(mermaid_theme.to_owned()),
            );
        }
        if let Some(font_family) = self.theme.font_family() {
            site.insert(
                "fontFamily".to_owned(),
                serde_json::Value::String(font_family.to_owned()),
            );
        }

        let config = SourcePresentationConfig::from_value(serde_json::Value::Object(site));
        Renderer::new().with_presentation_engine(MermaidEngine::new().with_site_config(config))
    }

    fn build_environment(&self) -> SvgEnvironment {
        let mut env = SvgEnvironment::deterministic()
            .with_resource_policy(RenderResourcePolicy::interactive());
        if let Some(metrics) = &self.text_metrics {
            let metrics = Arc::clone(metrics);
            let policy = TextMeasurementPolicy::line_width_fn(move |text, style| {
                let font = TextFont {
                    family: style.font_family.as_deref().unwrap_or("sans-serif"),
                    size: if style.font_size.is_finite() && style.font_size > 0.0 {
                        cast_f64_to_f32(style.font_size)
                    } else {
                        14.0
                    },
                    weight: style.font_weight.as_deref().unwrap_or("normal"),
                    style: style.font_style.as_deref().unwrap_or("normal"),
                };
                metrics
                    .measure_width(text, font)
                    .filter(|w| w.is_finite() && *w >= 0.0)
                    .map(f64::from)
            });
            env = env.with_text_measurement_policy(policy);
        }
        env
    }

    fn build_layout_options(options: &RenderOptions) -> LayoutOptions {
        let mut layout = LayoutOptions::headless_svg_defaults();
        let width = options.container_width;
        if width.is_finite() && width >= 200.0 {
            layout.container_width = f64::from(width);
        }
        layout
    }

    fn build_svg_request(&self, options: &RenderOptions) -> SvgRequest {
        let mut request = SvgRequest::default()
            .with_environment(self.build_environment())
            .with_layout(Self::build_layout_options(options))
            .with_preferred_shoal_layout()
            .with_auto_output_profile()
            .with_pipeline(SvgPipeline::resvg_safe());
        request.options.diagram_id.clone_from(&options.diagram_id);
        if let Some(theme) = &self.compiled_theme {
            request = request.with_native_theme(theme.clone());
        }
        request
    }

    fn build_parity_fallback_request(&self, options: &RenderOptions) -> SvgRequest {
        let mut request = SvgRequest::default()
            .with_environment(self.build_environment())
            .with_layout(Self::build_layout_options(options))
            .with_output_profile(SvgOutputProfile::MermaidV12Parity)
            .with_pipeline(SvgPipeline::resvg_safe());
        request.options.diagram_id.clone_from(&options.diagram_id);
        if let Some(theme) = &self.compiled_theme {
            request = request.with_native_theme(theme.clone());
        }
        request
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "CSS font sizes are positive finite values well within f32 range"
)]
const fn cast_f64_to_f32(value: f64) -> f32 {
    value as f32
}

fn should_retry_with_parity(err: &RenderError) -> bool {
    matches!(err, RenderError::Svg(_) | RenderError::TargetAdmission(_))
}

fn map_render_error(err: RenderError) -> DiagramError {
    match err {
        RenderError::Cancelled(_) => DiagramError::Cancelled,
        RenderError::ResourceLimitExceeded(limit) => DiagramError::ResourceLimit(limit.to_string()),
        RenderError::NoDiagram => DiagramError::Syntax("No Mermaid diagram detected".to_owned()),
        RenderError::Parse(diag) => DiagramError::Syntax(diag.to_string()),
        RenderError::Theme(theme) => DiagramError::Theme(theme.to_string()),
        RenderError::Svg(svg_err) => {
            let msg = svg_err.to_string();
            if msg.contains("unsupported") || msg.contains("Unsupported") {
                DiagramError::Unsupported(msg)
            } else {
                DiagramError::Render(msg)
            }
        }
        other => DiagramError::Render(other.to_string()),
    }
}
