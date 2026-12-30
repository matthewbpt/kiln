//! **Fix in this thread** on a review comment. The text itself is compared with T3's in
//! `kiln-protocol/tests/pull_request_fix.rs`; what every Fix button shares is in
//! `pull_request_fix.rs`.

use kiln_app::model::{QuestionState, Surface};

use super::fix::count;
use super::pull_request_comments::{activity, review, said, thread, with};
use super::*;

const LINUX: &str = "Fix check Linux in this thread";
const THREAD: &str = "Fix comment by octo on src/lib.rs line 12 in this thread";
const OUTDATED: &str = "Fix comment by maria on src/state.rs in this thread";
const REVIEW: &str = "Fix review by sam in this thread";
const PULL_REQUEST_CHIP: &str = "[#482](t3-context://v1/review-comment/";
const THREAD_CHIP: &str = "[#482 lib.rs L12](t3-context://v1/review-comment/";
const QUESTION_PENDING: &str =
    "The agent is waiting for an answer. Answer or dismiss its question to ask for a fix.";

/// Two threads, the first with `replies`, and a review that asks for changes.
fn conversation(replies: &[&str]) -> Value {
    let mut first = vec![said(
        "c1",
        "octo",
        "<!-- bot state -->\nPass the clock in.",
        "2026-12-01T10:00:00Z",
    )];
    first.extend(
        replies
            .iter()
            .map(|reply| said("c9", "maria", reply, "2026-12-01T11:00:00Z")),
    );
    let outdated = thread(
        "t2",
        "src/state.rs",
        None,
        vec![said("c2", "maria", "Unused?", "2026-12-01T12:00:00Z")],
    );
    activity(
        vec![
            thread("t1", "src/lib.rs", Some(12), first),
            with(outdated, json!({"isOutdated": true})),
        ],
        vec![review(
            "r1",
            "sam",
            "CHANGES_REQUESTED",
            "Add a test.\n<!-- hidden -->",
            "2026-12-01T13:00:00Z",
        )],
    )
}

impl Panel {
    /// The tab with Linux failing and the [`conversation`].
    fn discussed(cx: &mut TestAppContext) -> Self {
        Self::with_comments(
            cx,
            vec![check("Linux", "failure")],
            conversation(&["Agreed."]),
        )
    }

    /// The records the draft holds.
    pub(super) fn records(&self, cx: &mut TestAppContext) -> Vec<Value> {
        self.workspace.read_with(cx, |ws, _| {
            let excerpts = ws.state().composer_excerpts().iter();
            excerpts.map(|excerpt| excerpt.record()).collect()
        })
    }

    #[track_caller]
    pub(super) fn expect_disabled(&self, names: &[&'static str], cx: &mut TestAppContext) {
        for name in names {
            step_in(cx, self.window, &|window, _| {
                assert_eq!(window.find_by_label(name).disabled(), Some(true), "{name}");
            });
            self.press_named(name, cx);
        }
        assert_eq!(self.message(cx), "");
    }
}

#[gpui_kit::test]
fn fixing_a_thread_attaches_it_on_its_line_with_its_replies(cx: &mut TestAppContext) {
    let panel = Panel::discussed(cx);
    step_in(cx, panel.window, &|window, _| {
        let fix = window.find_by_label(THREAD);
        assert_eq!(fix.role(), Some(gpui::Role::Button));
        assert_ne!(fix.disabled(), Some(true));
    });
    panel.press_named(THREAD, cx);

    let message = panel.message(cx);
    assert!(
        message.starts_with("Fix the review finding attached to this message. "),
        "{message}"
    );
    assert_eq!(count(&message, PULL_REQUEST_CHIP), 1, "{message}");
    assert_eq!(count(&message, THREAD_CHIP), 1, "{message}");
    let records = panel.records(cx);
    let [pull_request, finding] = &records[..] else {
        panic!("{records:#?}");
    };
    assert_eq!(pull_request["pullRequest"]["number"], 482);
    assert_eq!(pull_request["pullRequest"]["headBranch"], "fix");
    assert_eq!(finding["filePath"], "src/lib.rs");
    assert_eq!(finding["rangeLabel"], "L12");
    assert_eq!(finding["startIndex"], 11);
    assert_eq!(finding["text"], "octo: Pass the clock in.\nmaria: Agreed.");

    panel.key("enter", cx);
    let sent = panel.sent();
    let [Command::SendMessage { text, context, .. }] = &sent[..] else {
        panic!("{sent:?}");
    };
    assert_eq!(text, message.trim());
    assert_eq!(context.as_ref().unwrap()["records"], Value::from(records));
}

#[gpui_kit::test]
fn fixing_a_review_quotes_it_and_attaches_the_pull_request(cx: &mut TestAppContext) {
    let panel = Panel::discussed(cx);
    panel.press_named(REVIEW, cx);
    let message = panel.message(cx);
    assert!(
        message.starts_with("Fix the review remark quoted below. "),
        "{message}"
    );
    assert!(
        message.contains(&format!("\n> sam: Add a test. {PULL_REQUEST_CHIP}")),
        "{message}"
    );
    let records = panel.records(cx);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["pullRequest"]["number"], 482);
}

