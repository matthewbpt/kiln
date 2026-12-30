//! **Fix in this thread** on a failing check: the request it writes into the composer, and when
//! it is there. The text itself is compared with T3's in `kiln-protocol/tests/pull_request_fix.rs`.

use kiln_app::model::{
    Question, QuestionOption, QuestionState, QueuedMessage, RequestId, SendMode, SessionStatus,
    Surface, ThreadQueue,
};

use super::*;

const LINUX: &str = "Fix check Linux in this thread";
const MACOS: &str = "Fix check macOS in this thread";
const CHIP: &str = "[#482](t3-context://v1/review-comment/";

/// How many times `part` is in `text`.
pub(super) fn count(text: &str, part: &str) -> usize {
    text.matches(part).count()
}

impl Panel {
    /// The tab with Linux and macOS failing.
    fn failing(cx: &mut TestAppContext) -> Self {
        Self::showing(
            cx,
            vec![check("Linux", "failure"), check("macOS", "failure")],
        )
    }

    pub(super) fn press_named(&self, name: &'static str, cx: &mut TestAppContext) {
        step_in(cx, self.window, &|window, cx| click_label(window, name, cx));
        self.settle(cx);
    }

    pub(super) fn message(&self, cx: &mut TestAppContext) -> String {
        self.workspace.read_with(cx, |ws, cx| ws.composer_value(cx))
    }

    /// The `pullRequest` of each record the draft holds.
    fn attached(&self, cx: &mut TestAppContext) -> Vec<Value> {
        self.workspace.read_with(cx, |ws, _| {
            let excerpts = ws.state().composer_excerpts().iter();
            excerpts
                .map(|e| e.record()["pullRequest"].clone())
                .collect()
        })
    }

    pub(super) fn type_in_composer(&self, text: &'static str, cx: &mut TestAppContext) {
        let workspace = self.workspace.clone();
        step_in(cx, self.window, &|window, cx| {
            let composer = workspace.read(cx).composer_focus_handle(cx);
            composer.focus(window, cx);
            window.input(text, cx);
        });
        self.settle(cx);
    }

    pub(super) fn key(&self, key: &'static str, cx: &mut TestAppContext) {
        step_in(cx, self.window, &|window, cx| window.press(key, cx));
        self.settle(cx);
    }

    /// The commands sent since the last look, other than reads.
    pub(super) fn sent(&self) -> Vec<Command> {
        std::mem::take(&mut *self.commands.borrow_mut())
            .into_iter()
            .filter(|c| {
                matches!(
                    c,
                    Command::SendMessage { .. } | Command::EditQueuedRun { .. }
                )
            })
            .collect()
    }

    /// The agent asks something, or has its answer.
    pub(super) fn question(&self, state: QuestionState, cx: &mut TestAppContext) {
        let option = QuestionOption {
            label: "main".into(),
            description: String::new(),
            value: None,
        };
        self.push(
            Update::ItemUpserted {
                thread_id: ThreadId::new("t-sidebar"),
                item: Arc::new(kiln_app::model::TranscriptItem {
                    turn: Default::default(),
                    id: kiln_app::model::ItemId::new("asked"),
                    created_at: Utc::now(),
                    kind: kiln_app::model::ItemKind::Question {
                        request_id: RequestId::new("req"),
                        questions: vec![Question {
                            id: "0".into(),
                            header: "Question".into(),
                            question: "Which branch?".into(),
                            options: vec![option],
                            multi_select: false,
                            allow_custom_answer: None,
                            initial_answer: None,
                            required: None,
                        }],
                        state,
                        answers: Vec::new(),
                        by_message: false,
                        unanswerable: None,
                        by_subagent: false,
                    },
                }),
            },
            cx,
        );
    }
}

