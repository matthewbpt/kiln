//! Typed Bot API calls. Only fixed diagnostic messages cross this boundary.

use std::time::Duration;

use reqwest::Url;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

use super::{commands::Entry, updates::Update};

#[derive(Clone)]
pub(super) struct Api {
    http: reqwest::Client,
    base: String,
}

#[derive(Clone)]
pub(super) struct BotClient {
    http: reqwest::Client,
    endpoint: Url,
}

#[derive(Deserialize)]
pub(super) struct BotInfo {
    pub id: i64,
    pub first_name: String,
    pub username: String,
    #[serde(default)]
    pub has_topics_enabled: bool,
    #[serde(default)]
    pub allows_users_to_create_topics: bool,
}

#[derive(Deserialize)]
struct Envelope<T> {
    ok: bool,
    result: Option<T>,
    error_code: Option<u16>,
    /// Only ever matched against, never passed on: it can echo the request.
    description: Option<String>,
    parameters: Option<ResponseParameters>,
}

#[derive(Deserialize)]
struct ResponseParameters {
    retry_after: Option<u32>,
}

#[derive(Clone, Copy)]
pub(super) enum Error {
    InvalidToken,
    Unavailable,
    Conflict,
    RateLimited(Duration),
    Rejected,
    /// The forum topic no longer exists.
    TopicGone,
    /// An edit that would change nothing.
    NotModified,
}

impl Error {
    pub(super) fn message(self) -> &'static str {
        match self {
            Self::InvalidToken => "Telegram rejected the bot token. Check it in @BotFather.",
            Self::Unavailable => "Could not reach the Telegram Bot API.",
            Self::Conflict => {
                "Another process is polling this bot token, or the bot has a webhook. Stop the other connection to resume."
            }
            Self::RateLimited(_) => "Telegram is limiting requests.",
            Self::Rejected | Self::TopicGone | Self::NotModified => {
                "Telegram rejected the request. Check the bot and its chat."
            }
        }
    }
}

/// Telegram documents no error codes for these, so its wording is matched here and nowhere else.
fn refusal(description: &str) -> Error {
    let description = description.to_ascii_lowercase();
    if [
        "thread not found",
        "topic_deleted",
        "topic deleted",
        "topic_id_invalid",
    ]
    .iter()
    .any(|gone| description.contains(gone))
    {
        Error::TopicGone
    } else if ["not_modified", "not modified"]
        .iter()
        .any(|same| description.contains(same))
    {
        Error::NotModified
    } else {
        Error::Rejected
    }
}

/// A button under a message. `data` comes back when it is tapped; Telegram allows 64 bytes.
#[derive(Clone)]
pub(super) struct Button {
    pub label: String,
    pub data: String,
}

/// A message's text, its HTML form when it has formatting worth sending, and the rows of
/// buttons under it.
#[derive(Clone)]
pub(super) struct Text {
    pub plain: String,
    pub html: Option<String>,
    pub buttons: Vec<Vec<Button>>,
}

impl From<&str> for Text {
    fn from(plain: &str) -> Self {
        plain.to_owned().into()
    }
}

impl From<String> for Text {
    fn from(plain: String) -> Self {
        Self {
            plain,
            html: None,
            buttons: Vec::new(),
        }
    }
}

impl Text {
    fn write(&self, payload: &mut Value, formatted: bool) {
        match self.html.as_ref().filter(|_| formatted) {
            Some(html) => {
                payload["text"] = json!(html);
                payload["parse_mode"] = json!("HTML");
            }
            None => payload["text"] = json!(self.plain),
        }
    }

    fn keyboard(&self) -> Value {
        let rows: Vec<Vec<Value>> = self
            .buttons
            .iter()
            .map(|row| {
                row.iter()
                    .map(|button| json!({"text": button.label, "callback_data": button.data}))
                    .collect()
            })
            .collect();
        json!({ "inline_keyboard": rows })
    }
}

/// Where a message landed. Telegram may put it outside the topic asked for.
#[derive(Clone, Copy, Deserialize)]
pub(super) struct Sent {
    pub message_id: i64,
    #[serde(rename = "message_thread_id")]
    pub topic: Option<i64>,
}

#[derive(Deserialize)]
struct Topic {
    message_thread_id: i64,
}

impl Api {
    pub(super) fn new(base: String) -> Self {
        Self {
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(8))
                .build()
                .expect("static Telegram HTTP client options"),
            base,
        }
    }

    pub(super) fn bot(&self, token: &str) -> Result<BotClient, Error> {
        if token.is_empty()
            || token.len() > 1024
            || token.chars().any(|c| {
                c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '?' | '#' | '%')
            })
        {
            return Err(Error::InvalidToken);
        }
        let mut endpoint = Url::parse(&self.base).map_err(|_| Error::Unavailable)?;
        endpoint
            .path_segments_mut()
            .map_err(|_| Error::Unavailable)?
            .pop_if_empty()
            .push(&format!("bot{token}"));
        Ok(BotClient {
            http: self.http.clone(),
            endpoint,
        })
    }
}

