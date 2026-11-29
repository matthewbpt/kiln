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

/// Hands out the demo snapshot and records every command.
#[derive(Default)]
struct RecordingBackend {
    commands: Rc<RefCell<Vec<Command>>>,
}

impl Backend for RecordingBackend {
    fn subscribe(&self) -> async_channel::Receiver<Update> {
        let (tx, rx) = async_channel::unbounded();
        tx.try_send(Update::Snapshot(demo_snapshot(Utc::now())))
            .unwrap();
        // Keep the stream open for the test's lifetime.
        std::mem::forget(tx);
        rx
    }

    fn execute(&self, command: Command) {
        self.commands.borrow_mut().push(command);
    }
}

fn open(
    cx: &mut TestAppContext,
) -> (
    WindowHandle<Root>,
    Entity<Workspace>,
    Rc<RefCell<Vec<Command>>>,
) {
    cx.update(t3_app::init);
    let backend = RecordingBackend::default();
    let commands = backend.commands.clone();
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
    (window, workspace, commands)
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
