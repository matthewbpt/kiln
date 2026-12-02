//! Character classes and folding, as `packages/shared/src/paletteSearch.ts` defines them.
//!
//! Everything works on `char` slices, and offsets are char offsets. Upstream counts UTF-16
//! units, which agree below U+10000 (the offsets that cross the wire never leave a snippet's
//! own text, so the difference is invisible there).

use unicode_general_category::{GeneralCategory as Gc, get_general_category};
use unicode_normalization::UnicodeNormalization as _;

/// `\p{L}`
pub fn is_letter(c: char) -> bool {
    matches!(
        get_general_category(c),
        Gc::UppercaseLetter
            | Gc::LowercaseLetter
            | Gc::TitlecaseLetter
            | Gc::ModifierLetter
            | Gc::OtherLetter
    )
}

/// `\p{N}`
pub fn is_number(c: char) -> bool {
    matches!(
        get_general_category(c),
        Gc::DecimalNumber | Gc::LetterNumber | Gc::OtherNumber
    )
}

/// `[\p{L}\p{N}]`
pub fn is_alphanumeric(c: char) -> bool {
    is_letter(c) || is_number(c)
}

/// `\p{Ll}`
pub fn is_lowercase(c: char) -> bool {
    get_general_category(c) == Gc::LowercaseLetter
}

/// `\p{Lu}`
pub fn is_uppercase(c: char) -> bool {
    get_general_category(c) == Gc::UppercaseLetter
}

/// `\p{M}`
pub fn is_mark(c: char) -> bool {
    matches!(
        get_general_category(c),
        Gc::NonspacingMark | Gc::SpacingMark | Gc::EnclosingMark
    )
}

/// `\p{So}`: emoji and other symbols can be searched for, so they start words too.
pub fn is_symbol(c: char) -> bool {
    get_general_category(c) == Gc::OtherSymbol
}

/// A vowel sign or accent; variation selectors follow emoji ("⚠️"), not letters.
pub fn is_letter_mark(c: char) -> bool {
    let variation = matches!(c, '\u{FE00}'..='\u{FE0F}' | '\u{E0100}'..='\u{E01EF}');
    !variation
        && matches!(
            get_general_category(c),
            Gc::NonspacingMark | Gc::SpacingMark
        )
}

/// Thai, Lao, Myanmar and Khmer have no spaces, so a letter after a mark stays their only word
/// start.
pub fn is_spaceless(c: char) -> bool {
    matches!(c, '\u{0E00}'..='\u{0EFF}' | '\u{1000}'..='\u{109F}' | '\u{1780}'..='\u{17FF}')
}

/// Chinese and Japanese text has no spaces, so each ideograph or kana starts a word.
pub fn is_cjk(c: char) -> bool {
    matches!(
        c,
        '\u{3040}'..='\u{30FF}' | '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}'
    )
}

/// Two Chinese, Japanese, or Korean characters already make a common word.
pub fn has_cjk_word(token: &str) -> bool {
    token
        .chars()
        .any(|c| is_cjk(c) || matches!(c, '\u{AC00}'..='\u{D7AF}'))
}

pub fn has_non_ascii(text: &str) -> bool {
    text.chars().any(|c| !c.is_ascii())
}

/// A typed straight apostrophe finds a curly one: iOS keyboards type "’".
pub fn straight_apostrophe(c: char) -> char {
    if matches!(c, '\u{2018}' | '\u{2019}') {
        '\''
    } else {
        c
    }
}

/// One char lowercased, or itself when lowercasing would change its length.
fn lower_one(c: char) -> char {
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(only), None) => only,
        _ => c,
    }
}

/// `foldCharacter`: NFKD, marks dropped, lowercased, final sigma and curly apostrophes folded.
fn fold_char(c: char) -> Option<char> {
    let mut only = None;
    for part in std::iter::once(c).nfkd().filter(|part| !is_mark(*part)) {
        for lower in part.to_lowercase() {
            let lower = if lower == 'ς' { 'σ' } else { lower };
            if only.replace(straight_apostrophe(lower)).is_some() {
                return None;
            }
        }
    }
    only
}

/// `text` with case and accents folded one char at a time, so offsets and word starts still
/// read from `text` and highlights need no mapping. A letter that folds to more or less than one
/// char ("ß", "ﬁ") stays as it is.
pub fn fold_in_place(text: &[char]) -> Vec<char> {
    text.iter()
        .map(|&c| {
            let folded = if c.is_ascii() {
                c
            } else {
                fold_char(c).unwrap_or(c)
            };
            lower_one(folded)
        })
        .collect()
}

/// `text.toLowerCase()` when that keeps the length (it always does here, per char).
pub fn lowercase(text: &[char]) -> Vec<char> {
    text.iter().map(|&c| lower_one(c)).collect()
}

pub fn chars(text: &str) -> Vec<char> {
    text.chars().collect()
}

pub fn string(chars: &[char]) -> String {
    chars.iter().collect()
}

/// NFC, as the query is normalized before it is split into words.
pub fn nfc(text: &str) -> String {
    text.nfc().collect()
}

/// The folded text with any remaining marks removed (a folded token).
pub fn strip_marks(text: &str) -> String {
    text.chars().filter(|c| !is_mark(*c)).collect()
}

/// `COMBINING_MARKS` removal and `DOT_FROM_LOWERCASED_I`: lowercasing "İ" adds a dot.
pub fn without_dot_after_i(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut previous = '\0';
    for c in text.chars() {
        if !(c == '\u{0307}' && previous == 'i') {
            out.push(c);
        }
        previous = c;
    }
    out
}
