//! Organizing threads and projects: pinning, snoozing, marking unread, confirmations, project
//! settings, and the archived browser.

use chrono::{DateTime, TimeZone, Utc};

use crate::model::*;

fn t(min: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(1_790_000_000 + min * 60, 0).unwrap()
}

fn tid(id: &str) -> ThreadId {
    ThreadId::new(id)
}

fn pid(id: &str) -> ProjectId {
    ProjectId::new(id)
}

fn eid(id: &str) -> EnvironmentId {
    EnvironmentId::new(id)
}

fn project(id: &str, env: &str) -> Project {
    Project {
        id: pid(id),
        environment_id: eid(env),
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
        id: tid(id),
        project_id: pid(project),
        title: format!("Title of {id}"),
        session: Some(SessionStatus::Ready),
        has_pending_approval: false,
        last_error: None,
        created_at: t(0),
        updated_at: t(0),
        branch: None,
        worktree_path: None,
        model: ModelSelection::new(ProviderKind::Codex, "gpt-5.5-codex"),
        runtime_mode: RuntimeMode::FullAccess,
        archived: false,
        activity: ThreadActivity {
            run_requested_at: Some(t(1)),
            run_completed_at: Some(t(5)),
            last_visited_at: Some(t(5)),
            ..ThreadActivity::default()
        },
        pull_requests: Default::default(),
        issues: Default::default(),
        lineage: Default::default(),
    }
}

fn state(threads: Vec<ThreadShell>) -> AppState {
    state_where(threads, false)
}

/// `pull_request_watch`: the environment advertises `threadPullRequestWatch`.
fn state_where(threads: Vec<ThreadShell>, pull_request_watch: bool) -> AppState {
    let mut s = AppState::default();
    s.apply(Update::Snapshot(Snapshot {
        environments: vec![Environment {
            id: eid("mac"),
            label: "mac".into(),
            kind: EnvironmentKind::Local,
            connection: ConnectionState::Connected,
            scratch_root: None,
            pull_request_watch,
            pull_request_checks: false,
            telegram: false,
            terminal_threads: None,
            scheduled_tasks: Default::default(),
        }],
        projects: vec![project("p", "mac")],
        threads,
        ..Default::default()
    }));
    s
}

#[test]
fn pinning_and_unpinning_send_only_what_changes_and_never_for_archived_threads() {
    let mut pinned = thread("pinned", "p");
    pinned.activity.pinned_at = Some(t(2));
    let mut archived = thread("archived", "p");
    archived.archived = true;
    let s = state(vec![thread("plain", "p"), pinned, archived]);
    assert_eq!(
        s.set_thread_pinned(&tid("plain"), true),
        Some(Command::SetThreadPinned {
            thread_id: tid("plain"),
            pinned: true
        })
    );
    assert_eq!(s.set_thread_pinned(&tid("plain"), false), None);
    assert_eq!(s.set_thread_pinned(&tid("pinned"), true), None);
    assert!(s.set_thread_pinned(&tid("pinned"), false).is_some());
    assert_eq!(s.set_thread_pinned(&tid("archived"), true), None);
}

#[test]
fn snoozing_and_waking() {
    let mut asleep = thread("asleep", "p");
    asleep.activity.snoozed_until = Some(t(100));
    asleep.activity.snoozed_at = Some(t(10));
    let s = state(vec![thread("awake", "p"), asleep]);
    let until = t(60);
    assert_eq!(
        s.snooze_thread(&tid("awake"), until, t(20)),
        Some(Command::SnoozeThread {
            thread_id: tid("awake"),
            until
        })
    );
    assert_eq!(s.wake_thread(&tid("awake"), t(20)), None, "not asleep");
    assert_eq!(
        s.wake_thread(&tid("asleep"), t(20)),
        Some(Command::WakeThread {
            thread_id: tid("asleep")
        })
    );
    assert_eq!(
        s.wake_thread(&tid("asleep"), t(101)),
        None,
        "already awake by the clock"
    );
}

