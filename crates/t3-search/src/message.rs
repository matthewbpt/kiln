//! Message search: how a query is split, how a message is graded against it, which ranges of a
//! snippet light up, and how a snippet is cut. A port of `messageSearchTokens`,
//! `messageMatcher`, `findSearchTokenRanges` (`packages/shared/src/paletteSearch.ts`) and
//! `buildSearchSnippet` (`apps/server/src/orchestration-v2/ThreadSearch.ts`).

use std::collections::BTreeMap;

use crate::unicode::{
    chars, fold_in_place, has_cjk_word, has_non_ascii, is_alphanumeric, is_cjk, is_letter_mark,
    is_lowercase, is_mark, is_number, is_spaceless, is_symbol, is_uppercase, lowercase, nfc,
    straight_apostrophe, string, strip_marks, without_dot_after_i,
};

/// A half-open range of char offsets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Range {
    pub start: usize,
    pub end: usize,
}

impl Range {
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    /// The same range as byte offsets into `text`.
    pub fn to_bytes(self, text: &str) -> std::ops::Range<usize> {
        let mut offsets = text.char_indices().map(|(i, _)| i).chain([text.len()]);
        let start = offsets.clone().nth(self.start).unwrap_or(text.len());
        let end = offsets.nth(self.end).unwrap_or(text.len());
        start..end
    }
}

/// How well a message matches: a mid-word hit, and a word that only starts a word.
pub const MID_WORD: f64 = 0.3;
pub const MESSAGE_PREFIX: f64 = 0.8;
const WHOLE_WORD: f64 = 1.0;
/// Words written together, as typed, rank above the same words apart.
const MESSAGE_PHRASE_BONUS: f64 = 0.25;
const MESSAGE_NEAR_BONUS: f64 = 0.1;
/// About what a result row shows.
const MESSAGE_NEAR_SPAN: usize = 60;
/// A message token shorter than this must start a word: "fts" is not in "drafts".
const MESSAGE_WORD_START_LENGTH: usize = 4;
/// A two-letter Latin substring of a message is noise rather than a match.
const MESSAGE_TOKEN_MIN_LENGTH: usize = 3;
/// The most whitespace between two words of an exact query in a message: a line break and its
/// indentation. The server's index reads only hits that close, so the matcher must not accept
/// more.
pub const EXACT_PHRASE_GAP: usize = 16;

// ---- words ------------------------------------------------------------------------------

fn is_apostrophe(c: char) -> bool {
    matches!(c, '\'' | '’')
}

fn continues_word(previous: char, character: char) -> bool {
    is_alphanumeric(previous)
        || (is_letter_mark(previous) && is_alphanumeric(character) && !is_spaceless(character))
}

/// Whether `character` starts a word after `previous` and `before_previous`: after a
/// non-letter, at a camelCase or digit boundary, or at any Chinese or Japanese character.
pub(crate) fn is_word_start(
    before_previous: Option<char>,
    previous: Option<char>,
    character: char,
    next: Option<char>,
) -> bool {
    // "Julius’s": a possessive or contraction does not start a word.
    let after_apostrophe =
        previous.is_some_and(is_apostrophe) && before_previous.is_some_and(is_alphanumeric);
    if !(is_alphanumeric(character) || is_symbol(character)) || after_apostrophe {
        return false;
    }
    let Some(previous) = previous else {
        return true;
    };
    !continues_word(previous, character)
        || (is_lowercase(previous) && is_uppercase(character))
        // The last capital of an acronym starts the next word: "JSONSchema".
        || (is_uppercase(previous) && is_uppercase(character) && next.is_some_and(is_lowercase))
        || is_number(previous) != is_number(character)
        || is_cjk(character)
}

fn at(text: &[char], index: usize) -> Option<char> {
    text.get(index).copied()
}

