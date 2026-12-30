use kiln_protocol::terminal_thread::Support;
use serde_json::json;

use super::super::*;
use super::ProgramStatus;

fn env(id: &str, drivers: Option<&[&str]>) -> Environment {
    Environment {
        id: EnvironmentId::new(id),
        label: id.to_owned(),
        kind: EnvironmentKind::Local,
        connection: ConnectionState::Connected,
        scratch_root: Some("/scratch".into()),
        pull_request_watch: false,
        pull_request_checks: false,
        telegram: false,
        scheduled_tasks: Default::default(),
        terminal_threads: drivers.map(|drivers| Support {
            drivers: drivers.iter().map(|d| (*d).to_owned()).collect(),
            except: Vec::new(),
        }),
    }
}

/// `kiln` runs Claude's CLI; `old` is a server that knows nothing of Terminal threads. Both have
/// Claude (one more instance with a name of its own) and Codex.
fn world() -> AppState {
    let provider = |id: &str, driver: &str| {
        json!({"instanceId": id, "driver": driver, "enabled": true, "installed": true,
               "status": "ready", "models": [{"slug": "m", "name": "M"}]})
    };
    let catalog = Catalog::from_wire(&[
        provider("claudeAgent", "claudeAgent"),
        provider("work", "claudeAgent"),
        provider("codex", "codex"),
    ]);
    let mut s = AppState::default();
    s.apply(Update::Snapshot(Snapshot {
        environments: vec![env("kiln", Some(&["claudeAgent"])), env("old", None)],
        catalogs: vec![
            (EnvironmentId::new("kiln"), catalog.clone()),
            (EnvironmentId::new("old"), catalog),
        ],
        ..Default::default()
    }));
    s
}

fn on(instance: &str) -> ModelSelection {
    ModelSelection {
        instance_id: instance.to_owned(),
        ..ModelSelection::new(ProviderKind::from_instance(instance), "m")
    }
}

fn draft(environment: &str, instance: &str) -> AppState {
    let mut s = world();
    s.draft_for(DraftTarget::NoProject(EnvironmentId::new(environment)));
    s.set_composer_model(on(instance));
    s
}

fn shell(id: &ThreadId, project: &str) -> ThreadShell {
    let now = Utc::now();
    ThreadShell {
        id: id.clone(),
        project_id: ProjectId::new(project),
        title: "In the terminal".into(),
        session: None,
        has_pending_approval: false,
        last_error: None,
        created_at: now,
        updated_at: now,
        branch: None,
        worktree_path: None,
        model: on("claudeAgent"),
        runtime_mode: RuntimeMode::FullAccess,
        archived: false,
        activity: ThreadActivity::default(),
        pull_requests: Default::default(),
        issues: Default::default(),
        lineage: Default::default(),
    }
}

/// `s` with the project its threads are in, and `t` open.
fn opened(environment: &str) -> (AppState, ThreadId) {
    let mut s = world();
    s.apply(Update::ProjectUpserted(Project {
        id: ProjectId::new("p"),
        environment_id: EnvironmentId::new(environment),
        name: "p".into(),
        workspace_root: "/p".into(),
        archived: false,
        repository_key: None,
        repository_name: None,
        repository_at_root: false,
        default_workspace: None,
        pinned: false,
        settings: Default::default(),
    }));
    let id = ThreadId::new("t");
    s.apply(Update::ThreadUpserted(shell(&id, "p")));
    s.go_to(&id);
    (s, id)
}

fn surface_reads(s: &mut AppState) -> usize {
    s.take_attachment_loads()
        .iter()
        .filter(|c| matches!(c, Command::LoadSurface { .. }))
        .count()
}

#[test]
fn the_choice_is_offered_only_where_the_server_can_run_the_providers_cli() {
    assert_eq!(
        draft("kiln", "claudeAgent").draft_surface(),
        Some(Surface::Chat)
    );
    assert_eq!(draft("kiln", "work").draft_surface(), Some(Surface::Chat));
    assert_eq!(draft("kiln", "codex").draft_surface(), None);
    assert_eq!(draft("old", "claudeAgent").draft_surface(), None);
    assert_eq!(world().draft_surface(), None, "no draft");
}

