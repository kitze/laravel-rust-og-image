use std::fmt::Write as _;

use unicode_segmentation::UnicodeSegmentation;

use crate::config::{MAX_DIMENSION, MIN_DIMENSION};
use crate::error::OgImageError;

const MAX_TITLE_LINES: usize = 3;
const MAX_SUBTITLE_LINES: usize = 2;
const MAX_WRAP_PREALLOC_LINES: usize = 64;
const MAX_HEX_COLOR_INPUT_BYTES: usize = 32;

/// Maximum allowed UTF-8 byte length for [`OgCard::title`].
pub const MAX_TITLE_BYTES: usize = 512;
/// Maximum allowed UTF-8 byte length for [`OgCard::subtitle`].
pub const MAX_SUBTITLE_BYTES: usize = 1024;
/// Maximum allowed UTF-8 byte length for [`OgCard::eyebrow`].
pub const MAX_EYEBROW_BYTES: usize = 128;
/// Maximum allowed UTF-8 byte length for [`OgCard::badge`].
pub const MAX_BADGE_BYTES: usize = 64;
/// Maximum allowed UTF-8 byte length for [`OgCard::footer`].
pub const MAX_FOOTER_BYTES: usize = 256;
/// Maximum allowed UTF-8 byte length for [`OgCard::custom_mark_svg`].
pub const MAX_CUSTOM_MARK_SVG_BYTES: usize = 64 * 1024;
/// Maximum allowed UTF-8 byte length for [`OgCard::font_family`].
pub const MAX_FONT_FAMILY_BYTES: usize = 256;

/// Declarative OpenGraph card specification rendered to SVG and PNG.
///
/// All text fields (`title`, `subtitle`, `eyebrow`, `footer`, `badge`) are length-checked,
/// stripped of XML 1.0 illegal characters, strictly XML-escaped, and word-wrapped before SVG
/// generation.
///
/// # Security Note on `custom_mark_svg`
///
/// [`OgCard::custom_mark_svg`] embeds trusted developer-supplied static SVG markup (such as
/// a brand logo mark) inside a scaled, clipped `<svg viewBox="0 0 140 140" overflow="hidden">`
/// container. Never pass untrusted user input into `custom_mark_svg`. External resource
/// references (such as `http://` or `file://` `<image>` links) are still blocked at render time.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OgCard {
    pub title: String,
    pub subtitle: Option<String>,
    pub eyebrow: Option<String>,
    pub footer: Option<String>,
    pub background: String,
    pub foreground: String,
    pub muted: String,
    pub accent: String,
    pub accent_secondary: String,
    pub badge: Option<String>,
    /// Optional trusted static developer SVG snippet for a brand mark (`140x140` coordinate space).
    pub custom_mark_svg: Option<String>,
    pub font_family: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

impl Default for OgCard {
    fn default() -> Self {
        Self {
            title: String::new(),
            subtitle: None,
            eyebrow: None,
            footer: None,
            background: "#0F172A".to_owned(),
            foreground: "#F8FAFC".to_owned(),
            muted: "#94A3B8".to_owned(),
            accent: "#6366F1".to_owned(),
            accent_secondary: "#EC4899".to_owned(),
            badge: None,
            custom_mark_svg: None,
            font_family: None,
            width: None,
            height: None,
        }
    }
}

impl OgCard {
    /// Creates a new OpenGraph card with the given title and default dark editorial palette.
    #[must_use]
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn subtitle(mut self, subtitle: impl Into<String>) -> Self {
        self.subtitle = Some(subtitle.into());
        self
    }

    #[must_use]
    pub fn eyebrow(mut self, eyebrow: impl Into<String>) -> Self {
        self.eyebrow = Some(eyebrow.into());
        self
    }

    #[must_use]
    pub fn footer(mut self, footer: impl Into<String>) -> Self {
        self.footer = Some(footer.into());
        self
    }

    #[must_use]
    pub fn background(mut self, hex: impl Into<String>) -> Self {
        self.background = hex.into();
        self
    }

    #[must_use]
    pub fn foreground(mut self, hex: impl Into<String>) -> Self {
        self.foreground = hex.into();
        self
    }

