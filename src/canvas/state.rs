use std::borrow::Cow;

use parley::{FontFamilyName, GenericFamily};
use vello_cpu::{
    kurbo::{Affine, Cap, Join, Stroke},
    peniko::Color,
};

use super::{TextAlign, TextBaseline};

/// The 2D drawing state that lives on the JS side.
///
/// This is intentionally separate from [`crate::canvas::CanvasStore`]: the
/// backend never needs to know the current fill style, transform, or saved
/// state stack.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct CanvasContextState {
    pub global_alpha: f32,
    pub fill_style: Color,
    pub fill_style_css: String,
    pub stroke_style: Color,
    pub stroke_style_css: String,
    pub line_width: f32,
    pub line_cap: String,
    pub line_join: String,
    pub miter_limit: f32,
    pub line_dash: Vec<f64>,
    pub line_dash_offset: f32,
    pub transform: Affine,
    pub shadow_offset_x: f32,
    pub shadow_offset_y: f32,
    pub shadow_blur: f32,
    pub shadow_color: Color,
    pub shadow_color_css: String,
    pub font: String,
    pub font_size: f32,
    pub font_family: String,
    pub font_weight: f32,
    pub text_align: TextAlign,
    pub text_baseline: TextBaseline,
    pub clips_pushed: usize,
}

impl Default for CanvasContextState {
    fn default() -> Self {
        Self {
            global_alpha: 1.0,
            fill_style: Color::from_rgba8(0, 0, 0, 255),
            fill_style_css: "#000000".to_string(),
            stroke_style: Color::from_rgba8(0, 0, 0, 255),
            stroke_style_css: "#000000".to_string(),
            line_width: 1.0,
            line_cap: "butt".to_string(),
            line_join: "miter".to_string(),
            miter_limit: 10.0,
            line_dash: Vec::new(),
            line_dash_offset: 0.0,
            transform: Affine::IDENTITY,
            shadow_offset_x: 0.0,
            shadow_offset_y: 0.0,
            shadow_blur: 0.0,
            shadow_color: Color::from_rgba8(0, 0, 0, 0),
            shadow_color_css: "rgba(0, 0, 0, 0)".to_string(),
            font: "10px sans-serif".to_string(),
            font_size: 10.0,
            font_family: "sans-serif".to_string(),
            font_weight: 400.0,
            text_align: TextAlign::Start,
            text_baseline: TextBaseline::Alphabetic,
            clips_pushed: 0,
        }
    }
}

impl CanvasContextState {
    pub fn stroke(&self) -> Stroke {
        let width = f64::from(self.line_width.max(0.0));
        let mut stroke = Stroke::new(width);
        stroke.miter_limit = f64::from(self.miter_limit.max(1.0));
        stroke.start_cap = match self.line_cap.as_str() {
            "round" => Cap::Round,
            "square" => Cap::Square,
            _ => Cap::Butt,
        };
        stroke.end_cap = stroke.start_cap;
        stroke.join = match self.line_join.as_str() {
            "round" => Join::Round,
            "bevel" => Join::Bevel,
            _ => Join::Miter,
        };
        stroke.dash_pattern = self.line_dash.iter().copied().collect();
        stroke.dash_offset = f64::from(self.line_dash_offset);
        stroke
    }

    pub fn effective_color(&self, color: Color) -> Color {
        if self.global_alpha >= 1.0 {
            return color;
        }
        let [r, g, b, a] = color.components;
        Color::new([r, g, b, a * self.global_alpha.clamp(0.0, 1.0)])
    }
}

