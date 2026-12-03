use laravel::config::Section;

pub const MIN_DIMENSION: u32 = 200;
pub const MAX_DIMENSION: u32 = 2400;
pub const DEFAULT_WIDTH: u32 = 1200;
pub const DEFAULT_HEIGHT: u32 = 630;
pub const DEFAULT_CACHE_TTL_SECS: u64 = 86_400;
pub const DEFAULT_MAX_SVG_BYTES: usize = 512 * 1024;
pub const DEFAULT_FONT_FAMILY: &str = "DejaVu Sans, Noto Sans, Liberation Sans, sans-serif";
pub const MIN_CONCURRENT_RENDERS: usize = 1;
pub const MAX_CONCURRENT_RENDERS: usize = 64;
pub const DEFAULT_MAX_CONCURRENT_RENDERS: usize = 4;
pub const DEFAULT_MAX_DATA_URI_BYTES: usize = 256 * 1024;
pub const DEFAULT_RENDER_QUEUE_TIMEOUT_MS: u64 = 5_000;

/// Configuration for OpenGraph image rendering.
///
/// Discovered automatically when [`crate::OgImageServiceProvider`] is registered.
#[derive(Debug, Clone, Section)]
#[non_exhaustive]
pub struct OgImageConfig {
    /// Default output PNG width in pixels (clamped to `200..=2400`).
    #[env("OG_IMAGE_WIDTH", default = 1200)]
    pub width: u32,

    /// Default output PNG height in pixels (clamped to `200..=2400`).
    #[env("OG_IMAGE_HEIGHT", default = 630)]
    pub height: u32,

    /// Cache TTL in seconds for rendered PNGs (`0` disables server-side caching).
    #[env("OG_IMAGE_CACHE_TTL_SECS", default = 86400)]
    pub cache_ttl_secs: u64,

    /// Maximum allowed SVG byte length before parsing (minimum effective value: 1024 bytes).
    #[env("OG_IMAGE_MAX_SVG_BYTES", default = 524288)]
    pub max_svg_bytes: usize,

    /// Default CSS font-family fallback list used on rendered cards.
    #[env(
        "OG_IMAGE_DEFAULT_FONT_FAMILY",
        default = "DejaVu Sans, Noto Sans, Liberation Sans, sans-serif"
    )]
    pub default_font_family: String,

    /// Whether to load system fonts once when constructing the renderer.
    #[env("OG_IMAGE_LOAD_SYSTEM_FONTS", default = true)]
    pub load_system_fonts: bool,

    /// Optional comma-separated list of TTF/OTF font file paths to register at boot.
    #[env("OG_IMAGE_FONT_PATHS", default = "")]
    pub font_paths: String,

    /// Maximum concurrent blocking SVG-to-PNG rasterizations (clamped to `1..=64`).
    #[env("OG_IMAGE_MAX_CONCURRENT_RENDERS", default = 4)]
    pub max_concurrent_renders: usize,

    /// Whether to permit base64 raster `data:` URIs (`png`, `jpeg`, `webp`, `gif`) in SVG `<image>`
    /// elements. Disabled by default to guard against compressed raster bombs.
    #[env("OG_IMAGE_ALLOW_DATA_URI_IMAGES", default = false)]
    pub allow_data_uri_images: bool,

    /// Maximum allowed byte length for an inline base64 raster `data:` URI payload when
    /// `allow_data_uri_images` is `true` (bounded by `max_svg_bytes`).
    #[env("OG_IMAGE_MAX_DATA_URI_BYTES", default = 262144)]
    pub max_data_uri_bytes: usize,

    /// Maximum time in milliseconds to wait for a render concurrency permit before returning
    /// `503 Service Unavailable` (`0` fails immediately when all render slots are busy).
    #[env("OG_IMAGE_RENDER_QUEUE_TIMEOUT_MS", default = 5000)]
    pub render_queue_timeout_ms: u64,
}

impl OgImageConfig {
    /// Returns the configured width clamped to [`MIN_DIMENSION`]..=[`MAX_DIMENSION`].
    #[must_use]
    pub fn clamped_width(&self) -> u32 {
        self.width.clamp(MIN_DIMENSION, MAX_DIMENSION)
    }

    /// Returns the configured height clamped to [`MIN_DIMENSION`]..=[`MAX_DIMENSION`].
    #[must_use]
    pub fn clamped_height(&self) -> u32 {
        self.height.clamp(MIN_DIMENSION, MAX_DIMENSION)
    }

    /// Returns the configured maximum concurrent renders clamped to
    /// [`MIN_CONCURRENT_RENDERS`]..=[`MAX_CONCURRENT_RENDERS`].
    #[must_use]
    pub fn clamped_max_concurrent_renders(&self) -> usize {
        self.max_concurrent_renders
            .clamp(MIN_CONCURRENT_RENDERS, MAX_CONCURRENT_RENDERS)
    }

    /// Returns the configured font family, falling back to [`DEFAULT_FONT_FAMILY`] if blank.
    #[must_use]
    pub fn effective_font_family(&self) -> &str {
        let trimmed = self.default_font_family.trim();
        if trimmed.is_empty() {
            DEFAULT_FONT_FAMILY
        } else {
            trimmed
        }
    }

    /// Returns the configured maximum SVG byte budget (at least 1 KiB).
    #[must_use]
    pub fn effective_max_svg_bytes(&self) -> usize {
        self.max_svg_bytes.max(1024)
    }

    /// Returns the effective maximum byte length for base64 `data:` URI payloads.
    #[must_use]
    pub fn effective_max_data_uri_bytes(&self) -> usize {
        self.max_data_uri_bytes.min(self.effective_max_svg_bytes())
    }

    /// Parses comma-separated boot-time font file paths from [`Self::font_paths`].
    #[must_use]
    pub fn parsed_font_paths(&self) -> Vec<&str> {
        self.font_paths
            .split(',')
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .collect()
    }
}