fn starts_word_at(text: &[char], index: usize) -> bool {
    let character = text[index];
    // A token that opens with punctuation (such as ".ts") brings its own boundary.
    if !is_alphanumeric(character) && !is_symbol(character) {
        return true;
    }
    is_word_start(
        index.checked_sub(2).and_then(|i| at(text, i)),
        index.checked_sub(1).and_then(|i| at(text, i)),
        character,
        at(text, index + 1),
    )
}

/// Whether a word ends right before `end` in `text`.
fn ends_word_at(text: &[char], end: usize) -> bool {
    end >= text.len() || !is_alphanumeric(text[end]) || starts_word_at(text, end)
}

/// A folded text and where its words start.
pub(crate) struct SearchField {
    pub text: Vec<char>,
    pub word_starts: Vec<bool>,
}

pub(crate) fn fold_search_field(source: &[char]) -> SearchField {
    let word_starts = (0..source.len())
        .map(|i| {
            is_word_start(
                i.checked_sub(2).and_then(|p| at(source, p)),
                i.checked_sub(1).and_then(|p| at(source, p)),
                source[i],
                at(source, i + 1),
            )
        })
        .collect();
    SearchField {
        text: fold_in_place(source),
        word_starts,
    }
}

// ---- queries ----------------------------------------------------------------------------

fn is_quote_or_space(c: char) -> bool {
    matches!(c, '"' | '\'' | '`' | '“' | '”' | '‘' | '’') || c.is_whitespace()
}

/// Without the quotes and spaces around a query, so its words never start or end with a quote.
pub(crate) fn unwrap_query(query: &str) -> &str {
    query.trim_matches(is_quote_or_space)
}

fn is_double_quote(c: char) -> bool {
    matches!(c, '"' | '“' | '”')
}

/// Double quotes around the whole query ask for its words together, as typed: "fix sidebar".
pub fn is_exact_query(query: &str) -> bool {
    let trimmed = query.trim();
    let mut all = trimmed.chars();
    trimmed.chars().count() > 2
        && all.next().is_some_and(is_double_quote)
        && all.next_back().is_some_and(is_double_quote)
}

pub(crate) fn fold_query_words(query: &str) -> String {
    let folded = fold_in_place(&chars(&nfc(unwrap_query(query))));
    string(&folded)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Folded, whitespace-collapsed query; empty when there is nothing to match. An exact query
/// keeps straight double quotes around its words, so scoring sees it.
pub fn fold_search_query(query: &str) -> String {
    let words = fold_query_words(query);
    if !words.is_empty() && is_exact_query(query) {
        format!("\"{words}\"")
    } else {
        words
    }
}

/// The query's words, and which of them can be searched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageTokens {
    /// Every `long` token must match.
    pub long: Vec<String>,
    /// Only narrow hits. No long tokens means no search.
    pub short: Vec<String>,
    /// Every token, in the order typed.
    pub words: Vec<String>,
    /// The query is in double quotes: only its words together, as typed, match.
    pub exact: bool,
}

/// Keeps accents: the server index folds Latin accents, and stripping marks breaks
/// Korean/Japanese. Two CJK characters count as long.
pub fn message_search_tokens(query: &str) -> MessageTokens {
    let straightened: String = unwrap_query(query)
        .chars()
        .map(straight_apostrophe)
        .collect();
    let words: Vec<String> = nfc(&straightened)
        .to_lowercase()
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    let searchable = |token: &str| {
        let length = token.chars().count();
        length >= MESSAGE_TOKEN_MIN_LENGTH || (length == 2 && has_cjk_word(token))
    };
    MessageTokens {
        long: words.iter().filter(|t| searchable(t)).cloned().collect(),
        short: words.iter().filter(|t| !searchable(t)).cloned().collect(),
        exact: is_exact_query(query),
        words,
    }
}

// ---- phrases ----------------------------------------------------------------------------

fn starts_with_at(text: &[char], at: usize, word: &[char]) -> bool {
    text.get(at..at + word.len()) == Some(word)
}

