//! The right panel's Pull request tab: the failing checks of the thread's pull request, read
//! through the [`Backend`](kiln_app::backend::Backend) seam while the tab is on screen.

use std::time::Duration;

use gpui_kit::test::TestQueryExt as _;
use kiln_app::model::pull_request_panel::{
    PullRequestAnswer, PullRequestMethod, PullRequestTarget, ReadFailure,
};
use kiln_app::model::{
    BranchPullRequest, EnvironmentId, PanelView, PullRequestState, ThreadPullRequests, ThreadShell,
};
use kiln_protocol::orchestration::PullRequestKey;
use kiln_protocol::pull_request::{PullRequestChecks, PullRequestDetail};
use serde_json::{Value, json};

use super::*;

#[path = "pull_request_fix.rs"]
mod fix;
#[path = "pull_request_fix_all.rs"]
mod fix_all;
#[path = "pull_request_fix_comments.rs"]
mod fix_comments;
#[path = "pull_request_picker.rs"]
mod picker;
#[path = "pull_request_progress.rs"]
mod progress;
#[path = "pull_request_comments.rs"]
mod pull_request_comments;

/// A pull request on github.com that only the thread's branch has.
fn branch_only(repository: &str, number: u64) -> BranchPullRequest {
    BranchPullRequest {
        key: PullRequestKey {
            host: "github.com".into(),
            repository: repository.into(),
            number,
        },
        url: format!("https://github.com/{repository}/pull/{number}"),
    }
}

const TAB: &str = "right-panel-pull-request";

/// A check as T3's contract writes it.
fn check(name: &str, status: &str) -> Value {
    json!({"name": name, "status": status, "description": null,
           "url": format!("https://github.com/pingdotgg/t3code/runs/{name}")})
}

/// `PullRequestDetail` with these checks, read by the server at `observed_at`.
fn detail(state: &str, observed_at: Option<i64>, checks: Vec<Value>) -> PullRequestDetail {
    let mut detail = json!({
        "provider": "github",
        "capabilities": {
            "diff": false, "comment": false, "actions": [], "mergeMethods": [], "search": false,
            "review": {"inlineComment": false, "reply": false, "resolve": false, "verdicts": []},
            "reviewers": {"request": false, "listCandidates": false},
        },
        "viewerPermissions": {
            "actions": [], "comment": false, "resolve": false, "verdicts": [],
            "requestReviewers": false,
        },
        "mergeCapabilities": {"merge": false, "squash": false, "rebase": false},
        "projectId": "p-t3code", "projectTitle": "t3code", "workspaceRoot": "/w",
        "repository": "pingdotgg/t3code", "number": 482, "title": "Fix the sidebar", "body": "",
        "url": "https://github.com/pingdotgg/t3code/pull/482", "author": null, "state": state,
        "isDraft": false, "mergeability": "unknown", "additions": 1, "deletions": 1,
        "changedFiles": 1, "headBranch": "fix", "headSha": "abc", "baseBranch": "main",
        "createdAt": "2026-12-01T10:00:00Z", "updatedAt": "2026-12-01T10:00:00Z",
        "mergedAt": null, "closedAt": null, "reviewers": [], "labels": [], "checks": checks,
    });
    if let Some(at) = observed_at {
        detail["observedAt"] = json!(at);
    }
    serde_json::from_value(detail).unwrap()
}

fn checks(state: &str, observed_at: Option<i64>, checks: Vec<Value>) -> PullRequestChecks {
    let mut value = json!({"state": state, "checks": checks});
    if let Some(at) = observed_at {
        value["observedAt"] = json!(at);
    }
    serde_json::from_value(value).unwrap()
}

/// One `Command::ReadPullRequest` the app sent.
#[derive(Clone, Debug)]
struct Read {
    target: PullRequestTarget,
    reads: Vec<(PullRequestMethod, u64)>,
    invalidate: bool,
}

impl Read {
    fn number(&self) -> u64 {
        self.target.reference.number
    }

    /// What it reads of the checks. The review comments have tests of their own
    /// ([`pull_request_comments`]).
    fn methods(&self) -> Vec<PullRequestMethod> {
        self.reads
            .iter()
            .map(|(method, _)| *method)
            .filter(|method| *method != PullRequestMethod::Activity)
            .collect()
    }

    fn request(&self, method: PullRequestMethod) -> u64 {
        self.reads.iter().find(|(m, _)| *m == method).unwrap().1
    }
}

struct Panel {
    window: WindowHandle<Root>,
    workspace: Entity<Workspace>,
    commands: Rc<RefCell<Vec<Command>>>,
    pushed: Pushed,
}

use PullRequestMethod::{Checks, Detail};

impl Panel {
    /// The app on the demo's thread with the open pull request #482, the panel closed.
    fn closed(cx: &mut TestAppContext) -> Self {
        let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
        let panel = Panel {
            window,
            workspace,
            commands,
            pushed,
        };
        frame(cx, window);
        panel
    }

    /// The same with the tab open: the first read has been asked for.
    fn open(cx: &mut TestAppContext) -> Self {
        let panel = Self::closed(cx);
        panel.show(PanelView::PullRequest, cx);
        panel
    }

    fn show(&self, view: PanelView, cx: &mut TestAppContext) {
        self.workspace
            .update(cx, |ws, cx| ws.show_right_panel(view, cx));
        self.settle(cx);
    }

    fn settle(&self, cx: &mut TestAppContext) {
        cx.run_until_parked();
        frame(cx, self.window);
    }

    fn click(&self, id: &'static str, cx: &mut TestAppContext) {
        step_in(cx, self.window, &|window, cx| window.click(id, cx));
        self.settle(cx);
    }

