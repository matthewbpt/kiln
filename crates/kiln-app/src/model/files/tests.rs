use chrono::{TimeZone, Utc};

use crate::model::*;

fn eid(id: &str) -> EnvironmentId {
    EnvironmentId::new(id)
}

fn tid(id: &str) -> ThreadId {
    ThreadId::new(id)
}

fn root(cwd: &str) -> WorkspaceRoot {
    WorkspaceRoot {
        environment_id: eid("local"),
        cwd: cwd.into(),
    }
}

fn file(cwd: &str, path: &str) -> FileRef {
    FileRef::new(&root(cwd), path)
}

fn dir(path: &str) -> FileEntry {
    FileEntry {
        path: path.into(),
        kind: EntryKind::Directory,
        ignored: false,
    }
}

fn leaf(path: &str) -> FileEntry {
    FileEntry {
        path: path.into(),
        kind: EntryKind::File,
        ignored: false,
    }
}

fn text(contents: &str) -> FileBody {
    FileBody::Text {
        contents: contents.into(),
        byte_length: contents.len() as u64,
        truncated: false,
    }
}

fn names(tree: &FileTree) -> Vec<String> {
    tree.rows()
        .iter()
        .map(|r| format!("{}{}", "  ".repeat(r.depth), r.name))
        .collect()
}

// ---- the tree ---------------------------------------------------------------------------------

#[test]
fn the_top_level_is_listed_once() {
    let mut tree = FileTree::default();
    assert_eq!(tree.open_root(), vec![String::new()]);
    // Asking again while the first answer is on its way lists nothing more.
    assert!(tree.open_root().is_empty());
    assert!(matches!(tree.rows()[0].kind, RowKind::Loading));
    tree.apply("", Ok(vec![leaf("a.rs")]));
    assert!(tree.open_root().is_empty());
}

#[test]
fn folders_come_first_then_files_by_name_ignoring_case() {
    let mut tree = FileTree::default();
    tree.open_root();
    tree.apply(
        "",
        Ok(vec![
            leaf("b.rs"),
            dir("src"),
            leaf("A.rs"),
            dir("Docs"),
            leaf(".gitignore"),
        ]),
    );
    assert_eq!(names(&tree), ["Docs", "src", ".gitignore", "A.rs", "b.rs"]);
}

#[test]
fn a_folder_is_listed_when_first_opened_and_not_again() {
    let mut tree = FileTree::default();
    tree.open_root();
    tree.apply("", Ok(vec![dir("src"), leaf("a.rs")]));

    assert_eq!(tree.toggle("src"), vec!["src".to_string()]);
    // The folder shows a loading row until its listing arrives.
    assert_eq!(names(&tree), ["src", "  ", "a.rs"]);
    assert!(matches!(tree.rows()[1].kind, RowKind::Loading));
    tree.apply("src", Ok(vec![leaf("src/main.rs"), dir("src/ui")]));
    assert_eq!(names(&tree), ["src", "  ui", "  main.rs", "a.rs"]);

    // Closing and opening it again uses what it has.
    assert!(tree.toggle("src").is_empty());
    assert_eq!(names(&tree), ["src", "a.rs"]);
    assert!(tree.toggle("src").is_empty());
    assert!(tree.is_expanded("src"));
}

#[test]
fn an_empty_folder_says_so_and_a_failed_one_can_be_tried_again() {
    let mut tree = FileTree::default();
    tree.open_root();
    tree.apply("", Ok(vec![dir("empty"), dir("locked")]));
    tree.toggle("empty");
    tree.apply("empty", Ok(vec![]));
    assert!(matches!(tree.rows()[1].kind, RowKind::Empty));

    tree.toggle("locked");
    tree.apply("locked", Err("permission denied".into()));
    let rows = tree.rows();
    let failed = rows.iter().find(|r| matches!(r.kind, RowKind::Failed(_)));
    assert_eq!(
        failed.map(|r| &r.kind),
        Some(&RowKind::Failed("permission denied".into()))
    );
    // Closing it and opening it again asks again.
    tree.toggle("locked");
    assert_eq!(tree.toggle("locked"), vec!["locked".to_string()]);
}

