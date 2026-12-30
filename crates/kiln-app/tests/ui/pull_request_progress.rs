//! The label of an item in the Pull request tab that is already in the user's message, or was
//! sent. How a message is read is tested in `kiln-protocol/tests/pull_request_requested.rs`.

use kiln_app::model::{ItemId, ItemKind, QueuedMessage, SessionStatus, ThreadQueue};

use super::pull_request_comments::{activity, review, said, thread};
use super::*;
use kiln_domain::pull_request_watch as watch;

const LINUX: &str = "Check Linux: Failed";
const THREAD: &str = "Comment by octo on src/lib.rs line 12: Unresolved";
const REVIEW: &str = "Review by sam: Changes requested";
const FIX_LINUX: &str = "Fix check Linux in this thread";
const FIX_THREAD: &str = "Fix comment by octo on src/lib.rs line 12 in this thread";
const FIX_REVIEW: &str = "Fix review by sam in this thread";
const IN_MESSAGE: Option<&str> = Some("In your message");
const SENT: Option<&str> = Some("Sent");
const TOLD: Option<&str> = Some("Agent told");
const PR: &str = "https://github.com/pingdotgg/t3code/pull/482";

/// The wake of a watch that found Linux failing at the head commit `abc`, and a comment and a
/// review with these ids.
fn wake(comments: &[&str]) -> watch::Wake {
    let failed = watch::Check {
        name: "Linux".into(),
        status: watch::CheckStatus::Failure,
        url: Some("https://github.com/pingdotgg/t3code/runs/Linux".into()),
        required: None,
        placeholder: false,
    };
    let remarks = comments.iter().map(|id| watch::Remark {
        id: (*id).to_owned(),
        author: Some("octo".into()),
        body: "Pass the clock in.".into(),
        created_at: "2026-12-01T10:00:00Z".into(),
        edited_at: None,
        url: Some(format!("{PR}#{id}")),
        path: None,
        review_state: None,
    });
    let report = watch::Report {
        changes: vec![
            watch::Change::ChecksFailed(vec![failed]),
            watch::Change::Remarks(remarks.collect()),
        ],
        next: serde_json::from_value(json!({
            "startedAt": "2026-12-01T09:00:00Z", "headSha": "abc", "failedChecks": ["Linux"],
            "passed": false, "passedChecks": [], "remarksThrough": "2026-12-01T10:00:00Z",
            "remarkIds": [], "conflicting": false, "wakes": 0,
        }))
        .unwrap(),
        exhausted: false,
    };
    watch::watch_message(482, PR, "main", Some("abc"), &report)
}

/// A review thread with these comments, and a review with this id.
fn conversation(comments: &[&str], review_id: &str) -> Value {
    let comments = comments
        .iter()
        .map(|id| said(id, "octo", "Pass the clock in.", "2026-12-01T10:00:00Z"))
        .collect();
    let review = review(
        review_id,
        "sam",
        "CHANGES_REQUESTED",
        "Add a test.",
        "2026-12-01T13:00:00Z",
    );
    activity(
        vec![thread("t1", "src/lib.rs", Some(12), comments)],
        vec![review],
    )
}

/// A `Command::SendMessage`, as the server's queue then holds it.
fn queued(sent: &Command) -> QueuedMessage {
    let Command::SendMessage {
        message_id,
        text,
        context,
        ..
    } = sent
    else {
        panic!("{sent:?}");
    };
    QueuedMessage {
        run_id: "r1".into(),
        message_id: message_id.clone(),
        text: text.clone(),
        attachments: Vec::new(),
        context: context.clone(),
    }
}

/// 23 findings, and the request T3 writes for them, which holds 20.
fn t3_fix_all() -> Value {
    let cases: Value = serde_json::from_str(include_str!(
        "../../../kiln-protocol/tests/fixtures/pull_request_requested.json"
    ))
    .unwrap();
    cases[0].clone()
}

/// The item of the nth thread in [`t3_fix_all`].
fn nth_thread(n: usize) -> String {
    format!("Comment by octo on src/file{n}.rs line {n}: Unresolved")
}