    /// The reads asked for since the last look.
    fn reads(&self) -> Vec<Read> {
        std::mem::take(&mut *self.commands.borrow_mut())
            .into_iter()
            .filter_map(|command| match command {
                Command::ReadPullRequest {
                    target,
                    reads,
                    invalidate,
                } => Some(Read {
                    target,
                    reads,
                    invalidate,
                }),
                _ => None,
            })
            .collect()
    }

    fn only_read(&self) -> Read {
        let reads = self.reads();
        assert_eq!(reads.len(), 1, "{reads:?}");
        reads[0].clone()
    }

    fn push(&self, update: Update, cx: &mut TestAppContext) {
        push(&self.pushed, update);
        self.settle(cx);
    }

    fn answer(&self, read: &Read, answer: PullRequestAnswer, cx: &mut TestAppContext) {
        let method = match &answer {
            PullRequestAnswer::Detail(_) => Detail,
            PullRequestAnswer::Checks(_) => Checks,
            PullRequestAnswer::Activity(_) => PullRequestMethod::Activity,
        };
        self.push(
            Update::PullRequestRead {
                target: read.target.clone(),
                request: read.request(method),
                answer,
            },
            cx,
        );
    }

    /// Answers the detail, and that there are no review comments.
    fn detail(&self, read: &Read, detail: PullRequestDetail, cx: &mut TestAppContext) {
        self.answer(read, PullRequestAnswer::Detail(Ok(Box::new(detail))), cx);
        let nothing_said = json!({
            "comments": [], "commentCount": 0, "commentsTruncated": false, "reviewThreads": [],
            "commits": [],
        });
        let nothing_said = serde_json::from_value(nothing_said).unwrap();
        self.answer(read, PullRequestAnswer::Activity(Ok(nothing_said)), cx);
    }

    fn checks(&self, read: &Read, checks: PullRequestChecks, cx: &mut TestAppContext) {
        self.answer(read, PullRequestAnswer::Checks(Ok(Some(checks))), cx);
    }

    fn fail(&self, read: &Read, failure: ReadFailure, cx: &mut TestAppContext) {
        self.answer(read, PullRequestAnswer::Detail(Err(failure)), cx);
    }

    /// Opens the tab and answers its detail read, and the checks read that follows.
    fn showing(cx: &mut TestAppContext, listed: Vec<Value>) -> Self {
        let panel = Self::open(cx);
        let read = panel.only_read();
        panel.detail(&read, detail("open", Some(1_000), listed.clone()), cx);
        let read = panel.only_read();
        panel.checks(&read, checks("open", Some(1_000), listed), cx);
        assert!(panel.reads().is_empty());
        panel
    }

    fn wait(&self, seconds: u64, cx: &mut TestAppContext) {
        cx.executor().advance_clock(Duration::from_secs(seconds));
        self.settle(cx);
    }

    /// The accessible names on screen.
    fn names(&self, cx: &mut TestAppContext) -> Vec<String> {
        let mut names = Vec::new();
        cx.update_window(self.window.into(), |_, window, _| {
            names = window
                .elements()
                .iter()
                .filter_map(|e| e.label().map(|label| label.to_string()))
                .collect();
        })
        .unwrap();
        names
    }

    fn has(&self, name: &str, cx: &mut TestAppContext) -> bool {
        self.names(cx).iter().any(|n| n == name)
    }

    #[track_caller]
    fn expect(&self, name: &str, cx: &mut TestAppContext) {
        let names = self.names(cx);
        assert!(names.iter().any(|n| n == name), "no {name:?} in {names:#?}");
    }

    /// The tab's text, if there is a tab.
    fn tab(&self, cx: &mut TestAppContext) -> Option<String> {
        let mut label = None;
        cx.update_window(self.window.into(), |_, window, _| {
            label = window
                .try_find(TAB)
                .and_then(|tab| tab.label().map(|l| l.to_string()));
        })
        .unwrap();
        label
    }

    fn shell(&self, thread: &str, cx: &mut TestAppContext) -> ThreadShell {
        self.workspace.read_with(cx, |ws, _| {
            ws.state().thread(&ThreadId::new(thread)).unwrap().clone()
        })
    }
}

#[gpui_kit::test]
fn the_tab_is_there_only_for_a_thread_with_a_pull_request(cx: &mut TestAppContext) {
    let panel = Panel::closed(cx);
    panel.show(PanelView::Changes, cx);
    assert_eq!(panel.tab(cx).as_deref(), Some("Pull request"));
    panel.click(TAB, cx);
    assert_eq!(panel.only_read().number(), 482);

    // A thread without one shows its changes instead, and nothing is read.
    panel.click("thread-t-relay", cx);
    assert_eq!(panel.tab(cx), None);
    assert!(
        panel
            .workspace
            .read_with(cx, |ws, _| ws.state().right_panel().shows_changes())
    );
    assert!(
        !panel
            .commands
            .borrow()
            .iter()
            .any(|c| matches!(c, Command::ReadPullRequest { .. }))
    );
    assert!(
        panel
            .commands
            .borrow()
            .iter()
            .any(|c| matches!(c, Command::LoadDiff { .. })),
        "the changes it falls back to are read"
    );

    // Its branch's pull request is enough, though nobody linked it.
    let mut shell = panel.shell("t-relay", cx);
    shell.pull_requests = ThreadPullRequests {
        branch: Some(branch_only("acme/app", 12)),
        ..Default::default()
    };
    panel.reads();
    panel.push(Update::ThreadUpserted(shell), cx);
    assert_eq!(panel.tab(cx).as_deref(), Some("Pull request"));
    let read = panel.only_read();
    assert_eq!(read.number(), 12);
    assert_eq!(read.target.reference.repository, "acme/app");
    assert_eq!(read.target.reference.host.as_deref(), Some("github.com"));
}