#[test]
fn ignored_entries_keep_their_flag() {
    let mut tree = FileTree::default();
    tree.open_root();
    tree.apply(
        "",
        Ok(vec![
            FileEntry {
                ignored: true,
                ..dir("target")
            },
            leaf("a.rs"),
        ]),
    );
    let rows = tree.rows();
    assert!(rows[0].ignored && !rows[1].ignored);
}

#[test]
fn a_listing_keeps_only_the_folders_own_children() {
    let mut tree = FileTree::default();
    tree.open_root();
    tree.apply("", Ok(vec![leaf("a.rs"), leaf("src/deep.rs"), dir("src")]));
    assert_eq!(names(&tree), ["src", "a.rs"]);
}

#[test]
fn revealing_a_file_opens_the_folders_above_it() {
    let mut tree = FileTree::default();
    let load = tree.reveal("crates/app/src/main.rs");
    assert_eq!(load, ["", "crates", "crates/app", "crates/app/src"]);
    tree.apply("", Ok(vec![dir("crates")]));
    tree.apply("crates", Ok(vec![dir("crates/app"), dir("crates/other")]));
    tree.apply("crates/app", Ok(vec![dir("crates/app/src")]));
    tree.apply("crates/app/src", Ok(vec![leaf("crates/app/src/main.rs")]));
    assert_eq!(
        names(&tree),
        ["crates", "  app", "    src", "      main.rs", "  other"]
    );
    // A second reveal of something already loaded lists nothing.
    assert!(tree.reveal("crates/app/src/main.rs").is_empty());
}

#[test]
fn a_refresh_lists_the_open_folders_and_forgets_the_ones_that_vanished() {
    let mut tree = FileTree::default();
    tree.open_root();
    tree.apply("", Ok(vec![dir("a"), dir("b")]));
    tree.toggle("a");
    tree.apply("a", Ok(vec![dir("a/inner")]));
    tree.toggle("a/inner");
    tree.apply("a/inner", Ok(vec![leaf("a/inner/x.rs")]));
    tree.toggle("b");
    tree.apply("b", Ok(vec![leaf("b/y.rs")]));

    // What shows stays up while the folders are read again.
    assert_eq!(tree.refresh(), ["", "a", "a/inner", "b"]);
    assert_eq!(names(&tree), ["a", "  inner", "    x.rs", "b", "  y.rs"]);

    // `a` is gone, `b` is still there with a new file.
    tree.apply("", Ok(vec![dir("b")]));
    tree.apply("b", Ok(vec![leaf("b/y.rs"), leaf("b/z.rs")]));
    assert_eq!(names(&tree), ["b", "  y.rs", "  z.rs"]);
    assert!(!tree.is_expanded("a") && !tree.is_expanded("a/inner"));
    // If it comes back it starts closed and unlisted.
    tree.apply("", Ok(vec![dir("a"), dir("b")]));
    assert_eq!(names(&tree)[0], "a");
    assert_eq!(tree.toggle("a"), vec!["a".to_string()]);
}

#[test]
fn a_late_listing_for_a_folder_that_is_gone_is_dropped() {
    let mut tree = FileTree::default();
    tree.open_root();
    tree.apply("", Ok(vec![dir("a")]));
    tree.toggle("a");
    tree.apply("", Ok(vec![leaf("b.rs")]));
    // The answer for `a` was still on its way when the folder vanished.
    tree.apply("a", Ok(vec![leaf("a/x.rs")]));
    assert_eq!(names(&tree), ["b.rs"]);
    // If it returns it is listed afresh.
    tree.apply("", Ok(vec![dir("a")]));
    assert_eq!(tree.toggle("a"), vec!["a".to_string()]);
}

// ---- tabs -------------------------------------------------------------------------------------