impl BotClient {
    async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        payload: Value,
        timeout: Duration,
    ) -> Result<T, Error> {
        let mut url = self.endpoint.clone();
        url.path_segments_mut()
            .map_err(|_| Error::Unavailable)?
            .push(method);
        let response = self
            .http
            .post(url)
            .timeout(timeout)
            .json(&payload)
            .send()
            .await
            .map_err(|_| Error::Unavailable)?;
        let status = response.status().as_u16();
        let body = response.json::<Envelope<T>>().await.ok();
        match body {
            Some(Envelope {
                ok: true,
                result: Some(result),
                ..
            }) => Ok(result),
            body => {
                let refused = body
                    .as_ref()
                    .and_then(|b| b.description.as_deref())
                    .map_or(Error::Rejected, refusal);
                let code = body.as_ref().and_then(|b| b.error_code).unwrap_or(status);
                Err(match code {
                    401 | 404 => Error::InvalidToken,
                    409 => Error::Conflict,
                    429 => Error::RateLimited(Duration::from_secs(u64::from(
                        body.and_then(|b| b.parameters)
                            .and_then(|p| p.retry_after)
                            .unwrap_or(1)
                            .max(1),
                    ))),
                    500..=599 | 200 => Error::Unavailable,
                    _ => refused,
                })
            }
        }
    }

    pub(super) async fn identity(&self) -> Result<BotInfo, Error> {
        let info: BotInfo = self
            .call("getMe", json!({}), Duration::from_secs(8))
            .await?;
        if info.username.is_empty()
            || !info
                .username
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            return Err(Error::Rejected);
        }
        Ok(info)
    }

    /// Turns topic mode on and keeps users from making topics of their own, which would have
    /// no thread. A failure is left to show in what `getMe` says next.
    pub(super) async fn enable_topics(&self) {
        let _ = self
            .call::<bool>(
                "setMySettings",
                json!({
                    "has_topics_enabled": true,
                    "allows_users_to_create_topics": false,
                }),
                Duration::from_secs(8),
            )
            .await;
    }

    pub(super) async fn updates(&self, offset: Option<i64>) -> Result<Vec<Update>, Error> {
        let mut payload = json!({
            "timeout": 25,
            "allowed_updates": ["message", "callback_query", "my_chat_member"],
        });
        if let Some(offset) = offset {
            payload["offset"] = json!(offset);
        }
        self.call("getUpdates", payload, Duration::from_secs(35))
            .await
    }

    pub(super) async fn send(
        &self,
        chat_id: i64,
        topic: Option<i64>,
        text: &Text,
        formatted: bool,
    ) -> Result<Sent, Error> {
        let mut payload = json!({"chat_id": chat_id});
        if let Some(topic) = topic {
            payload["message_thread_id"] = json!(topic);
        }
        if !text.buttons.is_empty() {
            payload["reply_markup"] = text.keyboard();
        }
        text.write(&mut payload, formatted);
        self.call("sendMessage", payload, Duration::from_secs(8))
            .await
    }

    /// Rewrites a sent message. It keeps only the buttons `text` has.
    pub(super) async fn edit(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &Text,
        formatted: bool,
    ) -> Result<(), Error> {
        let mut payload = json!({"chat_id": chat_id, "message_id": message_id,
                                 "reply_markup": text.keyboard()});
        text.write(&mut payload, formatted);
        self.call::<Value>("editMessageText", payload, Duration::from_secs(8))
            .await?;
        Ok(())
    }

    pub(super) async fn delete(&self, chat_id: i64, message_id: i64) -> Result<(), Error> {
        let payload = json!({"chat_id": chat_id, "message_id": message_id});
        self.call::<bool>("deleteMessage", payload, Duration::from_secs(8))
            .await?;
        Ok(())
    }

    pub(super) async fn create_topic(&self, chat_id: i64, name: &str) -> Result<i64, Error> {
        let payload = json!({"chat_id": chat_id, "name": name});
        let topic: Topic = self
            .call("createForumTopic", payload, Duration::from_secs(8))
            .await?;
        Ok(topic.message_thread_id)
    }

    pub(super) async fn rename_topic(
        &self,
        chat_id: i64,
        topic: i64,
        name: &str,
    ) -> Result<(), Error> {
        let payload = json!({"chat_id": chat_id, "message_thread_id": topic, "name": name});
        self.call::<bool>("editForumTopic", payload, Duration::from_secs(8))
            .await?;
        Ok(())
    }

    /// Sets the command menu of one private chat.
    pub(super) async fn set_menu(&self, chat_id: i64, commands: &[Entry]) -> Result<(), Error> {
        let payload = json!({"scope": {"type": "chat", "chat_id": chat_id}, "commands": commands});
        self.call::<bool>("setMyCommands", payload, Duration::from_secs(8))
            .await?;
        Ok(())
    }

    /// Ends the progress spinner on a pressed button.
    pub(super) async fn answer_press(&self, id: &str, text: &str) -> Result<(), Error> {
        let payload = json!({"callback_query_id": id, "text": text});
        self.call::<bool>("answerCallbackQuery", payload, Duration::from_secs(8))
            .await?;
        Ok(())
    }
}
