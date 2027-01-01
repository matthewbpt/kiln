//! The composer's popup and queue as the app state runs them.

use chrono::{DateTime, TimeZone, Utc};
use serde_json::json;

use crate::model::composer_menu::{MenuItem, TriggerKind};
use crate::model::diff::{DiffScope, DiffState};
use crate::model::diff_comment::LineSelection;
use crate::model::files::{EntryKind, FileEntry};
use crate::model::*;

fn t(min: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(1_790_000_000 + min * 60, 0).unwrap()
}

fn claude_catalog() -> Catalog {
    Catalog::from_wire(&[json!({
        "instanceId": "claudeAgent", "driver": "claudeAgent", "displayName": "Claude",
        "enabled": true, "installed": true, "status": "ready",
        "models": [
            {"slug": "claude-sonnet-5-5", "name": "Sonnet 5.5", "isCustom": false},
            {"slug": "claude-opus-5-5", "name": "Opus 5.5", "isCustom": false}
        ],
        "slashCommands": [
            {"name": "compact", "description": "Summarize the conversation",
             "input": {"hint": "<instructions>"}},
            {"name": "clear", "description": "Provider clear"},
            {"name": "model", "description": "Provider model"},
            {"name": "review"},
            {"name": "cost", "description": "Show cost"}
        ],
        "skills": [
            {"name": "review", "description": "Review the changes", "path": "/s/review/SKILL.md",
             "scope": "user", "enabled": true},
            {"name": "hidden", "path": "/s/hidden/SKILL.md", "enabled": true, "userInvocable": false},
            {"name": "off", "path": "/s/off/SKILL.md", "enabled": false}
        ]
    })])
}

fn state() -> AppState {
    let mut s = AppState::default();
    let local = EnvironmentId::new("local");
    s.apply(Update::Snapshot(Snapshot {
        environments: vec![Environment {
            id: local.clone(),
            label: "local".into(),
            kind: EnvironmentKind::Local,
            connection: ConnectionState::Connected,
            scratch_root: None,
            pull_request_watch: false,
            pull_request_checks: false,
            telegram: false,
            terminal_threads: None,
            scheduled_tasks: Default::default(),
        }],
        projects: vec![Project {
            id: ProjectId::new("p"),
            environment_id: local.clone(),
            name: "p".into(),
            workspace_root: "/src/p".into(),
            archived: false,
            repository_key: None,
            repository_name: None,
            repository_at_root: false,
            default_workspace: None,
            pinned: false,
            settings: Default::default(),
        }],
        threads: vec![ThreadShell {
            id: ThreadId::new("t1"),
            project_id: ProjectId::new("p"),
            title: "t1".into(),
            session: None,
            has_pending_approval: false,
            last_error: None,
            created_at: t(1),
            updated_at: t(1),
            branch: None,
            worktree_path: Some("/wt/t1".into()),
            model: ModelSelection::new(ProviderKind::ClaudeAgent, "claude-sonnet-5-5"),
            runtime_mode: RuntimeMode::FullAccess,
            archived: false,
            activity: ThreadActivity::default(),
            pull_requests: Default::default(),
            issues: Default::default(),
            lineage: Default::default(),
        }],
        catalogs: vec![(local, claude_catalog())],
        ..Default::default()
    }));
    s.go_to(&ThreadId::new("t1"));
    s
}

fn labels(s: &AppState) -> Vec<String> {
    s.composer_menu()
        .map(|m| m.items.iter().map(MenuItem::label).collect())
        .unwrap_or_default()
}

fn typed(s: &mut AppState, text: &str) -> Vec<Command> {
    s.set_draft(text);
    s.composer_text_changed(text, text.len())
}

// ---- `/` -----------------------------------------------------------------------------------

#[test]
fn a_slash_at_the_start_lists_the_built_ins_the_providers_commands_and_its_skills() {
    let mut s = state();
    assert!(typed(&mut s, "/").is_empty());
    // T3's /model replaces the provider's; /clear is not offered; a command with a skill's name
    // shows once, as the skill.
    assert_eq!(
        labels(&s),
        ["/model", "/compact", "/clear", "/cost", "/skill:review"]
    );
    assert_eq!(s.composer_menu().unwrap().kind(), Some(TriggerKind::Slash));
}

#[test]
fn typing_narrows_the_commands() {
    let mut s = state();
    typed(&mut s, "/co");
    // Both start with "co"; the shorter name ranks first, as in T3.
    assert_eq!(labels(&s), ["/cost", "/compact"]);
    typed(&mut s, "/zzz");
    assert!(s.composer_menu().unwrap().items.is_empty());
    assert_eq!(
        s.composer_menu().unwrap().empty_message(),
        "No matching command."
    );
}

#[test]
fn away_from_the_start_only_skills_and_model_remain() {
    let mut s = state();
    typed(&mut s, "please /");
    assert_eq!(labels(&s), ["/model", "/skill:review"]);
}

#[test]
fn a_dollar_lists_skills_only() {
    let mut s = state();
    typed(&mut s, "use $re");
    assert_eq!(labels(&s), ["/skill:review"]);
}