#[test]
fn opening_a_file_adds_a_tab_brings_it_up_and_reads_it() {
    let mut files = FilesState::default();
    let t = tid("t1");
    assert!(files.tabs(&t).is_empty(), "no tab bar without a file");
    assert_eq!(files.active_tab(&t), TabId::Chat);

    let main = file("/w", "src/main.rs");
    let commands = files.open_file(&t, main.clone());
    assert_eq!(
        commands,
        vec![Command::ReadFile {
            environment_id: eid("local"),
            cwd: "/w".into(),
            path: "src/main.rs".into(),
        }]
    );
    let tabs = files.tabs(&t);
    assert_eq!(tabs.len(), 2);
    assert_eq!(tabs[0].id, TabId::Chat);
    assert!(!tabs[0].active && tabs[1].active);
    assert_eq!(tabs[1].label, "main.rs");
    assert!(files.doc(&main).unwrap().loading);

    // Opening it again does not add a second tab.
    files.open_file(&t, main.clone());
    assert_eq!(files.tabs(&t).len(), 2);
}

#[test]
fn a_file_is_read_again_whenever_its_tab_comes_up() {
    let mut files = FilesState::default();
    let t = tid("t1");
    let a = file("/w", "a.rs");
    let b = file("/w", "b.rs");
    files.open_file(&t, a.clone());
    files.open_file(&t, b.clone());
    files.apply_read(&a, Ok(text("one")));
    files.apply_read(&b, Ok(text("two")));
    assert!(!files.doc(&a).unwrap().loading);

    assert!(files.activate(&t, &TabId::Chat).is_empty());
    let again = files.activate(&t, &TabId::File(a.clone()));
    assert_eq!(again.len(), 1);
    // The old text stays up while the new read is under way.
    assert!(files.doc(&a).unwrap().loading);
    assert!(files.doc(&a).unwrap().body.is_some());
    // A tab that is not open cannot be brought up.
    assert!(
        files
            .activate(&t, &TabId::File(file("/w", "nope.rs")))
            .is_empty()
    );
    assert_eq!(files.active_tab(&t), TabId::File(a));
}

#[test]
fn a_file_stays_loading_until_every_read_of_it_has_answered() {
    let mut files = FilesState::default();
    let t = tid("t1");
    let a = file("/w", "a.rs");
    files.open_file(&t, a.clone());
    files.activate(&t, &TabId::Chat);
    files.activate(&t, &TabId::File(a.clone()));
    files.apply_read(&a, Ok(text("one")));
    assert!(files.doc(&a).unwrap().loading, "a second read is under way");
    files.apply_read(&a, Ok(text("one")));
    assert!(!files.doc(&a).unwrap().loading);
}

#[test]
fn a_changed_file_gets_a_new_revision_and_an_unchanged_one_does_not() {
    let mut files = FilesState::default();
    let t = tid("t1");
    let a = file("/w", "a.rs");
    files.open_file(&t, a.clone());
    files.apply_read(&a, Ok(text("one")));
    let first = files.doc(&a).unwrap().revision;
    files.apply_read(&a, Ok(text("one")));
    assert_eq!(files.doc(&a).unwrap().revision, first);
    files.apply_read(&a, Ok(text("two")));
    assert!(files.doc(&a).unwrap().revision > first);
    // A failed read drops the text and says why.
    files.apply_read(&a, Err("gone".into()));
    let doc = files.doc(&a).unwrap();
    assert!(doc.body.is_none());
    assert_eq!(doc.error.as_deref(), Some("gone"));
    // And it recovers when the file comes back.
    files.apply_read(&a, Ok(text("two")));
    assert!(files.doc(&a).unwrap().error.is_none());
}

