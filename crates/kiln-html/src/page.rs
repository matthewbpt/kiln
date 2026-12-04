//! Checking and preparing a page before it is drawn or published (`HtmlRender.ts`): the
//! viewport-height check, local images inlined as `data:` URLs, and reading a page file.
//!
//! The patterns are T3's, ported as written (lookaround and backreferences need
//! `fancy-regex`). `\w` and `\d` are spelled as ASCII classes, as JavaScript reads them.

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::LazyLock;

use base64::Engine as _;
use fancy_regex::{Regex, RegexBuilder};

use crate::error::{HtmlError, MAX_IMAGE_BYTES, MAX_PAGE_BYTES};

fn regex(pattern: &str) -> Regex {
    RegexBuilder::new(pattern)
        .backtrack_limit(50_000_000)
        .build()
        .expect("a valid pattern")
}

const VIEWPORT: &str = r"(?<![A-Za-z0-9_.+/\\-])[+-]?(?:[0-9]+(?:\.[0-9]+)?|\.[0-9]+)(?:e[+-]?[0-9]+)?[sld]?v(?:h|b|max)(?![A-Za-z0-9_-])";

static HTML_CSS_SOURCE: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r#"(?i)<!--[\s\S]*?(?:-->|$)|<script(?=[\s/>])((?:=\s*(?:"[^"]*(?:"|$)|'[^']*(?:'|$)|[^\s>]*)|[^>])*)(?:>|$)([\s\S]*?)(?:</script\s*>|$)|<style(?=[\s/>])[^>]*(?:>|$)([\s\S]*?)(?:</style\s*>|$)|<[a-z]((?:=\s*(?:"[^"]*(?:"|$)|'[^']*(?:'|$)|[^\s>]*)|[^>])*)"#,
    )
});
static TAG_STYLE: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r#"(?i)\sstyle\s*=\s*(?:"([^"]*)(?:"|$)|'([^']*)(?:'|$)|([^\s>]+))|=\s*(?:"[^"]*(?:"|$)|'[^']*(?:'|$)|[^\s>]*)"#,
    )
});
static SCRIPT_STYLE: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r#"(?i)<!--[\s\S]*?(?:-->|$)|<style(?=[\s/>])[^>]*(?:>|$)([\s\S]*?)(?:</style\s*>|$)|\sstyle\s*=\s*(?:"([^"]*)(?:"|$)|'([^']*)(?:'|$)|([^\s>]+))"#,
    )
});
static VIEWPORT_HEIGHT_UNIT: LazyLock<Regex> = LazyLock::new(|| regex(&format!("(?i){VIEWPORT}")));
static CSS_VIEWPORT_HEIGHT_UNIT: LazyLock<Regex> = LazyLock::new(|| {
    regex(&format!(
        r#"(?i)\\[\s\S]|url\((?!\s*["'])[^)]*\)?|/\*[\s\S]*?(?:\*/|$)|"(?:\\(?:\r\n|[\s\S])|[^"\\\r\n\x0C])*"?|'(?:\\(?:\r\n|[\s\S])|[^'\\\r\n\x0C])*'?|({VIEWPORT})"#
    ))
});

fn first_unit(css: &str) -> Option<String> {
    VIEWPORT_HEIGHT_UNIT
        .find(css)
        .ok()
        .flatten()
        .map(|m| m.as_str().to_owned())
}

/// In a stylesheet, comments and strings are skipped, so `content:"100vh"` passes.
fn find_in_css(css: &str) -> Option<String> {
    CSS_VIEWPORT_HEIGHT_UNIT
        .captures_iter(css)
        .flatten()
        .find_map(|c| c.get(1).map(|m| m.as_str().to_owned()))
}

fn find_viewport_height(source: &str, pattern: &Regex) -> Option<String> {
    for captures in pattern.captures_iter(source).flatten() {
        for group in captures.iter().skip(1).flatten() {
            if let Some(found) = first_unit(group.as_str()) {
                return Some(found);
            }
        }
    }
    None
}

