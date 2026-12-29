use chrono::{DateTime, TimeZone, Utc};

use super::super::*;
use super::title_from;
use crate::model::DefaultWorkspace;

fn t(min: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(1_790_000_000 + min * 60, 0).unwrap()
}

fn env(id: &str, label: &str, kind: EnvironmentKind, scratch: Option<&str>) -> Environment {
    Environment {
        id: EnvironmentId::new(id),
        label: label.to_owned(),
        kind,
        connection: ConnectionState::Connected,
        scratch_root: scratch.map(str::to_owned),
        pull_request_watch: false,
        telegram: false,
        terminal_threads: None,
        scheduled_tasks: Default::default(),
    }
}

fn project(id: &str, name: &str, env: &str, root: &str) -> Project {
    Project {
        id: ProjectId::new(id),
        environment_id: EnvironmentId::new(env),
        name: name.to_owned(),
        workspace_root: root.to_owned(),
        archived: false,
        repository_key: None,
        repository_name: None,
        repository_at_root: false,
        default_workspace: None,
        pinned: false,
        settings: Default::default(),
    }
}

/// `project` is a checkout of the repository `key`.
fn in_repo(project: Project, key: &str, at_root: bool) -> Project {
    Project {
        repository_key: Some(key.to_owned()),
        repository_name: Some(key.rsplit_once('/').unwrap().1.to_owned()),
        repository_at_root: at_root,
        ..project
    }
}

fn thread(id: &str, project: &str, updated: i64) -> ThreadShell {
    ThreadShell {
        id: ThreadId::new(id),
        project_id: ProjectId::new(project),
        title: id.to_owned(),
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
        activity: ThreadActivity::default(),
        pull_requests: Default::default(),
        issues: Default::default(),
        lineage: Default::default(),
    }
}

fn worktree_thread(id: &str, project: &str, updated: i64, branch: &str) -> ThreadShell {
    ThreadShell {
        branch: Some(branch.to_owned()),
        worktree_path: Some(format!("/wt/{branch}")),
        ..thread(id, project, updated)
    }
}

/// The user's MacBook ("Local", with a "No project" folder) with `kiln` and `notes`, and a
/// second machine, `yoga`, that has its own checkout of the same repository as `kiln` and a
/// "No project" folder too.
fn world() -> AppState {
    let mut s = AppState::default();
    s.apply(Update::Snapshot(Snapshot {
        environments: vec![
            env(
                "yoga",
                "office-yoga",
                EnvironmentKind::Remote,
                Some("/home/m/scratch"),
            ),
            env(
                "local",
                "Local",
                EnvironmentKind::Local,
                Some("/Users/m/scratch"),
            ),
        ],
        projects: vec![
            in_repo(
                project("rust", "kiln", "local", "/Users/m/kiln"),
                "github.com/acme/kiln",
                true,
            ),
            project("notes", "notes", "local", "/Users/m/notes"),
            project("scratch", "No project", "local", "/Users/m/scratch"),
            in_repo(
                project("rust-yoga", "kiln", "yoga", "/home/m/kiln"),
                "github.com/acme/kiln",
                true,
            ),
        ],
        threads: vec![thread("n1", "notes", 9), thread("r1", "rust", 3)],
        ..Default::default()
    }));
    s
}

fn refs(names: &[(&str, bool, bool, bool)]) -> RefList {
    RefList {
        is_repo: true,
        has_primary_remote: true,
        refs: names
            .iter()
            .map(|&(name, is_remote, current, is_default)| GitRef {
                name: name.to_owned(),
                is_remote,
                current,
                is_default,
                worktree_path: None,
            })
            .collect(),
        next_cursor: None,
        total_count: names.len() as u64,
    }
}

fn main_and_feature() -> RefList {
    refs(&[
        ("feature", false, true, false),
        ("main", false, false, true),
        ("origin/main", true, false, false),
    ])
}

/// A draft in project `rust` whose refs have arrived.
fn drafting() -> AppState {
    let mut s = world();
    let command = s.start_draft(DraftTarget::Project(ProjectId::new("rust")));
    let Some(Command::LoadRefs {
        environment_id,
        cwd,
        ..
    }) = command
    else {
        panic!("a project draft asks for its refs, got {command:?}");
    };
    s.apply(Update::RefsLoaded {
        environment_id,
        cwd,
        query: String::new(),
        cursor: 0,
        result: Ok(main_and_feature()),
    });
    s
}

fn launch(command: Option<Command>) -> Command {
    command.expect("a launch command")
}

// ---- the project chooser ------------------------------------------------------------------

#[test]
fn the_chooser_lists_projects_one_row_per_repository_with_machine_and_path_and_numbers_them() {
    let s = world();
    let choices = s.new_thread_choices();
    let rows: Vec<_> = choices
        .iter()
        .map(|c| (c.title.as_str(), c.subtitle.as_str(), c.number))
        .collect();
    assert_eq!(
        rows,
        [
            // "No project" leads when nothing is current; it is not a numbered project.
            ("No project", "", None),
            // Local first, then by recent activity: `notes` was used last.
            ("notes", "Local · /Users/m/notes", Some(1)),
            (
                "kiln",
                "Local · /Users/m/kiln · also on office-yoga",
                Some(2)
            ),
        ],
        "the scratch project is the 'No project' entry, never a project row; a repository on two \
         machines is one row"
    );
}

#[test]
fn projects_are_one_entry_by_repository_even_with_different_names_and_folders() {
    let mut s = world();
    s.apply(Update::ProjectRemoved(ProjectId::new("rust-yoga")));
    s.apply(Update::ProjectUpserted(in_repo(
        project("core", "the-core", "yoga", "/srv/work/core"),
        "github.com/acme/kiln",
        true,
    )));
    let rows: Vec<_> = s
        .new_thread_choices()
        .into_iter()
        .map(|c| (c.title, c.subtitle))
        .collect();
    assert!(
        rows.contains(&(
            "kiln".to_owned(),
            "Local · /Users/m/kiln · also on office-yoga".to_owned()
        )),
        "{rows:?}"
    );
    assert_eq!(
        rows.len(),
        3,
        "No project, notes and the one repository: {rows:?}"
    );
}

#[test]
fn a_project_with_an_identity_is_not_merged_with_a_checkout_that_only_shares_its_name() {
    let mut s = world();
    // `rust-yoga` lost its identity: only its title is left to match on, as in the sidebar.
    s.apply(Update::ProjectUpserted(project(
        "rust-yoga",
        "kiln",
        "yoga",
        "/home/m/kiln",
    )));
    let rows: Vec<_> = s
        .new_thread_choices()
        .into_iter()
        .filter(|c| c.title == "kiln")
        .map(|c| c.subtitle)
        .collect();
    assert_eq!(
        rows,
        ["Local · /Users/m/kiln", "office-yoga · /home/m/kiln"],
        "the identified repository and the unidentified same-named folder stay apart"
    );
}

#[test]
fn the_repository_row_opens_on_the_open_project_when_it_is_in_the_group() {
    let mut s = world();
    s.select(&ThreadId::new("r1"));
    s.apply(Update::ThreadUpserted(thread("y1", "rust-yoga", 50)));
    s.select(&ThreadId::new("y1"));
    let choices = s.new_thread_choices();
    assert_eq!(
        choices[0].target,
        DraftTarget::Project(ProjectId::new("rust-yoga")),
        "the machine the user is on"
    );
    assert_eq!(
        choices[0].subtitle,
        "Current · office-yoga · /home/m/kiln · also on Local"
    );
    // With nothing open, this computer's checkout is the row's target.
    let mut s = world();
    s.apply(Update::ThreadUpserted(thread("y1", "rust-yoga", 50)));
    let rust = s
        .new_thread_choices()
        .into_iter()
        .find(|c| c.title == "kiln")
        .unwrap();
    assert_eq!(rust.target, DraftTarget::Project(ProjectId::new("rust")));
}