#[test]
fn an_instance_whose_cli_cant_run_offers_no_choice_though_its_driver_does() {
    let mut s = draft("kiln", "codex");
    let mut kiln = env("kiln", Some(&["claudeAgent", "codex"]));
    s.apply(Update::EnvironmentUpserted(kiln.clone()));
    assert_eq!(s.draft_surface(), Some(Surface::Chat));

    kiln.terminal_threads.as_mut().unwrap().except = vec!["codex".into()];
    s.apply(Update::EnvironmentUpserted(kiln));
    assert_eq!(s.draft_surface(), None);
    s.set_composer_model(on("claudeAgent"));
    assert_eq!(s.draft_surface(), Some(Surface::Chat));
}

/// `world`, whose `kiln` server also runs Codex's CLI.
fn world_with_codex() -> AppState {
    let mut s = world();
    s.apply(Update::EnvironmentUpserted(env(
        "kiln",
        Some(&["claudeAgent", "codex"]),
    )));
    s
}

#[test]
fn a_new_thread_starts_as_its_providers_default_until_the_user_picks() {
    let mut s = world_with_codex();
    s.set_default_surface("claudeAgent", Surface::Terminal);
    s.draft_for(DraftTarget::NoProject(EnvironmentId::new("kiln")));
    // It follows the provider, whichever of its instances is picked.
    for (instance, surface) in [
        ("codex", Surface::Chat),
        ("claudeAgent", Surface::Terminal),
        ("codex", Surface::Chat),
        ("work", Surface::Terminal),
    ] {
        s.set_composer_model(on(instance));
        assert_eq!(s.draft_surface(), Some(surface), "{instance}");
    }
    // A choice for this thread stays, and leaves the default alone.
    s.set_draft_surface(Surface::Chat);
    assert_eq!(s.draft_surface(), Some(Surface::Chat));
    s.set_draft_surface(Surface::Terminal);
    s.set_composer_model(on("codex"));
    assert_eq!(s.draft_surface(), Some(Surface::Terminal));
    assert_eq!(s.default_surface("codex"), Surface::Chat);
}

#[test]
fn a_terminal_default_launches_a_chat_thread_where_the_server_has_none() {
    let mut s = draft("old", "claudeAgent");
    s.set_default_surface("claudeAgent", Surface::Terminal);
    s.set_draft("hello");
    assert_eq!(s.draft_surface(), None);
    let Some(Command::LaunchThread { surface, .. }) = s.submit_composer(Utc::now()) else {
        panic!("not launched");
    };
    assert_eq!(surface, Surface::Chat);
}

#[test]
fn a_default_is_offered_for_each_provider_a_machine_can_run_in_the_terminal() {
    assert_eq!(world().terminal_providers(), [ProviderKind::ClaudeAgent]);
    let mut s = world_with_codex();
    s.apply(Update::EnvironmentUpserted(env("old", Some(&["codex"]))));
    assert_eq!(
        s.terminal_providers(),
        [ProviderKind::Codex, ProviderKind::ClaudeAgent],
        "each once"
    );
    for id in ["kiln", "old"] {
        s.apply(Update::EnvironmentUpserted(env(id, None)));
    }
    assert_eq!(s.terminal_providers(), []);
}

#[test]
fn a_choice_that_stops_being_possible_launches_a_chat_thread_and_comes_back() {
    let mut s = draft("kiln", "claudeAgent");
    s.set_draft_surface(Surface::Terminal);
    s.set_draft("hello");
    s.set_composer_model(on("codex"));
    assert_eq!(s.draft_surface(), None);
    s.set_composer_model(on("claudeAgent"));
    assert_eq!(s.draft_surface(), Some(Surface::Terminal));
    s.set_composer_model(on("codex"));
    let Some(Command::LaunchThread { surface, .. }) = s.submit_composer(Utc::now()) else {
        panic!("not launched");
    };
    assert_eq!(surface, Surface::Chat);
}

#[test]
fn the_first_message_is_optional_for_a_terminal_thread_only() {
    let mut s = draft("kiln", "claudeAgent");
    assert_eq!(s.composer_action(), ComposerAction::Send { enabled: false });
    s.set_draft_surface(Surface::Terminal);
    assert_eq!(s.composer_action(), ComposerAction::Send { enabled: true });
    let Some(Command::LaunchThread { surface, text, .. }) = s.submit_composer(Utc::now()) else {
        panic!("not launched");
    };
    assert_eq!((surface, text.as_str()), (Surface::Terminal, ""));
}