#[gpui_kit::test]
fn checks_and_comments_build_one_message_with_nothing_repeated(cx: &mut TestAppContext) {
    let panel = Panel::discussed(cx);
    for name in [LINUX, THREAD, REVIEW, OUTDATED] {
        panel.press_named(name, cx);
    }
    let message = panel.message(cx);
    for once in [
        "Fix the failing check",
        "Fix the review finding attached",
        "Fix the review remark",
        PULL_REQUEST_CHIP,
        THREAD_CHIP,
        "[#482 state.rs file](",
    ] {
        assert_eq!(count(&message, once), 1, "{once}: {message}");
    }
    assert_eq!(panel.records(cx).len(), 3);
    for name in [REVIEW, LINUX, OUTDATED, THREAD] {
        panel.press_named(name, cx);
    }
    assert_eq!(panel.message(cx), message);
    assert_eq!(panel.records(cx).len(), 3);

    // The thread has a new reply since.
    panel.click("pull-request-refresh", cx);
    let read = panel.only_read();
    panel.activity(&read, conversation(&["Agreed.", "In tests too."]), cx);
    let told = |panel: &Panel, cx: &mut TestAppContext| {
        let records = panel.records(cx);
        let finding = records.iter().find(|r| r["filePath"] == "src/lib.rs");
        finding.unwrap()["text"].clone()
    };
    assert_eq!(
        told(&panel, cx),
        "octo: Pass the clock in.\nmaria: Agreed.",
        "what is attached changes only when asked"
    );
    panel.press_named(THREAD, cx);
    assert_eq!(panel.message(cx), message);
    assert_eq!(panel.records(cx).len(), 3);
    assert_eq!(
        told(&panel, cx),
        "octo: Pass the clock in.\nmaria: Agreed.\nmaria: In tests too."
    );
}

#[gpui_kit::test]
fn a_question_holds_back_fixes_to_comments_alone(cx: &mut TestAppContext) {
    let panel = Panel::with_comments(cx, vec![], conversation(&[]));
    assert!(!panel.has(QUESTION_PENDING, cx));
    panel.question(QuestionState::Pending, cx);
    panel.expect(QUESTION_PENDING, cx);
    panel.expect_disabled(&[THREAD, OUTDATED, REVIEW], cx);
    panel.question(QuestionState::Answered, cx);
    panel.press_named(REVIEW, cx);
    assert!(panel.message(cx).contains("> sam: Add a test."));
}

#[gpui_kit::test]
fn comments_offer_no_fix_in_a_thread_without_a_composer(cx: &mut TestAppContext) {
    let panel = Panel::discussed(cx);
    panel.push(
        Update::SurfaceLoaded {
            thread_id: ThreadId::new("t-sidebar"),
            surface: Some(Surface::Terminal),
        },
        cx,
    );
    panel.expect("Review by sam: Changes requested", cx);
    panel.expect_none(" in this thread", cx);
}

#[gpui_kit::test]
fn a_fix_waits_until_the_pull_request_itself_is_read(cx: &mut TestAppContext) {
    let why = "The pull request's branch isn't known yet, so a fix can't be asked for. Refresh to read it again.";
    let panel = Panel::open(cx);
    let read = panel.only_read();
    panel.activity(&read, conversation(&[]), cx);
    panel.fail(&read, ReadFailure::Other("Boom.".into()), cx);
    panel.expect(why, cx);
    panel.expect_disabled(&[THREAD, REVIEW], cx);
    panel.question(QuestionState::Pending, cx);
    panel.expect(QUESTION_PENDING, cx);
    panel.question(QuestionState::Answered, cx);

    panel.click("pull-request-refresh", cx);
    let read = panel.only_read();
    let detail = detail("open", Some(1_000), vec![]);
    panel.answer(&read, PullRequestAnswer::Detail(Ok(Box::new(detail))), cx);
    assert!(!panel.has(why, cx));
    panel.press_named(THREAD, cx);
    assert_eq!(panel.records(cx).len(), 2);
}

#[gpui_kit::test]
fn comments_offer_no_fix_when_the_link_says_the_pull_request_is_finished(cx: &mut TestAppContext) {
    let panel = Panel::open(cx);
    let read = panel.only_read();
    let mut shell = panel.shell("t-sidebar", cx);
    shell.pull_requests.links[0].state = Some(PullRequestState::Merged);
    panel.push(Update::ThreadUpserted(shell), cx);
    panel.activity(&read, conversation(&[]), cx);
    panel.fail(&read, ReadFailure::Other("Boom.".into()), cx);
    panel.expect("Review by sam: Changes requested", cx);
    panel.expect_none(" in this thread", cx);
    panel.expect_none("a fix can't be asked for", cx);
}

#[gpui_kit::test]
fn a_comments_fix_button_works_from_the_keyboard(cx: &mut TestAppContext) {
    let panel = Panel::discussed(cx);
    step_in(cx, panel.window, &|window, cx| {
        for _ in 0..400 {
            if window.find_by_label(THREAD).focused() == Some(true) {
                return window.press("enter", cx);
            }
            window.press("tab", cx);
            window.render_frame(cx);
        }
        panic!("Tab never reached {THREAD}");
    });
    panel.settle(cx);
    assert_eq!(panel.records(cx).len(), 2);
    assert!(panel.sent().is_empty());
}
