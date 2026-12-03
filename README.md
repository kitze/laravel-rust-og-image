# laravel-rust-og-image

Pure-Rust dynamic OpenGraph PNG image generator (`resvg` + `tiny-skia`) and `laravel::head` SEO metadata helper for **Laravel for Rust** (`laravel-rust = "0.1.6"`).

## Features

- Pure-Rust SVG-to-PNG rasterization powered by `resvg` + `tiny-skia` — zero Node.js, Chromium, or Satori runtime dependencies.
- Atomic font snapshot (`Arc<RwLock<FontSnapshot>>`): scans system fonts once off the async executor (`tokio::task::spawn_blocking`) and/or loads boot-time fonts via `OG_IMAGE_FONT_PATHS` or `register_font_bytes` (SHA-256 deduplicated, zero per-request leak).
- Fails explicitly with `OgImageError::NoFontsLoaded` (`500`) if zero font faces are loaded rather than silently returning and caching a blank text-less card.
- Admission control & cache-stampede protection: bounded concurrency via `OG_IMAGE_MAX_CONCURRENT_RENDERS` (`Arc<Semaphore>` with permit moved inside `spawn_blocking` so cancelled requests cannot release slots early) and per-key single-flight deduplication so concurrent identical misses rasterize once.
- Declarative `OgCard` builder with upfront field byte-length caps, strict `#RGB`/`#RRGGBB` hex color validation, XML 1.0 character filtering (`U+FFFE`/`U+FFFF`/C0 controls stripped), XML escaping, bounded streaming word wrapping, uppercase-aware eyebrow measurement, and clipped/scaled trusted `custom_mark_svg` (`viewBox="0 0 140 140" overflow="hidden"`).
- SSRF / LFI hardening: enforces `OG_IMAGE_MAX_SVG_BYTES` and element count limits inside the blocking worker, disables `resources_dir`, forbids DTD/`<!ENTITY` and `<script>` tags, blocks external `<image>` hrefs, and disables `data:` URI images by default (`OG_IMAGE_ALLOW_DATA_URI_IMAGES=false`) with base64 byte & decoded pixel dimension caps when opted in.
- Strong SHA-256 `ETag` computed from the final rendered PNG bytes, PNG magic/IHDR validation on cache hits, `renderer.etag_for(&card)` for zero-decode `304` checks, `RenderedOgImage::from_png`, explicit `public_png_response` / `private_png_response` cache policies, and RFC 9110-compliant `If-None-Match` handling (quoted commas, case-sensitive `W/`, `GET`/`HEAD` only).
- `PageSeo` + `build_head` / `try_build_head` / `apply_page_seo` merging OpenGraph, Twitter Cards, canonical URLs, and JSON-LD (including `@graph` and array `@type`) safely into `laravel::head` without fabricating unknown image dimensions or MIME types.
- `#![forbid(unsafe_code)]`.

## Security Notes

- **User-derived card text:** If your route builds an `OgCard` from query parameters (e.g. `?title=...`), sign URLs or rate-limit the endpoint so unauthenticated callers cannot force unbounded distinct renders or fill your cache.
- **Public vs. private caching:** Use `public_png_response` (or `png_response`) **only** for public cards. Use `private_png_response` (`Cache-Control: private, no-store`) for authenticated, personalized, or tenant-scoped images. Server-side `laravel::cache` storage (`OG_IMAGE_CACHE_TTL_SECS`) is independent of HTTP `Cache-Control`.
- **Raw SVG API (`render_svg_to_png`):** Intended for trusted, developer-authored SVGs. It is not a general browser SVG sanitizer.
- **Deterministic cross-host output:** Enabling `OG_IMAGE_LOAD_SYSTEM_FONTS=true` makes rendered pixels dependent on host-installed fonts. For deterministic containers, set `OG_IMAGE_LOAD_SYSTEM_FONTS=false` and provide fixed fonts via `OG_IMAGE_FONT_PATHS` or boot-time `register_font_bytes`.
- **Boot-time font registration:** Always register custom fonts at application boot (via `OG_IMAGE_FONT_PATHS` or a boot hook), not inside per-request handlers.

## Install

```toml
[dependencies]
laravel-rust-og-image = { git = "https://github.com/kitze/laravel-rust-og-image" }
```

Register `OgImageServiceProvider` in `src/app.rs`:

```rust
Application::configure()
    .with_providers(|providers| {
        providers.add(laravel_rust_og_image::OgImageServiceProvider);
    })
```

## Configuration

