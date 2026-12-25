//! What a terminal replays to a client that attaches late.
//!
//! T3 keeps a bounded text history of PTY output and sends it in the attach snapshot. Terminal
//! *queries* (device status, colour and mode requests) are stripped from it: a renderer that
//! replays one answers it again, and the answer lands in the shell as typed input
//! (`sanitizeTerminalHistoryChunk` in `apps/server/src/terminal/Manager.ts`).
//!
//! Simplification against upstream: C1 control code points (U+0080..U+009F) are treated as
//! printable text, and a sequence longer than [`MAX_HELD_SEQUENCE`] is dropped rather than
//! compacted.

/// Lines of output a terminal keeps (`DEFAULT_HISTORY_LINE_LIMIT`).
pub const DEFAULT_LINE_LIMIT: usize = 5_000;
/// Bytes of output a terminal keeps (`DEFAULT_HISTORY_BYTE_LIMIT`).
pub const DEFAULT_BYTE_LIMIT: usize = 8 * 1024 * 1024;
/// An unfinished escape sequence longer than this is dropped.
const MAX_HELD_SEQUENCE: usize = 512 * 1024;
/// An unfinished sequence longer than this is not replayed in snapshots.
const MAX_SNAPSHOT_SEQUENCE: usize = 4_096;

/// Bounded output history.
#[derive(Debug)]
pub struct History {
    text: String,
    line_breaks: usize,
    max_lines: usize,
    max_bytes: usize,
}

impl History {
    pub fn new(max_lines: usize, max_bytes: usize) -> Self {
        History {
            text: String::new(),
            line_breaks: 0,
            max_lines,
            max_bytes,
        }
    }

    pub fn append(&mut self, text: &str) {
        self.line_breaks += text.matches('\n').count();
        self.text.push_str(text);
        // Trimming moves the whole buffer, so it waits for some slack.
        if self.text.len() > self.max_bytes + self.max_bytes / 8
            || self.line_breaks > self.max_lines + self.max_lines / 8
        {
            let start = self.window_start();
            self.line_breaks -= self.text[..start].matches('\n').count();
            self.text.drain(..start);
        }
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.line_breaks = 0;
    }

    /// The retained output: at most `max_lines` line breaks and `max_bytes` bytes.
    pub fn value(&self) -> &str {
        &self.text[self.window_start()..]
    }

    fn window_start(&self) -> usize {
        let mut start = 0;
        if self.line_breaks > self.max_lines {
            // Drop whole lines, so the window starts after a line break.
            let excess = self.line_breaks - self.max_lines;
            if let Some((position, _)) = self.text.match_indices('\n').nth(excess - 1) {
                start = position + 1;
            }
        }
        if self.text.len() - start > self.max_bytes {
            let mut cut = self.text.len() - self.max_bytes;
            while !self.text.is_char_boundary(cut) {
                cut += 1;
            }
            start = start.max(skip_partial_sequence(&self.text, cut));
        }
        start
    }
}

/// The last `max_bytes` of `history`, starting on a code point boundary and outside any escape
/// sequence the cut went through (`retainedTerminalHistory`).
pub fn retain_tail(history: &str, max_bytes: usize) -> &str {
    if history.len() <= max_bytes {
        return history;
    }
    let mut cut = history.len() - max_bytes;
    while !history.is_char_boundary(cut) {
        cut += 1;
    }
    &history[skip_partial_sequence(history, cut)..]
}

/// `cut`, or the end of the escape sequence `cut` lies inside.
fn skip_partial_sequence(text: &str, cut: usize) -> usize {
    // Sequences are short; look back no further than one could start.
    let from = text.floor_char_boundary(cut.saturating_sub(MAX_SNAPSHOT_SEQUENCE));
    let Some(escape) = text[from..cut].rfind('\x1b').map(|at| at + from) else {
        return cut;
    };
    match scan_sequence(text, escape) {
        Scan::Complete(end) if end > cut => end,
        _ => cut,
    }
}

enum Scan {
    /// The sequence ends before this offset (the ESC that ended a string is not part of it).
    Complete(usize),
    Incomplete,
}

fn is_final_byte(byte: u8) -> bool {
    (0x40..=0x7e).contains(&byte)
}