#[test]
fn marking_unread_needs_a_run_that_finished_by_itself_and_shows_done_at_once() {
    let mut stopped = thread("stopped", "p");
    stopped.session = Some(SessionStatus::Stopped);
    let mut running = thread("running", "p");
    running.session = Some(SessionStatus::Running);
    let mut fresh = thread("fresh", "p");
    fresh.activity = ThreadActivity::default();
    let mut s = state(vec![thread("done", "p"), stopped, running, fresh]);
    assert!(
        !s.can_mark_unread(&tid("stopped")),
        "a stopped run never reads as unread"
    );
    assert!(!s.can_mark_unread(&tid("running")));
    assert!(!s.can_mark_unread(&tid("fresh")), "no finished run");
    assert_eq!(s.mark_thread_unread(&tid("fresh")), None);

    assert!(!s.thread(&tid("done")).unwrap().has_unseen_completion());
    assert_eq!(
        s.mark_thread_unread(&tid("done")),
        Some(Command::MarkThreadUnread {
            thread_id: tid("done")
        })
    );
    assert!(
        s.thread(&tid("done")).unwrap().has_unseen_completion(),
        "the Done tag is back without waiting for the server"
    );
    let row_done = s.sidebar_list_at(t(10)).groups[0]
        .rows
        .iter()
        .find(|r| r.thread.id == tid("done"))
        .map(|r| r.done);
    assert_eq!(row_done, Some(true));
}

#[test]
fn regenerating_a_title_is_not_offered_while_one_is_being_written() {
    let mut busy = thread("busy", "p");
    busy.activity.regenerating_title = true;
    let s = state(vec![thread("idle", "p"), busy]);
    assert!(s.regenerate_thread_title(&tid("idle")).is_some());
    assert_eq!(s.regenerate_thread_title(&tid("busy")), None);
}

#[test]
fn the_auto_settle_choice_only_sends_a_change() {
    let mut never = thread("never", "p");
    never.activity.auto_settle_disabled = true;
    let s = state(vec![thread("follows", "p"), never]);
    assert_eq!(s.set_thread_auto_settle(&tid("follows"), true), None);
    assert!(s.set_thread_auto_settle(&tid("follows"), false).is_some());
    assert!(s.set_thread_auto_settle(&tid("never"), true).is_some());
    assert_eq!(s.set_thread_auto_settle(&tid("never"), false), None);
}

// ---- confirmations ------------------------------------------------------------------------

#[test]
fn confirmations_default_to_asking_before_delete_only() {
    let s = state(vec![thread("a", "p")]);
    let ask = |s: &AppState, action: ConfirmedAction| s.requires_confirmation(&action);
    assert!(ask(&s, ConfirmedAction::DeleteThread(tid("a"))));
    assert!(ask(&s, ConfirmedAction::DeleteArchivedThread(tid("a"))));
    assert!(!ask(&s, ConfirmedAction::ArchiveThread(tid("a"))));
    assert!(!ask(&s, ConfirmedAction::UnpinThread(tid("a"))));
    // Removing a project or environment always asks, whatever the settings.
    assert!(ask(&s, ConfirmedAction::DeleteProject(pid("p"))));
    assert!(ask(&s, ConfirmedAction::RemoveEnvironment(eid("mac"))));
}

#[test]
fn the_toggles_change_what_asks() {
    let mut s = state(vec![thread("a", "p")]);
    s.set_confirmations(Confirmations {
        thread_archive: true,
        thread_delete: false,
        thread_unpin: true,
    });
    assert!(s.requires_confirmation(&ConfirmedAction::ArchiveThread(tid("a"))));
    assert!(s.requires_confirmation(&ConfirmedAction::UnpinThread(tid("a"))));
    assert!(!s.requires_confirmation(&ConfirmedAction::DeleteThread(tid("a"))));
    assert!(!s.requires_confirmation(&ConfirmedAction::DeleteArchivedThread(tid("a"))));
}

