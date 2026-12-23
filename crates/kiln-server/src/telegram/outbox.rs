//! Everything Kiln sends to a chat goes through here: about one message a second, and
//! Telegram's `retry_after` honoured.

use std::time::Duration;

use tokio::{
    sync::Mutex,
    time::{Instant, sleep_until},
};

use super::client::{BotClient, Error};

const SPACING: Duration = Duration::from_secs(1);
/// The longest a send waits for Telegram to allow it before it is reported as limited.
const MAX_WAIT: Duration = Duration::from_secs(30);
const ATTEMPTS: u8 = 3;

/// One Telegram user is paired per server, so there is one chat and one slot.
pub(super) struct Outbox(Mutex<Instant>);

impl Outbox {
    pub(super) fn new() -> Self {
        Self(Mutex::new(Instant::now()))
    }

    /// Cancel-safe: a dropped send leaves the next slot where it was.
    pub(super) async fn send(
        &self,
        client: &BotClient,
        chat_id: i64,
        topic: Option<i64>,
        text: &str,
    ) -> Result<(), Error> {
        let mut next = self.0.lock().await;
        let mut attempts = 0;
        loop {
            let wait = next.saturating_duration_since(Instant::now());
            if wait > MAX_WAIT {
                return Err(Error::RateLimited(wait));
            }
            sleep_until(*next).await;
            *next = Instant::now() + SPACING;
            attempts += 1;
            match client.send(chat_id, topic, text).await {
                Err(Error::RateLimited(delay)) => {
                    *next = Instant::now() + delay;
                    if attempts == ATTEMPTS {
                        return Err(Error::RateLimited(delay));
                    }
                }
                result => return result,
            }
        }
    }
}
