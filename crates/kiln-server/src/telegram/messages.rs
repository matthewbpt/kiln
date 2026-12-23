//! What a message from the paired account does: text in a thread's topic is sent to the thread
//! as the user's own message. Anything else gets a short explanation and reaches no agent.

use std::collections::HashMap;

use kiln_domain::alerts::{Target, listed_ancestor, thread_target};
use kiln_protocol::{
    ids::ThreadId,
    orchestration::{Command, ThreadProjection},
    telegram::Mode,
};
use kiln_store::TelegramAccount;
use serde_json::json;
use tokio::sync::watch;

use crate::orchestrator::DispatchError;

use super::{
    Service,
    client::{BotClient, Text},
    commands,
    describe::{Ask, asks, asks_for_a_secret, is_secret_card},
    new_thread::{EXPIRED, Prompt},
    notify::Recipient,
    poll::Reply,
    questions::TextAnswer,
    updates::Message,
};

const ALERTS_ONLY: &str = "Kiln is in alerts-only mode and takes no messages or commands.";
const TEXT_ONLY: &str =
    "Kiln takes text only. Photos, files and voice notes aren't supported, so nothing was sent.";
const SECRETS_IN_KILN: &str =
    "Secrets can only be entered in Kiln, so nothing was sent. Answer in Kiln first.";
const NO_TOPIC: &str = "This isn't a thread's topic, so nothing was sent.";
const NO_THREAD: &str = "This topic has no thread, so nothing was sent.";
const DELETED: &str = "That thread was deleted, so nothing was sent.";
const ARCHIVED: &str =
    "That thread is archived, so nothing was sent. Unarchive it in Kiln to message it.";
pub(super) const NOT_DELIVERED: &str = "Could not deliver a Telegram message.";

/// Names what one Telegram message asks of the server, so that a replayed update finds the
/// command already done. `update_id`s can start over, hence the message's own id too.
fn command_id(bot_id: i64, chat_id: i64, update_id: i64, message_id: i64) -> String {
    format!("telegram:{bot_id}:{chat_id}:{update_id}:{message_id}")
}

/// How the thread messages sent from this chat are named: `message:{command id}`, and whatever
/// follows it. It is what marks a run as started from Telegram.
pub(super) fn message_prefix(bot_id: i64, chat_id: i64) -> String {
    format!("message:telegram:{bot_id}:{chat_id}:")
}