    #[must_use]
    pub fn muted(mut self, hex: impl Into<String>) -> Self {
        self.muted = hex.into();
        self
    }

    #[must_use]
    pub fn accent(mut self, hex: impl Into<String>) -> Self {
        self.accent = hex.into();
        self
    }

    #[must_use]
    pub fn accent_secondary(mut self, hex: impl Into<String>) -> Self {
        self.accent_secondary = hex.into();
        self
    }

    #[must_use]
    pub fn badge(mut self, badge: impl Into<String>) -> Self {
        self.badge = Some(badge.into());
        self
    }

    /// Sets a trusted developer-supplied static SVG snippet rendered as a brand mark inside a
    /// clipped `140x140` viewBox.
    ///
    /// Do NOT pass untrusted user input here.
    #[must_use]
    pub fn custom_mark_svg(mut self, svg_snippet: impl Into<String>) -> Self {
        self.custom_mark_svg = Some(svg_snippet.into());
        self
    }

    #[must_use]
    pub fn font_family(mut self, family: impl Into<String>) -> Self {
        self.font_family = Some(family.into());
        self
    }

    #[must_use]
    pub const fn width(mut self, width: u32) -> Self {
        self.width = Some(width);
        self
    }

    #[must_use]
    pub const fn height(mut self, height: u32) -> Self {
        self.height = Some(height);
        self
    }

    #[must_use]
    pub const fn size(mut self, width: u32, height: u32) -> Self {
        self.width = Some(width);
        self.height = Some(height);
        self
    }
}

const fn is_illegal_xml_1_0_char(ch: char) -> bool {
    ch.is_control() || matches!(ch, '\u{FFFE}' | '\u{FFFF}')
}

/// Validates a `#RGB` or `#RRGGBB` hex color literal strictly.
pub fn validate_hex_color(raw: &str) -> Result<&str, OgImageError> {
    if raw.len() > MAX_HEX_COLOR_INPUT_BYTES {
        return Err(OgImageError::InvalidColor(
            "value exceeds maximum hex color length".to_owned(),
        ));
    }
    let trimmed = raw.trim();
    let Some(hex_digits) = trimmed.strip_prefix('#') else {
        return Err(OgImageError::InvalidColor(
            "missing leading '#'".to_owned(),
        ));
    };
    if (hex_digits.len() == 3 || hex_digits.len() == 6)
        && hex_digits.bytes().all(|b| b.is_ascii_hexdigit())
    {
        Ok(trimmed)
    } else {
        Err(OgImageError::InvalidColor(
            "must contain 3 or 6 ASCII hex digits".to_owned(),
        ))
    }
}

/// Validates image output dimensions against `200..=2400`.
pub fn validate_dimensions(width: u32, height: u32) -> Result<(u32, u32), OgImageError> {
    if !(MIN_DIMENSION..=MAX_DIMENSION).contains(&width) {
        return Err(OgImageError::InvalidDimensions(format!(
            "width {width} must be between {MIN_DIMENSION} and {MAX_DIMENSION}"
        )));
    }
    if !(MIN_DIMENSION..=MAX_DIMENSION).contains(&height) {
        return Err(OgImageError::InvalidDimensions(format!(
            "height {height} must be between {MIN_DIMENSION} and {MAX_DIMENSION}"
        )));
    }
    Ok((width, height))
}

/// Strictly escapes text for safe interpolation inside XML text nodes and attribute values.
///
/// Illegal XML 1.0 control characters and noncharacters (`U+FFFE`, `U+FFFF`) are removed.
#[must_use]
pub fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '\t' | '\n' | '\r' => out.push(' '),
            c if is_illegal_xml_1_0_char(c) => {}
            c => out.push(c),
        }
    }
    out
}

fn check_field_len(name: &str, value: &str, max_bytes: usize) -> Result<(), OgImageError> {
    if value.len() > max_bytes {
        return Err(OgImageError::InvalidInput(format!(
            "{name} length of {} bytes exceeds maximum allowed size of {max_bytes} bytes",
            value.len()
        )));
    }
    Ok(())
}

