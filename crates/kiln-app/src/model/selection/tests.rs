//! Moving the selection, by every route the user and the server have.

use chrono::{DateTime, Duration, Utc};
use kiln_protocol::assistant_citation::AssistantCitation;

use super::super::*;
use super::SelectionOutcome;

fn environment() -> EnvironmentId {
    EnvironmentId::new("mac")
}

fn tid(id: &str) -> ThreadId {
    ThreadId::new(id)
}

fn pid(id: &str) -> ProjectId {
    ProjectId::new(id)
}

fn project(id: &str) -> Project {
    Project {
        id: pid(id),
        environment_id: environment(),
        name: id.to_owned(),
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

fn issue(key: &str) -> IssueRef {
    IssueRef {
        id: issues::issue_id("github", "github.com", "acme/app", key),
        tracker: "github".into(),
        host: "github.com".into(),
        scope: "acme/app".into(),
        key: key.to_owned(),
        project_id: pid("app"),
        url: format!("https://github.com/acme/app/issues/{key}"),
        display_key: format!("#{key}"),
        title: format!("Issue {key}"),
    }
}

/// A thread that sorts by `at`, the newest first.
fn thread(id: &str, project: &str, at: i64) -> ThreadShell {
    let at = DateTime::from_timestamp(1_790_000_000 + at * 60, 0).unwrap();
    ThreadShell {
        id: tid(id),
        project_id: pid(project),
        title: id.to_owned(),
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

/// A thread with an unseen finished run and two linked issues, `<id>-stale` and `<id>-fresh`.
fn neighbour(id: &str, project: &str, at: i64) -> ThreadShell {
    let mut shell = thread(id, project, at);
    let finished = shell.created_at;
    shell.activity.run_completed_at = Some(finished);
    shell.activity.last_visited_at = Some(finished - Duration::minutes(1));
    shell.issues.links = vec![issue(&format!("{id}-stale")), issue(&format!("{id}-fresh"))];
    shell
}

fn snapshot(threads: Vec<ThreadShell>) -> Snapshot {
    Snapshot {
        environments: vec![Environment {
            id: environment(),
            label: "mac".into(),
            kind: EnvironmentKind::Local,
            connection: ConnectionState::Connected,
            scratch_root: None,
            pull_request_watch: false,
            pull_request_checks: false,
            telegram: false,
            terminal_threads: None,
            scheduled_tasks: Default::default(),
        }],
        projects: vec![project("side"), project("app"), project("docs")],
        threads,
        ..Default::default()
    }
}

/// Listed as `above`, `open`, `below`.
fn threads() -> Vec<ThreadShell> {
    vec![
        neighbour("above", "side", 3),
        thread("open", "app", 2),
        neighbour("below", "docs", 1),
    ]
}

fn toast(s: &mut AppState, thread: &str) {
    s.push_toast(Alert {
        thread: tid(thread),
        reason: notifications::Reason::Completion,
        body: String::new(),
    });
}

/// `open` is selected with its popup showing. Its neighbours each have a toast, an unseen
/// finished run, one issue read long ago and one read just now.
fn world(threads: Vec<ThreadShell>, now: DateTime<Utc>) -> AppState {
    let mut s = AppState::default();
    s.apply(Update::Snapshot(snapshot(threads)));
    let _ = s.take_attachment_loads();
    for id in ["above", "below"] {
        toast(&mut s, id);
        for (suffix, read_at) in [("stale", now - Duration::minutes(2)), ("fresh", now)] {
            let link = issue(&format!("{id}-{suffix}"));
            let status = IssueStatus {
                state: "Open".into(),
                tone: IssueTone::Open,
                title: link.title.clone(),
                author: None,
                comment_count: 0,
                created_at: "2026-12-01T10:00:00Z".into(),
                scope: "acme/app".into(),
            };
            s.issue_states.finish(&link.id, Ok(status), read_at);
        }
    }
    let _ = s.select(&tid("open"), now);
    let _ = s.composer_text_changed("/", 1);
    assert!(s.composer_menu().is_some(), "the popup is showing");
    s
}

fn archived_open(s: &mut AppState) {
    s.toggle_show_archived();
    let mut shell = thread("open", "app", 2);
    shell.archived = true;
    s.apply(Update::ThreadUpserted(shell));
}

fn open_search_hit(s: &mut AppState, now: DateTime<Utc>) -> SelectionOutcome {
    let _ = s.start_thread_search("zebra");
    s.apply(Update::ThreadsSearched {
        query: "zebra".into(),
        environment_id: environment(),
        result: Ok(vec![search::SearchHit {
            environment_id: environment(),
            thread_id: tid("below"),
            message_id: Some("m".into()),
            from_user: true,
            snippet: "a zebra".into(),
            created_at: None,
            quality: Some(1.0),
            hits: Some(1),
        }]),
    });
    let row = s.message_rows("zebra", now).remove(0);
    s.open_message_hit(&row, now)
}

fn citation() -> AssistantCitation {
    AssistantCitation {
        environment_id: "mac".into(),
        thread_id: "below".into(),
        message_id: "m".into(),
        text: "a mutex".into(),
        comment: None,
        start: 4,
        end: 11,
        prefix: "Use ".into(),
        suffix: " here.".into(),
    }
}

fn visits(outcome: &SelectionOutcome) -> usize {
    outcome
        .follow_ups
        .iter()
        .filter(|c| matches!(c, Command::VisitThread { .. }))
        .count()
}

/// The issues the move reads, whether it returned them or left them pending.
fn issue_reads(s: &mut AppState, outcome: &SelectionOutcome) -> Vec<String> {
    outcome
        .follow_ups
        .iter()
        .chain(&s.take_attachment_loads())
        .filter_map(|c| match c {
            Command::LoadIssue { link, .. } => Some(link.key.clone()),
            _ => None,
        })
        .collect()
}

fn assert_left(s: &AppState, route: &str, expected: Option<&str>) {
    assert_eq!(s.selected(), expected.map(tid).as_ref(), "{route}");
    assert!(s.composer_menu().is_none(), "{route}: the popup closed");
    assert!(
        !(s.is_drafting() && s.selected().is_some()),
        "{route}: a draft beside a thread"
    );
}

type Route = fn(&mut AppState, DateTime<Utc>) -> SelectionOutcome;
type Threads = fn() -> Vec<ThreadShell>;

#[test]
fn every_route_to_a_thread_applies_the_same_rules() {
    // The route, where it lands, and whether the user caused it.
    let routes: [(&str, Route, &str, bool); 13] = [
        (
            "select",
            |s, now| s.select(&tid("below"), now),
            "below",
            true,
        ),
        ("next", |s, now| s.select_next(now), "below", true),
        ("previous", |s, now| s.select_previous(now), "above", true),
        ("search hit", open_search_hit, "below", true),
        (
            "citation",
            |s, now| s.open_citation(&citation(), now),
            "below",
            true,
        ),
        (
            "adding an existing project",
            |s, now| s.add_project(&environment(), "/src/docs", now).1,
            "below",
            true,
        ),
        (
            "archive",
            |s, now| s.archive_thread(&tid("open"), now),
            "below",
            true,
        ),
        (
            "delete",
            |s, now| s.confirmed(&ConfirmedAction::DeleteThread(tid("open")), now),
            "below",
            true,
        ),
        (
            "delete an archived thread",
            |s, now| {
                archived_open(s);
                s.confirmed(&ConfirmedAction::DeleteThread(tid("open")), now)
            },
            "below",
            true,
        ),
        (
            "delete the open thread from the archived browser",
            |s, now| {
                archived_open(s);
                s.load_archived();
                s.apply(Update::ArchivedLoaded {
                    environment_id: environment(),
                    result: Ok(ArchivedSnapshot {
                        projects: vec![project("app")],
                        threads: vec![s.selected_thread().unwrap().clone()],
                    }),
                });
                let prompt = s.archived_deletion_prompt(&tid("open")).unwrap();
                let outcome = s.confirmed(&prompt.action, now);
                assert!(s.archived_list().groups.is_empty());
                assert_eq!(
                    outcome.commands,
                    [Command::DeleteThread {
                        thread_id: tid("open")
                    }]
                );
                assert!(s.thread(&tid("open")).is_none());
                outcome
            },
            "below",
            true,
        ),
        (
            "archive the project",
            |s, now| s.set_project_archived(&pid("app"), true, now),
            "below",
            true,
        ),
        (
            "remove the project",
            |s, now| s.confirmed(&ConfirmedAction::DeleteProject(pid("app")), now),
            "below",
            true,
        ),
        (
            "an update's first thread",
            |s, now| {
                let gone = s.apply(Update::ThreadRemoved(tid("open"))).selection;
                gone.then(s.open_first_thread(now))
            },
            "above",
            false,
        ),
    ];
    for (route, go, expected, by_user) in routes {
        let now = Utc::now();
        let mut s = world(threads(), now);
        let outcome = go(&mut s, now);

        assert_left(&s, route, Some(expected));
        assert!(outcome.composer_retargeted, "{route}");
        assert!(
            s.toasts().iter().all(|t| t.alert.thread != tid(expected)),
            "{route}: its toasts closed"
        );
        assert_eq!(
            issue_reads(&mut s, &outcome),
            [format!("{expected}-stale")],
            "{route}"
        );
        assert_eq!(visits(&outcome), usize::from(by_user), "{route}");
    }
}

#[test]
fn every_route_to_no_thread_applies_the_same_rules() {
    let only = || vec![thread("open", "app", 2)];
    let routes: [(&str, Route, Threads); 7] = [
        (
            "start a draft",
            |s, _| s.start_draft(DraftTarget::Project(pid("docs"))),
            threads,
        ),
        (
            "the server removes the thread",
            |s, _| s.apply(Update::ThreadRemoved(tid("open"))).selection,
            threads,
        ),
        (
            "the server removes its project",
            |s, _| s.apply(Update::ProjectRemoved(pid("app"))).selection,
            threads,
        ),
        (
            "the server removes its environment",
            |s, _| s.apply(Update::EnvironmentRemoved(environment())).selection,
            threads,
        ),
        (
            "a snapshot without it",
            |s, _| {
                let others = vec![neighbour("below", "docs", 1)];
                s.apply(Update::Snapshot(snapshot(others))).selection
            },
            threads,
        ),
        (
            "archive the only thread",
            |s, now| s.archive_thread(&tid("open"), now),
            only,
        ),
        (
            "delete the only thread",
            |s, now| s.confirmed(&ConfirmedAction::DeleteThread(tid("open")), now),
            only,
        ),
    ];
    for (route, go, threads) in routes {
        let now = Utc::now();
        let mut s = world(threads(), now);
        let outcome = go(&mut s, now);

        assert_left(&s, route, None);
        assert!(outcome.composer_retargeted, "{route}");
        assert_eq!(visits(&outcome), 0, "{route}");
    }
}

/// A draft for `docs` that is launching, and the thread the server will report for it.
fn launching(s: &mut AppState, now: DateTime<Utc>) -> ThreadShell {
    let _ = s.start_draft(DraftTarget::Project(pid("docs")));
    s.set_draft("go");
    let Some(Command::LaunchThread { thread_id, .. }) = s.submit_composer(now) else {
        panic!("a launch");
    };
    let mut shell = thread(thread_id.as_str(), "docs", 4);
    shell.issues.links = vec![issue("launched")];
    shell
}

#[test]
fn a_finished_launch_opens_its_thread_and_keeps_no_draft() {
    let now = Utc::now();
    let mut s = world(threads(), now);
    let shell = launching(&mut s, now);
    let id = shell.id.clone();
    toast(&mut s, id.as_str());

    let out = s.apply(Update::ThreadUpserted(shell));

    assert_eq!(out.launched.as_ref(), Some(&id));
    assert_left(&s, "a finished launch", Some(id.as_str()));
    assert!(!s.is_drafting());
    assert_eq!(s.stashed_draft_count(), 0);
    assert!(s.toasts().iter().all(|t| t.alert.thread != id));
    assert_eq!(issue_reads(&mut s, &out.selection), ["launched"]);
    assert_eq!(visits(&out.selection), 1, "the user's move");
}

#[test]
fn every_route_out_of_an_unsent_draft_keeps_it() {
    let routes: [(&str, Route); 6] = [
        ("select", |s, now| s.select(&tid("below"), now)),
        ("next", |s, now| s.select_next(now)),
        ("previous", |s, now| s.select_previous(now)),
        ("search hit", open_search_hit),
        ("adding an existing project", |s, now| {
            s.add_project(&environment(), "/src/docs", now).1
        }),
        ("another draft", |s, _| {
            s.start_draft(DraftTarget::Project(pid("side")))
        }),
    ];
    for (route, go) in routes {
        let now = Utc::now();
        let mut s = world(threads(), now);
        let _ = s.start_draft(DraftTarget::Project(pid("app")));
        s.set_draft("half a thought");

        let outcome = go(&mut s, now);

        assert!(outcome.composer_retargeted, "{route}");
        assert_eq!(s.stashed_draft_count(), 1, "{route}");
        let _ = s.start_draft(DraftTarget::Project(pid("app")));
        assert_eq!(s.draft(), "half a thought", "{route}");
    }
}

#[test]
fn a_new_draft_keeps_the_mode_of_the_thread_it_leaves() {
    let mut s = world(threads(), Utc::now());
    s.set_composer_runtime_mode(RuntimeMode::ApprovalRequired);

    let _ = s.start_draft(DraftTarget::Project(pid("docs")));

    let draft = s.new_thread_draft().unwrap();
    assert_eq!(draft.runtime_mode, RuntimeMode::ApprovalRequired);
}

#[test]
fn moving_a_draft_to_another_machine_leaves_the_composer_alone() {
    let mut s = world(threads(), Utc::now());
    let mut remote = snapshot(threads());
    let mut yoga = remote.environments[0].clone();
    yoga.id = EnvironmentId::new("yoga");
    yoga.kind = EnvironmentKind::Remote;
    remote.environments.push(yoga);
    let mut there = project("docs-there");
    there.environment_id = EnvironmentId::new("yoga");
    there.name = "docs".into();
    remote.projects.push(there);
    s.apply(Update::Snapshot(remote));
    let _ = s.start_draft(DraftTarget::Project(pid("docs")));
    s.set_draft("half a thought");

    let outcome = s.set_draft_machine(&EnvironmentId::new("yoga"));

    assert_eq!(
        s.new_thread_draft().map(|d| d.environment_id.as_str()),
        Some("yoga")
    );
    assert!(!outcome.composer_retargeted);
    assert_eq!(s.draft(), "half a thought");
    assert_eq!(s.stashed_draft_count(), 0, "nothing set aside");
}

#[test]
fn archiving_while_archived_threads_are_shown_stays_on_the_thread() {
    let now = Utc::now();
    let mut s = world(threads(), now);
    s.toggle_show_archived();

    let outcome = s.archive_thread(&tid("open"), now);

    assert_eq!(s.selected(), Some(&tid("open")));
    assert!(!outcome.composer_retargeted);
    assert_eq!(
        outcome.commands,
        [Command::ArchiveThread {
            thread_id: tid("open")
        }]
    );
    let outcome = s.set_project_archived(&pid("app"), true, now);
    assert_eq!(s.selected(), Some(&tid("open")), "{outcome:?}");
}

#[test]
fn opening_the_open_thread_again_refreshes_it() {
    let now = Utc::now();
    let mut s = world(threads(), now);
    let mut shell = neighbour("open", "app", 2);
    shell.issues.links = vec![issue("own")];
    s.apply(Update::ThreadUpserted(shell));
    let _ = s.take_attachment_loads();
    s.issue_states
        .finish(&issue("own").id, Err("gone".into()), now);

    let outcome = s.select(&tid("open"), now + Duration::minutes(2));

    assert!(!outcome.composer_retargeted);
    assert!(matches!(
        outcome.follow_ups.as_slice(),
        [
            Command::VisitThread { opened: false, .. },
            Command::LoadIssue { .. }
        ]
    ));
}

#[test]
fn an_intent_with_nothing_to_do_changes_nothing() {
    let now = Utc::now();
    let mut s = world(threads(), now);
    assert_eq!(s.select(&tid("nope"), now), SelectionOutcome::default());
    assert_eq!(s.selected(), Some(&tid("open")));
    assert!(s.composer_menu().is_some());

    let mut empty = AppState::default();
    empty.apply(Update::Snapshot(snapshot(Vec::new())));
    assert_eq!(empty.select_next(now), SelectionOutcome::default());
    assert_eq!(empty.select_previous(now), SelectionOutcome::default());

    let _ = s.start_draft(DraftTarget::Project(pid("docs")));
    let again = s.start_draft(DraftTarget::Project(pid("docs")));
    assert!(!again.composer_retargeted);
    assert!(again.follow_ups.is_empty());
}

#[test]
fn an_updates_move_is_visited_once_the_view_asks() {
    let now = Utc::now();
    let mut s = AppState::default();
    let applied = s.apply(Update::Snapshot(snapshot(threads())));
    assert_eq!(applied.selection, SelectionOutcome::default());
    assert_eq!(s.selected(), None, "the view asks for the first thread");

    let outcome = s.open_first_thread(now);

    assert_eq!(s.selected(), Some(&tid("above")));
    assert_eq!(visits(&outcome), 0);
    assert!(s.sidebar_list().groups[0].rows[0].done, "still unread");
    assert!(matches!(
        s.pending_visit(now),
        Some(Command::VisitThread { opened: true, .. })
    ));
}

#[test]
fn a_snapshot_leaves_an_open_draft_up() {
    let now = Utc::now();
    let mut s = world(threads(), now);
    let _ = s.start_draft(DraftTarget::Project(pid("docs")));
    s.set_draft("half a thought");

    let applied = s.apply(Update::Snapshot(snapshot(threads())));
    let outcome = applied.selection.then(s.open_first_thread(now));

    assert_eq!(outcome, SelectionOutcome::default());
    assert_eq!(s.draft(), "half a thought");
    assert_eq!(s.selected(), None);
}

#[test]
fn confirming_an_unpin_reports_an_unseen_completion_without_reopening_the_thread() {
    let now = Utc::now();
    let mut s = world(threads(), now);
    let mut shell = neighbour("open", "app", 2);
    shell.activity.pinned_at = Some(now);
    s.apply(Update::ThreadUpserted(shell));

    let outcome = s.confirmed(&ConfirmedAction::UnpinThread(tid("open")), now);

    assert!(matches!(
        outcome.commands.as_slice(),
        [Command::SetThreadPinned { pinned: false, .. }]
    ));
    assert!(!outcome.composer_retargeted);
    assert!(
        matches!(outcome.follow_ups.as_slice(), [Command::VisitThread { thread_id, opened: false, .. }] if *thread_id == tid("open"))
    );
    assert_eq!(s.pending_visit(now), None);
}

#[test]
fn managing_another_thread_or_project_reports_the_open_threads_unseen_completion() {
    let routes: [(&str, Route); 4] = [
        ("archive thread", |s, now| {
            s.archive_thread(&tid("below"), now)
        }),
        ("delete thread", |s, now| {
            s.confirmed(&ConfirmedAction::DeleteThread(tid("below")), now)
        }),
        ("archive project", |s, now| {
            s.set_project_archived(&pid("docs"), true, now)
        }),
        ("delete project", |s, now| {
            s.confirmed(&ConfirmedAction::DeleteProject(pid("docs")), now)
        }),
    ];
    for (route, go) in routes {
        let now = Utc::now();
        let mut s = world(threads(), now);
        s.apply(Update::ThreadUpserted(neighbour("open", "app", 2)));

        let outcome = go(&mut s, now);

        assert_eq!(s.selected(), Some(&tid("open")), "{route}");
        assert!(!outcome.composer_retargeted, "{route}");
        assert!(
            matches!(outcome.follow_ups.as_slice(), [Command::VisitThread { thread_id, opened: false, .. }] if *thread_id == tid("open")),
            "{route}"
        );
    }
}
