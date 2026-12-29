use chrono::{DateTime, TimeZone, Utc};

use crate::model::sidebar::project_group_key;
use crate::model::*;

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

fn project(id: &str, env: &str, name: &str, repo: Option<&str>) -> Project {
    Project {
        id: ProjectId::new(id),
        environment_id: EnvironmentId::new(env),
        name: name.to_string(),
        workspace_root: format!("/src/{id}"),
        archived: false,
        repository_key: repo.map(str::to_owned),
        repository_name: None,
        repository_at_root: false,
        default_workspace: None,
        pinned: false,
        settings: Default::default(),
    }
}

/// A thread created at minute 0 that has never run.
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
        model: ModelSelection::new(ProviderKind::Codex, "gpt-5.5-codex"),
        runtime_mode: RuntimeMode::FullAccess,
        archived: false,
        activity: ThreadActivity::default(),
        pull_requests: Default::default(),
        issues: Default::default(),
        lineage: Default::default(),
    }
}

/// A thread whose latest run was requested at `from` and finished at `to`.
fn finished(id: &str, project: &str, from: i64, to: i64) -> ThreadShell {
    let mut shell = thread(id, project);
    shell.session = Some(SessionStatus::Ready);
    shell.activity.run_requested_at = Some(t(from));
    shell.activity.run_completed_at = Some(t(to));
    shell.activity.last_visited_at = Some(t(to));
    shell
}

fn working(id: &str, project: &str, sent: i64) -> ThreadShell {
    let mut shell = thread(id, project);
    shell.session = Some(SessionStatus::Running);
    shell.activity.run_requested_at = Some(t(sent));
    shell.activity.last_user_message_at = Some(t(sent));
    shell
}

fn settled(id: &str, project: &str, at: i64) -> ThreadShell {
    let mut shell = finished(id, project, 1, 2);
    shell.activity.settled = true;
    shell.activity.settled_at = Some(t(at));
    shell
}

/// Local machine with projects `app` (repository `acme/app`) and `docs` (no repository);
/// remote machine `yoga` with another copy of `app` and its own `notes`.
fn world(threads: Vec<ThreadShell>) -> AppState {
    let mut s = AppState::default();
    s.apply(Update::Snapshot(Snapshot {
        environments: vec![
            env("yoga", EnvironmentKind::Remote),
            env("mac", EnvironmentKind::Local),
        ],
        projects: vec![
            project("app-mac", "mac", "app", Some("github.com/acme/app")),
            project("docs", "mac", "docs", None),
            project(
                "app-yoga",
                "yoga",
                "app-checkout",
                Some("github.com/acme/app"),
            ),
            project("notes", "yoga", "notes", None),
        ],
        threads,
        ..Default::default()
    }));
    s
}