#[test]
fn the_current_project_leads_the_chooser_and_no_project_follows_it() {
    let mut s = world();
    s.select(&ThreadId::new("r1"));
    let choices = s.new_thread_choices();
    assert_eq!(choices[0].title, "kiln");
    assert!(choices[0].current);
    assert_eq!(
        choices[0].subtitle,
        "Current · Local · /Users/m/kiln · also on office-yoga"
    );
    assert_eq!(choices[1].title, "No project");
    assert_eq!(
        choices[1].target,
        DraftTarget::NoProject(EnvironmentId::new("local"))
    );
    assert_eq!(choices[0].number, Some(1));
    assert_eq!(choices[2].number, Some(2), "No project has no number");
}

#[test]
fn the_chooser_becomes_palette_rows_with_their_shortcuts() {
    let s = world();
    let key = |k: &str| format!("<{k}>");
    let rows: Vec<_> = s
        .new_thread_palette_items(&key)
        .into_iter()
        .map(|i| (i.title, i.hint, i.target))
        .collect();
    assert_eq!(rows[0].1, "<⌥N>");
    assert_eq!(
        rows[0].2,
        palette::PaletteTarget::NewThreadWithoutProject(EnvironmentId::new("local"))
    );
    assert_eq!(rows[1].1, "<1>");
    assert_eq!(
        rows[1].2,
        palette::PaletteTarget::NewThreadIn(ProjectId::new("notes"))
    );
}

#[test]
fn a_machine_that_cannot_keep_no_project_threads_does_not_offer_them() {
    let mut s = world();
    for id in ["local", "yoga"] {
        s.apply(Update::EnvironmentUpserted(env(
            id,
            id,
            EnvironmentKind::Remote,
            None,
        )));
    }
    assert!(
        s.new_thread_choices()
            .iter()
            .all(|c| matches!(c.target, DraftTarget::Project(_)))
    );
    assert_eq!(
        s.start_draft(DraftTarget::NoProject(EnvironmentId::new("local"))),
        None
    );
    assert!(!s.is_drafting());
}

#[test]
fn only_connected_machines_projects_are_offered() {
    let mut s = world();
    s.apply(Update::EnvironmentUpserted(Environment {
        connection: ConnectionState::Backoff,
        ..env(
            "yoga",
            "office-yoga",
            EnvironmentKind::Remote,
            Some("/home/m/scratch"),
        )
    }));
    assert!(
        s.new_thread_choices()
            .iter()
            .all(|c| !c.subtitle.starts_with("office-yoga"))
    );
}

#[test]
fn the_current_project_of_a_no_project_thread_is_no_project() {
    let mut s = world();
    s.apply(Update::ThreadUpserted(thread("s1", "scratch", 20)));
    s.select(&ThreadId::new("s1"));
    assert_eq!(
        s.current_target(),
        Some(DraftTarget::NoProject(EnvironmentId::new("local")))
    );
}

// ---- starting and sending a draft ---------------------------------------------------------

#[test]
fn a_project_draft_asks_its_machine_for_the_projects_refs() {
    let mut s = world();
    assert_eq!(
        s.start_draft(DraftTarget::Project(ProjectId::new("rust-yoga"))),
        Some(Command::LoadRefs {
            environment_id: EnvironmentId::new("yoga"),
            cwd: "/home/m/kiln".into(),
            query: String::new(),
            cursor: 0,
        })
    );
    assert_eq!(
        s.start_draft(DraftTarget::NoProject(EnvironmentId::new("local"))),
        None,
        "the scratch folder is not a repository"
    );
    assert_eq!(s.new_thread_draft().unwrap().project_id, None);
    // The scratch project itself is the same thing as "No project".
    s.start_draft(DraftTarget::Project(ProjectId::new("scratch")));
    assert_eq!(s.new_thread_draft().unwrap().project_id, None);
}

#[test]
fn a_late_answer_for_another_project_is_ignored() {
    let mut s = world();
    s.start_draft(DraftTarget::Project(ProjectId::new("rust")));
    s.apply(Update::RefsLoaded {
        environment_id: EnvironmentId::new("local"),
        cwd: "/Users/m/notes".into(),
        query: String::new(),
        cursor: 0,
        result: Ok(main_and_feature()),
    });
    assert_eq!(s.new_thread_draft().unwrap().refs, None);
}

#[test]
fn the_first_send_in_the_current_checkout_launches_a_thread_in_the_project_folder() {
    let mut s = drafting();
    s.set_draft("  fix the sidebar  ");
    assert_eq!(s.composer_action(), ComposerAction::Send { enabled: true });
    let Command::LaunchThread {
        thread_id,
        environment_id,
        target,
        text,
        runtime_mode,
        workspace,
        ..
    } = launch(s.submit_composer(t(10)))
    else {
        panic!("a draft launches a thread");
    };
    assert_eq!(environment_id, EnvironmentId::new("local"));
    assert_eq!(target, LaunchTarget::Project(ProjectId::new("rust")));
    assert_eq!(text, "fix the sidebar");
    assert_eq!(runtime_mode, RuntimeMode::FullAccess);
    assert_eq!(
        workspace,
        WorkspacePlan::Root {
            branch: Some("feature".into())
        },
        "the thread is bound to the branch that is checked out"
    );
    // The thread does not exist here until the server reports it.
    assert!(s.thread(&thread_id).is_none());
    assert!(s.is_drafting());
    assert_eq!(
        s.composer_action(),
        ComposerAction::Send { enabled: false },
        "a second Enter must not launch a second thread"
    );
    assert_eq!(s.submit_composer(t(11)), None);
}

#[test]
fn a_new_worktree_starts_from_the_default_branch_on_origin_unless_told_otherwise() {
    let mut s = drafting();
    s.set_draft_workspace(WorkspaceMode::NewWorktree);
    s.set_draft("go");
    let picker = s.draft_branch_picker().unwrap();
    assert_eq!(picker.label, "From main (remote)");
    assert!(picker.editable && picker.start_from_origin);
    let selected: Vec<_> = picker
        .choices
        .iter()
        .filter(|c| c.selected)
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(selected, ["main"]);

    let Command::LaunchThread { workspace, .. } = launch(s.submit_composer(t(1))) else {
        panic!()
    };
    assert_eq!(
        workspace,
        WorkspacePlan::Worktree {
            base_ref: "main".into(),
            branch: None,
            start_from_origin: true
        }
    );
}

#[test]
fn the_base_branch_and_start_from_origin_are_the_users_to_pick() {
    let mut s = drafting();
    s.set_draft_workspace(WorkspaceMode::NewWorktree);
    s.set_draft_base_branch("feature");
    s.set_draft_start_from_origin(false);
    assert_eq!(s.draft_branch_picker().unwrap().label, "From feature");
    s.set_draft_start_from_origin(true);
    assert_eq!(
        s.draft_branch_picker().unwrap().label,
        "From feature (remote)"
    );
    // A remote ref is already the remote's: no suffix.
    s.set_draft_base_branch("origin/main");
    assert_eq!(s.draft_branch_picker().unwrap().label, "From origin/main");
    s.set_draft_base_branch("feature");
    s.set_draft_start_from_origin(false);
    s.set_draft("x");
    let Command::LaunchThread { workspace, .. } = launch(s.submit_composer(t(1))) else {
        panic!()
    };
    assert_eq!(
        workspace,
        WorkspacePlan::Worktree {
            base_ref: "feature".into(),
            branch: None,
            start_from_origin: false
        }
    );
}

#[test]
fn a_new_worktree_cannot_be_sent_before_its_base_branch_is_known() {
    let mut s = world();
    s.start_draft(DraftTarget::Project(ProjectId::new("rust")));
    s.set_draft_workspace(WorkspaceMode::NewWorktree);
    s.set_draft("go");
    assert_eq!(s.composer_action(), ComposerAction::Send { enabled: false });
    assert_eq!(s.draft_branch_picker(), None);
}

