//! T3's page theme: the CSS variables a page styles itself with, the base sheet, and the
//! bootstrap every published page carries (`packages/shared/src/htmlRender.ts`).
//!
//! The bootstrap script (`assets/bootstrap.js`) is T3's byte for byte: a T3 client framing a page
//! Kiln published talks to it (size, links, theme, shortcuts) exactly as to T3's own.

use std::sync::LazyLock;

use fancy_regex::Regex;
use serde_json::{Map, Value, json};

/// A page's colour scheme (`ThemeAppearance`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    #[default]
    Dark,
    Light,
}

impl Appearance {
    pub fn as_str(self) -> &'static str {
        match self {
            Appearance::Dark => "dark",
            Appearance::Light => "light",
        }
    }
}

/// The app tokens a page theme is made of (a subset of T3's `ThemeColors`).
struct Palette {
    canvas: &'static str,
    text: &'static str,
    muted: &'static str,
    muted_foreground: &'static str,
    surface: &'static str,
    surface_overlay: &'static str,
    secondary: &'static str,
    secondary_foreground: &'static str,
    border: &'static str,
    input: &'static str,
    focus: &'static str,
    message_action: &'static str,
    message_action_foreground: &'static str,
    accent: &'static str,
    accent_foreground: &'static str,
    accent_surface: &'static str,
    accent_surface_foreground: &'static str,
    error: &'static str,
    error_foreground: &'static str,
    error_surface: &'static str,
    warning: &'static str,
    warning_foreground: &'static str,
    warning_surface: &'static str,
    code_background: &'static str,
    code_foreground: &'static str,
    // FIXED_COLORS
    success_foreground: &'static str,
    info_foreground: &'static str,
    chart: [&'static str; 5],
}

/// `T3_CODE_LIGHT_THEME_COLORS` (`packages/shared/src/themePalettes.ts`).
const LIGHT: Palette = Palette {
    canvas: "#fcfcfc",
    text: "#27272a",
    muted: "#fafafa",
    muted_foreground: "#71717b",
    surface: "#ffffff",
    surface_overlay: "#ffffff",
    secondary: "#fafafa",
    secondary_foreground: "#27272a",
    border: "#e4e4e7",
    input: "#d4d4d8",
    focus: "#1b4ed8",
    message_action: "#1b4ed8",
    message_action_foreground: "#ffffff",
    accent: "#1b4ed8",
    accent_foreground: "#ffffff",
    accent_surface: "#f4f4f5",
    accent_surface_foreground: "#18181b",
    error: "#fb2c36",
    error_foreground: "#c10007",
    error_surface: "#fcebec",
    warning: "#fe9a00",
    warning_foreground: "#bb4d00",
    warning_surface: "#fcf4e8",
    code_background: "#ffffff",
    code_foreground: "#27272a",
    success_foreground: "#047857",
    info_foreground: "#1d4ed8",
    chart: ["#0d9488", "#d97706", "#9333ea", "#e11d48", "#65a30d"],
};

/// `T3_CODE_DARK_THEME_COLORS`.
const DARK: Palette = Palette {
    canvas: "#0a0a0a",
    text: "#f5f5f5",
    muted: "#111111",
    muted_foreground: "#818181",
    surface: "#111111",
    surface_overlay: "#111111",
    secondary: "#111111",
    secondary_foreground: "#f5f5f5",
    border: "#191919",
    input: "#1e1e1e",
    focus: "#346bf1",
    message_action: "#346bf1",
    message_action_foreground: "#ffffff",
    accent: "#346bf1",
    accent_foreground: "#ffffff",
    accent_surface: "#141414",
    accent_surface_foreground: "#f5f5f5",
    error: "#fb414a",
    error_foreground: "#ff6467",
    error_surface: "#301214",
    warning: "#fe9a00",
    warning_foreground: "#ffb900",
    warning_surface: "#312108",
    code_background: "#111111",
    code_foreground: "#f5f5f5",
    success_foreground: "#34d399",
    info_foreground: "#60a5fa",
    chart: ["#2dd4bf", "#fbbf24", "#c084fc", "#fb7185", "#a3e635"],
};

/// The fonts a page theme names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fonts {
    pub sans: &'static str,
    pub mono: &'static str,
}

