use laravel::head::{self, Head, ImageType, OgImage, OgType, TwitterCard, schema::Schema};
use serde::{Serialize, Serializer};
use serde_json::Value;

use crate::error::OgImageError;

const MAX_JSON_LD_DEPTH: usize = 16;
const MAX_JSON_LD_ITEMS: usize = 32;

/// Declarative per-page SEO, OpenGraph, Twitter Card, and JSON-LD metadata.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct PageSeo {
    pub title: String,
    pub description: Option<String>,
    pub canonical_url: Option<String>,
    pub og_image_url: Option<String>,
    pub og_image_alt: Option<String>,
    /// Explicit OpenGraph image pixel dimensions. Omitted from rendered metadata unless set.
    pub og_image_size: Option<(u32, u32)>,
    /// Explicit OpenGraph image MIME type. Omitted from rendered metadata unless set.
    pub og_image_type: Option<ImageType>,
    pub og_type: OgType,
    pub twitter_handle: Option<String>,
    pub site_name: Option<String>,
    pub json_ld: Option<Value>,
}

impl Default for PageSeo {
    fn default() -> Self {
        Self {
            title: String::new(),
            description: None,
            canonical_url: None,
            og_image_url: None,
            og_image_alt: None,
            og_image_size: None,
            og_image_type: None,
            og_type: OgType::Website,
            twitter_handle: None,
            site_name: None,
            json_ld: None,
        }
    }
}

impl PageSeo {
    /// Creates a new [`PageSeo`] descriptor with the given page title.
    #[must_use]
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    #[must_use]
    pub fn canonical_url(mut self, url: impl Into<String>) -> Self {
        self.canonical_url = Some(url.into());
        self
    }

    #[must_use]
    pub fn og_image_url(mut self, url: impl Into<String>) -> Self {
        self.og_image_url = Some(url.into());
        self
    }

    #[must_use]
    pub fn og_image_alt(mut self, alt: impl Into<String>) -> Self {
        self.og_image_alt = Some(alt.into());
        self
    }

    /// Sets explicit `og:image:width` and `og:image:height` metadata.
    #[must_use]
    pub const fn og_image_size(mut self, width: u32, height: u32) -> Self {
        self.og_image_size = Some((width, height));
        self
    }

    /// Sets explicit `og:image:type` metadata (e.g. [`ImageType::Png`]).
    #[must_use]
    pub const fn og_image_type(mut self, mime: ImageType) -> Self {
        self.og_image_type = Some(mime);
        self
    }

    #[must_use]
    pub fn og_type(mut self, og_type: OgType) -> Self {
        self.og_type = og_type;
        self
    }

    #[must_use]
    pub fn twitter_handle(mut self, handle: impl Into<String>) -> Self {
        self.twitter_handle = Some(handle.into());
        self
    }

    #[must_use]
    pub fn site_name(mut self, name: impl Into<String>) -> Self {
        self.site_name = Some(name.into());
        self
    }

    #[must_use]
    pub fn json_ld(mut self, value: Value) -> Self {
        self.json_ld = Some(value);
        self
    }
}

struct JsonLdObject<'a> {
    schema_type: &'a str,
    value: &'a Value,
}

impl Serialize for JsonLdObject<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.value.serialize(serializer)
    }
}

impl Schema for JsonLdObject<'_> {
    fn schema_type(&self) -> &str {
        self.schema_type
    }
}

/// Validates and converts a [`PageSeo`] descriptor into a [`laravel::head::Head`].
///
/// Unlike [`build_head`], returns an error if `json_ld` has an unsupported shape, missing `@type`,
/// or exceeds nesting/item bounds.
pub fn try_build_head(seo: &PageSeo) -> Result<Head, OgImageError> {
    let mut head = build_head_without_json_ld(seo);
    if let Some(json_ld) = &seo.json_ld {
        let mut count = 0;
        head = attach_json_ld_strict(head, json_ld, 0, &mut count)?;
    }
    Ok(head)
}