#[test]
fn a_tasks_worktree_is_not_the_previous_worktree() {
    let mut s = world();
    s.apply(Update::ThreadUpserted(worktree_thread(
        "w1", "rust", 5, "t3/mine",
    )));
    let mut task = worktree_thread("w2", "rust", 9, "t3/a-task");
    task.lineage.subagent = true;
    task.lineage.parent = Some(ThreadId::new("w1"));
    s.apply(Update::ThreadUpserted(task));
    s.start_draft(DraftTarget::Project(ProjectId::new("rust")));
    assert_eq!(
        s.previous_worktree(),
        Some(("/wt/t3/mine".to_owned(), Some("t3/mine".to_owned())))
    );
}

#[test]
fn the_previous_worktree_is_the_projects_most_recently_used_one() {
    let mut s = world();
    s.apply(Update::ThreadUpserted(worktree_thread(
        "w1", "rust", 5, "t3/old",
    )));
    s.apply(Update::ThreadUpserted(worktree_thread(
        "w2", "rust", 8, "t3/newer",
    )));
    s.apply(Update::ThreadUpserted(worktree_thread(
        "w3",
        "rust",
        12,
        "t3/archived",
    )));
    s.archive_thread(&ThreadId::new("w3"));
    s.apply(Update::ThreadUpserted(worktree_thread(
        "w4",
        "notes",
        30,
        "t3/other-project",
    )));
    s.start_draft(DraftTarget::Project(ProjectId::new("rust")));
    assert_eq!(
        s.previous_worktree(),
        Some(("/wt/t3/newer".to_owned(), Some("t3/newer".to_owned())))
    );
    let options = s.draft_workspace_options();
    let labels: Vec<_> = options
        .iter()
        .map(|o| (o.label.as_str(), o.detail.as_deref(), o.selected))
        .collect();
    assert_eq!(
        labels,
        [
            ("Current checkout", None, true),
            ("New worktree", None, false),
            ("Previous worktree", Some("t3/newer"), false),
        ]
    );
    s.set_draft_workspace(WorkspaceMode::PreviousWorktree);
    s.set_draft("continue");
    assert_eq!(s.draft_branch_picker().unwrap().label, "t3/newer");
    let Command::LaunchThread { workspace, .. } = launch(s.submit_composer(t(20))) else {
        panic!()
    };
    assert_eq!(
        workspace,
        WorkspacePlan::ExistingWorktree {
            worktree_path: "/wt/t3/newer".into(),
            branch: Some("t3/newer".into())
        }
    );
}

#[test]
fn a_git_project_offers_existing_worktrees_without_a_previous_thread() {
    let s = drafting();
    let labels: Vec<_> = s
        .draft_workspace_options()
        .into_iter()
        .map(|o| o.label)
        .collect();
    assert_eq!(
        labels,
        ["Current checkout", "New worktree", "Existing worktree…"]
    );
}

#[test]
fn a_folder_that_is_not_a_repository_only_offers_its_own_checkout() {
    let mut s = world();
    let Some(Command::LoadRefs {
        environment_id,
        cwd,
        ..
    }) = s.start_draft(DraftTarget::Project(ProjectId::new("notes")))
    else {
        panic!()
    };
    s.set_draft_workspace(WorkspaceMode::NewWorktree);
    s.apply(Update::RefsLoaded {
        environment_id,
        cwd,
        query: String::new(),
        cursor: 0,
        result: Ok(RefList::default()),
    });
    let draft = s.new_thread_draft().unwrap();
    assert_eq!(draft.workspace, WorkspaceMode::CurrentCheckout);
    assert_eq!(s.draft_workspace_options().len(), 1);
    assert_eq!(s.draft_branch_picker(), None);
    s.set_draft("hi");
    let Command::LaunchThread { workspace, .. } = launch(s.submit_composer(t(1))) else {
        panic!()
    };
    assert_eq!(workspace, WorkspacePlan::Root { branch: None });
}

#[test]
fn a_refs_failure_is_treated_like_a_folder_without_a_repository() {
    let mut s = world();
    s.start_draft(DraftTarget::Project(ProjectId::new("rust")));
    s.apply(Update::RefsLoaded {
        environment_id: EnvironmentId::new("local"),
        cwd: "/Users/m/kiln".into(),
        query: String::new(),
        cursor: 0,
        result: Err("offline".into()),
    });
    assert_eq!(s.draft_workspace_options().len(), 1);
}

#[test]
fn a_no_project_draft_has_no_workspace_to_pick_and_launches_without_a_project() {
    let mut s = world();
    s.start_draft(DraftTarget::NoProject(EnvironmentId::new("yoga")));
    assert_eq!(s.draft_workspace_options(), vec![]);
    assert_eq!(s.draft_branch_picker(), None);
    s.set_draft("what is rust");
    let Command::LaunchThread {
        environment_id,
        target,
        workspace,
        ..
    } = launch(s.submit_composer(t(1)))
    else {
        panic!()
    };
    assert_eq!(environment_id, EnvironmentId::new("yoga"));
    assert_eq!(target, LaunchTarget::NoProject);
    assert_eq!(workspace, WorkspacePlan::Root { branch: None });
}

#[test]
fn nothing_is_sent_for_an_empty_message() {
    let mut s = drafting();
    assert_eq!(s.composer_action(), ComposerAction::Send { enabled: false });
    s.set_draft("   \n ");
    assert_eq!(s.submit_composer(t(1)), None);
}

#[test]
fn the_runtime_mode_and_model_picked_on_the_draft_are_what_is_launched() {
    let mut s = drafting();
    s.set_composer_runtime_mode(RuntimeMode::ApprovalRequired);
    s.select_composer_model("claudeAgent", "claude-haiku-5-5");
    s.set_draft("go");
    let Command::LaunchThread {
        runtime_mode,
        model,
        ..
    } = launch(s.submit_composer(t(1)))
    else {
        panic!()
    };
    assert_eq!(runtime_mode, RuntimeMode::ApprovalRequired);
    assert_eq!(model.model, "claude-haiku-5-5");
    assert_eq!(
        s.last_models()
            .get(&ProjectId::new("rust"))
            .map(|m| m.model.as_str()),
        Some("claude-haiku-5-5"),
        "the project's next thread starts with the same model"
    );
}

// ---- the machine picker -------------------------------------------------------------------

#[test]
fn the_machine_picker_lists_machines_with_the_same_project_and_switching_keeps_the_message() {
    let mut s = drafting();
    s.set_draft("hello");
    s.set_composer_runtime_mode(RuntimeMode::Auto);
    let machines: Vec<_> = s
        .draft_machines()
        .into_iter()
        .map(|m| (m.label, m.path, m.selected))
        .collect();
    assert_eq!(
        machines,
        [
            ("Local".to_owned(), Some("/Users/m/kiln".to_owned()), true),
            (
                "office-yoga".to_owned(),
                Some("/home/m/kiln".to_owned()),
                false
            )
        ],
        "each machine with its own folder"
    );

    let command = s.set_draft_machine(&EnvironmentId::new("yoga"));
    assert_eq!(
        command,
        Some(Command::LoadRefs {
            environment_id: EnvironmentId::new("yoga"),
            cwd: "/home/m/kiln".into(),
            query: String::new(),
            cursor: 0,
        })
    );
    let draft = s.new_thread_draft().unwrap();
    assert_eq!(draft.project_id, Some(ProjectId::new("rust-yoga")));
    assert_eq!(draft.environment_id, EnvironmentId::new("yoga"));
    assert_eq!(
        (draft.text.as_str(), draft.runtime_mode),
        ("hello", RuntimeMode::Auto)
    );
    assert_eq!(
        draft.refs, None,
        "the other machine's refs are not this one's"
    );
}

