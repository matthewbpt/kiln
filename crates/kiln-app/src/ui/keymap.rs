//! The app's key bindings as data: one table, resolved per [`Platform`].
//!
//! The table spells the app's shortcut modifier `secondary-` (⌘ on macOS, Ctrl elsewhere).
//! Resolution is a plain function of the platform so both tables can be tested on any host.
//!
//! On Linux the shortcut modifier is Ctrl, which is also the shell's: ctrl-d is EOF, ctrl-w
//! deletes a word, ctrl-k kills the line. While the terminal has focus every `ctrl-<letter>`
//! chord the app binds is therefore unbound (a `NoAction` binding in the deeper `Terminal` key
//! context) so it reaches the PTY, and the same action is rebound to `ctrl-shift-<letter>` there,
//! the convention of GNOME Terminal, VS Code's terminal and Zed. Those overrides are computed from
//! the same table, so they cannot drift from the global bindings. The shifted chords that
//! mirroring displaces (ctrl-shift-n, ctrl-shift-j) move to ctrl-alt-shift-<letter> there.

use gpui_kit::*;

use super::{
    CloseFileTab, CloseOverlay, ComposerMenuAccept, ComposerMenuDismiss, ComposerMenuNext,
    ComposerMenuPrevious, FindInFile, NewTerminal, NewThread, NewThreadInCurrentProject,
    NewThreadWithoutProject, NextFileTab, OpenSettings, PaletteNext, PalettePrevious,
    PreviousFileTab, Quit, SelectNextThread, SelectPreviousThread, SettingsSectionFirst,
    SettingsSectionLast, SettingsSectionNext, SettingsSectionPrevious, ToggleCommandPalette,
    ToggleDiff, ToggleFiles, ToggleTerminal,
};

/// The key context of the terminal pane (see `terminal_pane.rs`).
const TERMINAL: &str = "Terminal";

/// Which modifier the app's shortcuts use. Windows follows Linux (Ctrl).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Mac,
    Linux,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Mac
        } else {
            Self::Linux
        }
    }

    fn secondary(self) -> &'static str {
        match self {
            Self::Mac => "cmd-",
            Self::Linux => "ctrl-",
        }
    }
}

/// A key binding before it is handed to GPUI.
pub(super) struct Binding {
    pub(super) keystrokes: String,
    pub(super) action: Box<dyn Action>,
    pub(super) context: Option<String>,
}

impl Binding {
    pub(super) fn into_key_binding(self, cx: &App) -> KeyBinding {
        let predicate = self.context.as_deref().map(|context| {
            KeyBindingContextPredicate::parse(context)
                .unwrap_or_else(|e| panic!("key context {context:?}: {e}"))
                .into()
        });
        KeyBinding::load(&self.keystrokes, self.action, predicate, false, None, cx)
            .unwrap_or_else(|e| panic!("key binding: {e}"))
    }
}

struct Spec {
    /// `secondary-` stands for the platform's shortcut modifier.
    keys: &'static str,
    action: Box<dyn Action>,
    context: Option<&'static str>,
}

fn spec(keys: &'static str, action: impl Action, context: Option<&'static str>) -> Spec {
    Spec {
        keys,
        action: Box::new(action),
        context,
    }
}