impl Panel {
    /// The tab with the findings of [`t3_fix_all`], and the names of the 20 items a request for
    /// all of them holds: every check and review, and the last three threads.
    fn over_the_limit(cx: &mut TestAppContext) -> (Self, Vec<String>) {
        let case = t3_fix_all();
        let list = |key: &str| case[key].as_array().unwrap().clone();
        let panel = Self::with_comments(
            cx,
            list("checks"),
            activity(list("reviewThreads"), list("comments")),
        );
        assert_eq!(panel.tab(cx).as_deref(), Some("Pull request · 23"));
        let named = ["Check job 1: Failed. Failing after 3m".to_owned()]
            .into_iter()
            .chain((2..=12).map(|n| format!("Check job {n}: Failed")))
            .chain((1..=5).map(|n| format!("Review by reviewer{n}: Changes requested")))
            .chain((4..=6).map(nth_thread))
            .collect();
        (panel, named)
    }

    #[track_caller]
    fn expect_over_the_limit(
        &self,
        named: &[String],
        label: Option<&str>,
        cx: &mut TestAppContext,
    ) {
        for item in named {
            assert_eq!(self.label_of(item, cx).as_deref(), label, "{item}");
        }
        for item in (1..=3).map(nth_thread) {
            assert_eq!(self.label_of(&item, cx), None, "{item} was left out");
        }
    }

    /// The tab with Linux and macOS failing, a review thread and a review.
    fn reviewed(cx: &mut TestAppContext) -> Self {
        Self::with_comments(
            cx,
            vec![check("Linux", "failure"), check("macOS", "failure")],
            conversation(&["c1"], "r1"),
        )
    }

    /// The label of the item with this name.
    #[track_caller]
    fn label_of(&self, item: &str, cx: &mut TestAppContext) -> Option<String> {
        let names = self.names(cx);
        let labels: Vec<Option<String>> = names
            .iter()
            .filter_map(|name| name.strip_prefix(item))
            .map(|rest| rest.strip_prefix(". ").map(str::to_owned))
            .collect();
        assert_eq!(labels.len(), 1, "{item:?} in {names:#?}");
        labels[0].clone()
    }

    /// The labels of Linux, the review thread and the review.
    #[track_caller]
    fn expect_labels(&self, labels: [Option<&str>; 3], cx: &mut TestAppContext) {
        let shown = [LINUX, THREAD, REVIEW].map(|item| self.label_of(item, cx));
        assert_eq!(shown.each_ref().map(Option::as_deref), labels);
    }

    fn ask_for_all_three(&self, cx: &mut TestAppContext) {
        for fix in [FIX_LINUX, FIX_THREAD, FIX_REVIEW] {
            self.press_named(fix, cx);
        }
    }

    /// Sends the message, and gives the command that does.
    fn send(&self, cx: &mut TestAppContext) -> Command {
        self.key("enter", cx);
        let mut sent = self.sent();
        assert_eq!(sent.len(), 1, "{sent:?}");
        sent.remove(0)
    }

    fn clear_message(&self, cx: &mut TestAppContext) {
        self.key("secondary-a", cx);
        self.key("backspace", cx);
        assert_eq!(self.message(cx), "");
    }

    fn queue(&self, messages: Vec<QueuedMessage>, cx: &mut TestAppContext) {
        let queue = ThreadQueue {
            messages,
            ..Default::default()
        };
        self.push(
            Update::QueueLoaded {
                thread_id: ThreadId::new("t-sidebar"),
                queue,
            },
            cx,
        );
    }

    /// The agent of this thread has had these wakes.
    fn tell(&self, thread: &str, wakes: &[watch::Wake], cx: &mut TestAppContext) {
        let told = watch::Told::in_wakes(wakes.iter().map(|wake| wake.text.as_str()));
        self.push(
            Update::WatchTold {
                thread_id: ThreadId::new(thread),
                told,
            },
            cx,
        );
    }

    /// Reads everything again: these are the head commit and the conversation now.
    fn read_again(&self, head: Option<&str>, said: Value, cx: &mut TestAppContext) {
        self.reads();
        self.click("pull-request-refresh", cx);
        let read = self.only_read();
        let listed = vec![check("Linux", "failure"), check("macOS", "failure")];
        let mut now = detail("open", Some(9_000), listed);
        now.facts.head_sha = head.map(str::to_owned);
        self.answer(&read, PullRequestAnswer::Detail(Ok(Box::new(now))), cx);
        self.activity(&read, said, cx);
    }
}