/// Where `words` sit side by side in `searched` at or after `from`, separated by whitespace.
/// Not exact: as whole words (no letter or digit touching either end), any whitespace between.
/// Exact: one to [`EXACT_PHRASE_GAP`] whitespace chars between, boundaries left to the caller.
fn words_together(
    searched: &[char],
    words: &[Vec<char>],
    exact: bool,
    from: usize,
) -> Option<Range> {
    if words.len() < 2 || words.iter().any(Vec::is_empty) {
        return None;
    }
    'starts: for start in from..searched.len() {
        if !starts_with_at(searched, start, &words[0]) {
            continue;
        }
        if !exact && start > 0 && is_alphanumeric(searched[start - 1]) {
            continue;
        }
        let mut end = start + words[0].len();
        for word in &words[1..] {
            let gap = searched[end..]
                .iter()
                .take_while(|c| c.is_whitespace())
                .count();
            if gap == 0
                || (exact && gap > EXACT_PHRASE_GAP)
                || !starts_with_at(searched, end + gap, word)
            {
                continue 'starts;
            }
            end += gap + word.len();
        }
        if !exact && searched.get(end).copied().is_some_and(is_alphanumeric) {
            continue;
        }
        return Some(Range::new(start, end));
    }
    None
}

/// Where an exact phrase sits in `text` at or after `from` as whole words, by the rule single
/// words follow: "JSON" is a word in "JSONSchema". `searched` is `text` folded in place.
fn find_exact_phrase(
    text: &[char],
    searched: &[char],
    words: &[Vec<char>],
    mut from: usize,
) -> Option<Range> {
    while let Some(found) = words_together(searched, words, true, from) {
        if starts_word_at(text, found.start) && ends_word_at(text, found.end) {
            return Some(found);
        }
        from = found.start + 1;
    }
    None
}

// ---- grading ----------------------------------------------------------------------------

/// A commit SHA or UUID part: seven or more hex characters with a digit.
fn is_hex_id(run: &[char]) -> bool {
    run.len() >= 7
        && run.iter().all(char::is_ascii_hexdigit)
        && run.iter().any(char::is_ascii_digit)
}

struct TokenHits {
    at: Vec<usize>,
    quality: f64,
}

/// Where `token` best sits in `folded`, a fold of `text`: every place it is a whole word, else a
/// word start, else inside a word. Hits past the start of a hex ID do not count ("cafe" in
/// "7cafe52bb8"), though a pasted SHA prefix does.
fn find_message_token(
    text: &[char],
    folded: &[char],
    token: &[char],
    first_only: bool,
) -> Option<TokenHits> {
    if token.is_empty() {
        return None;
    }
    let mut quality = 0.0;
    let mut hits: Vec<usize> = Vec::new();
    // The letters-and-digits run around the hit, kept for later hits in the same run.
    let (mut run_start, mut run_end, mut run_hex) = (0usize, 0usize, false);
    let mut index = 0;
    while index + token.len() <= folded.len() {
        if !starts_with_at(folded, index, token) {
            index += 1;
            continue;
        }
        if index + token.len() > run_end {
            let mut start = index;
            while start > 0 && is_alphanumeric(text[start - 1]) {
                start -= 1;
            }
            let mut end = index + token.len();
            while end < text.len() && is_alphanumeric(text[end]) {
                end += 1;
            }
            (run_start, run_end, run_hex) = (start, end, is_hex_id(&text[start..end]));
        }
        if !(run_hex && run_start < index) {
            let found = if !starts_word_at(text, index) {
                MID_WORD
            } else if ends_word_at(text, index + token.len()) {
                WHOLE_WORD
            } else {
                MESSAGE_PREFIX
            };
            if found > quality {
                quality = found;
                hits = vec![index];
                if first_only && quality == WHOLE_WORD {
                    return Some(TokenHits { at: hits, quality });
                }
            } else if !first_only && found == quality {
                hits.push(index);
            }
        }
        index += 1;
    }
    (!hits.is_empty()).then_some(TokenHits { at: hits, quality })
}