/// Refuses a page that sizes anything by the viewport height (`vh`, `dvh`, `vb`, `vmax`, …):
/// the client fits the frame to the page, so such a page grows without end. Stylesheets, style
/// attributes and scripts are checked; comments are not.
pub fn reject_viewport_height(html: &str) -> Result<(), HtmlError> {
    for captures in HTML_CSS_SOURCE.captures_iter(html).flatten() {
        let found = if let Some(script) = captures.get(2) {
            let tag = captures.get(1).map_or("", |m| m.as_str());
            find_viewport_height(tag, &TAG_STYLE)
                .or_else(|| find_viewport_height(script.as_str(), &SCRIPT_STYLE))
        } else if let Some(tag) = captures.get(4) {
            find_viewport_height(tag.as_str(), &TAG_STYLE)
        } else {
            find_in_css(captures.get(3).map_or("", |m| m.as_str()))
        };
        if let Some(found) = found {
            return Err(HtmlError::ViewportHeight { found });
        }
    }
    Ok(())
}

const IMAGE_MIME_TYPES: [(&str, &str); 9] = [
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
    ("avif", "image/avif"),
    ("svg", "image/svg+xml"),
    ("bmp", "image/bmp"),
    ("ico", "image/x-icon"),
];
const IMAGE_EXTENSIONS: &str = "png|jpg|jpeg|gif|webp|avif|svg|bmp|ico";
const ABSOLUTE_PATH: &str = r"(?:/(?!/)|[a-z]:[\\/])";
const TAG_END: &str = r#"(?:[^"'<>]|"[^"]*(?:"|$)|'[^']*(?:'|$))*(?:>|$)"#;

static LOCAL_IMAGE: LazyLock<Regex> = LazyLock::new(|| {
    regex(&format!(
        r#"(?i)(["'`])({ABSOLUTE_PATH}(?:(?!\1)[^\r\n]){{0,2048}}?\.(?:{IMAGE_EXTENSIONS}))(?:(?<=\.svg)#(?:(?!\1)[^\r\n]){{0,2048}})?\1|url\(\s*({ABSOLUTE_PATH}[^\s"'`()]{{0,2048}}?\.(?:{IMAGE_EXTENSIONS}))(?:(?<=\.svg)#[^\s"'`()]{{0,2048}})?\s*\)"#
    ))
});
static HTML_COMMENT_CONTEXT: LazyLock<Regex> = LazyLock::new(|| {
    regex(&format!(
        r#"(?i)<!--(?:-?>|[\s\S]*?(?:--!?>|$))|<(script|style|textarea|title|xmp|iframe|noembed|noframes|noscript)(?=[\s/>]){TAG_END}[\s\S]*?(?:</\1(?=[\s/>]){TAG_END}|$)|<plaintext(?=[\s/>])[\s\S]*$|<[a-z!/]{TAG_END}"#
    ))
});
static HTML_DOCUMENT_START: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)^\s*<(?:!doctype\s+html|html)[\s>]"));

struct ImageReference {
    start: usize,
    end: usize,
    path: String,
}

/// Absolute image paths in the page, outside comments (raw text and attributes count).
fn find_local_images(html: &str) -> Vec<ImageReference> {
    let mut scan = String::with_capacity(html.len());
    let mut at = 0;
    for found in HTML_COMMENT_CONTEXT.find_iter(html).flatten() {
        scan.push_str(&html[at..found.start()]);
        let source = found.as_str();
        if source.starts_with("<!--") {
            // Blank only the comment, line breaks kept, without moving any offset.
            scan.extend(source.bytes().map(|b| {
                if b == b'\r' || b == b'\n' {
                    b as char
                } else {
                    ' '
                }
            }));
        } else {
            scan.push_str(source);
        }
        at = found.end();
    }
    scan.push_str(&html[at..]);
    LOCAL_IMAGE
        .captures_iter(&scan)
        .flatten()
        .filter_map(|c| {
            let span = c.get(2).or_else(|| c.get(3))?;
            Some(ImageReference {
                start: span.start(),
                end: span.end(),
                path: html[span.start()..span.end()].to_owned(),
            })
        })
        .collect()
}

/// `safeDecodeURIComponent`: percent-escapes decoded as UTF-8, or the text unchanged.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = text
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok());
            match hex {
                Some(byte) => {
                    out.push(byte);
                    i += 3;
                    continue;
                }
                None => return text.to_owned(),
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}

