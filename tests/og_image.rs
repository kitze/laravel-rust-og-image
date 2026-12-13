use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use laravel::cache;
use laravel::container::Inject;
use laravel::foundation::ApplicationBuilder;
use laravel::head::{self, ImageType, OgType};
use laravel::http::{Method, Request, Response};
use laravel::testing::prelude::*;
use laravel_rust_og_image::{
    MAX_BADGE_BYTES, MAX_CUSTOM_MARK_SVG_BYTES, MAX_EYEBROW_BYTES, MAX_FONT_FAMILY_BYTES,
    MAX_FOOTER_BYTES, MAX_SUBTITLE_BYTES, MAX_TITLE_BYTES, OgCard, OgImageConfig, OgImageError,
    OgImageRenderer, OgImageServiceProvider, PageSeo, RenderedOgImage, apply_page_seo, build_head,
    escape_xml, format_public_cache_control, if_none_match_matches, not_modified_response,
    png_response, private_png_response, public_not_modified_response, public_png_response,
    try_build_head, validate_hex_color, wrap_text,
};
use resvg::tiny_skia::Pixmap;
use serde_json::json;

const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

fn find_system_ttf_font() -> Option<PathBuf> {
    let candidates = [
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/Adwaita/AdwaitaSans-Regular.ttf",
        "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        "/usr/share/fonts/noto/NotoSans-Regular.ttf",
    ];
    candidates
        .iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
}

fn find_second_system_ttf_font(first: &Path) -> Option<PathBuf> {
    let candidates = [
        "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf",
        "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
        "/usr/share/fonts/Adwaita/AdwaitaMono-Regular.ttf",
        "/usr/share/fonts/Adwaita/AdwaitaSans-Regular.ttf",
    ];
    candidates
        .iter()
        .map(PathBuf::from)
        .find(|p| p.exists() && p.as_path() != first)
}

fn configure_app() -> ApplicationBuilder {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("APP_NAME", "Acme"),
            ("APP_URL", "https://acme.test"),
            ("CACHE_STORE", "memory"),
            ("OG_IMAGE_WIDTH", "1200"),
            ("OG_IMAGE_HEIGHT", "630"),
            ("OG_IMAGE_CACHE_TTL_SECS", "3600"),
            ("OG_IMAGE_LOAD_SYSTEM_FONTS", "true"),
        ])
        .with_providers(|providers| {
            providers.add(OgImageServiceProvider);
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get(
                    "/og/post.png",
                    async |renderer: Inject<OgImageRenderer>, request: Request| -> laravel::Result<Response> {
                        let card = OgCard::new("Building Pure-Rust OpenGraph Images")
                            .subtitle("Zero headless browsers, deterministic ETags, and instant PNG rendering.")
                            .eyebrow("Engineering")
                            .badge("Rust 2024")
                            .footer("acme.test/blog/pure-rust-og");
                        let rendered = renderer.render_card_png(&card).await?;
                        Ok(png_response(rendered, &request))
                    },
                );
                route.post(
                    "/og/post.png",
                    async |renderer: Inject<OgImageRenderer>, request: Request| -> laravel::Result<Response> {
                        let card = OgCard::new("Building Pure-Rust OpenGraph Images");
                        let rendered = renderer.render_card_png(&card).await?;
                        Ok(png_response(rendered, &request))
                    },
                );
                route.get(
                    "/og/private.png",
                    async |renderer: Inject<OgImageRenderer>, request: Request| -> laravel::Result<Response> {
                        let card = OgCard::new("Tenant Secret Dashboard")
                            .subtitle("Must never be cached by shared proxies.");
                        let rendered = renderer.render_card_png(&card).await?;
                        Ok(private_png_response(rendered, &request))
                    },
                );
                route.get(
                    "/og/public-custom.png",
                    async |renderer: Inject<OgImageRenderer>, request: Request| -> laravel::Result<Response> {
                        let card = OgCard::new("Custom TTL Public Card");
                        let rendered = renderer.render_card_png(&card).await?;
                        Ok(public_png_response(rendered, &request, 600))
                    },
                );
                route.get(
                    "/og/fast-304.png",
                    async |renderer: Inject<OgImageRenderer>, request: Request| -> laravel::Result<Response> {
                        let card = OgCard::new("Fast 304 Conditional Card");
                        if let Some(etag) = renderer.etag_for(&card).await?
                            && if_none_match_matches(&request, &etag)
                        {
                            return Ok(public_not_modified_response(&etag, 3600));
                        }
                        let rendered = renderer.render_card_png(&card).await?;
                        Ok(public_png_response(rendered, &request, 3600))
                    },
                );
                route.get(
                    "/og/quoted-comma",
                    async |request: Request| -> Response {
                        let fake_etag = "\"tag,with,commas\"";
                        if if_none_match_matches(&request, fake_etag) {
                            return not_modified_response(fake_etag, "private, no-store");
                        }
                        Response::new("miss")
                            .with_header("etag", fake_etag)
                            .with_header("cache-control", "private, no-store")
                    },
                );
                route.get("/blog/post", async || -> laravel::Result<Response> {
                    let seo = PageSeo::new("Pure-Rust OpenGraph Images")
                        .description("Fast SVG-to-PNG cards powered by resvg and tiny-skia.")
                        .canonical_url("https://acme.test/blog/post")
                        .og_image_url("/og/post.png")
                        .og_image_size(1200, 630)
                        .og_image_type(ImageType::Png)
                        .og_image_alt("Pure-Rust OpenGraph card preview")
                        .og_type(OgType::Article)
                        .twitter_handle("acmedev")
                        .site_name("Acme Engineering")
                        .json_ld(json!({
                            "@type": "Article",
                            "headline": "Pure-Rust OpenGraph Images",
                            "author": {
                                "@type": "Person",
                                "name": "Kitze"
                            }
                        }));
                    apply_page_seo(&seo);
                    let head_html = head::render()?;
                    Ok(Response::new(format!(
                        "<!doctype html><html><head>{}</head><body>ok</body></html>",
                        head_html.as_str()
                    ))
                    .with_header("content-type", "text/html; charset=utf-8"))
                });
                route.get("/blog/external-jpeg", async || -> laravel::Result<Response> {
                    let seo = PageSeo::new("External Image Page")
                        .og_image_url("https://cdn.acme.test/photo.jpg")
                        .twitter_handle("   ");
                    apply_page_seo(&seo);
                    let head_html = head::render()?;
                    Ok(Response::new(format!(
                        "<!doctype html><html><head>{}</head><body>ok</body></html>",
                        head_html.as_str()
                    ))
                    .with_header("content-type", "text/html; charset=utf-8"))
                });
                route.get("/blog/xss-and-graph", async || -> laravel::Result<Response> {
                    let seo = PageSeo::new("Title </title><script>alert(1)</script>")
                        .description("Desc \" onclick=\"alert(1)")
                        .twitter_handle("  @  ")
                        .json_ld(json!({
                            "@graph": [
                                {
                                    "@type": ["Article", "NewsArticle"],
                                    "headline": "Breakout </script><script>alert(1)</script> & safe"
                                },
                                {
                                    "@type": "WebSite",
                                    "name": "Acme & <Co>"
                                }
                            ]
                        }));
                    apply_page_seo(&seo);
                    let head_html = head::render()?;
                    Ok(Response::new(format!(
                        "<!doctype html><html><head>{}</head><body>ok</body></html>",
                        head_html.as_str()
                    ))
                    .with_header("content-type", "text/html; charset=utf-8"))
                });
            });
        })
}

