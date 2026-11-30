//! GPUI interaction tests: real views in a headless window, driven through
//! gpui-kit's test support (hit-tested clicks, keystrokes, text input).

use std::cell::RefCell;
use std::rc::Rc;

use chrono::Utc;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{
    AppContext as _, Bounds, Entity, Point, TestAppContext, WindowBounds, WindowHandle,
    WindowOptions, base::Root, px, size,
};
use t3_app::backend::Backend;
use t3_app::demo::demo_snapshot;
use t3_app::model::{Command, ThreadId, Update};
use t3_app::ui::Workspace;

/// Hands out the demo snapshot and records every command and selection.
#[derive(Default)]
struct RecordingBackend {
    commands: Rc<RefCell<Vec<Command>>>,
    selections: Rc<RefCell<Vec<Option<ThreadId>>>>,
    /// Kept so tests can push updates after the snapshot.
    updates: Rc<RefCell<Option<async_channel::Sender<Update>>>>,
}

impl Backend for RecordingBackend {
    fn subscribe(&self) -> async_channel::Receiver<Update> {
        let (tx, rx) = async_channel::unbounded();
        tx.try_send(Update::Snapshot(demo_snapshot(Utc::now())))
            .unwrap();
        *self.updates.borrow_mut() = Some(tx);
        rx
    }

    fn select_thread(&self, thread: Option<ThreadId>) {
        self.selections.borrow_mut().push(thread);
    }

    fn execute(&self, command: Command) {
        self.commands.borrow_mut().push(command);
    }
}

type Selections = Rc<RefCell<Vec<Option<ThreadId>>>>;
type Pushed = Rc<RefCell<Option<async_channel::Sender<Update>>>>;

fn open(
    cx: &mut TestAppContext,
) -> (
    WindowHandle<Root>,
    Entity<Workspace>,
    Rc<RefCell<Vec<Command>>>,
) {
    let (window, workspace, commands, _, _) = open_with_hooks(cx);
    (window, workspace, commands)
}

type Hooked = (
    WindowHandle<Root>,
    Entity<Workspace>,
    Rc<RefCell<Vec<Command>>>,
    Selections,
    Pushed,
);

fn open_with_hooks(cx: &mut TestAppContext) -> Hooked {
    cx.update(t3_app::init);
    let backend = RecordingBackend::default();
    let commands = backend.commands.clone();
    let selections = backend.selections.clone();
    let pushed = backend.updates.clone();
    let backend: Rc<dyn Backend> = Rc::new(backend);
    let (window, workspace) = cx.update(|cx| {
        let (window, workspace) = gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(1200.), px(800.)),
                })),
                ..Default::default()
            },
            cx,
            |window, cx| cx.new(|cx| Workspace::new(backend, window, cx)),
        )
        .unwrap();
        (window.downcast::<Root>().unwrap(), workspace)
    });
    (window, workspace, commands, selections, pushed)
}

#[gpui_kit::test]
fn clicking_a_thread_selects_it(cx: &mut TestAppContext) {
    let (window, workspace, _) = open(cx);
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        // The first thread is selected on load.
        assert_eq!(
            workspace.read(cx).state().selected(),
            Some(&ThreadId::new("t-sidebar"))
        );
        window.click("thread-t-relay", cx);
        assert_eq!(
            workspace.read(cx).state().selected(),
            Some(&ThreadId::new("t-relay"))
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn typing_and_enter_in_the_composer_sends(cx: &mut TestAppContext) {
    let (window, workspace, commands) = open(cx);
    // Input events reach subscribers when an update's effects flush, so each
    // step is its own window update.
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    step(cx, &|window, cx| {
        window.render_frame(cx);
        window.click("thread-t-relay", cx);
        workspace
            .read(cx)
            .composer_focus_handle(cx)
            .focus(window, cx);
        window.input("hello", cx);
    });
    // Shift+Enter is a newline, not a send.
    step(cx, &|window, cx| window.press("shift-enter", cx));
    assert!(commands.borrow().is_empty(), "{:?}", commands.borrow());
    step(cx, &|window, cx| window.input("world", cx));
    step(cx, &|window, cx| window.press("enter", cx));

    let sent = commands.borrow().clone();
    assert_eq!(sent.len(), 1, "{sent:?}");
    let Command::SendMessage {
        thread_id, text, ..
    } = &sent[0]
    else {
        panic!("expected SendMessage, got {sent:?}");
    };
    assert_eq!(thread_id, &ThreadId::new("t-relay"));
    assert_eq!(text, "hello\nworld");
    cx.update(|cx| {
        assert_eq!(workspace.read(cx).state().draft(), "");
        assert!(workspace.read(cx).composer_value(cx).is_empty());
    });
}

#[gpui_kit::test]
fn the_backend_is_told_which_thread_is_selected(cx: &mut TestAppContext) {
    let (window, _workspace, _, selections, _) = open_with_hooks(cx);
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("thread-t-relay", cx);
    })
    .unwrap();
    // The first thread is selected on load, then the clicked one replaces it; each change is
    // reported exactly once so the backend can drop the old subscription.
    assert_eq!(
        selections.borrow().clone(),
        vec![
            Some(ThreadId::new("t-sidebar")),
            Some(ThreadId::new("t-relay"))
        ]
    );
}