#[test]
fn picking_a_command_writes_its_name_and_a_space() {
    let mut s = state();
    typed(&mut s, "/comp");
    let accept = s.accept_menu_item(None, "/comp").unwrap();
    assert_eq!(
        accept,
        MenuAccept::Replace {
            range: 0..5,
            text: "/compact ".into(),
            mention: None
        }
    );
    assert!(s.composer_menu().is_none());
}

#[test]
fn picking_a_skill_writes_slash_name_for_claude_at_the_start_and_dollar_name_elsewhere() {
    let mut s = state();
    typed(&mut s, "/rev");
    assert_eq!(
        s.accept_menu_item(None, "/rev"),
        Some(MenuAccept::Replace {
            range: 0..4,
            text: "/review ".into(),
            mention: None
        })
    );
    typed(&mut s, "do $rev");
    assert_eq!(
        s.accept_menu_item(None, "do $rev"),
        Some(MenuAccept::Replace {
            range: 3..7,
            text: "$review ".into(),
            mention: None
        })
    );
}

#[test]
fn model_opens_the_model_list_which_stays_until_something_is_typed() {
    let mut s = state();
    typed(&mut s, "/mod");
    let accept = s.accept_menu_item(None, "/mod").unwrap();
    assert_eq!(accept, MenuAccept::OpenModels { range: 0..4 });
    s.set_draft("");
    s.open_model_menu("");
    assert_eq!(labels(&s), ["Sonnet 5.5", "Opus 5.5"]);
    // The caret moving without a change keeps it.
    assert!(s.composer_text_changed("", 0).is_empty());
    assert!(s.composer_menu().is_some());
    s.move_menu_highlight(1);
    assert_eq!(
        s.accept_menu_item(None, ""),
        Some(MenuAccept::PickModel {
            instance_id: "claudeAgent".into(),
            slug: "claude-opus-5-5".into()
        })
    );
    // Typing closes it.
    s.open_model_menu("");
    s.composer_text_changed("h", 1);
    assert!(s.composer_menu().is_none());
}

#[test]
fn the_highlight_wraps_and_the_menu_closes_when_the_word_stops_being_a_trigger() {
    let mut s = state();
    typed(&mut s, "/");
    s.move_menu_highlight(-1);
    assert_eq!(s.composer_menu().unwrap().highlighted, 4);
    s.move_menu_highlight(1);
    assert_eq!(s.composer_menu().unwrap().highlighted, 0);
    s.composer_text_changed("/ ", 2);
    assert!(s.composer_menu().is_none());
}

// ---- `@` -----------------------------------------------------------------------------------

fn entry(path: &str, kind: EntryKind) -> FileEntry {
    FileEntry {
        path: path.into(),
        kind,
        ignored: false,
    }
}

#[test]
fn an_at_searches_the_threads_worktree() {
    let mut s = state();
    let commands = typed(&mut s, "see @sr");
    let [
        Command::SearchEntries {
            target,
            environment_id,
            cwd,
            query,
        },
    ] = commands.as_slice()
    else {
        panic!("{commands:?}");
    };
    assert_eq!(*target, ComposerTarget::Thread(ThreadId::new("t1")));
    assert_eq!(environment_id.as_str(), "local");
    assert_eq!(cwd, "/wt/t1");
    assert_eq!(query, "sr");
    let menu = s.composer_menu().unwrap();
    assert!(menu.loading && menu.items.is_empty());
    assert_eq!(menu.empty_message(), "Searching…");
}

#[test]
fn the_answer_fills_the_popup_and_a_pick_becomes_a_chip_with_its_trailing_space() {
    let mut s = state();
    typed(&mut s, "see @sr");
    s.apply(Update::EntriesSearched {
        target: ComposerTarget::Thread(ThreadId::new("t1")),
        query: "sr".into(),
        result: Ok(vec![
            entry("src/main.rs", EntryKind::File),
            entry("src", EntryKind::Directory),
        ]),
    });
    assert_eq!(labels(&s), ["main.rs", "src"]);
    assert!(!s.composer_menu().unwrap().loading);
    let text = "see @sr please";
    s.composer_text_changed(text, 7);
    let accept = s.accept_menu_item(None, text).unwrap();
    // The space after the word is swallowed: the link brings its own.
    assert_eq!(
        accept,
        MenuAccept::Replace {
            range: 4..8,
            text: "[main.rs](src/main.rs) ".into(),
            mention: Some(0.."[main.rs](src/main.rs)".len())
        }
    );
}

#[test]
fn a_late_answer_for_an_older_query_is_ignored() {
    let mut s = state();
    typed(&mut s, "@a");
    let commands = typed(&mut s, "@ab");
    assert_eq!(commands.len(), 1);
    s.apply(Update::EntriesSearched {
        target: ComposerTarget::Thread(ThreadId::new("t1")),
        query: "a".into(),
        result: Ok(vec![entry("a.rs", EntryKind::File)]),
    });
    assert!(s.composer_menu().unwrap().items.is_empty());
    assert!(s.composer_menu().unwrap().loading);
    s.apply(Update::EntriesSearched {
        target: ComposerTarget::Thread(ThreadId::new("t1")),
        query: "ab".into(),
        result: Ok(vec![entry("ab.rs", EntryKind::File)]),
    });
    assert_eq!(labels(&s), ["ab.rs"]);
}