/// The shortest stretch of text holding one place of each word, from each word's places in
/// order: `(start, length)`.
fn shortest_span(places: &[Vec<usize>]) -> (usize, usize) {
    let mut hits: Vec<(usize, usize)> = places
        .iter()
        .enumerate()
        .flat_map(|(word, at)| at.iter().map(move |&index| (index, word)))
        .collect();
    hits.sort_unstable();
    let mut counts = vec![0usize; places.len()];
    let mut covered = 0;
    let mut best = (hits.first().map_or(0, |h| h.0), usize::MAX);
    let mut left = 0;
    for &(index, word) in &hits {
        counts[word] += 1;
        if counts[word] == 1 {
            covered += 1;
        }
        while covered == places.len() {
            let (first_index, first_word) = hits[left];
            if index - first_index < best.1 {
                best = (first_index, index - first_index);
            }
            counts[first_word] -= 1;
            if counts[first_word] == 0 {
                covered -= 1;
            }
            left += 1;
        }
    }
    best
}

/// How a message matched.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MessageMatch {
    /// 1 when every searched word is a whole word, [`MESSAGE_PREFIX`] when one only starts a word
    /// ("mode" in "model"), [`MID_WORD`] when one only appears inside words, plus 0.25 when the
    /// words are written together as typed, else 0.1 when they sit within a row's width.
    pub quality: f64,
    /// Where a snippet should start to show the match (a char offset).
    pub offset: usize,
}

struct GradedToken {
    token: Vec<char>,
    folded: Vec<char>,
    non_ascii: bool,
    must_start_word: bool,
    /// Too short to search, so it only narrows: grading by it would reorder results on each
    /// keystroke while the next word is typed ("nvme s").
    grades: bool,
}

/// Grades messages against a query, so message hits rank like titles. Built once per query, as
/// the server grades thousands of hits for it.
pub struct MessageMatcher {
    tokens: Vec<GradedToken>,
    long_count: usize,
    exact: bool,
    words: Vec<Vec<char>>,
    folded_words: Vec<Vec<char>>,
    query_non_ascii: bool,
}

impl MessageMatcher {
    pub fn new(query: &str) -> Self {
        let MessageTokens {
            long,
            short,
            words,
            exact,
        } = message_search_tokens(query);
        let tokens = long
            .iter()
            .chain(&short)
            .map(|token| GradedToken {
                token: chars(token),
                folded: chars(&strip_marks(&string(&fold_in_place(&chars(token))))),
                non_ascii: has_non_ascii(token),
                must_start_word: token.chars().count() < MESSAGE_WORD_START_LENGTH,
                grades: long.contains(token),
            })
            .collect();
        Self {
            tokens,
            long_count: long.len(),
            exact,
            folded_words: words
                .iter()
                .map(|word| chars(&strip_marks(&string(&fold_in_place(&chars(word))))))
                .collect(),
            words: words.iter().map(|w| chars(w)).collect(),
            query_non_ascii: has_non_ascii(query),
        }
    }

