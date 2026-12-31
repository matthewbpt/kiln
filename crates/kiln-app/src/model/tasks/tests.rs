use chrono::{DateTime, TimeZone, Utc};

use std::sync::Arc;

use crate::model::*;

fn t(min: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(1_790_000_000 + min * 60, 0).unwrap()
}

fn env(id: &str, label: &str, kind: EnvironmentKind) -> Environment {
    Environment {
        id: EnvironmentId::new(id),
        label: label.to_string(),
        kind,
        connection: ConnectionState::Connected,
        scratch_root: None,
        pull_request_watch: false,
        pull_request_checks: false,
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

fn thread(id: &str, project: &str) -> ThreadShell {
    ThreadShell {
        id: ThreadId::new(id),
        project_id: ProjectId::new(project),
        title: id.to_string(),
        session: None,
        has_pending_approval: false,
        last_error: None,
        created_at: t(0),
        updated_at: t(0),
        branch: None,
        worktree_path: None,
        model: ModelSelection::new(ProviderKind::ClaudeAgent, "claude-sonnet-5-5"),
        runtime_mode: RuntimeMode::FullAccess,
        archived: false,
        activity: ThreadActivity::default(),
        pull_requests: Default::default(),
        issues: Default::default(),
        lineage: Default::default(),
    }
}

/// A subagent thread of `parent`.
fn child(id: &str, project: &str, parent: &str) -> ThreadShell {
    let mut shell = thread(id, project);
    shell.lineage = Lineage {
        parent: Some(ThreadId::new(parent)),
        subagent: true,
        ..Default::default()
    };
    shell
}

fn world(threads: Vec<ThreadShell>) -> AppState {
    let mut s = AppState::default();
    s.apply(Update::Snapshot(Snapshot {
        environments: vec![
            env("mac", "Mac", EnvironmentKind::Local),
            env("yoga", "Yoga", EnvironmentKind::Remote),
        ],
        projects: vec![project("app", "mac"), project("far", "yoga")],
        threads,
        ..Default::default()
    }));
    s
}

fn task(id: &str, child: Option<&str>, status: TaskStatus) -> Task {
    Task {
        id: id.to_string(),
        title: format!("task {id}"),
        child: child.map(ThreadId::new),
        provider: Some(ProviderKind::Codex),
        instance_id: Some("codex".into()),
        model: Some("gpt-5.5-codex".into()),
        model_label: None,
        status,
        native: false,
        machine: None,
        tree: Default::default(),
        depth: 0,
        child_count: 0,
        remote: None,
        started_at: Some(t(1)),
        detail: None,
    }
}

fn load(s: &mut AppState, parent: &str, tasks: Vec<Task>) {
    s.apply(Update::TasksLoaded {
        thread_id: ThreadId::new(parent),
        tasks,
    });
}

fn titles(tasks: &[Task]) -> Vec<String> {
    tasks.iter().map(|t| t.title.clone()).collect()
}

#[test]
fn a_thread_without_children_has_no_tasks() {
    let s = world(vec![thread("p", "app")]);
    assert!(s.tasks(&ThreadId::new("p")).is_empty());
}

#[test]
fn children_in_the_shell_list_are_tasks_before_the_parent_projection_arrives() {
    let mut running = child("c1", "app", "p");
    running.title = "Fix tests".into();
    running.session = Some(SessionStatus::Running);
    let mut done = child("c2", "app", "p");
    done.title = "Write docs".into();
    done.session = Some(SessionStatus::Ready);
    done.activity.run_completed_at = Some(t(5));
    let mut failed = child("c3", "app", "p");
    failed.session = Some(SessionStatus::Error);
    let s = world(vec![thread("p", "app"), running, done, failed]);

    let tasks = s.tasks(&ThreadId::new("p"));
    assert_eq!(tasks.len(), 3);
    let by = |title: &str| tasks.iter().find(|t| t.title == title).unwrap();
    assert_eq!(by("Fix tests").status, TaskStatus::Working);
    assert_eq!(by("Fix tests").child, Some(ThreadId::new("c1")));
    assert_eq!(by("Write docs").status, TaskStatus::Done);
    assert_eq!(by("c3").status, TaskStatus::Failed);
    assert_eq!(by("Fix tests").machine.as_deref(), Some("Mac"));
    assert_eq!(by("Fix tests").provider, Some(ProviderKind::ClaudeAgent));
    assert_eq!(by("Fix tests").model.as_deref(), Some("claude-sonnet-5-5"));
}

#[test]
fn working_tasks_come_first_then_the_newest() {
    let mut a = task("a", Some("ca"), TaskStatus::Done);
    a.started_at = Some(t(1));
    let mut b = task("b", Some("cb"), TaskStatus::Working);
    b.started_at = Some(t(2));
    let mut c = task("c", Some("cc"), TaskStatus::Done);
    c.started_at = Some(t(3));
    let mut s = world(vec![
        thread("p", "app"),
        child("ca", "app", "p"),
        child("cb", "app", "p"),
        child("cc", "app", "p"),
    ]);
    load(&mut s, "p", vec![a, b, c]);
    assert_eq!(titles(&s.tasks(&ThreadId::new("p"))), ["cb", "cc", "ca"]);
}

#[test]
fn the_projection_row_wins_and_its_child_is_not_listed_twice() {
    let mut running = child("c1", "app", "p");
    running.session = Some(SessionStatus::Running);
    let mut s = world(vec![thread("p", "app"), running]);
    let mut row = task("n1", Some("c1"), TaskStatus::Done);
    row.title = "Review".into();
    load(&mut s, "p", vec![row]);

    let tasks = s.tasks(&ThreadId::new("p"));
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].title, "c1");
    assert_eq!(tasks[0].status, TaskStatus::Done);
    assert_eq!(tasks[0].machine.as_deref(), Some("Mac"));
}