#[test]
fn closing_the_tab_that_is_up_brings_up_its_neighbour() {
    let mut files = FilesState::default();
    let t = tid("t1");
    let (a, b, c) = (file("/w", "a"), file("/w", "b"), file("/w", "c"));
    for f in [&a, &b, &c] {
        files.open_file(&t, f.clone());
    }
    // c is up and last: closing it leaves b.
    files.close_file(&t, &c);
    assert_eq!(files.active_tab(&t), TabId::File(b.clone()));
    // Bring up a, close it: b slides into its place.
    files.activate(&t, &TabId::File(a.clone()));
    files.close_file(&t, &a);
    assert_eq!(files.active_tab(&t), TabId::File(b.clone()));
    // Closing a tab that is not up leaves the one that is.
    files.open_file(&t, c.clone());
    files.activate(&t, &TabId::Chat);
    files.close_file(&t, &c);
    assert_eq!(files.active_tab(&t), TabId::Chat);
    // The last file's tab takes the tab bar with it.
    files.close_file(&t, &b);
    assert!(files.tabs(&t).is_empty());
    assert_eq!(files.active_tab(&t), TabId::Chat);
}

#[test]
fn closing_the_up_tab_with_the_keyboard_never_closes_the_chat() {
    let mut files = FilesState::default();
    let t = tid("t1");
    assert!(!files.close_active(&t));
    files.open_file(&t, file("/w", "a"));
    files.activate(&t, &TabId::Chat);
    assert!(!files.close_active(&t));
    assert_eq!(files.tabs(&t).len(), 2);
    files.activate(&t, &TabId::File(file("/w", "a")));
    assert!(files.close_active(&t));
    assert!(files.tabs(&t).is_empty());
}

#[test]
fn close_others_keeps_one() {
    let mut files = FilesState::default();
    let t = tid("t1");
    for p in ["a", "b", "c"] {
        files.open_file(&t, file("/w", p));
    }
    files.close_others(&t, &file("/w", "b"));
    let tabs = files.tabs(&t);
    assert_eq!(
        tabs.iter().map(|t| t.label.as_str()).collect::<Vec<_>>(),
        ["Chat", "b"]
    );
}

#[test]
fn tabs_stay_with_their_thread() {
    let mut files = FilesState::default();
    let (one, two) = (tid("t1"), tid("t2"));
    files.open_file(&one, file("/w1", "a.rs"));
    assert!(files.tabs(&two).is_empty());
    files.open_file(&two, file("/w2", "b.rs"));
    files.activate(&two, &TabId::Chat);
    // Each thread keeps its own active tab.
    assert_eq!(files.active_tab(&one), TabId::File(file("/w1", "a.rs")));
    assert_eq!(files.active_tab(&two), TabId::Chat);
}

#[test]
fn the_same_file_open_in_two_threads_is_read_once_and_kept_until_both_close_it() {
    let mut files = FilesState::default();
    let (one, two) = (tid("t1"), tid("t2"));
    let shared = file("/w", "a.rs");
    files.open_file(&one, shared.clone());
    files.open_file(&two, shared.clone());
    files.apply_read(&shared, Ok(text("x")));
    files.close_file(&one, &shared);
    assert!(files.doc(&shared).is_some());
    files.close_file(&two, &shared);
    assert!(files.doc(&shared).is_none());
    // A late answer for a closed tab is dropped.
    files.apply_read(&shared, Ok(text("x")));
    assert!(files.doc(&shared).is_none());
}

#[test]
fn twin_names_say_which_folder_they_are_in() {
    let mut files = FilesState::default();
    let t = tid("t1");
    files.open_file(&t, file("/w", "src/mod.rs"));
    files.open_file(&t, file("/w", "src/ui/mod.rs"));
    files.open_file(&t, file("/w", "Cargo.toml"));
    let tabs = files.tabs(&t);
    assert_eq!(tabs[1].detail.as_deref(), Some("src"));
    assert_eq!(tabs[2].detail.as_deref(), Some("src/ui"));
    assert_eq!(tabs[3].detail, None);
}

#[test]
fn next_and_previous_tab_wrap_around_with_the_chat_first() {
    let mut files = FilesState::default();
    let t = tid("t1");
    let (a, b) = (file("/w", "a"), file("/w", "b"));
    files.open_file(&t, a.clone());
    files.open_file(&t, b.clone());
    files.activate_adjacent(&t, 1);
    assert_eq!(files.active_tab(&t), TabId::Chat);
    files.activate_adjacent(&t, 1);
    assert_eq!(files.active_tab(&t), TabId::File(a));
    files.activate_adjacent(&t, -2);
    assert_eq!(files.active_tab(&t), TabId::File(b));
}

