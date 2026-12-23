//! The long poll: fetch updates, handle each once, and back off while Telegram is unreachable.

use std::time::Duration;

use kiln_store::{TelegramAccount, TelegramBot, TelegramConfiguration, TelegramOffset};
use tokio::{
    sync::{mpsc, watch},
    time::sleep,
};

use super::{
    SAVE_ERROR, Service,
    client::{BotClient, Error, Text},
    notify::Recipient,
    outbox::Patience,
    updates::{Incoming, Message, Update},
};

/// After a week without updates Telegram may restart `update_id` anywhere, so an offset saved
/// longer ago than this is not sent. Nothing that old is still queued (Telegram keeps a day).
const OFFSET_LIFETIME_SECS: i64 = 6 * 24 * 60 * 60;
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// A message to send once its update is saved.
struct Reply {
    chat_id: i64,
    topic: Option<i64>,
    text: Text,
}

impl Service {
    /// Polls until the connection changes. Replies go out alongside, so that a slow send never
    /// holds up the next poll.
    pub(super) async fn poll(
        &self,
        bot: TelegramBot,
        client: BotClient,
        connection: watch::Receiver<u64>,
    ) {
        let (replies, queue) = mpsc::unbounded_channel();
        tokio::select! {
            () = self.fetch_all(&bot, &client, &connection, replies) => {}
            () = self.reply_all(&client, &connection, queue) => {}
        }
    }

    async fn reply_all(
        &self,
        client: &BotClient,
        connection: &watch::Receiver<u64>,
        mut queue: mpsc::UnboundedReceiver<Reply>,
    ) {
        while let Some(reply) = queue.recv().await {
            let applies = async || !connection.has_changed().unwrap_or(true);
            let sent = self
                .0
                .outbox
                .send(
                    client,
                    (reply.chat_id, reply.topic),
                    &reply.text,
                    Patience::Brief,
                    applies,
                )
                .await;
            let problem = match sent {
                Ok(Some(sent)) if reply.topic.is_some() && sent.topic != reply.topic => {
                    let _ = self
                        .0
                        .outbox
                        .run(
                            Patience::Brief,
                            async || true,
                            || client.delete(reply.chat_id, sent.message_id),
                        )
                        .await;
                    Some(Error::TopicGone.message())
                }
                result => result.err().map(Error::message),
            };
            self.set_send_problem(connection, problem);
        }
        std::future::pending().await
    }

    async fn fetch_all(
        &self,
        bot: &TelegramBot,
        client: &BotClient,
        connection: &watch::Receiver<u64>,
        replies: mpsc::UnboundedSender<Reply>,
    ) {
        // Only the waits are cut short by a change: an update being handled is finished.
        let mut changed = connection.clone();
        let mut backoff = self.0.options.retry;
        loop {
            let fetched = tokio::select! {
                biased;
                _ = changed.changed() => return,
                fetched = self.fetch(bot, client) => fetched,
            };
            let handled = match fetched {
                Ok(updates) => {
                    self.handle_all(bot, client, connection, updates, &replies)
                        .await
                }
                Err(problem) => Err(problem),
            };
            match handled {
                Ok(()) => {
                    self.set_poll_problem(connection, None);
                    backoff = self.0.options.retry;
                }
                Err((problem, delay)) => {
                    self.set_poll_problem(connection, Some(problem));
                    tokio::select! {
                        biased;
                        _ = changed.changed() => return,
                        () = sleep(delay.unwrap_or(backoff)) => {}
                    }
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
            }
        }
    }

    /// The updates after the saved offset, oldest first.
    async fn fetch(
        &self,
        bot: &TelegramBot,
        client: &BotClient,
    ) -> Result<Vec<Update>, (&'static str, Option<Duration>)> {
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
        updates.retain(|update| offset.is_none_or(|offset| update.update_id >= offset));
        updates.dedup_by_key(|update| update.update_id);
        Ok(updates)
    }

    async fn handle_all(
        &self,
        bot: &TelegramBot,
        client: &BotClient,
        connection: &watch::Receiver<u64>,
        updates: Vec<Update>,
        replies: &mpsc::UnboundedSender<Reply>,
    ) -> Result<(), (&'static str, Option<Duration>)> {
        for update in updates {
            let reply = self
                .handle(bot.id, client, &update, connection)
                .await
                .map_err(|problem| (problem, None))?;
            if let Some(reply) = reply {
                let _ = replies.send(reply);
            }
        }
        Ok(())
    }

    /// Acts on one update and then checkpoints it. A failure leaves the offset where it was,
    /// so the update is delivered again.
    async fn handle(
        &self,
        bot_id: i64,
        client: &BotClient,
        update: &Update,
        connection: &watch::Receiver<u64>,
    ) -> Result<Option<Reply>, &'static str> {
        let paired = {
            let state = self.0.state.lock().unwrap();
            // Nothing is done for an account that has just been revoked.
            if connection.has_changed().unwrap_or(true) {
                return Ok(None);
            }
            state.config.paired
        };
        let reply = match update.authenticate(paired) {
            Incoming::Unpaired { account, message } => {
                return self.pair(bot_id, update.update_id, account, message, connection);
            }
            Incoming::Paired(message) => {
                let account = paired.expect("paired");
                self.on_message(bot_id, update.update_id, account, message, connection)
                    .await?
                    .map(|text| Reply {
                        chat_id: account.chat_id,
                        topic: message.message_thread_id,
                        text,
                    })
            }
            Incoming::Pressed(press) => {
                let account = paired.expect("paired");
                self.on_press(
                    client,
                    Recipient { bot_id, account },
                    update.update_id,
                    press,
                    connection,
                )
                .await?
                .map(|text| Reply {
                    chat_id: account.chat_id,
                    topic: press.topic(),
                    text,
                })
            }
            Incoming::Ignored => None,
        };
        self.checkpoint(bot_id, update.update_id, None)?;
        Ok(reply)
    }

    fn checkpoint(
        &self,
        bot_id: i64,
        update_id: i64,
        config: Option<&TelegramConfiguration>,
    ) -> Result<(), &'static str> {
        let offset = TelegramOffset {
            update_id,
            handled_at: self.now(),
        };
        self.0
            .storage
            .store
            .save_telegram(config, Some((bot_id, offset)))
            .map_err(|_| SAVE_ERROR)
    }

    /// Tries a private message as the pairing code.
    fn pair(
        &self,
        bot_id: i64,
        update_id: i64,
        account: TelegramAccount,
        message: &Message,
        connection: &watch::Receiver<u64>,
    ) -> Result<Option<Reply>, &'static str> {
        let mut state = self.0.state.lock().unwrap();
        if connection.has_changed().unwrap_or(true) {
            return Ok(None);
        }
        let now = self.now();
        let matched = state.config.paired.is_none()
            && message.text.as_deref().is_some_and(|text| {
                state
                    .challenge
                    .as_mut()
                    .is_some_and(|challenge| challenge.attempt(text, now))
            });
        let pairs = matched.then(|| {
            let mut config = state.config.clone();
            config.paired = Some(account);
            config
        });
        // Pairing and offset advance in one transaction. The reply is sent afterwards and is
        // best-effort: a replay after a restart must not send one twice.
        self.checkpoint(bot_id, update_id, pairs.as_ref())?;
        let reply = pairs.as_ref().map(|_| Reply {
            chat_id: account.chat_id,
            topic: message.message_thread_id,
            text: "Telegram is paired with Kiln.".into(),
        });
        if let Some(config) = pairs {
            state.config = config;
            state.challenge = None;
        }
        self.publish(&state);
        Ok(reply)
    }
}