#[test]
fn a_native_subagent_without_a_thread_is_listed_but_cannot_be_opened() {
    let mut s = world(vec![thread("p", "app")]);
    let mut row = task("n1", None, TaskStatus::Working);
    row.native = true;
    load(&mut s, "p", vec![row]);
    let tasks = s.tasks(&ThreadId::new("p"));
    assert_eq!(tasks.len(), 1);
    assert!(tasks[0].native);
    assert_eq!(tasks[0].child, None);
}

#[test]
fn a_task_run_on_another_machine_names_that_machine() {
    let mut s = world(vec![thread("p", "app")]);
    let mut row = task("r1", None, TaskStatus::Working);
    row.remote = Some(RemoteTask {
        environment_id: "yoga".into(),
        thread_id: "far-thread".into(),
        label: Some("Yoga box".into()),
    });
    load(&mut s, "p", vec![row]);
    let tasks = s.tasks(&ThreadId::new("p"));
    assert_eq!(tasks[0].machine.as_deref(), Some("Yoga box"));
}

#[test]
fn a_remote_task_without_a_label_uses_the_known_machine_name() {
    let mut s = world(vec![thread("p", "app")]);
    let mut row = task("r1", None, TaskStatus::Working);
    row.remote = Some(RemoteTask {
        environment_id: "yoga".into(),
        thread_id: "far-thread".into(),
        label: None,
    });
    load(&mut s, "p", vec![row]);
    assert_eq!(
        s.tasks(&ThreadId::new("p"))[0].machine.as_deref(),
        Some("Yoga")
    );
}

/// A world whose two machines list different models under the alias `opus`.
fn world_with_models(threads: Vec<ThreadShell>) -> AppState {
    let mut s = world(threads);
    for (environment, slug, name) in [
        ("mac", "claude-opus-5-6", "Opus 5.6"),
        ("yoga", "claude-opus-5-5", "Opus 5.5"),
    ] {
        s.apply(Update::ProvidersUpdated {
            environment_id: EnvironmentId::new(environment),
            catalog: Catalog::from_wire(&[serde_json::json!({
                "instanceId": "claudeAgent", "driver": "claudeAgent",
                "models": [{"slug": slug, "name": name, "aliases": ["opus"]}]
            })]),
        });
    }
    s
}

fn opus_task(id: &str, child: Option<&str>) -> Task {
    let mut row = task(id, child, TaskStatus::Working);
    row.instance_id = Some("claudeAgent".into());
    row.model = Some("opus".into());
    row
}

#[test]
fn a_task_shows_the_name_its_own_machine_gives_the_model() {
    let mut nested = child("nested", "app", "here");
    nested.model.model = "claude-opus-5-6".into();
    let mut s = world_with_models(vec![
        thread("p", "app"),
        child("here", "app", "p"),
        child("there", "far", "p"),
        nested,
    ]);
    let mut remote = opus_task("remote", None);
    remote.remote = remote_task("remote", "yoga", "far-thread").remote;
    let mut unreachable = opus_task("unreachable", None);
    unreachable.model = Some("claude-opus-5-6".into());
    unreachable.remote = remote_task("unreachable", "devbox", "x").remote;
    let mut unreported = opus_task("unreported", None);
    unreported.model = None;
    load(
        &mut s,
        "p",
        vec![
            opus_task("local", Some("here")),
            opus_task("away", Some("there")),
            opus_task("native", None),
            remote,
            unreachable,
            unreported,
        ],
    );
    let tasks = s.tasks(&ThreadId::new("p"));
    let label = |id: &str| {
        let task = tasks.iter().find(|t| t.id == id).unwrap();
        (task.model.as_deref(), task.model_label.as_deref())
    };
    assert_eq!(label("local"), (Some("opus"), Some("Opus 5.6")));
    assert_eq!(label("away"), (Some("opus"), Some("Opus 5.5")));
    assert_eq!(label("native"), (Some("opus"), Some("Opus 5.6")));
    assert_eq!(label("remote"), (Some("opus"), Some("Opus 5.5")));
    assert_eq!(
        label("unreachable"),
        (Some("claude-opus-5-6"), Some("Claude Opus 5.6")),
        "no list for that machine"
    );
    assert_eq!(label("unreported"), (None, None));
    assert_eq!(label("nested"), (Some("claude-opus-5-6"), Some("Opus 5.6")));
}

#[test]
fn a_thread_shows_the_name_its_own_server_gives_the_model() {
    let mut here = thread("here", "app");
    here.model.model = "opus".into();
    let mut there = thread("there", "far");
    there.model.model = "opus".into();
    let s = world_with_models(vec![here, there]);
    let label = |id: &str| s.thread_model_label(s.thread(&ThreadId::new(id)).unwrap());
    assert_eq!(label("here"), "Opus 5.6");
    assert_eq!(label("there"), "Opus 5.5");
}

#[test]
fn a_transcript_read_from_a_linked_machine_does_not_use_this_machines_models() {
    let mut s = world_with_models(vec![thread("p", "app")]);
    s.go_to(&ThreadId::new("p"));
    let handoff = Handoff {
        from: Vec::new(),
        to: HandoffEndpoint {
            instance_id: "claudeAgent".into(),
            model: Some("opus".into()),
        },
    };
    assert_eq!(
        s.transcript_catalog().handoff_label(&handoff),
        "to Opus 5.6"
    );
    let row = remote_task("r1", "devbox", "far-thread");
    let Some(RemoteOpening::Linked(id)) = open_remote(&mut s, "p", &row) else {
        panic!("expected a linked read");
    };
    s.go_to(&id);
    assert_eq!(s.transcript_catalog().handoff_label(&handoff), "to opus");
}

