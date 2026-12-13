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

    let header_values: Vec<&[u8]> = request
        .headers()
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .map(header::HeaderValue::as_bytes)
        .collect();

    etag_headers_match(&header_values, etag.as_bytes())
}

fn trim_http_ows(mut bytes: &[u8]) -> &[u8] {
    while let Some(&first) = bytes.first() {
        if first == b' ' || first == b'\t' {
            bytes = &bytes[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = bytes.last() {
        if last == b' ' || last == b'\t' {
            bytes = &bytes[..bytes.len() - 1];
        } else {
            break;
        }
    }
    bytes
}

fn etag_headers_match(header_values: &[&[u8]], etag: &[u8]) -> bool {
    if header_values.is_empty() {
        return false;
    }
    let Some(target_opaque) = parse_opaque_entity_tag(trim_http_ows(etag)) else {
        return false;
    };

    // RFC 9110 §13.1.2: `*` is an alternative to `#entity-tag`, not a list member.
    if header_values.len() == 1 && trim_http_ows(header_values[0]) == b"*" {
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
///
/// Permits `obs-text` bytes (`0x80..=0xFF`) inside `etagc` per RFC 9110 §8.8.3.
fn parse_opaque_entity_tag(raw: &[u8]) -> Option<&[u8]> {
    let trimmed = trim_http_ows(raw);
    // Case-sensitive weak prefix per RFC 9110 §8.8.3 (`%s"W/"`).
    let opaque = trimmed.strip_prefix(b"W/").unwrap_or(trimmed);
    let inner = opaque.strip_prefix(b"\"")?.strip_suffix(b"\"")?;
    if inner.iter().any(|&b| b == b'"' || b < 0x21 || b == 0x7F) {
        return None;
    }
    Some(opaque)
}

/// Splits an HTTP `#entity-tag` header value by commas outside double-quoted strings.
fn split_entity_tag_list(input: &[u8]) -> Vec<&[u8]> {
    let mut parts = Vec::new();
    let mut in_quotes = false;
    let mut start = 0;

    for (idx, &b) in input.iter().enumerate() {
        match b {
            b'"' => in_quotes = !in_quotes,
            b',' if !in_quotes => {
                let slice = trim_http_ows(&input[start..idx]);
                if !slice.is_empty() {
                    parts.push(slice);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }

    let tail = trim_http_ows(&input[start..]);
    if !tail.is_empty() {
        parts.push(tail);
    }

    parts
}

/// Formats the standard public `Cache-Control` directive used by [`public_png_response`] and
/// [`public_not_modified_response`].
#[must_use]
pub fn format_public_cache_control(max_age_secs: u64) -> String {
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

/// Builds a `304 Not Modified` HTTP response whose `Cache-Control` matches
/// [`public_png_response`] for the same `max_age_secs` per RFC 9110 §15.4.5.
pub fn public_not_modified_response(etag: &str, max_age_secs: u64) -> Response {
    let cache_control = format_public_cache_control(max_age_secs);
    not_modified_response(etag, &cache_control)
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
        assert!(etag_headers_match(&[b"\"a,b\", \"c,d\""], b"\"c,d\""));
        assert!(!etag_headers_match(&[b"\"a,b\""], b"\"a\""));
        assert!(etag_headers_match(&[b"W/\"abc\""], b"\"abc\""));
        assert!(etag_headers_match(&[b"\"abc\""], b"W/\"abc\""));
        assert!(!etag_headers_match(&[b"w/\"abc\""], b"\"abc\""));
        assert!(etag_headers_match(&[b"*"], b"\"abc\""));
        assert!(!etag_headers_match(&[b"\"x\", *"], b"\"abc\""));
        assert!(etag_headers_match(&[b"\"first\"", b"\"second\""], b"\"second\""));
        assert!(!etag_headers_match(&[b"abc"], b"\"abc\""));
        // RFC 9110 obs-text bytes inside one tag must not discard a matching ASCII tag on the same header line.
        assert!(etag_headers_match(
            &[b"\"obs\x80tag\", \"abc\""],
            b"\"abc\""
        ));
        assert!(etag_headers_match(
            &[b"\"obs\xfftag\""],
            b"\"obs\xfftag\""
        ));
    }
}