#[test]
fn files_cannot_go_to_the_cli_and_the_draft_says_so() {
    let mut s = draft("kiln", "claudeAgent");
    s.set_draft("look");
    s.add_composer_attachment("a.txt", "text/plain", b"x".to_vec().into())
        .unwrap();
    assert_eq!(s.draft_surface_problem(), None);
    s.set_draft_surface(Surface::Terminal);
    assert!(s.draft_surface_problem().unwrap().contains("files"));
    assert_eq!(s.submit_composer(Utc::now()), None);
    s.set_draft_surface(Surface::Chat);
    assert!(s.submit_composer(Utc::now()).is_some());
}

#[test]
fn a_thread_launched_here_is_known_to_run_in_the_terminal_without_asking() {
    let mut s = draft("kiln", "claudeAgent");
    s.set_draft_surface(Surface::Terminal);
    let Some(Command::LaunchThread { thread_id, .. }) = s.submit_composer(Utc::now()) else {
        panic!("not launched");
    };
    s.apply(Update::ThreadUpserted(shell(&thread_id, "p")));
    assert!(s.shows_terminal(&thread_id));
    assert_eq!(surface_reads(&mut s), 0);
    // Making the worktree can take a while: no "isn't running" meanwhile.
    let starting = s.cli_notice(&thread_id, ProgramStatus::Missing).unwrap();
    assert!(starting.contains("Starting Claude Code"), "{starting}");
    s.apply(Update::CliLaunched {
        thread_id: thread_id.clone(),
        start_error: Some("no such folder".into()),
    });
    let failed = s.cli_notice(&thread_id, ProgramStatus::Missing).unwrap();
    assert!(failed.contains("did not start: no such folder"), "{failed}");
}

#[test]
fn the_server_is_asked_once_what_an_opened_thread_runs_in() {
    let (mut s, id) = opened("kiln");
    assert_eq!(surface_reads(&mut s), 1);
    assert_eq!(surface_reads(&mut s), 0);
    assert!(!s.shows_terminal(&id), "a Chat thread until told otherwise");
    s.apply(Update::SurfaceLoaded {
        thread_id: id.clone(),
        surface: Some(Surface::Terminal),
    });
    assert!(s.shows_terminal(&id));
    // It never changes, so opening the thread again asks nothing.
    s.go_to(&id);
    assert_eq!(surface_reads(&mut s), 0);
}

#[test]
fn a_failed_question_is_asked_again_when_the_thread_is_opened_or_its_machine_is_back() {
    let (mut s, id) = opened("kiln");
    let fail = |s: &mut AppState| {
        s.apply(Update::SurfaceLoaded {
            thread_id: id.clone(),
            surface: None,
        });
    };
    assert_eq!(surface_reads(&mut s), 1);
    fail(&mut s);
    assert_eq!(surface_reads(&mut s), 0, "not in a loop");
    s.go_to(&id);
    assert_eq!(surface_reads(&mut s), 1);
    fail(&mut s);
    s.apply(Update::EnvironmentUpserted(Environment {
        connection: ConnectionState::Backoff,
        ..env("kiln", Some(&["claudeAgent"]))
    }));
    assert_eq!(surface_reads(&mut s), 0, "nobody to ask");
    s.apply(Update::EnvironmentUpserted(env(
        "kiln",
        Some(&["claudeAgent"]),
    )));
    assert_eq!(surface_reads(&mut s), 1);
}

#[test]
fn servers_without_terminal_threads_are_not_asked() {
    let (mut s, _) = opened("old");
    assert_eq!(surface_reads(&mut s), 0);
}

#[test]
fn a_terminal_thread_has_no_message_field_in_either_view() {
    let (mut s, id) = opened("kiln");
    assert!(s.has_message_field() && s.can_add_to_message());
    s.apply(Update::SurfaceLoaded {
        thread_id: id.clone(),
        surface: Some(Surface::Terminal),
    });
    assert!(!s.has_message_field() && !s.can_add_to_message());
    s.show_conversation(&id, true);
    assert!(!s.shows_terminal(&id) && s.runs_in_terminal(&id));
    assert!(!s.has_message_field());
    s.show_conversation(&id, false);
    assert!(s.shows_terminal(&id));
}

