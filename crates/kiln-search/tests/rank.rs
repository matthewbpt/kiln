//! Fixtures from `packages/shared/src/paletteSearch.test.ts`.

use kiln_search::{
    MessageRankInput, Pick, SearchPullRequest, ThreadOpens, ThreadSearchSubject, fold_search_query,
    picked_query, rank_message_matches, rank_threads, record_thread_open, score_thread_search,
};

const DAY: f64 = 24.0 * 60.0 * 60.0 * 1000.0;
const NOW: f64 = 1_700_000_000_000.0;

fn thread(title: &str) -> ThreadSearchSubject {
    ThreadSearchSubject {
        title: title.into(),
        activity_at: Some(NOW - 30.0 * DAY),
        ..Default::default()
    }
}

fn at(mut thread: ThreadSearchSubject, activity: f64) -> ThreadSearchSubject {
    thread.activity_at = Some(activity);
    thread
}

fn opened(mut thread: ThreadSearchSubject, score: f64) -> ThreadSearchSubject {
    thread.opens = Some(ThreadOpens {
        opened_at: NOW,
        score,
        picks: vec![],
    });
    thread
}

fn rank_titles(query: &str, threads: &[ThreadSearchSubject]) -> Vec<String> {
    rank_threads(threads, query, NOW, true)
        .into_iter()
        .map(|r| threads[r.index].title.clone())
        .collect()
}

fn ranges(title: &str, query: &str) -> Vec<(usize, usize)> {
    score_thread_search(&fold_search_query(query), &thread(title), NOW, false, true)
        .map(|m| m.ranges.iter().map(|r| (r.start, r.end)).collect())
        .unwrap_or_default()
}

#[test]
fn whole_words_rank_over_prefixes_over_newer_mid_word_matches() {
    assert_eq!(
        rank_titles(
            "auth",
            &[
                at(thread("Fix oauth redirect"), NOW),
                thread("Authentication cleanup"),
                thread("Share auth across worktrees"),
            ]
        ),
        [
            "Share auth across worktrees",
            "Authentication cleanup",
            "Fix oauth redirect"
        ]
    );
    assert_eq!(
        rank_titles(
            "share auth",
            &[
                opened(at(thread("Share authentication cleanup"), NOW), 12.0),
                at(thread("Auth across worktrees to share"), NOW - 90.0 * DAY),
            ]
        ),
        [
            "Auth across worktrees to share",
            "Share authentication cleanup"
        ]
    );
    assert_eq!(
        rank_titles(
            "fix in sidebar",
            &[
                at(thread("Fix sidebar"), NOW - 200.0 * DAY),
                opened(at(thread("Fix crash in sidebar"), NOW), 12.0),
                opened(at(thread("Fix sidebar input focus"), NOW), 6.0),
            ]
        ),
        [
            "Fix crash in sidebar",
            "Fix sidebar input focus",
            "Fix sidebar"
        ]
    );
    assert_eq!(
        rank_titles(
            "and",
            &[
                at(thread("Fix auth and sync"), NOW - 200.0 * DAY),
                opened(at(thread("Android build"), NOW), 12.0),
            ]
        ),
        ["Android build", "Fix auth and sync"]
    );
}

#[test]
fn camel_case_kebab_path_and_digit_boundaries_start_words() {
    assert_eq!(ranges("useThreadSearch hook", "search"), [(9, 15)]);
    assert_eq!(ranges("fix/sidebar-perf", "perf"), [(12, 16)]);
    assert_eq!(ranges("Upgrade to pnpm12", "12"), [(15, 17)]);
    assert_eq!(ranges("Fix JSONSchema parsing", "sch"), [(8, 11)]);
    assert_eq!(ranges("Fix HTTPServer crash", "ser"), [(8, 11)]);
    assert_eq!(ranges("Rename index.ts", ".ts"), [(12, 15)]);
    assert_eq!(
        rank_titles(
            ".ts",
            &[thread("Fix parser.tsx"), thread("Rename index.ts")]
        ),
        ["Rename index.ts", "Fix parser.tsx"]
    );
    // Short tokens never match mid-word.
    assert!(score_thread_search("ci", &thread("Decision log"), NOW, false, true).is_none());
    // A vowel sign belongs to its letter.
    assert!(
        score_thread_search(
            &fold_search_query("ताब"),
            &thread("किताब सूची"),
            NOW,
            false,
            true
        )
        .is_none()
    );
}

#[test]
fn recent_activity_and_frequent_opens_decide_between_equal_matches() {
    assert_eq!(
        rank_titles(
            "goldbug",
            &[
                at(thread("Goldbug epilogue"), NOW - 20.0 * DAY),
                at(thread("Goldbug processes"), NOW - DAY),
            ]
        ),
        ["Goldbug processes", "Goldbug epilogue"]
    );
    let mut notes = at(thread("Goldbug notes"), NOW - 40.0 * DAY);
    notes.opens = Some(ThreadOpens {
        opened_at: NOW - DAY,
        score: 12.0,
        picks: vec![],
    });
    assert_eq!(
        rank_titles(
            "goldbug",
            &[at(thread("Goldbug processes"), NOW - DAY), notes]
        ),
        ["Goldbug notes", "Goldbug processes"]
    );
}