fn create_app() -> Application {
    configure_app().create()
}

fn png_ihdr_dimensions(png: &[u8]) -> (u32, u32) {
    assert!(png.len() >= 24, "PNG buffer too short: {}", png.len());
    assert_eq!(&png[..8], PNG_MAGIC, "invalid PNG magic header");
    assert_eq!(&png[12..16], b"IHDR", "missing IHDR chunk");
    let width = u32::from_be_bytes(png[16..20].try_into().unwrap());
    let height = u32::from_be_bytes(png[20..24].try_into().unwrap());
    (width, height)
}

#[laravel::test(app = create_app)]
async fn renders_valid_1200x630_png_with_real_glyphs_and_verified_cache_hit(
    app: Application,
) -> laravel::Result<()> {
    let renderer = app.resolve::<OgImageRenderer>().await;
    assert!(
        renderer.loaded_font_faces() > 0,
        "expected system fonts to be loaded"
    );

    // Compare two cards differing ONLY in title text (identical palette, no mark/badge/footer).
    let card_a = OgCard::new("Laravel for Rust OG Cards");
    let card_b = OgCard::new("Completely Different Typography");
    let card_empty = OgCard::new("");

    let rendered_a = renderer.render_card_png(&card_a).await?;
    let renders_after_a = renderer.render_count();
    let rendered_b = renderer.render_card_png(&card_b).await?;
    let rendered_empty = renderer.render_card_png(&card_empty).await?;

    assert_eq!(rendered_a.width, 1200);
    assert_eq!(rendered_a.height, 630);
    assert_eq!(png_ihdr_dimensions(&rendered_a.png), (1200, 630));

    // Real glyphs must alter rendered PNG bytes and strong PNG-derived ETag when ONLY title differs.
    assert_ne!(rendered_a.png, rendered_b.png);
    assert_ne!(rendered_a.etag, rendered_b.etag);
    assert_ne!(rendered_a.png, rendered_empty.png);
    assert_ne!(rendered_a.etag, rendered_empty.etag);

    let pixmap = Pixmap::decode_png(&rendered_a.png).expect("valid decodable PNG");
    let mut unique_colors = HashSet::new();
    for px in pixmap.pixels().iter().step_by(29) {
        unique_colors.insert((px.red(), px.green(), px.blue(), px.alpha()));
    }
    assert!(
        unique_colors.len() > 20,
        "expected rich rendered pixels, found only {} unique colors",
        unique_colors.len()
    );

    // Second render of card_a must hit cache without incrementing render_count.
    let before_cache_hit = renderer.render_count();
    let cached = renderer.render_card_png(&card_a).await?;
    assert_eq!(renderer.render_count(), before_cache_hit);
    assert_eq!(cached.etag, rendered_a.etag);
    assert_eq!(cached.png, rendered_a.png);
    assert!(renders_after_a >= 1);

    // etag_for returns the exact cached PNG ETag without rasterizing.
    let fast_etag = renderer.etag_for(&card_a).await?;
    assert_eq!(fast_etag.as_deref(), Some(rendered_a.etag.as_str()));
    assert_eq!(renderer.render_count(), before_cache_hit);

    // RenderedOgImage::from_png produces the exact same strong PNG-bytes ETag.
    let wrapped = RenderedOgImage::from_png(rendered_a.png.clone(), 1200, 630);
    assert_eq!(wrapped.etag, rendered_a.etag);

    // Config clamping bounds check.
    let mut clamped = OgImageConfig::default();
    clamped.width = 10;
    clamped.height = 9999;
    clamped.max_concurrent_renders = 999;
    assert_eq!(clamped.clamped_width(), 200);
    assert_eq!(clamped.clamped_height(), 2400);
    assert_eq!(clamped.clamped_max_concurrent_renders(), 64);
    clamped.max_concurrent_renders = 0;
    assert_eq!(clamped.clamped_max_concurrent_renders(), 1);

    Ok(())
}

