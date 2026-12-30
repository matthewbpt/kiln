use chrono::{TimeZone, Utc};

use crate::model::*;

fn env(id: &str) -> Environment {
    Environment {
        id: EnvironmentId::new(id),
        label: id.to_string(),
        kind: EnvironmentKind::Remote,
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

fn thread(id: &str, title: &str, project: &str) -> ThreadShell {
    let at = Utc.timestamp_opt(1_790_000_000, 0).unwrap();
    ThreadShell {
        id: ThreadId::new(id),
        project_id: ProjectId::new(project),
        title: title.to_string(),
        session: None,
        has_pending_approval: false,
        last_error: None,
        created_at: at,
        updated_at: at,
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

fn hit(environment: &str, thread: &str, message: &str, snippet: &str) -> search::SearchHit {
    search::SearchHit {
        environment_id: EnvironmentId::new(environment),
        thread_id: ThreadId::new(thread),
        message_id: Some(message.into()),
        from_user: true,
        snippet: snippet.into(),
        created_at: Some("2026-12-01T10:00:00.000Z".into()),
        quality: Some(1.0),
        hits: Some(1),
    }
}

fn world() -> AppState {
    let mut s = AppState::default();
    s.apply(Update::Snapshot(Snapshot {
        environments: vec![env("mac"), env("yoga")],
        projects: vec![project("app", "mac"), project("notes", "yoga")],
        threads: vec![
            thread("t-mac", "Polish the shell", "app"),
            thread("t-yoga", "Plan the offsite", "notes"),
            thread("t-title", "Sidebar overflow", "app"),
        ],
        ..Default::default()
    }));
    s
}

fn answer(s: &mut AppState, query: &str, environment: &str, hits: Vec<search::SearchHit>) {
    s.apply(Update::ThreadsSearched {
        query: query.into(),
        environment_id: EnvironmentId::new(environment),
        result: Ok(hits),
    });
}

#[test]
fn a_search_asks_every_connected_environment_once() {
    let mut s = world();
    let Some(Command::SearchThreads {
        query,
        environment_ids,
    }) = s.start_thread_search("  sidebar ")
    else {
        panic!("expected a search");
    };
    assert_eq!(query, "sidebar");
    assert_eq!(environment_ids.len(), 2);
    assert!(s.thread_search_pending());
    assert_eq!(
        s.start_thread_search("sidebar"),
        None,
        "the same query is not asked twice"
    );
}

#[test]
fn a_query_with_no_word_of_three_letters_asks_nothing_and_clears_the_rows() {
    let mut s = world();
    s.start_thread_search("sidebar");
    answer(
        &mut s,
        "sidebar",
        "mac",
        vec![hit("mac", "t-mac", "m1", "the sidebar")],
    );
    assert_eq!(s.start_thread_search("si"), None);
    assert!(s.message_rows("si", Utc::now()).is_empty());
    assert!(!s.thread_search_pending());
}

#[test]
fn rows_merge_the_answers_of_all_environments_and_skip_titled_threads() {
    let mut s = world();
    s.start_thread_search("sidebar");
    answer(
        &mut s,
        "sidebar",
        "mac",
        vec![
            hit("mac", "t-mac", "m1", "fix the sidebar"),
            // Its title matches too, so the thread list already shows it.
            hit("mac", "t-title", "m3", "the sidebar again"),
        ],
    );
    assert!(s.thread_search_pending(), "yoga has not answered");
    answer(
        &mut s,
        "sidebar",
        "yoga",
        vec![hit("yoga", "t-yoga", "m2", "no sidebar at the offsite")],
    );
    assert!(!s.thread_search_pending());
    let rows = s.message_rows("sidebar", Utc::now());
    let threads: Vec<_> = rows.iter().map(|r| r.thread_id.as_str()).collect();
    assert_eq!(threads.len(), 2);
    assert!(threads.contains(&"t-mac") && threads.contains(&"t-yoga"));
    assert!(rows[0].subtitle.contains('·'));
}

#[test]
fn an_answer_for_an_older_query_is_ignored() {
    let mut s = world();
    s.start_thread_search("sidebar");
    s.start_thread_search("sidebars");
    answer(
        &mut s,
        "sidebar",
        "mac",
        vec![hit("mac", "t-mac", "m1", "sidebar")],
    );
    assert!(s.message_rows("sidebars", Utc::now()).is_empty());
}

#[test]
fn a_failure_is_reported_only_when_every_environment_failed() {
    let mut s = world();
    s.start_thread_search("sidebar");
    s.apply(Update::ThreadsSearched {
        query: "sidebar".into(),
        environment_id: EnvironmentId::new("mac"),
        result: Err("offline".into()),
    });
    assert!(s.thread_search_failed());
    answer(&mut s, "sidebar", "yoga", vec![]);
    assert!(!s.thread_search_failed());
}

#[test]
fn opening_a_row_selects_the_thread_targets_the_message_and_sends_the_pick_with_the_visit() {
    let mut s = world();
    s.start_thread_search("fix sidebar");
    answer(
        &mut s,
        "fix sidebar",
        "mac",
        vec![hit("mac", "t-mac", "m1", "please Fix  Sidebar now")],
    );
    let rows = s.message_rows("fix sidebar", Utc::now());
    let moved = s.open_message_hit(&rows[0], Utc::now());
    assert_eq!(s.selected(), Some(&ThreadId::new("t-mac")));
    let target = s.find_target().expect("a target");
    assert_eq!(target.message_id.as_deref(), Some("m1"));
    assert_eq!(target.query, "Fix  Sidebar");
    assert!(matches!(
        moved.follow_ups.first(),
        Some(Command::VisitThread { opened: true, search_query: Some(q), .. }) if q == "fix sidebar"
    ));
    // Another thread drops the target.
    s.go_to(&ThreadId::new("t-yoga"));
    assert_eq!(s.find_target(), None);
}
