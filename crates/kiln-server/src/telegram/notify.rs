//! Follows the threads while an account is paired, and sends what they ask of the user.
//!
//! Two loops run side by side. One watches the orchestrator and queues what became worth
//! telling; the other sends the queue in order, however long Telegram takes.

use std::{
    collections::{HashMap, HashSet},
    sync::Mutex,
    time::Duration,
};

use chrono::{DateTime, Utc};
use kiln_domain::alerts::{Reason, Target, ThreadState, Watcher, listed_ancestor};
use kiln_protocol::{
    ids::{RunId, ThreadId},
    orchestration::{
        ApprovalDecision, EventBody, MessageRole, RunStatus, RuntimeRequestStatus,
        ThreadProjection, TurnItemBody,
    },
    telegram::Mode,
};
use kiln_providers::events::PrivateDetails;
use kiln_store::{
    LoggedEvent, NewEvent, TelegramAccount, TelegramButton, TelegramPrompt, TelegramQuestionDraft,
    TelegramTopic,
};
use tokio::sync::{broadcast, mpsc};

use super::{
    Service,
    client::{BotClient, Button, Error, Text},
    content::{LIMIT, split},
    describe::{self, Ask, Offer, What, asks, describe, pending_guest_message},
    messages::message_prefix,
    outbox::Patience,
};

/// Telegram's longest topic name, in characters.
const TOPIC_NAME_LIMIT: usize = 128;

/// The chat alerts go to. A new one starts the watching over.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Recipient {
    pub bot_id: i64,
    pub account: TelegramAccount,
}

enum Job {
    Alert {
        thread: ThreadId,
        what: What,
    },
    Rename(ThreadId),
    /// Takes the buttons off messages whose request is no longer waiting.
    Settle(ThreadId),
}

/// One alert as it should be sent now.
struct Composed {
    parts: Vec<Text>,
    mode: Mode,
    /// The buttons under the last part, when they are allowed.
    offer: Option<Offer>,
}

/// Room left in a message with buttons for the line that closes it.
const CLOSING_ROOM: usize = 64;

struct Known {
    state: ThreadState,
    /// Runs started from the paired chat that have finished with an answer to give.
    answers: Vec<RunId>,
    asks: Vec<Ask>,
    guest: Option<String>,
}

impl Known {
    fn new(projection: &ThreadProjection, recipient: Recipient) -> Self {
        let prefix = message_prefix(recipient.bot_id, recipient.account.chat_id);
        let answers = projection
            .runs
            .iter()
            .filter(|run| run.status == RunStatus::Completed)
            .filter(|run| {
                projection.messages.iter().any(|message| {
                    message.run_id.as_ref() == Some(&run.id)
                        && message.id.as_str().starts_with(&prefix)
                })
            })
            .map(|run| run.id.clone())
            .collect();
        Self {
            state: ThreadState::from(projection),
            answers,
            asks: asks(projection),
            guest: pending_guest_message(projection)
                .map(|message| message["id"].as_str().unwrap_or_default().to_owned()),
        }
    }
}

/// Alerts queued and not yet settled, so that none is queued twice.
#[derive(Default)]
struct Queued(Mutex<HashSet<String>>);

impl Queued {
    fn add(&self, key: &str) -> bool {
        self.0.lock().unwrap().insert(key.to_owned())
    }

    fn drop(&self, key: &str) {
        self.0.lock().unwrap().remove(key);
    }
}

struct Observer {
    threads: HashMap<ThreadId, Known>,
    watcher: Watcher,
    /// Runs that finished before this are history.
    started: DateTime<Utc>,
}

/// Whether an event can change what a thread asks for. Streamed replies and thinking cannot,
/// and re-reading a thread for each delta would be costly.
fn matters(event: &EventBody) -> bool {
    match event {
        EventBody::MessageUpdated(message) => message.role != MessageRole::Assistant,
        EventBody::TurnItemUpdated(item) => !matches!(
            item.known().map(|item| &item.body),
            Some(TurnItemBody::AssistantMessage(_) | TurnItemBody::Reasoning(_))
        ),
        _ => true,
    }
}