/// Converts a [`PageSeo`] descriptor into a [`laravel::head::Head`].
///
/// Only emits `og:image:type`, `og:image:width`, and `og:image:height` when explicitly set on
/// [`PageSeo`] (never fabricates dimensions or MIME types for unknown image URLs).
/// Supports standard JSON-LD objects, arrays, `@graph` containers, and array-valued `@type`;
/// HTML `<script>` boundary escaping (`<`, `>`, `&` -> Unicode escapes) is enforced by
/// `laravel::head::render`.
pub fn build_head(seo: &PageSeo) -> Head {
    let mut head = build_head_without_json_ld(seo);
    if let Some(json_ld) = &seo.json_ld {
        let mut count = 0;
        head = attach_json_ld_lenient(head, json_ld, 0, &mut count);
    }
    head
}

fn build_head_without_json_ld(seo: &PageSeo) -> Head {
    let mut head = Head::new().og_type(seo.og_type.clone());

    let title = seo.title.trim();
    if !title.is_empty() {
        head = head.title(title);
    }

    if let Some(description) = seo
        .description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        head = head.description(description);
    }

    if let Some(canonical) = seo
        .canonical_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        head = head.canonical_url(canonical);
    }

    if let Some(site_name) = seo
        .site_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        head = head.og_site_name(site_name);
    }

    // Normalize twitter_handle before deciding whether to emit a Twitter card.
    let normalized_twitter = seo
        .twitter_handle
        .as_deref()
        .map(str::trim)
        .map(|h| h.trim_start_matches('@').trim())
        .filter(|s| !s.is_empty());

    if let Some(image_url) = seo
        .og_image_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let mut og_image = OgImage::new(image_url);
        if let Some((width, height)) = seo.og_image_size {
            og_image = og_image.size(width, height);
        }
        if let Some(mime) = seo.og_image_type {
            og_image = og_image.mime(mime);
        }

        if let Some(alt) = seo
            .og_image_alt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| (!title.is_empty()).then_some(title))
        {
            og_image = og_image.alt(alt);
        }

        head = head
            .og_image(og_image)
            .twitter_card(TwitterCard::SummaryLargeImage);
    } else if normalized_twitter.is_some() {
        head = head.twitter_card(TwitterCard::Summary);
    }

    if let Some(handle) = normalized_twitter {
        head = head.twitter_site(format!("@{handle}"));
    }

    head
}

fn extract_schema_type_lenient(map: &serde_json::Map<String, Value>) -> Option<&str> {
    match map.get("@type") {
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then_some(trimmed)
        }
        Some(Value::Array(arr)) => arr.iter().find_map(|item| {
            item.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        }),
        _ => None,
    }
}

fn extract_schema_type_strict(
    map: &serde_json::Map<String, Value>,
) -> Result<Option<&str>, OgImageError> {
    match map.get("@type") {
        None => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Err(OgImageError::InvalidInput(
                    "json_ld `@type` must not be empty".to_owned(),
                ))
            } else {
                Ok(Some(trimmed))
            }
        }
        Some(Value::Array(arr)) => {
            if arr.is_empty() {
                return Err(OgImageError::InvalidInput(
                    "json_ld `@type` array must not be empty".to_owned(),
                ));
            }
            let mut first = None;
            for item in arr {
                let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    return Err(OgImageError::InvalidInput(
                        "every entry in json_ld `@type` array must be a non-empty string"
                            .to_owned(),
                    ));
                };
                if first.is_none() {
                    first = Some(s);
                }
            }
            Ok(first)
        }
        Some(_) => Err(OgImageError::InvalidInput(
            "json_ld `@type` must be a non-empty string or array of non-empty strings".to_owned(),
        )),
    }
}

fn is_standard_schema_org_context(val: &Value) -> bool {
    matches!(
        val.as_str().map(str::trim),
        Some("https://schema.org" | "https://schema.org/" | "http://schema.org" | "http://schema.org/")
    )
}

fn has_non_flattenable_graph_properties(map: &serde_json::Map<String, Value>) -> bool {
    map.iter().any(|(k, v)| match k.as_str() {
        "@graph" => false,
        "@context" => !is_standard_schema_org_context(v),
        _ => true,
    })
}

