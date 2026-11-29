//! Translate GPUI keystrokes into libghostty key events.
//!
//! GPUI gives us `Keystroke { key, key_char, modifiers }` where `key` is the
//! (ASCII-equivalent) name of the key and `key_char` is the text it would
//! type. libghostty's key encoder wants a *physical* key code, the mods, the
//! layout text (without Ctrl transformations) and the unshifted codepoint; it
//! then produces legacy / xterm modifyOtherKeys / Kitty-protocol bytes
//! depending on the modes the running program has enabled.
//!
//! The mapping from GPUI's `key` string to a physical key is a US-layout
//! approximation — good enough for a spike. A real client should get the
//! platform scancode (GPUI doesn't currently expose it) or keep this table and
//! rely on `key_char` for text.

use ghostty_vt::key::{Action, Event, Key, Mods};
use gpui_kit::Keystroke;

pub fn to_ghostty_event(ks: &Keystroke, is_held: bool) -> Option<Event> {
    let key = map_key(&ks.key)?;
    let mut ev = Event::new().ok()?;
    ev.set_action(if is_held { Action::Repeat } else { Action::Press });
    ev.set_key(key);

    let mut mods = Mods::empty();
    if ks.modifiers.shift {
        mods |= Mods::SHIFT;
    }
    if ks.modifiers.control {
        mods |= Mods::CTRL;
    }
    if ks.modifiers.alt {
        mods |= Mods::ALT;
    }
    if ks.modifiers.platform {
        mods |= Mods::SUPER;
    }
    ev.set_mods(mods);

    // Layout text: must be printable (no C0 controls / PUA function keys).
    let text = ks.key_char.as_deref().filter(|t| {
        !t.is_empty()
            && t.chars()
                .all(|c| !c.is_control() && !('\u{F700}'..='\u{F8FF}').contains(&c))
    });
    // With Ctrl held, macOS may report key_char as the control char (filtered
    // above) or None; fall back to the key name so the encoder sees "c" for ^C.
    let text = text.map(str::to_owned).or_else(|| {
        (ks.key.chars().count() == 1 && !ks.key.chars().next().unwrap().is_control())
            .then(|| ks.key.clone())
    });
    if ks.key == "space" {
        ev.set_utf8(Some(" "));
        ev.set_unshifted_codepoint(' ');
    } else if ks.key.chars().count() == 1 {
        // Named keys (enter, tab, arrows, ...) must not carry text.
        ev.set_utf8(text);
        if let Some(c) = ks.key.chars().next() {
            ev.set_unshifted_codepoint(c.to_ascii_lowercase());
        }
    }
    Some(ev)
}

fn map_key(key: &str) -> Option<Key> {
    use Key::*;
    Some(match key {
        "a" => A,
        "b" => B,
        "c" => C,
        "d" => D,
        "e" => E,
        "f" => F,
        "g" => G,
        "h" => H,
        "i" => I,
        "j" => J,
        "k" => K,
        "l" => L,
        "m" => M,
        "n" => N,
        "o" => O,
        "p" => P,
        "q" => Q,
        "r" => R,
        "s" => S,
        "t" => T,
        "u" => U,
        "v" => V,
        "w" => W,
        "x" => X,
        "y" => Y,
        "z" => Z,
        "0" | ")" => Digit0,
        "1" | "!" => Digit1,
        "2" | "@" => Digit2,
        "3" | "#" => Digit3,
        "4" | "$" => Digit4,
        "5" | "%" => Digit5,
        "6" | "^" => Digit6,
        "7" | "&" => Digit7,
        "8" | "*" => Digit8,
        "9" | "(" => Digit9,
        "`" | "~" => Backquote,
        "\\" | "|" => Backslash,
        "[" | "{" => BracketLeft,
        "]" | "}" => BracketRight,
        "," | "<" => Comma,
        "=" | "+" => Equal,
        "-" | "_" => Minus,
        "." | ">" => Period,
        "'" | "\"" => Quote,
        ";" | ":" => Semicolon,
        "/" | "?" => Slash,
        "space" | " " => Space,
        "enter" => Enter,
        "tab" => Tab,
        "backspace" => Backspace,
        "escape" => Escape,
        "delete" => Delete,
        "insert" => Insert,
        "home" => Home,
        "end" => End,
        "pageup" => PageUp,
        "pagedown" => PageDown,
        "up" => ArrowUp,
        "down" => ArrowDown,
        "left" => ArrowLeft,
        "right" => ArrowRight,
        "f1" => F1,
        "f2" => F2,
        "f3" => F3,
        "f4" => F4,
        "f5" => F5,
        "f6" => F6,
        "f7" => F7,
        "f8" => F8,
        "f9" => F9,
        "f10" => F10,
        "f11" => F11,
        "f12" => F12,
        // Lone modifier presses produce no bytes; ignore them.
        _ => return None,
    })
}