#[gpui_kit::test]
fn failing_checks_are_listed_and_the_others_counted(cx: &mut TestAppContext) {
    let mut lint = check("Lint", "cancelled");
    lint["description"] = json!("Cancelled after 3m");
    let panel = Panel::showing(
        cx,
        vec![
            check("Linux", "failure"),
            lint,
            check("macOS", "pending"),
            check("Windows", "pending"),
            check("Deploy", "action-required"),
            check("Format", "success"),
            check("Docs", "skipped"),
            check("Size", "neutral"),
        ],
    );
    assert_eq!(panel.tab(cx).as_deref(), Some("Pull request · 2"));
    panel.expect("Check Linux: Failed", cx);
    panel.expect("Check Lint: Cancelled. Cancelled after 3m", cx);
    panel.expect("2 checks running", cx);
    panel.expect("1 check awaiting action", cx);
    let names = panel.names(cx);
    for quiet in ["macOS", "Windows", "Deploy", "Format", "Docs", "Size"] {
        assert!(
            !names.iter().any(|n| n.contains(quiet)),
            "{quiet} is listed"
        );
    }
}

#[gpui_kit::test]
fn a_check_and_the_pull_request_open_on_github_when_pressed(cx: &mut TestAppContext) {
    let mut plain_http = check("Old CI", "failure");
    plain_http["url"] = json!("http://ci.example.com/1");
    let mut script = check("Script", "failure");
    script["url"] = json!("javascript:alert(1)");
    let panel = Panel::showing(cx, vec![check("Linux", "failure"), plain_http, script]);
    assert_eq!(cx.opened_url(), None, "nothing opens by itself");

    let press = |name: &'static str, cx: &mut TestAppContext| {
        step_in(cx, panel.window, &|window, cx| {
            assert_eq!(
                window.find_by_label(name).role(),
                Some(gpui::Role::Button),
                "{name}"
            );
            click_label(window, name, cx);
        });
        cx.opened_url()
    };
    assert_eq!(
        press("Open check Linux on GitHub", cx).as_deref(),
        Some("https://github.com/pingdotgg/t3code/runs/Linux")
    );
    assert_eq!(
        press("Open pull request #482 on GitHub", cx).as_deref(),
        Some("https://github.com/pingdotgg/t3code/pull/482")
    );
    // A link that isn't https is never followed: the pull request's own checks page stands in.
    for name in ["Open check Old CI on GitHub", "Open check Script on GitHub"] {
        press("Open pull request #482 on GitHub", cx);
        assert_eq!(
            press(name, cx).as_deref(),
            Some("https://github.com/pingdotgg/t3code/pull/482/checks"),
            "{name}"
        );
    }
}

#[gpui_kit::test]
fn a_link_to_another_site_names_that_site(cx: &mut TestAppContext) {
    let on = |name: &str, url: &str| {
        let mut check = check(name, "failure");
        check["url"] = json!(url);
        check
    };
    let panel = Panel::showing(
        cx,
        vec![
            on("Circle", "https://app.circleci.com/jobs/7"),
            on("Trick", "https://github.com@evil.example/pull/482"),
            on("Lookalike", "https://notgithub.com/x"),
            on("Upper", "https://GitHub.com/x"),
            check("Linux", "failure"),
        ],
    );
    for name in [
        "Open check Circle on app.circleci.com",
        "Open check Trick on evil.example",
        "Open check Lookalike on notgithub.com",
        "Open check Upper on GitHub",
        "Open check Linux on GitHub",
    ] {
        panel.expect(name, cx);
    }
}

/// A GitHub Enterprise server is GitHub too, once the host has said that is what it is.
#[gpui_kit::test]
fn a_company_github_is_github(cx: &mut TestAppContext) {
    let panel = Panel::closed(cx);
    let mut shell = panel.shell("t-sidebar", cx);
    let link = &mut shell.pull_requests.links[0];
    link.host = "git.acme.example".into();
    link.url = "https://git.acme.example/pingdotgg/t3code/pull/482".into();
    panel.push(Update::ThreadUpserted(shell), cx);
    panel.show(PanelView::PullRequest, cx);
    panel.expect("Open pull request #482 on git.acme.example", cx);
    let read = panel.only_read();
    let mut linux = check("Linux", "failure");
    linux["url"] = json!("https://git.acme.example/runs/1");
    let mut facts = detail("open", None, vec![linux]);
    facts.facts.url = "https://git.acme.example/pingdotgg/t3code/pull/482".into();
    panel.detail(&read, facts, cx);
    panel.expect("Open pull request #482 on GitHub", cx);
    panel.expect("Open check Linux on GitHub", cx);
}

#[gpui_kit::test]
fn the_controls_work_from_the_keyboard(cx: &mut TestAppContext) {
    let panel = Panel::showing(cx, vec![check("Linux", "failure")]);
    let press = |name: &'static str, cx: &mut TestAppContext| {
        step_in(cx, panel.window, &|window, cx| {
            for _ in 0..400 {
                if window.find_by_label(name).focused() == Some(true) {
                    return window.press("enter", cx);
                }
                window.press("tab", cx);
                window.render_frame(cx);
            }
            panic!("Tab never reached {name}");
        });
        panel.settle(cx);
    };
    press("Open pull request #482 on GitHub", cx);
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://github.com/pingdotgg/t3code/pull/482")
    );
    press("Open check Linux on GitHub", cx);
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://github.com/pingdotgg/t3code/runs/Linux")
    );
    press("Refresh pull request #482", cx);
    assert!(panel.only_read().invalidate);
}

