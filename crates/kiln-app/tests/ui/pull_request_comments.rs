//! The unresolved review comments in the Pull request tab, below the failing checks.

use super::*;
use PullRequestMethod::Activity;
use kiln_protocol::pull_request::PullRequestActivity;

const PR: &str = "https://github.com/pingdotgg/t3code/pull/482";

/// A comment as T3's contract writes it, by `author`, said at `at`.
pub(super) fn said(id: &str, author: &str, body: &str, at: &str) -> Value {
    json!({"id": id, "author": {"login": author, "name": null, "avatarUrl": null}, "body": body,
           "createdAt": at, "url": format!("{PR}#{id}")})
}

pub(super) fn thread(id: &str, path: &str, line: Option<u64>, comments: Vec<Value>) -> Value {
    json!({"id": id, "path": path, "line": line, "side": "right", "isResolved": false,
           "isOutdated": false, "comments": comments})
}

pub(super) fn review(id: &str, author: &str, state: &str, body: &str, at: &str) -> Value {
    with(
        said(id, author, body, at),
        json!({"kind": "review", "path": null, "reviewState": state}),
    )
}

pub(super) fn with(mut value: Value, fields: Value) -> Value {
    let fields = fields.as_object().unwrap().clone();
    value.as_object_mut().unwrap().extend(fields);
    value
}

pub(super) fn activity(threads: Vec<Value>, comments: Vec<Value>) -> Value {
    json!({"comments": comments, "commentCount": 0, "commentsTruncated": false,
           "reviewThreads": threads, "commits": []})
}

impl Panel {
    pub(super) fn activity(&self, read: &Read, activity: Value, cx: &mut TestAppContext) {
        let activity: PullRequestActivity = serde_json::from_value(activity).unwrap();
        self.answer(read, PullRequestAnswer::Activity(Ok(activity.into())), cx);
    }

    pub(super) fn activity_fails(&self, read: &Read, reason: &str, cx: &mut TestAppContext) {
        let failure = ReadFailure::Other(reason.into());
        self.answer(read, PullRequestAnswer::Activity(Err(failure)), cx);
    }

    /// The detail alone: the review comments are still to come.
    pub(super) fn detail_alone(
        &self,
        read: &Read,
        detail: PullRequestDetail,
        cx: &mut TestAppContext,
    ) {
        self.answer(read, PullRequestAnswer::Detail(Ok(Box::new(detail))), cx);
    }

    /// Opens the tab and answers every read.
    pub(super) fn with_comments(cx: &mut TestAppContext, listed: Vec<Value>, said: Value) -> Self {
        let panel = Panel::open(cx);
        let read = panel.only_read();
        panel.detail_alone(&read, detail("open", Some(1_000), listed.clone()), cx);
        panel.activity(&read, said, cx);
        let read = panel.only_read();
        panel.checks(&read, checks("open", Some(1_000), listed), cx);
        assert!(panel.reads().is_empty());
        panel
    }

    #[track_caller]
    pub(super) fn expect_none(&self, part: &str, cx: &mut TestAppContext) {
        let names = self.names(cx);
        let found = names.iter().find(|name| name.contains(part));
        assert_eq!(found, None, "{part:?} is shown");
    }

    /// Where this name comes among those on screen, from the top.
    #[track_caller]
    fn top(&self, name: &'static str, cx: &mut TestAppContext) -> f32 {
        let mut top = 0.;
        step_in(cx, self.window, &|window, _| {
            window.find_by_label(name);
        });
        cx.update_window(self.window.into(), |_, window, _| {
            top = window.find_by_label(name).bounds().top().as_f32();
        })
        .unwrap();
        top
    }
}

fn all_methods(read: &Read) -> Vec<PullRequestMethod> {
    read.reads.iter().map(|(method, _)| *method).collect()
}

