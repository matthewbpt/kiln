//! Matching a query against a thread's title, pull requests, branch and project: `matchToken`,
//! `matchSearchFields` and `scoreThreadSearch` of `packages/shared/src/paletteSearch.ts`. The
//! "why did this row match" hints are not ported.

use regex::Regex;

use crate::message::{Range, SearchField, fold_search_field, merge_ranges};
use crate::opens::{PICK_PREFIX_MIN_LENGTH, ThreadOpens, active_pick, picked_query, usage_boost};
use crate::unicode::{chars, is_alphanumeric, is_letter, is_number, is_symbol};

const WHOLE_WORD: f64 = 1.0;
/// The bonus for a field equal to the whole query lifts a whole word to this.
pub const WHOLE_NAME: f64 = 1.5;
const MID_WORD: f64 = 0.3;
const TYPO: f64 = 0.45;
/// Whole words typed together are exact, so they rank with typos and above mid-word hits.
const JOINED_WORDS: f64 = 0.6;
const REFERENCE_PREFIX_MIN: usize = 8;
/// Branch prefix of the app's own worktrees (`WORKTREE_BRANCH_PREFIX`).
const WORKTREE_BRANCH_PREFIX: &str = "t3";

const FILLER_WORDS: [&str; 10] = [
    "a", "an", "and", "for", "in", "of", "on", "the", "to", "with",
];

fn is_filler(token: &str) -> bool {
    FILLER_WORDS.contains(&token)
}

struct TokenMatch {
    score: f64,
    start: usize,
    end: usize,
    /// Separate ranges, for words typed together.
    letters: Option<Vec<Range>>,
}

fn word_end(field: &SearchField, index: usize) -> usize {
    let mut end = index + 1;
    while end < field.text.len() && !field.word_starts[end] && is_alphanumeric(field.text[end]) {
        end += 1;
    }
    end
}

/// One substitution, insertion, deletion, or swap of neighbours; with `swap_only`, only a swap.
fn within_one_edit(left: &[char], right: &[char], swap_only: bool) -> bool {
    if left.len().abs_diff(right.len()) > usize::from(!swap_only) {
        return false;
    }
    let index = left.iter().zip(right).take_while(|(a, b)| a == b).count();
    let (rest_left, rest_right) = (&left[index..], &right[index..]);
    let swapped = rest_left.len() > 1
        && rest_right.len() > 1
        && rest_left[0] == rest_right[1]
        && rest_left[1] == rest_right[0]
        && rest_left[2..] == rest_right[2..];
    if swap_only {
        return swapped;
    }
    let tail = |s: &[char]| s.get(1..).map(<[char]>::to_vec).unwrap_or_default();
    swapped
        || rest_left == rest_right
        || tail(rest_left) == tail(rest_right)
        || tail(rest_left) == rest_right
        || rest_left == tail(rest_right).as_slice()
}

fn find_from(text: &[char], token: &[char], from: usize) -> Option<usize> {
    if token.is_empty() || from + token.len() > text.len() {
        return None;
    }
    (from..=text.len() - token.len()).find(|&i| text[i..i + token.len()] == *token)
}

/// Short words followed by a short prefix are noise inside a title ("inth" in "in thread").
/// Allow them at its start ("t3co"), before three letters ("gomod"), or a whole word ("vscode").
fn match_joined_words(field: &SearchField, token: &[char]) -> Option<TokenMatch> {
    let mut search = 0;
    while let Some(start) = find_from(&field.text, &token[..1], search) {
        search = start + 1;
        if !field.word_starts[start] {
            continue;
        }
        let mut runs: Vec<Range> = Vec::new();
        let mut at = start;
        let mut rest: &[char] = token;
        while !rest.is_empty() && at < field.text.len() {
            let end = word_end(field, at);
            if rest.len() <= end - at && field.text[at..].starts_with(rest) {
                runs.push(Range::new(at, at + rest.len()));
                rest = &[];
            } else if rest.starts_with(&field.text[at..end]) {
                runs.push(Range::new(at, end));
                rest = &rest[end - at..];
                at = end;
                while at < field.text.len() && !field.word_starts[at] {
                    at += 1;
                }
            } else {
                break;
            }
        }
        let Some(&last) = runs.last() else { continue };
        if !rest.is_empty() || runs.len() < 2 {
            continue;
        }
        let first_word_start = field.word_starts.iter().position(|&w| w);
        if last.end == word_end(field, last.start)
            || last.end - last.start >= 3
            || Some(start) == first_word_start
            || runs[..runs.len() - 1].iter().all(|r| r.end - r.start >= 3)
        {
            return Some(TokenMatch {
                score: JOINED_WORDS,
                start,
                end: last.end,
                letters: Some(runs),
            });
        }
    }
    None
}