#[gpui_kit::test]
fn a_finished_pull_request_shows_its_state_and_a_link(cx: &mut TestAppContext) {
    for (state, text) in [
        ("merged", "This pull request is merged."),
        ("closed", "This pull request is closed."),
    ] {
        let panel = Panel::open(cx);
        let read = panel.only_read();
        panel.detail(
            &read,
            detail(state, Some(1_000), vec![check("Linux", "failure")]),
            cx,
        );
        panel.expect(text, cx);
        panel.expect("Open pull request #482 on GitHub", cx);
        assert!(!panel.has("Check Linux: Failed", cx));
        assert_eq!(panel.tab(cx).as_deref(), Some("Pull request"));
        // It has nothing more to say, so it isn't read again.
        panel.wait(3_600, cx);
        assert!(panel.reads().is_empty(), "{state}");
    }
}

#[gpui_kit::test]
fn nothing_is_read_while_the_tab_is_off_screen(cx: &mut TestAppContext) {
    let panel = Panel::closed(cx);
    panel.wait(3_600, cx);
    for view in [PanelView::Changes, PanelView::Files, PanelView::Tasks] {
        panel.show(view, cx);
        panel.wait(3_600, cx);
    }
    assert!(panel.reads().is_empty());

    // Opening it reads at once, and opening it again does too, however soon.
    panel.show(PanelView::PullRequest, cx);
    let read = panel.only_read();
    assert!(!read.invalidate);
    let listed = vec![check("Linux", "failure")];
    panel.detail(&read, detail("open", Some(1_000), listed.clone()), cx);
    let read = panel.only_read();
    panel.checks(&read, checks("open", Some(1_000), listed), cx);
    panel.show(PanelView::Changes, cx);
    panel.wait(3_600, cx);
    assert!(panel.reads().is_empty());
    assert_eq!(panel.tab(cx).as_deref(), Some("Pull request · 1"));
    panel.show(PanelView::PullRequest, cx);
    assert_eq!(panel.only_read().methods(), [Detail, Checks]);

    // Settings covers it; closing Settings is seeing the tab again.
    step_in(cx, panel.window, &|window, cx| {
        window.press("secondary-,", cx)
    });
    panel.settle(cx);
    panel.wait(3_600, cx);
    assert!(panel.reads().is_empty());
    step_in(cx, panel.window, &|window, cx| window.press("escape", cx));
    panel.settle(cx);
    assert!(!panel.reads().is_empty());

    // Closing the panel stops the reads.
    panel.click("right-panel-close", cx);
    panel.wait(3_600, cx);
    assert!(panel.reads().is_empty());
}

#[gpui_kit::test]
fn an_open_pull_request_is_read_again_at_its_intervals(cx: &mut TestAppContext) {
    // Not one check has reported yet: 45 seconds.
    let panel = Panel::showing(cx, vec![]);
    let next_checks = |after: u64, answer: Vec<Value>, cx: &mut TestAppContext| {
        panel.wait(after - 1, cx);
        assert!(panel.reads().is_empty(), "before {after} seconds");
        panel.wait(1, cx);
        let read = panel.only_read();
        assert_eq!(read.methods(), [Checks]);
        assert!(!read.invalidate);
        panel.checks(&read, checks("open", Some(2_000), answer.clone()), cx);
        // Checks that changed have the detail read as well.
        for read in panel.reads() {
            assert_eq!(read.methods(), [Detail]);
            panel.detail(&read, detail("open", Some(2_000), answer.clone()), cx);
        }
    };
    next_checks(45, vec![check("Linux", "pending")], cx);
    next_checks(45, vec![check("Linux", "action-required")], cx);
    next_checks(45, vec![check("Linux", "success")], cx);
    next_checks(60, vec![check("Linux", "failure")], cx);
    // The detail, just read, comes round after ten minutes.
    for _ in 0..9 {
        next_checks(60, vec![check("Linux", "failure")], cx);
    }
    panel.wait(60, cx);
    let read = panel.only_read();
    assert_eq!(read.methods(), [Detail, Checks]);
}

#[gpui_kit::test]
fn the_newer_observation_wins(cx: &mut TestAppContext) {
    let failing = |name: &str| vec![check(name, "failure")];
    // The checks were observed after the detail, though the detail answers last.
    let panel = Panel::showing(cx, failing("first"));
    panel.click("pull-request-refresh", cx);
    let read = panel.only_read();
    assert_eq!(read.methods(), [Detail, Checks]);
    panel.checks(&read, checks("open", Some(3_000), failing("newer")), cx);
    panel.detail(&read, detail("open", Some(2_000), failing("older")), cx);
    panel.expect("Check newer: Failed", cx);
    assert!(!panel.has("Check older: Failed", cx));
    // Such a detail is read again, once.
    assert_eq!(panel.only_read().methods(), [Detail]);

    // A detail observed later than the checks wins, whichever answers last.
    panel.click("pull-request-refresh", cx);
    let read = panel.only_read();
    panel.detail(&read, detail("open", Some(5_000), failing("detail")), cx);
    panel.checks(&read, checks("closed", Some(4_000), failing("stale")), cx);
    panel.expect("Check detail: Failed", cx);

    // Without both times, the answer that arrived last does.
    panel.click("pull-request-refresh", cx);
    let read = panel.only_read();
    panel.checks(&read, checks("open", None, failing("early")), cx);
    panel.detail(&read, detail("open", Some(6_000), failing("late")), cx);
    panel.expect("Check late: Failed", cx);
    assert!(!panel.has("Check early: Failed", cx));

    // Merged is final, whatever the checks say of the state.
    panel.click("pull-request-refresh", cx);
    let read = panel.only_read();
    panel.detail(&read, detail("merged", Some(7_000), vec![]), cx);
    panel.checks(&read, checks("open", Some(8_000), vec![]), cx);
    panel.expect("This pull request is merged.", cx);
}