#[tokio::test]
async fn returns_no_fonts_loaded_error_and_deduplicates_font_registration() {
    let mut cfg = OgImageConfig::default();
    cfg.load_system_fonts = false;
    cfg.cache_ttl_secs = 0;

    let renderer = OgImageRenderer::new(cfg);
    assert_eq!(renderer.loaded_font_faces(), 0);

    // H2: Rendering a card with zero loaded fonts MUST return Err(NoFontsLoaded), not a blank PNG!
    let card = OgCard::new("Must Not Render Blank");
    assert!(matches!(
        renderer.render_card_png(&card).await,
        Err(OgImageError::NoFontsLoaded)
    ));
    assert!(matches!(
        renderer.etag_for(&card).await,
        Err(OgImageError::NoFontsLoaded)
    ));

    // Reject empty and corrupt font payloads.
    assert!(matches!(
        renderer.register_font_bytes(&[]),
        Err(OgImageError::FontLoad(_))
    ));
    assert!(matches!(
        renderer.register_font_bytes(b"not a valid ttf font"),
        Err(OgImageError::FontLoad(_))
    ));

    let font_path = find_system_ttf_font().expect("expected at least one system TTF font");
    let font_bytes = std::fs::read(&font_path).expect("read system font");

    let first_added = renderer
        .register_font_bytes(&font_bytes)
        .expect("loads font bytes");
    assert!(first_added >= 1);
    let faces_after_first = renderer.loaded_font_faces();

    let first_render = renderer.render_card_png(&card).await.expect("renders PNG");
    assert_eq!(png_ihdr_dimensions(&first_render.png), (1200, 630));

    // H3: Calling register_font_bytes again with identical bytes MUST be a no-op (zero leak, zero XOR flip-flop).
    let second_added = renderer
        .register_font_bytes(&font_bytes)
        .expect("duplicate registration is idempotent");
    assert_eq!(second_added, 0);
    assert_eq!(renderer.loaded_font_faces(), faces_after_first);

    let second_render = renderer.render_card_png(&card).await.expect("renders PNG");
    assert_eq!(second_render.etag, first_render.etag);
    assert_eq!(second_render.png, first_render.png);

    // Boot-time OG_IMAGE_FONT_PATHS loads font via try_new and rejects nonexistent paths.
    let mut path_cfg = OgImageConfig::default();
    path_cfg.load_system_fonts = false;
    path_cfg.font_paths = font_path.display().to_string();
    let from_paths = OgImageRenderer::try_new(path_cfg).expect("loads OG_IMAGE_FONT_PATHS");
    assert!(from_paths.loaded_font_faces() >= 1);

    let mut bad_path_cfg = OgImageConfig::default();
    bad_path_cfg.load_system_fonts = false;
    bad_path_cfg.font_paths = "/nonexistent/missing-font.ttf".to_owned();
    let err = OgImageRenderer::try_new(bad_path_cfg).expect_err("missing font path must fail");
    assert!(matches!(err, OgImageError::FontLoad(_)));
    assert!(
        !err.to_string().contains("/nonexistent/missing-font.ttf"),
        "FontLoad error must not leak full filesystem path: {err}"
    );

    // Registering a second distinct font adds faces cleanly.
    if let Some(second_font) = find_second_system_ttf_font(&font_path) {
        let added = from_paths
            .register_font_file(&second_font)
            .expect("loads second font");
        assert!(added >= 1);
    }
}

