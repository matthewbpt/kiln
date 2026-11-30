use chrono::{DateTime, TimeZone, Utc};

use super::*;

fn t(min: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(1_790_000_000 + min * 60, 0).unwrap()
}

fn env(id: &str, kind: EnvironmentKind) -> Environment {
    Environment {
        id: EnvironmentId::new(id),
        label: id.to_string(),
        kind,
        connection: ConnectionState::Connected,
    }
}

fn project(id: &str, env: &str) -> Project {
    Project {
        id: ProjectId::new(id),
        environment_id: EnvironmentId::new(env),
        name: id.to_string(),
        workspace_root: format!("/src/{id}"),
    }
}

fn thread(id: &str, project: &str, updated: i64) -> ThreadShell {
    ThreadShell {
        id: ThreadId::new(id),
        project_id: ProjectId::new(project),
        title: id.to_string(),
        session: None,
        has_pending_approval: false,
        last_error: None,
        created_at: t(0),
        updated_at: t(updated),
        branch: None,
        worktree_path: None,
        model: ModelSelection::new(ProviderKind::Codex, "gpt-5.5-codex"),
        runtime_mode: RuntimeMode::FullAccess,
        archived: false,
    }
}

fn item(id: &str, kind: ItemKind) -> TranscriptItem {
    TranscriptItem {
        id: ItemId::new(id),
        created_at: t(1),
        kind,
    }
}

fn assistant(id: &str, text: &str) -> TranscriptItem {
    item(
        id,
        ItemKind::AssistantMessage {
            markdown: text.into(),
            streaming: true,
        },
    )
}

fn approval(id: &str, request: &str) -> TranscriptItem {
    item(
        id,
        ItemKind::Approval {
            request_id: RequestId::new(request),
            summary: "Run `cargo test`".into(),
            detail: String::new(),
            state: ApprovalState::Pending,
        },
    )
}

/// local env with projects `a` (threads a1 older, a2 newer) and `b` (b1);
/// remote env with project `r` (r1).
fn state() -> AppState {
    let mut s = AppState::default();
    s.apply(Update::Snapshot(Snapshot {
        environments: vec![
            env("remote", EnvironmentKind::Remote),
            env("local", EnvironmentKind::Local),
        ],
        projects: vec![
            project("a", "local"),
            project("b", "local"),
            project("r", "remote"),
        ],
        threads: vec![
            thread("a1", "a", 1),
            thread("a2", "a", 5),
            thread("b1", "b", 3),
            thread("r1", "r", 2),
        ],
        transcripts: vec![],
        ..Default::default()
    }));
    s
}

/// (environment, [(project, [thread])]) ids in sidebar order.
type SidebarIds = Vec<(String, Vec<(String, Vec<String>)>)>;

fn sidebar_ids(s: &AppState) -> SidebarIds {
    s.sidebar()
        .into_iter()
        .map(|e| {
            (
                e.environment.id.0.clone(),
                e.projects
                    .into_iter()
                    .map(|p| {
                        (
                            p.project.id.0.clone(),
                            p.threads.iter().map(|t| t.id.0.clone()).collect(),
                        )
                    })
                    .collect(),
            )
        })
        .collect()
}

