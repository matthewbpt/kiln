//! Fixtures from `packages/shared/src/paletteSearch.test.ts` and `ThreadSearch.test.ts`.

use kiln_search::{
    MessageMatcher, Range, build_search_snippet, find_search_token_ranges, fold_search_query,
    message_search_tokens, split_search_text,
};

fn r(start: usize, end: usize) -> Range {
    Range::new(start, end)
}

fn grade(text: &str, query: &str) -> Option<(f64, usize)> {
    MessageMatcher::new(query)
        .grade(text)
        .map(|m| (m.quality, m.offset))
}

#[test]
fn folding_a_query_collapses_words_case_accents_and_quotes() {
    assert_eq!(fold_search_query("  Fix   SIDEBAR "), "fix sidebar");
    assert_eq!(fold_search_query("Café"), "cafe");
    assert_eq!(fold_search_query("\"Fix  Sidebar\""), "\"fix sidebar\"");
    assert_eq!(fold_search_query("don’t"), "don't");
    assert_eq!(fold_search_query("   "), "");
}

#[test]
fn tokens_split_searchable_words_from_ones_that_only_narrow() {
    let tokens = message_search_tokens("Fix an sidebar");
    assert_eq!(tokens.long, ["fix", "sidebar"]);
    assert_eq!(tokens.short, ["an"]);
    assert_eq!(tokens.words, ["fix", "an", "sidebar"]);
    assert!(!tokens.exact);
    // Two CJK characters are long enough.
    assert_eq!(message_search_tokens("日本").long, ["日本"]);
    assert!(message_search_tokens("\"fix sidebar\"").exact);
    assert_eq!(
        message_search_tokens("\"fix sidebar\"").words,
        ["fix", "sidebar"]
    );
}

#[test]
fn ranges_map_folded_matches_back_to_the_source_and_skip_short_tokens() {
    assert_eq!(
        find_search_token_ranges("Le Café résumé ci", "CAFE resume ci"),
        [r(3, 7), r(8, 14)]
    );
}

#[test]
fn a_three_letter_token_lights_up_only_where_it_starts_a_word() {
    assert_eq!(
        find_search_token_ranges("drafts, enableFTS", "fts"),
        [r(14, 17)]
    );
    assert_eq!(
        find_search_token_ranges("Open handlers.ts", ".ts"),
        [r(13, 16)]
    );
}

#[test]
fn a_query_in_double_quotes_lights_up_only_where_its_words_are_together() {
    assert_eq!(
        find_search_token_ranges(
            "files, then the Missing osprey  files",
            "\"missing osprey files\""
        ),
        [r(16, 37)]
    );
    assert_eq!(
        find_search_token_ranges("models and the model", "\"model\""),
        [r(15, 20)]
    );
    assert_eq!(
        find_search_token_ranges("日本日本", "\"日本\""),
        [r(0, 2), r(2, 4)]
    );
}

#[test]
fn a_dotted_capital_i_lights_up_as_the_message_matches_it() {
    let text = "İ, then İstanbul guide";
    assert_eq!(find_search_token_ranges(text, "İstanbul"), [r(8, 16)]);
    assert_eq!(
        find_search_token_ranges(text, "İSTANBUL guide"),
        [r(8, 16), r(17, 22)]
    );
    assert_eq!(
        find_search_token_ranges(text, "\"İstanbul guide\""),
        [r(8, 22)]
    );
    // Other marks stay: a short word keeps its vowel sign rather than lighting up a consonant.
    assert_eq!(
        find_search_token_ranges("दिल्ली में मौसम मेरा", "में"),
        [r(7, 10)]
    );
    // Touching exact matches stay apart.
    assert_eq!(
        find_search_token_ranges("Foo BarFoo Bar", "\"foo bar\""),
        [r(0, 7), r(7, 14)]
    );
    assert_eq!(
        find_search_token_ranges("i i\u{0307} i i", "\"İ i\""),
        [r(0, 3), r(5, 8)]
    );
    for query in ["ist İst", "İst ist"] {
        assert_eq!(
            find_search_token_ranges("list and İst", query),
            [r(1, 4), r(9, 12)]
        );
    }
}

#[test]
fn a_token_that_folds_to_nothing_lights_up_nothing() {
    assert_eq!(find_search_token_ranges("Fix sidebar", "´´´"), []);
}

#[test]
fn short_words_need_a_word_start_and_inner_hits_rank_lower() {
    let text = format!(
        "Saved the drafts. {}Then enableFTS and Enable FTS.",
        "More notes. ".repeat(40)
    );
    let (quality, offset) = grade(&text, "fts").unwrap();
    assert_eq!(quality, 1.0);
    let rest: String = text.chars().skip(offset).collect();
    assert!(rest.starts_with("FTS and"), "{rest}");
    assert_eq!(grade("saved two drafts", "fts"), None);
    assert_eq!(grade("मुझे किताब चाहिए", "ताब"), None);
    assert_eq!(grade("⚠️Fix login", "fix"), Some((1.0, 2)));
}

