//! The composer's suggestion popup, as T3 has it (`composer-logic.ts` `detectComposerTrigger`,
//! `composerTrigger.ts` `serializeComposerFileLink`, `composerSlashCommandSearch.ts`,
//! `searchRanking.ts`):
//!
//! - `@query` lists files and folders of the thread's workspace (`projects.searchEntries`);
//!   picking one puts `[name](path) ` in the message, which the composer draws as an inline chip;
//! - `/query` lists T3's built-in commands, the provider's slash commands and its skills;
//! - `$query` lists the provider's skills.
//!
//! This is the pure part: finding the trigger under the cursor, ranking, and what a pick writes.
//! The popup's state and the search requests live in [`super::AppState`]; drawing is in
//! `ui/composer_menu.rs`.

use std::ops::Range;

/// What the word under the cursor asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriggerKind {
    /// `@query`: a file or folder.
    Path,
    /// `/query`: a command or skill.
    Slash,
    /// `$query`: a skill.
    Skill,
}

/// The word the cursor ends, when it is a trigger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trigger {
    pub kind: TriggerKind,
    /// What was typed after the trigger character.
    pub query: String,
    /// The whole word, trigger character included, as byte offsets into the message.
    pub range: Range<usize>,
}

/// `detectComposerTrigger`: the word that ends at `cursor` (a byte offset), if it starts with
/// `@`, `/` or `$`.
pub fn detect_trigger(text: &str, cursor: usize) -> Option<Trigger> {
    let cursor = floor_char_boundary(text, cursor.min(text.len()));
    let start = text[..cursor]
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(i, c)| i + c.len_utf8());
    let word = &text[start..cursor];
    let first = word.chars().next()?;
    let query = &word[first.len_utf8()..];
    let kind = match first {
        '/' => {
            if is_path_word(text, start, cursor) {
                return None;
            }
            TriggerKind::Slash
        }
        '@' => TriggerKind::Path,
        c if is_currency_symbol(c) => {
            if is_currency_amount(query) {
                return None;
            }
            TriggerKind::Skill
        }
        _ => return None,
    };
    Some(Trigger {
        kind,
        query: query.to_owned(),
        range: start..cursor,
    })
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// `isPathWord`: a second `/` or `\` anywhere in the word makes it a path, so `/src/a.ts` is
/// not a command.
fn is_path_word(text: &str, start: usize, cursor: usize) -> bool {
    let end = text[cursor..]
        .find(char::is_whitespace)
        .map_or(text.len(), |i| cursor + i);
    // The first character is the `/` itself.
    text[start + 1..end].contains(['/', '\\'])
}

/// Unicode currency symbols (`\p{Sc}`) skills are written with: `$` in practice.
fn is_currency_symbol(c: char) -> bool {
    matches!(
        c,
        '$' | '¢'
            | '£'
            | '¤'
            | '¥'
            | '€'
            | '₹'
            | '₽'
            | '₩'
            | '₪'
            | '₺'
            | '₿'
            | '฿'
            | '₫'
            | '₴'
            | '₱'
    )
}

/// `isCurrencyAmountQuery`: `$5`, `€9.99` and `$10k` are money, not skills. Matches
/// `^\.?[0-9][0-9,._]*(?:[kKmMbBtT]|[eE][0-9]+)?[.,;:!?)]*$`.
fn is_currency_amount(query: &str) -> bool {
    let rest = query.strip_prefix('.').unwrap_or(query);
    let mut chars = rest.chars().peekable();
    if !chars.next().is_some_and(|c| c.is_ascii_digit()) {
        return false;
    }
    while chars
        .next_if(|c| c.is_ascii_digit() || matches!(c, ',' | '.' | '_'))
        .is_some()
    {}
    match chars.peek() {
        Some('k' | 'K' | 'm' | 'M' | 'b' | 'B' | 't' | 'T') => {
            chars.next();
        }
        Some('e' | 'E') => {
            chars.next();
            if !chars.next().is_some_and(|c| c.is_ascii_digit()) {
                return false;
            }
            while chars.next_if(char::is_ascii_digit).is_some() {}
        }
        _ => {}
    }
    chars.all(|c| matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | ')'))
}