#[gpui_kit::test]
fn refresh_reads_past_the_servers_cache(cx: &mut TestAppContext) {
    let panel = Panel::showing(cx, vec![check("Linux", "failure")]);
    step_in(cx, panel.window, &|window, cx| {
        click_label(window, "Refresh pull request #482", cx)
    });
    panel.settle(cx);
    let read = panel.only_read();
    assert!(read.invalidate);
    assert_eq!(read.number(), 482);
    assert_eq!(read.methods(), [Detail, Checks]);
    panel.detail(&read, detail("open", Some(2_000), vec![]), cx);
    panel.checks(
        &read,
        checks("open", Some(2_000), vec![check("Linux", "success")]),
        cx,
    );
    panel.expect("Nothing to fix.", cx);
}

#[gpui_kit::test]
fn an_empty_list_says_whether_it_is_the_final_result(cx: &mut TestAppContext) {
    let panel = Panel::open(cx);
    panel.expect("Reading pull request #482", cx);
    let read = panel.only_read();
    panel.detail(&read, detail("open", None, vec![]), cx);
    let mut read = panel.only_read();
    assert!(!panel.has("Reading pull request #482", cx));
    let mut placeholder = check("More checks", "action-required");
    placeholder["placeholder"] = json!(true);
    for (listed, says) in [
        (vec![], vec!["No checks have reported yet."]),
        (vec![check("a", "success")], vec!["Nothing to fix."]),
        (
            vec![check("a", "pending")],
            vec!["Nothing to fix so far.", "1 check running"],
        ),
        (
            vec![check("a", "success"), placeholder],
            vec![
                "Nothing to fix so far.",
                "Only some of the checks could be read.",
            ],
        ),
    ] {
        panel.checks(&read, checks("open", None, listed), cx);
        for text in says {
            panel.expect(text, cx);
        }
        assert!(
            !panel.has("1 check awaiting action", cx),
            "a placeholder is no check"
        );
        assert_eq!(panel.tab(cx).as_deref(), Some("Pull request"));
        panel.reads();
        panel.wait(60, cx);
        read = panel.only_read();
    }
}

#[gpui_kit::test]
fn a_failed_first_read_says_why_and_what_to_do(cx: &mut TestAppContext) {
    let panel = Panel::open(cx);
    let mut read = panel.only_read();
    for (failure, says) in [
        (
            ReadFailure::Setup("Run `gh auth login --hostname github.com`.".into()),
            "This Mac can't read this pull request. Run `gh auth login --hostname github.com`.",
        ),
        (
            ReadFailure::Other("GitHub API rate limit exceeded.".into()),
            "GitHub API rate limit exceeded.",
        ),
        (ReadFailure::NotConnected, "This Mac is not connected."),
        (
            ReadFailure::Unsupported,
            "This server can't show pull request checks and comments",
        ),
    ] {
        let unsupported = failure == ReadFailure::Unsupported;
        panel.fail(&read, failure, cx);
        panel.expect(says, cx);
        for clean in ["Nothing to fix.", "No checks have reported yet."] {
            assert!(!panel.has(clean, cx), "{says}");
        }
        assert_eq!(panel.tab(cx).as_deref(), Some("Pull request"));
        if unsupported {
            assert!(!panel.has("Retry reading pull request #482", cx));
            panel.wait(3_600, cx);
            assert!(panel.reads().is_empty(), "asking again would not help");
        } else {
            panel.click("pull-request-retry", cx);
            read = panel.only_read();
            assert!(read.invalidate);
        }
    }
}

#[gpui_kit::test]
fn a_failed_read_is_tried_again_by_itself(cx: &mut TestAppContext) {
    let panel = Panel::open(cx);
    let read = panel.only_read();
    panel.fail(&read, ReadFailure::NotConnected, cx);
    panel.wait(10, cx);
    let read = panel.only_read();
    panel.expect("This Mac is not connected.", cx);
    panel.detail(
        &read,
        detail("open", None, vec![check("Linux", "failure")]),
        cx,
    );
    panel.expect("Check Linux: Failed", cx);
}

#[gpui_kit::test]
fn a_failed_read_keeps_the_last_results(cx: &mut TestAppContext) {
    // Read on 1 January 1970: any day but today is named.
    let panel = Panel::showing(cx, vec![check("Linux", "failure")]);
    let read_at = chrono::DateTime::from_timestamp_millis(1_000)
        .unwrap()
        .with_timezone(&chrono::Local)
        .format("%b %-d, %H:%M");
    panel.expect(&format!("Read {read_at}"), cx);
    panel.wait(60, cx);
    let read = panel.only_read();
    panel.answer(
        &read,
        PullRequestAnswer::Checks(Err(ReadFailure::Other(
            "GitHub API rate limit exceeded.".into(),
        ))),
        cx,
    );
    let stale = format!(
        "Couldn't refresh the checks. GitHub API rate limit exceeded. They were read at {read_at}."
    );
    panel.expect(&stale, cx);
    panel.expect("Check Linux: Failed", cx);
    assert_eq!(panel.tab(cx).as_deref(), Some("Pull request · 1"));

    // The next good answer clears it.
    panel.wait(60, cx);
    let read = panel.only_read();
    panel.checks(&read, checks("open", Some(2_000), vec![]), cx);
    assert!(
        !panel
            .names(cx)
            .iter()
            .any(|n| n.starts_with("Couldn't refresh"))
    );
}

