//! UI-agnostic key events and their translation to libghostty key events.
//!
//! libghostty's encoder wants a *physical* key, the modifiers, the layout
//! text (no Ctrl transformation) and the unshifted codepoint. It then emits
//! legacy / xterm modifyOtherKeys / Kitty-protocol bytes according to the
//! modes the running program enabled. The UI maps its own key type to
//! [`KeyEvent`]; [`Key::Char`] uses a US-layout table for the physical key and
//! relies on `text` for what was actually typed.

use ghostty_vt::key::{self, Action, Mods};

/// A key press, independent of any UI toolkit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyEvent {
    /// Which key.
    pub key: Key,
    /// Held modifiers.
    pub mods: Modifiers,
    /// Text the key produces with the current layout and Shift (e.g. `"A"`),
    /// without Ctrl/Alt applied. `None` for named keys or when unknown; must
    /// not contain control characters.
    pub text: Option<String>,
    /// Auto-repeat rather than first press.
    pub repeat: bool,
}

/// A key. Printable keys are [`Key::Char`] with their *unshifted* character
/// (`'a'`, `'1'`, `'['`, `' '`); shifted US symbols (`'!'`) are accepted and
/// mapped to their base key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum Key {
    Char(char),
    Enter,
    Tab,
    Backspace,
    Escape,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    Up,
    Down,
    Left,
    Right,
    /// Function key `F1`..=`F25`.
    F(u8),
}

/// Modifier keys.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    /// Shift.
    pub shift: bool,
    /// Control.
    pub ctrl: bool,
    /// Alt / Option (always treated as Alt, i.e. ESC-prefixed).
    pub alt: bool,
    /// Super / Command / Windows. Passed to the encoder (Kitty protocol can
    /// report it); the UI should keep its own Cmd/Super shortcuts (copy,
    /// paste, keybindings) and not forward those presses.
    pub super_key: bool,
}

impl Modifiers {
    /// No modifiers.
    pub const NONE: Self = Self {
        shift: false,
        ctrl: false,
        alt: false,
        super_key: false,
    };
}

pub(crate) fn to_vt_event(ev: &KeyEvent) -> Option<key::Event> {
    let mut out = key::Event::new().ok()?;
    out.set_action(if ev.repeat {
        Action::Repeat
    } else {
        Action::Press
    });
    let mut mods = Mods::empty();
    for (on, m) in [
        (ev.mods.shift, Mods::SHIFT),
        (ev.mods.ctrl, Mods::CTRL),
        (ev.mods.alt, Mods::ALT),
        (ev.mods.super_key, Mods::SUPER),
    ] {
        if on {
            mods |= m;
        }
    }
    out.set_mods(mods);
    out.set_key(physical_key(ev.key));
    if let Key::Char(c) = ev.key {
        let base = unshifted(c);
        let text = ev
            .text
            .as_deref()
            .filter(|t| !t.is_empty() && !t.chars().any(not_text))
            .map(str::to_owned)
            // Ctrl chords often report no text; the encoder needs the key's
            // character to produce e.g. ^C.
            .or_else(|| (!not_text(c)).then(|| c.to_string()));
        out.set_utf8(text);
        out.set_unshifted_codepoint(base);
    }
    Some(out)
}

/// C0/C1 controls and the macOS function-key private-use range must never
/// reach the encoder as text.
fn not_text(c: char) -> bool {
    c.is_control() || ('\u{F700}'..='\u{F8FF}').contains(&c)
}

/// The US-layout unshifted character for a (possibly shifted) key character.
fn unshifted(c: char) -> char {
    match c {
        ')' => '0',
        '!' => '1',
        '@' => '2',
        '#' => '3',
        '$' => '4',
        '%' => '5',
        '^' => '6',
        '&' => '7',
        '*' => '8',
        '(' => '9',
        '~' => '`',
        '|' => '\\',
        '{' => '[',
        '}' => ']',
        '<' => ',',
        '+' => '=',
        '_' => '-',
        '>' => '.',
        '"' => '\'',
        ':' => ';',
        '?' => '/',
        c => c.to_ascii_lowercase(),
    }
}

fn physical_key(k: Key) -> key::Key {
    use key::Key as K;
    match k {
        Key::Char(c) => match unshifted(c) {
            'a' => K::A,
            'b' => K::B,
            'c' => K::C,
            'd' => K::D,
            'e' => K::E,
            'f' => K::F,
            'g' => K::G,
            'h' => K::H,
            'i' => K::I,
            'j' => K::J,
            'k' => K::K,
            'l' => K::L,
            'm' => K::M,
            'n' => K::N,
            'o' => K::O,
            'p' => K::P,
            'q' => K::Q,
            'r' => K::R,
            's' => K::S,
            't' => K::T,
            'u' => K::U,
            'v' => K::V,
            'w' => K::W,
            'x' => K::X,
            'y' => K::Y,
            'z' => K::Z,
            '0' => K::Digit0,
            '1' => K::Digit1,
            '2' => K::Digit2,
            '3' => K::Digit3,
            '4' => K::Digit4,
            '5' => K::Digit5,
            '6' => K::Digit6,
            '7' => K::Digit7,
            '8' => K::Digit8,
            '9' => K::Digit9,
            '`' => K::Backquote,
            '\\' => K::Backslash,
            '[' => K::BracketLeft,
            ']' => K::BracketRight,
            ',' => K::Comma,
            '=' => K::Equal,
            '-' => K::Minus,
            '.' => K::Period,
            '\'' => K::Quote,
            ';' => K::Semicolon,
            '/' => K::Slash,
            ' ' => K::Space,
            _ => K::Unidentified,
        },
        Key::Enter => K::Enter,
        Key::Tab => K::Tab,
        Key::Backspace => K::Backspace,
        Key::Escape => K::Escape,
        Key::Delete => K::Delete,
        Key::Insert => K::Insert,
        Key::Home => K::Home,
        Key::End => K::End,
        Key::PageUp => K::PageUp,
        Key::PageDown => K::PageDown,
        Key::Up => K::ArrowUp,
        Key::Down => K::ArrowDown,
        Key::Left => K::ArrowLeft,
        Key::Right => K::ArrowRight,
        Key::F(n) => match n {
            1 => K::F1,
            2 => K::F2,
            3 => K::F3,
            4 => K::F4,
            5 => K::F5,
            6 => K::F6,
            7 => K::F7,
            8 => K::F8,
            9 => K::F9,
            10 => K::F10,
            11 => K::F11,
            12 => K::F12,
            13 => K::F13,
            14 => K::F14,
            15 => K::F15,
            16 => K::F16,
            17 => K::F17,
            18 => K::F18,
            19 => K::F19,
            20 => K::F20,
            21 => K::F21,
            22 => K::F22,
            23 => K::F23,
            24 => K::F24,
            25 => K::F25,
            _ => K::Unidentified,
        },
    }
}