fn changed_threads(batch: &[LoggedEvent], into: &mut HashSet<ThreadId>) {
    for logged in batch {
        if let NewEvent::Thread(event) = &logged.event
            && matters(&event.body)
        {
            into.insert(event.thread_id.clone());
        }
    }
}

fn topic_name(title: &str) -> String {
    let name: String = title.chars().take(TOPIC_NAME_LIMIT).collect();
    if name.trim().is_empty() {
        "Untitled thread".into()
    } else {
        name
    }
}

impl Service {
    pub(super) fn recipient(&self) -> Option<Recipient> {
        let state = self.0.state.lock().unwrap();
        Some(Recipient {
            bot_id: state.config.bot.as_ref()?.id,
            account: state.config.paired?,
        })
    }

    /// Watches and sends for whoever is paired, for as long as the server runs.
    pub(super) async fn notify(&self) {
        let mut status = self.watch_status();
        loop {
            status.borrow_and_update();
            let Some(recipient) = self.recipient() else {
                if status.changed().await.is_err() {
                    return;
                }
                continue;
            };
            let replaced = async {
                while status.changed().await.is_ok() {
                    if self.recipient() != Some(recipient) {
                        break;
                    }
                }
            };
            let (jobs, queue) = mpsc::unbounded_channel();
            let queued = Queued::default();
            tokio::select! {
                () = replaced => {}
                () = self.observe(recipient, &queued, jobs) => return,
                () = self.deliver_all(recipient, &queued, queue) => return,
            }
        }
    }