#[test]
fn markdown_opens_as_a_preview_and_can_show_its_source() {
    let mut files = FilesState::default();
    let t = tid("t1");
    let readme = file("/w", "README.md");
    files.open_file(&t, readme.clone());
    assert_eq!(files.mode(&t, &readme), ViewMode::Preview);
    files.set_mode(&t, &readme, ViewMode::Source);
    assert_eq!(files.mode(&t, &readme), ViewMode::Source);
}

#[test]
fn a_thread_that_goes_away_takes_its_tabs_along() {
    let mut files = FilesState::default();
    let t = tid("t1");
    let a = file("/w", "a");
    files.open_file(&t, a.clone());
    files.forget_thread(&t);
    assert!(files.tabs(&t).is_empty() && files.doc(&a).is_none());
}

// ---- through the app state --------------------------------------------------------------------

fn world() -> AppState {
    let environment = |id: &str, kind| Environment {
        id: eid(id),
        label: id.into(),
        kind,
        connection: ConnectionState::Connected,
        scratch_root: None,
        pull_request_watch: false,
        pull_request_checks: false,
        telegram: false,
        terminal_threads: None,
        scheduled_tasks: Default::default(),
    };
    let project = |id: &str, env: &str, root: &str| Project {
        id: ProjectId::new(id),
        environment_id: eid(env),
        name: id.into(),
        workspace_root: root.into(),
        archived: false,
        repository_key: None,
        repository_name: None,
        repository_at_root: false,
        default_workspace: None,
        pinned: false,
        settings: Default::default(),
    };
    let thread = |id: &str, project: &str, worktree: Option<&str>| {
        let at = Utc.timestamp_opt(1_790_000_000, 0).unwrap();
        ThreadShell {
            id: tid(id),
            project_id: ProjectId::new(project),
            title: id.into(),
            session: None,
            has_pending_approval: false,
            last_error: None,
            created_at: at,
            updated_at: at,
            branch: None,
            worktree_path: worktree.map(str::to_owned),
            model: ModelSelection::new(ProviderKind::Codex, "gpt-5.5-codex"),
            runtime_mode: RuntimeMode::FullAccess,
            archived: false,
            activity: ThreadActivity::default(),
            pull_requests: Default::default(),
            issues: Default::default(),
            lineage: Default::default(),
        }
    };
    let mut state = AppState::default();
    state.apply(Update::Snapshot(Snapshot {
        environments: vec![
            environment("local", EnvironmentKind::Local),
            environment("remote", EnvironmentKind::Remote),
        ],
        projects: vec![
            project("p", "local", "/src/p"),
            project("r", "remote", "/srv/r"),
        ],
        threads: vec![
            thread("plain", "p", None),
            thread("worktree", "p", Some("/wt/feature")),
            thread("remote", "r", None),
        ],
        ..Default::default()
    }));
    state
}

#[test]
fn a_threads_files_are_its_worktrees_else_its_projects_folder() {
    let state = world();
    assert_eq!(
        state.file_root_of(&tid("plain")),
        Some(WorkspaceRoot {
            environment_id: eid("local"),
            cwd: "/src/p".into()
        })
    );
    assert_eq!(
        state.file_root_of(&tid("worktree")).unwrap().cwd,
        "/wt/feature"
    );
    // A remote thread's files are on its own machine.
    let remote = state.file_root_of(&tid("remote")).unwrap();
    assert_eq!(
        (remote.environment_id, remote.cwd.as_str()),
        (eid("remote"), "/srv/r")
    );
    assert_eq!(state.file_root_of(&tid("nope")), None);
}

