//! Terminal threads (#114): the choice of Chat or Terminal, and the CLI in place of the composer.

use kiln_app::model::settings_nav::SettingsSection;
use kiln_app::model::{
    ApprovalDecision, ApprovalState, Catalog, ConnectionState, Environment, EnvironmentId,
    EnvironmentKind, ItemId, ItemKind, Question, QuestionOption, QuestionState, RequestId,
    SessionStatus, Surface, TranscriptItem, TurnRef,
};
use kiln_app::terminal::remote::{RemoteCommand, RemoteEvent};
use kiln_protocol::terminal::{
    TerminalAttachStreamEvent as Event, TerminalSessionSnapshot, TerminalSessionStatus,
};
use kiln_protocol::terminal_thread::Support;

use super::*;

/// The demo's local machine, able to run these providers' CLIs (`None`: an older or a T3 server).
fn local(drivers: Option<&[&str]>) -> Environment {
    Environment {
        id: EnvironmentId::new("env-local"),
        label: "This Mac".into(),
        kind: EnvironmentKind::Local,
        connection: ConnectionState::Connected,
        scratch_root: None,
        pull_request_watch: true,
        pull_request_checks: false,
        telegram: false,
        scheduled_tasks: Default::default(),
        terminal_threads: drivers.map(|drivers| Support {
            drivers: drivers.iter().map(|d| (*d).to_owned()).collect(),
            except: Vec::new(),
        }),
    }
}

fn push(cx: &mut TestAppContext, pushed: &Pushed, update: Update) {
    pushed.borrow().as_ref().unwrap().try_send(update).unwrap();
    cx.run_until_parked();
}

fn draw(cx: &mut TestAppContext, window: WindowHandle<Root>) {
    step_in(cx, window, &|window, cx| window.render_frame(cx));
}

fn click(cx: &mut TestAppContext, window: WindowHandle<Root>, id: &'static str) {
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click(id, cx);
    });
    draw(cx, window);
}

fn shown(cx: &mut TestAppContext, window: WindowHandle<Root>, id: &'static str) -> bool {
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.try_find(id).is_some()
    })
    .unwrap()
}

/// Whether the row under the terminal says `text`, to a screen reader as well.
fn says(cx: &mut TestAppContext, window: WindowHandle<Root>, text: &str) -> bool {
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        window
            .try_find("cli-notice")
            .is_some_and(|notice| notice.label().unwrap_or_default().contains(text))
    })
    .unwrap()
}

/// A draft in the demo's kiln project, with Claude picked.
fn draft(cx: &mut TestAppContext, drivers: Option<&[&str]>) -> Hooked {
    let hooked = open_with_hooks(cx);
    let (window, _, _, _, pushed) = &hooked;
    push(cx, pushed, Update::EnvironmentUpserted(local(drivers)));
    let provider = |id: &str, model: &str| {
        serde_json::json!({"instanceId": id, "driver": id, "enabled": true, "installed": true,
                           "status": "ready", "models": [{"slug": model, "name": model}]})
    };
    push(
        cx,
        pushed,
        Update::ProvidersUpdated {
            environment_id: EnvironmentId::new("env-local"),
            catalog: Catalog::from_wire(&[
                provider("claudeAgent", "Opus"),
                provider("codex", "Gpt"),
            ]),
        },
    );
    step_in(cx, *window, &|window, cx| {
        window.render_frame(cx);
        window.press("secondary-shift-n", cx);
    });
    pick_model(cx, *window, "Opus");
    push(
        cx,
        pushed,
        Update::RefsLoaded {
            environment_id: EnvironmentId::new("env-local"),
            cwd: "~/projects/kiln".into(),
            query: String::new(),
            cursor: 0,
            result: Ok(Default::default()),
        },
    );
    hooked
}

fn pick_model(cx: &mut TestAppContext, window: WindowHandle<Root>, name: &'static str) {
    click(cx, window, "model-picker");
    step_in(cx, window, &|window, cx| {
        window.input(name, cx);
        window.render_frame(cx);
        window.click(("picker-model", 0usize), cx);
    });
    draw(cx, window);
}