| Variable | Default | Notes |
| --- | --- | --- |
| `OG_IMAGE_WIDTH` | `1200` | Default PNG width in pixels (clamped `200..=2400`). |
| `OG_IMAGE_HEIGHT` | `630` | Default PNG height in pixels (clamped `200..=2400`). |
| `OG_IMAGE_CACHE_TTL_SECS` | `86400` | Server-side `laravel::cache` TTL in seconds (`0` disables server caching). |
| `OG_IMAGE_MAX_SVG_BYTES` | `524288` | Maximum SVG byte size accepted before parsing (512 KiB, floor 1 KiB). |
| `OG_IMAGE_DEFAULT_FONT_FAMILY` | `DejaVu Sans, Noto Sans, Liberation Sans, sans-serif` | Default CSS font-family stack for cards. |
| `OG_IMAGE_LOAD_SYSTEM_FONTS` | `true` | Scan system fonts once on a blocking thread when constructing `OgImageRenderer`. |
| `OG_IMAGE_FONT_PATHS` | `""` | Optional comma-separated TTF/OTF font file paths loaded at boot. |
| `OG_IMAGE_MAX_CONCURRENT_RENDERS` | `4` | Maximum concurrent blocking PNG rasterizations (clamped `1..=64`). |
| `OG_IMAGE_ALLOW_DATA_URI_IMAGES` | `false` | Allow bounded base64 raster `data:` URIs in `<image>` elements (`false` by default). |
| `OG_IMAGE_MAX_DATA_URI_BYTES` | `262144` | Max base64 payload bytes per raster `data:` URI when enabled (256 KiB). |
| `OG_IMAGE_RENDER_QUEUE_TIMEOUT_MS` | `5000` | Max milliseconds to wait for a render permit before returning `503 Busy` (`0` fails immediately). |

## Usage

### Rendering a public OpenGraph PNG route (with fast `304` check)

```rust
use laravel::container::Inject;
use laravel::http::{Request, Response};
use laravel_rust_og_image::{
    OgCard, OgImageRenderer, if_none_match_matches, not_modified_response, public_png_response,
};

pub async fn og_card(
    renderer: Inject<OgImageRenderer>,
    request: Request,
) -> laravel::Result<Response> {
    let card = OgCard::new("Hello from Laravel for Rust")
        .subtitle("Dynamic OpenGraph PNGs rendered in pure Rust.")
        .eyebrow("Engineering")
        .badge("v1.0")
        .footer("example.com");

    // Optional fast path: avoid fetching/decoding cached PNG on conditional 304 requests.
    if let Some(etag) = renderer.etag_for(&card).await? {
        if if_none_match_matches(&request, &etag) {
            return Ok(not_modified_response(
                &etag,
                "public, max-age=86400, stale-while-revalidate=604800",
            ));
        }
    }

    let rendered = renderer.render_card_png(&card).await?;
    Ok(public_png_response(rendered, &request, 86_400))
}
```

### Rendering a personalized/private card

```rust
use laravel_rust_og_image::{OgCard, OgImageRenderer, private_png_response};

let rendered = renderer.render_card_png(&card).await?;
Ok(private_png_response(rendered, &request)) // Cache-Control: private, no-store
```

### Registering custom fonts at boot

Prefer setting `OG_IMAGE_FONT_PATHS=/app/fonts/Inter-Bold.ttf,/app/fonts/Inter-Regular.ttf`, or register embedded bytes once during application boot:

```rust
const BRAND_FONT: &[u8] = include_bytes!("../resources/fonts/Inter-Bold.ttf");

renderer.register_font_bytes(BRAND_FONT)?;
```

### Applying per-page SEO metadata with `laravel::head`

```rust
use laravel::head::{ImageType, OgType};
use laravel_rust_og_image::{PageSeo, apply_page_seo};
use serde_json::json;

apply_page_seo(
    &PageSeo::new("Pure-Rust OpenGraph Images")
        .description("Zero headless browsers, instant PNG rendering.")
        .canonical_url("https://example.com/posts/og-images")
        .og_image_url("/og/posts/og-images.png")
        .og_image_size(1200, 630)
        .og_image_type(ImageType::Png)
        .og_image_alt("Pure-Rust OpenGraph Images")
        .og_type(OgType::Article)
        .twitter_handle("@example")
        .site_name("Example")
        .json_ld(json!({
            "@type": "Article",
            "headline": "Pure-Rust OpenGraph Images"
        })),
);
```

## License

MIT — see [LICENSE](LICENSE).
