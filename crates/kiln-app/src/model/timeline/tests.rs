//! Ported from T3's `MessagesTimeline.logic.test.ts`, `presentation` and `t3ToolSummary` tests.

use std::collections::HashSet;

use chrono::{DateTime, Duration, TimeZone, Utc};
use serde_json::json;

use super::tools::{self, ToolEntry};
use super::{TimelineInput, TimelineRow, WorkLine, format_duration, format_elapsed, timeline_rows};
use crate::model::types::{
    ItemId, ItemKind, NoticeTone, SubagentStatus, TaskCard, ToolCallKind, ToolStatus,
    TranscriptItem, TurnRef,
};

fn at(seconds: i64) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap() + Duration::seconds(seconds)
}

fn user(id: &str, seconds: i64) -> TranscriptItem {
    TranscriptItem {
        id: ItemId::new(id),
        created_at: at(seconds),
        turn: TurnRef::default(),
        kind: ItemKind::UserMessage {
            text: "Build it".into(),
            attachments: Vec::new(),
            context: Vec::new(),
        },
    }
}

fn in_run(run: &str, mut item: TranscriptItem) -> TranscriptItem {
    item.turn.run_id = Some(run.into());
    item
}

fn assistant(id: &str, run: &str, created: i64, updated: i64) -> TranscriptItem {
    TranscriptItem {
        id: ItemId::new(id),
        created_at: at(created),
        turn: TurnRef {
            run_id: Some(run.into()),
            updated_at: Some(at(updated)),
        },
        kind: ItemKind::AssistantMessage {
            markdown: "Done".into(),
            streaming: false,
        },
    }
}

fn tool(
    id: &str,
    run: &str,
    seconds: i64,
    call: ToolCallKind,
    status: ToolStatus,
) -> TranscriptItem {
    in_run(
        run,
        TranscriptItem {
            id: ItemId::new(id),
            created_at: at(seconds),
            turn: TurnRef::default(),
            kind: ItemKind::ToolCall {
                name: "Tool".into(),
                summary: String::new(),
                status,
                detail: String::new(),
                call,
            },
        },
    )
}

fn command(id: &str, run: &str, seconds: i64, text: &str) -> TranscriptItem {
    tool(
        id,
        run,
        seconds,
        ToolCallKind::Command {
            command: text.into(),
        },
        ToolStatus::Completed,
    )
}

fn dynamic(name: &str, input: serde_json::Value) -> ToolCallKind {
    ToolCallKind::Dynamic {
        tool_name: name.into(),
        input,
        output: None,
    }
}

fn other(id: &str, run: Option<&str>, seconds: i64, kind: ItemKind) -> TranscriptItem {
    TranscriptItem {
        id: ItemId::new(id),
        created_at: at(seconds),
        turn: TurnRef {
            run_id: run.map(Into::into),
            updated_at: None,
        },
        kind,
    }
}

fn no_title(_: &str) -> Option<String> {
    None
}

struct Rows {
    working: bool,
    show_activity: bool,
    expanded_turns: HashSet<String>,
    expanded_groups: HashSet<ItemId>,
}

impl Rows {
    fn settled() -> Self {
        Self {
            working: false,
            show_activity: false,
            expanded_turns: HashSet::new(),
            expanded_groups: HashSet::new(),
        }
    }

    fn working() -> Self {
        Self {
            working: true,
            show_activity: true,
            ..Self::settled()
        }
    }

    fn turn_open(mut self, key: &str) -> Self {
        self.expanded_turns.insert(key.into());
        self
    }

    fn of(&self, items: &[TranscriptItem]) -> Vec<TimelineRow> {
        timeline_rows(&TimelineInput {
            items: &items
                .iter()
                .cloned()
                .map(std::sync::Arc::new)
                .collect::<Vec<_>>(),
            working: self.working,
            show_activity: self.show_activity,
            expanded_turns: &self.expanded_turns,
            expanded_groups: &self.expanded_groups,
            root: Some("/repo"),
            thread_title: &no_title,
        })
    }
}

/// Rows by name: item ids, `fold:<label>`, `tool:<label>`, `group:<summary>`.
fn names(items: &[TranscriptItem], rows: &[TimelineRow]) -> Vec<String> {
    rows.iter()
        .map(|row| match row {
            TimelineRow::Item(ix) => items[*ix].id.as_str().to_owned(),
            TimelineRow::Reasoning { label, .. } => format!("reasoning:{label}"),
            TimelineRow::Thinking => "thinking".to_owned(),
            TimelineRow::TurnFold { label, .. } => format!("fold:{label}"),
            TimelineRow::Tool(WorkLine { label, .. }) => format!("tool:{label}"),
            TimelineRow::WorkGroup { summary, .. } => format!("group:{summary}"),
        })
        .collect()
}