fn ids(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

// ---- sidebar grouping / ordering -------------------------------------------

#[test]
fn sidebar_groups_by_environment_local_first_and_orders_threads_newest_first() {
    let s = state();
    assert_eq!(
        sidebar_ids(&s),
        vec![
            (
                "local".into(),
                vec![("a".into(), ids(&["a2", "a1"])), ("b".into(), ids(&["b1"]))]
            ),
            ("remote".into(), vec![("r".into(), ids(&["r1"]))]),
        ]
    );
}

#[test]
fn thread_update_reorders_and_archived_threads_hide_until_toggled() {
    let mut s = state();
    s.apply(Update::ThreadUpserted(thread("a1", "a", 9)));
    let mut archived = thread("a2", "a", 5);
    archived.archived = true;
    s.apply(Update::ThreadUpserted(archived));

    assert_eq!(sidebar_ids(&s)[0].1[0], ("a".into(), ids(&["a1"])));
    assert_eq!(s.sidebar()[0].projects[0].archived_count, 1);

    s.toggle_show_archived();
    assert_eq!(sidebar_ids(&s)[0].1[0], ("a".into(), ids(&["a1", "a2"])));
}

#[test]
fn collapsed_project_hides_its_threads_from_list_and_navigation() {
    let mut s = state();
    s.toggle_project_collapsed(&ProjectId::new("a"));
    let sidebar = s.sidebar();
    assert!(sidebar[0].projects[0].collapsed);
    assert!(sidebar[0].projects[0].threads.is_empty());
    assert_eq!(
        s.navigation_order(),
        vec![ThreadId::new("b1"), ThreadId::new("r1")]
    );
}

// ---- selection & navigation -------------------------------------------------

#[test]
fn select_next_and_previous_walk_the_visible_order_and_clamp() {
    let mut s = state();
    // Nothing selected: down picks the first row, up the last.
    s.select_next();
    assert_eq!(s.selected(), Some(&ThreadId::new("a2")));
    s.select_next();
    s.select_next();
    s.select_next();
    assert_eq!(s.selected(), Some(&ThreadId::new("r1")));
    s.select_next();
    assert_eq!(s.selected(), Some(&ThreadId::new("r1")));
    s.select_previous();
    assert_eq!(s.selected(), Some(&ThreadId::new("b1")));

    let mut s = state();
    s.select_previous();
    assert_eq!(s.selected(), Some(&ThreadId::new("r1")));
}

#[test]
fn selecting_unknown_thread_is_ignored() {
    let mut s = state();
    s.select(&ThreadId::new("a1"));
    s.select(&ThreadId::new("nope"));
    assert_eq!(s.selected(), Some(&ThreadId::new("a1")));
    assert_eq!(s.selected_thread().unwrap().title, "a1");
}

#[test]
fn snapshot_without_a_selection_keeps_nothing_selected_and_drops_vanished_selection() {
    let mut s = state();
    assert_eq!(s.selected(), None);
    s.select(&ThreadId::new("b1"));
    s.apply(Update::Snapshot(Snapshot {
        environments: vec![env("local", EnvironmentKind::Local)],
        projects: vec![project("a", "local")],
        threads: vec![thread("a1", "a", 1)],
        transcripts: vec![],
        ..Default::default()
    }));
    assert_eq!(s.selected(), None);
}

// ---- status derivation -------------------------------------------------------

#[test]
fn status_derivation_prefers_approval_then_running_then_error() {
    let mut th = thread("x", "a", 0);
    assert_eq!(th.status(), ThreadStatus::Idle);
    th.session = Some(SessionStatus::Ready);
    assert_eq!(th.status(), ThreadStatus::Idle);
    th.session = Some(SessionStatus::Running);
    assert_eq!(th.status(), ThreadStatus::Running);
    th.has_pending_approval = true;
    assert_eq!(th.status(), ThreadStatus::Waiting);
    th.has_pending_approval = false;
    th.session = Some(SessionStatus::Error);
    assert_eq!(th.status(), ThreadStatus::Error);
    th.session = Some(SessionStatus::Stopped);
    th.last_error = Some("boom".into());
    assert_eq!(th.status(), ThreadStatus::Error);
}

#[test]
fn optimistic_send_shows_running_until_backend_reports_the_thread() {
    let mut s = state();
    s.select(&ThreadId::new("a1"));
    s.set_draft("hi");
    s.submit_composer(t(10)).unwrap();
    assert_eq!(
        s.thread_status(&ThreadId::new("a1")),
        Some(ThreadStatus::Running)
    );

    let mut ready = thread("a1", "a", 11);
    ready.session = Some(SessionStatus::Ready);
    s.apply(Update::ThreadUpserted(ready));
    assert_eq!(
        s.thread_status(&ThreadId::new("a1")),
        Some(ThreadStatus::Idle)
    );
}

// ---- transcript ----------------------------------------------------------------

#[test]
fn transcript_items_append_update_by_id_and_stream_deltas() {
    let mut s = state();
    let a1 = ThreadId::new("a1");
    let out = s.apply(Update::ItemUpserted {
        thread_id: a1.clone(),
        item: assistant("m1", "Hel"),
    });
    assert_eq!(
        out.transcript_changes,
        vec![(a1.clone(), TranscriptChange::Inserted(0))]
    );

    let out = s.apply(Update::AssistantDelta {
        thread_id: a1.clone(),
        item_id: ItemId::new("m1"),
        delta: "lo".into(),
    });
    assert_eq!(
        out.transcript_changes,
        vec![(a1.clone(), TranscriptChange::Updated(0))]
    );

    s.apply(Update::ItemUpserted {
        thread_id: a1.clone(),
        item: item(
            "tool",
            ItemKind::ToolCall {
                name: "bash".into(),
                summary: "ls".into(),
                status: ToolStatus::Running,
                detail: String::new(),
            },
        ),
    });
    let out = s.apply(Update::ItemUpserted {
        thread_id: a1.clone(),
        item: item(
            "tool",
            ItemKind::ToolCall {
                name: "bash".into(),
                summary: "ls".into(),
                status: ToolStatus::Completed,
                detail: "Cargo.toml".into(),
            },
        ),
    });
    assert_eq!(
        out.transcript_changes,
        vec![(a1.clone(), TranscriptChange::Updated(1))]
    );

    let items = s.transcript(&a1).items();
    assert_eq!(items.len(), 2);
    assert!(
        matches!(&items[0].kind, ItemKind::AssistantMessage { markdown, .. } if markdown == "Hello")
    );
    assert!(matches!(
        &items[1].kind,
        ItemKind::ToolCall {
            status: ToolStatus::Completed,
            ..
        }
    ));
}

#[test]
fn delta_for_unknown_item_changes_nothing() {
    let mut s = state();
    let out = s.apply(Update::AssistantDelta {
        thread_id: ThreadId::new("a1"),
        item_id: ItemId::new("ghost"),
        delta: "x".into(),
    });
    assert!(out.transcript_changes.is_empty());
    assert!(s.transcript(&ThreadId::new("a1")).items().is_empty());
}

#[test]
fn toggling_item_expansion() {
    let mut s = state();
    let id = ItemId::new("tool");
    assert!(!s.is_expanded(&id));
    s.toggle_item_expanded(&id);
    assert!(s.is_expanded(&id));
    s.toggle_item_expanded(&id);
    assert!(!s.is_expanded(&id));
}

// ---- approvals -------------------------------------------------------------------

#[test]
fn pending_approval_marks_thread_waiting_and_resolves_once() {
    let mut s = state();
    let a1 = ThreadId::new("a1");
    s.select(&a1);
    s.apply(Update::ItemUpserted {
        thread_id: a1.clone(),
        item: approval("ap", "req-1"),
    });
    assert_eq!(s.thread_status(&a1), Some(ThreadStatus::Waiting));
    assert_eq!(s.pending_approval().unwrap().id, ItemId::new("ap"));

    let cmd = s.respond_to_approval(&RequestId::new("req-1"), ApprovalDecision::Approve);
    assert_eq!(
        cmd,
        Some(Command::RespondToApproval {
            thread_id: a1.clone(),
            request_id: RequestId::new("req-1"),
            decision: ApprovalDecision::Approve,
        })
    );
    assert!(s.pending_approval().is_none());
    assert_ne!(s.thread_status(&a1), Some(ThreadStatus::Waiting));
    // Double-click / second response is a no-op.
    assert_eq!(
        s.respond_to_approval(&RequestId::new("req-1"), ApprovalDecision::Deny),
        None
    );
}

#[test]
fn backend_resolution_of_approval_clears_waiting() {
    let mut s = state();
    let a1 = ThreadId::new("a1");
    s.apply(Update::ItemUpserted {
        thread_id: a1.clone(),
        item: approval("ap", "req-1"),
    });
    let mut resolved = approval("ap", "req-1");
    if let ItemKind::Approval { state, .. } = &mut resolved.kind {
        *state = ApprovalState::Resolved(ApprovalDecision::Deny);
    }
    s.apply(Update::ItemUpserted {
        thread_id: a1.clone(),
        item: resolved,
    });
    assert_eq!(s.thread_status(&a1), Some(ThreadStatus::Idle));
}

#[test]
fn shell_update_does_not_resurrect_a_locally_resolved_approval_in_loaded_transcript() {
    let mut s = state();
    let a1 = ThreadId::new("a1");
    s.select(&a1);
    s.apply(Update::ItemUpserted {
        thread_id: a1.clone(),
        item: approval("ap", "req-1"),
    });
    s.respond_to_approval(&RequestId::new("req-1"), ApprovalDecision::Approve);
    // A stale shell still says pending, but the loaded transcript knows better.
    let mut stale = thread("a1", "a", 2);
    stale.has_pending_approval = true;
    s.apply(Update::ThreadUpserted(stale));
    assert_eq!(s.thread_status(&a1), Some(ThreadStatus::Idle));
}

// ---- composer state machine ----------------------------------------------------

#[test]
fn composer_send_requires_selection_and_non_blank_draft() {
    let mut s = state();
    assert_eq!(s.composer_action(), ComposerAction::Send { enabled: false });
    s.set_draft("hello");
    // No thread selected → nothing to send to.
    assert_eq!(s.submit_composer(t(10)), None);

    s.select(&ThreadId::new("a1"));
    s.set_draft("   \n ");
    assert_eq!(s.composer_action(), ComposerAction::Send { enabled: false });
    assert_eq!(s.submit_composer(t(10)), None);
}

#[test]
fn composer_submit_emits_send_appends_user_message_clears_draft_and_bumps_thread() {
    let mut s = state();
    let a1 = ThreadId::new("a1");
    s.select(&a1);
    s.set_draft("  fix the bug \n");
    assert_eq!(s.composer_action(), ComposerAction::Send { enabled: true });

    let cmd = s.submit_composer(t(10)).expect("send");
    let Command::SendMessage {
        thread_id,
        message_id,
        text,
        model,
        runtime_mode,
    } = cmd
    else {
        panic!("expected SendMessage, got {cmd:?}");
    };
    assert_eq!(thread_id, a1);
    assert_eq!(text, "fix the bug");
    assert_eq!(model.provider, ProviderKind::Codex);
    assert_eq!(runtime_mode, RuntimeMode::FullAccess);

    assert_eq!(s.draft(), "");
    let items = s.transcript(&a1).items();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, message_id);
    assert!(matches!(&items[0].kind, ItemKind::UserMessage { text } if text == "fix the bug"));
    // Bumped to the top of its project.
    assert_eq!(sidebar_ids(&s)[0].1[0].1, ids(&["a1", "a2"]));

    // Running → the button becomes Stop and Enter does nothing.
    assert_eq!(s.composer_action(), ComposerAction::Stop);
    s.set_draft("more");
    assert_eq!(s.submit_composer(t(11)), None);

    // Backend echo of the optimistic message is deduplicated by id.
    let out = s.apply(Update::ItemUpserted {
        thread_id: a1.clone(),
        item: TranscriptItem {
            id: message_id,
            created_at: t(10),
            kind: ItemKind::UserMessage {
                text: "fix the bug".into(),
            },
        },
    });
    assert_eq!(
        out.transcript_changes,
        vec![(a1.clone(), TranscriptChange::Updated(0))]
    );
}