fn row_ids(rows: &[SidebarRow<'_>]) -> Vec<String> {
    rows.iter().map(|r| r.thread.id.0.clone()).collect()
}

fn group_ids(s: &AppState) -> Vec<(String, Vec<String>)> {
    s.sidebar_list()
        .groups
        .iter()
        .map(|g| (g.label.clone(), row_ids(&g.rows)))
        .collect()
}

fn ids(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

// ---- modes -------------------------------------------------------------------------------

#[test]
fn merged_is_one_list_across_machines_newest_return_first_with_project_and_machine() {
    let s = world(vec![
        finished("old", "app-mac", 1, 5),
        finished("new", "notes", 6, 9),
        finished("mid", "docs", 2, 7),
    ]);
    let list = s.sidebar_list();
    assert_eq!(list.mode, SidebarListMode::Merged);
    assert_eq!(list.groups.len(), 1);
    assert_eq!(list.groups[0].key, GroupKey::All);
    assert_eq!(row_ids(&list.groups[0].rows), ids(&["new", "mid", "old"]));
    let subtitles: Vec<_> = list.groups[0]
        .rows
        .iter()
        .map(|r| r.subtitle.as_str())
        .collect();
    assert_eq!(subtitles, ["notes · yoga", "docs · mac", "app · mac"]);
}

#[test]
fn by_machine_groups_machines_local_first_with_projects_merged_inside() {
    let mut s = world(vec![
        finished("a", "app-mac", 1, 5),
        finished("b", "docs", 1, 8),
        finished("c", "notes", 1, 6),
    ]);
    s.set_list_mode(SidebarListMode::ByMachine);
    assert_eq!(
        group_ids(&s),
        vec![
            ("mac".into(), ids(&["b", "a"])),
            ("yoga".into(), ids(&["c"])),
        ]
    );
    let list = s.sidebar_list();
    assert_eq!(
        list.groups[0].key,
        GroupKey::Machine(EnvironmentId::new("mac"))
    );
    assert_eq!(list.groups[0].projects.len(), 2);
    // The machine group already says the machine, so a row only adds its project.
    assert_eq!(list.groups[0].rows[0].subtitle, "docs");
}

#[test]
fn by_machine_collapsing_hides_the_rows_but_not_the_count() {
    let mut s = world(vec![
        finished("a", "app-mac", 1, 5),
        finished("b", "docs", 1, 8),
    ]);
    s.set_list_mode(SidebarListMode::ByMachine);
    s.toggle_group_collapsed(&GroupKey::Machine(EnvironmentId::new("mac")));
    let list = s.sidebar_list();
    assert!(list.groups[0].collapsed);
    assert!(list.groups[0].rows.is_empty());
    assert_eq!(list.groups[0].thread_count, 2);
    assert!(s.navigation_order().is_empty());
    s.toggle_group_collapsed(&GroupKey::Machine(EnvironmentId::new("mac")));
    assert_eq!(
        s.navigation_order(),
        vec![ThreadId::new("b"), ThreadId::new("a")]
    );
}

#[test]
fn by_project_matches_projects_across_machines_by_repository_and_falls_back_to_the_title() {
    let mut s = world(vec![
        finished("mac-1", "app-mac", 1, 5),
        finished("yoga-1", "app-yoga", 1, 9),
        finished("d", "docs", 1, 3),
    ]);
    // A project with no repository on the other machine, titled like `docs`.
    s.apply(Update::ProjectUpserted(project(
        "docs-yoga",
        "yoga",
        "Docs",
        None,
    )));
    s.apply(Update::ThreadUpserted(finished(
        "docs-yoga-1",
        "docs-yoga",
        1,
        4,
    )));
    s.set_list_mode(SidebarListMode::ByProject);

    let list = s.sidebar_list();
    let labels: Vec<_> = list.groups.iter().map(|g| g.label.as_str()).collect();
    // The repository's group is named after this computer's copy; the rest by title.
    assert_eq!(labels, ["app", "docs", "notes"]);
    assert_eq!(group_ids(&s)[0].1, ids(&["yoga-1", "mac-1"]));
    assert_eq!(group_ids(&s)[1].1, ids(&["docs-yoga-1", "d"]));
    assert_eq!(list.groups[0].projects.len(), 2);
    assert_eq!(
        list.groups[0].projects[0].id,
        ProjectId::new("app-mac"),
        "local first"
    );
    // The group says the project; a row adds the machine.
    assert_eq!(list.groups[0].rows[0].subtitle, "yoga");
}

#[test]
fn different_repositories_with_the_same_title_stay_apart() {
    let mut s = world(vec![]);
    s.apply(Update::ProjectUpserted(project(
        "app-other",
        "yoga",
        "app",
        Some("github.com/someone/app"),
    )));
    s.set_list_mode(SidebarListMode::ByProject);
    let apps = s
        .sidebar_list()
        .groups
        .iter()
        .filter(|g| g.label == "app")
        .count();
    assert_eq!(apps, 2);
}

#[test]
fn by_project_keeps_empty_projects_and_collapses_per_group() {
    let mut s = world(vec![finished("a", "app-mac", 1, 5)]);
    s.set_list_mode(SidebarListMode::ByProject);
    assert_eq!(s.sidebar_list().groups.len(), 3, "app, docs and notes");
    let key = GroupKey::Project(project_group_key(&project(
        "x",
        "mac",
        "app",
        Some("github.com/acme/app"),
    )));
    s.toggle_group_collapsed(&key);
    assert!(s.sidebar_list().groups[0].collapsed);
    assert!(s.navigation_order().is_empty());
    // Starting a thread in a project opens its group.
    s.start_draft(DraftTarget::Project(ProjectId::new("app-yoga")));
    assert!(!s.sidebar_list().groups[0].collapsed);
}

// ---- Working and Settled shelves ---------------------------------------------------------

#[test]
fn running_threads_leave_the_list_for_a_collapsed_working_shelf() {
    let mut s = world(vec![
        working("w1", "app-mac", 5),
        working("w2", "notes", 8),
        finished("idle", "docs", 1, 2),
    ]);
    let list = s.sidebar_list();
    assert_eq!(row_ids(&list.groups[0].rows), ids(&["idle"]));
    assert_eq!(list.working.count, 2);
    assert!(!list.working.expanded);
    assert!(list.working.rows.is_empty(), "collapsed by default");
    assert_eq!(s.navigation_order(), vec![ThreadId::new("idle")]);

    s.toggle_working_expanded();
    let list = s.sidebar_list();
    // Newest send first; both rows name project and machine in any mode.
    assert_eq!(row_ids(&list.working.rows), ids(&["w2", "w1"]));
    assert_eq!(list.working.rows[0].subtitle, "notes · yoga");
    assert_eq!(
        s.navigation_order(),
        vec![
            ThreadId::new("idle"),
            ThreadId::new("w2"),
            ThreadId::new("w1")
        ]
    );
}

#[test]
fn an_idle_parent_is_working_until_its_delegated_child_finishes() {
    let parent = finished("parent", "app-mac", 1, 2);
    let mut child = working("child", "app-mac", 1);
    child.lineage.subagent = true;
    child.lineage.parent = Some(parent.id.clone());
    let mut s = world(vec![parent, child.clone()]);
    s.toggle_working_expanded();
    s.tick(t(10));
    let list = s.sidebar_list_at(t(10));
    assert_eq!(row_ids(&list.working.rows), ids(&["parent"]));
    assert_eq!(list.working.rows[0].status, ThreadStatus::Running);

    child.session = Some(SessionStatus::Ready);
    child.activity.run_completed_at = Some(t(11));
    s.apply(Update::ThreadUpserted(child));
    s.tick(t(11));
    s.tick(t(12));
    let list = s.sidebar_list_at(t(12));
    assert_eq!(list.working.count, 0);
    assert_eq!(row_ids(&list.groups[0].rows), ids(&["parent"]));
}

#[test]
fn a_finished_native_subagent_does_not_keep_its_parent_working() {
    let mut parent = finished("parent", "app-mac", 1, 2);
    parent.activity.running_subagent_count = Some(1);
    // Claude's own subagents have no run: their shell reads idle before, during and after.
    let mut child = thread("child", "app-mac");
    child.lineage.subagent = true;
    child.lineage.provider_created = true;
    child.lineage.parent = Some(parent.id.clone());
    let mut s = world(vec![parent.clone(), child]);
    s.tick(t(10));
    assert_eq!(s.sidebar_list_at(t(10)).working.count, 1);

    // The server omits the count once nothing is running.
    parent.activity.running_subagent_count = None;
    s.apply(Update::ThreadUpserted(parent));
    s.tick(t(11));
    s.tick(t(14));
    let list = s.sidebar_list_at(t(14));
    assert_eq!(list.working.count, 0);
    assert_eq!(row_ids(&list.groups[0].rows), ids(&["parent"]));
}

#[test]
fn the_shell_tally_keeps_an_unopened_parent_working_without_a_child_shell() {
    let mut parent = finished("parent", "app-mac", 1, 2);
    parent.activity.running_subagent_count = Some(1);
    let mut s = world(vec![parent.clone()]);
    s.tick(t(10));
    assert_eq!(s.sidebar_list_at(t(10)).working.count, 1);

    parent.activity.running_subagent_count = Some(0);
    s.apply(Update::ThreadUpserted(parent));
    s.tick(t(11));
    s.tick(t(12));
    assert_eq!(s.sidebar_list_at(t(12)).working.count, 0);
}

#[test]
fn a_child_approval_keeps_an_idle_parent_in_the_main_list() {
    let mut parent = finished("parent", "app-mac", 1, 2);
    parent.activity.running_subagent_count = Some(1);
    let mut child = working("child", "app-mac", 1);
    child.lineage.subagent = true;
    child.lineage.parent = Some(parent.id.clone());
    child.has_pending_approval = true;
    let s = world(vec![parent, child]);
    let list = s.sidebar_list_at(t(10));
    assert_eq!(list.working.count, 0);
    assert_eq!(row_ids(&list.groups[0].rows), ids(&["parent"]));
}

#[test]
fn a_collapsed_shelf_still_shows_the_open_thread() {
    let mut s = world(vec![working("w1", "app-mac", 5), working("w2", "notes", 8)]);
    s.select(&ThreadId::new("w1"));
    let list = s.sidebar_list();
    assert_eq!(list.working.count, 2);
    assert_eq!(row_ids(&list.working.rows), ids(&["w1"]));
}

#[test]
fn a_thread_waiting_on_the_user_is_not_working() {
    let mut waiting = working("ask", "app-mac", 5);
    waiting.has_pending_approval = true;
    let mut failed = working("bad", "docs", 5);
    failed.session = Some(SessionStatus::Error);
    let s = world(vec![waiting, failed]);
    let list = s.sidebar_list();
    assert_eq!(list.working.count, 0);
    assert_eq!(row_ids(&list.groups[0].rows).len(), 2);
}

#[test]
fn settled_threads_collect_in_their_own_collapsed_shelf_newest_settle_first() {
    let mut s = world(vec![
        settled("s-old", "app-mac", 10),
        settled("s-new", "notes", 20),
        finished("live", "docs", 1, 2),
    ]);
    let list = s.sidebar_list();
    assert_eq!(row_ids(&list.groups[0].rows), ids(&["live"]));
    assert_eq!(list.settled.count, 2);
    assert!(list.settled.rows.is_empty());
    s.toggle_settled_expanded();
    assert_eq!(
        row_ids(&s.sidebar_list().settled.rows),
        ids(&["s-new", "s-old"])
    );
}

#[test]
fn settled_wins_over_working_and_archived_threads_stay_in_the_list() {
    let mut both = working("both", "app-mac", 5);
    both.activity.settled = true;
    let mut old = finished("old", "docs", 1, 2);
    old.archived = true;
    let mut s = world(vec![both, old]);
    s.toggle_show_archived();
    let list = s.sidebar_list();
    assert_eq!(list.settled.count, 1);
    assert_eq!(list.working.count, 0);
    assert_eq!(row_ids(&list.groups[0].rows), ids(&["old"]));
}

#[test]
fn settling_asks_the_server_and_is_refused_for_what_is_already_so() {
    let s = world(vec![finished("a", "docs", 1, 2), settled("b", "docs", 5)]);
    assert_eq!(
        s.set_thread_settled(&ThreadId::new("a"), true),
        Some(Command::SetThreadSettled {
            thread_id: ThreadId::new("a"),
            settled: true
        })
    );
    assert_eq!(s.set_thread_settled(&ThreadId::new("a"), false), None);
    assert_eq!(
        s.set_thread_settled(&ThreadId::new("b"), false),
        Some(Command::SetThreadSettled {
            thread_id: ThreadId::new("b"),
            settled: false
        })
    );
    assert_eq!(s.set_thread_settled(&ThreadId::new("nope"), true), None);
}

#[test]
fn bringing_a_thread_back_from_settled_puts_it_at_the_top() {
    let mut back = settled("back", "app-mac", 3);
    let mut s = world(vec![back.clone(), finished("fresh", "docs", 10, 12)]);
    back.activity.settled = false;
    back.activity.settled_at = None;
    back.activity.unsettled_at = Some(t(30));
    s.apply(Update::ThreadUpserted(back));
    assert_eq!(
        row_ids(&s.sidebar_list().groups[0].rows),
        ids(&["back", "fresh"])
    );
}

// ---- Done --------------------------------------------------------------------------------

#[test]
fn finishing_moves_a_thread_to_the_top_with_a_done_tag() {
    let mut s = world(vec![
        finished("a", "app-mac", 1, 10),
        working("b", "docs", 5),
    ]);
    assert!(s.sidebar_list().groups[0].rows.iter().all(|r| !r.done));

    // `b`'s run finishes at minute 20; nobody has looked since minute 6.
    let mut b = finished("b", "docs", 5, 20);
    b.activity.last_visited_at = Some(t(6));
    s.apply(Update::ThreadUpserted(b));
    let list = s.sidebar_list();
    assert_eq!(list.working.count, 0);
    assert_eq!(row_ids(&list.groups[0].rows), ids(&["b", "a"]));
    assert!(list.groups[0].rows[0].done);
    assert!(!list.groups[0].rows[1].done);
}

#[test]
fn only_a_clean_finish_nobody_saw_is_done() {
    let unseen = |f: &dyn Fn(&mut ThreadShell)| {
        let mut shell = finished("x", "docs", 1, 10);
        shell.activity.last_visited_at = Some(t(5));
        f(&mut shell);
        shell.has_unseen_completion()
    };
    assert!(unseen(&|_| {}));
    assert!(
        !unseen(&|s| s.activity.last_visited_at = Some(t(10))),
        "seen"
    );
    assert!(
        !unseen(&|s| s.activity.last_visited_at = None),
        "server keeps no visits"
    );
    assert!(
        !unseen(&|s| s.activity.run_completed_at = None),
        "never finished"
    );
    assert!(!unseen(&|s| s.session = Some(SessionStatus::Interrupted)));
    assert!(!unseen(&|s| s.session = Some(SessionStatus::Stopped)));

    // Failed, waiting and running threads show their own status instead.
    let mut failed = finished("f", "docs", 1, 10);
    failed.activity.last_visited_at = Some(t(5));
    failed.session = Some(SessionStatus::Error);
    let mut asking = finished("q", "docs", 1, 10);
    asking.activity.last_visited_at = Some(t(5));
    asking.has_pending_approval = true;
    let s = world(vec![failed, asking]);
    assert!(s.sidebar_list().groups[0].rows.iter().all(|r| !r.done));
}

#[test]
fn opening_a_thread_reads_it_and_the_tag_clears() {
    let mut done = finished("a", "docs", 1, 10);
    done.activity.last_visited_at = Some(t(5));
    let mut s = world(vec![done]);
    assert!(s.sidebar_list().groups[0].rows[0].done);

    s.select(&ThreadId::new("a"));
    let visit = s.pending_visit(t(40));
    assert_eq!(
        visit,
        Some(Command::VisitThread {
            thread_id: ThreadId::new("a"),
            visited_at: t(40),
            opened: true,
            search_query: None,
        })
    );
    assert!(!s.sidebar_list().groups[0].rows[0].done, "cleared at once");
    assert_eq!(s.pending_visit(t(41)), None, "told once");
}

#[test]
fn a_run_that_finishes_on_the_open_thread_is_read_right_away() {
    let mut s = world(vec![working("a", "docs", 5)]);
    s.select(&ThreadId::new("a"));
    s.pending_visit(t(6));

    let mut finished = finished("a", "docs", 5, 20);
    finished.activity.last_visited_at = Some(t(6));
    s.apply(Update::ThreadUpserted(finished));
    assert!(s.sidebar_list().groups[0].rows[0].done);
    assert_eq!(
        s.pending_visit(t(21)),
        Some(Command::VisitThread {
            thread_id: ThreadId::new("a"),
            visited_at: t(21),
            opened: false,
            search_query: None,
        })
    );
    assert!(!s.sidebar_list().groups[0].rows[0].done);
}

#[test]
fn a_server_clock_ahead_of_ours_cannot_leave_the_thread_unread() {
    let mut ahead = finished("a", "docs", 1, 50);
    ahead.activity.last_visited_at = Some(t(5));
    let mut s = world(vec![ahead]);
    s.select(&ThreadId::new("a"));
    assert_eq!(
        s.pending_visit(t(10)),
        Some(Command::VisitThread {
            thread_id: ThreadId::new("a"),
            visited_at: t(50),
            opened: true,
            search_query: None,
        })
    );
    assert!(!s.sidebar_list().groups[0].rows[0].done);
}

#[test]
fn the_draft_page_and_deselecting_report_nothing_and_reopening_reports_again() {
    let mut s = world(vec![finished("a", "docs", 1, 2)]);
    assert_eq!(s.pending_visit(t(3)), None, "nothing open");
    s.select(&ThreadId::new("a"));
    assert!(s.pending_visit(t(3)).is_some());
    s.start_draft(DraftTarget::Project(ProjectId::new("docs")));
    assert_eq!(s.pending_visit(t(4)), None);
    s.select(&ThreadId::new("a"));
    assert!(matches!(
        s.pending_visit(t(5)),
        Some(Command::VisitThread { opened: true, .. })
    ));
}

// ---- hidden archived ---------------------------------------------------------------------

#[test]
fn archived_projects_and_threads_are_counted_until_shown() {
    let mut archived = finished("old", "docs", 1, 2);
    archived.archived = true;
    let mut s = world(vec![archived, finished("a", "app-mac", 1, 2)]);
    let mut gone = project("notes", "yoga", "notes", None);
    gone.archived = true;
    s.apply(Update::ProjectUpserted(gone));

    let list = s.sidebar_list();
    assert_eq!(list.archived_hidden, 2);
    assert_eq!(row_ids(&list.groups[0].rows), ids(&["a"]));

    s.set_list_mode(SidebarListMode::ByMachine);
    let list = s.sidebar_list();
    assert_eq!(list.groups[1].archived_projects, 1, "yoga's notes");

    s.toggle_show_archived();
    let list = s.sidebar_list();
    assert_eq!(list.archived_hidden, 0);
    assert_eq!(row_ids(&list.groups[0].rows).len(), 2);
}

// ---- pinned, snoozed, and the working grace -----------------------------------------------

fn pinned(id: &str, project: &str, at: i64, key: Option<&str>) -> ThreadShell {
    let mut shell = finished(id, project, 1, 2);
    shell.activity.pinned_at = Some(t(at));
    shell.activity.pin_order_key = key.map(str::to_owned);
    shell
}

fn snoozed(id: &str, project: &str, from: i64, until: DateTime<Utc>) -> ThreadShell {
    let mut shell = finished(id, project, 1, 2);
    shell.activity.snoozed_at = Some(t(from));
    shell.activity.snoozed_until = Some(until);
    shell
}

#[test]
fn pinned_threads_lead_in_pin_order_whatever_the_layout() {
    let mut s = world(vec![
        pinned("late-key", "docs", 5, Some("b")),
        pinned("early-key", "app-mac", 4, Some("a")),
        pinned("keyless-new", "notes", 9, None),
        pinned("keyless-old", "notes", 3, None),
        finished("plain", "docs", 1, 8),
    ]);
    for mode in SidebarListMode::ALL {
        s.set_list_mode(mode);
        let list = s.sidebar_list_at(t(10));
        assert_eq!(
            row_ids(&list.pinned),
            ids(&["early-key", "late-key", "keyless-new", "keyless-old"]),
            "{mode:?}: keyed first by key, then the rest newest pin first"
        );
        let in_groups: Vec<String> = list.groups.iter().flat_map(|g| row_ids(&g.rows)).collect();
        assert_eq!(
            in_groups,
            ids(&["plain"]),
            "{mode:?}: pinned threads are not listed twice"
        );
    }
    // They sit first in keyboard order too.
    assert_eq!(s.navigation_order()[0], ThreadId::new("early-key"));
}

#[test]
fn a_pinned_thread_that_is_running_or_settled_follows_the_stronger_section() {
    let mut running = working("run", "docs", 3);
    running.activity.pinned_at = Some(t(1));
    let mut gone = settled("gone", "docs", 4);
    gone.activity.pinned_at = Some(t(1));
    let s = world(vec![running, gone]);
    let list = s.sidebar_list_at(t(10));
    // T3's order: snoozed, then settled, then pinned, then the rest (Working is for unpinned).
    assert_eq!(row_ids(&list.pinned), ids(&["run"]));
    assert_eq!(
        row_ids(&list.settled.rows),
        Vec::<String>::new(),
        "collapsed shelf"
    );
    assert_eq!(list.settled.count, 1);
    assert_eq!(list.working.count, 0);
}

#[test]
fn a_snoozed_thread_waits_on_its_shelf_soonest_wake_first_and_comes_back_at_wake_time() {
    let mut s = world(vec![
        snoozed("later", "docs", 5, t(100)),
        snoozed("sooner", "docs", 5, t(60)),
        finished("awake", "docs", 1, 8),
    ]);
    s.toggle_snoozed_expanded();
    let list = s.sidebar_list_at(t(10));
    assert_eq!(list.snoozed.count, 2);
    assert_eq!(row_ids(&list.snoozed.rows), ids(&["sooner", "later"]));
    assert_eq!(row_ids(&list.groups[0].rows), ids(&["awake"]));
    assert_eq!(
        s.next_wake(t(10)),
        Some(t(60)),
        "the UI wakes the list for the snooze"
    );

    // After the wake time the thread is back in the list, with no server round trip.
    let list = s.sidebar_list_at(t(61));
    assert_eq!(row_ids(&list.snoozed.rows), ids(&["later"]));
    assert_eq!(row_ids(&list.groups[0].rows), ids(&["awake", "sooner"]));
}

#[test]
fn an_indefinite_snooze_never_wakes_by_the_clock() {
    let s = world(vec![snoozed("held", "docs", 5, snooze::indefinite())]);
    assert_eq!(s.sidebar_list_at(t(100_000)).snoozed.count, 1);
    assert_eq!(s.next_wake(t(10)), None);
}

#[test]
fn a_snoozed_thread_wakes_early_when_it_needs_the_user() {
    let mut approval = snoozed("approval", "docs", 5, t(500));
    approval.has_pending_approval = true;
    approval.activity.pending_request = Some(PendingRequest {
        is_question: false,
        created_at: t(6),
    });
    let mut new_question = snoozed("new-question", "docs", 5, t(500));
    new_question.activity.pending_request = Some(PendingRequest {
        is_question: true,
        created_at: t(6),
    });
    let mut old_question = snoozed("old-question", "docs", 5, t(500));
    old_question.activity.pending_request = Some(PendingRequest {
        is_question: true,
        created_at: t(4),
    });
    let mut failed = snoozed("failed", "docs", 5, t(500));
    failed.session = Some(SessionStatus::Error);
    failed.activity.run_completed_at = Some(t(7));
    let mut guest = snoozed("guest", "docs", 5, t(500));
    guest.activity.pending_guest_messages = 1;
    let s = world(vec![approval, new_question, old_question, failed, guest]);
    let list = s.sidebar_list_at(t(10));
    // A question that was already open when the snooze began means "ask me later".
    assert_eq!(row_ids(&list.snoozed.rows), Vec::<String>::new());
    assert_eq!(list.snoozed.count, 1);
    let awake: Vec<String> = list.groups[0]
        .rows
        .iter()
        .map(|r| r.thread.id.0.clone())
        .collect();
    for id in ["approval", "new-question", "failed", "guest"] {
        assert!(awake.contains(&id.to_string()), "{id} woke: {awake:?}");
    }
    assert!(!awake.contains(&"old-question".to_string()));
}

#[test]
fn snoozing_is_not_offered_while_waiting_on_an_approval_or_a_message_is_starting() {
    let mut waiting = finished("waiting", "docs", 1, 2);
    waiting.activity.pending_request = Some(PendingRequest {
        is_question: false,
        created_at: t(3),
    });
    let mut asking = finished("asking", "docs", 1, 2);
    asking.activity.pending_request = Some(PendingRequest {
        is_question: true,
        created_at: t(3),
    });
    let mut just_sent = finished("just-sent", "docs", 1, 2);
    just_sent.activity.last_user_message_at = Some(t(10));
    let s = world(vec![
        waiting,
        asking,
        just_sent,
        finished("calm", "docs", 1, 2),
    ]);
    let now = t(10) + chrono::Duration::seconds(30);
    let until = now + chrono::Duration::hours(1);
    let offered = |id: &str| s.snooze_thread(&ThreadId::new(id), until, now).is_some();
    assert!(!offered("waiting"), "an approval is open");
    assert!(offered("asking"), "a question may be put off");
    assert!(!offered("just-sent"), "its run is about to start");
    assert!(offered("calm"));
    assert!(
        s.snooze_thread(
            &ThreadId::new("calm"),
            now - chrono::Duration::minutes(1),
            now
        )
        .is_none(),
        "not a time that has passed"
    );
}

#[test]
fn a_thread_that_stops_working_stays_in_working_for_two_seconds() {
    let mut s = world(vec![working("w", "docs", 1)]);
    s.tick(t(10));
    assert_eq!(s.sidebar_list_at(t(10)).working.count, 1);

    // The run ends: the server says idle, but the thread holds its place a moment.
    let mut done = finished("w", "docs", 1, 10);
    done.activity.last_user_message_at = Some(t(1));
    s.apply(Update::ThreadUpserted(done));
    let now = t(10);
    s.tick(now);
    assert_eq!(s.sidebar_list_at(now).working.count, 1, "held");
    assert_eq!(s.next_wake(now), Some(now + chrono::Duration::seconds(2)));
    let later = now + chrono::Duration::milliseconds(2_100);
    s.tick(later);
    let list = s.sidebar_list_at(later);
    assert_eq!(list.working.count, 0);
    assert_eq!(row_ids(&list.groups[0].rows), ids(&["w"]));
    assert_eq!(s.next_wake(later), None);
}

#[test]
fn a_removed_thread_forgets_its_working_hold() {
    let mut s = world(vec![working("w", "docs", 1)]);
    s.tick(t(10));
    s.apply(Update::ThreadRemoved(ThreadId::new("w")));
    s.tick(t(10));
    assert_eq!(s.next_wake(t(10)), None);

    // Back as a finished thread, it starts with no hold to carry it through a grace.
    let mut done = finished("w", "docs", 1, 10);
    done.activity.last_user_message_at = Some(t(1));
    s.apply(Update::ThreadUpserted(done));
    s.tick(t(10));
    assert_eq!(s.sidebar_list_at(t(10)).working.count, 0);
}

#[test]
fn the_exit_grace_does_not_hold_a_thread_that_needs_the_user_or_was_moved() {
    for (name, edit) in [
        (
            "approval",
            Box::new(|t: &mut ThreadShell| {
                t.has_pending_approval = true;
                t.activity.pending_request = Some(PendingRequest {
                    is_question: false,
                    created_at: super::tests::t(10),
                });
            }) as Box<dyn Fn(&mut ThreadShell)>,
        ),
        (
            "settled",
            Box::new(|t: &mut ThreadShell| t.activity.settled = true),
        ),
        (
            "pinned",
            Box::new(|t: &mut ThreadShell| t.activity.pinned_at = Some(super::tests::t(10))),
        ),
    ] {
        let mut s = world(vec![working("w", "docs", 1)]);
        s.tick(t(10));
        let mut next = finished("w", "docs", 1, 10);
        edit(&mut next);
        s.apply(Update::ThreadUpserted(next));
        s.tick(t(10));
        assert_eq!(s.sidebar_list_at(t(10)).working.count, 0, "{name}");
    }
}

#[test]
fn a_run_that_ended_long_ago_gets_no_grace_and_a_plan_waiting_on_the_user_is_not_working() {
    // Seen as running by the very first look, ended a minute and a half before: no grace.
    let mut s = world(vec![working("w", "docs", 1)]);
    s.tick(t(0));
    let mut done = finished("w", "docs", 1, 5);
    done.activity.last_user_message_at = Some(t(1));
    s.apply(Update::ThreadUpserted(done));
    s.tick(t(7));
    assert_eq!(s.sidebar_list_at(t(7)).working.count, 0);

    // Plan mode with a plan to act on: the user's move, so the thread is not Working.
    let mut plan = working("plan", "docs", 1);
    plan.activity.plan_ready = true;
    let s = world(vec![plan, working("busy", "docs", 2)]);
    let list = s.sidebar_list_at(t(10));
    assert_eq!(list.working.count, 1);
    assert_eq!(row_ids(&list.groups[0].rows), ids(&["plan"]));
    // While its run is still active it is working, plan or not.
    let mut plan_running = working("plan", "docs", 1);
    plan_running.activity.plan_ready = true;
    plan_running.activity.run_active = true;
    let s = world(vec![plan_running]);
    assert!(s.is_working(&ThreadId::new("plan")));
}

#[test]
fn pinned_projects_lead_the_by_project_list() {
    let mut s = world(vec![
        finished("a", "app-mac", 1, 5),
        finished("n", "notes", 1, 6),
        finished("d", "docs", 1, 7),
    ]);
    s.set_list_mode(SidebarListMode::ByProject);
    let order = |s: &AppState| -> Vec<String> {
        s.sidebar_list()
            .groups
            .iter()
            .map(|g| g.label.clone())
            .collect()
    };
    assert_eq!(order(&s), ["app", "docs", "notes"]);
    // Pinning a project on one machine pins the group it is in.
    s.apply(Update::ProjectUpserted(Project {
        pinned: true,
        ..project("notes", "yoga", "notes", None)
    }));
    assert_eq!(order(&s), ["notes", "app", "docs"]);
    assert!(s.sidebar_list().groups[0].pinned);
    s.apply(Update::ProjectUpserted(Project {
        pinned: true,
        ..project(
            "app-yoga",
            "yoga",
            "app-checkout",
            Some("github.com/acme/app"),
        )
    }));
    assert_eq!(
        order(&s),
        ["app", "notes", "docs"],
        "pinned ones by name, then the rest"
    );
}

// ---- tasks and subagents are not in the list --------------------------------------------

/// A thread a parent started with `delegate_task` (or a provider spawned): `subagent` lineage.
fn task_of(id: &str, project: &str, parent: &str) -> ThreadShell {
    let mut shell = thread(id, project);
    shell.lineage = Lineage {
        parent: Some(ThreadId::new(parent)),
        subagent: true,
        ..Default::default()
    };
    shell
}

fn every_row_id(list: &SidebarList<'_>) -> Vec<String> {
    let mut all = row_ids(&list.pinned);
    for group in &list.groups {
        all.extend(row_ids(&group.rows));
    }
    for shelf in [&list.working, &list.snoozed, &list.settled] {
        all.extend(row_ids(&shelf.rows));
    }
    all
}

#[test]
fn workspace_filters_all_sidebar_sections_and_navigation_across_machines() {
    let rows = |project| {
        let mut pinned = thread(&format!("{project}-pinned"), project);
        pinned.activity.pinned_at = Some(t(1));
        let mut snoozed = thread(&format!("{project}-snoozed"), project);
        snoozed.activity.snoozed_until = Some(Utc::now() + chrono::TimeDelta::days(1));
        [
            thread(&format!("{project}-main"), project),
            pinned,
            working(&format!("{project}-working"), project, 1),
            snoozed,
            settled(&format!("{project}-settled"), project, 1),
        ]
    };
    let mut s = world(
        rows("app-mac")
            .into_iter()
            .chain(rows("docs"))
            .chain([thread("app-yoga-main", "app-yoga")])
            .collect(),
    );
    s.apply(Update::ProjectUpserted(Project {
        archived: true,
        ..project("notes", "yoga", "notes", None)
    }));
    s.toggle_working_expanded();
    s.toggle_snoozed_expanded();
    s.toggle_settled_expanded();
    let selected = ThreadId::new("docs-main");
    s.select(&selected);
    let work = s.create_workspace("Work").unwrap();
    s.assign_project_workspace("repo:github.com/acme/app", Some(&work));

    for mode in SidebarListMode::ALL {
        s.set_list_mode(mode);
        let all_order = s.navigation_order();
        assert_eq!(all_order.len(), 11);
        s.set_active_workspace(Some(&work));
        let list = s.sidebar_list();
        assert_eq!(row_ids(&list.pinned), ["app-mac-pinned"], "{mode:?}");
        assert_eq!(row_ids(&list.working.rows), ["app-mac-working"], "{mode:?}");
        assert_eq!(row_ids(&list.snoozed.rows), ["app-mac-snoozed"], "{mode:?}");
        assert_eq!(row_ids(&list.settled.rows), ["app-mac-settled"], "{mode:?}");
        assert_eq!(list.archived_hidden, 0, "{mode:?}");
        assert!(list.groups.iter().all(|group| group.archived_projects == 0));
        let mut projects: Vec<_> = list
            .groups
            .iter()
            .flat_map(|group| group.projects.iter().map(|p| p.id.as_str()))
            .collect();
        projects.sort_unstable();
        assert_eq!(projects, ["app-mac", "app-yoga"], "{mode:?}");
        let mut visible: Vec<_> = s.navigation_order().into_iter().map(|id| id.0).collect();
        visible.sort_unstable();
        assert_eq!(
            visible,
            [
                "app-mac-main",
                "app-mac-pinned",
                "app-mac-settled",
                "app-mac-snoozed",
                "app-mac-working",
                "app-yoga-main",
            ],
            "{mode:?}"
        );
        assert_eq!(s.selected(), Some(&selected));
        s.set_active_workspace(None);
        assert_eq!(s.navigation_order(), all_order, "{mode:?}");
    }
}

#[test]
fn delegated_children_are_in_no_list_mode() {
    let mut s = world(vec![
        finished("parent", "app-mac", 1, 5),
        task_of("child", "app-mac", "parent"),
    ]);
    s.toggle_working_expanded();
    for mode in [
        SidebarListMode::Merged,
        SidebarListMode::ByMachine,
        SidebarListMode::ByProject,
    ] {
        s.set_list_mode(mode);
        assert_eq!(
            every_row_id(&s.sidebar_list()),
            ids(&["parent"]),
            "{mode:?}"
        );
    }
}

#[test]
fn delegated_children_are_not_in_working_settled_pinned_or_snoozed() {
    let mut running = task_of("running", "app-mac", "parent");
    running.session = Some(SessionStatus::Running);
    running.activity.run_requested_at = Some(t(3));
    let mut done = task_of("done", "app-mac", "parent");
    done.activity.settled = true;
    done.activity.settled_at = Some(t(4));
    let mut pinned = task_of("pinned", "app-mac", "parent");
    pinned.activity.pinned_at = Some(t(2));
    let mut snoozed = task_of("snoozed", "app-mac", "parent");
    snoozed.activity.snoozed_until = Some(t(10_000));
    let mut s = world(vec![
        finished("parent", "app-mac", 1, 5),
        running,
        done,
        pinned,
        snoozed,
    ]);
    s.toggle_working_expanded();
    let list = s.sidebar_list_at(t(6));
    assert_eq!(every_row_id(&list), ids(&["parent"]));
    assert_eq!(list.working.count, 1);
    assert_eq!(list.settled.count, 0);
}

#[test]
fn keyboard_navigation_skips_delegated_children() {
    let mut child = task_of("child", "app-mac", "a");
    child.activity.run_completed_at = Some(t(3));
    let mut s = world(vec![
        finished("a", "app-mac", 1, 5),
        child,
        finished("b", "app-mac", 1, 4),
    ]);
    assert_eq!(
        s.navigation_order(),
        vec![ThreadId::new("a"), ThreadId::new("b")]
    );
    s.select(&ThreadId::new("child"));
    // From inside a task, "next" moves on from the thread that started it.
    s.select_next();
    assert_eq!(s.selected(), Some(&ThreadId::new("b")));
}

#[test]
fn side_chats_and_workflow_steps_are_not_listed_either() {
    let mut chat = thread("chat", "app-mac");
    chat.lineage.side_chat = true;
    let mut step = thread("step", "app-mac");
    step.lineage.workflow_step = true;
    let s = world(vec![thread("plain", "app-mac"), chat, step]);
    assert_eq!(every_row_id(&s.sidebar_list()), ids(&["plain"]));
}

#[test]
fn a_fork_keeps_its_own_row() {
    let mut fork = thread("fork", "app-mac");
    fork.lineage.parent = Some(ThreadId::new("parent"));
    let s = world(vec![thread("parent", "app-mac"), fork]);
    assert_eq!(every_row_id(&s.sidebar_list()).len(), 2);
}

#[test]
fn a_task_delegated_from_a_known_thread_is_under_it_and_otherwise_listed() {
    let delegated = |id: &str, project: &str, parent: &str| {
        let mut shell = thread(id, project);
        shell.lineage.delegated_from = Some(DelegatedFrom {
            environment_id: EnvironmentId::new("mac"),
            thread_id: ThreadId::new(parent),
            title: "From the Mac".into(),
        });
        shell
    };
    let mut s = world(vec![
        thread("parent", "app-mac"),
        delegated("under", "notes", "parent"),
        delegated("orphan", "notes", "elsewhere"),
    ]);
    s.toggle_working_expanded();
    assert_eq!(
        every_row_id(&s.sidebar_list()).len(),
        2,
        "{:?}",
        every_row_id(&s.sidebar_list())
    );
    let listed = every_row_id(&s.sidebar_list());
    assert!(listed.contains(&"orphan".to_string()));
    assert!(!listed.contains(&"under".to_string()));
}

#[test]
fn archived_children_are_not_counted_as_hidden_archives() {
    let mut child = task_of("child", "app-mac", "parent");
    child.archived = true;
    let s = world(vec![thread("parent", "app-mac"), child]);
    assert_eq!(s.sidebar_list().archived_hidden, 0);
}

// ---- the row's own controls --------------------------------------------------------------

/// The controls a row shows in place of its age while the pointer is over it, after T3's row:
/// snooze and settle in the list, un-settle on the Settled shelf, wake on the Snoozed one.
#[test]
fn a_row_offers_the_controls_its_section_allows() {
    let mut approval = finished("approval", "docs", 1, 2);
    approval.has_pending_approval = true;
    approval.activity.pending_request = Some(PendingRequest {
        is_question: false,
        created_at: t(3),
    });
    let mut archived = finished("archived", "docs", 1, 2);
    archived.archived = true;
    let mut raised_hand = snoozed("raised-hand", "docs", 5, t(100));
    raised_hand.activity.pending_request = Some(PendingRequest {
        is_question: true,
        created_at: t(6),
    });
    let mut s = world(vec![
        finished("calm", "docs", 1, 2),
        working("running", "docs", 9),
        approval,
        settled("settled", "docs", 4),
        snoozed("snoozed", "docs", 5, t(100)),
        raised_hand,
        archived,
    ]);
    s.toggle_show_archived();
    s.toggle_settled_expanded();
    s.toggle_snoozed_expanded();
    s.toggle_working_expanded();
    let now = t(10);
    s.tick(now);
    let list = s.sidebar_list_at(now);
    let all: Vec<&SidebarRow<'_>> = list
        .groups
        .iter()
        .flat_map(|g| &g.rows)
        .chain(&list.working.rows)
        .chain(&list.settled.rows)
        .chain(&list.snoozed.rows)
        .collect();
    let triage = |id: &str| {
        all.iter()
            .find(|r| r.thread.id.0 == id)
            .unwrap_or_else(|| panic!("{id} listed"))
            .triage
    };
    assert_eq!(
        triage("calm"),
        RowTriage::Open {
            settle: true,
            snooze: true
        }
    );
    assert_eq!(
        triage("running"),
        RowTriage::Open {
            settle: false,
            snooze: true
        },
        "a running thread cannot be settled yet, but can be put off"
    );
    assert_eq!(
        triage("approval"),
        RowTriage::Open {
            settle: false,
            snooze: false
        },
        "the agent waits on the user"
    );
    assert_eq!(triage("settled"), RowTriage::Settled);
    assert_eq!(triage("snoozed"), RowTriage::Snoozed);
    assert_eq!(triage("archived"), RowTriage::Archived);
    assert_eq!(
        triage("raised-hand"),
        RowTriage::Snoozed,
        "back in the list because it needs the user, but still snoozed: wake, as its menu says"
    );
}

/// T3's `thread.settle` key (⌘⇧S) settles the open thread, or brings a settled one back.
#[test]
fn the_settle_key_toggles_the_open_thread() {
    let mut s = world(vec![
        finished("calm", "docs", 1, 2),
        settled("gone", "docs", 4),
        working("running", "docs", 3),
    ]);
    assert_eq!(s.toggle_selected_settled(), None, "nothing open");
    s.select(&ThreadId::new("running"));
    assert!(!s.can_settle(&ThreadId::new("running")));
    assert_eq!(
        s.toggle_selected_settled(),
        None,
        "a running thread is not offered, as in the row and the menu"
    );
    s.select(&ThreadId::new("calm"));
    assert_eq!(
        s.toggle_selected_settled(),
        Some(Command::SetThreadSettled {
            thread_id: ThreadId::new("calm"),
            settled: true
        })
    );
    s.select(&ThreadId::new("gone"));
    assert_eq!(
        s.toggle_selected_settled(),
        Some(Command::SetThreadSettled {
            thread_id: ThreadId::new("gone"),
            settled: false
        })
    );
}