// ---- turn folds ------------------------------------------------------------------------------

/// T3's "folds the first assistant message and settled work before the terminal response".
fn settled_turn() -> Vec<TranscriptItem> {
    vec![
        user("user-1", 0),
        assistant("assistant-first", "turn-1", 5, 6),
        command("work-1", "turn-1", 8, "cargo test"),
        assistant("assistant-final", "turn-1", 20, 22),
    ]
}

#[test]
fn a_settled_turn_folds_to_its_prompt_the_worked_for_row_and_its_final_answer() {
    let items = settled_turn();
    let rows = Rows::settled().of(&items);
    assert_eq!(
        names(&items, &rows),
        ["user-1", "fold:Worked for 22s", "assistant-final"]
    );
    assert!(matches!(
        &rows[1],
        TimelineRow::TurnFold { key, expanded: false, .. } if key == "turn-1"
    ));
}

#[test]
fn opening_the_fold_shows_the_work_in_between() {
    let items = settled_turn();
    let rows = Rows::settled().turn_open("turn-1").of(&items);
    assert_eq!(
        names(&items, &rows),
        [
            "user-1",
            "fold:Worked for 22s",
            "assistant-first",
            "tool:cargo test",
            "assistant-final"
        ]
    );
    assert!(matches!(
        &rows[1],
        TimelineRow::TurnFold { expanded: true, .. }
    ));
}

#[test]
fn the_running_turn_stays_open() {
    let items = settled_turn();
    let rows = Rows::working().of(&items);
    assert_eq!(
        names(&items, &rows),
        [
            "user-1",
            "assistant-first",
            "tool:cargo test",
            "assistant-final",
            "thinking"
        ]
    );
}

#[test]
fn an_earlier_turn_folds_while_the_latest_one_runs() {
    let mut items = settled_turn();
    items.push(user("user-2", 30));
    items.push(command("work-2", "turn-2", 31, "ls"));
    let rows = Rows::working().of(&items);
    assert_eq!(
        names(&items, &rows),
        [
            "user-1",
            "fold:Worked for 22s",
            "assistant-final",
            "user-2",
            "group:Running ls"
        ]
    );
}

#[test]
fn a_turn_with_a_streaming_answer_stays_open() {
    let mut items = settled_turn();
    if let ItemKind::AssistantMessage { streaming, .. } = &mut items[3].kind {
        *streaming = true;
    }
    let rows = Rows::settled().of(&items);
    assert!(
        !rows
            .iter()
            .any(|r| matches!(r, TimelineRow::TurnFold { .. }))
    );
}

#[test]
fn a_failed_turn_stays_open_with_every_step_on_its_own() {
    let items = vec![
        user("user-1", 0),
        command("a", "turn-1", 1, "cargo build"),
        command("b", "turn-1", 2, "cargo test"),
        other(
            "error",
            Some("turn-1"),
            3,
            ItemKind::Error {
                message: "boom".into(),
                usage_limit: None,
            },
        ),
    ];
    let rows = Rows::settled().of(&items);
    assert_eq!(
        names(&items, &rows),
        ["user-1", "tool:cargo build", "tool:cargo test", "error"]
    );
}

#[test]
fn a_turn_the_user_stopped_stays_open() {
    let mut items = settled_turn();
    items.push(other("stop", Some("turn-1"), 23, ItemKind::Interrupted));
    let rows = Rows::settled().of(&items);
    assert_eq!(
        names(&items, &rows),
        [
            "user-1",
            "assistant-first",
            "tool:cargo test",
            "assistant-final"
        ]
    );
}

#[test]
fn a_turn_with_nothing_to_hide_does_not_fold() {
    let items = vec![user("user-1", 0), assistant("answer", "turn-1", 1, 2)];
    let rows = Rows::settled().of(&items);
    assert_eq!(names(&items, &rows), ["user-1", "answer"]);
}