#[gpui_kit::test]
fn the_add_environment_dialog_sends_a_command_and_closes_on_success(cx: &mut TestAppContext) {
    let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    step(cx, &|window, cx| {
        window.render_frame(cx);
        window.click("add-environment-button", cx);
        window.render_frame(cx);
        window.input("192.168.1.5:3773", cx);
    });
    step(cx, &|window, cx| window.press("enter", cx));
    assert_eq!(
        commands.borrow().clone(),
        vec![Command::AddEnvironment {
            target: "192.168.1.5:3773".into(),
            code: None
        }]
    );

    // A failure keeps the dialog open; success closes it.
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::AddEnvironmentFinished {
        error: Some("could not reach the server".into()),
    })
    .unwrap();
    cx.run_until_parked();
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("add-environment").is_some(),
            "dialog stays open"
        );
    });
    tx.try_send(Update::AddEnvironmentFinished { error: None })
        .unwrap();
    cx.run_until_parked();
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("add-environment").is_none(),
            "dialog closed"
        );
    });
    let _ = workspace;
}

/// Real PTY output arrives from another thread: poll the executor until `done` or give up.
fn wait_until(cx: &mut TestAppContext, mut done: impl FnMut(&mut TestAppContext) -> bool) -> bool {
    for _ in 0..200 {
        cx.run_until_parked();
        if done(cx) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    false
}

fn screen(cx: &mut TestAppContext, workspace: &Entity<Workspace>) -> String {
    cx.update(|cx| {
        let pane = workspace.read(cx).active_terminal();
        pane.map(|p| p.update(cx, |p, _| p.screen_text()))
            .unwrap_or_default()
    })
}

#[gpui_kit::test]
fn the_terminal_drawer_toggles_runs_a_shell_and_takes_typed_input(cx: &mut TestAppContext) {
    // The PTY reader is a real thread.
    cx.executor().allow_parking();
    let (window, workspace, _) = open(cx);
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    step(cx, &|window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |ws, _| {
            ws.set_terminal_command("sh", vec!["-c".into(), "echo ready; exec cat".into()]);
        });
        assert!(!workspace.read(cx).terminal_open());
        window.press("secondary-j", cx);
        assert!(workspace.read(cx).terminal_open());
        assert_eq!(workspace.read(cx).terminal_count(), 1);
        window.render_frame(cx);
    });
    assert!(
        wait_until(cx, |cx| screen(cx, &workspace).contains("ready")),
        "shell output reaches the grid: {:?}",
        screen(cx, &workspace)
    );

    // Typed text goes to the shell (the pty echoes it back).
    step(cx, &|window, cx| window.input("abc", cx));
    assert!(
        wait_until(cx, |cx| screen(cx, &workspace).contains("abc")),
        "{:?}",
        screen(cx, &workspace)
    );

    // Toggling again hides the drawer but keeps the terminal alive.
    step(cx, &|window, cx| window.press("secondary-j", cx));
    assert!(!workspace.read_with(cx, |ws, _| ws.terminal_open()));
    assert_eq!(workspace.read_with(cx, |ws, _| ws.terminal_count()), 1);
    step(cx, &|window, cx| window.press("secondary-j", cx));
    assert!(workspace.read_with(cx, |ws, _| ws.terminal_open()));
    assert_eq!(workspace.read_with(cx, |ws, _| ws.terminal_count()), 1);
    assert!(screen(cx, &workspace).contains("abc"));
}