fn validate_json_depth(value: &Value, depth: usize) -> Result<(), OgImageError> {
    if depth > MAX_JSON_LD_DEPTH {
        return Err(OgImageError::InvalidInput(format!(
            "json_ld exceeds maximum nesting depth of {MAX_JSON_LD_DEPTH}"
        )));
    }
    match value {
        Value::Array(items) => {
            for item in items {
                validate_json_depth(item, depth + 1)?;
            }
        }
        Value::Object(map) => {
            for val in map.values() {
                validate_json_depth(val, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn attach_json_ld_strict(
    mut head: Head,
    value: &Value,
    depth: usize,
    count: &mut usize,
) -> Result<Head, OgImageError> {
    if depth > MAX_JSON_LD_DEPTH {
        return Err(OgImageError::InvalidInput(format!(
            "json_ld exceeds maximum nesting depth of {MAX_JSON_LD_DEPTH}"
        )));
    }

    match value {
        Value::Object(map) => {
            if let Some(schema_type) = extract_schema_type_strict(map)? {
                if let Some(ctx) = map.get("@context")
                    && !is_standard_schema_org_context(ctx)
                {
                    return Err(OgImageError::InvalidInput(
                        "json_ld custom `@context` cannot be preserved by laravel::head; only standard schema.org context is supported".to_owned(),
                    ));
                }
                *count += 1;
                if *count > MAX_JSON_LD_ITEMS {
                    return Err(OgImageError::InvalidInput(format!(
                        "json_ld exceeds maximum of {MAX_JSON_LD_ITEMS} schema objects"
                    )));
                }
                validate_json_depth(value, depth)?;
                head = head.schema(JsonLdObject { schema_type, value });
                Ok(head)
            } else if let Some(Value::Array(graph)) = map.get("@graph") {
                if has_non_flattenable_graph_properties(map) {
                    return Err(OgImageError::InvalidInput(
                        "json_ld `@graph` container with custom `@context`, `@id`, or graph-level properties cannot be flattened without losing semantics".to_owned(),
                    ));
                }
                for item in graph {
                    head = attach_json_ld_strict(head, item, depth + 1, count)?;
                }
                Ok(head)
            } else {
                Err(OgImageError::InvalidInput(
                    "json_ld object must specify a non-empty `@type` or `@graph` array".to_owned(),
                ))
            }
        }
        Value::Array(items) => {
            for item in items {
                head = attach_json_ld_strict(head, item, depth + 1, count)?;
            }
            Ok(head)
        }
        _ => Err(OgImageError::InvalidInput(
            "json_ld value must be a JSON object or array of objects".to_owned(),
        )),
    }
}

fn attach_json_ld_lenient(
    mut head: Head,
    value: &Value,
    depth: usize,
    count: &mut usize,
) -> Head {
    if depth > MAX_JSON_LD_DEPTH || *count >= MAX_JSON_LD_ITEMS {
        tracing::warn!("Skipping PageSeo json_ld entry exceeding depth or item limits");
        return head;
    }

    match value {
        Value::Object(map) => {
            if let Some(schema_type) = extract_schema_type_lenient(map) {
                if validate_json_depth(value, depth).is_ok() {
                    *count += 1;
                    head = head.schema(JsonLdObject { schema_type, value });
                } else {
                    tracing::warn!("Skipping overly nested PageSeo json_ld object");
                }
            } else if let Some(Value::Array(graph)) = map.get("@graph") {
                if has_non_flattenable_graph_properties(map) {
                    tracing::warn!(
                        "Flattening PageSeo json_ld `@graph` drops unsupported graph-level properties (`@context`/`@id`); use `try_build_head` for strict validation"
                    );
                }
                for item in graph {
                    if *count >= MAX_JSON_LD_ITEMS {
                        break;
                    }
                    head = attach_json_ld_lenient(head, item, depth + 1, count);
                }
            } else {
                tracing::warn!(
                    "Skipping PageSeo json_ld object without a non-empty `@type` or `@graph`"
                );
            }
        }
        Value::Array(items) => {
            for item in items {
                if *count >= MAX_JSON_LD_ITEMS {
                    break;
                }
                head = attach_json_ld_lenient(head, item, depth + 1, count);
            }
        }
        _ => {
            tracing::warn!("Skipping non-object PageSeo json_ld value");
        }
    }
    head
}

impl From<&PageSeo> for Head {
    fn from(seo: &PageSeo) -> Self {
        build_head(seo)
    }
}

impl From<PageSeo> for Head {
    fn from(seo: PageSeo) -> Self {
        build_head(&seo)
    }
}

/// Merges [`PageSeo`] metadata into the current request's [`laravel::head`] document.
///
/// # Panics
///
/// Panics outside of an active Laravel HTTP request, matching [`laravel::head::merge`].
#[track_caller]
pub fn apply_page_seo(seo: &PageSeo) {
    head::merge(build_head(seo));
}