#[test]
fn completed_work_after_the_answer_folds_but_a_question_stays() {
    // T3's "folds %i completed activities after the terminal response" and "keeps answered
    // questions in their own row outside tool groups and turn folds".
    let items = vec![
        user("user-1", 0),
        command("before", "turn-1", 1, "ls"),
        other(
            "question",
            Some("turn-1"),
            2,
            ItemKind::Question {
                request_id: crate::model::RequestId::new("q"),
                questions: Vec::new(),
                state: crate::model::QuestionState::Answered,
                answers: Vec::new(),
                by_message: false,
                unanswerable: None,
                by_subagent: false,
            },
        ),
        assistant("answer", "turn-1", 3, 4),
        command("after", "turn-1", 5, "git status"),
    ];
    let rows = Rows::settled().of(&items);
    assert_eq!(
        names(&items, &rows),
        ["user-1", "fold:Worked for 5s", "question", "answer"]
    );
}

#[test]
fn only_the_latest_compaction_of_a_folded_turn_stays() {
    let compaction = |id: &str, s| {
        other(
            id,
            Some("turn-1"),
            s,
            ItemKind::Notice {
                text: "Context compacted".into(),
                tone: NoticeTone::Info,
                notification: false,
            },
        )
    };
    let items = vec![
        user("user-1", 0),
        compaction("c1", 1),
        command("work", "turn-1", 2, "ls"),
        compaction("c2", 3),
        assistant("answer", "turn-1", 4, 4),
    ];
    let rows = Rows::settled().of(&items);
    assert_eq!(
        names(&items, &rows),
        ["user-1", "fold:Worked for 4s", "c2", "answer"]
    );
}

#[test]
fn a_notification_stays_and_starts_a_turn_of_its_own() {
    let items = vec![
        user("user-1", 0),
        command("work", "turn-1", 1, "ls"),
        assistant("answer", "turn-1", 2, 3),
        other(
            "notice",
            Some("turn-2"),
            10,
            ItemKind::Notice {
                text: "Delegated task \"Fix it\" finished".into(),
                tone: NoticeTone::Info,
                notification: true,
            },
        ),
        command("work-2", "turn-2", 11, "cat out.txt"),
        assistant("answer-2", "turn-2", 12, 14),
    ];
    let rows = Rows::settled().of(&items);
    assert_eq!(
        names(&items, &rows),
        [
            "user-1",
            "fold:Worked for 3s",
            "answer",
            "notice",
            "fold:Worked for 4s",
            "answer-2"
        ]
    );
}

#[test]
fn a_running_task_card_stays_visible_in_a_folded_turn() {
    let card = |status| {
        ItemKind::Task(TaskCard {
            subagent_id: "task-1".into(),
            title: "Fix it".into(),
            status,
            child: None,
            app_owned: true,
            started_at: None,
            completed_at: None,
            detail: None,
        })
    };
    let items = vec![
        user("user-1", 0),
        other("card", Some("turn-1"), 1, card(SubagentStatus::Running)),
        command("work", "turn-1", 2, "ls"),
        assistant("answer", "turn-1", 3, 4),
    ];
    let rows = Rows::settled().of(&items);
    assert_eq!(
        names(&items, &rows),
        ["user-1", "fold:Worked for 4s", "card", "answer"]
    );

    let mut done = items.clone();
    done[1].kind = card(SubagentStatus::Completed);
    let rows = Rows::settled().of(&done);
    assert_eq!(
        names(&done, &rows),
        ["user-1", "fold:Worked for 4s", "answer"]
    );
}

#[test]
fn the_changed_files_and_a_proposed_plan_stay_outside_the_fold() {
    let items = vec![
        user("user-1", 0),
        command("work", "turn-1", 1, "ls"),
        assistant("answer", "turn-1", 2, 2),
        other(
            "plan",
            Some("turn-1"),
            3,
            ItemKind::ProposedPlan {
                markdown: "1. Do it".into(),
                streaming: false,
            },
        ),
        other(
            "changes",
            Some("turn-1"),
            4,
            ItemKind::TurnChanges(crate::model::TurnChanges {
                turn: 1,
                files: Vec::new(),
                total_files: 0,
                additions: 0,
                deletions: 0,
            }),
        ),
    ];
    let rows = Rows::settled().of(&items);
    assert_eq!(
        names(&items, &rows),
        ["user-1", "fold:Worked for 2s", "answer", "plan", "changes"]
    );
}