/// Mid-word hits need four or more characters and `mid_word`, so "del" does not find "model".
/// Typos preserve the first letter except for swaps; short tokens allow fewer edits to limit
/// noise. Numbers never match with a typo because different pull request numbers must stay
/// distinct.
fn match_token(
    field: &SearchField,
    token: &[char],
    typos: bool,
    is_primary: bool,
    mid_word: bool,
) -> Option<TokenMatch> {
    if token.is_empty() {
        return None;
    }
    let mut best: Option<TokenMatch> = None;
    let own_boundary = !is_alphanumeric(token[0]) && !is_symbol(token[0]);
    let mut from = 0;
    while let Some(index) = find_from(&field.text, token, from) {
        from = index + 1;
        // A token that opens with punctuation (".ts") brings its own boundary, as in messages.
        if field.word_starts[index] || own_boundary {
            // Whole when the match ends where a word ends: "t3c" is a prefix of "t3code".
            let end = index + token.len();
            let whole = end >= field.text.len()
                || field.word_starts[end]
                || !is_alphanumeric(field.text[end]);
            let mut run_end = end;
            while run_end < field.text.len() && is_alphanumeric(field.text[run_end]) {
                run_end += 1;
            }
            let score = if whole {
                WHOLE_WORD
            } else {
                0.7 + 0.2 * token.len() as f64 / (run_end - index) as f64
            };
            if best.as_ref().is_none_or(|b| score > b.score) {
                best = Some(TokenMatch {
                    score,
                    start: index,
                    end: index + token.len(),
                    letters: None,
                });
            }
            if score == WHOLE_WORD {
                return best;
            }
        } else if mid_word && token.len() >= 4 && best.is_none() {
            best = Some(TokenMatch {
                score: MID_WORD,
                start: index,
                end: index + token.len(),
                letters: None,
            });
        }
    }
    // Joined words are exact, so they count without the typo pass.
    if best.as_ref().is_none_or(|b| b.score <= MID_WORD)
        && is_primary
        && let Some(joined) = match_joined_words(field, token)
    {
        return Some(joined);
    }
    if best.as_ref().is_some_and(|b| b.score > MID_WORD) || !typos || token.len() < 3 {
        return best;
    }
    // Numbers skip typos to keep pull requests distinct. Words with digits ("t3code") do not.
    if token.iter().any(|&c| is_letter(c)) {
        for index in 0..field.text.len() {
            if !field.word_starts[index] {
                continue;
            }
            // People rarely mistype the first letter, so a typo keeps it, unless it swaps the
            // first two of a longer word.
            let first = field.text[index];
            let first_letter_kept = first == token[0]
                || (token.len() > 3
                    && first == token[1]
                    && field.text.get(index + 1) == Some(&token[0]));
            if !first_letter_kept {
                continue;
            }
            // The whole run, across camelCase joins: "githbu" is "GitHub".
            let mut run_end = index + 1;
            while run_end < field.text.len() && is_alphanumeric(field.text[run_end]) {
                run_end += 1;
            }
            let word = &field.text[index..run_end];
            let short = token.len() <= 4;
            let lengths: Vec<usize> = if short {
                vec![token.len(), token.len() + 1]
            } else {
                vec![token.len(), token.len() - 1, token.len() + 1]
            };
            for length in lengths {
                if length > word.len() {
                    continue;
                }
                if within_one_edit(token, &word[..length], short && length == token.len()) {
                    return Some(TokenMatch {
                        score: TYPO,
                        start: index,
                        end: index + length,
                        letters: None,
                    });
                }
            }
        }
    }
    best
}