#[test]
fn stop_only_when_running() {
    let mut s = state();
    let a1 = ThreadId::new("a1");
    s.select(&a1);
    assert_eq!(s.stop(), None);
    let mut running = thread("a1", "a", 3);
    running.session = Some(SessionStatus::Running);
    s.apply(Update::ThreadUpserted(running));
    assert_eq!(s.composer_action(), ComposerAction::Stop);
    assert_eq!(s.stop(), Some(Command::Stop { thread_id: a1 }));
}

#[test]
fn drafts_are_kept_per_thread() {
    let mut s = state();
    s.select(&ThreadId::new("a1"));
    s.set_draft("one");
    s.select(&ThreadId::new("b1"));
    assert_eq!(s.draft(), "");
    s.set_draft("two");
    s.select(&ThreadId::new("a1"));
    assert_eq!(s.draft(), "one");
}

#[test]
fn composer_model_and_mode_pickers_apply_to_the_next_send() {
    let mut s = state();
    s.select(&ThreadId::new("a1"));
    let claude = ModelSelection::new(ProviderKind::ClaudeAgent, "claude-opus-5-5");
    s.set_composer_model(claude.clone());
    s.set_composer_runtime_mode(RuntimeMode::ApprovalRequired);
    // A backend shell update must not clobber the user's pick.
    s.apply(Update::ThreadUpserted(thread("a1", "a", 4)));
    assert_eq!(s.composer_model(), Some(claude.clone()));

    s.set_draft("go");
    let Some(Command::SendMessage {
        model,
        runtime_mode,
        ..
    }) = s.submit_composer(t(10))
    else {
        panic!()
    };
    assert_eq!(model, claude);
    assert_eq!(runtime_mode, RuntimeMode::ApprovalRequired);
}