#[test]
fn a_steer_folds_the_work_after_it_on_its_own_continued_row() {
    let items = vec![
        user("user-1", 0),
        command("a", "turn-1", 1, "ls"),
        assistant("reply", "turn-1", 2, 3),
        user("steer", 10),
        command("b", "turn-1", 11, "pwd"),
        assistant("answer", "turn-1", 12, 15),
    ];
    let rows = Rows::settled().of(&items);
    assert_eq!(
        names(&items, &rows),
        [
            "user-1",
            "fold:Worked for 3s",
            "reply",
            "steer",
            "fold:Continued for 5s",
            "answer"
        ]
    );
    assert!(matches!(
        &rows[4],
        TimelineRow::TurnFold { key, .. } if key == "turn-1:steer:steer"
    ));
}

#[test]
fn runless_turns_fold_per_prompt() {
    let item = |id: &str, s, kind| other(id, None, s, kind);
    let tool = |id: &str, s| TranscriptItem {
        turn: TurnRef::default(),
        ..command(id, "x", s, "ls")
    };
    let items = vec![
        user("u1", 0),
        tool("w1", 1),
        item(
            "a1",
            2,
            ItemKind::AssistantMessage {
                markdown: "one".into(),
                streaming: false,
            },
        ),
        user("u2", 5),
        tool("w2", 6),
        item(
            "a2",
            7,
            ItemKind::AssistantMessage {
                markdown: "two".into(),
                streaming: false,
            },
        ),
    ];
    let rows = Rows::settled().of(&items);
    assert_eq!(
        names(&items, &rows),
        [
            "u1",
            "fold:Worked for 2s",
            "a1",
            "u2",
            "fold:Worked for 2s",
            "a2"
        ]
    );
}

#[test]
fn runless_work_before_any_prompt_never_folds() {
    let message = |id: &str, s| {
        other(
            id,
            None,
            s,
            ItemKind::AssistantMessage {
                markdown: "hi".into(),
                streaming: false,
            },
        )
    };
    let items = vec![message("a1", 0), message("a2", 5)];
    let rows = Rows::settled().of(&items);
    assert_eq!(names(&items, &rows), ["a1", "a2"]);
}

// ---- tool groups -----------------------------------------------------------------------------

#[test]
fn consecutive_calls_group_under_one_summary_that_opens_into_lines() {
    let items = vec![
        user("user-1", 0),
        command("c1", "turn-1", 1, "cargo build"),
        command("c2", "turn-1", 2, "cargo test"),
        tool(
            "read",
            "turn-1",
            3,
            dynamic("mcp__t3-code__t3_thread_read", json!({"threadId": "t-9"})),
            ToolStatus::Completed,
        ),
    ];
    let rows = Rows::working().of(&items);
    assert_eq!(
        names(&items, &rows),
        [
            "user-1",
            "group:Ran 2 commands and read 1 thread",
            "thinking"
        ]
    );
    let TimelineRow::WorkGroup {
        anchor,
        lines,
        expanded,
        ..
    } = &rows[1]
    else {
        panic!("a group");
    };
    assert_eq!(anchor.as_str(), "c1");
    assert!(!expanded);
    let labels: Vec<&str> = lines.iter().map(|l| l.label.as_str()).collect();
    assert_eq!(labels, ["cargo build", "cargo test", "Read a thread"]);

    let mut open = Rows::working();
    open.expanded_groups.insert(ItemId::new("c1"));
    assert!(matches!(
        &open.of(&items)[1],
        TimelineRow::WorkGroup { expanded: true, .. }
    ));
}

#[test]
fn a_running_call_shows_what_the_group_is_doing() {
    let items = vec![
        user("user-1", 0),
        command("c1", "turn-1", 1, "ls"),
        tool(
            "c2",
            "turn-1",
            2,
            ToolCallKind::Command {
                command: "/bin/zsh -lc 'cargo test -p kiln-app'".into(),
            },
            ToolStatus::Running,
        ),
    ];
    let rows = Rows::working().of(&items);
    assert!(matches!(
        &rows[1],
        TimelineRow::WorkGroup { summary, live: true, .. } if summary == "Running cargo"
    ));
}

