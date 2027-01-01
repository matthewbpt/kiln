//! Vectors from T3's `composer-logic.test.ts` and `composerTrigger.test.ts`.

use super::*;

fn trigger(text: &str) -> Option<Trigger> {
    detect_trigger(text, text.len())
}

fn skill(name: &str, description: &str) -> MenuItem {
    MenuItem::Skill {
        name: name.into(),
        display_name: None,
        description: Some(description.into()),
        scope: None,
    }
}

fn command(name: &str, description: &str) -> MenuItem {
    MenuItem::Command {
        name: name.into(),
        description: Some(description.into()),
        hint: None,
    }
}

#[test]
fn an_at_word_asks_for_a_file() {
    assert_eq!(
        trigger("Look at @src/ma"),
        Some(Trigger {
            kind: TriggerKind::Path,
            query: "src/ma".into(),
            range: 8..15
        })
    );
}

#[test]
fn a_slash_word_asks_for_a_command_anywhere_it_starts_a_word() {
    assert_eq!(
        trigger("/model"),
        Some(Trigger {
            kind: TriggerKind::Slash,
            query: "model".into(),
            range: 0..6
        })
    );
    for prefix in ["Use ", "Use\t", "Use\n  "] {
        let text = format!("{prefix}/skill:review later");
        let cursor = format!("{prefix}/skill:review").len();
        assert_eq!(
            detect_trigger(&text, cursor),
            Some(Trigger {
                kind: TriggerKind::Slash,
                query: "skill:review".into(),
                range: prefix.len()..cursor
            })
        );
    }
}

#[test]
fn a_dollar_word_asks_for_a_skill() {
    for prefix in ["$", "€"] {
        let text = format!("Use {prefix}review");
        assert_eq!(
            trigger(&text),
            Some(Trigger {
                kind: TriggerKind::Skill,
                query: "review".into(),
                range: 4..text.len()
            })
        );
    }
    for text in ["$", "$1password", "$2fa"] {
        assert_eq!(
            trigger(text).map(|t| t.kind),
            Some(TriggerKind::Skill),
            "{text}"
        );
    }
}

#[test]
fn unicode_spaces_end_the_word_before() {
    for space in ['\u{3000}', '\u{a0}'] {
        let prefix = format!("日本語{space}");
        for (token, kind, query) in [
            ("@src", TriggerKind::Path, "src"),
            ("$review", TriggerKind::Skill, "review"),
            ("/model", TriggerKind::Slash, "model"),
        ] {
            let text = format!("{prefix}{token}");
            assert_eq!(
                trigger(&text),
                Some(Trigger {
                    kind,
                    query: query.into(),
                    range: prefix.len()..text.len()
                })
            );
        }
    }
}

#[test]
fn a_path_is_not_a_command() {
    for (text, cursor) in [
        ("Run /tmp/build.sh", "Run /tmp/build.sh".len()),
        ("/etc/hosts", "/etc/hosts".len()),
        // The caret before the second slash still sits in a path word.
        ("Use /etc/hosts now", "Use /et".len()),
    ] {
        assert_eq!(detect_trigger(text, cursor), None, "{text}");
    }
}

#[test]
fn nothing_else_triggers() {
    for text in [
        "Use/review",
        "https://example.com/review",
        "Use /review ",
        "/model spark",
        "plain text",
        "",
    ] {
        assert_eq!(trigger(text), None, "{text:?}");
    }
}

#[test]
fn money_is_not_a_skill() {
    for text in [
        "It costs $5",
        "budget $9.99",
        "only $.99",
        "about €20",
        "raise $10k",
        "raise $10k.",
        "$1,000",
        "£2e6",
        "is it $5?",
    ] {
        assert_eq!(trigger(text), None, "{text}");
    }
}

#[test]
fn the_cursor_may_sit_inside_a_word_and_in_multibyte_text() {
    assert_eq!(
        detect_trigger("@src/main.rs", 4),
        Some(Trigger {
            kind: TriggerKind::Path,
            query: "src".into(),
            range: 0..4
        })
    );
    // A cursor offset inside a character is rounded down instead of panicking.
    assert!(detect_trigger("é@a", 1).is_none());
}

#[test]
fn replacing_a_range_puts_the_cursor_after_it() {
    let (text, cursor) = replace_range("see @sr please", 4..7, "[main.rs](src/main.rs) ");
    assert_eq!(text, "see [main.rs](src/main.rs)  please");
    assert_eq!(cursor, 4 + "[main.rs](src/main.rs) ".len());
}