#[gpui_kit::test]
fn unresolved_threads_are_listed_with_their_replies(cx: &mut TestAppContext) {
    let resolved = with(
        thread(
            "t3",
            "src/old.rs",
            Some(1),
            vec![said("c4", "octo", "Settled", "2026-12-01T09:00:00Z")],
        ),
        json!({"isResolved": true}),
    );
    let outdated = with(
        thread(
            "t2",
            "src/state.rs",
            Some(7),
            vec![said("c3", "maria", "Unused?", "2026-12-01T08:00:00Z")],
        ),
        json!({"isOutdated": true, "side": "left"}),
    );
    let chatter = with(
        said("i1", "sam", "Nice work", "2026-12-01T07:00:00Z"),
        json!({"kind": "issue-comment", "path": null, "reviewState": null}),
    );
    // Later by the clock, though its text sorts first.
    let first = said(
        "c1",
        "octo",
        "Pass the clock in.",
        "2026-12-01T02:00:00-08:00",
    );
    let panel = Panel::with_comments(
        cx,
        vec![check("Linux", "failure")],
        activity(
            vec![
                thread(
                    "t1",
                    "src/lib.rs",
                    Some(12),
                    vec![
                        first,
                        said("c2", "maria", "Agreed.", "2026-12-01T11:00:00Z"),
                    ],
                ),
                outdated,
                resolved,
            ],
            vec![chatter],
        ),
    );
    let ours = "Comment by octo on src/lib.rs line 12: Unresolved";
    let theirs = "Comment by maria on src/state.rs line 7 (before): Unresolved, Outdated";
    for name in [
        ours,
        theirs,
        "octo: Pass the clock in.",
        "maria: Agreed.",
        "maria: Unused?",
    ] {
        panel.expect(name, cx);
    }
    panel.expect_none("Settled", cx);
    panel.expect_none("Nice work", cx);
    panel.expect_none("Nothing to fix", cx);
    assert_eq!(panel.tab(cx).as_deref(), Some("Pull request · 3"));
    // Failing checks first, then comments, oldest first.
    let check = panel.top("Check Linux: Failed", cx);
    let (ours, theirs) = (panel.top(ours, cx), panel.top(theirs, cx));
    assert!(check < theirs && theirs < ours, "{check} {theirs} {ours}");
}

#[gpui_kit::test]
fn a_reviewers_latest_verdict_is_listed_when_it_asks_for_changes(cx: &mut TestAppContext) {
    let at = |hour: u32| format!("2026-12-01T{hour:02}:00:00Z");
    let changes = "CHANGES_REQUESTED";
    let panel = Panel::with_comments(
        cx,
        vec![check("Linux", "success")],
        activity(
            vec![],
            vec![
                // Still asks, whatever was remarked since; the host's order doesn't matter.
                review("r2", "octo", changes, "Add a test.", &at(3)),
                review("r1", "octo", "APPROVED", "Fine.", &at(1)),
                review("r3", "octo", "COMMENTED", "By the way.", &at(4)),
                // Approved since, dismissed, and with nothing to say.
                review("r4", "maria", changes, "Rename it.", &at(1)),
                review("r5", "maria", "APPROVED", "Thanks.", &at(2)),
                review("r6", "sam", changes, "Never.", &at(1)),
                review("r7", "sam", "DISMISSED", "Left the team.", &at(2)),
                review("r8", "bot", changes, "<!-- state -->", &at(1)),
            ],
        ),
    );
    panel.expect("Review by octo: Changes requested", cx);
    panel.expect("octo: Add a test.", cx);
    for quiet in ["Fine", "By the way", "maria", "sam", "bot"] {
        panel.expect_none(quiet, cx);
    }
    assert_eq!(panel.tab(cx).as_deref(), Some("Pull request · 1"));
}

#[gpui_kit::test]
fn text_is_plain_without_html_comments(cx: &mut TestAppContext) {
    let body = "<!-- bot state -->\n**Leaks** ![shot](https://evil.example/x.png)\n<img src=\"https://evil.example/y.png\">";
    let panel = Panel::with_comments(
        cx,
        vec![],
        activity(
            vec![thread(
                "t1",
                "a.rs",
                None,
                vec![
                    said("c1", "octo", body, "2026-12-01T10:00:00Z"),
                    said("c2", "bot", "<!-- only -->", "2026-12-01T10:01:00Z"),
                ],
            )],
            vec![],
        ),
    );
    panel.expect(
        "octo: **Leaks** ![shot](https://evil.example/x.png)\n<img src=\"https://evil.example/y.png\">",
        cx,
    );
    panel.expect("bot: No visible text", cx);
    panel.expect_none("bot state", cx);
}