#[test]
fn live_codex_activity_shows_the_summary_and_keeps_a_fast_command_visible() {
    let mut items = vec![
        user("user-1", 0),
        tool(
            "older-command",
            "turn-1",
            1,
            ToolCallKind::Command {
                command: "cargo test".into(),
            },
            ToolStatus::Running,
        ),
        assistant("update", "turn-1", 2, 2),
        other(
            "summary",
            Some("turn-1"),
            3,
            ItemKind::Reasoning {
                text: "**Reading the tests**\n\n**Inserting delayed-send fixture**\n\nChecking the test setup.".into(),
                streaming: false,
            },
        ),
        command("fast-command", "turn-1", 4, "rg delayed_send"),
    ];
    let rows = Rows::working().of(&items);
    assert_eq!(
        names(&items, &rows),
        [
            "user-1",
            "group:Running cargo",
            "update",
            "reasoning:Inserting delayed-send fixture",
            "group:Running rg",
        ]
    );
    items.push(assistant("final", "turn-1", 5, 6));
    let rows = Rows::settled().turn_open("turn-1").of(&items);
    assert!(matches!(&rows[rows.len() - 2], TimelineRow::Tool(_)));
}

#[test]
fn thinking_stays_visible_during_a_quiet_turn() {
    let items = [user("user-1", 0), assistant("update", "turn-1", 1, 2)];
    assert_eq!(
        names(&items, &Rows::working().of(&items)),
        ["user-1", "update", "thinking"]
    );
    assert!(!Rows::settled().of(&items).contains(&TimelineRow::Thinking));
    let waiting = Rows {
        show_activity: false,
        ..Rows::working()
    };
    assert!(!waiting.of(&items).contains(&TimelineRow::Thinking));
}

#[test]
fn a_streamed_reasoning_preview_takes_over_then_yields_to_thinking() {
    let mut items = [
        user("user-1", 0),
        other(
            "summary",
            Some("turn-1"),
            1,
            ItemKind::Reasoning {
                text: String::new(),
                streaming: true,
            },
        ),
    ];
    let working = Rows::working();
    assert_eq!(
        names(&items, &working.of(&items)),
        ["user-1", "reasoning:Thinking"]
    );
    items[1].kind = ItemKind::Reasoning {
        text: "**Checking final suite results**".into(),
        streaming: true,
    };
    assert_eq!(
        names(&items, &working.of(&items)),
        ["user-1", "reasoning:Checking final suite results"]
    );
    items[1].kind = ItemKind::Reasoning {
        text: "**Checking final suite results**".into(),
        streaming: false,
    };
    assert_eq!(
        names(&items, &working.of(&items)),
        [
            "user-1",
            "reasoning:Checking final suite results",
            "thinking"
        ]
    );
}

#[test]
fn a_lone_call_shows_its_own_line() {
    let items = vec![
        user("user-1", 0),
        tool(
            "edit",
            "turn-1",
            1,
            ToolCallKind::FileChange {
                path: "/repo/src/main.rs".into(),
            },
            ToolStatus::Completed,
        ),
    ];
    let rows = Rows::working().of(&items);
    assert_eq!(
        names(&items, &rows),
        ["user-1", "tool:Changed 1 file", "thinking"]
    );
}

#[test]
fn a_delegation_with_a_task_card_shows_only_the_card() {
    let delegate = |output| ToolCallKind::Dynamic {
        tool_name: "mcp__t3-code__delegate_task".into(),
        input: json!({"title": "Fix it", "prompt": "…"}),
        output,
    };
    let card = other(
        "card",
        Some("turn-1"),
        2,
        ItemKind::Task(TaskCard {
            subagent_id: "task-1".into(),
            title: "Fix it".into(),
            status: SubagentStatus::Running,
            child: None,
            app_owned: true,
            started_at: None,
            completed_at: None,
            detail: None,
        }),
    );
    let items = vec![
        user("user-1", 0),
        tool(
            "delegate",
            "turn-1",
            1,
            delegate(Some(json!({"taskId": "task-1"}))),
            ToolStatus::Completed,
        ),
        card.clone(),
    ];
    let rows = Rows::working().of(&items);
    assert_eq!(names(&items, &rows), ["user-1", "card"]);

    // Without a task id to match, the call stays.
    let items = vec![
        user("user-1", 0),
        tool(
            "delegate",
            "turn-1",
            1,
            delegate(None),
            ToolStatus::Completed,
        ),
        card,
    ];
    let rows = Rows::working().of(&items);
    assert_eq!(
        names(&items, &rows),
        ["user-1", "tool:Delegated a child task", "card"]
    );
}

// ---- summaries -------------------------------------------------------------------------------