/// The literal path first, so raw file names keep working, then the percent-decoded one.
fn path_candidates(reference: &str) -> Vec<String> {
    let decoded = percent_decode(reference);
    if decoded != reference && !decoded.contains('\0') && !decoded.starts_with("//") {
        vec![reference.to_owned(), decoded]
    } else {
        vec![reference.to_owned()]
    }
}

fn mime_type(path: &str) -> &'static str {
    let extension = path
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    IMAGE_MIME_TYPES
        .iter()
        .find(|(e, _)| *e == extension)
        .map_or("application/octet-stream", |(_, m)| m)
}

fn data_uri_prefix(path: &str) -> String {
    format!("data:{};base64,", mime_type(path))
}

/// Judges the bytes, not the name, so a renamed key or `.env` is never inlined.
fn is_image_bytes(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(12)];
    let starts = |magic: &[u8]| head.starts_with(magic);
    if starts(b"\x89PNG")
        || starts(b"\xff\xd8\xff")
        || starts(b"GIF8")
        || starts(b"\0\0\x01\0")
        || (starts(b"BM") && head.get(6..10) == Some(b"\0\0\0\0"))
        || (starts(b"RIFF") && head.get(8..12) == Some(b"WEBP"))
        || matches!(
            head.get(4..12),
            Some(b"ftypavif" | b"ftypavis" | b"ftypmif1")
        )
    {
        return true;
    }
    has_svg_root(&String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]))
}

fn after(text: &str, token: &str, from: usize) -> Option<usize> {
    text.get(from..)?
        .find(token)
        .map(|at| from + at + token.len())
}

fn has_svg_root(text: &str) -> bool {
    let mut at = Some(0);
    while let Some(mut i) = at {
        while text[i..].starts_with(char::is_whitespace) {
            i += text[i..].chars().next().map_or(1, char::len_utf8);
        }
        let rest = &text[i..];
        if rest.starts_with("<?") {
            at = after(text, "?>", i + 2);
        } else if rest.starts_with("<!--") {
            at = after(text, "-->", i + 4);
        } else if rest.len() >= 9 && rest.as_bytes()[..9].eq_ignore_ascii_case(b"<!doctype") {
            at = after_doctype(text, i + 9);
        } else {
            return rest.starts_with("<svg")
                && matches!(
                    rest.as_bytes().get(4),
                    Some(b' ' | b'\t' | b'\r' | b'\n' | b'/' | b'>')
                );
        }
    }
    false
}

fn after_doctype(text: &str, from: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut in_subset = false;
    let mut at = from;
    while at < bytes.len() {
        let c = bytes[at];
        if c == b'"' || c == b'\'' {
            at = after(text, if c == b'"' { "\"" } else { "'" }, at + 1)?;
        } else if in_subset && text[at..].starts_with("<!--") {
            at = after(text, "-->", at + 4)?;
        } else if in_subset && text[at..].starts_with("<?") {
            at = after(text, "?>", at + 2)?;
        } else if c == b'>' && !in_subset {
            return Some(at + 1);
        } else {
            if c == b'[' {
                in_subset = true;
            } else if c == b']' {
                in_subset = false;
            }
            at += 1;
        }
    }
    None
}

/// A page with its local images inlined, and the ones that could not be read.
#[derive(Debug, PartialEq)]
pub struct Inlined {
    pub html: String,
    pub missing: Vec<String>,
}