#[test]
fn the_archive_and_unpin_prompts_use_t3s_words_and_are_not_alarming() {
    let s = state(vec![thread("a", "p")]);
    let archive = s.thread_archive_prompt(&tid("a")).unwrap();
    assert_eq!(archive.title, "Archive thread \"Title of a\"?");
    assert!(!archive.destructive);
    let unpin = s.thread_unpin_prompt(&tid("a")).unwrap();
    assert_eq!(unpin.title, "Unpin thread \"Title of a\"?");
    assert_eq!(
        unpin.detail,
        ["This will move the thread out of your pinned section."]
    );
    assert!(s.thread_deletion_prompt(&tid("a")).unwrap().destructive);
}

#[test]
fn confirming_an_archive_or_unpin_does_it() {
    let mut pinned = thread("pinned", "p");
    pinned.activity.pinned_at = Some(t(2));
    let mut s = state(vec![thread("a", "p"), pinned]);
    assert_eq!(
        s.confirm(&ConfirmedAction::ArchiveThread(tid("a"))),
        Some(Command::ArchiveThread {
            thread_id: tid("a")
        })
    );
    assert_eq!(
        s.confirm(&ConfirmedAction::UnpinThread(tid("pinned"))),
        Some(Command::SetThreadPinned {
            thread_id: tid("pinned"),
            pinned: false
        })
    );
}

// ---- projects -----------------------------------------------------------------------------

#[test]
fn pinning_a_project_and_saving_its_settings() {
    let s = state(vec![]);
    assert_eq!(
        s.set_project_pinned(&pid("p"), true),
        Some(Command::SetProjectPinned {
            project_id: pid("p"),
            pinned: true
        })
    );
    assert_eq!(s.set_project_pinned(&pid("p"), false), None);

    let change = ProjectChange::DefaultThreadEnvMode(Some(DefaultWorkspace::Worktree));
    assert_eq!(
        s.update_project(&pid("p"), change.clone()),
        Some(Command::UpdateProject {
            project_id: pid("p"),
            change
        })
    );
    assert_eq!(
        s.update_project(&pid("p"), ProjectChange::DefaultThreadEnvMode(None)),
        None,
        "already unset"
    );
    assert_eq!(
        s.update_project(&pid("p"), ProjectChange::AutoPull(false)),
        None
    );
    assert!(
        s.update_project(&pid("p"), ProjectChange::AutoPull(true))
            .is_some()
    );
}

// ---- the archived browser -----------------------------------------------------------------

fn archived_snapshot() -> ArchivedSnapshot {
    let mut old = thread("old", "p");
    old.archived = true;
    old.activity.archived_at = Some(t(10));
    let mut recent = thread("recent", "p");
    recent.archived = true;
    recent.activity.archived_at = Some(t(20));
    ArchivedSnapshot {
        projects: vec![project("p", "mac")],
        threads: vec![old, recent],
    }
}

#[test]
fn the_archived_browser_reads_each_connected_environment_and_lists_newest_archived_first() {
    let mut s = state(vec![]);
    let loads = s.load_archived();
    assert_eq!(
        loads,
        [Command::LoadArchived {
            environment_id: eid("mac")
        }]
    );
    assert_eq!(s.archived_list().loading, 1);

    s.apply(Update::ArchivedLoaded {
        environment_id: eid("mac"),
        result: Ok(archived_snapshot()),
    });
    let list = s.archived_list();
    assert_eq!(list.loading, 0);
    assert_eq!(list.groups.len(), 1);
    let ids: Vec<&str> = list.groups[0]
        .threads
        .iter()
        .map(|t| t.id.as_str())
        .collect();
    assert_eq!(ids, ["recent", "old"]);
    assert!(!list.several_machines);
}

#[test]
fn a_machine_that_cannot_be_read_says_why() {
    let mut s = state(vec![]);
    s.load_archived();
    s.apply(Update::ArchivedLoaded {
        environment_id: eid("mac"),
        result: Err("timed out".into()),
    });
    let list = s.archived_list();
    assert!(list.groups.is_empty());
    assert_eq!(list.failed.len(), 1);
    assert_eq!(list.failed[0].1, "timed out");
}