/// Replaces `range` of `text`. Returns the new text and where the cursor goes (after the
/// replacement).
pub fn replace_range(text: &str, range: Range<usize>, replacement: &str) -> (String, usize) {
    let mut out = String::with_capacity(text.len() + replacement.len());
    out.push_str(&text[..range.start]);
    out.push_str(replacement);
    out.push_str(&text[range.end..]);
    (out, range.start + replacement.len())
}

/// A replacement that ends in a space swallows one space already after the range, so inserting
/// `@file ` before existing text does not leave two (`extendReplacementRangeForTrailingSpace`).
pub fn extend_for_trailing_space(
    text: &str,
    range: Range<usize>,
    replacement: &str,
) -> Range<usize> {
    if replacement.ends_with(' ') && text[range.end..].starts_with(' ') {
        range.start..range.end + 1
    } else {
        range
    }
}

// ---- file mentions ------------------------------------------------------------------------

/// A mention appended to a draft: the new text and the byte range of the link in it.
#[derive(Clone, Debug, PartialEq)]
pub struct AppendedMention {
    pub text: String,
    pub mention: Range<usize>,
}

/// "Add to chat": the draft with `path`'s mention at the end, a space before it unless the draft
/// is empty or ends in whitespace, and a space after.
pub fn append_mention(draft: &str, path: &str) -> AppendedMention {
    let link = serialize_file_link(path);
    let mut text = draft.to_owned();
    if !text.is_empty() && !text.ends_with(char::is_whitespace) {
        text.push(' ');
    }
    let start = text.len();
    text.push_str(&link);
    let mention = start..text.len();
    text.push(' ');
    AppendedMention { text, mention }
}

/// The file name a mention is drawn with.
pub fn basename(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['/', '\\']);
    trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed)
}

/// `serializeComposerFileLink`: the markdown link a picked file becomes in the message,
/// `[name](path)`, the label escaped and the destination percent-encoded the way `encodeURI`
/// does, plus the characters markdown would read as syntax.
pub fn serialize_file_link(path: &str) -> String {
    let label = escape_link_label(basename(path));
    let destination = encode_link_destination(path);
    if needs_dot_slash(path) {
        format!("[{label}](./{destination})")
    } else {
        format!("[{label}]({destination})")
    }
}