/// `HTML_RENDER_DEFAULT_FONTS`: the client's system fonts.
pub const DEFAULT_FONTS: Fonts = Fonts {
    sans: r#"-apple-system, BlinkMacSystemFont, "Segoe UI", system-ui, sans-serif"#,
    mono: r#""SF Mono", "SFMono-Regular", Menlo, Consolas, "Liberation Mono", monospace"#,
};

/// `HTML_RENDER_MEASURE_FONTS`: Arial-metric fonts, so measured wrapping is close to clients'.
pub const MEASURE_FONTS: Fonts = Fonts {
    sans: r#""Liberation Sans", Arimo, Arial, Helvetica, sans-serif"#,
    mono: r#""Liberation Mono", Cousine, Menlo, Consolas, monospace"#,
};

/// `htmlRenderTheme`: the variables, in T3's order.
pub fn theme_variables(appearance: Appearance, fonts: Fonts) -> Vec<(String, String)> {
    let c = match appearance {
        Appearance::Dark => &DARK,
        Appearance::Light => &LIGHT,
    };
    let mut variables: Vec<(&str, String)> = vec![
        ("--background", c.canvas.into()),
        ("--foreground", c.text.into()),
        ("--muted", c.muted.into()),
        ("--muted-foreground", c.muted_foreground.into()),
        ("--card", c.surface.into()),
        ("--card-foreground", c.text.into()),
        ("--popover", c.surface_overlay.into()),
        ("--popover-foreground", c.text.into()),
        ("--secondary", c.secondary.into()),
        ("--secondary-foreground", c.secondary_foreground.into()),
        ("--border", c.border.into()),
        ("--input", c.input.into()),
        ("--ring", c.focus.into()),
        ("--primary", c.message_action.into()),
        ("--primary-foreground", c.message_action_foreground.into()),
        ("--accent", c.accent.into()),
        ("--accent-foreground", c.accent_foreground.into()),
        ("--accent-surface", c.accent_surface.into()),
        (
            "--accent-surface-foreground",
            c.accent_surface_foreground.into(),
        ),
        ("--destructive", c.error.into()),
        ("--destructive-foreground", c.error_foreground.into()),
        ("--destructive-surface", c.error_surface.into()),
        ("--warning", c.warning.into()),
        ("--warning-foreground", c.warning_foreground.into()),
        ("--warning-surface", c.warning_surface.into()),
        ("--success", "#10b981".into()),
        ("--success-foreground", c.success_foreground.into()),
        ("--info", "#3b82f6".into()),
        ("--info-foreground", c.info_foreground.into()),
        ("--code-background", c.code_background.into()),
        ("--code-foreground", c.code_foreground.into()),
        ("--chart-1", c.accent.into()),
    ];
    let charts: Vec<String> = (0..c.chart.len())
        .map(|i| format!("--chart-{}", i + 2))
        .collect();
    for (name, color) in charts.iter().zip(c.chart) {
        variables.push((name, color.into()));
    }
    variables.push(("--radius", "0.625rem".into()));
    variables.push(("--font-sans", fonts.sans.into()));
    variables.push(("--font-mono", fonts.mono.into()));
    variables
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect()
}

/// The theme as T3 serializes it: `{appearance, variables}`.
pub fn theme_json(appearance: Appearance, fonts: Fonts) -> Value {
    let variables: Map<String, Value> = theme_variables(appearance, fonts)
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect();
    json!({"appearance": appearance.as_str(), "variables": variables})
}

/// `htmlRenderThemeFragment`: the URL fragment the bootstrap reads its theme from.
pub fn theme_fragment(appearance: Appearance, fonts: Fonts) -> String {
    format!(
        "#t3-theme={}",
        encode_uri_component(&theme_json(appearance, fonts).to_string())
    )
}