#[test]
fn switching_machine_takes_the_attachments_along() {
    let mut s = drafting();
    s.add_composer_attachment("n.txt", "text/plain", std::sync::Arc::from(&b"hi"[..]))
        .unwrap();
    s.set_draft_machine(&EnvironmentId::new("yoga"));
    let names: Vec<_> = s.composer_attachments().iter().map(|a| &a.name).collect();
    assert_eq!(names, ["n.txt"]);
}

#[test]
fn moving_a_draft_without_attachments_keeps_those_waiting_on_the_other_machine() {
    let mut s = world();
    s.start_draft(DraftTarget::NoProject(EnvironmentId::new("yoga")));
    s.add_composer_attachment("n.txt", "text/plain", std::sync::Arc::from(&b"hi"[..]))
        .unwrap();
    s.start_draft(DraftTarget::NoProject(EnvironmentId::new("local")));
    s.set_draft_machine(&EnvironmentId::new("yoga"));
    assert_eq!(s.composer_attachments().len(), 1);
}

#[test]
fn a_machine_without_the_project_is_not_offered() {
    let mut s = world();
    s.start_draft(DraftTarget::Project(ProjectId::new("notes")));
    let machines: Vec<_> = s.draft_machines().into_iter().map(|m| m.label).collect();
    assert_eq!(machines, ["Local"]);
    assert_eq!(s.set_draft_machine(&EnvironmentId::new("yoga")), None);
    assert_eq!(
        s.new_thread_draft().unwrap().environment_id,
        EnvironmentId::new("local")
    );
}

#[test]
fn a_no_project_draft_can_move_to_any_machine_that_keeps_no_project_threads() {
    let mut s = world();
    s.start_draft(DraftTarget::NoProject(EnvironmentId::new("local")));
    let machines: Vec<_> = s.draft_machines().into_iter().map(|m| m.label).collect();
    assert_eq!(machines, ["Local", "office-yoga"]);
    s.set_draft_machine(&EnvironmentId::new("yoga"));
    let draft = s.new_thread_draft().unwrap();
    assert_eq!(
        (draft.environment_id.clone(), draft.project_id.clone()),
        (EnvironmentId::new("yoga"), None)
    );
}

#[test]
fn switching_machine_keeps_a_workspace_the_user_picked_and_resets_a_default_one() {
    let mut s = drafting();
    s.set_draft_workspace(WorkspaceMode::NewWorktree);
    s.set_draft_base_branch("feature");
    s.set_draft_branch_name("team/keep me");
    s.set_draft_machine(&EnvironmentId::new("yoga"));
    let draft = s.new_thread_draft().unwrap();
    assert_eq!(draft.workspace, WorkspaceMode::NewWorktree);
    assert!(draft.workspace_explicit);
    assert_eq!(draft.branch_name, "team/keep me");
    assert_eq!(
        draft.refs, None,
        "the other machine answers with its own refs"
    );

    // A project whose default is a worktree starts one; moving machine re-derives the default.
    let mut s = world();
    s.apply(Update::ProjectUpserted(Project {
        default_workspace: Some(DefaultWorkspace::Worktree),
        ..in_repo(
            project("rust-yoga", "kiln", "yoga", "/home/m/kiln"),
            "github.com/acme/kiln",
            true,
        )
    }));
    s.start_draft(DraftTarget::Project(ProjectId::new("rust")));
    assert_eq!(
        s.new_thread_draft().unwrap().workspace,
        WorkspaceMode::CurrentCheckout
    );
    s.set_draft_machine(&EnvironmentId::new("yoga"));
    assert_eq!(
        s.new_thread_draft().unwrap().workspace,
        WorkspaceMode::NewWorktree,
        "yoga's project asks for worktrees and the user had not chosen"
    );
}

// ---- remembering workspace choices --------------------------------------------------------

#[test]
fn a_new_draft_starts_in_the_workspace_the_user_last_picked_for_the_project() {
    let mut s = drafting();
    assert_eq!(
        s.new_thread_draft().unwrap().workspace,
        WorkspaceMode::CurrentCheckout
    );
    s.set_draft_workspace(WorkspaceMode::NewWorktree);
    s.set_draft_base_branch("feature");
    s.select(&ThreadId::new("n1"));
    s.start_draft(DraftTarget::Project(ProjectId::new("rust")));
    let draft = s.new_thread_draft().unwrap();
    assert_eq!(draft.workspace, WorkspaceMode::NewWorktree);
    assert!(
        !draft.workspace_explicit,
        "remembered, not picked this time"
    );
    assert_eq!(draft.base_branch.as_deref(), Some("feature"));
    // Another project is unaffected.
    s.start_draft(DraftTarget::Project(ProjectId::new("notes")));
    assert_eq!(
        s.new_thread_draft().unwrap().workspace,
        WorkspaceMode::CurrentCheckout
    );
}

#[test]
fn the_remembered_workspace_follows_the_repository_to_its_other_machine() {
    let mut s = drafting();
    s.set_draft_workspace(WorkspaceMode::NewWorktree);
    s.select(&ThreadId::new("n1"));
    s.start_draft(DraftTarget::Project(ProjectId::new("rust-yoga")));
    assert_eq!(
        s.new_thread_draft().unwrap().workspace,
        WorkspaceMode::NewWorktree
    );
}

#[test]
fn a_remembered_previous_worktree_that_is_gone_falls_back_to_the_checkout() {
    let mut s = world();
    s.apply(Update::ThreadUpserted(worktree_thread(
        "w1", "rust", 5, "t3/old",
    )));
    s.start_draft(DraftTarget::Project(ProjectId::new("rust")));
    s.set_draft_workspace(WorkspaceMode::PreviousWorktree);
    s.apply(Update::ThreadRemoved(ThreadId::new("w1")));
    s.select(&ThreadId::new("n1"));
    s.start_draft(DraftTarget::Project(ProjectId::new("rust")));
    assert_eq!(
        s.new_thread_draft().unwrap().workspace,
        WorkspaceMode::CurrentCheckout
    );
}

#[test]
fn a_remembered_base_branch_the_repository_does_not_have_is_forgotten() {
    let mut s = drafting();
    s.set_draft_workspace(WorkspaceMode::NewWorktree);
    s.set_draft_base_branch("gone-branch");
    s.select(&ThreadId::new("n1"));
    let Some(Command::LoadRefs {
        environment_id,
        cwd,
        ..
    }) = s.start_draft(DraftTarget::Project(ProjectId::new("rust")))
    else {
        panic!()
    };
    assert_eq!(
        s.new_thread_draft().unwrap().base_branch.as_deref(),
        Some("gone-branch")
    );
    s.apply(Update::RefsLoaded {
        environment_id,
        cwd,
        query: String::new(),
        cursor: 0,
        result: Ok(main_and_feature()),
    });
    assert_eq!(s.new_thread_draft().unwrap().base_branch, None);
    assert_eq!(s.draft_branch_picker().unwrap().label, "From main (remote)");
}

#[test]
fn a_projects_default_thread_env_mode_picks_the_first_workspace() {
    let mut s = world();
    s.apply(Update::ProjectUpserted(Project {
        default_workspace: Some(DefaultWorkspace::Worktree),
        ..project("notes", "notes", "local", "/Users/m/notes")
    }));
    s.start_draft(DraftTarget::Project(ProjectId::new("notes")));
    assert_eq!(
        s.new_thread_draft().unwrap().workspace,
        WorkspaceMode::NewWorktree
    );
    // A pick of the user's beats the project's default next time.
    s.set_draft_workspace(WorkspaceMode::CurrentCheckout);
    s.select(&ThreadId::new("r1"));
    s.start_draft(DraftTarget::Project(ProjectId::new("notes")));
    assert_eq!(
        s.new_thread_draft().unwrap().workspace,
        WorkspaceMode::CurrentCheckout
    );
}

