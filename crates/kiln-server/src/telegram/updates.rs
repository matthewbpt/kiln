//! Parses updates and decides who sent them. Everything that acts on an update goes through
//! [`Update::authenticate`], so the paired-user and private-chat check is made in one place.

use kiln_store::TelegramAccount;
use serde::{
    Deserialize, Deserializer,
    de::{DeserializeOwned, IgnoredAny},
};
use serde_json::Value;

/// One `getUpdates` entry. A shape this build cannot read still has an id, so it is confirmed
/// and skipped instead of blocking the updates behind it.
#[derive(Deserialize)]
pub(super) struct Update {
    pub update_id: i64,
    #[serde(default, deserialize_with = "lenient")]
    message: Option<Message>,
    #[serde(default, deserialize_with = "lenient")]
    callback_query: Option<Press>,
}

fn lenient<'de, D: Deserializer<'de>, T: DeserializeOwned>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    Ok(serde_json::from_value(Value::deserialize(deserializer)?).ok())
}

#[derive(Deserialize)]
pub(super) struct Message {
    pub message_id: i64,
    /// When the user sent it, in Unix seconds.
    pub date: Option<i64>,
    chat: Chat,
    from: Option<User>,
    pub text: Option<String>,
    pub message_thread_id: Option<i64>,
    // What makes a message something a person sent, not a service notice.
    photo: Option<IgnoredAny>,
    voice: Option<IgnoredAny>,
    audio: Option<IgnoredAny>,
    video: Option<IgnoredAny>,
    video_note: Option<IgnoredAny>,
    document: Option<IgnoredAny>,
    sticker: Option<IgnoredAny>,
    animation: Option<IgnoredAny>,
    location: Option<IgnoredAny>,
    contact: Option<IgnoredAny>,
    poll: Option<IgnoredAny>,
    venue: Option<IgnoredAny>,
    dice: Option<IgnoredAny>,
    story: Option<IgnoredAny>,
    rich_message: Option<IgnoredAny>,
}

impl Message {
    fn has_content(&self) -> bool {
        self.text.is_some()
            || [
                &self.photo,
                &self.voice,
                &self.audio,
                &self.video,
                &self.video_note,
                &self.document,
                &self.sticker,
                &self.animation,
                &self.location,
                &self.contact,
                &self.poll,
                &self.venue,
                &self.dice,
                &self.story,
                &self.rich_message,
            ]
            .iter()
            .any(|content| content.is_some())
    }
}

/// A tap on an inline button.
#[derive(Deserialize)]
pub(super) struct Press {
    pub id: String,
    /// The button's own data. Anything can be claimed here, so it is only looked up.
    pub data: Option<String>,
    from: User,
    /// The message the button is on; Telegram may say no more about it than where it is.
    pub message: PressedMessage,
}

#[derive(Deserialize)]
pub(super) struct PressedMessage {
    pub message_id: i64,
    pub message_thread_id: Option<i64>,
    chat: Chat,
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

/// An update by who it is from.
pub(super) enum Incoming<'a> {
    /// The paired user, in their private chat with the bot.
    Paired(&'a Message),
    /// The same user pressing a button there.
    Pressed(&'a Press),
    /// A private chat while nobody is paired: all it can do is offer a pairing code.
    Unpaired {
        account: TelegramAccount,
        message: &'a Message,
    },
    /// Strangers, groups, channels, other bots, service notices and unknown update kinds.
    Ignored,
}

/// Who did something, if a person did it in a private chat.
fn account(from: &User, chat: &Chat) -> Option<TelegramAccount> {
    (!from.is_bot && chat.kind == "private").then_some(TelegramAccount {
        user_id: from.id,
        chat_id: chat.id,
    })
}

impl Update {
    pub(super) fn authenticate(&self, paired: Option<TelegramAccount>) -> Incoming<'_> {
        if let Some(press) = &self.callback_query {
            let from = account(&press.from, &press.message.chat);
            return if paired.is_some() && from == paired {
                Incoming::Pressed(press)
            } else {
                Incoming::Ignored
            };
        }
        let Some(message) = self
            .message
            .as_ref()
            .filter(|message| message.has_content())
        else {
            return Incoming::Ignored;
        };
        let Some(account) = message
            .from
            .as_ref()
            .and_then(|user| account(user, &message.chat))
        else {
            return Incoming::Ignored;
        };
        match paired {
            None => Incoming::Unpaired { account, message },
            Some(paired) if paired == account => Incoming::Paired(message),
            Some(_) => Incoming::Ignored,
        }
    }
}