/// The demo's first thread, which the server says runs in the terminal.
fn terminal_thread(cx: &mut TestAppContext) -> Hooked {
    terminal_thread_of(cx, kiln_app::model::ProviderKind::ClaudeAgent, "opus")
}

fn terminal_thread_of(
    cx: &mut TestAppContext,
    provider: kiln_app::model::ProviderKind,
    model: &str,
) -> Hooked {
    TERMINALS.with(|t| t.borrow_mut().clear());
    let hooked = open_with_hooks(cx);
    let (window, _, commands, _, pushed) = &hooked;
    push(
        cx,
        pushed,
        Update::EnvironmentUpserted(local(Some(&["claudeAgent", "codex"]))),
    );
    let mut shell = demo_snapshot(Utc::now()).threads[0].clone();
    shell.id = ThreadId::new("t-cli");
    shell.title = "In the terminal".into();
    shell.model = kiln_app::model::ModelSelection::new(provider, model);
    shell.activity.latest_run_id = None;
    push(cx, pushed, Update::ThreadUpserted(shell));
    click(cx, *window, "thread-t-cli");
    assert!(
        commands.borrow().contains(&Command::LoadSurface {
            thread_id: ThreadId::new("t-cli")
        }),
        "the server is asked what the thread runs in"
    );
    push(
        cx,
        pushed,
        Update::SurfaceLoaded {
            thread_id: ThreadId::new("t-cli"),
            surface: Some(Surface::Terminal),
        },
    );
    draw(cx, *window);
    hooked
}

fn snapshot(status: TerminalSessionStatus, history: &str) -> TerminalSessionSnapshot {
    TerminalSessionSnapshot {
        thread_id: "t-cli".into(),
        terminal_id: "agent".into(),
        cwd: "/".into(),
        worktree_path: None,
        status,
        pid: Some(1),
        supports_conditional_writes: Some(true),
        history: history.into(),
        history_sequence_state: None,
        exit_code: None,
        exit_signal: None,
        label: "Claude Code".into(),
        updated_at: String::new(),
        sequence: Some(1),
        cols: Some(80),
        rows: Some(24),
        error: None,
    }
}

/// What the server says of the CLI attached to last.
fn server(cx: &mut TestAppContext, event: RemoteEvent) {
    TERMINALS.with(|t| {
        let t = t.borrow();
        t.last().expect("attached").events.try_send(event).unwrap()
    });
    cx.run_until_parked();
}

fn running(cx: &mut TestAppContext, history: &str) {
    server(
        cx,
        RemoteEvent::Stream(Box::new(Event::Snapshot {
            snapshot: snapshot(TerminalSessionStatus::Running, history),
        })),
    );
}

fn exited(cx: &mut TestAppContext, code: i32) {
    server(
        cx,
        RemoteEvent::Stream(Box::new(Event::Exited {
            thread_id: "t-cli".into(),
            terminal_id: "agent".into(),
            sequence: Some(9),
            exit_code: Some(code),
            exit_signal: None,
        })),
    );
}

fn typed() -> String {
    TERMINALS.with(|t| {
        let t = t.borrow();
        let commands = &t.last().expect("attached").commands;
        let mut bytes = Vec::new();
        while let Ok(command) = commands.try_recv() {
            if let RemoteCommand::Write(more) = command {
                bytes.extend(more);
            }
        }
        String::from_utf8(bytes).unwrap()
    })
}