// ---- keeping an unsent draft --------------------------------------------------------------

#[test]
fn an_unsent_draft_comes_back_with_its_text_and_choices_after_visiting_a_thread() {
    let mut s = drafting();
    s.set_draft("half a thought");
    s.set_draft_workspace(WorkspaceMode::NewWorktree);
    s.set_draft_base_branch("feature");
    s.set_composer_runtime_mode(RuntimeMode::Auto);
    s.select(&ThreadId::new("n1"));
    assert!(!s.is_drafting());
    assert_eq!(s.draft(), "", "the thread's own composer");
    assert_eq!(s.stashed_draft_count(), 1);

    let command = s.start_draft(DraftTarget::Project(ProjectId::new("rust")));
    assert!(
        matches!(command, Some(Command::LoadRefs { .. })),
        "its refs are asked for again"
    );
    let draft = s.new_thread_draft().unwrap();
    assert_eq!(draft.text, "half a thought");
    assert_eq!(draft.workspace, WorkspaceMode::NewWorktree);
    assert_eq!(draft.base_branch.as_deref(), Some("feature"));
    assert_eq!(draft.runtime_mode, RuntimeMode::Auto);
    assert!(draft.refs.is_some(), "what was loaded is still there");
    assert_eq!(s.stashed_draft_count(), 0);
    assert_eq!(s.draft(), "half a thought");
}

#[test]
fn an_empty_draft_is_not_kept() {
    let mut s = drafting();
    s.select(&ThreadId::new("n1"));
    assert_eq!(s.stashed_draft_count(), 0);
}

#[test]
fn a_draft_is_kept_per_repository_and_found_from_any_machine() {
    let mut s = drafting();
    s.set_draft("for the rust repo");
    // Starting another project sets it aside rather than losing it.
    s.start_draft(DraftTarget::Project(ProjectId::new("notes")));
    assert_eq!(s.new_thread_draft().unwrap().text, "");
    s.set_draft("notes thought");
    assert_eq!(s.stashed_draft_count(), 1);
    // The same repository's checkout on the other machine finds the draft (on its own machine).
    s.start_draft(DraftTarget::Project(ProjectId::new("rust-yoga")));
    let draft = s.new_thread_draft().unwrap();
    assert_eq!(draft.text, "for the rust repo");
    assert_eq!(draft.environment_id, EnvironmentId::new("local"));
    // And the notes draft is still there.
    s.start_draft(DraftTarget::Project(ProjectId::new("notes")));
    assert_eq!(s.new_thread_draft().unwrap().text, "notes thought");
}

#[test]
fn choosing_the_project_being_drafted_changes_nothing() {
    let mut s = drafting();
    s.set_draft("keep me");
    s.start_draft(DraftTarget::Project(ProjectId::new("rust")));
    assert_eq!(s.new_thread_draft().unwrap().text, "keep me");
    assert!(s.new_thread_draft().unwrap().refs.is_some());
}

#[test]
fn a_kept_draft_is_dropped_with_its_project_and_forgotten_once_its_thread_exists() {
    let mut s = drafting();
    s.set_draft("x");
    s.select(&ThreadId::new("n1"));
    s.apply(Update::ProjectRemoved(ProjectId::new("rust")));
    assert_eq!(s.stashed_draft_count(), 0);

    // A draft sent and then navigated away from while the server is still creating the thread.
    let mut s = drafting();
    s.set_draft("go");
    let Command::LaunchThread { thread_id, .. } = launch(s.submit_composer(t(1))) else {
        panic!()
    };
    s.select(&ThreadId::new("n1"));
    assert_eq!(s.stashed_draft_count(), 1);
    let out = s.apply(Update::ThreadUpserted(thread(
        thread_id.as_str(),
        "rust",
        3,
    )));
    assert_eq!(out.launched, None, "the user is elsewhere");
    assert_eq!(s.stashed_draft_count(), 0);
    assert_eq!(s.selected(), Some(&ThreadId::new("n1")));
}

#[test]
fn a_kept_draft_whose_launch_was_refused_can_be_sent_again() {
    let mut s = drafting();
    s.set_draft("go");
    let Command::LaunchThread { thread_id, .. } = launch(s.submit_composer(t(1))) else {
        panic!()
    };
    s.select(&ThreadId::new("n1"));
    s.apply(Update::LaunchFailed {
        thread_id,
        message: "nope".into(),
    });
    s.start_draft(DraftTarget::Project(ProjectId::new("rust")));
    let draft = s.new_thread_draft().unwrap();
    assert_eq!(
        (draft.launching.clone(), draft.error.as_deref()),
        (None, Some("nope"))
    );
}

// ---- searching and paging the branch picker -----------------------------------------------

fn page(names: &[&str], next: Option<u64>, total: u64) -> RefList {
    RefList {
        is_repo: true,
        has_primary_remote: true,
        refs: names
            .iter()
            .map(|n| GitRef {
                name: (*n).to_owned(),
                is_remote: false,
                current: false,
                is_default: *n == "main",
                worktree_path: None,
            })
            .collect(),
        next_cursor: next,
        total_count: total,
    }
}

fn worktree_drafting_with(first_page: RefList) -> AppState {
    let mut s = world();
    s.start_draft(DraftTarget::Project(ProjectId::new("rust")));
    s.apply(Update::RefsLoaded {
        environment_id: EnvironmentId::new("local"),
        cwd: "/Users/m/kiln".into(),
        query: String::new(),
        cursor: 0,
        result: Ok(first_page),
    });
    s.set_draft_workspace(WorkspaceMode::NewWorktree);
    s
}

fn loaded(s: &mut AppState, query: &str, cursor: u64, result: Result<RefList, String>) {
    s.apply(Update::RefsLoaded {
        environment_id: EnvironmentId::new("local"),
        cwd: "/Users/m/kiln".into(),
        query: query.to_owned(),
        cursor,
        result,
    });
}

fn load(query: &str, cursor: u64) -> Option<Command> {
    Some(Command::LoadRefs {
        environment_id: EnvironmentId::new("local"),
        cwd: "/Users/m/kiln".into(),
        query: query.to_owned(),
        cursor,
    })
}

#[test]
fn the_picker_pages_past_the_first_hundred_refs() {
    let mut s = worktree_drafting_with(page(&["main", "a"], Some(2), 4));
    let picker = s.draft_branch_picker().unwrap();
    assert!(picker.has_more && !picker.loading);
    assert_eq!((picker.choices.len(), picker.total), (2, Some(4)));

    assert_eq!(s.load_more_draft_refs(), load("", 2));
    assert!(s.draft_branch_picker().unwrap().loading);
    assert_eq!(s.load_more_draft_refs(), None, "one page at a time");

    loaded(&mut s, "", 2, Ok(page(&["b", "c"], None, 4)));
    let picker = s.draft_branch_picker().unwrap();
    let names: Vec<_> = picker.choices.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["main", "a", "b", "c"]);
    assert!(!picker.has_more && !picker.loading);
    assert_eq!(s.load_more_draft_refs(), None, "nothing more to ask for");
}

#[test]
fn a_page_that_is_not_the_next_one_is_ignored() {
    let mut s = worktree_drafting_with(page(&["main", "a"], Some(2), 6));
    s.load_more_draft_refs();
    loaded(&mut s, "", 4, Ok(page(&["z"], None, 6)));
    assert_eq!(s.draft_branch_picker().unwrap().choices.len(), 2);
    loaded(&mut s, "", 2, Ok(page(&["b", "c"], Some(4), 6)));
    assert_eq!(s.draft_branch_picker().unwrap().choices.len(), 4);
}

