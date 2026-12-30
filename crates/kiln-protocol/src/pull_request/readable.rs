//! The part of a comment's Markdown that a reader on GitHub sees, for the tab and for what is
//! sent to an agent, so that both hold the same words.

use std::ops::Range;

use markdown::ParseOptions;
use markdown::mdast::Node;

use crate::assistant_citation::is_space;

/// `readableBody` (T3's `pullRequestDetail.logic.ts`): the text without its HTML comments, which
/// bots keep their records in. Comments in code are what the remark is showing, so they stay.
/// `None` when no words are left.
pub fn readable_body(raw: &str) -> Option<String> {
    if !has_visible_text(raw) {
        return None;
    }
    let body = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut readable = String::with_capacity(body.len());
    let mut from = 0;
    for comment in html_comments(&body) {
        readable.push_str(&body[from..comment.start]);
        from = comment.end;
        // A line that was all comment is dropped rather than left as a blank one.
        let before = readable.trim_end_matches([' ', '\t', '>']);
        let rest = body[from..].trim_start_matches([' ', '\t']);
        let ends_line = rest.is_empty() || rest.starts_with('\n');
        if ends_line && (before.is_empty() || before.ends_with('\n')) {
            readable.truncate(before.len());
            if rest.starts_with('\n') {
                from = body.len() - rest.len() + 1;
            }
        }
    }
    readable.push_str(&body[from..]);
    Some(readable.trim_matches(is_space).to_owned()).filter(|text| !text.is_empty())
}

/// `visibleBody`: whether anything is left without whatever looks like a comment.
fn has_visible_text(raw: &str) -> bool {
    let mut rest = raw;
    while let Some(start) = rest.find("<!--") {
        if !rest[..start].trim_matches(is_space).is_empty() {
            return true;
        }
        match rest[start + 4..].find("-->") {
            Some(end) => rest = &rest[start + 4 + end + 3..],
            None => return true,
        }
    }
    !rest.trim_matches(is_space).is_empty()
}

/// `markdownHtmlComments`: the comments that Markdown reads as HTML, in order. One that is never
/// closed runs to the end, and one opened inside another ends with it.
fn html_comments(body: &str) -> Vec<Range<usize>> {
    if !body.contains("<!--") {
        return Vec::new();
    }
    let mut html = Vec::new();
    // Only MDX, which this isn't, can fail to parse.
    if let Ok(tree) = markdown::to_mdast(body, &ParseOptions::gfm()) {
        html_ranges(&tree, &mut html);
    }
    html.sort_by_key(|range| range.start);
    let mut comments: Vec<Range<usize>> = Vec::new();
    // Each search goes on from the last, so a hostile body costs no more than its length.
    let mut from = 0;
    for range in html {
        from = from.max(range.start);
        while from < range.end {
            let Some(start) = body[from..range.end].find("<!--").map(|at| from + at) else {
                break;
            };
            let after = &body[start + 4..];
            // `<!-->` and `<!--->` are whole comments, and empty.
            if after.starts_with('>') || after.starts_with("->") {
                from = start + 4;
                continue;
            }
            from = after
                .find("-->")
                .map_or(body.len(), |end| start + 4 + end + 3);
            comments.push(start..from);
        }
    }
    comments
}

fn html_ranges(node: &Node, ranges: &mut Vec<Range<usize>>) {
    if let Node::Html(html) = node
        && let Some(position) = &html.position
    {
        ranges.push(position.start.offset..position.end.offset);
    }
    for child in node.children().into_iter().flatten() {
        html_ranges(child, ranges);
    }
}

#[cfg(test)]
mod tests {
    use super::readable_body;

    #[track_caller]
    fn reads(raw: &str, text: &str) {
        assert_eq!(readable_body(raw).as_deref(), Some(text), "{raw:?}");
    }

    /// The bodies of T3's `pullRequestDetail.logic.test.ts`.
    #[test]
    fn t3s_own_cases() {
        reads(
            &format!(
                "<!-- {} -->\nThis leaks the token.\n\n```html\n<!-- kept -->\n```",
                "state".repeat(400)
            ),
            "This leaks the token.\n\n```html\n<!-- kept -->\n```",
        );
        reads(
            "Avoid `foo.\n\n<!-- bot state -->\nSee `bar` and `` a ` <!-- b --> ``.",
            "Avoid `foo.\n\nSee `bar` and `` a ` <!-- b --> ``.",
        );
    }

    #[test]
    fn html_comments_go_and_code_stays() {
        reads("Plain.", "Plain.");
        reads("é one <!-- hidden --> two", "é one  two");
        reads("One\r\n<!-- a\r\nb -->\r\ntwo", "One\ntwo");
        reads("> quoted\n> <!-- x -->\n> more", "> quoted\n> more");
        reads("Text\n\n    <!-- shown -->", "Text\n\n    <!-- shown -->");
        reads("Text\n\n<!-- never closed\n\nhidden", "Text");
        reads("- item\n\n  <!-- x -->\n- next", "- item\n\n- next");
        reads("a \\<!-- shown -->", "a \\<!-- shown -->");
    }

    /// T3 sends this one: its renderer drops a footnote that nothing cites before it looks for
    /// comments. The reader on GitHub doesn't see it either way.
    #[test]
    fn a_comment_in_an_uncited_footnote_goes_too() {
        reads("Hm.\n\n[^1]: a <!-- hidden -->", "Hm.\n\n[^1]: a");
    }

    #[test]
    fn a_body_with_no_words_is_none() {
        for raw in ["", " \n", "<!-- only -->", "<!-- a --> \n<!-- b -->"] {
            assert_eq!(readable_body(raw), None, "{raw:?}");
        }
    }
}