/// Parse the small CSS color subset currently used by the canvas API.
pub fn parse_color(value: &str) -> Option<Color> {
    let value = value.trim().to_ascii_lowercase();
    match value.as_str() {
        "black" => return Some(Color::from_rgba8(0, 0, 0, 255)),
        "white" => return Some(Color::from_rgba8(255, 255, 255, 255)),
        "red" => return Some(Color::from_rgba8(255, 0, 0, 255)),
        "green" => return Some(Color::from_rgba8(0, 128, 0, 255)),
        "blue" => return Some(Color::from_rgba8(0, 0, 255, 255)),
        "transparent" => return Some(Color::from_rgba8(0, 0, 0, 0)),
        _ => {}
    }

    // The functional notations are parsed before the hex form so that a
    // malformed rgb() call still falls through to `None` instead of being
    // mistaken for something else.
    if let Some(color) = parse_function_color(&value) {
        return Some(color);
    }

    let hex = value.strip_prefix('#')?;
    let nibble = |byte: u8| -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            _ => None,
        }
    };
    let pair = |a: u8, b: u8| -> Option<u8> { Some(nibble(a)? * 16 + nibble(b)?) };

    match hex.len() {
        3 => {
            let bytes = hex.as_bytes();
            Some(Color::from_rgba8(
                nibble(bytes[0])? * 17,
                nibble(bytes[1])? * 17,
                nibble(bytes[2])? * 17,
                255,
            ))
        }
        4 => {
            let bytes = hex.as_bytes();
            Some(Color::from_rgba8(
                nibble(bytes[0])? * 17,
                nibble(bytes[1])? * 17,
                nibble(bytes[2])? * 17,
                nibble(bytes[3])? * 17,
            ))
        }
        6 => {
            let bytes = hex.as_bytes();
            Some(Color::from_rgba8(
                pair(bytes[0], bytes[1])?,
                pair(bytes[2], bytes[3])?,
                pair(bytes[4], bytes[5])?,
                255,
            ))
        }
        8 => {
            let bytes = hex.as_bytes();
            Some(Color::from_rgba8(
                pair(bytes[0], bytes[1])?,
                pair(bytes[2], bytes[3])?,
                pair(bytes[4], bytes[5])?,
                pair(bytes[6], bytes[7])?,
            ))
        }
        _ => None,
    }
}

/// Parse the `rgb()` / `rgba()` functional notations.
///
/// Only the comma separated legacy syntax is supported. The modern space
/// separated syntax (`rgb(255 255 255 / 0.5)`) is deliberately rejected so
/// that unsupported input keeps the previous style, just like any other
/// unparsable color.
fn parse_function_color(value: &str) -> Option<Color> {
    let open = value.find('(')?;
    let name = value[..open].trim().to_ascii_lowercase();
    if name != "rgb" && name != "rgba" {
        return None;
    }

    let body = value[open + 1..].trim().strip_suffix(')')?.trim();
    if body.contains('/') {
        // Slash separated alpha belongs to the modern syntax only.
        return None;
    }

    let parts: Vec<&str> = body.split(',').map(str::trim).collect();
    if parts.len() != 3 && parts.len() != 4 {
        return None;
    }

    let r = parse_color_channel(parts[0])?;
    let g = parse_color_channel(parts[1])?;
    let b = parse_color_channel(parts[2])?;
    let alpha = match parts.get(3) {
        Some(token) => parse_color_alpha(token)?,
        None => 1.0,
    };

    let alpha = (alpha * 255.0).round().clamp(0.0, 255.0) as u8;
    Some(Color::from_rgba8(r, g, b, alpha))
}

/// Parse a single color channel: an integer in `0..=255` or a percentage.
///
/// Out of range values are clamped, matching the CSS behavior.
fn parse_color_channel(token: &str) -> Option<u8> {
    if let Some(percent) = token.strip_suffix('%') {
        let percent: f32 = percent.trim().parse().ok()?;
        if !percent.is_finite() {
            return None;
        }
        let scaled = (percent / 100.0) * 255.0;
        return Some(scaled.clamp(0.0, 255.0).round() as u8);
    }

    // Only integers are accepted here; CSS also allows fractional channels
    // in its modern syntax, which is not part of the supported subset.
    let value: i32 = token.parse().ok()?;
    Some(value.clamp(0, 255) as u8)
}

/// Parse an alpha value: a number in `0.0..=1.0` or a percentage.
///
/// Out of range values are clamped, matching the CSS behavior.
fn parse_color_alpha(token: &str) -> Option<f32> {
    let value = if let Some(percent) = token.strip_suffix('%') {
        let percent: f32 = percent.trim().parse().ok()?;
        percent / 100.0
    } else {
        token.parse::<f32>().ok()?
    };
    if !value.is_finite() {
        return None;
    }
    Some(value.clamp(0.0, 1.0))
}