#[test]
fn typing_in_the_search_box_asks_the_machine_for_matching_refs() {
    let mut s = worktree_drafting_with(page(&["main", "a"], Some(2), 300));
    assert_eq!(s.set_draft_branch_query("  fea "), load("fea", 0));
    let picker = s.draft_branch_picker().unwrap();
    assert_eq!(picker.query, "fea");
    assert!(
        picker.choices.is_empty() && picker.loading,
        "waiting for the answer"
    );
    assert_eq!(
        s.set_draft_branch_query("fea"),
        None,
        "the same search is not asked twice"
    );

    loaded(&mut s, "fea", 0, Ok(page(&["feature/x"], Some(1), 3)));
    let picker = s.draft_branch_picker().unwrap();
    let names: Vec<_> = picker.choices.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["feature/x"]);
    assert_eq!(picker.total, Some(3));
    assert!(picker.has_more && !picker.loading);

    // Search results page like the full list.
    assert_eq!(s.load_more_draft_refs(), load("fea", 1));
    loaded(
        &mut s,
        "fea",
        1,
        Ok(page(&["feature/y", "feature/z"], None, 3)),
    );
    assert_eq!(s.draft_branch_picker().unwrap().choices.len(), 3);

    // Clearing the box goes back to the project's own list, without asking again.
    assert_eq!(s.set_draft_branch_query(""), None);
    let picker = s.draft_branch_picker().unwrap();
    assert_eq!((picker.query.as_str(), picker.choices.len()), ("", 2));
}

#[test]
fn a_late_page_failure_does_not_disturb_a_search_in_flight() {
    let mut s = worktree_drafting_with(page(&["main", "a"], Some(2), 6));
    s.load_more_draft_refs();
    s.set_draft_branch_query("fea");
    loaded(&mut s, "", 2, Err("late".into()));
    let picker = s.draft_branch_picker().unwrap();
    assert!(picker.loading, "the search is still awaited");
    assert_eq!(picker.error, None);
}

#[test]
fn clearing_the_search_keeps_the_project_lists_own_page_awaited() {
    let mut s = worktree_drafting_with(page(&["main", "a"], Some(2), 6));
    s.load_more_draft_refs();
    s.set_draft_branch_query("fea");
    s.set_draft_branch_query("");
    assert_eq!(s.load_more_draft_refs(), None, "no duplicate page");
    loaded(&mut s, "", 2, Ok(page(&["b", "c"], Some(4), 6)));
    assert_eq!(s.draft_branch_picker().unwrap().choices.len(), 4);
}

#[test]
fn a_kept_draft_comes_back_with_nothing_awaited_and_its_search_cleared() {
    let mut s = worktree_drafting_with(page(&["main", "a"], Some(2), 6));
    s.set_draft("x");
    s.set_draft_branch_query("fea");
    s.select(&ThreadId::new("n1"));
    s.start_draft(DraftTarget::Project(ProjectId::new("rust")));
    let draft = s.new_thread_draft().unwrap();
    assert_eq!(
        (draft.refs_pending.clone(), draft.branch_search.clone()),
        (vec![], None)
    );
    assert!(s.load_more_draft_refs().is_some(), "paging works again");
}

#[test]
fn a_late_answer_to_an_older_search_is_ignored() {
    let mut s = worktree_drafting_with(page(&["main"], None, 1));
    s.set_draft_branch_query("fe");
    s.set_draft_branch_query("fea");
    loaded(&mut s, "fe", 0, Ok(page(&["wrong"], None, 1)));
    assert!(s.draft_branch_picker().unwrap().choices.is_empty());
    loaded(&mut s, "fea", 0, Ok(page(&["feature"], None, 1)));
    assert_eq!(s.draft_branch_picker().unwrap().choices[0].name, "feature");
}

#[test]
fn a_failed_search_says_so_and_picking_from_results_sets_the_base() {
    let mut s = worktree_drafting_with(page(&["main"], None, 1));
    s.set_draft_branch_query("zz");
    loaded(&mut s, "zz", 0, Err("offline".into()));
    let picker = s.draft_branch_picker().unwrap();
    assert_eq!(picker.error.as_deref(), Some("offline"));
    assert!(!picker.loading);

    s.set_draft_branch_query("fea");
    loaded(&mut s, "fea", 0, Ok(page(&["feature/far-away"], None, 1)));
    s.set_draft_base_branch("feature/far-away");
    assert_eq!(
        s.draft_branch_picker().unwrap().label,
        "From feature/far-away (remote)",
        "a pick from the search results is the base even though the first page lacks it"
    );
}

// ---- the server's answer ------------------------------------------------------------------

#[test]
fn the_launched_thread_opens_when_the_server_reports_it_and_nothing_else_does() {
    let mut s = drafting();
    s.set_draft("go");
    let Command::LaunchThread { thread_id, .. } = launch(s.submit_composer(t(1))) else {
        panic!()
    };
    let out = s.apply(Update::ThreadUpserted(thread("other", "rust", 2)));
    assert_eq!(out.launched, None);
    assert!(
        s.is_drafting(),
        "an unrelated thread does not end the draft"
    );

    let out = s.apply(Update::ThreadUpserted(thread(
        thread_id.as_str(),
        "rust",
        3,
    )));
    assert_eq!(out.launched, Some(thread_id.clone()));
    assert!(!s.is_drafting());
    assert_eq!(s.selected(), Some(&thread_id));
    assert_eq!(s.draft(), "", "the composer is the thread's own now");
}

#[test]
fn a_refused_launch_keeps_the_draft_and_says_why() {
    let mut s = drafting();
    s.set_draft("go");
    let Command::LaunchThread { thread_id, .. } = launch(s.submit_composer(t(1))) else {
        panic!()
    };
    s.apply(Update::LaunchFailed {
        thread_id: ThreadId::new("someone-else"),
        message: "stale".into(),
    });
    assert_eq!(s.new_thread_draft().unwrap().error, None);

    s.apply(Update::LaunchFailed {
        thread_id,
        message: "Could not create a worktree: boom".into(),
    });
    let draft = s.new_thread_draft().unwrap();
    assert_eq!(
        draft.error.as_deref(),
        Some("Could not create a worktree: boom")
    );
    assert_eq!(draft.text, "go", "the message is still there to send again");
    assert_eq!(s.composer_action(), ComposerAction::Send { enabled: true });
    // Sending again starts a fresh attempt and clears the error.
    assert!(s.submit_composer(t(2)).is_some());
    assert_eq!(s.new_thread_draft().unwrap().error, None);
}

#[test]
fn losing_the_machine_or_project_drops_the_draft() {
    let mut s = drafting();
    s.apply(Update::ProjectRemoved(ProjectId::new("rust")));
    assert!(!s.is_drafting());

    let mut s = drafting();
    s.apply(Update::EnvironmentRemoved(EnvironmentId::new("local")));
    assert!(!s.is_drafting());
}

#[test]
fn a_thread_title_comes_from_the_first_line_of_the_message() {
    assert_eq!(title_from("  fix the sidebar\nand more"), "fix the sidebar");
    assert_eq!(title_from("\n\n  hello  "), "hello");
    assert_eq!(title_from(""), "New thread");
    assert_eq!(
        title_from(
            "[Assistant quote](t3-citation://v1/e/t/m?text=Use+a+mutex&start=0&end=11&prefix=&suffix=) why?"
        ),
        "Use a mutex why?"
    );
    let long = "x".repeat(80);
    assert_eq!(title_from(&long), format!("{}...", "x".repeat(50)));
    assert_eq!(title_from(&"é".repeat(50)), "é".repeat(50));
}

#[test]
fn a_new_thread_draft_launches_with_its_attachments() {
    let mut s = drafting();
    s.set_draft("");
    assert_eq!(
        s.composer_action(),
        ComposerAction::Send { enabled: false },
        "nothing to send yet"
    );
    s.add_composer_attachment(
        "shot.png",
        "image/png",
        std::sync::Arc::from(&b"\x89PNG\r\n\x1a\nxx"[..]),
    )
    .unwrap();
    assert_eq!(s.composer_action(), ComposerAction::Send { enabled: true });
    let Command::LaunchThread {
        attachments, text, ..
    } = launch(s.submit_composer(t(1)))
    else {
        panic!("a launch");
    };
    assert_eq!(text, "");
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0].mime_type, "image/png");
}