#[gpui_kit::test]
fn a_new_thread_offers_chat_or_terminal_and_the_first_message_is_optional(cx: &mut TestAppContext) {
    let (window, workspace, commands, _, _) = draft(cx, Some(&["claudeAgent"]));
    let surface =
        |cx: &mut TestAppContext| workspace.read_with(cx, |ws, _| ws.state().draft_surface());
    assert!(shown(cx, window, "draft-surface"));
    assert_eq!(surface(cx), Some(Surface::Chat), "Chat is preselected");
    // Both are named, and their accessible Click is `on_click`.
    step_in(cx, window, &|window, cx| {
        window.find_by_label("Chat");
        click_label(window, "Terminal", cx);
    });
    assert_eq!(surface(cx), Some(Surface::Terminal));
    click(cx, window, "draft-surface-chat");
    assert_eq!(surface(cx), Some(Surface::Chat));

    // Another provider has no such choice; the pick comes back with Claude.
    click(cx, window, "draft-surface-terminal");
    pick_model(cx, window, "Gpt");
    assert!(!shown(cx, window, "draft-surface"));
    pick_model(cx, window, "Opus");
    assert!(shown(cx, window, "draft-surface"));

    click(cx, window, "send");
    let launched = commands.borrow().last().cloned();
    let Some(Command::LaunchThread { surface, text, .. }) = launched else {
        panic!("{launched:?}");
    };
    assert_eq!((surface, text.as_str()), (Surface::Terminal, ""));
}

fn open_thread_settings(
    cx: &mut TestAppContext,
    window: WindowHandle<Root>,
    workspace: &Entity<Workspace>,
) {
    step_in(cx, window, &|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.open_settings_at(SettingsSection::Threads, window, cx)
        });
    });
    draw(cx, window);
}

/// Whether the radio button with this accessible name is on.
fn on(cx: &mut TestAppContext, window: WindowHandle<Root>, label: &'static str) -> bool {
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        let option = window.find_by_label(label);
        assert_eq!(option.role(), Some(gpui_kit::Role::RadioButton), "{label}");
        option.checked() == Some(true)
    })
    .unwrap()
}

#[gpui_kit::test]
fn a_providers_default_is_set_in_settings_preselected_and_remembered(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ui-preferences.json");
    let use_file = |cx: &mut TestAppContext, hooked: &Hooked| {
        step_in(cx, hooked.0, &|window, cx| {
            hooked.1.update(cx, |ws, cx| {
                ws.set_preferences_file(path.clone(), window, cx)
            });
        });
        draw(cx, hooked.0);
    };
    let hooked = draft(cx, Some(&["claudeAgent", "codex"]));
    use_file(cx, &hooked);
    let (window, workspace, commands, ..) = &hooked;
    let window = *window;
    assert!(on(cx, window, "Chat"), "Chat until changed");

    open_thread_settings(cx, window, workspace);
    assert!(on(cx, window, "Chat for Claude") && on(cx, window, "Chat for Codex"));
    let sent = commands.borrow().len();
    // The accessible Click is `on_click`.
    step_in(cx, window, &|window, cx| {
        click_label(window, "Terminal for Claude", cx)
    });
    assert!(on(cx, window, "Terminal for Claude") && !on(cx, window, "Chat for Claude"));
    assert!(on(cx, window, "Chat for Codex"));
    assert_eq!(commands.borrow().len(), sent, "no server is told");

    // The new-thread page follows it with the provider, until the user picks.
    click(cx, window, "settings-close");
    assert!(on(cx, window, "Terminal"));
    pick_model(cx, window, "Gpt");
    assert!(on(cx, window, "Chat"));
    click(cx, window, "draft-surface-chat");
    pick_model(cx, window, "Opus");
    assert!(on(cx, window, "Chat"), "the user's own choice stays");

    // The app opened again.
    let again = draft(cx, Some(&["claudeAgent", "codex"]));
    use_file(cx, &again);
    assert!(on(cx, again.0, "Terminal"));
    open_thread_settings(cx, again.0, &again.1);
    assert!(on(cx, again.0, "Terminal for Claude") && on(cx, again.0, "Chat for Codex"));
}

#[gpui_kit::test]
fn the_default_is_offered_only_for_providers_with_terminal_threads(cx: &mut TestAppContext) {
    let (window, workspace, _, _, pushed) = draft(cx, None);
    open_thread_settings(cx, window, &workspace);
    assert!(shown(cx, window, "default-model"), "on the Threads page");
    assert!(!shown(cx, window, "default-surfaces"));
    push(
        cx,
        &pushed,
        Update::EnvironmentUpserted(local(Some(&["claudeAgent"]))),
    );
    assert!(shown(cx, window, "default-surface-claudeAgent"));
    assert!(!shown(cx, window, "default-surface-codex"));
}

