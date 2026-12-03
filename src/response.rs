use laravel::http::{Method, Request, Response, StatusCode, header};

use crate::config::DEFAULT_CACHE_TTL_SECS;
use crate::renderer::RenderedOgImage;

const PRIVATE_CACHE_CONTROL: &str = "private, no-store";

/// Returns whether a `GET` or `HEAD` request's `If-None-Match` header(s) match `etag` per
/// RFC 9110 §13.1.2 (weak comparison).
///
/// - Evaluates all `If-None-Match` header lines on the request.
/// - Handles quoted commas inside opaque entity tags (e.g. `"a,b", "c,d"`).
/// - Treats the `W/` weak prefix as strictly case-sensitive per RFC 9110 §8.8.3.
/// - Treats `*` as a wildcard only when it is the sole `If-None-Match` field value.
/// - Returns `false` for methods other than `GET` and `HEAD`.
#[must_use]
pub fn if_none_match_matches(request: &Request, etag: &str) -> bool {
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return false;
    }

    let header_values: Vec<&str> = request
        .headers()
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();

    etag_headers_match(&header_values, etag)
}

fn etag_headers_match(header_values: &[&str], etag: &str) -> bool {
    if header_values.is_empty() {
        return false;
    }
    let Some(target_opaque) = parse_opaque_entity_tag(etag.trim()) else {
        return false;
    };

    // RFC 9110 §13.1.2: `*` is an alternative to `#entity-tag`, not a list member.
    if header_values.len() == 1 && header_values[0].trim() == "*" {
        return true;
    }

    for value in header_values {
        for candidate in split_entity_tag_list(value) {
            if let Some(opaque) = parse_opaque_entity_tag(candidate)
                && opaque == target_opaque
            {
                return true;
            }
        }
    }

    false
}

/// Parses a single RFC 9110 entity-tag (`[ "W/" ] DQUOTE *etagc DQUOTE`) and returns its
/// quoted opaque-tag (including surrounding quotes) for weak comparison.
fn parse_opaque_entity_tag(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    // Case-sensitive weak prefix per RFC 9110 §8.8.3 (`%s"W/"`).
    let opaque = trimmed.strip_prefix("W/").unwrap_or(trimmed);
    let inner = opaque.strip_prefix('"')?.strip_suffix('"')?;
    if inner.bytes().any(|b| b == b'"' || b < 0x21 || b == 0x7F) {
        return None;
    }
    Some(opaque)
}

/// Splits an HTTP `#entity-tag` header value by commas outside double-quoted strings.
fn split_entity_tag_list(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut in_quotes = false;
    let mut start = 0;

    for (idx, b) in input.bytes().enumerate() {
        match b {
            b'"' => in_quotes = !in_quotes,
            b',' if !in_quotes => {
                let slice = input[start..idx].trim();
                if !slice.is_empty() {
                    parts.push(slice);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }

    let tail = input[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }

    parts
}

fn format_public_cache_control(max_age_secs: u64) -> String {
    if max_age_secs == 0 {
        "public, max-age=0, must-revalidate".to_owned()
    } else {
        let swr = max_age_secs.saturating_mul(7);
        format!("public, max-age={max_age_secs}, stale-while-revalidate={swr}")
    }
}

/// Builds a `304 Not Modified` HTTP response for conditional requests matched via
/// [`crate::OgImageRenderer::etag_for`] and [`if_none_match_matches`].
pub fn not_modified_response(etag: &str, cache_control: &str) -> Response {
    Response::new(())
        .with_status(StatusCode::NOT_MODIFIED)
        .with_header("etag", etag)
        .with_header("cache-control", cache_control)
        .with_header("x-content-type-options", "nosniff")
}

/// Builds a **publicly cacheable** PNG HTTP response with `ETag`, `If-None-Match` (`304`),
/// `Cache-Control: public, max-age={max_age_secs}, stale-while-revalidate={7*max_age_secs}`,
/// and `X-Content-Type-Options: nosniff`.
///
/// # Security Note
///
/// Only use this helper for genuinely public OpenGraph images. For authenticated, personalized,
/// or tenant-scoped images, use [`private_png_response`] instead so shared CDNs or proxies cannot
/// serve one user's image to another.
pub fn public_png_response(
    image: RenderedOgImage,
    request: &Request,
    max_age_secs: u64,
) -> Response {
    let cache_control = format_public_cache_control(max_age_secs);
    png_response_with_cache_control(image, request, &cache_control)
}

/// Builds a **private, non-shared** PNG HTTP response with `Cache-Control: private, no-store`,
/// `ETag`, `If-None-Match` (`304`), and `X-Content-Type-Options: nosniff`.
///
/// Use this helper whenever the rendered image depends on authentication, session state, or
/// tenant authorization. Note that downstream HTTP caching is independent of server-side
/// `laravel::cache` storage controlled by `OG_IMAGE_CACHE_TTL_SECS`.
pub fn private_png_response(image: RenderedOgImage, request: &Request) -> Response {
    png_response_with_cache_control(image, request, PRIVATE_CACHE_CONTROL)
}

/// Builds a **publicly cacheable** PNG HTTP response using [`DEFAULT_CACHE_TTL_SECS`]
/// (`public, max-age=86400, stale-while-revalidate=604800`).
///
/// Equivalent to [`public_png_response`] with [`DEFAULT_CACHE_TTL_SECS`]. For authenticated,
/// personalized, or tenant-specific images, use [`private_png_response`] instead.
pub fn png_response(image: RenderedOgImage, request: &Request) -> Response {
    public_png_response(image, request, DEFAULT_CACHE_TTL_SECS)
}

/// Builds a PNG HTTP response with an explicit `Cache-Control` directive.
pub fn png_response_with_cache_control(
    image: RenderedOgImage,
    request: &Request,
    cache_control: &str,
) -> Response {
    if if_none_match_matches(request, &image.etag) {
        return not_modified_response(&image.etag, cache_control);
    }

    Response::new(image.png)
        .with_status(StatusCode::OK)
        .with_header("content-type", "image/png")
        .with_header("etag", image.etag)
        .with_header("cache-control", cache_control)
        .with_header("x-content-type-options", "nosniff")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc9110_etag_matching_handles_quoted_commas_multiple_headers_and_case_sensitive_weak() {
        assert!(etag_headers_match(&["\"a,b\", \"c,d\""], "\"c,d\""));
        assert!(!etag_headers_match(&["\"a,b\""], "\"a\""));
        assert!(etag_headers_match(&["W/\"abc\""], "\"abc\""));
        assert!(etag_headers_match(&["\"abc\""], "W/\"abc\""));
        assert!(!etag_headers_match(&["w/\"abc\""], "\"abc\""));
        assert!(etag_headers_match(&["*"], "\"abc\""));
        assert!(!etag_headers_match(&["\"x\", *"], "\"abc\""));
        assert!(etag_headers_match(&["\"first\"", "\"second\""], "\"second\""));
        assert!(!etag_headers_match(&["abc"], "\"abc\""));
    }
}