#[test]
fn showing_the_files_lists_the_selected_threads_top_level() {
    let mut state = world();
    // The panel starts closed, on the changes.
    assert_eq!(
        state.right_panel(),
        RightPanel {
            open: false,
            view: PanelView::Changes
        }
    );
    // Nothing to list with no thread selected.
    assert!(state.show_right_panel(PanelView::Files).is_empty());
    state.go_to(&tid("worktree"));
    let commands = state.show_right_panel(PanelView::Files);
    assert_eq!(
        commands,
        vec![Command::ListDirectory {
            environment_id: eid("local"),
            cwd: "/wt/feature".into(),
            directory: String::new(),
        }]
    );
    // The changes view and back: it is not listed twice.
    assert!(state.show_right_panel(PanelView::Changes).is_empty());
    assert!(state.show_right_panel(PanelView::Files).is_empty());
    // Selecting another thread with the files on screen lists that thread's folder.
    state.go_to(&tid("remote"));
    assert!(matches!(
        state.ensure_tree().as_slice(),
        [Command::ListDirectory { environment_id, cwd, .. }]
            if environment_id.as_str() == "remote" && cwd == "/srv/r"
    ));
}

#[test]
fn the_tree_is_only_listed_while_it_is_on_screen() {
    let mut state = world();
    state.go_to(&tid("plain"));
    // Closed, or on the changes: selecting a thread lists nothing.
    assert!(state.ensure_tree().is_empty());
    state.show_right_panel(PanelView::Changes);
    state.go_to(&tid("worktree"));
    assert!(state.ensure_tree().is_empty());
    // Opening the files lists the folder of whatever is selected.
    assert!(matches!(
        state.show_right_panel(PanelView::Files).as_slice(),
        [Command::ListDirectory { cwd, .. }] if cwd == "/wt/feature"
    ));
    // Closed with the files up last: nothing is listed for a new selection until it is opened.
    state.close_right_panel();
    state.go_to(&tid("remote"));
    assert!(state.ensure_tree().is_empty());
    assert_eq!(state.right_panel().view, PanelView::Files);
    assert!(matches!(
        state.toggle_right_panel().as_slice(),
        [Command::ListDirectory { cwd, .. }] if cwd == "/srv/r"
    ));
    assert!(state.right_panel().shows_files());
    assert!(state.toggle_right_panel().is_empty());
    assert!(!state.right_panel().open);
}

#[test]
fn listings_and_reads_from_the_server_reach_the_tree_and_the_open_file() {
    let mut state = world();
    state.go_to(&tid("plain"));
    state.show_right_panel(PanelView::Files);
    state.apply(Update::DirectoryListed {
        environment_id: eid("local"),
        cwd: "/src/p".into(),
        directory: String::new(),
        result: Ok(vec![dir("src"), leaf("README.md")]),
    });
    let root = state.selected_file_root().unwrap();
    assert_eq!(
        names(state.files().tree(&root).unwrap()),
        ["src", "README.md"]
    );

    let commands = state.open_file("README.md");
    assert_eq!(commands.len(), 1);
    state.apply(Update::FileRead {
        environment_id: eid("local"),
        cwd: "/src/p".into(),
        path: "README.md".into(),
        result: Ok(text("# hi")),
    });
    let open = state.active_file().cloned().unwrap();
    assert_eq!(state.files().doc(&open).unwrap().body, Some(text("# hi")));
    assert_eq!(state.file_tabs().len(), 2);

    // Another thread has its own tabs, even in the same folder.
    state.go_to(&tid("worktree"));
    assert!(state.file_tabs().is_empty());
    state.go_to(&tid("plain"));
    assert_eq!(state.file_tabs().len(), 2);
}

#[test]
fn close_shortcut_does_nothing_on_the_chat_and_rereads_the_tab_it_lands_on() {
    let mut state = world();
    state.go_to(&tid("plain"));
    assert_eq!(state.close_active_file_tab(), None);
    state.open_file("a.rs");
    state.open_file("b.rs");
    let commands = state.close_active_file_tab().expect("a file tab was up");
    assert!(matches!(
        commands.as_slice(),
        [Command::ReadFile { path, .. }] if path == "a.rs"
    ));
    state.close_active_file_tab();
    assert_eq!(state.close_active_file_tab(), None);
    assert!(state.file_tabs().is_empty());
}

