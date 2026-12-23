//! What a message says, split to fit Telegram's limit and rendered as its HTML with a plain
//! form to fall back to.

use super::client::Text;

/// Telegram's limit, counted as it counts entities: in UTF-16 units.
pub(super) const LIMIT: usize = 4096;
/// The longest code language kept: a fence's info string is not the place for a paragraph.
const LANGUAGE_LIMIT: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Block {
    Text(String),
    Code { language: String, text: String },
}

impl Block {
    pub(super) fn code(text: impl Into<String>) -> Self {
        Self::Code {
            language: String::new(),
            text: text.into(),
        }
    }

    /// A fence longer than any run of backticks inside, so the code cannot close it.
    fn fence(text: &str) -> String {
        let longest = text
            .split(|c| c != '`')
            .map(str::len)
            .max()
            .unwrap_or_default();
        "`".repeat(longest.max(2) + 1)
    }

    fn plain(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Code { language, text } => {
                let fence = Self::fence(text);
                format!("{fence}{language}\n{text}\n{fence}")
            }
        }
    }

    fn html(&self) -> String {
        match self {
            Self::Text(text) => escape(text),
            Self::Code { language, text } if language.is_empty() => {
                format!("<pre>{}</pre>", escape(text))
            }
            Self::Code { language, text } => format!(
                "<pre><code class=\"language-{}\">{}</code></pre>",
                escape(language).replace('"', "&quot;"),
                escape(text)
            ),
        }
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn length(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Reads Markdown as paragraphs and fenced code blocks; everything else stays as written.
pub(super) fn blocks(markdown: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut paragraph = Vec::new();
    let mut code: Option<(String, String, Vec<&str>)> = None;
    let flush = |paragraph: &mut Vec<&str>, blocks: &mut Vec<Block>| {
        if !paragraph.is_empty() {
            blocks.push(Block::Text(paragraph.join("\n")));
            paragraph.clear();
        }
    };
    for line in markdown.lines() {
        let trimmed = line.trim_start();
        match &mut code {
            Some((fence, language, lines)) => {
                let closing = trimmed.trim_end();
                if closing.starts_with(fence.as_str())
                    && closing.chars().all(|c| fence.starts_with(c))
                {
                    blocks.push(Block::Code {
                        language: std::mem::take(language),
                        text: lines.join("\n"),
                    });
                    code = None;
                } else {
                    lines.push(line);
                }
            }
            None if trimmed.starts_with("```") || trimmed.starts_with("~~~") => {
                flush(&mut paragraph, &mut blocks);
                let mark = trimmed.chars().next().expect("a fence");
                let width = trimmed.chars().take_while(|c| *c == mark).count();
                let language = trimmed[width..]
                    .split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .take(LANGUAGE_LIMIT)
                    .collect();
                code = Some((mark.to_string().repeat(width), language, Vec::new()));
            }
            None if trimmed.is_empty() => flush(&mut paragraph, &mut blocks),
            None => paragraph.push(line),
        }
    }
    if let Some((_, language, lines)) = code {
        blocks.push(Block::Code {
            language,
            text: lines.join("\n"),
        });
    }
    flush(&mut paragraph, &mut blocks);
    blocks
}

/// Cuts `text` into pieces of at most `limit` units, at line ends where there are any.
fn cut(text: &str, limit: usize) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut piece = String::new();
    let mut used = 0;
    for line in text.split_inclusive('\n') {
        if used + length(line) > limit && !piece.is_empty() {
            pieces.push(std::mem::take(&mut piece));
            used = 0;
        }
        for c in line.chars() {
            if used + c.len_utf16() > limit {
                pieces.push(std::mem::take(&mut piece));
                used = 0;
            }
            piece.push(c);
            used += c.len_utf16();
        }
    }
    pieces.push(piece);
    pieces
        .into_iter()
        .map(|piece| piece.strip_suffix('\n').map(str::to_owned).unwrap_or(piece))
        .filter(|piece| !piece.is_empty())
        .collect()
}

/// A block that is too long by itself, as several of its own kind.
fn fit(block: Block, limit: usize) -> Vec<Block> {
    if length(&block.plain()) <= limit {
        return vec![block];
    }
    match block {
        Block::Text(text) => cut(&text, limit).into_iter().map(Block::Text).collect(),
        Block::Code { language, text } => {
            let wrapping = length(&language) + 2 * Block::fence(&text).len() + 2;
            cut(&text, limit.saturating_sub(wrapping).max(2))
                .into_iter()
                .map(|text| Block::Code {
                    language: language.clone(),
                    text,
                })
                .collect()
        }
    }
}

/// Packs blocks into as few messages as fit, breaking only between them where it can.
pub(super) fn split(blocks: Vec<Block>, limit: usize) -> Vec<Text> {
    let mut parts: Vec<(String, String)> = Vec::new();
    for block in blocks.into_iter().flat_map(|block| fit(block, limit)) {
        let (plain, html) = (block.plain(), block.html());
        match parts.last_mut() {
            Some(part) if length(&part.0) + 2 + length(&plain) <= limit => {
                part.0 = format!("{}\n\n{plain}", part.0);
                part.1 = format!("{}\n\n{html}", part.1);
            }
            _ => parts.push((plain, html)),
        }
    }
    parts
        .into_iter()
        .map(|(plain, html)| Text {
            plain,
            html: Some(html),
            buttons: Vec::new(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{Block, blocks, split};

    fn plain(markdown: &str, limit: usize) -> Vec<String> {
        split(blocks(markdown), limit)
            .into_iter()
            .map(|text| text.plain)
            .collect()
    }

    #[test]
    fn splits_at_paragraphs_and_keeps_a_code_block_whole() {
        let markdown = "first paragraph\n\nsecond one\n\n```sh\nmake\n\nmake test\n```\n\nlast";
        assert_eq!(
            plain(markdown, 30),
            [
                "first paragraph\n\nsecond one",
                "```sh\nmake\n\nmake test\n```",
                "last"
            ]
        );
    }

    #[test]
    fn reopens_a_code_block_that_does_not_fit_in_one_message() {
        let markdown = "```sh\naaaaaaaa\nbbbbbbbb\ncccccccc\n```";
        assert_eq!(
            plain(markdown, 28),
            ["```sh\naaaaaaaa\nbbbbbbbb\n```", "```sh\ncccccccc\n```"]
        );
    }

    #[test]
    fn counts_utf_16_units_and_cuts_a_line_that_is_too_long() {
        assert_eq!(plain("🙂🙂🙂🙂🙂", 4), ["🙂🙂", "🙂🙂", "🙂"]);
    }

    #[test]
    fn escapes_html_and_fences_backticks() {
        let part = split(
            vec![Block::Text("a <b> & c".into()), Block::code("echo ```")],
            4096,
        )
        .remove(0);
        assert_eq!(part.plain, "a <b> & c\n\n````\necho ```\n````");
        assert_eq!(
            part.html.unwrap(),
            "a &lt;b&gt; &amp; c\n\n<pre>echo ```</pre>"
        );
    }
}