fn read_bounded(path: &str, limit: u64) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// `inlineLocalImages`: each absolute image path in the page becomes a `data:` URL.
pub fn inline_local_images(html: &str) -> Result<Inlined, HtmlError> {
    let references = find_local_images(html);
    let mut unique: Vec<&str> = Vec::new();
    for reference in &references {
        if !unique.contains(&reference.path.as_str()) {
            unique.push(&reference.path);
        }
    }
    // (path, file to read, size)
    let files: Vec<(&str, Option<String>, Option<u64>)> = unique
        .iter()
        .map(|path| {
            for candidate in path_candidates(path) {
                if let Ok(info) = std::fs::metadata(&candidate)
                    && info.is_file()
                {
                    return (*path, Some(candidate), Some(info.len()));
                }
            }
            (*path, None, None)
        })
        .collect();
    if let Some((path, _, Some(size))) = files
        .iter()
        .find(|f| f.2.is_some_and(|s| s > MAX_IMAGE_BYTES))
    {
        return Err(HtmlError::ImageTooLarge {
            path: (*path).to_owned(),
            size: *size,
        });
    }
    let sizes: HashMap<&str, u64> = files.iter().filter_map(|f| Some((f.0, f.2?))).collect();
    let estimate = references.iter().fold(html.len() as u64, |total, r| {
        match sizes.get(r.path.as_str()) {
            Some(size) => (total + data_uri_prefix(&r.path).len() as u64 + size.div_ceil(3) * 4)
                .saturating_sub(r.path.len() as u64),
            None => total,
        }
    });
    if estimate > MAX_PAGE_BYTES {
        return Err(HtmlError::PageTooLarge { size: estimate });
    }
    // Files can grow after the stat: each read is bounded, and the total checked as it goes.
    let mut read_total = 0u64;
    let mut data_uris: HashMap<&str, String> = HashMap::new();
    for (path, file, _) in &files {
        let Some(file) = file else { continue };
        let Some(bytes) = read_bounded(file, MAX_IMAGE_BYTES + 1) else {
            continue;
        };
        if !is_image_bytes(&bytes) {
            continue;
        }
        if bytes.len() as u64 > MAX_IMAGE_BYTES {
            return Err(HtmlError::ImageTooLarge {
                path: (*path).to_owned(),
                size: bytes.len() as u64,
            });
        }
        read_total += (bytes.len() as u64).div_ceil(3) * 4;
        if read_total > MAX_PAGE_BYTES {
            return Err(HtmlError::PageTooLarge { size: read_total });
        }
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        data_uris.insert(path, data_uri_prefix(path) + &encoded);
    }
    let mut out = String::with_capacity(html.len());
    let mut cursor = 0;
    for reference in &references {
        let Some(uri) = data_uris.get(reference.path.as_str()) else {
            continue;
        };
        out.push_str(&html[cursor..reference.start]);
        out.push_str(uri);
        cursor = reference.end;
    }
    out.push_str(&html[cursor..]);
    if out.len() as u64 > MAX_PAGE_BYTES {
        return Err(HtmlError::PageTooLarge {
            size: out.len() as u64,
        });
    }
    let missing = files
        .iter()
        .filter(|f| !data_uris.contains_key(f.0))
        .map(|f| f.0.to_owned())
        .collect();
    Ok(Inlined { html: out, missing })
}

/// `readPageFile`: an absolute path to a regular `.html` file with one link that starts like a
/// page. The resolved file is checked, so a link named `.html` cannot reach another file.
pub fn read_page_file(path: &str) -> Result<String, HtmlError> {
    let unreadable = || HtmlError::File {
        path: path.to_owned(),
    };
    if !Path::new(path).is_absolute() || path.starts_with("//") {
        return Err(unreadable());
    }
    let real = std::fs::canonicalize(path).map_err(|_| unreadable())?;
    let is_html = real
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("html") || e.eq_ignore_ascii_case("htm"));
    if !is_html {
        return Err(unreadable());
    }
    let file = open_no_follow(&real).map_err(|_| unreadable())?;
    let info = file.metadata().map_err(|_| unreadable())?;
    // A second hard link could give any file an `.html` name.
    if !info.is_file() || hard_links(&info) != 1 {
        return Err(unreadable());
    }
    if info.len() > MAX_PAGE_BYTES {
        return Err(HtmlError::FileTooLarge {
            path: path.to_owned(),
            size: info.len(),
        });
    }
    let mut bytes = Vec::with_capacity(info.len() as usize);
    file.take(info.len())
        .read_to_end(&mut bytes)
        .map_err(|_| unreadable())?;
    let html = String::from_utf8_lossy(&bytes).into_owned();
    if HTML_DOCUMENT_START.is_match(&html).unwrap_or(false) {
        Ok(html)
    } else {
        Err(unreadable())
    }
}

#[cfg(unix)]
fn open_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

#[cfg(not(unix))]
fn open_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

#[cfg(unix)]
fn hard_links(info: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    info.nlink()
}