    /// Null (`None`) when a token is missing or a short one never starts a word ("fts" in
    /// "drafts"). Case and accents are ignored, as in the server's index.
    pub fn grade(&self, text: &str) -> Option<MessageMatch> {
        let text = chars(text);
        let plain = lowercase(&text);
        let mut folded: Option<Vec<char>> = None;
        let text_non_ascii = text.iter().any(|c| !c.is_ascii());
        let mut quality: f64 = 1.0;
        let mut positions: Vec<Vec<usize>> = Vec::new();
        for graded in &self.tokens {
            let mut found =
                find_message_token(&text, &plain, &graded.token, self.tokens.len() == 1);
            // Accents typed or left out: "cafe" finds "Café", also after "cafeteria".
            if found.as_ref().map(|f| f.quality) != Some(WHOLE_WORD)
                && !graded.folded.is_empty()
                && (graded.non_ascii || text_non_ascii)
            {
                let folded_text = folded.get_or_insert_with(|| fold_in_place(&text));
                found =
                    find_message_token(&text, folded_text, &graded.folded, self.tokens.len() == 1)
                        .or(found);
            }
            let found = found?;
            if found.quality == MID_WORD && graded.must_start_word {
                return None;
            }
            if graded.grades {
                quality = quality.min(found.quality);
            }
            positions.push(found.at);
        }
        // Written together as typed: the snippet starts there. Apostrophes are straight in the
        // query, and straightening keeps offsets.
        let straight = |value: &[char]| -> Vec<char> {
            value.iter().map(|&c| straight_apostrophe(c)).collect()
        };
        let phrase_at = |words: &[Vec<char>], searched: &[char]| -> Option<usize> {
            if self.exact {
                find_exact_phrase(&text, searched, words, 0).map(|r| r.start)
            } else {
                words_together(searched, words, false, 0).map(|r| r.start)
            }
        };
        let mut together = phrase_at(&self.words, &straight(&plain));
        if together.is_none() && (self.query_non_ascii || text_non_ascii) {
            let folded_text = folded.get_or_insert_with(|| fold_in_place(&text));
            together = phrase_at(&self.folded_words, &straight(folded_text));
        }
        if let Some(offset) = together {
            return Some(MessageMatch {
                quality: quality + MESSAGE_PHRASE_BONUS,
                offset,
            });
        }
        // An exact query matches only written together; a single word must be whole.
        if self.exact && (self.words.len() > 1 || quality < 1.0) {
            return None;
        }
        // Else the shortest stretch that holds every word: the snippet starts there, so it shows
        // them all, and words close together rank above words far apart.
        let (start, length) = shortest_span(&positions);
        Some(MessageMatch {
            quality: if self.long_count > 1 && length <= MESSAGE_NEAR_SPAN {
                quality + MESSAGE_NEAR_BONUS
            } else {
                quality
            },
            offset: start,
        })
    }
}

// ---- highlights -------------------------------------------------------------------------