#[gpui_kit::test]
fn fixing_a_check_writes_a_request_with_the_pull_request_attached(cx: &mut TestAppContext) {
    let mut linux = check("Linux", "failure");
    linux["description"] = json!("Failing after 3m");
    let panel = Panel::showing(cx, vec![linux]);
    step_in(cx, panel.window, &|window, _| {
        let fix = window.find_by_label(LINUX);
        assert_eq!(fix.role(), Some(gpui::Role::Button));
        assert_ne!(fix.disabled(), Some(true));
    });
    panel.press_named(LINUX, cx);

    let message = panel.message(cx);
    assert!(
        message.starts_with("Fix the failing check quoted below. "),
        "{message}"
    );
    assert!(
        message.contains(&format!("\n> Linux: Failing after 3m {CHIP}")),
        "{message}"
    );
    let pull_request = json!({
        "number": 482, "title": "Fix the sidebar",
        "url": "https://github.com/pingdotgg/t3code/pull/482",
        "headBranch": "fix", "baseBranch": "main", "state": "open", "isDraft": false,
    });
    assert_eq!(panel.attached(cx), std::slice::from_ref(&pull_request));
    let (chips, focused) = {
        let mut focused = false;
        cx.update_window(panel.window.into(), |_, window, cx| {
            let composer = panel.workspace.read(cx).composer_focus_handle(cx);
            focused = composer.is_focused(window);
        })
        .unwrap();
        (
            panel
                .workspace
                .read_with(cx, |ws, cx| ws.composer_chips(cx)),
            focused,
        )
    };
    assert_eq!(chips, ["#482"]);
    assert!(focused, "the message is ready to edit");
    assert!(panel.sent().is_empty(), "nothing is sent by itself");

    // GitHub moves on; what was attached doesn't.
    panel.click("pull-request-refresh", cx);
    let read = panel.only_read();
    let mut renamed = detail("open", Some(9_000), vec![check("Linux", "success")]);
    renamed.facts.title = "Renamed".into();
    panel.detail(&read, renamed, cx);
    panel.expect("#482 Renamed", cx);
    assert_eq!(panel.message(cx), message);
    assert_eq!(panel.attached(cx), std::slice::from_ref(&pull_request));

    panel.key("enter", cx);
    let sent = panel.sent();
    let [Command::SendMessage { text, context, .. }] = &sent[..] else {
        panic!("{sent:?}");
    };
    assert_eq!(text, message.trim());
    let records = &context.as_ref().unwrap()["records"];
    assert_eq!(records.as_array().unwrap().len(), 1);
    assert_eq!(records[0]["pullRequest"], pull_request);
    assert!(panel.message(cx).is_empty());
    // The sent message still shows what was attached.
    cx.simulate_window_resize(panel.window.into(), size(px(1200.), px(1600.)));
    panel.settle(cx);
    panel.press_named("#482, show pull request", cx);
    assert!(
        panel
            .names(cx)
            .iter()
            .any(|n| n.starts_with("Comment: The pull request is #482, titled `Fix the sidebar`"))
    );
}

#[gpui_kit::test]
fn fixes_add_up_to_one_message_beside_what_was_written(cx: &mut TestAppContext) {
    let panel = Panel::failing(cx);
    panel.type_in_composer("Keep it small.", cx);
    panel.press_named(LINUX, cx);
    let once = panel.message(cx);
    assert!(once.starts_with("Keep it small.\n\nFix the failing check"));
    panel.press_named(LINUX, cx);
    assert_eq!(panel.message(cx), once, "pressing twice changes nothing");

    panel.press_named(MACOS, cx);
    let both = panel.message(cx);
    assert_eq!(count(&both, "Fix the failing check"), 2);
    assert_eq!(count(&both, CHIP), 1, "{both}");
    assert!(both.contains("\n> Linux ") && both.ends_with("\n> macOS"));
    panel.press_named(LINUX, cx);
    assert_eq!(panel.message(cx), both);
    assert_eq!(panel.attached(cx).len(), 1);
    // The caret is after the request, ready to add to it.
    step_in(cx, panel.window, &|window, cx| window.input(" Thanks.", cx));
    panel.settle(cx);
    assert_eq!(panel.message(cx), format!("{both} Thanks."));
    assert!(panel.sent().is_empty());
}

#[gpui_kit::test]
fn the_attachment_can_be_read_and_removed(cx: &mut TestAppContext) {
    let panel = Panel::failing(cx);
    panel.press_named(LINUX, cx);
    // Beside the chip, Alt-Enter opens it; Backspace takes it out.
    for key in ["left", "alt-enter"] {
        panel.key(key, cx);
    }
    panel.expect("Hide #482", cx);
    assert!(
        panel
            .names(cx)
            .iter()
            .any(|n| n.starts_with("Comment: The pull request is #482"))
    );
    panel.key("backspace", cx);
    assert_eq!(count(&panel.message(cx), CHIP), 0);
    assert!(panel.attached(cx).is_empty());
    assert!(panel.message(cx).contains("\n> Linux"), "the request stays");
}

#[gpui_kit::test]
fn a_fix_sent_while_the_agent_works_steers_or_queues_like_any_message(cx: &mut TestAppContext) {
    let panel = Panel::failing(cx);
    let mut shell = panel.shell("t-sidebar", cx);
    shell.session = Some(SessionStatus::Running);
    panel.push(Update::ThreadUpserted(shell), cx);
    let follow_up = panel
        .workspace
        .read_with(cx, |ws, _| ws.state().follow_up());
    let modes: Vec<SendMode> = [(LINUX, "enter"), (MACOS, "secondary-enter")]
        .into_iter()
        .flat_map(|(fix, send)| {
            panel.press_named(fix, cx);
            panel.key(send, cx);
            panel.sent()
        })
        .map(|command| match command {
            Command::SendMessage { mode, context, .. } => {
                assert!(context.is_some());
                mode
            }
            other => panic!("{other:?}"),
        })
        .collect();
    let (first, other) = match follow_up {
        kiln_app::model::FollowUp::Queue => (SendMode::Queue, SendMode::Steer),
        kiln_app::model::FollowUp::Steer => (SendMode::Steer, SendMode::Queue),
    };
    assert_eq!(modes, [first, other]);
}