// ---- new thread --------------------------------------------------------------------

#[test]
fn new_thread_in_selected_project_is_created_and_selected() {
    let mut s = state();
    s.select(&ThreadId::new("b1"));
    let cmd = s.new_thread(t(20)).expect("create");
    let Command::CreateThread {
        thread_id,
        project_id,
        ..
    } = cmd
    else {
        panic!()
    };
    assert_eq!(project_id, ProjectId::new("b"));
    assert_eq!(s.selected(), Some(&thread_id));
    assert_eq!(s.selected_thread().unwrap().title, "New thread");
    assert_eq!(sidebar_ids(&s)[0].1[1].1[0], thread_id.0);
}

#[test]
fn new_thread_without_selection_uses_first_local_project_and_none_without_projects() {
    let mut s = state();
    let Some(Command::CreateThread { project_id, .. }) = s.new_thread(t(20)) else {
        panic!()
    };
    assert_eq!(project_id, ProjectId::new("a"));

    let mut empty = AppState::default();
    assert_eq!(empty.new_thread(t(20)), None);
}

#[test]
fn new_thread_expands_a_collapsed_project() {
    let mut s = state();
    s.select(&ThreadId::new("a1"));
    s.toggle_project_collapsed(&ProjectId::new("a"));
    s.new_thread(t(20)).unwrap();
    assert!(!s.sidebar()[0].projects[0].collapsed);
}