struct WeightedField {
    field: SearchField,
    weight: f64,
    /// Where the thread lives (project, environment): it helps a match, but a word start there
    /// does not make the match strong.
    context: bool,
    /// A token of four or more letters may match inside a word here (thread titles only).
    mid_word: bool,
}

impl WeightedField {
    fn new(value: &str, weight: f64) -> Self {
        Self {
            field: fold_search_field(&chars(value)),
            weight,
            context: false,
            mid_word: false,
        }
    }
}

struct FieldsMatch {
    /// Roughly 0.3 (inside a word) to 1.5 (exact title).
    quality: f64,
    /// Every non-filler token has three or more characters and matched a whole word at full
    /// weight.
    whole_words: bool,
    /// Every token matched at a word start, without a typo.
    strong: bool,
    primary_ranges: Vec<Range>,
}

fn exact_phrase(normalized: &str) -> Option<&str> {
    let inner = normalized.strip_prefix('"')?.strip_suffix('"')?;
    (normalized.chars().count() > 2).then_some(inner)
}

/// Where `words` sit side by side in `field` as whole words, whatever whitespace is between.
fn find_whole_phrase(field: &SearchField, words: &[Vec<char>]) -> Option<Range> {
    let text = &field.text;
    let first = &words[0];
    let own_boundary = !is_alphanumeric(first[0]) && !is_symbol(first[0]);
    let mut from = 0;
    while let Some(start) = find_from(text, first, from) {
        from = start + 1;
        if !field.word_starts[start] && !own_boundary {
            continue;
        }
        let mut end = Some(start + first.len());
        for word in &words[1..] {
            let Some(at) = end else { break };
            let mut next = at;
            while next < text.len() && text[next].is_whitespace() {
                next += 1;
            }
            end = (next > at && text[next..].starts_with(word)).then_some(next + word.len());
        }
        let Some(end) = end else { continue };
        if end >= text.len() || field.word_starts[end] || !is_alphanumeric(text[end]) {
            return Some(Range::new(start, end));
        }
    }
    None
}

/// An exact query: one field must hold its words together as typed, as whole words.
fn match_exact_phrase(phrase: &str, fields: &[WeightedField]) -> Option<FieldsMatch> {
    let words: Vec<Vec<char>> = phrase
        .split(' ')
        .filter(|w| !w.is_empty())
        .map(chars)
        .collect();
    if words.is_empty() {
        return None;
    }
    let mut best = 0.0f64;
    let mut primary_range = None;
    for (position, weighted) in fields.iter().enumerate() {
        if weighted.field.text.is_empty() {
            continue;
        }
        let Some(range) = find_whole_phrase(&weighted.field, &words) else {
            continue;
        };
        best = best.max(weighted.weight);
        if position == 0 {
            primary_range = Some(range);
        }
    }
    if best == 0.0 {
        return None;
    }
    let whole_name =
        primary_range.is_some_and(|r| r.start == 0 && r.end == fields[0].field.text.len());
    let bonus = if whole_name {
        WHOLE_NAME - WHOLE_WORD
    } else if primary_range.is_some() && words.len() > 1 {
        0.25
    } else {
        0.0
    };
    Some(FieldsMatch {
        quality: best + bonus,
        whole_words: best >= WHOLE_WORD,
        strong: true,
        primary_ranges: primary_range.into_iter().collect(),
    })
}