#[gpui_kit::test]
fn the_choice_is_hidden_where_the_server_has_no_terminal_threads(cx: &mut TestAppContext) {
    let (window, workspace, commands, _, _) = draft(cx, None);
    assert!(!shown(cx, window, "draft-surface"));
    step_in(cx, window, &|window, cx| {
        workspace
            .read(cx)
            .composer_focus_handle(cx)
            .focus(window, cx);
        window.input("hello", cx);
    });
    step_in(cx, window, &|window, cx| window.press("enter", cx));
    let launched = commands.borrow().last().cloned();
    assert!(
        matches!(
            &launched,
            Some(Command::LaunchThread {
                surface: Surface::Chat,
                ..
            })
        ),
        "{launched:?}"
    );
}

#[gpui_kit::test]
fn a_launched_terminal_thread_opens_at_its_terminal_ready_to_type(cx: &mut TestAppContext) {
    TERMINALS.with(|t| t.borrow_mut().clear());
    let (window, _, commands, _, pushed) = draft(cx, Some(&["claudeAgent"]));
    click(cx, window, "draft-surface-terminal");
    click(cx, window, "send");
    let Some(Command::LaunchThread { thread_id, .. }) = commands.borrow().last().cloned() else {
        panic!("not launched");
    };
    let mut shell = demo_snapshot(Utc::now()).threads[0].clone();
    shell.id = thread_id;
    push(cx, &pushed, Update::ThreadUpserted(shell));
    draw(cx, window);
    assert!(shown(cx, window, "agent-terminal"));
    // The worktree may still be being made: there is no terminal to attach to yet.
    server(cx, RemoteEvent::Missing);
    assert!(says(cx, window, "Starting Claude Code"));
    running(cx, "> ");
    assert!(!shown(cx, window, "cli-notice"));
    step_in(cx, window, &|window, cx| window.input("hi", cx));
    cx.run_until_parked();
    assert_eq!(typed(), "hi");
}

/// At the terminal itself Esc does it.
#[gpui_kit::test]
fn a_running_turn_can_be_stopped_from_the_conversation(cx: &mut TestAppContext) {
    let (window, workspace, commands, _, pushed) = terminal_thread(cx);
    let id = ThreadId::new("t-cli");
    let set = |cx: &mut TestAppContext, status: SessionStatus| {
        let mut shell = workspace.read_with(cx, |ws, _| ws.state().thread(&id).unwrap().clone());
        shell.session = Some(status);
        shell.has_pending_approval = false;
        push(cx, &pushed, Update::ThreadUpserted(shell));
    };
    set(cx, SessionStatus::Ready);
    click(cx, window, "thread-surface-conversation");
    assert!(!shown(cx, window, "stop"));
    set(cx, SessionStatus::Running);
    step_in(cx, window, &|window, cx| {
        click_label(window, "Stop response", cx)
    });
    let stopped = commands.borrow().last().cloned();
    let thread_id = id.clone();
    assert_eq!(stopped, Some(Command::Stop { thread_id }));
}

#[gpui_kit::test]
fn a_terminal_thread_shows_its_cli_in_place_of_the_composer_and_switches_to_the_conversation(
    cx: &mut TestAppContext,
) {
    let (window, _, _, _, _) = terminal_thread(cx);
    // It is on the server although the project is on this computer, so it outlives the app.
    let request = TERMINALS.with(|t| t.borrow().last().unwrap().request.clone());
    assert_eq!(request.environment_id, EnvironmentId::new("env-local"));
    assert_eq!(request.thread_id, ThreadId::new("t-cli"));
    assert_eq!(request.terminal_id, "agent");

    running(cx, "Welcome\r\n> ");
    assert!(shown(cx, window, "agent-terminal"));
    assert!(!shown(cx, window, "composer-card"));
    assert!(!shown(cx, window, "transcript"));
    click(cx, window, "agent-terminal");
    step_in(cx, window, &|window, cx| window.input("hello", cx));
    cx.run_until_parked();
    assert_eq!(typed(), "hello");

    step_in(cx, window, &|window, cx| {
        click_label(window, "Conversation", cx)
    });
    assert!(shown(cx, window, "transcript"));
    assert!(!shown(cx, window, "agent-terminal"));
    assert!(
        !shown(cx, window, "composer-card"),
        "there is nowhere else to type to the agent"
    );
    step_in(cx, window, &|window, cx| {
        click_label(window, "Open terminal", cx)
    });
    assert!(shown(cx, window, "agent-terminal"));
    step_in(cx, window, &|window, cx| window.input("again", cx));
    cx.run_until_parked();
    assert_eq!(typed(), "again", "the terminal takes the keys");
    let attached = TERMINALS.with(|t| t.borrow().len());
    assert_eq!(attached, 1, "it stays attached while out of sight");

    // A Chat thread has its composer, which gets the keys back.
    click(cx, window, "thread-t-relay");
    assert!(shown(cx, window, "composer-card"));
    assert!(!shown(cx, window, "thread-surface"));
    step_in(cx, window, &|window, cx| window.input("chat", cx));
    cx.run_until_parked();
    assert_eq!(typed(), "");
}