/// Sorted, with overlapping ranges joined.
pub(crate) fn merge_ranges(ranges: &[Range]) -> Vec<Range> {
    let mut sorted = ranges.to_vec();
    sorted.sort();
    let mut merged: Vec<Range> = Vec::new();
    for range in sorted {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    merged
}

/// Overlaps go, longest first; touching exact matches stay apart, so find opens on the first
/// one alone.
fn separate_exact_ranges(mut ranges: Vec<Range>) -> Vec<Range> {
    ranges.sort_by(|a, b| a.start.cmp(&b.start).then(b.end.cmp(&a.end)));
    let mut kept: Vec<Range> = Vec::new();
    for range in ranges {
        if range.start >= kept.last().map_or(0, |last| last.end) {
            kept.push(range);
        }
    }
    kept
}

/// Ranges of `text` that contain a long message search token, for message snippets, ignoring
/// case and accents. Shorter tokens would light up half the snippet, and a short long token only
/// counts where it starts a word.
pub fn find_search_token_ranges(text: &str, query: &str) -> Vec<Range> {
    let MessageTokens {
        long, words, exact, ..
    } = message_search_tokens(query);
    let text = chars(text);
    // An exact query lights up only where its words are written together.
    if exact && words.len() > 1 {
        let folded: Vec<String> = words
            .iter()
            .map(|word| string(&fold_in_place(&chars(word))))
            .collect();
        let bare: Vec<String> = folded.iter().map(|w| without_dot_after_i(w)).collect();
        let searched = fold_in_place(&text);
        let mut ranges = Vec::new();
        let variants: Vec<&Vec<String>> = if bare == folded {
            vec![&folded]
        } else {
            vec![&folded, &bare]
        };
        for phrase_words in variants {
            let phrase: Vec<Vec<char>> = phrase_words.iter().map(|w| chars(w)).collect();
            let mut from = 0;
            while let Some(found) = find_exact_phrase(&text, &searched, &phrase, from) {
                from = found.end;
                ranges.push(found);
            }
        }
        return separate_exact_ranges(ranges);
    }
    // Each folded token, and whether it must start a word; a spelling any token allows mid-word
    // lights up mid-word.
    let mut tokens: BTreeMap<String, bool> = BTreeMap::new();
    for token in &long {
        let short = token.chars().count() < MESSAGE_WORD_START_LENGTH;
        let word = fold_query_words(token);
        for key in [word.clone(), without_dot_after_i(&word)] {
            // Some tokens fold to nothing ("´´´"), which would match everywhere.
            if !key.is_empty() {
                let previous = tokens.get(&key).copied().unwrap_or(true);
                tokens.insert(key, short && previous);
            }
        }
    }
    if tokens.is_empty() {
        return Vec::new();
    }
    let field = fold_search_field(&text);
    let mut ranges = Vec::new();
    for (token, needs_word_start) in &tokens {
        let token = chars(token);
        // A token that opens with punctuation brings its own boundary, as in scoring.
        let own_boundary = !is_alphanumeric(token[0]) && !is_symbol(token[0]);
        let mut index = 0;
        while index + token.len() <= field.text.len() {
            if !starts_with_at(&field.text, index, &token) {
                index += 1;
                continue;
            }
            // An exact single word lights up only as a whole word, as it matches.
            let skipped = if exact {
                !starts_word_at(&text, index) || !ends_word_at(&text, index + token.len())
            } else {
                *needs_word_start && !own_boundary && !field.word_starts[index]
            };
            if skipped {
                index += 1;
                continue;
            }
            ranges.push(Range::new(index, index + token.len()));
            index += token.len();
        }
    }
    if exact {
        separate_exact_ranges(ranges)
    } else {
        merge_ranges(&ranges)
    }
}

/// A piece of a text, highlighted or not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchTextPart {
    pub text: String,
    pub highlighted: bool,
    /// Char offset of the piece in the whole text.
    pub start: usize,
}

/// `text` cut into plain and highlighted parts at sorted, non-overlapping `ranges`.
pub fn split_search_text(text: &str, ranges: &[Range]) -> Vec<SearchTextPart> {
    let all = chars(text);
    let slice = |start: usize, end: usize| string(&all[start.min(all.len())..end.min(all.len())]);
    let mut parts = Vec::new();
    let mut cursor = 0;
    for range in ranges {
        if range.start > cursor {
            parts.push(SearchTextPart {
                text: slice(cursor, range.start),
                highlighted: false,
                start: cursor,
            });
        }
        parts.push(SearchTextPart {
            text: slice(range.start, range.end),
            highlighted: true,
            start: range.start,
        });
        cursor = range.end;
    }
    if cursor < all.len() || parts.is_empty() {
        parts.push(SearchTextPart {
            text: slice(cursor, all.len()),
            highlighted: false,
            start: cursor,
        });
    }
    parts
}

// ---- snippets ---------------------------------------------------------------------------

/// The longest snippet, in UTF-16 units: the wire schema's `maxLength`.
pub const SNIPPET_LENGTH: usize = 240;
/// Result rows show one line, so the match must sit near the start to be seen.
const SNIPPET_LEAD: usize = 24;

fn utf16_len(c: char) -> usize {
    c.len_utf16()
}

/// Marks, joiners, presentation selectors and skin tones draw on the character before them.
fn is_attached(c: char) -> bool {
    is_mark(c) || matches!(c, '\u{1F3FB}'..='\u{1F3FF}' | '\u{200D}')
}