#[gpui_kit::test]
fn comments_and_the_conversation_open_on_github(cx: &mut TestAppContext) {
    let unsafe_link = with(
        said("c2", "maria", "Two", "2026-12-01T11:00:00Z"),
        json!({"url": "javascript:alert(1)"}),
    );
    let panel = Panel::with_comments(
        cx,
        vec![],
        activity(
            vec![
                thread(
                    "t1",
                    "a.rs",
                    Some(3),
                    vec![said("c1", "octo", "One", "2026-12-01T10:00:00Z")],
                ),
                thread("t2", "a.rs", Some(4), vec![unsafe_link]),
                // The same person on the same line: the names still differ.
                thread(
                    "t3",
                    "a.rs",
                    Some(3),
                    vec![said("c3", "octo", "Three", "2026-12-01T12:00:00Z")],
                ),
            ],
            vec![review(
                "r1",
                "sam",
                "CHANGES_REQUESTED",
                "Four",
                "2026-12-01T13:00:00Z",
            )],
        ),
    );
    assert_eq!(cx.opened_url(), None, "nothing opens by itself");
    let links = [
        (
            "Open comment by octo on a.rs line 3, number 1 on GitHub",
            "#c1",
        ),
        ("Open comment by maria on a.rs line 4 on GitHub", ""),
        (
            "Open comment by octo on a.rs line 3, number 2 on GitHub",
            "#c3",
        ),
        ("Open review by sam on GitHub", "#r1"),
        ("Open the conversation of pull request #482 on GitHub", ""),
    ];
    for (name, anchor) in links {
        step_in(cx, panel.window, &|window, cx| {
            let role = window.find_by_label(name).role();
            assert_eq!(role, Some(gpui::Role::Button), "{name}");
            click_label(window, name, cx);
        });
        assert_eq!(cx.opened_url(), Some(format!("{PR}{anchor}")), "{name}");
    }
    // The same from the keyboard.
    step_in(cx, panel.window, &|window, cx| {
        for _ in 0..400 {
            if window.find_by_label(links[0].0).focused() == Some(true) {
                return window.press("enter", cx);
            }
            window.press("tab", cx);
            window.render_frame(cx);
        }
        panic!("Tab never reached it");
    });
    assert_eq!(cx.opened_url(), Some(format!("{PR}#c1")));
}

#[gpui_kit::test]
fn a_partly_read_review_says_so(cx: &mut TestAppContext) {
    let part = "Only part of the review could be read. There may be more comments on GitHub.";
    let long = with(
        thread(
            "t1",
            "a.rs",
            Some(3),
            vec![said("c1", "octo", "One", "2026-12-01T10:00:00Z")],
        ),
        json!({"commentCount": 3}),
    );
    for (partly, listed) in [
        (activity(vec![long], vec![]), true),
        (
            with(activity(vec![], vec![]), json!({"commentsTruncated": true})),
            false,
        ),
        (
            with(
                activity(vec![], vec![]),
                json!({"reviewThreadsTruncated": true}),
            ),
            false,
        ),
    ] {
        let panel = Panel::with_comments(cx, vec![check("Linux", "success")], partly);
        panel.expect(part, cx);
        if listed {
            panel.expect("2 more replies on GitHub", cx);
        } else {
            // It can't be known that nothing is left.
            panel.expect("Nothing to fix so far.", cx);
        }
    }
    let panel = Panel::with_comments(
        cx,
        vec![check("Linux", "success")],
        activity(vec![], vec![]),
    );
    panel.expect_none("Only part", cx);
    panel.expect("Nothing to fix.", cx);
}

#[gpui_kit::test]
fn comments_are_read_with_the_detail(cx: &mut TestAppContext) {
    let panel = Panel::open(cx);
    let read = panel.only_read();
    assert_eq!(all_methods(&read), [Detail, Activity]);
    let listed = vec![check("Linux", "success")];
    panel.detail(&read, detail("open", Some(1_000), listed.clone()), cx);
    let mut read = panel.only_read();
    // The checks come round many times, the comments not once.
    for _ in 0..9 {
        assert_eq!(all_methods(&read), [Checks]);
        panel.checks(&read, checks("open", Some(1_000), listed.clone()), cx);
        panel.wait(60, cx);
        read = panel.only_read();
    }
    panel.checks(&read, checks("open", Some(1_000), listed), cx);
    panel.wait(60, cx);
    assert_eq!(all_methods(&panel.only_read()), [Detail, Activity, Checks]);

    // News of the link reads them at once, and so does Refresh.
    let mut shell = panel.shell("t-sidebar", cx);
    shell.pull_requests.links[0].snapshot = Some(snapshot("open"));
    panel.push(Update::ThreadUpserted(shell), cx);
    assert_eq!(all_methods(&panel.only_read()), [Detail, Activity, Checks]);
    panel.click("pull-request-refresh", cx);
    let read = panel.only_read();
    assert_eq!(all_methods(&read), [Detail, Activity, Checks]);
    assert!(read.invalidate);

    // Off screen, a failure isn't tried again.
    panel.activity_fails(&read, "No.", cx);
    panel.show(PanelView::Changes, cx);
    panel.wait(3_600, cx);
    assert!(panel.reads().is_empty());
}

