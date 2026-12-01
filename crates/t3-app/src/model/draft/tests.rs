use chrono::{DateTime, TimeZone, Utc};

use super::super::*;
use super::title_from;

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
        pinned: false,
        settings: Default::default(),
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
    }
}

fn worktree_thread(id: &str, project: &str, updated: i64, branch: &str) -> ThreadShell {
    ThreadShell {
        branch: Some(branch.to_owned()),
        worktree_path: Some(format!("/wt/{branch}")),
        ..thread(id, project, updated)
    }
}

/// The user's MacBook ("Local", with a "No project" folder) with `t3-rust` and `notes`, and a
/// second machine, `yoga`, that has its own `t3-rust` checkout and a "No project" folder too.
fn world() -> AppState {
    let mut s = AppState::default();
    s.apply(Update::Snapshot(Snapshot {
        environments: vec![
            env(
                "yoga",
                "matthew-yoga",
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
            project("rust", "t3-rust", "local", "/Users/m/t3-rust"),
            project("notes", "notes", "local", "/Users/m/notes"),
            project("scratch", "No project", "local", "/Users/m/scratch"),
            project("rust-yoga", "t3-rust", "yoga", "/home/m/t3-rust"),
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
            })
            .collect(),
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
    }) = command
    else {
        panic!("a project draft asks for its refs, got {command:?}");
    };
    s.apply(Update::RefsLoaded {
        environment_id,
        cwd,
        result: Ok(main_and_feature()),
    });
    s
}

fn launch(command: Option<Command>) -> Command {
    command.expect("a launch command")
}

// ---- the project chooser ------------------------------------------------------------------

#[test]
fn the_chooser_lists_every_machines_projects_with_machine_and_path_and_numbers_them() {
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
            ("t3-rust", "Local · /Users/m/t3-rust", Some(2)),
            ("t3-rust", "matthew-yoga · /home/m/t3-rust", Some(3)),
        ],
        "the scratch project is the 'No project' entry, never a project row"
    );
}

#[test]
fn the_current_project_leads_the_chooser_and_no_project_follows_it() {
    let mut s = world();
    s.select(&ThreadId::new("r1"));
    let choices = s.new_thread_choices();
    assert_eq!(choices[0].title, "t3-rust");
    assert!(choices[0].current);
    assert_eq!(choices[0].subtitle, "Current · Local · /Users/m/t3-rust");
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
            "matthew-yoga",
            EnvironmentKind::Remote,
            Some("/home/m/scratch"),
        )
    }));
    assert!(
        s.new_thread_choices()
            .iter()
            .all(|c| !c.subtitle.starts_with("matthew-yoga"))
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
            cwd: "/home/m/t3-rust".into(),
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
fn with_no_previous_worktree_the_picker_offers_two_choices() {
    let s = drafting();
    let labels: Vec<_> = s
        .draft_workspace_options()
        .into_iter()
        .map(|o| o.label)
        .collect();
    assert_eq!(labels, ["Current checkout", "New worktree"]);
}

#[test]
fn a_folder_that_is_not_a_repository_only_offers_its_own_checkout() {
    let mut s = world();
    let Some(Command::LoadRefs {
        environment_id,
        cwd,
    }) = s.start_draft(DraftTarget::Project(ProjectId::new("notes")))
    else {
        panic!()
    };
    s.set_draft_workspace(WorkspaceMode::NewWorktree);
    s.apply(Update::RefsLoaded {
        environment_id,
        cwd,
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
        cwd: "/Users/m/t3-rust".into(),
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
        .map(|m| (m.label, m.selected))
        .collect();
    assert_eq!(
        machines,
        [
            ("Local".to_owned(), true),
            ("matthew-yoga".to_owned(), false)
        ]
    );

    let command = s.set_draft_machine(&EnvironmentId::new("yoga"));
    assert_eq!(
        command,
        Some(Command::LoadRefs {
            environment_id: EnvironmentId::new("yoga"),
            cwd: "/home/m/t3-rust".into()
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
    assert_eq!(machines, ["Local", "matthew-yoga"]);
    s.set_draft_machine(&EnvironmentId::new("yoga"));
    let draft = s.new_thread_draft().unwrap();
    assert_eq!(
        (draft.environment_id.clone(), draft.project_id.clone()),
        (EnvironmentId::new("yoga"), None)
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
    let long = "x".repeat(80);
    assert_eq!(title_from(&long), format!("{}...", "x".repeat(50)));
    assert_eq!(title_from(&"é".repeat(50)), "é".repeat(50));
}