#[test]
fn a_child_lists_its_own_children() {
    let s = world(vec![
        thread("p", "app"),
        child("c", "app", "p"),
        child("g", "app", "c"),
    ]);
    let tree = s.tasks(&ThreadId::new("p"));
    assert_eq!(
        tree.iter()
            .map(|task| (task.id.as_str(), task.depth, task.child_count))
            .collect::<Vec<_>>(),
        [("c", 0, 1), ("g", 1, 0)]
    );
    let grand = s.tasks(&ThreadId::new("c"));
    assert_eq!(grand.len(), 1);
    assert_eq!(grand[0].child, Some(ThreadId::new("g")));
}

#[test]
fn a_child_knows_its_parent_for_the_way_back() {
    let s = world(vec![thread("p", "app"), child("c", "app", "p")]);
    assert_eq!(
        s.task_parent(&ThreadId::new("c")).map(|p| p.id.clone()),
        Some(ThreadId::new("p"))
    );
    assert!(s.task_parent(&ThreadId::new("p")).is_none());
}

#[test]
fn a_task_delegated_from_a_known_thread_goes_back_to_it() {
    let mut remote = thread("far", "far");
    remote.lineage.delegated_from = Some(DelegatedFrom {
        environment_id: EnvironmentId::new("mac"),
        thread_id: ThreadId::new("p"),
        title: "Parent".into(),
    });
    let s = world(vec![thread("p", "app"), remote]);
    assert_eq!(
        s.task_parent(&ThreadId::new("far")).map(|p| p.id.clone()),
        Some(ThreadId::new("p"))
    );
    // Tasks the parent delegated to another machine show up in its list.
    let tasks = s.tasks(&ThreadId::new("p"));
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].child, Some(ThreadId::new("far")));
    assert_eq!(tasks[0].machine.as_deref(), Some("Yoga"));
}

#[test]
fn removing_a_thread_forgets_its_tasks() {
    let mut s = world(vec![thread("p", "app")]);
    load(&mut s, "p", vec![task("n1", None, TaskStatus::Working)]);
    s.apply(Update::ThreadRemoved(ThreadId::new("p")));
    assert!(s.tasks(&ThreadId::new("p")).is_empty());
}

#[test]
fn the_listed_ancestor_of_a_task_is_the_thread_that_started_it() {
    let s = world(vec![
        thread("p", "app"),
        child("c", "app", "p"),
        child("g", "app", "c"),
    ]);
    assert_eq!(s.listed_ancestor(&ThreadId::new("g")), ThreadId::new("p"));
    assert_eq!(s.listed_ancestor(&ThreadId::new("p")), ThreadId::new("p"));
}

#[test]
fn a_broken_chain_resolves_to_the_thread_itself() {
    let s = world(vec![child("c", "app", "gone")]);
    assert_eq!(s.listed_ancestor(&ThreadId::new("c")), ThreadId::new("c"));
}

#[test]
fn a_task_stopped_by_hand_is_cancelled_not_working() {
    let mut stopped = child("c", "app", "p");
    stopped.session = Some(SessionStatus::Interrupted);
    let s = world(vec![thread("p", "app"), stopped]);
    assert_eq!(
        s.tasks(&ThreadId::new("p"))[0].status,
        TaskStatus::Cancelled
    );
}

#[test]
fn a_new_snapshot_forgets_the_tasks_of_threads_that_are_gone() {
    let mut s = world(vec![thread("p", "app"), thread("q", "app")]);
    load(&mut s, "p", vec![task("n1", None, TaskStatus::Working)]);
    load(&mut s, "q", vec![task("n2", None, TaskStatus::Working)]);
    s.apply(Update::Snapshot(Snapshot {
        environments: s.environments().to_vec(),
        projects: vec![project("app", "mac")],
        threads: vec![thread("p", "app")],
        ..Default::default()
    }));
    assert_eq!(s.tasks(&ThreadId::new("p")).len(), 1);
    assert!(s.tasks(&ThreadId::new("q")).is_empty());
}

#[test]
fn archiving_a_task_you_are_in_leaves_you_on_the_thread_that_started_it() {
    let mut s = world(vec![thread("p", "app"), child("c", "app", "p")]);
    s.go_to(&ThreadId::new("c"));
    s.archive(&ThreadId::new("c"));
    assert_eq!(s.selected(), Some(&ThreadId::new("p")));
}

#[test]
fn the_palette_does_not_list_tasks() {
    let s = world(vec![thread("p", "app"), child("c", "app", "p")]);
    let items = s.palette_items(&|_| String::new());
    let titles: Vec<_> = items.iter().map(|i| i.title.as_str()).collect();
    assert!(titles.contains(&"p"));
    assert!(!titles.contains(&"c"));
}

#[test]
fn opening_a_project_again_opens_its_latest_listed_thread_not_a_task() {
    let mut newer_task = child("c", "app", "p");
    newer_task.updated_at = t(50);
    let mut s = world(vec![thread("p", "app"), newer_task]);
    s.add_folder(&EnvironmentId::new("mac"), "/src/app")
        .unwrap();
    assert_eq!(s.selected(), Some(&ThreadId::new("p")));
}

// ---- a task on another machine, opened through the link ---------------------------------------

fn remote_task(id: &str, environment: &str, thread: &str) -> Task {
    let mut row = task(id, None, TaskStatus::Working);
    row.title = "Run the benchmarks".into();
    row.remote = Some(RemoteTask {
        environment_id: environment.into(),
        thread_id: thread.into(),
        label: Some("Devbox".into()),
    });
    row
}