#[gpui_kit::test]
fn a_cli_that_closes_at_the_trust_question_keeps_its_output_and_explains(cx: &mut TestAppContext) {
    let (window, workspace, _, _, _) = terminal_thread(cx);
    running(cx, "Do you trust this folder?\r\n");
    exited(cx, 1);
    assert!(says(cx, window, "“No, exit” was preselected"));
    let screen = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            let pane = workspace.read(cx).agent_terminal().unwrap();
            pane.update(cx, |pane, _| pane.screen_text())
        })
    };
    assert!(screen(cx).contains("Do you trust this folder?"));

    // Started again, from here or elsewhere: the pane follows.
    running(cx, "> ");
    assert!(!shown(cx, window, "cli-notice"));
    click(cx, window, "agent-terminal");
    step_in(cx, window, &|window, cx| window.input("y", cx));
    cx.run_until_parked();
    assert_eq!(typed(), "y");

    // A clean exit does not take the terminal away either.
    exited(cx, 0);
    assert!(shown(cx, window, "agent-terminal"));
    assert!(says(cx, window, "Claude Code has exited."));
    server(cx, RemoteEvent::Missing);
    assert!(says(cx, window, "Claude Code is not running."));
}

#[gpui_kit::test]
fn the_palette_switches_views_for_the_keyboard(cx: &mut TestAppContext) {
    let (window, _, _, _, _) = terminal_thread(cx);
    running(cx, "> ");
    for (command, id) in [
        ("Show conversation", "transcript"),
        ("Show agent terminal", "agent-terminal"),
    ] {
        step_in(cx, window, &|window, cx| {
            window.press("secondary-k", cx);
            window.render_frame(cx);
            window.input(command, cx);
        });
        step_in(cx, window, &|window, cx| window.press("enter", cx));
        assert!(shown(cx, window, id), "{command}");
    }
}

#[gpui_kit::test]
fn find_goes_to_the_conversation_which_is_what_it_searches(cx: &mut TestAppContext) {
    let (window, _, _, _, _) = terminal_thread(cx);
    running(cx, "> ");
    step_in(cx, window, &|window, cx| window.press("secondary-f", cx));
    assert!(shown(cx, window, "transcript"));
    assert!(!shown(cx, window, "agent-terminal"));
}

fn resumes(commands: &std::cell::RefCell<Vec<Command>>) -> usize {
    let resume = Command::ResumeCli {
        thread_id: ThreadId::new("t-cli"),
    };
    commands.borrow().iter().filter(|c| **c == resume).count()
}

