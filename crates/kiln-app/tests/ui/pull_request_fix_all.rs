//! **Fix all in this thread**: one request for everything the Pull request tab lists. The text
//! itself is compared with T3's in `kiln-protocol/tests/pull_request_fix_all.rs`; what every Fix
//! button shares is in `pull_request_fix.rs`.

use kiln_app::model::{QuestionState, Surface};

use super::fix::count;
use super::pull_request_comments::{activity, review, said, thread, with};
use super::*;

const ALL: &str = "Fix all items of pull request #482 in this thread";
const LINUX: &str = "Fix check Linux in this thread";
const PULL_REQUEST_CHIP: &str = "[#482](t3-context://v1/review-comment/";

/// A thread by octo on this line of `src/lib.rs`.
fn on_line(line: u64, body: &str) -> Value {
    let (id, at) = (
        format!("t{line}"),
        format!("2026-12-01T10:{:02}:00Z", line % 60),
    );
    let first = said(&format!("c{line}"), "octo", body, &at);
    thread(&id, "src/lib.rs", Some(line), vec![first])
}

fn sams_review() -> Value {
    review(
        "r1",
        "sam",
        "CHANGES_REQUESTED",
        "Add a test.\n<!-- hidden -->",
        "2026-12-01T13:00:00Z",
    )
}

impl Panel {
    /// Linux failing, a thread and a review: three items.
    fn three_items(cx: &mut TestAppContext) -> Self {
        Self::with_comments(
            cx,
            vec![check("Linux", "failure")],
            activity(vec![on_line(12, "Pass the clock in.")], vec![sams_review()]),
        )
    }

    /// The files and ranges of the review threads the draft holds.
    fn attached_threads(&self, cx: &mut TestAppContext) -> Vec<String> {
        let records = self.records(cx).into_iter();
        records
            .filter(|record| record.get("pullRequest").is_none())
            .map(|record| record["rangeLabel"].as_str().unwrap().to_owned())
            .collect()
    }
}

#[gpui_kit::test]
fn fixing_all_asks_for_everything_the_tab_lists_and_nothing_else(cx: &mut TestAppContext) {
    let resolved = with(on_line(30, "Settled."), json!({"isResolved": true}));
    let chatter = with(
        said("i1", "maria", "Nice work.", "2026-12-01T07:00:00Z"),
        json!({"kind": "issue-comment", "path": null, "reviewState": null}),
    );
    let approval = review("r2", "lee", "APPROVED", "Ship it.", "2026-12-01T12:00:00Z");
    let panel = Panel::with_comments(
        cx,
        vec![
            check("Linux", "failure"),
            check("macOS", "cancelled"),
            check("Windows", "pending"),
            check("Deploy", "action-required"),
            check("Lint", "success"),
        ],
        activity(
            vec![on_line(12, "Pass the clock in."), resolved],
            vec![chatter, approval, sams_review()],
        ),
    );
    step_in(cx, panel.window, &|window, _| {
        let fix = window.find_by_label(ALL);
        assert_eq!(fix.role(), Some(gpui::Role::Button));
        assert_ne!(fix.disabled(), Some(true));
    });
    panel.expect_none("Fix all leaves out", cx);
    panel.press_named(ALL, cx);

    let message = panel.message(cx);
    assert!(
        message.starts_with(
            "Fix the actionable findings on PR #482, titled `Fix the sidebar`, at `https://github.com/pingdotgg/t3code/pull/482`.\nThe PR branch is `fix` targeting `main`. Work on its branch, "
        ),
        "{message}"
    );
    let listed = "\nReview remarks with no line to attach them to:\n> sam: Add a test.\nFailing checks:\n> Linux\n> macOS ";
    assert!(
        message.contains(&format!("{listed}{PULL_REQUEST_CHIP}")),
        "{message}"
    );
    for left_out in [
        "Windows",
        "Deploy",
        "Lint",
        "Nice work",
        "Ship it",
        "omitted",
    ] {
        assert!(!message.contains(left_out), "{left_out}: {message}");
    }
    assert_eq!(panel.attached_threads(cx), ["L12"]);
    let records = panel.records(cx);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["pullRequest"]["number"], 482);
    assert!(panel.sent().is_empty(), "nothing is sent by itself");

    panel.key("enter", cx);
    let sent = panel.sent();
    let [Command::SendMessage { text, context, .. }] = &sent[..] else {
        panic!("{sent:?}");
    };
    assert_eq!(text, message.trim());
    assert_eq!(context.as_ref().unwrap()["records"], Value::from(records));
}

#[gpui_kit::test]
fn fixing_all_twice_repeats_nothing_and_keeps_what_was_written(cx: &mut TestAppContext) {
    let panel = Panel::three_items(cx);
    panel.type_in_composer("Keep it small.", cx);
    panel.press_named(ALL, cx);
    let once = panel.message(cx);
    assert!(
        once.starts_with("Keep it small.\n\nFix the actionable findings"),
        "{once}"
    );
    panel.press_named(ALL, cx);
    assert_eq!(panel.message(cx), once);
    assert_eq!(panel.records(cx).len(), 2);

    // One more, on its own, shares the attachments.
    panel.press_named(
        "Fix comment by octo on src/lib.rs line 12 in this thread",
        cx,
    );
    let more = panel.message(cx);
    assert_eq!(count(&more, "Fix the review finding attached"), 1);
    assert_eq!(count(&more, PULL_REQUEST_CHIP), 1, "{more}");
    assert_eq!(panel.records(cx).len(), 2);
}

