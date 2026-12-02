//! GPUI keystrokes → what a terminal does with them.
//!
//! Printable keys are *not* encoded here: they are left to GPUI's text-input path (the IME
//! handler), which yields committed text for dead keys and composition alike. Everything else
//! (named keys, ctrl/alt chords) is encoded by libghostty so it follows the modes the program
//! enabled.

use gpui_kit::Keystroke;
use kiln_terminal::{Key, KeyEvent, Modifiers};

/// What a key press means to the terminal pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyAction {
    /// Encode and send this key.
    Send(KeyEvent),
    /// Plain text: let the IME / text-input path deliver it.
    Text,
    /// Copy the selection.
    Copy,
    /// Paste the clipboard.
    Paste,
    /// Not ours (app shortcuts, lone modifiers).
    Ignore,
}

/// Classifies a key press. `mac` selects ⌘C/⌘V instead of Ctrl+Shift+C/V for copy and paste.
pub fn classify(ks: &Keystroke, repeat: bool, mac: bool) -> KeyAction {
    let m = &ks.modifiers;
    let key = ks.key.as_str();
    if mac && m.platform && !m.control && !m.alt {
        return match key {
            "c" => KeyAction::Copy,
            "v" => KeyAction::Paste,
            _ => KeyAction::Ignore,
        };
    }
    if !mac && m.control && m.shift && !m.alt && !m.platform {
        match key {
            "c" => return KeyAction::Copy,
            "v" => return KeyAction::Paste,
            _ => {}
        }
    }
    if m.platform {
        return KeyAction::Ignore;
    }
    let mods = Modifiers {
        shift: m.shift,
        ctrl: m.control,
        alt: m.alt,
        super_key: false,
    };
    let named = named_key(key);
    let printable = key == "space" || key.chars().count() == 1;
    let key = match named {
        Some(k) => k,
        None if printable && (m.control || m.alt) => {
            Key::Char(if key == "space" { ' ' } else { first_char(key) })
        }
        None if printable => return KeyAction::Text,
        None => return KeyAction::Ignore,
    };
    let text = (!m.control && !m.alt)
        .then(|| ks.key_char.clone())
        .flatten()
        .filter(|t| !t.is_empty());
    KeyAction::Send(KeyEvent {
        key,
        mods,
        text,
        repeat,
    })
}

fn first_char(s: &str) -> char {
    s.chars().next().unwrap_or(' ')
}

fn named_key(key: &str) -> Option<Key> {
    Some(match key {
        "enter" => Key::Enter,
        "tab" => Key::Tab,
        "backspace" => Key::Backspace,
        "escape" => Key::Escape,
        "delete" => Key::Delete,
        "insert" => Key::Insert,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" => Key::PageUp,
        "pagedown" => Key::PageDown,
        "up" => Key::Up,
        "down" => Key::Down,
        "left" => Key::Left,
        "right" => Key::Right,
        f if f.len() >= 2 && f.starts_with('f') => {
            let n: u8 = f[1..].parse().ok()?;
            (1..=25).contains(&n).then_some(Key::F(n))?
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ks(s: &'static str) -> Keystroke {
        let mut ks = Keystroke::parse(s).unwrap();
        if ks.key_char.is_none()
            && ks.key.chars().count() == 1
            && !ks.modifiers.control
            && !ks.modifiers.platform
        {
            ks.key_char = Some(ks.key.clone());
        }
        ks
    }

    fn sent(action: KeyAction) -> KeyEvent {
        match action {
            KeyAction::Send(ev) => ev,
            other => panic!("expected Send, got {other:?}"),
        }
    }

    #[test]
    fn printable_keys_go_through_text_input() {
        assert_eq!(classify(&ks("a"), false, true), KeyAction::Text);
        assert_eq!(classify(&ks("shift-a"), false, true), KeyAction::Text);
        assert_eq!(classify(&ks("space"), false, true), KeyAction::Text);
    }

    #[test]
    fn control_chords_are_encoded_with_the_base_character() {
        let ev = sent(classify(&ks("ctrl-c"), false, true));
        assert_eq!(ev.key, Key::Char('c'));
        assert!(ev.mods.ctrl);
        assert_eq!(ev.text, None);
    }

    #[test]
    fn alt_chords_are_encoded_as_alt() {
        let ev = sent(classify(&ks("alt-b"), false, true));
        assert_eq!((ev.key, ev.mods.alt), (Key::Char('b'), true));
    }

    #[test]
    fn named_keys_map_with_modifiers_and_repeat() {
        let ev = sent(classify(&ks("shift-tab"), true, true));
        assert_eq!(ev.key, Key::Tab);
        assert!(ev.mods.shift && ev.repeat);
        assert_eq!(sent(classify(&ks("enter"), false, true)).key, Key::Enter);
        assert_eq!(sent(classify(&ks("up"), false, true)).key, Key::Up);
        assert_eq!(sent(classify(&ks("pageup"), false, true)).key, Key::PageUp);
        assert_eq!(sent(classify(&ks("f5"), false, true)).key, Key::F(5));
    }

    #[test]
    fn copy_and_paste_follow_the_platform_convention() {
        assert_eq!(classify(&ks("cmd-c"), false, true), KeyAction::Copy);
        assert_eq!(classify(&ks("cmd-v"), false, true), KeyAction::Paste);
        assert_eq!(classify(&ks("ctrl-shift-c"), false, false), KeyAction::Copy);
        assert_eq!(
            classify(&ks("ctrl-shift-v"), false, false),
            KeyAction::Paste
        );
        // Plain ctrl-c is interrupt on every platform.
        assert!(matches!(
            classify(&ks("ctrl-c"), false, false),
            KeyAction::Send(_)
        ));
    }

    #[test]
    fn other_command_chords_and_lone_modifiers_are_not_ours() {
        assert_eq!(classify(&ks("cmd-k"), false, true), KeyAction::Ignore);
        assert_eq!(classify(&ks("shift"), false, true), KeyAction::Ignore);
    }
}
