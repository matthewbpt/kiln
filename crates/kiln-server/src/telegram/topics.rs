//! Each thread's forum topic in the paired chat: made when first needed, renamed with the
//! thread, and forgotten when Telegram says it is gone.

use kiln_protocol::ids::ThreadId;
use kiln_store::TelegramTopic;

use super::{
    Service, UNTITLED,
    client::{BotClient, Error},
    gate::Grant,
    notify::Recipient,
    outbox::Patience,
};

/// Telegram's longest topic name, in characters.
const NAME_LIMIT: usize = 128;

fn topic_name(title: &str) -> String {
    let name: String = title.chars().take(NAME_LIMIT).collect();
    if name.trim().is_empty() {
        UNTITLED.into()
    } else {
        name
    }
}

impl Service {
    fn topic(&self, recipient: Recipient, thread: &ThreadId) -> Option<TelegramTopic> {
        self.0
            .storage
            .store
            .telegram_topic(recipient.bot_id, recipient.account.chat_id, thread)
            .unwrap_or_default()
    }

    fn save_topic(
        &self,
        recipient: Recipient,
        thread: &ThreadId,
        topic: &TelegramTopic,
    ) -> Result<(), Error> {
        self.0
            .storage
            .store
            .save_telegram_topic(recipient.bot_id, recipient.account.chat_id, thread, topic)
            .map_err(|error| {
                tracing::warn!(%thread, %error, "Could not save a Telegram topic");
                Error::Rejected
            })
    }

    pub(super) fn forget_topic(&self, recipient: Recipient, topic: i64) -> Result<(), Error> {
        self.0
            .storage
            .store
            .forget_telegram_topic(recipient.bot_id, recipient.account.chat_id, topic)
            .map_err(|error| {
                tracing::warn!(%topic, %error, "Could not forget a Telegram topic");
                Error::Rejected
            })
    }

    /// Whether the thread's topic is still named as the thread was before.
    pub(super) fn topic_is_misnamed(
        &self,
        recipient: Recipient,
        thread: &ThreadId,
        title: &str,
    ) -> bool {
        self.topic(recipient, thread)
            .is_some_and(|topic| topic.name != topic_name(title))
    }

    /// The thread's topic, made if it has none.
    pub(super) async fn ensure_topic<A: Future<Output = bool>>(
        &self,
        recipient: Recipient,
        client: &BotClient,
        thread: &ThreadId,
        patience: Patience,
        grant: Grant,
        applies: impl Fn() -> A,
    ) -> Result<Option<i64>, Error> {
        let _one_at_a_time = self.0.topics.lock().await;
        if let Some(topic) = self.topic(recipient, thread) {
            return Ok(Some(topic.topic_id));
        }
        let Some(projection) = self.load(thread).await else {
            return Ok(None);
        };
        let name = topic_name(&projection.thread.title);
        let chat = recipient.account.chat_id;
        let create = || client.create_topic(chat, &name);
        let made = self.0.outbox.run(patience, Some(grant), applies, create);
        let Some(topic_id) = made.await? else {
            return Ok(None);
        };
        self.save_topic(recipient, thread, &TelegramTopic { topic_id, name })?;
        Ok(Some(topic_id))
    }

    /// The thread's topic, checked to still be there, for the user to open.
    pub(super) async fn open_thread_topic<A: Future<Output = bool>>(
        &self,
        recipient: Recipient,
        client: &BotClient,
        thread: &ThreadId,
        grant: Grant,
        applies: impl Fn() -> A,
    ) -> Result<Option<i64>, Error> {
        if self.topic(recipient, thread).is_some() {
            // Telegram doesn't report topic deletions. A same-name edit can verify that
            // a saved topic still exists without posting a message to it.
            let check = || async {
                let Some(topic) = self.topic(recipient, thread) else {
                    return Ok(None);
                };
                match client
                    .rename_topic(recipient.account.chat_id, topic.topic_id, &topic.name)
                    .await
                {
                    Ok(()) | Err(Error::NotModified) => Ok(Some(topic.topic_id)),
                    Err(Error::TopicGone) => {
                        self.forget_topic(recipient, topic.topic_id)?;
                        Ok(None)
                    }
                    Err(error) => Err(error),
                }
            };
            let checked = self
                .0
                .outbox
                .run(Patience::Brief, Some(grant), &applies, check);
            match checked.await? {
                None => return Ok(None),
                Some(Some(topic)) => return Ok(Some(topic)),
                Some(None) => {}
            }
        }
        self.ensure_topic(recipient, client, thread, Patience::Brief, grant, applies)
            .await
    }

    /// Gives the topic the thread's name. `Ok(false)`: there was nothing to do.
    pub(super) async fn rename_topic(
        &self,
        recipient: Recipient,
        client: &BotClient,
        thread: &ThreadId,
    ) -> Result<bool, Error> {
        let grant = self.0.gate.grant();
        let Some(topic) = self.topic(recipient, thread) else {
            return Ok(false);
        };
        let Some(projection) = self.load(thread).await else {
            return Ok(false);
        };
        let name = topic_name(&projection.thread.title);
        if name == topic.name {
            return Ok(false);
        }
        let applies = async || self.recipient() == Some(recipient);
        let rename = || async {
            let Some(mut topic) = self.topic(recipient, thread) else {
                return Ok(false);
            };
            match client
                .rename_topic(recipient.account.chat_id, topic.topic_id, &name)
                .await
            {
                Ok(()) | Err(Error::NotModified) => {}
                Err(Error::TopicGone) => {
                    self.forget_topic(recipient, topic.topic_id)?;
                    return Ok(false);
                }
                Err(error) => return Err(error),
            }
            topic.name.clone_from(&name);
            self.save_topic(recipient, thread, &topic)?;
            Ok(true)
        };
        let patience = Patience::Persist(self.0.options.retry);
        self.0
            .outbox
            .run(patience, Some(grant), applies, rename)
            .await
            .map(Option::unwrap_or_default)
    }
}
