//! A terminal with no PTY of its own: its input goes to a channel, for a PTY that lives elsewhere.

use kiln_terminal::{Input, Key, KeyEvent, Modifiers, Size, Terminal, Theme};

fn remote() -> (Terminal, kiln_terminal::InputReceiver) {
    Terminal::remote(Size { cols: 20, rows: 4 }, Theme::default()).unwrap()
}

#[test]
fn typed_input_and_pasted_text_go_to_the_input_channel() {
    let (mut term, input) = remote();
    term.send_text("ls\r");
    assert_eq!(input.try_recv().unwrap(), Input::Typed(b"ls\r".to_vec()));
    term.send_key(&KeyEvent {
        key: Key::Char('a'),
        mods: Modifiers::default(),
        text: Some("a".into()),
        repeat: false,
    });
    assert_eq!(input.try_recv().unwrap(), Input::Typed(b"a".to_vec()));
    term.paste("x\ny");
    assert_eq!(input.try_recv().unwrap(), Input::Typed(b"x\ry".to_vec()));
}

#[test]
fn answers_to_terminal_queries_are_marked_as_replies() {
    let (mut term, input) = remote();
    // Device status report: the terminal answers with the cursor position.
    term.feed(b"ab\x1b[6n");
    assert_eq!(
        input.try_recv().unwrap(),
        Input::Reply(b"\x1b[1;3R".to_vec())
    );
}

#[test]
fn nothing_is_sent_once_the_process_has_exited() {
    let (mut term, input) = remote();
    term.handle(kiln_terminal::Output::Exited(kiln_terminal::ExitStatus {
        code: 0,
        signal: None,
    }));
    term.send_text("x");
    assert!(input.try_recv().is_err());
}