#[test]
fn the_last_answer_stays_up_while_the_next_is_awaited_and_no_search_repeats() {
    let mut s = state();
    typed(&mut s, "@a");
    s.apply(Update::EntriesSearched {
        target: ComposerTarget::Thread(ThreadId::new("t1")),
        query: "a".into(),
        result: Ok(vec![entry("a.rs", EntryKind::File)]),
    });
    // Moving the caret within the same word asks nothing new.
    assert!(s.composer_text_changed("@a", 2).is_empty());
    assert_eq!(labels(&s), ["a.rs"]);
    // Another letter keeps the old rows until the answer comes.
    assert_eq!(typed(&mut s, "@ab").len(), 1);
    assert_eq!(labels(&s), ["a.rs"]);
    assert!(s.composer_menu().unwrap().loading);
}

#[test]
fn a_failed_search_shows_no_files() {
    let mut s = state();
    typed(&mut s, "@a");
    s.apply(Update::EntriesSearched {
        target: ComposerTarget::Thread(ThreadId::new("t1")),
        query: "a".into(),
        result: Err("outside the workspace".into()),
    });
    let menu = s.composer_menu().unwrap();
    assert!(menu.items.is_empty() && !menu.loading);
    assert_eq!(menu.empty_message(), "No matching files or folders.");
}

#[test]
fn an_answer_for_another_composer_is_ignored() {
    let mut s = state();
    typed(&mut s, "@a");
    s.apply(Update::EntriesSearched {
        target: ComposerTarget::Draft,
        query: "a".into(),
        result: Ok(vec![entry("a.rs", EntryKind::File)]),
    });
    assert!(s.composer_menu().unwrap().items.is_empty());
}

// ---- sending while the agent works ---------------------------------------------------------

fn running(s: &mut AppState) {
    let mut shell = s.thread(&ThreadId::new("t1")).unwrap().clone();
    shell.session = Some(SessionStatus::Running);
    s.apply(Update::ThreadUpserted(shell));
}

fn queued(run: &str, text: &str) -> QueuedMessage {
    QueuedMessage {
        run_id: run.into(),
        message_id: ItemId::new(format!("m-{run}")),
        text: text.into(),
        attachments: Vec::new(),
        context: None,
    }
}