#[test]
fn a_finished_turn_refreshes_the_open_file_and_the_visible_tree() {
    let mut state = world();
    state.go_to(&tid("plain"));
    state.show_right_panel(PanelView::Files);
    state.apply(Update::DirectoryListed {
        environment_id: eid("local"),
        cwd: "/src/p".into(),
        directory: String::new(),
        result: Ok(vec![leaf("a.rs")]),
    });
    state.open_file("a.rs");
    let commands = state.refresh_files_after_turn(&tid("plain"));
    assert!(
        commands
            .iter()
            .any(|c| matches!(c, Command::ReadFile { .. }))
    );
    assert!(
        commands
            .iter()
            .any(|c| matches!(c, Command::ListDirectory { directory, .. } if directory.is_empty()))
    );
    // With the changes up (or the panel closed) the tree is left alone.
    state.show_right_panel(PanelView::Changes);
    assert!(
        state
            .refresh_files_after_turn(&tid("plain"))
            .iter()
            .all(|c| matches!(c, Command::ReadFile { .. }))
    );
}

#[test]
fn deleting_a_thread_closes_its_tabs() {
    let mut state = world();
    state.go_to(&tid("plain"));
    state.open_file("a.rs");
    state.apply(Update::ThreadRemoved(tid("plain")));
    assert!(state.files().tabs(&tid("plain")).is_empty());
}

// ---- small helpers ----------------------------------------------------------------------------

#[test]
fn relative_links_resolve_against_the_file_they_are_in() {
    use super::resolve_link as link;
    assert_eq!(
        link("README.md", "docs/PLAN.md").as_deref(),
        Some("docs/PLAN.md")
    );
    assert_eq!(
        link("docs/PLAN.md", "../README.md").as_deref(),
        Some("README.md")
    );
    assert_eq!(
        link("docs/a/b.md", "./c.md#top").as_deref(),
        Some("docs/a/c.md")
    );
    assert_eq!(
        link("docs/a.md", "/crates/x.rs").as_deref(),
        Some("crates/x.rs")
    );
    assert_eq!(link("a.md", "b.md?plain=1").as_deref(), Some("b.md"));
    // Leaving the workspace, anchors, and the web are not files to open.
    assert_eq!(link("a.md", "../outside.md"), None);
    assert_eq!(link("a.md", "#section"), None);
    assert_eq!(link("a.md", "https://example.com/x.md"), None);
    assert_eq!(link("a.md", "mailto:me@example.com"), None);
    assert_eq!(link("a.md", "//cdn.example.com/x"), None);
    assert_eq!(link("a.md", ""), None);
    assert_eq!(link("a.md", "docs/"), Some("docs".into()));
    assert_eq!(link("a.md", "my%20file.md").as_deref(), Some("my file.md"));
    assert_eq!(link("a.md", "100%.md").as_deref(), Some("100%.md"));
}

#[test]
fn markdown_is_found_by_extension_and_by_readme() {
    use super::is_markdown;
    for path in [
        "README.md",
        "docs/a.MD",
        "x.mdx",
        "x.markdown",
        "README",
        "pkg/readme",
    ] {
        assert!(is_markdown(path), "{path}");
    }
    for path in ["README.txt", "src/main.rs", "mdx", "notes.md.bak"] {
        assert!(!is_markdown(path), "{path}");
    }
}

#[test]
fn the_highlighter_is_told_the_language() {
    use super::language_of as lang;
    assert_eq!(lang("src/main.rs").as_deref(), Some("rs"));
    assert_eq!(lang("a/b.TSX").as_deref(), Some("tsx"));
    assert_eq!(lang("Makefile").as_deref(), Some("make"));
    assert_eq!(lang("deploy.yml").as_deref(), Some("yaml"));
    assert_eq!(lang("run.zsh").as_deref(), Some("sh"));
    assert_eq!(lang("Cargo.lock").as_deref(), Some("toml"));
    assert_eq!(lang("LICENSE"), None);
}

