use chrono::{DateTime, TimeZone, Utc};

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
        model: Some("gpt-5.5-codex".into()),
        status,
        native: false,
        machine: None,
        remote: None,
        started_at: Some(t(1)),
        summary: None,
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
    assert_eq!(
        titles(&s.tasks(&ThreadId::new("p"))),
        ["task b", "task c", "task a"]
    );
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
    assert_eq!(tasks[0].title, "Review");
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

#[test]
fn a_child_lists_its_own_children() {
    let s = world(vec![
        thread("p", "app"),
        child("c", "app", "p"),
        child("g", "app", "c"),
    ]);
    assert_eq!(s.tasks(&ThreadId::new("p")).len(), 1);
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
    s.select(&ThreadId::new("c"));
    s.archive_thread(&ThreadId::new("c"));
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
    s.add_project(&EnvironmentId::new("mac"), "/src/app")
        .unwrap();
    assert_eq!(s.selected(), Some(&ThreadId::new("p")));
}
