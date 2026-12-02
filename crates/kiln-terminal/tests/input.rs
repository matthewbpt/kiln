//! Input seam: UI-agnostic key events / paste text → PTY bytes.

use kiln_terminal::{Key, KeyEvent, Modifiers, Size, Terminal, Theme};

fn term() -> Terminal {
    Terminal::new(Size { cols: 80, rows: 24 }, Theme::default()).unwrap()
}

const NONE: Modifiers = Modifiers::NONE;
const SHIFT: Modifiers = Modifiers {
    shift: true,
    ..Modifiers::NONE
};
const CTRL: Modifiers = Modifiers {
    ctrl: true,
    ..Modifiers::NONE
};
const ALT: Modifiers = Modifiers {
    alt: true,
    ..Modifiers::NONE
};

fn ev(key: Key, mods: Modifiers, text: Option<&str>) -> KeyEvent {
    KeyEvent {
        key,
        mods,
        text: text.map(str::to_owned),
        repeat: false,
    }
}

#[test]
fn key_table_encodes_legacy_bytes() {
    let cases: &[(KeyEvent, &[u8])] = &[
        (ev(Key::Char('a'), NONE, Some("a")), b"a"),
        (ev(Key::Char('a'), SHIFT, Some("A")), b"A"),
        (ev(Key::Char('1'), SHIFT, Some("!")), b"!"),
        (ev(Key::Char(' '), NONE, Some(" ")), b" "),
        (ev(Key::Char('c'), CTRL, None), b"\x03"),
        (ev(Key::Char('d'), CTRL, Some("d")), b"\x04"),
        (ev(Key::Char('b'), ALT, Some("b")), b"\x1bb"),
        (ev(Key::Char('é'), NONE, Some("é")), "é".as_bytes()),
        (ev(Key::Char('!'), SHIFT, Some("!")), b"!"),
        // macOS function-key private-use chars are not text.
        (ev(Key::Char('a'), NONE, Some("\u{F700}")), b"a"),
        (ev(Key::Enter, NONE, None), b"\r"),
        (ev(Key::Tab, NONE, None), b"\t"),
        (ev(Key::Tab, SHIFT, None), b"\x1b[Z"),
        (ev(Key::Backspace, NONE, None), b"\x7f"),
        (ev(Key::Escape, NONE, None), b"\x1b"),
        (ev(Key::Up, NONE, None), b"\x1b[A"),
        (ev(Key::Left, CTRL, None), b"\x1b[1;5D"),
        (ev(Key::Home, NONE, None), b"\x1b[H"),
        (ev(Key::Delete, NONE, None), b"\x1b[3~"),
        (ev(Key::PageUp, NONE, None), b"\x1b[5~"),
        (ev(Key::F(1), NONE, None), b"\x1bOP"),
        (ev(Key::F(5), NONE, None), b"\x1b[15~"),
    ];
    let mut t = term();
    for (event, want) in cases {
        assert_eq!(
            t.encode_key(event),
            want.to_vec(),
            "{event:?} → {:?}",
            want.escape_ascii().to_string()
        );
    }
}

#[test]
fn key_encoding_follows_program_modes() {
    let mut t = term();
    // DECCKM: application cursor keys.
    t.feed(b"\x1b[?1h");
    assert_eq!(t.encode_key(&ev(Key::Up, NONE, None)), b"\x1bOA");
    t.feed(b"\x1b[?1l");
    assert_eq!(t.encode_key(&ev(Key::Up, NONE, None)), b"\x1b[A");
}

#[test]
fn paste_is_bracketed_only_when_enabled() {
    let mut t = term();
    assert_eq!(t.encode_paste("ls\nrm"), b"ls\rrm");
    t.feed(b"\x1b[?2004h");
    assert_eq!(t.encode_paste("ls\nrm"), b"\x1b[200~ls\nrm\x1b[201~");
    // A pasted end marker must not break out of bracketed paste.
    let out = t.encode_paste("a\x1b[201~b");
    assert!(out.starts_with(b"\x1b[200~"));
    assert_eq!(out.windows(6).filter(|w| w == b"\x1b[201~").count(), 1);
}