/// Where the escape sequence that starts at `input[escape]` (an ESC) ends.
fn scan_sequence(input: &str, escape: usize) -> Scan {
    let bytes = input.as_bytes();
    let Some(&kind) = bytes.get(escape + 1) else {
        return Scan::Incomplete;
    };
    match kind {
        b'[' => {
            for (offset, &byte) in bytes[escape + 2..].iter().enumerate() {
                let at = escape + 2 + offset;
                if byte == 0x18 || byte == 0x1a {
                    return Scan::Complete(at + 1);
                }
                if byte == 0x1b {
                    // An ESC abandons the CSI and starts the next sequence.
                    return Scan::Complete(at);
                }
                if is_final_byte(byte) {
                    return Scan::Complete(at + 1);
                }
            }
            Scan::Incomplete
        }
        b']' | b'P' | b'^' | b'_' | b'X' => {
            let osc = kind == b']';
            for (offset, &byte) in bytes[escape + 2..].iter().enumerate() {
                let at = escape + 2 + offset;
                if (osc && byte == 0x07) || byte == 0x18 || byte == 0x1a {
                    return Scan::Complete(at + 1);
                }
                if byte == 0x1b {
                    return match bytes.get(at + 1) {
                        None => Scan::Incomplete,
                        Some(b'\\') => Scan::Complete(at + 2),
                        Some(_) => Scan::Complete(at),
                    };
                }
            }
            Scan::Incomplete
        }
        _ => {
            // ESC, intermediates (0x20..=0x2f), then a final byte (0x30..=0x7e).
            let mut at = escape + 1;
            while bytes.get(at).is_some_and(|b| (0x20..=0x2f).contains(b)) {
                at += 1;
            }
            match bytes.get(at) {
                None => Scan::Incomplete,
                Some(0x1b) => Scan::Complete(at),
                Some(byte) if (0x30..=0x7e).contains(byte) => Scan::Complete(at + 1),
                Some(_) => Scan::Complete(escape + 1),
            }
        }
    }
}

/// Whether a complete sequence is a query: replaying it makes the renderer answer again.
fn is_query(sequence: &str) -> bool {
    let bytes = sequence.as_bytes();
    match bytes.get(1) {
        Some(b'[') => {
            let Some((&last, body)) = bytes[2..].split_last() else {
                return false;
            };
            if !is_final_byte(last) {
                return false;
            }
            let body: String = body
                .iter()
                .filter(|b| (0x20..=0x7e).contains(*b))
                .map(|&b| b as char)
                .collect();
            let all = |allowed: &str, text: &str| text.chars().all(|c| allowed.contains(c));
            match last {
                b'n' => true,
                b'R' => all("0123456789;?", &body),
                b'c' => all(">=0123456789;?", &body),
                b'p' | b'y' => body
                    .strip_suffix('$')
                    .is_some_and(|rest| all("0123456789;?", rest)),
                b'q' => body
                    .strip_prefix('>')
                    .is_some_and(|rest| all("0123456789;", rest)),
                b'u' => body.starts_with('?'),
                _ => false,
            }
        }
        Some(b']') => {
            let content = string_content(sequence);
            is_osc_colour_query(content) || is_osc_palette_query(content)
        }
        Some(b'P') => {
            let content = string_content(sequence);
            let rest = content.strip_prefix(['0', '1']).unwrap_or(content);
            let mut chars = rest.chars();
            matches!(chars.next(), Some('$' | '+')) && matches!(chars.next(), Some('q' | 'r'))
        }
        // ESC Z (DECID) is the legacy primary device attributes query.
        Some(b'Z') => sequence.len() == 2,
        _ => false,
    }
}

/// A string sequence's content: between the introducer and the terminator.
fn string_content(sequence: &str) -> &str {
    let content = &sequence[2..];
    content
        .strip_suffix("\x1b\\")
        .or_else(|| content.strip_suffix(['\x07', '\x18', '\x1a']))
        .unwrap_or(content)
}