/// JavaScript's `encodeURIComponent`.
fn encode_uri_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 3);
    for byte in text.bytes() {
        let unreserved = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            );
        if unreserved {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `BASE_CSS`: the overridable sheet under every page (the 8px gutter, background, text, font).
pub const BASE_CSS: &str = "html{box-sizing:border-box;padding:8px;background:var(--background);color:var(--foreground);font-family:var(--font-sans);font-size:14px;line-height:1.5;-webkit-font-smoothing:antialiased;-webkit-text-size-adjust:100%;scrollbar-width:none}html::-webkit-scrollbar{display:none}body{margin:0}code,kbd,pre,samp{font-family:var(--font-mono)}:where(:focus-visible){outline:2px solid var(--ring)}:focus-visible{outline-width:2px!important;outline-offset:-2px!important}:where(img:not(a[href] img,button img)){cursor:zoom-in}";

/// T3's `BOOTSTRAP_SCRIPT`, verbatim.
pub const BOOTSTRAP_SCRIPT: &str = include_str!("../assets/bootstrap.js");

fn root_rule(appearance: Appearance, fonts: Fonts) -> String {
    let declarations: String = theme_variables(appearance, fonts)
        .into_iter()
        .map(|(name, value)| format!("{name}:{value};"))
        .collect();
    format!(
        ":root{{color-scheme:{};{declarations}}}",
        appearance.as_str()
    )
}

/// The `<style id="t3-theme">` sheet: dark, light under `prefers-color-scheme`, then the base.
pub fn default_css() -> String {
    format!(
        "{}@media (prefers-color-scheme: light){{{}}}{BASE_CSS}",
        root_rule(Appearance::Dark, DEFAULT_FONTS),
        root_rule(Appearance::Light, DEFAULT_FONTS)
    )
}

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid pattern")
}