#[test]
fn a_trailing_space_in_the_replacement_swallows_one_after_the_range() {
    let text = "see @sr please";
    assert_eq!(extend_for_trailing_space(text, 4..7, "x "), 4..8);
    assert_eq!(extend_for_trailing_space(text, 4..7, "x"), 4..7);
    assert_eq!(extend_for_trailing_space("see @sr", 4..7, "x "), 4..7);
}

// ---- serialising a mention -----------------------------------------------------------------

#[test]
fn a_file_link_is_the_name_over_the_path() {
    assert_eq!(serialize_file_link("src/main.rs"), "[main.rs](src/main.rs)");
    assert_eq!(serialize_file_link("README.md"), "[README.md](README.md)");
}

#[test]
fn colon_file_names_get_a_dot_slash() {
    for path in ["reports:final.md", "file:notes.md"] {
        assert_eq!(serialize_file_link(path), format!("[{path}](./{path})"));
    }
}

#[test]
fn markdown_sensitive_destination_characters_are_encoded() {
    assert_eq!(
        serialize_file_link("docs/My File (draft).md"),
        "[My File (draft).md](docs/My%20File%20%28draft%29.md)"
    );
}

#[test]
fn windows_paths_are_encoded() {
    assert_eq!(
        serialize_file_link("C:\\repo\\src\\index.ts"),
        "[index.ts](C:%5Crepo%5Csrc%5Cindex.ts)"
    );
}

#[test]
fn a_path_may_start_with_an_at_sign() {
    assert_eq!(
        serialize_file_link("@scope/package.json"),
        "[package.json](@scope/package.json)"
    );
}

#[test]
fn label_characters_markdown_reads_as_syntax_are_escaped() {
    assert_eq!(
        serialize_file_link("pkg/__init__.py"),
        "[\\_\\_init\\_\\_.py](pkg/__init__.py)"
    );
    assert_eq!(
        serialize_file_link("notes/[TODO].md"),
        "[&#91;TODO&#93;.md](notes/%5BTODO%5D.md)"
    );
}

#[test]
fn a_folder_mention_is_named_by_its_last_segment() {
    assert_eq!(serialize_file_link("src/ui/"), "[ui](src/ui/)");
}

#[test]
fn mentions_are_found_again_in_the_text() {
    for path in [
        "src/main.rs",
        "README.md",
        "reports:final.md",
        "docs/My File (draft).md",
        "pkg/__init__.py",
        "notes/[TODO].md",
        "C:\\repo\\src\\index.ts",
        "@scope/package.json",
    ] {
        let link = serialize_file_link(path);
        let text = format!("look at {link} please");
        let found = find_mentions(&text);
        assert_eq!(found.len(), 1, "{path}: {link}");
        assert_eq!(found[0].path, path, "{link}");
        assert_eq!(&text[found[0].range.clone()], link);
    }
}

#[test]
fn a_mention_may_end_the_message_but_must_stand_alone() {
    assert_eq!(find_mentions("[a.rs](a.rs)").len(), 1);
    assert_eq!(find_mentions("see [a.rs](a.rs)").len(), 1);
    // Glued to other text: not a mention.
    assert!(find_mentions("see[a.rs](a.rs)").is_empty());
    assert!(find_mentions("[a.rs](a.rs)x").is_empty());
    // A link whose label is not the file's name is a plain link.
    assert!(find_mentions("[docs](a.rs) ").is_empty());
    assert!(find_mentions("[site](https://example.com/a.rs) ").is_empty());
    assert!(find_mentions("[a.rs](//host/a.rs) ").is_empty());
}

#[test]
fn two_mentions_in_one_message() {
    let text = format!(
        "{} and {} ok",
        serialize_file_link("a/b.rs"),
        serialize_file_link("c.md")
    );
    let found = find_mentions(&text);
    assert_eq!(
        found.iter().map(|m| m.path.as_str()).collect::<Vec<_>>(),
        ["a/b.rs", "c.md"]
    );
}

// ---- ranking ---------------------------------------------------------------------------------

fn names(items: &[MenuItem]) -> Vec<String> {
    items.iter().map(MenuItem::label).collect()
}

#[test]
fn an_empty_query_lists_everything_in_order() {
    let items = vec![
        command("compact", "Summarize"),
        skill("review", "Review code"),
    ];
    assert_eq!(search_slash(&items, ""), items);
    assert_eq!(search_slash(&items, "  "), items);
}