/// Fix asks with the detail's title, branches and commit, so a failed read of it is told even
/// when the checks were read since.
#[gpui_kit::test]
fn a_failed_detail_is_told_while_the_checks_are_read(cx: &mut TestAppContext) {
    let day = |millis: i64| {
        chrono::DateTime::from_timestamp_millis(millis)
            .unwrap()
            .with_timezone(&chrono::Local)
            .format("%b %-d, %H:%M")
            .to_string()
    };
    let listed = vec![check("Linux", "failure")];
    let panel = Panel::showing(cx, listed.clone());
    panel.click("pull-request-refresh", cx);
    let read = panel.only_read();
    let limited = || ReadFailure::Other("GitHub API rate limit exceeded.".into());
    panel.fail(&read, limited(), cx);
    let later = 5 * 86_400_000;
    panel.checks(&read, checks("open", Some(later), listed.clone()), cx);
    let told = format!(
        "Couldn't refresh the pull request itself. GitHub API rate limit exceeded. Its title, branches and commit were read at {}.",
        day(1_000)
    );
    panel.expect(&told, cx);
    panel.expect(&format!("Read {}", day(later)), cx);
    let old = "Couldn't refresh. ";
    assert!(!panel.names(cx).iter().any(|name| name.starts_with(old)));

    // The checks fail as well: each says how old it is.
    panel.click("pull-request-refresh", cx);
    let read = panel.only_read();
    panel.fail(&read, limited(), cx);
    panel.answer(&read, PullRequestAnswer::Checks(Err(limited())), cx);
    panel.expect(&told, cx);
    panel.expect(
        &format!(
            "Couldn't refresh the checks. GitHub API rate limit exceeded. They were read at {}.",
            day(later)
        ),
        cx,
    );

    // The next good detail clears its own.
    panel.wait(60, cx);
    let read = panel.only_read();
    panel.detail(&read, detail("open", Some(later + 1), listed), cx);
    assert!(!panel.has(&told, cx));
}

#[gpui_kit::test]
fn a_server_without_checks_alone_is_read_through_its_detail(cx: &mut TestAppContext) {
    let panel = Panel::closed(cx);
    let mut environment = panel.workspace.read_with(cx, |ws, _| {
        let environments = ws.state().environments();
        let local = environments.iter().find(|e| e.id.as_str() == "env-local");
        local.unwrap().clone()
    });
    environment.pull_request_checks = false;
    panel.push(Update::EnvironmentUpserted(environment), cx);
    panel.show(PanelView::PullRequest, cx);
    let read = panel.only_read();
    assert_eq!(read.target.environment_id, EnvironmentId::new("env-local"));
    panel.detail(
        &read,
        detail("open", None, vec![check("Linux", "failure")]),
        cx,
    );
    panel.expect("Check Linux: Failed", cx);
    panel.wait(599, cx);
    assert!(panel.reads().is_empty());
    panel.wait(1, cx);
    assert_eq!(panel.only_read().methods(), [Detail]);
}

/// The link of `t-sidebar`, as another number.
fn with_number(shell: &mut ThreadShell, number: u64) {
    let link = &mut shell.pull_requests.links[0];
    link.number = number;
    link.url = format!("https://github.com/pingdotgg/t3code/pull/{number}");
    link.title = None;
    link.state = Some(PullRequestState::Open);
}

#[gpui_kit::test]
fn a_late_answer_never_replaces_what_is_on_screen(cx: &mut TestAppContext) {
    let panel = Panel::open(cx);
    let first = panel.only_read();
    // The thread's pull request changes: the new one is read at once.
    let mut shell = panel.shell("t-sidebar", cx);
    with_number(&mut shell, 500);
    panel.push(Update::ThreadUpserted(shell), cx);
    let second = panel.only_read();
    assert_eq!(second.number(), 500);
    panel.detail(
        &first,
        detail("open", None, vec![check("Late", "failure")]),
        cx,
    );
    panel.expect("Reading pull request #500", cx);
    assert!(!panel.has("Check Late: Failed", cx));
    panel.detail(
        &second,
        detail("open", None, vec![check("Mine", "failure")]),
        cx,
    );
    panel.expect("Check Mine: Failed", cx);

    // Another thread's answer comes in while this one is shown.
    panel.reads();
    let mut shell = panel.shell("t-relay", cx);
    shell.pull_requests = panel.shell("t-sidebar", cx).pull_requests;
    with_number(&mut shell, 501);
    panel.push(Update::ThreadUpserted(shell), cx);
    panel.click("thread-t-relay", cx);
    let other = panel.only_read();
    assert_eq!(other.number(), 501);
    panel.click("thread-t-sidebar", cx);
    panel.detail(
        &other,
        detail("open", None, vec![check("Theirs", "failure")]),
        cx,
    );
    panel.expect("Check Mine: Failed", cx);
    assert!(!panel.has("Check Theirs: Failed", cx));

    // And an answer to a request that Refresh has replaced.
    panel.reads();
    panel.click("pull-request-refresh", cx);
    let replaced = panel.only_read();
    let mut shell = panel.shell("t-sidebar", cx);
    shell.pull_requests.links[0].snapshot = Some(snapshot("open"));
    panel.push(Update::ThreadUpserted(shell), cx);
    let latest = panel.only_read();
    panel.detail(
        &latest,
        detail("open", None, vec![check("New", "failure")]),
        cx,
    );
    panel.detail(
        &replaced,
        detail("open", None, vec![check("Old", "failure")]),
        cx,
    );
    panel.expect("Check New: Failed", cx);
}