fn escape_link_label(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    for c in label.chars() {
        match c {
            '[' => out.push_str("&#91;"),
            ']' => out.push_str("&#93;"),
            '\\' | '*' | '_' | '~' | '&' => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}

/// JavaScript's `encodeURI` (everything but its unreserved and reserved sets), then the
/// characters a markdown destination or a link-sensitive path needs escaped as well.
fn encode_link_destination(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        match c {
            c if c.is_ascii_alphanumeric() => out.push(c),
            '-' | '_' | '.' | '!' | '~' | '*' | '\'' | ';' | '/' | ':' | '@' | '&' | '=' | '+'
            | '$' | ',' => out.push(c),
            // `encodeURI` keeps these; the composer escapes them anyway.
            '(' => out.push_str("%28"),
            ')' => out.push_str("%29"),
            '#' => out.push_str("%23"),
            '?' => out.push_str("%3F"),
            '\\' => out.push_str("%5C"),
            c => {
                let mut buf = [0u8; 4];
                for byte in c.encode_utf8(&mut buf).bytes() {
                    out.push_str(&format!("%{byte:02X}"));
                }
            }
        }
    }
    // `&` is the one of encodeURI's reserved characters the composer also escapes.
    out.replace('&', "%26")
}

/// A relative path gets `./` when a markdown reader would take its start for a URI scheme
/// (`reports:final.md`), or when it is a bare name without a recognisable extension.
fn needs_dot_slash(path: &str) -> bool {
    if path.is_empty() || path.starts_with(['/', '\\']) {
        return false;
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        return false; // a drive path
    }
    if has_uri_scheme(path) {
        return true;
    }
    if !path.contains('/') {
        const EXTENSIONLESS: &[&str] = &[
            "Makefile",
            "makefile",
            "GNUmakefile",
            "Dockerfile",
            "Containerfile",
            "Justfile",
            "justfile",
            "Rakefile",
            "Gemfile",
            "Procfile",
            "Brewfile",
            "Caddyfile",
            "Vagrantfile",
            "Jenkinsfile",
            "Podfile",
            "Fastfile",
            "BUILD",
            "WORKSPACE",
            "LICENSE",
            "LICENCE",
            "COPYING",
            "NOTICE",
            "AUTHORS",
            "CONTRIBUTORS",
            "CHANGELOG",
            "README",
            "CODEOWNERS",
        ];
        let has_extension = path
            .rsplit_once('.')
            .is_some_and(|(stem, ext)| !stem.is_empty() && !ext.is_empty());
        return !has_extension && !EXTENSIONLESS.contains(&path);
    }
    false
}

fn has_uri_scheme(path: &str) -> bool {
    let mut chars = path.chars();
    if !chars.next().is_some_and(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    for c in chars {
        match c {
            ':' => return true,
            c if c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-') => {}
            _ => return false,
        }
    }
    false
}

/// One mention in a message: a `[name](path)` markdown link the composer drew as a chip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mention {
    /// The whole link, as it sits in the message.
    pub range: Range<usize>,
    /// The file it names.
    pub path: String,
}

/// `collectMentionTokens`, the file-link half: links such as `[a.rs](src/a.rs)` that sit at the
/// start of the message or after whitespace and before whitespace (or the end), whose label is
/// the file's name. Anything else is ordinary text.
pub fn find_mentions(text: &str) -> Vec<Mention> {
    let mut found = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'['
            && (i == 0 || text[..i].ends_with(char::is_whitespace))
            && let Some(mention) = parse_link_at(text, i)
        {
            i = mention.range.end;
            found.push(mention);
            continue;
        }
        i += 1;
    }
    found
}

/// A sent message as the transcript shows it: each file mention reduced to the file's name
/// (T3's `composerFileLinksToPlainText`), with where the names are, so they can be marked.
pub fn mentions_as_names(text: &str) -> (String, Vec<Range<usize>>) {
    let mut out = String::with_capacity(text.len());
    let mut marks = Vec::new();
    let mut cursor = 0;
    // Excerpts and quoted responses read as their labels, as a mention reads as its
    // file's name.
    let mut names: Vec<(Range<usize>, String)> = find_mentions(text)
        .into_iter()
        .map(|m| (m.range.clone(), basename(&m.path).to_owned()))
        .chain(
            super::composer_context::excerpt_links(text)
                .into_iter()
                .map(|l| (l.range, l.label)),
        )
        .chain(
            kiln_protocol::assistant_citation::collect(text)
                .into_iter()
                .map(|quote| (quote.range, format!("“{}”", quote.citation.label().trim()))),
        )
        .collect();
    names.sort_by_key(|(range, _)| range.start);
    for (range, name) in names {
        if range.start < cursor {
            continue;
        }
        out.push_str(&text[cursor..range.start]);
        marks.push(out.len()..out.len() + name.len());
        out.push_str(&name);
        cursor = range.end;
    }
    out.push_str(&text[cursor..]);
    (out, marks)
}