#[test]
fn unarchiving_from_the_browser_takes_the_row_away_and_asks_the_server() {
    let mut s = state(vec![]);
    s.load_archived();
    s.apply(Update::ArchivedLoaded {
        environment_id: eid("mac"),
        result: Ok(archived_snapshot()),
    });
    assert_eq!(
        s.unarchive_archived_thread(&tid("old")),
        Some(Command::UnarchiveThread {
            thread_id: tid("old")
        })
    );
    let list = s.archived_list();
    let ids: Vec<&str> = list.groups[0]
        .threads
        .iter()
        .map(|t| t.id.as_str())
        .collect();
    assert_eq!(ids, ["recent"]);
    assert_eq!(
        s.unarchive_archived_thread(&tid("old")),
        None,
        "already gone"
    );
}

#[test]
fn deleting_from_the_browser_asks_first_then_removes_the_row() {
    let mut s = state(vec![]);
    s.load_archived();
    s.apply(Update::ArchivedLoaded {
        environment_id: eid("mac"),
        result: Ok(archived_snapshot()),
    });
    let prompt = s.archived_deletion_prompt(&tid("recent")).unwrap();
    assert_eq!(prompt.title, "Delete thread \"Title of recent\"?");
    assert_eq!(
        s.confirm(&prompt.action),
        Some(Command::DeleteThread {
            thread_id: tid("recent")
        })
    );
    let list = s.archived_list();
    assert_eq!(list.groups[0].threads.len(), 1);
    // The last thread of a project takes the group with it.
    let prompt = s.archived_deletion_prompt(&tid("old")).unwrap();
    s.confirm(&prompt.action);
    assert!(s.archived_list().groups.is_empty());
}

#[test]
fn an_older_answer_does_not_drop_rows_the_user_just_removed() {
    // Unarchive, then a second read that started earlier lands: it simply shows the server's
    // truth, which by then no longer lists the thread.
    let mut s = state(vec![]);
    s.load_archived();
    s.apply(Update::ArchivedLoaded {
        environment_id: eid("mac"),
        result: Ok(archived_snapshot()),
    });
    s.unarchive_archived_thread(&tid("old"));
    let mut after = archived_snapshot();
    after.threads.retain(|t| t.id != tid("old"));
    s.apply(Update::ArchivedLoaded {
        environment_id: eid("mac"),
        result: Ok(after),
    });
    assert_eq!(s.archived_list().groups[0].threads.len(), 1);
}

#[test]
fn only_a_linked_pull_request_of_a_live_thread_can_be_unlinked() {
    let url = "https://github.com/acme/app/pull/7";
    let linked = |archived: bool| {
        let mut t = thread(if archived { "archived" } else { "live" }, "p");
        t.archived = archived;
        t.pull_requests = ThreadPullRequests {
            links: vec![PullRequestRef {
                number: 7,
                host: "github.com".into(),
                repository: "acme/app".into(),
                url: url.into(),
                title: None,
                state: None,
                watching: false,
                snapshot: None,
            }],
            ..ThreadPullRequests::default()
        };
        t
    };
    let s = state(vec![linked(false), linked(true), thread("plain", "p")]);
    assert_eq!(
        s.unlink_pull_request(&tid("live"), url),
        Some(Command::UnlinkPullRequest {
            thread_id: tid("live"),
            url: url.into()
        })
    );
    assert_eq!(
        s.unlink_pull_request(&tid("live"), "https://elsewhere/pull/1"),
        None
    );
    assert_eq!(s.unlink_pull_request(&tid("archived"), url), None);
    assert_eq!(s.unlink_pull_request(&tid("plain"), url), None);
}

#[test]
fn archived_tasks_stay_under_their_parent_and_out_of_the_archived_browser() {
    let mut s = state(vec![]);
    s.load_archived();
    let mut snapshot = archived_snapshot();
    let mut task = thread("task", "p");
    task.archived = true;
    task.lineage.subagent = true;
    task.lineage.parent = Some(ThreadId::new("recent"));
    snapshot.threads.push(task);
    s.apply(Update::ArchivedLoaded {
        environment_id: eid("mac"),
        result: Ok(snapshot),
    });
    let list = s.archived_list();
    let ids: Vec<&str> = list.groups[0]
        .threads
        .iter()
        .map(|t| t.id.as_str())
        .collect();
    assert_eq!(ids, ["recent", "old"]);
}

