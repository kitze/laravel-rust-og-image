#![forbid(unsafe_code)]
//! Pure-Rust dynamic OpenGraph PNG image generator (`resvg` + `tiny-skia`) and
//! `laravel::head` SEO metadata helper for Laravel for Rust.

pub mod card;
pub mod config;
pub mod error;
pub mod head;
pub mod renderer;
pub mod response;

use laravel::config::{Config, Env};
use laravel::container::Registrar;
use laravel::foundation::ServiceProvider;

pub use crate::card::{
    MAX_BADGE_BYTES, MAX_CUSTOM_MARK_SVG_BYTES, MAX_EYEBROW_BYTES, MAX_FONT_FAMILY_BYTES,
    MAX_FOOTER_BYTES, MAX_SUBTITLE_BYTES, MAX_TITLE_BYTES, OgCard, escape_xml, validate_dimensions,
    validate_hex_color, wrap_text,
};
pub use crate::config::{
    DEFAULT_CACHE_TTL_SECS, DEFAULT_FONT_FAMILY, DEFAULT_HEIGHT, DEFAULT_MAX_CONCURRENT_RENDERS,
    DEFAULT_MAX_DATA_URI_BYTES, DEFAULT_MAX_SVG_BYTES, DEFAULT_RENDER_QUEUE_TIMEOUT_MS,
    DEFAULT_WIDTH, MAX_CONCURRENT_RENDERS, MAX_DIMENSION, MIN_CONCURRENT_RENDERS, MIN_DIMENSION,
    OgImageConfig,
};
pub use crate::error::OgImageError;
pub use crate::head::{PageSeo, apply_page_seo, build_head, try_build_head};
pub use crate::renderer::{OgImageRenderer, RenderedOgImage, compute_png_etag};
pub use crate::response::{
    format_public_cache_control, if_none_match_matches, not_modified_response, png_response,
    png_response_with_cache_control, private_png_response, public_not_modified_response,
    public_png_response,
};

/// Registers [`OgImageConfig`] discovery and a singleton [`OgImageRenderer`] in the container.
///
/// Runs initial system font discovery and `OG_IMAGE_FONT_PATHS` loading on a blocking Tokio
/// thread via `tokio::task::spawn_blocking` so async worker threads are not stalled during boot.
pub struct OgImageServiceProvider;

impl ServiceProvider for OgImageServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        config.discover(env!("CARGO_CRATE_NAME"), env);
    }

    fn register(&self, app: &mut Registrar) {
        app.singleton(async |app| {
            let config = app.config().section::<OgImageConfig>().clone();
            let renderer = tokio::task::spawn_blocking(move || OgImageRenderer::try_new(config))
                .await
                .map_err(|err| {
                    OgImageError::Render(format!("font initialization task failed: {err}"))
                })??;
            Ok(renderer)
        });
    }
}