#[test]
fn new_thread_in_a_specific_project_ignores_the_selection() {
    let mut s = state();
    s.select(&ThreadId::new("a1"));
    let Some(Command::CreateThread { project_id, .. }) =
        s.new_thread_in(&ProjectId::new("r"), t(20))
    else {
        panic!()
    };
    assert_eq!(project_id, ProjectId::new("r"));
    assert_eq!(s.selected_thread().unwrap().project_id, ProjectId::new("r"));
    assert_eq!(s.new_thread_in(&ProjectId::new("nope"), t(20)), None);
}

// ---- backend-driven removals and transcript loads ---------------------------

#[test]
fn removing_an_environment_drops_its_projects_threads_and_selection() {
    let mut s = state();
    s.select(&ThreadId::new("r1"));
    s.apply(Update::EnvironmentRemoved(EnvironmentId::new("remote")));
    assert_eq!(sidebar_ids(&s).len(), 1);
    assert!(s.thread(&ThreadId::new("r1")).is_none());
    assert!(s.project(&ProjectId::new("r")).is_none());
    assert_eq!(s.selected(), None);
}

#[test]
fn removing_a_thread_or_project_clears_selection_and_cascades() {
    let mut s = state();
    s.select(&ThreadId::new("a1"));
    s.apply(Update::ThreadRemoved(ThreadId::new("a1")));
    assert_eq!(s.selected(), None);
    assert!(s.thread(&ThreadId::new("a1")).is_none());
    s.apply(Update::ProjectRemoved(ProjectId::new("a")));
    assert!(s.thread(&ThreadId::new("a2")).is_none());
    assert!(s.project(&ProjectId::new("a")).is_none());
}

#[test]
fn a_loaded_transcript_replaces_the_old_one_and_resets_the_list() {
    let mut s = state();
    s.apply(Update::ItemUpserted {
        thread_id: ThreadId::new("a1"),
        item: assistant("old", "stale"),
    });
    let outcome = s.apply(Update::TranscriptLoaded {
        thread_id: ThreadId::new("a1"),
        items: vec![assistant("m1", "hi"), approval("ap", "req-1")],
    });
    assert_eq!(
        outcome.transcript_changes,
        vec![(ThreadId::new("a1"), TranscriptChange::Reset)]
    );
    let ids: Vec<_> = s
        .transcript(&ThreadId::new("a1"))
        .items()
        .iter()
        .map(|i| i.id.0.clone())
        .collect();
    assert_eq!(ids, ["m1", "ap"]);
    assert_eq!(
        s.thread_status(&ThreadId::new("a1")),
        Some(ThreadStatus::Waiting)
    );
}

#[test]
fn terminals_open_in_the_threads_worktree_else_the_project_root_and_only_locally() {
    let mut s = state();
    // a1 lives in the local environment's project `a`.
    assert_eq!(
        s.terminal_target(&ThreadId::new("a1")),
        TerminalTarget::Local {
            cwd: "/src/a".into()
        }
    );
    let mut with_worktree = thread("a1", "a", 1);
    with_worktree.worktree_path = Some("/wt/a1".into());
    s.apply(Update::ThreadUpserted(with_worktree));
    assert_eq!(
        s.terminal_target(&ThreadId::new("a1")),
        TerminalTarget::Local {
            cwd: "/wt/a1".into()
        }
    );
    // Remote environments need the terminal RPCs, which the client doesn't speak yet.
    assert_eq!(
        s.terminal_target(&ThreadId::new("r1")),
        TerminalTarget::Unsupported
    );
    assert_eq!(
        s.terminal_target(&ThreadId::new("nope")),
        TerminalTarget::Unsupported
    );
}