#[gpui_kit::test]
fn a_shell_that_exits_cleanly_closes_its_tab_and_the_drawer(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, workspace, _) = open(cx);
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |ws, _| {
            ws.set_terminal_command("sh", vec!["-c".into(), "exit 0".into()]);
        });
        window.press("secondary-j", cx);
    })
    .unwrap();
    assert!(wait_until(cx, |cx| {
        workspace.read_with(cx, |ws, _| ws.terminal_count() == 0)
    }));
    assert!(!workspace.read_with(cx, |ws, _| ws.terminal_open()));
}

#[gpui_kit::test]
fn the_composer_shows_the_servers_model_options_and_toggling_one_changes_the_selection(
    cx: &mut TestAppContext,
) {
    let (window, workspace, _) = open(cx);
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        // t-sidebar runs claude-opus-5-5, which the demo server says has effort + fast mode.
        assert!(window.try_find("option-effort").is_some());
        assert!(window.try_find("option-fastMode").is_some());
        window.click("option-fastMode", cx);
        let model = workspace.read(cx).state().composer_model().unwrap();
        assert_eq!(
            model.options,
            vec![(
                "fastMode".to_owned(),
                t3_app::model::OptionValue::Flag(true)
            )]
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn answering_a_question_card_sends_the_answers_and_removes_the_card(cx: &mut TestAppContext) {
    let (window, _workspace, commands) = open(cx);
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("thread-t-flaky", cx);
        window.render_frame(cx);
        assert!(window.try_find("question-card").is_some());
        window.click("q-strategy-opt-1", cx);
        window.render_frame(cx);
        window.click("q-extras-opt-0", cx);
        window.click("q-extras-opt-1", cx);
        window.render_frame(cx);
        window.click("question-submit", cx);
        window.render_frame(cx);
        assert!(window.try_find("question-card").is_none(), "answered");
    })
    .unwrap();
    let sent = commands.borrow().clone();
    assert_eq!(sent.len(), 1, "{sent:?}");
    let Command::RespondToQuestion {
        thread_id, answers, ..
    } = &sent[0]
    else {
        panic!("{sent:?}")
    };
    assert_eq!(thread_id, &ThreadId::new("t-flaky"));
    use t3_app::model::question::Answer;
    assert_eq!(
        answers,
        &vec![
            ("strategy".to_owned(), Answer::Single("atomic".into())),
            (
                "extras".to_owned(),
                Answer::Multi(vec!["Regression test".into(), "Changelog entry".into()])
            ),
        ]
    );
}

