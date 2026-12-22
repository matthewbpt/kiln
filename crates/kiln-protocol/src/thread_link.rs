//! `t3-thread://` links: how T3 writes a link to a thread in markdown, and how a client reads one
//! back (`packages/shared/src/threadLinks.ts`). MCP tools return them in `link` fields and agents
//! paste them into messages; clients render them as thread chips that open the thread.
//!
//! - `t3-thread://v2/<environmentId>/<threadId>`: a thread of a named environment. The ids are
//!   written as they are; the environment id ends at the first `/`.
//! - `t3-thread://v1/<threadId>`: no environment; the message's own stands in.
//! - `https://app.t3.codes/threads/<env>/<thread>`: the hosted form, percent-escaped, which T3
//!   writes when an id cannot sit in a markdown destination verbatim.

/// The hosted app a hosted thread link opens (`DEFAULT_HOSTED_APP_URL`).
pub const HOSTED_APP_URL: &str = "https://app.t3.codes";

const V1_PREFIX: &str = "t3-thread://v1/";
const V2_PREFIX: &str = "t3-thread://v2/";

/// A thread a link names. A v1 link names no environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadLink {
    pub environment_id: Option<String>,
    pub thread_id: String,
    /// Read from a hosted link (its ids were percent-decoded).
    pub hosted: bool,
}

impl ThreadLink {
    /// The threads the link can name, in its own environment or else `message_environment`: the
    /// id as written, then percent-decoded (`threadLinkCandidates`).
    pub fn candidates(&self, message_environment: &str) -> Vec<(String, String)> {
        let environment = self
            .environment_id
            .clone()
            .unwrap_or_else(|| message_environment.to_owned());
        let mut out = vec![(environment.clone(), self.thread_id.clone())];
        if !self.hosted
            && let Some(decoded) = percent_decode(&self.thread_id)
            && decoded != self.thread_id
            && valid_id(&decoded)
        {
            out.push((environment, decoded));
        }
        out
    }
}

/// A markdown link to a thread (`formatThreadLink`): `[label](t3-thread://v2/env/thread)`, or an
/// autolink when there is no label (clients show the thread's title).
pub fn format_thread_link(environment_id: &str, thread_id: &str, label: Option<&str>) -> String {
    let href = thread_link_href(Some(environment_id), thread_id);
    let destination = if href.contains(['(', ')']) {
        format!("<{href}>")
    } else {
        href.clone()
    };
    match label.map(clean_label).filter(|l| !l.is_empty()) {
        Some(label) => format!("[{label}]({destination})"),
        None => format!("<{href}>"),
    }
}

/// The link's destination (`threadLinkHref`): v2 unless an id cannot be written there verbatim,
/// then the hosted link, which escapes.
pub fn thread_link_href(environment_id: Option<&str>, thread_id: &str) -> String {
    match environment_id {
        None if thread_id.chars().any(unsafe_href_char) => {
            format!("{V1_PREFIX}{}", percent_encode_component(thread_id))
        }
        None => format!("{V1_PREFIX}{thread_id}"),
        Some(environment) => {
            if environment.contains('/')
                || environment
                    .chars()
                    .chain(thread_id.chars())
                    .any(unsafe_href_char)
            {
                hosted_thread_link(environment, thread_id)
            } else {
                format!("{V2_PREFIX}{environment}/{thread_id}")
            }
        }
    }
}

/// `https://app.t3.codes/threads/<env>/<thread>` (`hostedThreadLink`).
pub fn hosted_thread_link(environment_id: &str, thread_id: &str) -> String {
    format!(
        "{HOSTED_APP_URL}/threads/{}/{}",
        hosted_segment(environment_id),
        hosted_segment(thread_id)
    )
}

/// The thread a link's destination names (`parseThreadLinkHref`), or `None` for any other href.
/// v1/v2 ids are kept as written; a hosted link's are decoded.
pub fn parse_thread_link_href(href: &str) -> Option<ThreadLink> {
    let href = href.trim();
    let href = href
        .strip_prefix('<')
        .and_then(|h| h.strip_suffix('>'))
        .unwrap_or(href);
    if let Some(path) = href.strip_prefix(&format!("{HOSTED_APP_URL}/threads/")) {
        let (environment, thread) = path.split_once('/')?;
        let (environment, thread) = (percent_decode(environment)?, percent_decode(thread)?);
        return (valid_id(&environment) && valid_id(&thread)).then_some(ThreadLink {
            environment_id: Some(environment),
            thread_id: thread,
            hosted: true,
        });
    }
    if let Some(thread) = href.strip_prefix(V1_PREFIX) {
        return valid_id(thread).then(|| ThreadLink {
            environment_id: None,
            thread_id: thread.to_owned(),
            hosted: false,
        });
    }
    let path = href.strip_prefix(V2_PREFIX)?;
    let (environment, thread) = path.split_once('/')?;
    (valid_id(environment) && valid_id(thread)).then(|| ThreadLink {
        environment_id: Some(environment.to_owned()),
        thread_id: thread.to_owned(),
        hosted: false,
    })
}

/// Ids are trimmed non-empty strings (`TrimmedNonEmptyString`).
fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.trim() == id
}