fn open_remote(s: &mut AppState, parent: &str, row: &Task) -> Option<RemoteOpening> {
    s.open_remote_task(
        &ThreadId::new(parent),
        row.remote.as_ref().unwrap(),
        &row.title,
    )
}

#[test]
fn a_task_on_a_machine_this_client_is_not_connected_to_opens_as_a_read_through_the_parents_machine()
{
    let mut s = world(vec![thread("p", "app")]);
    let row = remote_task("r1", "devbox", "far-thread");
    load(&mut s, "p", vec![row.clone()]);

    let Some(RemoteOpening::Linked(id)) = open_remote(&mut s, "p", &row) else {
        panic!("expected a linked read");
    };
    assert_eq!(
        id,
        linked_thread_id(&EnvironmentId::new("mac"), "devbox", "far-thread")
    );
    // The backend is told where to read it from: the parent's machine holds the link.
    assert_eq!(
        s.take_attachment_loads(),
        vec![Command::OpenLinkedThread {
            id: id.clone(),
            via: EnvironmentId::new("mac"),
            environment_id: "devbox".into(),
            thread_id: ThreadId::new("far-thread"),
        }]
    );

    // It can be selected like a thread: a child of the one that delegated it, never listed, and
    // the task's row is still the only one for it.
    s.go_to(&id);
    assert_eq!(s.selected(), Some(&id));
    let shell = s.thread(&id).unwrap();
    assert_eq!(shell.title, "Run the benchmarks");
    assert!(!s.is_listed(shell));
    assert_eq!(s.task_parent(&id).map(|p| p.id.as_str()), Some("p"));
    assert_eq!(s.listed_ancestor(&id), ThreadId::new("p"));
    assert_eq!(
        s.tasks(&ThreadId::new("p")).len(),
        1,
        "no second row for the read"
    );
    // The server has no record of it: nobody tells it the thread was opened.
    assert_eq!(s.pending_visit(t(1)), None);
}

#[test]
fn a_task_on_a_machine_this_client_is_connected_to_opens_in_place() {
    // The client holds the far machine's thread itself: its own connection always wins.
    let mut s = world(vec![thread("p", "app"), thread("far-thread", "far")]);
    let row = remote_task("r1", "yoga", "far-thread");
    load(&mut s, "p", vec![row.clone()]);
    assert_eq!(
        open_remote(&mut s, "p", &row),
        Some(RemoteOpening::Direct(ThreadId::new("far-thread")))
    );
    assert!(
        s.take_attachment_loads().is_empty(),
        "nothing to read over a link"
    );
}

#[test]
fn opening_the_same_task_again_finds_the_same_read_and_asks_the_backend_again() {
    let mut s = world(vec![thread("p", "app")]);
    let row = remote_task("r1", "devbox", "far-thread");
    let first = open_remote(&mut s, "p", &row);
    s.take_attachment_loads();
    assert_eq!(open_remote(&mut s, "p", &row), first);
    assert_eq!(
        s.take_attachment_loads().len(),
        1,
        "harmless, and needed after another thread was shown"
    );
    assert_eq!(s.threads.values().filter(|t| s.is_linked(&t.id)).count(), 1);
}

#[test]
fn a_task_whose_delegating_thread_is_unknown_cannot_be_opened() {
    let mut s = world(vec![]);
    let row = remote_task("r1", "devbox", "far-thread");
    assert_eq!(open_remote(&mut s, "gone", &row), None);
    assert!(s.take_attachment_loads().is_empty());
}

fn read(error: Option<kiln_client::linked::ReadError>, loaded: bool, working: bool) -> LinkedRead {
    LinkedRead {
        live: error.is_none() && loaded,
        error,
        working,
        title: loaded.then(|| "Benchmarks on the devbox".to_owned()),
        more_history: loaded,
        history: LinkedHistory::Idle,
        loaded,
    }
}

fn unreachable_error() -> kiln_client::linked::ReadError {
    kiln_client::linked::ReadError {
        reason: kiln_client::linked::ReadFailure::Unreachable,
        label: Some("Devbox".into()),
        message: "Devbox did not answer.".into(),
    }
}

fn opened_read(s: &mut AppState) -> ThreadId {
    let row = remote_task("r1", "devbox", "far-thread");
    let Some(RemoteOpening::Linked(id)) = open_remote(s, "p", &row) else {
        panic!("expected a linked read");
    };
    id
}

#[test]
fn the_read_names_both_machines_and_says_when_the_thread_is_working() {
    let mut s = world(vec![thread("p", "app")]);
    let id = opened_read(&mut s);
    assert_eq!(
        s.linked_status_line(&id).as_deref(),
        Some("On Devbox via Mac")
    );
    assert!(s.linked_unread(&id));

    s.apply(Update::LinkedRead {
        thread_id: id.clone(),
        read: read(None, true, true),
    });
    assert_eq!(
        s.linked_status_line(&id).as_deref(),
        Some("On Devbox via Mac · Working")
    );
    assert!(!s.linked_unread(&id));
    // The thread's own title replaces the task's once read, as T3 retitles the tab.
    assert_eq!(s.thread(&id).unwrap().title, "Benchmarks on the devbox");
    assert_eq!(s.thread_status(&id), Some(ThreadStatus::Running));

    s.apply(Update::LinkedRead {
        thread_id: id.clone(),
        read: read(None, true, false),
    });
    assert_eq!(s.thread_status(&id), Some(ThreadStatus::Idle));
}