    async fn observe(
        &self,
        recipient: Recipient,
        queued: &Queued,
        jobs: mpsc::UnboundedSender<Job>,
    ) {
        // Subscribe first, so nothing falls between the sweep and the events.
        let mut events = self.0.orchestrator.subscribe();
        let mut observer = Observer {
            threads: HashMap::new(),
            watcher: Watcher::default(),
            started: Utc::now(),
        };
        let mut changed = self.all_threads().await;
        let mut sweep = true;
        loop {
            let mut fresh = Vec::new();
            for id in changed.drain() {
                match self.load(&id).await {
                    Some(projection) => {
                        if !sweep && !observer.threads.contains_key(&id) {
                            fresh.push(id.clone());
                        }
                        observer
                            .threads
                            .insert(id.clone(), Known::new(&projection, recipient));
                        self.check_name(recipient, &id, &projection.thread.title, &jobs);
                        if projection
                            .runtime_requests
                            .iter()
                            .any(|request| request.status != RuntimeRequestStatus::Pending)
                        {
                            let _ = jobs.send(Job::Settle(id));
                        }
                    }
                    None => {
                        observer.threads.remove(&id);
                        let _ = jobs.send(Job::Settle(id));
                    }
                }
            }
            sweep = false;
            self.announce(recipient, &mut observer, &fresh, queued, &jobs);

            let wake = observer
                .watcher
                .next_wake()
                .map(|at| (at - Utc::now()).to_std().unwrap_or_default());
            tokio::select! {
                received = events.recv() => match received {
                    Ok(batch) => {
                        changed_threads(&batch, &mut changed);
                        while let Ok(batch) = events.try_recv() {
                            changed_threads(&batch, &mut changed);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        changed = self.all_threads().await;
                        changed.extend(observer.threads.keys().cloned());
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                },
                () = self.0.question_changed.notified() => {}
                () = tokio::time::sleep(wake.unwrap_or(Duration::MAX)), if wake.is_some() => {}
            }
        }
    }

    async fn all_threads(&self) -> HashSet<ThreadId> {
        let mut wait = self.0.options.retry;
        loop {
            match self.0.orchestrator.store().shell_snapshot() {
                Ok(snapshot) => {
                    return snapshot
                        .threads
                        .into_iter()
                        .chain(snapshot.archived_threads)
                        .map(|thread| thread.id)
                        .collect();
                }
                Err(error) => {
                    tracing::warn!(%error, "Telegram could not list threads");
                    tokio::time::sleep(wait).await;
                    wait = (wait * 2).min(Duration::from_secs(60));
                }
            }
        }
    }

    /// A thread as it is now; `None` once deleted.
    async fn load(&self, id: &ThreadId) -> Option<ThreadProjection> {
        match self.0.orchestrator.projection(id).await {
            Ok(projection) => projection.filter(|p| p.thread.deleted_at.is_none()),
            Err(error) => {
                tracing::warn!(thread = %id, %error, "Telegram could not read a thread");
                None
            }
        }
    }

    /// Queues what is worth telling and has not been told.
    fn announce(
        &self,
        recipient: Recipient,
        observer: &mut Observer,
        fresh: &[ThreadId],
        queued: &Queued,
        jobs: &mpsc::UnboundedSender<Job>,
    ) {
        let now = Utc::now();
        let mut states: Vec<ThreadState> = observer
            .threads
            .values()
            .map(|known| known.state.clone())
            .collect();
        let mut alerts = Vec::new();
        // The watcher's first sighting of a thread is silent. A thread made while watching may
        // already have finished, so it is first seen as it began.
        if !fresh.is_empty() {
            let mut begun = states.clone();
            for state in begun.iter_mut().filter(|state| fresh.contains(&state.id)) {
                state.working = false;
                state.failed = false;
                state.latest_run_ok = false;
                state.latest_run_id = None;
                state.completed_at = None;
                state.pending_request = None;
                state.pending_guest_messages = 0;
                state.stop_requested = false;
            }
            alerts = observer.watcher.observe(&begun, now);
        }
        alerts.append(&mut observer.watcher.observe(&states, now));
        alerts.append(&mut observer.watcher.poll(now));
        states.clear();

        let queue = |thread: &ThreadId, what: What| {
            let key = what.key(thread);
            let sent = self.0.storage.store.telegram_alert_sent(
                recipient.bot_id,
                recipient.account.chat_id,
                &key,
            );
            if matches!(sent, Ok(false)) && queued.add(&key) {
                let _ = jobs.send(Job::Alert {
                    thread: thread.clone(),
                    what,
                });
            }
        };
        // Approvals and questions are taken from the requests themselves, so that each one is
        // announced even while another is waiting, or after a restart.
        for (id, known) in &observer.threads {
            if known.asks.is_empty() || known.state.archived {
                continue;
            }
            let listed = match &known.state.target {
                Target::Thread => Some(id),
                Target::Parent(parent) => listed_ancestor(parent, |id| {
                    observer.threads.get(id).map(|known| &known.state.target)
                }),
                Target::Hidden => None,
            };
            let Some(listed) = listed else { continue };
            if observer
                .threads
                .get(listed)
                .is_none_or(|known| known.state.archived)
            {
                continue;
            }
            for ask in &known.asks {
                let step = self.question_step(recipient, id, ask).unwrap_or_default();
                queue(
                    listed,
                    What::Ask {
                        source: id.clone(),
                        ask: ask.clone(),
                        step,
                    },
                );
            }
        }
        // Before the alerts, so that an answer takes the place of its completion alert. Each run
        // is owed its own, whatever has been queued behind it.
        let (mode, muted) = {
            let state = self.0.state.lock().unwrap();
            (state.config.mode, state.config.completions_muted)
        };
        for (id, known) in &observer.threads {
            if known.state.archived {
                continue;
            }
            for run in &known.answers {
                let what = What::Answer(run.clone());
                match mode {
                    Mode::FullContent => queue(id, what),
                    Mode::AlertsOnly if muted => self.drop_answer(recipient, &what.key(id)),
                    // Its completion alert says all that may be said.
                    Mode::AlertsOnly => {}
                }
            }
        }
        for alert in alerts {
            let Some(known) = observer.threads.get(&alert.thread) else {
                continue;
            };
            if alert.reason == Reason::GuestRequest {
                if let Some(message) = &known.guest {
                    queue(&alert.thread, What::Guest(message.clone()));
                }
                continue;
            }
            let history = known
                .state
                .completed_at
                .is_some_and(|at| at < observer.started);
            let Some(run) = known.state.latest_run_id.as_deref().map(RunId::new) else {
                continue;
            };
            match alert.reason {
                Reason::Completion if !history => queue(&alert.thread, What::Completion(run)),
                Reason::Failed | Reason::Limited if !history => {
                    queue(&alert.thread, What::Failure(run));
                }
                _ => {}
            }
        }
    }

    fn question_step(&self, recipient: Recipient, source: &ThreadId, ask: &Ask) -> Option<usize> {
        let Ask::Question(request) = ask else {
            return None;
        };
        self.0
            .storage
            .store
            .telegram_question_draft(recipient.bot_id, recipient.account.chat_id, source, request)
            .ok()
            .flatten()
            .map(|draft| draft.step)
    }

    /// Settles an answer that may not be sent, so that it is not sent later either.
    fn drop_answer(&self, recipient: Recipient, key: &str) {
        let (bot, chat) = (recipient.bot_id, recipient.account.chat_id);
        let store = &self.0.storage.store;
        if matches!(store.telegram_alert_sent(bot, chat, key), Ok(false))
            && let Err(error) = store.save_telegram_alert(bot, chat, key, 0)
        {
            tracing::warn!(%error, "Could not drop a Telegram answer");
        }
    }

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
            .save_telegram_topic(
                recipient.bot_id,
                recipient.account.chat_id,
                thread,
                Some(topic),
            )
            .map_err(|error| {
                tracing::warn!(%thread, %error, "Could not save a Telegram topic");
                Error::Rejected
            })
    }

    fn forget_topic(&self, recipient: Recipient, topic: i64) -> Result<(), Error> {
        self.0
            .storage
            .store
            .forget_telegram_topic(recipient.bot_id, recipient.account.chat_id, topic)
            .map_err(|error| {
                tracing::warn!(%topic, %error, "Could not forget a Telegram topic");
                Error::Rejected
            })
    }

    fn check_name(
        &self,
        recipient: Recipient,
        thread: &ThreadId,
        title: &str,
        jobs: &mpsc::UnboundedSender<Job>,
    ) {
        if self
            .topic(recipient, thread)
            .is_some_and(|topic| topic.name != topic_name(title))
        {
            let _ = jobs.send(Job::Rename(thread.clone()));
        }
    }

    async fn deliver_all(
        &self,
        recipient: Recipient,
        queued: &Queued,
        mut queue: mpsc::UnboundedReceiver<Job>,
    ) {
        while let Some(job) = queue.recv().await {
            // Waits for the bot to be usable: a missing token is reported by the poller.
            let Ok((_, client, connection)) = self.connection() else {
                continue;
            };
            let result = match job {
                Job::Alert { thread, what } => {
                    let key = what.key(&thread);
                    let result = self.deliver(recipient, &client, &thread, &what).await;
                    // One Telegram refused stays queued, so that the next event does not
                    // try it again; a restart does.
                    if result.is_ok() {
                        queued.drop(&key);
                    }
                    result
                }
                Job::Rename(thread) => self.rename(recipient, &client, &thread).await,
                Job::Settle(thread) => self.settle(recipient, &client, &thread).await,
            };
            match result {
                Ok(true) => self.set_send_problem(&connection, None),
                Ok(false) => {}
                Err(error) => self.set_send_problem(&connection, Some(error.message())),
            }
        }
    }

    fn private_details(&self, source: &ThreadProjection, ask: &Ask) -> Option<PrivateDetails> {
        let (Ask::Request(id) | Ask::Question(id)) = ask else {
            return None;
        };
        let request = source.runtime_requests.iter().find(|r| &r.id == id)?;
        self.0.orchestrator.private_details(request)
    }

    /// The alert's text parts in the current mode, or `None` once there is nothing to say.
    async fn compose(
        &self,
        recipient: Recipient,
        thread: &ThreadId,
        what: &What,
    ) -> Option<Composed> {
        let (mode, muted, approvals) = {
            let state = self.0.state.lock().unwrap();
            let config = &state.config;
            (
                config.mode,
                config.completions_muted,
                config.remote_approvals,
            )
        };
        if self.recipient() != Some(recipient) || (muted && matches!(what, What::Completion(_))) {
            return None;
        }
        if muted && mode == Mode::AlertsOnly && matches!(what, What::Answer(_)) {
            self.drop_answer(recipient, &what.key(thread));
            return None;
        }
        if let What::Ask { source, ask, step } = what
            && self
                .question_step(recipient, source, ask)
                .unwrap_or_default()
                != *step
        {
            return None;
        }
        let projection = self.load(thread).await?;
        let source = match what {
            What::Ask { source, .. } if source != thread => Some(self.load(source).await?),
            _ => None,
        };
        let source = match what {
            What::Ask { .. } => source.as_ref().or(Some(&projection)),
            _ => None,
        };
        let private = match (what, source) {
            (What::Ask { ask, .. }, Some(source)) => self.private_details(source, ask),
            _ => None,
        };
        let alert = describe(what, &projection, source, private.as_ref(), Utc::now())?;
        let title = projection.thread.title.clone();
        let mut alert = alert;
        let offer = alert
            .offer
            .take()
            .filter(|offer| mode == Mode::FullContent && (approvals || !offer.needs_approvals()));
        let limit = LIMIT - if offer.is_some() { CLOSING_ROOM } else { 0 };
        // In a chat the answer speaks for itself.
        let answered = matches!(what, What::Answer(_)) && !alert.details.is_empty();
        let message = if answered && mode == Mode::FullContent {
            alert.details
        } else {
            describe::message(&title, alert, mode)
        };
        let parts = split(message, limit);
        Some(Composed { parts, mode, offer })
    }

    /// Sends one alert into its thread's topic. `Ok(false)` is one dropped as stale.
    async fn deliver(
        &self,
        recipient: Recipient,
        client: &BotClient,
        thread: &ThreadId,
        what: &What,
    ) -> Result<bool, Error> {
        let patience = Patience::Persist(self.0.options.retry);
        let chat = recipient.account.chat_id;
        let key = what.key(thread);
        let mut sent = 0;
        // A topic the user deleted is found out by sending to it, and replaced once.
        let mut replaced = false;
        let Some(mut alert) = self.compose(recipient, thread, what).await else {
            return Ok(false);
        };
        if let What::Ask {
            source,
            ask: Ask::Question(request),
            step,
        } = what
            && *step > 0
        {
            let prompts = self
                .0
                .storage
                .store
                .telegram_prompts(recipient.bot_id, chat, source)
                .map_err(|_| Error::Unavailable)?;
            if let Some(prompt) = prompts
                .into_iter()
                .find(|prompt| &prompt.request_id == request)
            {
                // Keep tracking this message until the next part lands. If the request
                // closes first, settlement can still say so on the last question shown.
                self.rewrite_prompt(recipient, client, &prompt, "Answer recorded.")
                    .await?;
            }
        }
        while sent < alert.parts.len() {
            // Still wanted, and still to be said this way.
            let applies = async || {
                self.compose(recipient, thread, what)
                    .await
                    .is_some_and(|now| {
                        now.mode == alert.mode && now.offer.is_some() == alert.offer.is_some()
                    })
            };
            let mut part = alert.parts[sent].clone();
            if sent + 1 == alert.parts.len()
                && let Some(offer) = &alert.offer
            {
                part.buttons = self.buttons(recipient, thread, offer)?;
            }
            let topic = self
                .ensure_topic(recipient, client, thread, patience, &applies)
                .await?;
            let outcome = match topic {
                Some(topic) => self
                    .0
                    .outbox
                    .send(client, (chat, Some(topic)), &part, patience, &applies)
                    .await
                    .map(|message| message.map(|message| (topic, message))),
                None => Ok(None),
            };
            match outcome {
                Ok(Some((topic, message))) if message.topic == Some(topic) => {
                    if sent == 0
                        && alert.offer.as_ref().is_none_or(Offer::needs_approvals)
                        && let Err(error) = self.0.storage.store.save_telegram_alert(
                            recipient.bot_id,
                            chat,
                            &key,
                            message.message_id,
                        )
                    {
                        tracing::warn!(%thread, %error, "Could not record a Telegram alert");
                    }
                    sent += 1;
                    if sent == alert.parts.len()
                        && let Some(offer) = &alert.offer
                    {
                        self.save_prompt(recipient, offer, message.message_id, part, &key)?;
                    }
                }
                Ok(Some((topic, stray))) => {
                    let delete = || client.delete(chat, stray.message_id);
                    let _ = self.0.outbox.run(patience, async || true, delete).await;
                    if replaced {
                        return Err(Error::Rejected);
                    }
                    replaced = true;
                    self.forget_topic(recipient, topic)?;
                }
                Err(Error::TopicGone) if !replaced => {
                    replaced = true;
                    if let Some(topic) = topic {
                        self.forget_topic(recipient, topic)?;
                    }
                }
                Err(error) => return Err(error),
                Ok(None) => {
                    // What may be said changed before anything went: say it the new way.
                    match self.compose(recipient, thread, what).await {
                        Some(now)
                            if sent == 0
                                && (now.mode != alert.mode
                                    || now.offer.is_some() != alert.offer.is_some()) =>
                        {
                            alert = now;
                        }
                        _ => return Ok(sent > 0),
                    }
                }
            }
        }
        Ok(true)
    }

    /// Record the offer before sending it so the chat can answer as soon as it lands.
    fn buttons(
        &self,
        recipient: Recipient,
        topic_thread: &ThreadId,
        offer: &Offer,
    ) -> Result<Vec<Vec<Button>>, Error> {
        // Held so that revoking cannot fall between the check and the record.
        let state = self.0.state.lock().unwrap();
        let approval = offer.needs_approvals();
        if state.config.mode != Mode::FullContent
            || state.config.paired != Some(recipient.account)
            || state.config.bot.as_ref().map(|bot| bot.id) != Some(recipient.bot_id)
            || (approval && !state.config.remote_approvals)
        {
            return Ok(Vec::new());
        }
        let mut row = Vec::new();
        let mut records = Vec::new();
        for (label, choice) in &offer.choices {
            let id = uuid::Uuid::new_v4().simple().to_string();
            row.push(Button {
                label: label.clone(),
                data: id.clone(),
            });
            let button = TelegramButton {
                thread_id: offer.thread.clone(),
                request_id: offer.request.clone(),
                choice: *choice,
            };
            records.push((id, button));
        }
        let (bot, chat) = (recipient.bot_id, recipient.account.chat_id);
        let store = &self.0.storage.store;
        if offer.question_step == Some(0) {
            store
                .open_telegram_question(
                    bot,
                    chat,
                    &TelegramQuestionDraft {
                        thread_id: offer.thread.clone(),
                        request_id: offer.request.clone(),
                        topic_thread_id: topic_thread.clone(),
                        last_input: None,
                        step: 0,
                        answers: Default::default(),
                        selected: Vec::new(),
                    },
                )
                .map_err(|error| {
                    tracing::warn!(%error, "Could not record a Telegram question");
                    Error::Unavailable
                })?;
        }
        if let Err(error) = store.save_telegram_buttons(bot, chat, &records) {
            tracing::warn!(%error, "Could not record Telegram buttons");
            return Err(Error::Unavailable);
        }
        Ok(if approval {
            vec![row]
        } else {
            row.into_iter().map(|button| vec![button]).collect()
        })
    }

    fn save_prompt(
        &self,
        recipient: Recipient,
        offer: &Offer,
        message_id: i64,
        part: Text,
        key: &str,
    ) -> Result<(), Error> {
        let prompt = TelegramPrompt {
            request_id: offer.request.clone(),
            message_id,
            text: part.plain,
            html: part.html,
        };
        self.0.storage.store.save_telegram_prompt(
            recipient.bot_id,
            recipient.account.chat_id,
            &offer.thread,
            &prompt,
            (!offer.needs_approvals()).then_some(key),
        ).map_err(|error| {
            tracing::warn!(thread = %offer.thread, %error, "Could not record a Telegram prompt");
            Error::Unavailable
        })
    }

    /// Rewrites the thread's messages whose request has stopped waiting, without buttons and
    /// saying why.
    async fn settle(
        &self,
        recipient: Recipient,
        client: &BotClient,
        thread: &ThreadId,
    ) -> Result<bool, Error> {
        let store = &self.0.storage.store;
        let chat = recipient.account.chat_id;
        store
            .close_settled_telegram_question_drafts(recipient.bot_id, chat, thread)
            .map_err(|_| Error::Unavailable)?;
        let prompts = store
            .telegram_prompts(recipient.bot_id, chat, thread)
            .unwrap_or_default();
        if prompts.is_empty() {
            return Ok(false);
        }
        let projection = self.load(thread).await;
        let mut settled = false;
        for prompt in prompts {
            let request = projection
                .iter()
                .flat_map(|projection| &projection.runtime_requests)
                .find(|request| request.id == prompt.request_id);
            let note = match request.map(|request| (request.status, request.decision)) {
                Some((RuntimeRequestStatus::Pending, _)) => continue,
                Some((RuntimeRequestStatus::Resolved, Some(ApprovalDecision::Cancel))) => {
                    "Dismissed."
                }
                Some((RuntimeRequestStatus::Resolved, _)) => "Answered.",
                _ => "No longer pending.",
            };
            let Some(edited) = self
                .rewrite_prompt(recipient, client, &prompt, note)
                .await?
            else {
                break;
            };
            settled |= edited;
            if let Err(error) =
                store.close_telegram_prompt(recipient.bot_id, chat, thread, &prompt.request_id)
            {
                tracing::warn!(%thread, %error, "Could not close a Telegram prompt");
            }
        }
        Ok(settled)
    }

    async fn rewrite_prompt(
        &self,
        recipient: Recipient,
        client: &BotClient,
        prompt: &TelegramPrompt,
        note: &str,
    ) -> Result<Option<bool>, Error> {
        let chat = recipient.account.chat_id;
        let mode = self.0.state.lock().unwrap().config.mode;
        let text = if mode == Mode::AlertsOnly {
            Text::from(note)
        } else {
            Text {
                plain: format!("{}\n\n{note}", prompt.text),
                html: prompt.html.as_ref().map(|html| format!("{html}\n\n{note}")),
                buttons: Vec::new(),
            }
        };
        let patience = Patience::Persist(self.0.options.retry);
        let applies = async || {
            self.recipient() == Some(recipient) && self.0.state.lock().unwrap().config.mode == mode
        };
        match self
            .0
            .outbox
            .edit(client, (chat, prompt.message_id), &text, patience, applies)
            .await
        {
            Ok(edited) => Ok(edited.map(|()| true)),
            // The message is gone or too old to change.
            Err(Error::Rejected) => Ok(Some(false)),
            Err(error) => Err(error),
        }
    }

    /// The thread's topic, made if it has none.
    pub(super) async fn ensure_topic<A: Future<Output = bool>>(
        &self,
        recipient: Recipient,
        client: &BotClient,
        thread: &ThreadId,
        patience: Patience,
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
        let Some(topic_id) = self.0.outbox.run(patience, applies, create).await? else {
            return Ok(None);
        };
        self.save_topic(recipient, thread, &TelegramTopic { topic_id, name })?;
        Ok(Some(topic_id))
    }

    pub(super) async fn open_thread_topic<A: Future<Output = bool>>(
        &self,
        recipient: Recipient,
        client: &BotClient,
        thread: &ThreadId,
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
            match self.0.outbox.run(Patience::Brief, &applies, check).await? {
                None => return Ok(None),
                Some(Some(topic)) => return Ok(Some(topic)),
                Some(None) => {}
            }
        }
        self.ensure_topic(recipient, client, thread, Patience::Brief, applies)
            .await
    }

    async fn rename(
        &self,
        recipient: Recipient,
        client: &BotClient,
        thread: &ThreadId,
    ) -> Result<bool, Error> {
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
            .run(patience, applies, rename)
            .await
            .map(Option::unwrap_or_default)
    }
}