/// `10;`, `11;` and `12;` (foreground, background, cursor) followed by `?` or `rgb:`.
fn is_osc_colour_query(content: &str) -> bool {
    let Some(rest) = ["10;", "11;", "12;"]
        .iter()
        .find_map(|prefix| content.strip_prefix(prefix))
    else {
        return false;
    };
    if rest.starts_with('?') {
        return true;
    }
    let Some(value) = rest.strip_prefix("rgb:") else {
        return false;
    };
    // Ghostty reports `rgb:rrrr/gggg/bbbb`; a lone shorter value only sets the colour.
    let parts: Vec<&str> = value.split('/').collect();
    let hex = |part: &&str, min: usize| {
        part.len() >= min && part.len() <= 4 && part.chars().all(|c| c.is_ascii_hexdigit())
    };
    let report = parts.len() == 3 && parts.iter().all(|p| hex(p, 4));
    let short_setter = parts.len() == 3 && parts.iter().all(|p| hex(p, 1)) && !report;
    !short_setter
}

/// An OSC 4 whose every colour is `?` reports palette entries and sets none.
fn is_osc_palette_query(content: &str) -> bool {
    let cleaned: String = content.chars().filter(|c| !c.is_ascii_control()).collect();
    if !cleaned.starts_with('4') || !cleaned.contains('?') {
        return false;
    }
    let fields: Vec<&str> = cleaned.split(';').filter(|f| !f.is_empty()).collect();
    matches!(fields.split_first(), Some((&"4", pairs))
        if pairs.len() > 1 && pairs.iter().enumerate().all(|(at, f)| at % 2 == 0 || *f == "?"))
}

/// Strips queries from PTY output and holds back an unfinished escape sequence until it
/// completes.
#[derive(Debug, Default)]
pub struct Sanitizer {
    held: String,
}

impl Sanitizer {
    /// The text of `data` that belongs in history.
    pub fn push(&mut self, data: &str) -> String {
        let mut input = std::mem::take(&mut self.held);
        input.push_str(data);
        let mut visible = String::with_capacity(input.len());
        let mut at = 0;
        while at < input.len() {
            let Some(next) = input[at..].find('\x1b').map(|offset| at + offset) else {
                visible.push_str(&input[at..]);
                return visible;
            };
            visible.push_str(&input[at..next]);
            match scan_sequence(&input, next) {
                Scan::Complete(end) => {
                    if !is_query(&input[next..end]) {
                        visible.push_str(&input[next..end]);
                    }
                    at = end;
                }
                Scan::Incomplete => {
                    if input.len() - next <= MAX_HELD_SEQUENCE {
                        self.held = input[next..].to_owned();
                    }
                    return visible;
                }
            }
        }
        visible
    }

    /// The unfinished sequence a late attacher needs, so the renderer's parser is where the
    /// PTY's is (`unfinishedSequenceReplay`).
    pub fn replay(&self) -> &str {
        if self.held.len() <= MAX_SNAPSHOT_SEQUENCE {
            &self.held
        } else {
            ""
        }
    }

    pub fn clear(&mut self) {
        self.held.clear();
    }
}

/// Finds the titles a program gives its terminal (OSC 0 and 2).
#[derive(Debug, Default)]
pub struct TitleScanner {
    held: String,
}

impl TitleScanner {
    pub fn push(&mut self, data: &str) -> Vec<String> {
        let mut input = std::mem::take(&mut self.held);
        input.push_str(data);
        let mut titles = Vec::new();
        let mut at = 0;
        while let Some(next) = input[at..].find('\x1b').map(|offset| at + offset) {
            match scan_sequence(&input, next) {
                Scan::Complete(end) => {
                    let sequence = &input[next..end];
                    if sequence.starts_with("\x1b]") {
                        let content = string_content(sequence);
                        let title = ["0;", "2;"].iter().find_map(|p| content.strip_prefix(p));
                        titles.extend(title.map(str::to_owned));
                    }
                    at = end;
                }
                Scan::Incomplete => {
                    if input.len() - next <= MAX_HELD_SEQUENCE {
                        self.held = input[next..].to_owned();
                    }
                    break;
                }
            }
        }
        titles
    }
}

/// Decodes a byte stream as UTF-8, holding a split code point until its rest arrives.
#[derive(Debug, Default)]
pub struct Utf8Stream {
    pending: Vec<u8>,
}

