use laravel::errors::Status;

/// Errors returned by OpenGraph SVG generation, PNG rasterization, and font loading.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Status)]
#[non_exhaustive]
pub enum OgImageError {
    #[error("Invalid OG image dimension: {0}")]
    #[status(422)]
    InvalidDimensions(String),

    #[error("Invalid hex color value ({0}); expected #RGB or #RRGGBB.")]
    #[status(422)]
    InvalidColor(String),

    #[error("Invalid OG card input: {0}")]
    #[status(422)]
    InvalidInput(String),

    #[error("SVG payload of {actual} bytes exceeds maximum allowed size of {max} bytes.")]
    #[status(413)]
    SvgTooLarge { actual: usize, max: usize },

    #[error("SVG contains {actual} elements; maximum allowed is {max}.")]
    #[status(413)]
    SvgTooManyElements { actual: usize, max: usize },

    #[error("External or unsafe SVG resource reference blocked: {0}")]
    #[status(400)]
    ExternalResourceBlocked(String),

    #[error("Failed to parse SVG document: {0}")]
    #[status(422)]
    SvgParse(String),

    #[error(
        "No fonts are loaded in the OG image renderer; enable system fonts, set OG_IMAGE_FONT_PATHS, or register custom font bytes."
    )]
    #[status(500)]
    NoFontsLoaded,

    #[error("OG image renderer is busy; maximum concurrent render capacity reached.")]
    #[status(503)]
    Busy,

    #[error("Failed to rasterize SVG to PNG: {0}")]
    #[status(500)]
    Render(String),

    #[error("Failed to load font data: {0}")]
    #[status(500)]
    FontLoad(String),
}