fn watched_pull_request(
    name: &str,
    state: Option<PullRequestState>,
    watching: bool,
) -> ThreadShell {
    let mut t = thread(name, "p");
    t.pull_requests = ThreadPullRequests {
        links: vec![PullRequestRef {
            number: 7,
            host: "github.com".into(),
            repository: "acme/app".into(),
            url: "https://github.com/acme/app/pull/7".into(),
            title: None,
            state,
            watching,
            snapshot: None,
        }],
        ..ThreadPullRequests::default()
    };
    t
}

#[test]
fn an_open_pull_request_of_a_live_thread_can_be_watched_and_a_watch_stopped() {
    let url = "https://github.com/acme/app/pull/7";
    let s = state_where(
        vec![
            watched_pull_request("open", Some(PullRequestState::Open), false),
            watched_pull_request("unread", None, false),
            watched_pull_request("watching", Some(PullRequestState::Draft), true),
        ],
        true,
    );
    assert_eq!(s.pull_request_watch_action(&tid("open"), url), Some(true));
    assert_eq!(s.pull_request_watch_action(&tid("unread"), url), Some(true));
    assert_eq!(
        s.pull_request_watch_action(&tid("watching"), url),
        Some(false)
    );
    assert_eq!(
        s.set_pull_request_watching(&tid("open"), url, true),
        Some(Command::SetPullRequestWatching {
            thread_id: tid("open"),
            url: url.into(),
            watching: true,
        })
    );
    assert_eq!(
        s.set_pull_request_watching(&tid("watching"), url, false),
        Some(Command::SetPullRequestWatching {
            thread_id: tid("watching"),
            url: url.into(),
            watching: false,
        })
    );
    // Nothing to change.
    assert_eq!(s.set_pull_request_watching(&tid("open"), url, false), None);
    assert_eq!(
        s.set_pull_request_watching(&tid("watching"), url, true),
        None
    );
    assert_eq!(
        s.set_pull_request_watching(&tid("open"), "https://elsewhere/pull/1", true),
        None
    );
}

#[test]
fn a_watch_cannot_start_where_t3_would_not_offer_it() {
    let url = "https://github.com/acme/app/pull/7";
    let mut archived = watched_pull_request("archived", Some(PullRequestState::Open), false);
    archived.archived = true;
    let mut settled = watched_pull_request("settled", Some(PullRequestState::Open), false);
    settled.activity.settled = true;
    let mut subagent = watched_pull_request("subagent", Some(PullRequestState::Open), false);
    subagent.lineage.subagent = true;
    let merged = watched_pull_request("merged", Some(PullRequestState::Merged), false);
    let mut settled_watching = watched_pull_request("settled-watching", None, true);
    settled_watching.activity.settled = true;
    let s = state_where(
        vec![archived, settled, subagent, merged, settled_watching],
        true,
    );
    for name in ["archived", "settled", "subagent", "merged"] {
        assert_eq!(s.pull_request_watch_action(&tid(name), url), None, "{name}");
        assert_eq!(
            s.set_pull_request_watching(&tid(name), url, true),
            None,
            "{name}"
        );
    }
    // A settled thread's watch can still be stopped.
    assert_eq!(
        s.pull_request_watch_action(&tid("settled-watching"), url),
        Some(false)
    );

    // A server without `threadPullRequestWatch` offers neither.
    let t3 = state_where(
        vec![
            watched_pull_request("open", Some(PullRequestState::Open), false),
            watched_pull_request("watching", None, true),
        ],
        false,
    );
    assert_eq!(t3.pull_request_watch_action(&tid("open"), url), None);
    assert_eq!(t3.pull_request_watch_action(&tid("watching"), url), None);
}
