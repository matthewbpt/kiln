//! What a message from the paired account does: text in a thread's topic is sent to the thread
//! as the user's own message. Anything else gets a short explanation and reaches no agent.

use std::collections::HashMap;

use kiln_domain::alerts::{Target, listed_ancestor, thread_target};
use kiln_protocol::{
    ids::ThreadId,
    orchestration::{Command, ThreadProjection},
    telegram::Mode,
    terminal_thread::MESSAGE_REFUSED,
};
use kiln_store::{Store, TelegramRoute};
use serde_json::json;

use super::{
    Committed, Service,
    client::{BotClient, Text},
    commands,
    describe::{Ask, asks, asks_for_a_secret, is_secret_card},
    gate::Grant,
    new_thread::{EXPIRED, Prompt},
    notify::Recipient,
    poll::Reply,
    questions::ANSWERED,
    updates::Message,
};

const ALERTS_ONLY: &str = "Kiln is in alerts-only mode and takes no messages or commands.";
const TEXT_ONLY: &str =
    "Kiln takes text only. Photos, files and voice notes aren't supported, so nothing was sent.";
pub(super) const SECRETS_IN_KILN: &str =
    "Secrets can only be entered in Kiln, so nothing was sent. Answer in Kiln first.";
const NO_TOPIC: &str = "This isn't a thread's topic, so nothing was sent.";
const NO_THREAD: &str = "This topic has no thread, so nothing was sent.";
const DELETED: &str = "That thread was deleted, so nothing was sent.";
const ARCHIVED: &str =
    "That thread is archived, so nothing was sent. Unarchive it in Kiln to message it.";
pub(super) const NOT_DELIVERED: &str = "Could not deliver a Telegram message.";

/// The saved update and topic whose current requests can take priority over routed text.
pub(super) struct TextCommit {
    pub recipient: Recipient,
    pub command_id: String,
    pub topic: ThreadId,
    pub answering: bool,
}

const QUESTION_PENDING: &str = "A question is waiting. Answer it before sending more text.";

/// What a message turned out to be.
pub(super) enum Routed {
    /// Recorded, and still to be done.
    To(TelegramRoute),
    /// A command, already answered.
    Reply(Text),
}

/// Names what one Telegram message or press asks of the server, so that a replayed update finds
/// the command already done. `update_id`s can start over, hence the message's or press's own
/// identity too.
pub(super) fn command_id(
    bot_id: i64,
    chat_id: i64,
    update_id: i64,
    from: impl std::fmt::Display,
) -> String {
    format!("telegram:{bot_id}:{chat_id}:{update_id}:{from}")
}