#[gpui_kit::test]
fn over_twenty_items_the_request_and_the_tab_say_how_many_are_left_out(cx: &mut TestAppContext) {
    let threads = (1..=22).map(|line| on_line(line, "Why?")).collect();
    let panel = Panel::with_comments(
        cx,
        vec![check("Linux", "failure")],
        activity(threads, vec![sams_review()]),
    );
    panel.expect(
        "Fix all takes at most 20 items, so it leaves out 4 of these. They have their own buttons.",
        cx,
    );
    panel.press_named(ALL, cx);
    let message = panel.message(cx);
    assert!(
        message.contains("\n4 further findings were omitted. "),
        "{message}"
    );
    // The check, the review and the newest threads.
    let newest: Vec<String> = (5..=22).map(|line| format!("L{line}")).collect();
    assert_eq!(panel.attached_threads(cx), newest);
}

#[gpui_kit::test]
fn a_comment_without_visible_text_is_not_said_to_be_included(cx: &mut TestAppContext) {
    let wordless = || on_line(3, "<!-- bot state -->");
    let panel = Panel::with_comments(
        cx,
        vec![],
        activity(vec![wordless(), on_line(12, "Why?")], vec![]),
    );
    panel.expect("Fix all leaves out 1 comment with no visible text.", cx);
    panel.press_named(ALL, cx);
    assert_eq!(panel.attached_threads(cx), ["L12"]);
    assert!(!panel.message(cx).contains("omitted"));

    // With nothing else there is nothing to ask for at once.
    let panel = Panel::with_comments(cx, vec![], activity(vec![wordless()], vec![]));
    panel.expect(
        "Fix comment by octo on src/lib.rs line 3 in this thread",
        cx,
    );
    panel.expect_none("Fix all", cx);
}

#[gpui_kit::test]
fn a_request_for_all_says_when_the_review_was_only_partly_read(cx: &mut TestAppContext) {
    let truncated = "\nThe conversation was truncated; more review comments may exist on GitHub. ";
    let part = with(
        activity(vec![on_line(12, "Why?")], vec![]),
        json!({"reviewThreadsTruncated": true}),
    );
    let panel = Panel::with_comments(cx, vec![], part);
    panel.press_named(ALL, cx);
    assert!(panel.message(cx).contains(truncated));

    // Or not at all: until that is known, all there is can't be asked for.
    let panel = Panel::open(cx);
    let read = panel.only_read();
    let listed = vec![check("Linux", "failure")];
    panel.detail_alone(&read, detail("open", Some(1_000), listed), cx);
    panel.expect("Reading review comments", cx);
    panel.expect_disabled(&[ALL], cx);
    panel.activity_fails(&read, "Boom.", cx);
    panel.press_named(ALL, cx);
    let message = panel.message(cx);
    assert!(message.contains("\n> Linux\n"), "{message}");
    assert!(message.contains(truncated), "{message}");
}

#[gpui_kit::test]
fn fix_all_is_held_back_or_absent_like_the_other_buttons(cx: &mut TestAppContext) {
    let panel = Panel::three_items(cx);
    panel.question(QuestionState::Pending, cx);
    panel.expect_disabled(&[ALL, LINUX], cx);
    panel.question(QuestionState::Answered, cx);
    panel.press_named(ALL, cx);
    assert_eq!(panel.records(cx).len(), 2);

    // A thread that runs in its provider's CLI.
    let panel = Panel::three_items(cx);
    panel.push(
        Update::SurfaceLoaded {
            thread_id: ThreadId::new("t-sidebar"),
            surface: Some(Surface::Terminal),
        },
        cx,
    );
    panel.expect("Check Linux: Failed", cx);
    panel.expect_none("Fix all", cx);

    // Nothing outstanding.
    let panel = Panel::with_comments(
        cx,
        vec![check("Linux", "success")],
        activity(vec![], vec![]),
    );
    panel.expect("Nothing to fix.", cx);
    panel.expect_none("Fix all", cx);

    // Merged or closed.
    for state in ["merged", "closed"] {
        let panel = Panel::open(cx);
        let read = panel.only_read();
        let listed = vec![check("Linux", "failure")];
        panel.detail_alone(&read, detail(state, Some(1_000), listed), cx);
        panel.activity(&read, activity(vec![on_line(12, "Why?")], vec![]), cx);
        panel.expect_none("Fix all", cx);
    }
}

#[gpui_kit::test]
fn fix_all_waits_until_the_pull_request_itself_is_read(cx: &mut TestAppContext) {
    for state in [PullRequestState::Open, PullRequestState::Merged] {
        let panel = Panel::open(cx);
        let read = panel.only_read();
        let mut shell = panel.shell("t-sidebar", cx);
        shell.pull_requests.links[0].state = Some(state);
        panel.push(Update::ThreadUpserted(shell), cx);
        panel.activity(&read, activity(vec![on_line(12, "Why?")], vec![]), cx);
        panel.fail(&read, ReadFailure::Other("Boom.".into()), cx);
        panel.expect("Comment by octo on src/lib.rs line 12: Unresolved", cx);
        if state == PullRequestState::Open {
            panel.expect_disabled(&[ALL], cx);
        } else {
            panel.expect_none("Fix all", cx);
        }
    }
}

#[gpui_kit::test]
fn fix_all_works_from_the_keyboard(cx: &mut TestAppContext) {
    let panel = Panel::three_items(cx);
    step_in(cx, panel.window, &|window, cx| {
        for _ in 0..400 {
            if window.find_by_label(ALL).focused() == Some(true) {
                return window.press("enter", cx);
            }
            window.press("tab", cx);
            window.render_frame(cx);
        }
        panic!("Tab never reached {ALL}");
    });
    panel.settle(cx);
    assert!(panel.message(cx).contains("Fix the actionable findings"));
    assert!(panel.sent().is_empty());
}