#[test]
fn an_exit_before_the_first_prompt_explains_the_trust_question() {
    let (mut s, id) = opened("kiln");
    s.apply(Update::SurfaceLoaded {
        thread_id: id.clone(),
        surface: Some(Surface::Terminal),
    });
    assert_eq!(s.cli_notice(&id, ProgramStatus::Running), None);
    let refused = ProgramStatus::Exited { failed: true };
    let notice = s.cli_notice(&id, refused).unwrap();
    assert!(notice.contains("“No, exit”"), "{notice}");
    assert!(notice.contains("trust"), "{notice}");
    // "No, exit" is a failure to Claude; leaving with `/exit` is not.
    let left = s.cli_notice(&id, ProgramStatus::Exited { failed: false });
    assert_eq!(left.unwrap(), "Claude Code has exited.");
    // Once it has taken a prompt, the question was answered.
    let mut prompted = shell(&id, "p");
    prompted.activity.latest_run_id = Some("run-1".into());
    s.apply(Update::ThreadUpserted(prompted));
    let notice = s.cli_notice(&id, refused).unwrap();
    assert_eq!(notice, "Claude Code has exited.");
}

#[test]
fn a_working_thread_is_asked_about_unopened_and_asks_before_it_ends() {
    let (mut s, open) = opened("kiln");
    s.take_attachment_loads();
    let id = ThreadId::new("unopened");
    let mut working = shell(&id, "p");
    working.activity.run_active = true;
    let mut codex = working.clone();
    codex.id = ThreadId::new("codex");
    codex.model = on("codex");
    s.apply(Update::ThreadUpserted(codex));
    s.apply(Update::ThreadUpserted(working));
    let reads = s.take_attachment_loads();
    let read = Command::LoadSurface {
        thread_id: id.clone(),
    };
    assert_eq!(reads, [read], "not the one that can only be a Chat thread");
    assert_eq!(surface_reads(&mut s), 0, "once");

    // Until the server has said, it may be a Terminal thread.
    let archive = ConfirmedAction::ArchiveThread(id.clone());
    assert!(s.requires_confirmation(&archive));
    s.apply(Update::SurfaceLoaded {
        thread_id: id.clone(),
        surface: Some(Surface::Chat),
    });
    assert!(!s.requires_confirmation(&archive), "as the settings say");
    s.apply(Update::SurfaceLoaded {
        thread_id: id.clone(),
        surface: Some(Surface::Terminal),
    });
    assert!(s.requires_confirmation(&archive));
    let mut never = s.confirmations();
    never.thread_delete = false;
    s.set_confirmations(never);
    assert!(s.requires_confirmation(&ConfirmedAction::DeleteThread(id)));
    assert!(!s.requires_confirmation(&ConfirmedAction::DeleteThread(open.clone())));
    assert!(!s.requires_confirmation(&ConfirmedAction::ArchiveThread(open)));
}

#[test]
fn an_archived_threads_cli_is_not_offered_to_be_resumed() {
    let (mut s, id) = opened("kiln");
    s.apply(Update::SurfaceLoaded {
        thread_id: id.clone(),
        surface: Some(Surface::Terminal),
    });
    let exited = ProgramStatus::Exited { failed: false };
    assert!(s.can_resume_cli(&id, exited));
    s.archive(&id);
    assert!(!s.can_resume_cli(&id, exited));
}

#[test]
fn a_subagent_that_outlives_the_turn_is_work_that_ends_with_the_cli() {
    let (mut s, id) = opened("kiln");
    s.apply(Update::SurfaceLoaded {
        thread_id: id.clone(),
        surface: Some(Surface::Terminal),
    });
    for (running, asks) in [(Some(1), true), (Some(0), false)] {
        let mut thread = shell(&id, "p");
        thread.activity.running_subagent_count = running;
        s.apply(Update::ThreadUpserted(thread));
        let archive = ConfirmedAction::ArchiveThread(id.clone());
        assert_eq!(s.requires_confirmation(&archive), asks, "{running:?}");
    }
}