/// Every query token must match some field. Quality is the mean of each token's best weighted
/// match, plus a bonus when the first field holds the whole query as a phrase or equals it.
fn match_search_fields(
    normalized: &str,
    fields: &[WeightedField],
    typos: bool,
) -> Option<FieldsMatch> {
    if normalized.is_empty() {
        return None;
    }
    if let Some(phrase) = exact_phrase(normalized) {
        return match_exact_phrase(phrase, fields);
    }
    let primary = fields.first().filter(|f| !f.field.text.is_empty());
    let tokens: Vec<&str> = normalized.split(' ').filter(|t| !t.is_empty()).collect();
    if tokens.is_empty() {
        return None;
    }
    // A phrase-style query carries filler words a name may leave out; they count where they
    // match but are not required.
    let filler_optional = tokens.iter().any(|t| !is_filler(t));
    let mut primary_ranges = Vec::new();
    let (mut total, mut counted) = (0.0, 0usize);
    let (mut not_whole, mut strong) = (false, true);
    for token in tokens.iter().copied() {
        let token_chars = chars(token);
        let mut best = 0.0f64;
        let mut best_primary: Option<TokenMatch> = None;
        let mut at_word_start = false;
        for (index, weighted) in fields.iter().enumerate() {
            if weighted.field.text.is_empty() {
                continue;
            }
            let is_primary = index == 0;
            if best >= weighted.weight && !is_primary && at_word_start {
                continue;
            }
            let Some(found) = match_token(
                &weighted.field,
                &token_chars,
                typos,
                is_primary,
                weighted.mid_word,
            ) else {
                continue;
            };
            if is_primary {
                best_primary = Some(TokenMatch {
                    score: found.score,
                    start: found.start,
                    end: found.end,
                    letters: found.letters.clone(),
                });
            }
            if found.score >= 0.7 && !weighted.context {
                at_word_start = true;
            }
            if found.score * weighted.weight > best {
                best = found.score * weighted.weight;
            }
        }
        if best == 0.0 {
            if filler_optional && is_filler(token) {
                continue;
            }
            return None;
        }
        strong &= at_word_start;
        if let Some(found) = best_primary {
            match found.letters {
                Some(letters) => primary_ranges.extend(letters),
                None => primary_ranges.push(Range::new(found.start, found.end)),
            }
        }
        total += best;
        counted += 1;
        // Optional filler never decides the whole-word tier.
        if is_filler(token) {
            not_whole |= !filler_optional;
        } else {
            not_whole |= token.chars().count() < PICK_PREFIX_MIN_LENGTH || best < WHOLE_WORD;
        }
    }
    let mut quality = total / counted as f64;
    if let Some(primary) = primary {
        let primary_text: String = primary.field.text.iter().collect();
        if primary_text == normalized {
            quality += WHOLE_NAME - WHOLE_WORD;
        } else if tokens.len() > 1 && primary_text.contains(normalized) {
            quality += 0.25;
        }
    }
    Some(FieldsMatch {
        quality,
        whole_words: !not_whole,
        strong,
        primary_ranges: merge_ranges(&primary_ranges),
    })
}

// ---- threads ----------------------------------------------------------------------------

/// A pull request a thread links, as search sees it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchPullRequest {
    pub number: u64,
    pub title: Option<String>,
    /// Values such as URLs, matched only by the whole query.
    pub references: Vec<String>,
}

/// What a thread is ranked by.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ThreadSearchSubject {
    /// Matched only by the whole query, like references.
    pub id: Option<String>,
    pub title: String,
    pub branch: Option<String>,
    pub project_title: Option<String>,
    /// Only set with two or more environments; it tells same-named threads apart.
    pub environment_label: Option<String>,
    pub pull_requests: Vec<SearchPullRequest>,
    /// Latest user activity, in epoch ms.
    pub activity_at: Option<f64>,
    pub opens: Option<ThreadOpens>,
}

/// A thread's score for a query.
#[derive(Clone, Debug, PartialEq)]
pub struct ThreadSearchMatch {
    /// Match quality times use; what results sort by.
    pub score: f64,
    /// Match quality alone.
    pub quality: f64,
    pub whole_words: bool,
    /// Every token matched at a word start.
    pub strong: bool,
    /// Matched ranges in the title (char offsets).
    pub ranges: Vec<Range>,
    /// When the thread was picked for this query, while that pick lasts.
    pub picked_at: Option<f64>,
    /// Picked for exactly this query, before newer picks for longer ones.
    pub picked_exactly: bool,
    /// Below the whole-name class.
    pub group_quality: f64,
}