/// A parsed CSS font shorthand.
#[derive(Clone, Debug)]
pub struct ParsedFont {
    pub size: f32,
    /// The raw `font-family` part of the shorthand, exactly as written.
    pub family: String,
    /// The individual families of the `font-family` list, with quotes removed.
    pub families: Vec<String>,
    pub weight: f32,
}

/// Split a CSS `font-family` list into its individual entries.
///
/// Entries are separated by commas. Surrounding whitespace is trimmed and a
/// matching pair of single or double quotes is removed. Empty entries are
/// dropped, so `"a,,b"` yields two families instead of three.
pub fn split_font_families(css: &str) -> Vec<String> {
    css.split(',')
        .map(|entry| {
            let entry = entry.trim();
            let unquoted = entry
                .strip_prefix('"')
                .and_then(|rest| rest.strip_suffix('"'))
                .or_else(|| {
                    entry
                        .strip_prefix('\'')
                        .and_then(|rest| rest.strip_suffix('\''))
                })
                .unwrap_or(entry);
            unquoted.trim().to_string()
        })
        .filter(|entry| !entry.is_empty())
        .collect()
}

/// Resolve a CSS `font-family` list into the font families parley expects.
///
/// Generic CSS families (`sans-serif`, `serif`, `monospace`, ...) are mapped to
/// their `GenericFamily` counterparts so that parley can expand them into the
/// concrete system fonts registered for that generic family. Every other entry
/// is kept as a named family.
///
/// If the list mentions no generic family at all, `sans-serif` is appended.
/// A stack that only contains named families which do not exist on the system
/// resolves to no font at all, which makes parley fall back to the last-resort
/// font and render everything as tofu.
pub fn resolve_font_families(css: &str) -> Vec<FontFamilyName<'static>> {
    let mut families = Vec::new();
    let mut has_generic = false;

    for entry in split_font_families(css) {
        match GenericFamily::parse(&entry) {
            Some(generic) => {
                has_generic = true;
                families.push(FontFamilyName::Generic(generic));
            }
            None => families.push(FontFamilyName::Named(Cow::Owned(entry))),
        }
    }

    if !has_generic {
        families.push(FontFamilyName::Generic(GenericFamily::SansSerif));
    }

    families
}

/// Minimal CSS font shorthand parser: `[weight] <size>px <family>`.
///
/// The weight token may be a numeric CSS weight (100..=1000) or one of the
/// usual keywords (`normal`, `bold`, `black`, ...). Other shorthand tokens are
/// accepted and ignored for now.
pub fn parse_font(value: &str) -> Option<ParsedFont> {
    let px = value.find("px")?;
    let prefix = value[..px].trim();
    let mut tokens = prefix.split_whitespace().collect::<Vec<_>>();
    let size = tokens.pop()?.parse::<f32>().ok()?;
    if !size.is_finite() || size <= 0.0 {
        return None;
    }

    let weight = tokens
        .iter()
        .rev()
        .find_map(|token| parse_font_weight(token))
        .unwrap_or(400.0);
    let family = value[px + 2..].trim();
    if family.is_empty() {
        return None;
    }

    Some(ParsedFont {
        size,
        family: family.to_string(),
        families: split_font_families(family),
        weight,
    })
}

fn parse_font_weight(token: &str) -> Option<f32> {
    let token = token.to_ascii_lowercase();
    let weight = match token.as_str() {
        "thin" => 100.0,
        "extralight" | "extra-light" | "ultralight" | "ultra-light" => 200.0,
        "light" => 300.0,
        "normal" | "regular" | "book" => 400.0,
        "medium" => 500.0,
        "semibold" | "semi-bold" | "demibold" | "demi-bold" => 600.0,
        "bold" => 700.0,
        "extrabold" | "extra-bold" | "ultrabold" | "ultra-bold" => 800.0,
        "black" | "heavy" => 900.0,
        "extrablack" | "extra-black" | "ultrablack" | "ultra-black" => 950.0,
        "bolder" => 700.0,
        "lighter" => 300.0,
        _ => token.parse::<f32>().ok()?,
    };

    weight.is_finite().then(|| weight.clamp(1.0, 1000.0))
}

pub fn parse_text_align(value: &str) -> Option<TextAlign> {
    match value {
        "start" => Some(TextAlign::Start),
        "end" => Some(TextAlign::End),
        "left" => Some(TextAlign::Left),
        "right" => Some(TextAlign::Right),
        "center" => Some(TextAlign::Center),
        _ => None,
    }
}