fn validate_card_field_limits(card: &OgCard) -> Result<(), OgImageError> {
    check_field_len("title", &card.title, MAX_TITLE_BYTES)?;
    if let Some(subtitle) = &card.subtitle {
        check_field_len("subtitle", subtitle, MAX_SUBTITLE_BYTES)?;
    }
    if let Some(eyebrow) = &card.eyebrow {
        check_field_len("eyebrow", eyebrow, MAX_EYEBROW_BYTES)?;
    }
    if let Some(badge) = &card.badge {
        check_field_len("badge", badge, MAX_BADGE_BYTES)?;
    }
    if let Some(footer) = &card.footer {
        check_field_len("footer", footer, MAX_FOOTER_BYTES)?;
    }
    if let Some(mark) = &card.custom_mark_svg {
        check_field_len("custom_mark_svg", mark, MAX_CUSTOM_MARK_SVG_BYTES)?;
    }
    if let Some(family) = &card.font_family {
        check_field_len("font_family", family, MAX_FONT_FAMILY_BYTES)?;
    }
    Ok(())
}

fn validate_font_family(family: &str) -> Result<String, OgImageError> {
    check_field_len("font_family", family, MAX_FONT_FAMILY_BYTES)?;
    let trimmed = family.trim();
    if trimmed.is_empty() {
        return Err(OgImageError::InvalidInput(
            "font_family must not be empty".to_owned(),
        ));
    }
    if trimmed.chars().any(|c| {
        is_illegal_xml_1_0_char(c) || matches!(c, '<' | '>' | '"' | ';' | '{' | '}' | '\\')
    }) {
        return Err(OgImageError::InvalidInput(
            "font_family contains forbidden characters".to_owned(),
        ));
    }
    Ok(escape_xml(trimmed))
}

/// Estimates visual horizontal width in normalized glyph units for a character so
/// wrapping respects narrow/wide Latin and CJK glyphs safely without byte slicing.
fn char_width_units(ch: char) -> f32 {
    match ch {
        ' ' => 0.34,
        'i' | 'l' | 'I' | '!' | '|' | '.' | ',' | ':' | ';' | '\'' | '`' => 0.38,
        'f' | 'j' | 'r' | 't' | '(' | ')' | '[' | ']' | '-' | '/' => 0.50,
        'M' | 'W' => 1.45,
        'm' | 'w' | '@' | '%' | '&' | '—' => 1.32,
        'A'..='Z' => 1.02,
        '0'..='9' => 0.85,
        c if (c as u32) >= 0x2E80 => 1.55,
        _ => 0.80,
    }
}

fn grapheme_width_units(grapheme: &str) -> f32 {
    let mut chars = grapheme.chars();
    let Some(first) = chars.next() else {
        return 0.0;
    };
    // Multi-scalar emoji sequences (ZWJ, variation selector, skin-tone modifiers) render as one wide glyph.
    if grapheme.chars().any(|c| {
        c == '\u{200D}'
            || c == '\u{FE0F}'
            || matches!(c as u32, 0x1F3FB..=0x1F3FF | 0x1F1E6..=0x1F1FF | 0x1F300..=0x1FAFF)
    }) {
        return 1.55;
    }
    char_width_units(first)
}

fn str_width_units(text: &str) -> f32 {
    text.graphemes(true).map(grapheme_width_units).sum()
}

