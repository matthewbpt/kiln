//! Images a message names by path (`![alt](/abs/shot.png)`), which the transcript draws inline.
//! The server serves them as `media-file` assets (T3's rule: any image file by absolute path, or
//! a path relative to the thread's folder), so every environment, local or remote, goes the same
//! way. Web images (`https:`) are left to the markdown view.

/// The local image sources of `markdown`, as written, in order and without repeats. Code (fenced
/// or inline) names nothing.
pub fn local_image_sources(markdown: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    for line in markdown.lines() {
        let trimmed = line.trim_start();
        let run = |c: char| trimmed.chars().take_while(|&x| x == c).count();
        if let Some((c, n)) = fence {
            if run(c) >= n && trimmed.trim_start_matches(c).trim().is_empty() {
                fence = None;
            }
            continue;
        }
        let (ticks, tildes) = (run('`'), run('~'));
        if ticks >= 3 || tildes >= 3 {
            fence = Some(if ticks >= 3 {
                ('`', ticks)
            } else {
                ('~', tildes)
            });
            continue;
        }
        for source in line_images(line) {
            if is_local(&source) && !found.contains(&source) {
                found.push(source);
            }
        }
    }
    found
}

/// The path a `media-file` asset names for `source`: a `file://` URL's path, else as written.
pub fn media_path(source: &str) -> String {
    match source.strip_prefix("file://") {
        Some(rest) => percent_decode(rest),
        None => source.to_owned(),
    }
}

fn line_images(line: &str) -> Vec<String> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'`' => {
                // Skip an inline code span.
                let n = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                let ticks = &line[i..i + n];
                i = line[i + n..]
                    .find(ticks)
                    .map_or(bytes.len(), |at| i + n + at + n);
            }
            b'!' if bytes.get(i + 1) == Some(&b'[') => match image_at(line, i + 1) {
                Some((source, end)) => {
                    out.push(source);
                    i = end;
                }
                None => i += 2,
            },
            _ => i += 1,
        }
    }
    out
}

/// `[alt](dest "title")` starting at `open` (the `[`): the destination and where it ends.
fn image_at(line: &str, open: usize) -> Option<(String, usize)> {
    let close = open + line[open..].find("](")?;
    let rest = &line[close + 2..];
    if let Some(angled) = rest.strip_prefix('<') {
        let end = angled.find('>')?;
        let after = &angled[end + 1..];
        let paren = after.find(')')?;
        return Some((
            angled[..end].to_owned(),
            close + 2 + 1 + end + 1 + paren + 1,
        ));
    }
    let end = rest.find(')')?;
    let inner = rest[..end].trim();
    // A title follows the destination after whitespace.
    let dest = inner.split_whitespace().next()?;
    Some((dest.to_owned(), close + 2 + end + 1))
}

fn is_local(source: &str) -> bool {
    if source.is_empty() || source.starts_with('#') || source.starts_with("//") {
        return false;
    }
    if source.starts_with("file://") || source.starts_with('/') || source.starts_with("~/") {
        return true;
    }
    // Any other scheme (`https:`, `data:`) is not a file; a path has none.
    !source.split_once(':').is_some_and(|(scheme, _)| {
        scheme.len() > 1
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    })
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(byte) = text
                .get(i + 1..i + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_images_are_found_by_path_and_web_images_are_not() {
        let markdown = "Here: ![shot](/tmp/scratch/shot.png) and ![](~/Desktop/a.jpg \"A\")\n\
            ![web](https://example.com/x.png) ![rel](docs/img/diagram.svg)\n\
            ![angled](</tmp/with space.png>) ![again](/tmp/scratch/shot.png)\n\
            ![file](file:///tmp/a%20b.png) ![data](data:image/png;base64,AAAA)";
        assert_eq!(
            local_image_sources(markdown),
            [
                "/tmp/scratch/shot.png",
                "~/Desktop/a.jpg",
                "docs/img/diagram.svg",
                "/tmp/with space.png",
                "file:///tmp/a%20b.png",
            ]
        );
    }

    #[test]
    fn code_names_no_images() {
        let markdown =
            "`![no](/a.png)` text\n```md\n![no](/b.png)\n```\n![yes](/c.png)\n\\![no](/d.png)";
        assert_eq!(local_image_sources(markdown), ["/c.png"]);
    }

    #[test]
    fn plain_links_are_not_images() {
        assert!(local_image_sources("[a](/a.png) see [b](b.png)").is_empty());
    }

    #[test]
    fn a_file_url_names_its_decoded_path() {
        assert_eq!(media_path("file:///tmp/a%20b.png"), "/tmp/a b.png");
        assert_eq!(media_path("/tmp/x.png"), "/tmp/x.png");
        assert_eq!(media_path("docs/x.png"), "docs/x.png");
    }
}