#[test]
fn a_failed_read_says_why_offers_to_try_again_and_keeps_what_was_read() {
    let mut s = world(vec![thread("p", "app")]);
    let id = opened_read(&mut s);
    s.apply(Update::LinkedRead {
        thread_id: id.clone(),
        read: read(Some(unreachable_error()), false, false),
    });
    let failure = s.linked_failure(&id).unwrap();
    assert_eq!(failure.title, "Devbox is not answering Mac");
    assert!(failure.retryable);
    assert_eq!(
        s.retry_linked(&id),
        Some(Command::RetryLinkedThread { id: id.clone() })
    );
    assert!(s.linked_unread(&id), "nothing to show but the failure");

    // Later the thread was read, then the machine stopped answering: the read stays.
    s.apply(Update::LinkedRead {
        thread_id: id.clone(),
        read: read(Some(unreachable_error()), true, true),
    });
    assert!(!s.linked_unread(&id));
    assert!(s.linked_failure(&id).is_some());

    // A thread deleted over there cannot be asked for again.
    s.apply(Update::LinkedRead {
        thread_id: id.clone(),
        read: read(
            Some(kiln_client::linked::ReadError {
                reason: kiln_client::linked::ReadFailure::ThreadNotFound,
                label: Some("Devbox".into()),
                message: "That thread is no longer on Devbox.".into(),
            }),
            false,
            false,
        ),
    });
    assert_eq!(s.retry_linked(&id), None);
    assert_eq!(
        s.linked_failure(&id).unwrap().title,
        "This thread is no longer on Devbox"
    );
}

#[test]
fn earlier_turns_load_one_page_at_a_time() {
    let mut s = world(vec![thread("p", "app")]);
    let id = opened_read(&mut s);
    assert_eq!(s.load_earlier_linked(&id), None, "nothing read yet");
    s.apply(Update::LinkedRead {
        thread_id: id.clone(),
        read: read(None, true, false),
    });
    assert_eq!(
        s.load_earlier_linked(&id),
        Some(Command::LoadEarlierLinked { id: id.clone() })
    );
    let mut loading = read(None, true, false);
    loading.history = LinkedHistory::Loading;
    s.apply(Update::LinkedRead {
        thread_id: id.clone(),
        read: loading,
    });
    assert_eq!(s.load_earlier_linked(&id), None, "one page at a time");
    let mut whole = read(None, true, false);
    whole.more_history = false;
    s.apply(Update::LinkedRead {
        thread_id: id.clone(),
        read: whole,
    });
    assert_eq!(s.load_earlier_linked(&id), None, "the whole thread is held");
}

#[test]
fn a_new_snapshot_keeps_the_reads_and_losing_the_machine_drops_them() {
    let mut s = world(vec![thread("p", "app")]);
    let id = opened_read(&mut s);
    s.go_to(&id);
    s.apply(Update::Snapshot(Snapshot {
        environments: s.environments().to_vec(),
        projects: vec![project("app", "mac")],
        threads: vec![thread("p", "app")],
        ..Default::default()
    }));
    assert!(s.thread(&id).is_some(), "the read is this client's own");
    assert_eq!(s.selected(), Some(&id));

    s.apply(Update::EnvironmentRemoved(EnvironmentId::new("mac")));
    assert!(s.thread(&id).is_none());
    assert!(!s.is_linked(&id));
    assert_eq!(s.selected(), None);
}

// ---- a native subagent's detail -----------------------------------------------------------------

fn native_with_detail() -> Task {
    let mut row = task("n1", None, TaskStatus::Working);
    row.native = true;
    row.title = "Explore the sidebar".into();
    row.detail = Some(TaskDetail {
        prompt: "Find every caller of the sidebar builder.".into(),
        progress: Some("Searching the workspace".into()),
        result: None,
    });
    row
}

#[test]
fn a_native_subagent_opens_to_its_detail_and_goes_back_to_the_list() {
    let mut s = world(vec![thread("p", "app")]);
    load(&mut s, "p", vec![native_with_detail()]);
    let p = ThreadId::new("p");
    assert!(s.task_detail(&p).is_none());

    s.open_task_detail(&p, "n1");
    let open = s.task_detail(&p).expect("its detail is open");
    assert_eq!(open.title, "Explore the sidebar");
    assert_eq!(
        open.detail.as_ref().unwrap().prompt,
        "Find every caller of the sidebar builder."
    );

    s.close_task_detail(&p);
    assert!(s.task_detail(&p).is_none());
}

#[test]
fn a_detail_pane_whose_task_is_gone_shows_nothing() {
    let mut s = world(vec![thread("p", "app")]);
    load(&mut s, "p", vec![native_with_detail()]);
    let p = ThreadId::new("p");
    s.open_task_detail(&p, "n1");
    load(&mut s, "p", vec![]);
    assert!(s.task_detail(&p).is_none());
}

#[test]
fn titles_read_as_t3_titles_them() {
    assert_eq!(display_title("Subagent: Fix the tests"), "Fix the tests");
    assert_eq!(display_title("subagent:review"), "review");
    assert_eq!(display_title("/root/agents/code_reviewer"), "Code Reviewer");
    assert_eq!(display_title("/root/explore/"), "Explore");
    assert_eq!(display_title("Plain title"), "Plain title");
    assert_eq!(display_title("/root/"), "/root/");
}

#[test]
fn the_preview_is_one_line_of_progress_while_going_and_of_the_result_when_done() {
    let both = (Some("The answer\n\nis   here"), Some("working on it"));
    assert_eq!(
        detail_preview(TaskStatus::Working, both.0, both.1).as_deref(),
        Some("working on it")
    );
    assert_eq!(
        detail_preview(TaskStatus::Done, both.0, both.1).as_deref(),
        Some("The answer is here")
    );
    // Either stands in for the other.
    assert_eq!(
        detail_preview(TaskStatus::Working, Some("done"), None).as_deref(),
        Some("done")
    );
    assert_eq!(detail_preview(TaskStatus::Done, Some("  \n"), None), None);
    let long = "word ".repeat(100);
    let preview = detail_preview(TaskStatus::Done, Some(&long), None).unwrap();
    assert!(preview.ends_with('…'));
    assert_eq!(preview.chars().count(), 280);
}