fn summary(calls: &[(ToolCallKind, ToolStatus)]) -> String {
    let entries: Vec<ToolEntry<'_>> = calls
        .iter()
        .map(|(call, status)| ToolEntry {
            call,
            status: *status,
        })
        .collect();
    tools::summarize(&entries)
}

fn ok(call: ToolCallKind) -> (ToolCallKind, ToolStatus) {
    (call, ToolStatus::Completed)
}

fn cmd(text: &str) -> ToolCallKind {
    ToolCallKind::Command {
        command: text.into(),
    }
}

fn edit(path: &str) -> ToolCallKind {
    ToolCallKind::FileChange { path: path.into() }
}

#[test]
fn summaries_count_each_kind_of_step() {
    assert_eq!(summary(&[ok(cmd("a"))]), "Ran 1 command");
    assert_eq!(
        summary(&[
            ok(cmd("a")),
            ok(cmd("b")),
            ok(cmd("c")),
            ok(cmd("d")),
            ok(cmd("e")),
            ok(edit("x.rs"))
        ]),
        "Ran 5 commands and changed 1 file"
    );
    // Edits count files, not calls.
    assert_eq!(
        summary(&[ok(edit("x.rs")), ok(edit("x.rs")), ok(edit("y.rs"))]),
        "Changed 2 files"
    );
    assert_eq!(
        summary(&[ok(dynamic("Read", json!({"file_path": "/repo/a.rs"})))]),
        "Read 1 file"
    );
    assert_eq!(
        summary(&[ok(dynamic("Grep", json!({"pattern": "foo"})))]),
        "Searched code 1 time"
    );
    assert_eq!(
        summary(&[ok(dynamic("SomethingElse", json!({})))]),
        "Used 1 tool"
    );
}

#[test]
fn summaries_show_two_clauses_and_count_the_rest() {
    // Changes first, then reads; anything else becomes "other actions".
    assert_eq!(
        summary(&[
            ok(dynamic("Read", json!({"file_path": "a"}))),
            ok(dynamic("Grep", json!({"pattern": "x"}))),
            ok(cmd("ls")),
            ok(dynamic("Mystery", json!({}))),
        ]),
        "Read 1 file, ran 1 command, and performed 2 other actions"
    );
}

#[test]
fn t3_tools_summarize_by_what_they_did() {
    assert_eq!(
        summary(&[
            ok(cmd("ls")),
            ok(dynamic(
                "mcp__t3-code__t3_thread_read",
                json!({"threadId": "a"})
            )),
        ]),
        "Ran 1 command and read 1 thread"
    );
    assert_eq!(
        summary(&[
            ok(dynamic(
                "mcp__t3-code__t3_thread_read",
                json!({"threadId": "a"})
            )),
            ok(dynamic(
                "mcp__t3-code__t3_thread_read",
                json!({"threadId": "a"})
            )),
            ok(dynamic(
                "mcp__t3-code__t3_thread_read",
                json!({"threadId": "b"})
            )),
        ]),
        "Read 2 threads"
    );
    assert_eq!(
        summary(&[(
            ToolCallKind::Dynamic {
                tool_name: "mcp__t3-code__delegate_task".into(),
                input: json!({"title": "x"}),
                output: Some(json!({"taskId": "t1"})),
            },
            ToolStatus::Completed
        )]),
        "Delegated 1 task"
    );
    // An error result is a failed call: nothing was done.
    assert_eq!(
        summary(&[(
            ToolCallKind::Dynamic {
                tool_name: "mcp__t3-code__delegate_task".into(),
                input: json!({"title": "x"}),
                output: Some(json!({"isError": true, "content": [{"type": "text", "text": "no"}]})),
            },
            ToolStatus::Completed
        )]),
        "Tried to delegate 1 task"
    );
    assert_eq!(
        summary(&[ok(dynamic("mcp__t3-code__t3_thread_list", json!({})))]),
        "Listed threads 1 time"
    );
}

#[test]
fn t3_tool_results_are_read_through_their_content_blocks() {
    let call = ToolCallKind::Dynamic {
        tool_name: "mcp__t3-code__delegate_task".into(),
        input: json!({}),
        output: Some(json!({"content": [{"type": "text", "text": "{\"taskId\":\"task-7\"}"}]})),
    };
    assert_eq!(tools::delegated_task_id(&call).as_deref(), Some("task-7"));
    assert!(tools::is_delegate(&call));
    assert!(!tools::is_delegate(&cmd("ls")));
}

// ---- lines -----------------------------------------------------------------------------------