fn server_catalog() -> Catalog {
    Catalog::from_wire(&[serde_json::json!({
        "instanceId": "claudeAgent", "driver": "claudeAgent", "displayName": "Claude",
        "enabled": true, "installed": true, "status": "ready",
        "models": [
            {"slug": "claude-opus-5-5", "name": "Opus 5.5", "isCustom": false, "isDefault": true,
             "capabilities": {"optionDescriptors": [
                {"id": "effort", "label": "Effort", "type": "select",
                 "options": [{"id": "low", "label": "Low"}, {"id": "high", "label": "High", "isDefault": true}]}]}},
            {"slug": "claude-haiku-5-5", "name": "Haiku 5.5", "isCustom": false, "capabilities": null}
        ]
    })])
}

#[test]
fn the_composer_offers_the_selected_threads_environment_catalog() {
    let mut s = state();
    s.select(&ThreadId::new("a1"));
    // No catalog reported yet: the built-in list.
    assert_eq!(s.composer_catalog().picker(None).len(), 3);
    s.apply(Update::ProvidersUpdated {
        environment_id: EnvironmentId::new("local"),
        catalog: server_catalog(),
    });
    let groups = s.composer_catalog().picker(None);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].label, "Claude");
    // A thread in another environment still sees its own (fallback) list.
    s.select(&ThreadId::new("r1"));
    assert_eq!(s.composer_catalog().picker(None).len(), 3);
}

#[test]
fn picking_a_server_model_and_option_applies_to_the_next_send() {
    let mut s = state();
    s.apply(Update::ProvidersUpdated {
        environment_id: EnvironmentId::new("local"),
        catalog: server_catalog(),
    });
    s.select(&ThreadId::new("a1"));
    s.select_composer_model("claudeAgent", "claude-opus-5-5");
    s.set_composer_option("effort", OptionValue::Choice("low".into()));
    s.set_draft("go");
    let Some(Command::SendMessage { model, .. }) = s.submit_composer(t(9)) else {
        panic!("expected a send");
    };
    assert_eq!(model.instance_id, "claudeAgent");
    assert_eq!(model.model, "claude-opus-5-5");
    assert_eq!(
        model.options,
        vec![("effort".to_owned(), OptionValue::Choice("low".into()))]
    );
}

#[test]
fn a_new_thread_starts_with_the_projects_last_pick_then_the_default_model() {
    let mut s = state();
    s.apply(Update::ProvidersUpdated {
        environment_id: EnvironmentId::new("local"),
        catalog: server_catalog(),
    });
    s.select(&ThreadId::new("a1"));
    s.select_composer_model("claudeAgent", "claude-haiku-5-5");

    // Project `a` remembers the pick; project `b` has none, so the default applies.
    s.set_default_model(Some(ModelSelection::new(ProviderKind::Codex, "gpt-5.5")));
    let Some(Command::CreateThread { model, .. }) = s.new_thread_in(&ProjectId::new("a"), t(10))
    else {
        panic!("expected create");
    };
    assert_eq!(model.model, "claude-haiku-5-5");
    let Some(Command::CreateThread { model, .. }) = s.new_thread_in(&ProjectId::new("b"), t(11))
    else {
        panic!("expected create");
    };
    assert_eq!(model.model, "gpt-5.5");

    // Without either, the thread inherits the selected thread's choice (previous behaviour).
    let mut s = state();
    s.select(&ThreadId::new("a1"));
    let Some(Command::CreateThread { model, .. }) = s.new_thread_in(&ProjectId::new("b"), t(12))
    else {
        panic!("expected create");
    };
    assert_eq!(model.model, "gpt-5.5-codex");
}

fn question_item(id: &str, request: &str) -> TranscriptItem {
    use super::question::{Question, QuestionOption};
    let option = |label: &str| QuestionOption {
        label: label.into(),
        description: String::new(),
        value: None,
    };
    let question = |id: &str, required: Option<bool>| Question {
        id: id.into(),
        header: id.to_uppercase(),
        question: format!("{id}?"),
        options: vec![option("yes"), option("no")],
        multi_select: false,
        allow_custom_answer: None,
        initial_answer: None,
        required,
    };
    item(
        id,
        ItemKind::Question {
            request_id: RequestId::new(request),
            questions: vec![question("a", None), question("b", Some(false))],
            state: QuestionState::Pending,
            answers: Vec::new(),
        },
    )
}