/// Every binding the app has, platform-independent.
fn table() -> Vec<Spec> {
    vec![
        // New thread: choose a project first. Shift-N goes straight to the current project, and
        // alt-N starts one without a project (T3's `chat.new`, `chat.newLocal`, …).
        spec("secondary-n", NewThread, None),
        spec("secondary-shift-o", NewThread, None),
        spec("secondary-shift-n", NewThreadInCurrentProject, None),
        spec("secondary-alt-n", NewThreadWithoutProject, None),
        spec("secondary-k", ToggleCommandPalette, None),
        spec("secondary-j", ToggleTerminal, None),
        spec("secondary-d", ToggleDiff, None),
        spec("secondary-shift-e", ToggleFiles, None),
        spec("secondary-shift-j", NewTerminal, None),
        // File tabs. The editor's own find takes ⌘F once it has focus.
        spec("secondary-w", CloseFileTab, Some("Workspace")),
        spec("secondary-shift-]", NextFileTab, Some("Workspace")),
        spec("secondary-shift-[", PreviousFileTab, Some("Workspace")),
        spec("secondary-f", FindInFile, Some("Workspace && !Input")),
        spec("secondary-q", Quit, None),
        spec("secondary-,", OpenSettings, None),
        // The palette's search field would otherwise keep the arrow keys for itself.
        spec("down", PaletteNext, Some("Palette > Input")),
        spec("up", PalettePrevious, Some("Palette > Input")),
        // The composer's suggestion popup, while it is open (the card carries its key context).
        spec("down", ComposerMenuNext, Some("ComposerMenu > Input")),
        spec("up", ComposerMenuPrevious, Some("ComposerMenu > Input")),
        spec("tab", ComposerMenuAccept, Some("ComposerMenu > Input")),
        spec("escape", ComposerMenuDismiss, Some("ComposerMenu > Input")),
        spec("escape", CloseOverlay, Some("Palette > Input")),
        spec("escape", CloseOverlay, Some("Settings > Input")),
        // Settings' nav: the arrow keys step through its sections (a text field keeps them).
        spec("down", SettingsSectionNext, Some("Settings && !Input")),
        spec("up", SettingsSectionPrevious, Some("Settings && !Input")),
        spec("home", SettingsSectionFirst, Some("Settings && !Input")),
        spec("end", SettingsSectionLast, Some("Settings && !Input")),
        spec("escape", CloseOverlay, Some("RenameDialog > Input")),
        spec("escape", CloseOverlay, Some("InlineRename > Input")),
        spec("escape", CloseOverlay, Some("CustomSnooze > Input")),
        spec("escape", CloseOverlay, Some("ProjectSettings > Input")),
        // Arrow keys navigate threads unless a text field has focus (the
        // field's own bindings win there); cmd/ctrl-alt works everywhere.
        spec("down", SelectNextThread, Some("Workspace && !Terminal")),
        spec("up", SelectPreviousThread, Some("Workspace && !Terminal")),
        spec("secondary-alt-down", SelectNextThread, None),
        spec("secondary-alt-up", SelectPreviousThread, None),
        spec("escape", CloseOverlay, Some("Workspace && !Terminal")),
        // Tab and ⇧Tab are shell keys (completion, back-tab). The window root binds them to
        // focus navigation (`gpui_base`'s `Root`, `tab` → `Tab`), and a matching binding is
        // dispatched before the pane's `on_key_down` ever sees the key, so unbind them under the
        // terminal (the deeper context wins) and let the pane send them to the PTY.
        spec("tab", NoAction, Some(TERMINAL)),
        spec("shift-tab", NoAction, Some(TERMINAL)),
    ]
}

/// The letter of a plain `secondary-<letter>` chord (no other modifier): the shape that collides
/// with a shell's Ctrl chords.
fn plain_secondary_letter(keys: &str) -> Option<char> {
    let letter = keys.strip_prefix("secondary-")?;
    let mut chars = letter.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_lowercase() => Some(c),
        _ => None,
    }
}