#[gpui_kit::test]
fn the_diff_panel_requests_the_diff_renders_it_and_collapses_files(cx: &mut TestAppContext) {
    use t3_app::model::diff::{DiffRequest, DiffScope, DiffState};
    let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("diff-panel").is_none());
        window.press("secondary-d", cx);
        assert!(workspace.read(cx).diff_open());
    })
    .unwrap();
    assert_eq!(
        commands.borrow().clone(),
        vec![Command::LoadDiff {
            thread_id: ThreadId::new("t-sidebar"),
            scope: DiffScope::FullThread,
            request: DiffRequest::Full { to: 0 },
        }]
    );

    // The server answers: the panel shows the files; the turn count lets a turn be picked.
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::DiffLoaded {
        thread_id: ThreadId::new("t-sidebar"),
        scope: DiffScope::FullThread,
        result: Ok(t3_app::demo::DEMO_DIFF.to_owned()),
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("diff-panel").is_some());
        let diffs = workspace.read(cx).state().diffs();
        let Some(DiffState::Loaded(parsed)) = diffs.state(&ThreadId::new("t-sidebar")) else {
            panic!("expected a loaded diff");
        };
        assert_eq!(parsed.files.len(), 3);
        // Collapse everything from the header button.
        window.click("diff-collapse-all", cx);
        let diffs = workspace.read(cx).state().diffs();
        assert!(diffs.is_collapsed(
            &ThreadId::new("t-sidebar"),
            "crates/t3-app/src/ui/sidebar.rs"
        ));
        window.render_frame(cx);
        // Closing hides the panel.
        window.click("diff-close", cx);
        window.render_frame(cx);
        assert!(window.try_find("diff-panel").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_diff_failure_is_shown_and_retry_asks_again(cx: &mut TestAppContext) {
    use t3_app::model::diff::DiffScope;
    let (window, _workspace, commands, _, pushed) = open_with_hooks(cx);
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press("secondary-d", cx);
    })
    .unwrap();
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::DiffLoaded {
        thread_id: ThreadId::new("t-sidebar"),
        scope: DiffScope::FullThread,
        result: Err("This server doesn't support diffs yet.".into()),
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("diff-retry", cx);
    })
    .unwrap();
    let loads = commands
        .borrow()
        .iter()
        .filter(|c| matches!(c, Command::LoadDiff { .. }))
        .count();
    assert_eq!(loads, 2);
}

#[gpui_kit::test]
fn the_command_palette_opens_filters_and_runs_a_command(cx: &mut TestAppContext) {
    let (window, workspace, _) = open(cx);
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert!(!workspace.read(cx).palette_open());
        window.press("secondary-k", cx);
        window.render_frame(cx);
        assert!(workspace.read(cx).palette_open());
        assert!(window.try_find("command-palette").is_some());
        // Unfiltered: every action and every thread.
        let all = workspace.read(cx).palette_titles(cx);
        assert!(all.contains(&"New thread".to_owned()));
        assert!(all.contains(&"Port the sidebar to GPUI".to_owned()));
        window.input("tgl dif", cx);
    });
    step(cx, &|window, cx| {
        window.render_frame(cx);
        let titles = workspace.read(cx).palette_titles(cx);
        assert_eq!(titles[0], "Toggle diff panel", "{titles:?}");
        assert!(
            !titles.contains(&"New thread".to_owned()),
            "filtered: {titles:?}"
        );
    });
    // Enter runs the top hit and closes the palette.
    step(cx, &|window, cx| window.press("enter", cx));
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert!(!workspace.read(cx).palette_open());
        assert!(workspace.read(cx).diff_open());
    });
}

#[gpui_kit::test]
fn the_palette_selects_threads_with_the_arrow_keys_and_escape_closes_it(cx: &mut TestAppContext) {
    let (window, workspace, _) = open(cx);
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    step(cx, &|window, cx| {
        window.render_frame(cx);
        window.press("secondary-k", cx);
        window.render_frame(cx);
        window.input("relay", cx);
    });
    step(cx, &|window, cx| {
        window.render_frame(cx);
        let titles = workspace.read(cx).palette_titles(cx);
        assert_eq!(titles[0], "Explain the relay pairing flow");
        window.press("down", cx);
        window.press("up", cx);
        window.press("enter", cx);
    });
    cx.update(|cx| {
        assert_eq!(
            workspace.read(cx).state().selected(),
            Some(&ThreadId::new("t-relay"))
        );
    });
    // Escape closes it without running anything.
    step(cx, &|window, cx| {
        window.press("secondary-k", cx);
        window.render_frame(cx);
        assert!(workspace.read(cx).palette_open());
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(!workspace.read(cx).palette_open());
    });
}

#[gpui_kit::test]
fn the_palette_archives_the_selected_thread(cx: &mut TestAppContext) {
    let (window, workspace, commands) = open(cx);
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    step(cx, &|window, cx| {
        window.render_frame(cx);
        window.press("secondary-k", cx);
        window.render_frame(cx);
        window.input("archive thread:", cx);
    });
    step(cx, &|window, cx| {
        window.render_frame(cx);
        window.press("enter", cx);
    });
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert!(!workspace.read(cx).palette_open());
    });
    assert_eq!(
        commands.borrow().clone(),
        vec![Command::ArchiveThread {
            thread_id: ThreadId::new("t-sidebar")
        }]
    );
}