#[tokio::test]
async fn coalesces_concurrent_identical_renders_via_single_flight_and_enforces_concurrency_limit() {
    let font_path = find_system_ttf_font().expect("expected system font");
    let mut cfg = OgImageConfig::default();
    cfg.load_system_fonts = false;
    cfg.cache_ttl_secs = 0; // Single-flight must deduplicate even without cache!
    cfg.font_paths = font_path.display().to_string();
    cfg.max_concurrent_renders = 2;

    let renderer = Arc::new(OgImageRenderer::try_new(cfg).expect("renderer with font"));
    let card = Arc::new(
        OgCard::new("Single-Flight Concurrency Test")
            .subtitle("Eight parallel callers should trigger exactly one rasterization."),
    );

    let mut handles = Vec::new();
    for _ in 0..8 {
        let r = Arc::clone(&renderer);
        let c = Arc::clone(&card);
        handles.push(tokio::spawn(async move { r.render_card_png(&c).await }));
    }

    let mut results = Vec::new();
    for h in handles {
        results.push(h.await.expect("task joined").expect("render succeeded"));
    }

    assert_eq!(
        renderer.render_count(),
        1,
        "expected exactly 1 rasterization for 8 concurrent identical misses"
    );
    for r in &results[1..] {
        assert_eq!(r.etag, results[0].etag);
        assert_eq!(r.png, results[0].png);
    }

    // Verify Busy (503) when render_queue_timeout_ms = 0 and all permits are saturated.
    let mut busy_cfg = OgImageConfig::default();
    busy_cfg.load_system_fonts = false;
    busy_cfg.cache_ttl_secs = 0;
    busy_cfg.font_paths = font_path.display().to_string();
    busy_cfg.max_concurrent_renders = 1;
    busy_cfg.render_queue_timeout_ms = 0;

    let busy_renderer = Arc::new(OgImageRenderer::try_new(busy_cfg).expect("busy renderer"));
    let mut busy_handles = Vec::new();
    for i in 0..6 {
        let r = Arc::clone(&busy_renderer);
        busy_handles.push(tokio::spawn(async move {
            let distinct = OgCard::new(format!("Distinct Heavy Card #{i}"))
                .size(2000, 1200)
                .subtitle("Different keys force distinct permits simultaneously.");
            r.render_card_png(&distinct).await
        }));
    }

    let mut saw_ok = 0;
    let mut saw_busy = 0;
    for h in busy_handles {
        match h.await.expect("joined") {
            Ok(_) => saw_ok += 1,
            Err(OgImageError::Busy) => saw_busy += 1,
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }
    assert!(saw_ok >= 1);
    assert!(
        saw_busy >= 1,
        "expected at least one 503 Busy rejection with max_concurrent_renders=1 and timeout=0"
    );
}

#[tokio::test]
async fn strips_xml_noncharacters_enforces_field_caps_scales_mark_and_measures_upper_eyebrow() {
    let font_path = find_system_ttf_font().expect("expected system font");
    let mut cfg = OgImageConfig::default();
    cfg.load_system_fonts = false;
    cfg.cache_ttl_secs = 0;
    cfg.font_paths = font_path.display().to_string();
    let renderer = OgImageRenderer::try_new(cfg).expect("renderer");

    // XML 1.0 illegal noncharacters U+FFFE, U+FFFF, and C0 controls must be stripped cleanly.
    let escaped = escape_xml("ok\u{FFFE}\u{FFFF}\x00\x07&<>");
    assert_eq!(escaped, "ok&amp;&lt;&gt;");

    let card_with_nonchars = OgCard::new("Hello \u{FFFE}World\u{FFFF}\x00!")
        .subtitle("Sub \u{FFFF} text")
        .eyebrow("engineering \u{FFFE} update with a very long uppercase label that must truncate cleanly")
        .badge("v1\u{FFFF}")
        .footer("acme.test\u{FFFE}")
        .custom_mark_svg(r##"<circle cx="70" cy="70" r="60" fill="#6366F1"/>"##)
        .size(2400, 1260);

    let svg = renderer
        .render_card_svg(&card_with_nonchars)
        .expect("builds valid XML");
    assert!(!svg.contains('\u{FFFE}'));
    assert!(!svg.contains('\u{FFFF}'));
    assert!(!svg.contains('\0'));

    // custom_mark_svg must be wrapped in scaled clipped <svg ... viewBox="0 0 140 140" overflow="hidden">.
    assert!(
        svg.contains(r#"viewBox="0 0 140 140" overflow="hidden">"#),
        "expected clipped nested <svg> for custom_mark_svg:\n{svg}"
    );

    // Must rasterize cleanly to 2400x1260 without SvgParse error!
    let rendered = renderer
        .render_card_png(&card_with_nonchars)
        .await
        .expect("renders card with stripped nonchars and scaled mark");
    assert_eq!(png_ihdr_dimensions(&rendered.png), (2400, 1260));

    // Also render at minimum size 200x200 with a mark.
    let small_card = OgCard::new("Tiny")
        .eyebrow("small")
        .custom_mark_svg(r##"<rect x="0" y="0" width="200" height="200" fill="#EC4899"/>"##)
        .size(200, 200);
    let small_rendered = renderer
        .render_card_png(&small_card)
        .await
        .expect("renders 200x200 card");
    assert_eq!(png_ihdr_dimensions(&small_rendered.png), (200, 200));

    // Eyebrow measurement happens AFTER uppercasing: 'ß' uppercases to "SS" (2 wide chars).
    let eszett_card = OgCard::new("Title").eyebrow("ß".repeat(45));
    let eszett_svg = renderer.render_card_svg(&eszett_card).expect("eszett SVG");
    assert!(
        eszett_svg.contains("SS") && eszett_svg.contains("…"),
        "expected uppercased eyebrow truncation"
    );

    // Field byte-length limits enforced upfront before normalization.
    let oversized_cards = [
        OgCard::new("a".repeat(MAX_TITLE_BYTES + 1)),
        OgCard::new("ok").subtitle("a".repeat(MAX_SUBTITLE_BYTES + 1)),
        OgCard::new("ok").eyebrow("a".repeat(MAX_EYEBROW_BYTES + 1)),
        OgCard::new("ok").badge("a".repeat(MAX_BADGE_BYTES + 1)),
        OgCard::new("ok").footer("a".repeat(MAX_FOOTER_BYTES + 1)),
        OgCard::new("ok").custom_mark_svg("a".repeat(MAX_CUSTOM_MARK_SVG_BYTES + 1)),
        OgCard::new("ok").font_family("a".repeat(MAX_FONT_FAMILY_BYTES + 1)),
    ];
    for oversized in oversized_cards {
        assert!(matches!(
            renderer.render_card_svg(&oversized),
            Err(OgImageError::InvalidInput(_))
        ));
    }

    // Color validation rejects injection without echoing arbitrary huge input.
    assert!(validate_hex_color("#fff").is_ok());
    assert!(validate_hex_color("#0F172A").is_ok());
    assert!(validate_hex_color("red").is_err());
    assert!(validate_hex_color("#12345").is_err());
    let huge_bad_color = "#000\" onload=\"alert(1)".repeat(20);
    let color_err = validate_hex_color(&huge_bad_color).expect_err("rejects bad color");
    assert!(!color_err.to_string().contains("onload"));

    // wrap_text handles huge max_lines without excessive preallocation and splits UTF-8 safely.
    let short_wrapped = wrap_text("Hello world", 40.0, usize::MAX);
    assert_eq!(short_wrapped, vec!["Hello world"]);

    let unbroken_utf8 = "🚀日本語テスト".repeat(12);
    let wrapped_utf8 = wrap_text(&unbroken_utf8, 12.0, 3);
    assert_eq!(wrapped_utf8.len(), 3);
    assert!(wrapped_utf8[2].ends_with('…'));
}

#[tokio::test]
async fn blocks_ssrf_lfi_scripts_entities_data_uris_by_default_and_oversized_svgs() {
    let mut cfg = OgImageConfig::default();
    cfg.load_system_fonts = false;
    cfg.max_svg_bytes = 4096;
    // allow_data_uri_images defaults to false!
    assert!(!cfg.allow_data_uri_images);
    let renderer = OgImageRenderer::new(cfg);

    // Generate a valid 1x1 PNG data URI to verify it is BLOCKED by default and ALLOWED when opted in.
    let tiny_png = Pixmap::new(1, 1).unwrap().encode_png().unwrap();
    let tiny_png_b64 = STANDARD.encode(&tiny_png);
    let data_uri_svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="300"><image href="data:image/png;base64,{tiny_png_b64}" width="100" height="100"/></svg>"#
    );

    let payloads = [
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="300"><image href="file:///etc/passwd" width="100" height="100"/></svg>"#,
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="300"><image href="http://169.254.169.254/latest/meta-data/" width="100" height="100"/></svg>"#,
        r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="400" height="300"><image xlink:href="/etc/passwd" width="100" height="100"/></svg>"#,
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="300"><image href="data:image/svg+xml;base64,PHN2Zy8+" width="100" height="100"/></svg>"#,
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="300"><script>alert(1)</script></svg>"#,
        r#"<!DOCTYPE svg [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><svg xmlns="http://www.w3.org/2000/svg" width="400" height="300"/>"#,
        data_uri_svg.as_str(),
    ];

    for payload in payloads {
        let err = renderer
            .render_svg_to_png(payload, 400, 300)
            .await
            .expect_err("unsafe SVG must be rejected");
        assert!(
            matches!(err, OgImageError::ExternalResourceBlocked(_)),
            "expected ExternalResourceBlocked, got {err:?} for payload: {payload}"
        );
    }

    // When OG_IMAGE_ALLOW_DATA_URI_IMAGES=true, small PNG data URI renders and oversized payload is rejected.
    let mut data_cfg = OgImageConfig::default();
    data_cfg.load_system_fonts = false;
    data_cfg.allow_data_uri_images = true;
    data_cfg.max_data_uri_bytes = 2048;
    let data_renderer = OgImageRenderer::new(data_cfg);

    let png = data_renderer
        .render_svg_to_png(&data_uri_svg, 400, 300)
        .await
        .expect("bounded PNG data URI allowed when opted in");
    assert_eq!(png_ihdr_dimensions(&png), (400, 300));

    let oversized_data_uri = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="300"><image href="data:image/png;base64,{}" width="100" height="100"/></svg>"#,
        "A".repeat(4096)
    );
    assert!(matches!(
        data_renderer
            .render_svg_to_png(&oversized_data_uri, 400, 300)
            .await,
        Err(OgImageError::SvgTooLarge { .. })
    ));

    // Oversized SVG rejected before parsing.
    let huge = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="300"><!-- {} --></svg>"#,
        "a".repeat(8192)
    );
    assert!(matches!(
        renderer.render_svg_to_png(&huge, 400, 300).await,
        Err(OgImageError::SvgTooLarge { .. })
    ));

    // Out-of-range dimensions rejected.
    assert!(matches!(
        renderer
            .render_svg_to_png(r#"<svg xmlns="http://www.w3.org/2000/svg"/>"#, 50, 50)
            .await,
        Err(OgImageError::InvalidDimensions(_))
    ));
}

#[laravel::test(app = create_app)]
async fn serves_public_and_private_pngs_with_rfc9110_if_none_match_and_fast_304(
    app: Application,
) -> laravel::Result<()> {
    // Public route with default TTL.
    let first = app.get("/og/post.png").await;
    first
        .assert_ok()
        .assert_header("content-type", "image/png")
        .assert_header(
            "cache-control",
            "public, max-age=86400, stale-while-revalidate=604800",
        )
        .assert_header("x-content-type-options", "nosniff")
        .assert_header_present("etag");

    let etag = first.header("etag").expect("etag header").to_owned();

    // Exact ETag match on GET -> 304.
    app.get("/og/post.png")
        .header("if-none-match", &etag)
        .await
        .assert_status(304)
        .assert_header("etag", &etag)
        .assert_header("x-content-type-options", "nosniff");

    // Exact ETag match on HEAD -> 304.
    app.request(Method::HEAD, "/og/post.png")
        .header("if-none-match", &etag)
        .await
        .assert_status(304)
        .assert_header("etag", &etag);

    // POST with matching If-None-Match MUST NOT return 304 (GET/HEAD only!).
    app.post("/og/post.png")
        .header("if-none-match", &etag)
        .await
        .assert_ok();

    // Case-sensitive W/ weak ETag match -> 304, lowercase w/ -> MUST NOT match (200)!
    app.get("/og/post.png")
        .header("if-none-match", format!("W/{etag}"))
        .await
        .assert_status(304);
    app.get("/og/post.png")
        .header("if-none-match", format!("w/{etag}"))
        .await
        .assert_ok();

    // Wildcard `*` alone matches -> 304, mixed list `"other", *` does NOT treat `*` as wildcard.
    app.get("/og/post.png")
        .header("if-none-match", "*")
        .await
        .assert_status(304);
    app.get("/og/post.png")
        .header("if-none-match", "\"other\", *")
        .await
        .assert_ok();

    // Quoted comma inside ETag parsed per RFC 9110 (not naively split on ',').
    app.get("/og/quoted-comma")
        .header("if-none-match", "\"first,one\", \"tag,with,commas\", \"last\"")
        .await
        .assert_status(304);
    app.get("/og/quoted-comma")
        .header("if-none-match", "\"tag\", \"with\", \"commas\"")
        .await
        .assert_ok();

    // Private PNG route sets `Cache-Control: private, no-store`.
    app.get("/og/private.png")
        .await
        .assert_ok()
        .assert_header("content-type", "image/png")
        .assert_header("cache-control", "private, no-store")
        .assert_header("x-content-type-options", "nosniff");

    // Public PNG route with custom max-age.
    app.get("/og/public-custom.png")
        .await
        .assert_ok()
        .assert_header(
            "cache-control",
            "public, max-age=600, stale-while-revalidate=4200",
        );

    // Fast 304 route using etag_for does not re-render on conditional hit and preserves identical Cache-Control.
    let renderer = app.resolve::<OgImageRenderer>().await;
    let fast_first = app.get("/og/fast-304.png").await;
    fast_first.assert_ok();
    let fast_etag = fast_first.header("etag").unwrap().to_owned();
    let fast_cc = fast_first.header("cache-control").unwrap().to_owned();
    assert_eq!(fast_cc, format_public_cache_control(3600));
    let count_after_first = renderer.render_count();

    app.get("/og/fast-304.png")
        .header("if-none-match", &fast_etag)
        .await
        .assert_status(304)
        .assert_header("etag", &fast_etag)
        .assert_header("cache-control", &fast_cc);
    assert_eq!(renderer.render_count(), count_after_first);

    Ok(())
}

#[laravel::test(app = create_app)]
async fn respects_cache_ttl_zero_and_flows_render_svg_to_png_through_from_png(
    app: Application,
) -> laravel::Result<()> {
    let font_path = find_system_ttf_font().expect("expected system font");
    let mut no_cache_cfg = OgImageConfig::default();
    no_cache_cfg.load_system_fonts = false;
    no_cache_cfg.cache_ttl_secs = 0;
    no_cache_cfg.font_paths = font_path.display().to_string();
    let no_cache_renderer = OgImageRenderer::try_new(no_cache_cfg)?;

    let card = OgCard::new("Uncached Card");
    let first = no_cache_renderer.render_card_png(&card).await?;
    assert_eq!(no_cache_renderer.render_count(), 1);
    assert_eq!(no_cache_renderer.etag_for(&card).await?, None);

    // With cache_ttl_secs = 0, a second render re-rasterizes cleanly.
    let second = no_cache_renderer.render_card_png(&card).await?;
    assert_eq!(no_cache_renderer.render_count(), 2);
    assert_eq!(first.png, second.png);
    assert_eq!(first.etag, second.etag);

    // Raw render_svg_to_png output flows into RenderedOgImage::from_png -> response helpers.
    let raw_svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="300"><rect width="400" height="300" fill="#0F172A"/></svg>"##;
    let raw_png = no_cache_renderer.render_svg_to_png(raw_svg, 400, 300).await?;
    let wrapped = RenderedOgImage::from_png(raw_png, 400, 300);
    assert_eq!(png_ihdr_dimensions(&wrapped.png), (400, 300));
    assert!(wrapped.etag.starts_with('"') && wrapped.etag.ends_with('"'));

    // Also verify cached app renderer works cleanly in Laravel cache context.
    let renderer = app.resolve::<OgImageRenderer>().await;
    let cached_card = OgCard::new("Cached Smoke Test");
    let rendered = renderer.render_card_png(&cached_card).await?;
    let count_after_first = renderer.render_count();
    let hit = renderer.render_card_png(&cached_card).await?;
    assert_eq!(renderer.render_count(), count_after_first);
    assert_eq!(hit.png, rendered.png);

    cache::put("og_image:smoke", "ok", Duration::from_secs(60)).await?;
    assert_eq!(
        cache::get::<String>("og_image:smoke").await?,
        Some("ok".to_owned())
    );

    Ok(())
}

#[laravel::test(app = create_app)]
async fn applies_page_seo_without_fabricating_metadata_and_escapes_script_breakouts(
    app: Application,
) -> laravel::Result<()> {
    // Explicit size & image type are emitted.
    let response = app.get("/blog/post").await;
    response.assert_ok();

    response
        .assert_head()
        .title("Pure-Rust OpenGraph Images · Acme")
        .meta(
            "description",
            "Fast SVG-to-PNG cards powered by resvg and tiny-skia.",
        )
        .link("canonical", "https://acme.test/blog/post")
        .meta("og:type", "article")
        .meta("og:site_name", "Acme Engineering")
        .meta("og:image", "https://acme.test/og/post.png")
        .meta("og:image:type", "image/png")
        .meta("og:image:width", "1200")
        .meta("og:image:height", "630")
        .meta("og:image:alt", "Pure-Rust OpenGraph card preview")
        .meta("twitter:card", "summary_large_image")
        .meta("twitter:site", "@acmedev")
        .schema("Article");

    // Unknown external image URL MUST NOT fabricate 1200x630 or image/png!
    let external = app.get("/blog/external-jpeg").await;
    external.assert_ok();
    let external_html = external.text();
    assert!(external_html.contains("https://cdn.acme.test/photo.jpg"));
    assert!(
        !external_html.contains("og:image:type"),
        "must not fabricate og:image:type:\n{external_html}"
    );
    assert!(
        !external_html.contains("og:image:width"),
        "must not fabricate og:image:width:\n{external_html}"
    );
    assert!(
        !external_html.contains("og:image:height"),
        "must not fabricate og:image:height:\n{external_html}"
    );
    assert!(
        !external_html.contains("twitter:site"),
        "whitespace-only twitter_handle must not emit twitter:site:\n{external_html}"
    );

    // XSS / </script> breakout test + @graph + array @type + blank "@" twitter_handle.
    let xss = app.get("/blog/xss-and-graph").await;
    xss.assert_ok();
    let xss_html = xss.text();
    assert!(
        !xss_html.contains("</script><script>"),
        "raw </script> breakout MUST NOT appear in rendered HTML:\n{xss_html}"
    );
    assert!(
        xss_html.contains("\\u003c/script\\u003e"),
        "expected Unicode-escaped </script> inside JSON-LD:\n{xss_html}"
    );
    assert!(
        !xss_html.contains("<title>Title </title><script>"),
        "title must be HTML-escaped:\n{xss_html}"
    );
    assert!(
        !xss_html.contains("twitter:card"),
        "blank '@' twitter_handle without image must not emit twitter:card:\n{xss_html}"
    );
    xss.assert_head().schema("Article").schema("WebSite");

    // try_build_head rejects malformed json_ld while build_head stays lenient.
    let bad_seo = PageSeo::new("Bad JSON-LD").json_ld(json!({"no_type": true}));
    assert!(matches!(
        try_build_head(&bad_seo),
        Err(OgImageError::InvalidInput(_))
    ));
    let _lenient = build_head(&bad_seo);

    Ok(())
}

#[tokio::test]
async fn hardening_blocks_deep_svg_webp_jpeg_bombs_nonregular_fonts_subpixel_scale_and_linear_wrap() {
    let mut cfg = OgImageConfig::default();
    cfg.load_system_fonts = false;
    cfg.allow_data_uri_images = true;
    cfg.max_data_uri_bytes = 4096;
    let renderer = OgImageRenderer::new(cfg);

    // 1. Deeply nested SVG (<g> x 1000) must return SvgParse error instead of stack-overflow aborting.
    let mut deep_svg =
        String::from(r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200">"#);
    for _ in 0..1000 {
        deep_svg.push_str(r#"<g opacity="0.99">"#);
    }
    deep_svg.push_str(r##"<rect width="10" height="10" fill="#fff"/>"##);
    for _ in 0..1000 {
        deep_svg.push_str("</g>");
    }
    deep_svg.push_str("</svg>");
    assert!(matches!(
        renderer.render_svg_to_png(&deep_svg, 200, 200).await,
        Err(OgImageError::SvgParse(_))
    ));

    // 2. 26-byte 16384x16384 WebP VP8L bomb & oversized JPEG SOF0 data URIs must be blocked before decode.
    let webp_bomb_b64 = STANDARD.encode(b"RIFF\x12\0\0\0WEBPVP8L\x05\0\0\0\x2f\xff\xff\xff\x0f\0");
    let webp_bomb_svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200"><image href="data:image/webp;base64,{webp_bomb_b64}" width="200" height="200"/></svg>"#
    );
    assert!(matches!(
        renderer.render_svg_to_png(&webp_bomb_svg, 200, 200).await,
        Err(OgImageError::ExternalResourceBlocked(_))
    ));

    let mut jpeg_bomb = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08];
    jpeg_bomb.extend_from_slice(&10000_u16.to_be_bytes());
    jpeg_bomb.extend_from_slice(&10000_u16.to_be_bytes());
    jpeg_bomb.extend_from_slice(&[0x01, 0x01, 0x11, 0x00]);
    let jpeg_bomb_b64 = STANDARD.encode(&jpeg_bomb);
    let jpeg_bomb_svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200"><image href="data:image/jpeg;base64,{jpeg_bomb_b64}" width="200" height="200"/></svg>"#
    );
    assert!(matches!(
        renderer.render_svg_to_png(&jpeg_bomb_svg, 200, 200).await,
        Err(OgImageError::ExternalResourceBlocked(_))
    ));

    // 3. Non-regular font file (/dev/zero) must fail immediately rather than reading unboundedly.
    #[cfg(unix)]
    {
        if Path::new("/dev/zero").exists() {
            assert!(matches!(
                renderer.register_font_file("/dev/zero"),
                Err(OgImageError::FontLoad(_))
            ));
        }
    }

    // 4. Subpixel SVG viewport (0.5x0.5) scales accurately to fill the full 200x200 target canvas.
    let subpixel_svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="0.5" height="0.5" viewBox="0 0 1 1"><rect width="1" height="1" fill="#ff0000"/></svg>"##;
    let png = renderer
        .render_svg_to_png(subpixel_svg, 200, 200)
        .await
        .expect("renders subpixel viewport SVG");
    let pixmap = Pixmap::decode_png(&png).expect("valid PNG");
    let px = pixmap.pixel(150, 150).expect("pixel in bottom-right quadrant");
    assert_eq!((px.red(), px.green(), px.blue(), px.alpha()), (255, 0, 0, 255));

    // 5. Long unbroken token wraps in linear time (would hang if quadratic).
    let long_token = "a".repeat(200_000);
    let start = std::time::Instant::now();
    let lines = wrap_text(&long_token, 4.0, 50_000);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "wrap_text took {:?} on 200k unbroken token",
        start.elapsed()
    );
    assert_eq!(lines.len(), 40_000);
}

#[tokio::test]
async fn single_flight_survives_leader_cancellation_and_font_order_changes_fingerprint() {
    let font_a = find_system_ttf_font().expect("expected primary system font");
    let mut cfg = OgImageConfig::default();
    cfg.load_system_fonts = false;
    cfg.cache_ttl_secs = 0;
    cfg.font_paths = font_a.display().to_string();
    cfg.max_concurrent_renders = 1;
    cfg.render_queue_timeout_ms = 0;

    // Leader cancellation while single-flight render is in progress must still let follower succeed
    // with exactly 1 completed rasterization (no duplicate render, no spurious Busy).
    let renderer = Arc::new(OgImageRenderer::try_new(cfg).expect("renderer"));
    let card = Arc::new(
        OgCard::new("Leader Cancellation Resilience Test")
            .subtitle("Cancelling the first requester must not break waiting followers.")
            .size(1600, 900),
    );

    let r_leader = Arc::clone(&renderer);
    let c_leader = Arc::clone(&card);
    let leader = tokio::spawn(async move { r_leader.render_card_png(&c_leader).await });

    // Let the leader enter single-flight and start the detached render coordinator.
    tokio::task::yield_now().await;

    let r_follower = Arc::clone(&renderer);
    let c_follower = Arc::clone(&card);
    let follower = tokio::spawn(async move { r_follower.render_card_png(&c_follower).await });

    tokio::task::yield_now().await;
    leader.abort();
    let _ = leader.await;

    let follower_res = follower
        .await
        .expect("follower task joined")
        .expect("follower must succeed even after leader abort");
    assert_eq!(png_ihdr_dimensions(&follower_res.png), (1600, 900));
    assert_eq!(
        renderer.render_count(),
        1,
        "exactly one rasterization should occur when leader cancels and follower finishes"
    );

    // Registering two non-preferred fonts in opposite orders resolves different default fallback
    // families and must produce different renders / fingerprints (different output when rendered).
    if let Some(font_b) = find_second_system_ttf_font(&font_a) {
        let bytes_a = std::fs::read(&font_a).unwrap();
        let bytes_b = std::fs::read(&font_b).unwrap();

        let mut cfg_ab = OgImageConfig::default();
        cfg_ab.load_system_fonts = false;
        cfg_ab.cache_ttl_secs = 0;
        cfg_ab.default_font_family = "NonExistentPreferredFamily, sans-serif".to_owned();
        let r_ab = OgImageRenderer::new(cfg_ab.clone())
            .with_font_bytes(&bytes_a)
            .unwrap()
            .with_font_bytes(&bytes_b)
            .unwrap();
        let r_ba = OgImageRenderer::new(cfg_ab)
            .with_font_bytes(&bytes_b)
            .unwrap()
            .with_font_bytes(&bytes_a)
            .unwrap();

        let sample = OgCard::new("Fallback Order Test").size(400, 220);
        let img_ab = r_ab.render_card_png(&sample).await.unwrap();
        let img_ba = r_ba.render_card_png(&sample).await.unwrap();
        // If the two fonts have distinct families, they render differently and must not collide.
        let fam_ab = r_ab
            .fontdb()
            .query(&resvg::usvg::fontdb::Query {
                families: &[resvg::usvg::fontdb::Family::SansSerif],
                ..Default::default()
            })
            .and_then(|id| r_ab.fontdb().face(id).and_then(|f| f.families.first().cloned()));
        let fam_ba = r_ba
            .fontdb()
            .query(&resvg::usvg::fontdb::Query {
                families: &[resvg::usvg::fontdb::Family::SansSerif],
                ..Default::default()
            })
            .and_then(|id| r_ba.fontdb().face(id).and_then(|f| f.families.first().cloned()));
        if fam_ab != fam_ba {
            assert_ne!(img_ab.etag, img_ba.etag);
        }
    }
}

#[tokio::test]
async fn element_count_error_grapheme_wrapping_badge_title_clipping_and_strict_json_ld() {
    let font_path = find_system_ttf_font().expect("expected system font");
    let mut cfg = OgImageConfig::default();
    cfg.load_system_fonts = false;
    cfg.cache_ttl_secs = 0;
    cfg.max_svg_bytes = 2 * 1024 * 1024;
    cfg.font_paths = font_path.display().to_string();
    let renderer = OgImageRenderer::try_new(cfg).expect("renderer");

    // 1. Exceeding MAX_SVG_ELEMENTS returns SvgTooManyElements (not SvgTooLarge reporting bytes).
    let mut many_elems =
        String::from(r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200">"#);
    for _ in 0..10_005 {
        many_elems.push_str("<g/>");
    }
    many_elems.push_str("</svg>");
    let elem_err = renderer
        .render_svg_to_png(&many_elems, 200, 200)
        .await
        .expect_err("too many SVG elements must fail");
    assert!(
        matches!(elem_err, OgImageError::SvgTooManyElements { actual, max } if actual > max),
        "expected SvgTooManyElements, got {elem_err:?}"
    );
    assert!(elem_err.to_string().contains("elements"));

    // 2. Grapheme cluster safety: combining acute accent, skin-tone modifier, and ZWJ emoji stay intact.
    let decomposed = wrap_text("aaaae\u{301}x", 4.0, 2);
    assert_eq!(decomposed.len(), 2);
    assert!(
        !decomposed[1].starts_with('\u{301}'),
        "combining mark must never be split onto the next line: {decomposed:?}"
    );
    let emoji_seq = "👩\u{200D}🚀👍🏽👩\u{200D}🚀👍🏽";
    let wrapped_emoji = wrap_text(emoji_seq, 4.0, 2);
    for line in &wrapped_emoji {
        assert!(!line.starts_with('\u{200D}'));
        assert!(!line.starts_with('\u{1F3FD}'));
    }

    // 3. 200x200 card with 16 uppercase W badge truncates within badge area & clips cleanly.
    let small_badge_card = OgCard::new("Small")
        .badge("WWWWWWWWWWWWWWWW")
        .size(200, 200);
    let small_svg = renderer.render_card_svg(&small_badge_card).unwrap();
    assert!(small_svg.contains("og-badge-clip"));
    assert!(small_svg.contains("…"));
    let small_png = renderer.render_card_png(&small_badge_card).await.unwrap();
    assert_eq!(png_ihdr_dimensions(&small_png.png), (200, 200));

    // 4. Wide bold title (22 uppercase W) wraps and stays clipped within the content rectangle.
    let wide_title_card = OgCard::new("W".repeat(22)).size(1200, 630);
    let wide_svg = renderer.render_card_svg(&wide_title_card).unwrap();
    assert!(wide_svg.contains("og-text-clip"));
    assert!(
        wide_svg.matches("<text ").count() >= 2,
        "22 bold W characters should wrap onto multiple lines:\n{wide_svg}"
    );
    let wide_png = renderer.render_card_png(&wide_title_card).await.unwrap();
    assert_eq!(png_ihdr_dimensions(&wide_png.png), (1200, 630));

    // 5. Strict JSON-LD rejects malformed @type arrays and @graph containers with custom @context/@id.
    for bad_ld in [
        json!({ "@type": ["Article", 42, null], "headline": "Bad" }),
        json!({ "@type": ["Article", "   "], "headline": "Blank" }),
        json!({ "@type": [], "headline": "Empty" }),
        json!({
            "@context": { "@vocab": "https://example.org/vocab#" },
            "@graph": [{ "@type": "Article", "headline": "Custom vocab" }]
        }),
        json!({
            "@id": "https://example.org/graph#main",
            "@graph": [{ "@type": "Article", "headline": "Named graph" }]
        }),
    ] {
        let seo = PageSeo::new("Strict JSON-LD").json_ld(bad_ld.clone());
        assert!(
            matches!(try_build_head(&seo), Err(OgImageError::InvalidInput(_))),
            "expected try_build_head to reject {bad_ld}"
        );
    }

    // Valid multi-type array and standard schema.org @graph are still accepted in strict mode.
    let valid_multi = PageSeo::new("Valid").json_ld(json!({
        "@context": "https://schema.org",
        "@graph": [{ "@type": ["Article", "NewsArticle"], "headline": "OK" }]
    }));
    assert!(try_build_head(&valid_multi).is_ok());
}