/// The app's bindings on `platform`.
pub(super) fn bindings(platform: Platform) -> Vec<Binding> {
    let specs = table();
    let resolve = |keys: &str| match keys.strip_prefix("secondary-") {
        Some(rest) => format!("{}{rest}", platform.secondary()),
        None => keys.to_string(),
    };
    let mut out: Vec<Binding> = specs
        .iter()
        .map(|s| Binding {
            keystrokes: resolve(s.keys),
            action: s.action.boxed_clone(),
            context: s.context.map(str::to_string),
        })
        .collect();
    if platform == Platform::Linux {
        // After the global bindings, in the deeper context: these win while the terminal has
        // focus.
        let letters: Vec<char> = specs
            .iter()
            .filter_map(|s| plain_secondary_letter(s.keys))
            .collect();
        for s in &specs {
            let Some(letter) = plain_secondary_letter(s.keys) else {
                continue;
            };
            out.push(Binding {
                keystrokes: format!("ctrl-{letter}"),
                action: Box::new(NoAction),
                context: Some(TERMINAL.into()),
            });
            out.push(Binding {
                keystrokes: format!("ctrl-shift-{letter}"),
                action: s.action.boxed_clone(),
                context: Some(TERMINAL.into()),
            });
        }
        // `ctrl-shift-<letter>` mirrors `ctrl-<letter>`, so it displaces a global shifted chord
        // on the same letter (ctrl-shift-n, ctrl-shift-j). Those move to ctrl-alt-shift here.
        for s in &specs {
            let Some(letter) = s
                .keys
                .strip_prefix("secondary-shift-")
                .and_then(|l| l.chars().next().filter(|_| l.len() == 1))
                .filter(|l| letters.contains(l))
            else {
                continue;
            };
            out.push(Binding {
                keystrokes: format!("ctrl-alt-shift-{letter}"),
                action: s.action.boxed_clone(),
                context: Some(TERMINAL.into()),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    // Not `super::*`: it would bring `gpui_kit::test` in over the built-in `#[test]`.
    use super::{
        Binding, CloseFileTab, FindInFile, NewTerminal, NewThread, NewThreadInCurrentProject,
        OpenSettings, Platform, Quit, SelectNextThread, TERMINAL, ToggleCommandPalette, ToggleDiff,
        ToggleFiles, ToggleTerminal, bindings,
    };
    use gpui_kit::{Action, NoAction};

    fn find<'a>(
        table: &'a [Binding],
        keys: &str,
        context: Option<&str>,
    ) -> impl Iterator<Item = &'a Binding> {
        let (keys, context) = (keys.to_string(), context.map(str::to_string));
        table
            .iter()
            .filter(move |b| b.keystrokes == keys && b.context == context)
    }

    fn is<A: Action>(binding: &Binding, action: A) -> bool {
        binding.action.partial_eq(&action)
    }

    #[test]
    fn macos_keeps_cmd_and_adds_no_terminal_overrides() {
        let mac = bindings(Platform::Mac);
        assert!(mac.iter().all(|b| !b.keystrokes.contains("ctrl-")));
        assert!(
            mac.iter()
                .all(|b| b.context.as_deref() != Some(TERMINAL) || b.keystrokes.ends_with("tab"))
        );
        assert!(find(&mac, "cmd-d", None).any(|b| is(b, ToggleDiff)));
        assert!(find(&mac, "cmd-w", Some("Workspace")).any(|b| is(b, CloseFileTab)));
    }

    #[test]
    fn linux_global_bindings_use_ctrl() {
        let linux = bindings(Platform::Linux);
        assert!(linux.iter().all(|b| !b.keystrokes.contains("cmd-")));
        assert!(find(&linux, "ctrl-d", None).any(|b| is(b, ToggleDiff)));
        assert!(find(&linux, "ctrl-q", None).any(|b| is(b, Quit)));
    }

    #[test]
    fn linux_terminal_unbinds_every_plain_ctrl_letter_the_app_binds() {
        let linux = bindings(Platform::Linux);
        let mut letters = Vec::new();
        for b in &linux {
            let Some(letter) = b
                .keystrokes
                .strip_prefix("ctrl-")
                .filter(|l| l.len() == 1 && l.chars().all(|c| c.is_ascii_lowercase()))
            else {
                continue;
            };
            if b.context.as_deref() == Some(TERMINAL) {
                continue;
            }
            letters.push(letter.to_string());
            assert!(
                find(&linux, &b.keystrokes, Some(TERMINAL)).any(|o| is(o, NoAction)),
                "ctrl-{letter} must be unbound under the terminal"
            );
        }
        letters.sort();
        assert_eq!(
            letters,
            ["d", "f", "j", "k", "n", "q", "w"],
            "the plain ctrl-letter chords the app binds"
        );
    }

    #[test]
    fn linux_terminal_rebinds_each_to_ctrl_shift() {
        let linux = bindings(Platform::Linux);
        let t = Some(TERMINAL);
        assert!(find(&linux, "ctrl-shift-d", t).any(|b| is(b, ToggleDiff)));
        assert!(find(&linux, "ctrl-shift-w", t).any(|b| is(b, CloseFileTab)));
        assert!(find(&linux, "ctrl-shift-k", t).any(|b| is(b, ToggleCommandPalette)));
        assert!(find(&linux, "ctrl-shift-n", t).any(|b| is(b, NewThread)));
        assert!(find(&linux, "ctrl-shift-f", t).any(|b| is(b, FindInFile)));
        assert!(find(&linux, "ctrl-shift-j", t).any(|b| is(b, ToggleTerminal)));
        assert!(find(&linux, "ctrl-shift-q", t).any(|b| is(b, Quit)));
        // The shifted chords they displace move to ctrl-alt-shift, not away.
        assert!(find(&linux, "ctrl-alt-shift-n", t).any(|b| is(b, NewThreadInCurrentProject)));
        assert!(find(&linux, "ctrl-alt-shift-j", t).any(|b| is(b, NewTerminal)));
        assert!(find(&linux, "ctrl-alt-shift-e", t).next().is_none());
    }

    #[test]
    fn linux_terminal_overrides_leave_other_chords_alone() {
        let linux = bindings(Platform::Linux);
        // Chords that are not a lone ctrl-<letter> (the shell has no use for them) stay global.
        assert!(find(&linux, "ctrl-,", None).any(|b| is(b, OpenSettings)));
        assert!(find(&linux, "ctrl-alt-down", None).any(|b| is(b, SelectNextThread)));
        assert!(find(&linux, "ctrl-shift-e", None).any(|b| is(b, ToggleFiles)));
        assert!(
            find(&linux, "ctrl-shift-e", Some(TERMINAL))
                .next()
                .is_none()
        );
        // ctrl-c is not an app chord, so it is never touched.
        assert!(
            linux
                .iter()
                .all(|b| b.keystrokes != "ctrl-c" && b.keystrokes != "ctrl-shift-c")
        );
    }
}