#[cfg(not(unix))]
fn hard_links(_: &std::fs::Metadata) -> u64 {
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T3's own cases (`HtmlRender.test.ts`, "rejects viewport height units").
    #[test]
    fn viewport_heights_are_refused_where_t3_refuses_them() {
        let refused = [
            "<style>main{min-height:100vh}</style>",
            "<style media=screen>main{height: calc(100dvh - 2rem)}",
            "<div style='top:.5svh'></div>",
            "<div style=height:100vh></div>",
            "<div style='margin-top:-50vh'></div>",
            "<style-guide style='height:100vh'><p>hi</p></style-guide>",
            "<script>box.innerHTML = \"<div style='height:100vh'></div>\";</script>",
            r#"<script type="text/plain" style="display:block;height:100vh">example</script>"#,
            r#"<div title=it's style="height:100vh">hi</div>"#,
            r#"<div data-x=foo="bar style="height:100vh">hi</div>"#,
            "<main style='min-height:+100vh'></main>",
            "<main style='min-height:1e2vh'></main>",
            "<style>main{min-height:1e+2vh}</style>",
            r#"<style>p::after{content:"\\"}main{height:100vh}</style>"#,
            "<style>/* don't */main{height:100vh}/* it's */</style>",
            "<style>main{background:url(https://example.com/*);height:100vh}</style>",
            r"<style>.x\'y{height:100vh;--label:'ok'}</style>",
            r#"<main style="--a:&quot;'&quot;;height:100vh;--b:&quot;'&quot;">x</main>"#,
            r#"<script>document.write("<style>" + 'main{height:100vh}' + "</style>");</script>"#,
        ];
        for page in refused {
            assert!(
                matches!(
                    reject_viewport_height(page),
                    Err(HtmlError::ViewportHeight { .. })
                ),
                "{page}"
            );
        }
        let allowed = [
            r#"<style>main{width:100vw;height:320px}</style><img src="data:image/png;base64,AB1vh+2vh/3vhC">"#,
            r#"<style>.h-100vmax,.min-h-100vb,.h\+100vh{height:200px}</style><main class="h-100vmax">hi</main>"#,
            "<p>Avoid 100vh here.</p><!-- <div style=\"height:100vh\"></div> --><script>const unit = '100vh';</script>",
            "<!doctype html><html><body><style-guide><p>Avoid 100vh here.</p></style-guide></body></html>",
            "<style-guide title=\"Example style='height:100vh'\">ok</style-guide>",
            "<script>const markup = '<!-- <div style=\"height:100vh\"></div> -->';</script>",
            r#"<style>p::after{content:"\"100vh\""}</style><p>Unit: </p>"#,
        ];
        for page in allowed {
            assert_eq!(reject_viewport_height(page), Ok(()), "{page}");
        }
        let long = format!("<style>{}vx</style>", "1".repeat(200_000));
        assert_eq!(reject_viewport_height(&long), Ok(()));
        assert_eq!(
            reject_viewport_height("<div style='height:100vh'>")
                .unwrap_err()
                .to_string(),
            "The page uses a viewport height unit (100vh). The frame grows to fit the page, so a size that follows the viewport makes it grow again and again. Let content set the height, or use fixed pixel heights."
        );
    }

    const PNG: &[u8] = &[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];

    /// T3's "inlines local images by absolute path and leaves URLs and relative paths alone".
    #[test]
    fn local_images_are_inlined_and_urls_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
        let (png, svg, encoded, literal) = (
            path("shot.png"),
            path("logo.svg"),
            path("sh%6Ft.png"),
            path("100%25.png"),
        );
        std::fs::write(&png, PNG).unwrap();
        std::fs::write(&literal, PNG).unwrap();
        std::fs::write(&svg, "<svg/>").unwrap();
        let commented = "<!-- 📸\r\n<img src=\"/t3-missing/shot.png\"> -->";
        let kept = [
            "https://example.com/a.png",
            "//cdn.example.com/b.png",
            "./c.png",
            "data:image/png;base64,AAAA",
        ];
        let page = [
            "<!doctype html><html><head><title>Shots</title></head><body>".to_owned(),
            format!(
                r#"{commented}<img src="{png}"><img src="{encoded}"><img src="{svg}#svgView(viewBox(0,0,64,64))"><div style="background:url({svg})"></div><div style="background:url({svg}#mark)"></div>"#
            ),
            format!(r#"<!--><img src="{png}"><!-- note --!><img src="{png}">"#),
            format!("<script>const marker = '<!--'; const shots = ['{png}', `{svg}`, '{literal}'];</script>"),
            kept.iter().map(|src| format!(r#"<img src="{src}">"#)).collect(),
            "</body></html>".to_owned(),
        ]
        .concat();
        let inlined = inline_local_images(&page).unwrap();
        let png_uri = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(PNG)
        );
        let svg_uri = format!(
            "data:image/svg+xml;base64,{}",
            base64::engine::general_purpose::STANDARD.encode("<svg/>")
        );
        let html = &inlined.html;
        assert!(
            html.contains(&format!(
                r#"{commented}<img src="{png_uri}"><img src="{png_uri}">"#
            )),
            "{html}"
        );
        assert!(html.contains(&format!(
            r#"<img src="{svg_uri}#svgView(viewBox(0,0,64,64))">"#
        )));
        assert!(html.contains(&format!(
            r#"<!--><img src="{png_uri}"><!-- note --!><img src="{png_uri}">"#
        )));
        assert!(html.contains(&format!("url({svg_uri})")));
        assert!(html.contains(&format!("url({svg_uri}#mark)")));
        assert!(html.contains(&format!("['{png_uri}', `{svg_uri}`, '{png_uri}']")));
        assert!(!html.contains(&*dir.path().to_string_lossy()));
        for src in kept {
            assert!(html.contains(&format!(r#"<img src="{src}">"#)));
        }
        assert!(inlined.missing.is_empty(), "{:?}", inlined.missing);
    }

    #[test]
    fn unreadable_and_non_image_files_are_reported_missing() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("key.png");
        std::fs::write(&secret, "-----BEGIN PRIVATE KEY-----").unwrap();
        let secret = secret.to_string_lossy().into_owned();
        let page = format!(r#"<img src="/nope/a.png"><img src="{secret}"><img src="/nope/a.png">"#);
        let inlined = inline_local_images(&page).unwrap();
        assert_eq!(inlined.html, page);
        assert_eq!(inlined.missing, vec!["/nope/a.png".to_owned(), secret]);
    }

    #[test]
    fn an_image_over_ten_mib_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.png");
        let file = std::fs::File::create(&big).unwrap();
        file.set_len(MAX_IMAGE_BYTES + 1).unwrap();
        let page = format!(r#"<img src="{}">"#, big.display());
        assert!(matches!(
            inline_local_images(&page),
            Err(HtmlError::ImageTooLarge { size, .. }) if size == MAX_IMAGE_BYTES + 1
        ));
    }

    #[test]
    fn an_svg_behind_a_prolog_and_doctype_subset_is_an_image() {
        let source = "<?xml version=\"1.0\"?><!-- c --><!DOCTYPE svg [<!ENTITY a \"]>\">]><svg xmlns=\"http://www.w3.org/2000/svg\"/>";
        assert!(is_image_bytes(source.as_bytes()));
        assert!(!is_image_bytes(b"<svgfoo/>"));
        assert!(!is_image_bytes(b"<html><svg/></html>"));
    }

    #[test]
    fn a_page_file_must_be_an_html_document() {
        let dir = tempfile::tempdir().unwrap();
        let page = dir.path().join("chart.html");
        std::fs::write(&page, "<!doctype html><p>hi</p>").unwrap();
        let page = page.to_string_lossy().into_owned();
        assert_eq!(read_page_file(&page).unwrap(), "<!doctype html><p>hi</p>");
        let not_a_page = dir.path().join("notes.html");
        std::fs::write(&not_a_page, "SECRET=1").unwrap();
        let env = dir.path().join(".env");
        std::fs::write(&env, "<html>").unwrap();
        #[cfg(unix)]
        {
            let link = dir.path().join("link.html");
            std::os::unix::fs::symlink(&env, &link).unwrap();
            let hard = dir.path().join("hard.html");
            std::fs::hard_link(&page, &hard).unwrap();
            for path in [link, hard] {
                let path = path.to_string_lossy().into_owned();
                assert_eq!(
                    read_page_file(&path),
                    Err(HtmlError::File { path: path.clone() })
                );
            }
        }
        for path in [
            not_a_page.to_string_lossy().into_owned(),
            env.to_string_lossy().into_owned(),
            "chart.html".to_owned(),
        ] {
            assert_eq!(
                read_page_file(&path),
                Err(HtmlError::File { path: path.clone() })
            );
        }
    }
}