#[test]
fn a_pending_question_makes_the_thread_waiting_until_answered_then_sends_the_answers() {
    let mut s = state();
    s.select(&ThreadId::new("a1"));
    s.apply(Update::TranscriptLoaded {
        thread_id: ThreadId::new("a1"),
        items: vec![question_item("q", "req")],
    });
    let req = RequestId::new("req");
    assert_eq!(
        s.thread_status(&ThreadId::new("a1")),
        Some(ThreadStatus::Waiting)
    );
    assert!(s.pending_question().is_some());
    assert!(
        s.pending_approval().is_none(),
        "a question is not an approval"
    );

    // Required question `a` blocks the submit; optional `b` doesn't.
    assert!(!s.question_ready(&req));
    assert_eq!(s.submit_question(&req), None);
    s.toggle_question_option(&req, "a", "no");
    assert!(s.question_ready(&req));

    let Some(Command::RespondToQuestion {
        thread_id, answers, ..
    }) = s.submit_question(&req)
    else {
        panic!("expected answers");
    };
    assert_eq!(thread_id, ThreadId::new("a1"));
    assert_eq!(
        answers,
        vec![("a".to_owned(), question::Answer::Single("no".into()))]
    );
    // Optimistically resolved: no longer waiting, summary kept in the transcript.
    assert_eq!(
        s.thread_status(&ThreadId::new("a1")),
        Some(ThreadStatus::Idle)
    );
    let ItemKind::Question { state, answers, .. } =
        &s.transcript(&ThreadId::new("a1")).items()[0].kind
    else {
        panic!()
    };
    assert_eq!(*state, QuestionState::Answered);
    assert_eq!(answers, &vec![("A".to_owned(), "no".to_owned())]);
}

#[test]
fn dismissing_a_question_resolves_it_without_answers() {
    let mut s = state();
    s.select(&ThreadId::new("a1"));
    s.apply(Update::TranscriptLoaded {
        thread_id: ThreadId::new("a1"),
        items: vec![question_item("q", "req")],
    });
    let req = RequestId::new("req");
    assert!(matches!(
        s.dismiss_question(&req),
        Some(Command::DismissQuestion { .. })
    ));
    assert!(s.pending_question().is_none());
    assert_eq!(s.dismiss_question(&req), None, "only once");
}

fn plain_shortcut(key: &str) -> String {
    format!("Mod+{key}")
}

#[test]
fn the_palette_lists_actions_then_threads_newest_first_then_projects() {
    let mut s = state();
    let items = s.palette_items(&plain_shortcut);
    let titles: Vec<_> = items.iter().map(|i| i.title.as_str()).collect();
    // No thread selected: no terminal/diff/archive actions.
    assert_eq!(
        &titles[..5],
        [
            "New thread",
            "Add environment…",
            "Show archived threads",
            "Switch theme",
            "Open settings"
        ]
    );
    // Threads newest first: a2 (5) > b1 (3) > r1 (2) > a1 (1).
    let threads: Vec<_> = items
        .iter()
        .filter(|i| i.group == palette::PaletteGroup::Thread)
        .map(|i| i.title.as_str())
        .collect();
    assert_eq!(threads, ["a2", "b1", "r1", "a1"]);
    let a2 = items.iter().find(|i| i.title == "a2").unwrap();
    assert_eq!(a2.subtitle, "a · local");
    assert_eq!(
        items.last().unwrap().target,
        palette::PaletteTarget::NewThreadIn(ProjectId::new("r"))
    );

    s.select(&ThreadId::new("a1"));
    let titles: Vec<_> = s
        .palette_items(&plain_shortcut)
        .into_iter()
        .map(|i| i.title)
        .collect();
    assert!(titles.contains(&"Toggle terminal".to_owned()));
    assert!(titles.contains(&"Toggle diff panel".to_owned()));
    assert!(titles.contains(&"Archive thread: a1".to_owned()));
}

#[test]
fn archived_threads_sort_last_in_the_palette_and_say_so() {
    let mut s = state();
    let mut archived = thread("b1", "b", 4);
    archived.archived = true;
    s.apply(Update::ThreadUpserted(archived));
    let items = s.palette_items(&plain_shortcut);
    let threads: Vec<_> = items
        .iter()
        .filter(|i| i.group == palette::PaletteGroup::Thread)
        .collect();
    assert_eq!(threads.last().unwrap().title, "b1");
    assert_eq!(threads.last().unwrap().subtitle, "Archived · b · local");
}