fn parse_link_at(text: &str, start: usize) -> Option<Mention> {
    let rest = &text[start + 1..];
    // The label: up to the first unescaped `]`.
    let mut label = String::new();
    let mut chars = rest.char_indices();
    let mut label_end = None;
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => label.push(chars.next()?.1),
            ']' => {
                label_end = Some(i);
                break;
            }
            '[' => return None,
            c => label.push(c),
        }
    }
    let label_end = label_end?;
    let label = label.replace("&#91;", "[").replace("&#93;", "]");
    let after = &rest[label_end + 1..];
    let destination = after.strip_prefix('(')?;
    let close = destination.find(')')?;
    let encoded = &destination[..close];
    if encoded.is_empty() || encoded.contains(char::is_whitespace) || encoded.starts_with("//") {
        return None;
    }
    let end = start + 1 + label_end + 1 + 1 + close + 1;
    // A mention is followed by whitespace, or ends the message while it is typed.
    if !(end == text.len() || text[end..].starts_with(char::is_whitespace)) {
        return None;
    }
    let decoded = percent_decode(encoded);
    // A scheme only counts before the `./` the composer adds to colon names comes off.
    let drive = decoded.as_bytes().get(1) == Some(&b':');
    if has_uri_scheme(&decoded) && !drive {
        return None;
    }
    let path = decoded
        .strip_prefix("./")
        .filter(|bare| needs_dot_slash(bare))
        .unwrap_or(&decoded)
        .to_owned();
    if path.is_empty() {
        return None;
    }
    if label != basename(&path) {
        return None;
    }
    Some(Mention {
        range: start..end,
        path,
    })
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = text.get(i + 1..i + 3)
            && hex.bytes().all(|b| b.is_ascii_hexdigit())
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}

// ---- ranking ------------------------------------------------------------------------------

/// `scoreSubsequenceMatch`: the characters of `query` in order in `value`; lower is better.
fn score_subsequence(value: &str, query: &str) -> Option<i64> {
    if query.is_empty() {
        return Some(0);
    }
    let value: Vec<char> = value.chars().collect();
    let query: Vec<char> = query.chars().collect();
    let (mut q, mut first, mut previous, mut gap) = (0usize, None::<usize>, None::<usize>, 0i64);
    for (i, c) in value.iter().enumerate() {
        if *c != query[q] {
            continue;
        }
        first.get_or_insert(i);
        if let Some(prev) = previous {
            gap += (i - prev - 1) as i64;
        }
        previous = Some(i);
        q += 1;
        if q == query.len() {
            let first = first.unwrap_or(0);
            let span = (i - first + 1) as i64 - query.len() as i64;
            let length = (value.len() as i64 - query.len() as i64).min(64);
            return Some(first as i64 * 2 + gap * 3 + span + length);
        }
    }
    None
}

/// `scoreQueryMatch`: how well `query` matches `value` (both lowercased); lower is better.
/// `None` when it does not match.
struct Bases {
    exact: i64,
    prefix: Option<i64>,
    boundary: Option<i64>,
    includes: Option<i64>,
    fuzzy: Option<i64>,
    markers: &'static [&'static str],
}

fn score_match(value: &str, query: &str, bases: &Bases) -> Option<i64> {
    if value.is_empty() || query.is_empty() {
        return None;
    }
    let penalty = (value.chars().count() as i64 - query.chars().count() as i64).clamp(0, 64);
    if value == query {
        return Some(bases.exact);
    }
    if let Some(prefix) = bases.prefix
        && value.starts_with(query)
    {
        return Some(prefix + penalty);
    }
    if let Some(boundary) = bases.boundary {
        let at = bases
            .markers
            .iter()
            .filter_map(|m| value.find(&format!("{m}{query}")).map(|i| i + m.len()))
            .min();
        if let Some(at) = at {
            return Some(boundary + at as i64 * 2 + penalty);
        }
    }
    if let Some(includes) = bases.includes
        && let Some(at) = value.find(query)
    {
        return Some(includes + at as i64 * 2 + penalty);
    }
    if let Some(fuzzy) = bases.fuzzy
        && let Some(score) = score_subsequence(value, query)
    {
        return Some(fuzzy + score);
    }
    None
}

