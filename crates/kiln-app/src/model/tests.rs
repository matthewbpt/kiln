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
        scratch_root: None,
        pull_request_watch: false,
        telegram: false,
        terminal_threads: None,
        scheduled_tasks: Default::default(),
    }
}

fn project(id: &str, env: &str) -> Project {
    Project {
        id: ProjectId::new(id),
        environment_id: EnvironmentId::new(env),
        name: id.to_string(),
        workspace_root: format!("/src/{id}"),
        archived: false,
        repository_key: None,
        repository_name: None,
        repository_at_root: false,
        default_workspace: None,
        pinned: false,
        settings: Default::default(),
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
        // The sidebar orders by when a thread last came back, which for these is `updated`.
        created_at: t(updated),
        updated_at: t(updated),
        branch: None,
        worktree_path: None,
        model: ModelSelection::new(ProviderKind::Codex, "gpt-5.5-codex"),
        runtime_mode: RuntimeMode::FullAccess,
        archived: false,
        activity: ThreadActivity::default(),
        pull_requests: Default::default(),
        issues: Default::default(),
        lineage: Default::default(),
    }
}

fn item(id: &str, kind: ItemKind) -> TranscriptItem {
    TranscriptItem {
        turn: Default::default(),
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
            app_name: None,
            options: Vec::new(),
            state: ApprovalState::Pending,
            unanswerable: None,
            by_subagent: false,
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

/// The ids of the threads in the merged list, newest first.
fn list_ids(s: &AppState) -> Vec<String> {
    s.sidebar_list()
        .groups
        .iter()
        .flat_map(|g| g.rows.iter().map(|r| r.thread.id.0.clone()))
        .collect()
}

fn ids(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

// ---- sidebar ordering ------------------------------------------------------

#[test]
fn the_merged_list_spans_environments_newest_first() {
    let s = state();
    assert_eq!(list_ids(&s), ids(&["a2", "b1", "r1", "a1"]));
}

#[test]
fn thread_update_reorders_and_archived_threads_hide_until_toggled() {
    let mut s = state();
    s.apply(Update::ThreadUpserted(thread("a1", "a", 9)));
    let mut archived = thread("a2", "a", 5);
    archived.archived = true;
    s.apply(Update::ThreadUpserted(archived));

    assert_eq!(list_ids(&s), ids(&["a1", "b1", "r1"]));
    assert_eq!(s.sidebar_list().archived_hidden, 1);

    s.toggle_show_archived();
    assert_eq!(list_ids(&s), ids(&["a1", "a2", "b1", "r1"]));
}

#[test]
fn collapsed_machine_hides_its_threads_from_list_and_navigation() {
    let mut s = state();
    s.set_list_mode(SidebarListMode::ByMachine);
    s.toggle_group_collapsed(&GroupKey::Machine(EnvironmentId::new("local")));
    let list = s.sidebar_list();
    assert!(list.groups[0].collapsed);
    assert!(list.groups[0].rows.is_empty());
    assert_eq!(s.navigation_order(), vec![ThreadId::new("r1")]);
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
    assert_eq!(s.selected(), Some(&ThreadId::new("a1")));
    s.select_next();
    assert_eq!(s.selected(), Some(&ThreadId::new("a1")));
    s.select_previous();
    assert_eq!(s.selected(), Some(&ThreadId::new("r1")));

    let mut s = state();
    s.select_previous();
    assert_eq!(s.selected(), Some(&ThreadId::new("a1")));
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

/// The full matrix `thread_status` resolves: the pending approval comes from the loaded
/// transcript when there is one (the shell's flag is then ignored) and from the shell otherwise;
/// an in-flight send reads as running; then the session and the last error decide.
#[test]
fn thread_status_matrix() {
    let a1 = ThreadId::new("a1");
    let shell = |session: Option<SessionStatus>, pending: bool, error: Option<&str>| {
        let mut th = thread("a1", "a", 1);
        th.session = session;
        th.has_pending_approval = pending;
        th.last_error = error.map(str::to_owned);
        th
    };
    let status_of = |th: ThreadShell, transcript: Option<Vec<TranscriptItem>>, sending: bool| {
        let mut s = state();
        s.apply(Update::ThreadUpserted(th));
        if let Some(items) = transcript {
            s.apply(Update::TranscriptLoaded {
                thread_id: a1.clone(),
                items: items.into_iter().map(Arc::new).collect(),
            });
        }
        if sending {
            s.select(&a1);
            s.set_draft("hi");
            s.submit_composer(t(10)).unwrap();
        }
        s.thread_status(&a1)
    };
    use SessionStatus as S;
    use ThreadStatus as T;
    let cases: Vec<(ThreadShell, Option<Vec<TranscriptItem>>, bool, T)> = vec![
        // No transcript: the shell's own flag counts.
        (shell(None, false, None), None, false, T::Idle),
        (shell(Some(S::Ready), false, None), None, false, T::Idle),
        (
            shell(Some(S::Starting), false, None),
            None,
            false,
            T::Running,
        ),
        (
            shell(Some(S::Running), false, None),
            None,
            false,
            T::Running,
        ),
        (shell(Some(S::Error), false, None), None, false, T::Error),
        (
            shell(Some(S::Stopped), false, Some("boom")),
            None,
            false,
            T::Error,
        ),
        (
            shell(Some(S::Interrupted), false, None),
            None,
            false,
            T::Idle,
        ),
        (shell(Some(S::Running), true, None), None, false, T::Waiting),
        (
            shell(Some(S::Error), true, Some("boom")),
            None,
            false,
            T::Waiting,
        ),
        // A loaded transcript overrides the shell's flag, both ways.
        (
            shell(Some(S::Running), true, None),
            Some(vec![]),
            false,
            T::Running,
        ),
        (
            shell(Some(S::Error), true, None),
            Some(vec![]),
            false,
            T::Error,
        ),
        (
            shell(None, true, Some("boom")),
            Some(vec![]),
            false,
            T::Error,
        ),
        (shell(None, true, None), Some(vec![]), false, T::Idle),
        (
            shell(Some(S::Ready), false, None),
            Some(vec![approval("ap", "r")]),
            false,
            T::Waiting,
        ),
        // An in-flight send is running, unless the user is needed.
        (
            shell(Some(S::Error), false, Some("boom")),
            None,
            true,
            T::Running,
        ),
        (
            shell(None, false, None),
            Some(vec![approval("ap", "r")]),
            true,
            T::Waiting,
        ),
        (
            shell(Some(S::Error), true, None),
            Some(vec![]),
            true,
            T::Running,
        ),
    ];
    for (i, (th, transcript, sending, want)) in cases.into_iter().enumerate() {
        assert_eq!(status_of(th, transcript, sending), Some(want), "case {i}");
    }
    assert_eq!(state().thread_status(&ThreadId::new("nope")), None);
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
        item: Arc::new(assistant("m1", "Hel")),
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
        item: Arc::new(item(
            "tool",
            ItemKind::ToolCall {
                call: Default::default(),
                name: "bash".into(),
                summary: "ls".into(),
                status: ToolStatus::Running,
                detail: String::new(),
            },
        )),
    });
    let out = s.apply(Update::ItemUpserted {
        thread_id: a1.clone(),
        item: Arc::new(item(
            "tool",
            ItemKind::ToolCall {
                call: Default::default(),
                name: "bash".into(),
                summary: "ls".into(),
                status: ToolStatus::Completed,
                detail: "Cargo.toml".into(),
            },
        )),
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
        item: Arc::new(approval("ap", "req-1")),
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
        item: Arc::new(approval("ap", "req-1")),
    });
    let mut resolved = approval("ap", "req-1");
    if let ItemKind::Approval { state, .. } = &mut resolved.kind {
        *state = ApprovalState::Resolved(ApprovalDecision::Deny);
    }
    s.apply(Update::ItemUpserted {
        thread_id: a1.clone(),
        item: Arc::new(resolved),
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
        item: Arc::new(approval("ap", "req-1")),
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
        ..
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
    assert!(matches!(&items[0].kind, ItemKind::UserMessage { text, .. } if text == "fix the bug"));
    // Sending starts a run, so the thread moves to the Working shelf.
    assert_eq!(s.sidebar_list().working.count, 1);
    assert_eq!(list_ids(&s), ids(&["a2", "b1", "r1"]));

    // Running → the button is Stop until there is something to say; then Enter steers (see
    // the queue tests for what a follow-up does).
    assert_eq!(s.composer_action(), ComposerAction::Stop);
    s.set_draft("more");
    assert_eq!(s.composer_action(), ComposerAction::Send { enabled: true });
    s.set_draft("");

    // Backend echo of the optimistic message is deduplicated by id.
    let out = s.apply(Update::ItemUpserted {
        thread_id: a1.clone(),
        item: Arc::new(TranscriptItem {
            turn: Default::default(),
            id: message_id,
            created_at: t(10),
            kind: ItemKind::UserMessage {
                text: "fix the bug".into(),
                attachments: Vec::new(),
                context: Vec::new(),
            },
        }),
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
fn a_new_thread_opens_a_draft_in_the_selected_threads_project_and_creates_nothing_yet() {
    let mut s = state();
    s.select(&ThreadId::new("b1"));
    let target = s.current_target().expect("a thread is open");
    assert_eq!(target, DraftTarget::Project(ProjectId::new("b")));
    s.start_draft(target);
    let draft = s.new_thread_draft().expect("the draft is up");
    assert_eq!(draft.project_id, Some(ProjectId::new("b")));
    assert_eq!(draft.environment_id, EnvironmentId::new("local"));
    assert_eq!(s.selected(), None, "no thread is open on the draft page");
    assert_eq!(
        list_ids(&s),
        ids(&["a2", "b1", "r1", "a1"]),
        "no thread exists until the first send"
    );
}

#[test]
fn starting_a_draft_expands_a_collapsed_group_and_ignores_unknown_projects() {
    let mut s = state();
    s.set_list_mode(SidebarListMode::ByMachine);
    s.toggle_group_collapsed(&GroupKey::Machine(EnvironmentId::new("local")));
    s.start_draft(DraftTarget::Project(ProjectId::new("a")));
    assert!(!s.sidebar_list().groups[0].collapsed);

    let mut s = state();
    s.select(&ThreadId::new("a1"));
    assert_eq!(
        s.start_draft(DraftTarget::Project(ProjectId::new("nope"))),
        None
    );
    assert!(!s.is_drafting());
    assert_eq!(
        s.selected(),
        Some(&ThreadId::new("a1")),
        "the open thread stays"
    );
}

#[test]
fn opening_a_thread_closes_the_draft() {
    let mut s = state();
    s.start_draft(DraftTarget::Project(ProjectId::new("a")));
    s.select(&ThreadId::new("a1"));
    assert!(!s.is_drafting());
    s.start_draft(DraftTarget::Project(ProjectId::new("a")));
    s.select_next();
    assert!(!s.is_drafting());
}

// ---- backend-driven removals and transcript loads ---------------------------

#[test]
fn removing_an_environment_drops_its_projects_threads_and_selection() {
    let mut s = state();
    s.select(&ThreadId::new("r1"));
    s.apply(Update::EnvironmentRemoved(EnvironmentId::new("remote")));
    assert_eq!(s.environments().len(), 1);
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
        item: Arc::new(assistant("old", "stale")),
    });
    let outcome = s.apply(Update::TranscriptLoaded {
        thread_id: ThreadId::new("a1"),
        items: [assistant("m1", "hi"), approval("ap", "req-1")]
            .into_iter()
            .map(Arc::new)
            .collect(),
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
    // Remote environments run their terminals on their own server.
    assert!(matches!(
        s.terminal_target(&ThreadId::new("r1")),
        TerminalTarget::Remote { .. }
    ));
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
    assert_eq!(s.composer_catalog().picker(None).len(), 4);
    s.apply(Update::ProvidersUpdated {
        environment_id: EnvironmentId::new("local"),
        catalog: server_catalog(),
    });
    let groups = s.composer_catalog().picker(None);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].label, "Claude");
    // A thread in another environment still sees its own (fallback) list.
    s.select(&ThreadId::new("r1"));
    assert_eq!(s.composer_catalog().picker(None).len(), 4);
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
    s.start_draft(DraftTarget::Project(ProjectId::new("a")));
    assert_eq!(s.composer_model().unwrap().model, "claude-haiku-5-5");
    s.start_draft(DraftTarget::Project(ProjectId::new("b")));
    assert_eq!(s.composer_model().unwrap().model, "gpt-5.5");

    // Without either, the thread inherits the selected thread's choice (previous behaviour).
    let mut s = state();
    s.select(&ThreadId::new("a1"));
    s.start_draft(DraftTarget::Project(ProjectId::new("b")));
    assert_eq!(s.composer_model().unwrap().model, "gpt-5.5-codex");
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
            by_message: false,
            unanswerable: None,
            by_subagent: false,
        },
    )
}

/// A question Codex asked without waiting: one question, or `count` of them.
fn message_question(count: usize) -> Arc<TranscriptItem> {
    let mut item = question_item("q", "req");
    if let ItemKind::Question {
        questions,
        by_message,
        ..
    } = &mut item.kind
    {
        questions.truncate(count);
        *by_message = true;
    }
    Arc::new(item)
}

fn with_message_question(count: usize) -> AppState {
    let mut s = state();
    s.select(&ThreadId::new("a1"));
    s.apply(Update::TranscriptLoaded {
        thread_id: ThreadId::new("a1"),
        items: vec![message_question(count)],
    });
    s
}

#[test]
fn a_question_asked_by_message_leaves_the_composer_to_the_user() {
    let s = with_message_question(1);
    assert!(s.pending_question().is_none());
    assert_eq!(
        s.thread_status(&ThreadId::new("a1")),
        Some(ThreadStatus::Waiting)
    );
}

#[test]
fn picking_an_option_of_a_lone_question_asked_by_message_sends_it() {
    let mut s = with_message_question(1);
    let Some(Command::RespondToQuestion { answers, .. }) =
        s.pick_question_option(&RequestId::new("req"), "a", "no")
    else {
        panic!("expected an answer");
    };
    assert_eq!(
        answers,
        vec![("a".to_owned(), question::Answer::Single("no".into()))]
    );
}

#[test]
fn picking_one_of_several_questions_waits_for_submit() {
    let mut s = with_message_question(2);
    let req = RequestId::new("req");
    assert_eq!(s.pick_question_option(&req, "a", "no"), None);
    assert!(s.question_ready(&req));
    assert!(s.submit_question(&req).is_some());
}

#[test]
fn a_pending_question_makes_the_thread_waiting_until_answered_then_sends_the_answers() {
    let mut s = state();
    s.select(&ThreadId::new("a1"));
    s.apply(Update::TranscriptLoaded {
        thread_id: ThreadId::new("a1"),
        items: [question_item("q", "req")]
            .into_iter()
            .map(Arc::new)
            .collect(),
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
        items: [question_item("q", "req")]
            .into_iter()
            .map(Arc::new)
            .collect(),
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
        &titles[..8],
        [
            "New thread",
            // Two machines are connected: one entry for each, this computer first.
            "Add project on local…",
            "Add project on remote…",
            "Add environment…",
            "Import…",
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

/// The palette settles the open thread, or brings a settled one back, with ⌘⇧S as its hint.
#[test]
fn the_palette_settles_and_unsettles_the_open_thread() {
    let mut s = state();
    s.select(&ThreadId::new("a1"));
    let settle = s
        .palette_items(&plain_shortcut)
        .into_iter()
        .find(|i| i.title == "Settle thread: a1")
        .expect("offered");
    assert_eq!(
        settle.target,
        palette::PaletteTarget::Action(palette::PaletteAction::ToggleSettled)
    );
    assert_eq!(settle.subtitle, plain_shortcut("⇧S"));

    let mut gone = thread("a1", "a", 1);
    gone.activity.settled = true;
    s.apply(Update::ThreadUpserted(gone));
    let titles: Vec<_> = s
        .palette_items(&plain_shortcut)
        .into_iter()
        .map(|i| i.title)
        .collect();
    assert!(
        titles.contains(&"Un-settle thread: a1".to_owned()),
        "{titles:?}"
    );
    assert!(!titles.contains(&"Settle thread: a1".to_owned()));

    let mut running = thread("a1", "a", 1);
    running.session = Some(SessionStatus::Running);
    s.apply(Update::ThreadUpserted(running));
    assert!(
        !s.palette_items(&plain_shortcut)
            .iter()
            .any(|i| i.title.contains("ettle thread")),
        "not while it runs"
    );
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
    // List order (newest first, every machine): a2, b1, r1, a1.
    s.select(&ThreadId::new("a2"));
    assert_eq!(
        s.archive_thread(&ThreadId::new("a2")),
        Some(Command::ArchiveThread {
            thread_id: ThreadId::new("a2")
        })
    );
    assert!(s.thread(&ThreadId::new("a2")).unwrap().archived);
    assert_eq!(s.selected(), Some(&ThreadId::new("b1")));
    assert_eq!(
        s.archive_thread(&ThreadId::new("a2")),
        None,
        "already archived"
    );
    assert_eq!(s.archive_thread(&ThreadId::new("nope")), None);

    // The last thread falls back to the previous one.
    s.select(&ThreadId::new("a1"));
    s.archive_thread(&ThreadId::new("a1"));
    assert_eq!(s.selected(), Some(&ThreadId::new("r1")));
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
    assert_eq!(
        state.link_environment("  ", "abc", LinkAccess::Auto, None),
        None
    );
    assert_eq!(
        state.link_environment(
            " http://100.64.0.5:3774/pair#token=ABCD ",
            "",
            LinkAccess::ReadOnly,
            None
        ),
        Some(Command::LinkEnvironment {
            target: "http://100.64.0.5:3774/pair#token=ABCD".into(),
            code: None,
            access: LinkAccess::ReadOnly,
            link_back: None,
        })
    );
    assert_eq!(
        state.link_environment(
            "100.64.0.5:3774",
            " ABCD-EFGH ",
            LinkAccess::FullAccess,
            Some(LinkAccess::Auto)
        ),
        Some(Command::LinkEnvironment {
            target: "100.64.0.5:3774".into(),
            code: Some("ABCD-EFGH".into()),
            access: LinkAccess::FullAccess,
            link_back: Some(LinkAccess::Auto),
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
    let ok = state.apply(Update::LinkEnvironmentFinished {
        error: None,
        notice: None,
    });
    assert_eq!(ok.link_environment, Some(Ok(None)));
    let one_way = state.apply(Update::LinkEnvironmentFinished {
        error: None,
        notice: Some("The other machine doesn't support linking back; link it from there.".into()),
    });
    assert_eq!(
        one_way.link_environment,
        Some(Ok(Some(
            "The other machine doesn't support linking back; link it from there.".into()
        )))
    );
    let failed = state.apply(Update::LinkEnvironmentFinished {
        error: Some("the code was refused".into()),
        notice: None,
    });
    assert_eq!(
        failed.link_environment,
        Some(Err("the code was refused".into()))
    );
}

#[test]
fn the_linked_environments_switch_shows_the_local_servers_setting_and_changes_it() {
    let mut state = AppState::default();
    assert_eq!(
        state.linked_environments_enabled(),
        None,
        "unknown until the server reports"
    );
    state.apply(Update::LinkedEnvironmentsSetting(false));
    assert_eq!(state.linked_environments_enabled(), Some(false));
    // The switch shows the change at once; the server's `settingsUpdated` confirms it.
    let command = state.set_linked_environments(true);
    assert_eq!(command, Command::SetLinkedEnvironments { enabled: true });
    assert_eq!(state.linked_environments_enabled(), Some(true));
    // A refusal sends back what the server holds.
    state.apply(Update::LinkedEnvironmentsSetting(false));
    assert_eq!(state.linked_environments_enabled(), Some(false));
}

#[test]
fn workspace_edits_are_ordered_and_deleting_one_unassigns_its_projects() {
    let mut s = state();
    assert_eq!(s.active_workspace(), None);
    assert!(s.create_workspace("  ").is_err());
    let work = s.create_workspace(" Work ").unwrap();
    let personal = s.create_workspace("Personal").unwrap();
    assert!(s.rename_workspace(&work, "Office").unwrap());
    assert!(s.reorder_workspace(&personal, 0));
    assert_eq!(
        s.workspaces()
            .iter()
            .map(|w| w.name.as_str())
            .collect::<Vec<_>>(),
        ["Personal", "Office"]
    );

    assert!(s.assign_project_workspace("title:a", Some(&personal)));
    assert!(s.assign_project_workspace("title:a", Some(&work)));
    assert!(s.assign_project_workspace("title:b", Some(&work)));
    assert!(s.assign_project_workspace("title:b", None));
    assert!(!s.assign_project_workspace("title:a", Some("missing")));
    assert_eq!(s.project_workspace("title:a"), Some(work.as_str()));
    assert_eq!(s.workspace_project_count(&work), 1);
    assert_eq!(s.workspace_project_count(&personal), 0);
    assert!(s.set_active_workspace(Some(&work)));

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ui-preferences.json");
    Preferences {
        workspaces: s.workspace_preferences().clone(),
        ..Default::default()
    }
    .save(&path)
    .unwrap();
    let mut reopened = state();
    reopened.restore_workspace_preferences(Preferences::load(&path).workspaces);
    assert_eq!(reopened.workspaces(), s.workspaces());
    assert_eq!(reopened.active_workspace(), Some(work.as_str()));
    assert_eq!(reopened.project_workspace("title:a"), Some(work.as_str()));

    assert!(reopened.delete_workspace(&work));
    assert_eq!(reopened.active_workspace(), None);
    assert_eq!(reopened.project_workspace("title:a"), None);
    assert!(reopened.project(&ProjectId::new("a")).is_some());

    assert!(s.set_active_workspace(Some("missing")));
    assert_eq!(s.active_workspace(), None);
}

// ---- add project ---------------------------------------------------------------------------

/// A connected local environment with nothing in it: a fresh install.
fn fresh() -> AppState {
    let mut s = AppState::default();
    s.apply(Update::Snapshot(Snapshot {
        environments: vec![env("local", EnvironmentKind::Local)],
        ..Default::default()
    }));
    s
}

fn local() -> EnvironmentId {
    EnvironmentId::new("local")
}

fn creating(result: Result<AddProject, String>) -> (ProjectId, String, String) {
    match result.unwrap() {
        AddProject::Creating(Command::CreateProject {
            project_id,
            title,
            workspace_root,
            ..
        }) => (project_id, title, workspace_root),
        other => panic!("expected a create command, got {other:?}"),
    }
}

#[test]
fn a_fresh_install_has_no_projects_so_a_new_thread_has_nowhere_to_go() {
    let s = fresh();
    assert!(!s.has_projects());
    assert_eq!(s.new_thread_choices(), vec![]);
    assert_eq!(s.add_project_target(), Some(local()));
}

#[test]
fn local_creates_keep_their_workspace_while_external_creates_use_the_active_one() {
    let mut s = fresh();
    let work = s.create_workspace("Work").unwrap();
    let personal = s.create_workspace("Personal").unwrap();
    s.set_active_workspace(Some(&work));
    let (project_id, ..) = creating(s.add_project(&local(), "~/projects/app"));
    s.forget_pending_project();

    s.set_active_workspace(Some(&personal));
    let (next_id, ..) = creating(s.add_project(&local(), "/src/notes"));
    let external = Project {
        workspace_root: "/home/me/projects/app".into(),
        ..project("external", "local")
    };
    let out = s.apply(Update::ProjectUpserted(external.clone()));
    assert!(out.workspace_membership_changed);
    assert_eq!(
        s.project_workspace("title:external"),
        Some(personal.as_str())
    );

    let created = Project {
        id: project_id,
        repository_key: Some("example.org/team/app".into()),
        ..external
    };
    let out = s.apply(Update::ProjectUpserted(created.clone()));
    assert!(out.workspace_membership_changed);
    assert_eq!(out.added_project, None);
    assert_eq!(
        s.project_workspace("repo:example.org/team/app"),
        Some(work.as_str())
    );
    assert!(
        !s.apply(Update::ProjectUpserted(created.clone()))
            .workspace_membership_changed
    );

    let out = s.apply(Update::Snapshot(Snapshot {
        environments: vec![env("local", EnvironmentKind::Local)],
        projects: vec![
            created,
            Project {
                id: next_id.clone(),
                ..project("notes", "local")
            },
        ],
        ..Default::default()
    }));
    assert!(out.workspace_membership_changed);
    assert_eq!(out.added_project, Some(next_id));
    assert_eq!(s.project_workspace("title:notes"), Some(personal.as_str()));
}

#[test]
fn workspace_membership_follows_repository_identity_reported_after_create() {
    let mut s = fresh();
    let work = s.create_workspace("Work").unwrap();
    let personal = s.create_workspace("Personal").unwrap();
    let repo = "repo:example.org/team/app";
    s.assign_project_workspace(repo, Some(&personal));
    s.set_active_workspace(Some(&work));
    let (project_id, ..) = creating(s.add_project(&local(), "/src/app"));
    let app = Project {
        id: project_id,
        ..project("app", "local")
    };
    s.apply(Update::ProjectUpserted(app.clone()));
    assert_eq!(s.project_workspace("title:app"), Some(work.as_str()));

    let out = s.apply(Update::ProjectUpserted(Project {
        repository_key: Some("example.org/team/app".into()),
        ..app
    }));
    assert!(out.workspace_membership_changed);
    assert_eq!(s.project_workspace(repo), Some(work.as_str()));
    assert_eq!(s.project_workspace("title:app"), None);
    assert_eq!(s.workspace_project_count(&work), 1);
}

#[test]
fn renaming_a_project_with_a_title_key_keeps_its_workspace() {
    let mut s = state();
    let work = s.create_workspace("Work").unwrap();
    s.assign_project_workspace("title:a", Some(&work));
    let out = s.apply(Update::ProjectUpserted(Project {
        name: "Renamed".into(),
        ..project("a", "local")
    }));
    assert!(out.workspace_membership_changed);
    assert_eq!(s.project_workspace("title:renamed"), Some(work.as_str()));
    assert_eq!(s.project_workspace("title:a"), None);
}

#[test]
fn adding_a_folder_names_the_project_after_it_and_opens_it_with_a_new_thread_once_it_arrives() {
    let mut s = fresh();
    let (project_id, title, root) = creating(s.add_project(&local(), "/Users/me/code/kiln/"));
    assert_eq!(
        (title.as_str(), root.as_str()),
        ("kiln", "/Users/me/code/kiln")
    );
    assert!(
        !s.has_projects(),
        "nothing is shown before the server says so"
    );

    // An unrelated project arriving does not open anything.
    let out = s.apply(Update::ProjectUpserted(project("other", "local")));
    assert_eq!(out.added_project, None);

    let out = s.apply(Update::ProjectUpserted(Project {
        id: project_id.clone(),
        environment_id: local(),
        name: "kiln".into(),
        workspace_root: root,
        archived: false,
        repository_key: None,
        repository_name: None,
        repository_at_root: false,
        default_workspace: None,
        pinned: false,
        settings: Default::default(),
    }));
    assert_eq!(out.added_project, Some(project_id.clone()));
    s.start_draft(DraftTarget::Project(project_id.clone()));
    assert_eq!(
        s.new_thread_draft().and_then(|d| d.project_id.clone()),
        Some(project_id.clone()),
        "the project opens with a new-thread draft"
    );

    // It is announced once: later edits to the project open nothing.
    let out = s.apply(Update::ProjectUpserted(project("other", "local")));
    assert_eq!(out.added_project, None);
}

#[test]
fn a_folder_that_already_is_a_project_opens_its_latest_thread_instead_of_adding_it_again() {
    let mut s = state();
    // `a` is /src/a, with threads a1 (older) and a2 (newer); a trailing slash is the same folder.
    let added = s.add_project(&local(), "/src/a/").unwrap();
    assert_eq!(
        added,
        AddProject::Existing {
            unarchive: None,
            command: None
        }
    );
    assert_eq!(s.selected(), Some(&ThreadId::new("a2")));

    // Archived threads do not count; with none left, a new thread starts.
    s.archive_thread(&ThreadId::new("a1"));
    s.archive_thread(&ThreadId::new("a2"));
    let added = s.add_project(&local(), "/src/a").unwrap();
    assert!(matches!(added, AddProject::Existing { .. }));
    assert_eq!(
        s.new_thread_draft().and_then(|d| d.project_id.clone()),
        Some(ProjectId::new("a")),
        "with no thread to open, the project gets a draft"
    );

    // The same folder on another machine is another project.
    let added = s
        .add_project(&EnvironmentId::new("remote"), "/src/a")
        .unwrap();
    assert!(matches!(added, AddProject::Creating(_)));
}

#[test]
fn adding_a_project_says_what_is_wrong_with_the_request() {
    let mut s = state();
    let error = |s: &mut AppState, env: &str, path: &str| {
        s.add_project(&EnvironmentId::new(env), path).unwrap_err()
    };
    assert_eq!(error(&mut s, "local", "   "), "Enter the path of a folder.");
    assert_eq!(
        error(&mut s, "local", "code/app"),
        "Enter an absolute path, or one starting with ~/."
    );
    assert_eq!(
        error(&mut s, "local", "./app"),
        "Relative paths require an active project."
    );
    assert_eq!(
        error(&mut s, "nowhere", "/x"),
        "The selected environment is not connected."
    );

    let mut offline = env("remote", EnvironmentKind::Remote);
    offline.connection = ConnectionState::Backoff;
    s.apply(Update::EnvironmentUpserted(offline));
    assert_eq!(error(&mut s, "remote", "/x"), "remote is not connected.");
}

#[test]
fn a_relative_path_resolves_against_the_selected_threads_project() {
    let mut s = state();
    s.select(&ThreadId::new("a1")); // project a: /src/a
    let (_, title, root) = creating(s.add_project(&local(), "../b2/./app"));
    assert_eq!((title.as_str(), root.as_str()), ("app", "/src/b2/app"));
    // The remote machine's project cannot anchor a path on this one.
    s.select(&ThreadId::new("r1"));
    assert!(s.add_project(&local(), "./x").is_err());
}

#[test]
fn a_home_relative_path_is_sent_as_typed_for_the_server_to_expand() {
    let mut s = fresh();
    let (_, title, root) = creating(s.add_project(&local(), " ~/code/app "));
    assert_eq!((title.as_str(), root.as_str()), ("app", "~/code/app"));
}

#[test]
fn a_refused_create_reports_the_error_and_stops_waiting_for_the_project() {
    let mut s = fresh();
    let (project_id, ..) = creating(s.add_project(&local(), "/nope"));
    let out = s.apply(Update::ProjectCreateFailed {
        project_id: project_id.clone(),
        message: "Workspace root /nope is not a directory.".into(),
    });
    assert_eq!(
        out.add_project_error.as_deref(),
        Some("Workspace root /nope is not a directory.")
    );
    // A project with that id turning up later is not opened.
    let out = s.apply(Update::ProjectUpserted(Project {
        id: project_id,
        environment_id: local(),
        name: "nope".into(),
        workspace_root: "/nope".into(),
        archived: false,
        repository_key: None,
        repository_name: None,
        repository_at_root: false,
        default_workspace: None,
        pinned: false,
        settings: Default::default(),
    }));
    assert_eq!(out.added_project, None);
}

#[test]
fn the_add_project_target_is_the_first_connected_environment_local_first() {
    let mut s = state();
    assert_eq!(s.add_project_target(), Some(local()));
    let mut offline = env("local", EnvironmentKind::Local);
    offline.connection = ConnectionState::Connecting;
    s.apply(Update::EnvironmentUpserted(offline));
    assert_eq!(s.add_project_target(), Some(EnvironmentId::new("remote")));
    s.apply(Update::EnvironmentRemoved(EnvironmentId::new("remote")));
    assert_eq!(s.add_project_target(), None);
}

#[test]
fn the_palette_offers_one_add_project_entry_per_machine_only_when_there_are_several() {
    let single = fresh().palette_items(&plain_shortcut);
    let titles: Vec<_> = single.iter().map(|i| i.title.as_str()).collect();
    assert!(titles.contains(&"Add project…"), "{titles:?}");
    assert!(
        !titles.contains(&"New thread"),
        "no project, so no new thread: {titles:?}"
    );

    let several = state().palette_items(&plain_shortcut);
    let add_project: Vec<_> = several
        .iter()
        .filter(|i| i.title.starts_with("Add project"))
        .map(|i| (i.title.as_str(), i.target.clone()))
        .collect();
    assert_eq!(
        add_project,
        [
            (
                "Add project on local…",
                palette::PaletteTarget::AddProjectIn(local())
            ),
            (
                "Add project on remote…",
                palette::PaletteTarget::AddProjectIn(EnvironmentId::new("remote"))
            ),
        ]
    );
}

#[test]
fn folder_listings_come_back_with_what_was_asked() {
    let mut s = fresh();
    let listing = DirectoryListing {
        parent_path: "/Users/me/".into(),
        entries: vec![DirectoryEntry {
            name: "code".into(),
            full_path: "/Users/me/code".into(),
        }],
    };
    let out = s.apply(Update::DirectoryBrowsed {
        environment_id: local(),
        partial_path: "/Users/me/c".into(),
        result: Ok(listing.clone()),
    });
    assert_eq!(
        out.directory_listing,
        Some((local(), "/Users/me/c".into(), Ok(listing)))
    );
}

#[test]
fn folder_names_and_paths_follow_t3s_rules() {
    use projects::{project_title, resolve_project_path};
    assert_eq!(project_title("/a/b/c"), "c");
    assert_eq!(project_title("/a/b/c///"), "c");
    assert_eq!(project_title("C:\\work\\app\\"), "app");
    assert_eq!(project_title("/"), "/");
    assert_eq!(resolve_project_path("/", None), Ok("/".into()));
    assert_eq!(
        resolve_project_path("C:\\work\\app\\", None),
        Ok("C:\\work\\app".into())
    );
    assert_eq!(
        resolve_project_path("../x", Some("/a/b")),
        Ok("/a/x".into())
    );
    assert_eq!(resolve_project_path("..", Some("/a")), Ok("/".into()));
}

#[test]
fn closing_the_dialog_stops_the_project_from_opening_itself_and_hides_its_stale_failure() {
    let mut s = fresh();
    let (cancelled, ..) = creating(s.add_project(&local(), "/a"));
    s.forget_pending_project();
    let out = s.apply(Update::ProjectCreateFailed {
        project_id: cancelled.clone(),
        message: "late".into(),
    });
    assert_eq!(out.add_project_error, None);
    let out = s.apply(Update::ProjectUpserted(Project {
        id: cancelled,
        environment_id: local(),
        name: "a".into(),
        workspace_root: "/a".into(),
        archived: false,
        repository_key: None,
        repository_name: None,
        repository_at_root: false,
        default_workspace: None,
        pinned: false,
        settings: Default::default(),
    }));
    assert_eq!(out.added_project, None, "it still joins the sidebar");
    assert!(s.has_projects());
}

// ---- manage projects and threads ------------------------------------------------------------

fn pid(id: &str) -> ProjectId {
    ProjectId::new(id)
}

fn tid(id: &str) -> ThreadId {
    ThreadId::new(id)
}

#[test]
fn renaming_a_project_trims_the_title_and_refuses_an_empty_one() {
    let s = state();
    assert_eq!(
        s.rename_project(&pid("a"), "  Shiny  "),
        Ok(Some(Command::RenameProject {
            project_id: pid("a"),
            title: "Shiny".into()
        }))
    );
    assert_eq!(s.rename_project(&pid("a"), "a"), Ok(None), "unchanged");
    assert_eq!(
        s.rename_project(&pid("a"), "   "),
        Err("Project title cannot be empty.".into())
    );
    assert!(s.rename_project(&pid("gone"), "x").is_err());
}

#[test]
fn renaming_a_thread_trims_the_title_and_refuses_an_empty_one() {
    let s = state();
    assert_eq!(
        s.rename_thread(&tid("a1"), " Plan "),
        Ok(Some(Command::RenameThread {
            thread_id: tid("a1"),
            title: "Plan".into()
        }))
    );
    assert_eq!(s.rename_thread(&tid("a1"), "a1"), Ok(None));
    assert_eq!(
        s.rename_thread(&tid("a1"), ""),
        Err("Thread title cannot be empty.".into())
    );
}

#[test]
fn an_archived_project_leaves_the_sidebar_until_archived_items_are_shown() {
    let mut s = state();
    // Selecting a thread of the project, then archiving it, moves the selection away.
    s.select(&tid("a2"));
    let command = s.set_project_archived(&pid("a"), true);
    assert_eq!(
        command,
        Some(Command::SetProjectArchived {
            project_id: pid("a"),
            archived: true
        })
    );
    assert!(
        s.selected()
            .is_some_and(|t| t != &tid("a1") && t != &tid("a2")),
        "{:?}",
        s.selected()
    );

    // The server's answer is what removes it from the list.
    let mut shell = project("a", "local");
    shell.archived = true;
    s.apply(Update::ProjectUpserted(shell));
    s.set_list_mode(SidebarListMode::ByMachine);
    let local_group = |s: &AppState| {
        let list = s.sidebar_list();
        let group = list
            .groups
            .iter()
            .find(|g| g.key == GroupKey::Machine(local()))
            .unwrap();
        (
            group
                .projects
                .iter()
                .map(|p| p.id.0.clone())
                .collect::<Vec<_>>(),
            group.archived_projects,
        )
    };
    assert_eq!(local_group(&s), (vec!["b".to_string()], 1));
    assert!(
        !s.navigation_order().contains(&tid("a1")),
        "keyboard navigation skips hidden projects"
    );
    assert!(
        s.palette_items(&|_| String::new())
            .iter()
            .all(|i| !i.title.contains("New thread in a")),
        "no new threads in an archived project"
    );

    s.toggle_show_archived();
    assert_eq!(local_group(&s), (vec!["a".to_string(), "b".to_string()], 0));
    assert_eq!(s.set_project_archived(&pid("a"), true), None, "already so");
    assert_eq!(
        s.set_project_archived(&pid("a"), false),
        Some(Command::SetProjectArchived {
            project_id: pid("a"),
            archived: false
        })
    );
}

#[test]
fn a_new_thread_never_lands_in_an_archived_project() {
    let mut s = state();
    let mut shell = project("a", "local");
    shell.archived = true;
    s.apply(Update::ProjectUpserted(shell));
    let offered: Vec<_> = s
        .new_thread_choices()
        .into_iter()
        .map(|c| c.target)
        .collect();
    assert!(
        !offered.contains(&DraftTarget::Project(pid("a"))),
        "{offered:?}"
    );
    assert!(offered.contains(&DraftTarget::Project(pid("b"))));
    let palette: Vec<_> = s
        .palette_items(&|key| key.to_owned())
        .into_iter()
        .filter(|i| i.target == palette::PaletteTarget::NewThreadIn(pid("a")))
        .collect();
    assert!(palette.is_empty());
}

#[test]
fn removing_a_project_asks_first_and_names_what_goes() {
    let mut s = state();
    s.archive_thread(&tid("a1"));
    let prompt = s.project_removal_prompt(&pid("a")).unwrap();
    // The archived thread is not counted; the live one is.
    assert_eq!(
        prompt.title,
        "Remove project \"a\" and delete its 1 thread?"
    );
    assert_eq!(prompt.confirm_label, "Remove project");
    assert!(prompt.detail.contains(&"Path: /src/a".to_owned()));
    assert!(prompt.detail.contains(&"Environment: local".to_owned()));
    assert!(
        prompt
            .detail
            .iter()
            .any(|l| l.contains("not the files on disk"))
    );
    assert_eq!(
        prompt.detail.last().unwrap(),
        "This action cannot be undone."
    );
    // Nothing happened yet.
    assert!(s.thread(&tid("a2")).is_some());

    let mut s2 = state();
    s2.apply(Update::ThreadRemoved(tid("b1")));
    assert_eq!(
        s2.project_removal_prompt(&pid("b")).unwrap().title,
        "Remove project \"b\"?"
    );
}

#[test]
fn confirming_a_project_removal_moves_the_selection_and_sends_the_delete() {
    let mut s = state();
    s.select(&tid("a2"));
    let prompt = s.project_removal_prompt(&pid("a")).unwrap();
    let command = s.confirmed(&prompt.action);
    assert_eq!(
        command,
        Some(Command::DeleteProject {
            project_id: pid("a")
        })
    );
    assert_eq!(
        s.selected(),
        Some(&tid("b1")),
        "not left on a doomed thread"
    );
    // The stream's answer takes the project and its threads out.
    s.apply(Update::ProjectRemoved(pid("a")));
    assert!(s.project(&pid("a")).is_none());
    assert!(s.thread(&tid("a1")).is_none());
}

#[test]
fn deleting_a_thread_asks_first_then_selects_a_neighbour() {
    let mut s = state();
    s.select(&tid("a2"));
    let prompt = s.thread_deletion_prompt(&tid("a2")).unwrap();
    assert_eq!(prompt.title, "Delete thread \"a2\"?");
    assert_eq!(
        prompt.detail,
        vec!["This permanently clears conversation history for this thread."]
    );
    let command = s.confirmed(&prompt.action);
    assert_eq!(
        command,
        Some(Command::DeleteThread {
            thread_id: tid("a2")
        })
    );
    assert_eq!(s.selected(), Some(&tid("b1")));
    s.apply(Update::ThreadRemoved(tid("a2")));
    assert!(s.thread(&tid("a2")).is_none());

    // Deleting a thread that is not selected leaves the selection alone.
    let command = s.confirmed(&ConfirmedAction::DeleteThread(tid("a1")));
    assert!(command.is_some());
    assert_eq!(s.selected(), Some(&tid("b1")));
}

#[test]
fn unarchiving_a_thread_shows_it_at_once() {
    let mut s = state();
    s.archive_thread(&tid("a1"));
    assert_eq!(
        s.unarchive_thread(&tid("a1")),
        Some(Command::UnarchiveThread {
            thread_id: tid("a1")
        })
    );
    assert!(!s.thread(&tid("a1")).unwrap().archived);
    assert_eq!(
        s.unarchive_thread(&tid("a1")),
        None,
        "not archived any more"
    );
}

#[test]
fn adding_the_folder_of_an_archived_project_without_threads_unarchives_it_and_opens_a_draft() {
    let mut s = state();
    let mut shell = project("c", "local");
    shell.archived = true;
    s.apply(Update::ProjectUpserted(shell));
    let added = s.add_project(&local(), "/src/c").unwrap();
    let AddProject::Existing { unarchive, command } = added else {
        panic!("the folder is a project already");
    };
    assert_eq!(
        unarchive,
        Some(Command::SetProjectArchived {
            project_id: pid("c"),
            archived: false
        })
    );
    assert!(
        matches!(command, Some(Command::LoadRefs { ref cwd, .. }) if cwd == "/src/c"),
        "{command:?}"
    );
    assert!(!s.project(&pid("c")).unwrap().archived);
    assert_eq!(
        s.new_thread_draft().and_then(|d| d.project_id.clone()),
        Some(pid("c"))
    );
}

#[test]
fn adding_the_folder_of_an_archived_project_brings_it_back_and_opens_it() {
    let mut s = state();
    let mut shell = project("b", "local");
    shell.archived = true;
    s.apply(Update::ProjectUpserted(shell));
    let added = s.add_project(&local(), "/src/b").unwrap();
    assert_eq!(
        added,
        AddProject::Existing {
            unarchive: Some(Command::SetProjectArchived {
                project_id: pid("b"),
                archived: false
            }),
            command: None
        }
    );
    assert!(!s.project(&pid("b")).unwrap().archived);
    assert_eq!(s.selected(), Some(&tid("b1")));
}

#[test]
fn a_refused_command_is_reported_as_a_message() {
    let mut s = state();
    let out = s.apply(Update::ActionFailed {
        message: "Failed to rename thread: nope".into(),
    });
    assert_eq!(
        out.action_error.as_deref(),
        Some("Failed to rename thread: nope")
    );
}

#[test]
fn removing_an_environment_asks_first() {
    let mut s = state();
    let prompt = s
        .environment_removal_prompt(&EnvironmentId::new("remote"))
        .unwrap();
    assert_eq!(prompt.title, "Remove environment \"remote\"?");
    assert_eq!(
        s.confirmed(&prompt.action),
        Some(Command::RemoveEnvironment {
            environment_id: EnvironmentId::new("remote")
        })
    );
    assert!(
        s.environment_removal_prompt(&EnvironmentId::new("gone"))
            .is_none()
    );
}

#[test]
fn a_thread_archived_here_stays_when_the_server_drops_it_from_the_live_stream() {
    let mut s = state();
    s.archive_thread(&tid("a1"));
    // Real servers answer an archive with a removal from the live shell stream.
    s.apply(Update::ThreadRemoved(tid("a1")));
    assert!(
        s.thread(&tid("a1")).unwrap().archived,
        "still listed as archived"
    );
    // Unarchiving brings it back through the live stream.
    s.unarchive_thread(&tid("a1"));
    s.apply(Update::ThreadUpserted(thread("a1", "a", 1)));
    assert!(!s.thread(&tid("a1")).unwrap().archived);

    // Deleting an archived thread does remove it.
    s.archive_thread(&tid("a1"));
    s.confirmed(&ConfirmedAction::DeleteThread(tid("a1")));
    assert!(
        s.thread(&tid("a1")).is_none(),
        "gone at once: the live stream will not report an archived thread"
    );

    // A refused delete does not make a later archive-removal count as a deletion.
    s.confirmed(&ConfirmedAction::DeleteThread(tid("b1")));
    s.apply(Update::ActionFailed {
        message: "no".into(),
    });
    s.archive_thread(&tid("b1"));
    s.apply(Update::ThreadRemoved(tid("b1")));
    assert!(s.thread(&tid("b1")).unwrap().archived);
    s.unarchive_thread(&tid("b1"));
    // A live thread's removal is always a removal.
    s.apply(Update::ThreadRemoved(tid("b1")));
    assert!(s.thread(&tid("b1")).is_none());
}

// ---- composer attachments -------------------------------------------------------------

fn png() -> std::sync::Arc<[u8]> {
    std::sync::Arc::from(&b"\x89PNG\r\n\x1a\nxx"[..])
}

#[test]
fn an_image_pasted_into_a_thread_composer_is_sent_with_the_message_and_shown_at_once() {
    let mut s = state();
    let a1 = ThreadId::new("a1");
    s.select(&a1);
    s.add_composer_attachment("shot.png", "image/png", png())
        .unwrap();
    s.add_composer_attachment("notes.txt", "text/plain", std::sync::Arc::from(&b"hi"[..]))
        .unwrap();
    assert_eq!(s.composer_attachments().len(), 2);
    // An image alone is a message (T3 sends them without text).
    assert_eq!(s.composer_action(), ComposerAction::Send { enabled: true });

    let first = s.composer_attachments()[0].id;
    s.remove_composer_attachment(first);
    assert_eq!(s.composer_attachments().len(), 1);
    s.add_composer_attachment("shot.png", "image/png", png())
        .unwrap();

    s.set_draft("what is this?");
    let Some(Command::SendMessage { attachments, .. }) = s.submit_composer(t(10)) else {
        panic!("expected a send");
    };
    assert_eq!(
        attachments
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>(),
        ["notes.txt", "shot.png"]
    );
    assert_eq!(attachments[1].mime_type, "image/png");
    assert!(
        s.composer_attachments().is_empty(),
        "the composer is emptied"
    );

    let items = s.transcript(&a1).items();
    let ItemKind::UserMessage {
        attachments: shown, ..
    } = &items[0].kind
    else {
        panic!("a user message");
    };
    assert_eq!(shown.len(), 2);
    assert_eq!(shown[1].kind, AttachmentKind::Image);
    assert!(
        s.attachment_preview(&shown[1]).is_some(),
        "the thumbnail needs no fetch"
    );
}

#[test]
fn a_message_with_only_attachments_is_sendable_and_one_with_nothing_is_not() {
    let mut s = state();
    s.select(&ThreadId::new("a1"));
    assert_eq!(s.composer_action(), ComposerAction::Send { enabled: false });
    s.add_composer_attachment("n.txt", "text/plain", std::sync::Arc::from(&b"hi"[..]))
        .unwrap();
    let Some(Command::SendMessage {
        text, attachments, ..
    }) = s.submit_composer(t(10))
    else {
        panic!("expected a send");
    };
    assert_eq!((text.as_str(), attachments.len()), ("", 1));
}

#[test]
fn attachments_stay_with_the_thread_they_were_added_to() {
    let mut s = state();
    s.select(&ThreadId::new("a1"));
    s.add_composer_attachment("a.png", "image/png", png())
        .unwrap();
    s.select(&ThreadId::new("a2"));
    assert!(s.composer_attachments().is_empty());
    s.select(&ThreadId::new("a1"));
    assert_eq!(s.composer_attachments().len(), 1);
}

#[test]
fn a_file_that_cannot_be_attached_is_refused_with_a_message() {
    let mut s = state();
    s.select(&ThreadId::new("a1"));
    let error = s
        .add_composer_attachment("x.bmp", "image/bmp", std::sync::Arc::from(&b"bmp"[..]))
        .unwrap_err();
    assert!(error.contains("cannot be sent"), "{error}");
    assert!(s.composer_attachments().is_empty());
}

#[test]
fn images_the_server_has_are_fetched_once_and_a_sent_message_keeps_its_own_bytes() {
    let mut s = state();
    let a1 = ThreadId::new("a1");
    s.select(&a1);
    let from_server = MessageAttachment {
        id: "a1-0001".into(),
        name: "shot.png".into(),
        mime_type: "image/png".into(),
        size_bytes: 11,
        kind: AttachmentKind::Image,
        local: None,
    };
    let file = MessageAttachment {
        id: "a1-0002-txt".into(),
        name: "n.txt".into(),
        kind: AttachmentKind::File,
        ..from_server.clone()
    };
    let message = |attachments: Vec<MessageAttachment>| TranscriptItem {
        turn: Default::default(),
        id: ItemId::new("m1"),
        created_at: t(1),
        kind: ItemKind::UserMessage {
            text: "see".into(),
            attachments,
            context: Vec::new(),
        },
    };
    s.apply(Update::ItemUpserted {
        thread_id: a1.clone(),
        item: Arc::new(message(vec![from_server.clone(), file])),
    });
    // Only the image needs a thumbnail, and it is asked for once however often it is reported.
    let loads = s.take_attachment_loads();
    assert_eq!(
        loads,
        vec![Command::LoadAttachment {
            thread_id: a1.clone(),
            attachment: from_server.clone()
        }]
    );
    s.apply(Update::ItemUpserted {
        thread_id: a1.clone(),
        item: Arc::new(message(vec![from_server.clone()])),
    });
    assert!(s.take_attachment_loads().is_empty());

    assert_eq!(s.attachment_preview(&from_server), None);
    s.apply(Update::AttachmentLoaded {
        attachment_id: "a1-0001".into(),
        result: Ok(png()),
    });
    assert_eq!(s.attachment_preview(&from_server), Some(png()));

    // The server's copy of a message sent from here keeps the thumbnail shown while it was sent.
    s.add_composer_attachment("mine.png", "image/png", png())
        .unwrap();
    let Some(Command::SendMessage { message_id, .. }) = s.submit_composer(t(10)) else {
        panic!("a send");
    };
    let echoed = MessageAttachment {
        id: "a1-0003".into(),
        name: "mine.png".into(),
        size_bytes: png().len() as u64,
        ..from_server
    };
    s.apply(Update::ItemUpserted {
        thread_id: a1.clone(),
        item: Arc::new(TranscriptItem {
            turn: Default::default(),
            id: message_id,
            created_at: t(10),
            kind: ItemKind::UserMessage {
                text: String::new(),
                attachments: vec![echoed.clone()],
                context: Vec::new(),
            },
        }),
    });
    assert!(
        s.take_attachment_loads().is_empty(),
        "nothing to fetch: the bytes are here"
    );
    let items = s.transcript(&a1).items();
    let ItemKind::UserMessage {
        attachments: stored,
        ..
    } = &items.last().unwrap().kind
    else {
        panic!("a user message");
    };
    assert_eq!(s.attachment_preview(&stored[0]), Some(png()));
}

#[test]
fn attachment_ids_are_unique_across_composers_so_thumbnails_never_swap() {
    let mut s = state();
    let (a1, a2) = (ThreadId::new("a1"), ThreadId::new("a2"));
    let mut ids = Vec::new();
    for thread in [&a1, &a2] {
        s.select(thread);
        s.add_composer_attachment("x.png", "image/png", png())
            .unwrap();
        let Some(Command::SendMessage { .. }) = s.submit_composer(t(10)) else {
            panic!("a send");
        };
        let ItemKind::UserMessage { attachments, .. } = &s.transcript(thread).items()[0].kind
        else {
            panic!("a user message");
        };
        ids.push(attachments[0].id.clone());
    }
    assert_ne!(
        ids[0], ids[1],
        "both composers' first file must not share a cache key"
    );
}

#[test]
fn a_file_read_after_the_user_moved_on_goes_to_the_composer_it_was_added_to() {
    let mut s = state();
    let (a1, a2) = (ThreadId::new("a1"), ThreadId::new("a2"));
    s.select(&a1);
    let target = s.composer_target();
    s.select(&a2);
    s.add_composer_attachment_to(&target, "late.png", "image/png", png())
        .unwrap();
    assert!(
        s.composer_attachments().is_empty(),
        "a2's composer is untouched"
    );
    s.select(&a1);
    assert_eq!(s.composer_attachments().len(), 1);
}

// ---- F6: linked issues ----------------------------------------------------------------------

fn issue_link(key: &str) -> IssueRef {
    IssueRef {
        id: issues::issue_id("github", "github.com", "acme/app", key),
        tracker: "github".into(),
        host: "github.com".into(),
        scope: "acme/app".into(),
        key: key.into(),
        project_id: ProjectId::new("a"),
        url: format!("https://github.com/acme/app/issues/{key}"),
        display_key: format!("#{key}"),
        title: format!("Issue {key}"),
    }
}

fn open_status() -> IssueStatus {
    IssueStatus {
        state: "Open".into(),
        tone: IssueTone::Open,
        title: "Issue 12".into(),
        author: None,
        comment_count: 0,
        created_at: "2026-12-01T10:00:00Z".into(),
        scope: "acme/app".into(),
    }
}

fn with_issue(mut s: AppState, thread_id: &str, keys: &[&str]) -> AppState {
    let mut shell = s.thread(&ThreadId::new(thread_id)).unwrap().clone();
    shell.issues.links = keys.iter().map(|k| issue_link(k)).collect();
    s.apply(Update::ThreadUpserted(shell));
    s
}

fn issue_loads(s: &mut AppState) -> Vec<(EnvironmentId, String)> {
    s.take_attachment_loads()
        .into_iter()
        .filter_map(|c| match c {
            Command::LoadIssue {
                environment_id,
                link,
            } => Some((environment_id, link.key)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_thread_that_links_an_issue_asks_for_its_state_once_in_its_projects_environment() {
    let mut s = with_issue(state(), "r1", &["12"]);
    assert_eq!(
        issue_loads(&mut s),
        [(EnvironmentId::new("remote"), "12".to_owned())]
    );
    // The same shell again, and selecting it, do not ask while the read is in flight or fresh.
    let shell = s.thread(&ThreadId::new("r1")).unwrap().clone();
    s.apply(Update::ThreadUpserted(shell));
    s.select(&ThreadId::new("r1"));
    assert_eq!(issue_loads(&mut s), []);
}

#[test]
fn a_loaded_issue_shows_its_state_and_a_thread_without_issues_asks_for_nothing() {
    let mut s = with_issue(state(), "a1", &["12", "13"]);
    assert_eq!(issue_loads(&mut s).len(), 2);
    let shell = s.thread(&ThreadId::new("a1")).unwrap().clone();
    let first = shell.issues.links[0].clone();
    assert_eq!(s.issue_status(&first), None);
    assert!(s.thread_issue_status(&shell).is_none());
    s.apply(Update::IssueLoaded {
        id: first.id.clone(),
        result: Ok(open_status()),
    });
    assert_eq!(s.issue_status(&first).unwrap().state, "Open");
    // One open issue is enough for the badge, though the other is unread.
    assert_eq!(s.thread_issue_status(&shell).unwrap().tone, IssueTone::Open);
    assert_eq!(issue_loads(&mut state()), []);
}

#[test]
fn a_snapshot_asks_for_every_threads_issues() {
    let mut s = AppState::default();
    let mut a = thread("a1", "a", 1);
    a.issues.links = vec![issue_link("1")];
    let mut b = thread("b1", "b", 2);
    b.issues.links = vec![issue_link("2")];
    s.apply(Update::Snapshot(Snapshot {
        environments: vec![env("local", EnvironmentKind::Local)],
        projects: vec![project("a", "local"), project("b", "local")],
        threads: vec![a, b, thread("c1", "a", 3)],
        transcripts: vec![],
        ..Default::default()
    }));
    let mut keys: Vec<String> = issue_loads(&mut s).into_iter().map(|(_, k)| k).collect();
    keys.sort();
    assert_eq!(keys, ["1", "2"]);
}

#[test]
fn unlinking_an_issue_names_the_link_and_ignores_unknown_ones() {
    let s = with_issue(state(), "a1", &["12"]);
    let id = issues::issue_id("github", "github.com", "acme/app", "12");
    match s.unlink_issue(&ThreadId::new("a1"), &id) {
        Some(Command::UnlinkIssue { thread_id, link }) => {
            assert_eq!((thread_id.as_str(), link.key.as_str()), ("a1", "12"));
        }
        other => panic!("expected an unlink, got {other:?}"),
    }
    assert!(s.unlink_issue(&ThreadId::new("a1"), "nope").is_none());
    assert!(s.unlink_issue(&ThreadId::new("missing"), &id).is_none());
}

// ---- thread links ------------------------------------------------------------

#[test]
fn a_thread_link_opens_the_thread_it_names_on_its_environment() {
    let mut s = state();
    // Same environment as the message.
    assert_eq!(
        s.thread_link_target(&ThreadId::new("a1"), "t3-thread://v2/local/b1"),
        Some(ThreadId::new("b1"))
    );
    // Another connected environment.
    assert_eq!(
        s.thread_link_target(&ThreadId::new("a1"), "t3-thread://v2/remote/r1"),
        Some(ThreadId::new("r1"))
    );
    // A v1 link names the message's environment.
    assert_eq!(
        s.thread_link_target(&ThreadId::new("a1"), "t3-thread://v1/a2"),
        Some(ThreadId::new("a2"))
    );
}

#[test]
fn a_thread_link_opens_a_delegated_child_hidden_from_the_sidebar() {
    let mut s = state();
    let mut child = thread("child-1", "a", 6);
    child.lineage = Lineage {
        parent: Some(ThreadId::new("a1")),
        subagent: true,
        ..Lineage::default()
    };
    s.apply(Update::ThreadUpserted(child));
    assert!(!list_ids(&s).contains(&"child-1".to_owned()));
    assert_eq!(
        s.thread_link_target(&ThreadId::new("a1"), "t3-thread://v2/local/child-1"),
        Some(ThreadId::new("child-1"))
    );
}

#[test]
fn a_thread_link_to_an_unknown_thread_or_the_wrong_environment_opens_nothing() {
    let mut s = state();
    for href in [
        "t3-thread://v2/local/missing",
        // r1 is on `remote`, not `local`.
        "t3-thread://v2/local/r1",
        "https://example.com",
        "crates/foo.rs",
    ] {
        assert_eq!(
            s.thread_link_target(&ThreadId::new("a1"), href),
            None,
            "{href}"
        );
    }
}

// ---- secret cards ------------------------------------------------------------

fn secret_card(id: &str, status: SecretCardStatus) -> TranscriptItem {
    item(
        id,
        ItemKind::SecretRequest(SecretCard {
            turn_item_id: id.into(),
            label: "GitHub token".into(),
            reason: "To push".into(),
            url: None,
            to_file: true,
            fields: vec![SecretCardField {
                name: None,
                label: "GitHub token".into(),
                placeholder: None,
                secret: true,
            }],
            status,
        }),
    )
}

#[test]
fn a_pending_secret_card_is_answered_once_and_closes_at_once() {
    let mut s = state();
    let a1 = ThreadId::new("a1");
    s.select(&a1);
    s.apply(Update::ItemUpserted {
        thread_id: a1.clone(),
        item: Arc::new(secret_card("card-1", SecretCardStatus::Pending)),
    });
    assert_eq!(s.pending_secret().unwrap().turn_item_id, "card-1");

    let command = s.answer_secret("card-1", SecretAnswer::Save(vec![(None, "tok".into())]));
    assert_eq!(
        command,
        Some(Command::AnswerSecret {
            thread_id: a1.clone(),
            turn_item_id: "card-1".into(),
            answer: SecretAnswer::Save(vec![(None, "tok".into())]),
        })
    );
    assert!(s.pending_secret().is_none());
    assert_eq!(s.answer_secret("card-1", SecretAnswer::Decline), None);
    // The answer is not kept anywhere in the transcript.
    let shown = format!("{:?}", s.transcript(&a1).items());
    assert!(!shown.contains("tok\""), "{shown}");
}

// ---- images in messages ------------------------------------------------------

#[test]
fn a_finished_message_asks_once_for_each_local_image_it_names() {
    let mut s = state();
    let a1 = ThreadId::new("a1");
    let message = |streaming: bool| TranscriptItem {
        turn: Default::default(),
        id: ItemId::new("m1"),
        created_at: t(1),
        kind: ItemKind::AssistantMessage {
            markdown: "Done: ![shot](/tmp/shot.png) ![web](https://x.test/a.png)".into(),
            streaming,
        },
    };
    s.apply(Update::ItemUpserted {
        thread_id: a1.clone(),
        item: Arc::new(message(true)),
    });
    assert!(s.take_attachment_loads().is_empty(), "not while streaming");
    s.apply(Update::ItemUpserted {
        thread_id: a1.clone(),
        item: Arc::new(message(false)),
    });
    let loads = s.take_attachment_loads();
    assert_eq!(
        loads,
        [Command::LoadMarkdownImage {
            thread_id: a1.clone(),
            source: "/tmp/shot.png".into(),
        }]
    );
    s.apply(Update::ItemUpserted {
        thread_id: a1.clone(),
        item: Arc::new(message(false)),
    });
    assert!(s.take_attachment_loads().is_empty(), "asked once");

    assert!(s.markdown_image(&a1, "/tmp/shot.png").is_none());
    s.apply(Update::AttachmentLoaded {
        attachment_id: markdown_image_key(&a1, "/tmp/shot.png"),
        result: Ok(std::sync::Arc::from(&b"png"[..])),
    });
    assert_eq!(
        s.markdown_image(&a1, "/tmp/shot.png").unwrap().as_ref(),
        b"png"
    );
}

// ---- link request cards ------------------------------------------------------

fn link_card(id: &str, status: LinkCardStatus) -> TranscriptItem {
    item(
        id,
        ItemKind::LinkRequest(LinkCard {
            turn_item_id: id.into(),
            url: None,
            reason: "To run tests".into(),
            environment_id: None,
            hint: Some("linux".into()),
            requested_access: Some(LinkAccess::Auto),
            status,
            linked_label: None,
            linked_access: None,
            failure: None,
        }),
    )
}

#[test]
fn a_pending_link_card_is_answered_once_and_closes_at_once() {
    let mut s = state();
    let a1 = ThreadId::new("a1");
    s.select(&a1);
    s.apply(Update::ItemUpserted {
        thread_id: a1.clone(),
        item: Arc::new(link_card("card-1", LinkCardStatus::Pending)),
    });
    assert_eq!(s.pending_link_request().unwrap().turn_item_id, "card-1");
    let answer = LinkAnswer::UseExisting {
        environment_id: "env-b".into(),
    };
    let command = s.answer_link_request("card-1", answer.clone());
    assert_eq!(
        command,
        Some(Command::AnswerLinkRequest {
            thread_id: a1.clone(),
            turn_item_id: "card-1".into(),
            answer,
        })
    );
    assert!(s.pending_link_request().is_none());
    assert_eq!(s.answer_link_request("card-1", LinkAnswer::Decline), None);
}

#[test]
fn a_link_card_preselects_the_named_or_hinted_link_and_builds_its_answer() {
    use crate::model::link_card::answer_from_form;
    let link = |id: &str, label: &str, status| LinkedEnvironment {
        environment_id: id.into(),
        label: label.into(),
        urls: vec![],
        access: LinkAccess::Auto,
        status,
        expires_at: None,
        last_error: None,
    };
    let links = [
        link("env-mac", "Mac Studio", LinkStatus::Reachable),
        link("env-linux", "linux-box", LinkStatus::Reachable),
        link("env-old", "Old Linux", LinkStatus::Expired),
    ];
    let ItemKind::LinkRequest(mut card) = link_card("c", LinkCardStatus::Pending).kind else {
        unreachable!()
    };
    assert_eq!(card.title(&links), "Link a machine to this environment");
    assert_eq!(
        card.preselected(&links).map(|l| l.environment_id.as_str()),
        Some("env-linux")
    );
    assert_eq!(card.initial_access(), LinkAccess::Auto);
    card.environment_id = Some("env-mac".into());
    assert_eq!(card.title(&links), "Link Mac Studio to this environment");
    assert_eq!(
        card.preselected(&links).map(|l| l.environment_id.as_str()),
        Some("env-mac")
    );
    // An expired link needs a new code.
    card.environment_id = Some("env-old".into());
    assert!(card.preselected(&links).is_none());
    // An id beside an address is ignored.
    card.url = Some("https://vps.example".into());
    assert_eq!(
        card.title(&links),
        "Link https://vps.example to this environment"
    );
    assert!(card.preselected(&links).is_none());

    assert_eq!(
        answer_from_form(None, "100.64.0.5:3774", "", LinkAccess::Auto),
        None
    );
    assert_eq!(
        answer_from_form(None, " 100.64.0.5:3774/ ", " CODE ", LinkAccess::Auto),
        Some(LinkAnswer::Link {
            urls: vec!["http://100.64.0.5:3774".into()],
            pairing_code: "CODE".into(),
            access: LinkAccess::Auto,
            environment_id: None,
            label: None,
        })
    );
    assert_eq!(
        answer_from_form(Some("env-mac"), "", "", LinkAccess::Auto),
        Some(LinkAnswer::UseExisting {
            environment_id: "env-mac".into()
        })
    );
}

// ---- discovery and access requests -------------------------------------------------------

#[test]
fn machines_merge_saved_environments_links_either_way_and_found_ones_by_environment_id() {
    let mut s = state();
    let machine = |id: &str, kiln: bool| AvailableMachine {
        url: format!("http://{id}:3774"),
        environment_id: id.into(),
        label: format!("{id} (found)"),
        kiln,
        accepts_access_requests: kiln,
        found: "Tailscale · x".into(),
    };
    assert_eq!(s.discover_machines(), Command::DiscoverMachines);
    assert!(s.discovering());
    s.apply(Update::MachinesDiscovered(vec![
        machine("env-b", true),
        machine("remote", true),
        machine("env-new", true),
        machine("env-t3", false),
        machine("local", true),
    ]));
    assert!(!s.discovering());
    s.apply(Update::LinksLoaded(vec![link(
        "env-b",
        "B",
        LinkStatus::Reachable,
    )]));
    // The saved environment links back to this computer; this app may manage links there.
    s.apply(Update::MachineAccess {
        environment_id: EnvironmentId::new("remote"),
        access: EnvironmentAccess {
            scopes: Some(vec!["access:read".into(), "access:write".into()]),
            links: Some(vec![link("local", "Local", LinkStatus::Reachable)]),
            links_enabled: Some(true),
            kiln: Some(true),
        },
    });
    let rows = s.machine_rows();
    let ids: Vec<_> = rows.iter().map(|m| m.environment_id.as_str()).collect();
    // Saved first, then linked only, then found only; this computer is never a row.
    assert_eq!(ids, ["remote", "env-b", "env-new", "env-t3"]);
    let remote = &rows[0];
    assert_eq!(remote.label, "remote", "the saved label wins");
    assert!(remote.is_on(MachinePart::InApp));
    assert!(!remote.is_on(MachinePart::UsesIt));
    assert!(remote.is_on(MachinePart::UsedByIt));
    assert!(remote.found.is_some());
    assert_eq!(rows[1].label, "B");
    assert!(rows[1].is_on(MachinePart::UsesIt));
    assert_eq!(
        rows[1].used_by_it,
        Reverse::Unknown,
        "not in this app: unknown"
    );

    // With sessions on both, a link either way is direct.
    assert_eq!(s.turn_on(remote, MachinePart::UsesIt), TurnOn::Direct);
    assert_eq!(
        s.link_machine("remote", MachinePart::UsesIt, LinkAccess::Auto),
        Some(Command::LinkMachine {
            environment_id: "remote".into(),
            direction: LinkDirection::HereToIt,
            access: LinkAccess::Auto
        })
    );
    // Not in this app: a found Kiln is asked; a T3 machine needs a code.
    let new = s.machine("env-new").unwrap();
    assert!(matches!(
        s.turn_on(&new, MachinePart::UsedByIt),
        TurnOn::Unavailable {
            request_access: true,
            ..
        }
    ));
    let t3 = s.machine("env-t3").unwrap();
    assert!(matches!(
        s.turn_on(&t3, MachinePart::UsesIt),
        TurnOn::Unavailable {
            request_access: false,
            pairing_code: true,
            ..
        }
    ));
    assert_eq!(
        s.link_machine("env-t3", MachinePart::UsesIt, LinkAccess::Auto),
        None
    );
    // The link back needs the link: asked for alone, it is dropped.
    assert_eq!(
        s.request_machine_access(
            "env-new",
            AccessParts {
                environment: Some(LinkAccess::Auto),
                link_back: Some(LinkAccess::Auto),
                ..AccessParts::default()
            }
        ),
        Some(Command::RequestAccess {
            url: "http://env-new:3774".into(),
            environment_id: "env-new".into(),
            parts: AccessParts {
                environment: Some(LinkAccess::Auto),
                ..AccessParts::default()
            },
        })
    );
    assert_eq!(
        s.request_machine_access(
            "env-t3",
            AccessParts {
                link: Some(LinkAccess::Auto),
                ..AccessParts::default()
            }
        ),
        None
    );

    // Turning the reverse off asks first, then forgets it there.
    let prompt = s.turn_off_prompt("remote", MachinePart::UsedByIt).unwrap();
    assert_eq!(
        s.confirmed(&prompt.action),
        Some(Command::UnlinkMachine {
            environment_id: "remote".into()
        })
    );
    assert!(
        !s.machine("remote").unwrap().is_on(MachinePart::UsedByIt),
        "gone at once"
    );

    // A session that may not manage links there says why.
    s.apply(Update::MachineAccess {
        environment_id: EnvironmentId::new("remote"),
        access: EnvironmentAccess {
            scopes: Some(vec!["orchestration:read".into()]),
            ..EnvironmentAccess::default()
        },
    });
    let remote = s.machine("remote").unwrap();
    assert_eq!(remote.used_by_it, Reverse::Unknown);
    match s.turn_on(&remote, MachinePart::UsesIt) {
        TurnOn::Unavailable {
            reason,
            request_access,
            ..
        } => {
            assert!(reason.contains("can't create pairing codes"), "{reason}");
            assert!(request_access);
        }
        other => panic!("{other:?}"),
    }
    assert!(s.turn_off_prompt("remote", MachinePart::UsedByIt).is_err());
}

#[test]
fn an_access_request_is_answered_once_part_by_part_and_never_beyond_what_was_asked() {
    let mut s = state();
    s.apply(Update::AccessRequestsChanged(AccessRequests {
        enabled: true,
        incoming: vec![IncomingAccessRequest {
            request_id: "r1".into(),
            environment_id: "env-a".into(),
            label: "Mac".into(),
            requested_access: LinkAccess::Auto,
            parts: AccessParts {
                environment: None,
                link: Some(LinkAccess::Auto),
                link_back: Some(LinkAccess::ReadOnly),
            },
            source_address: "100.64.0.1".into(),
            tailscale_node: None,
        }],
        ..AccessRequests::default()
    }));
    assert_eq!(
        s.answer_access_request(
            "r1",
            true,
            AccessParts {
                environment: Some(LinkAccess::FullAccess),
                link: Some(LinkAccess::FullAccess),
                link_back: Some(LinkAccess::ReadOnly),
            }
        ),
        Some(Command::AnswerAccessRequest {
            request_id: "r1".into(),
            approve: true,
            parts: AccessParts {
                environment: None,
                link: Some(LinkAccess::Auto),
                link_back: Some(LinkAccess::ReadOnly),
            }
        })
    );
    assert!(s.access_requests().incoming.is_empty());
    assert_eq!(
        s.answer_access_request("r1", false, AccessParts::default()),
        None
    );
    assert_eq!(
        s.set_access_requests_enabled(false),
        Command::SetAccessRequestsEnabled(false)
    );
}

#[test]
fn a_settled_access_request_rereads_links_and_devices_while_settings_is_open() {
    let mut s = state();
    let outgoing = |status: &str| OutgoingAccessRequest {
        request_id: "o1".into(),
        url: "http://100.64.0.5:3774".into(),
        environment_id: Some("env-b".into()),
        label: None,
        status: status.into(),
        message: None,
        parts: Default::default(),
    };
    let first = s.apply(Update::AccessRequestsChanged(AccessRequests {
        outgoing: vec![outgoing("pending")],
        ..AccessRequests::default()
    }));
    assert!(first.follow_ups.is_empty(), "nothing settled yet");
    // The other machine approved: this computer's server linked to it.
    let linked = s.apply(Update::AccessRequestsChanged(AccessRequests {
        outgoing: vec![outgoing("linked")],
        ..AccessRequests::default()
    }));
    assert!(linked.follow_ups.contains(&Command::RefreshLinks));
    assert!(linked.follow_ups.contains(&Command::RefreshMachines));
    // The same snapshot again changes nothing.
    let again = s.apply(Update::AccessRequestsChanged(AccessRequests {
        outgoing: vec![outgoing("linked")],
        ..AccessRequests::default()
    }));
    assert!(again.follow_ups.is_empty());
    // On the approving side: a request answered (or collected) here changes who may use it.
    let answered = s.apply(Update::AccessRequestsChanged(AccessRequests {
        outgoing: vec![outgoing("linked")],
        settled: vec!["r1:approved:collected".into()],
        ..AccessRequests::default()
    }));
    assert!(answered.follow_ups.contains(&Command::RefreshNetworkAccess));
    assert!(answered.follow_ups.contains(&Command::RefreshLinks));
}

#[test]
fn first_project_snapshots_stay_unassigned_and_reconnect_files_only_new_ids() {
    let mut s = AppState::default();
    let work = s.create_workspace("Work").unwrap();
    s.set_active_workspace(Some(&work));
    let local_env = env("local", EnvironmentKind::Local);
    let remote_env = env("remote", EnvironmentKind::Remote);
    let first = project("existing", "local");
    let out = s.apply(Update::Snapshot(Snapshot {
        environments: vec![local_env.clone()],
        project_lists: vec![local()],
        projects: vec![first.clone()],
        ..Default::default()
    }));
    assert!(!out.workspace_membership_changed);
    let out = s.apply(Update::Snapshot(Snapshot {
        environments: vec![local_env, remote_env],
        project_lists: vec![local(), EnvironmentId::new("remote")],
        projects: vec![
            first,
            project("offline", "local"),
            project("remote-existing", "remote"),
        ],
        ..Default::default()
    }));
    assert!(out.workspace_membership_changed);
    assert_eq!(s.project_workspace("title:existing"), None);
    assert_eq!(s.project_workspace("title:offline"), Some(work.as_str()));
    assert_eq!(s.project_workspace("title:remote-existing"), None);
}

#[test]
fn a_snapshot_listing_an_unreported_environment_does_not_make_its_first_projects_new() {
    let mut s = AppState::default();
    let work = s.create_workspace("Work").unwrap();
    s.set_active_workspace(Some(&work));
    let environments = vec![env("local", EnvironmentKind::Local)];
    s.apply(Update::Snapshot(Snapshot {
        environments: environments.clone(),
        ..Default::default()
    }));
    let out = s.apply(Update::Snapshot(Snapshot {
        environments,
        project_lists: vec![local()],
        projects: vec![project("existing", "local")],
        ..Default::default()
    }));
    assert!(!out.workspace_membership_changed);
    assert_eq!(s.project_workspace("title:existing"), None);
}

#[test]
fn an_environment_loading_after_subscribe_uses_its_first_shell_as_the_baseline() {
    let mut s = AppState::default();
    let work = s.create_workspace("Work").unwrap();
    s.set_active_workspace(Some(&work));
    s.apply(Update::EnvironmentUpserted(env(
        "local",
        EnvironmentKind::Local,
    )));
    let out = s.apply(Update::InitialProjects {
        environment_id: local(),
        projects: vec![project("existing", "local")],
    });
    assert!(!out.workspace_membership_changed);
    assert_eq!(s.project_workspace("title:existing"), None);
    let out = s.apply(Update::ProjectUpserted(project("later", "local")));
    assert!(out.workspace_membership_changed);
    assert_eq!(s.project_workspace("title:later"), Some(work.as_str()));
}

#[test]
fn no_active_workspace_leaves_new_projects_unassigned() {
    let mut s = fresh();
    let workspace = s.create_workspace("Work").unwrap();
    s.set_active_workspace(None);
    let (own, ..) = creating(s.add_project(&local(), "/src/own"));
    s.forget_pending_project();
    let out = s.apply(Update::ProjectUpserted(project("external", "local")));
    assert!(!out.workspace_membership_changed);
    assert_eq!(s.project_workspace("title:external"), None);

    s.set_active_workspace(Some(&workspace));
    let out = s.apply(Update::ProjectUpserted(Project {
        id: own,
        ..project("own", "local")
    }));
    assert!(!out.workspace_membership_changed);
    assert_eq!(s.project_workspace("title:own"), None);

    let out = s.apply(Update::ProjectUpserted(project("external", "local")));
    assert!(!out.workspace_membership_changed);
    assert_eq!(s.project_workspace("title:external"), None);
}

#[test]
fn an_external_checkout_joins_its_existing_repository_group() {
    let mut s = fresh();
    let work = s.create_workspace("Work").unwrap();
    let personal = s.create_workspace("Personal").unwrap();
    s.set_active_workspace(Some(&personal));
    let checkout = Project {
        repository_key: Some("example.org/team/app".into()),
        ..project("external", "local")
    };
    s.assign_project_workspace("repo:example.org/team/app", Some(&work));
    let out = s.apply(Update::ProjectUpserted(checkout));
    assert!(!out.workspace_membership_changed);
    assert_eq!(
        s.project_workspace("repo:example.org/team/app"),
        Some(work.as_str())
    );
}

#[test]
fn editor_control_resolves_the_thread_folder_and_keeps_the_saved_editor() {
    use super::editor::{EditorConfig, EditorControl, EditorEffect, EditorUnavailable};
    use kiln_protocol::editor::{EditorId, RemoteOpenTarget, RemoteOpenTargetKind};

    let mut state = state();
    let local = ThreadId::new("a1");
    let remote = ThreadId::new("r1");
    assert!(matches!(
        state.editor_control(&remote),
        EditorControl::Unavailable(EditorUnavailable::NoRoute(_))
    ));
    assert!(matches!(
        state.editor_control(&local),
        EditorControl::Unavailable(EditorUnavailable::NoEditors)
    ));
    state.apply(Update::EditorConfig {
        environment_id: EnvironmentId::new("local"),
        config: EditorConfig {
            installed: vec![EditorId::Zed, EditorId::VsCode],
            targets: Vec::new(),
        },
    });
    let remote_config = EditorConfig {
        installed: vec![EditorId::VsCodeInsiders],
        targets: vec![RemoteOpenTarget {
            kind: RemoteOpenTargetKind::Tailscale,
            host: "sol.tail.ts.net".into(),
            username: Some("dev".into()),
        }],
    };
    state.apply(Update::EditorConfig {
        environment_id: EnvironmentId::new("remote"),
        config: remote_config,
    });
    let Some(Command::OpenEditor(EditorEffect::Local(input))) = state.open_editor(&local) else {
        panic!("the local checkout should open via RPC");
    };
    assert_eq!(
        (input.editor, input.cwd.as_str()),
        (EditorId::VsCode, "/src/a")
    );
    assert!(state.choose_editor(&local, EditorId::Zed));
    let mut worktree = state.thread(&remote).unwrap().clone();
    worktree.worktree_path = Some("/worktrees/my branch".into());
    state.apply(Update::ThreadUpserted(worktree));
    assert!(matches!(
        state.editor_control(&remote),
        EditorControl::Ready {
            ssh_hint: Some(_),
            ..
        }
    ));
    let Some(Command::OpenEditor(EditorEffect::Remote {
        url,
        environment_id,
        ..
    })) = state.open_editor(&remote)
    else {
        panic!("a remote worktree should open in a local editor using a URL");
    };
    assert_eq!(url, "zed://ssh/dev@sol.tail.ts.net/worktrees/my%20branch");
    state.apply(Update::EditorOpened {
        result: Ok(Some(environment_id)),
    });
    assert!(matches!(
        state.editor_control(&remote),
        EditorControl::Ready { ssh_hint: None, .. }
    ));
    state.apply(Update::EditorConfig {
        environment_id: EnvironmentId::new("local"),
        config: EditorConfig::default(),
    });
    assert!(matches!(
        state.editor_control(&remote),
        EditorControl::Ready {
            preferred: EditorId::VsCode,
            ..
        }
    ));
    assert_eq!(state.last_editor(), Some(EditorId::Zed));
}

// ---- MCP sign-in cards -------------------------------------------------------

fn sign_in_state() -> (AppState, ThreadId) {
    let mut s = state();
    let a1 = ThreadId::new("a1");
    s.select(&a1);
    s.apply(Update::ItemUpserted {
        thread_id: a1.clone(),
        item: Arc::new(item(
            "notice-1",
            ItemKind::McpSignIn(McpSignInCard {
                server: "linear".into(),
            }),
        )),
    });
    (s, a1)
}

#[test]
fn a_sign_in_starts_once_and_opens_the_address_it_is_given() {
    let (mut s, a1) = sign_in_state();
    assert_eq!(s.mcp_sign_in_phase("linear"), McpSignInPhase::Needed);
    assert_eq!(
        s.start_mcp_sign_in("linear"),
        Some(Command::StartMcpSignIn {
            thread_id: a1.clone(),
            server: "linear".into()
        })
    );
    assert_eq!(s.mcp_sign_in_phase("linear"), McpSignInPhase::Starting);
    // A second click while it starts does nothing.
    assert_eq!(s.start_mcp_sign_in("linear"), None);

    let out = s.apply(Update::McpSignInStarted {
        thread_id: a1,
        server: "linear".into(),
        result: Ok(Some("https://linear.app/oauth".into())),
    });
    assert_eq!(out.open_url.as_deref(), Some("https://linear.app/oauth"));
    let prompt = s.pending_mcp_sign_in().unwrap();
    assert_eq!(prompt.server, "linear");
    assert_eq!(prompt.authorization_url, "https://linear.app/oauth");
    assert!(!prompt.completing);
}

#[test]
fn a_server_that_needs_no_sign_in_any_more_settles_at_once() {
    let (mut s, a1) = sign_in_state();
    s.start_mcp_sign_in("linear");
    let out = s.apply(Update::McpSignInStarted {
        thread_id: a1,
        server: "linear".into(),
        result: Ok(None),
    });
    assert_eq!(out.open_url, None);
    assert_eq!(s.mcp_sign_in_phase("linear"), McpSignInPhase::SignedIn);
    assert!(s.pending_mcp_sign_in().is_none());
    assert_eq!(s.start_mcp_sign_in("linear"), None);
}

#[test]
fn a_failed_start_offers_another_try() {
    let (mut s, a1) = sign_in_state();
    s.start_mcp_sign_in("linear");
    s.apply(Update::McpSignInStarted {
        thread_id: a1,
        server: "linear".into(),
        result: Err("The agent session has ended. Send a message, then sign in again.".into()),
    });
    assert!(matches!(
        s.mcp_sign_in_phase("linear"),
        McpSignInPhase::Failed(_)
    ));
    assert!(s.start_mcp_sign_in("linear").is_some());
}

#[test]
fn the_pasted_address_finishes_the_sign_in_or_reports_why_not() {
    let (mut s, a1) = sign_in_state();
    s.start_mcp_sign_in("linear");
    s.apply(Update::McpSignInStarted {
        thread_id: a1.clone(),
        server: "linear".into(),
        result: Ok(Some("https://linear.app/oauth".into())),
    });
    assert_eq!(s.complete_mcp_sign_in("linear", "   "), None);
    assert_eq!(
        s.complete_mcp_sign_in("linear", " localhost:1/cb?code=x "),
        Some(Command::CompleteMcpSignIn {
            thread_id: a1.clone(),
            server: "linear".into(),
            callback_url: "localhost:1/cb?code=x".into(),
        })
    );
    assert!(s.pending_mcp_sign_in().unwrap().completing);
    assert_eq!(s.complete_mcp_sign_in("linear", "again"), None);

    // The server refused it: the dialog stays, with the reason, and takes another address.
    s.apply(Update::McpSignInCompleted {
        thread_id: a1.clone(),
        server: "linear".into(),
        result: Err("That isn't an address. Paste the whole address from your browser.".into()),
    });
    let prompt = s.pending_mcp_sign_in().unwrap();
    assert!(!prompt.completing);
    assert_eq!(prompt.authorization_url, "https://linear.app/oauth");
    assert!(prompt.error.unwrap().starts_with("That isn't an address"));

    assert!(
        s.complete_mcp_sign_in("linear", "http://localhost:1/cb")
            .is_some()
    );
    s.apply(Update::McpSignInCompleted {
        thread_id: a1,
        server: "linear".into(),
        result: Ok(()),
    });
    assert_eq!(s.mcp_sign_in_phase("linear"), McpSignInPhase::SignedIn);
    assert!(s.pending_mcp_sign_in().is_none());
}

#[test]
fn cancelling_the_dialog_puts_the_card_back() {
    let (mut s, a1) = sign_in_state();
    s.start_mcp_sign_in("linear");
    s.apply(Update::McpSignInStarted {
        thread_id: a1,
        server: "linear".into(),
        result: Ok(Some("https://linear.app/oauth".into())),
    });
    s.cancel_mcp_sign_in("linear");
    assert_eq!(s.mcp_sign_in_phase("linear"), McpSignInPhase::Needed);
    assert!(s.pending_mcp_sign_in().is_none());
}

#[test]
fn sign_in_progress_is_kept_per_thread() {
    let (mut s, _) = sign_in_state();
    s.start_mcp_sign_in("linear");
    s.select(&ThreadId::new("b1"));
    assert_eq!(s.mcp_sign_in_phase("linear"), McpSignInPhase::Needed);
}

// ---- image viewer (IMG1) ---------------------------------------------------------------

fn server_image(id: &str, name: &str) -> MessageAttachment {
    MessageAttachment {
        id: id.into(),
        name: name.into(),
        mime_type: "image/png".into(),
        size_bytes: 11,
        kind: AttachmentKind::Image,
        local: None,
    }
}

fn user_message(id: &str, attachments: Vec<MessageAttachment>) -> Arc<TranscriptItem> {
    Arc::new(TranscriptItem {
        turn: Default::default(),
        id: ItemId::new(id),
        created_at: t(1),
        kind: ItemKind::UserMessage {
            text: "see".into(),
            attachments,
            context: Vec::new(),
        },
    })
}

/// Thread a1 selected, showing message m1 with three images and a file.
fn viewer_state() -> AppState {
    let mut s = state();
    s.select(&ThreadId::new("a1"));
    let file = MessageAttachment {
        id: "a1-file-txt".into(),
        name: "n.txt".into(),
        kind: AttachmentKind::File,
        ..server_image("", "")
    };
    s.apply(Update::ItemUpserted {
        thread_id: ThreadId::new("a1"),
        item: user_message(
            "m1",
            vec![
                server_image("a1-1", "one.png"),
                file,
                server_image("a1-2", "two.png"),
                server_image("a1-3", "three.png"),
            ],
        ),
    });
    s.take_attachment_loads();
    s
}

#[test]
fn an_image_opens_in_the_viewer_and_stepping_wraps_around_the_messages_images() {
    let mut s = viewer_state();
    assert!(s.image_view().is_none());
    s.open_image(&ItemId::new("m1"), 1);
    let view = s.image_view().expect("open");
    assert_eq!(
        (view.name.as_str(), view.position, view.count),
        ("two.png", 1, 3)
    );
    assert_eq!(view.state, ImageState::Loading);
    s.step_image(1);
    assert_eq!(s.image_view().unwrap().name, "three.png");
    s.step_image(1);
    assert_eq!(s.image_view().unwrap().name, "one.png");
    s.step_image(-1);
    assert_eq!(s.image_view().unwrap().name, "three.png");
    s.close_image();
    assert!(s.image_view().is_none());
}

#[test]
fn the_viewer_shows_what_the_thumbnail_has_and_retry_asks_again_only_after_a_failure() {
    let mut s = viewer_state();
    s.open_image(&ItemId::new("m1"), 0);
    assert_eq!(s.retry_image(), None, "still loading: nothing to retry");
    s.apply(Update::AttachmentLoaded {
        attachment_id: "a1-1".into(),
        result: Err("Attachment was not found.".into()),
    });
    assert_eq!(
        s.image_view().unwrap().state,
        ImageState::Failed("Attachment was not found.".into())
    );
    assert_eq!(
        s.retry_image(),
        Some(Command::LoadAttachment {
            thread_id: ThreadId::new("a1"),
            attachment: server_image("a1-1", "one.png"),
        })
    );
    assert_eq!(s.image_view().unwrap().state, ImageState::Loading);
    assert_eq!(s.retry_image(), None, "one retry per failure");
    s.apply(Update::AttachmentLoaded {
        attachment_id: "a1-1".into(),
        result: Ok(png()),
    });
    assert_eq!(
        s.image_view().unwrap().state,
        ImageState::Ready {
            bytes: png(),
            mime_type: "image/png".into()
        }
    );
}

#[test]
fn the_viewer_stays_on_the_same_image_when_the_servers_copy_replaces_a_just_sent_message() {
    let mut s = state();
    let a1 = ThreadId::new("a1");
    s.select(&a1);
    s.add_composer_attachment("a.png", "image/png", png())
        .unwrap();
    s.add_composer_attachment(
        "b.png",
        "image/png",
        std::sync::Arc::from(&b"\x89PNG\r\n\x1a\nyyyy"[..]),
    )
    .unwrap();
    let Some(Command::SendMessage { message_id, .. }) = s.submit_composer(t(10)) else {
        panic!("a send");
    };
    s.open_image(&message_id, 1);
    let before = s.image_view().unwrap();
    assert_eq!((before.name.as_str(), before.position), ("b.png", 1));
    assert!(
        matches!(before.state, ImageState::Ready { .. }),
        "no wait: the bytes are here"
    );
    // The server's copy has other ids; the viewer neither closes nor moves.
    let copy = |id: &str, name: &str, size: u64| MessageAttachment {
        size_bytes: size,
        ..server_image(id, name)
    };
    s.apply(Update::ItemUpserted {
        thread_id: a1.clone(),
        item: Arc::new(TranscriptItem {
            turn: Default::default(),
            id: message_id,
            created_at: t(10),
            kind: ItemKind::UserMessage {
                text: String::new(),
                attachments: vec![
                    copy("a1-9", "a.png", png().len() as u64),
                    copy("a1-10", "b.png", png().len() as u64 + 2),
                ],
                context: Vec::new(),
            },
        }),
    });
    let after = s.image_view().expect("still open");
    assert_eq!((after.name.as_str(), after.position), ("b.png", 1));
    assert!(matches!(after.state, ImageState::Ready { .. }));
    assert!(s.take_attachment_loads().is_empty());
}

#[test]
fn the_viewer_closes_when_its_message_goes_away_or_another_thread_opens() {
    let mut s = viewer_state();
    s.open_image(&ItemId::new("m1"), 0);
    // A rewind replaces the transcript without the message.
    s.apply(Update::TranscriptLoaded {
        thread_id: ThreadId::new("a1"),
        items: vec![],
    });
    assert!(s.image_view().is_none());

    s.apply(Update::TranscriptLoaded {
        thread_id: ThreadId::new("a1"),
        items: vec![user_message("m1", vec![server_image("a1-1", "one.png")])],
    });
    s.open_image(&ItemId::new("m1"), 0);
    assert!(s.image_view().is_some());
    s.select(&ThreadId::new("a2"));
    assert!(s.image_view().is_none());
}
