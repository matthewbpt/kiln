//! GPUI interaction tests: real views in a headless window, driven through
//! gpui-kit's test support (hit-tested clicks, keystrokes, text input).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use chrono::Utc;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{
    AppContext as _, Bounds, Entity, Point, TestAppContext, WindowBounds, WindowHandle,
    WindowOptions, base::Root, px, size,
};
use kiln_app::backend::{Backend, TerminalRequest};
use kiln_app::demo::demo_snapshot;
use kiln_app::model::{Command, LimitRecoverySetting, LimitRecoverySettings, ThreadId, Update};
use kiln_app::terminal::remote::{RemoteCommand, RemoteEvent, RemoteLink};
use kiln_app::ui::Workspace;

#[path = "ui/pull_request_panel.rs"]
mod pull_request_panel;
#[path = "ui/quit.rs"]
mod quit;
#[path = "ui/scheduled_tasks.rs"]
mod scheduled_tasks;
#[path = "ui/server.rs"]
mod server;
#[path = "ui/terminal_threads.rs"]
mod terminal_threads;

/// Hands out the demo snapshot and records every command and selection.
#[derive(Default)]
struct RecordingBackend {
    commands: Rc<RefCell<Vec<Command>>>,
    selections: Rc<RefCell<Vec<Option<ThreadId>>>>,
    /// Kept so tests can push updates after the snapshot.
    updates: Rc<RefCell<Option<async_channel::Sender<Update>>>>,
}

thread_local! {
    static WATCHED: RefCell<Vec<Vec<ThreadId>>> = const { RefCell::new(Vec::new()) };
    /// The `thread.visit`s a test's backend was asked for. They are bookkeeping that every
    /// click on a thread causes, so they stay out of the command list tests compare.
    static VISITS: RefCell<Vec<Command>> = const { RefCell::new(Vec::new()) };
    /// The git status reads: every thread that is opened or finishes an action causes one.
    static GIT_READS: RefCell<Vec<Command>> = const { RefCell::new(Vec::new()) };
    /// The linked-issue reads the demo's threads cause when they load.
    static ISSUE_READS: RefCell<Vec<Command>> = const { RefCell::new(Vec::new()) };
    /// The message searches the palette asks for as the user types.
    static SEARCHES: RefCell<Vec<Command>> = const { RefCell::new(Vec::new()) };
    /// The server-side terminals attached to: the server's end of each.
    static TERMINALS: RefCell<Vec<AttachedTerminal>> = const { RefCell::new(Vec::new()) };
}

struct AttachedTerminal {
    request: TerminalRequest,
    events: async_channel::Sender<RemoteEvent>,
    commands: async_channel::Receiver<RemoteCommand>,
}

impl Backend for RecordingBackend {
    fn telegram_session(
        &self,
        _: &kiln_app::model::EnvironmentId,
    ) -> Option<kiln_client::session::RpcSession> {
        None
    }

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

    fn watch_requests(&self, threads: Vec<ThreadId>) {
        WATCHED.with(|w| w.borrow_mut().push(threads));
    }

    fn open_terminal(&self, request: TerminalRequest) -> Option<RemoteLink> {
        let (event_tx, events) = async_channel::unbounded();
        let (commands, command_rx) = async_channel::unbounded();
        TERMINALS.with(|t| {
            t.borrow_mut().push(AttachedTerminal {
                request,
                events: event_tx,
                commands: command_rx,
            })
        });
        Some(RemoteLink { events, commands })
    }

    fn execute(&self, command: Command) {
        if matches!(command, Command::VisitThread { .. }) {
            VISITS.with(|v| v.borrow_mut().push(command));
        } else if matches!(command, Command::LoadGitStatus { .. }) {
            GIT_READS.with(|v| v.borrow_mut().push(command));
        } else if matches!(command, Command::LoadIssue { .. }) {
            ISSUE_READS.with(|v| v.borrow_mut().push(command));
        } else if matches!(command, Command::SearchThreads { .. }) {
            SEARCHES.with(|v| v.borrow_mut().push(command));
        } else {
            self.commands.borrow_mut().push(command);
        }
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
    open_sized(cx, size(px(1200.), px(800.)))
}

/// A window of `window_size`: tall ones show a whole scrolling card without scrolling it.
fn open_sized(cx: &mut TestAppContext, window_size: gpui_kit::Size<gpui_kit::Pixels>) -> Hooked {
    cx.update(kiln_app::init);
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
                    size: window_size,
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
fn contextual_find_searches_the_thread_from_the_composer(cx: &mut TestAppContext) {
    let (window, workspace, commands) = open(cx);
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click("thread-t-sidebar", cx);
        workspace
            .read(cx)
            .composer_focus_handle(cx)
            .focus(window, cx);
        window.render_frame(cx);
        window.press("secondary-f", cx);
        window.render_frame(cx);
        assert!(window.try_find("thread-find").is_some());
        window.input("view-model", cx);
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(
            gpui_kit::base::test_support::texts(window)
                .iter()
                .any(|entry| entry.text() == "1 / 2")
        );
        window.press("enter", cx);
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(
            gpui_kit::base::test_support::texts(window)
                .iter()
                .any(|entry| entry.text() == "2 / 2")
        );
        window.press("escape", cx);
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("thread-find").is_none());
    });
    assert!(commands.borrow().is_empty());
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

    // Toggling again hides the drawer but keeps the terminal alive. The terminal has focus, and
    // on Linux a plain ctrl-<letter> belongs to the shell there (ctrl-j is a line feed), so the
    // toggle is ctrl-shift-j (see `keymap.rs`); ⌘J needs no such detour on macOS.
    let toggle_in_terminal = if cfg!(target_os = "macos") {
        "cmd-j"
    } else {
        "ctrl-shift-j"
    };
    step(cx, &|window, cx| window.press(toggle_in_terminal, cx));
    assert!(!workspace.read_with(cx, |ws, _| ws.terminal_open()));
    assert_eq!(workspace.read_with(cx, |ws, _| ws.terminal_count()), 1);
    step(cx, &|window, cx| window.press("secondary-j", cx));
    assert!(workspace.read_with(cx, |ws, _| ws.terminal_open()));
    assert_eq!(workspace.read_with(cx, |ws, _| ws.terminal_count()), 1);
    assert!(screen(cx, &workspace).contains("abc"));
}

/// Tab is a shell key (completion), not window focus navigation: with the terminal focused it
/// reaches the PTY as `\t` (⇧Tab as `ESC [ Z`) and focus stays in the terminal. The same goes for
/// the other keys an app-level binding could swallow (Escape, ctrl/alt chords).
#[gpui_kit::test]
fn tab_and_shift_tab_reach_the_shell_and_keep_focus_in_the_terminal(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, workspace, _) = open(cx);
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    // A raw tty; the shell prints the hex of every byte it receives, one `got:` line per byte.
    step(cx, &|window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |ws, _| {
            ws.set_terminal_command(
                "sh",
                vec![
                    "-c".into(),
                    "stty raw -echo; echo ready; \
                     while true; do echo got:$(dd bs=1 count=1 2>/dev/null | od -An -tx1); done"
                        .into(),
                ],
            );
        });
        window.press("secondary-j", cx);
        window.render_frame(cx);
    });
    assert!(
        wait_until(cx, |cx| screen(cx, &workspace).contains("ready")),
        "{:?}",
        screen(cx, &workspace)
    );
    let focused = |cx: &mut TestAppContext| {
        cx.update_window(window.into(), |_, window, cx| {
            let pane = workspace.read(cx).active_terminal().unwrap();
            pane.read(cx).focus_handle().is_focused(window)
        })
        .unwrap()
    };
    step(cx, &|window, cx| {
        let pane = workspace.read(cx).active_terminal().unwrap();
        let handle = pane.read(cx).focus_handle().clone();
        handle.focus(window, cx);
        window.render_frame(cx);
    });
    assert!(focused(cx), "the terminal starts focused");

    let mut expected: Vec<&str> = Vec::new();
    for (key, bytes) in [
        ("tab", &["09"][..]),
        ("shift-tab", &["1b", "5b", "5a"]),
        ("ctrl-r", &["12"]),
        ("ctrl-l", &["0c"]),
        ("alt-b", &["1b", "62"]),
        ("escape", &["1b"]),
    ] {
        step(cx, &|window, cx| {
            window.press(key, cx);
            window.render_frame(cx);
        });
        expected.extend(bytes.iter().copied());
        let got = |cx: &mut TestAppContext| -> Vec<String> {
            screen(cx, &workspace)
                .lines()
                .filter_map(|l| l.split_once("got:").map(|(_, b)| b.trim().to_string()))
                .collect()
        };
        assert!(
            wait_until(cx, |cx| got(cx).len() >= expected.len()),
            "{key} should reach the shell as {bytes:?}: {:?}",
            screen(cx, &workspace)
        );
        assert_eq!(got(cx), expected, "{key} bytes");
        assert!(focused(cx), "{key} must leave focus in the terminal");
    }
}

/// On Linux the app's shortcut modifier is Ctrl, the shell's too. While the terminal has focus
/// every plain ctrl-<letter> the app binds must reach the PTY (ctrl-d is EOF, ctrl-w deletes a
/// word, …), and the app shortcuts stay reachable as ctrl-shift-<letter>. The Linux table is
/// bound on top of the host's here, so this runs on a Mac.
#[gpui_kit::test]
fn linux_terminal_gets_ctrl_chords_and_app_shortcuts_move_to_ctrl_shift(cx: &mut TestAppContext) {
    use kiln_app::ui::Platform;
    cx.executor().allow_parking();
    let (window, workspace, _) = open(cx);
    cx.update(|cx| kiln_app::ui::bind_keys_for(Platform::Linux, cx));
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    step(cx, &|window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |ws, _| {
            ws.set_terminal_command(
                "sh",
                vec![
                    "-c".into(),
                    "stty raw -echo; echo ready; \
                     while true; do echo got:$(dd bs=1 count=1 2>/dev/null | od -An -tx1); done"
                        .into(),
                ],
            );
        });
        window.press("secondary-j", cx);
        window.render_frame(cx);
    });
    assert!(
        wait_until(cx, |cx| screen(cx, &workspace).contains("ready")),
        "{:?}",
        screen(cx, &workspace)
    );
    let focus_terminal = |cx: &mut TestAppContext| {
        step(cx, &|window, cx| {
            let pane = workspace.read(cx).active_terminal().unwrap();
            let handle = pane.read(cx).focus_handle().clone();
            handle.focus(window, cx);
            window.render_frame(cx);
        });
    };
    focus_terminal(cx);
    let got = |cx: &mut TestAppContext| -> Vec<String> {
        screen(cx, &workspace)
            .lines()
            .filter_map(|l| l.split_once("got:").map(|(_, b)| b.trim().to_string()))
            .collect()
    };

    let mut expected: Vec<&str> = Vec::new();
    for (key, byte) in [
        ("ctrl-d", "04"),
        ("ctrl-w", "17"),
        ("ctrl-k", "0b"),
        ("ctrl-n", "0e"),
        ("ctrl-f", "06"),
        ("ctrl-j", "0a"),
        ("ctrl-q", "11"),
    ] {
        step(cx, &|window, cx| {
            window.press(key, cx);
            window.render_frame(cx);
        });
        expected.push(byte);
        assert!(
            wait_until(cx, |cx| got(cx).len() >= expected.len()),
            "{key} should reach the shell as {byte}: {:?}",
            screen(cx, &workspace)
        );
        assert_eq!(got(cx), expected, "{key} bytes");
        // …and the app did not act on it.
        assert!(workspace.read_with(cx, |ws, _| ws.terminal_open()), "{key}");
        assert!(!workspace.read_with(cx, |ws, _| ws.palette_open()), "{key}");
        assert!(
            !workspace.read_with(cx, |ws, _| ws.right_panel_open()),
            "{key}"
        );
    }

    // The app shortcuts, as ctrl-shift-<letter>, run the app action and send nothing to the shell.
    focus_terminal(cx);
    step(cx, &|window, cx| window.press("ctrl-shift-d", cx));
    assert!(workspace.read_with(cx, |ws, _| ws.right_panel_open()));
    step(cx, &|window, cx| window.press("ctrl-shift-d", cx));
    assert!(!workspace.read_with(cx, |ws, _| ws.right_panel_open()));
    focus_terminal(cx);
    step(cx, &|window, cx| window.press("ctrl-shift-k", cx));
    assert!(workspace.read_with(cx, |ws, _| ws.palette_open()));
    step(cx, &|window, cx| window.press("escape", cx));
    assert!(!workspace.read_with(cx, |ws, _| ws.palette_open()));
    focus_terminal(cx);
    // A marker byte: anything the shortcuts leaked to the PTY would show up before it.
    step(cx, &|window, cx| window.press("ctrl-r", cx));
    expected.push("12");
    assert!(
        wait_until(cx, |cx| got(cx).len() >= expected.len()),
        "{:?}",
        screen(cx, &workspace)
    );
    assert_eq!(got(cx), expected, "ctrl-shift chords send nothing");
    step(cx, &|window, cx| window.press("ctrl-shift-j", cx));
    assert!(!workspace.read_with(cx, |ws, _| ws.terminal_open()));
}

/// The end-to-end case behind the bug report: a real interactive bash completes a command on Tab.
#[gpui_kit::test]
fn tab_completes_a_command_in_a_real_shell(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt;
    cx.executor().allow_parking();
    let bin = tempfile::tempdir().unwrap();
    let tool = bin.path().join("kilnzzqx-complete-me");
    std::fs::write(&tool, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let (window, workspace, _) = open(cx);
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    step(cx, &|window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |ws, _| {
            ws.set_terminal_command(
                "env",
                vec![
                    format!("PATH={path}"),
                    "PS1=$ ".into(),
                    "bash".into(),
                    "--norc".into(),
                    "--noprofile".into(),
                    "-i".into(),
                ],
            );
        });
        window.press("secondary-j", cx);
        window.render_frame(cx);
    });
    assert!(
        wait_until(cx, |cx| screen(cx, &workspace).contains("$")),
        "the shell prompts: {:?}",
        screen(cx, &workspace)
    );
    step(cx, &|window, cx| {
        window.input("kilnzz", cx);
        window.press("tab", cx);
    });
    assert!(
        wait_until(cx, |cx| screen(cx, &workspace)
            .contains("kilnzzqx-complete-me")),
        "Tab completes the command name: {:?}",
        screen(cx, &workspace)
    );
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
fn the_model_picker_filters_favorites_and_selects(cx: &mut TestAppContext) {
    let (window, workspace, commands) = open(cx);
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("model-picker", cx);
        window.render_frame(cx);
        assert!(window.try_find("model-picker-content").is_some());
        assert!(window.try_find("picker-option-fastMode-1").is_some());
        window.input("sonnet", cx);
        window.render_frame(cx);
        assert!(window.try_find("picker-option-fastMode-1").is_none());
        assert!(window.try_find(("picker-model", 1usize)).is_none());
        window.click(("picker-favorite", 0usize), cx);
        assert!(commands.borrow().iter().any(|command| matches!(command,
            Command::UpdateModelFavorites { patch, .. } if patch == &serde_json::json!({
                "setModelFavorites": [{"provider": "claudeAgent", "model": "claude-sonnet-5-5", "favorite": true}]
            })
        )));
        window.click(("picker-model", 0usize), cx);
        assert_eq!(workspace.read(cx).state().composer_model().unwrap().model, "claude-sonnet-5-5");
        window.render_frame(cx);
        assert!(window.try_find("model-picker-content").is_none());

        window.click("model-picker", cx);
        window.render_frame(cx);
        window.press("secondary-1", cx);
        assert_eq!(
            workspace.read(cx).state().composer_model().unwrap().model,
            "claude-opus-5-5"
        );
    }).unwrap();
}

#[gpui_kit::test]
fn the_model_picker_displays_filled_stars_and_distinguishes_provider_instances(
    cx: &mut TestAppContext,
) {
    use gpui_kit::base::test_support::texts;
    use kiln_app::model::{Catalog, EnvironmentId, model_picker::Preferences};
    use serde_json::json;

    let (window, _, _, _, pushed) = open_with_hooks(cx);
    let mut catalog = Catalog::from_wire(&[
        json!({
            "instanceId": "claudeAgent", "driver": "claudeAgent", "displayName": "Claude",
            "models": [{"slug": "claude-opus-5-5", "name": "Opus 5.5"}]
        }),
        json!({
            "instanceId": "claudeWork", "driver": "claudeAgent", "displayName": "Claude Work",
            "accentColor": "#4c8fee",
            "models": [
                {"slug": "claude-opus-5-5", "name": "Opus 5.5"},
                {"slug": "opus-mini", "name": "Opus Mini"}
            ]
        }),
    ]);
    catalog.preferences = Preferences::from_settings(&json!({
        "favorites": [
            {"provider": "claudeAgent", "model": "claude-opus-5-5"},
            {"provider": "claudeWork", "model": "claude-opus-5-5"}
        ]
    }));
    pushed
        .borrow()
        .as_ref()
        .unwrap()
        .try_send(Update::ProvidersUpdated {
            environment_id: EnvironmentId::new("env-local"),
            catalog,
        })
        .unwrap();
    cx.run_until_parked();

    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("model-picker", cx);
        window.render_frame(cx);
        let row_has_text = |window: &gpui_kit::Window, index, label| {
            texts(window).iter().any(|entry| {
                entry.visible()
                    && entry.path().contains(&("picker-model", index).into())
                    && entry.text() == label
            })
        };
        assert!(row_has_text(window, 0usize, "Claude"));
        assert!(row_has_text(window, 1usize, "Claude Work"));
        for index in 0..2usize {
            assert!(
                window
                    .try_find(("icons/star-filled.svg", index))
                    .unwrap()
                    .visible()
            );
        }
        let sidebar_text = texts(window);
        for (index, initials) in [(1usize, "CL"), (2usize, "CW")] {
            assert!(sidebar_text.iter().any(|entry| {
                entry.visible()
                    && entry.path().contains(&("model-provider", index).into())
                    && entry.text() == initials
            }));
        }

        window.input("opus", cx);
        window.render_frame(cx);
        assert!(row_has_text(window, 0usize, "Claude"));
        assert!(row_has_text(window, 1usize, "Claude Work"));
        let outline = ("icons/star.svg", 2usize);
        assert!(!window.try_find(outline).unwrap().visible());
        window.hover(("picker-favorite", 2usize), cx);
        assert!(window.try_find(outline).unwrap().visible());

        window.press("escape", cx);
        window.render_frame(cx);
        window.click("model-picker", cx);
        window.render_frame(cx);
        window.click(("model-provider", 2usize), cx);
        window.render_frame(cx);
        assert!(texts(window).iter().any(|entry| {
            entry.visible()
                && entry.path().contains(&"model-provider-heading".into())
                && entry.text() == "Claude Work"
        }));
        assert!(!row_has_text(window, 0usize, "Claude Work"));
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
    use kiln_app::model::question::Answer;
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
    use kiln_app::model::diff::{DiffRequest, DiffScope, DiffState};
    let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("right-panel").is_none());
        window.press("secondary-d", cx);
        assert!(workspace.read(cx).right_panel_open());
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
        result: Ok(kiln_app::demo::DEMO_DIFF.to_owned()),
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("right-panel").is_some());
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
            "crates/kiln-app/src/ui/sidebar.rs"
        ));
        window.render_frame(cx);
        // Closing hides the panel.
        window.click("right-panel-close", cx);
        window.render_frame(cx);
        assert!(window.try_find("right-panel").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_diff_failure_is_shown_and_retry_asks_again(cx: &mut TestAppContext) {
    use kiln_app::model::diff::DiffScope;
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
        assert!(workspace.read(cx).right_panel_open());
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
fn the_palette_lists_messages_that_match_and_opens_the_thread_on_one(cx: &mut TestAppContext) {
    use kiln_app::model::search::SearchHit;
    let (window, workspace, _commands, _, pushed) = open_with_hooks(cx);
    SEARCHES.with(|s| s.borrow_mut().clear());
    VISITS.with(|v| v.borrow_mut().clear());
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press("secondary-k", cx);
        window.render_frame(cx);
        window.input("pairing zebra", cx);
    })
    .unwrap();
    // Typing asked every connected environment.
    let asked = SEARCHES.with(|s| s.borrow().clone());
    let Some(Command::SearchThreads {
        query,
        environment_ids,
    }) = asked.last()
    else {
        panic!("expected a search, got {asked:?}");
    };
    assert_eq!(query, "pairing zebra");
    let environment = environment_ids[0].clone();
    // One environment answers; the thread's title does not match, its message does.
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::ThreadsSearched {
        query: query.clone(),
        environment_id: environment.clone(),
        result: Ok(vec![SearchHit {
            environment_id: environment,
            thread_id: ThreadId::new("t-relay"),
            message_id: Some("m-zebra".into()),
            from_user: true,
            snippet: "the pairing zebra is back".into(),
            created_at: Some("2026-12-01T10:00:00.000Z".into()),
            quality: Some(1.25),
            hits: Some(1),
        }]),
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        let titles = workspace.read(cx).palette_titles(cx);
        assert_eq!(titles, vec!["Explain the relay pairing flow"]);
        window.press("enter", cx);
    })
    .unwrap();
    cx.update(|cx| {
        let state = workspace.read(cx).state();
        assert_eq!(state.selected(), Some(&ThreadId::new("t-relay")));
        let target = state.find_target().expect("the message is targeted");
        assert_eq!(target.message_id.as_deref(), Some("m-zebra"));
        assert_eq!(target.query, "pairing zebra");
    });
}

#[gpui_kit::test]
fn a_snapshot_without_the_open_thread_shows_the_next_threads_own_draft(cx: &mut TestAppContext) {
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        workspace
            .read(cx)
            .composer_focus_handle(cx)
            .focus(window, cx);
        window.input("for the old thread", cx);
    })
    .unwrap();
    cx.update_window(window.into(), |_, _, cx| {
        assert_eq!(workspace.read(cx).composer_value(cx), "for the old thread");
    })
    .unwrap();
    let mut snapshot = demo_snapshot(Utc::now());
    snapshot.threads.retain(|t| t.id.as_str() != "t-sidebar");
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::Snapshot(snapshot)).unwrap();
    cx.run_until_parked();
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        let workspace = workspace.read(cx);
        assert_ne!(
            workspace.state().selected(),
            Some(&ThreadId::new("t-sidebar"))
        );
        assert_eq!(workspace.composer_value(cx), "");
    })
    .unwrap();
}

#[gpui_kit::test]
fn next_and_previous_thread_report_visits_and_point_the_backend_at_each_thread(
    cx: &mut TestAppContext,
) {
    let (window, workspace, _, selections, _) = open_with_hooks(cx);
    let first = ThreadId::new("t-sidebar");
    for (shortcut, returning) in [("secondary-alt-down", false), ("secondary-alt-up", true)] {
        VISITS.with(|v| v.borrow_mut().clear());
        selections.borrow_mut().clear();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press(shortcut, cx);
        })
        .unwrap();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            let selected = workspace.read(cx).state().selected().cloned().unwrap();
            assert_eq!(selected == first, returning, "{shortcut}");
            assert_eq!(selections.borrow().last(), Some(&Some(selected.clone())));
            VISITS.with(|v| {
                assert!(matches!(v.borrow().as_slice(),
                    [Command::VisitThread { thread_id, opened: true, .. }] if *thread_id == selected
                ), "{shortcut}");
            });
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn the_palette_asks_before_archiving_when_the_setting_is_on(cx: &mut TestAppContext) {
    let (window, workspace, commands) = open(cx);
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    step(cx, &|_, cx| {
        workspace.update(cx, |ws, cx| {
            ws.edit_workspaces(
                |state| {
                    let mut confirmations = state.confirmations();
                    confirmations.thread_archive = true;
                    state.set_confirmations(confirmations);
                },
                cx,
            )
        });
    });
    let request_archive = |cx: &mut TestAppContext| {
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
            assert!(window.try_find("confirm-accept").is_some(), "asked first");
            assert!(commands.borrow().is_empty());
        });
    };
    request_archive(cx);
    step(cx, &|window, cx| window.click("confirm-cancel", cx));
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("confirm-accept").is_none());
        assert_eq!(
            workspace.read(cx).state().selected(),
            Some(&ThreadId::new("t-sidebar"))
        );
        assert!(commands.borrow().is_empty());
    });

    request_archive(cx);
    step(cx, &|window, cx| {
        window.click("confirm-accept", cx);
    });
    assert_eq!(
        commands.borrow().clone(),
        vec![Command::ArchiveThread {
            thread_id: ThreadId::new("t-sidebar")
        }]
    );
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
    use kiln_app::model::{EnvironmentId, Preferences, ThemePreference};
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
        window.click("settings-nav-appearance", cx);
        window.render_frame(cx);
        window.click("theme-dark", cx);
        window.render_frame(cx);
        assert_eq!(kiln_app::theme::preference(cx), ThemePreference::Dark);
        assert_eq!(
            gpui_kit::component::Theme::global(cx).mode,
            gpui_kit::component::ThemeMode::Dark
        );

        // Remote environments get rename / reconnect / remove; the local one doesn't.
        window.click("settings-nav-connections", cx);
        window.render_frame(cx);
        assert!(window.try_find("reconnect-env-devbox").is_some());
        assert!(window.try_find("reconnect-env-local").is_none());
        window.click("reconnect-env-devbox", cx);
        // Removing (turning "In this app" off) asks first.
        window.click("machine-toggle-in-app-env-devbox", cx);
        window.render_frame(cx);
        assert!(window.try_find("confirm-dialog").is_some());
        window.click("confirm-accept", cx);
    })
    .unwrap();
    assert_eq!(
        commands.borrow().clone(),
        vec![
            // Opening Settings reads the links again.
            Command::RefreshLinks,
            Command::RefreshNetworkAccess,
            // ... and the archive of every connected machine.
            Command::LoadArchived {
                environment_id: EnvironmentId::new("env-local")
            },
            Command::LoadArchived {
                environment_id: EnvironmentId::new("env-devbox")
            },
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
fn the_machines_list_merges_environments_and_links_and_forgets_a_link_once_confirmed(
    cx: &mut TestAppContext,
) {
    use kiln_app::model::{LinkAccess, LinkStatus, LinkedEnvironment};
    let link = |id: &str, label: &str, status| LinkedEnvironment {
        environment_id: id.to_owned(),
        label: label.to_owned(),
        urls: vec![format!("http://{id}:3774")],
        access: LinkAccess::Auto,
        status,
        expires_at: None,
        last_error: None,
    };
    let (window, _workspace, commands, _, pushed) = open_sized(cx, size(px(1200.), px(1600.)));
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    step(cx, &|window, cx| {
        window.render_frame(cx);
        window.click("open-settings", cx);
        window.render_frame(cx);
        window.click("settings-nav-connections", cx);
        window.render_frame(cx);
        assert!(window.try_find("settings-machines").is_some());
        // The saved environment is a machine "in this app"; this computer is not listed.
        assert!(window.try_find("machine-env-devbox").is_some());
        assert!(window.try_find("machine-env-local").is_none());
        assert!(window.try_find("machine-env-b").is_none(), "none yet");
    });

    // A link to a machine not in this app gets its own row; a link to the saved one joins its
    // row.
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::LinksLoaded(vec![
        link("env-b", "Yoga", LinkStatus::Reachable),
        link("env-devbox", "devbox", LinkStatus::Unreachable),
    ]))
    .unwrap();
    cx.run_until_parked();
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("machine-env-b").is_some());
        assert!(window.try_find("machine-on-uses-it-env-b").is_some());
        assert!(window.try_find("machine-on-in-app-env-b").is_none());
        assert!(window.try_find("machine-on-uses-it-env-devbox").is_some());
        assert!(window.try_find("machine-on-in-app-env-devbox").is_some());
        // Turning "Agents here can use it" off asks first.
        window.click("machine-toggle-uses-it-env-b", cx);
        window.render_frame(cx);
        assert!(window.try_find("confirm-dialog").is_some());
        window.click("confirm-accept", cx);
        window.render_frame(cx);
        assert!(window.try_find("machine-env-b").is_none(), "gone at once");
        assert!(window.try_find("machine-env-devbox").is_some());
    });
    let unlinked: Vec<_> = commands
        .borrow()
        .iter()
        .filter(|c| matches!(c, Command::UnlinkEnvironment { .. }))
        .cloned()
        .collect();
    assert_eq!(
        unlinked,
        vec![Command::UnlinkEnvironment {
            linked_environment_id: "env-b".into()
        }]
    );
}

#[gpui_kit::test]
fn an_approved_request_shows_its_link_in_open_settings_without_reopening(cx: &mut TestAppContext) {
    use kiln_app::model::{
        AccessRequests, LinkAccess, LinkStatus, LinkedEnvironment, OutgoingAccessRequest,
    };
    let (window, _workspace, commands, _, pushed) = open_sized(cx, size(px(1200.), px(1600.)));
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    step(cx, &|window, cx| {
        window.render_frame(cx);
        window.click("open-settings", cx);
        window.render_frame(cx);
        window.click("settings-nav-connections", cx);
        window.render_frame(cx);
    });
    let outgoing = |status: &str| OutgoingAccessRequest {
        request_id: "o1".into(),
        url: "http://100.64.0.5:3774".into(),
        environment_id: Some("env-yoga".into()),
        label: Some("Yoga".into()),
        status: status.into(),
        message: None,
        parts: Default::default(),
    };
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::AccessRequestsChanged(AccessRequests {
        outgoing: vec![outgoing("pending")],
        ..AccessRequests::default()
    }))
    .unwrap();
    cx.run_until_parked();
    commands.borrow_mut().clear();
    // The other machine approved while Settings is open: the links are read again...
    tx.try_send(Update::AccessRequestsChanged(AccessRequests {
        outgoing: vec![outgoing("linked")],
        ..AccessRequests::default()
    }))
    .unwrap();
    cx.run_until_parked();
    assert!(
        commands.borrow().contains(&Command::RefreshLinks),
        "{:?}",
        commands.borrow()
    );
    // ...and the answer shows at once.
    tx.try_send(Update::LinksLoaded(vec![LinkedEnvironment {
        environment_id: "env-yoga".into(),
        label: "Yoga".into(),
        urls: vec![],
        access: LinkAccess::Auto,
        status: LinkStatus::Reachable,
        expires_at: None,
        last_error: None,
    }]))
    .unwrap();
    cx.run_until_parked();
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("machine-on-uses-it-env-yoga").is_some());
    });
}

#[gpui_kit::test]
fn with_sessions_on_both_machines_a_toggle_links_directly_and_without_one_it_says_why(
    cx: &mut TestAppContext,
) {
    use kiln_app::model::{EnvironmentAccess, EnvironmentId, LinkAccess, LinkDirection};
    let (window, _workspace, commands, _, pushed) = open_sized(cx, size(px(1200.), px(1600.)));
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    let tx = pushed.borrow().clone().unwrap();
    let access = |scopes: &[&str]| EnvironmentAccess {
        scopes: Some(scopes.iter().map(|s| s.to_string()).collect()),
        links: Some(vec![]),
        links_enabled: Some(true),
        kiln: Some(false),
    };
    tx.try_send(Update::MachineAccess {
        environment_id: EnvironmentId::new("env-devbox"),
        access: access(&["orchestration:read", "access:read", "access:write"]),
    })
    .unwrap();
    cx.run_until_parked();
    step(cx, &|window, cx| {
        window.render_frame(cx);
        window.click("open-settings", cx);
        window.render_frame(cx);
        window.click("settings-nav-connections", cx);
        window.render_frame(cx);
        // Known not linked back: "Its agents can use this machine" is off, and can be turned on.
        assert!(
            window
                .try_find("machine-on-used-by-it-env-devbox")
                .is_none()
        );
        window.click("machine-toggle-used-by-it-env-devbox", cx);
        window.render_frame(cx);
        window.click("machine-link-access-auto", cx);
        window.render_frame(cx);
        window.click("machine-link-confirm", cx);
        window.render_frame(cx);
    });
    let linked: Vec<_> = commands
        .borrow()
        .iter()
        .filter(|c| matches!(c, Command::LinkMachine { .. }))
        .cloned()
        .collect();
    assert_eq!(
        linked,
        vec![Command::LinkMachine {
            environment_id: "env-devbox".into(),
            direction: LinkDirection::ItToHere,
            access: LinkAccess::Auto,
        }]
    );

    // A session there that may only read: the toggle says why instead.
    tx.try_send(Update::MachineAccess {
        environment_id: EnvironmentId::new("env-devbox"),
        access: access(&["orchestration:read"]),
    })
    .unwrap();
    cx.run_until_parked();
    step(cx, &|window, cx| {
        window.render_frame(cx);
        window.click("machine-toggle-uses-it-env-devbox", cx);
        window.render_frame(cx);
        assert!(window.try_find("machine-notice-env-devbox").is_some());
        assert!(window.try_find("machine-link-confirm").is_none());
    });
}

#[gpui_kit::test]
fn a_found_kiln_is_asked_for_the_app_and_links_with_one_request(cx: &mut TestAppContext) {
    use kiln_app::model::{AccessParts, AvailableMachine, LinkAccess};
    let (window, _workspace, commands, _, pushed) = open_sized(cx, size(px(1200.), px(1600.)));
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    step(cx, &|window, cx| {
        window.render_frame(cx);
        window.click("open-settings", cx);
        window.render_frame(cx);
        window.click("settings-nav-connections", cx);
        window.render_frame(cx);
        window.click("machines-discover", cx);
        window.render_frame(cx);
    });
    let tx = pushed.borrow().clone().unwrap();
    let machine = |id: &str, kiln: bool| AvailableMachine {
        url: format!("http://100.64.0.5:{}", if kiln { 3774 } else { 3773 }),
        environment_id: id.into(),
        label: id.into(),
        kiln,
        accepts_access_requests: kiln,
        found: "Tailscale · linux-box".into(),
    };
    tx.try_send(Update::MachinesDiscovered(vec![
        machine("env-kiln", true),
        machine("env-t3", false),
    ]))
    .unwrap();
    cx.run_until_parked();
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("machine-env-kiln").is_some());
        assert!(window.try_find("machine-env-t3").is_some());
        // T3 takes no requests: add or link it with a code.
        assert!(window.try_find("machine-request-env-t3").is_none());
        window.click("machine-request-env-kiln", cx);
        window.render_frame(cx);
        // All three are offered; the link back only with the link.
        window.click("request-part-in-app", cx);
        window.click("request-part-uses-it", cx);
        window.render_frame(cx);
        window.click("request-access-uses-it-full-access", cx);
        window.click("request-part-used-by-it", cx);
        window.render_frame(cx);
        window.click("request-access-used-by-it-read-only", cx);
        window.render_frame(cx);
        window.click("request-send", cx);
        window.render_frame(cx);
    });
    let sent: Vec<_> = commands
        .borrow()
        .iter()
        .filter(|c| matches!(c, Command::DiscoverMachines | Command::RequestAccess { .. }))
        .cloned()
        .collect();
    assert_eq!(
        sent,
        vec![
            Command::DiscoverMachines,
            Command::RequestAccess {
                url: "http://100.64.0.5:3774".into(),
                environment_id: "env-kiln".into(),
                parts: AccessParts {
                    environment: Some(LinkAccess::Auto),
                    link: Some(LinkAccess::FullAccess),
                    link_back: Some(LinkAccess::ReadOnly),
                },
            },
        ]
    );
}

#[gpui_kit::test]
fn settings_show_network_access_make_a_pairing_link_and_revoke_a_device(cx: &mut TestAppContext) {
    use kiln_app::model::CreatedPairing;
    use kiln_app::model::network::{
        Address, AddressKind, Hosting, NetworkAccess, PairedDevice, PendingPairing,
    };
    let (window, _workspace, commands, _, pushed) = open_sized(cx, size(px(1200.), px(2600.)));
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    let network = |remote_access: bool| NetworkAccess {
        hosting: Hosting::Attached,
        started_by_app: true,
        stops_on_quit: false,
        port: 3774,
        remote_access,
        switching: false,
        notice: None,
        addresses: vec![
            Address {
                kind: AddressKind::ThisMachine,
                label: "This machine".into(),
                description: String::new(),
                url: "http://127.0.0.1:3774".into(),
            },
            Address {
                kind: AddressKind::LocalNetwork,
                label: "Local network".into(),
                description: String::new(),
                url: "http://192.168.1.20:3774".into(),
            },
        ],
        devices: vec![
            PairedDevice {
                session_id: "me".into(),
                label: "Kiln".into(),
                device_type: "desktop".into(),
                os: Some("macOS".into()),
                connected: true,
                current: true,
                issued_at: Utc::now(),
                last_connected_at: Some(Utc::now()),
            },
            PairedDevice {
                session_id: "phone".into(),
                label: "Matt's iPhone".into(),
                device_type: "mobile".into(),
                os: Some("iOS".into()),
                connected: false,
                current: false,
                issued_at: Utc::now(),
                last_connected_at: None,
            },
        ],
        pending: vec![PendingPairing {
            id: "link-1".into(),
            label: None,
            expires_at: Utc::now() + chrono::Duration::minutes(4),
        }],
        devices_error: None,
        tailscale: None,
        server: Default::default(),
    };
    step(cx, &|window, cx| {
        window.click("open-settings", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("settings-network-access").is_none(),
            "nothing until the server reports"
        );
    });

    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::NetworkAccessChanged(Box::new(network(false))))
        .unwrap();
    cx.run_until_parked();
    step(cx, &|window, cx| {
        window.render_frame(cx);
        window.click("settings-nav-access", cx);
        window.render_frame(cx);
        assert!(window.try_find("settings-network-access").is_some());
        assert!(window.try_find("device-phone").is_some());
        assert!(window.try_find("device-me").is_some());
        assert!(
            window.try_find("revoke-me").is_none(),
            "this app is not revocable"
        );
        assert!(window.try_find("pending-link-1").is_some());

        // Inside the card, not pushed out of it by the text beside it.
        let card = window.find("settings").bounds();
        assert!(card.contains(&window.find("network-access-switch").bounds().center()));
        // The switch asks to let other devices in.
        window.click("network-access-switch", cx);
        // A pairing link is made for the first address beyond this computer.
        window.click("create-pairing-link", cx);
    });
    let link = CreatedPairing {
        url: "http://192.168.1.20:3774/pair#token=ABCDEFGH2345".into(),
        app_link: "t3code://pair?pairingUrl=x".into(),
        base_url: "http://192.168.1.20:3774".into(),
        expires_at: Utc::now() + chrono::Duration::minutes(5),
    };
    tx.try_send(Update::PairingLinkCreated(Ok(link))).unwrap();
    cx.run_until_parked();
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("pairing-link").is_some(),
            "link and QR code shown"
        );
        window.click("revoke-phone", cx);
        window.click("cancel-pending-link-1", cx);
        window.click("dismiss-pairing-link", cx);
        window.render_frame(cx);
        assert!(window.try_find("pairing-link").is_none());
    });
    assert_eq!(
        commands.borrow().clone(),
        vec![
            Command::RefreshLinks,
            Command::RefreshNetworkAccess,
            Command::LoadArchived {
                environment_id: kiln_app::model::EnvironmentId::new("env-local")
            },
            Command::LoadArchived {
                environment_id: kiln_app::model::EnvironmentId::new("env-devbox")
            },
            Command::SetRemoteAccess { enabled: true },
            Command::CreatePairingLink {
                base_url: "http://192.168.1.20:3774".into()
            },
            Command::RevokeDevice {
                session_id: "phone".into()
            },
            Command::RevokePairingLink {
                id: "link-1".into()
            },
        ]
    );
}

/// Seen without opening Settings.
#[gpui_kit::test]
fn a_server_that_could_not_start_is_reported_with_its_reason(cx: &mut TestAppContext) {
    use gpui_kit::test::TestQueryExt as _;
    use kiln_app::model::network::{Hosting, NetworkAccess};
    let (window, _workspace, _, _, pushed) = open_sized(cx, size(px(1200.), px(800.)));
    let reason =
        "The server could not start: binding 127.0.0.1:3774. Its log is /k/logs/server.log.";
    let network = |hosting: Hosting| NetworkAccess {
        hosting,
        started_by_app: false,
        stops_on_quit: false,
        port: 3774,
        remote_access: false,
        switching: false,
        notice: Some(reason.into()),
        addresses: Vec::new(),
        devices: Vec::new(),
        pending: Vec::new(),
        devices_error: None,
        tailscale: None,
        server: Default::default(),
    };
    let tx = pushed.borrow().clone().unwrap();
    // A notice about a server that runs belongs in Settings.
    for (hosting, reported) in [(Hosting::Attached, false), (Hosting::Stopped, true)] {
        tx.try_send(Update::NetworkAccessChanged(Box::new(network(hosting))))
            .unwrap();
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            let shown = window.try_find_by_label(reason);
            assert_eq!(shown.is_some(), reported);
            if let Some(shown) = shown {
                assert_eq!(shown.role(), Some(gpui::Role::Alert));
            }
        })
        .unwrap();
    }
}

/// The switches work for a server that an app started; for the user's own they are off and
/// say why. They are named for screen readers, whose Click does what the pointer's does.
#[gpui_kit::test]
fn network_settings_of_a_server_are_switched_only_if_an_app_started_it(cx: &mut TestAppContext) {
    use gpui_kit::test::TestQueryExt as _;
    use kiln_app::model::network::{BuiltInTailscale, Hosting, NetworkAccess, TailnetState};
    const ACCESS: &str = "Allow other devices to connect";
    const TAILSCALE: &str = "Built-in Tailscale";
    let (window, _workspace, commands, _, pushed) = open_sized(cx, size(px(1200.), px(2600.)));
    let tx = pushed.borrow().clone().unwrap();
    let show = |cx: &mut TestAppContext, started_by_app: bool| {
        let network = NetworkAccess {
            hosting: Hosting::Attached,
            started_by_app,
            stops_on_quit: false,
            server: Default::default(),
            port: 3774,
            remote_access: false,
            switching: false,
            notice: None,
            addresses: Vec::new(),
            devices: Vec::new(),
            pending: Vec::new(),
            devices_error: None,
            tailscale: Some(BuiltInTailscale {
                enabled: false,
                hostname: "kiln".into(),
                state: TailnetState::Off,
                can_toggle: started_by_app,
            }),
        };
        tx.try_send(Update::NetworkAccessChanged(Box::new(network)))
            .unwrap();
        cx.run_until_parked();
    };
    show(cx, true);
    cx.update_window(window.into(), |_, window, cx| {
        window.click("open-settings", cx);
        window.render_frame(cx);
        window.click("settings-nav-access", cx);
        window.render_frame(cx);
        commands.borrow_mut().clear();
        for label in [ACCESS, TAILSCALE] {
            let switch = window.find_by_label(label);
            assert_eq!(switch.role(), Some(gpui::Role::Switch));
            assert_eq!(switch.checked(), Some(false));
        }
        assert!(window.try_find("network-access-fixed").is_none());
        assert!(window.try_find("tailscale-fixed").is_none());
        window.click("network-access-switch", cx);
        window.click("tailscale-switch", cx);
    })
    .unwrap();
    let asked = [
        Command::SetRemoteAccess { enabled: true },
        Command::SetBuiltInTailscale { enabled: true },
    ];
    assert_eq!(*commands.borrow(), asked);

    show(cx, false);
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("network-access-fixed").is_some());
        assert!(window.try_find("tailscale-fixed").is_some());
        window.click("network-access-switch", cx);
        window.click("tailscale-switch", cx);
    })
    .unwrap();
    assert_eq!(*commands.borrow(), asked, "nothing more");
}

/// Built-in Tailscale (TSN1): its own switch in Sharing & access, a sign-in button while the
/// device waits for a login, and its `ts.net` address listed first once it serves. The switch
/// and the button are named for screen readers, and their accessible Click is `on_click`.
#[gpui_kit::test]
fn settings_show_built_in_tailscale_with_its_sign_in_link_and_address(cx: &mut TestAppContext) {
    use gpui_kit::test::TestQueryExt as _;
    use kiln_app::model::network::{
        Address, AddressKind, BuiltInTailscale, Hosting, NetworkAccess, TailnetState,
    };
    let (window, _workspace, commands, _, pushed) = open_sized(cx, size(px(1200.), px(2600.)));
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    let network = |state: TailnetState, enabled: bool| NetworkAccess {
        hosting: Hosting::Attached,
        started_by_app: true,
        stops_on_quit: false,
        port: 3774,
        remote_access: false,
        switching: false,
        notice: None,
        addresses: vec![Address {
            kind: AddressKind::ThisMachine,
            label: "This machine".into(),
            description: String::new(),
            url: "http://127.0.0.1:3774".into(),
        }],
        devices: Vec::new(),
        pending: Vec::new(),
        devices_error: None,
        tailscale: Some(BuiltInTailscale {
            enabled,
            hostname: "kiln".into(),
            state,
            can_toggle: true,
        }),
        server: Default::default(),
    };
    step(cx, &|window, cx| {
        window.click("open-settings", cx);
        window.render_frame(cx);
    });
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::NetworkAccessChanged(Box::new(network(
        TailnetState::Off,
        false,
    ))))
    .unwrap();
    cx.run_until_parked();
    step(cx, &|window, cx| {
        window.render_frame(cx);
        window.click("settings-nav-access", cx);
        window.render_frame(cx);
        let switch = window.find_by_label("Built-in Tailscale");
        assert_eq!(switch.checked(), Some(false));
        // The device name, editable; Enter saves it.
        assert!(window.try_find_by_label("Tailscale device name").is_some());
        window.click("tailscale-device-name", cx);
        window.press("secondary-a", cx);
        window.input("Studio", cx);
        window.press("enter", cx);
    });
    step(cx, &|window, cx| {
        assert!(window.try_find_by_label("Sign in to Tailscale").is_none());
        window.click("tailscale-switch", cx);
    });

    tx.try_send(Update::NetworkAccessChanged(Box::new(network(
        TailnetState::SignIn {
            url: Some("https://login.tailscale.com/a/abc".into()),
        },
        true,
    ))))
    .unwrap();
    cx.run_until_parked();
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find_by_label("Built-in Tailscale").checked(),
            Some(true)
        );
        let sign_in = window.find_by_label("Sign in to Tailscale");
        assert_eq!(sign_in.role(), Some(gpui::Role::Button));
    });

    let mut serving = network(
        TailnetState::Serving {
            url: "https://kiln.tail1234.ts.net".into(),
        },
        true,
    );
    serving.addresses.insert(
        0,
        Address {
            kind: AddressKind::Tailscale,
            label: "Tailscale (built in)".into(),
            description: String::new(),
            url: "https://kiln.tail1234.ts.net".into(),
        },
    );
    tx.try_send(Update::NetworkAccessChanged(Box::new(serving)))
        .unwrap();
    cx.run_until_parked();
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find_by_label("Sign in to Tailscale").is_none());
        assert!(
            window
                .try_find("address-https://kiln.tail1234.ts.net")
                .is_some()
        );
        let copy = window.find_by_label("Copy address https://kiln.tail1234.ts.net");
        assert_eq!(copy.role(), Some(gpui::Role::Button));
        // The pairing link is made for the tailnet device.
        window.click("create-pairing-link", cx);
    });
    let sent: Vec<Command> = commands
        .borrow()
        .iter()
        .filter(|c| {
            matches!(
                c,
                Command::SetBuiltInTailscale { .. }
                    | Command::SetTailscaleHostname { .. }
                    | Command::CreatePairingLink { .. }
            )
        })
        .cloned()
        .collect();
    assert_eq!(
        sent,
        vec![
            Command::SetTailscaleHostname {
                name: "Studio".into()
            },
            Command::SetBuiltInTailscale { enabled: true },
            Command::CreatePairingLink {
                base_url: "https://kiln.tail1234.ts.net".into()
            },
        ]
    );
}

#[gpui_kit::test]
fn the_last_model_pick_is_remembered_per_project_in_the_preferences_file(cx: &mut TestAppContext) {
    use kiln_app::model::{OptionValue, Preferences};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ui-preferences.json");
    let (window, workspace, _) = open(cx);
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |ws, cx| {
            ws.set_preferences_file(path.clone(), window, cx)
        });
        // An option pick counts as the project's last choice.
        window.click("model-picker", cx);
        window.render_frame(cx);
        window.click("picker-option-fastMode-1", cx);
    })
    .unwrap();
    let prefs = Preferences::load(&path);
    let last = &prefs.last_models["p-kiln"];
    assert_eq!(last.model, "claude-opus-5-5");
    assert_eq!(
        last.options,
        vec![("fastMode".to_owned(), OptionValue::Flag(true))]
    );
}

// ---- add project ------------------------------------------------------------------------------

fn environment(id: &str, kind: kiln_app::model::EnvironmentKind) -> kiln_app::model::Environment {
    kiln_app::model::Environment {
        id: kiln_app::model::EnvironmentId::new(id),
        label: id.to_owned(),
        kind,
        connection: kiln_app::model::ConnectionState::Connected,
        scratch_root: None,
        pull_request_watch: false,
        pull_request_checks: false,
        telegram: false,
        terminal_threads: None,
        scheduled_tasks: Default::default(),
    }
}

/// A world with machines but no projects: what a fresh install looks like.
fn empty_world(
    cx: &mut TestAppContext,
    machines: &[(&str, kiln_app::model::EnvironmentKind)],
) -> (Hooked, async_channel::Sender<Update>) {
    let hooked = open_with_hooks(cx);
    let tx = hooked.4.borrow().clone().unwrap();
    tx.try_send(Update::Snapshot(kiln_app::model::Snapshot {
        environments: machines
            .iter()
            .map(|(id, kind)| environment(id, *kind))
            .collect(),
        project_lists: machines
            .iter()
            .map(|(id, _)| kiln_app::model::EnvironmentId::new(*id))
            .collect(),
        ..Default::default()
    }))
    .unwrap();
    cx.run_until_parked();
    (hooked, tx)
}

#[gpui_kit::test]
fn a_new_thread_with_no_projects_opens_the_folder_picker_and_the_picked_folder_becomes_a_project(
    cx: &mut TestAppContext,
) {
    use kiln_app::model::EnvironmentKind::Local;
    let ((window, workspace, commands, selections, _), tx) = empty_world(cx, &[("local", Local)]);
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };

    // The sidebar says there is nothing yet and offers the way forward.
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("no-projects-local").is_some());
        assert!(window.try_find("add-project-local").is_some());
        // "New thread" used to do nothing here.
        window.press("secondary-n", cx);
    });
    assert!(cx.did_prompt_for_paths(), "the native folder picker opens");
    cx.simulate_path_prompt_response(|options| {
        assert!(options.directories && !options.files && !options.multiple);
        Some(vec!["/Users/me/code/app/".into()])
    });
    cx.run_until_parked();
    let created = match commands.borrow().as_slice() {
        [
            Command::CreateProject {
                environment_id,
                project_id,
                title,
                workspace_root,
            },
        ] => {
            assert_eq!(environment_id.as_str(), "local");
            assert_eq!(title, "app", "named after the folder");
            assert_eq!(workspace_root, "/Users/me/code/app");
            project_id.clone()
        }
        other => panic!("{other:?}"),
    };

    // The server reports the project: it is opened with a new thread in it.
    tx.try_send(Update::ProjectUpserted(kiln_app::model::Project {
        id: created.clone(),
        environment_id: kiln_app::model::EnvironmentId::new("local"),
        name: "app".into(),
        workspace_root: "/Users/me/code/app".into(),
        archived: false,
        repository_key: None,
        repository_name: None,
        repository_at_root: false,
        default_workspace: None,
        pinned: false,
        settings: Default::default(),
    }))
    .unwrap();
    cx.run_until_parked();
    // Nothing is created yet: the project opens on the new-thread page, asking for its refs.
    assert_eq!(
        commands.borrow().last(),
        Some(&Command::LoadRefs {
            environment_id: kiln_app::model::EnvironmentId::new("local"),
            cwd: "/Users/me/code/app".into(),
            query: String::new(),
            cursor: 0,
        })
    );
    step(cx, &|window, cx| {
        window.render_frame(cx);
        let draft = workspace.read(cx).state().new_thread_draft().cloned();
        assert_eq!(draft.unwrap().project_id, Some(created.clone()));
        assert!(window.try_find("new-thread-page").is_some());
        assert!(window.try_find("no-projects-local").is_none());
    });
    assert_eq!(selections.borrow().last(), Some(&None));
}

#[gpui_kit::test]
fn cancelling_the_folder_picker_changes_nothing(cx: &mut TestAppContext) {
    use kiln_app::model::EnvironmentKind::Local;
    let ((window, _workspace, commands, ..), _tx) = empty_world(cx, &[("local", Local)]);
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("add-project-local", cx);
    })
    .unwrap();
    assert!(cx.did_prompt_for_paths());
    cx.simulate_path_prompt_response(|_| None);
    cx.run_until_parked();
    assert!(commands.borrow().is_empty());
}

#[gpui_kit::test]
fn a_remote_environment_gets_a_path_dialog_that_completes_folders_from_its_server(
    cx: &mut TestAppContext,
) {
    use kiln_app::model::{DirectoryEntry, DirectoryListing, EnvironmentId, EnvironmentKind::*};
    let ((window, workspace, commands, _, _), tx) =
        empty_world(cx, &[("local", Local), ("build-box", Remote)]);
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    let remote = EnvironmentId::new("build-box");

    step(cx, &|window, cx| {
        window.render_frame(cx);
        window.click("add-project-build-box", cx);
        window.render_frame(cx);
        assert!(window.try_find("add-project").is_some(), "dialog opens");
    });
    assert!(
        !cx.did_prompt_for_paths(),
        "no native picker for a remote machine"
    );
    assert_eq!(
        commands.borrow().last(),
        Some(&Command::BrowseDirectory {
            environment_id: remote.clone(),
            partial_path: "~/".into()
        })
    );

    // The server's folders show up as suggestions; picking one fills the field.
    tx.try_send(Update::DirectoryBrowsed {
        environment_id: remote.clone(),
        partial_path: "~/".into(),
        result: Ok(DirectoryListing {
            parent_path: "/home/me".into(),
            entries: vec![DirectoryEntry {
                name: "code".into(),
                full_path: "/home/me/code".into(),
            }],
        }),
    })
    .unwrap();
    cx.run_until_parked();
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert_eq!(
            workspace.read(cx).add_project_suggestions(),
            ["/home/me/code"]
        );
        window.click("add-project-suggestion-0", cx);
    });
    assert_eq!(
        commands.borrow().last(),
        Some(&Command::BrowseDirectory {
            environment_id: remote.clone(),
            partial_path: "/home/me/code/".into()
        })
    );

    // Enter adds the folder; a refusal is shown in the dialog, which stays open.
    step(cx, &|window, cx| window.press("enter", cx));
    let project_id = match commands.borrow().last().unwrap() {
        Command::CreateProject {
            environment_id,
            project_id,
            title,
            workspace_root,
        } => {
            assert_eq!(*environment_id, remote);
            assert_eq!(title, "code");
            assert_eq!(workspace_root, "/home/me/code");
            project_id.clone()
        }
        other => panic!("{other:?}"),
    };
    tx.try_send(Update::ProjectCreateFailed {
        project_id,
        message: "Workspace root /home/me/code is not a directory.".into(),
    })
    .unwrap();
    cx.run_until_parked();
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("add-project").is_some(), "stays open");
    });
}

#[gpui_kit::test]
fn a_reconnecting_environment_does_not_claim_no_projects_yet(cx: &mut TestAppContext) {
    use kiln_app::model::{
        ConnectionState, EnvironmentId, EnvironmentKind, Project, ProjectId, Update,
    };
    let (window, workspace, _commands, _selections, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    // The way the client builds the world: an environment appears as soon as its watcher
    // starts, and its projects arrive later, in InitialProjects. A reconnecting environment
    // has not delivered its projects yet.
    let mut local = environment("local", EnvironmentKind::Local);
    local.connection = ConnectionState::Connected;
    let mut yoga = environment("matthew-yoga", EnvironmentKind::Remote);
    yoga.connection = ConnectionState::Backoff;
    tx.try_send(Update::EnvironmentUpserted(local)).unwrap();
    tx.try_send(Update::EnvironmentUpserted(yoga)).unwrap();
    tx.try_send(Update::InitialProjects {
        environment_id: EnvironmentId::new("local"),
        projects: vec![Project {
            id: ProjectId::new("p-local"),
            environment_id: EnvironmentId::new("local"),
            name: "app".into(),
            workspace_root: "/Users/me/code/app".into(),
            archived: false,
            repository_key: None,
            repository_name: None,
            repository_at_root: false,
            default_workspace: None,
            pinned: false,
            settings: Default::default(),
        }],
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        // One environment has projects, the other is reconnecting with none loaded yet:
        // a single "Add project" row, and no "No projects yet" claim about the reconnecting one.
        assert!(
            window.try_find("add-project").is_some(),
            "the quiet row shows"
        );
        assert!(
            window.try_find("no-projects-matthew-yoga").is_none(),
            "a reconnecting environment's projects are not known to be empty"
        );
        assert!(window.try_find("add-project-matthew-yoga").is_none());
    })
    .unwrap();

    // By machine, the reconnecting machine's header claims nothing about what is under it.
    step_in(cx, window, &|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.set_list_mode(kiln_app::model::SidebarListMode::ByMachine, cx)
        });
        window.render_frame(cx);
        assert!(window.try_find("add-project-local").is_some());
        assert!(window.try_find("no-threads-local").is_some());
        assert!(window.try_find("no-projects-matthew-yoga").is_none());
        assert!(window.try_find("add-project-matthew-yoga").is_none());
        assert!(window.try_find("no-threads-matthew-yoga").is_none());
    });

    // Its project list arrives empty: now it is known to have none.
    tx.try_send(Update::InitialProjects {
        environment_id: EnvironmentId::new("matthew-yoga"),
        projects: Vec::new(),
    })
    .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("no-projects-matthew-yoga").is_some());
        assert!(window.try_find("add-project-matthew-yoga").is_some());
        assert!(window.try_find("no-threads-matthew-yoga").is_some());
    });
}

#[gpui_kit::test]
fn the_palette_adds_a_project_and_a_failed_add_is_reported_in_the_sidebar(cx: &mut TestAppContext) {
    use kiln_app::model::EnvironmentKind::Local;
    let ((window, workspace, commands, ..), tx) = empty_world(cx, &[("local", Local)]);
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    step(cx, &|window, cx| {
        window.render_frame(cx);
        window.press("secondary-k", cx);
        window.render_frame(cx);
        assert!(
            workspace
                .read(cx)
                .palette_titles(cx)
                .contains(&"Add project…".to_owned())
        );
        window.input("add proj", cx);
    });
    step(cx, &|window, cx| {
        window.render_frame(cx);
        window.press("enter", cx);
    });
    assert!(cx.did_prompt_for_paths());
    cx.simulate_path_prompt_response(|_| Some(vec!["/srv/app".into()]));
    cx.run_until_parked();
    let project_id = match commands.borrow().last().unwrap() {
        Command::CreateProject { project_id, .. } => project_id.clone(),
        other => panic!("{other:?}"),
    };

    // No dialog is open for the native picker, so the failure lands in the sidebar.
    tx.try_send(Update::ProjectCreateFailed {
        project_id,
        message: "boom".into(),
    })
    .unwrap();
    cx.run_until_parked();
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("sidebar-notice").is_some());
        window.click("sidebar-notice", cx);
        window.render_frame(cx);
        assert!(window.try_find("sidebar-notice").is_none(), "dismissed");
    });
}

fn step_in(
    cx: &mut TestAppContext,
    window: WindowHandle<Root>,
    f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App),
) {
    cx.update_window(window.into(), |_, window, cx| f(window, cx))
        .unwrap();
}

/// Opens the inline title editor of the selected thread through the palette.
fn start_inline_rename(cx: &mut TestAppContext, window: WindowHandle<Root>) {
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.press("secondary-k", cx);
        window.render_frame(cx);
        window.input("rename thread", cx);
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("thread-rename-t-sidebar").is_none());
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.press("enter", cx);
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("thread-rename-t-sidebar").is_some(),
            "the title is edited in its row"
        );
        assert!(window.try_find("rename-dialog").is_none(), "no dialog");
    });
}

#[gpui_kit::test]
fn renaming_a_thread_edits_the_title_in_its_row_and_enter_saves(cx: &mut TestAppContext) {
    let (window, _, commands) = open(cx);
    start_inline_rename(cx, window);
    step_in(cx, window, &|window, cx| {
        // Replace the whole title.
        window.press("secondary-a", cx);
        window.input("Better title", cx);
    });
    assert!(commands.borrow().is_empty(), "nothing is sent until Enter");
    step_in(cx, window, &|window, cx| window.press("enter", cx));
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("thread-rename-t-sidebar").is_none(),
            "closed"
        );
        assert!(window.try_find("thread-title-t-sidebar").is_some());
    });
    assert_eq!(
        commands.borrow().clone(),
        vec![Command::RenameThread {
            thread_id: ThreadId::new("t-sidebar"),
            title: "Better title".into()
        }]
    );
}

#[gpui_kit::test]
fn escape_cancels_an_inline_rename_and_an_empty_title_is_refused(cx: &mut TestAppContext) {
    let (window, _, commands) = open(cx);
    start_inline_rename(cx, window);
    step_in(cx, window, &|window, cx| {
        window.press("secondary-a", cx);
        window.input("Never saved", cx);
    });
    step_in(cx, window, &|window, cx| window.press("escape", cx));
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("thread-rename-t-sidebar").is_none(),
            "cancelled"
        );
    });
    assert!(commands.borrow().is_empty(), "escape saves nothing");

    // Clearing the title and pressing Enter is refused: the old title stays and it says why.
    start_inline_rename(cx, window);
    step_in(cx, window, &|window, cx| {
        window.press("secondary-a", cx);
        window.press("backspace", cx);
        window.press("enter", cx);
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("sidebar-notice").is_some());
    });
    assert!(commands.borrow().is_empty());
}

#[gpui_kit::test]
fn double_clicking_a_thread_edits_its_title_in_place(cx: &mut TestAppContext) {
    let (window, _, _) = open(cx);
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.double_click("thread-t-relay", cx);
        window.render_frame(cx);
        assert!(window.try_find("thread-rename-t-relay").is_some());
    });
}

#[gpui_kit::test]
fn deleting_a_thread_waits_for_the_confirmation_and_cancel_changes_nothing(
    cx: &mut TestAppContext,
) {
    let (window, workspace, commands) = open(cx);
    let thread = ThreadId::new("t-relay");
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |ws, cx| ws.ask_delete_thread(&thread, window, cx));
        window.render_frame(cx);
        assert!(window.try_find("confirm-dialog").is_some());
        window.click("confirm-cancel", cx);
        window.render_frame(cx);
        assert!(window.try_find("confirm-dialog").is_none());
        assert!(commands.borrow().is_empty());

        workspace.update(cx, |ws, cx| ws.ask_delete_thread(&thread, window, cx));
        window.render_frame(cx);
        window.click("confirm-accept", cx);
        window.render_frame(cx);
        assert!(window.try_find("confirm-dialog").is_none());
    });
    assert_eq!(
        commands.borrow().clone(),
        vec![Command::DeleteThread {
            thread_id: ThreadId::new("t-relay")
        }]
    );
}

#[gpui_kit::test]
fn removing_a_project_names_what_goes_and_escape_cancels(cx: &mut TestAppContext) {
    let (window, workspace, commands) = open(cx);
    let project = kiln_app::model::ProjectId::new("p-kiln");
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |ws, cx| ws.ask_remove_project(&project, cx));
        window.render_frame(cx);
        assert!(window.try_find("confirm-dialog").is_some());
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("confirm-dialog").is_none(),
            "escape closes it"
        );
        assert!(commands.borrow().is_empty());

        workspace.update(cx, |ws, cx| ws.ask_remove_project(&project, cx));
        window.render_frame(cx);
        window.click("confirm-accept", cx);
    });
    assert_eq!(
        commands.borrow().clone(),
        vec![Command::DeleteProject {
            project_id: project.clone()
        }]
    );
}

#[gpui_kit::test]
fn project_and_thread_rows_offer_an_actions_button_and_archiving_a_project_hides_it(
    cx: &mut TestAppContext,
) {
    let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
    let project = kiln_app::model::ProjectId::new("p-t3code");
    // Project headers (and their menus) are what the by-project layout is made of.
    step_in(cx, window, &|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.set_list_mode(kiln_app::model::SidebarListMode::ByProject, cx)
        });
        window.render_frame(cx);
        assert!(window.try_find("project-menu-p-t3code").is_some());
        assert!(window.try_find("thread-menu-button-t-relay").is_some());
        assert!(window.try_find("project-p-t3code").is_some());
    });
    step_in(cx, window, &|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.set_project_archived(&project, true, window, cx)
        });
    });
    assert_eq!(
        commands.borrow().clone(),
        vec![Command::SetProjectArchived {
            project_id: project.clone(),
            archived: true
        }]
    );
    // The server's answer takes it out of the list.
    let tx = pushed.borrow().clone().unwrap();
    let mut shell = workspace.read_with(cx, |ws, _| ws.state().project(&project).unwrap().clone());
    shell.archived = true;
    tx.try_send(Update::ProjectUpserted(shell)).unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("project-p-t3code").is_none());
        assert!(window.try_find("project-p-kiln").is_some());
    });
}

/// The "…" button on a thread row opens the thread's menu once from a press that stays where it
/// is (which is also what GPUI makes of an accessible Click) and once from the keyboard, and
/// neither opens the thread. (The headless test platform builds no AccessKit tree, so that the
/// button offers a Click is checked with agent-desktop.)
#[gpui_kit::test]
fn a_thread_rows_actions_button_opens_its_menu(cx: &mut TestAppContext) {
    use gpui_kit::MouseButton;
    use gpui_kit::test::{TestEventExt as _, TestQueryExt as _};
    const BUTTON: &str = "thread-menu-button-t-relay";
    let (window, workspace, commands) = open(cx);
    let menu_is_open = |cx: &mut TestAppContext, open: bool, after: &str| {
        cx.run_until_parked();
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            let items = window.find_all_by_label("Rename thread").len();
            assert_eq!(items, usize::from(open), "{after}");
        });
        assert_eq!(
            workspace.read_with(cx, |ws, _| ws.state().selected().cloned()),
            Some(ThreadId::new("t-sidebar")),
            "{after}"
        );
    };
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        let button = window.find(BUTTON);
        assert_eq!(button.role(), Some(gpui::Role::Button));
        assert!(button.label().unwrap().starts_with("Thread actions for "));
        let at = button.bounds().center();
        window.pointer_down(at, MouseButton::Left, cx);
        window.pointer_up(at, MouseButton::Left, cx);
    });
    menu_is_open(cx, true, "pressed");
    step_in(cx, window, &|window, cx| window.press("escape", cx));
    menu_is_open(cx, false, "closed again");
    for key in ["enter", "space"] {
        step_in(cx, window, &|window, cx| {
            for _ in 0..200 {
                if window.find(BUTTON).focused() == Some(true) {
                    return window.press(key, cx);
                }
                window.press("tab", cx);
                window.render_frame(cx);
            }
            panic!("Tab never reached the button");
        });
        menu_is_open(cx, true, key);
        step_in(cx, window, &|window, cx| window.press("escape", cx));
        menu_is_open(cx, false, "closed again");
    }
    assert!(commands.borrow().is_empty());
}

#[gpui_kit::test]
fn a_refused_command_shows_in_the_sidebar(cx: &mut TestAppContext) {
    let (window, _workspace, _, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::ActionFailed {
        message: "Failed to rename thread: boom".into(),
    })
    .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("sidebar-notice").is_some());
    });
}

#[gpui_kit::test]
fn a_seeded_ui_font_replaces_the_system_font_without_losing_the_registered_theme(
    cx: &mut TestAppContext,
) {
    use gpui_kit::component::{ActiveTheme as _, Theme, ThemeRegistry};
    cx.update(|cx| {
        kiln_app::init_with_ui_font(Some("Test Sans".into()), cx);
        let theme = Theme::global(cx);
        assert_eq!(theme.font_family.as_ref(), "Test Sans");
        let registry = ThemeRegistry::global(cx);
        assert_eq!(theme.light_theme.name, registry.default_light_theme().name);
        assert_eq!(theme.dark_theme.name, registry.default_dark_theme().name);
        // The app's colors still apply on top.
        assert_eq!(
            cx.theme().background,
            kiln_app::theme::Tokens::for_appearance(kiln_app::theme::Appearance::Light).background
        );
    });
}

#[gpui_kit::test]
fn the_empty_main_pane_has_a_button_that_starts_adding_a_project(cx: &mut TestAppContext) {
    use kiln_app::model::EnvironmentKind::Local;
    let ((window, ..), _tx) = empty_world(cx, &[("local", Local)]);
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click("empty-state-action", cx);
    });
    assert!(cx.did_prompt_for_paths(), "the folder picker opens");
}

#[gpui_kit::test]
fn the_empty_main_pane_does_not_claim_no_projects_before_a_machine_reports(
    cx: &mut TestAppContext,
) {
    use kiln_app::model::{ConnectionState, EnvironmentId, EnvironmentKind, Snapshot, Update};
    let (window, _workspace, _commands, _selections, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    let mut yoga = environment("yoga", EnvironmentKind::Local);
    yoga.connection = ConnectionState::Backoff;
    tx.try_send(Update::Snapshot(Snapshot {
        environments: vec![yoga.clone()],
        ..Default::default()
    }))
    .unwrap();
    cx.run_until_parked();

    let shows = |cx: &mut TestAppContext, message: &str, button: &str| {
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            let said = window.find("empty-state-message");
            assert!(said.label().unwrap().starts_with(message), "{said:?}");
            assert_eq!(window.find("empty-state-action").label(), Some(button));
        });
    };
    shows(cx, "Waiting for projects", "Add project");

    // A connected machine that can start a thread without a project: the button opens the
    // chooser, so it says "New thread".
    yoga.connection = ConnectionState::Connected;
    yoga.scratch_root = Some("/tmp/scratch".into());
    tx.try_send(Update::EnvironmentUpserted(yoga)).unwrap();
    cx.run_until_parked();
    shows(cx, "Waiting for projects", "New thread");
    step_in(cx, window, &|window, cx| {
        window.click("empty-state-action", cx);
    });
    assert!(!cx.did_prompt_for_paths(), "the chooser opens instead");
    step_in(cx, window, &|window, cx| window.press("escape", cx));

    tx.try_send(Update::InitialProjects {
        environment_id: EnvironmentId::new("yoga"),
        projects: Vec::new(),
    })
    .unwrap();
    cx.run_until_parked();
    shows(cx, "Add a project to get started", "Add project");
}

#[gpui_kit::test]
fn a_thread_says_what_to_do_until_its_first_message_arrives(cx: &mut TestAppContext) {
    let (window, _workspace, _, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        // A thread with a transcript has no hint.
        assert!(window.try_find("empty-transcript").is_none());
    });
    // A thread the server has just made has no transcript yet.
    let mut shell = demo_snapshot(Utc::now()).threads[0].clone();
    shell.id = ThreadId::new("t-empty");
    shell.title = "Just started".into();
    tx.try_send(Update::ThreadUpserted(shell)).unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click("thread-t-empty", cx);
        window.render_frame(cx);
        assert!(window.try_find("empty-transcript").is_some());
    });
}

// ---- new thread: project chooser and draft page -----------------------------------------------

fn machine(id: &str, label: &str, scratch: Option<&str>) -> kiln_app::model::Environment {
    kiln_app::model::Environment {
        label: label.to_owned(),
        scratch_root: scratch.map(str::to_owned),
        ..environment(id, kiln_app::model::EnvironmentKind::Local)
    }
}

#[gpui_kit::test]
fn new_thread_opens_the_project_chooser_and_a_number_key_starts_a_draft_in_that_project(
    cx: &mut TestAppContext,
) {
    let (window, workspace, commands) = open(cx);
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.press("secondary-n", cx);
        window.render_frame(cx);
        assert!(window.try_find("command-palette").is_some());
        let state = workspace.read(cx).state();
        assert!(state.new_thread_draft().is_none(), "choosing comes first");
        // The chooser lists projects across machines (the demo has two), current one first.
        let titles = workspace.read(cx).palette_titles(cx);
        assert_eq!(titles, ["kiln", "t3code", "api-server"]);
    });
    // ⌘2 picks the second project.
    step_in(cx, window, &|window, cx| window.press("secondary-2", cx));
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("command-palette").is_none(),
            "the chooser closes"
        );
        assert!(window.try_find("new-thread-page").is_some());
        let draft = workspace
            .read(cx)
            .state()
            .new_thread_draft()
            .cloned()
            .unwrap();
        assert_eq!(draft.project_id.map(|p| p.0), Some("p-t3code".to_owned()));
        assert_eq!(workspace.read(cx).state().selected(), None);
    });
    assert!(
        commands
            .borrow()
            .iter()
            .all(|c| !matches!(c, Command::LaunchThread { .. })),
        "no thread is created by opening a draft"
    );
    assert!(matches!(
        commands.borrow().last(),
        Some(Command::LoadRefs { cwd, .. }) if cwd == "~/projects/reference/t3code"
    ));
}

#[gpui_kit::test]
fn shift_clicking_new_thread_skips_the_chooser(cx: &mut TestAppContext) {
    let (window, workspace, _) = open(cx);
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click_with_modifiers(
            "new-thread",
            gpui_kit::Modifiers {
                shift: true,
                ..Default::default()
            },
            cx,
        );
        window.render_frame(cx);
        assert!(window.try_find("command-palette").is_none());
        let draft = workspace
            .read(cx)
            .state()
            .new_thread_draft()
            .cloned()
            .unwrap();
        assert_eq!(
            draft.project_id.map(|p| p.0),
            Some("p-kiln".to_owned()),
            "the open thread's project"
        );
    });
    // A plain click asks which project.
    step_in(cx, window, &|window, cx| {
        window.click("new-thread", cx);
        window.render_frame(cx);
        assert!(window.try_find("command-palette").is_some());
    });
}

#[gpui_kit::test]
fn the_first_send_from_a_draft_launches_the_thread_and_the_server_report_opens_it(
    cx: &mut TestAppContext,
) {
    use kiln_app::model::{EnvironmentId, GitRef, LaunchTarget, RefList, WorkspacePlan};
    let (window, workspace, commands, selections, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.press("secondary-shift-n", cx);
        window.render_frame(cx);
        assert!(window.try_find("new-thread-page").is_some());
        assert!(window.try_find("draft-pickers").is_some());
        assert!(window.try_find("draft-heading").is_some());
        workspace
            .read(cx)
            .composer_focus_handle(cx)
            .focus(window, cx);
    });
    // The project's machine answers with its refs.
    tx.try_send(Update::RefsLoaded {
        environment_id: EnvironmentId::new("env-local"),
        cwd: "~/projects/kiln".into(),
        query: String::new(),
        cursor: 0,
        result: Ok(RefList {
            is_repo: true,
            has_primary_remote: true,
            refs: vec![GitRef {
                name: "main".into(),
                is_remote: false,
                current: true,
                is_default: true,
                worktree_path: None,
            }],
            next_cursor: None,
            total_count: 1,
        }),
    })
    .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.input("add a changelog", cx);
    });
    step_in(cx, window, &|window, cx| window.press("enter", cx));

    let launched = commands
        .borrow()
        .iter()
        .find(|c| matches!(c, Command::LaunchThread { .. }))
        .cloned()
        .expect("Enter launches the thread");
    let Command::LaunchThread {
        thread_id,
        environment_id,
        target,
        text,
        workspace: plan,
        ..
    } = launched
    else {
        unreachable!()
    };
    assert_eq!(environment_id.as_str(), "env-local");
    assert_eq!(
        target,
        LaunchTarget::Project(kiln_app::model::ProjectId::new("p-kiln"))
    );
    assert_eq!(text, "add a changelog");
    assert_eq!(
        plan,
        WorkspacePlan::Root {
            branch: Some("main".into())
        }
    );
    // Until the server reports the thread, the draft stays (and keeps its text).
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("new-thread-page").is_some());
        assert_eq!(workspace.read(cx).composer_value(cx), "add a changelog");
    });

    let mut shell = demo_snapshot(Utc::now()).threads[0].clone();
    shell.id = thread_id.clone();
    shell.title = "add a changelog".into();
    tx.try_send(Update::ThreadUpserted(shell)).unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("new-thread-page").is_none());
        assert_eq!(workspace.read(cx).state().selected(), Some(&thread_id));
        assert_eq!(
            workspace.read(cx).composer_value(cx),
            "",
            "the thread's own composer"
        );
    });
    assert_eq!(selections.borrow().last(), Some(&Some(thread_id)));
}

#[gpui_kit::test]
fn the_draft_names_a_new_worktree_from_the_picker_row(cx: &mut TestAppContext) {
    use kiln_app::model::{EnvironmentId, WorkspacePlan};
    let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.press("secondary-shift-n", cx);
        window.render_frame(cx);
        workspace
            .read(cx)
            .composer_focus_handle(cx)
            .focus(window, cx);
        window.input("fix login", cx);
        assert!(window.try_find("draft-branch-name").is_none());
    });
    pushed
        .borrow()
        .as_ref()
        .unwrap()
        .try_send(Update::RefsLoaded {
            environment_id: EnvironmentId::new("env-local"),
            cwd: "~/projects/kiln".into(),
            query: String::new(),
            cursor: 0,
            result: Ok(refs_page(0, 1, None, 1)),
        })
        .unwrap();
    cx.run_until_parked();

    let pick_workspace = |cx: &mut TestAppContext, label| {
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            window.click("draft-workspace", cx);
            window.render_frame(cx);
            click_workspace_menu_item(window, label, cx);
        });
        cx.run_until_parked();
    };
    pick_workspace(cx, "New worktree");
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("draft-branch-name").is_some());
    });
    pick_workspace(cx, "Current checkout");
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("draft-branch-name").is_none());
    });
    pick_workspace(cx, "New worktree");
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click("draft-branch-name", cx);
        window.input("fix/NT1 login", cx);
    });

    step_in(cx, window, &|window, cx| {
        let state = workspace.read(cx).state();
        assert_eq!(state.draft(), "fix login");
        assert_eq!(
            state.new_thread_draft().unwrap().branch_name,
            "fix/NT1 login"
        );
        window.render_frame(cx);
        window.press("enter", cx);
    });
    assert!(commands.borrow().iter().any(|command| matches!(command,
        Command::LaunchThread { text, workspace: WorkspacePlan::Worktree { branch: Some(branch), .. }, .. }
        if text == "fix login" && branch == "fix/NT1-login"
    )), "{:?}", commands.borrow());
}

#[gpui_kit::test]
fn a_refused_launch_leaves_the_draft_with_its_message_and_the_reason(cx: &mut TestAppContext) {
    let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.press("secondary-shift-n", cx);
        window.render_frame(cx);
        workspace
            .read(cx)
            .composer_focus_handle(cx)
            .focus(window, cx);
        window.input("hello", cx);
    });
    step_in(cx, window, &|window, cx| window.press("enter", cx));
    let thread_id = commands
        .borrow()
        .iter()
        .find_map(|c| match c {
            Command::LaunchThread { thread_id, .. } => Some(thread_id.clone()),
            _ => None,
        })
        .expect("launched");
    tx.try_send(Update::LaunchFailed {
        thread_id,
        message: "Could not create a worktree: boom".into(),
    })
    .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("draft-error").is_some());
        assert_eq!(workspace.read(cx).composer_value(cx), "hello");
    });
}

#[gpui_kit::test]
fn the_chooser_offers_no_project_and_it_starts_a_draft_without_one(cx: &mut TestAppContext) {
    let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::EnvironmentUpserted(machine(
        "env-local",
        "This Mac",
        Some("/Users/me/.kiln/scratch"),
    )))
    .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.press("secondary-shift-o", cx);
        window.render_frame(cx);
        let titles = workspace.read(cx).palette_titles(cx);
        // The current project first, then "No project".
        assert_eq!(&titles[..2], ["kiln", "No project"], "{titles:?}");
    });
    // ⌥⌘N is the chooser's own shortcut for it, and works anywhere.
    step_in(cx, window, &|window, cx| {
        window.press("secondary-alt-n", cx)
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("command-palette").is_none());
        let draft = workspace
            .read(cx)
            .state()
            .new_thread_draft()
            .cloned()
            .unwrap();
        assert_eq!(draft.project_id, None);
        assert_eq!(draft.environment_id.as_str(), "env-local");
        // No project to build in, and nowhere else to go from here.
        assert!(window.try_find("draft-no-project").is_none());
        assert!(window.try_find("draft-heading").is_some());
    });
    assert!(
        commands
            .borrow()
            .iter()
            .all(|c| !matches!(c, Command::LoadRefs { .. })),
        "the scratch folder has no refs to list"
    );
}

#[gpui_kit::test]
fn or_start_without_a_project_switches_the_draft_to_no_project(cx: &mut TestAppContext) {
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::EnvironmentUpserted(machine(
        "env-local",
        "This Mac",
        Some("/Users/me/.kiln/scratch"),
    )))
    .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.press("secondary-shift-n", cx);
        window.render_frame(cx);
        window.click("draft-no-project", cx);
        window.render_frame(cx);
        let draft = workspace
            .read(cx)
            .state()
            .new_thread_draft()
            .cloned()
            .unwrap();
        assert_eq!(draft.project_id, None);
    });
}

// ---- the thread list --------------------------------------------------------------------------

#[gpui_kit::test]
fn the_list_layout_is_a_setting_that_is_saved_with_the_preferences(cx: &mut TestAppContext) {
    use kiln_app::model::{Preferences, SidebarListMode};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ui-preferences.json");
    let (window, workspace, _) = open(cx);
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |ws, cx| {
            ws.set_preferences_file(path.clone(), window, cx)
        });
        window.render_frame(cx);
        // Merged: one list, each row saying its project and machine; no group headers.
        assert!(window.try_find("thread-subtitle-t-sidebar").is_some());
        assert!(window.try_find("env-env-local").is_none());
        assert!(window.try_find("project-p-kiln").is_none());

        window.click("open-settings", cx);
        window.render_frame(cx);
        window.click("list-mode-byMachine", cx);
        window.render_frame(cx);
        assert!(window.try_find("env-env-local").is_some());
        assert!(window.try_find("env-env-devbox").is_some());
        assert!(
            window.try_find("project-p-kiln").is_none(),
            "projects are merged inside a machine"
        );

        window.click("list-mode-byProject", cx);
        window.render_frame(cx);
        assert!(window.try_find("project-p-kiln").is_some());
        assert!(window.try_find("env-env-local").is_none());
    })
    .unwrap();
    assert_eq!(
        Preferences::load(&path).sidebar_mode,
        SidebarListMode::ByProject
    );
}

#[gpui_kit::test]
fn working_and_settled_are_collapsed_shelves_under_the_list_that_open_on_a_click(
    cx: &mut TestAppContext,
) {
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    let edit =
        |cx: &mut TestAppContext, id: &str, f: &dyn Fn(&mut kiln_app::model::ThreadShell)| {
            let mut shell = workspace.read_with(cx, |ws, _| {
                ws.state().thread(&ThreadId::new(id)).unwrap().clone()
            });
            f(&mut shell);
            tx.try_send(Update::ThreadUpserted(shell)).unwrap();
            cx.run_until_parked();
        };
    // `t-relay` starts a run and `t-long` is put away.
    edit(cx, "t-relay", &|t| {
        t.session = Some(kiln_app::model::SessionStatus::Running)
    });
    edit(cx, "t-long", &|t| {
        t.activity.settled = true;
        t.activity.settled_at = Some(Utc::now());
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        // Both shelves are closed: only their headers show, not the threads.
        assert!(window.try_find("working-header").is_some());
        assert!(window.try_find("settled-header").is_some());
        assert!(window.try_find("thread-t-relay").is_none());
        assert!(window.try_find("thread-t-long").is_none());
        {
            let state = workspace.read(cx).state();
            let list = state.sidebar_list();
            // The demo has one of each already (`t-bench`, `t-rename`).
            assert_eq!((list.working.count, list.settled.count), (2, 2));
        }

        window.click("working-header", cx);
        window.render_frame(cx);
        assert!(window.try_find("thread-t-relay").is_some());
        assert!(window.try_find("thread-t-long").is_none());
        window.click("settled-header", cx);
        window.render_frame(cx);
        assert!(window.try_find("thread-t-long").is_some());
        window.click("working-header", cx);
        window.render_frame(cx);
        assert!(window.try_find("thread-t-relay").is_none());
    });
}

#[gpui_kit::test]
fn a_run_that_finishes_unseen_moves_its_thread_to_the_top_with_done_until_it_is_opened(
    cx: &mut TestAppContext,
) {
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    // `t-long` finishes a run while `t-sidebar` is the open thread.
    let mut shell = workspace.read_with(cx, |ws, _| {
        ws.state().thread(&ThreadId::new("t-long")).unwrap().clone()
    });
    let now = Utc::now();
    shell.session = Some(kiln_app::model::SessionStatus::Ready);
    shell.activity.run_requested_at = Some(now - chrono::Duration::minutes(5));
    shell.activity.run_completed_at = Some(now);
    shell.activity.last_visited_at = Some(now - chrono::Duration::minutes(6));
    tx.try_send(Update::ThreadUpserted(shell)).unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("done-t-long").is_some());
        let first = workspace.read(cx).state().sidebar_list().groups[0].rows[0]
            .thread
            .id
            .clone();
        assert_eq!(first, ThreadId::new("t-long"), "on top of the list");

        // Opening it reads it: the tag goes and the server is told.
        window.click("thread-t-long", cx);
        window.render_frame(cx);
        assert!(window.try_find("done-t-long").is_none());
    });
    let visits: Vec<_> = VISITS.with(|v| {
        v.borrow()
            .iter()
            .filter_map(|c| match c {
                Command::VisitThread {
                    thread_id, opened, ..
                } => Some((thread_id.clone(), *opened)),
                _ => None,
            })
            .collect()
    });
    assert!(
        visits.contains(&(ThreadId::new("t-long"), true)),
        "{visits:?}"
    );
}

// ---- UI7: composer width, repositories across machines, branch search, kept drafts -----------

/// The demo's `p-kiln` (this computer) and `p-api` (devbox) as two checkouts of one repository.
fn one_repository_on_two_machines(tx: &async_channel::Sender<Update>) {
    let mut world = demo_snapshot(Utc::now());
    for project in &mut world.projects {
        if project.id.as_str() == "p-kiln" || project.id.as_str() == "p-api" {
            project.repository_key = Some("github.com/acme/kiln".into());
            project.repository_at_root = true;
        }
    }
    tx.try_send(Update::Snapshot(world)).unwrap();
}

fn width_of(window: &gpui_kit::Window, id: &'static str) -> f32 {
    f32::from(window.find(id).bounds().size.width)
}

#[gpui_kit::test]
fn the_composer_fills_the_page_up_to_its_maximum_on_the_new_thread_page_and_in_a_thread(
    cx: &mut TestAppContext,
) {
    let (window, _, _) = open(cx);
    let in_thread = std::cell::Cell::new(0.);
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        in_thread.set(width_of(window, "composer-card"));
    });
    // The window is 1200 wide with a sidebar: the card is at its 736 maximum, not a sliver.
    assert!(
        in_thread.get() >= 700.,
        "thread composer: {}",
        in_thread.get()
    );

    step_in(cx, window, &|window, cx| {
        window.press("secondary-shift-n", cx);
        window.render_frame(cx);
        assert!(window.try_find("new-thread-page").is_some());
        let on_draft = width_of(window, "composer-card");
        assert!(on_draft >= 700., "draft composer: {on_draft}");
        assert_eq!(on_draft, in_thread.get(), "the same composer on both pages");
    });
}

#[gpui_kit::test]
fn the_composer_shrinks_with_a_narrow_window_instead_of_overflowing(cx: &mut TestAppContext) {
    let (window, _, _, _, _) = open_sized(cx, size(px(700.), px(800.)));
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.press("secondary-shift-n", cx);
        window.render_frame(cx);
        let card = window.find("composer-card").bounds();
        assert!(card.size.width > px(300.), "{:?}", card.size);
        assert!(card.size.width < px(736.), "{:?}", card.size);
        assert!(card.right() <= px(700.), "inside the window: {card:?}");
    });
}

#[gpui_kit::test]
fn a_repository_on_two_machines_is_one_chooser_row_and_the_machine_picker_lists_both(
    cx: &mut TestAppContext,
) {
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    one_repository_on_two_machines(&tx);
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.press("secondary-n", cx);
        window.render_frame(cx);
        assert_eq!(
            workspace.read(cx).palette_titles(cx),
            ["kiln", "t3code"],
            "api-server is the same repository as kiln"
        );
    });
    step_in(cx, window, &|window, cx| window.press("secondary-1", cx));
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        let machines = workspace.read(cx).state().draft_machines();
        let rows: Vec<_> = machines
            .iter()
            .map(|m| (m.label.as_str(), m.path.as_deref().unwrap_or("")))
            .collect();
        assert_eq!(
            rows,
            [
                ("This Mac", "~/projects/kiln"),
                ("devbox", "/srv/api-server")
            ]
        );
    });
}

fn refs_page(from: usize, count: usize, next: Option<u64>, total: u64) -> kiln_app::model::RefList {
    kiln_app::model::RefList {
        is_repo: true,
        has_primary_remote: true,
        refs: (from..from + count)
            .map(|n| kiln_app::model::GitRef {
                name: if n == 0 {
                    "main".into()
                } else {
                    format!("branch-{n:03}")
                },
                is_remote: false,
                current: n == 0,
                is_default: n == 0,
                worktree_path: None,
            })
            .collect(),
        next_cursor: next,
        total_count: total,
    }
}

#[gpui_kit::test]
fn the_base_branch_picker_searches_and_pages_through_a_large_repository(cx: &mut TestAppContext) {
    use kiln_app::model::{EnvironmentId, Project};
    let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    // A project that starts new threads in a worktree, so the base-branch picker is up.
    let mut world = demo_snapshot(Utc::now());
    for project in &mut world.projects {
        if project.id.as_str() == "p-kiln" {
            *project = Project {
                default_workspace: Some(kiln_app::model::DefaultWorkspace::Worktree),
                ..project.clone()
            };
        }
    }
    tx.try_send(Update::Snapshot(world)).unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.press("secondary-shift-n", cx);
        window.render_frame(cx);
    });
    let refs_for = |query: &str, cursor: u64, list: kiln_app::model::RefList| Update::RefsLoaded {
        environment_id: EnvironmentId::new("env-local"),
        cwd: "~/projects/kiln".into(),
        query: query.to_owned(),
        cursor,
        result: Ok(list),
    };
    tx.try_send(refs_for("", 0, refs_page(0, 100, Some(100), 250)))
        .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("branch-picker").is_none());
        window.click("draft-branch", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("branch-picker").is_some(),
            "the branch button opens the picker"
        );
        assert!(!window.find_all("branch-row-99").is_empty());
        assert!(
            window.find_all("branch-row-100").is_empty(),
            "the first page only"
        );
    });

    // Scrolling to the end of the list asks for the next page (and there is a row for it too).
    step_in(cx, window, &|window, cx| {
        assert!(!window.find_all("branch-load-more").is_empty());
        window.scroll(
            "branch-list",
            gpui_kit::ScrollDelta::Pixels(Point {
                x: px(0.),
                y: px(-5000.),
            }),
            cx,
        );
        window.render_frame(cx);
        window.render_frame(cx);
    });
    cx.run_until_parked();
    assert!(
        commands.borrow().iter().any(|c| matches!(
            c,
            Command::LoadRefs { query, cursor: 100, .. } if query.is_empty()
        )),
        "{:?}",
        commands.borrow().last()
    );
    tx.try_send(refs_for("", 100, refs_page(100, 100, Some(200), 250)))
        .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(
            !window.find_all("branch-row-199").is_empty(),
            "both pages are listed"
        );
    });

    // Typing searches on the machine rather than in what is loaded.
    step_in(cx, window, &|window, cx| window.input("branch-24", cx));
    assert!(
        commands.borrow().iter().any(|c| matches!(
            c,
            Command::LoadRefs { query, cursor: 0, .. } if query == "branch-24"
        )),
        "{:?}",
        commands.borrow().last()
    );
    let mut found = refs_page(240, 10, None, 10);
    found.refs.reverse();
    tx.try_send(refs_for("branch-24", 0, found)).unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(!window.find_all("branch-row-9").is_empty());
        assert!(
            window.find_all("branch-row-10").is_empty(),
            "only the matches"
        );
        window.click("branch-row-0", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("branch-picker").is_none(),
            "picking closes it"
        );
        let draft = workspace
            .read(cx)
            .state()
            .new_thread_draft()
            .cloned()
            .unwrap();
        assert_eq!(draft.base_branch.as_deref(), Some("branch-249"));
        // Closing the picker went back to the project's own list.
        assert_eq!(draft.branch_search, None, "the search is cleared");
    });
}

#[gpui_kit::test]
fn an_unsent_draft_is_still_there_after_visiting_another_thread(cx: &mut TestAppContext) {
    let (window, workspace, _) = open(cx);
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.press("secondary-shift-n", cx);
        window.render_frame(cx);
        workspace
            .read(cx)
            .composer_focus_handle(cx)
            .focus(window, cx);
        window.input("a half-written idea", cx);
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        // Any thread will do: the draft was started from t-sidebar's project, which is where
        // ⇧⌘N goes again from t-sidebar.
        window.click("thread-t-sidebar", cx);
        window.render_frame(cx);
        assert!(window.try_find("new-thread-page").is_none());
        assert_eq!(
            workspace.read(cx).composer_value(cx),
            "",
            "the thread's own composer"
        );
        // Back to the same project: the message is where it was left.
        window.press("secondary-shift-n", cx);
        window.render_frame(cx);
        assert!(window.try_find("new-thread-page").is_some());
        assert_eq!(workspace.read(cx).composer_value(cx), "a half-written idea");
    });
}

// ---- file viewer ------------------------------------------------------------------------------

mod files {
    use super::*;
    use gpui_kit::MouseButton;
    use gpui_kit::test::ClickOptions;
    use kiln_app::model::{EntryKind, FileBody, FileEntry, PanelView, WorkspaceRoot};

    fn entry(path: &str, kind: EntryKind) -> FileEntry {
        FileEntry {
            path: path.into(),
            kind,
            ignored: false,
        }
    }

    fn root(workspace: &Entity<Workspace>, cx: &mut gpui_kit::App) -> WorkspaceRoot {
        workspace.read(cx).state().selected_file_root().unwrap()
    }

    fn listed(root: &WorkspaceRoot, directory: &str, entries: Vec<FileEntry>) -> Update {
        Update::DirectoryListed {
            environment_id: root.environment_id.clone(),
            cwd: root.cwd.clone(),
            directory: directory.into(),
            result: Ok(entries),
        }
    }

    fn read(root: &WorkspaceRoot, path: &str, contents: &str) -> Update {
        Update::FileRead {
            environment_id: root.environment_id.clone(),
            cwd: root.cwd.clone(),
            path: path.into(),
            result: Ok(FileBody::Text {
                contents: contents.into(),
                byte_length: contents.len() as u64,
                truncated: false,
            }),
        }
    }

    #[gpui_kit::test]
    fn cmd_p_opens_a_nested_file_from_the_current_checkout(cx: &mut TestAppContext) {
        let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
        let checkout = cx
            .update_window(window.into(), |_, window, cx| {
                window.render_frame(cx);
                window.press("secondary-,", cx);
                window.render_frame(cx);
                assert!(workspace.read(cx).settings_open());
                window.press("secondary-p", cx);
                assert!(!workspace.read(cx).palette_open());
                window.press("escape", cx);
                window.render_frame(cx);
                window.press("secondary-p", cx);
                window.render_frame(cx);
                window.input("wid", cx);
                window.press("secondary-p", cx);
                window.input("get", cx);
                root(&workspace, cx)
            })
            .unwrap();
        assert!(checkout.cwd.ends_with("kiln/ui1"));
        let stale_request = commands
            .borrow()
            .iter()
            .find_map(|command| match command {
                Command::SearchPaletteFiles {
                    request_id, query, ..
                } if query.is_empty() => Some(*request_id),
                _ => None,
            })
            .expect("initial file listing");
        let typed_search_count = || {
            commands.borrow().iter().filter(|command| {
            matches!(command, Command::SearchPaletteFiles { query, .. } if !query.is_empty())
        }).count()
        };
        cx.run_until_parked();
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(89));
        cx.run_until_parked();
        assert_eq!(typed_search_count(), 0);
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(1));
        cx.run_until_parked();
        assert_eq!(typed_search_count(), 1);
        let request_id = commands
            .borrow()
            .iter()
            .find_map(|command| match command {
                Command::SearchPaletteFiles {
                    request_id,
                    root,
                    query,
                } if root == &checkout && query == "widget" => Some(*request_id),
                _ => None,
            })
            .expect("search in the current checkout");
        pushed
            .borrow()
            .as_ref()
            .unwrap()
            .try_send(Update::PaletteFilesSearched {
                request_id,
                result: Ok(vec![
                    entry("lib/widget", EntryKind::Directory),
                    entry("lib/widget.rs", EntryKind::File),
                ]),
            })
            .unwrap();
        pushed
            .borrow()
            .as_ref()
            .unwrap()
            .try_send(Update::PaletteFilesSearched {
                request_id: stale_request,
                result: Ok(vec![entry("stale.rs", EntryKind::File)]),
            })
            .unwrap();
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(workspace.read(cx).palette_titles(cx), ["widget.rs"]);
            window.press("enter", cx);
        })
        .unwrap();
        cx.run_until_parked();
        step_in(cx, window, &|_, cx| {
            let workspace = workspace.read(cx);
            assert!(!workspace.palette_open());
            assert_eq!(
                workspace.state().active_file().unwrap().path,
                "lib/widget.rs"
            );
        });
        assert!(commands.borrow().iter().any(|command| matches!(command,
            Command::ReadFile { environment_id, cwd, path }
                if environment_id == &checkout.environment_id && cwd == &checkout.cwd
                    && path == "lib/widget.rs"
        )));
    }

    #[gpui_kit::test]
    fn a_tree_row_adds_its_path_to_the_chat_from_its_context_menu(cx: &mut TestAppContext) {
        let (window, workspace, _, _, pushed) = open_with_hooks(cx);
        let tx = pushed.borrow().clone().unwrap();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("secondary-shift-e", cx);
        })
        .unwrap();
        let root = cx
            .update_window(window.into(), |_, _, cx| root(&workspace, cx))
            .unwrap();
        tx.try_send(listed(
            &root,
            "",
            vec![
                entry("My Notes (1).md", EntryKind::File),
                entry("src", EntryKind::Directory),
            ],
        ))
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.right_click("tree-row-src", cx);
        })
        .unwrap();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            click_workspace_menu_item(window, "Add to chat", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.right_click("tree-row-My Notes (1).md", cx);
        })
        .unwrap();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            click_workspace_menu_item(window, "Add to chat", cx);
            window.render_frame(cx);
            let ws = workspace.read(cx);
            assert_eq!(
                ws.composer_value(cx),
                "[src](./src) [My Notes (1).md](My%20Notes%20%281%29.md) "
            );
            assert_eq!(ws.composer_chips(cx), ["src", "My Notes (1).md"]);
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn the_files_panel_lists_lazily_and_a_click_opens_a_tab(cx: &mut TestAppContext) {
        let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
        let tx = pushed.borrow().clone().unwrap();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("tree-row-src").is_none());
            assert!(window.try_find("right-panel").is_none());
            window.press("secondary-shift-e", cx);
            assert!(workspace.read(cx).right_panel_open());
            assert_eq!(workspace.read(cx).right_panel_view(), PanelView::Files);
        })
        .unwrap();
        // The thread's worktree is listed on its own machine, nothing else yet.
        let root = cx
            .update_window(window.into(), |_, _, cx| root(&workspace, cx))
            .unwrap();
        assert!(root.cwd.ends_with("kiln/ui1"), "{root:?}");
        assert_eq!(
            commands.borrow().clone(),
            vec![Command::ListDirectory {
                environment_id: root.environment_id.clone(),
                cwd: root.cwd.clone(),
                directory: String::new(),
            }]
        );
        commands.borrow_mut().clear();

        tx.try_send(listed(
            &root,
            "",
            vec![
                entry("README.md", EntryKind::File),
                entry("src", EntryKind::Directory),
            ],
        ))
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("tree-row-src").is_some());
            // Opening a folder asks for its entries, once.
            window.click("tree-row-src", cx);
        })
        .unwrap();
        assert!(matches!(
            commands.borrow().as_slice(),
            [Command::ListDirectory { directory, .. }] if directory == "src"
        ));
        commands.borrow_mut().clear();

        // No tab bar until a file is open; then the chat tab comes first.
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("file-tabs").is_none());
            window.click("tree-row-README.md", cx);
            window.render_frame(cx);
            assert!(window.try_find("file-tabs").is_some());
            assert!(window.try_find("chat-tab").is_some());
            assert!(window.try_find("file-tab-README.md").is_some());
            assert!(window.try_find("file-loading").is_some());
        })
        .unwrap();
        assert!(matches!(
            commands.borrow().as_slice(),
            [Command::ReadFile { path, .. }] if path == "README.md"
        ));
    }

    #[gpui_kit::test]
    fn markdown_renders_with_a_source_toggle_and_code_shows_in_an_editor(cx: &mut TestAppContext) {
        let (window, workspace, _, _, pushed) = open_with_hooks(cx);
        let tx = pushed.borrow().clone().unwrap();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            workspace.update(cx, |ws, cx| {
                ws.open_file("README.md", cx);
                ws.open_file("src/main.rs", cx);
            });
        })
        .unwrap();
        let root = cx
            .update_window(window.into(), |_, _, cx| root(&workspace, cx))
            .unwrap();
        tx.try_send(read(&root, "README.md", "# Title\n\nSome *text*.\n"))
            .unwrap();
        tx.try_send(read(&root, "src/main.rs", "fn main() {}\n"))
            .unwrap();
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            // main.rs is up: a read-only editor, no markdown toggle.
            assert!(window.try_find("file-editor").is_some());
            assert!(window.try_find("file-mode-source").is_none());
            window.click("file-tab-README.md", cx);
            window.render_frame(cx);
            assert!(window.try_find("markdown-preview").is_some());
            assert!(window.try_find("file-editor").is_none());
            window.click("file-mode-source", cx);
            window.render_frame(cx);
            assert!(window.try_find("markdown-preview").is_none());
            assert!(window.try_find("file-editor").is_some());
            window.click("file-mode-preview", cx);
            window.render_frame(cx);
            assert!(window.try_find("markdown-preview").is_some());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn contextual_find_searches_a_markdown_file_from_its_preview(cx: &mut TestAppContext) {
        let (window, workspace, _, _, pushed) = open_with_hooks(cx);
        let checkout = cx
            .update_window(window.into(), |_, window, cx| {
                window.render_frame(cx);
                workspace.update(cx, |ws, cx| ws.open_file("README.md", cx));
                root(&workspace, cx)
            })
            .unwrap();
        pushed
            .borrow()
            .as_ref()
            .unwrap()
            .try_send(read(&checkout, "README.md", "# Title\n\nSome text.\n"))
            .unwrap();
        cx.run_until_parked();
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("markdown-preview").is_some());
            window.press("secondary-f", cx);
            window.render_frame(cx);
            assert!(window.try_find("file-editor").is_some());
            assert!(window.try_find("case-insensitive").is_some());
            assert!(window.try_find("thread-find").is_none());
            window.press("escape", cx);
            window.render_frame(cx);
            assert!(window.try_find("case-insensitive").is_none());
            window.press("secondary-f", cx);
            window.render_frame(cx);
            assert!(window.try_find("case-insensitive").is_some());
        });
    }

    #[gpui_kit::test]
    fn binary_and_missing_files_get_placeholders(cx: &mut TestAppContext) {
        let (window, workspace, _, _, pushed) = open_with_hooks(cx);
        let tx = pushed.borrow().clone().unwrap();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            workspace.update(cx, |ws, cx| {
                ws.open_file("a.bin", cx);
            });
        })
        .unwrap();
        let root = cx
            .update_window(window.into(), |_, _, cx| root(&workspace, cx))
            .unwrap();
        tx.try_send(Update::FileRead {
            environment_id: root.environment_id.clone(),
            cwd: root.cwd.clone(),
            path: "a.bin".into(),
            result: Ok(FileBody::Binary {
                byte_length: Some(2048),
            }),
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("binary-file").is_some());
            workspace.update(cx, |ws, cx| {
                ws.open_file("gone.rs", cx);
            });
        })
        .unwrap();
        tx.try_send(Update::FileRead {
            environment_id: root.environment_id.clone(),
            cwd: root.cwd.clone(),
            path: "gone.rs".into(),
            result: Err("no such file".into()),
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("file-error").is_some());
            assert!(window.try_find("retry-file").is_some());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn tabs_close_by_button_middle_click_and_the_shortcut(cx: &mut TestAppContext) {
        let (window, workspace, commands, _, _) = open_with_hooks(cx);
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            workspace.update(cx, |ws, cx| {
                for p in ["a.rs", "b.rs", "c.rs", "d.rs"] {
                    ws.open_file(p, cx);
                }
            });
            window.render_frame(cx);
            let open = |cx: &mut gpui_kit::App| workspace.read(cx).state().file_tabs().len();
            assert_eq!(open(cx), 5);

            window.click("close-file-tab-d.rs", cx);
            window.render_frame(cx);
            assert_eq!(open(cx), 4);

            window.click_with_options(
                "file-tab-c.rs",
                ClickOptions::new().with_button(MouseButton::Middle),
                cx,
            );
            window.render_frame(cx);
            assert_eq!(open(cx), 3);
            // The tab to its left is up.
            let active = workspace.read(cx).state().active_file().cloned();
            assert_eq!(active.map(|f| f.path), Some("b.rs".into()));

            // ⌘W closes the tab that is up, and does nothing on the chat.
            window.press("secondary-w", cx);
            window.render_frame(cx);
            assert_eq!(open(cx), 2);
            window.click("chat-tab", cx);
            window.render_frame(cx);
            window.press("secondary-w", cx);
            assert_eq!(open(cx), 2);
            // Back to the chat tab: the transcript and composer are on screen again.
            assert!(window.try_find("file-view").is_none());
        })
        .unwrap();
        assert!(
            commands
                .borrow()
                .iter()
                .all(|c| matches!(c, Command::ReadFile { .. }))
        );
    }

    #[gpui_kit::test]
    fn each_thread_keeps_its_own_tabs(cx: &mut TestAppContext) {
        let (window, workspace, _, _, _) = open_with_hooks(cx);
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            workspace.update(cx, |ws, cx| ws.open_file("a.rs", cx));
            window.render_frame(cx);
            assert!(window.try_find("file-tab-a.rs").is_some());
            window.click("thread-t-relay", cx);
            window.render_frame(cx);
            assert!(window.try_find("file-tabs").is_none());
            window.click("thread-t-sidebar", cx);
            window.render_frame(cx);
            assert!(window.try_find("file-tab-a.rs").is_some());
            assert!(window.try_find("file-view").is_some(), "still the file up");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn the_right_panel_has_changes_and_files_views_and_the_sidebar_has_no_tree(
        cx: &mut TestAppContext,
    ) {
        let (window, workspace, commands, _, _) = open_with_hooks(cx);
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            // The sidebar is only the thread list: no Threads | Files switch, no tree.
            assert!(window.try_find("sidebar-panel-files").is_none());
            assert!(window.try_find("sidebar-panel-threads").is_none());
            assert!(window.try_find("thread-t-sidebar").is_some());
            assert!(!workspace.read(cx).right_panel_open());

            // The header button opens the panel on the changes, its default view.
            window.click("toggle-right-panel", cx);
            window.render_frame(cx);
            assert!(window.try_find("right-panel").is_some());
            assert_eq!(workspace.read(cx).right_panel_view(), PanelView::Changes);
            assert!(window.try_find("right-panel-changes").is_some());
            assert!(window.try_find("right-panel-files").is_some());
            assert!(window.try_find("file-tree-list").is_none());
            assert!(
                commands
                    .borrow()
                    .iter()
                    .all(|c| !matches!(c, Command::ListDirectory { .. })),
                "the tree is not listed until it is shown"
            );

            // The Files tab switches the view in place and lists the folder.
            window.click("right-panel-files", cx);
            window.render_frame(cx);
            assert_eq!(workspace.read(cx).right_panel_view(), PanelView::Files);
            assert!(window.try_find("file-tree-list").is_some());
            assert!(window.try_find("file-tree-root").is_some());
            assert!(commands.borrow().iter().any(
                |c| matches!(c, Command::ListDirectory { directory, .. } if directory.is_empty())
            ));

            // Closing and opening again returns to the files, the view last chosen.
            window.click("right-panel-close", cx);
            window.render_frame(cx);
            assert!(window.try_find("right-panel").is_none());
            window.click("toggle-right-panel", cx);
            window.render_frame(cx);
            assert!(window.try_find("file-tree-list").is_some());

            // ⌘D goes to the changes from the files; again, it closes; ⇧⌘E opens the files.
            window.press("secondary-d", cx);
            window.render_frame(cx);
            assert_eq!(workspace.read(cx).right_panel_view(), PanelView::Changes);
            assert!(workspace.read(cx).right_panel_open());
            window.press("secondary-d", cx);
            assert!(!workspace.read(cx).right_panel_open());
            window.press("secondary-shift-e", cx);
            assert!(workspace.read(cx).right_panel_open());
            assert_eq!(workspace.read(cx).right_panel_view(), PanelView::Files);
            window.press("secondary-shift-e", cx);
            assert!(!workspace.read(cx).right_panel_open());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn the_tree_follows_the_selected_thread_in_the_right_panel(cx: &mut TestAppContext) {
        let (window, workspace, commands, _, _) = open_with_hooks(cx);
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            workspace.update(cx, |ws, cx| ws.show_right_panel(PanelView::Files, cx));
            window.render_frame(cx);
            commands.borrow_mut().clear();
            window.click("thread-t-relay", cx);
            window.render_frame(cx);
            let root = root(&workspace, cx);
            assert!(
                commands.borrow().iter().any(|c| matches!(
                    c,
                    Command::ListDirectory { cwd, directory, .. }
                        if *cwd == root.cwd && directory.is_empty()
                )),
                "the new thread's folder is listed: {:?} for {root:?}",
                commands.borrow()
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn a_files_header_in_the_diff_opens_it_in_a_tab(cx: &mut TestAppContext) {
        use kiln_app::model::diff::DiffScope;
        let (window, workspace, _, _, pushed) = open_with_hooks(cx);
        let tx = pushed.borrow().clone().unwrap();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press("secondary-d", cx);
        })
        .unwrap();
        tx.try_send(Update::DiffLoaded {
            thread_id: ThreadId::new("t-sidebar"),
            scope: DiffScope::FullThread,
            result: Ok(kiln_app::demo::DEMO_DIFF.to_owned()),
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(gpui_kit::ElementId::named_usize("diff-open-file", 0), cx);
            window.render_frame(cx);
            let opened = workspace.read(cx).state().active_file().cloned();
            assert_eq!(
                opened.map(|f| f.path),
                Some("crates/kiln-app/src/ui/sidebar.rs".into())
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn revealing_a_file_shows_the_files_list_with_its_folders_open(cx: &mut TestAppContext) {
        let (window, workspace, commands, _, _) = open_with_hooks(cx);
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            workspace.update(cx, |ws, cx| ws.open_file("src/ui/a.rs", cx));
            window.render_frame(cx);
            commands.borrow_mut().clear();
            window.click("reveal-file", cx);
            window.render_frame(cx);
            assert!(workspace.read(cx).right_panel_open());
            assert_eq!(workspace.read(cx).right_panel_view(), PanelView::Files);
        })
        .unwrap();
        let dirs: Vec<String> = commands
            .borrow()
            .iter()
            .filter_map(|c| match c {
                Command::ListDirectory { directory, .. } => Some(directory.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(dirs, ["", "src", "src/ui"]);
    }
}

// ---- GH1: pull requests ------------------------------------------------------------------------

#[gpui_kit::test]
fn a_thread_with_a_pull_request_shows_its_badge_and_a_header_chip(cx: &mut TestAppContext) {
    let (window, workspace, _) = open(cx);
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        // The demo's open thread has an open pull request; one without has no badge.
        assert!(window.try_find("pull-request-t-sidebar").is_some());
        assert!(window.try_find("pull-request-t-relay").is_none());
        assert!(
            window.try_find("thread-pull-request").is_some(),
            "the header names it"
        );
        assert_eq!(
            workspace.read(cx).state().selected(),
            Some(&ThreadId::new("t-sidebar"))
        );
        // Another thread has no chip.
        window.click("thread-t-relay", cx);
        window.render_frame(cx);
        assert!(window.try_find("thread-pull-request").is_none());
    });
}

/// PRW1: the thread menu's Pull requests submenu starts and stops a watch, and the header chip
/// says so. The menu items and the chip are found by accessible name; the chip is a button whose
/// accessible Click is its `on_click`. (The headless test platform builds no AccessKit tree.)
#[gpui_kit::test]
fn watching_a_pull_request_from_the_thread_menu_shows_on_the_header_chip(cx: &mut TestAppContext) {
    use gpui_kit::test::TestQueryExt as _;
    let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    // The server's answer: the link's watch is on, then off.
    let set_watching = |cx: &mut TestAppContext, watching: bool| {
        let mut shell = workspace.read_with(cx, |ws, _| {
            ws.state()
                .thread(&ThreadId::new("t-sidebar"))
                .unwrap()
                .clone()
        });
        shell.pull_requests.links[0].watching = watching;
        tx.try_send(Update::ThreadUpserted(shell)).unwrap();
        cx.run_until_parked();
    };
    let pull_request_submenu = |window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
        use gpui_kit::test::TestEventExt as _;
        let submenu = window.find_by_label("Pull requests").bounds().center();
        window.pointer_move(submenu, None, cx);
        window.render_frame(cx);
    };
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        let chip = window.find_by_label("PR #482 · Open, open in browser");
        assert_eq!(chip.role(), Some(gpui::Role::Button));
        window.right_click("thread-t-sidebar", cx);
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        pull_request_submenu(window, cx);
        assert!(window.try_find_by_label("Stop watching #482").is_none());
        commands.borrow_mut().clear();
        click_workspace_menu_item(window, "Watch #482 for changes", cx);
        window.render_frame(cx);
    });
    assert_eq!(
        commands
            .borrow()
            .iter()
            .filter(|c| matches!(c, Command::SetPullRequestWatching { .. }))
            .cloned()
            .collect::<Vec<_>>(),
        vec![Command::SetPullRequestWatching {
            thread_id: ThreadId::new("t-sidebar"),
            url: "https://github.com/pingdotgg/t3code/pull/482".into(),
            watching: true,
        }]
    );
    set_watching(cx, true);
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(
            window
                .try_find_by_label("PR #482 · Open, watching, open in browser")
                .is_some(),
            "the chip says the pull request is watched"
        );
        window.right_click("thread-t-sidebar", cx);
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        pull_request_submenu(window, cx);
        assert!(window.try_find_by_label("Watch #482 for changes").is_none());
        commands.borrow_mut().clear();
        click_workspace_menu_item(window, "Stop watching #482", cx);
        window.render_frame(cx);
    });
    assert!(commands.borrow().iter().any(|c| matches!(
        c,
        Command::SetPullRequestWatching {
            watching: false,
            ..
        }
    )));
    set_watching(cx, false);
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(
            window
                .try_find_by_label("PR #482 · Open, open in browser")
                .is_some()
        );
    });
}

#[gpui_kit::test]
fn the_badge_follows_the_pull_request_and_clicking_it_does_not_select_the_row(
    cx: &mut TestAppContext,
) {
    use kiln_app::model::{
        BadgeKind, PullRequestBadge, PullRequestRef, PullRequestState, ThreadPullRequests,
    };
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    let mut shell = workspace.read_with(cx, |ws, _| {
        ws.state()
            .thread(&ThreadId::new("t-relay"))
            .unwrap()
            .clone()
    });
    shell.pull_requests = ThreadPullRequests {
        links: vec![PullRequestRef {
            number: 12,
            host: "github.com".into(),
            repository: "acme/app".into(),
            url: "https://github.com/acme/app/pull/12".into(),
            title: Some("Add things".into()),
            state: Some(PullRequestState::Merged),
            watching: false,
            snapshot: None,
        }],
        current: Some(0),
        badge: Some(PullRequestBadge {
            state: PullRequestState::Merged,
            kind: BadgeKind::PullRequest { others: 0 },
        }),
        branch: None,
    };
    tx.try_send(Update::ThreadUpserted(shell)).unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("pull-request-t-relay").is_some());
        let before = workspace.read(cx).state().selected().cloned();
        window.click("pull-request-t-relay", cx);
        window.render_frame(cx);
        assert_eq!(
            workspace.read(cx).state().selected().cloned(),
            before,
            "the badge click is about the pull request, not the thread"
        );
    });
}

// ---- F6: linked issues ------------------------------------------------------------------------

#[gpui_kit::test]
fn a_thread_with_a_linked_issue_shows_its_badge_and_a_header_chip(cx: &mut TestAppContext) {
    use kiln_app::model::{IssueStatus, IssueTone};
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    cx.run_until_parked();
    // The state of the open thread's issue was asked for, through the backend.
    let asked: Vec<String> = ISSUE_READS.with(|reads| {
        reads
            .borrow()
            .iter()
            .filter_map(|c| match c {
                Command::LoadIssue { link, .. } => Some(link.key.clone()),
                _ => None,
            })
            .collect()
    });
    assert!(asked.contains(&"481".to_owned()), "{asked:?}");
    let id = workspace.read_with(cx, |ws, _| {
        ws.state()
            .thread(&ThreadId::new("t-sidebar"))
            .unwrap()
            .issues
            .links[0]
            .id
            .clone()
    });
    pushed
        .borrow()
        .clone()
        .unwrap()
        .try_send(Update::IssueLoaded {
            id,
            result: Ok(IssueStatus {
                state: "Open".into(),
                tone: IssueTone::Open,
                title: "Sidebar rows lose their unread dot".into(),
                author: Some("sam".into()),
                comment_count: 2,
                created_at: "2026-11-30T14:43:12Z".into(),
                scope: "pingdotgg/t3code".into(),
            }),
        })
        .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        // The demo's open thread links an issue; one without has neither.
        assert!(window.try_find("issue-t-sidebar").is_some());
        assert!(window.try_find("issue-t-relay").is_none());
        assert!(
            window.try_find("thread-issue").is_some(),
            "the header names it"
        );
        let state = workspace.read(cx).state();
        let thread = state.thread(&ThreadId::new("t-sidebar")).unwrap();
        assert_eq!(
            state.thread_issue_status(thread).map(|s| s.state.clone()),
            Some("Open".to_owned())
        );
        window.click("thread-t-relay", cx);
        window.render_frame(cx);
        assert!(window.try_find("thread-issue").is_none());
    });
}

#[gpui_kit::test]
fn clicking_the_issue_badge_does_not_select_the_row(cx: &mut TestAppContext) {
    let (window, workspace, _) = open(cx);
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click("thread-t-relay", cx);
        window.render_frame(cx);
        let before = workspace.read(cx).state().selected().cloned();
        // The diff thread links two issues: one badge, counting them, on a row not selected.
        assert!(window.try_find("issue-t-diff").is_some());
        window.click("issue-t-diff", cx);
        window.render_frame(cx);
        assert_eq!(workspace.read(cx).state().selected().cloned(), before);
    });
}

// ---- tasks and subagents -----------------------------------------------------------------

#[gpui_kit::test]
fn delegated_children_are_not_in_the_thread_list(cx: &mut TestAppContext) {
    let (window, _workspace, _) = open(cx);
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("thread-t-sidebar").is_some());
        for child in [
            "t-task-layout",
            "t-task-tests",
            "t-task-composer",
            "t-task-nested",
        ] {
            assert!(
                window
                    .try_find(gpui_kit::SharedString::from(format!("thread-{child}")))
                    .is_none(),
                "{child} is in the list"
            );
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn the_subagents_view_opens_a_grandchild_with_a_way_back_to_its_parent(cx: &mut TestAppContext) {
    use gpui_kit::test::TestQueryExt as _;
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    // The thread's projection also lists a native subagent, which has no thread to open.
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::TasksLoaded {
        thread_id: ThreadId::new("t-sidebar"),
        tasks: kiln_app::demo::demo_tasks(),
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("right-panel").is_none());
        // The header offers the Tasks view; the parent has no way back.
        assert!(window.try_find("back-to-parent").is_none());
        window.click("toggle-tasks", cx);
        window.render_frame(cx);
        assert!(window.try_find("right-panel").is_some());
        for task in [
            "t-task-layout",
            "t-task-tests",
            "t-task-composer",
            "native-explore",
        ] {
            assert!(
                window
                    .try_find(gpui_kit::SharedString::from(format!("task-{task}")))
                    .is_some(),
                "{task} is not listed"
            );
        }
        // Models go by the name in their server's list.
        for (id, name) in [
            ("thread-model", "Claude · Claude Opus 5.5"),
            ("task-model-native-explore", "Claude Opus 5.5"),
            // The build box is not connected, so there is no list to look in.
            ("task-model-remote-offline", "Claude Sonnet 5.5"),
        ] {
            assert_eq!(window.find(id).label(), Some(name), "{id}");
        }
        let list = window.find_all_by_label("Subagents");
        assert!(
            list.iter()
                .any(|entry| entry.role() == Some(gpui::Role::List))
        );
        let grandchild = window.find_by_label("Open Measure row heights at 3 widths, Running");
        assert_eq!(grandchild.role(), Some(gpui::Role::Button));
        assert!(window.try_find("task-children-t-task-layout").is_some());
        assert_eq!(
            window
                .find_by_label("4 working · 2 done · 1 failed · 7 subagents")
                .role(),
            Some(gpui::Role::Label),
        );
        let ancestor = window
            .try_find("task-avatar-t-task-layout")
            .unwrap()
            .bounds();
        let nested = window
            .try_find("task-avatar-t-task-nested")
            .unwrap()
            .bounds();
        assert_eq!(nested.origin.x - ancestor.origin.x, px(20.));
        assert!(nested.origin.y > ancestor.origin.y);

        window.click("task-t-task-nested", cx);
        window.render_frame(cx);
        assert_eq!(
            workspace.read(cx).state().selected(),
            Some(&ThreadId::new("t-task-nested"))
        );
        assert!(window.try_find("subagents-empty").is_some());
        assert!(window.try_find("back-to-parent").is_some());
        window.click("back-to-parent", cx);
        window.render_frame(cx);
        assert_eq!(
            workspace.read(cx).state().selected(),
            Some(&ThreadId::new("t-task-layout"))
        );
        assert!(window.try_find("back-to-parent").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn the_sidebar_badge_follows_the_shell_running_subagent_count(cx: &mut TestAppContext) {
    use gpui_kit::test::TestQueryExt as _;
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    let mut parent = workspace.read_with(cx, |workspace, _| {
        workspace
            .state()
            .thread(&ThreadId::new("t-sidebar"))
            .unwrap()
            .clone()
    });
    parent.activity.running_subagent_count = Some(2);
    tx.try_send(Update::ThreadUpserted(parent.clone())).unwrap();
    cx.run_until_parked();
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find_by_label("2 subagents running").role(),
            Some(gpui::Role::Label)
        );
    })
    .unwrap();

    parent.activity.running_subagent_count = Some(0);
    tx.try_send(Update::ThreadUpserted(parent)).unwrap();
    cx.run_until_parked();
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("running-subagents-t-sidebar").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_follow_up_keeps_the_child_threads_single_row(cx: &mut TestAppContext) {
    use kiln_app::model::{Task, TaskDetail, TaskStatus};
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    let row = |id: &str, status: TaskStatus, minutes: i64, prompt: &str| Task {
        id: id.into(),
        title: "HTML1: html preview".into(),
        child: Some(ThreadId::new("t-task-layout")),
        provider: None,
        instance_id: Some("claudeAgent".into()),
        model: Some("claude-sonnet-5-5".into()),
        model_label: None,
        status,
        native: false,
        machine: None,
        tree: Default::default(),
        depth: 0,
        child_count: 0,
        remote: None,
        started_at: Some(Utc::now() - chrono::Duration::minutes(minutes)),
        detail: Some(TaskDetail {
            prompt: prompt.into(),
            ..Default::default()
        }),
    };
    tx.try_send(Update::TasksLoaded {
        thread_id: ThreadId::new("t-sidebar"),
        tasks: vec![
            row("node-html", TaskStatus::Failed, 30, "Build HTML1"),
            row(
                "node-html-send",
                TaskStatus::Working,
                5,
                "Continue where you left off.\nThe limit has reset.",
            ),
        ],
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("toggle-tasks", cx);
        window.render_frame(cx);
        assert!(window.try_find("task-t-task-layout").is_some());
        assert!(window.try_find("task-node-html-send").is_none());
        assert!(window.try_find("task-node-html").is_none());

        window.click("task-t-task-layout", cx);
        window.render_frame(cx);
        assert_eq!(
            workspace.read(cx).state().selected(),
            Some(&ThreadId::new("t-task-layout"))
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_task_on_another_machine_opens_read_only_through_the_link_and_a_failed_read_says_why(
    cx: &mut TestAppContext,
) {
    let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::TasksLoaded {
        thread_id: ThreadId::new("t-sidebar"),
        tasks: kiln_app::demo::demo_tasks(),
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("toggle-tasks", cx);
        window.render_frame(cx);
        window.click("task-remote-bench", cx);
        window.render_frame(cx);
        // The task's thread is read over the link: no composer, a bar saying so, and the way
        // back to the thread that delegated it. The right panel has nothing for it.
        let selected = workspace.read(cx).state().selected().cloned().unwrap();
        assert!(workspace.read(cx).state().is_linked(&selected));
        // The backend is asked to read it through the machine that holds the link.
        assert!(commands.borrow().iter().any(|c| matches!(
            c,
            Command::OpenLinkedThread { environment_id, thread_id, .. }
                if environment_id == "env-devbox" && thread_id.as_str() == "far-bench"
        )));
        assert!(window.try_find("linked-read-only").is_some());
        assert!(window.try_find("send").is_none());
        assert!(window.try_find("right-panel").is_none());
        assert!(window.try_find("back-to-parent").is_some());
        // The sidebar keeps the delegating thread's row, and the task is not a row of its own.
        assert!(window.try_find("thread-t-sidebar").is_some());
        window.click("back-to-parent", cx);
        window.render_frame(cx);
        assert_eq!(
            workspace.read(cx).state().selected(),
            Some(&ThreadId::new("t-sidebar"))
        );
        assert!(window.try_find("linked-read-only").is_none());

        // A machine that does not answer: the reason, and a way to ask again.
        window.click("task-remote-offline", cx);
    })
    .unwrap();
    // The backend's answer arrives as an update: the machine does not answer.
    let offline = cx
        .update_window(window.into(), |_, _, cx| {
            workspace.read(cx).state().selected().cloned().unwrap()
        })
        .unwrap();
    tx.try_send(Update::LinkedRead {
        thread_id: offline,
        read: kiln_app::model::LinkedRead {
            error: Some(kiln_client::linked::ReadError {
                reason: kiln_client::linked::ReadFailure::Unreachable,
                label: Some("Build box".into()),
                message: "Build box did not answer.".into(),
            }),
            ..Default::default()
        },
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("linked-failure").is_some());
        assert!(window.try_find("linked-retry").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_native_subagent_opens_to_a_detail_pane_with_a_way_back(cx: &mut TestAppContext) {
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::TasksLoaded {
        thread_id: ThreadId::new("t-sidebar"),
        tasks: kiln_app::demo::demo_tasks(),
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("toggle-tasks", cx);
        window.render_frame(cx);
        window.click("task-native-explore", cx);
        window.render_frame(cx);
        // It has no thread to open: the pane shows what it was asked and what it reported.
        assert!(window.try_find("task-detail").is_some());
        assert!(window.try_find("task-detail-Prompt").is_some());
        assert!(window.try_find("task-detail-Result").is_some());
        assert_eq!(
            workspace.read(cx).state().selected(),
            Some(&ThreadId::new("t-sidebar"))
        );
        window.click("task-detail-back", cx);
        window.render_frame(cx);
        assert!(window.try_find("task-detail").is_none());
        assert!(window.try_find("task-native-explore").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn the_right_panel_switches_between_changes_and_tasks(cx: &mut TestAppContext) {
    let (window, workspace, _) = open(cx);
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press("secondary-d", cx);
        window.render_frame(cx);
        assert!(window.try_find("right-panel-tasks").is_some());
        window.click("right-panel-tasks", cx);
        window.render_frame(cx);
        assert!(window.try_find("task-t-task-layout").is_some());
        window.click("right-panel-changes", cx);
        window.render_frame(cx);
        assert!(window.try_find("task-t-task-layout").is_none());
        assert!(workspace.read(cx).right_panel_open());
    })
    .unwrap();
}

#[gpui_kit::test]
fn the_diff_shortcut_opens_changes_even_after_the_panel_was_left_on_tasks(cx: &mut TestAppContext) {
    let (window, _workspace, commands) = open(cx);
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("toggle-tasks", cx);
        window.render_frame(cx);
        window.click("right-panel-close", cx);
        window.render_frame(cx);
        assert!(window.try_find("right-panel").is_none());
        window.press("secondary-d", cx);
        window.render_frame(cx);
        assert!(window.try_find("right-panel").is_some());
        // Changes, not Tasks: no task rows, and the diff was asked for.
        assert!(window.try_find("task-t-task-layout").is_none());
    })
    .unwrap();
    assert!(
        commands
            .borrow()
            .iter()
            .any(|c| matches!(c, Command::LoadDiff { .. }))
    );
}

// ---- git actions in the thread header -----------------------------------------------------

mod git_header {
    use super::*;
    use kiln_app::model::{
        Cta, GitAction, GitActionResult, GitFile, GitNotice, GitPullRequest, GitStatus,
    };

    fn dirty_feature() -> GitStatus {
        GitStatus {
            is_repo: true,
            has_primary_remote: true,
            github: true,
            branch: Some("feature/x".into()),
            files: vec![
                GitFile {
                    path: "a.rs".into(),
                    insertions: 3,
                    deletions: 1,
                },
                GitFile {
                    path: "b.rs".into(),
                    insertions: 5,
                    deletions: 0,
                },
            ],
            has_upstream: true,
            ..GitStatus::default()
        }
    }

    fn load(cx: &mut TestAppContext, tx: &async_channel::Sender<Update>, status: GitStatus) {
        tx.try_send(Update::GitStatusLoaded {
            thread_id: ThreadId::new("t-sidebar"),
            result: Ok(status),
        })
        .unwrap();
        cx.run_until_parked();
    }

    fn run_actions(commands: &Rc<RefCell<Vec<Command>>>) -> Vec<Command> {
        commands
            .borrow()
            .iter()
            .filter(|c| matches!(c, Command::RunGitAction { .. }))
            .cloned()
            .collect()
    }

    #[gpui_kit::test]
    fn opening_a_thread_reads_its_git_status(cx: &mut TestAppContext) {
        let (window, _workspace, _commands) = open(cx);
        cx.update_window(window.into(), |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
        GIT_READS.with(|reads| {
            assert!(
                reads.borrow().iter().any(|c| matches!(
                    c,
                    Command::LoadGitStatus { thread_id, .. } if thread_id.as_str() == "t-sidebar"
                )),
                "{:?}",
                reads.borrow()
            )
        });
    }

    #[gpui_kit::test]
    fn the_header_has_no_git_control_until_the_folder_is_a_repository(cx: &mut TestAppContext) {
        let (window, _workspace, _commands, _, pushed) = open_with_hooks(cx);
        let tx = pushed.borrow().clone().unwrap();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("git-actions").is_none());
        })
        .unwrap();
        load(cx, &tx, GitStatus::default());
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("git-actions").is_none());
        })
        .unwrap();
        load(cx, &tx, dirty_feature());
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("git-actions").is_some());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn the_main_button_runs_the_whole_stack_for_changes_on_a_feature_branch(
        cx: &mut TestAppContext,
    ) {
        let (window, _workspace, commands, _, pushed) = open_with_hooks(cx);
        let tx = pushed.borrow().clone().unwrap();
        load(cx, &tx, dirty_feature());
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("git-quick-action", cx);
        })
        .unwrap();
        let runs = run_actions(&commands);
        assert_eq!(runs.len(), 1, "{:?}", commands.borrow());
        let Command::RunGitAction {
            action,
            feature_branch,
            file_paths,
            commit_message,
            cwd,
            ..
        } = &runs[0]
        else {
            unreachable!()
        };
        assert_eq!(*action, GitAction::CommitPushPr);
        assert!(!feature_branch);
        assert_eq!(file_paths, &None);
        assert_eq!(commit_message, &None);
        assert!(!cwd.is_empty());
        // While it runs, a second one is not started.
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("git-notice").is_some(), "a running strip");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn pushing_from_the_default_branch_asks_first_and_can_use_a_feature_branch(
        cx: &mut TestAppContext,
    ) {
        let (window, _workspace, commands, _, pushed) = open_with_hooks(cx);
        let tx = pushed.borrow().clone().unwrap();
        let on_main = GitStatus {
            branch: Some("main".into()),
            is_default_ref: true,
            ..dirty_feature()
        };
        load(cx, &tx, on_main);
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("git-quick-action", cx);
            window.render_frame(cx);
            assert!(window.try_find("git-default-branch-dialog").is_some());
        })
        .unwrap();
        assert!(run_actions(&commands).is_empty(), "nothing ran yet");

        // Cancel runs nothing.
        cx.update_window(window.into(), |_, window, cx| {
            window.click("git-confirm-cancel", cx);
            window.render_frame(cx);
            assert!(window.try_find("git-default-branch-dialog").is_none());
        })
        .unwrap();
        assert!(run_actions(&commands).is_empty());

        // On a feature branch instead: the same action, with the flag.
        cx.update_window(window.into(), |_, window, cx| {
            window.click("git-quick-action", cx);
            window.render_frame(cx);
            window.click("git-confirm-branch", cx);
        })
        .unwrap();
        let runs = run_actions(&commands);
        assert_eq!(runs.len(), 1);
        assert!(matches!(
            &runs[0],
            Command::RunGitAction {
                action: GitAction::CommitPush,
                feature_branch: true,
                ..
            }
        ));
    }

    #[gpui_kit::test]
    fn continuing_on_the_default_branch_runs_the_action_there(cx: &mut TestAppContext) {
        let (window, _workspace, commands, _, pushed) = open_with_hooks(cx);
        let tx = pushed.borrow().clone().unwrap();
        load(
            cx,
            &tx,
            GitStatus {
                branch: Some("main".into()),
                is_default_ref: true,
                ..dirty_feature()
            },
        );
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("git-quick-action", cx);
            window.render_frame(cx);
            window.click("git-confirm-continue", cx);
        })
        .unwrap();
        assert!(matches!(
            run_actions(&commands).as_slice(),
            [Command::RunGitAction {
                action: GitAction::CommitPush,
                feature_branch: false,
                ..
            }]
        ));
    }

    #[gpui_kit::test]
    fn the_commit_dialog_commits_the_files_left_checked(cx: &mut TestAppContext) {
        let (window, _workspace, commands, _, pushed) = open_with_hooks(cx);
        let tx = pushed.borrow().clone().unwrap();
        // A lone commit: behind its upstream, so the button is Commit.
        load(
            cx,
            &tx,
            GitStatus {
                behind: 1,
                ..dirty_feature()
            },
        );
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("git-quick-action", cx);
            window.render_frame(cx);
            assert!(window.try_find("git-commit-dialog").is_some());
            // The second file is left out.
            window.click(("git-commit-file", 1usize), cx);
            window.render_frame(cx);
            window.click("git-commit-submit", cx);
            window.render_frame(cx);
            assert!(window.try_find("git-commit-dialog").is_none());
        })
        .unwrap();
        let runs = run_actions(&commands);
        assert_eq!(runs.len(), 1, "{:?}", commands.borrow());
        let Command::RunGitAction {
            action,
            file_paths,
            feature_branch,
            ..
        } = &runs[0]
        else {
            unreachable!()
        };
        assert_eq!(*action, GitAction::Commit);
        assert_eq!(file_paths, &Some(vec!["a.rs".to_owned()]));
        assert!(!feature_branch);
    }

    #[gpui_kit::test]
    fn committing_every_file_names_none_and_a_new_branch_sets_the_flag(cx: &mut TestAppContext) {
        let (window, _workspace, commands, _, pushed) = open_with_hooks(cx);
        let tx = pushed.borrow().clone().unwrap();
        load(
            cx,
            &tx,
            GitStatus {
                behind: 1,
                is_default_ref: true,
                branch: Some("main".into()),
                ..dirty_feature()
            },
        );
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("git-quick-action", cx);
            window.render_frame(cx);
            window.click("git-commit-branch", cx);
        })
        .unwrap();
        // "Commit on new branch" needs no default-branch question.
        let runs = run_actions(&commands);
        assert!(
            matches!(
                runs.as_slice(),
                [Command::RunGitAction {
                    action: GitAction::Commit,
                    feature_branch: true,
                    file_paths: None,
                    ..
                }]
            ),
            "{runs:?}"
        );
    }

    #[gpui_kit::test]
    fn an_outcome_shows_with_its_button_and_a_failure_says_why(cx: &mut TestAppContext) {
        let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
        let tx = pushed.borrow().clone().unwrap();
        load(
            cx,
            &tx,
            GitStatus {
                ahead: 1,
                ahead_of_default: 1,
                ..dirty_feature()
            }
            .tap(|s| s.files.clear()),
        );
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("git-quick-action", cx);
        })
        .unwrap();
        let action_id = match &run_actions(&commands)[0] {
            Command::RunGitAction { action_id, .. } => action_id.clone(),
            _ => unreachable!(),
        };
        tx.try_send(Update::GitActionFinished {
            thread_id: ThreadId::new("t-sidebar"),
            action_id: action_id.clone(),
            result: Ok(GitActionResult {
                notice: GitNotice {
                    title: "Created PR #7".into(),
                    description: Some("Add things".into()),
                    cta: Cta::OpenPullRequest {
                        label: "View PR".into(),
                        url: "https://github.com/a/b/pull/7".into(),
                    },
                    failed: false,
                },
                created_branch: None,
            }),
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("git-notice").is_some());
            assert!(window.try_find("git-notice-cta").is_some());
            let git = workspace
                .read(cx)
                .state()
                .git(&ThreadId::new("t-sidebar"))
                .unwrap();
            assert!(!git.busy());
            assert_eq!(git.notice.as_ref().unwrap().title, "Created PR #7");
            // Dismissing it clears the strip.
            window.click("git-notice-dismiss", cx);
            window.render_frame(cx);
            assert!(window.try_find("git-notice").is_none());
        })
        .unwrap();
        // The status is read again after an action.
        GIT_READS.with(|reads| assert!(reads.borrow().len() >= 2, "{:?}", reads.borrow()));

        // A failure stays and names what went wrong.
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("git-quick-action", cx);
        })
        .unwrap();
        let second = match run_actions(&commands).last().unwrap() {
            Command::RunGitAction { action_id, .. } => action_id.clone(),
            _ => unreachable!(),
        };
        tx.try_send(Update::GitActionFinished {
            thread_id: ThreadId::new("t-sidebar"),
            action_id: second,
            result: Err("Git command failed: push rejected".into()),
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window.into(), |_, _, cx| {
            let git = workspace
                .read(cx)
                .state()
                .git(&ThreadId::new("t-sidebar"))
                .unwrap();
            let notice = git.notice.as_ref().unwrap();
            assert!(notice.failed);
            assert_eq!(notice.title, "Action failed");
            assert_eq!(
                notice.description.as_deref(),
                Some("Git command failed: push rejected")
            );
        })
        .unwrap();
        let _ = (GitPullRequest {
            number: 1,
            title: String::new(),
            url: String::new(),
            open: true,
        },);
    }

    #[gpui_kit::test]
    fn a_feature_branch_the_action_made_becomes_the_threads_branch(cx: &mut TestAppContext) {
        let (window, _workspace, commands, _, pushed) = open_with_hooks(cx);
        let tx = pushed.borrow().clone().unwrap();
        load(cx, &tx, dirty_feature());
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("git-quick-action", cx);
        })
        .unwrap();
        let action_id = match &run_actions(&commands)[0] {
            Command::RunGitAction { action_id, .. } => action_id.clone(),
            _ => unreachable!(),
        };
        tx.try_send(Update::GitActionFinished {
            thread_id: ThreadId::new("t-sidebar"),
            action_id,
            result: Ok(GitActionResult {
                notice: GitNotice {
                    title: "Committed abc1234".into(),
                    description: None,
                    cta: Cta::None,
                    failed: false,
                },
                created_branch: Some("feature/new-one".into()),
            }),
        })
        .unwrap();
        cx.run_until_parked();
        assert!(
            commands.borrow().iter().any(|c| matches!(
                c,
                Command::SetThreadBranch { branch, .. } if branch == "feature/new-one"
            )),
            "{:?}",
            commands.borrow()
        );
    }

    trait Tap: Sized {
        fn tap(mut self, f: impl FnOnce(&mut Self)) -> Self {
            f(&mut self);
            self
        }
    }
    impl Tap for GitStatus {}
}

// ---- desktop notifications ------------------------------------------------------------------

/// The demo's running thread `t-flaky`, as it is after `change`.
fn flaky_after(change: impl FnOnce(&mut kiln_app::model::ThreadShell)) -> Update {
    let mut shell = demo_snapshot(Utc::now())
        .threads
        .into_iter()
        .find(|t| t.id == ThreadId::new("t-flaky"))
        .unwrap();
    shell.activity.latest_run_id = Some("run-1".into());
    change(&mut shell);
    Update::ThreadUpserted(shell)
}

fn finished(shell: &mut kiln_app::model::ThreadShell) {
    shell.session = Some(kiln_app::model::SessionStatus::Ready);
    shell.activity.latest_run_ok = true;
    shell.activity.run_completed_at = Some(
        chrono::DateTime::parse_from_rfc3339("2026-01-01T10:00:00Z")
            .unwrap()
            .to_utc(),
    );
}

#[gpui_kit::test]
fn a_finished_background_thread_notifies_and_clicking_the_notification_opens_it(
    cx: &mut TestAppContext,
) {
    use kiln_app::model::{NotificationMode, NotificationSettings};
    use kiln_app::notify::{Desktop, FakeDelivery};
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    let delivery = FakeDelivery::new();
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |ws, cx| {
            ws.set_notification_delivery(delivery.clone());
            ws.set_notification_settings(
                NotificationSettings {
                    mode: NotificationMode::NotificationsAndSound,
                    in_app: false,
                },
                cx,
            );
        });
    })
    .unwrap();
    let tx = pushed.borrow().clone().unwrap();

    // Still running with a changed title: nothing to say.
    tx.try_send(flaky_after(|s| s.title = "Fix the flaky test".into()))
        .unwrap();
    cx.run_until_parked();
    assert!(delivery.shown().is_empty() && delivery.played().is_empty());

    tx.try_send(flaky_after(|s| {
        s.title = "Fix the flaky test".into();
        finished(s);
    }))
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        delivery.shown(),
        [Desktop {
            title: "Thread completed".into(),
            body: "Fix the flaky test".into()
        }]
    );
    assert_eq!(
        delivery.played(),
        [kiln_app::model::notifications::Sound::Completion]
    );

    // The same thread again is not news.
    tx.try_send(flaky_after(finished)).unwrap();
    cx.run_until_parked();
    assert_eq!(delivery.shown().len(), 1);

    // Clicking the notification opens the thread.
    cx.update(|cx| {
        assert_eq!(
            workspace.read(cx).state().selected(),
            Some(&ThreadId::new("t-sidebar"))
        );
    });
    delivery.click(0);
    cx.run_until_parked();
    cx.update(|cx| {
        assert_eq!(
            workspace.read(cx).state().selected(),
            Some(&ThreadId::new("t-flaky"))
        );
    });
}

#[gpui_kit::test]
fn nothing_notifies_while_the_modes_are_off(cx: &mut TestAppContext) {
    use kiln_app::notify::FakeDelivery;
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    let delivery = FakeDelivery::new();
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |ws, _| ws.set_notification_delivery(delivery.clone()));
    })
    .unwrap();
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(flaky_after(|_| {})).unwrap();
    tx.try_send(flaky_after(finished)).unwrap();
    cx.run_until_parked();
    assert!(delivery.shown().is_empty() && delivery.played().is_empty());
}

#[gpui_kit::test]
fn a_window_in_front_shows_a_toast_for_another_thread_and_opening_it_closes_the_toast(
    cx: &mut TestAppContext,
) {
    use kiln_app::model::{NotificationMode, NotificationSettings, PendingRequest};
    use kiln_app::notify::FakeDelivery;
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    let delivery = FakeDelivery::new();
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |ws, cx| {
            ws.set_notification_delivery(delivery.clone());
            ws.set_window_active(true);
            ws.set_notification_settings(
                NotificationSettings {
                    mode: NotificationMode::Notifications,
                    in_app: true,
                },
                cx,
            );
        });
    })
    .unwrap();
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(flaky_after(|s| {
        s.activity.pending_request = Some(PendingRequest {
            is_question: true,
            created_at: Utc::now(),
        });
        s.activity.pending_request_id = Some("req-1".into());
    }))
    .unwrap();
    cx.run_until_parked();
    // In front: a toast, not a system notification.
    assert!(delivery.shown().is_empty());
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        let toasts = workspace.read(cx).state().toasts().to_vec();
        assert_eq!(toasts.len(), 1);
        assert_eq!(toasts[0].alert.body, "Fix flaky checkpoint test");
        assert!(window.try_find("toast-1").is_some());
        window.click("toast-open-1", cx);
        window.render_frame(cx);
        assert_eq!(
            workspace.read(cx).state().selected(),
            Some(&ThreadId::new("t-flaky"))
        );
        assert!(workspace.read(cx).state().toasts().is_empty());
        assert!(window.try_find("toast-1").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn settings_choose_the_notification_mode_and_the_in_app_toggle_and_keep_them(
    cx: &mut TestAppContext,
) {
    use kiln_app::model::{NotificationMode, Preferences};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ui-preferences.json");
    let (window, workspace, _, _, _) = open_sized(cx, size(px(1200.), px(2600.)));
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |ws, cx| {
            ws.set_preferences_file(path.clone(), window, cx)
        });
        window.click("open-settings", cx);
        window.render_frame(cx);
        assert!(window.try_find("settings-notifications").is_some());
        // Off until chosen, as in T3.
        assert!(!workspace.read(cx).state().notification_settings().enabled());
        window.click("notify-mode-notifications-and-sound", cx);
        window.click("notify-in-app-switch", cx);
        window.render_frame(cx);
        let settings = workspace.read(cx).state().notification_settings();
        assert_eq!(settings.mode, NotificationMode::NotificationsAndSound);
        assert!(settings.in_app);
    })
    .unwrap();
    let saved = Preferences::load(&path).notifications;
    assert_eq!(saved.mode, NotificationMode::NotificationsAndSound);
    assert!(saved.in_app);
}

// ---- attachments ------------------------------------------------------------------------

const PNG: &[u8] =
    b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0\x1f\x15\xc4\x89";

#[gpui_kit::test]
fn pasting_an_image_adds_a_thumbnail_that_goes_with_the_next_message_and_can_be_removed(
    cx: &mut TestAppContext,
) {
    let (window, workspace, commands) = open(cx);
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
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_image(
            &gpui_kit::Image::from_bytes(gpui_kit::ImageFormat::Png, PNG.to_vec()),
        ));
    });
    step(cx, &|window, cx| window.press("secondary-v", cx));
    step(cx, &|window, cx| {
        window.render_frame(cx);
        let attachments = workspace.read(cx).state().composer_attachments().to_vec();
        assert_eq!(attachments.len(), 1, "the paste became an attachment");
        assert_eq!(attachments[0].mime_type, "image/png");
        assert_eq!(attachments[0].name, "pasted-image-1.png");
        // The thumbnail is on screen, with its remove button.
        window.find(format!("attachment-{}", attachments[0].id));
    });

    // Remove it with its ×, paste again, and send with some text.
    step(cx, &|window, cx| {
        let id = workspace.read(cx).state().composer_attachments()[0].id;
        window.click(format!("attachment-remove-{id}"), cx);
        assert!(workspace.read(cx).state().composer_attachments().is_empty());
        // Clicking the × took the focus.
        workspace
            .read(cx)
            .composer_focus_handle(cx)
            .focus(window, cx);
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_image(
            &gpui_kit::Image::from_bytes(gpui_kit::ImageFormat::Png, PNG.to_vec()),
        ));
    });
    step(cx, &|window, cx| window.press("secondary-v", cx));
    step(cx, &|window, cx| window.input("what is this?", cx));
    step(cx, &|window, cx| window.press("enter", cx));

    let sent = commands.borrow().clone();
    let Command::SendMessage {
        text, attachments, ..
    } = &sent[0]
    else {
        panic!("expected SendMessage, got {sent:?}");
    };
    assert_eq!(text, "what is this?");
    assert_eq!(attachments.len(), 1);
    assert_eq!(&*attachments[0].bytes, PNG);
    cx.update(|cx| assert!(workspace.read(cx).state().composer_attachments().is_empty()));
}

#[gpui_kit::test]
fn a_dropped_file_becomes_a_chip_and_an_unsendable_one_is_a_notice(cx: &mut TestAppContext) {
    let (window, workspace, _) = open(cx);
    let dir = tempfile::tempdir().unwrap();
    let notes = dir.path().join("notes.txt");
    std::fs::write(&notes, "hello").unwrap();
    let bmp = dir.path().join("old.bmp");
    std::fs::write(&bmp, "bmp").unwrap();
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("thread-t-relay", cx);
        workspace.update(cx, |w, cx| {
            w.attach_paths(vec![notes.clone(), bmp.clone()], cx)
        });
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        let attachments = workspace.read(cx).state().composer_attachments().to_vec();
        assert_eq!(attachments.len(), 1, "{attachments:?}");
        assert_eq!(attachments[0].name, "notes.txt");
        assert_eq!(attachments[0].mime_type, "text/plain");
        assert_eq!(
            workspace.read(cx).notice(),
            Some("'old.bmp' is an image type that cannot be sent.")
        );
    })
    .unwrap();
}

// ---- the composer's popup, queue and follow-ups (F2) -----------------------------------------

mod composer_f2 {
    use super::*;
    use kiln_app::model::{
        Catalog, ComposerTarget, EntryKind, EnvironmentId, FileEntry, ItemId, QueuedMessage,
        SendMode, SessionStatus, ThreadQueue,
    };
    use std::time::Duration;

    fn catalog() -> Catalog {
        let provider = |id: &str| {
            serde_json::json!({
                "instanceId": id, "driver": id, "displayName": id,
                "enabled": true, "installed": true, "status": "ready",
                "models": [{"slug": "m1", "name": "M1", "isCustom": false},
                           {"slug": "m2", "name": "M2", "isCustom": false}],
                "slashCommands": [
                    {"name": "compact", "description": "Summarize the conversation"},
                    {"name": "cost", "description": "Show cost"}
                ],
                "skills": [{"name": "review", "description": "Review the changes",
                            "path": "/s/SKILL.md", "enabled": true}]
            })
        };
        Catalog::from_wire(&[provider("codex"), provider("claudeAgent")])
    }

    type Opened = (
        WindowHandle<Root>,
        Entity<Workspace>,
        Rc<RefCell<Vec<Command>>>,
        async_channel::Sender<Update>,
    );

    /// A window on the demo thread `t-relay` with the commands above available and its composer
    /// focused.
    fn open_composer(cx: &mut TestAppContext) -> Opened {
        let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
        let tx = pushed.borrow().clone().unwrap();
        tx.try_send(Update::ProvidersUpdated {
            environment_id: EnvironmentId::new("env-local"),
            catalog: catalog(),
        })
        .unwrap();
        cx.run_until_parked();
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            window.click("thread-t-relay", cx);
            workspace
                .read(cx)
                .composer_focus_handle(cx)
                .focus(window, cx);
        });
        (window, workspace, commands, tx)
    }

    fn rows(window: &mut gpui_kit::Window) -> usize {
        window.find_all("composer-menu-row-0").len()
            + (1..30)
                .take_while(|ix| window.try_find(format!("composer-menu-row-{ix}")).is_some())
                .count()
    }

    #[gpui_kit::test]
    fn a_slash_opens_the_command_list_and_enter_picks_the_highlighted_row(cx: &mut TestAppContext) {
        let (window, workspace, commands, _tx) = open_composer(cx);
        step_in(cx, window, &|window, cx| window.input("/", cx));
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("composer-menu").is_some());
            // /model, /compact, /cost, /skill:review
            assert_eq!(rows(window), 4);
        });
        step_in(cx, window, &|window, cx| window.press("down", cx));
        step_in(cx, window, &|window, cx| window.press("enter", cx));
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert_eq!(workspace.read(cx).composer_value(cx), "/compact ");
            assert_eq!(workspace.read(cx).state().draft(), "/compact ");
            assert!(window.try_find("composer-menu").is_none());
        });
        // Picking is not sending; opening the list asked for the folder's skills.
        let sent = commands.borrow().clone();
        assert!(
            matches!(&sent[..], [Command::RefreshWorkspaceSkills { instance_id, .. }] if instance_id == "codex"),
            "{sent:?}"
        );
    }

    #[gpui_kit::test]
    fn typing_narrows_the_list_and_escape_closes_it(cx: &mut TestAppContext) {
        let (window, _workspace, _commands, _tx) = open_composer(cx);
        step_in(cx, window, &|window, cx| window.input("/co", cx));
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert_eq!(rows(window), 2);
        });
        step_in(cx, window, &|window, cx| window.press("escape", cx));
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("composer-menu").is_none());
        });
    }

    #[gpui_kit::test]
    fn tab_picks_and_a_click_picks_the_row_clicked(cx: &mut TestAppContext) {
        let (window, workspace, _commands, _tx) = open_composer(cx);
        step_in(cx, window, &|window, cx| window.input("/", cx));
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            window.click("composer-menu-row-2", cx);
        });
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert_eq!(workspace.read(cx).composer_value(cx), "/cost ");
        });
        step_in(cx, window, &|window, cx| window.input("$re", cx));
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert_eq!(rows(window), 1);
        });
        step_in(cx, window, &|window, cx| window.press("tab", cx));
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert_eq!(workspace.read(cx).composer_value(cx), "/cost $review ");
        });
    }

    #[gpui_kit::test]
    fn enter_with_no_matching_command_sends_the_text(cx: &mut TestAppContext) {
        let (window, _workspace, commands, _tx) = open_composer(cx);
        step_in(cx, window, &|window, cx| window.input("/nothing", cx));
        step_in(cx, window, &|window, cx| window.render_frame(cx));
        step_in(cx, window, &|window, cx| window.press("enter", cx));
        let sent = commands.borrow().clone();
        assert!(
            matches!(&sent[..], [Command::RefreshWorkspaceSkills { .. }, Command::SendMessage { text, .. }]
                if text == "/nothing"),
            "{sent:?}"
        );
    }

    fn entry(path: &str) -> FileEntry {
        FileEntry {
            path: path.into(),
            kind: EntryKind::File,
            ignored: false,
        }
    }

    #[gpui_kit::test]
    fn at_searches_the_workspace_and_a_pick_becomes_a_chip(cx: &mut TestAppContext) {
        let (window, workspace, commands, tx) = open_composer(cx);
        step_in(cx, window, &|window, cx| window.input("look at @ma", cx));
        step_in(cx, window, &|window, cx| window.render_frame(cx));
        // The search waits out a short rest, so a word typed fast is searched once.
        let searched = |commands: &Rc<RefCell<Vec<Command>>>| -> Vec<(String, String)> {
            commands
                .borrow()
                .iter()
                .filter_map(|c| match c {
                    Command::SearchEntries { query, cwd, .. } => Some((query.clone(), cwd.clone())),
                    _ => None,
                })
                .collect()
        };
        assert!(
            searched(&commands)
                .iter()
                .all(|(query, _)| query.is_empty())
        );
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        let searches = searched(&commands);
        let (query, cwd) = searches.last().unwrap();
        assert_eq!(query, "ma");
        assert!(!cwd.is_empty());
        assert_eq!(searches.iter().filter(|(q, _)| q == "ma").count(), 1);

        tx.try_send(Update::EntriesSearched {
            target: ComposerTarget::Thread(ThreadId::new("t-relay")),
            query: "ma".into(),
            result: Ok(vec![entry("src/main.rs"), entry("README.md")]),
        })
        .unwrap();
        cx.run_until_parked();
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert_eq!(rows(window), 2);
        });
        step_in(cx, window, &|window, cx| window.press("enter", cx));
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            let ws = workspace.read(cx);
            assert_eq!(ws.composer_value(cx), "look at [main.rs](src/main.rs) ");
            assert_eq!(ws.state().draft(), "look at [main.rs](src/main.rs) ");
            // One atomic chip, shown by the file's name.
            assert_eq!(ws.composer_chips(cx), ["main.rs"]);
        });
        // Typing on keeps the chip and sends the link as the message's text.
        step_in(cx, window, &|window, cx| window.input("please", cx));
        step_in(cx, window, &|window, cx| window.press("enter", cx));
        let sent = commands.borrow().clone();
        let Some(Command::SendMessage { text, .. }) = sent.last() else {
            panic!("{sent:?}");
        };
        assert_eq!(text, "look at [main.rs](src/main.rs) please");
    }

    #[gpui_kit::test]
    fn a_chip_is_removed_whole_by_backspace(cx: &mut TestAppContext) {
        let (window, workspace, _commands, tx) = open_composer(cx);
        step_in(cx, window, &|window, cx| window.input("@ma", cx));
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        tx.try_send(Update::EntriesSearched {
            target: ComposerTarget::Thread(ThreadId::new("t-relay")),
            query: "ma".into(),
            result: Ok(vec![entry("src/main.rs")]),
        })
        .unwrap();
        cx.run_until_parked();
        step_in(cx, window, &|window, cx| window.render_frame(cx));
        step_in(cx, window, &|window, cx| window.press("tab", cx));
        step_in(cx, window, &|window, cx| window.press("backspace", cx));
        step_in(cx, window, &|window, cx| window.press("backspace", cx));
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert_eq!(workspace.read(cx).composer_value(cx), "");
            assert!(workspace.read(cx).composer_chips(cx).is_empty());
        });
    }

    fn make_running(
        cx: &mut TestAppContext,
        window: WindowHandle<Root>,
        workspace: &Entity<Workspace>,
        tx: &async_channel::Sender<Update>,
    ) {
        let mut shell = cx.update(|cx| {
            workspace
                .read(cx)
                .state()
                .thread(&ThreadId::new("t-relay"))
                .unwrap()
                .clone()
        });
        shell.session = Some(SessionStatus::Running);
        tx.try_send(Update::ThreadUpserted(shell)).unwrap();
        cx.run_until_parked();
        step_in(cx, window, &|window, cx| window.render_frame(cx));
    }

    #[gpui_kit::test]
    fn while_the_agent_works_enter_steers_and_the_modifier_queues(cx: &mut TestAppContext) {
        let (window, workspace, commands, tx) = open_composer(cx);
        make_running(cx, window, &workspace, &tx);
        step_in(cx, window, &|window, cx| {
            // Stop, and a send beside it once there is text.
            assert!(window.try_find("stop").is_some());
            window.input("one more thing", cx);
        });
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("send").is_some());
            assert!(window.try_find("stop").is_some());
        });
        step_in(cx, window, &|window, cx| window.press("enter", cx));
        step_in(cx, window, &|window, cx| window.input("and this", cx));
        step_in(cx, window, &|window, cx| {
            window.press("secondary-enter", cx)
        });
        let modes: Vec<SendMode> = commands
            .borrow()
            .iter()
            .filter_map(|c| match c {
                Command::SendMessage { mode, .. } => Some(*mode),
                _ => None,
            })
            .collect();
        assert_eq!(modes, [SendMode::Steer, SendMode::Queue]);
    }

    #[gpui_kit::test]
    fn the_context_chip_opens_the_context_strip_without_account_limits(cx: &mut TestAppContext) {
        let (window, workspace, commands, tx) = open_composer(cx);
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            // Nothing measured and no limits for this (Codex) thread: no chip.
            assert!(window.try_find("usage-chip").is_none());
        });
        tx.try_send(Update::ContextLoaded {
            thread_id: ThreadId::new("t-relay"),
            context: Some(kiln_app::model::usage::ContextWindow {
                used_tokens: 12_400,
                max_tokens: Some(200_000),
                auto_compact_threshold: None,
                updated_at: None,
            }),
        })
        .unwrap();
        cx.run_until_parked();
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("usage-chip").is_some());
            window.click("usage-chip", cx);
        });
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("usage-strip").is_some());
        });
        cx.read(|cx| {
            assert!(
                workspace
                    .read(cx)
                    .state()
                    .context_window(&ThreadId::new("t-relay"))
                    .is_some()
            )
        });
        let _ = commands;
    }

    #[gpui_kit::test]
    fn acp_usage_chips_show_the_selected_environment_limits(cx: &mut TestAppContext) {
        let (window, workspace, commands, tx) = open_composer(cx);
        for (thread, environment, instance, driver, name, max) in [
            (
                "t-relay",
                "env-local",
                "agy-personal",
                "antigravity",
                "Antigravity",
                None,
            ),
            (
                "t-remote",
                "env-devbox",
                "vibe-team",
                "vibe",
                "Vibe Team",
                Some(100_000),
            ),
        ] {
            let id = ThreadId::new(thread);
            let mut windows = vec![serde_json::json!({
                "id":"gemini-allowance", "kind":"weekly", "label":"Weekly allowance",
                "usedPercent":25, "resetsAt":"2090-01-01T00:00:00Z",
                "modelIds":["gemini-choice"]
            })];
            if driver == "antigravity" {
                windows.push(serde_json::json!({
                    "id":"3p-allowance","kind":"weekly","label":"Third-party allowance",
                    "usedPercent":100
                }));
            }
            tx.try_send(Update::ProvidersUpdated {
                environment_id: EnvironmentId::new(environment),
                catalog: kiln_app::model::catalog::Catalog::from_wire(&[serde_json::json!({
                    "instanceId":instance,"driver":driver,"displayName":name,
                    "enabled":true,"installed":true,"status":"ready",
                    "models":[{"slug":"gemini-choice","name":"Chosen","isCustom":false}],
                    "usageLimits":{"checkedAt":"2026-01-01T00:00:00Z","windows":windows}
                })]),
            })
            .unwrap();
            let mut shell = cx.update(|cx| workspace.read(cx).state().thread(&id).unwrap().clone());
            shell.model.instance_id = instance.into();
            shell.model.model = "gemini-choice".into();
            tx.try_send(Update::ThreadUpserted(shell)).unwrap();
            if let Some(max) = max {
                tx.try_send(Update::ContextLoaded {
                    thread_id: id.clone(),
                    context: Some(kiln_app::model::usage::ContextWindow {
                        used_tokens: 25_000,
                        max_tokens: Some(max),
                        auto_compact_threshold: None,
                        updated_at: None,
                    }),
                })
                .unwrap();
            }
            cx.run_until_parked();
            step_in(cx, window, &|window, cx| {
                window.render_frame(cx);
                window.click(
                    if thread == "t-relay" {
                        "thread-t-relay"
                    } else {
                        "thread-t-remote"
                    },
                    cx,
                );
            });
            step_in(cx, window, &|window, cx| {
                window.render_frame(cx);
                let chip = window.try_find("usage-chip").expect("usage button");
                let label = if max.is_some() {
                    "25k · 25%"
                } else {
                    "Limits"
                };
                assert_eq!(
                    chip.label(),
                    Some(format!("Context and usage limits, {label}").as_str())
                );
                assert_eq!(chip.role(), Some(gpui_kit::Role::Button));
                window.hover("usage-chip", cx);
            });
            cx.executor().advance_clock(Duration::from_secs(1));
            cx.run_until_parked();
            step_in(cx, window, &|window, cx| {
                window.render_frame(cx);
                let texts = gpui_kit::base::test_support::texts(window);
                assert!(
                    texts.iter().any(|entry| entry.text() == "75% left"),
                    "{thread}: tooltip limits"
                );
                assert!(
                    texts
                        .iter()
                        .any(|entry| entry.text().starts_with("Resets in "))
                );
                window.click("usage-chip", cx);
            });
            step_in(cx, window, &|window, cx| {
                window.render_frame(cx);
                assert!(window.try_find("usage-strip").is_some());
                let texts = gpui_kit::base::test_support::texts(window);
                assert!(
                    texts.iter().any(|entry| entry.text() == "75% left"),
                    "{thread}: {:?}",
                    texts.iter().map(|t| t.text()).collect::<Vec<_>>()
                );
                assert!(
                    texts
                        .iter()
                        .any(|entry| entry.text().starts_with(&format!("Usage limits · {name}")))
                );
                assert_eq!(
                    window.try_find("usage-chip").unwrap().expanded(),
                    Some(true)
                );
            });
            assert!(commands.borrow().iter().any(|command| matches!(
                command, Command::RefreshUsageLimits { thread_id, instance_id }
                    if thread_id == &id && instance_id == instance
            )));
        }
    }

    #[gpui_kit::test]
    fn usage_limits_on_a_provider_with_limits_opens_the_strip_instead_of_sending(
        cx: &mut TestAppContext,
    ) {
        let (window, workspace, commands, tx) = open_composer(cx);
        // The demo's Claude threads run on the provider that reports limits.
        tx.try_send(Update::ProvidersUpdated {
            environment_id: EnvironmentId::new("env-local"),
            catalog: kiln_app::model::catalog::Catalog::from_wire(&[serde_json::json!({
                "instanceId": "claudeAgent", "driver": "claudeAgent", "displayName": "Claude",
                "enabled": true, "installed": true, "status": "ready",
                "slashCommands": [{"name": "usage-limits",
                                   "description": "Show this provider's usage limits"}],
                "usageLimits": {"checkedAt": "2026-12-02T08:00:00.000Z", "windows": [
                    {"id": "five_hour", "kind": "session", "label": "Session", "usedPercent": 71.0}]},
                "models": [{"slug": "claude-opus-5-5", "name": "Claude Opus 5.5", "isCustom": false}]
            })]),
        })
        .unwrap();
        cx.run_until_parked();
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            window.click("thread-t-sidebar", cx);
            workspace
                .read(cx)
                .composer_focus_handle(cx)
                .focus(window, cx);
        });
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("usage-chip").is_some());
            assert!(window.try_find("usage-strip").is_none());
            window.click("usage-chip", cx);
        });
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("usage-strip").is_some());
            window.click("usage-strip-dismiss", cx);
        });
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("usage-strip").is_none());
            workspace
                .read(cx)
                .composer_focus_handle(cx)
                .focus(window, cx);
            window.input("/usage-limits", cx);
        });
        step_in(cx, window, &|window, cx| window.press("enter", cx));
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("usage-strip").is_some());
            assert_eq!(workspace.read(cx).composer_value(cx), "");
        });
        assert!(
            !commands
                .borrow()
                .iter()
                .any(|c| matches!(c, Command::SendMessage { .. })),
            "the command is the client's, not a prompt"
        );
        // The reading is days old, so each opening (chip, then the command) asks for a fresh
        // one; closing asks for nothing.
        let refreshes: Vec<_> = commands
            .borrow()
            .iter()
            .filter(|c| matches!(c, Command::RefreshUsageLimits { .. }))
            .cloned()
            .collect();
        assert_eq!(
            refreshes,
            vec![
                Command::RefreshUsageLimits {
                    thread_id: ThreadId::new("t-sidebar"),
                    instance_id: "claudeAgent".into(),
                };
                2
            ]
        );
    }

    #[gpui_kit::test]
    fn opening_the_usage_strip_on_a_fresh_reading_does_not_refresh_it(cx: &mut TestAppContext) {
        let (window, _workspace, commands, tx) = open_composer(cx);
        tx.try_send(Update::ProvidersUpdated {
            environment_id: EnvironmentId::new("env-local"),
            catalog: kiln_app::model::catalog::Catalog::from_wire(&[serde_json::json!({
                "instanceId": "claudeAgent", "driver": "claudeAgent", "displayName": "Claude",
                "enabled": true, "installed": true, "status": "ready",
                "usageLimits": {"checkedAt": chrono::Utc::now().to_rfc3339(), "windows": [
                    {"id": "five_hour", "kind": "session", "label": "Session", "usedPercent": 71.0}]},
                "models": [{"slug": "claude-opus-5-5", "name": "Claude Opus 5.5", "isCustom": false}]
            })]),
        })
        .unwrap();
        cx.run_until_parked();
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            window.click("thread-t-sidebar", cx);
        });
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            window.click("usage-chip", cx);
        });
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("usage-strip").is_some());
        });
        assert!(
            !commands
                .borrow()
                .iter()
                .any(|c| matches!(c, Command::RefreshUsageLimits { .. })),
            "a reading checked just now is shown as it is"
        );
    }

    #[gpui_kit::test]
    fn a_run_that_stopped_on_a_usage_limit_says_so_above_the_composer(cx: &mut TestAppContext) {
        let (window, workspace, _commands, tx) = open_composer(cx);
        let mut shell = cx.read(|cx| {
            workspace
                .read(cx)
                .state()
                .thread(&ThreadId::new("t-relay"))
                .cloned()
                .unwrap()
        });
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("usage-limit-banner").is_none());
        });
        shell.activity.usage_limited = true;
        shell.activity.run_active = false;
        shell.activity.usage_limit_reset_at = Some(Utc::now() + chrono::Duration::hours(2));
        tx.try_send(Update::ThreadUpserted(shell.clone())).unwrap();
        cx.run_until_parked();
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("usage-limit-banner").is_some());
            assert!(window.try_find("usage-limit-reset").is_some());
            assert!(window.try_find("usage-limit-resumes").is_none());
        });
        // ORC6: once the server armed an auto-resume, the banner says when it resumes.
        shell.activity.resumes_at = shell.activity.usage_limit_reset_at;
        tx.try_send(Update::ThreadUpserted(shell)).unwrap();
        cx.run_until_parked();
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("usage-limit-resumes").is_some());
            assert!(window.try_find("usage-limit-reset").is_none());
        });
    }

    /// BG1: while a usage limit holds the thread, one `Usage limit reached` banner says so above
    /// the composer (the rows repeating it are hidden; see `map::transcript`). Later, in history,
    /// the limit is one warning row saying when to retry: no red copy.
    #[gpui_kit::test]
    fn a_usage_limit_shows_one_banner_then_one_warning_row(cx: &mut TestAppContext) {
        use kiln_app::model::{ItemKind, TranscriptItem, TurnRef, UsageLimitHit};
        let (window, workspace, _commands, tx) = open_composer(cx);
        let thread = ThreadId::new("t-relay");
        let mut shell = cx.read(|cx| workspace.read(cx).state().thread(&thread).cloned().unwrap());
        let reset = Utc::now() + chrono::Duration::hours(2);
        shell.activity.usage_limited = true;
        shell.activity.run_active = false;
        shell.activity.usage_limit_reset_at = Some(reset);
        tx.try_send(Update::ThreadUpserted(shell.clone())).unwrap();
        cx.run_until_parked();
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find_all("usage-limit-banner").len(), 1);
        });

        // A later run went through: the limit is history.
        shell.activity.usage_limited = false;
        tx.try_send(Update::ThreadUpserted(shell)).unwrap();
        tx.try_send(Update::ItemUpserted {
            thread_id: thread.clone(),
            item: Arc::new(TranscriptItem {
                turn: TurnRef {
                    run_id: Some("run-limit".into()),
                    updated_at: None,
                },
                id: ItemId::new("limit-1"),
                created_at: Utc::now(),
                kind: ItemKind::Error {
                    message: "Claude API rate limit reached. Try again later.".into(),
                    usage_limit: Some(UsageLimitHit {
                        reset_at: Some(reset),
                    }),
                },
            }),
        })
        .unwrap();
        cx.run_until_parked();
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("usage-limit-banner").is_none());
            assert_eq!(window.find_all("usage-limit-row-limit-1").len(), 1);
            assert!(
                window.try_find("error-row-limit-1").is_none(),
                "no red copy of the limit"
            );
        });
    }

    /// BG1: T3's background-work line above the composer: what runs, for how long, and in
    /// Details each command with the end of its output. It goes once the work ends.
    #[gpui_kit::test]
    fn background_commands_show_above_the_composer_until_they_end(cx: &mut TestAppContext) {
        use kiln_app::model::background::{BackgroundKind, BackgroundTask};
        let (window, _workspace, _commands, tx) = open_composer(cx);
        let thread = ThreadId::new("t-relay");
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("background-work").is_none());
        });
        let dev = BackgroundTask {
            task_id: "bg-dev".into(),
            kind: BackgroundKind::Command,
            description: Some("npm run dev".into()),
            awaited: false,
            command: Some("npm run dev".into()),
            started_at: Some(Utc::now() - chrono::Duration::seconds(5)),
            output: Some("ready on :3000\n".into()),
            activity: None,
        };
        tx.try_send(Update::BackgroundWorkLoaded {
            thread_id: thread.clone(),
            tasks: vec![dev],
        })
        .unwrap();
        cx.run_until_parked();
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("background-work").is_some());
            assert!(window.try_find("background-work-elapsed").is_some());
            assert!(window.try_find("background-detail-bg-dev").is_none());
            window.click("background-work-details", cx);
            window.render_frame(cx);
            assert!(window.try_find("background-detail-bg-dev").is_some());
            assert!(window.try_find("background-output-bg-dev").is_some());
        });
        // The command ended: T3 drops the line at once.
        tx.try_send(Update::BackgroundWorkLoaded {
            thread_id: thread,
            tasks: vec![],
        })
        .unwrap();
        cx.run_until_parked();
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("background-work").is_none());
        });
    }

    #[gpui_kit::test]
    fn a_change_of_provider_and_a_refused_message_show_by_the_composer(cx: &mut TestAppContext) {
        use kiln_app::model::{Handoff, HandoffEndpoint, ItemKind, TranscriptItem, TurnRef};
        let (window, workspace, commands, tx) = open_composer(cx);
        let thread = ThreadId::new("t-relay");
        let current = cx.read(|cx| workspace.read(cx).state().composer_model().unwrap());
        let other = if current.instance_id == "codex" {
            "claudeAgent"
        } else {
            "codex"
        };
        let end = |instance: &str, model: &str| HandoffEndpoint {
            instance_id: instance.into(),
            model: Some(model.into()),
        };
        tx.try_send(Update::QueueLoaded {
            thread_id: thread.clone(),
            queue: ThreadQueue {
                last_ran: Some(end(other, "m1")),
                ..ThreadQueue::default()
            },
        })
        .unwrap();
        tx.try_send(Update::ItemUpserted {
            thread_id: thread.clone(),
            item: Arc::new(TranscriptItem {
                turn: TurnRef::default(),
                id: ItemId::new("h1"),
                created_at: Utc::now(),
                kind: ItemKind::Handoff {
                    title: None,
                    endpoints: Handoff {
                        from: vec![end(other, "m1")],
                        to: end("codex", "m2"),
                    },
                    failed: false,
                },
            }),
        })
        .unwrap();
        cx.run_until_parked();
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("pending-handoff").is_some());
            assert!(window.try_find("handoff-h1").is_some());
            assert!(window.try_find("send-refusal").is_none());
            window.input("Continue", cx);
        });
        step_in(cx, window, &|window, cx| window.press("enter", cx));
        let sent = commands.borrow().clone();
        let Some(Command::SendMessage { message_id, .. }) = sent.last() else {
            panic!("{sent:?}")
        };
        tx.try_send(Update::SendRefused {
            thread_id: thread,
            message_id: message_id.clone(),
            text: "Continue".into(),
            message: "The previous provider is still running background agents.".into(),
        })
        .unwrap();
        cx.run_until_parked();
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("send-refusal").is_some());
            assert_eq!(workspace.read(cx).composer_value(cx), "Continue");
            window.click("dismiss-send-refusal", cx);
        });
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("send-refusal").is_none());
            assert_eq!(workspace.read(cx).composer_value(cx), "Continue");
        });
    }

    #[gpui_kit::test]
    fn a_merge_back_handoff_draws_its_title(cx: &mut TestAppContext) {
        use kiln_app::model::{Handoff, HandoffEndpoint, ItemKind, TranscriptItem, TurnRef};
        let (window, _, _, tx) = open_composer(cx);
        tx.try_send(Update::ItemUpserted {
            thread_id: ThreadId::new("t-relay"),
            item: Arc::new(TranscriptItem {
                turn: TurnRef::default(),
                id: ItemId::new("merge-handoff"),
                created_at: Utc::now(),
                kind: ItemKind::Handoff {
                    title: Some("Merge-back context".into()),
                    endpoints: Handoff {
                        from: vec![],
                        to: HandoffEndpoint {
                            instance_id: "codex".into(),
                            model: None,
                        },
                    },
                    failed: false,
                },
            }),
        })
        .unwrap();
        cx.run_until_parked();
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(
                gpui_kit::base::test_support::texts(window)
                    .iter()
                    .any(|entry| entry.visible() && entry.text() == "Merge-back context")
            );
        });
    }

    #[gpui_kit::test]
    fn a_fork_divider_opens_the_source_conversation(cx: &mut TestAppContext) {
        use kiln_app::model::{ItemKind, TranscriptItem, TurnRef};

        let (window, workspace, _, tx) = open_composer(cx);
        let fork = ThreadId::new("t-relay");
        let marker = |id: &str, source: &str| {
            tx.try_send(Update::ItemUpserted {
                thread_id: fork.clone(),
                item: Arc::new(TranscriptItem {
                    turn: TurnRef::default(),
                    id: ItemId::new(id),
                    created_at: Utc::now(),
                    kind: ItemKind::Fork {
                        source: ThreadId::new(source),
                    },
                }),
            })
            .unwrap();
        };
        let source = ThreadId::new("t-sidebar");
        marker("f1", source.as_str());
        marker("f2", "t-not-here");
        cx.run_until_parked();
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("fork-f1").is_some());
            assert!(window.try_find("fork-f2").is_some());
            assert!(window.try_find("fork-source-f2").is_none());
            // Its accessible Click is `on_click`, so the pointer and the tree do the same.
            let button = window.find_by_label("Open source conversation");
            assert_eq!(button.role(), Some(gpui::Role::Button));
            assert_eq!(
                window.find("fork-f1").label(),
                Some("Forked from conversation")
            );
            window.click("fork-source-f1", cx);
        });
        step_in(cx, window, &|_, cx| {
            assert_eq!(workspace.read(cx).state().selected(), Some(&source));
        });
    }

    fn queued(run: &str, text: &str) -> QueuedMessage {
        QueuedMessage {
            run_id: run.into(),
            message_id: ItemId::new(format!("m-{run}")),
            text: text.into(),
            attachments: Vec::new(),
            context: None,
        }
    }

    #[gpui_kit::test]
    fn queued_messages_show_above_the_composer_and_can_be_removed_steered_or_edited(
        cx: &mut TestAppContext,
    ) {
        let (window, workspace, commands, tx) = open_composer(cx);
        make_running(cx, window, &workspace, &tx);
        tx.try_send(Update::QueueLoaded {
            thread_id: ThreadId::new("t-relay"),
            queue: ThreadQueue {
                messages: vec![queued("r1", "first thing"), queued("r2", "second thing")],
                can_promote: true,
                ..ThreadQueue::default()
            },
        })
        .unwrap();
        cx.run_until_parked();
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("queued-messages").is_some());
            assert!(window.try_find("queued-row-r1").is_some());
            assert!(window.try_find("queued-row-r2").is_some());
            // Not sendable now: the agent is still working.
            assert!(window.try_find("queued-send-now-r1").is_none());
            window.click("queued-remove-r1", cx);
        });
        step_in(cx, window, &|window, cx| {
            window.click("queued-steer-r2", cx);
        });
        let sent = commands.borrow().clone();
        assert!(
            matches!(
                &sent[..],
                [
                    Command::CancelQueuedRun { run_id: a, .. },
                    Command::SteerQueuedRun { run_id: b, .. }
                ] if a == "r1" && b == "r2"
            ),
            "{sent:?}"
        );
        commands.borrow_mut().clear();

        step_in(cx, window, &|window, cx| window.click("queued-edit-r2", cx));
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert_eq!(workspace.read(cx).composer_value(cx), "second thing");
            assert!(window.try_find("queued-editing").is_some());
            window.input("!", cx);
        });
        step_in(cx, window, &|window, cx| window.press("enter", cx));
        let sent = commands.borrow().clone();
        assert!(
            matches!(
                &sent[..],
                [Command::EditQueuedRun { run_id, text, .. }]
                    if run_id == "r2" && text == "second thing!"
            ),
            "{sent:?}"
        );
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("queued-editing").is_none());
            assert_eq!(workspace.read(cx).composer_value(cx), "");
        });
    }

    #[gpui_kit::test]
    fn a_stopped_threads_queue_offers_send_now_and_cancelling_an_edit_restores_the_draft(
        cx: &mut TestAppContext,
    ) {
        let (window, workspace, commands, tx) = open_composer(cx);
        tx.try_send(Update::QueueLoaded {
            thread_id: ThreadId::new("t-relay"),
            queue: ThreadQueue {
                messages: vec![queued("r1", "first thing")],
                can_send_now: true,
                held: true,
                ..ThreadQueue::default()
            },
        })
        .unwrap();
        cx.run_until_parked();
        step_in(cx, window, &|window, cx| window.input("my draft", cx));
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("queued-steer-r1").is_none());
            window.click("queued-edit-r1", cx);
        });
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert_eq!(workspace.read(cx).composer_value(cx), "first thing");
            window.click("queued-edit-cancel", cx);
        });
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            assert_eq!(workspace.read(cx).composer_value(cx), "my draft");
            window.click("queued-send-now-r1", cx);
        });
        let sent = commands.borrow().clone();
        assert!(
            matches!(&sent[..], [Command::StartQueuedRun { run_id, .. }] if run_id == "r1"),
            "{sent:?}"
        );
    }
}

/// Opens the workspace as if on `platform` with the window decorated by `decorations`, and
/// reports which of the window controls (minimise, maximise, close) were drawn.
fn window_controls_drawn(
    cx: &mut TestAppContext,
    platform: kiln_app::ui::Platform,
    decorations: gpui_kit::Decorations,
) -> Vec<&'static str> {
    let (window, _, _) = open(cx);
    cx.update(|cx| kiln_app::ui::set_window_platform(platform, cx));
    cx.simulate_window_decorations_change(window.into(), decorations);
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        ["window-minimize", "window-maximize", "window-close"]
            .into_iter()
            .filter(|id| window.try_find(*id).is_some())
            .collect()
    })
    .unwrap()
}

#[gpui_kit::test]
fn linux_with_client_decorations_draws_its_own_window_controls(cx: &mut TestAppContext) {
    let drawn = window_controls_drawn(
        cx,
        kiln_app::ui::Platform::Linux,
        gpui_kit::Decorations::Client {
            tiling: Default::default(),
        },
    );
    assert_eq!(
        drawn,
        ["window-minimize", "window-maximize", "window-close"]
    );
}

#[gpui_kit::test]
fn linux_with_server_decorations_leaves_the_controls_to_the_window_manager(
    cx: &mut TestAppContext,
) {
    let drawn = window_controls_drawn(
        cx,
        kiln_app::ui::Platform::Linux,
        gpui_kit::Decorations::Server,
    );
    assert!(drawn.is_empty(), "{drawn:?}");
}

#[gpui_kit::test]
fn macos_keeps_its_traffic_lights(cx: &mut TestAppContext) {
    let drawn = window_controls_drawn(
        cx,
        kiln_app::ui::Platform::Mac,
        gpui_kit::Decorations::Client {
            tiling: Default::default(),
        },
    );
    assert!(drawn.is_empty(), "{drawn:?}");
}

#[gpui_kit::test]
fn the_close_control_closes_the_window(cx: &mut TestAppContext) {
    let (window, _, _) = open(cx);
    cx.update(|cx| kiln_app::ui::set_window_platform(kiln_app::ui::Platform::Linux, cx));
    cx.simulate_window_decorations_change(
        window.into(),
        gpui_kit::Decorations::Client {
            tiling: Default::default(),
        },
    );
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("window-close", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(cx.update_window(window.into(), |_, _, _| ()).is_err());
}

#[gpui_kit::test]
fn buttons_in_our_title_bar_take_their_clicks_without_zooming_the_window(cx: &mut TestAppContext) {
    // A double-click on the bar itself maximises the window (the test window can't, and
    // panics if asked), so this passes only if the button keeps its presses to itself.
    let (window, workspace, _) = open(cx);
    cx.update(|cx| kiln_app::ui::set_window_platform(kiln_app::ui::Platform::Linux, cx));
    cx.simulate_window_decorations_change(
        window.into(),
        gpui_kit::Decorations::Client {
            tiling: Default::default(),
        },
    );
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        let was_open = workspace.read(cx).right_panel_open();
        window.click("toggle-right-panel", cx);
        assert_ne!(workspace.read(cx).right_panel_open(), was_open);
        window.double_click("toggle-right-panel", cx);
    })
    .unwrap();
}

/// A long conversation in the selected thread, scrolled up from its end so the wheel can move
/// it either way.
fn long_conversation_scrolled_mid_way(
    cx: &mut TestAppContext,
    window: WindowHandle<Root>,
    pushed: &Pushed,
) {
    use kiln_app::model::{ItemId, ItemKind, TranscriptItem};
    let tx = pushed.borrow().clone().unwrap();
    let items = (0..80)
        .map(|i| TranscriptItem {
            turn: Default::default(),
            id: ItemId::new(format!("long-{i}")),
            created_at: Utc::now(),
            kind: ItemKind::AssistantMessage {
                markdown: format!("Message {i}: a paragraph that takes up a line or so."),
                streaming: false,
            },
        })
        .map(Arc::new)
        .collect();
    tx.try_send(Update::TranscriptLoaded {
        thread_id: ThreadId::new("t-sidebar"),
        items,
    })
    .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.scroll("transcript", wheel(600.), cx);
        window.render_frame(cx);
    });
}

fn wheel(y: f32) -> gpui_kit::ScrollDelta {
    gpui_kit::ScrollDelta::Pixels(Point {
        x: px(0.),
        y: px(y),
    })
}

fn top_of(window: &gpui_kit::Window, id: &'static str) -> f32 {
    f32::from(window.find(id).bounds().origin.y)
}

#[gpui_kit::test]
fn a_dialog_takes_the_scroll_wheel_and_the_conversation_behind_stays_put(cx: &mut TestAppContext) {
    // Short enough that a settings section scrolls.
    let (window, workspace, _, _, pushed) = open_sized(cx, size(px(1200.), px(460.)));
    long_conversation_scrolled_mid_way(cx, window, &pushed);
    let before = cx.read(|cx| workspace.read(cx).transcript_scroll_top());
    assert_ne!(
        before,
        (0, px(0.)),
        "the transcript is scrolled away from its top"
    );

    step_in(cx, window, &|window, cx| {
        window.click("open-settings", cx);
        window.render_frame(cx);
        // Environments is longer than the window: its pane scrolls, and the nav stays put.
        window.click("settings-nav-connections", cx);
        window.render_frame(cx);
        let (row_top, nav_top) = (
            top_of(window, "settings-machines"),
            top_of(window, "settings-nav-general"),
        );
        window.scroll("settings-content", wheel(-200.), cx);
        window.render_frame(cx);
        assert!(
            top_of(window, "settings-machines") < row_top,
            "the section scrolls"
        );
        assert_eq!(top_of(window, "settings-nav-general"), nav_top);
    });
    assert_eq!(
        cx.read(|cx| workspace.read(cx).transcript_scroll_top()),
        before,
        "the conversation behind the dialog does not scroll"
    );

    // Clicking the dimmed backdrop (outside the card) still closes it.
    step_in(cx, window, &|window, cx| {
        window.click_at(
            "settings-backdrop",
            Point {
                x: px(10.),
                y: px(10.),
            },
            cx,
        );
        window.render_frame(cx);
    });
    assert!(!cx.read(|cx| workspace.read(cx).settings_open()));
}

#[gpui_kit::test]
fn the_add_environment_dialog_keeps_the_scroll_wheel_from_the_conversation(
    cx: &mut TestAppContext,
) {
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    long_conversation_scrolled_mid_way(cx, window, &pushed);
    let before = cx.read(|cx| workspace.read(cx).transcript_scroll_top());

    step_in(cx, window, &|window, cx| {
        window.click("add-environment-button", cx);
        window.render_frame(cx);
        window.scroll("add-environment", wheel(-200.), cx);
        window.render_frame(cx);
        assert!(window.try_find("add-environment").is_some());
    });
    assert_eq!(
        cx.read(|cx| workspace.read(cx).transcript_scroll_top()),
        before,
        "the conversation behind the dialog does not scroll"
    );

    step_in(cx, window, &|window, cx| {
        window.click_at(
            "add-environment-backdrop",
            Point {
                x: px(10.),
                y: px(10.),
            },
            cx,
        );
        window.render_frame(cx);
        assert!(window.try_find("add-environment").is_none());
    });
}

#[gpui_kit::test]
fn a_finished_turn_shows_collapsed_and_opens_on_click(cx: &mut TestAppContext) {
    // The demo's "Review the migration plan" turn: commands, a thread read, a delegated task and
    // an edit before its answer.
    let (window, workspace, _, _, _) = open_sized(cx, size(px(1200.), px(1400.)));
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click("thread-t-review", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("turn-fold-run-r1").is_some(),
            "a Worked-for row"
        );
        assert!(
            window.try_find("message-r2").is_some(),
            "the final answer shows"
        );
        assert!(
            window.try_find("message-r1a").is_none(),
            "the commentary before it is folded"
        );
        assert!(
            window.try_find("work-group-r1b").is_none(),
            "so is the work"
        );

        window.click("turn-fold-run-r1", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("message-r1a").is_some(),
            "open: the commentary"
        );
        assert!(
            window.try_find("work-group-r1b").is_some(),
            "open: the tool group"
        );
        assert!(
            window.try_find("task-card-task-layout").is_some(),
            "open: the delegated task's card"
        );
        assert!(
            window.try_find("item-r1e").is_none(),
            "the delegate_task call itself gives way to its card"
        );
    });
    let labels = cx.read(|cx| {
        let state = workspace.read(cx).state();
        state.timeline_rows(&ThreadId::new("t-review"))
    });
    assert!(
        labels.iter().any(|row| matches!(row,
            kiln_app::model::timeline::TimelineRow::WorkGroup { summary, .. }
                if summary == "Ran 2 commands and read 1 thread")),
        "{labels:#?}"
    );

    step_in(cx, window, &|window, cx| {
        // The group opens into one line per call.
        window.click("work-group-r1b", cx);
        window.render_frame(cx);
        assert!(window.try_find("item-r1b").is_some());
        assert!(window.try_find("item-r1d").is_some());
        // Clicking the fold again closes the turn.
        window.click("turn-fold-run-r1", cx);
        window.render_frame(cx);
        assert!(window.try_find("message-r1a").is_none());
        assert!(window.try_find("message-r2").is_some());
    });
}

#[gpui_kit::test]
fn a_task_card_opens_the_tasks_thread(cx: &mut TestAppContext) {
    use gpui_kit::test::TestQueryExt as _;
    let (window, workspace, _, _, _) = open_sized(cx, size(px(1200.), px(1400.)));
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click("thread-t-review", cx);
        window.render_frame(cx);
        window.click("turn-fold-run-r1", cx);
        window.render_frame(cx);
        // SUB1: the card is a button named as T3 names it, whose accessible Click is `on_click`.
        let card = window.find_by_label("Open Measure row heights at 3 widths");
        assert_eq!(card.role(), Some(gpui::Role::Button));
        window.click("task-card-task-layout", cx);
        assert_eq!(
            workspace.read(cx).state().selected(),
            Some(&ThreadId::new("t-task-layout"))
        );
    });
}

/// SUB1: a subagent its provider runs (as a real T3 server pushes one: `subagent` lineage,
/// `creationSource: provider`) has no composer. T3's subagent bar stands there: its model, how
/// it is going, "Runs on its own", and "Open parent", which goes back to the parent.
#[gpui_kit::test]
fn a_provider_native_subagent_shows_the_subagent_bar_instead_of_the_composer(
    cx: &mut TestAppContext,
) {
    use gpui_kit::test::TestQueryExt as _;
    use kiln_app::model::subagent_bar::{SubagentRun, SubagentState};
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    let mut native = workspace.read_with(cx, |ws, _| {
        ws.state()
            .thread(&ThreadId::new("t-task-layout"))
            .unwrap()
            .clone()
    });
    native.id = ThreadId::new("thread:subagent:add636937efecf79");
    native.title = "Explore the parser".into();
    native.model = kiln_app::model::ModelSelection::new(
        kiln_app::model::ProviderKind::ClaudeAgent,
        "claude-haiku-4-5",
    );
    native.lineage.provider_created = true;
    tx.try_send(Update::ThreadUpserted(native.clone())).unwrap();
    let started = chrono::Utc::now() - chrono::Duration::seconds(30);
    tx.try_send(Update::SubagentRunLoaded {
        thread_id: native.id.clone(),
        run: Some(SubagentRun {
            state: SubagentState::Working,
            started_at: Some(started),
            completed_at: None,
        }),
    })
    .unwrap();
    cx.run_until_parked();

    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        // A delegated task keeps its composer.
        window.click("thread-t-sidebar", cx);
        window.render_frame(cx);
        assert!(window.try_find("composer-card").is_some());
        assert!(window.try_find("subagent-bar").is_none());
    });
    step_in(cx, window, &|window, cx| {
        workspace.update(cx, |ws, cx| ws.select_thread(&native.id, window, cx));
        window.render_frame(cx);
        assert!(window.try_find("composer-card").is_none(), "no composer");
        assert!(window.try_find("subagent-bar").is_some());
        assert!(window.try_find("back-to-parent").is_some());
        let status = window.find_by_label("Claude Haiku 4.5 subagent: Working");
        assert_eq!(status.role(), Some(gpui::Role::Status));
        let open_parent = window.find_by_label("Open parent");
        assert_eq!(open_parent.role(), Some(gpui::Role::Button));
    });
    let status = workspace.read_with(cx, |ws, _| {
        ws.state()
            .subagent_bar(&native.id)
            .unwrap()
            .status(started + chrono::Duration::seconds(30))
    });
    assert_eq!(status, "Working 30s");

    // It finishes: the line says so.
    tx.try_send(Update::SubagentRunLoaded {
        thread_id: native.id.clone(),
        run: Some(SubagentRun {
            state: SubagentState::Completed,
            started_at: Some(started),
            completed_at: Some(started + chrono::Duration::seconds(12)),
        }),
    })
    .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(
            window
                .try_find_by_label("Claude Haiku 4.5 subagent: Completed")
                .is_some()
        );
        window.click("subagent-open-parent", cx);
        window.render_frame(cx);
    });
    assert_eq!(
        workspace.read_with(cx, |ws, _| ws.state().selected().cloned()),
        Some(ThreadId::new("t-sidebar"))
    );
}

#[gpui_kit::test]
fn settings_show_one_section_at_a_time_picked_from_the_nav(cx: &mut TestAppContext) {
    let (window, workspace, _) = open(cx);
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click("open-settings", cx);
        window.render_frame(cx);
        // General first: its settings, and no other section's.
        assert!(window.try_find("settings-nav-general").is_some());
        assert!(window.try_find("settings-notifications").is_some());
        assert!(window.try_find("theme-dark").is_none());

        window.click("settings-nav-appearance", cx);
        window.render_frame(cx);
        assert!(window.try_find("theme-dark").is_some());
        assert!(window.try_find("settings-notifications").is_none());

        // The arrow keys step through the nav.
        window.press("down", cx);
        window.render_frame(cx);
        assert!(window.try_find("settings-follow-up").is_some(), "Chat");
        window.press("down", cx);
        window.render_frame(cx);
        assert!(window.try_find("settings-keyboard-shortcuts").is_some());
        window.press("down", cx);
        window.render_frame(cx);
        assert!(window.try_find("settings-providers").is_some(), "Providers");
        window.press("down", cx);
        window.render_frame(cx);
        assert!(window.try_find("usage-page").is_some(), "Usage");
        window.press("down", cx);
        window.render_frame(cx);
        assert!(window.try_find("default-model").is_some(), "Threads");
        window.press("up", cx);
        window.press("up", cx);
        window.press("up", cx);
        window.press("up", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("settings-follow-up").is_some(),
            "Chat again"
        );

        // Closed and opened again, Settings is where it was left.
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(!workspace.read(cx).settings_open());
        window.click("open-settings", cx);
        window.render_frame(cx);
        assert!(window.try_find("settings-follow-up").is_some());
    });
}

#[gpui_kit::test]
fn settings_show_platform_keyboard_shortcuts(cx: &mut TestAppContext) {
    let (window, _, _) = open(cx);
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click("open-settings", cx);
        window.render_frame(cx);
        window.click("settings-nav-keyboard-shortcuts", cx);
        window.render_frame(cx);
        let text = gpui_kit::base::test_support::texts(window);
        for expected in if cfg!(target_os = "macos") {
            ["Keyboard Shortcuts", "Open File by Name", "⌘P", "⌘F"]
        } else {
            [
                "Keyboard Shortcuts",
                "Open File by Name",
                "Ctrl+P",
                "Ctrl+F",
            ]
        } {
            assert!(
                text.iter().any(|entry| entry.text() == expected),
                "{expected}"
            );
        }
    });
}

#[gpui_kit::test]
fn an_entry_point_opens_settings_at_its_section(cx: &mut TestAppContext) {
    use kiln_app::model::settings_nav::SettingsSection;
    let (window, workspace, _) = open(cx);
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |ws, cx| {
            ws.open_settings_at(SettingsSection::Environments, window, cx)
        });
        window.render_frame(cx);
        assert!(window.try_find("settings-import").is_some());
        assert!(window.try_find("settings-machines").is_some());
        // Labs' description links back to the Environments section, as T3's links to Connections.
        window.click("settings-nav-labs", cx);
        window.render_frame(cx);
        assert!(window.try_find("settings-import").is_none());
        window.click("labs-open-connections", cx);
        window.render_frame(cx);
        assert!(window.try_find("settings-import").is_some());
    });
}

/// ORC6: Settings → Threads → Usage limits switches T3's two server settings.
#[gpui_kit::test]
fn the_usage_limit_switches_change_this_computers_server_settings(cx: &mut TestAppContext) {
    let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::LimitRecoverySettings(LimitRecoverySettings {
        auto_resume: false,
        snooze: true,
    }))
    .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click("open-settings", cx);
        window.render_frame(cx);
        window.click("settings-nav-threads", cx);
        window.render_frame(cx);
        assert!(
            window
                .try_find("settings-auto-resume-limited-threads")
                .is_some()
        );
        assert!(window.try_find("settings-snooze-limited-threads").is_some());
        commands.borrow_mut().clear();
        window.click("settings-auto-resume-limited-threads-switch", cx);
        window.render_frame(cx);
        window.click("settings-snooze-limited-threads-switch", cx);
        window.render_frame(cx);
    });
    assert_eq!(
        commands.borrow().clone(),
        vec![
            Command::SetLimitRecoverySetting {
                setting: LimitRecoverySetting::AutoResume,
                enabled: true
            },
            Command::SetLimitRecoverySetting {
                setting: LimitRecoverySetting::Snooze,
                enabled: false
            },
        ]
    );
    assert_eq!(
        cx.read(|cx| workspace.read(cx).state().limit_recovery_settings()),
        Some(LimitRecoverySettings {
            auto_resume: true,
            snooze: false
        })
    );
}

/// WT1: Settings → Threads → Worktrees: a switch that has this computer's server make and remove
/// worktrees with worktrunk (`worktreeManager`).
#[gpui_kit::test]
fn the_worktrunk_switch_changes_this_computers_server_setting(cx: &mut TestAppContext) {
    let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click("open-settings", cx);
        window.render_frame(cx);
        window.click("settings-nav-threads", cx);
        window.render_frame(cx);
        assert!(window.try_find("settings-worktrunk").is_some());
    });
    // Until the server reports, the switch waits.
    assert_eq!(
        cx.read(|cx| workspace.read(cx).state().worktrunk_enabled()),
        None
    );
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::WorktrunkSetting(false)).unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        commands.borrow_mut().clear();
        window.click("settings-worktrunk-switch", cx);
        window.render_frame(cx);
    });
    assert_eq!(
        commands.borrow().clone(),
        vec![Command::SetWorktrunk { enabled: true }]
    );
    assert_eq!(
        cx.read(|cx| workspace.read(cx).state().worktrunk_enabled()),
        Some(true)
    );
}

#[gpui_kit::test]
fn the_labs_switch_turns_linked_environments_on_for_this_computers_server(cx: &mut TestAppContext) {
    let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::LinkedEnvironmentsSetting(false))
        .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click("open-settings", cx);
        window.render_frame(cx);
        window.click("settings-nav-labs", cx);
        window.render_frame(cx);
        assert!(window.try_find("labs-linked-environments").is_some());
        commands.borrow_mut().clear();
        window.click("labs-linked-environments-switch", cx);
        window.render_frame(cx);
    });
    assert_eq!(
        commands.borrow().clone(),
        vec![Command::SetLinkedEnvironments { enabled: true }]
    );
    assert_eq!(
        cx.read(|cx| workspace.read(cx).state().linked_environments_enabled()),
        Some(true)
    );
    // Off, the Environments section says where to turn it on.
    tx.try_send(Update::LinkedEnvironmentsSetting(false))
        .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click("settings-nav-connections", cx);
        window.render_frame(cx);
        window.click("linked-environments-off-open-labs", cx);
        window.render_frame(cx);
        assert!(window.try_find("labs-linked-environments").is_some());
    });
}

/// Your own messages' text can be selected, as the agent's can, and every message (yours and
/// finished replies) has a copy button underneath that copies its whole text.
#[gpui_kit::test]
fn messages_are_selectable_and_copy_their_whole_text(cx: &mut TestAppContext) {
    use kiln_app::model::{ItemId, ItemKind, TranscriptItem};
    let (window, _workspace, _, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    let item = |id: &str, kind: ItemKind| {
        Arc::new(TranscriptItem {
            turn: Default::default(),
            id: ItemId::new(id),
            created_at: Utc::now(),
            kind,
        })
    };
    let asked = "Please look at [build.rs](crates/app/build.rs) for me";
    tx.try_send(Update::TranscriptLoaded {
        thread_id: ThreadId::new("t-sidebar"),
        items: vec![
            item(
                "u1",
                ItemKind::UserMessage {
                    text: asked.into(),
                    attachments: vec![],
                    context: Vec::new(),
                },
            ),
            item(
                "a1",
                ItemKind::AssistantMessage {
                    markdown: "Done: **all** good.".into(),
                    streaming: false,
                },
            ),
            item(
                "a2",
                ItemKind::AssistantMessage {
                    markdown: "Still writ".into(),
                    streaming: true,
                },
            ),
        ],
    })
    .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        // A word of your message selects like any reply's: its first, just past the padding (the
        // bubble's middle may be a space now that it fits its text).
        let middle = window.find("user-text-u1").bounds().size.height / 2.;
        window.click_with_options(
            "user-text-u1",
            gpui_kit::test::ClickOptions::new()
                .with_count(2)
                .with_offset(gpui::point(px(24.), middle)),
            cx,
        );
        window.render_frame(cx);
        let selected = gpui_kit::base::TextSelection::selected_text(window, cx);
        assert_eq!(selected.trim(), "Please", "{selected:?}");
        // Your message's copy button sits under its right edge; a reply's under its left.
        let bubble = window.find("user-text-u1").bounds();
        let copy_user = window.find("copy-message-u1").bounds();
        assert_eq!(
            copy_user.right(),
            bubble.right(),
            "{copy_user:?} {bubble:?}"
        );
        assert!(copy_user.top() >= bubble.bottom());
        let reply = window.find("message-a1").bounds();
        let copy_reply = window.find("copy-message-a1").bounds();
        assert_eq!(copy_reply.left(), reply.left(), "{copy_reply:?} {reply:?}");
        // Each says what it copies to a screen reader.
        let copy_user = window.find("copy-message-u1");
        assert_eq!(copy_user.label(), Some("Copy message"));
        assert_eq!(copy_user.role(), Some(gpui::Role::Button));
        let copy_reply = window.find("copy-message-a1");
        assert_eq!(copy_reply.label(), Some("Copy response"));
        // A reply still being written has nothing to copy yet.
        assert!(window.try_find("copy-message-a2").is_none());
        window.click("copy-message-u1", cx);
    });
    assert_eq!(
        cx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
        Some(asked),
        "the message as sent"
    );
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click("copy-message-a1", cx);
    });
    assert_eq!(
        cx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
        Some("Done: **all** good."),
        "the reply's markdown"
    );
}

/// Your message's bubble is as wide as its text: a word stays on one line, and only text wider
/// than the bubble's limit (four fifths of the transcript column) wraps.
#[gpui_kit::test]
fn user_bubbles_fit_short_text_on_one_line_and_wrap_long_text(cx: &mut TestAppContext) {
    use kiln_app::model::{ItemId, ItemKind, TranscriptItem};
    let (window, _workspace, _, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    let user = |id: &str, text: &str| {
        Arc::new(TranscriptItem {
            turn: Default::default(),
            id: ItemId::new(id),
            created_at: Utc::now(),
            kind: ItemKind::UserMessage {
                text: text.into(),
                attachments: vec![],
                context: Vec::new(),
            },
        })
    };
    let long = "word ".repeat(80);
    tx.try_send(Update::TranscriptLoaded {
        thread_id: ThreadId::new("t-sidebar"),
        items: vec![
            user("u1", "hi"),
            user("u2", "/context"),
            user("u3", long.trim()),
        ],
    })
    .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        let hi = window.find("user-text-u1").bounds();
        let context = window.find("user-text-u2").bounds();
        let long = window.find("user-text-u3").bounds();
        // One line each: as tall as one another, and "/context" wider than "hi".
        assert_eq!(hi.size.height, context.size.height, "{hi:?} {context:?}");
        assert!(context.size.width > hi.size.width, "{hi:?} {context:?}");
        // The long one wraps onto several lines at its limit, still right-aligned with the others.
        assert!(long.size.height > hi.size.height * 2., "{long:?} {hi:?}");
        assert!(
            long.size.width > context.size.width * 3.,
            "{long:?} {context:?}"
        );
        assert_eq!(long.right(), hi.right(), "{long:?} {hi:?}");
        // Four fifths of the column (the transcript's width, capped at its 736 px maximum).
        let transcript = window.find("transcript").bounds();
        let column = f32::from(transcript.size.width).min(736.);
        let ratio = f32::from(long.size.width) / column;
        assert!(
            (0.7..=0.81).contains(&ratio),
            "{ratio} {long:?} {transcript:?}"
        );
    });
}

/// A page `html_render` showed is a card: it asks once for a picture of the page (drawn with
/// headless Chrome by the backend), shows it as an image when it comes, and opens the live page
/// in the browser from its button.
#[gpui_kit::test]
fn an_html_render_item_shows_as_an_image_card(cx: &mut TestAppContext) {
    use kiln_app::model::{ItemId, ItemKind, TranscriptItem};
    let (window, _workspace, commands, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::TranscriptLoaded {
        thread_id: ThreadId::new("t-sidebar"),
        items: vec![Arc::new(TranscriptItem {
            turn: Default::default(),
            id: ItemId::new("render-1"),
            created_at: Utc::now(),
            kind: ItemKind::HtmlRender(kiln_html::HtmlRenderReference {
                attachment_id: "t-sidebar-0457b914-3208-48de-86a6-71531af65cd9-html".into(),
                title: "Revenue".into(),
                height: 240,
                heights: None,
            }),
        })],
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("html-render-render-1").is_some());
        assert!(
            window.try_find("html-render-image-render-1").is_none(),
            "not drawn yet"
        );
        window.render_frame(cx);
    })
    .unwrap();
    let loads: Vec<_> = commands
        .borrow()
        .iter()
        .filter_map(|c| match c {
            Command::LoadHtmlRender {
                thread_id,
                attachment_id,
                title,
                appearance,
            } => Some((
                thread_id.clone(),
                attachment_id.clone(),
                title.clone(),
                *appearance,
            )),
            _ => None,
        })
        .collect();
    assert_eq!(loads.len(), 1, "asked once: {loads:?}");
    let (thread_id, attachment_id, title, appearance) = loads[0].clone();
    assert_eq!(
        (thread_id.as_str(), title.as_str()),
        ("t-sidebar", "Revenue")
    );

    // A 4×2 PNG: the card keeps its 2:1 shape.
    const PNG: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, b'I', b'H', b'D', b'R', 0,
        0, 0, 4, 0, 0, 0, 2, 8, 2, 0, 0, 0,
    ];
    tx.try_send(Update::AttachmentLoaded {
        attachment_id: kiln_app::model::html_render_key(&attachment_id, appearance),
        result: Ok(std::sync::Arc::from(PNG)),
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        let image = window
            .try_find("html-render-image-render-1")
            .expect("the picture is shown");
        let bounds = image.bounds();
        assert!(
            (bounds.size.width / bounds.size.height - 2.0).abs() < 0.05,
            "{bounds:?}"
        );
        window.click("html-open-render-1", cx);
    })
    .unwrap();
    assert!(commands.borrow().iter().any(|c| matches!(
        c,
        Command::OpenHtmlRender { attachment_id: id, title, .. }
            if id == &attachment_id && title == "Revenue"
    )));
}

#[gpui_kit::test]
fn a_link_request_card_answers_with_the_hinted_link_or_declines(cx: &mut TestAppContext) {
    use kiln_app::model::{
        ItemId, ItemKind, LinkAccess, LinkAnswer, LinkCard, LinkCardStatus, LinkStatus,
        LinkedEnvironment, TranscriptItem,
    };
    let (window, _workspace, commands, _, pushed) = open_sized(cx, size(px(1200.), px(1400.)));
    let tx = pushed.borrow().clone().unwrap();
    let card = |id: &str| TranscriptItem {
        turn: Default::default(),
        id: ItemId::new(id),
        created_at: Utc::now(),
        kind: ItemKind::LinkRequest(LinkCard {
            turn_item_id: id.into(),
            url: None,
            reason: "To run the tests on Linux".into(),
            environment_id: None,
            hint: Some("linux".into()),
            requested_access: Some(LinkAccess::Auto),
            status: LinkCardStatus::Pending,
            linked_label: None,
            linked_access: None,
            failure: None,
        }),
    };
    tx.try_send(Update::LinksLoaded(vec![LinkedEnvironment {
        environment_id: "env-linux".into(),
        label: "linux-box".into(),
        urls: vec![],
        access: LinkAccess::Auto,
        status: LinkStatus::Reachable,
        expires_at: None,
        last_error: None,
    }]))
    .unwrap();
    let thread = ThreadId::new("t-flaky");
    tx.try_send(Update::ItemUpserted {
        thread_id: thread.clone(),
        item: Arc::new(card("card-1")),
    })
    .unwrap();
    cx.run_until_parked();
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    step(cx, &|window, cx| {
        window.render_frame(cx);
        window.click("thread-t-flaky", cx);
        window.render_frame(cx);
        assert!(window.try_find("link-card").is_some());
        // The hint picked the existing link, so no code is needed.
        assert!(window.try_find("link-card-machine-env-linux").is_some());
        window.click("link-card-link", cx);
        window.render_frame(cx);
        assert!(window.try_find("link-card").is_none(), "answered");
    });
    tx.try_send(Update::ItemUpserted {
        thread_id: thread.clone(),
        item: Arc::new(card("card-2")),
    })
    .unwrap();
    cx.run_until_parked();
    step(cx, &|window, cx| {
        window.render_frame(cx);
        // "Another machine" needs an address and a code: Link waits for them.
        window.click("link-card-machine-other", cx);
        window.render_frame(cx);
        window.click("link-card-link", cx);
        window.render_frame(cx);
        assert!(window.try_find("link-card").is_some(), "not ready");
        window.click("link-card-decline", cx);
        window.render_frame(cx);
        assert!(window.try_find("link-card").is_none(), "declined");
    });
    let sent: Vec<_> = commands
        .borrow()
        .iter()
        .filter(|c| matches!(c, Command::AnswerLinkRequest { .. }))
        .cloned()
        .collect();
    assert_eq!(
        sent,
        vec![
            Command::AnswerLinkRequest {
                thread_id: thread.clone(),
                turn_item_id: "card-1".into(),
                answer: LinkAnswer::UseExisting {
                    environment_id: "env-linux".into()
                },
            },
            Command::AnswerLinkRequest {
                thread_id: thread,
                turn_item_id: "card-2".into(),
                answer: LinkAnswer::Decline,
            },
        ]
    );
}

#[gpui_kit::test]
fn linking_both_ways_asks_the_other_machine_to_link_back_and_shows_how_it_went(
    cx: &mut TestAppContext,
) {
    use kiln_app::model::LinkAccess;
    let (window, _workspace, commands, _, pushed) = open_sized(cx, size(px(1200.), px(1600.)));
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    step(cx, &|window, cx| {
        window.render_frame(cx);
        window.click("open-settings", cx);
        window.render_frame(cx);
        window.click("settings-nav-connections", cx);
        window.render_frame(cx);
        window.click("settings-link-target", cx);
        window.input("100.64.0.5:3774", cx);
        window.click("settings-link-code", cx);
        window.input("ABCD-EFGH", cx);
        window.click("link-access-full-access", cx);
        window.render_frame(cx);
        assert!(window.try_find("link-back-access-auto").is_none(), "off");
        window.click("settings-link-back", cx);
        window.render_frame(cx);
        window.click("link-back-access-auto", cx);
        window.render_frame(cx);
        window.click("settings-link-environment", cx);
        window.render_frame(cx);
    });
    let sent: Vec<_> = commands
        .borrow()
        .iter()
        .filter(|c| matches!(c, Command::LinkEnvironment { .. }))
        .cloned()
        .collect();
    assert_eq!(
        sent,
        vec![Command::LinkEnvironment {
            target: "100.64.0.5:3774".into(),
            code: Some("ABCD-EFGH".into()),
            access: LinkAccess::FullAccess,
            link_back: Some(LinkAccess::Auto),
        }]
    );
    // The link stands; the other machine could not link back, and says where to do it.
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::LinkEnvironmentFinished {
        error: None,
        notice: Some("The other machine doesn't support linking back; link it from there.".into()),
    })
    .unwrap();
    cx.run_until_parked();
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("settings-link-notice").is_some());
    });
}

#[gpui_kit::test]
fn an_access_request_prompts_part_by_part_and_is_approved_as_narrowed_here(
    cx: &mut TestAppContext,
) {
    use kiln_app::model::{AccessParts, AccessRequests, IncomingAccessRequest, LinkAccess};
    let (window, _workspace, commands, _, pushed) = open_sized(cx, size(px(1200.), px(1000.)));
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("access-request-prompt").is_none());
    });
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::AccessRequestsChanged(AccessRequests {
        enabled: true,
        incoming: vec![IncomingAccessRequest {
            request_id: "r1".into(),
            environment_id: "env-mac".into(),
            label: "MacBook".into(),
            requested_access: LinkAccess::FullAccess,
            parts: AccessParts {
                environment: Some(LinkAccess::FullAccess),
                link: Some(LinkAccess::FullAccess),
                link_back: Some(LinkAccess::Auto),
            },
            source_address: "100.64.0.1".into(),
            tailscale_node: Some("macbook".into()),
        }],
        ..AccessRequests::default()
    }))
    .unwrap();
    cx.run_until_parked();
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("access-request-prompt").is_some());
        // Each part asked for, with its own checkbox and access.
        assert!(window.try_find("access-request-part-in-app").is_some());
        assert!(window.try_find("access-request-part-used-by-it").is_some());
        // Not shown in its app; its agents only read here; the link back as asked.
        window.click("access-request-part-in-app", cx);
        window.render_frame(cx);
        window.click("access-request-access-uses-it-read-only", cx);
        window.render_frame(cx);
        window.click("access-request-approve", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("access-request-prompt").is_none(),
            "answered"
        );
        // Settings → Sharing & access turns requests off.
        window.click("open-settings", cx);
        window.render_frame(cx);
        window.click("settings-nav-access", cx);
        window.render_frame(cx);
        assert!(window.try_find("settings-access-requests").is_some());
        window.click("allow-access-requests", cx);
        window.render_frame(cx);
    });
    let sent: Vec<_> = commands
        .borrow()
        .iter()
        .filter(|c| {
            matches!(
                c,
                Command::AnswerAccessRequest { .. } | Command::SetAccessRequestsEnabled(_)
            )
        })
        .cloned()
        .collect();
    assert_eq!(
        sent,
        vec![
            Command::AnswerAccessRequest {
                request_id: "r1".into(),
                approve: true,
                parts: AccessParts {
                    environment: None,
                    link: Some(LinkAccess::ReadOnly),
                    link_back: Some(LinkAccess::Auto),
                },
            },
            Command::SetAccessRequestsEnabled(false),
        ]
    );
}

/// PROV1: Settings → Providers lists this computer's server's provider instances and edits them
/// as T3's page does, each change a `providerInstanceMutation`.
fn provider_settings() -> kiln_app::model::providers::ProviderSettings {
    let provider = |id: &str, name: &str| {
        serde_json::json!({"instanceId": id, "driver": "claudeAgent", "displayName": name,
            "enabled": true, "installed": true, "version": "2.1.332", "status": "ready",
            "auth": {"status": "authenticated", "label": "Claude Max Subscription"},
            "checkedAt": Utc::now().to_rfc3339(),
            "models": [{"slug": "claude-sonnet-5-5", "name": "Claude Sonnet 5.5", "isCustom": false}]})
    };
    kiln_app::model::providers::ProviderSettings::from_config(
        &serde_json::json!({"providerInstances": {
            "claudeAgent_work": {"driver": "claudeAgent", "displayName": "Work",
                "environment": [{"name": "ANTHROPIC_API_KEY", "value": "", "sensitive": true,
                                 "valueRedacted": true}]}}}),
        &[
            provider("claudeAgent", "Claude"),
            provider("claudeAgent_work", "Work"),
        ],
    )
}

#[gpui_kit::test]
fn providers_update_the_same_instance_on_each_selected_environment(cx: &mut TestAppContext) {
    use kiln_app::model::{EnvironmentAccess, EnvironmentId};
    let (window, _, commands, _, pushed) = open_sized(cx, size(px(1200.), px(1600.)));
    let tx = pushed.borrow().clone().unwrap();
    let mut settings = provider_settings();
    settings.providers[0]["versionAdvisory"] = serde_json::json!({
        "status": "behind_latest", "currentVersion": "2.1.332",
        "latestVersion": "2.1.333", "canUpdate": true
    });
    for id in ["env-local", "env-devbox"] {
        tx.try_send(Update::ProviderSettings {
            environment_id: EnvironmentId::new(id),
            settings: settings.clone(),
        })
        .unwrap();
        tx.try_send(Update::MachineAccess {
            environment_id: EnvironmentId::new(id),
            access: EnvironmentAccess {
                scopes: Some(vec!["providers:manage".into()]),
                ..Default::default()
            },
        })
        .unwrap();
    }
    cx.run_until_parked();
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("open-settings", cx);
        window.render_frame(cx);
        window.click("settings-nav-providers", cx);
        window.render_frame(cx);
        window.click("provider-update-env-local-claudeAgent", cx);
        window.render_frame(cx);
        window.scroll("settings-content", wheel(-500.), cx);
        window.render_frame(cx);
        window.click("provider-update-env-devbox-claudeAgent", cx);
    })
    .unwrap();
    let commands = commands.borrow();
    let updates: Vec<_> = commands
        .iter()
        .filter_map(|command| match command {
            Command::UpdateProvider(target) => Some((
                target.environment_id.as_str(),
                target.driver.as_str(),
                target.instance_id.as_str(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        updates,
        [
            ("env-local", "claudeAgent", "claudeAgent"),
            ("env-devbox", "claudeAgent", "claudeAgent"),
        ]
    );
}

/// Settings → Providers with "claudeAgent" on env-local updatable by this app.
fn open_updatable_provider(
    cx: &mut TestAppContext,
    window: WindowHandle<Root>,
    tx: &async_channel::Sender<Update>,
) -> kiln_app::model::providers::ProviderSettings {
    use kiln_app::model::{EnvironmentAccess, EnvironmentId};
    let environment_id = EnvironmentId::new("env-local");
    let mut settings = provider_settings();
    settings.providers[0]["versionAdvisory"] = serde_json::json!({
        "status": "behind_latest", "latestVersion": "2.1.333", "canUpdate": true
    });
    tx.try_send(Update::ProviderSettings {
        environment_id: environment_id.clone(),
        settings: settings.clone(),
    })
    .unwrap();
    tx.try_send(Update::MachineAccess {
        environment_id,
        access: EnvironmentAccess {
            scopes: Some(vec!["providers:manage".into()]),
            ..Default::default()
        },
    })
    .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click("open-settings", cx);
        window.render_frame(cx);
        window.click("settings-nav-providers", cx);
        window.render_frame(cx);
    });
    settings
}

#[gpui_kit::test]
fn update_all_sends_one_batch(cx: &mut TestAppContext) {
    let (window, _, commands, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    open_updatable_provider(cx, window, &tx);
    step_in(cx, window, &|window, cx| {
        window.click("providers-update-all", cx);
    });
    let batches: Vec<_> = commands
        .borrow()
        .iter()
        .filter_map(|command| match command {
            Command::UpdateAllProviders(targets) => Some(targets.clone()),
            _ => None,
        })
        .collect();
    let [targets] = batches.as_slice() else {
        panic!("expected one batch, got {batches:?}");
    };
    assert_eq!(
        targets
            .iter()
            .map(|target| (target.environment_id.as_str(), target.instance_id.as_str()))
            .collect::<Vec<_>>(),
        [("env-local", "claudeAgent")],
    );
}

#[gpui_kit::test]
fn a_provider_request_error_shows_until_newer_settings_arrive(cx: &mut TestAppContext) {
    let (window, _, commands, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    let mut settings = open_updatable_provider(cx, window, &tx);
    step_in(cx, window, &|window, cx| {
        window.click("provider-update-env-local-claudeAgent", cx);
    });
    let target = commands
        .borrow()
        .iter()
        .find_map(|command| match command {
            Command::UpdateProvider(target) => Some(target.clone()),
            _ => None,
        })
        .expect("the click asks for the update");
    let shows = |cx: &mut TestAppContext, message: &str| {
        let mut found = false;
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            found = gpui_kit::base::test_support::texts(window)
                .iter()
                .any(|entry| entry.visible() && entry.text().contains(message));
        })
        .unwrap();
        found
    };
    let error = "Update request failed · Connection lost";

    tx.try_send(Update::ProviderUpdateFinished {
        target: target.clone(),
        error: Some("Connection lost".into()),
    })
    .unwrap();
    cx.run_until_parked();
    assert!(shows(cx, error));

    settings.providers[0]["updateState"] = serde_json::json!({"status": "succeeded"});
    tx.try_send(Update::ProviderSettings {
        environment_id: target.environment_id,
        settings,
    })
    .unwrap();
    cx.run_until_parked();
    assert!(shows(cx, "Update succeeded"));
    assert!(!shows(cx, error));
}

fn mutations(commands: &RefCell<Vec<Command>>) -> Vec<serde_json::Value> {
    commands
        .borrow()
        .iter()
        .filter_map(|c| match c {
            Command::MutateProviderInstance { mutation } => Some(mutation.clone()),
            _ => None,
        })
        .collect()
}

#[gpui_kit::test]
fn the_providers_page_lists_instances_and_switches_refreshes_and_deletes(cx: &mut TestAppContext) {
    let (window, _workspace, commands, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::ProviderSettings {
        environment_id: kiln_app::model::EnvironmentId::new("env-local"),
        settings: provider_settings(),
    })
    .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click("open-settings", cx);
        window.render_frame(cx);
        window.click("settings-nav-providers", cx);
        window.render_frame(cx);
        assert!(window.try_find("provider-row-claudeAgent").is_some());
        assert!(window.try_find("provider-row-claudeAgent_work").is_some());
        // The default instance is selected: its Runtime fields, no delete.
        assert!(window.try_find("provider-field-binaryPath").is_some());
        assert!(window.try_find("provider-delete").is_none());
        commands.borrow_mut().clear();
        window.click("provider-enable-claudeAgent", cx);
        window.render_frame(cx);
        window.click("providers-refresh", cx);
        window.render_frame(cx);
    });
    assert_eq!(
        mutations(&commands),
        [
            serde_json::json!({"operation": "upsert", "instanceId": "claudeAgent",
                            "instance": {"driver": "claudeAgent", "enabled": false}})
        ]
    );
    assert!(commands.borrow().contains(&Command::RefreshProviders));

    step_in(cx, window, &|window, cx| {
        window.click("provider-row-claudeAgent_work", cx);
        window.render_frame(cx);
        // The saved secret shows only that it is saved.
        assert!(window.try_find("provider-env-ANTHROPIC_API_KEY").is_some());
        commands.borrow_mut().clear();
        window.click("provider-delete", cx);
        window.render_frame(cx);
        assert!(window.try_find("provider-delete-confirm").is_some());
        window.click("provider-delete-yes", cx);
        window.render_frame(cx);
    });
    assert_eq!(
        mutations(&commands),
        [serde_json::json!({"operation": "remove", "instanceId": "claudeAgent_work"})]
    );
}

#[gpui_kit::test]
fn a_failed_provider_refresh_shows_its_error_and_the_checked_time_again(cx: &mut TestAppContext) {
    let (window, _, commands, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    let settings = open_updatable_provider(cx, window, &tx);
    let shows = |cx: &mut TestAppContext, message: &str| {
        let mut found = false;
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            found = gpui_kit::base::test_support::texts(window)
                .iter()
                .any(|entry| entry.visible() && entry.text().contains(message));
        })
        .unwrap();
        found
    };
    let refresh = |cx: &mut TestAppContext| {
        step_in(cx, window, &|window, cx| {
            window.click("providers-refresh", cx);
        });
    };
    // The refresh button's accessible name, which is what it says.
    let button = |cx: &mut TestAppContext| {
        let mut name = String::new();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            name = window.find("providers-refresh").label().unwrap().to_owned();
        })
        .unwrap();
        name
    };
    refresh(cx);
    assert!(commands.borrow().contains(&Command::RefreshProviders));
    assert!(button(cx) == "Refreshing providers");
    // One at a time, so an answer is never taken for another refresh's.
    commands.borrow_mut().clear();
    refresh(cx);
    assert!(!commands.borrow().contains(&Command::RefreshProviders));

    // Another change to the config is not the refresh's answer.
    tx.try_send(Update::ProviderSettings {
        environment_id: kiln_app::model::EnvironmentId::new("env-local"),
        settings,
    })
    .unwrap();
    cx.run_until_parked();
    assert!(button(cx) == "Refreshing providers");

    let error = "Could not refresh providers: Connection lost";
    tx.try_send(Update::ProvidersRefreshed(Err(error.into())))
        .unwrap();
    cx.run_until_parked();
    assert!(button(cx).starts_with("Checked"));
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("providers-refresh-error").is_some());
    });
    assert!(shows(cx, error));

    // Trying again clears the old error.
    refresh(cx);
    assert!(!shows(cx, error));
    tx.try_send(Update::ProvidersRefreshed(Err(error.into())))
        .unwrap();
    cx.run_until_parked();
    assert!(shows(cx, error));

    // An error does not wait for the next visit to Settings.
    step_in(cx, window, &|window, cx| {
        window.click("settings-close", cx);
        window.render_frame(cx);
        window.click("open-settings", cx);
        window.render_frame(cx);
        window.click("settings-nav-providers", cx);
    });
    assert!(button(cx).starts_with("Checked"));
    assert!(!shows(cx, error));
}

#[gpui_kit::test]
fn the_providers_page_adds_an_instance_and_saves_typed_fields(cx: &mut TestAppContext) {
    let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::ProviderSettings {
        environment_id: kiln_app::model::EnvironmentId::new("env-local"),
        settings: provider_settings(),
    })
    .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click("open-settings", cx);
        window.render_frame(cx);
        window.click("settings-nav-providers", cx);
        window.render_frame(cx);
        workspace.update(cx, |w, cx| w.focus_provider_input("binaryPath", window, cx));
        window.input("/opt/claude", cx);
    });
    step_in(cx, window, &|window, cx| window.press("enter", cx));
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |w, cx| w.focus_provider_input("varName", window, cx));
        window.input("GITHUB_TOKEN", cx);
    });
    step_in(cx, window, &|window, cx| {
        workspace.update(cx, |w, cx| w.focus_provider_input("varValue", window, cx));
        window.input("ghp_x", cx);
    });
    step_in(cx, window, &|window, cx| window.press("enter", cx));
    let sent = mutations(&commands);
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[0]["instance"]["config"]["binaryPath"], "/opt/claude");
    assert_eq!(
        sent[1]["instance"]["environment"],
        serde_json::json!([{"name": "GITHUB_TOKEN", "value": "ghp_x", "sensitive": true}])
    );

    commands.borrow_mut().clear();
    step_in(cx, window, &|window, cx| {
        window.click("providers-add", cx);
        window.render_frame(cx);
        assert!(window.try_find("provider-add-form").is_some());
        window.input("Personal", cx);
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click("provider-add-submit", cx);
        window.render_frame(cx);
    });
    assert_eq!(
        mutations(&commands),
        [
            serde_json::json!({"operation": "create", "instanceId": "claudeAgent_personal",
            "instance": {"driver": "claudeAgent", "enabled": true, "displayName": "Personal"}})
        ]
    );
}

#[gpui_kit::test]
fn the_workspace_switcher_filters_the_sidebar_and_survives_reload(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ui-preferences.json");
    std::fs::write(
        &path,
        r#"{"workspaces":[{"id":"work","name":"Work"}],"projectWorkspaces":{"repo:github.com/acme/kiln":"work"}}"#,
    )
    .unwrap();
    let (window, workspace, _) = open(cx);
    step_in(cx, window, &|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.set_preferences_file(path.clone(), window, cx)
        });
        window.render_frame(cx);
        assert!(window.try_find("thread-t-relay").is_some());
        window.click("workspace-switcher", cx);
        window.render_frame(cx);
        click_workspace_menu_item(window, "Work", cx);
        window.render_frame(cx);
        assert!(window.try_find("thread-t-sidebar").is_some());
        assert!(window.try_find("thread-t-relay").is_none());
    });

    let (window, workspace, _) = open(cx);
    step_in(cx, window, &|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.set_preferences_file(path.clone(), window, cx)
        });
        window.render_frame(cx);
        assert_eq!(workspace.read(cx).state().active_workspace(), Some("work"));
        assert!(window.try_find("thread-t-sidebar").is_some());
        assert!(window.try_find("thread-t-relay").is_none());
    });
}

fn click_workspace_menu_item(window: &mut gpui_kit::Window, label: &str, cx: &mut gpui_kit::App) {
    use gpui_kit::MouseButton;
    use gpui_kit::test::{TestEventExt as _, TestQueryExt as _};
    let position = window.find_by_label(label).bounds().center();
    window.pointer_move(position, None, cx);
    window.pointer_down(position, MouseButton::Left, cx);
    window.pointer_up(position, MouseButton::Left, cx);
}

#[gpui_kit::test]
fn moving_a_project_from_its_context_menu_updates_the_active_workspace(cx: &mut TestAppContext) {
    use gpui_kit::test::TestQueryExt as _;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ui-preferences.json");
    std::fs::write(
        &path,
        r#"{
            "sidebarListMode":"byProject",
            "workspaces":[{"id":"work","name":"Work"},{"id":"personal","name":"Personal"}],
            "activeWorkspace":"work",
            "projectWorkspaces":{"repo:github.com/acme/kiln":"work"}
        }"#,
    )
    .unwrap();
    let (window, workspace, _) = open(cx);
    step_in(cx, window, &|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.set_preferences_file(path.clone(), window, cx)
        });
        window.render_frame(cx);
        window.right_click("project-p-kiln", cx);
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        open_move_to_workspace_submenu(window, cx);
        assert_eq!(window.find_by_label("Work").checked(), Some(true));
        click_workspace_menu_item(window, "Personal", cx);
        window.render_frame(cx);
        assert!(window.try_find("project-p-kiln").is_none());
        assert!(window.try_find("empty-workspace").is_some());
        assert!(window.try_find("add-project").is_some());

        window.click("workspace-switcher", cx);
        window.render_frame(cx);
        click_workspace_menu_item(window, "Personal", cx);
        window.render_frame(cx);
        assert!(window.try_find("project-p-kiln").is_some());
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.right_click("project-p-kiln", cx);
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        open_move_to_workspace_submenu(window, cx);
        click_workspace_menu_item(window, "New workspace…", cx);
        window.render_frame(cx);
        window.input("Studio", cx);
        window.press("enter", cx);
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("project-p-kiln").is_none());
        assert_eq!(
            workspace.read(cx).state().active_workspace(),
            Some("personal")
        );
        window.click("workspace-switcher", cx);
        window.render_frame(cx);
        click_workspace_menu_item(window, "Studio", cx);
        window.render_frame(cx);
        assert!(window.try_find("project-p-kiln").is_some());
    });
}

fn open_move_to_workspace_submenu(window: &mut gpui_kit::Window, cx: &mut gpui_kit::App) {
    use gpui_kit::test::{TestEventExt as _, TestQueryExt as _};
    let submenu = window.find_by_label("Move to workspace").bounds().center();
    window.pointer_move(submenu, None, cx);
    window.render_frame(cx);
}

#[gpui_kit::test]
fn the_palette_and_number_shortcuts_switch_workspaces(cx: &mut TestAppContext) {
    use gpui_kit::{OperatingSystem, PlatformInfo, PlatformTarget};
    use kiln_app::ui::{Platform, bind_keys_for};
    cx.set_platform_info(PlatformInfo {
        os: OperatingSystem::Linux,
        target: PlatformTarget::Native,
    });
    let (window, workspace, _) = open(cx);
    cx.update(|cx| bind_keys_for(Platform::Linux, cx));
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |ws, cx| {
            ws.edit_workspaces(
                |state| {
                    let work = state.create_workspace("Work").unwrap();
                    let personal = state.create_workspace("Personal").unwrap();
                    state.assign_project_workspace("repo:github.com/acme/kiln", Some(&work));
                    state.assign_project_workspace("title:t3code", Some(&personal));
                },
                cx,
            );
        });
        window.press("ctrl-2", cx);
        window.render_frame(cx);
        assert!(window.try_find("thread-t-relay").is_some());
        assert!(window.try_find("thread-t-sidebar").is_none());
        window.press("ctrl-0", cx);
        window.render_frame(cx);
        assert!(window.try_find("thread-t-sidebar").is_some());
        window.press("secondary-k", cx);
        window.render_frame(cx);
        window.input("Switch to workspace: Work", cx);
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.press("enter", cx);
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("thread-t-sidebar").is_some());
        assert!(window.try_find("thread-t-relay").is_none());
        window.press("secondary-k", cx);
        window.render_frame(cx);
        window.input("All projects", cx);
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.press("enter", cx);
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("thread-t-relay").is_some());
        assert!(window.try_find("thread-t-sidebar").is_some());
        window.click("model-picker", cx);
        window.render_frame(cx);
        assert!(window.try_find("model-picker-content").is_some());
        window.press("ctrl-1", cx);
        window.render_frame(cx);
        assert!(window.try_find("model-picker-content").is_none());
        assert_eq!(workspace.read(cx).state().active_workspace(), None);
        window.press("ctrl-n", cx);
        window.render_frame(cx);
        window.press("ctrl-2", cx);
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        let state = workspace.read(cx).state();
        assert_eq!(state.active_workspace(), None);
        assert_eq!(
            state
                .new_thread_draft()
                .and_then(|draft| draft.project_id.as_ref())
                .map(|id| id.as_str()),
            Some("p-t3code"),
        );
    });
}

#[gpui_kit::test]
fn workspace_settings_rename_reorder_and_confirm_deletion(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ui-preferences.json");
    std::fs::write(
        &path,
        r#"{
            "workspaces":[{"id":"personal","name":"Personal"},{"id":"work","name":"Work"}],
            "activeWorkspace":"work",
            "projectWorkspaces":{"repo:github.com/acme/kiln":"work"}
        }"#,
    )
    .unwrap();
    let (window, workspace, _) = open(cx);
    step_in(cx, window, &|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.set_preferences_file(path.clone(), window, cx)
        });
        window.render_frame(cx);
        window.click("workspace-switcher", cx);
        window.render_frame(cx);
        click_workspace_menu_item(window, "Manage workspaces…", cx);
        window.render_frame(cx);
        assert!(window.try_find("settings-workspaces").is_some());
        window.click("workspace-up-work", cx);
        window.render_frame(cx);
        assert_eq!(workspace.read(cx).state().workspaces()[0].id, "work");
        window.click("workspace-rename-work", cx);
        window.render_frame(cx);
        window.press("secondary-a", cx);
        window.input("Office", cx);
        window.press("enter", cx);
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert_eq!(workspace.read(cx).state().workspaces()[0].name, "Office");
        window.click("workspace-delete-work", cx);
        window.render_frame(cx);
        assert!(window.try_find("confirm-dialog").is_some());
        assert_eq!(workspace.read(cx).state().active_workspace(), Some("work"));
        window.click("confirm-accept", cx);
        window.render_frame(cx);
        assert!(window.try_find("workspace-delete-work").is_none());
        assert_eq!(workspace.read(cx).state().active_workspace(), None);
        assert_eq!(
            workspace
                .read(cx)
                .state()
                .project_workspace("repo:github.com/acme/kiln"),
            None
        );
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(window.try_find("thread-t-sidebar").is_some());
        assert!(window.try_find("thread-t-relay").is_some());
    });
}

#[gpui_kit::test]
fn the_workspace_switcher_creates_a_named_workspace_and_refuses_a_blank_name(
    cx: &mut TestAppContext,
) {
    let (window, workspace, _) = open(cx);
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click("workspace-switcher", cx);
        window.render_frame(cx);
        click_workspace_menu_item(window, "New workspace…", cx);
        window.render_frame(cx);
        window.press("enter", cx);
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("workspace-name-error").is_some());
        assert!(workspace.read(cx).state().workspaces().is_empty());
        window.input("Studio", cx);
        window.press("enter", cx);
    });
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        let state = workspace.read(cx).state();
        assert_eq!(state.workspaces()[0].name, "Studio");
        assert_eq!(
            state.active_workspace(),
            Some(state.workspaces()[0].id.as_str())
        );
        assert!(window.try_find("empty-workspace").is_some());
    });
}

/// The project settings dialog picks its default model with the composer's model picker.
#[gpui_kit::test]
fn the_project_default_model_uses_the_model_picker(cx: &mut TestAppContext) {
    use kiln_app::model::{ProjectChange, ProjectId};
    let (window, workspace, commands) = open(cx);
    let project = ProjectId::new("p-kiln");
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |ws, cx| ws.open_project_settings(&project, window, cx));
        window.render_frame(cx);
        window.click("project-default-model", cx);
        window.render_frame(cx);
        assert!(window.try_find("model-picker-content").is_some());
        assert!(window.try_find("picker-model-none").is_some());
        window.press("secondary-1", cx);
        window.render_frame(cx);
        assert!(commands.borrow().iter().any(|command| matches!(command,
            Command::UpdateProject { project_id, change: ProjectChange::DefaultModel(Some(model)) }
                if project_id == &project && model.model == "claude-opus-5-5"
        )));
        assert!(window.try_find("model-picker-content").is_none());
        assert!(
            window.try_find("project-default-model").is_some(),
            "the dialog stays open"
        );
    });
}

/// Settings → Threads → Default model uses the model picker, which can also clear it.
#[gpui_kit::test]
fn the_default_model_setting_uses_the_model_picker(cx: &mut TestAppContext) {
    use kiln_app::model::settings_nav::SettingsSection;
    let (window, workspace, _) = open(cx);
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |ws, cx| {
            ws.open_settings_at(SettingsSection::Threads, window, cx)
        });
        window.render_frame(cx);
        window.click("default-model", cx);
        window.render_frame(cx);
        assert!(window.try_find("model-picker-content").is_some());
        window.click(("picker-model", 0usize), cx);
        window.render_frame(cx);
        assert!(window.try_find("model-picker-content").is_none());
        assert!(workspace.read(cx).state().default_model().is_some());

        window.click("default-model", cx);
        window.render_frame(cx);
        window.click("picker-model-none", cx);
        window.render_frame(cx);
        assert!(workspace.read(cx).state().default_model().is_none());
        assert!(window.try_find("model-picker-content").is_none());
    });
}

/// The conversation has a scrollbar: it shows where the viewport is, sits on the transcript's
/// right edge above the composer, and says what it is to a screen reader.
#[gpui_kit::test]
fn a_long_conversation_shows_a_scrollbar_with_its_position(cx: &mut TestAppContext) {
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    long_conversation_scrolled_mid_way(cx, window, &pushed);
    let fraction = cx
        .read(|cx| workspace.read(cx).transcript_scroll_fraction())
        .expect("a long conversation scrolls");
    assert!(fraction > 0. && fraction < 1., "{fraction}");
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        let bar = window.find("transcript-scrollbar");
        assert_eq!(bar.role(), Some(gpui::Role::ScrollBar));
        assert_eq!(bar.label(), Some("Conversation scroll position"));
        let transcript = window.find("transcript").bounds();
        let composer = window.find("composer-card").bounds();
        let bounds = bar.bounds();
        assert_eq!(
            bounds.right(),
            transcript.right(),
            "{bounds:?} {transcript:?}"
        );
        assert_eq!(bounds.top(), transcript.top());
        assert_eq!(bounds.bottom(), transcript.bottom());
        assert!(bounds.bottom() <= composer.top(), "{bounds:?} {composer:?}");
        assert!(bounds.size.width < px(20.), "{bounds:?}");
    });
}

/// Clicking the scrollbar's track jumps there, and dragging its thumb scrolls; taking it back to
/// the end sticks to the bottom again, so new output keeps showing.
#[gpui_kit::test]
fn the_conversation_scrollbar_scrolls_by_click_and_drag(cx: &mut TestAppContext) {
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    long_conversation_scrolled_mid_way(cx, window, &pushed);
    let bar = cx
        .update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.find("transcript-scrollbar").bounds()
        })
        .unwrap();
    let x = bar.size.width / 2.;

    // A click at the top of the track goes to the top.
    step_in(cx, window, &|window, cx| {
        window.click_at("transcript-scrollbar", Point { x, y: px(2.) }, cx);
        window.render_frame(cx);
    });
    assert_eq!(
        cx.read(|cx| workspace.read(cx).transcript_scroll_top()),
        (0, px(0.))
    );
    assert!(!cx.read(|cx| workspace.read(cx).transcript_following_tail()));

    // Drag the thumb (now at the top) to the bottom of the track.
    step_in(cx, window, &|window, cx| {
        let from = Point {
            x: bar.left() + x,
            y: bar.top() + px(10.),
        };
        let to = Point {
            x: bar.left() + x,
            y: bar.bottom() + px(40.),
        };
        window.drag(from, to, cx);
        window.render_frame(cx);
    });
    assert_eq!(
        cx.read(|cx| workspace.read(cx).transcript_scroll_fraction()),
        Some(1.)
    );
    assert!(
        cx.read(|cx| workspace.read(cx).transcript_following_tail()),
        "back at the end, the list follows new output again"
    );
}

/// What a screen reader's scrollbar actions do: page up and down, and set the position.
#[gpui_kit::test]
fn the_conversation_scrollbar_pages_and_sets_its_position(cx: &mut TestAppContext) {
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    long_conversation_scrolled_mid_way(cx, window, &pushed);
    let fraction = |cx: &mut TestAppContext| {
        cx.read(|cx| workspace.read(cx).transcript_scroll_fraction())
            .unwrap()
    };
    let render =
        |cx: &mut TestAppContext| step_in(cx, window, &|window, cx| window.render_frame(cx));

    cx.update(|cx| {
        workspace.update(cx, |w, cx| w.scroll_transcript_to_fraction(0., cx));
    });
    render(cx);
    assert_eq!(fraction(cx), 0.);

    cx.update(|cx| workspace.update(cx, |w, cx| w.page_transcript(true, cx)));
    render(cx);
    let paged = fraction(cx);
    assert!(paged > 0., "{paged}");
    cx.update(|cx| workspace.update(cx, |w, cx| w.page_transcript(false, cx)));
    render(cx);
    assert_eq!(fraction(cx), 0.);

    cx.update(|cx| {
        workspace.update(cx, |w, cx| w.scroll_transcript_to_fraction(0.5, cx));
    });
    render(cx);
    let half = fraction(cx);
    assert!((half - 0.5).abs() < 0.02, "{half}");

    cx.update(|cx| {
        workspace.update(cx, |w, cx| w.scroll_transcript_to_fraction(1., cx));
    });
    render(cx);
    assert_eq!(fraction(cx), 1.);
    assert!(cx.read(|cx| workspace.read(cx).transcript_following_tail()));
}

/// A row names its branch beside the project and carries its provider's mark. While the pointer
/// is over it, its age gives way to Snooze and Settle (T3's row): Settle sends `thread.settle`
/// without opening the thread, and both say what they act on to a screen reader. (Their
/// accessible Click is GPUI's `on_click`; the headless test platform builds no AccessKit tree.)
#[gpui_kit::test]
fn thread_rows_show_branch_and_provider_and_settle_from_the_row(cx: &mut TestAppContext) {
    let (window, workspace, commands) = open(cx);
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find("thread-branch-t-review").label(),
            Some("Branch kiln/migration-plan")
        );
        assert!(
            window.try_find("thread-branch-t-relay").is_none(),
            "no branch, no branch line"
        );
        assert_eq!(
            window.find("thread-provider-t-review").label(),
            Some("Claude")
        );
        assert_eq!(
            window.find("thread-provider-t-relay").label(),
            Some("Codex")
        );

        let settle = window.find("thread-settle-t-review");
        assert_eq!(
            settle.label(),
            Some("Settle thread Review the migration plan")
        );
        assert_eq!(settle.role(), Some(gpui::Role::Button));
        assert_eq!(
            window.find("thread-snooze-t-review").label(),
            Some("Snooze thread Review the migration plan")
        );

        window.hover("thread-t-review", cx);
        window.render_frame(cx);
        window.click("thread-settle-t-review", cx);
    });
    assert_eq!(
        commands.borrow().clone(),
        vec![Command::SetThreadSettled {
            thread_id: ThreadId::new("t-review"),
            settled: true
        }]
    );
    assert_eq!(
        cx.read(|cx| workspace.read(cx).state().selected().cloned()),
        Some(ThreadId::new("t-sidebar")),
        "settling from the row does not open the thread"
    );
}

/// Snooze opens its presets without opening the thread; a running thread offers no Settle; the
/// Settled shelf offers Un-settle; and ⌘⇧S settles the open thread from the keyboard.
#[gpui_kit::test]
fn row_snooze_unsettle_and_the_settle_key(cx: &mut TestAppContext) {
    let (window, workspace, commands) = open(cx);
    step_in(cx, window, &|window, cx| {
        workspace.update(cx, |ws, cx| ws.open_shelves(cx));
        window.render_frame(cx);
        assert!(
            window.try_find("thread-settle-t-flaky").is_none(),
            "running"
        );
        assert!(window.try_find("thread-snooze-t-flaky").is_some());
        let unsettle = window.find("thread-unsettle-t-rename");
        assert_eq!(
            unsettle.label(),
            Some("Un-settle thread Rename the store crate")
        );
        assert!(window.try_find("thread-settle-t-rename").is_none());

        window.hover("thread-t-relay", cx);
        window.render_frame(cx);
        window.click("thread-snooze-t-relay", cx);
        window.render_frame(cx);
        window.render_frame(cx);
        assert!(
            window.try_find("popup-menu").is_some(),
            "the snooze presets are open"
        );
        window.press("escape", cx);
        window.render_frame(cx);
        window.hover("thread-t-rename", cx);
        window.render_frame(cx);
        window.click("thread-unsettle-t-rename", cx);
    });
    assert_eq!(
        cx.read(|cx| workspace.read(cx).state().selected().cloned()),
        Some(ThreadId::new("t-sidebar")),
        "neither control opens its thread"
    );
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click("thread-t-relay", cx);
        window.render_frame(cx);
        window.press("secondary-shift-s", cx);
    });
    assert_eq!(
        commands.borrow().clone(),
        vec![
            Command::SetThreadSettled {
                thread_id: ThreadId::new("t-rename"),
                settled: false
            },
            Command::SetThreadSettled {
                thread_id: ThreadId::new("t-relay"),
                settled: true
            },
        ]
    );
}

#[gpui_kit::test]
fn the_existing_worktree_picker_names_controls_and_launches_the_keyboard_pick(
    cx: &mut TestAppContext,
) {
    use kiln_app::model::{EnvironmentId, WorkspacePlan};
    let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    let root = "~/projects/kiln";
    let folder = "someone-727679a9-with-a-deliberately-long-checkout-folder-name";
    let path = format!("/work/manual/{folder}");
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.press("secondary-shift-n", cx);
        window.render_frame(cx);
        workspace
            .read(cx)
            .composer_focus_handle(cx)
            .focus(window, cx);
        window.input("use the manual checkout", cx);
    });
    tx.try_send(Update::RefsLoaded {
        environment_id: EnvironmentId::new("env-local"),
        cwd: root.into(),
        query: String::new(),
        cursor: 0,
        result: Ok(refs_page(0, 1, None, 1)),
    })
    .unwrap();
    cx.run_until_parked();

    let open_picker = |cx: &mut TestAppContext, keyboard| {
        step_in(cx, window, &|window, cx| {
            window.render_frame(cx);
            window.click("draft-workspace", cx);
            window.render_frame(cx);
            let menu_item = window.find("draft-existing-worktree");
            assert_eq!(menu_item.label(), Some("Existing worktree…"));
            assert_eq!(menu_item.role(), Some(gpui::Role::MenuItem));
            if keyboard {
                window.press("up", cx);
                window.press("enter", cx);
            } else {
                window.click("draft-existing-worktree", cx);
            }
            window.render_frame(cx);
            assert!(window.try_find("draft-worktree-picker").is_some());
            assert_eq!(
                window.find("draft-worktree-search").label(),
                Some("Search worktrees by branch or folder")
            );
        });
    };
    open_picker(cx, false);
    step_in(cx, window, &|window, cx| {
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(window.try_find("draft-worktree-picker").is_none());
    });
    open_picker(cx, true);

    let last_read = || {
        let Command::ReadDraftWorktrees {
            request_id,
            cwd,
            branch,
            ..
        } = commands.borrow().last().unwrap().clone()
        else {
            panic!("expected a worktree read");
        };
        (request_id, cwd, branch)
    };
    let (request_id, cwd, branch) = last_read();
    assert_eq!(cwd, root);
    assert_eq!(branch, None);
    let mut list = refs_page(1, 3, None, 3);
    list.refs[0].worktree_path = Some("/work/archive/one".into());
    list.refs[1].worktree_path = Some("/work/manual/one".into());
    list.refs[2].worktree_path = Some(path.clone());
    tx.try_send(Update::DraftWorktreesRead {
        request_id,
        result: Ok(list),
    })
    .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.input("MANUAL", cx);
        window.render_frame(cx);
        assert!(window.try_find(("draft-worktree-row", 2usize)).is_none());
        let row = window.find(("draft-worktree-row", 1usize));
        assert_eq!(
            row.label(),
            Some(format!("Worktree branch-003 at {path}, 0 threads").as_str())
        );
        assert_eq!(row.role(), Some(gpui::Role::Button));
        window.click(("draft-worktree-row", 0usize), cx);
    });
    let (older, cwd, _) = last_read();
    assert_eq!(cwd, "/work/manual/one");
    step_in(cx, window, &|window, cx| {
        window.press("down", cx);
        window.press("enter", cx);
    });
    let (request_id, cwd, branch) = last_read();
    assert_ne!(request_id, older);
    assert_eq!(cwd, path);
    assert_eq!(branch.as_deref(), Some("branch-003"));
    let mut confirmed = refs_page(3, 1, None, 1);
    confirmed.refs[0].current = true;
    tx.try_send(Update::DraftWorktreesRead {
        request_id,
        result: Ok(confirmed),
    })
    .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("draft-worktree-picker").is_none());
        assert_eq!(window.find("draft-branch").label(), Some("branch-003"));
        let button = window.find("draft-workspace");
        assert_eq!(
            button.label(),
            Some(format!("Worktree · {folder}").as_str())
        );
        assert!(
            button.bounds().size.width < px(200.),
            "the label has a width cap"
        );
        window.press("enter", cx);
    });
    assert!(matches!(commands.borrow().last(),
        Some(Command::LaunchThread { text, workspace: WorkspacePlan::ExistingWorktree { worktree_path, branch: Some(branch) }, .. })
        if text == "use the manual checkout" && worktree_path == &path && branch == "branch-003"
    ));
}

mod usage_page {
    use super::*;
    use kiln_app::model::EnvironmentId;
    use kiln_app::model::settings_nav::SettingsSection;
    use kiln_client::usage::{Reading, UsageFailure};
    use kiln_protocol::usage::{UsageSummary, UsageSummaryInput};
    use serde_json::json;

    struct Page {
        window: WindowHandle<Root>,
        workspace: Entity<Workspace>,
        commands: Rc<RefCell<Vec<Command>>>,
        pushed: Pushed,
    }

    impl Page {
        fn open(cx: &mut TestAppContext) -> Self {
            let (window, workspace, commands, _, pushed) =
                open_sized(cx, size(px(1200.), px(2000.)));
            cx.run_until_parked();
            Self {
                window,
                workspace,
                commands,
                pushed,
            }
        }

        fn step(
            &self,
            cx: &mut TestAppContext,
            act: impl FnOnce(&mut gpui_kit::Window, &mut gpui_kit::App),
        ) {
            cx.update_window(self.window.into(), |_, window, cx| {
                window.render_frame(cx);
                act(window, cx);
                window.render_frame(cx);
            })
            .unwrap();
            cx.run_until_parked();
        }

        fn click(&self, cx: &mut TestAppContext, id: &'static str) {
            self.step(cx, |window, cx| window.click(id, cx));
        }

        fn press(&self, cx: &mut TestAppContext, key: &str) {
            self.step(cx, |window, cx| window.press(key, cx));
        }

        fn push(&self, cx: &mut TestAppContext, update: Update) {
            self.pushed
                .borrow()
                .clone()
                .unwrap()
                .try_send(update)
                .unwrap();
            cx.run_until_parked();
        }

        /// The usage commands sent since the last look.
        fn sent(&self) -> Vec<Command> {
            std::mem::take(&mut *self.commands.borrow_mut())
                .into_iter()
                .filter(|c| matches!(c, Command::ReadUsage { .. } | Command::RefreshLimits { .. }))
                .collect()
        }

        fn open_on_usage(&self, cx: &mut TestAppContext) {
            self.press(cx, "secondary-u");
        }

        fn open_on_cost(&self, cx: &mut TestAppContext) -> UsageSummaryInput {
            self.open_on_usage(cx);
            self.sent();
            self.click(cx, "usage-metric-cost");
            window_of(&self.sent())
        }

        fn answer(&self, cx: &mut TestAppContext, window: &UsageSummaryInput) {
            for environment in ["env-local", "env-devbox"] {
                self.push(
                    cx,
                    Update::UsageRead {
                        environment_id: EnvironmentId::new(environment),
                        window: window.clone(),
                        reading: reading(environment, window),
                    },
                );
            }
        }

        fn section(&self, cx: &mut TestAppContext) -> Option<SettingsSection> {
            cx.update(|cx| {
                let workspace = self.workspace.read(cx);
                workspace
                    .settings_open()
                    .then(|| workspace.settings_section())
            })
        }
    }

    /// Whether the page draws exactly this text somewhere.
    fn shows(window: &gpui_kit::Window, expected: &str) -> bool {
        gpui_kit::base::test_support::texts(window)
            .iter()
            .any(|entry| entry.visible() && entry.text() == expected)
    }

    fn window_of(commands: &[Command]) -> UsageSummaryInput {
        match commands {
            [Command::ReadUsage { window, .. }] => window.clone(),
            other => panic!("expected one read, got {other:?}"),
        }
    }

    fn reading(host: &str, window: &UsageSummaryInput) -> Reading {
        let summary: UsageSummary = serde_json::from_value(json!({
            "contractVersion": 6, "readAt": "2026-12-10T00:00:00.000Z",
            "timeZone": window.time_zone, "sinceDay": window.since_day,
            "untilDay": window.until_day,
            "buckets": [{
                "day": window.until_day, "provider": "claude", "model": "opus",
                "totals": {"uncachedInputTokens": 1000, "cachedInputTokens": 0,
                           "cacheCreationTokens": 0, "outputTokens": 500, "reasoningTokens": 0},
                "costUsd": 2.5, "cacheSavingsUsd": 0.0, "costSource": "modelPriced",
                "records": 1, "unpricedRecords": 0, "sessions": 1,
            }],
            "sources": [{
                "fingerprint": {"hostId": host, "provider": "claude",
                                "resolvedHomePath": "/home/dev/.claude", "volumeId": "1:1"},
                "status": "ok", "scannedFiles": 1, "skippedFiles": 0, "malformedRecords": 0,
                "distinctSessions": 1, "message": null,
            }],
            "pricing": {"status": "fresh", "source": "x", "fetchedAt": null, "knownModels": 1},
            "scanDurationMs": 1,
        }))
        .unwrap();
        Reading {
            summary: Some(Arc::new(summary)),
            ..Reading::default()
        }
    }

    #[gpui_kit::test]
    fn settings_usage_reads_acp_history_and_allowances_across_environments(
        cx: &mut TestAppContext,
    ) {
        use kiln_protocol::usage::UsageProviderKind;

        let page = Page::open(cx);
        let window = page.open_on_cost(cx);
        for (environment, kind, model, name) in [
            (
                "env-local",
                UsageProviderKind::Antigravity,
                "gemini-2.5-pro",
                "Antigravity",
            ),
            (
                "env-devbox",
                UsageProviderKind::Vibe,
                "devstral-2",
                "Mistral Vibe",
            ),
        ] {
            let mut history = reading(environment, &window);
            let summary = Arc::make_mut(history.summary.as_mut().unwrap());
            summary.buckets[0].provider = kind;
            summary.buckets[0].model = model.into();
            summary.sources[0].fingerprint.provider = kind;
            page.push(
                cx,
                Update::UsageRead {
                    environment_id: EnvironmentId::new(environment),
                    window: window.clone(),
                    reading: history,
                },
            );
            page.push(
                cx,
                Update::ProvidersUpdated {
                    environment_id: EnvironmentId::new(environment),
                    catalog: kiln_app::model::catalog::Catalog::from_wire(&[json!({
                        "instanceId":kind.as_str(), "driver":kind.as_str(), "displayName":name,
                        "enabled":true, "installed":true, "status":"ready",
                        "usageLimits":{"checkedAt":"2026-12-10T00:00:00Z","windows":[{
                            "id":"plan","kind":"monthly","label":"Monthly plan","usedPercent":20
                        }]}
                    })]),
                },
            );
        }
        for metric in ["usage-metric-cost", "usage-metric-tokens"] {
            page.click(cx, metric);
            page.step(cx, |window, _| {
                assert!(
                    window
                        .try_find("usage-model-antigravity-gemini-2.5-pro")
                        .is_some()
                );
                assert!(window.try_find("usage-model-vibe-devstral-2").is_some());
            });
        }
        page.click(cx, "usage-metric-limits");
        page.step(cx, |window, _| {
            let labels = ["usage-limit-0-plan", "usage-limit-1-plan"]
                .map(|id| window.find(id).label().unwrap().to_owned());
            assert!(
                labels
                    .iter()
                    .any(|label| label == "Antigravity Monthly plan: 80% left"),
                "{labels:?}"
            );
            assert!(
                labels
                    .iter()
                    .any(|label| label == "Mistral Vibe Monthly plan: 80% left"),
                "{labels:?}"
            );
        });
    }

    #[gpui_kit::test]
    fn the_shortcut_opens_usage_on_limits_and_closes_it(cx: &mut TestAppContext) {
        let page = Page::open(cx);
        page.open_on_usage(cx);
        assert_eq!(page.section(cx), Some(SettingsSection::Usage));
        assert!(matches!(
            page.sent().as_slice(),
            [Command::RefreshLimits { automatic: true, environment_ids }]
                if environment_ids.len() == 2
        ));
        page.step(cx, |window, _| {
            assert!(window.try_find("usage-limits").is_some());
            // Limits have no period.
            assert!(window.try_find("usage-periods").is_none());
            let refresh = window.find("usage-refresh");
            assert_eq!(refresh.label(), Some("Refresh limits"));
        });
        page.press(cx, "secondary-u");
        assert_eq!(page.section(cx), None);
    }

    #[gpui_kit::test]
    fn the_nav_the_arrow_keys_and_the_palette_reach_usage(cx: &mut TestAppContext) {
        let page = Page::open(cx);
        page.press(cx, "secondary-,");
        assert!(page.sent().is_empty(), "nothing is read for General");
        page.click(cx, "settings-nav-usage");
        assert_eq!(page.section(cx), Some(SettingsSection::Usage));
        assert_eq!(page.sent().len(), 1);
        page.press(cx, "down");
        assert_eq!(page.section(cx), Some(SettingsSection::Threads));
        page.press(cx, "up");
        assert_eq!(page.section(cx), Some(SettingsSection::Usage));
        page.press(cx, "escape");
        assert_eq!(page.section(cx), None);
    }

    #[gpui_kit::test]
    fn picking_a_metric_and_a_period_reads_and_shows_the_figures(cx: &mut TestAppContext) {
        let page = Page::open(cx);
        let month = page.open_on_cost(cx);
        page.step(cx, |window, _| {
            assert!(window.try_find("usage-loading").is_some());
        });
        page.answer(cx, &month);
        page.step(cx, |window, _| {
            // Two environments at $2.50 and 1,500 tokens each.
            assert!(shows(window, "$5.00"));
            assert!(
                window
                    .find("usage-chart")
                    .label()
                    .unwrap()
                    .starts_with("Cost per day for Claude Code. Highest: $5.00")
            );
            assert_eq!(window.find("usage-metric-cost").checked(), Some(true));
            assert_eq!(window.find("usage-metric-tokens").checked(), Some(false));
            assert_eq!(window.find("usage-period-30").checked(), Some(true));
        });
        // Tokens is the same reading, seen the other way.
        page.click(cx, "usage-metric-tokens");
        assert!(page.sent().is_empty());
        page.step(cx, |window, _| {
            assert!(shows(window, "3K"));
            assert!(
                window
                    .find("usage-chart")
                    .label()
                    .unwrap()
                    .starts_with("Tokens per day")
            );
        });
        page.click(cx, "usage-period-7");
        let week = window_of(&page.sent());
        assert_ne!(week.since_day, month.since_day);
        page.press(cx, "secondary-shift-1");
        let day = window_of(&page.sent());
        assert!(day.since_time.is_some());
        page.click(cx, "usage-refresh");
        assert!(matches!(
            page.sent().as_slice(),
            [Command::ReadUsage { refresh: true, .. }]
        ));
    }

    #[gpui_kit::test]
    fn a_model_row_opens_its_detail_and_escape_closes_only_that(cx: &mut TestAppContext) {
        let page = Page::open(cx);
        let window_ = page.open_on_cost(cx);
        page.answer(cx, &window_);
        page.step(cx, |window, _| {
            assert_eq!(
                window.find("usage-model-claude-opus").label(),
                Some("opus, Claude Code: cost $5.00, 3K tokens, 100.0% of cost")
            );
        });
        page.click(cx, "usage-model-claude-opus");
        page.step(cx, |window, _| {
            assert_eq!(
                window.find("usage-model-detail").label(),
                Some("opus usage")
            );
            assert_eq!(
                window.find("usage-model-close").label(),
                Some("Close model detail")
            );
        });
        page.press(cx, "escape");
        page.step(cx, |window, _| {
            assert!(window.try_find("usage-model-detail").is_none());
        });
        assert_eq!(page.section(cx), Some(SettingsSection::Usage));
    }

    #[gpui_kit::test]
    fn filters_say_what_is_checked_and_drop_it_from_the_page(cx: &mut TestAppContext) {
        let page = Page::open(cx);
        let window_ = page.open_on_cost(cx);
        page.answer(cx, &window_);
        page.click(cx, "usage-env-filter");
        page.step(cx, |window, _| {
            assert_eq!(window.find("usage-env-filter").expanded(), Some(true));
            let local = window.find("usage-env-env-local");
            assert_eq!(local.checked(), Some(true));
            assert_eq!(local.label(), Some("This Mac, Ready"));
        });
        page.click(cx, "usage-env-env-local");
        page.click(cx, "usage-env-env-devbox");
        page.step(cx, |window, _| {
            assert_eq!(window.find("usage-env-env-local").checked(), Some(false));
            assert!(window.try_find("usage-overview").is_none());
            assert!(window.try_find("usage-message").is_some());
        });
        page.click(cx, "usage-env-env-local");
        page.click(cx, "usage-provider-filter");
        page.click(cx, "usage-provider-claude");
        page.step(cx, |window, _| {
            assert_eq!(window.find("usage-provider-claude").checked(), Some(false));
            assert!(window.try_find("usage-empty").is_some());
        });
    }

    #[gpui_kit::test]
    fn failed_reads_are_explained(cx: &mut TestAppContext) {
        let page = Page::open(cx);
        let window_ = page.open_on_cost(cx);
        for environment in ["env-local", "env-devbox"] {
            page.push(
                cx,
                Update::UsageRead {
                    environment_id: EnvironmentId::new(environment),
                    window: window_.clone(),
                    reading: Reading {
                        failure: Some(UsageFailure::NoAccess),
                        ..Reading::default()
                    },
                },
            );
        }
        page.step(cx, |window, _| {
            assert!(shows(
                window,
                "This Mac: This connection does not have access to diagnostics and usage."
            ));
            assert!(window.try_find("usage-overview").is_none());
        });
    }

    #[gpui_kit::test]
    fn an_environment_that_connects_later_is_asked(cx: &mut TestAppContext) {
        use kiln_app::model::{ConnectionState, Environment, EnvironmentKind};
        let page = Page::open(cx);
        let devbox = |connection| {
            Update::EnvironmentUpserted(Environment {
                id: EnvironmentId::new("env-devbox"),
                label: "devbox".into(),
                kind: EnvironmentKind::Remote,
                connection,
                scratch_root: None,
                pull_request_watch: false,
                pull_request_checks: false,
                telegram: false,
                terminal_threads: None,
                scheduled_tasks: Default::default(),
            })
        };
        page.push(cx, devbox(ConnectionState::Connecting));
        page.open_on_usage(cx);
        page.sent();
        page.push(cx, devbox(ConnectionState::Connected));
        assert!(matches!(
            page.sent().as_slice(),
            [Command::RefreshLimits { environment_ids, .. }]
                if environment_ids == &[EnvironmentId::new("env-devbox")]
        ));
    }

    #[gpui_kit::test]
    fn controls_work_from_the_keyboard(cx: &mut TestAppContext) {
        let page = Page::open(cx);
        page.open_on_usage(cx);
        page.sent();
        // Tab round the dialog to the Cost button and press it.
        let mut focused = false;
        for _ in 0..80 {
            page.press(cx, "tab");
            page.step(cx, |window, _| {
                focused = window.find("usage-metric-cost").focused() == Some(true);
            });
            if focused {
                break;
            }
        }
        assert!(focused, "the metric picker is a tab stop");
        page.press(cx, "enter");
        assert!(matches!(
            page.sent().as_slice(),
            [Command::ReadUsage { .. }]
        ));
    }

    #[gpui_kit::test]
    fn the_palette_lists_usage(cx: &mut TestAppContext) {
        let page = Page::open(cx);
        page.step(cx, |window, cx| {
            page.workspace
                .update(cx, |ws, cx| ws.show_palette("usage", window, cx));
        });
        page.press(cx, "enter");
        assert_eq!(page.section(cx), Some(SettingsSection::Usage));
    }
}

/// A long request (a whole script) must not push the card's buttons out of the window.
#[gpui_kit::test]
fn a_long_approval_request_scrolls_and_keeps_its_buttons_on_screen(cx: &mut TestAppContext) {
    use kiln_app::model::{ApprovalState, ItemId, ItemKind, TranscriptItem, TurnRef};

    let (window, _workspace, commands, _, pushed) = open_with_hooks(cx);
    let script: String = (0..200).map(|i| format!("echo line {i}\n")).collect();
    pushed
        .borrow()
        .as_ref()
        .unwrap()
        .try_send(Update::ItemUpserted {
            thread_id: ThreadId::new("t-relay"),
            item: Arc::new(TranscriptItem {
                turn: TurnRef {
                    run_id: Some("run-long".into()),
                    updated_at: None,
                },
                id: ItemId::new("approval-long"),
                created_at: Utc::now(),
                kind: ItemKind::Approval {
                    request_id: kiln_app::model::RequestId::new("request-long"),
                    summary: script.clone(),
                    detail: script,
                    app_name: None,
                    options: Vec::new(),
                    state: ApprovalState::Pending,
                    unanswerable: None,
                    by_subagent: false,
                },
            }),
        })
        .unwrap();
    cx.run_until_parked();

    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click("thread-t-relay", cx);
        window.render_frame(cx);
        let height = window.viewport_size().height;
        for choice in 0..2usize {
            let bounds = window.find(("approval-choice", choice)).bounds();
            assert!(
                bounds.bottom() <= height,
                "choice {choice} ends at {:?}, below the window's {height:?}",
                bounds.bottom()
            );
        }
        // The rest of the request is reachable by scrolling it.
        let top = window.find("approval-summary").bounds().top();
        window.scroll(
            "approval-body-request-long",
            gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.), px(-300.))),
            cx,
        );
        window.render_frame(cx);
        assert!(window.find("approval-summary").bounds().top() < top);
        window.click(("approval-choice", 1usize), cx);
    });
    assert!(
        commands.borrow().iter().any(
            |c| matches!(c, Command::RespondToApproval { request_id, .. }
                if request_id.as_str() == "request-long")
        ),
        "{:?}",
        commands.borrow()
    );
}

/// IMP2: the wizard's third source. Choosing it needs nothing typed; a session is ticked from its
/// row, which names itself and its state to a screen reader; and "Import" sends the plan that
/// names the session's thread. (The accessible Click is GPUI's `on_click`.)
#[gpui_kit::test]
fn the_import_wizard_picks_cli_sessions_and_imports_the_ticked_one(cx: &mut TestAppContext) {
    use kiln_app::model::import::{
        ImportEvent, ImportRequest, LoadedSource, LocalProject, SourceRequest,
    };
    let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
    let tx = pushed.borrow().clone().unwrap();
    let session = |id: &str, title: &str, status: &str| {
        serde_json::json!({
            "id": format!("import:claudeAgent:{id}"), "title": title, "archived": false,
            "updatedAt": "2026-12-01T09:00:00.000Z",
            "rootThreadId": format!("import:claudeAgent:{id}"), "isChild": false,
            "session": {"provider": "claudeAgent", "folder": "/work/app",
                        "startedByApp": false, "status": status},
        })
    };
    let catalog = serde_json::from_value(serde_json::json!({
        "kind": "sessions", "label": "Claude Code and Codex sessions",
        "sourceId": "cli-sessions", "sameMachine": true,
        "projects": [{"id": "cli-folder-1", "title": "app", "workspaceRoot": "/work/app",
                      "threads": [session("a", "Fix the build", "new"),
                                  session("b", "Old work", "imported")]}],
    }))
    .unwrap();
    let loaded = LoadedSource {
        catalog,
        local_projects: vec![LocalProject {
            id: kiln_protocol::ids::ProjectId::new("p-mine"),
            title: "My app".into(),
            workspace_root: "/work/app".into(),
        }],
        existing_threads: Default::default(),
        server_settings: Default::default(),
        client_settings: None,
        default_model: None,
        existing_folders: Default::default(),
    };
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |ws, cx| ws.open_import_wizard(window, cx));
        window.render_frame(cx);
        let choice = window.find("import-source-sessions");
        assert_eq!(
            choice.label(),
            Some("Import from Claude Code and Codex sessions")
        );
        window.click("import-source-sessions", cx);
        window.render_frame(cx);
        // Nothing to type: Continue reads the sessions.
        commands.borrow_mut().clear();
        window.click("import-continue", cx);
    });
    assert_eq!(
        commands.borrow().clone(),
        vec![Command::Import(ImportRequest::Load(
            SourceRequest::Sessions {
                include_older: false
            }
        ))]
    );
    tx.try_send(Update::Import(ImportEvent::Loaded(Ok(Box::new(loaded)))))
        .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        let new = window.find("import-session-import:claudeAgent:a");
        assert_eq!(
            new.label(),
            Some("Claude session Fix the build from 2026-12-01")
        );
        assert_eq!(new.role(), Some(gpui::Role::CheckBox));
        assert_eq!(
            window.find("import-session-import:claudeAgent:b").label(),
            Some("Claude session Old work from 2026-12-01, Imported")
        );
        assert_eq!(
            window.find("import-include-older").label(),
            Some("Include older sessions")
        );
        assert_eq!(
            window.find("import-folder-cli-folder-1").label(),
            Some("Select all sessions in app")
        );
        // Nothing is ticked, so Continue is blocked.
        window.click("import-session-import:claudeAgent:a", cx);
        window.render_frame(cx);
        // An imported session does not tick.
        window.click("import-session-import:claudeAgent:b", cx);
        window.render_frame(cx);
        // Choose, Map (the folder is already a project), Review, Import.
        window.click("import-continue", cx);
        window.render_frame(cx);
        window.click("import-continue", cx);
        window.render_frame(cx);
        commands.borrow_mut().clear();
        window.click("import-continue", cx);
    });
    let sent = commands.borrow().clone();
    let [Command::Import(ImportRequest::Run { plan, settings })] = &sent[..] else {
        panic!("expected one Run, got {sent:?}");
    };
    assert!(!settings);
    assert_eq!(plan.source_id, "cli-sessions");
    assert_eq!(
        plan.projects[0].thread_ids,
        [kiln_protocol::ids::ThreadId::new("import:claudeAgent:a")]
    );
    assert_eq!(
        plan.projects[0].target,
        kiln_client::import::plan::ProjectTarget::Existing(kiln_protocol::ids::ProjectId::new(
            "p-mine"
        ))
    );
}

#[gpui_kit::test]
fn the_title_model_picker_filters_models_and_saves_or_resets_the_local_setting(
    cx: &mut TestAppContext,
) {
    use kiln_app::model::{
        EnvironmentId, TextGenerationSettings, catalog::Catalog, default_text_generation_model,
        settings_nav::SettingsSection,
    };
    let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |ws, cx| {
            ws.open_settings_at(SettingsSection::Threads, window, cx)
        });
        window.render_frame(cx);
        assert!(window.try_find("text-generation-model").is_none());
    });
    let wire = serde_json::json!([
        {"instanceId": "codex", "models": [
            {"slug": "codex-text", "name": "Codex Text"},
            {"slug": "session-only", "supportsTextGeneration": false}
        ]},
        {"instanceId": "antigravity", "supportsTextGeneration": false, "models": [
            {"slug": "g-model"}
        ]}
    ]);
    let catalog = Catalog::from_wire(wire.as_array().unwrap()).for_text_generation();
    assert!(catalog.model("codex", "session-only").is_none());
    assert!(catalog.instance("antigravity").is_none());
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::TextGenerationSettings(Some(
        TextGenerationSettings {
            selection: default_text_generation_model(),
            environment: EnvironmentId::new("local"),
            catalog,
        },
    )))
    .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click("text-generation-model", cx);
        window.render_frame(cx);
        assert!(window.try_find("picker-model-none").is_none());
        assert!(window.try_find("reset-text-generation-model").is_some());
        // The text model does not have a built-in favorite.
        window.click(("model-provider", 1usize), cx);
        window.render_frame(cx);
        window.click(("picker-model", 0usize), cx);
        window.render_frame(cx);
        assert!(commands.borrow().iter().any(|command| matches!(command,
            Command::SetTextGenerationModel { selection } if selection.model == "codex-text")));
        window.click("text-generation-model", cx);
        window.render_frame(cx);
        window.click("reset-text-generation-model", cx);
        assert!(commands.borrow().iter().any(|command| matches!(command,
            Command::SetTextGenerationModel { selection } if selection == &default_text_generation_model())));
    });
    tx.try_send(Update::TextGenerationModelSaveFailed(
        "Could not save.".into(),
    ))
    .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("text-generation-model-error").is_some());
        assert_eq!(
            workspace
                .read(cx)
                .state()
                .text_generation
                .as_ref()
                .unwrap()
                .selection,
            default_text_generation_model()
        );
    });
    tx.try_send(Update::TitleRegenerationNotice("Sign in again.".into()))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        cx.read(|cx| workspace.read(cx).notice().map(str::to_owned)),
        Some("Sign in again.".into())
    );
}

#[gpui_kit::test]
fn editor_header_menu_sets_preference_and_primary_button_opens_it(cx: &mut TestAppContext) {
    use kiln_app::model::{
        EnvironmentId,
        editor::{EditorConfig, EditorEffect},
    };
    use kiln_protocol::editor::EditorId;

    let (window, workspace, commands, _, pushed) = open_sized(cx, size(px(880.), px(800.)));
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::EditorConfig {
        environment_id: EnvironmentId::new("env-local"),
        config: EditorConfig {
            installed: vec![EditorId::VsCodeInsiders, EditorId::Zed],
            ..Default::default()
        },
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(window.into(), |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.show_right_panel(kiln_app::model::PanelView::Files, cx);
        });
        window.render_frame(cx);
        assert_eq!(
            window.find("editor-open").label(),
            Some("Open in VS Code Insiders")
        );
        let chevron = window.find("editor-choose");
        assert_eq!(chevron.label(), Some("Choose editor"));
        assert!(chevron.bounds().right() <= window.find("right-panel").bounds().left());
        window.click("editor-choose", cx);
        window.render_frame(cx);
        assert!(window.try_find("popup-menu").is_some());
        window.press("down", cx);
        window.press("down", cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert_eq!(
            workspace.read(cx).state().last_editor(),
            Some(EditorId::Zed)
        );
        assert_eq!(window.find("editor-open").label(), Some("Open in Zed"));
        assert!(
            !commands
                .borrow()
                .iter()
                .any(|command| matches!(command, Command::OpenEditor(_)))
        );
        window.click("editor-open", cx);
    })
    .unwrap();
    assert!(matches!(
        commands.borrow().last(),
        Some(Command::OpenEditor(EditorEffect::Local(input))) if input.editor == EditorId::Zed
    ));
}

#[gpui_kit::test]
fn the_mcp_sign_in_card_opens_a_dialog_that_takes_the_address_and_settles(cx: &mut TestAppContext) {
    use kiln_app::model::{ItemId, ItemKind, McpSignInCard, TranscriptItem};
    let (window, _workspace, commands, _, pushed) = open_with_hooks(cx);
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    step(cx, &|window, cx| {
        window.render_frame(cx);
        window.click("thread-t-flaky", cx);
        window.render_frame(cx);
    });
    let thread_id = ThreadId::new("t-flaky");
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::ItemUpserted {
        thread_id: thread_id.clone(),
        item: Arc::new(TranscriptItem {
            turn: Default::default(),
            id: ItemId::new("notice-1"),
            created_at: Utc::now(),
            kind: ItemKind::McpSignIn(McpSignInCard {
                server: "linear".into(),
            }),
        }),
    })
    .unwrap();
    cx.run_until_parked();
    commands.borrow_mut().clear();

    // The button asks the agent's session for the address.
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("mcp-sign-in-notice-1").is_some());
        window.click("mcp-sign-in-button-notice-1", cx);
    });
    assert_eq!(
        commands.borrow().clone(),
        vec![Command::StartMcpSignIn {
            thread_id: thread_id.clone(),
            server: "linear".into()
        }]
    );

    // The server's address opens the dialog; the pasted address finishes the sign-in.
    tx.try_send(Update::McpSignInStarted {
        thread_id: thread_id.clone(),
        server: "linear".into(),
        result: Ok(Some("https://linear.app/oauth".into())),
    })
    .unwrap();
    cx.run_until_parked();
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("mcp-sign-in-dialog").is_some());
        window.input("http://localhost:1/callback?code=x", cx);
        window.render_frame(cx);
        window.click("mcp-sign-in-finish", cx);
    });
    assert_eq!(
        commands.borrow().last().cloned(),
        Some(Command::CompleteMcpSignIn {
            thread_id: thread_id.clone(),
            server: "linear".into(),
            callback_url: "http://localhost:1/callback?code=x".into(),
        })
    );

    tx.try_send(Update::McpSignInCompleted {
        thread_id,
        server: "linear".into(),
        result: Ok(()),
    })
    .unwrap();
    cx.run_until_parked();
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("mcp-sign-in-dialog").is_none());
        assert!(window.try_find("mcp-sign-in-button-notice-1").is_none());
        assert!(window.try_find("mcp-sign-in-notice-1").is_some());
    });
}

// ---- image viewer (IMG1) ----------------------------------------------------------------

/// A thread showing one message with three images (ids `<thread>-1…3`), their bytes pushed.
/// A complete 1×1 PNG: the viewer reads the size from the bytes.
const FULL_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0,
    0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

fn open_with_three_images(cx: &mut TestAppContext) -> Hooked {
    use kiln_app::model::{AttachmentKind, ItemId, ItemKind, MessageAttachment, TranscriptItem};
    let hooked = open_with_hooks(cx);
    let tx = hooked.4.borrow().clone().unwrap();
    let image = |n: u32, name: &str| MessageAttachment {
        id: format!("t-sidebar-{n}"),
        name: name.into(),
        mime_type: "image/png".into(),
        size_bytes: PNG.len() as u64,
        kind: AttachmentKind::Image,
        local: None,
    };
    tx.try_send(Update::TranscriptLoaded {
        thread_id: ThreadId::new("t-sidebar"),
        items: vec![Arc::new(TranscriptItem {
            turn: Default::default(),
            id: ItemId::new("m1"),
            created_at: Utc::now(),
            kind: ItemKind::UserMessage {
                text: "see".into(),
                attachments: vec![
                    image(1, "one.png"),
                    image(2, "two.png"),
                    image(3, "three.png"),
                ],
                context: Vec::new(),
            },
        })],
    })
    .unwrap();
    cx.run_until_parked();
    hooked
}

#[gpui_kit::test]
fn clicking_an_image_opens_it_in_a_viewer_that_steps_wraps_and_closes(cx: &mut TestAppContext) {
    use gpui_kit::test::TestQueryExt as _;
    let (window, workspace, _, _, pushed) = open_with_three_images(cx);
    let tx = pushed.borrow().clone().unwrap();
    for n in 1..=3 {
        tx.try_send(Update::AttachmentLoaded {
            attachment_id: format!("t-sidebar-{n}"),
            result: Ok(std::sync::Arc::from(FULL_PNG)),
        })
        .unwrap();
    }
    cx.run_until_parked();
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find_by_label("Expanded image preview").is_none());
        let thumbnail = window.find_by_label("Preview two.png");
        assert_eq!(thumbnail.role(), Some(gpui::Role::Button));
        window.click("message-image-m1-1", cx);
        window.render_frame(cx);
        let dialog = window.find_by_label("Expanded image preview");
        assert_eq!(dialog.role(), Some(gpui::Role::Dialog));
        assert!(window.try_find_by_label("two.png (2/3)").is_some());
        assert_eq!(
            window.find_by_label("Close image preview").role(),
            Some(gpui::Role::Button)
        );
        window.click("image-viewer-next", cx);
        window.render_frame(cx);
        assert!(window.try_find_by_label("three.png (3/3)").is_some());
        window.click("image-viewer-next", cx);
        window.render_frame(cx);
        assert!(window.try_find_by_label("one.png (1/3)").is_some(), "wraps");
        window.press("left", cx);
        assert!(window.try_find_by_label("three.png (3/3)").is_some());
        window.press("right", cx);
        assert!(window.try_find_by_label("one.png (1/3)").is_some());
        // Up and down do not change the thread behind.
        window.press("down", cx);
        assert_eq!(
            workspace.read(cx).state().selected(),
            Some(&ThreadId::new("t-sidebar"))
        );
        window.press("escape", cx);
        assert!(window.try_find_by_label("Expanded image preview").is_none());
    });
}

#[gpui_kit::test]
fn the_viewer_waits_for_a_loading_image_retries_a_failed_one_and_closes_every_way(
    cx: &mut TestAppContext,
) {
    use gpui_kit::test::TestQueryExt as _;
    let (window, workspace, commands, _, pushed) = open_with_three_images(cx);
    let tx = pushed.borrow().clone().unwrap();
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    let loads = || {
        commands
            .borrow()
            .iter()
            .filter(|c| matches!(c, Command::LoadAttachment { .. }))
            .count()
    };
    assert_eq!(loads(), 3, "each thumbnail is asked for once");
    step(cx, &|window, cx| {
        window.render_frame(cx);
        // The composer has focus, and a draft: both survive the viewer.
        workspace
            .read(cx)
            .composer_focus_handle(cx)
            .focus(window, cx);
        window.click("message-image-m1-0", cx);
        window.render_frame(cx);
        assert!(window.try_find_by_label("one.png (1/3)").is_some());
        assert!(window.try_find("image-viewer-image").is_none(), "loading");
    });
    tx.try_send(Update::AttachmentLoaded {
        attachment_id: "t-sidebar-1".into(),
        result: Err("Attachment was not found.".into()),
    })
    .unwrap();
    cx.run_until_parked();
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find_by_label("Retry loading image").role(),
            Some(gpui::Role::Button)
        );
        // Stepping past a failed image works.
        window.click("image-viewer-next", cx);
        window.render_frame(cx);
        assert!(window.try_find_by_label("two.png (2/3)").is_some());
        window.click("image-viewer-previous", cx);
        window.render_frame(cx);
        window.click("image-viewer-retry", cx);
    });
    assert_eq!(loads(), 4, "one new load");
    step(cx, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find_by_label("Retry loading image").is_none());
    });
    tx.try_send(Update::AttachmentLoaded {
        attachment_id: "t-sidebar-1".into(),
        result: Ok(std::sync::Arc::from(FULL_PNG)),
    })
    .unwrap();
    cx.run_until_parked();
    step(cx, &|window, cx| {
        window.render_frame(cx);
        window.render_frame(cx);
        assert!(window.try_find_by_label("Expanded image preview").is_some());
        let view = workspace.read(cx).state().image_view();
        assert!(
            matches!(
                view.as_ref().map(|v| &v.state),
                Some(kiln_app::model::ImageState::Ready { .. })
            ),
            "{view:?}"
        );
        window.find("image-viewer-image");
        // A click on the image keeps the viewer open; on the dark area it closes it.
        window.click("image-viewer-image", cx);
        window.render_frame(cx);
        assert!(window.try_find_by_label("Expanded image preview").is_some());
        window.click_at("image-viewer", gpui_kit::point(px(4.), px(400.)), cx);
        window.render_frame(cx);
        assert!(window.try_find_by_label("Expanded image preview").is_none());
        assert!(
            workspace
                .read(cx)
                .composer_focus_handle(cx)
                .is_focused(window),
            "focus returns to where it was"
        );
        // The close button closes too, and so does Enter on a focused thumbnail open it.
        window.click("message-image-m1-0", cx);
        window.render_frame(cx);
        window.click("image-viewer-close", cx);
        window.render_frame(cx);
        assert!(window.try_find_by_label("Expanded image preview").is_none());
        // Shift-Tab back to the thumbnail and press Enter.
        workspace
            .read(cx)
            .composer_focus_handle(cx)
            .focus(window, cx);
        for _ in 0..60 {
            if window.find("message-image-m1-0").focused() == Some(true) {
                break;
            }
            window.focus_prev(cx);
            window.render_frame(cx);
        }
        assert_eq!(window.find("message-image-m1-0").focused(), Some(true));
        window.press("enter", cx);
        assert!(window.try_find_by_label("Expanded image preview").is_some());
        window.press("escape", cx);
        assert_eq!(
            window.find("message-image-m1-0").focused(),
            Some(true),
            "a keyboard open returns to the thumbnail"
        );
        window.press("enter", cx);
        // Another thread closes it.
        window.click("thread-t-relay", cx);
        window.render_frame(cx);
        assert!(window.try_find_by_label("Expanded image preview").is_none());
    });
}

#[gpui_kit::test]
fn an_image_that_cannot_be_decoded_says_so_instead_of_showing_a_blank_screen(
    cx: &mut TestAppContext,
) {
    use gpui_kit::test::TestQueryExt as _;
    let (window, _workspace, _, _, pushed) = open_with_three_images(cx);
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::AttachmentLoaded {
        attachment_id: "t-sidebar-1".into(),
        result: Ok(std::sync::Arc::from(&b"not an image"[..])),
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("message-image-m1-0", cx);
        window.render_frame(cx);
        window.find_by_label("This image can't be displayed: one.png");
        assert!(window.try_find_by_label("Retry loading image").is_none());
    })
    .unwrap();
}

// ---- citing assistant responses ----

use gpui_kit::test::{TestEventExt as _, TestQueryExt as _};

fn chat_item(id: &str, kind: kiln_app::model::ItemKind) -> Arc<kiln_app::model::TranscriptItem> {
    Arc::new(kiln_app::model::TranscriptItem {
        turn: Default::default(),
        id: kiln_app::model::ItemId::new(id),
        created_at: Utc::now(),
        kind,
    })
}

fn response(id: &str, markdown: &str) -> Arc<kiln_app::model::TranscriptItem> {
    chat_item(
        id,
        kiln_app::model::ItemKind::AssistantMessage {
            markdown: markdown.into(),
            streaming: false,
        },
    )
}

fn sent(id: &str, text: &str) -> Arc<kiln_app::model::TranscriptItem> {
    chat_item(
        id,
        kiln_app::model::ItemKind::UserMessage {
            text: text.into(),
            attachments: vec![],
            context: vec![],
        },
    )
}

/// Shows `items` as the conversation of the thread that is open at first.
fn converse(
    cx: &mut TestAppContext,
    window: WindowHandle<Root>,
    pushed: &Pushed,
    items: Vec<Arc<kiln_app::model::TranscriptItem>>,
) {
    push(
        pushed,
        Update::TranscriptLoaded {
            thread_id: ThreadId::new("t-sidebar"),
            items,
        },
    );
    cx.run_until_parked();
    frame(cx, window);
}

fn push(pushed: &Pushed, update: Update) {
    pushed.borrow().as_ref().unwrap().try_send(update).unwrap();
}

fn frame(cx: &mut TestAppContext, window: WindowHandle<Root>) {
    step_in(cx, window, &|window, cx| window.render_frame(cx));
    step_in(cx, window, &|window, cx| window.render_frame(cx));
}

/// Drags over the first line of a response, from its left edge to `width` further on.
fn select_in(
    cx: &mut TestAppContext,
    window: WindowHandle<Root>,
    message: &'static str,
    width: f32,
) {
    step_in(cx, window, &move |window, cx| {
        let row = window.find(message).bounds();
        let from = gpui_kit::point(row.left() + px(1.), row.top() + px(11.));
        window.drag(from, from + gpui_kit::point(px(width), px(0.)), cx);
    });
    frame(cx, window);
}

/// Clicks the element with this accessible name.
fn click_label(window: &mut gpui_kit::Window, label: &str, cx: &mut gpui_kit::App) {
    let at = window.find_by_label(label).bounds().center();
    window.drag(at, at, cx);
}

fn quotes(
    workspace: &Entity<Workspace>,
    cx: &mut TestAppContext,
) -> Vec<kiln_app::model::citations::AssistantCitation> {
    let text = cx.update(|cx| workspace.read(cx).composer_value(cx));
    kiln_protocol::assistant_citation::collect(&text)
        .into_iter()
        .map(|quote| quote.citation)
        .collect()
}

const RESPONSE: &str = "Café 🦀 needs a **mutex** here.";

#[gpui_kit::test]
fn cite_puts_the_selected_words_at_the_caret_and_takes_a_comment(cx: &mut TestAppContext) {
    let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
    converse(cx, window, &pushed, vec![response("m-1", RESPONSE)]);
    step_in(cx, window, &|window, cx| {
        workspace
            .read(cx)
            .composer_focus_handle(cx)
            .focus(window, cx);
        window.input("Whybother", cx);
        for _ in 0.."bother".len() {
            window.press("left", cx);
        }
        assert!(
            window
                .try_find_by_label("Cite selection in composer")
                .is_none()
        );
    });
    select_in(cx, window, "message-m-1", 500.);
    step_in(cx, window, &|window, cx| {
        assert!(window.try_find_by_label("Selection actions").is_some());
        click_label(window, "Cite selection in composer", cx);
    });
    frame(cx, window);
    let made = quotes(&workspace, cx).remove(0);
    assert_eq!(made.text, "Café 🦀 needs a mutex here.");
    // UTF-16: the crab is two units.
    assert_eq!((made.start, made.end), (0, 27));
    assert_eq!(made.message_id, "m-1");
    let text = cx.update(|cx| workspace.read(cx).composer_value(cx));
    assert!(
        text.starts_with("Why [") && text.ends_with(") bother"),
        "{text}"
    );
    // The comment field has the focus, and what is typed goes into the chip.
    step_in(cx, window, &|window, cx| {
        assert!(
            window
                .try_find_by_label("Comment on selected text")
                .is_some()
        );
        assert!(
            window
                .try_find_by_label("Cite selection in composer")
                .is_none()
        );
        window.input("is it?", cx);
    });
    frame(cx, window);
    assert_eq!(quotes(&workspace, cx)[0].comment.as_deref(), Some("is it?"));
    step_in(cx, window, &|window, cx| window.press("enter", cx));
    frame(cx, window);
    step_in(cx, window, &|window, cx| {
        assert!(window.try_find("citation-editor").is_none());
        assert_eq!(
            workspace.read(cx).composer_chips(cx),
            ["Cited response: is it?"]
        );
        // Back in the message, where the chip was put.
        window.input("so ", cx);
    });
    let text = cx.update(|cx| workspace.read(cx).composer_value(cx));
    assert!(text.ends_with(") so bother"), "{text}");
    assert!(commands.borrow().is_empty());
}

#[gpui_kit::test]
fn cancelling_a_new_citation_leaves_the_message_as_it_was(cx: &mut TestAppContext) {
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    converse(cx, window, &pushed, vec![response("m-1", RESPONSE)]);
    step_in(cx, window, &|window, cx| {
        workspace
            .read(cx)
            .composer_focus_handle(cx)
            .focus(window, cx);
        window.input("Why", cx);
    });
    select_in(cx, window, "message-m-1", 500.);
    // By keyboard: Tab reaches the button, Enter presses it, Escape cancels.
    step_in(cx, window, &|window, cx| window.press("tab", cx));
    step_in(cx, window, &|window, cx| window.press("enter", cx));
    frame(cx, window);
    assert_eq!(quotes(&workspace, cx).len(), 1);
    step_in(cx, window, &|window, cx| {
        window.input("never mind", cx);
        window.press("escape", cx);
    });
    frame(cx, window);
    let text = cx.update(|cx| workspace.read(cx).composer_value(cx));
    assert_eq!(text, "Why");
}

#[gpui_kit::test]
fn a_repeat_that_overlaps_itself_is_cited_where_it_was_selected(cx: &mut TestAppContext) {
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    converse(cx, window, &pushed, vec![response("m-1", "ha ha ha")]);
    // From past the end back to the second word.
    step_in(cx, window, &|window, cx| {
        let row = window.find("message-m-1").bounds();
        let y = row.top() + px(11.);
        let end = gpui_kit::point(row.left() + px(200.), y);
        window.drag(end, gpui_kit::point(row.left() + px(20.), y), cx);
        click_label(window, "Cite selection in composer", cx);
    });
    let made = quotes(&workspace, cx).remove(0);
    assert_eq!((made.text.as_str(), made.start), ("ha ha", 3));
    assert_eq!(made.prefix, "ha ");
}

#[gpui_kit::test]
fn a_comment_that_is_too_long_is_kept_open_and_holds_back_sending(cx: &mut TestAppContext) {
    let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
    converse(cx, window, &pushed, vec![response("m-1", RESPONSE)]);
    select_in(cx, window, "message-m-1", 500.);
    let long = "x".repeat(8_001);
    step_in(cx, window, &|window, cx| {
        click_label(window, "Cite selection in composer", cx);
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(long.clone()));
        window.press("secondary-v", cx);
    });
    step_in(cx, window, &|window, cx| {
        window.press("secondary-enter", cx);
    });
    // Neither sending nor citing something else throws it away.
    select_in(cx, window, "message-m-1", 60.);
    step_in(cx, window, &|window, cx| {
        click_label(window, "Cite selection in composer", cx);
        assert!(window.try_find("citation-comment-error").is_some());
    });
    assert!(commands.borrow().is_empty());
    let made = quotes(&workspace, cx);
    assert_eq!(made.len(), 1);
    assert_eq!(made[0].comment.as_ref().unwrap().len(), 8_000);
}

#[gpui_kit::test]
fn escape_dismisses_the_offer_until_something_else_is_selected(cx: &mut TestAppContext) {
    let (window, _, _, _, pushed) = open_with_hooks(cx);
    converse(cx, window, &pushed, vec![response("m-1", RESPONSE)]);
    select_in(cx, window, "message-m-1", 500.);
    step_in(cx, window, &|window, cx| {
        assert!(window.try_find("selection-actions").is_some());
        window.press("escape", cx);
        assert!(window.try_find("selection-actions").is_none());
    });
    select_in(cx, window, "message-m-1", 60.);
    step_in(cx, window, &|window, _| {
        assert!(window.try_find("selection-actions").is_some());
    });
}

#[gpui_kit::test]
fn only_a_selection_within_one_response_can_be_cited(cx: &mut TestAppContext) {
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    let long = "word ".repeat(1_700);
    converse(
        cx,
        window,
        &pushed,
        vec![
            response("m-1", RESPONSE),
            sent("u-1", "And this?"),
            response("m-2", "A channel."),
        ],
    );
    step_in(cx, window, &|window, cx| {
        let first = window.find("message-m-1").bounds();
        let last = window.find("message-m-2").bounds();
        window.drag(
            gpui_kit::point(first.left() + px(1.), first.top() + px(11.)),
            gpui_kit::point(last.left() + px(60.), last.top() + px(11.)),
            cx,
        );
    });
    frame(cx, window);
    step_in(cx, window, &|window, _| {
        assert!(window.try_find("selection-actions").is_none());
    });
    // Too long: the button says so and does nothing.
    converse(cx, window, &pushed, vec![response("m-3", &long)]);
    step_in(cx, window, &|window, cx| {
        workspace.update(cx, |ws, cx| ws.scroll_transcript_to_fraction(0., cx));
        window.render_frame(cx);
        window.click_at("message-m-3", gpui_kit::point(px(20.), px(11.)), cx);
        window.press("secondary-a", cx);
    });
    frame(cx, window);
    step_in(cx, window, &|window, cx| {
        click_label(window, "Selection is too long to cite", cx);
    });
    assert!(quotes(&workspace, cx).is_empty());
}

#[gpui_kit::test]
fn a_selection_outlives_the_response_growing_and_being_read_again(cx: &mut TestAppContext) {
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    converse(cx, window, &pushed, vec![response("m-1", RESPONSE)]);
    select_in(cx, window, "message-m-1", 500.);
    push(
        &pushed,
        Update::ItemUpserted {
            thread_id: ThreadId::new("t-sidebar"),
            item: response("m-1", &format!("{RESPONSE}\n\nMore of it.")),
        },
    );
    cx.run_until_parked();
    frame(cx, window);
    converse(
        cx,
        window,
        &pushed,
        vec![response("m-1", &format!("{RESPONSE}\n\nMore of it."))],
    );
    step_in(cx, window, &|window, cx| {
        click_label(window, "Cite selection in composer", cx);
    });
    let made = quotes(&workspace, cx).remove(0);
    assert_eq!(made.text, "Café 🦀 needs a mutex here.");
    assert_eq!(made.suffix, " More of it.");
}

fn quote_of(message: &str, comment: Option<&str>) -> kiln_app::model::citations::AssistantCitation {
    kiln_app::model::citations::AssistantCitation {
        environment_id: "env-local".into(),
        thread_id: "t-sidebar".into(),
        message_id: message.into(),
        text: "mutex".into(),
        comment: comment.map(Into::into),
        start: 0,
        end: 5,
        prefix: "".into(),
        suffix: "".into(),
    }
}

#[gpui_kit::test]
fn a_chip_reopens_its_comment_and_is_removed_as_one_piece(cx: &mut TestAppContext) {
    let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
    converse(cx, window, &pushed, vec![response("m-1", "mutex")]);
    select_in(cx, window, "message-m-1", 500.);
    step_in(cx, window, &|window, cx| {
        click_label(window, "Cite selection in composer", cx);
        window.input("first", cx);
        window.press("enter", cx);
    });
    frame(cx, window);
    // The chip is a named button, and beside it ⌥↩ opens it too.
    step_in(cx, window, &|window, cx| {
        window.press("left", cx);
        window.press("alt-enter", cx);
    });
    frame(cx, window);
    step_in(cx, window, &|window, cx| {
        window.input(" second", cx);
        window.press("escape", cx);
    });
    frame(cx, window);
    assert_eq!(quotes(&workspace, cx)[0].comment.as_deref(), Some("first"));
    step_in(cx, window, &|window, cx| {
        window.click("composer-citation-chip", cx);
    });
    frame(cx, window);
    // ⌘↩ in the comment saves it and sends the message.
    step_in(cx, window, &|window, cx| {
        window.input(" again", cx);
        window.press("secondary-enter", cx);
    });
    let sent = commands
        .borrow()
        .iter()
        .find_map(|command| match command {
            Command::SendMessage { text, .. } => Some(text.clone()),
            _ => None,
        })
        .expect("the message was sent");
    let sent = kiln_protocol::assistant_citation::collect(&sent)
        .remove(0)
        .citation;
    assert_eq!(sent.comment.as_deref(), Some("first again"));

    step_in(cx, window, &|window, cx| {
        workspace
            .read(cx)
            .composer_focus_handle(cx)
            .focus(window, cx);
        window.render_frame(cx);
    });
    select_in(cx, window, "message-m-1", 500.);
    step_in(cx, window, &|window, cx| {
        click_label(window, "Cite selection in composer", cx);
        window.press("enter", cx);
    });
    // The space put after it, then the whole chip.
    step_in(cx, window, &|window, cx| {
        window.press("backspace", cx);
        window.press("backspace", cx);
    });
    let text = cx.update(|cx| workspace.read(cx).composer_value(cx));
    assert_eq!(text, "");
}

#[gpui_kit::test]
fn a_sent_quote_opens_and_leads_back_to_the_words_it_came_from(cx: &mut TestAppContext) {
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    let quote = quote_of("m-1", Some("sure?")).marker();
    let gone = quote_of("m-gone", None).marker();
    let mut items = vec![response("m-1", "A mutex.")];
    items.extend((0..40).map(|n| response(&format!("filler-{n}"), "Filler\n\nFiller\n\nFiller")));
    items.push(sent("u-1", &format!("{quote} and {gone}")));
    converse(cx, window, &pushed, items);
    step_in(cx, window, &|window, cx| {
        assert!(window.try_find("message-m-1").is_none(), "scrolled away");
        window.click("citation-chip-u-1#quote-0", cx);
        assert!(
            window
                .try_find_by_label("Cited response: sure?, hide quote")
                .is_some()
        );
        // What it opened can be read, not only seen.
        assert!(window.try_find_by_label("Quote: mutex").is_some());
        window.click("citation-source-u-1#quote-0", cx);
    });
    frame(cx, window);
    step_in(cx, window, &|window, cx| {
        assert!(window.try_find("message-m-1").is_some());
        assert_eq!(workspace.read(cx).transcript_scroll_top().0, 0);
        assert!(window.try_find("citation-notice").is_none());
    });
    // One whose response is gone says so and keeps the words.
    step_in(cx, window, &|window, cx| {
        workspace.update(cx, |ws, cx| ws.scroll_transcript_to_fraction(1., cx));
        window.render_frame(cx);
        window.click("citation-chip-u-1#quote-1", cx);
        window.click("citation-source-u-1#quote-1", cx);
        assert!(
            window
                .try_find_by_label("The cited response is unavailable. It may have been removed. The selected text is still saved in your citation.")
                .is_some()
        );
        assert!(window.try_find("citation-notice-quote").is_some());
        click_label(window, "Dismiss citation notice", cx);
        assert!(window.try_find("citation-notice").is_none());
    });
}

#[gpui_kit::test]
fn a_quote_whose_words_changed_shows_the_response_and_the_saved_words(cx: &mut TestAppContext) {
    let (window, _, _, _, pushed) = open_with_hooks(cx);
    let quote = quote_of("m-1", None).marker();
    converse(
        cx,
        window,
        &pushed,
        vec![response("m-1", "A channel."), sent("u-1", &quote)],
    );
    step_in(cx, window, &|window, cx| {
        window.click("citation-chip-u-1#quote-0", cx);
        window.click("citation-source-u-1#quote-0", cx);
    });
    frame(cx, window);
    step_in(cx, window, &|window, _| {
        assert!(
            window
                .try_find_by_label("The quoted text has changed. Showing the source response. The saved quote is unchanged.")
                .is_some()
        );
    });
}

// ---- commenting on the diff ----

/// Opens the changes view of the first thread on the demo's diff.
fn show_changes(cx: &mut TestAppContext, window: WindowHandle<Root>, pushed: &Pushed) {
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.press("secondary-d", cx);
    });
    push_diff(cx, window, pushed, kiln_app::demo::DEMO_DIFF);
}

fn push_diff(cx: &mut TestAppContext, window: WindowHandle<Root>, pushed: &Pushed, diff: &str) {
    push(
        pushed,
        Update::DiffLoaded {
            thread_id: ThreadId::new("t-sidebar"),
            scope: kiln_app::model::diff::DiffScope::FullThread,
            result: Ok(diff.to_owned()),
        },
    );
    cx.run_until_parked();
    frame(cx, window);
}

/// The comments on diffs in the open thread's draft.
fn diff_comments(
    workspace: &Entity<Workspace>,
    cx: &mut TestAppContext,
) -> Vec<kiln_app::model::ReviewComment> {
    cx.update(|cx| {
        let excerpts = workspace.read(cx).state().composer_excerpts().iter();
        excerpts
            .filter_map(|e| match e {
                kiln_app::model::Excerpt::Review(comment) => Some(comment.clone()),
                kiln_app::model::Excerpt::Terminal(_) => None,
            })
            .collect()
    })
}

const REMOVED: &str = "Comment on removed line 4 of sidebar.rs";
const ADDED: &str = "Comment on added line 4 of sidebar.rs";

#[gpui_kit::test]
fn a_comment_on_a_removed_line_goes_to_the_message_and_is_sent_with_it(cx: &mut TestAppContext) {
    let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
    show_changes(cx, window, &pushed);
    step_in(cx, window, &|window, cx| {
        workspace
            .read(cx)
            .composer_focus_handle(cx)
            .focus(window, cx);
        window.input("Look:", cx);
        click_label(window, REMOVED, cx);
    });
    frame(cx, window);
    let on = "sidebar.rs L4 (before)";
    step_in(cx, window, &|window, cx| {
        // Nothing said yet, so nothing to add.
        let add = window.find_by_label(&format!("Add the comment on {on} to chat"));
        assert_eq!(add.disabled(), Some(true));
        // The field has the focus, and Enter is a line of the comment.
        window.input("Why drop", cx);
        window.press("enter", cx);
        window.input("this?", cx);
    });
    // The agent goes on working: what was captured stays.
    push_diff(cx, window, &pushed, "");
    step_in(cx, window, &|window, cx| {
        assert!(window.try_find_by_label(REMOVED).is_none());
        click_label(window, &format!("Add the comment on {on} to chat"), cx);
    });
    frame(cx, window);
    let made = diff_comments(&workspace, cx).remove(0);
    assert_eq!(made.text, "Why drop\nthis?");
    assert_eq!(made.file_path, "crates/kiln-app/src/ui/sidebar.rs");
    assert_eq!(
        made.diff,
        "@@ -4,1 +3,0 @@\n-use gpui_kit::component::{Icon, IconName};"
    );
    step_in(cx, window, &|window, cx| {
        assert!(window.try_find("diff-comment").is_none());
        assert_eq!(workspace.read(cx).composer_chips(cx), [on]);
        // Back in the message.
        window.input("thanks", cx);
        window.press("enter", cx);
    });
    let sent = commands.borrow().iter().find_map(|c| match c {
        Command::SendMessage { text, context, .. } => Some((text.clone(), context.clone())),
        _ => None,
    });
    let (text, context) = sent.unwrap();
    assert_eq!(text, format!("Look: {} thanks", made.reference()));
    assert_eq!(context.unwrap()["records"][0], made.record());
    // The sent chip opens the comment and lines it was sent with.
    frame(cx, window);
    step_in(cx, window, &|window, cx| {
        click_label(
            window,
            &format!("{on}, show comment and captured lines"),
            cx,
        );
    });
    frame(cx, window);
    step_in(cx, window, &|window, _| {
        assert!(
            window
                .try_find_by_label("Comment: Why drop\nthis?")
                .is_some()
        );
        assert!(
            window
                .try_find_by_label(&format!("Lines: {}", made.diff))
                .is_some()
        );
    });
}

#[gpui_kit::test]
fn dragging_and_shift_clicking_the_numbers_choose_a_range(cx: &mut TestAppContext) {
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    show_changes(cx, window, &pushed);
    // Upwards, let go beside the numbers.
    step_in(cx, window, &|window, cx| {
        let from = window.find_by_label(ADDED).bounds().center();
        let to = window.find_by_label(REMOVED).bounds().center();
        window.drag(from, to + gpui_kit::point(px(120.), px(0.)), cx);
    });
    frame(cx, window);
    step_in(cx, window, &|window, cx| {
        assert!(
            window
                .try_find_by_label("Comment on sidebar.rs L4")
                .is_some()
        );
        window.input("why both?", cx);
        // Two lines further: the comment moves to them with its words.
        let further = "Comment on added line 6 of sidebar.rs";
        let at = window.find_by_label(further).bounds().center();
        window.change_modifiers(gpui_kit::Modifiers::shift(), cx);
        window.drag(at, at, cx);
        window.change_modifiers(gpui_kit::Modifiers::none(), cx);
    });
    frame(cx, window);
    step_in(cx, window, &|window, cx| {
        window.press("secondary-enter", cx);
    });
    let made = diff_comments(&workspace, cx).remove(0);
    // The drag began on the added line 4, so that is where the range starts.
    assert_eq!(made.label, "sidebar.rs L4 to L6");
    assert_eq!(made.text, "why both?");
    assert_eq!(
        made.diff,
        "@@ -5,1 +4,3 @@\n+use gpui_kit::component::{Icon, IconName, Sizable as _};\n use gpui_kit::*;\n+use gpui_kit::prelude::FluentBuilder as _;"
    );
}

#[gpui_kit::test]
fn the_keyboard_chooses_lines_comments_and_backs_out(cx: &mut TestAppContext) {
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    show_changes(cx, window, &pushed);
    let focus_lines = |window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
        for _ in 0..400 {
            if window.find("diff-lines").focused() == Some(true) {
                return;
            }
            window.press("tab", cx);
            window.render_frame(cx);
        }
        panic!("Tab never reached the changed lines");
    };
    step_in(cx, window, &|window, cx| {
        focus_lines(window, cx);
        for key in ["down", "down", "down", "down", "shift-down"] {
            window.press(key, cx);
        }
    });
    frame(cx, window);
    step_in(cx, window, &|window, cx| {
        let lines = window.find("diff-lines");
        assert_eq!(
            lines.label(),
            Some("Changed lines, sidebar.rs L4 selected"),
            "a removed line and the one that replaced it"
        );
        // The other thread is not selected by the arrows.
        assert_eq!(
            workspace.read(cx).state().selected(),
            Some(&ThreadId::new("t-sidebar"))
        );
        window.press("enter", cx);
    });
    frame(cx, window);
    step_in(cx, window, &|window, cx| {
        window.input("never mind", cx);
        window.press("escape", cx);
    });
    frame(cx, window);
    step_in(cx, window, &|window, cx| {
        assert!(window.try_find("diff-comment").is_none());
        assert_eq!(window.find("diff-lines").focused(), Some(true));
        window.press("down", cx);
        window.press("enter", cx);
    });
    frame(cx, window);
    step_in(cx, window, &|window, cx| {
        window.input("kept", cx);
        window.press("secondary-enter", cx);
    });
    frame(cx, window);
    let made = diff_comments(&workspace, cx);
    assert_eq!(made.len(), 1);
    assert_eq!((&*made[0].label, &*made[0].text), ("sidebar.rs L1", "kept"));
    // Alt-Enter beside the chip reads it; deleting the chip drops the comment.
    step_in(cx, window, &|window, cx| {
        window.press("left", cx);
        window.render_frame(cx);
        window.press("alt-enter", cx);
        window.render_frame(cx);
        assert!(window.try_find_by_label("Comment: kept").is_some());
        window.press("backspace", cx);
    });
    frame(cx, window);
    step_in(cx, window, &|window, _| {
        assert!(window.try_find("composer-excerpt").is_none());
    });
    assert!(diff_comments(&workspace, cx).is_empty());
}

#[gpui_kit::test]
fn a_comment_being_written_stays_with_its_thread(cx: &mut TestAppContext) {
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    show_changes(cx, window, &pushed);
    step_in(cx, window, &|window, cx| click_label(window, ADDED, cx));
    frame(cx, window);
    step_in(cx, window, &|window, cx| {
        window.input("half", cx);
        window.click("thread-t-relay", cx);
    });
    frame(cx, window);
    step_in(cx, window, &|window, cx| {
        assert!(window.try_find("diff-comment").is_none());
        window.click("thread-t-sidebar", cx);
    });
    frame(cx, window);
    step_in(cx, window, &|window, cx| {
        click_label(window, "Add the comment on sidebar.rs L4 to chat", cx);
    });
    let made = diff_comments(&workspace, cx);
    assert_eq!(made[0].text, "half");
}

#[gpui_kit::test]
fn a_comment_waits_while_the_agent_has_a_question(cx: &mut TestAppContext) {
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        window.click("thread-t-flaky", cx);
        window.render_frame(cx);
        window.press("secondary-d", cx);
    });
    push(
        &pushed,
        Update::DiffLoaded {
            thread_id: ThreadId::new("t-flaky"),
            scope: kiln_app::model::diff::DiffScope::FullThread,
            result: Ok(kiln_app::demo::DEMO_DIFF.to_owned()),
        },
    );
    cx.run_until_parked();
    frame(cx, window);
    step_in(cx, window, &|window, cx| click_label(window, ADDED, cx));
    frame(cx, window);
    let add = "Add the comment on sidebar.rs L4 to chat";
    step_in(cx, window, &|window, cx| {
        assert!(window.try_find("question-card").is_some());
        window.input("Why?", cx);
        window.render_frame(cx);
        click_label(window, add, cx);
    });
    frame(cx, window);
    assert!(diff_comments(&workspace, cx).is_empty());
    step_in(cx, window, &|window, _| {
        // Still there to add once the question is answered.
        assert!(window.try_find_by_label(add).is_some());
    });
}

#[gpui_kit::test]
fn choosing_other_lines_moves_the_comment_being_written(cx: &mut TestAppContext) {
    let (window, workspace, _, _, pushed) = open_with_hooks(cx);
    show_changes(cx, window, &pushed);
    step_in(cx, window, &|window, cx| click_label(window, ADDED, cx));
    frame(cx, window);
    step_in(cx, window, &|window, cx| {
        window.input("why?", cx);
        for _ in 0..400 {
            if window.find("diff-lines").focused() == Some(true) {
                break;
            }
            window.press("shift-tab", cx);
            window.render_frame(cx);
        }
        window.press("down", cx);
    });
    frame(cx, window);
    step_in(cx, window, &|window, cx| {
        let lines = window.find("diff-lines");
        assert_eq!(lines.label(), Some("Changed lines, sidebar.rs L5 selected"));
        click_label(window, "Add the comment on sidebar.rs L5 to chat", cx);
    });
    let made = diff_comments(&workspace, cx);
    assert_eq!((&*made[0].label, &*made[0].text), ("sidebar.rs L5", "why?"));
}

#[gpui_kit::test]
fn telegram_settings_appear_only_for_a_server_that_offers_them(cx: &mut TestAppContext) {
    use kiln_app::model::EnvironmentKind::Local;
    let ((window, _, _, _, _), tx) = empty_world(cx, &[("local", Local)]);
    let step = |cx: &mut TestAppContext, f: &dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)| {
        cx.update_window(window.into(), |_, window, cx| f(window, cx))
            .unwrap();
    };
    step(cx, &|window, cx| {
        window.render_frame(cx);
        window.press("secondary-,", cx);
        window.render_frame(cx);
        assert!(window.try_find("settings-nav-access").is_some());
        assert!(window.try_find("settings-nav-telegram").is_none());
    });

    let mut capable = environment("local", Local);
    capable.telegram = true;
    tx.try_send(Update::EnvironmentUpserted(capable)).unwrap();
    cx.run_until_parked();
    step(cx, &|window, cx| {
        window.render_frame(cx);
        window.click("settings-nav-telegram", cx);
        window.render_frame(cx);
        assert!(window.try_find("settings-telegram").is_some());
    });
}

/// Codex's async question sits in the timeline as named buttons, the composer stays, and one
/// click sends the answer.
#[gpui_kit::test]
fn a_question_asked_by_message_is_answered_from_the_timeline(cx: &mut TestAppContext) {
    use kiln_app::model::question::Answer;
    use kiln_app::model::{
        ItemId, ItemKind, Question, QuestionOption, QuestionState, RequestId, TranscriptItem,
    };
    let (window, _workspace, commands, _, pushed) = open_with_hooks(cx);
    let option = |label: &str| QuestionOption {
        label: label.into(),
        description: String::new(),
        value: None,
    };
    let tx = pushed.borrow().clone().unwrap();
    tx.try_send(Update::TranscriptLoaded {
        thread_id: ThreadId::new("t-sidebar"),
        items: vec![Arc::new(TranscriptItem {
            turn: Default::default(),
            id: ItemId::new("asked"),
            created_at: Utc::now(),
            kind: ItemKind::Question {
                request_id: RequestId::new("req"),
                questions: vec![Question {
                    id: "0".into(),
                    header: "Question".into(),
                    question: "Which branch?".into(),
                    options: vec![option("main"), option("dev")],
                    multi_select: false,
                    allow_custom_answer: None,
                    initial_answer: None,
                    required: None,
                }],
                state: QuestionState::Pending,
                answers: Vec::new(),
                by_message: true,
                unanswerable: None,
                by_subagent: false,
            },
        })],
    })
    .unwrap();
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("question-card").is_none());
        assert_eq!(window.find("message-question-req-0-1").label(), Some("dev"));
        assert!(window.try_find("message-question-dismiss-req").is_some());
        window.click("message-question-req-0-1", cx);
        window.render_frame(cx);
        assert!(window.try_find("message-question-req-0-1").is_none());
    });
    let sent = commands.borrow().clone();
    let [Command::RespondToQuestion { answers, .. }] = sent.as_slice() else {
        panic!("{sent:?}");
    };
    assert_eq!(answers, &[("0".to_owned(), Answer::Single("dev".into()))]);
}

// ---- #169: a child's approval and question, answered from the parent ----

/// A delegated child of the demo's open thread, running and waiting on the user.
fn waiting_child(id: &str, title: &str, is_question: bool) -> kiln_app::model::ThreadShell {
    let mut shell = demo_snapshot(Utc::now())
        .threads
        .into_iter()
        .find(|t| t.id.as_str() == "t-sidebar")
        .unwrap();
    shell.id = ThreadId::new(id);
    shell.title = title.into();
    shell.lineage = kiln_app::model::Lineage {
        parent: Some(ThreadId::new("t-sidebar")),
        subagent: true,
        ..Default::default()
    };
    shell.activity.run_active = true;
    shell.activity.pending_request = Some(kiln_app::model::PendingRequest {
        is_question,
        created_at: Utc::now(),
    });
    shell
}

fn request_item(id: &str, kind: kiln_app::model::ItemKind) -> Arc<kiln_app::model::TranscriptItem> {
    Arc::new(kiln_app::model::TranscriptItem {
        id: kiln_app::model::ItemId::new(format!("item-{id}")),
        created_at: Utc::now(),
        turn: Default::default(),
        kind,
    })
}

#[gpui_kit::test]
fn a_childs_approval_is_shown_in_the_parent_and_answered_on_the_child(cx: &mut TestAppContext) {
    use kiln_app::model::{ApprovalDecision, ApprovalState, ItemKind, RequestId};
    let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
    cx.run_until_parked();
    push(
        &pushed,
        Update::ThreadUpserted(waiting_child("kid", "Fix the build", false)),
    );
    cx.run_until_parked();
    assert_eq!(
        WATCHED.with(|w| w.borrow().last().cloned()),
        Some(vec![ThreadId::new("kid")])
    );
    push(
        &pushed,
        Update::RequestsLoaded {
            thread_id: ThreadId::new("kid"),
            items: vec![request_item(
                "r1",
                ItemKind::Approval {
                    request_id: RequestId::new("r1"),
                    summary: "Run a command".into(),
                    detail: "cargo build".into(),
                    app_name: None,
                    options: Vec::new(),
                    state: ApprovalState::Pending,
                    unanswerable: None,
                    by_subagent: false,
                },
            )],
        },
    );
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        let card = window.find("child-approval-card-r1");
        assert_eq!(card.label(), Some("Approval needed from Fix the build"));
        assert_eq!(
            window.find("child-approval-choice-r1-1").label(),
            Some("Approve Fix the build: Run a command")
        );
        window.click("child-approval-choice-r1-1", cx);
        window.render_frame(cx);
        assert!(window.try_find("child-approval-card-r1").is_none());
    });
    assert_eq!(
        commands.borrow().as_slice(),
        [Command::RespondToApproval {
            thread_id: ThreadId::new("kid"),
            request_id: RequestId::new("r1"),
            decision: ApprovalDecision::Approve,
        }]
    );
    // The open thread is still the parent.
    cx.update(|cx| {
        assert_eq!(
            workspace.read(cx).state().selected(),
            Some(&ThreadId::new("t-sidebar"))
        )
    });
}

#[gpui_kit::test]
fn a_childs_question_is_answered_from_the_parent_by_keyboard(cx: &mut TestAppContext) {
    use kiln_app::model::{ItemKind, Question, QuestionOption, QuestionState, RequestId};
    let (window, _workspace, commands, _, pushed) = open_with_hooks(cx);
    cx.run_until_parked();
    push(
        &pushed,
        Update::ThreadUpserted(waiting_child("kid", "Pick a colour", true)),
    );
    cx.run_until_parked();
    let option = |label: &str| QuestionOption {
        label: label.into(),
        description: String::new(),
        value: None,
    };
    push(
        &pushed,
        Update::RequestsLoaded {
            thread_id: ThreadId::new("kid"),
            items: vec![request_item(
                "r2",
                ItemKind::Question {
                    request_id: RequestId::new("r2"),
                    questions: vec![Question {
                        id: "colour".into(),
                        header: "Colour".into(),
                        question: "Which colour?".into(),
                        options: vec![option("Red"), option("Blue")],
                        multi_select: false,
                        allow_custom_answer: Some(false),
                        initial_answer: None,
                        required: None,
                    }],
                    state: QuestionState::Pending,
                    answers: Vec::new(),
                    by_message: false,
                    unanswerable: None,
                    by_subagent: false,
                },
            )],
        },
    );
    cx.run_until_parked();
    step_in(cx, window, &|window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find("child-question-card-r2").label(),
            Some("Pick a colour has a question")
        );
        assert_eq!(
            window.find("child-r2-q-colour-opt-1").label(),
            Some("Pick a colour: Blue")
        );
    });
    // Tab to the second choice and press it.
    let option_focused = |window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
        window.render_frame(cx);
        window.find("child-r2-q-colour-opt-1").focused() == Some(true)
    };
    let mut reached = false;
    for _ in 0..60 {
        reached = cx
            .update_window(window.into(), |_, window, cx| option_focused(window, cx))
            .unwrap();
        if reached {
            break;
        }
        step_in(cx, window, &|window, cx| window.press("tab", cx));
    }
    assert!(reached, "the option takes focus");
    step_in(cx, window, &|window, cx| {
        window.press("enter", cx);
        window.render_frame(cx);
        window.click("child-r2-question-submit", cx);
        window.render_frame(cx);
        assert!(window.try_find("child-question-card-r2").is_none());
    });
    let sent = commands.borrow().clone();
    let [
        Command::RespondToQuestion {
            thread_id, answers, ..
        },
    ] = sent.as_slice()
    else {
        panic!("{sent:?}");
    };
    assert_eq!(thread_id.as_str(), "kid");
    assert_eq!(answers.len(), 1);
}