#[test]
fn quality_grades_whole_word_prefix_and_inside_a_word() {
    assert_eq!(grade("the model works", "model"), Some((1.0, 4)));
    assert_eq!(grade("the models work", "model").unwrap().0, 0.8);
    assert_eq!(grade("the supermodel works", "model").unwrap().0, 0.3);
    assert_eq!(grade("nothing here", "model"), None);
}

#[test]
fn words_written_together_beat_words_near_each_other() {
    let together = grade("we fix the sidebar. fix sidebar now", "fix sidebar").unwrap();
    assert_eq!(together.0, 1.25);
    assert_eq!(together.1, 20);
    let near = grade("fix the sidebar", "fix sidebar").unwrap();
    assert_eq!(near.0, 1.1);
    let far = grade(&format!("fix {} sidebar", "x ".repeat(60)), "fix sidebar").unwrap();
    assert_eq!(far.0, 1.0);
    assert_eq!(grade("fix the thing", "fix sidebar"), None);
}

#[test]
fn an_exact_query_matches_only_its_words_together() {
    assert_eq!(grade("fix the sidebar", "\"fix sidebar\""), None);
    assert!(grade("please fix  sidebar now", "\"fix sidebar\"").is_some());
    assert_eq!(
        grade(
            "fix\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\nsidebar",
            "\"fix sidebar\""
        ),
        None
    );
    // A single quoted word must be whole.
    assert_eq!(grade("models", "\"model\""), None);
    assert!(grade("the model", "\"model\"").is_some());
}

#[test]
fn accents_typed_or_left_out_still_match() {
    assert_eq!(grade("A Café open", "cafe").unwrap().0, 1.0);
    assert!(grade("cafe open", "café").is_some());
    assert!(grade("Café open", "cafe open").unwrap().0 >= 1.25);
    // Curly apostrophes read as straight.
    assert!(grade("it doesn’t work", "doesn't").is_some());
}

#[test]
fn a_hex_id_does_not_match_inside_itself() {
    assert_eq!(grade("commit 7cafe52bb8 landed", "cafe"), None);
    assert!(grade("commit 7cafe52bb8 landed", "7cafe52").is_some());
}

#[test]
fn snippets_start_a_few_words_before_the_match_and_mark_the_cuts() {
    let text = format!("{} needle {}", "word ".repeat(30), "tail ".repeat(100));
    let offset = text.find("needle").unwrap();
    let snippet = build_search_snippet(&text, offset);
    assert!(snippet.starts_with('…'));
    assert!(snippet.ends_with('…'));
    assert!(snippet.contains("needle"));
    assert!(snippet.chars().map(char::len_utf16).sum::<usize>() <= 240);
    assert!(
        snippet.find("needle").unwrap() < 40,
        "the match sits near the start: {snippet}"
    );
    // Short text needs neither ellipsis; whitespace collapses and emphasis marks go.
    assert_eq!(
        build_search_snippet("a **bold**\n\n  `code` x", 0),
        "a bold code x"
    );
}

#[test]
fn a_snippet_never_cuts_an_emoji_or_exceeds_the_wire_limit() {
    let text = "🚀".repeat(300);
    let snippet = build_search_snippet(&text, 0);
    assert!(snippet.chars().map(char::len_utf16).sum::<usize>() <= 240);
    assert!(snippet.chars().all(|c| c == '🚀' || c == '…'));
}

#[test]
fn splitting_text_marks_the_highlighted_parts() {
    let parts = split_search_text("abcdef", &[r(1, 3), r(4, 5)]);
    let shown: Vec<_> = parts
        .iter()
        .map(|p| (p.text.as_str(), p.highlighted))
        .collect();
    assert_eq!(
        shown,
        [
            ("a", false),
            ("bc", true),
            ("d", false),
            ("e", true),
            ("f", false)
        ]
    );
    assert_eq!(split_search_text("abc", &[]).len(), 1);
}

#[test]
fn opening_a_hit_finds_the_words_together_else_the_longest_word_as_the_snippet_writes_it() {
    use kiln_search::find_for_message_match;
    let find = |snippet, query| find_for_message_match(snippet, Some("msg-1"), query);
    let together = find("…we should Fix  Sidebar now", "fix sidebar");
    assert_eq!(together.query, "Fix  Sidebar");
    assert_eq!(together.message_id.as_deref(), Some("msg-1"));
    // Words apart: the longest word, as written.
    assert_eq!(find("fix the sidebar", "fix sidebar").query, "sidebar");
    assert_eq!(find("Fix the Café sidebar", "cafe fix").query, "Café");
    // A whole word first.
    assert_eq!(find("Cafeteria and Café", "cafe").query, "Café");
    // An exact query finds the phrase as written.
    assert_eq!(
        find("see the Missing  Osprey today", "\"missing osprey\"").query,
        "Missing  Osprey"
    );
    assert_eq!(find_for_message_match("x", None, "yy").message_id, None);
}