#[gpui_kit::test]
fn settings_change_the_theme_the_default_model_and_manage_environments(cx: &mut TestAppContext) {
    use t3_app::model::{EnvironmentId, Preferences, ThemePreference};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ui-preferences.json");
    let (window, workspace, commands) = open(cx);
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |ws, cx| {
            ws.set_preferences_file(path.clone(), window, cx)
        });
        window.click("open-settings", cx);
        window.render_frame(cx);
        assert!(workspace.read(cx).settings_open());
        assert!(window.try_find("settings").is_some());

        // Theme: persisted and applied.
        window.click("theme-dark", cx);
        window.render_frame(cx);
        assert_eq!(t3_app::theme::preference(cx), ThemePreference::Dark);
        assert_eq!(
            gpui_kit::component::Theme::global(cx).mode,
            gpui_kit::component::ThemeMode::Dark
        );

        // Remote environments get rename / reconnect / remove; the local one doesn't.
        assert!(window.try_find("reconnect-env-devbox").is_some());
        assert!(window.try_find("reconnect-env-local").is_none());
        window.click("reconnect-env-devbox", cx);
        window.click("remove-env-devbox", cx);
    })
    .unwrap();
    assert_eq!(
        commands.borrow().clone(),
        vec![
            // Opening Settings reads the links again.
            Command::RefreshLinks,
            Command::ReconnectEnvironment {
                environment_id: EnvironmentId::new("env-devbox")
            },
            Command::RemoveEnvironment {
                environment_id: EnvironmentId::new("env-devbox")
            },
        ]
    );
    assert_eq!(Preferences::load(&path).theme, ThemePreference::Dark);
}

#[gpui_kit::test]
fn settings_list_the_linked_environments_and_unlink_one(cx: &mut TestAppContext) {
    use t3_app::model::{LinkAccess, LinkStatus, LinkedEnvironment};
    let link = |id: &str, label: &str, status| LinkedEnvironment {
        environment_id: id.to_owned(),
        label: label.to_owned(),
        urls: vec![format!("http://{id}:3774")],
        access: LinkAccess::Auto,
        status,
        expires_at: None,
        last_error: None,
    };
    let (window, _workspace, commands, _, pushed) = open_with_hooks(cx);
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    step(cx, &|window, cx| {
        window.render_frame(cx);
        window.click("open-settings", cx);
        window.render_frame(cx);
        assert!(window.try_find("settings-linked-environments").is_some());
        assert!(window.try_find("settings-link-env-b").is_none(), "none yet");
    });

    // What the server reports is listed; an unreachable one still is.
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::LinksLoaded(vec![
        link("env-b", "Yoga", LinkStatus::Reachable),
        link("env-c", "Box", LinkStatus::Unreachable),
    ]))
    .unwrap();
    cx.run_until_parked();
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("settings-link-env-b").is_some());
        assert!(window.try_find("settings-link-env-c").is_some());
        window.click("unlink-env-b", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("settings-link-env-b").is_none(),
            "gone at once"
        );
        assert!(window.try_find("settings-link-env-c").is_some());
    });
    assert_eq!(
        commands.borrow().clone(),
        vec![
            Command::RefreshLinks,
            Command::UnlinkEnvironment {
                linked_environment_id: "env-b".into()
            },
        ]
    );
}

#[gpui_kit::test]
fn the_last_model_pick_is_remembered_per_project_in_the_preferences_file(cx: &mut TestAppContext) {
    use t3_app::model::{OptionValue, Preferences};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ui-preferences.json");
    let (window, workspace, _) = open(cx);
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |ws, cx| {
            ws.set_preferences_file(path.clone(), window, cx)
        });
        // An option pick counts as the project's last choice.
        window.click("option-fastMode", cx);
    })
    .unwrap();
    let prefs = Preferences::load(&path);
    let last = &prefs.last_models["p-t3r"];
    assert_eq!(last.model, "claude-opus-5-5");
    assert_eq!(
        last.options,
        vec![("fastMode".to_owned(), OptionValue::Flag(true))]
    );
}