#[test]
fn archiving_the_selected_thread_selects_a_neighbour_and_sends_the_command() {
    let mut s = state();
    // Sidebar order (local first): a2, a1, b1, then remote r1.
    s.select(&ThreadId::new("a2"));
    assert_eq!(
        s.archive_thread(&ThreadId::new("a2")),
        Some(Command::ArchiveThread {
            thread_id: ThreadId::new("a2")
        })
    );
    assert!(s.thread(&ThreadId::new("a2")).unwrap().archived);
    assert_eq!(s.selected(), Some(&ThreadId::new("a1")));
    assert_eq!(
        s.archive_thread(&ThreadId::new("a2")),
        None,
        "already archived"
    );
    assert_eq!(s.archive_thread(&ThreadId::new("nope")), None);

    // The last thread falls back to the previous one.
    s.select(&ThreadId::new("r1"));
    s.archive_thread(&ThreadId::new("r1"));
    assert_eq!(s.selected(), Some(&ThreadId::new("b1")));
}

// ---- linked environments (Settings) ---------------------------------------------------

fn link(id: &str, label: &str, status: LinkStatus) -> LinkedEnvironment {
    LinkedEnvironment {
        environment_id: id.to_owned(),
        label: label.to_owned(),
        urls: vec![format!("http://{id}:3774")],
        access: LinkAccess::Auto,
        status,
        expires_at: None,
        last_error: None,
    }
}

#[test]
fn the_links_the_server_reports_are_listed_in_its_order_and_replaced_by_the_next_report() {
    let mut state = AppState::default();
    assert!(state.linked_environments().is_empty());
    state.apply(Update::LinksLoaded(vec![
        link("env-b", "Yoga", LinkStatus::Reachable),
        link("env-c", "Box", LinkStatus::Expired),
    ]));
    let labels: Vec<_> = state
        .linked_environments()
        .iter()
        .map(|l| (l.label.as_str(), l.status))
        .collect();
    assert_eq!(
        labels,
        [
            ("Yoga", LinkStatus::Reachable),
            ("Box", LinkStatus::Expired)
        ]
    );
    state.apply(Update::LinksLoaded(vec![link(
        "env-c",
        "Box",
        LinkStatus::Reachable,
    )]));
    assert_eq!(state.linked_environments().len(), 1);
}

#[test]
fn linking_needs_something_typed_and_a_code_only_when_the_target_is_a_bare_host() {
    let state = AppState::default();
    assert_eq!(state.link_environment("  ", "abc", LinkAccess::Auto), None);
    assert_eq!(
        state.link_environment(
            " http://100.64.0.5:3774/pair#token=ABCD ",
            "",
            LinkAccess::ReadOnly
        ),
        Some(Command::LinkEnvironment {
            target: "http://100.64.0.5:3774/pair#token=ABCD".into(),
            code: None,
            access: LinkAccess::ReadOnly,
        })
    );
    assert_eq!(
        state.link_environment("100.64.0.5:3774", " ABCD-EFGH ", LinkAccess::default()),
        Some(Command::LinkEnvironment {
            target: "100.64.0.5:3774".into(),
            code: Some("ABCD-EFGH".into()),
            access: LinkAccess::ApprovalRequired,
        })
    );
}

#[test]
fn unlinking_removes_the_row_at_once_and_asks_the_server_to_end_it() {
    let mut state = AppState::default();
    state.apply(Update::LinksLoaded(vec![
        link("env-b", "Yoga", LinkStatus::Reachable),
        link("env-c", "Box", LinkStatus::Reachable),
    ]));
    let command = state.unlink_environment("env-b");
    assert_eq!(
        command,
        Command::UnlinkEnvironment {
            linked_environment_id: "env-b".into()
        }
    );
    let left: Vec<_> = state
        .linked_environments()
        .iter()
        .map(|l| l.environment_id.as_str())
        .collect();
    assert_eq!(left, ["env-c"]);
}

#[test]
fn the_outcome_of_linking_reaches_the_view() {
    let mut state = AppState::default();
    let ok = state.apply(Update::LinkEnvironmentFinished { error: None });
    assert_eq!(ok.link_environment, Some(Ok(())));
    let failed = state.apply(Update::LinkEnvironmentFinished {
        error: Some("the code was refused".into()),
    });
    assert_eq!(
        failed.link_environment,
        Some(Err("the code was refused".into()))
    );
}