pub fn parse_text_baseline(value: &str) -> Option<TextBaseline> {
    match value {
        "top" => Some(TextBaseline::Top),
        "hanging" => Some(TextBaseline::Hanging),
        "middle" => Some(TextBaseline::Middle),
        "alphabetic" => Some(TextBaseline::Alphabetic),
        "ideographic" => Some(TextBaseline::Ideographic),
        "bottom" => Some(TextBaseline::Bottom),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use parley::{FontFamilyName, GenericFamily};

    use super::{parse_color, parse_font, resolve_font_families, split_font_families};

    fn named(name: &str) -> FontFamilyName<'static> {
        FontFamilyName::Named(Cow::Owned(name.to_string()))
    }

    /// Parse a color and return its straight (non-premultiplied) components.
    fn components(value: &str) -> [f32; 4] {
        parse_color(value)
            .unwrap_or_else(|| panic!("{value:?} should parse"))
            .components
    }

    fn assert_close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() <= 1.0,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn splits_comma_separated_font_stack() {
        let families = resolve_font_families("\"Noto Sans CJK SC\", sans-serif");

        assert_eq!(families.len(), 2);
        assert_eq!(families[0], named("Noto Sans CJK SC"));
        assert_eq!(
            families[1],
            FontFamilyName::Generic(GenericFamily::SansSerif)
        );
    }

    #[test]
    fn drops_quotes_whitespace_and_empty_entries() {
        assert_eq!(
            split_font_families("'a' , , \"b\""),
            vec!["a".to_string(), "b".to_string()]
        );
        assert!(split_font_families("").is_empty());
        assert!(split_font_families("   ").is_empty());
    }

    #[test]
    fn generic_families_are_case_insensitive() {
        let families = resolve_font_families("SANS-SERIF");

        assert_eq!(
            families,
            vec![FontFamilyName::Generic(GenericFamily::SansSerif)],
            "a generic family must not be appended twice"
        );

        let families = resolve_font_families("Monospace");
        assert_eq!(
            families,
            vec![FontFamilyName::Generic(GenericFamily::Monospace)]
        );
    }

    #[test]
    fn unknown_named_family_appends_sans_serif() {
        let families = resolve_font_families("No Such Font");

        assert_eq!(families.len(), 2);
        assert_eq!(families[0], named("No Such Font"));
        assert_eq!(
            families[1],
            FontFamilyName::Generic(GenericFamily::SansSerif)
        );
    }

    #[test]
    fn empty_font_stack_falls_back_to_sans_serif() {
        let families = resolve_font_families("");
        assert_eq!(
            families,
            vec![FontFamilyName::Generic(GenericFamily::SansSerif)]
        );

        let families = resolve_font_families("   ");
        assert_eq!(
            families,
            vec![FontFamilyName::Generic(GenericFamily::SansSerif)]
        );
    }

    #[test]
    fn rgba_keeps_channels_and_alpha() {
        let [r, g, b, a] = components("rgba(255, 255, 255, 0.14)");

        assert_close(r * 255.0, 255.0);
        assert_close(g * 255.0, 255.0);
        assert_close(b * 255.0, 255.0);
        assert_close(a * 255.0, 0.14 * 255.0);
    }

    #[test]
    fn rgb_without_alpha_is_opaque() {
        let [r, g, b, a] = components("rgb(22, 22, 26)");

        assert_close(r * 255.0, 22.0);
        assert_close(g * 255.0, 22.0);
        assert_close(b * 255.0, 26.0);
        assert_close(a * 255.0, 255.0);
    }

    #[test]
    fn rgba_accepts_three_arguments() {
        let [r, g, b, a] = components("rgba(10, 20, 30)");

        assert_close(r * 255.0, 10.0);
        assert_close(g * 255.0, 20.0);
        assert_close(b * 255.0, 30.0);
        assert_close(a * 255.0, 255.0);
    }

    #[test]
    fn functional_colors_ignore_case_and_whitespace() {
        let [r, g, b, a] = components("RGBA( 0 , 0 , 0 , 0 )");

        assert_close(r * 255.0, 0.0);
        assert_close(g * 255.0, 0.0);
        assert_close(b * 255.0, 0.0);
        assert_close(a * 255.0, 0.0);

        let [r, g, b, a] = components("  RGB ( 1 , 2 , 3 )  ");
        assert_close(r * 255.0, 1.0);
        assert_close(g * 255.0, 2.0);
        assert_close(b * 255.0, 3.0);
        assert_close(a * 255.0, 255.0);
    }

    #[test]
    fn functional_colors_clamp_out_of_range_channels() {
        let [r, g, b, a] = components("rgb(300, -20, 10)");

        assert_close(r * 255.0, 255.0);
        assert_close(g * 255.0, 0.0);
        assert_close(b * 255.0, 10.0);
        assert_close(a * 255.0, 255.0);
    }

    #[test]
    fn functional_colors_clamp_out_of_range_alpha() {
        let [_, _, _, a] = components("rgba(0, 0, 0, 1.5)");
        assert_close(a * 255.0, 255.0);

        let [_, _, _, a] = components("rgba(0, 0, 0, -1)");
        assert_close(a * 255.0, 0.0);
    }

    #[test]
    fn functional_colors_accept_percentages() {
        let [r, g, b, a] = components("rgb(100%, 0%, 50%)");

        assert_close(r * 255.0, 255.0);
        assert_close(g * 255.0, 0.0);
        assert_close(b * 255.0, 127.5);
        assert_close(a * 255.0, 255.0);

        let [_, _, _, a] = components("rgba(0, 0, 0, 50%)");
        assert_close(a * 255.0, 127.5);
    }

    #[test]
    fn invalid_functional_colors_are_rejected() {
        for value in [
            "rgb(1,2)",
            "rgba(1,2,3,4,5)",
            "rgb(abc)",
            "foo(1,2,3)",
            "",
            "rgb()",
            "rgb(1, 2, 3",
            // The modern space separated syntax is not supported.
            "rgb(255 255 255 / 0.5)",
        ] {
            assert!(parse_color(value).is_none(), "{value:?} should not parse");
        }
    }

    #[test]
    fn named_and_hex_colors_are_unchanged() {
        let [r, g, b, a] = components("black");
        assert_eq!([r, g, b, a], [0.0, 0.0, 0.0, 1.0]);

        let [r, g, b, a] = components("white");
        assert_eq!([r, g, b, a], [1.0, 1.0, 1.0, 1.0]);

        let [r, g, b, a] = components("red");
        assert_eq!([r, g, b, a], [1.0, 0.0, 0.0, 1.0]);

        let [r, g, b, a] = components("green");
        assert_close(r * 255.0, 0.0);
        assert_close(g * 255.0, 128.0);
        assert_close(b * 255.0, 0.0);
        assert_close(a * 255.0, 255.0);

        let [r, g, b, a] = components("blue");
        assert_eq!([r, g, b, a], [0.0, 0.0, 1.0, 1.0]);

        let [r, g, b, a] = components("transparent");
        assert_eq!([r, g, b, a], [0.0, 0.0, 0.0, 0.0]);

        let [r, g, b, a] = components("#f0a");
        assert_eq!([r, g, b, a], [1.0, 0.0, 170.0 / 255.0, 1.0]);

        let [r, g, b, a] = components("#f0a8");
        assert_eq!([r, g, b, a], [1.0, 0.0, 170.0 / 255.0, 136.0 / 255.0]);

        let [r, g, b, a] = components("#ff8800");
        assert_eq!([r, g, b, a], [1.0, 136.0 / 255.0, 0.0, 1.0]);

        let [r, g, b, a] = components("#ff880080");
        assert_eq!([r, g, b, a], [1.0, 136.0 / 255.0, 0.0, 128.0 / 255.0]);
    }

    #[test]
    fn parse_font_reads_weight_size_and_families() {
        let parsed = parse_font("900 260px \"Noto Sans CJK SC\", sans-serif").unwrap();

        assert_eq!(parsed.size, 260.0);
        assert_eq!(parsed.weight, 900.0);
        assert_eq!(parsed.family, "\"Noto Sans CJK SC\", sans-serif");
        assert_eq!(parsed.families.len(), 2);
        assert_eq!(parsed.families[0], "Noto Sans CJK SC");
        assert_eq!(parsed.families[1], "sans-serif");
    }
}