#[test]
fn commands_rank_by_name_before_description() {
    let items = vec![
        command("review", "Look the code over"),
        command("compact", "Summarize the conversation to review later"),
        command("cost", "Show cost"),
    ];
    assert_eq!(names(&search_slash(&items, "rev")), ["/review", "/compact"]);
    assert_eq!(names(&search_slash(&items, "cmp")), ["/compact"]);
    assert!(search_slash(&items, "zzz").is_empty());
    assert_eq!(names(&search_slash(&items, "/cost")), ["/cost"]);
}

#[test]
fn skills_match_on_name_description_and_scope() {
    let items = vec![
        skill("pdf", "Read and make documents"),
        MenuItem::Skill {
            name: "deploy".into(),
            display_name: None,
            description: None,
            scope: Some("project".into()),
        },
    ];
    assert_eq!(names(&search_slash(&items, "doc")), ["/skill:pdf"]);
    assert_eq!(names(&search_slash(&items, "skill:dep")), ["/skill:deploy"]);
    assert_eq!(names(&search_slash(&items, "project")), ["/skill:deploy"]);
    // Typing "skill" lists every skill.
    assert_eq!(names(&search_slash(&items, "skill")).len(), 2);
}

#[test]
fn away_from_the_message_start_only_skills_and_built_ins_remain() {
    let items = vec![
        MenuItem::BuiltIn {
            command: BuiltInCommand::Model,
            description: "Switch".into(),
        },
        command("compact", "Summarize"),
        skill("review", "Review code"),
    ];
    assert_eq!(slash_items_for_position(items.clone(), true).len(), 3);
    assert_eq!(
        names(&slash_items_for_position(items, false)),
        ["/model", "/skill:review"]
    );
}

#[test]
fn dollar_search_lists_skills_only() {
    let items = vec![
        command("compact", "Summarize"),
        skill("review", "Review code"),
    ];
    assert_eq!(names(&search_skills(&items, "$rev")), ["/skill:review"]);
    assert_eq!(names(&search_skills(&items, "")), ["/skill:review"]);
}

#[test]
fn a_sent_message_shows_its_mentions_by_name() {
    let text = format!(
        "look at {} and {} ok",
        serialize_file_link("src/a.rs"),
        serialize_file_link("b.md")
    );
    let (shown, marks) = mentions_as_names(&text);
    assert_eq!(shown, "look at a.rs and b.md ok");
    assert_eq!(
        marks.iter().map(|m| &shown[m.clone()]).collect::<Vec<_>>(),
        ["a.rs", "b.md"]
    );
    assert_eq!(mentions_as_names("plain"), ("plain".to_owned(), vec![]));
    let cited = "Why [Assistant quote](t3-citation://v1/e/t/m?text=a+%5Bmutex%5D&start=0&end=9&prefix=&suffix=)?";
    let (shown, marks) = mentions_as_names(cited);
    assert_eq!(shown, "Why “a [mutex]”?");
    assert_eq!(&shown[marks[0].clone()], "“a [mutex]”");
}

#[test]
fn a_malformed_percent_escape_is_not_decoded_and_never_panics() {
    for text in ["[a](%aé) ", "[a](%+f) ", "[a](%) ", "[a](%4) ", "[é](%é) "] {
        let _ = find_mentions(text);
    }
}

// ---- "Add to chat" from the file tree ------------------------------------------------------

#[test]
fn adding_to_an_empty_draft_is_the_link_and_a_space() {
    let added = append_mention("", "src/main.rs");
    assert_eq!(added.text, "[main.rs](src/main.rs) ");
    assert_eq!(&added.text[added.mention.clone()], "[main.rs](src/main.rs)");
}

#[test]
fn adding_after_text_separates_it_with_a_space() {
    let added = append_mention("look at", "src");
    assert_eq!(added.text, "look at [src](./src) ");
    assert_eq!(&added.text[added.mention.clone()], "[src](./src)");
}

#[test]
fn adding_after_whitespace_does_not_double_it() {
    assert_eq!(
        append_mention("look at ", "src").text,
        "look at [src](./src) "
    );
    assert_eq!(append_mention("a\n", "src").text, "a\n[src](./src) ");
}

#[test]
fn an_added_mention_is_found_again_and_matches_the_picker() {
    let added = append_mention("see @x.md and", "docs/My File (draft).md");
    let found = find_mentions(&added.text);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].path, "docs/My File (draft).md");
    assert_eq!(found[0].range, added.mention);
    assert_eq!(
        &added.text[added.mention],
        serialize_file_link("docs/My File (draft).md")
    );
}