fn worktree_prefix_pattern() -> Regex {
    Regex::new(&format!(
        "^(?:(?:{WORKTREE_BRANCH_PREFIX}|t3code)/(\\S)|{WORKTREE_BRANCH_PREFIX}-([0-9a-f]{{8}})$)"
    ))
    .expect("static pattern")
}

fn strip_worktree_prefix(text: &str) -> String {
    worktree_prefix_pattern().replace(text, "$1$2").into_owned()
}

fn searchable_branch(branch: Option<&str>) -> Option<String> {
    branch.filter(|b| !b.is_empty()).map(strip_worktree_prefix)
}

fn thread_fields(thread: &ThreadSearchSubject) -> Vec<WeightedField> {
    let mut fields = vec![WeightedField {
        mid_word: true,
        ..WeightedField::new(&thread.title, 1.0)
    }];
    for pull_request in &thread.pull_requests {
        fields.push(WeightedField::new(
            &format!("#{}", pull_request.number),
            1.0,
        ));
        if let Some(title) = pull_request.title.as_deref().filter(|t| !t.is_empty()) {
            fields.push(WeightedField::new(title, 0.5));
        }
    }
    if let Some(branch) = searchable_branch(thread.branch.as_deref()) {
        fields.push(WeightedField::new(&branch, 0.6));
    }
    for context in [&thread.project_title, &thread.environment_label]
        .into_iter()
        .flatten()
        .filter(|c| !c.is_empty())
    {
        fields.push(WeightedField {
            context: true,
            ..WeightedField::new(context, 0.25)
        });
    }
    fields
}

/// Strips pull request prefixes and the worktree prefix so queries match the stored fields.
fn thread_field_query(normalized: &str) -> String {
    let phrase = exact_phrase(normalized);
    let base = phrase.unwrap_or(normalized);
    let pr = Regex::new(r"^(?:pr|pull request|pull)\s*(#?\d)").expect("static pattern");
    let hash = Regex::new(r"^#\s*").expect("static pattern");
    let flat = Regex::new(&format!(
        "(^| ){WORKTREE_BRANCH_PREFIX}-([0-9a-f]{{1,8}})( |$)"
    ))
    .expect("static pattern");
    let mut stripped = pr.replace(base, "$1").into_owned();
    stripped = hash.replace(&stripped, "").into_owned();
    stripped = strip_worktree_prefix(&stripped);
    // The flat prefix anywhere in a query, while its hex is still being typed.
    loop {
        let next = flat.replace_all(&stripped, "$1$2$3").into_owned();
        if next == stripped {
            break;
        }
        stripped = next;
    }
    if phrase.is_none() || stripped.is_empty() {
        stripped
    } else {
        format!("\"{stripped}\"")
    }
}

/// A number is never cut short: ".../pull/2288" is not pull request 22889.
fn not_cut(text: &[char], end: usize) -> bool {
    !text.get(end).is_some_and(|&c| is_number(c))
}

/// IDs and URLs have many word starts, so field matching would let short queries hit every
/// thread. Require a long prefix, or any long part containing a digit.
fn match_reference(normalized: &str, thread: &ThreadSearchSubject) -> bool {
    let query = chars(normalized);
    if query.len() < REFERENCE_PREFIX_MIN {
        return false;
    }
    let anywhere = query.iter().any(|&c| is_number(c));
    let matches = |reference: &str| {
        let folded = chars(&reference.to_lowercase());
        let at = find_from(&folded, &query, 0);
        if anywhere {
            at.is_some_and(|at| not_cut(&folded, at + query.len()))
                || (query.starts_with(&folded) && not_cut(&query, folded.len()))
        } else {
            at == Some(0)
        }
    };
    thread.id.as_deref().is_some_and(matches)
        || thread
            .pull_requests
            .iter()
            .any(|pr| pr.references.iter().any(|r| matches(r)))
}