#[gpui_kit::test]
fn items_say_that_they_are_in_the_message_while_it_holds_them(cx: &mut TestAppContext) {
    let panel = Panel::reviewed(cx);
    panel.expect_labels([None; 3], cx);
    panel.press_named(FIX_LINUX, cx);
    panel.expect_labels([IN_MESSAGE, None, None], cx);
    panel.press_named(FIX_THREAD, cx);
    panel.press_named(FIX_REVIEW, cx);
    panel.expect_labels([IN_MESSAGE; 3], cx);
    assert_eq!(panel.label_of("Check macOS: Failed", cx), None);

    // Fix is still there, and adds nothing twice.
    let message = panel.message(cx);
    panel.ask_for_all_three(cx);
    assert_eq!(panel.message(cx), message);

    panel.clear_message(cx);
    panel.expect_labels([None; 3], cx);
}

#[gpui_kit::test]
fn removing_one_finding_from_the_message_clears_its_label_alone(cx: &mut TestAppContext) {
    let panel = Panel::reviewed(cx);
    panel.press_named(FIX_LINUX, cx);
    panel.press_named(FIX_THREAD, cx);
    panel.expect_labels([IN_MESSAGE, IN_MESSAGE, None], cx);
    // The space after the thread's chip, then the chip.
    panel.key("backspace", cx);
    panel.key("backspace", cx);
    panel.expect_labels([IN_MESSAGE, None, None], cx);
}

#[gpui_kit::test]
fn sent_items_say_so_until_they_are_asked_for_again(cx: &mut TestAppContext) {
    let panel = Panel::reviewed(cx);
    panel.ask_for_all_three(cx);
    panel.send(cx);
    panel.expect_labels([SENT; 3], cx);
    assert_eq!(panel.label_of("Check macOS: Failed", cx), None);

    panel.press_named(FIX_LINUX, cx);
    panel.expect_labels([IN_MESSAGE, SENT, SENT], cx);
    panel.clear_message(cx);
    panel.expect_labels([SENT; 3], cx);

    // Nothing changed on GitHub.
    panel.read_again(Some("abc"), conversation(&["c1"], "r1"), cx);
    panel.expect_labels([SENT; 3], cx);

    // Another thread has its own messages.
    let mut shell = panel.shell("t-relay", cx);
    shell.pull_requests = panel.shell("t-sidebar", cx).pull_requests;
    shell.project_id = panel.shell("t-sidebar", cx).project_id;
    panel.push(Update::ThreadUpserted(shell), cx);
    panel.click("thread-t-relay", cx);
    panel.expect_labels([None; 3], cx);
}

#[gpui_kit::test]
fn a_new_head_commit_clears_sent_from_checks_only(cx: &mut TestAppContext) {
    let panel = Panel::reviewed(cx);
    panel.ask_for_all_three(cx);
    panel.send(cx);
    // A server that doesn't say which commit it is says nothing new.
    panel.read_again(None, conversation(&["c1"], "r1"), cx);
    panel.expect_labels([SENT; 3], cx);
    panel.read_again(Some("def"), conversation(&["c1"], "r1"), cx);
    panel.expect_labels([None, SENT, SENT], cx);
    // Going back to the old commit is no reason to say it again.
    panel.read_again(Some("abc"), conversation(&["c1"], "r1"), cx);
    panel.expect_labels([None, SENT, SENT], cx);

    panel.press_named(FIX_LINUX, cx);
    panel.expect_labels([IN_MESSAGE, SENT, SENT], cx);
    panel.send(cx);
    panel.expect_labels([SENT; 3], cx);
}

#[gpui_kit::test]
fn a_new_reply_or_review_clears_sent_from_that_comment(cx: &mut TestAppContext) {
    let panel = Panel::reviewed(cx);
    panel.ask_for_all_three(cx);
    panel.send(cx);
    panel.read_again(Some("abc"), conversation(&["c1", "c2"], "r1"), cx);
    panel.expect_labels([SENT, None, SENT], cx);
    // The reply is deleted, and the reviewer asks for the same again.
    panel.read_again(Some("abc"), conversation(&["c1"], "r2"), cx);
    panel.expect_labels([SENT, None, None], cx);
}