#[test]
fn elapsed_time_runs_until_the_task_ended() {
    let mut row = native_with_detail();
    row.started_at = Some(t(0));
    assert_eq!(
        elapsed_label(&row, t(0) + chrono::Duration::seconds(45)).as_deref(),
        Some("45s")
    );
    assert_eq!(elapsed_label(&row, t(3)).as_deref(), Some("3m"));
    assert_eq!(elapsed_label(&row, t(65)).as_deref(), Some("1h 5m"));
    assert_eq!(elapsed_label(&row, t(605)).as_deref(), Some("10h"));
    row.status = TaskStatus::Done;
    row.tree.completed_at = Some(t(2));
    assert_eq!(
        elapsed_label(&row, t(30)).as_deref(),
        Some("2m"),
        "stops at its end"
    );
}

#[test]
fn local_and_remote_follow_ups_collapse_into_one_row_per_thread() {
    let mut s = world(vec![thread("p", "app"), child("c-html", "app", "p")]);
    let mut first = task("n-html", Some("c-html"), TaskStatus::Failed);
    first.title = "HTML1".into();
    first.started_at = Some(t(1));
    let mut again = task("n-html-send", Some("c-html"), TaskStatus::Done);
    again.title = "HTML1".into();
    again.started_at = Some(t(5));
    let mut remote_first = task("n-prov", None, TaskStatus::Failed);
    remote_first.remote = Some(RemoteTask {
        environment_id: "yoga".into(),
        thread_id: "far-1".into(),
        label: Some("Yoga".into()),
    });
    remote_first.started_at = Some(t(2));
    let mut remote_again = remote_first.clone();
    remote_again.id = "n-prov-send".into();
    remote_again.status = TaskStatus::Working;
    remote_again.started_at = Some(t(6));
    let other = task("n-other", Some("c-other"), TaskStatus::Done);
    load(
        &mut s,
        "p",
        vec![first, again, remote_first, remote_again, other],
    );

    let tasks = s.tasks(&ThreadId::new("p"));
    assert_eq!(
        tasks
            .iter()
            .map(|task| (task.id.as_str(), task.status))
            .collect::<Vec<_>>(),
        [
            ("n-prov-send", TaskStatus::Working),
            ("n-html-send", TaskStatus::Done),
            ("n-other", TaskStatus::Done)
        ]
    );
}

#[test]
fn nested_native_rows_attach_to_the_launcher_node_of_a_shell_child() {
    let mut launcher = child("shell", "app", "p");
    launcher.title = "Subagent: /root/kiln/review_code".into();
    launcher.lineage.launcher_node = Some("node-launcher".into());
    launcher.activity.run_completed_at = Some(t(1));
    let mut s = world(vec![thread("p", "app"), launcher]);
    let mut nested = task("nested", None, TaskStatus::Waiting);
    nested.native = true;
    nested.tree.parent_node = Some("node-launcher".into());
    let mut newer = task("newer", None, TaskStatus::Done);
    newer.tree.updated_at = Some(t(8));
    load(&mut s, "p", vec![newer, nested]);
    let rows = s.tasks(&ThreadId::new("p"));
    assert_eq!(
        rows.iter()
            .map(|row| (row.id.as_str(), row.depth, row.child_count))
            .collect::<Vec<_>>(),
        [("shell", 0, 1), ("nested", 1, 0), ("newer", 0, 0)],
    );
    assert_eq!(rows[0].title, "Review Code");
    assert_eq!(summarize_tasks(&rows), "1 working · 2 done · 3 subagents");
}

#[test]
fn rolled_back_rows_and_their_shell_branches_are_excluded() {
    let mut hidden = child("hidden", "app", "p");
    hidden.archived = true;
    let mut side = child("side", "app", "p");
    side.lineage.side_chat = true;
    let mut s = world(vec![
        thread("p", "app"),
        child("reverted", "app", "p"),
        child("nested", "app", "reverted"),
        hidden,
        side,
    ]);
    let mut reverted = task("rolled-back", Some("reverted"), TaskStatus::Working);
    reverted.tree.rolled_back = true;
    load(
        &mut s,
        "p",
        vec![reverted.clone(), task("a", None, TaskStatus::Failed)],
    );
    let rows = s.tasks(&ThreadId::new("p"));
    assert_eq!(titles(&rows), ["task a"]);
    assert_eq!(summarize_tasks(&rows), "1 failed · 1 subagent");

    load(
        &mut s,
        "p",
        vec![reverted, task("kept", Some("reverted"), TaskStatus::Done)],
    );
    let rows = s.tasks(&ThreadId::new("p"));
    assert_eq!(
        rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        ["kept", "nested"]
    );
}

#[test]
fn a_removed_child_stays_hidden_until_its_shell_returns() {
    let child = child("c", "app", "p");
    let mut s = world(vec![thread("p", "app"), child.clone()]);
    let parent = ThreadId::new("p");
    load(&mut s, "p", vec![task("row", Some("c"), TaskStatus::Done)]);
    assert_eq!(s.tasks(&parent).len(), 1);
    s.apply(Update::ThreadRemoved(child.id.clone()));
    assert!(s.tasks(&parent).is_empty());
    s.apply(Update::ThreadUpserted(child));
    assert_eq!(s.tasks(&parent).len(), 1);
}