#[gpui_kit::test]
fn an_exited_cli_is_resumed_with_a_button_beside_its_last_output(cx: &mut TestAppContext) {
    let (window, workspace, commands, _, pushed) = terminal_thread(cx);
    let resumed = |cx: &mut TestAppContext, error: Option<&str>| {
        push(
            cx,
            &pushed,
            Update::CliResumed {
                thread_id: ThreadId::new("t-cli"),
                error: error.map(str::to_owned),
            },
        );
    };
    running(cx, "last words\r\n");
    assert!(!shown(cx, window, "resume-cli"));
    exited(cx, 0);
    let screen = cx.update(|cx| {
        let pane = workspace.read(cx).agent_terminal().unwrap();
        pane.update(cx, |pane, _| pane.screen_text())
    });
    assert!(screen.contains("last words"));

    // By its name, as a screen reader finds it. While it starts there is no second press.
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        click_label(window, "Resume", cx)
    });
    assert_eq!(resumes(&commands), 1);
    assert!(says(cx, window, "Starting Claude Code"));
    assert!(!shown(cx, window, "resume-cli"));
    running(cx, "> ");
    resumed(cx, None);
    assert!(!shown(cx, window, "cli-notice"));
    typed();
    step_in(cx, window, &|window, cx| window.input("hi", cx));
    cx.run_until_parked();
    assert_eq!(typed(), "hi", "the terminal has the keys");

    // It exits straight away: the button is back, and nothing is tried by itself.
    exited(cx, 1);
    assert!(shown(cx, window, "resume-cli"));
    assert_eq!(resumes(&commands), 1);

    // One that cannot start says why, until it does.
    click(cx, window, "resume-cli");
    resumed(cx, Some("The folder is gone."));
    assert!(says(cx, window, "did not start: The folder is gone."));
    assert!(shown(cx, window, "resume-cli"));
    running(cx, "> ");
    exited(cx, 0);
    assert!(says(cx, window, "Claude Code has exited."));

    // The server was restarted and has no terminal for it.
    server(cx, RemoteEvent::Missing);
    assert!(shown(cx, window, "resume-cli"));
}

/// The thread `t-cli`, working or not.
fn working(cx: &mut TestAppContext, pushed: &Pushed, workspace: &Entity<Workspace>, on: bool) {
    let mut shell = cx.update(|cx| {
        let state = workspace.read(cx).state();
        state.thread(&ThreadId::new("t-cli")).unwrap().clone()
    });
    shell.activity.run_active = on;
    shell.has_pending_approval = false;
    shell.activity.running_subagent_count = None;
    shell.session = on.then_some(kiln_app::model::SessionStatus::Running);
    push(cx, pushed, Update::ThreadUpserted(shell));
}

#[gpui_kit::test]
fn ending_a_thread_whose_cli_is_working_asks_first(cx: &mut TestAppContext) {
    let (window, workspace, commands, _, pushed) = terminal_thread(cx);
    running(cx, "> ");
    working(cx, &pushed, &workspace, true);
    let archive = |cx: &mut TestAppContext| {
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            window.press("secondary-k", cx);
            window.render_frame(cx);
            window.input("archive thread:", cx);
        });
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            window.press("enter", cx)
        });
    };
    let id = ThreadId::new("t-cli");
    let ended = |commands: &std::cell::RefCell<Vec<Command>>| {
        let of = |c: &&Command| {
            matches!(
                c,
                Command::ArchiveThread { .. } | Command::DeleteThread { .. }
            )
        };
        commands
            .borrow()
            .iter()
            .filter(of)
            .cloned()
            .collect::<Vec<_>>()
    };

    archive(cx);
    assert!(shown(cx, window, "confirm-dialog"));
    let asked = cx
        .update_window(window.into(), |_, window, _| {
            let dialog = window.try_find("confirm-dialog").unwrap();
            dialog.label().unwrap_or_default().to_string()
        })
        .unwrap();
    assert!(
        asked.contains(
            "Claude Code is still working in this thread. Archiving the thread stops it."
        ),
        "{asked}"
    );
    click(cx, window, "confirm-cancel");
    assert_eq!(ended(&commands), []);

    step_in(cx, window, &|window, cx| {
        workspace.update(cx, |ws, cx| ws.ask_delete_thread(&id, window, cx))
    });
    assert!(shown(cx, window, "confirm-dialog"));
    click(cx, window, "confirm-cancel");
    assert_eq!(ended(&commands), []);

    step_in(cx, window, &|window, cx| {
        workspace.update(cx, |ws, cx| ws.request_archive_thread(&id, window, cx))
    });
    click(cx, window, "confirm-accept");
    let archived = Command::ArchiveThread {
        thread_id: id.clone(),
    };
    assert_eq!(ended(&commands), [archived]);
}