/// Up to 240 UTF-16 units starting a few words before the match at `match_start` (a char offset),
/// whitespace collapsed, with ellipses where the text was cut. The client finds the highlights
/// again in the result.
pub fn build_search_snippet(text: &str, match_start: usize) -> String {
    let text = chars(text);
    let mut start = match_start.saturating_sub(SNIPPET_LEAD).min(text.len());
    let word_start = text[start..match_start.min(text.len())]
        .iter()
        .position(|c| c.is_whitespace());
    if start > 0
        && let Some(word_start) = word_start
    {
        start += word_start + 1;
    }
    // Cut between characters, not before a detached mark.
    while start < match_start.min(text.len()) && is_attached(text[start]) {
        start += 1;
    }
    // Collapsing whitespace shortens the text, so read more of it.
    let raw_end = text.len().min(start + SNIPPET_LENGTH * 2);
    // Emphasis and code marks do not show in a thread either.
    let mut shown = String::new();
    let mut previous_space = true;
    let mut index = start;
    while index < raw_end {
        let c = text[index];
        if c == '`' || (c == '*' && text.get(index + 1) == Some(&'*') && index + 1 < raw_end) {
            index += if c == '*' { 2 } else { 1 };
            continue;
        }
        if c.is_whitespace() {
            if !previous_space {
                shown.push(' ');
            }
            previous_space = true;
        } else {
            shown.push(c);
            previous_space = false;
        }
        index += 1;
    }
    let shown: Vec<char> = shown.trim_end().chars().collect();
    let mut end = 0;
    let mut units = 0;
    while end < shown.len() && units + utf16_len(shown[end]) <= SNIPPET_LENGTH - 2 {
        units += utf16_len(shown[end]);
        end += 1;
    }
    let cut = end < shown.len() || raw_end < text.len();
    format!(
        "{}{}{}",
        if start > 0 { "…" } else { "" },
        string(&shown[..end]),
        if cut { "…" } else { "" }
    )
}

/// Where the query's words sit side by side in `text` as typed, whatever whitespace is between
/// them and ignoring case; `None` for a single word (`messagePhrase`). An exact query also
/// matches inside longer words.
pub fn find_message_phrase(text: &str, query: &str) -> Option<Range> {
    let MessageTokens { words, exact, .. } = message_search_tokens(query);
    let words: Vec<Vec<char>> = words.iter().map(|w| chars(w)).collect();
    let searched: Vec<char> = lowercase(&chars(text))
        .into_iter()
        .map(straight_apostrophe)
        .collect();
    words_together(&searched, &words, exact, 0)
}

/// What to look for in a thread when it is opened from a message hit (`findForMessageMatch`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingFind {
    /// The text to find, as the snippet writes it ("Café" for "cafe").
    pub query: String,
    /// The message the match sits in, when the server said which.
    pub message_id: Option<String>,
}

/// The query that finds `snippet`'s match in the thread: the words together when they are, else
/// the longest word, whole where it can be.
pub fn find_for_message_match(snippet: &str, message_id: Option<&str>, query: &str) -> PendingFind {
    let message_id = message_id.map(str::to_owned);
    let all = chars(snippet);
    let slice = |range: Range| string(&all[range.start..range.end.min(all.len())]);
    let tokens = message_search_tokens(query);
    if tokens.exact
        && let Some(range) = find_search_token_ranges(snippet, query).first()
    {
        return PendingFind {
            query: slice(*range),
            message_id,
        };
    }
    if let Some(range) = find_message_phrase(snippet, query) {
        return PendingFind {
            query: slice(range),
            message_id,
        };
    }
    let word = tokens
        .long
        .iter()
        .fold("", |longest, token| {
            if token.chars().count() > longest.chars().count() {
                token
            } else {
                longest
            }
        })
        .to_owned();
    let word = if word.is_empty() {
        query.to_owned()
    } else {
        word
    };
    let ranges = find_search_token_ranges(snippet, &word);
    // A whole word first, as search ranked it: "Café", not "Cafe" in "Cafeteria".
    let shown = ranges
        .iter()
        .find(|range| !all.get(range.end).copied().is_some_and(is_alphanumeric))
        .or(ranges.first());
    PendingFind {
        query: shown.map_or(word, |range| slice(*range)),
        message_id,
    }
}