#[test]
fn a_queued_follow_up_does_not_inherit_the_last_runs_elapsed_time() {
    let mut shell = child("child", "app", "p");
    shell.activity.subagent_status = Some(TaskStatus::Queued);
    shell.activity.run_started_at = Some(t(1));
    shell.activity.run_completed_at = Some(t(3));
    let s = world(vec![thread("p", "app"), shell]);
    let rows = s.tasks(&ThreadId::new("p"));
    assert_eq!(rows[0].status_label(), "Queued");
    assert_eq!(elapsed_label(&rows[0], t(5)), None);
}

/// The counts must say what the full list says.
fn assert_counts_match(s: &AppState, parent: &str) -> TaskCounts {
    let parent = ThreadId::new(parent);
    let tasks = s.tasks(&parent);
    let counts = s.task_counts(&parent);
    assert_eq!(
        counts,
        TaskCounts {
            total: tasks.len(),
            active: tasks.iter().filter(|t| t.status.is_active()).count(),
        },
        "counts for {parent:?}"
    );
    assert_eq!(s.active_task_count(&parent), counts.active);
    counts
}

fn counts(total: usize, active: usize) -> TaskCounts {
    TaskCounts { total, active }
}

#[test]
fn counts_follow_the_list_across_upserts_and_removals() {
    let mut running = child("c1", "app", "p");
    running.session = Some(SessionStatus::Running);
    let mut done = child("c2", "app", "p");
    done.session = Some(SessionStatus::Ready);
    done.activity.run_completed_at = Some(t(5));
    let mut s = world(vec![
        thread("p", "app"),
        running,
        done,
        child("g", "app", "c1"),
    ]);
    assert_eq!(assert_counts_match(&s, "p"), counts(3, 2));
    assert_eq!(assert_counts_match(&s, "c1"), counts(1, 1));

    // A projection row for one child, and a native subagent without a thread.
    let mut native = task("n2", None, TaskStatus::Waiting);
    native.native = true;
    load(
        &mut s,
        "p",
        vec![task("n1", Some("c1"), TaskStatus::Done), native],
    );
    assert_eq!(assert_counts_match(&s, "p"), counts(4, 2));

    let mut waiting = child("c3", "app", "p");
    waiting.has_pending_approval = true;
    s.apply(Update::ThreadUpserted(waiting));
    assert_eq!(assert_counts_match(&s, "p"), counts(5, 3));

    s.apply(Update::ThreadRemoved(ThreadId::new("c3")));
    s.apply(Update::ThreadRemoved(ThreadId::new("c2")));
    assert_eq!(assert_counts_match(&s, "p"), counts(3, 2));
    // Its projection rows go with the parent; the child still running under it stays.
    s.apply(Update::ThreadRemoved(ThreadId::new("p")));
    assert_eq!(assert_counts_match(&s, "p"), counts(2, 2));
}

#[test]
fn counts_include_delegated_children_only_from_the_parents_machine() {
    let delegated = |id: &str, env: &str| {
        let mut shell = thread(id, "far");
        shell.session = Some(SessionStatus::Running);
        shell.lineage.delegated_from = Some(DelegatedFrom {
            environment_id: EnvironmentId::new(env),
            thread_id: ThreadId::new("p"),
            title: "Parent".into(),
        });
        shell
    };
    let s = world(vec![
        thread("p", "app"),
        delegated("far1", "mac"),
        delegated("far2", "elsewhere"),
    ]);
    assert_eq!(assert_counts_match(&s, "p"), counts(1, 1));
}

#[test]
fn counts_leave_out_linked_reads() {
    let mut s = world(vec![thread("p", "app")]);
    let id = opened_read(&mut s);
    s.apply(Update::LinkedRead {
        thread_id: id,
        read: read(None, true, true),
    });
    // The read is a working subagent shell of `p`, yet not one of its tasks.
    assert_eq!(assert_counts_match(&s, "p"), counts(0, 0));
}

#[test]
fn going_to_a_linked_thread_and_back_reports_the_first_thread_as_opened_again() {
    let mut s = world(vec![thread("p", "app")]);
    let row = remote_task("r1", "yoga", "far-thread");
    load(&mut s, "p", vec![row.clone()]);
    let Some(RemoteOpening::Linked(id)) = open_remote(&mut s, "p", &row) else {
        panic!("read over the link");
    };
    assert!(s.visit_of(&ThreadId::new("p"), t(1)).is_some());
    assert_eq!(s.visit_of(&id, t(2)), None);
    assert!(matches!(
        s.visit_of(&ThreadId::new("p"), t(3)),
        Some(Command::VisitThread { opened: true, .. })
    ));
}

// ---- child requests (#169) ----

/// A delegated child that is running and waits on the user.
fn asking(id: &str, parent: &str, is_question: bool) -> ThreadShell {
    let mut shell = child(id, "app", parent);
    shell.activity.run_active = true;
    shell.activity.pending_request = Some(PendingRequest {
        is_question,
        created_at: t(1),
    });
    shell
}

fn selected_world(threads: Vec<ThreadShell>) -> AppState {
    let mut s = world(threads);
    let _ = s.select(&ThreadId::new("parent"), t(0));
    s
}

fn approval(request: &str, min: i64) -> Arc<TranscriptItem> {
    Arc::new(TranscriptItem {
        id: ItemId::new(format!("item-{request}")),
        created_at: t(min),
        turn: TurnRef::default(),
        kind: ItemKind::Approval {
            request_id: RequestId::new(request),
            summary: "Run a command".into(),
            detail: "rm -rf build".into(),
            app_name: None,
            options: Vec::new(),
            state: ApprovalState::Pending,
            unanswerable: None,
            by_subagent: false,
        },
    })
}