#[gpui_kit::test]
fn checks_are_shown_when_the_comments_cannot_be_read(cx: &mut TestAppContext) {
    let panel = Panel::open(cx);
    let first = panel.only_read();
    let listed = vec![check("Linux", "success")];
    panel.detail_alone(&first, detail("open", Some(1_000), listed.clone()), cx);
    let read = panel.only_read();
    panel.checks(&read, checks("open", Some(1_000), listed), cx);
    panel.expect("Reading review comments", cx);
    panel.expect("No checks are failing.", cx);
    panel.expect_none("Nothing to fix", cx);

    panel.activity_fails(&first, "GitHub API rate limit exceeded.", cx);
    panel.expect(
        "Couldn't read the review comments. GitHub API rate limit exceeded.",
        cx,
    );
    panel.expect("No checks are failing.", cx);
    panel.expect_none("Nothing to fix", cx);
    panel.expect_none("Reading review comments", cx);

    // It is tried again by itself.
    panel.wait(60, cx);
    let read = panel.only_read();
    assert!(all_methods(&read).contains(&Activity));
    assert!(!all_methods(&read).contains(&Detail));
    let comment = thread(
        "t1",
        "a.rs",
        Some(3),
        vec![said("c1", "octo", "One", "2026-12-01T10:00:00Z")],
    );
    panel.activity(&read, activity(vec![comment], vec![]), cx);
    panel.expect("octo: One", cx);
    panel.expect_none("Couldn't read", cx);

    // A later failure keeps what was read, and says when that was.
    panel.click("pull-request-refresh", cx);
    let read = panel.only_read();
    panel.activity_fails(&read, "Boom.", cx);
    panel.expect("octo: One", cx);
    let names = panel.names(cx);
    assert!(
        names.iter().any(|name| name
            .starts_with("Couldn't refresh the review comments. Boom. These were read at ")),
        "{names:#?}"
    );
    assert_eq!(panel.tab(cx).as_deref(), Some("Pull request · 1"));
}

#[gpui_kit::test]
fn comments_are_shown_when_the_checks_cannot_be_read(cx: &mut TestAppContext) {
    let panel = Panel::open(cx);
    let read = panel.only_read();
    let comment = thread(
        "t1",
        "a.rs",
        Some(3),
        vec![said("c1", "octo", "One", "2026-12-01T10:00:00Z")],
    );
    panel.activity(&read, activity(vec![comment], vec![]), cx);
    panel.fail(&read, ReadFailure::Other("Boom.".into()), cx);
    panel.expect("Couldn't read the checks. Boom.", cx);
    panel.expect("octo: One", cx);
    assert_eq!(panel.tab(cx).as_deref(), Some("Pull request · 1"));

    // With no comments either, that isn't taken for nothing to fix.
    panel.click("pull-request-refresh", cx);
    let read = panel.only_read();
    panel.activity(&read, activity(vec![], vec![]), cx);
    panel.expect("No unresolved review comments.", cx);
    panel.expect("Couldn't read the checks. Boom.", cx);
    panel.expect_none("Nothing to fix", cx);
}

#[gpui_kit::test]
fn a_long_comment_stays_inside_the_panel(cx: &mut TestAppContext) {
    let name = "Open comment by octo on a.rs line 3 on GitHub";
    let long = "Keep the sidebar in step with the server. ".repeat(40) + &"x".repeat(400);
    let path = thread(
        "t1",
        "a.rs",
        Some(3),
        vec![said("c1", "octo", &long, "2026-12-01T10:00:00Z")],
    );
    let panel = Panel::with_comments(cx, vec![], activity(vec![path], vec![]));
    step_in(cx, panel.window, &|window, _| {
        let edge = window.find("right-panel").bounds().right();
        assert!(window.find_by_label(name).bounds().right() <= edge);
        assert!(window.find("pull-request-comment-0-0").bounds().right() <= edge);
    });
}