#[test]
fn icons_follow_the_kind_of_file() {
    use super::{IconKind, icon_kind};
    assert_eq!(icon_kind("README.md"), IconKind::Markdown);
    assert_eq!(icon_kind("a/logo.PNG"), IconKind::Image);
    assert_eq!(icon_kind("Cargo.toml"), IconKind::Config);
    assert_eq!(icon_kind("x/main.rs"), IconKind::Code);
    assert_eq!(icon_kind("run.sh"), IconKind::Shell);
    assert_eq!(icon_kind("notes.txt"), IconKind::Text);
    assert_eq!(icon_kind(".gitignore"), IconKind::Config);
    assert_eq!(icon_kind("LICENSE"), IconKind::Other);
}

#[test]
fn sizes_read_naturally() {
    use super::format_bytes as b;
    assert_eq!(b(0), "0 B");
    assert_eq!(b(1023), "1023 B");
    assert_eq!(b(1536), "1.5 KB");
    assert_eq!(b(51_380_224), "49.0 MB");
}

#[test]
fn a_folders_name_is_its_last_segment() {
    assert_eq!(root("/a/b/c/").name(), "c");
    assert_eq!(root("/").name(), "/");
}

// ---- images -----------------------------------------------------------------------------------

#[test]
fn images_are_read_through_their_threads_assets_not_as_text() {
    let mut files = FilesState::default();
    let t = tid("t1");
    let logo = file("/w", "art/Logo.PNG");
    assert_eq!(
        files.open_file(&t, logo.clone()),
        vec![Command::ReadImage {
            environment_id: eid("local"),
            cwd: "/w".into(),
            thread_id: t.clone(),
            path: "art/Logo.PNG".into(),
        }]
    );
    // Coming back to the tab and reloading read it again the same way.
    files.open_file(&t, file("/w", "a.rs"));
    let back = files.activate(&t, &TabId::File(logo));
    assert!(matches!(back.as_slice(), [Command::ReadImage { .. }]));
    assert!(matches!(
        files.reload_active(&t).as_slice(),
        [Command::ReadImage { .. }]
    ));
}

#[test]
fn what_the_viewer_draws_is_decided_by_extension() {
    for (path, mime) in [
        ("a.png", "image/png"),
        ("dir/a.JPG", "image/jpeg"),
        ("a.jpeg", "image/jpeg"),
        ("a.gif", "image/gif"),
        ("a.webp", "image/webp"),
        ("logo.svg", "image/svg+xml"),
        ("a.bmp", "image/bmp"),
        ("favicon.ico", "image/x-icon"),
    ] {
        assert_eq!(image_mime(path), Some(mime), "{path}");
    }
    for path in ["a.rs", "png", "dir.png/readme", "a.heic", "notes.svg.txt"] {
        assert_eq!(image_mime(path), None, "{path}");
    }
}

#[test]
fn an_image_body_is_kept_and_a_new_read_replaces_it() {
    let mut files = FilesState::default();
    let t = tid("t1");
    let logo = file("/w", "logo.png");
    files.open_file(&t, logo.clone());
    let image = |bytes: &[u8]| FileBody::Image {
        bytes: bytes.into(),
        mime: "image/png",
    };
    files.apply_read(&logo, Ok(image(b"one")));
    let revision = files.doc(&logo).unwrap().revision;
    // The same bytes again change nothing a view would redraw.
    files.apply_read(&logo, Ok(image(b"one")));
    assert_eq!(files.doc(&logo).unwrap().revision, revision);
    files.apply_read(&logo, Ok(image(b"two")));
    assert_eq!(files.doc(&logo).unwrap().body, Some(image(b"two")));
    assert!(files.doc(&logo).unwrap().revision > revision);
    files.apply_read(&logo, Ok(FileBody::TooLarge { byte_length: 99 }));
    assert_eq!(
        files.doc(&logo).unwrap().body,
        Some(FileBody::TooLarge { byte_length: 99 })
    );
}