fn blocking_question(request: &str, by_message: bool) -> Arc<TranscriptItem> {
    Arc::new(TranscriptItem {
        id: ItemId::new(format!("item-{request}")),
        created_at: t(2),
        turn: TurnRef::default(),
        kind: ItemKind::Question {
            request_id: RequestId::new(request),
            questions: vec![Question {
                id: "q".into(),
                header: "Colour".into(),
                question: "Which colour?".into(),
                options: vec![QuestionOption {
                    label: "Red".into(),
                    description: String::new(),
                    value: None,
                }],
                multi_select: false,
                allow_custom_answer: Some(true),
                initial_answer: None,
                required: None,
            }],
            state: QuestionState::Pending,
            answers: Vec::new(),
            by_message,
            unanswerable: None,
            by_subagent: false,
        },
    })
}

fn requests_of(s: &mut AppState, thread: &str, items: Vec<Arc<TranscriptItem>>) {
    s.apply(Update::RequestsLoaded {
        thread_id: ThreadId::new(thread),
        items,
    });
}

fn shown(s: &AppState) -> Vec<(String, String)> {
    s.child_requests()
        .iter()
        .map(|r| (r.title.clone(), r.item.id.as_str().to_owned()))
        .collect()
}

fn watched(s: &AppState) -> Vec<String> {
    let mut ids: Vec<_> = s
        .child_request_threads()
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect();
    ids.sort();
    ids
}

#[test]
fn only_waiting_descendants_of_the_open_thread_are_watched() {
    let mut idle = child("idle", "app", "parent");
    idle.activity.run_active = true;
    let mut over = asking("over", "parent", false);
    over.activity.run_active = false;
    let mut native = asking("native", "parent", false);
    native.lineage.provider_created = true;
    let mut side = asking("side", "parent", true);
    side.lineage.subagent = false;
    side.lineage.side_chat = true;
    side.activity.run_active = false;
    let s = selected_world(vec![
        thread("parent", "app"),
        thread("other", "app"),
        asking("kid", "parent", false),
        asking("grandkid", "kid", true),
        asking("elsewhere", "other", false),
        idle,
        over,
        native,
        side,
    ]);
    assert_eq!(watched(&s), ["grandkid", "kid", "side"]);
}

#[test]
fn a_task_delegated_to_a_linked_machine_is_watched() {
    let mut remote = asking("remote", "parent", false);
    remote.project_id = ProjectId::new("far");
    remote.lineage = Lineage {
        delegated_from: Some(DelegatedFrom {
            environment_id: EnvironmentId::new("mac"),
            thread_id: ThreadId::new("parent"),
            title: String::new(),
        }),
        ..Default::default()
    };
    let s = selected_world(vec![thread("parent", "app"), remote]);
    assert_eq!(watched(&s), ["remote"]);
}

#[test]
fn a_childs_approval_is_answered_on_the_child() {
    let mut s = selected_world(vec![
        thread("parent", "app"),
        asking("kid", "parent", false),
    ]);
    requests_of(&mut s, "kid", vec![approval("r1", 1)]);
    assert_eq!(shown(&s), [("kid".to_owned(), "item-r1".to_owned())]);
    assert!(s.pending_approval().is_none(), "it is not the parent's own");

    let command = s.respond_to_approval(&RequestId::new("r1"), ApprovalDecision::Approve);
    assert_eq!(
        command,
        Some(Command::RespondToApproval {
            thread_id: ThreadId::new("kid"),
            request_id: RequestId::new("r1"),
            decision: ApprovalDecision::Approve,
        })
    );
    assert!(shown(&s).is_empty());
}

#[test]
fn a_childs_question_is_answered_on_the_child() {
    let mut s = selected_world(vec![thread("parent", "app"), asking("kid", "parent", true)]);
    requests_of(
        &mut s,
        "kid",
        vec![
            blocking_question("chat", true),
            blocking_question("r2", false),
        ],
    );
    // A question answered by an ordinary message stays in the child's transcript.
    assert_eq!(shown(&s), [("kid".to_owned(), "item-r2".to_owned())]);
    assert!(
        s.pending_question().is_none(),
        "the composer stays the user's"
    );

    let request = RequestId::new("r2");
    s.toggle_question_option(&request, "q", "Red");
    assert!(s.question_ready(&request));
    let Some(Command::RespondToQuestion {
        thread_id,
        request_id,
        answers,
    }) = s.submit_question(&request)
    else {
        panic!("no answer");
    };
    assert_eq!((thread_id.as_str(), request_id.as_str()), ("kid", "r2"));
    assert_eq!(answers.len(), 1);
    assert!(shown(&s).is_empty());
}

#[test]
fn a_childs_request_goes_when_it_resolves_or_expires() {
    let mut s = selected_world(vec![
        thread("parent", "app"),
        asking("kid", "parent", false),
    ]);
    requests_of(&mut s, "kid", vec![approval("r1", 1)]);
    let mut done = child("kid", "app", "parent");
    done.activity.run_active = true;
    s.apply(Update::ThreadUpserted(done));
    assert!(watched(&s).is_empty());
    assert!(shown(&s).is_empty());
}

#[test]
fn child_requests_are_oldest_first_and_named_for_their_child() {
    let mut s = selected_world(vec![
        thread("parent", "app"),
        asking("a", "parent", false),
        asking("b", "parent", false),
    ]);
    requests_of(&mut s, "a", vec![approval("late", 5)]);
    requests_of(&mut s, "b", vec![approval("early", 3)]);
    assert_eq!(
        shown(&s),
        [
            ("b".to_owned(), "item-early".to_owned()),
            ("a".to_owned(), "item-late".to_owned())
        ]
    );
}