/// Scores a thread for a normalized query (see [`crate::fold_search_query`]), or `None` when it
/// does not match. Titles and pull request numbers count fully, pull request titles and
/// branches less, project and environment names least.
pub fn score_thread_search(
    normalized: &str,
    thread: &ThreadSearchSubject,
    now: f64,
    typos: bool,
    picks: bool,
) -> Option<ThreadSearchMatch> {
    let fields = thread_fields(thread);
    let field_query = thread_field_query(normalized);
    let matched = match_search_fields(&field_query, &fields, typos);
    let m = match matched {
        Some(m) => m,
        None => {
            let phrase = exact_phrase(normalized).unwrap_or(normalized);
            if !match_reference(phrase, thread) {
                return None;
            }
            FieldsMatch {
                quality: 0.6,
                whole_words: false,
                strong: true,
                primary_ranges: Vec::new(),
            }
        }
    };
    let pick = picks
        .then(|| active_pick(thread.opens.as_ref(), normalized, now))
        .flatten();
    let picked_exactly = pick
        .as_ref()
        .is_some_and(|pick| pick.query == picked_query(normalized));
    Some(ThreadSearchMatch {
        score: m.quality * usage_boost(thread.activity_at, thread.opens.as_ref(), now),
        quality: m.quality,
        whole_words: m.whole_words,
        strong: m.strong,
        ranges: m.primary_ranges,
        picked_at: pick.map(|p| p.at),
        picked_exactly,
        group_quality: m.quality.min(WHOLE_NAME - 0.01),
    })
}

/// Whether the thread matches the query by title, branch, pull request or project at all.
pub fn matches_title(normalized: &str, thread: &ThreadSearchSubject, now: f64) -> bool {
    score_thread_search(normalized, thread, now, false, false).is_some()
}

fn match_class(quality: f64) -> u8 {
    if quality >= WHOLE_NAME {
        3
    } else if quality >= 0.7 {
        2
    } else if quality >= 0.4 {
        1
    } else {
        0
    }
}

/// A thread that matched, with where it was in the input.
#[derive(Clone, Debug, PartialEq)]
pub struct RankedThread {
    pub index: usize,
    pub matched: ThreadSearchMatch,
}

/// Ranks threads for a query: by match class, then picks, then whole words, then score. Typos
/// are tried only when nothing matches strongly, as they add noise beside real matches.
pub fn rank_threads(
    subjects: &[ThreadSearchSubject],
    query: &str,
    now: f64,
    picks: bool,
) -> Vec<RankedThread> {
    let normalized = crate::fold_search_query(query);
    let rank = |typos: bool| -> Vec<RankedThread> {
        subjects
            .iter()
            .enumerate()
            .filter_map(|(index, subject)| {
                score_thread_search(&normalized, subject, now, typos, picks)
                    .map(|matched| RankedThread { index, matched })
            })
            .collect()
    };
    let mut ranked = rank(false);
    if !ranked.iter().any(|r| r.matched.strong) {
        ranked = rank(true);
    }
    let word_match = |m: &ThreadSearchMatch| match_class(m.quality).min(2);
    let exact_pick_at = |m: &ThreadSearchMatch| {
        if m.picked_exactly {
            m.picked_at.unwrap_or(0.0)
        } else {
            0.0
        }
    };
    let whole_word = |m: &ThreadSearchMatch| m.whole_words;
    ranked.sort_by(|left, right| {
        let (l, r) = (&left.matched, &right.matched);
        word_match(r)
            .cmp(&word_match(l))
            .then(exact_pick_at(r).total_cmp(&exact_pick_at(l)))
            .then(match_class(r.quality).cmp(&match_class(l.quality)))
            .then(
                r.picked_at
                    .unwrap_or(0.0)
                    .total_cmp(&l.picked_at.unwrap_or(0.0)),
            )
            .then(whole_word(r).cmp(&whole_word(l)))
            .then(r.score.total_cmp(&l.score))
    });
    ranked
}