fn line(call: ToolCallKind, status: ToolStatus, title: &dyn Fn(&str) -> Option<String>) -> String {
    tools::entry_label(
        &ToolEntry {
            call: &call,
            status,
        },
        Some("/repo"),
        title,
    )
}

#[test]
fn lines_name_what_a_call_did() {
    let done = ToolStatus::Completed;
    assert_eq!(
        line(cmd("cargo test --workspace"), done, &no_title),
        "cargo test --workspace"
    );
    assert_eq!(
        line(cmd("/bin/zsh -lc 'git status --short'"), done, &no_title),
        "git status --short"
    );
    assert_eq!(
        line(edit("/repo/src/lib.rs"), done, &no_title),
        "src/lib.rs"
    );
    assert_eq!(
        line(
            dynamic("Read", json!({"file_path": "/repo/a/b.rs"})),
            done,
            &no_title
        ),
        "Read a/b.rs"
    );
    assert_eq!(
        line(
            dynamic("Grep", json!({"pattern": "fn main", "path": "/repo/src"})),
            done,
            &no_title
        ),
        "Searched fn main in src"
    );
}

#[test]
fn a_skill_call_names_its_skill() {
    let label = |tool: &str, input| line(dynamic(tool, input), ToolStatus::Running, &no_title);
    assert_eq!(
        label(
            "Skill",
            json!({"skill": "tools:code-review", "args": "main"})
        ),
        "Skill tools:code-review"
    );
    assert_eq!(label("skill", json!({"name": "tdd"})), "Skill tdd");
    assert!(tools::is_skill(&dynamic("Skill", json!({}))));
    assert!(!tools::is_skill(&dynamic("mcp__x__skill", json!({}))));
    assert!(!tools::is_skill(&dynamic("ToolSearch", json!({}))));
    // The input may not have arrived yet.
    assert_eq!(label("Skill", json!({})), "Skill");
    // Another server's tool keeps its own name.
    assert_eq!(
        label("mcp__x__skill", json!({"name": "tdd"})),
        "mcp__x__skill"
    );
}

#[test]
fn t3_tools_get_friendly_lines_never_raw_json() {
    let done = ToolStatus::Completed;
    assert_eq!(
        line(
            dynamic("mcp__t3-code__delegate_task", json!({"title": "Fix it"})),
            done,
            &no_title
        ),
        "Delegated a child task"
    );
    assert_eq!(
        line(
            dynamic("mcp__t3-code__t3_thread_send", json!({"threadId": "x"})),
            ToolStatus::Running,
            &no_title
        ),
        "Sending to a thread"
    );
    assert_eq!(
        line(
            dynamic("mcp__t3-code__orchestrator_capabilities", json!({})),
            ToolStatus::Failed,
            &no_title
        ),
        "Failed to get orchestration capabilities"
    );
    let titles = |id: &str| (id == "t-9").then(|| "Ship DOG1".to_owned());
    assert_eq!(
        line(
            dynamic("mcp__t3-code__t3_thread_read", json!({"threadId": "t-9"})),
            done,
            &titles
        ),
        "Read thread “Ship DOG1”"
    );
    // Other namespaces are not T3's tools.
    assert_eq!(
        line(
            dynamic("mcp__github__delegate_task", json!({})),
            done,
            &no_title
        ),
        "mcp__github__delegate_task"
    );
    assert_eq!(
        line(dynamic("t3-code.task_status", json!({})), done, &no_title),
        "Got delegated task status"
    );
}

// ---- durations -------------------------------------------------------------------------------

#[test]
fn durations_read_as_t3_writes_them() {
    assert_eq!(format_duration(0), "1ms");
    assert_eq!(format_duration(820), "820ms");
    assert_eq!(format_duration(4_200), "4.2s");
    assert_eq!(format_duration(4_000), "4s");
    assert_eq!(format_duration(22_000), "22s");
    assert_eq!(format_duration(59_600), "1m 0s");
    assert_eq!(format_duration(125_000), "2m 5s");
    assert_eq!(format_duration(3_785_000), "1h 3m 5s");
    assert_eq!(format_duration(7_200_000), "2h");
    assert_eq!(format_duration(7_205_000), "2h 5s");

    assert_eq!(format_elapsed(45_900), "45s");
    assert_eq!(format_elapsed(125_000), "2m 05s");
    assert_eq!(format_elapsed(3_780_000), "1h 03m");
}