impl Utf8Stream {
    pub fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut out = String::new();
        let mut rest: &[u8] = &self.pending;
        loop {
            match std::str::from_utf8(rest) {
                Ok(text) => {
                    out.push_str(text);
                    rest = &[];
                    break;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    out.push_str(std::str::from_utf8(&rest[..valid]).unwrap_or_default());
                    match error.error_len() {
                        Some(len) => {
                            out.push('\u{fffd}');
                            rest = &rest[valid + len..];
                        }
                        // A code point cut by the end of the chunk.
                        None => {
                            rest = &rest[valid..];
                            break;
                        }
                    }
                }
            }
        }
        self.pending = rest.to_vec();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sanitized(chunks: &[&str]) -> String {
        let mut sanitizer = Sanitizer::default();
        chunks.iter().map(|chunk| sanitizer.push(chunk)).collect()
    }

    #[test]
    fn plain_text_and_styles_pass_through() {
        let text =
            "\x1b[01;32m➜  \x1b[36mdir\x1b[00m \x1b[K\x1b]2;title\x07\x1b]7;file://h/p\x1b\\";
        assert_eq!(sanitized(&[text]), text);
    }

    #[test]
    fn queries_are_stripped() {
        // DSR, DA, DECRQM, XTVERSION, kitty keyboard query, DECID, colour and palette queries,
        // DECRQSS.
        for query in [
            "\x1b[6n",
            "\x1b[?6n",
            "\x1b[c",
            "\x1b[>0c",
            "\x1b[?2004$p",
            "\x1b[>q",
            "\x1b[?u",
            "\x1bZ",
            "\x1b]10;?\x07",
            "\x1b]11;?\x1b\\",
            "\x1b]4;1;?;2;?\x07",
            "\x1bP$qm\x1b\\",
        ] {
            assert_eq!(sanitized(&[&format!("a{query}b")]), "ab", "{query:?}");
        }
        // Setters are kept: DECSCUSR, a colour set, kitty keyboard push.
        let keep = "\x1b[2 q\x1b]11;rgb:1/2/3\x07\x1b[>1u";
        assert_eq!(sanitized(&[keep]), keep);
    }

    #[test]
    fn titles_are_found_whole_however_the_output_is_cut() {
        let output = "a\x1b]0;✳ One\x07b\x1b[1m\x1b]2;◐ Two\x1b\\\x1b]7;file://h/p\x07";
        for cut in (0..=output.len()).filter(|cut| output.is_char_boundary(*cut)) {
            let mut scanner = TitleScanner::default();
            let mut titles = scanner.push(&output[..cut]);
            titles.extend(scanner.push(&output[cut..]));
            assert_eq!(titles, ["✳ One", "◐ Two"], "cut at {cut}");
        }
    }

    #[test]
    fn a_sequence_split_across_chunks_is_held_then_judged() {
        assert_eq!(sanitized(&["a\x1b[", "6nb"]), "ab");
        assert_eq!(sanitized(&["a\x1b[3", "1mb"]), "a\x1b[31mb");
        assert_eq!(sanitized(&["a\x1b]11;", "?\x07b"]), "ab");
        let mut sanitizer = Sanitizer::default();
        assert_eq!(sanitizer.push("x\x1b[3"), "x");
        assert_eq!(sanitizer.replay(), "\x1b[3");
        sanitizer.clear();
        assert_eq!(sanitizer.replay(), "");
    }

    #[test]
    fn history_keeps_the_last_lines_and_bytes() {
        let mut history = History::new(3, 1_000);
        history.append("1\n2\n3\n4\n5");
        // At most three line breaks survive.
        assert_eq!(history.value(), "2\n3\n4\n5");
        let mut bytes = History::new(100, 8);
        bytes.append("héllo wörld");
        assert!(bytes.value().len() <= 8);
        assert!(bytes.value().ends_with("wörld") || bytes.value().ends_with("örld"));
    }

    #[test]
    fn a_byte_cut_does_not_start_inside_a_sequence() {
        let history = "abc\x1b[38;5;196mXYZ";
        // A cut inside the CSI skips the rest of it.
        assert_eq!(retain_tail(history, 8), "XYZ");
        assert_eq!(retain_tail(history, 100), history);
        assert_eq!(retain_tail("hello", 3), "llo");
    }

    #[test]
    fn utf8_split_across_reads_is_reassembled() {
        let mut stream = Utf8Stream::default();
        let bytes = "é➜".as_bytes();
        let mut out = stream.push(&bytes[..1]);
        out += &stream.push(&bytes[1..3]);
        out += &stream.push(&bytes[3..]);
        assert_eq!(out, "é➜");
        assert_eq!(stream.push(&[0xff, b'a']), "\u{fffd}a");
    }
}