#[gpui_kit::test]
fn a_queued_message_is_sent_until_it_is_removed(cx: &mut TestAppContext) {
    let panel = Panel::reviewed(cx);
    let mut shell = panel.shell("t-sidebar", cx);
    shell.session = Some(SessionStatus::Running);
    panel.push(Update::ThreadUpserted(shell), cx);
    panel.ask_for_all_three(cx);
    let sent = panel.send(cx);
    // The queue as it was before the message reached the server.
    panel.queue(vec![], cx);
    panel.expect_labels([SENT; 3], cx);
    panel.queue(vec![queued(&sent)], cx);
    panel.expect_labels([SENT; 3], cx);
    panel.queue(vec![], cx);
    panel.expect_labels([None; 3], cx);
}

#[gpui_kit::test]
fn a_queued_message_that_starts_stays_sent(cx: &mut TestAppContext) {
    let panel = Panel::reviewed(cx);
    panel.ask_for_all_three(cx);
    let waiting = queued(&panel.send(cx));
    panel.queue(vec![waiting.clone()], cx);
    // The server's queue is told before its conversation.
    panel.queue(vec![], cx);
    panel.push(
        Update::ItemUpserted {
            thread_id: ThreadId::new("t-sidebar"),
            item: Arc::new(kiln_app::model::TranscriptItem {
                turn: Default::default(),
                id: waiting.message_id,
                created_at: Utc::now(),
                kind: ItemKind::UserMessage {
                    text: waiting.text,
                    attachments: Vec::new(),
                    context: Vec::new(),
                },
            }),
        },
        cx,
    );
    panel.expect_labels([SENT; 3], cx);
    panel.queue(vec![], cx);
    panel.expect_labels([SENT; 3], cx);
}

#[gpui_kit::test]
fn a_refused_message_was_not_sent(cx: &mut TestAppContext) {
    let panel = Panel::reviewed(cx);
    panel.press_named(FIX_THREAD, cx);
    let sent = queued(&panel.send(cx));
    panel.expect_labels([None, SENT, None], cx);
    panel.push(
        Update::SendRefused {
            thread_id: ThreadId::new("t-sidebar"),
            message_id: sent.message_id,
            text: sent.text,
            message: "The thread is archived.".into(),
        },
        cx,
    );
    panel.expect_labels([None; 3], cx);
}

#[gpui_kit::test]
fn editing_a_queued_message_changes_what_was_sent(cx: &mut TestAppContext) {
    let panel = Panel::reviewed(cx);
    panel.press_named(FIX_LINUX, cx);
    let waiting = queued(&panel.send(cx));
    panel.queue(vec![waiting.clone()], cx);
    // What is set aside while the queued message is edited is unsent too.
    panel.press_named(FIX_REVIEW, cx);
    panel.click("queued-edit-r1", cx);
    panel.expect_labels([IN_MESSAGE, None, IN_MESSAGE], cx);
    panel.clear_message(cx);
    panel.expect_labels([SENT, None, IN_MESSAGE], cx);
    panel.press_named(FIX_THREAD, cx);
    panel.expect_labels([SENT, IN_MESSAGE, IN_MESSAGE], cx);
    panel.key("enter", cx);
    let sent = panel.sent();
    let [Command::EditQueuedRun { text, context, .. }] = &sent[..] else {
        panic!("{sent:?}");
    };
    let edited = QueuedMessage {
        text: text.clone(),
        context: context.clone(),
        ..waiting
    };
    panel.queue(vec![edited], cx);
    panel.expect_labels([None, SENT, IN_MESSAGE], cx);
}

impl Panel {
    /// The queue now holds the message as the edit just saved leaves it.
    fn save_edit(&self, waiting: QueuedMessage, cx: &mut TestAppContext) -> QueuedMessage {
        self.key("enter", cx);
        let sent = self.sent();
        let [Command::EditQueuedRun { text, context, .. }] = &sent[..] else {
            panic!("{sent:?}");
        };
        let edited = QueuedMessage {
            text: text.clone(),
            context: context.clone(),
            ..waiting
        };
        self.queue(vec![edited.clone()], cx);
        edited
    }
}