#[test]
fn a_draft_with_only_an_attachment_is_kept_when_the_user_looks_elsewhere() {
    let mut s = drafting();
    s.add_composer_attachment("n.txt", "text/plain", std::sync::Arc::from(&b"hi"[..]))
        .unwrap();
    s.select(&ThreadId::new("n1"));
    assert_eq!(s.stashed_draft_count(), 1);
    s.start_draft(DraftTarget::Project(ProjectId::new("rust")));
    assert_eq!(s.composer_attachments().len(), 1);
}

#[test]
fn the_branch_name_is_draft_local_and_only_names_new_worktrees() {
    let mut s = drafting();
    assert!(!s.draft_branch_name_applies());
    s.set_draft_workspace(WorkspaceMode::NewWorktree);
    assert!(s.draft_branch_name_applies());
    assert_eq!(s.new_thread_draft().unwrap().branch_name, "");
    s.set_draft_branch_name("  \t ");
    assert_eq!(
        s.draft_workspace_plan(),
        Some(WorkspacePlan::Worktree {
            base_ref: "main".into(),
            branch: None,
            start_from_origin: true,
        })
    );

    let typed = "  fix/NT1  login \t";
    s.set_draft_branch_name(typed);
    s.set_draft_workspace(WorkspaceMode::CurrentCheckout);
    assert!(!s.draft_branch_name_applies());
    assert_eq!(
        s.draft_workspace_plan(),
        Some(WorkspacePlan::Root {
            branch: Some("feature".into())
        })
    );

    s.select(&ThreadId::new("n1"));
    s.start_draft(DraftTarget::Project(ProjectId::new("rust")));
    assert_eq!(s.new_thread_draft().unwrap().branch_name, typed);
    s.set_draft_workspace(WorkspaceMode::NewWorktree);
    s.set_draft("fix login");
    s.add_composer_attachment(
        "notes.txt",
        "text/plain",
        std::sync::Arc::from(&b"notes"[..]),
    )
    .unwrap();
    let Command::LaunchThread {
        thread_id,
        workspace,
        ..
    } = launch(s.submit_composer(t(1)))
    else {
        panic!()
    };
    assert_eq!(
        workspace,
        WorkspacePlan::Worktree {
            base_ref: "main".into(),
            branch: Some("fix/NT1-login".into()),
            start_from_origin: true,
        }
    );
    s.apply(Update::LaunchFailed {
        thread_id,
        message: "already exists".into(),
    });
    assert_eq!(s.new_thread_draft().unwrap().branch_name, typed);
    assert_eq!(s.draft(), "fix login");
    let Command::LaunchThread { attachments, .. } = launch(s.submit_composer(t(2))) else {
        panic!()
    };
    assert_eq!(attachments.len(), 1);
    assert!(s.new_thread_draft().unwrap().error.is_none());
}

#[test]
fn the_branch_name_field_requires_a_git_project() {
    let mut s = worktree_drafting_with(RefList::default());
    assert!(!s.draft_branch_name_applies());
    s.start_draft(DraftTarget::NoProject(EnvironmentId::new("local")));
    assert!(!s.draft_branch_name_applies());
}

#[test]
fn existing_worktree_launch_preserves_the_new_branch_name_and_rechecks_restored_drafts() {
    let mut s = drafting();
    s.set_draft_workspace(WorkspaceMode::NewWorktree);
    s.set_draft_branch_name("typed/name");
    s.set_draft("first message");
    let pick = WorktreeSelection {
        branch: "manual".into(),
        path: "/Users/m/manual".into(),
    };
    let Some(Command::ReadDraftWorktrees { request_id, .. }) = s.open_draft_worktrees() else {
        panic!("expected a worktree listing");
    };
    let mut listed = main_and_feature();
    listed.refs[1].name = pick.branch.clone();
    listed.refs[1].worktree_path = Some(pick.path.clone());
    s.apply(Update::DraftWorktreesRead {
        request_id,
        result: Ok(listed.clone()),
    });
    let Some(Command::ReadDraftWorktrees {
        request_id, cwd, ..
    }) = s.pick_draft_worktree(&pick)
    else {
        panic!("expected a live confirmation");
    };
    assert_eq!(cwd, pick.path);
    let mut confirmed = main_and_feature();
    confirmed.refs[0].name = pick.branch.clone();
    s.apply(Update::DraftWorktreesRead {
        request_id,
        result: Ok(confirmed),
    });
    assert_eq!(s.draft_branch_picker().unwrap().label, "manual");
    assert!(!s.draft_branch_name_applies());
    let Command::LaunchThread {
        thread_id,
        workspace,
        ..
    } = launch(s.submit_composer(t(1)))
    else {
        panic!("expected an existing-worktree launch");
    };
    assert_eq!(
        workspace,
        WorkspacePlan::ExistingWorktree {
            worktree_path: pick.path.clone(),
            branch: Some(pick.branch.clone()),
        }
    );
    s.apply(Update::LaunchFailed {
        thread_id,
        message: "temporarily unavailable".into(),
    });
    s.select(&ThreadId::new("n1"));
    let restore = |s: &mut AppState, project_refs| {
        let Some(Command::LoadRefs {
            environment_id,
            cwd,
            query,
            cursor,
        }) = s.start_draft(DraftTarget::Project(ProjectId::new("rust")))
        else {
            panic!("restoring an existing-worktree draft should refresh the project's refs");
        };
        let outcome = s.apply(Update::RefsLoaded {
            environment_id,
            cwd,
            query,
            cursor,
            result: Ok(project_refs),
        });
        let [Command::ReadDraftWorktrees { request_id, .. }] = outcome.follow_ups.as_slice() else {
            panic!("the restored worktree selection should also be revalidated");
        };
        *request_id
    };
    let request_id = restore(&mut s, listed.clone());
    assert!(s.submit_composer(t(2)).is_none(), "wait for the listing");
    s.apply(Update::DraftWorktreesRead {
        request_id,
        result: Ok(listed),
    });
    assert_eq!(s.draft_branch_picker().unwrap().label, "manual");

    s.select(&ThreadId::new("n1"));
    let fresh = refs(&[("new-checkout", false, true, true)]);
    let request_id = restore(&mut s, fresh.clone());
    s.apply(Update::DraftWorktreesRead {
        request_id,
        result: Ok(fresh),
    });
    assert_eq!(
        s.new_thread_draft().unwrap().workspace,
        WorkspaceMode::CurrentCheckout
    );
    assert_eq!(s.draft_branch_picker().unwrap().label, "new-checkout");
    let Command::LaunchThread {
        thread_id,
        workspace,
        ..
    } = launch(s.submit_composer(t(3)))
    else {
        panic!("expected a current-checkout launch");
    };
    assert_eq!(
        workspace,
        WorkspacePlan::Root {
            branch: Some("new-checkout".into())
        }
    );
    s.apply(Update::LaunchFailed {
        thread_id,
        message: "temporarily unavailable".into(),
    });
    s.set_draft_workspace(WorkspaceMode::NewWorktree);
    assert_eq!(
        s.draft_effective_branch_name().as_deref(),
        Some("typed/name")
    );
}