impl Service {
    /// Acts on a message before its update is saved, so anything done here must be safe to do
    /// again. Returns what to say back; `Err` leaves the update to be handled again.
    pub(super) async fn on_message(
        &self,
        client: &BotClient,
        bot_id: i64,
        update_id: i64,
        account: TelegramAccount,
        message: &Message,
        connection: &watch::Receiver<u64>,
    ) -> Result<Vec<Reply>, &'static str> {
        let here = |text: Text| vec![Reply::new(account.chat_id, message.message_thread_id, text)];
        if self.0.state.lock().unwrap().config.mode == Mode::AlertsOnly {
            return Ok(here(ALERTS_ONLY.into()));
        }
        let Some(text) = message.text.as_deref() else {
            return Ok(here(TEXT_ONLY.into()));
        };
        let command_id = command_id(bot_id, account.chat_id, update_id, message.message_id);
        // A command is never a message to an agent, wherever it is typed.
        if let Some(name) = commands::named(text) {
            // Whatever `/new` was waiting for, the user has moved on.
            self.forget_new_thread(bot_id, account.chat_id)?;
            let reply = self
                .on_command(
                    name,
                    Recipient { bot_id, account },
                    message.message_thread_id,
                    &command_id,
                    connection,
                )
                .await?;
            return Ok(here(reply));
        }
        let topic = message.message_thread_id;
        let thread = match topic {
            Some(topic) => self
                .0
                .storage
                .store
                .telegram_topic_thread(bot_id, account.chat_id, topic)
                .map_err(|_| NOT_DELIVERED)?,
            None => None,
        };
        // A secret typed here must go nowhere: not to the agent, and not into anything kept.
        if let Some(thread) = &thread
            && self.secret_pending(&self.topic_sources(thread).await?)
        {
            return Ok(here(SECRETS_IN_KILN.into()));
        }
        if let Some(thread) = &thread
            && let TextAnswer::Handled(reply) = self
                .answer_question_text(
                    Recipient { bot_id, account },
                    thread,
                    &command_id,
                    text,
                    connection,
                )
                .await?
        {
            self.forget_new_thread(bot_id, account.chat_id)?;
            return Ok(reply
                .map(|text| here(text.as_str().into()))
                .unwrap_or_default());
        }
        let prompt = self.prompt_for(bot_id, account.chat_id, &command_id, message, &thread)?;
        match prompt {
            Prompt::For(waiting) => {
                return self
                    .start_thread(client, (bot_id, account), waiting, message, text)
                    .await;
            }
            Prompt::Expired => return Ok(here(EXPIRED.into())),
            Prompt::No => {}
        }
        let Some(thread) = thread else {
            let why = if topic.is_some() { NO_THREAD } else { NO_TOPIC };
            return Ok(here(format!("{why} {}", commands::TOPIC_POINTER).into()));
        };
        let refused = self.send_to_thread(&thread, &command_id, text).await?;
        Ok(refused
            .map(|why| here(why.as_str().into()))
            .unwrap_or_default())
    }

    /// Sends the text as the user's own message: it queues behind a run, and resumes a held
    /// queue. `Some` is why the thread did not take it.
    async fn send_to_thread(
        &self,
        thread: &ThreadId,
        command_id: &str,
        text: &str,
    ) -> Result<Option<String>, &'static str> {
        let command: Command = serde_json::from_value(json!({
            "type": "message.dispatch",
            "createdBy": "user",
            // T3 has no Telegram value; this is the one for a user away from their desk.
            "creationSource": "mobile",
            "commandId": command_id,
            "threadId": thread,
            "messageId": format!("message:{command_id}"),
            "text": text,
            "attachments": [],
            "dispatchMode": {"type": "queue_after_active"},
        }))
        .map_err(|_| NOT_DELIVERED)?;
        self.0.options.pauses.reach(super::pauses::COMMIT).await;
        match self.0.orchestrator.dispatch(command).await {
            Ok(_) => Ok(None),
            Err(DispatchError::Rejected(reason)) => Ok(Some(self.why_not(thread, &reason))),
            Err(error) => {
                tracing::warn!(%thread, %error, "Could not dispatch a Telegram message");
                Err(NOT_DELIVERED)
            }
        }
    }

    /// The thread a topic belongs to and the unlisted threads that report through it, which
    /// is everything whose requests show in that topic.
    async fn topic_sources(
        &self,
        thread: &ThreadId,
    ) -> Result<Vec<ThreadProjection>, &'static str> {
        let snapshot = self
            .0
            .orchestrator
            .blocking(|store| store.shell_snapshot())
            .await
            .map_err(|_| NOT_DELIVERED)?;
        let targets: HashMap<_, _> = snapshot
            .threads
            .iter()
            .map(|thread| (&thread.id, thread_target(thread)))
            .collect();
        let children = snapshot.threads.iter().filter(|child| {
            matches!(targets.get(&child.id), Some(Target::Parent(parent))
                if listed_ancestor(parent, |id| targets.get(id)) == Some(&thread))
        });
        let mut sources = Vec::new();
        for id in std::iter::once(thread).chain(children.map(|child| &child.id)) {
            let projection = self.0.orchestrator.projection(id).await;
            sources.extend(projection.map_err(|_| NOT_DELIVERED)?);
        }
        Ok(sources)
    }

    /// Whether a secret is being asked for, by a secret card or by a question.
    fn secret_pending(&self, sources: &[ThreadProjection]) -> bool {
        sources.iter().any(|source| {
            asks(source).iter().any(|ask| match ask {
                Ask::Card(id) => is_secret_card(source, id),
                Ask::Question(id) => {
                    let request = source.runtime_requests.iter().find(|r| &r.id == id);
                    let private = request.and_then(|r| self.0.orchestrator.private_details(r));
                    asks_for_a_secret(source, id, private.as_ref())
                }
                Ask::Request(_) => false,
            })
        })
    }

    fn why_not(&self, thread: &ThreadId, rejection: &str) -> String {
        match self.0.storage.store.thread_shell(thread) {
            Ok(None) => DELETED.into(),
            Ok(Some(shell)) if shell.deleted_at.is_some() => DELETED.into(),
            Ok(Some(shell)) if shell.archived_at.is_some() => ARCHIVED.into(),
            _ => format!("Not sent: {rejection}"),
        }
    }
}