#[gpui_kit::test]
fn a_queued_message_keeps_its_attachment_when_edited(cx: &mut TestAppContext) {
    let panel = Panel::failing(cx);
    panel.press_named(LINUX, cx);
    panel.key("enter", cx);
    let sent = panel.sent();
    let [
        Command::SendMessage {
            message_id,
            text,
            context,
            ..
        },
    ] = &sent[..]
    else {
        panic!("{sent:?}");
    };
    panel.push(
        Update::QueueLoaded {
            thread_id: ThreadId::new("t-sidebar"),
            queue: ThreadQueue {
                messages: vec![QueuedMessage {
                    run_id: "r1".into(),
                    message_id: message_id.clone(),
                    text: text.clone(),
                    attachments: Vec::new(),
                    context: context.clone(),
                }],
                ..Default::default()
            },
        },
        cx,
    );
    panel.click("queued-edit-r1", cx);
    // Another fix goes to the message being edited.
    panel.press_named(MACOS, cx);
    panel.key("enter", cx);
    let sent = panel.sent();
    let [
        Command::EditQueuedRun {
            text: edited,
            context: after,
            ..
        },
    ] = &sent[..]
    else {
        panic!("{sent:?}");
    };
    assert!(edited.starts_with(text.as_str()) && edited.ends_with("\n> macOS"));
    assert_eq!(after, context);
}

#[gpui_kit::test]
fn a_question_holds_fixes_back_and_the_tab_says_why(cx: &mut TestAppContext) {
    let panel = Panel::failing(cx);
    let why =
        "The agent is waiting for an answer. Answer or dismiss its question to ask for a fix.";
    assert!(!panel.has(why, cx));
    panel.question(QuestionState::Pending, cx);
    panel.expect(why, cx);
    for name in [LINUX, MACOS] {
        step_in(cx, panel.window, &|window, _| {
            assert_eq!(window.find_by_label(name).disabled(), Some(true), "{name}");
        });
        panel.press_named(name, cx);
    }
    assert!(!panel.message(cx).contains("Fix the failing"));

    panel.question(QuestionState::Answered, cx);
    assert!(!panel.has(why, cx));
    panel.press_named(LINUX, cx);
    assert!(panel.message(cx).contains("Fix the failing"));
}

#[gpui_kit::test]
fn there_is_no_fix_where_none_can_be_asked_for(cx: &mut TestAppContext) {
    // Merged or closed.
    for state in ["merged", "closed"] {
        let panel = Panel::open(cx);
        let read = panel.only_read();
        let listed = vec![check("Linux", "failure")];
        panel.detail(&read, detail(state, Some(1_000), listed), cx);
        assert!(!panel.has(LINUX, cx), "{state}");
    }

    // A thread that runs in its provider's CLI.
    let panel = Panel::failing(cx);
    panel.push(
        Update::SurfaceLoaded {
            thread_id: ThreadId::new("t-sidebar"),
            surface: Some(Surface::Terminal),
        },
        cx,
    );
    panel.expect("Check Linux: Failed", cx);
    assert!(!panel.has(LINUX, cx));

    // A subagent its provider runs.
    let panel = Panel::failing(cx);
    let mut native = panel.shell("t-task-layout", cx);
    native.id = ThreadId::new("thread:subagent:1");
    native.lineage.provider_created = true;
    native.pull_requests = panel.shell("t-sidebar", cx).pull_requests;
    panel.push(Update::ThreadUpserted(native.clone()), cx);
    step_in(cx, panel.window, &|window, cx| {
        panel
            .workspace
            .update(cx, |ws, cx| ws.select_thread(&native.id, window, cx));
    });
    panel.settle(cx);
    panel.expect("Check Linux: Failed", cx);
    assert!(!panel.has(LINUX, cx));
}

#[gpui_kit::test]
fn the_fix_button_works_from_the_keyboard(cx: &mut TestAppContext) {
    let panel = Panel::failing(cx);
    step_in(cx, panel.window, &|window, cx| {
        for _ in 0..400 {
            if window.find_by_label(MACOS).focused() == Some(true) {
                return window.press("enter", cx);
            }
            window.press("tab", cx);
            window.render_frame(cx);
        }
        panic!("Tab never reached {MACOS}");
    });
    panel.settle(cx);
    assert!(panel.message(cx).contains("\n> macOS "));
    assert!(panel.sent().is_empty());
}