impl Service {
    /// Acts on a message before its update is saved, so anything done here must be safe to do
    /// again. Returns what to say back; `Err` leaves the update to be handled again.
    ///
    /// What the message is taken to be is decided once and recorded before it has any effect,
    /// so a replay does the same, whatever is waiting by then.
    pub(super) async fn on_message(
        &self,
        client: &BotClient,
        recipient: Recipient,
        update_id: i64,
        message: &Message,
        grant: Grant,
    ) -> Result<Vec<Reply>, &'static str> {
        let (bot_id, chat) = (recipient.bot_id, recipient.account.chat_id);
        let command_id = command_id(bot_id, chat, update_id, message.message_id);
        let recorded = self
            .0
            .storage
            .store
            .telegram_route(bot_id, &command_id)
            .map_err(|_| NOT_DELIVERED)?;
        let route = match recorded {
            Some(route) => route,
            None => match self.route(recipient, &command_id, message, grant).await? {
                Routed::To(route) => route,
                Routed::Reply(text) => {
                    return Ok(vec![Reply::new(chat, message.message_thread_id, text)]);
                }
            },
        };
        let here = |text: &str| vec![Reply::new(chat, message.message_thread_id, text.into())];
        let said = match route {
            TelegramRoute::Revoked | TelegramRoute::Menu => None,
            TelegramRoute::Say { text } => text,
            TelegramRoute::Send { thread_id } => {
                let text = message.text.as_deref().unwrap_or_default();
                self.send_to_thread(recipient, &thread_id, &command_id, text, grant)
                    .await?
            }
            TelegramRoute::Answer {
                thread_id,
                request_id,
                mut answers,
                typed,
            } => {
                if let Some(typed) = typed {
                    let value = message.text.as_deref().unwrap_or_default();
                    let value = if typed.trim { value.trim() } else { value };
                    answers.insert(typed.question_id, json!(value));
                }
                let topic = self
                    .text_topic(recipient, message)?
                    .map(|topic| TextCommit {
                        recipient,
                        command_id: command_id.clone(),
                        topic,
                        answering: true,
                    });
                let said = self
                    .submit_question(&thread_id, &request_id, &command_id, answers, grant, topic)
                    .await?;
                (said != ANSWERED).then_some(said)
            }
            TelegramRoute::Stop { thread_id, run_id } => {
                Some(self.stop(thread_id, run_id, &command_id, grant).await?)
            }
            TelegramRoute::NewThread { project_id } => {
                let prompt = message.text.as_deref().unwrap_or_default();
                return self
                    .start_thread(
                        client,
                        recipient,
                        &project_id,
                        message.message_thread_id,
                        &command_id,
                        prompt,
                        grant,
                        self.text_topic(recipient, message)?
                            .map(|topic| TextCommit {
                                recipient,
                                command_id: command_id.clone(),
                                topic,
                                answering: false,
                            }),
                    )
                    .await;
            }
        };
        Ok(said.map(|text| here(&text)).unwrap_or_default())
    }

    /// Decides what a message is, and records it. A command other than `/stop` changes nothing
    /// outside the bot's own menus, so it is answered here and may simply be handled again.
    async fn route(
        &self,
        recipient: Recipient,
        command_id: &str,
        message: &Message,
        grant: Grant,
    ) -> Result<Routed, &'static str> {
        let (bot_id, chat_id) = (recipient.bot_id, recipient.account.chat_id);
        let record = |route| {
            self.record_route(recipient, command_id, route, grant)
                .map(Routed::To)
                .map_err(|_| NOT_DELIVERED)
        };
        let say = |text: &str| {
            record(TelegramRoute::Say {
                text: Some(text.to_owned()),
            })
        };
        if self.0.state.lock().unwrap().config.mode == Mode::AlertsOnly {
            return say(ALERTS_ONLY);
        }
        let Some(text) = message.text.as_deref() else {
            return say(TEXT_ONLY);
        };
        let topic = message.message_thread_id;
        // A command is never a message to an agent, wherever it is typed.
        if let Some(name) = commands::named(text) {
            // Whatever `/new` was waiting for, the user has moved on.
            if name != "new" {
                self.stop_waiting_for_prompt(bot_id, chat_id)?;
            }
            if name == "stop" {
                return record(self.stop_route(recipient, topic)?);
            }
            let reply = self
                .on_command(
                    name,
                    super::buttons::MenuUpdate {
                        recipient,
                        command_id,
                        grant,
                    },
                    topic,
                )
                .await?;
            return Ok(Routed::Reply(reply));
        }
        let thread = self.text_topic(recipient, message)?;
        if let Some(thread) = &thread {
            let sources = self.topic_sources(thread).await?;
            // A secret typed here must go nowhere: not to the agent, and not into anything
            // kept.
            if self.secret_pending(&sources) {
                return say(SECRETS_IN_KILN);
            }
            if let Some(routed) = self
                .route_answer(recipient, thread, &sources, command_id, text, grant)
                .await?
            {
                self.stop_waiting_for_prompt(bot_id, chat_id)?;
                return Ok(routed);
            }
        }
        self.0.options.pauses.reach(super::pauses::ROUTE).await;
        match self.prompt_for(bot_id, chat_id, message, &thread)? {
            Prompt::For(project_id) => return record(TelegramRoute::NewThread { project_id }),
            Prompt::Expired => return say(EXPIRED),
            Prompt::No => {}
        }
        match thread {
            Some(thread_id) => record(TelegramRoute::Send { thread_id }),
            None => {
                let why = if topic.is_some() { NO_THREAD } else { NO_TOPIC };
                say(&format!("{why} {}", commands::TOPIC_POINTER))
            }
        }
    }

    pub(super) fn record_route(
        &self,
        recipient: Recipient,
        command_id: &str,
        route: TelegramRoute,
        grant: Grant,
    ) -> kiln_store::Result<TelegramRoute> {
        let _state = self.0.state.lock().unwrap();
        let route = if self.0.gate.holds(grant) {
            route
        } else {
            // A replay must find a record even when settings changed before this was routed.
            TelegramRoute::Revoked
        };
        self.0.storage.store.save_telegram_route(
            recipient.bot_id,
            recipient.account.chat_id,
            command_id,
            &route,
            self.now(),
        )?;
        Ok(route)
    }

    fn text_topic(
        &self,
        recipient: Recipient,
        message: &Message,
    ) -> Result<Option<ThreadId>, &'static str> {
        match message.message_thread_id {
            Some(topic) => self
                .0
                .storage
                .store
                .telegram_topic_thread(recipient.bot_id, recipient.account.chat_id, topic)
                .map_err(|_| NOT_DELIVERED),
            None => Ok(None),
        }
    }

    /// Sends the text as the user's own message: it queues behind a run, and resumes a held
    /// queue. `Some` is why the thread did not take it.
    async fn send_to_thread(
        &self,
        recipient: Recipient,
        thread: &ThreadId,
        command_id: &str,
        text: &str,
        grant: Grant,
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
        let guard = TextCommit {
            recipient,
            command_id: command_id.to_owned(),
            topic: thread.clone(),
            answering: false,
        };
        Ok(
            match self
                .commit_if(command, grant, NOT_DELIVERED, Some(guard))
                .await?
            {
                Committed::Done | Committed::Revoked => None,
                Committed::Rejected(reason)
                    if [SECRETS_IN_KILN, QUESTION_PENDING].contains(&reason.as_str()) =>
                {
                    Some(reason)
                }
                Committed::Rejected(reason) => Some(self.why_not(thread, &reason)),
            },
        )
    }

    /// The thread a topic belongs to and the unlisted threads that report through it, which
    /// is everything whose requests show in that topic.
    pub(super) async fn topic_sources(
        &self,
        thread: &ThreadId,
    ) -> Result<Vec<ThreadProjection>, &'static str> {
        let thread = thread.clone();
        self.0
            .orchestrator
            .blocking(move |store| topic_sources(store, &thread))
            .await
            .map_err(|_| NOT_DELIVERED)
    }

    pub(super) fn check_text_commit(
        &self,
        store: &Store,
        route: &TextCommit,
        grant: Grant,
    ) -> Result<(), crate::orchestrator::DispatchError> {
        use crate::orchestrator::DispatchError;
        let sources = topic_sources(store, &route.topic)?;
        let reason = if self.secret_pending(&sources) {
            SECRETS_IN_KILN
        } else if !route.answering
            && sources
                .iter()
                .flat_map(asks)
                .any(|ask| matches!(ask, Ask::Question(_)))
        {
            QUESTION_PENDING
        } else {
            return Ok(());
        };

        // Preserve the refusal before releasing the commit lane.
        let saved = self.record_route(
            route.recipient,
            &route.command_id,
            TelegramRoute::Say {
                text: Some(reason.into()),
            },
            grant,
        )?;
        if matches!(saved, TelegramRoute::Revoked) {
            return Err(DispatchError::Rejected(super::CHANGED.into()));
        }
        Err(DispatchError::Rejected(reason.into()))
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
        let store = &self.0.storage.store;
        match store.thread_shell(thread) {
            Ok(None) => DELETED.into(),
            Ok(Some(shell)) if shell.archived_at.is_some() => ARCHIVED.into(),
            _ if matches!(store.terminal_thread(thread), Ok(Some(_))) => MESSAGE_REFUSED.into(),
            _ => format!("Not sent: {rejection}"),
        }
    }
}

fn topic_sources(store: &Store, thread: &ThreadId) -> kiln_store::Result<Vec<ThreadProjection>> {
    let snapshot = store.shell_snapshot()?;
    let targets: HashMap<_, _> = snapshot
        .threads
        .iter()
        .map(|thread| (&thread.id, thread_target(thread)))
        .collect();
    let children = snapshot.threads.iter().filter(|child| {
        matches!(targets.get(&child.id), Some(Target::Parent(parent))
            if listed_ancestor(parent, |id| targets.get(id)) == Some(thread))
    });
    let mut sources = Vec::new();
    for id in std::iter::once(thread).chain(children.map(|child| &child.id)) {
        sources.extend(store.thread_projection(id)?);
    }
    Ok(sources)
}