fn picked(title: &str, query: &str, days_ago: f64) -> ThreadSearchSubject {
    let mut subject = thread(title);
    subject.opens = Some(ThreadOpens {
        opened_at: NOW - days_ago * DAY,
        score: 1.0,
        picks: vec![Pick {
            query: query.into(),
            at: NOW - days_ago * DAY,
        }],
    });
    subject
}

#[test]
fn the_thread_picked_for_a_query_comes_first_when_it_is_typed_again() {
    assert_eq!(
        rank_titles(
            "rel",
            &[
                picked("Release checklist", "rel", 5.0),
                at(thread("Relay pairing"), NOW)
            ]
        ),
        ["Release checklist", "Relay pairing"]
    );
    // A pick never lifts a match inside a word above a word match.
    assert_eq!(
        rank_titles(
            "auth",
            &[
                picked("Fix oauth redirect", "auth", 1.0),
                thread("Share auth across worktrees")
            ]
        ),
        ["Share auth across worktrees", "Fix oauth redirect"]
    );
}

#[test]
fn picks_are_stored_folded_cut_and_without_splitting_an_emoji() {
    assert_eq!(
        picked_query(&format!("{}🚀", "a".repeat(31))),
        "a".repeat(31)
    );
    assert_eq!(picked_query("  Upl "), "upl");
    assert_eq!(picked_query("\"Fix  Sidebar\""), "fix sidebar");
}

#[test]
fn recording_an_open_decays_the_count_dedupes_close_opens_and_keeps_three_picks() {
    let first = record_thread_open(None, NOW, Some("alpha"));
    assert_eq!((first.opened_at, first.score), (NOW, 1.0));
    assert_eq!(first.picks.len(), 1);
    // Within ten minutes: no new count, but the pick is kept.
    let again = record_thread_open(Some(&first), NOW + 60_000.0, Some("beta"));
    assert_eq!((again.opened_at, again.score), (NOW, 1.0));
    assert_eq!(
        again
            .picks
            .iter()
            .map(|p| p.query.as_str())
            .collect::<Vec<_>>(),
        ["beta", "alpha"]
    );
    // A fortnight later the old count has halved.
    let later = record_thread_open(Some(&again), NOW + 14.0 * DAY, None);
    assert!((later.score - 1.5).abs() < 1e-9, "{}", later.score);
    // Picks older than three weeks drop; only three are kept.
    let mut opens = later;
    for query in ["one", "two", "three", "four"] {
        opens = record_thread_open(Some(&opens), opens.opened_at + 20.0 * 60_000.0, Some(query));
    }
    assert_eq!(
        opens
            .picks
            .iter()
            .map(|p| p.query.as_str())
            .collect::<Vec<_>>(),
        ["four", "three", "two"]
    );
    let expired = record_thread_open(Some(&opens), opens.opened_at + 22.0 * DAY, None);
    assert!(expired.picks.is_empty());
}

#[test]
fn opens_serialize_whole_numbers_as_integers() {
    let opens = record_thread_open(None, NOW, Some("alpha"));
    assert_eq!(
        serde_json::to_string(&opens).unwrap(),
        r#"{"openedAt":1700000000000,"score":1,"picks":[{"query":"alpha","at":1700000000000}]}"#
    );
}

#[test]
fn emoji_and_cjk_titles_match() {
    assert_eq!(
        rank_titles(
            "🚀",
            &[thread("🚀 Launch checklist"), thread("Launch notes")]
        ),
        ["🚀 Launch checklist"]
    );
    assert!(score_thread_search("搜索", &thread("实现全文搜索"), NOW, false, true).is_some());
    assert!(score_thread_search("検索", &thread("新しい検索機能"), NOW, false, true).is_some());
}

#[test]
fn a_word_and_the_start_of_the_next_typed_together_highlight_each_part() {
    let threads = [thread("Fix sidebar lag"), thread("Unrelated work")];
    assert_eq!(rank_titles("fixsid", &threads), ["Fix sidebar lag"]);
    assert_eq!(ranges("Fix sidebar lag", "fixsid"), [(0, 3), (4, 7)]);
    // Initials are not words typed together.
    assert!(rank_titles("fsl", &threads).is_empty());
}

#[test]
fn nothing_matches_rather_than_an_unrelated_thread() {
    let threads: Vec<_> = [
        "Projectless threads without Git",
        "Concern about connection setup",
        "Simplify worktree thread creation",
        "Start a new conversation",
        "Setting up the sentinel",
        "I plan to open source all of lakebed in the next few weeks",
        "Design notes",
        "Link pull request to thread",
    ]
    .into_iter()
    .map(thread)
    .collect();
    for query in ["posthog", "cron", "stripe", "gpu", "fxsb", "lint", "deno"] {
        assert!(rank_titles(query, &threads).is_empty(), "{query}");
    }
}