/// What the server last read of a link.
fn snapshot(state: &str) -> Box<kiln_protocol::orchestration::PullRequestSnapshot> {
    serde_json::from_value(json!({
        "state": state, "title": "Fix the sidebar", "headBranch": "fix", "baseBranch": "main",
        "isDraft": false, "updatedAt": null, "syncedAt": "2026-12-01T10:00:00Z",
    }))
    .unwrap()
}

#[gpui_kit::test]
fn the_servers_news_of_the_pull_request_is_read_at_once(cx: &mut TestAppContext) {
    let panel = Panel::closed(cx);
    let linked = |state: &str, synced: &str, cx: &mut TestAppContext| {
        let mut shell = panel.shell("t-sidebar", cx);
        let mut snapshot = snapshot(state);
        snapshot.synced_at = synced.into();
        shell.pull_requests.links[0].snapshot = Some(snapshot);
        panel.push(Update::ThreadUpserted(shell), cx);
    };
    linked("open", "2026-12-01T10:00:00Z", cx);
    assert!(panel.reads().is_empty());
    panel.show(PanelView::PullRequest, cx);
    let read = panel.only_read();
    panel.detail(&read, detail("open", Some(1_000), vec![]), cx);
    let read = panel.only_read();
    panel.checks(&read, checks("open", Some(1_000), vec![]), cx);
    // Synced again with nothing new: no read.
    linked("open", "2026-12-01T10:01:00Z", cx);
    assert!(panel.reads().is_empty());
    linked("merged", "2026-12-01T10:02:00Z", cx);
    let read = panel.only_read();
    assert_eq!(read.methods(), [Detail, Checks]);
    panel.detail(&read, detail("merged", Some(2_000), vec![]), cx);
    panel.expect("This pull request is merged.", cx);
}

/// The link knows of the merge, but the reads that follow fail.
#[gpui_kit::test]
fn a_merged_link_ends_the_fixes_though_the_refresh_fails(cx: &mut TestAppContext) {
    let panel = Panel::showing(cx, vec![check("Linux", "failure")]);
    panel.expect("Fix check Linux in this thread", cx);
    let mut shell = panel.shell("t-sidebar", cx);
    shell.pull_requests.links[0].snapshot = Some(snapshot("merged"));
    panel.push(Update::ThreadUpserted(shell), cx);
    let read = panel.only_read();
    let failure = || ReadFailure::Other("Boom.".into());
    panel.fail(&read, failure(), cx);
    if read.methods().contains(&Checks) {
        panel.answer(&read, PullRequestAnswer::Checks(Err(failure())), cx);
    }
    panel.expect("This pull request is merged.", cx);
    panel.expect("Pull request #482 is Merged", cx);
    panel.expect_none("Fix check Linux", cx);
    panel.expect_none("Fix all", cx);
}

#[gpui_kit::test]
fn a_long_title_leaves_the_controls_in_view(cx: &mut TestAppContext) {
    let panel = Panel::open(cx);
    let read = panel.only_read();
    let mut long = detail("open", None, vec![]);
    long.facts.title = "Keep the sidebar in step with the server ".repeat(8);
    panel.detail(&read, long, cx);
    step_in(cx, panel.window, &|window, _| {
        let edge = window.find("right-panel").bounds().right();
        for id in ["pull-request-open", "pull-request-refresh"] {
            assert!(window.find(id).bounds().right() <= edge, "{id}");
        }
    });
}

#[gpui_kit::test]
fn however_the_open_thread_changes_the_tab_follows_it(cx: &mut TestAppContext) {
    let panel = Panel::closed(cx);
    // Every thread with a pull request of its own.
    let ids: Vec<String> = demo_snapshot(chrono::Utc::now())
        .threads
        .iter()
        .map(|thread| thread.id.0.clone())
        .collect();
    let number = |id: &str| 600 + ids.iter().position(|other| other == id).unwrap() as u64;
    let with_its_own = |mut shell: ThreadShell, number: u64| {
        shell.pull_requests = ThreadPullRequests {
            branch: Some(branch_only("acme/app", number)),
            ..Default::default()
        };
        shell
    };
    for id in &ids {
        let shell = with_its_own(panel.shell(id, cx), number(id));
        panel.push(Update::ThreadUpserted(shell), cx);
    }
    panel.show(PanelView::PullRequest, cx);
    let open = |cx: &mut TestAppContext| {
        let selected = panel
            .workspace
            .read_with(cx, |ws, _| ws.state().selected().cloned());
        selected.map(|id| id.0)
    };
    let mut last = open(cx).unwrap();
    assert_eq!(panel.only_read().number(), number(&last));
    let key = |keys: &'static str, cx: &mut TestAppContext| {
        step_in(cx, panel.window, &|window, cx| window.press(keys, cx));
        panel.settle(cx);
    };
    let mut moved = |route: &str, cx: &mut TestAppContext| {
        let now = open(cx).unwrap();
        assert_ne!(now, last, "{route}");
        let reads: Vec<_> = panel.reads().iter().map(Read::number).collect();
        assert_eq!(reads, [number(&now)], "{route}");
        panel.expect(&format!("Reading pull request #{}", number(&now)), cx);
        last = now;
    };
    key("secondary-alt-down", cx);
    moved("the next thread", cx);
    key("secondary-alt-down", cx);
    moved("the one after", cx);
    panel.push(Update::ThreadRemoved(ThreadId::new(open(cx).unwrap())), cx);
    // No thread is open, or another one is.
    assert_eq!(panel.tab(cx).is_some(), open(cx).is_some());
    assert_eq!(panel.reads().len(), usize::from(open(cx).is_some()));
    panel.click("thread-t-relay", cx);
    moved("a click", cx);
    let mut snapshot = demo_snapshot(chrono::Utc::now());
    snapshot.threads.retain(|t| t.id.as_str() != "t-relay");
    snapshot.threads = snapshot
        .threads
        .into_iter()
        .map(|thread| {
            let number = number(thread.id.as_str());
            with_its_own(thread, number)
        })
        .collect();
    panel.push(Update::Snapshot(snapshot), cx);
    moved("a snapshot without it", cx);
}