/// A reply came after the message was sent, then only the words around the request are changed.
#[gpui_kit::test]
fn editing_the_words_of_a_queued_message_keeps_what_is_news_to_it(cx: &mut TestAppContext) {
    let panel = Panel::reviewed(cx);
    panel.press_named(FIX_THREAD, cx);
    let waiting = queued(&panel.send(cx));
    panel.queue(vec![waiting.clone()], cx);
    panel.expect_labels([None, SENT, None], cx);
    panel.read_again(Some("abc"), conversation(&["c1", "c2"], "r1"), cx);
    panel.expect_labels([None; 3], cx);

    // A finding added by the edit is asked for as it is now.
    panel.click("queued-edit-r1", cx);
    panel.type_in_composer("Be quick.", cx);
    panel.press_named(FIX_REVIEW, cx);
    let waiting = panel.save_edit(waiting, cx);
    panel.expect_labels([None, None, SENT], cx);

    // Asked for again, with the reply.
    panel.click("queued-edit-r1", cx);
    panel.press_named(FIX_THREAD, cx);
    panel.save_edit(waiting, cx);
    panel.expect_labels([None, SENT, SENT], cx);
}

/// The queued message and the draft set aside hold the same review thread, before and after a reply.
#[gpui_kit::test]
fn a_queued_message_keeps_its_attachment_when_the_draft_has_a_newer_one(cx: &mut TestAppContext) {
    let panel = Panel::reviewed(cx);
    panel.press_named(FIX_THREAD, cx);
    let waiting = queued(&panel.send(cx));
    panel.queue(vec![waiting.clone()], cx);
    panel.read_again(Some("abc"), conversation(&["c1", "c2"], "r1"), cx);
    panel.press_named(FIX_THREAD, cx);

    panel.click("queued-edit-r1", cx);
    panel.type_in_composer("Be quick.", cx);
    let edited = panel.save_edit(waiting.clone(), cx);
    assert!(edited.text.contains("Be quick."), "{}", edited.text);
    assert_eq!(edited.context, waiting.context);

    // The draft is back, with the reply.
    let drafted = queued(&panel.send(cx));
    let said = |message: &QueuedMessage| {
        let context = message.context.as_ref().unwrap();
        let records = context["records"].as_array().unwrap().iter();
        let texts = records.filter(|record| record["filePath"] == "src/lib.rs");
        let texts: Vec<_> = texts.map(|r| r["text"].as_str().unwrap()).collect();
        assert_eq!(texts.len(), 1);
        texts[0].matches("octo: ").count()
    };
    assert_eq!((said(&edited), said(&drafted)), (1, 2));
}

/// Two pull requests with a failing Linux each: a request says which check, not which one's.
#[gpui_kit::test]
fn a_check_of_one_pull_request_is_not_taken_for_the_others(cx: &mut TestAppContext) {
    const OTHER: &str = "https://github.com/pingdotgg/t3code/pull/485";
    const WINDOWS: &str = "Check Windows: Failed";
    let panel = Panel::reviewed(cx);
    let mut shell = panel.shell("t-sidebar", cx);
    shell.pull_requests.links[0].title = Some("Fix the sidebar".into());
    let mut other = shell.pull_requests.links[0].clone();
    other.number = 485;
    other.url = OTHER.into();
    other.title = Some("Speed up search".into());
    shell.pull_requests.links.push(other);
    shell.session = Some(SessionStatus::Running);
    panel.push(Update::ThreadUpserted(shell), cx);
    panel.press_named(FIX_LINUX, cx);

    let choose = |from: &'static str, item: &'static str, cx: &mut TestAppContext| {
        panel.press_named(from, cx);
        step_in(cx, panel.window, &|window, cx| {
            click_workspace_menu_item(window, item, cx)
        });
        panel.settle(cx);
    };
    const TO_OTHER: (&str, &str) = (
        "#482 Fix the sidebar, choose a pull request",
        "#485 Speed up search · Open",
    );
    const BACK: (&str, &str) = (
        "#485 Speed up search, choose a pull request",
        "#482 Fix the sidebar · Open",
    );
    panel.reads();
    choose(TO_OTHER.0, TO_OTHER.1, cx);
    let read = panel.only_read();
    let listed = vec![check("Linux", "failure"), check("Windows", "failure")];
    let mut theirs = detail("open", Some(1_000), listed);
    theirs.number = 485;
    theirs.facts.url = OTHER.into();
    theirs.facts.title = "Speed up search".into();
    panel.detail(&read, theirs, cx);
    panel.press_named("Fix check Windows in this thread", cx);
    let both = |cx: &mut TestAppContext| {
        [LINUX, WINDOWS].map(|item| panel.label_of(item, cx).unwrap_or_default())
    };
    assert_eq!(both(cx), ["", "In your message"]);

    let waiting = queued(&panel.send(cx));
    assert_eq!(both(cx), ["", "Sent"]);
    panel.queue(vec![waiting.clone()], cx);
    assert_eq!(both(cx), ["", "Sent"]);
    // Also while the message is edited, and after.
    panel.click("queued-edit-r1", cx);
    assert_eq!(both(cx), ["", "In your message"]);
    panel.type_in_composer("Be quick.", cx);
    panel.save_edit(waiting, cx);
    assert_eq!(both(cx), ["", "Sent"]);

    choose(BACK.0, BACK.1, cx);
    assert_eq!(panel.label_of(LINUX, cx).as_deref(), SENT);
}