#[test]
fn pieces_of_references_with_a_number_and_environment_names_match() {
    let mut subject = thread("Trim model lists");
    subject.id = Some("thread-5fe6f59c-4976".into());
    subject.environment_label = Some("BeeBox".into());
    subject.pull_requests = vec![SearchPullRequest {
        number: 22889,
        title: None,
        references: vec![
            "pingdotgg/t3code#22889".into(),
            "https://github.com/pingdotgg/t3code/pull/22889".into(),
        ],
    }];
    let scores = |query: &str| {
        score_thread_search(&fold_search_query(query), &subject, NOW, false, true).is_some()
    };
    for query in [
        "t3code#22889",
        "github.com/pingdotgg/t3code/pull/22889",
        "https://github.com/pingdotgg/t3code/pull/22889/files",
        "5fe6f59c",
        "beebox",
    ] {
        assert!(scores(query), "{query}");
    }
    assert!(!scores("github.com"));
    for query in ["github.com/pingdotgg/t3code/pull/2288", "t3code#2288"] {
        assert!(!scores(query), "{query}");
    }
}

// ---- message hits -------------------------------------------------------------------------

struct Hit {
    key: &'static str,
    quality: f64,
    hits: Option<u32>,
}

fn rank_hits(
    hits: Vec<Hit>,
    subjects: &[(&str, ThreadSearchSubject)],
    query: &str,
    titled: bool,
) -> Vec<&'static str> {
    rank_message_matches(
        hits,
        |h| MessageRankInput {
            quality: Some(h.quality),
            hits: h.hits,
            message_created_at: None,
        },
        |h| {
            subjects
                .iter()
                .find(|(k, _)| *k == h.key)
                .map(|(_, s)| s.clone())
        },
        &fold_search_query(query),
        NOW,
        true,
        titled,
    )
    .into_iter()
    .map(|h| h.key)
    .collect()
}

#[test]
fn message_hits_merge_by_word_match_then_picks_then_quality_and_use() {
    let subjects = vec![
        ("a-word", thread("A word")),
        ("a-word-2", thread("A word too")),
        ("b-prefix", thread("B prefix")),
        ("b-recent", at(thread("B recent"), NOW)),
        ("b-picked", picked("B picked", "needle", 1.0)),
        ("c-titled", thread("Needle cleanup")),
    ];
    let hits = |extra: bool| {
        let mut hits = vec![
            Hit {
                key: "a-word",
                quality: 1.0,
                hits: None,
            },
            Hit {
                key: "a-word-2",
                quality: 1.0,
                hits: None,
            },
            Hit {
                key: "b-prefix",
                quality: 0.8,
                hits: None,
            },
            Hit {
                key: "b-recent",
                quality: 1.0,
                hits: None,
            },
            Hit {
                key: "b-picked",
                quality: 0.8,
                hits: None,
            },
        ];
        if extra {
            hits.insert(
                0,
                Hit {
                    key: "c-titled",
                    quality: 1.0,
                    hits: None,
                },
            );
        }
        hits
    };
    assert_eq!(
        rank_hits(hits(false), &subjects, "needle", false),
        ["b-picked", "b-recent", "a-word", "a-word-2", "b-prefix"]
    );
    // Title matches are listed above, so they use up no message rows.
    assert!(!rank_hits(hits(true), &subjects, "needle", true).contains(&"c-titled"));
}

#[test]
fn a_thread_that_keeps_using_the_word_outranks_a_passing_mention() {
    let mention = opened(at(thread("Mention"), NOW - 3.0 * DAY), 1.0);
    let about = at(thread("About it"), NOW - 48.0 * DAY);
    let subjects = vec![("mention", mention), ("about", about)];
    let hits = vec![
        Hit {
            key: "mention",
            quality: 1.0,
            hits: Some(1),
        },
        Hit {
            key: "about",
            quality: 1.0,
            hits: Some(21),
        },
    ];
    assert_eq!(
        rank_hits(hits, &subjects, "tailscale", false),
        ["about", "mention"]
    );
}

#[test]
fn matches_inside_words_stay_below_word_matches_however_used() {
    let busy = opened(at(thread("Busy"), NOW), 20.0);
    let subjects = vec![("busy", busy), ("quiet", thread("Quiet"))];
    let hits = vec![
        Hit {
            key: "busy",
            quality: 0.3,
            hits: None,
        },
        Hit {
            key: "quiet",
            quality: 1.0,
            hits: None,
        },
    ];
    assert_eq!(rank_hits(hits, &subjects, "rust", false), ["quiet", "busy"]);
}