#[gpui_kit::test]
fn ending_a_thread_whose_cli_is_idle_does_not_ask(cx: &mut TestAppContext) {
    let (window, workspace, commands, _, pushed) = terminal_thread(cx);
    working(cx, &pushed, &workspace, false);
    let id = ThreadId::new("t-cli");
    step_in(cx, window, &|window, cx| {
        workspace.update(cx, |ws, cx| ws.request_archive_thread(&id, window, cx))
    });
    let asked = cx
        .update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            let dialog = window.try_find("confirm-dialog")?;
            dialog.label().map(|label| label.to_string())
        })
        .unwrap();
    assert_eq!(asked, None);
    assert!(
        commands
            .borrow()
            .contains(&Command::ArchiveThread { thread_id: id })
    );
}

/// An approval and a question the CLI waits on; `unanswerable` says why not from here.
fn asked(unanswerable: Option<&str>) -> [ItemKind; 2] {
    let approval = ItemKind::Approval {
        request_id: RequestId::new("r"),
        summary: "touch a.txt".into(),
        detail: unanswerable.unwrap_or_default().into(),
        app_name: None,
        options: Vec::new(),
        state: ApprovalState::Pending,
        unanswerable: unanswerable.map(str::to_owned),
        by_subagent: false,
    };
    let option = |label: &str| QuestionOption {
        label: label.into(),
        description: String::new(),
        value: None,
    };
    let question = ItemKind::Question {
        request_id: RequestId::new("r"),
        questions: vec![Question {
            id: "q".into(),
            header: "Color".into(),
            question: "Red or blue?".into(),
            options: vec![option("Red"), option("Blue")],
            multi_select: false,
            allow_custom_answer: None,
            initial_answer: None,
            required: None,
        }],
        state: QuestionState::Pending,
        answers: Vec::new(),
        by_message: false,
        unanswerable: unanswerable.map(str::to_owned),
        by_subagent: false,
    };
    [approval, question]
}

fn ask(cx: &mut TestAppContext, window: WindowHandle<Root>, pushed: &Pushed, kind: ItemKind) {
    let item = TranscriptItem {
        turn: TurnRef {
            run_id: Some("run-1".into()),
            updated_at: None,
        },
        id: ItemId::new("asked"),
        created_at: Utc::now(),
        kind,
    };
    push(
        cx,
        pushed,
        Update::ItemUpserted {
            thread_id: ThreadId::new("t-cli"),
            item: Arc::new(item),
        },
    );
    draw(cx, window);
}

#[gpui_kit::test]
fn a_request_of_the_cli_is_answered_from_the_conversation(cx: &mut TestAppContext) {
    let (window, _, commands, _, pushed) = terminal_thread(cx);
    click(cx, window, "thread-surface-conversation");
    let [approval, question] = asked(None);
    for (label, decision) in [
        ("Approve", ApprovalDecision::Approve),
        ("Deny", ApprovalDecision::Deny),
    ] {
        ask(cx, window, &pushed, approval.clone());
        assert!(shown(cx, window, "approval-card"));
        step_in(cx, window, &|window, cx| click_label(window, label, cx));
        let answered = commands.borrow().last().cloned();
        assert!(
            matches!(&answered, Some(Command::RespondToApproval { decision: given, .. })
                if *given == decision),
            "{answered:?}"
        );
        assert!(!shown(cx, window, "approval-card"));
    }

    ask(cx, window, &pushed, question);
    assert!(shown(cx, window, "question-card"));
    // The CLI takes answers alone.
    assert!(!shown(cx, window, "question-dismiss"));
    click(cx, window, "q-q-opt-1");
    click(cx, window, "question-submit");
    let answered = commands.borrow().last().cloned();
    let Some(Command::RespondToQuestion { answers, .. }) = &answered else {
        panic!("{answered:?}");
    };
    assert!(format!("{answers:?}").contains("Blue"), "{answers:?}");
}