fn normalize_inline_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len().min(MAX_SUBTITLE_BYTES));
    let mut prev_space = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else if !is_illegal_xml_1_0_char(ch) {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn truncate_to_units(text: &str, max_units: f32) -> String {
    let ellipsis = '…';
    let ellipsis_w = char_width_units(ellipsis);
    let budget = (max_units - ellipsis_w).max(0.5);
    let mut out = String::new();
    let mut used = 0.0_f32;
    for grapheme in text.graphemes(true) {
        let w = grapheme_width_units(grapheme);
        if used + w > budget && !out.is_empty() {
            break;
        }
        out.push_str(grapheme);
        used += w;
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out.push(ellipsis);
    out
}

/// Measures `word` incrementally by extended grapheme clusters until either the entire word fits
/// within `budget` (returning `(word.len(), total_width, false)`) or adding the next grapheme
/// would exceed `budget` (returning `(split_byte, width_so_far, true)` without scanning the
/// remainder of `word`).
fn measure_prefix_within_budget(word: &str, existing_w: f32, max_units: f32) -> (usize, f32, bool) {
    let mut split_byte = 0;
    let mut acc = 0.0_f32;
    for (b_idx, grapheme) in word.grapheme_indices(true) {
        let w = grapheme_width_units(grapheme);
        if existing_w + acc + w > max_units {
            if b_idx == 0 && existing_w == 0.0 {
                // Always make forward progress of at least one grapheme cluster on an empty line.
                return (grapheme.len(), w, grapheme.len() < word.len());
            }
            return (split_byte, acc, true);
        }
        acc += w;
        split_byte = b_idx + grapheme.len();
    }
    (word.len(), acc, false)
}

/// Character-safe word wrapper with visual-width budget and ellipsis truncation on the final line.
///
/// Streams words lazily in linear time and bounds internal `Vec` preallocation so long unbroken
/// tokens or large `max_lines` values cannot trigger quadratic work or excessive upfront allocation.
#[must_use]
pub fn wrap_text(input: &str, max_units: f32, max_lines: usize) -> Vec<String> {
    if max_lines == 0 {
        return Vec::new();
    }
    let normalized = normalize_inline_whitespace(input);
    if normalized.is_empty() {
        return Vec::new();
    }

    let max_units = max_units.max(4.0);
    let mut words = normalized.split(' ');
    let mut pending: Option<&str> = None;
    let mut lines: Vec<String> = Vec::with_capacity(max_lines.min(MAX_WRAP_PREALLOC_LINES));
    let mut current = String::new();
    let mut current_w = 0.0_f32;
    let space_w = char_width_units(' ');
    let mut truncated = false;

    while let Some(word) = pending.take().or_else(|| words.next()) {
        if current.is_empty() {
            let (split_byte, chunk_w, exceeded) =
                measure_prefix_within_budget(word, 0.0, max_units);
            if !exceeded {
                current.push_str(word);
                current_w = chunk_w;
            } else {
                // Single token exceeds line width: split safely along char boundaries in O(chunk).
                if lines.len() + 1 == max_lines {
                    lines.push(truncate_to_units(word, max_units));
                    truncated = false; // already ellipsized
                    break;
                }
                let (head, tail) = word.split_at(split_byte);
                lines.push(head.to_owned());
                if !tail.is_empty() {
                    pending = Some(tail);
                }
            }
        } else {
            let (_, word_w, exceeded) =
                measure_prefix_within_budget(word, current_w + space_w, max_units);
            if !exceeded {
                current.push(' ');
                current.push_str(word);
                current_w += space_w + word_w;
            } else if lines.len() + 1 == max_lines {
                truncated = true;
                break;
            } else {
                lines.push(std::mem::take(&mut current));
                current_w = 0.0;
                pending = Some(word);
            }
        }
    }

    if !current.is_empty() && lines.len() < max_lines {
        if truncated {
            let with_ellipsis = if str_width_units(&current) + char_width_units('…') <= max_units {
                format!("{current}…")
            } else {
                truncate_to_units(&current, max_units)
            };
            lines.push(with_ellipsis);
        } else {
            lines.push(current);
        }
    }

    lines
}

/// Renders an [`OgCard`] into a self-contained SVG document with explicit pixel dimensions.
pub fn render_card_svg(
    card: &OgCard,
    default_font_family: &str,
    default_width: u32,
    default_height: u32,
) -> Result<(String, u32, u32), OgImageError> {
    validate_card_field_limits(card)?;

    let width = card.width.unwrap_or(default_width);
    let height = card.height.unwrap_or(default_height);
    validate_dimensions(width, height)?;

    let bg = validate_hex_color(&card.background)?;
    let fg = validate_hex_color(&card.foreground)?;
    let muted = validate_hex_color(&card.muted)?;
    let accent = validate_hex_color(&card.accent)?;
    let accent_secondary = validate_hex_color(&card.accent_secondary)?;

    let raw_font = card
        .font_family
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_font_family);
    let font_family = validate_font_family(raw_font)?;

    let w = f32::from(u16::try_from(width).unwrap_or(1200));
    let h = f32::from(u16::try_from(height).unwrap_or(630));
    let scale = (w / 1200.0).min(h / 630.0);

    let pad_x = (76.0 * scale).round();
    let pad_y = (64.0 * scale).round();
    let has_mark = card
        .custom_mark_svg
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());

    let mark_box = if has_mark { (140.0 * scale).round() } else { 0.0 };
    let text_area_width = (w - pad_x * 2.0 - if has_mark { mark_box + 36.0 * scale } else { 0.0 })
        .max(120.0);

    // Choose responsive title font size so shorter titles read boldly while longer titles fit cleanly.
    let normalized_title = normalize_inline_whitespace(&card.title);
    let title_units = str_width_units(&normalized_title);
    let base_title_px = if title_units <= 20.0 {
        66.0
    } else if title_units <= 42.0 {
        56.0
    } else {
        48.0
    } * scale;
    let title_px = base_title_px.clamp(18.0, 96.0);
    let title_line_h = (title_px * 1.18).round();
    // Use a conservative bold-weight horizontal advance estimate (~0.74 * font_size per unit) so
    // wide uppercase Latin and CJK glyphs wrap inside the text area before clipping.
    let title_max_units = text_area_width / (title_px * 0.74);
    let title_lines = wrap_text(&normalized_title, title_max_units, MAX_TITLE_LINES);

    let subtitle_px = (28.0 * scale).clamp(12.0, 44.0);
    let subtitle_line_h = (subtitle_px * 1.42).round();
    let subtitle_max_units = text_area_width / (subtitle_px * 0.60);
    let subtitle_lines = card
        .subtitle
        .as_deref()
        .map(|s| wrap_text(s, subtitle_max_units, MAX_SUBTITLE_LINES))
        .unwrap_or_default();

    let eyebrow_px = (20.0 * scale).clamp(11.0, 32.0);
    let eyebrow_letter_spacing = (2.0 * scale).max(0.5);
    let footer_px = (20.0 * scale).clamp(11.0, 30.0);
    let badge_px = (18.0 * scale).clamp(11.0, 28.0);

    // Measure eyebrow AFTER uppercasing and include letter-spacing in the unit budget.
    let eyebrow_text = card
        .eyebrow
        .as_deref()
        .map(normalize_inline_whitespace)
        .filter(|s| !s.is_empty())
        .map(|s| {
            let upper = s.to_uppercase();
            let max_u = (text_area_width * 0.7) / (eyebrow_px * 0.65 + eyebrow_letter_spacing);
            if str_width_units(&upper) > max_u {
                truncate_to_units(&upper, max_u)
            } else {
                upper
            }
        });

    let badge_pad_x = (18.0 * scale).max(6.0);
    let max_badge_width = w * 0.38;
    let max_badge_units =
        (((max_badge_width - 2.0 * badge_pad_x).max(badge_px)) / (badge_px * 0.70)).min(22.0);
    let badge_text = card
        .badge
        .as_deref()
        .map(normalize_inline_whitespace)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if str_width_units(&s) > max_badge_units {
                truncate_to_units(&s, max_badge_units)
            } else {
                s
            }
        });

    let footer_text = card
        .footer
        .as_deref()
        .map(normalize_inline_whitespace)
        .filter(|s| !s.is_empty())
        .map(|s| {
            let max_u = (w - pad_x * 2.0) / (footer_px * 0.62);
            if str_width_units(&s) > max_u {
                truncate_to_units(&s, max_u)
            } else {
                s
            }
        });

    let mut svg = String::with_capacity(4096);
    let _ = write!(
        svg,
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" viewBox="0 0 {width} {height}">"#
    );

    // Defs: subtle ambient radial glows + top accent gradient bar + content text clip rect.
    let _ = write!(
        svg,
        r##"<defs>
  <linearGradient id="og-accent-bar" x1="0%" y1="0%" x2="100%" y2="0%">
    <stop offset="0%" stop-color="{accent}"/>
    <stop offset="100%" stop-color="{accent_secondary}"/>
  </linearGradient>
  <radialGradient id="og-glow-1" cx="85%" cy="15%" r="55%">
    <stop offset="0%" stop-color="{accent}" stop-opacity="0.28"/>
    <stop offset="100%" stop-color="{accent}" stop-opacity="0"/>
  </radialGradient>
  <radialGradient id="og-glow-2" cx="15%" cy="90%" r="50%">
    <stop offset="0%" stop-color="{accent_secondary}" stop-opacity="0.22"/>
    <stop offset="100%" stop-color="{accent_secondary}" stop-opacity="0"/>
  </radialGradient>
  <clipPath id="og-text-clip">
    <rect x="{pad_x:.1}" y="0" width="{text_area_width:.1}" height="{height}"/>
  </clipPath>
</defs>"##
    );

    // Background + glows + subtle framing border + top accent stripe.
    let bar_h = (8.0 * scale).max(3.0).round();
    let frame_inset = (24.0 * scale).round();
    let frame_w = (w - frame_inset * 2.0).max(1.0);
    let frame_h = (h - frame_inset * 2.0).max(1.0);
    let frame_r = (24.0 * scale).round();

    let _ = write!(
        svg,
        r#"<rect width="{width}" height="{height}" fill="{bg}"/>
<rect width="{width}" height="{height}" fill="url(#og-glow-1)"/>
<rect width="{width}" height="{height}" fill="url(#og-glow-2)"/>
<rect x="0" y="0" width="{width}" height="{bar_h}" fill="url(#og-accent-bar)"/>
<rect x="{frame_inset}" y="{frame_inset}" width="{frame_w}" height="{frame_h}" rx="{frame_r}" fill="none" stroke="{fg}" stroke-opacity="0.09" stroke-width="1.5"/>"#
    );

    // Top row: Eyebrow (left) + optional pill Badge.
    let top_row_y = pad_y + eyebrow_px + 12.0 * scale;
    let mut cursor_y = pad_y + 24.0 * scale;

    if let Some(eyebrow) = &eyebrow_text {
        let escaped = escape_xml(eyebrow);
        let dot_r = (5.0 * scale).max(2.5);
        let dot_cx = pad_x + dot_r;
        let dot_cy = top_row_y - eyebrow_px * 0.34;
        let text_x = pad_x + dot_r * 2.0 + 12.0 * scale;
        let _ = write!(
            svg,
            r#"<circle cx="{dot_cx:.1}" cy="{dot_cy:.1}" r="{dot_r:.1}" fill="{accent}"/>
<text x="{text_x:.1}" y="{top_row_y:.1}" fill="{accent}" font-family="{font_family}" font-size="{eyebrow_px:.1}" font-weight="700" letter-spacing="{eyebrow_letter_spacing:.1}">{escaped}</text>"#
        );
        cursor_y = top_row_y + 42.0 * scale;
    }

    if let Some(badge) = &badge_text {
        let escaped = escape_xml(badge);
        let badge_h = (badge_px * 2.0).round();
        let est_text_w = str_width_units(badge) * badge_px * 0.70;
        let badge_w = (est_text_w + badge_pad_x * 2.0).clamp(64.0 * scale, max_badge_width);
        let badge_x = if has_mark {
            w - pad_x - mark_box - 24.0 * scale - badge_w
        } else {
            w - pad_x - badge_w
        }
        .max(pad_x);
        let badge_y = pad_y + 4.0 * scale;
        let badge_r = badge_h / 2.0;
        let text_cx = badge_x + badge_w / 2.0;
        let text_y = badge_y + badge_h * 0.66;
        let clip_x = badge_x + 4.0 * scale;
        let clip_w = (badge_w - 8.0 * scale).max(1.0);
        let _ = write!(
            svg,
            r#"<clipPath id="og-badge-clip"><rect x="{clip_x:.1}" y="{badge_y:.1}" width="{clip_w:.1}" height="{badge_h:.1}" rx="{badge_r:.1}"/></clipPath>
<rect x="{badge_x:.1}" y="{badge_y:.1}" width="{badge_w:.1}" height="{badge_h:.1}" rx="{badge_r:.1}" fill="{accent}" fill-opacity="0.18" stroke="{accent}" stroke-opacity="0.55" stroke-width="1.5"/>
<g clip-path="url(#og-badge-clip)"><text x="{text_cx:.1}" y="{text_y:.1}" text-anchor="middle" fill="{fg}" font-family="{font_family}" font-size="{badge_px:.1}" font-weight="600">{escaped}</text></g>"#
        );
        if eyebrow_text.is_none() {
            cursor_y = badge_y + badge_h + 34.0 * scale;
        }
    }

    // Optional trusted developer brand mark in top-right slot, scaled and clipped cleanly.
    if let Some(mark_svg) = card
        .custom_mark_svg
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let mark_x = (w - pad_x - mark_box).round();
        let mark_y = (pad_y + 8.0 * scale).round();
        let _ = write!(
            svg,
            r#"<svg x="{mark_x:.1}" y="{mark_y:.1}" width="{mark_box:.1}" height="{mark_box:.1}" viewBox="0 0 140 140" overflow="hidden">{mark_svg}</svg>"#
        );
    }

    // Vertically balance the main title + subtitle block cleanly inside the card.
    let footer_reserved = if footer_text.is_some() {
        92.0 * scale
    } else {
        pad_y
    };
    let available_bottom = (h - footer_reserved).max(cursor_y + 40.0);
    let title_block_h = title_lines.len() as f32 * title_line_h;
    let subtitle_gap = if !title_lines.is_empty() && !subtitle_lines.is_empty() {
        22.0 * scale
    } else {
        0.0
    };
    let subtitle_block_h = subtitle_lines.len() as f32 * subtitle_line_h;
    let content_h = title_block_h + subtitle_gap + subtitle_block_h;
    let remaining_v = (available_bottom - cursor_y - content_h).max(0.0);
    let mut y = cursor_y + (remaining_v * 0.38) + title_px * 0.85;

    if !title_lines.is_empty() || !subtitle_lines.is_empty() {
        svg.push_str(r#"<g clip-path="url(#og-text-clip)">"#);
    }

    for line in &title_lines {
        let escaped = escape_xml(line);
        let _ = write!(
            svg,
            r#"<text x="{pad_x:.1}" y="{y:.1}" fill="{fg}" font-family="{font_family}" font-size="{title_px:.1}" font-weight="700">{escaped}</text>"#
        );
        y += title_line_h;
    }

    if !subtitle_lines.is_empty() {
        y += subtitle_gap - (title_line_h - title_px) + subtitle_px * 0.4;
        for line in &subtitle_lines {
            let escaped = escape_xml(line);
            let _ = write!(
                svg,
                r#"<text x="{pad_x:.1}" y="{y:.1}" fill="{muted}" font-family="{font_family}" font-size="{subtitle_px:.1}" font-weight="400">{escaped}</text>"#
            );
            y += subtitle_line_h;
        }
    }

    if !title_lines.is_empty() || !subtitle_lines.is_empty() {
        svg.push_str("</g>");
    }

    // Optional bottom divider + footer.
    if let Some(footer) = &footer_text {
        let escaped = escape_xml(footer);
        let divider_y = (h - pad_y - 42.0 * scale).round();
        let footer_y = (h - pad_y + 2.0 * scale).round();
        let x2 = (w - pad_x).round();
        let _ = write!(
            svg,
            r#"<line x1="{pad_x:.1}" y1="{divider_y:.1}" x2="{x2:.1}" y2="{divider_y:.1}" stroke="{fg}" stroke-opacity="0.14" stroke-width="1"/>
<text x="{pad_x:.1}" y="{footer_y:.1}" fill="{muted}" font-family="{font_family}" font-size="{footer_px:.1}" font-weight="500">{escaped}</text>"#
        );
    }

    svg.push_str("</svg>");
    Ok((svg, width, height))
}