static META_TAG: LazyLock<Regex> =
    LazyLock::new(|| regex(r#"(?i)<meta(?=[\s/])((?:[^"'<>]|"[^"]*"|'[^']*')*)>"#));
static META_ATTRIBUTE: LazyLock<Regex> =
    LazyLock::new(|| regex(r#"([^\s"'/<=>]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+)))?"#));
static META_CHARSET: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)<meta\s[^<>]*charset"));
static INERT: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)<!--[\s\S]*?(?:-->|$)|<(script|style|textarea|title|xmp|iframe|noembed|noframes|noscript)\b[\s\S]*?(?:</\1\s*>|$)|<plaintext\b[\s\S]*$",
    )
});
static TEMPLATE: LazyLock<Regex> =
    LazyLock::new(|| regex(r#"(?i)<(/?)template(?:\s(?:[^"'<>]|"[^"]*"|'[^']*')*)?/?>"#));
static HEAD_OPEN: LazyLock<Regex> =
    LazyLock::new(|| regex(r#"(?i)<head(?:\s(?:[^"'<>]|"[^"]*"|'[^']*')*)?>"#));
static HTML_OPEN: LazyLock<Regex> =
    LazyLock::new(|| regex(r#"(?i)<html(?:\s(?:[^"'<>]|"[^"]*"|'[^']*')*)?>"#));
static DOCTYPE: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)^\s*<!doctype[^>]*>"));

fn has_viewport_meta(markup: &str) -> bool {
    for tag in META_TAG.captures_iter(markup).flatten() {
        let attributes = tag.get(1).map_or("", |m| m.as_str());
        for attribute in META_ATTRIBUTE.captures_iter(attributes).flatten() {
            let name = attribute.get(1).map_or("", |m| m.as_str());
            if name.eq_ignore_ascii_case("name") {
                let value = attribute
                    .get(2)
                    .or_else(|| attribute.get(3))
                    .or_else(|| attribute.get(4))
                    .map(|m| m.as_str());
                if value.is_some_and(|v| v.eq_ignore_ascii_case("viewport")) {
                    return true;
                }
                break;
            }
        }
    }
    false
}

fn char_prefix(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn bootstrap_markup(scan: &str) -> String {
    let charset = if META_CHARSET
        .is_match(char_prefix(scan, 4096))
        .unwrap_or(false)
    {
        ""
    } else {
        r#"<meta charset="utf-8">"#
    };
    let viewport = if has_viewport_meta(scan) {
        ""
    } else {
        r#"<meta name="viewport" content="width=device-width, initial-scale=1">"#
    };
    format!(
        r#"{charset}{viewport}<style id="t3-theme">{}</style><script>{BOOTSTRAP_SCRIPT}</script>"#,
        default_css()
    )
}

/// The page with inert text (comments, raw-text elements, templates) blanked to spaces, so a tag
/// inside it never takes the bootstrap. Byte offsets are kept.
fn blank_non_markup(html: &str) -> String {
    let mut scan = String::with_capacity(html.len());
    let mut at = 0;
    for found in INERT.find_iter(html).flatten() {
        scan.push_str(&html[at..found.start()]);
        scan.push_str(&" ".repeat(found.end() - found.start()));
        at = found.end();
    }
    scan.push_str(&html[at..]);
    let mut out = String::with_capacity(scan.len());
    let (mut depth, mut start, mut at) = (0usize, 0usize, 0usize);
    for tag in TEMPLATE.captures_iter(&scan).flatten() {
        let whole = tag.get(0).expect("a match");
        let closing = tag.get(1).is_some_and(|m| !m.as_str().is_empty());
        if !closing {
            if depth == 0 {
                start = whole.start();
            }
            depth += 1;
        } else if depth > 0 {
            depth -= 1;
            if depth == 0 {
                out.push_str(&scan[at..start]);
                out.push_str(&" ".repeat(whole.end() - start));
                at = whole.end();
            }
        }
    }
    if depth > 0 {
        out.push_str(&scan[at..start]);
        out.push_str(&" ".repeat(scan.len() - start));
        at = scan.len();
    }
    out.push_str(&scan[at..]);
    out
}

/// `injectHtmlRenderBootstrap`: the theme sheet and bootstrap at the top of the page's head
/// (made if missing), and a charset and viewport where the page has none.
pub fn inject_bootstrap(html: &str) -> String {
    let scan = blank_non_markup(html);
    let markup = bootstrap_markup(&scan);
    if let Ok(Some(head)) = HEAD_OPEN.find(&scan) {
        return format!("{}{markup}{}", &html[..head.end()], &html[head.end()..]);
    }
    if let Ok(Some(open)) = HTML_OPEN.find(&scan) {
        return format!(
            "{}<head>{markup}</head>{}",
            &html[..open.end()],
            &html[open.end()..]
        );
    }
    if let Ok(Some(doctype)) = DOCTYPE.find(html) {
        return format!(
            "{}<head>{markup}</head>{}",
            &html[..doctype.end()],
            &html[doctype.end()..]
        );
    }
    format!("<!doctype html><head>{markup}</head>{html}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/t3_html_render.json")).unwrap()
    }

    #[test]
    fn the_theme_sheet_and_script_are_t3s() {
        let t3 = fixture();
        assert_eq!(default_css(), t3["style"]);
        assert_eq!(BOOTSTRAP_SCRIPT, t3["script"]);
    }

    #[test]
    fn themes_and_fragments_match_t3() {
        let t3 = fixture();
        assert_eq!(
            theme_json(Appearance::Dark, DEFAULT_FONTS),
            t3["themes"]["dark"]
        );
        assert_eq!(
            theme_json(Appearance::Light, DEFAULT_FONTS),
            t3["themes"]["light"]
        );
        assert_eq!(
            theme_json(Appearance::Dark, MEASURE_FONTS),
            t3["themes"]["measureDark"]
        );
        assert_eq!(
            theme_fragment(Appearance::Dark, MEASURE_FONTS),
            t3["fragments"]["measureDark"]
        );
        assert_eq!(
            theme_fragment(Appearance::Light, MEASURE_FONTS),
            t3["fragments"]["measureLight"]
        );
    }

    #[test]
    fn the_bootstrap_lands_where_t3_puts_it() {
        for case in fixture()["injected"].as_array().unwrap() {
            assert_eq!(
                inject_bootstrap(case["html"].as_str().unwrap()),
                case["out"].as_str().unwrap(),
                "{}",
                case["html"]
            );
        }
    }
}
