//! The long poll: fetch updates, handle each once, and back off while Telegram is unreachable.

use std::time::Duration;

use kiln_store::{TelegramBot, TelegramOffset};
use tokio::{sync::watch, time::sleep};

use super::{
    SAVE_ERROR, Service,
    client::{BotClient, Error},
    updates::{Incoming, Update},
};
use kiln_protocol::telegram::Mode;

/// After a week without updates Telegram may restart `update_id` anywhere, so an offset saved
/// longer ago than this is not sent. Nothing that old is still queued (Telegram keeps a day).
const OFFSET_LIFETIME_SECS: i64 = 6 * 24 * 60 * 60;
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// A message to send once its update is saved.
struct Reply {
    chat_id: i64,
    topic: Option<i64>,
    text: &'static str,
}

impl Service {
    /// Polls until the connection changes, which drops this future.
    pub(super) async fn poll(
        &self,
        bot: TelegramBot,
        client: BotClient,
        connection: watch::Receiver<u64>,
    ) {
        let mut backoff = self.0.options.retry;
        loop {
            match self.poll_once(&bot, &client, &connection).await {
                Ok(()) => {
                    self.set_poll_problem(&connection, None);
                    backoff = self.0.options.retry;
                }
                Err((problem, delay)) => {
                    self.set_poll_problem(&connection, Some(problem));
                    sleep(delay.unwrap_or(backoff)).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
            }
        }
    }

    async fn poll_once(
        &self,
        bot: &TelegramBot,
        client: &BotClient,
        connection: &watch::Receiver<u64>,
    ) -> Result<(), (&'static str, Option<Duration>)> {
        let offset = self
            .0
            .storage
            .store
            .telegram_offset(bot.id)
            .map_err(|_| (SAVE_ERROR, None))?
            .filter(|offset| self.now().saturating_sub(offset.handled_at) < OFFSET_LIFETIME_SECS)
            .map(|offset| offset.update_id.saturating_add(1));
        let mut updates = client.updates(offset).await.map_err(|error| {
            let delay = match error {
                Error::Conflict => Some(self.0.options.conflict_retry),
                Error::RateLimited(delay) => Some(delay),
                _ => None,
            };
            (error.message(), delay)
        })?;
        updates.sort_by_key(|update| update.update_id);
        let mut next = offset.unwrap_or(i64::MIN);
        for update in updates {
            if update.update_id < next {
                continue;
            }
            let reply = self
                .handle(bot.id, &update, connection)
                .map_err(|problem| (problem, None))?;
            next = update.update_id.saturating_add(1);
            if let Some(reply) = reply {
                let sent = self
                    .0
                    .outbox
                    .send(client, reply.chat_id, reply.topic, reply.text)
                    .await;
                self.set_send_problem(connection, sent.err().map(Error::message));
            }
        }
        Ok(())
    }

    /// Acts on one update and checkpoints it. The state lock is held throughout, so nothing is
    /// done for an account that has just been revoked.
    fn handle(
        &self,
        bot_id: i64,
        update: &Update,
        connection: &watch::Receiver<u64>,
    ) -> Result<Option<Reply>, &'static str> {
        let mut state = self.0.state.lock().unwrap();
        if connection.has_changed().unwrap_or(true) {
            return Ok(None);
        }
        let now = self.now();
        let mut pairs = None;
        let reply = match update.authenticate(state.config.paired) {
            Incoming::Ignored => None,
            Incoming::Paired(message) => Some(Reply {
                chat_id: state.config.paired.expect("paired").chat_id,
                topic: message.message_thread_id,
                text: match state.config.mode {
                    Mode::FullContent => {
                        "Kiln is connected. Telegram thread chat is not available yet."
                    }
                    Mode::AlertsOnly => {
                        "Kiln is in alerts-only mode and takes no messages or commands."
                    }
                },
            }),
            Incoming::Unpaired { account, message } => {
                let matched = message.text.as_deref().is_some_and(|text| {
                    state
                        .challenge
                        .as_mut()
                        .is_some_and(|challenge| challenge.attempt(text, now))
                });
                matched.then(|| {
                    let mut config = state.config.clone();
                    config.paired = Some(account);
                    pairs = Some(config);
                    Reply {
                        chat_id: account.chat_id,
                        topic: message.message_thread_id,
                        text: "Telegram is paired with Kiln.",
                    }
                })
            }
        };
        // Pairing and offset advance in one transaction. Replies are sent afterwards and are
        // best-effort: a replay after a restart must not send one twice.
        self.0
            .storage
            .store
            .save_telegram(
                pairs.as_ref(),
                Some((
                    bot_id,
                    TelegramOffset {
                        update_id: update.update_id,
                        handled_at: now,
                    },
                )),
            )
            .map_err(|_| SAVE_ERROR)?;
        if let Some(config) = pairs {
            state.config = config;
            state.challenge = None;
        }
        self.publish(&state);
        Ok(reply)
    }
}