#[gpui_kit::test]
fn a_new_thread_page_has_no_tab_and_the_launched_thread_has_its_own(cx: &mut TestAppContext) {
    let panel = Panel::open(cx);
    panel.reads();
    step_in(cx, panel.window, &|window, cx| {
        window.press("secondary-shift-n", cx)
    });
    panel.settle(cx);
    assert_eq!(panel.tab(cx), None);
    panel.wait(3_600, cx);
    assert!(panel.reads().is_empty());

    panel.workspace.update(cx, |ws, _| {
        assert!(ws.state().is_drafting());
    });
    step_in(cx, panel.window, &|window, cx| {
        let composer = panel.workspace.read(cx).composer_focus_handle(cx);
        composer.focus(window, cx);
    });
    push(&panel.pushed, refs_of("~/projects/kiln"));
    panel.settle(cx);
    step_in(cx, panel.window, &|window, cx| {
        window.input("fix the checks", cx)
    });
    step_in(cx, panel.window, &|window, cx| window.press("enter", cx));
    let launched = panel.commands.borrow().iter().find_map(|c| match c {
        Command::LaunchThread { thread_id, .. } => Some(thread_id.clone()),
        _ => None,
    });
    let mut shell = panel.shell("t-sidebar", cx);
    shell.id = launched.expect("Enter launches the thread");
    with_number(&mut shell, 700);
    panel.push(Update::ThreadUpserted(shell), cx);
    assert_eq!(panel.only_read().number(), 700);
    assert_eq!(panel.tab(cx).as_deref(), Some("Pull request"));
}

/// The answer that lets a new thread start in the project's folder.
fn refs_of(cwd: &str) -> Update {
    use kiln_app::model::{GitRef, RefList};
    Update::RefsLoaded {
        environment_id: EnvironmentId::new("env-local"),
        cwd: cwd.into(),
        query: String::new(),
        cursor: 0,
        result: Ok(RefList {
            is_repo: true,
            has_primary_remote: true,
            refs: vec![GitRef {
                name: "main".into(),
                is_remote: false,
                current: true,
                is_default: true,
                worktree_path: None,
            }],
            next_cursor: None,
            total_count: 1,
        }),
    }
}

/// The checks' own answer doesn't say which commit it is about, so other checks than the detail's
/// may be a new commit's.
#[gpui_kit::test]
fn checks_unlike_the_details_have_the_detail_read_at_once(cx: &mut TestAppContext) {
    let panel = Panel::closed(cx);
    // Only the branch has it, so the server gives no news of it.
    let mut shell = panel.shell("t-sidebar", cx);
    shell.pull_requests = ThreadPullRequests {
        branch: Some(branch_only("pingdotgg/t3code", 482)),
        ..Default::default()
    };
    panel.push(Update::ThreadUpserted(shell), cx);
    panel.show(PanelView::PullRequest, cx);
    let read = panel.only_read();
    let first = vec![check("Linux", "failure"), check("macOS", "success")];
    panel.detail(&read, detail("open", Some(1_000), first.clone()), cx);
    let read = panel.only_read();
    assert_eq!(read.methods(), [Checks]);
    // The same in another order is nothing new.
    let reordered = first.iter().rev().cloned().collect();
    panel.checks(&read, checks("open", Some(2_000), reordered), cx);
    assert!(panel.reads().is_empty());

    let mut url = first.clone();
    url[0]["url"] = json!("https://github.com/pingdotgg/t3code/runs/another");
    let differing = [
        url,
        vec![check("Linux", "failure"), check("macOS", "failure")],
        vec![check("Linux", "failure")],
    ];
    let mut observed = 3_000;
    for listed in differing {
        panel.wait(60, cx);
        let read = panel.only_read();
        assert_eq!(read.methods(), [Checks]);
        panel.checks(&read, checks("open", Some(observed), listed.clone()), cx);
        let read = panel.only_read();
        assert_eq!(read.methods(), [Detail]);
        assert!(!read.invalidate);
        panel.detail(&read, detail("open", Some(observed + 1), listed), cx);
        assert!(panel.reads().is_empty());
        observed += 1_000;
    }

    // A server that goes on giving an older detail is asked once for each answer of the checks.
    for observed in [10_000, 11_000] {
        panel.wait(60, cx);
        let read = panel.only_read();
        assert_eq!(read.methods(), [Checks]);
        let listed = vec![check("Windows", "failure")];
        panel.checks(&read, checks("open", Some(observed), listed), cx);
        let read = panel.only_read();
        assert_eq!(read.methods(), [Detail]);
        panel.detail(&read, detail("open", Some(5_001), first.clone()), cx);
        assert!(panel.reads().is_empty());
        panel.expect("Check Windows: Failed", cx);
    }
}

#[gpui_kit::test]
fn nothing_is_read_while_the_window_cannot_be_seen(cx: &mut TestAppContext) {
    use gpui_kit::WindowVisibility::{Hidden, Visible};
    let panel = Panel::showing(cx, vec![check("Linux", "failure")]);
    // Minimised, or wholly behind other windows.
    cx.simulate_window_visibility_change(panel.window.into(), Hidden);
    panel.settle(cx);
    panel.wait(3_600, cx);
    assert!(panel.reads().is_empty());
    cx.simulate_window_visibility_change(panel.window.into(), Visible);
    panel.settle(cx);
    assert_eq!(panel.only_read().methods(), [Detail, Checks]);
}