fn sent(command: Option<Command>) -> (SendMode, String) {
    match command {
        Some(Command::SendMessage { mode, text, .. }) => (mode, text),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_running_thread_shows_stop_until_there_is_something_to_send() {
    let mut s = state();
    running(&mut s);
    assert_eq!(s.composer_action(), ComposerAction::Stop);
    s.set_draft("also");
    assert_eq!(s.composer_action(), ComposerAction::Send { enabled: true });
    // Stop still works with a draft in the box.
    assert!(s.stop().is_some());
}

#[test]
fn enter_steers_by_default_and_the_modifier_queues() {
    let mut s = state();
    running(&mut s);
    s.set_draft("one");
    let (mode, text) = sent(s.submit_composer(t(2)));
    assert_eq!((mode, text.as_str()), (SendMode::Steer, "one"));
    // A steer joins the conversation at once.
    assert_eq!(s.transcript(&ThreadId::new("t1")).items().len(), 1);

    s.set_draft("two");
    assert_eq!(sent(s.submit_composer_with(t(3), true)).0, SendMode::Queue);
}

#[test]
fn a_queued_message_waits_above_the_composer_not_in_the_conversation() {
    let mut s = state();
    running(&mut s);
    s.set_follow_up(FollowUp::Queue);
    s.set_draft("later");
    let (mode, _) = sent(s.submit_composer(t(2)));
    assert_eq!(mode, SendMode::Queue);
    assert!(s.transcript(&ThreadId::new("t1")).items().is_empty());
    assert_eq!(s.draft(), "");
    // The other way round with the modifier.
    s.set_draft("now");
    assert_eq!(sent(s.submit_composer_with(t(3), true)).0, SendMode::Steer);
}

#[test]
fn a_provider_that_cannot_steer_always_queues() {
    let mut s = state();
    running(&mut s);
    s.apply(Update::QueueLoaded {
        thread_id: ThreadId::new("t1"),
        queue: ThreadQueue {
            can_steer: false,
            ..ThreadQueue::default()
        },
    });
    s.set_draft("x");
    assert_eq!(sent(s.submit_composer(t(2))).0, SendMode::Queue);
    s.set_draft("y");
    assert_eq!(sent(s.submit_composer_with(t(3), true)).0, SendMode::Queue);
}

#[test]
fn an_idle_thread_starts_a_run() {
    let mut s = state();
    s.set_draft("go");
    assert_eq!(sent(s.submit_composer(t(2))).0, SendMode::Start);
}

#[test]
fn the_queue_of_the_open_thread_is_what_the_server_sent() {
    let mut s = state();
    assert!(s.queue().is_empty());
    s.apply(Update::QueueLoaded {
        thread_id: ThreadId::new("t1"),
        queue: ThreadQueue {
            messages: vec![queued("r1", "first"), queued("r2", "second")],
            can_promote: true,
            ..ThreadQueue::default()
        },
    });
    assert_eq!(s.queue().messages.len(), 2);
    assert!(s.queue().can_promote);
    // Gone with the thread.
    s.apply(Update::ThreadRemoved(ThreadId::new("t1")));
    assert!(s.queue().is_empty());
}

// ---- editing a queued message ----------------------------------------------------------------

fn with_queue(s: &mut AppState) {
    s.apply(Update::QueueLoaded {
        thread_id: ThreadId::new("t1"),
        queue: ThreadQueue {
            messages: vec![queued("r1", "first"), queued("r2", "second")],
            ..ThreadQueue::default()
        },
    });
}

#[test]
fn editing_loads_the_message_and_saving_edits_that_run() {
    let mut s = state();
    with_queue(&mut s);
    s.set_draft("my draft");
    assert_eq!(s.begin_edit_queued("r2"), Some("second".into()));
    assert_eq!(s.draft(), "second");
    assert_eq!(s.editing_queued().unwrap().run_id, "r2");
    s.set_draft("second, better");
    assert_eq!(
        s.submit_composer(t(2)),
        Some(Command::EditQueuedRun {
            thread_id: ThreadId::new("t1"),
            run_id: "r2".into(),
            text: "second, better".into(),
            context: None,
        })
    );
    // The draft that was there comes back.
    assert_eq!(s.draft(), "my draft");
    assert!(s.editing_queued().is_none());
}

#[test]
fn cancelling_an_edit_restores_the_draft() {
    let mut s = state();
    with_queue(&mut s);
    s.set_draft("my draft");
    s.begin_edit_queued("r1");
    assert_eq!(s.cancel_edit_queued(), Some("my draft".into()));
    assert_eq!(s.draft(), "my draft");
    assert_eq!(s.cancel_edit_queued(), None);
}

#[test]
fn editing_another_message_keeps_the_first_drafts_stash() {
    let mut s = state();
    with_queue(&mut s);
    s.set_draft("my draft");
    s.begin_edit_queued("r1");
    s.begin_edit_queued("r2");
    assert_eq!(s.cancel_edit_queued(), Some("my draft".into()));
}

#[test]
fn a_message_that_leaves_the_queue_while_edited_ends_the_edit_and_keeps_the_text() {
    let mut s = state();
    with_queue(&mut s);
    s.set_draft("my draft");
    s.begin_edit_queued("r1");
    s.apply(Update::QueueLoaded {
        thread_id: ThreadId::new("t1"),
        queue: ThreadQueue {
            messages: vec![queued("r2", "second")],
            ..ThreadQueue::default()
        },
    });
    assert!(s.editing_queued().is_none());
    // The text was never changed, so the displaced draft returns.
    assert_eq!(s.draft(), "my draft");

    s.begin_edit_queued("r2");
    s.set_draft("second, changed");
    s.apply(Update::QueueLoaded {
        thread_id: ThreadId::new("t1"),
        queue: ThreadQueue::default(),
    });
    // Changed text stays for the person to send again.
    assert_eq!(s.draft(), "second, changed");
    assert!(s.editing_queued().is_none());
}

#[test]
fn editing_an_unknown_message_does_nothing() {
    let mut s = state();
    assert_eq!(s.begin_edit_queued("nope"), None);
}

#[test]
fn an_edit_that_ends_on_its_own_hands_the_draft_back_to_the_field() {
    let mut s = state();
    with_queue(&mut s);
    s.set_draft("my draft");
    s.begin_edit_queued("r1");
    assert_eq!(s.take_composer_reset(), None);
    s.apply(Update::QueueLoaded {
        thread_id: ThreadId::new("t1"),
        queue: ThreadQueue::default(),
    });
    assert_eq!(s.take_composer_reset(), Some("my draft".into()));
    assert_eq!(s.take_composer_reset(), None);
}

#[test]
fn a_queued_message_cannot_be_saved_empty() {
    let mut s = state();
    with_queue(&mut s);
    s.begin_edit_queued("r1");
    s.set_draft("  ");
    assert_eq!(s.submit_composer(t(2)), None);
    // Still editing; nothing was lost.
    assert!(s.editing_queued().is_some());
}

#[test]
fn a_waiting_run_counts_as_running() {
    let mut s = state();
    let mut shell = s.thread(&ThreadId::new("t1")).unwrap().clone();
    shell.has_pending_approval = true;
    s.apply(Update::ThreadUpserted(shell));
    assert!(s.composer_running());
}

#[test]
fn a_pick_whose_word_has_moved_on_is_dropped_not_misapplied() {
    let mut s = state();
    typed(&mut s, "é /mo");
    // The text changed under the popup: its range no longer sits on character boundaries.
    assert_eq!(s.accept_menu_item(None, "ééé"), None);
    assert!(s.composer_menu().is_none());
}

// ---- quoted terminal output ----------------------------------------------------------------

fn excerpt(id: &str) -> Excerpt {
    let text = "error: one\nerror: two";
    Excerpt::Terminal(TerminalExcerpt::new(id, "term-1", "Build", (12, 13), text))
}

fn quote(s: &mut AppState, id: &str, before: &str) -> String {
    let reference = s.add_excerpt(&ThreadId::new("t1"), excerpt(id)).unwrap();
    s.set_draft(format!("{before}{reference}"));
    reference
}

#[test]
fn a_quoted_excerpt_is_sent_as_context_and_the_draft_is_left_empty() {
    let mut s = state();
    let reference = quote(&mut s, "a", "why ");
    assert_eq!(
        reference,
        "[Build lines 12-13](t3-context://v1/terminal/terminal_a)"
    );
    let Some(Command::SendMessage { text, context, .. }) = s.submit_composer(t(1)) else {
        panic!("sent")
    };
    assert_eq!(text, format!("why {reference}"));
    let context = context.unwrap();
    assert_eq!(context["records"][0]["text"], "error: one\nerror: two");
    assert_eq!(context["records"][0]["lineStart"], 12);
    assert!(s.composer_excerpts().is_empty());
    // The sent message keeps the excerpt for its chip.
    let items = s.transcript(&ThreadId::new("t1")).items();
    let ItemKind::UserMessage { context, .. } = &items.last().unwrap().kind else {
        panic!()
    };
    assert_eq!(context[..], [excerpt("a")]);
}

#[test]
fn a_chip_alone_can_be_sent() {
    let mut s = state();
    quote(&mut s, "a", "");
    assert_eq!(s.composer_action(), ComposerAction::Send { enabled: true });
    assert!(s.submit_composer(t(1)).is_some());
}

#[test]
fn removing_the_chip_drops_the_excerpt() {
    let mut s = state();
    quote(&mut s, "a", "keep ");
    assert_eq!(s.composer_excerpts().len(), 1);
    s.set_draft("keep ");
    assert!(s.composer_excerpts().is_empty());
}

#[test]
fn excerpts_stay_with_their_own_thread_draft() {
    let mut s = state();
    quote(&mut s, "a", "");
    assert_eq!(s.composer_excerpts().len(), 1);
    // Output quoted for a thread that is not on screen is refused.
    assert!(s.add_excerpt(&ThreadId::new("t2"), excerpt("b")).is_none());
    assert_eq!(s.composer_excerpts().len(), 1);
}

#[test]
fn a_link_with_no_excerpt_is_not_sent() {
    let mut s = state();
    s.set_draft("look [x](t3-context://v1/terminal/terminal_gone) here");
    let Some(Command::SendMessage { text, context, .. }) = s.submit_composer(t(1)) else {
        panic!("sent")
    };
    assert_eq!(text, "look  here");
    assert!(context.is_none());
}

#[test]
fn editing_a_queued_message_keeps_its_excerpt_and_the_stashed_drafts() {
    let mut s = state();
    running(&mut s);
    quote(&mut s, "mine", "draft ");
    let first = s.add_excerpt(&ThreadId::new("t1"), excerpt("q")).unwrap();
    let context = wire_context(&[excerpt("q")]);
    s.set_queue(
        ThreadId::new("t1"),
        ThreadQueue {
            messages: vec![QueuedMessage {
                text: format!("again {first}"),
                context: Some(context),
                ..queued("r1", "")
            }],
            ..ThreadQueue::default()
        },
    );
    s.begin_edit_queued("r1").unwrap();
    // The composer holds the message's own; the stashed draft's survives the text changing.
    s.set_draft(format!("again, edited {first}"));
    assert_eq!(s.composer_excerpts(), [excerpt("q")]);
    let Some(Command::EditQueuedRun { text, context, .. }) = s.submit_composer(t(2)) else {
        panic!("saved")
    };
    assert_eq!(text, format!("again, edited {first}"));
    assert_eq!(context.unwrap()["records"][0]["contextId"], "terminal_q");
    assert!(s.draft().starts_with("draft "));
    assert_eq!(s.composer_excerpts().len(), 1);
}

fn wire_context(excerpts: &[Excerpt]) -> serde_json::Value {
    kiln_protocol::composer_context::message_context(excerpts.iter().map(Excerpt::record).collect())
}

// ---- a comment on a diff -------------------------------------------------------------------

const DIFF: &str = "\
diff --git a/src/app.ts b/src/app.ts
--- a/src/app.ts
+++ b/src/app.ts
@@ -1,4 +1,4 @@
 one
-two
+TWO
 three
 four
";

/// A comment on lines `from..=to` of the thread's changes as they are now.
fn comment(s: &AppState, id: &str, from: usize, to: usize, text: &str) -> Excerpt {
    let thread = ThreadId::new("t1");
    let Some(DiffState::Loaded(diff)) = s.diffs().state(&thread) else {
        panic!("no diff")
    };
    let selection = LineSelection {
        file: 0,
        anchor: from,
        head: to,
    };
    Excerpt::Review(
        selection
            .comment(id, s.diffs().scope(&thread), diff)
            .unwrap()
            .with_text(text),
    )
}

fn show_diff(s: &mut AppState, text: &str) {
    s.apply(Update::DiffLoaded {
        thread_id: ThreadId::new("t1"),
        scope: DiffScope::FullThread,
        result: Ok(text.to_owned()),
    });
}

#[test]
fn a_diff_comment_is_sent_as_captured_though_the_diff_has_changed() {
    let mut s = state();
    show_diff(&mut s, DIFF);
    // Selected upwards: the same lines.
    let made = comment(&s, "c", 2, 1, "Keep this compatible.");
    let reference = s.add_excerpt(&ThreadId::new("t1"), made.clone()).unwrap();
    s.set_draft(format!("see {reference}"));
    show_diff(&mut s, "");
    let Some(Command::SendMessage { text, context, .. }) = s.submit_composer(t(1)) else {
        panic!("sent")
    };
    assert_eq!(
        text,
        "see [app.ts L2](t3-context://v1/review-comment/review-comment_c)"
    );
    let record = &context.unwrap()["records"][0];
    assert_eq!(record["filePath"], "src/app.ts");
    assert_eq!(record["sectionTitle"], "All turns");
    assert_eq!(
        (&record["startIndex"], &record["endIndex"]),
        (&1.into(), &2.into())
    );
    assert_eq!(record["text"], "Keep this compatible.");
    assert_eq!(record["diff"], "@@ -2,1 +2,1 @@\n-two\n+TWO");
    let items = s.transcript(&ThreadId::new("t1")).items();
    let ItemKind::UserMessage { context, .. } = &items.last().unwrap().kind else {
        panic!()
    };
    assert_eq!(context[..], [made]);
}

#[test]
fn removing_one_of_two_chips_sends_the_other() {
    let mut s = state();
    show_diff(&mut s, DIFF);
    let thread = ThreadId::new("t1");
    let made = comment(&s, "c", 1, 1, "why?");
    let review = s.add_excerpt(&thread, made).unwrap();
    let output = s.add_excerpt(&thread, excerpt("a")).unwrap();
    s.set_draft(format!("{review} {output}"));
    assert_eq!(s.composer_excerpts().len(), 2);
    s.set_draft(output);
    assert_eq!(s.composer_excerpts(), [excerpt("a")]);
}

#[test]
fn editing_a_queued_message_keeps_its_diff_comment_and_what_kiln_cannot_make() {
    let mut s = state();
    running(&mut s);
    show_diff(&mut s, DIFF);
    let made = comment(&s, "q", 1, 1, "why?");
    let link = made.reference();
    let skill = serde_json::json!({
        "version": 1, "kind": "skill", "contextId": "s", "label": "$x", "name": "x",
    });
    let context =
        kiln_protocol::composer_context::message_context(vec![skill.clone(), made.record()]);
    s.set_queue(
        ThreadId::new("t1"),
        ThreadQueue {
            messages: vec![QueuedMessage {
                text: format!("again {link}"),
                context: Some(context),
                ..queued("r1", "")
            }],
            ..ThreadQueue::default()
        },
    );
    s.begin_edit_queued("r1").unwrap();
    s.set_draft(format!("edited {link}"));
    let Some(Command::EditQueuedRun { text, context, .. }) = s.submit_composer(t(2)) else {
        panic!("saved")
    };
    assert_eq!(text, format!("edited {link}"));
    assert_eq!(
        context.unwrap()["records"],
        serde_json::json!([skill, made.record()])
    );
}

// ---- changing provider ---------------------------------------------------------------------

fn ran_on(s: &mut AppState, instance: &str) {
    s.apply(Update::QueueLoaded {
        thread_id: ThreadId::new("t1"),
        queue: ThreadQueue {
            last_ran: Some(HandoffEndpoint {
                instance_id: instance.into(),
                model: Some("old-model".into()),
            }),
            ..ThreadQueue::default()
        },
    });
}

#[test]
fn picking_another_provider_leaves_a_handoff_pending() {
    let mut s = state();
    let current = s.composer_model().unwrap().instance_id;
    // Nothing ran yet: nothing to hand over.
    assert_eq!(s.pending_handoff(), None);
    ran_on(&mut s, &current);
    assert_eq!(s.pending_handoff(), None);
    ran_on(&mut s, "somewhere-else");
    let pending = s.pending_handoff().unwrap();
    assert_eq!(pending.from[0].instance_id, "somewhere-else");
    assert_eq!(pending.to.instance_id, current);
}

#[test]
fn instances_that_continue_each_others_conversations_need_no_handoff() {
    let provider = |id: &str, group: &str| {
        serde_json::json!({
            "instanceId": id, "driver": "claudeAgent", "displayName": id, "enabled": true,
            "installed": true, "status": "ready", "continuation": {"groupKey": group},
            "models": [{"slug": "m1", "name": "M1", "isCustom": false}]
        })
    };
    let catalog = crate::model::catalog::Catalog::from_wire(&[
        provider("work", "home"),
        provider("personal", "home"),
        provider("other", "elsewhere"),
    ]);
    let from = HandoffEndpoint {
        instance_id: "work".into(),
        model: Some("m1".into()),
    };
    let to = |id: &str| catalog.select_model(id, "m1").unwrap();
    assert_eq!(catalog.pending_handoff(&from, &to("personal")), None);
    let pending = catalog.pending_handoff(&from, &to("other")).unwrap();
    assert_eq!(catalog.handoff_label(&pending), "from M1 to M1");
}

fn refuse(s: &mut AppState, message_id: ItemId) {
    s.apply(Update::SendRefused {
        thread_id: ThreadId::new("t1"),
        message_id,
        text: "go".into(),
        message: "Wait for them to finish.".into(),
    });
}

#[test]
fn a_refused_message_returns_to_the_composer_with_the_reason() {
    let mut s = state();
    s.set_draft("go");
    let Some(Command::SendMessage { message_id, .. }) = s.submit_composer(t(2)) else {
        panic!()
    };
    refuse(&mut s, message_id.clone());
    assert_eq!(s.send_refusal(), Some("Wait for them to finish."));
    assert_eq!(s.take_composer_reset(), Some("go".into()));
    assert_eq!(s.draft(), "go");
    assert!(
        s.transcript(&ThreadId::new("t1"))
            .get(&message_id)
            .is_none()
    );
    // Sending it again takes the reason away.
    assert!(s.submit_composer(t(3)).is_some());
    assert_eq!(s.send_refusal(), None);
}

#[test]
fn a_refused_message_does_not_replace_what_was_typed_since() {
    let mut s = state();
    s.set_draft("go");
    let Some(Command::SendMessage { message_id, .. }) = s.submit_composer(t(2)) else {
        panic!()
    };
    s.set_draft("next");
    refuse(&mut s, message_id.clone());
    assert_eq!(s.draft(), "next");
    assert_eq!(s.take_composer_reset(), None);
    assert!(
        s.transcript(&ThreadId::new("t1"))
            .get(&message_id)
            .is_some()
    );
    s.dismiss_send_refusal();
    assert_eq!(s.send_refusal(), None);
}

/// A message sent to the queue is not in the conversation, so the composer is the only place left
/// for its text.
#[test]
fn a_refused_queued_message_comes_back_ahead_of_what_was_typed_since() {
    let mut s = state();
    running(&mut s);
    s.set_draft("go");
    let Some(Command::SendMessage {
        message_id, mode, ..
    }) = s.submit_composer_with(t(2), true)
    else {
        panic!()
    };
    assert_eq!(mode, SendMode::Queue);
    s.set_draft("next");
    refuse(&mut s, message_id);
    assert_eq!(s.draft(), "go\n\nnext");
    assert_eq!(s.take_composer_reset(), Some("go\n\nnext".into()));
}

// ---- a folder's own skills -------------------------------------------------------------------

/// Codex as Kiln's server reports it: what it offers anywhere, and in the folders asked about.
fn codex_catalog(folders: serde_json::Value) -> Catalog {
    let skill = |name: &str, description: &str, enabled: bool| {
        json!({"name": name, "description": description, "path": format!("/s/{name}/SKILL.md"),
               "scope": "user", "enabled": enabled})
    };
    let mut provider = json!({
        "instanceId": "codex", "driver": "codex", "displayName": "Codex",
        "enabled": true, "installed": true, "status": "ready",
        "models": [{"slug": "gpt-6-luna", "name": "Luna", "isCustom": false}],
        "slashCommands": [],
        "skills": [
            skill("herdr", "Control Herdr, a terminal multiplexer for coding agents.", true),
            skill("mattpocock-skills:hidden", "A switched-off skill.", false),
            skill("mattpocock-skills:to-spec", "Turn the conversation into a spec.", true),
            skill("tailscale", "Reach machines on the tailnet.", true),
        ],
    });
    if !folders.is_null() {
        provider["workspaceSnapshots"] = folders;
    }
    Catalog::from_wire(&[provider])
}

fn codex_state() -> AppState {
    let mut s = state();
    report(&mut s, codex_catalog(json!(null)));
    s.set_composer_model(ModelSelection::new(ProviderKind::Codex, "gpt-6-luna"));
    s
}

fn report(s: &mut AppState, catalog: Catalog) {
    s.apply(Update::ProvidersUpdated {
        environment_id: EnvironmentId::new("local"),
        catalog,
    });
}

fn deploy_in(cwd: &str) -> serde_json::Value {
    json!([{"cwd": cwd, "checkedAt": "2026-12-30T00:00:00.000Z", "slashCommands": [], "skills": [
        {"name": "deploy", "path": "/wt/t1/.agents/skills/deploy/SKILL.md", "scope": "repo",
         "enabled": true}
    ]}])
}

#[test]
fn a_plugins_skill_is_offered_found_and_written_with_its_namespace() {
    let mut s = codex_state();
    typed(&mut s, "$");
    assert_eq!(
        labels(&s),
        [
            "/skill:herdr",
            "/skill:mattpocock-skills:to-spec",
            "/skill:tailscale"
        ]
    );
    typed(&mut s, "$tospe");
    assert_eq!(labels(&s), ["/skill:mattpocock-skills:to-spec"]);
    assert_eq!(
        s.accept_menu_item(None, "$tospe"),
        Some(MenuAccept::Replace {
            range: 0..6,
            text: "$mattpocock-skills:to-spec ".into(),
            mention: None
        })
    );
}

#[test]
fn opening_the_skills_asks_for_those_of_the_threads_folder_once() {
    let mut s = codex_state();
    let ask = Command::RefreshWorkspaceSkills {
        environment_id: EnvironmentId::new("local"),
        instance_id: "codex".into(),
        cwd: "/wt/t1".into(),
    };
    assert_eq!(typed(&mut s, "$"), std::slice::from_ref(&ask));
    assert_eq!(typed(&mut s, "$d"), []);
    // Opened again, it asks again: the server knows whether its answer still stands.
    assert_eq!(typed(&mut s, "d"), []);
    assert_eq!(typed(&mut s, "/"), [ask]);
}

#[test]
fn a_folders_skills_replace_the_providers_in_that_folder_only() {
    let mut s = codex_state();
    report(&mut s, codex_catalog(deploy_in("/elsewhere")));
    typed(&mut s, "$");
    assert_eq!(labels(&s).len(), 3);

    // The answer arrives while the popup is open.
    report(&mut s, codex_catalog(deploy_in("/wt/t1")));
    assert_eq!(labels(&s), ["/skill:deploy"]);
}

#[test]
fn skills_that_arrive_leave_the_highlight_on_its_row() {
    let mut s = codex_state();
    typed(&mut s, "$");
    s.move_menu_highlight(1);
    let mut folder = deploy_in("/wt/t1");
    let to_spec = json!({"name": "mattpocock-skills:to-spec", "scope": "user", "enabled": true,
        "description": "Turn the conversation into a spec.", "path": "/s/to-spec/SKILL.md"});
    folder[0]["skills"].as_array_mut().unwrap().push(json!({
        "name": "herdr", "path": "/s/herdr/SKILL.md", "enabled": true}));
    folder[0]["skills"].as_array_mut().unwrap().push(to_spec);
    report(&mut s, codex_catalog(folder));
    let menu = s.composer_menu().unwrap();
    assert_eq!(menu.items.len(), 3);
    assert_eq!(
        menu.highlighted_item().unwrap().label(),
        "/skill:mattpocock-skills:to-spec"
    );
}

/// Antigravity names a plugin's skill by itself and shows the plugin in `displayName`.
fn antigravity_state() -> AppState {
    let plugin_skill = |name: &str, plugin: &str, description: &str, enabled: bool| {
        json!({"name": name, "displayName": format!("{plugin}:{name}"), "scope": "user",
            "description": description, "path": format!("/p/{plugin}/skills/{name}/SKILL.md"),
            "enabled": enabled})
    };
    let mut s = state();
    report(
        &mut s,
        Catalog::from_wire(&[json!({
            "instanceId": "antigravity", "driver": "antigravity", "displayName": "Antigravity",
            "enabled": true, "installed": true, "status": "ready",
            "models": [{"slug": "gemini-4", "name": "Gemini 4", "isCustom": false}],
            "slashCommands": [],
            "skills": [
                plugin_skill("audit", "team", "Check the dependencies.", true),
                plugin_skill("off", "team", "A switched-off skill.", false),
                {"name": "lint", "path": "/s/lint/SKILL.md", "scope": "user", "enabled": true},
            ],
        })]),
    );
    s.set_composer_model(ModelSelection::new(ProviderKind::Antigravity, "gemini-4"));
    s
}

#[test]
fn a_plugins_skill_shows_its_plugin_and_is_written_by_its_own_name() {
    let mut s = antigravity_state();
    typed(&mut s, "$");
    assert_eq!(labels(&s), ["/skill:team:audit", "/skill:lint"]);
    for query in ["$audit", "$team", "$depend"] {
        typed(&mut s, query);
        assert_eq!(labels(&s), ["/skill:team:audit"], "{query}");
    }
    typed(&mut s, "/team");
    assert_eq!(labels(&s), ["/skill:team:audit"]);

    let text = "run $tea please";
    s.set_draft(text);
    s.composer_text_changed(text, "run $tea".len());
    assert_eq!(
        s.accept_menu_item(None, text),
        Some(MenuAccept::Replace {
            range: 4..9,
            text: "$audit ".into(),
            mention: None
        })
    );
}

#[test]
fn opening_antigravitys_skills_asks_for_those_of_the_threads_folder() {
    let mut s = antigravity_state();
    assert_eq!(
        typed(&mut s, "$"),
        [Command::RefreshWorkspaceSkills {
            environment_id: EnvironmentId::new("local"),
            instance_id: "antigravity".into(),
            cwd: "/wt/t1".into(),
        }]
    );
}
