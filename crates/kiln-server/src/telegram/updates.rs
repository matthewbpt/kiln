//! Authenticate incoming messages and decide what to do with them.

use kiln_protocol::telegram::Mode;
use kiln_store::TelegramAccount;
use serde::Deserialize;

use super::pairing::Challenge;

#[derive(Deserialize)]
pub(super) struct Update {
    pub update_id: i64,
    message: Option<Message>,
}

#[derive(Deserialize)]
struct Message {
    chat: Chat,
    from: Option<User>,
    text: Option<String>,
    message_thread_id: Option<i64>,
}

#[derive(Deserialize)]
struct Chat {
    id: i64,
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Deserialize)]
struct User {
    id: i64,
    #[serde(default)]
    is_bot: bool,
}

pub(super) struct Reply {
    pub chat_id: i64,
    pub topic: Option<i64>,
    pub text: &'static str,
}

pub(super) enum Handled {
    Ignore,
    Pair(TelegramAccount, Reply),
    Reply(Reply),
}

impl Update {
    pub(super) fn handle(
        &self, paired: Option<TelegramAccount>, mode: Mode, challenge: Option<&mut Challenge>, now: i64,
    ) -> Handled {
        let Some(message) = &self.message else { return Handled::Ignore };
        let Some(user) = message.from.as_ref().filter(|user| !user.is_bot) else {
            return Handled::Ignore;
        };
        if message.chat.kind != "private" {
            return Handled::Ignore;
        }
        let Some(text) = message.text.as_deref() else { return Handled::Ignore };
        let reply = |text| Reply { chat_id: message.chat.id, topic: message.message_thread_id, text };
        match paired {
            Some(account) if account.user_id == user.id && account.chat_id == message.chat.id => {
                Handled::Reply(reply(match mode {
                    Mode::FullContent => "Kiln is connected. Telegram thread chat is not available yet.",
                    Mode::AlertsOnly => "Kiln is in alerts-only mode and takes no messages or commands.",
                }))
            }
            None if challenge.is_some_and(|challenge| challenge.attempt(text, now)) => Handled::Pair(
                TelegramAccount { user_id: user.id, chat_id: message.chat.id },
                reply("Telegram is paired with Kiln."),
            ),
            _ => Handled::Ignore,
        }
    }
}