// ---- items --------------------------------------------------------------------------------

/// A row of the popup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuItem {
    /// A file or folder of the workspace (`@`).
    Path { path: String, directory: bool },
    /// One of T3's own commands (`/model`).
    BuiltIn {
        command: BuiltInCommand,
        description: String,
    },
    /// A command the provider reported (`/compact`).
    Command {
        name: String,
        description: Option<String>,
        /// What it takes after its name (`<file>`).
        hint: Option<String>,
    },
    /// A skill the provider reported.
    Skill {
        name: String,
        display_name: Option<String>,
        description: Option<String>,
        scope: Option<String>,
    },
    /// A model to switch to (`/model`'s second step).
    Model {
        instance_id: String,
        slug: String,
        name: String,
        provider: String,
        selected: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuiltInCommand {
    /// Switch the thread's model.
    Model,
}

impl BuiltInCommand {
    pub fn name(self) -> &'static str {
        match self {
            Self::Model => "model",
        }
    }
}

impl MenuItem {
    /// The row's title.
    pub fn label(&self) -> String {
        match self {
            Self::Path { path, .. } => basename(path).to_owned(),
            Self::BuiltIn { command, .. } => format!("/{}", command.name()),
            Self::Command { name, .. } => format!("/{name}"),
            Self::Skill {
                name, display_name, ..
            } => format!("/skill:{}", display_name.as_ref().unwrap_or(name)),
            Self::Model { name, .. } => name.clone(),
        }
    }

    /// The grey text after the title.
    pub fn description(&self) -> String {
        match self {
            Self::Path { path, .. } => path
                .rsplit_once('/')
                .map(|(dir, _)| dir.to_owned())
                .unwrap_or_default(),
            Self::BuiltIn { description, .. } => description.clone(),
            Self::Command {
                description, hint, ..
            } => description
                .clone()
                .or_else(|| hint.clone())
                .unwrap_or_else(|| "Run provider command".to_owned()),
            Self::Skill {
                description, scope, ..
            } => description
                .clone()
                .or_else(|| scope.as_ref().map(|s| format!("{s} skill")))
                .unwrap_or_default(),
            Self::Model { provider, .. } => provider.clone(),
        }
    }
}

/// `slashCommandItemsForPromptPosition`: only skills and `/model` work away from the start of
/// the message.
pub fn slash_items_for_position(items: Vec<MenuItem>, at_message_start: bool) -> Vec<MenuItem> {
    if at_message_start {
        return items;
    }
    items
        .into_iter()
        .filter(|item| matches!(item, MenuItem::Skill { .. } | MenuItem::BuiltIn { .. }))
        .collect()
}

/// `searchSlashCommandItems`: the items that match `query`, best first (all of them, in their
/// own order, when it is empty).
pub fn search_slash(items: &[MenuItem], query: &str) -> Vec<MenuItem> {
    let query = query.trim().trim_start_matches('/').to_lowercase();
    if query.is_empty() {
        return items.to_vec();
    }
    let name_bases = Bases {
        exact: 0,
        prefix: Some(2),
        boundary: Some(4),
        includes: Some(6),
        fuzzy: Some(100),
        markers: &["-", "_", "/"],
    };
    let description_bases = Bases {
        exact: 20,
        prefix: Some(22),
        boundary: Some(24),
        includes: Some(26),
        fuzzy: None,
        markers: &[" ", "-", "_", "/"],
    };
    let mut ranked: Vec<(i64, String, &MenuItem)> = items
        .iter()
        .filter_map(|item| {
            let (score, tie) = match item {
                MenuItem::Skill {
                    name,
                    display_name,
                    description,
                    scope,
                } => {
                    if query == "skill" {
                        (Some(0), format!("2\0{name}"))
                    } else {
                        let skill_query = query.strip_prefix("skill:").unwrap_or(&query);
                        let score = skill_score(
                            name,
                            display_name.as_deref(),
                            description.as_deref(),
                            scope.as_deref(),
                            skill_query,
                        );
                        let score =
                            score.or_else(|| "skill".starts_with(&query).then_some(i64::MAX));
                        (score, format!("2\0{name}"))
                    }
                }
                MenuItem::BuiltIn {
                    command,
                    description,
                } => (
                    best([
                        score_match(command.name(), &query, &name_bases),
                        score_match(&description.to_lowercase(), &query, &description_bases),
                    ]),
                    format!("0\0{}", command.name()),
                ),
                MenuItem::Command {
                    name,
                    description,
                    hint,
                    ..
                } => {
                    let text = description
                        .as_deref()
                        .or(hint.as_deref())
                        .unwrap_or("Run provider command");
                    (
                        best([
                            score_match(&name.to_lowercase(), &query, &name_bases),
                            score_match(&text.to_lowercase(), &query, &description_bases),
                        ]),
                        format!("1\0{name}"),
                    )
                }
                MenuItem::Path { .. } | MenuItem::Model { .. } => return None,
            };
            score.map(|s| (s, tie, item))
        })
        .collect();
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    ranked
        .into_iter()
        .map(|(_, _, item)| item.clone())
        .collect()
}