#[test]
fn a_failed_recheck_of_a_restored_worktree_says_how_to_retry() {
    let mut s = drafting();
    s.set_draft("go");
    let pick = WorktreeSelection {
        branch: "manual".into(),
        path: "/Users/m/manual".into(),
    };
    let mut listed = main_and_feature();
    listed.refs[1].name = pick.branch.clone();
    listed.refs[1].worktree_path = Some(pick.path.clone());
    let request = |command| match command {
        Some(Command::ReadDraftWorktrees { request_id, .. }) => request_id,
        other => panic!("expected a worktree read, got {other:?}"),
    };
    let answer = |s: &mut AppState, request_id, result| {
        s.apply(Update::DraftWorktreesRead { request_id, result })
    };
    let request_id = request(s.open_draft_worktrees());
    answer(&mut s, request_id, Ok(listed.clone()));
    let request_id = request(s.pick_draft_worktree(&pick));
    let mut confirmed = main_and_feature();
    confirmed.refs[0].name = pick.branch.clone();
    answer(&mut s, request_id, Ok(confirmed));

    s.select(&ThreadId::new("n1"));
    s.start_draft(DraftTarget::Project(ProjectId::new("rust")));
    let outcome = s.apply(Update::RefsLoaded {
        environment_id: EnvironmentId::new("local"),
        cwd: "/Users/m/kiln".into(),
        query: String::new(),
        cursor: 0,
        result: Ok(listed.clone()),
    });
    let request_id = request(outcome.follow_ups.into_iter().next());
    answer(&mut s, request_id, Err("offline".into()));

    assert_eq!(s.composer_action(), ComposerAction::Send { enabled: false });
    assert_eq!(
        s.draft_worktree_validation_error(),
        Some("Could not list worktrees. Choose “Existing worktree…” again to retry. offline")
    );

    let request_id = request(s.open_draft_worktrees());
    answer(&mut s, request_id, Ok(listed));
    assert_eq!(s.draft_worktree_validation_error(), None);
    s.close_draft_worktrees();
    assert_eq!(s.composer_action(), ComposerAction::Send { enabled: true });
}

#[test]
fn the_worktree_picker_pages_searches_and_ignores_stale_confirmations() {
    let mut s = drafting();
    let root = s.draft_project().unwrap().workspace_root.clone();
    let pick = WorktreeSelection {
        branch: "manual".into(),
        path: "/checkout/Manual".into(),
    };
    let other = WorktreeSelection {
        branch: "other".into(),
        path: "/checkout/Other".into(),
    };
    let preparing = WorktreeSelection {
        branch: "busy".into(),
        path: "/checkout/Busy".into(),
    };
    for (id, project, checkout, archived, setting_up, running) in [
        ("manual-old", "rust", &pick, true, false, false),
        ("manual-now", "notes", &pick, false, false, true),
        ("manual-remote", "rust-yoga", &pick, false, true, true),
        ("building", "rust", &preparing, false, true, true),
    ] {
        let mut shell = thread(id, project, 1);
        shell.worktree_path = Some(checkout.path.clone());
        shell.archived = archived;
        shell.activity.preparing = setting_up;
        shell.activity.run_active = running;
        s.apply(Update::ThreadUpserted(shell));
    }

    let read = |command| match command {
        Some(Command::ReadDraftWorktrees {
            request_id,
            environment_id,
            cwd,
            cursor,
            branch,
        }) => (request_id, environment_id, cwd, cursor, branch),
        other => panic!("expected a worktree read, got {other:?}"),
    };
    let complete = |s: &mut AppState, request_id, result| {
        s.apply(Update::DraftWorktreesRead { request_id, result })
    };
    let (closed, _, _, _, _) = read(s.open_draft_worktrees());
    assert!(s.close_draft_worktrees().is_none());
    let (first, env, cwd, cursor, branch) = read(s.open_draft_worktrees());
    assert_eq!(
        (env.as_str(), cwd.as_str(), cursor, branch),
        ("local", root.as_str(), 0, None)
    );
    complete(&mut s, closed, Err("stale".into()));
    assert!(s.draft_worktree_picker("").unwrap().loading);

    let mut first_page = refs(&[
        ("current", false, true, false),
        ("parent", false, false, false),
        ("missing", false, false, false),
    ]);
    first_page.refs[0].worktree_path = Some("/somewhere-else".into());
    first_page.refs[1].worktree_path = Some(
        std::path::Path::new(&root)
            .parent()
            .unwrap()
            .display()
            .to_string(),
    );
    first_page.next_cursor = Some(200);
    let mut follow = complete(&mut s, first, Ok(first_page)).follow_ups;
    let (second, _, _, cursor, _) = read(follow.pop());
    assert_eq!(cursor, 200);
    let mut final_page = refs(&[
        ("busy", false, false, false),
        ("manual", false, false, false),
        ("other", false, false, false),
    ]);
    for (reference, checkout) in final_page.refs.iter_mut().zip([&preparing, &pick, &other]) {
        reference.worktree_path = Some(checkout.path.clone());
    }
    complete(&mut s, second, Ok(final_page));
    let picker = s.draft_worktree_picker("").unwrap();
    assert_eq!(
        picker
            .choices
            .iter()
            .map(|row| row.checkout.branch.as_str())
            .collect::<Vec<_>>(),
        ["busy", "manual", "other"]
    );
    assert!(picker.choices[0].preparing);
    assert!(s.pick_draft_worktree(&preparing).is_none());
    let manual = s
        .draft_worktree_picker("CHECKOUT/MAN")
        .unwrap()
        .choices
        .pop()
        .unwrap();
    assert_eq!(manual.checkout, pick);
    assert_eq!(manual.threads, 2);
    assert!(manual.running);
    assert!(!manual.preparing);
    assert!(
        s.draft_worktree_picker("nothing")
            .unwrap()
            .choices
            .is_empty()
    );

    let (older, _, cwd, _, branch) = read(s.pick_draft_worktree(&pick));
    assert_eq!(cwd, pick.path);
    assert_eq!(branch.as_deref(), Some("manual"));
    let (latest, _, _, _, _) = read(s.pick_draft_worktree(&other));
    let confirmed = refs(&[("manual", false, true, false)]);
    complete(&mut s, older, Ok(confirmed.clone()));
    assert_eq!(
        s.new_thread_draft().unwrap().workspace,
        WorkspaceMode::CurrentCheckout
    );
    complete(&mut s, latest, Ok(confirmed.clone()));
    assert!(
        s.draft_worktree_picker("")
            .unwrap()
            .error
            .unwrap()
            .contains("/checkout/Other")
    );
    let (success, _, _, _, _) = read(s.pick_draft_worktree(&pick));
    complete(&mut s, success, Ok(confirmed));
    assert!(!s.draft_worktrees_open());

    s.set_draft("first message");
    let Some(Command::LaunchThread {
        thread_id,
        workspace,
        ..
    }) = s.submit_composer(t(1))
    else {
        panic!("expected an existing-worktree launch");
    };
    assert_eq!(
        workspace,
        WorkspacePlan::ExistingWorktree {
            worktree_path: pick.path.clone(),
            branch: Some(pick.branch)
        }
    );
    s.apply(Update::LaunchFailed {
        thread_id,
        message: "folder is gone".into(),
    });
    assert_eq!(s.draft(), "first message");
    assert_eq!(
        s.new_thread_draft().unwrap().error.as_deref(),
        Some("folder is gone")
    );
    let Some(Command::LoadRefs {
        environment_id,
        cwd,
        ..
    }) = s.set_draft_machine(&EnvironmentId::new("yoga"))
    else {
        panic!("expected to read the remote project's refs");
    };
    assert_eq!(
        s.new_thread_draft().unwrap().workspace,
        WorkspaceMode::CurrentCheckout
    );
    assert_eq!(s.new_thread_draft().unwrap().existing_worktree, None);
    assert_eq!(s.draft(), "first message");

    s.apply(Update::RefsLoaded {
        environment_id,
        cwd,
        cursor: 0,
        query: String::new(),
        result: Ok(main_and_feature()),
    });
    let (_, environment, cwd, cursor, branch) = read(s.open_draft_worktrees());
    assert_eq!(
        (environment.as_str(), cwd.as_str(), cursor, branch),
        ("yoga", "/home/m/kiln", 0, None)
    );
}