/// **Fix all in this thread**, with 23 items listed: three threads are over its limit.
#[gpui_kit::test]
fn fix_all_labels_what_it_added_and_not_what_was_over_its_limit(cx: &mut TestAppContext) {
    let (panel, named) = Panel::over_the_limit(cx);
    // Tall enough to press the last item's button.
    cx.simulate_window_resize(panel.window.into(), size(px(1200.), px(3000.)));
    panel.settle(cx);
    panel.press_named("Fix all items of pull request #482 in this thread", cx);
    panel.expect_over_the_limit(&named, IN_MESSAGE, cx);
    // One that was left out has its own button.
    panel.press_named(
        "Fix comment by octo on src/file1.rs line 1 in this thread",
        cx,
    );
    let first = "Comment by octo on src/file1.rs line 1: Unresolved";
    assert_eq!(panel.label_of(first, cx).as_deref(), IN_MESSAGE);
    panel.clear_message(cx);
    panel.expect_over_the_limit(&named, None, cx);

    panel.press_named("Fix all items of pull request #482 in this thread", cx);
    panel.send(cx);
    panel.expect_over_the_limit(&named, SENT, cx);
}

/// T3's own request for all findings, which reaches the composer when such a message is edited in
/// the queue. It holds 20 of the 23 findings listed.
#[gpui_kit::test]
fn only_what_a_request_for_all_findings_names_is_labelled(cx: &mut TestAppContext) {
    let case = &t3_fix_all();
    let (panel, named) = Panel::over_the_limit(cx);
    let theirs = QueuedMessage {
        run_id: "r1".into(),
        message_id: ItemId::new("theirs"),
        text: case["text"].as_str().unwrap().trim().to_owned(),
        attachments: Vec::new(),
        context: Some(json!({"version": 1, "records": case["records"]})),
    };
    panel.queue(vec![theirs.clone()], cx);
    panel.expect_over_the_limit(&named, None, cx);
    panel.click("queued-edit-r1", cx);
    panel.expect_over_the_limit(&named, IN_MESSAGE, cx);
    panel.key("enter", cx);
    panel.queue(vec![theirs], cx);
    panel.expect_over_the_limit(&named, SENT, cx);
}

#[gpui_kit::test]
fn items_a_watch_named_say_that_the_agent_was_told(cx: &mut TestAppContext) {
    let panel = Panel::reviewed(cx);
    panel.tell("t-relay", &[wake(&["c1", "r1"])], cx);
    panel.expect_labels([None; 3], cx);
    // The thread's second comment is the one the wake names.
    panel.tell("t-sidebar", &[wake(&["c2"])], cx);
    panel.expect_labels([TOLD, None, None], cx);
    panel.read_again(Some("abc"), conversation(&["c1", "c2"], "r1"), cx);
    panel.expect_labels([TOLD, TOLD, None], cx);
    panel.tell("t-sidebar", &[wake(&["c2"]), wake(&["r1"])], cx);
    panel.expect_labels([TOLD; 3], cx);
    assert_eq!(panel.label_of("Check macOS: Failed", cx), None);

    // Fix is still there. What the user does about an item says more than the wake.
    panel.ask_for_all_three(cx);
    panel.expect_labels([IN_MESSAGE; 3], cx);
    panel.clear_message(cx);
    panel.expect_labels([TOLD; 3], cx);
    panel.press_named(FIX_LINUX, cx);
    panel.send(cx);
    panel.expect_labels([SENT, TOLD, TOLD], cx);
}