fn best<const N: usize>(scores: [Option<i64>; N]) -> Option<i64> {
    scores.into_iter().flatten().min()
}

/// `scoreProviderSkill`.
fn skill_score(
    name: &str,
    display_name: Option<&str>,
    description: Option<&str>,
    scope: Option<&str>,
    query: &str,
) -> Option<i64> {
    if query.is_empty() {
        return Some(0);
    }
    let name_bases = Bases {
        exact: 0,
        prefix: Some(2),
        boundary: Some(4),
        includes: Some(6),
        fuzzy: Some(100),
        markers: &["-", "_", "/"],
    };
    let label_bases = Bases {
        exact: 1,
        prefix: Some(3),
        boundary: Some(5),
        includes: Some(7),
        fuzzy: Some(110),
        markers: &[" ", "-", "_", "/"],
    };
    let description_bases = Bases {
        exact: 30,
        prefix: Some(32),
        boundary: Some(34),
        includes: Some(36),
        fuzzy: None,
        markers: &[" ", "-", "_", "/"],
    };
    let scope_bases = Bases {
        exact: 40,
        prefix: Some(42),
        boundary: None,
        includes: Some(44),
        fuzzy: None,
        markers: &[],
    };
    best([
        score_match(&name.to_lowercase(), query, &name_bases),
        score_match(
            &display_name.unwrap_or(name).to_lowercase(),
            query,
            &label_bases,
        ),
        description.and_then(|d| score_match(&d.to_lowercase(), query, &description_bases)),
        scope.and_then(|s| score_match(&s.to_lowercase(), query, &scope_bases)),
    ])
}

/// `searchProviderSkills`: the skills a `$query` offers, best first.
pub fn search_skills(items: &[MenuItem], query: &str) -> Vec<MenuItem> {
    let query = query
        .trim()
        .trim_start_matches(is_currency_symbol)
        .to_lowercase();
    // Equal matches go by what they show, then by name (`searchProviderSkills`).
    let mut ranked: Vec<(i64, (String, &str), &MenuItem)> = items
        .iter()
        .filter_map(|item| match item {
            MenuItem::Skill {
                name,
                display_name,
                description,
                scope,
            } => {
                let label = display_name.as_deref();
                let score = skill_score(
                    name,
                    label,
                    description.as_deref(),
                    scope.as_deref(),
                    &query,
                )?;
                let tie = if query.is_empty() {
                    Default::default()
                } else {
                    (label.unwrap_or(name).to_lowercase(), name.as_str())
                };
                Some((score, tie, item))
            }
            _ => None,
        })
        .collect();
    ranked.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    ranked
        .into_iter()
        .map(|(_, _, item)| item.clone())
        .collect()
}

#[cfg(test)]
mod tests;