/// `[\s<>\\\p{Cc}]`: what a markdown destination cannot hold verbatim.
fn unsafe_href_char(c: char) -> bool {
    c.is_whitespace() || matches!(c, '<' | '>' | '\\') || c.is_control()
}

/// Brackets, backslashes and line breaks become spaces; runs of space collapse (`linkLabel`).
fn clean_label(label: &str) -> String {
    let replaced: String = label
        .chars()
        .map(|c| match c {
            '[' | ']' | '\\' | '\r' | '\n' => ' ',
            c => c,
        })
        .collect();
    replaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `encodeURIComponent`, also escaping `.!~*'()` so a sentence's period never joins an id.
fn hosted_segment(id: &str) -> String {
    let mut out = String::new();
    for byte in id.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `encodeURIComponent`.
fn percent_encode_component(id: &str) -> String {
    let mut out = String::new();
    for byte in id.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `decodeURIComponent`, or `None` for a malformed escape or bytes that are not UTF-8.
pub(crate) fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = text.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v2(environment: &str, thread: &str) -> ThreadLink {
        ThreadLink {
            environment_id: Some(environment.into()),
            thread_id: thread.into(),
            hosted: false,
        }
    }

    #[test]
    fn a_labelled_link_names_the_environment_and_the_thread() {
        assert_eq!(
            format_thread_link("env-1", "thread-1", Some("Fix the build")),
            "[Fix the build](t3-thread://v2/env-1/thread-1)"
        );
    }

    #[test]
    fn a_link_without_a_label_is_an_autolink() {
        assert_eq!(
            format_thread_link("env-1", "thread-1", None),
            "<t3-thread://v2/env-1/thread-1>"
        );
        assert_eq!(
            format_thread_link("env-1", "thread-1", Some(" [ ] ")),
            "<t3-thread://v2/env-1/thread-1>"
        );
    }

    #[test]
    fn labels_lose_brackets_and_line_breaks() {
        assert_eq!(
            format_thread_link("e", "t", Some("Fix [the]\nbuild\\  now")),
            "[Fix the build now](t3-thread://v2/e/t)"
        );
    }

    #[test]
    fn ids_a_destination_cannot_hold_make_a_hosted_link() {
        assert_eq!(
            format_thread_link("e", "a b.c", Some("T")),
            "[T](https://app.t3.codes/threads/e/a%20b%2Ec)"
        );
        assert_eq!(
            format_thread_link("e/1", "t", Some("T")),
            "[T](https://app.t3.codes/threads/e%2F1/t)"
        );
    }

    #[test]
    fn a_destination_with_parentheses_is_angle_bracketed() {
        assert_eq!(
            format_thread_link("e", "feature(test)", Some("T")),
            "[T](<t3-thread://v2/e/feature(test)>)"
        );
    }

    #[test]
    fn v2_links_keep_ids_as_written() {
        // `t3-thread://v2/env-1/thread:a/b%3A1` (threadLinks.test.ts).
        assert_eq!(
            parse_thread_link_href("t3-thread://v2/env-1/thread:a/b%3A1"),
            Some(v2("env-1", "thread:a/b%3A1"))
        );
        assert_eq!(
            parse_thread_link_href("<t3-thread://v2/e/t>"),
            Some(v2("e", "t"))
        );
    }

    #[test]
    fn v1_links_name_no_environment() {
        assert_eq!(
            parse_thread_link_href("t3-thread://v1/mcp:1234"),
            Some(ThreadLink {
                environment_id: None,
                thread_id: "mcp:1234".into(),
                hosted: false
            })
        );
    }

    #[test]
    fn hosted_links_are_decoded() {
        assert_eq!(
            parse_thread_link_href("https://app.t3.codes/threads/e%2F1/a%20b%2Ec"),
            Some(ThreadLink {
                environment_id: Some("e/1".into()),
                thread_id: "a b.c".into(),
                hosted: true
            })
        );
    }

    #[test]
    fn other_hrefs_are_not_thread_links() {
        for href in [
            "https://example.com",
            "t3-thread://v2/env-only",
            "t3-thread://v2//t",
            "t3-thread://v3/e/t",
            "crates/foo.rs",
        ] {
            assert_eq!(parse_thread_link_href(href), None, "{href}");
        }
    }

    #[test]
    fn a_link_round_trips() {
        for (environment, thread) in [("e", "t"), ("e", "a b"), ("e/x", "t"), ("e", "f(x)")] {
            let link = format_thread_link(environment, thread, Some("L"));
            let href = link
                .strip_prefix("[L](")
                .and_then(|l| l.strip_suffix(')'))
                .unwrap();
            let parsed = parse_thread_link_href(href).unwrap();
            assert_eq!(
                (parsed.environment_id.as_deref(), parsed.thread_id.as_str()),
                (Some(environment), thread)
            );
        }
    }

    #[test]
    fn candidates_try_the_decoded_id_after_the_written_one() {
        let link = parse_thread_link_href("t3-thread://v1/provider%3A1").unwrap();
        assert_eq!(
            link.candidates("local"),
            [
                ("local".to_owned(), "provider%3A1".to_owned()),
                ("local".to_owned(), "provider:1".to_owned())
            ]
        );
    }
}
