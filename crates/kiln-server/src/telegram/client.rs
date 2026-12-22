//! Typed Bot API calls. Only fixed diagnostic messages cross this boundary.

use std::time::Duration;

use reqwest::Url;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

use super::updates::Update;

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
}

#[derive(Deserialize)]
struct Envelope<T> {
    ok: bool,
    result: Option<T>,
    error_code: Option<u16>,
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
}

impl Error {
    pub(super) fn message(self) -> &'static str {
        match self {
            Self::InvalidToken => "Telegram rejected the bot token. Check it in @BotFather.",
            Self::Unavailable => "Could not reach the Telegram Bot API. Kiln will retry polling.",
            Self::Conflict => {
                "Another process is polling this bot token, or the bot has a webhook. Stop the other connection to resume."
            }
            Self::RateLimited(_) => "Telegram is limiting requests. Kiln will retry polling.",
            Self::Rejected => "Telegram rejected the request. Check the bot and its chat.",
        }
    }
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
                    _ => Error::Rejected,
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
        text: &str,
    ) -> Result<(), Error> {
        let mut payload = json!({"chat_id": chat_id, "text": text});
        if let Some(topic) = topic {
            payload["message_thread_id"] = json!(topic);
        }
        self.call::<Value>("sendMessage", payload, Duration::from_secs(8))
            .await?;
        Ok(())
    }
}