#[gpui_kit::test]
fn a_request_of_the_cli_shows_where_to_answer_it_and_no_buttons(cx: &mut TestAppContext) {
    let why = "This thread runs in the terminal. Open its terminal to answer.";
    let (window, workspace, _, _, pushed) = terminal_thread(cx);
    let [approval, question] = asked(Some(why));
    click(cx, window, "thread-surface-conversation");
    for kind in [approval, question] {
        ask(cx, window, &pushed, kind);
        let label = cx
            .update_window(window.into(), |_, window, _| {
                let why = window.find("no-answer-here");
                why.label().unwrap_or_default().to_string()
            })
            .unwrap();
        assert_eq!(label, why);
        assert!(!shown(cx, window, "approval-card"));
        assert!(!shown(cx, window, "question-body"));
        workspace.read_with(cx, |ws, _| {
            assert!(ws.state().pending_approval().is_none());
            assert!(ws.state().pending_question().is_none());
        });
    }
}

/// Claude draws a subagent's prompt only after a key press, so the row under the terminal tells.
#[gpui_kit::test]
fn the_terminal_says_that_a_subagent_waits(cx: &mut TestAppContext) {
    let (window, _, _, _, pushed) = terminal_thread(cx);
    running(cx, "> ");
    let by = |mut kind: ItemKind, subagent: bool| {
        if let ItemKind::Approval { by_subagent, .. } | ItemKind::Question { by_subagent, .. } =
            &mut kind
        {
            *by_subagent = subagent;
        }
        kind
    };
    // The thread's own prompt is in the terminal already.
    let [approval, question] = asked(None);
    ask(cx, window, &pushed, by(approval.clone(), false));
    assert!(!shown(cx, window, "cli-notice"));

    ask(cx, window, &pushed, by(approval, true));
    assert!(says(
        cx,
        window,
        "A subagent is waiting for approval. Press a key in the terminal to see it, or answer in \
         Conversation."
    ));
    assert!(!shown(cx, window, "resume-cli"));
    ask(cx, window, &pushed, by(question, true));
    assert!(says(cx, window, "A subagent is waiting for an answer."));

    // After the key press it is in the terminal, and only there.
    let [shown_there, _] = asked(Some("Open its terminal to answer."));
    ask(cx, window, &pushed, by(shown_there, true));
    assert!(!shown(cx, window, "cli-notice"));
}

#[gpui_kit::test]
fn codex_offers_a_terminal_where_its_cli_can_attach(cx: &mut TestAppContext) {
    let (window, _, commands, _, pushed) = draft(cx, Some(&["claudeAgent", "codex"]));
    pick_model(cx, window, "Gpt");
    // The server found that this instance's app-server fell back to the old transport.
    let mut fell_back = local(Some(&["claudeAgent", "codex"]));
    fell_back.terminal_threads.as_mut().unwrap().except = vec!["codex".into()];
    push(cx, &pushed, Update::EnvironmentUpserted(fell_back));
    assert!(!shown(cx, window, "draft-surface"));

    push(
        cx,
        &pushed,
        Update::EnvironmentUpserted(local(Some(&["claudeAgent", "codex"]))),
    );
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        click_label(window, "Terminal", cx);
    });
    click(cx, window, "send");
    let launched = commands.borrow().last().cloned();
    let Some(Command::LaunchThread { surface, model, .. }) = launched else {
        panic!("{launched:?}");
    };
    assert_eq!(surface, Surface::Terminal);
    assert_eq!(model.instance_id.as_str(), "codex");
}

#[gpui_kit::test]
fn a_codex_terminal_thread_names_codex(cx: &mut TestAppContext) {
    let (window, ..) =
        terminal_thread_of(cx, kiln_app::model::ProviderKind::Codex, "gpt-5.5-codex");
    server(cx, RemoteEvent::Missing);
    assert!(says(cx, window, "Codex is not running."));
    running(cx, "> ");
    click(cx, window, "agent-terminal");
    step_in(cx, window, &|window, cx| window.input("hi", cx));
    cx.run_until_parked();
    assert_eq!(typed(), "hi");
    exited(cx, 0);
    assert!(says(cx, window, "Codex has exited."));
}