#[gpui_kit::test]
fn a_wake_about_an_older_commit_marks_no_check(cx: &mut TestAppContext) {
    let panel = Panel::reviewed(cx);
    panel.tell("t-sidebar", &[wake(&["c1", "r1"])], cx);
    panel.expect_labels([TOLD; 3], cx);
    panel.read_again(Some("def"), conversation(&["c1"], "r1"), cx);
    panel.expect_labels([None, TOLD, TOLD], cx);
    // Nor when the server doesn't say which commit it is.
    panel.read_again(None, conversation(&["c1"], "r1"), cx);
    panel.expect_labels([None, TOLD, TOLD], cx);
    panel.read_again(Some("abc"), conversation(&["c1"], "r1"), cx);
    panel.expect_labels([TOLD; 3], cx);
}

#[gpui_kit::test]
fn a_check_without_a_page_of_its_own_is_told_too(cx: &mut TestAppContext) {
    let mut linux = check("Linux", "failure");
    linux["url"] = json!(null);
    let panel = Panel::with_comments(cx, vec![linux], conversation(&["c1"], "r1"));
    let page = " https://github.com/pingdotgg/t3code/runs/Linux";
    let mut wake = wake(&[]);
    wake.text = wake.text.replace(page, "");
    panel.tell("t-sidebar", &[wake], cx);
    panel.expect_labels([TOLD, None, None], cx);
}

/// A check's run on one commit.
fn run_of(name: &str, run: &str) -> Value {
    let mut check = check(name, "failure");
    check["url"] = json!(format!("https://github.com/pingdotgg/t3code/runs/{run}"));
    check
}

/// The checks can show a new commit's failures while the detail still names the commit before.
#[gpui_kit::test]
fn a_fix_sent_before_the_detail_names_the_new_commit_stays_sent(cx: &mut TestAppContext) {
    let panel = Panel::reviewed(cx);
    let mut unlinked = check("Unlinked", "failure");
    unlinked["url"] = json!(null);
    // macOS is as it was on the old commit.
    let listed = vec![
        run_of("Linux", "linux-on-def"),
        check("macOS", "failure"),
        unlinked,
    ];
    panel.wait(60, cx);
    let read = panel.only_read();
    panel.checks(&read, checks("open", Some(2_000), listed.clone()), cx);
    let late = panel.only_read();
    for fix in [
        FIX_LINUX,
        "Fix check macOS in this thread",
        "Fix check Unlinked in this thread",
    ] {
        panel.press_named(fix, cx);
    }
    panel.send(cx);
    let label = |item: &str, cx: &mut TestAppContext| panel.label_of(item, cx);
    for item in [LINUX, "Check macOS: Failed", "Check Unlinked: Failed"] {
        assert_eq!(label(item, cx).as_deref(), SENT, "{item}");
    }

    let at = |head: &str, observed: i64, listed: &[Value]| {
        let mut now = detail("open", Some(observed), listed.to_vec());
        now.facts.head_sha = Some(head.into());
        PullRequestAnswer::Detail(Ok(Box::new(now)))
    };
    panel.answer(&late, at("def", 3_000, &listed), cx);
    assert_eq!(label(LINUX, cx).as_deref(), SENT, "it failed on def");
    // Its page was there on the old commit, so this may be another failure.
    assert_eq!(label("Check macOS: Failed", cx), None);
    // Nothing says which commit this was about.
    assert_eq!(label("Check Unlinked: Failed", cx), None);

    // The next commit is news, though the check still names the same page.
    panel.reads();
    panel.click("pull-request-refresh", cx);
    let read = panel.only_read();
    panel.answer(&read, at("fed", 4_000, &listed), cx);
    assert_eq!(label(LINUX, cx), None);
}

#[gpui_kit::test]
fn another_run_on_the_new_commit_is_not_the_one_that_was_sent(cx: &mut TestAppContext) {
    let panel = Panel::reviewed(cx);
    panel.wait(60, cx);
    let read = panel.only_read();
    // Run again on the old commit.
    let rerun = vec![run_of("Linux", "linux-again")];
    panel.checks(&read, checks("open", Some(2_000), rerun), cx);
    let late = panel.only_read();
    panel.press_named(FIX_LINUX, cx);
    panel.send(cx);
    let mut now = detail("open", Some(3_000), vec![run_of("Linux", "linux-on-def")]);
    now.facts.head_sha = Some("def".into());
    panel.answer(&late, PullRequestAnswer::Detail(Ok(Box::new(now))), cx);
    assert_eq!(panel.label_of(LINUX, cx), None);
}
