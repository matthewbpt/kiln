//! The bot's slash commands: the one list its command menu shows, and the one place a command
//! is routed. A new command needs an entry in [`MENU`] and an arm in `on_command`.

use kiln_protocol::telegram::Mode;

use super::{Service, client::Text};

/// A command as the menu lists it.
#[derive(serde::Serialize)]
pub(super) struct Entry {
    /// 1-32 of `a-z`, `0-9` and `_`, without the slash.
    pub command: &'static str,
    pub description: &'static str,
}

/// The commands that work.
const MENU: &[Entry] = &[Entry {
    command: "new",
    description: "Start a new thread",
}];

/// The menu of the paired chat in this mode.
pub(super) fn menu(mode: Mode) -> &'static [Entry] {
    match mode {
        Mode::FullContent => MENU,
        Mode::AlertsOnly => &[],
    }
}

/// The command a message gives, if it is one: `/name` or `/name@bot`, then anything. A path
/// such as `/usr/bin` is not.
pub(super) fn named(text: &str) -> Option<&str> {
    let word = text.split_whitespace().next()?.strip_prefix('/')?;
    let name = word.split_once('@').map_or(word, |(name, _)| name);
    let valid = (1..=32).contains(&name.len())
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_');
    valid.then_some(name)
}

impl Service {
    /// What to say to a command. None of them reaches an agent. `Err` leaves the update to be
    /// handled again.
    pub(super) fn on_command(&self, name: &str) -> Result<Text, &'static str> {
        Ok(match name {
            // Telegram's own greeting, sent when the chat is opened.
            "start" => "Kiln is connected. Type in a thread's topic to message it, or send /new \
                        to start a thread."
                .into(),
            "new" => self.project_list(0)?,
            _ => Text::from(
                format!(
                    "Kiln has no /{name} command, so nothing was sent. Send /new to start a thread."
                )
                .as_str(),
            ),
        })
    }
}
