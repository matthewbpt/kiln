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
        ApprovalDecision, EventBody, MessageRole, ResponseCapability, RunStatus, RuntimeRequest,
        RuntimeRequestStatus, ThreadProjection, TurnItemBody,
    },
    telegram::Mode,
};
use kiln_providers::events::PrivateDetails;
use kiln_store::{
    LoggedEvent, NewEvent, TelegramAccount, TelegramButton, TelegramPart, TelegramPrompt,
    TelegramQuestionDraft, telegram_message_prefix,
};
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, mpsc};

use super::{
    BACKOFF_CAP, Service,
    client::{BotClient, Button, Error, Text},
    content::{LIMIT, split},
    describe::{self, Ask, Offer, What, asks, describe, pending_guest_message},
    gate::Grant,
    outbox::Patience,
};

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
        /// The authority in force when it was queued.
        queued: Grant,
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
    /// What it was composed under.
    grant: Grant,
    /// Names the parts, so that only the same ones are ever resumed.
    content: String,
    title: String,
}

impl Composed {
    /// Whether this would still be said, and said the same way.
    fn says_the_same(&self, other: &Self) -> bool {
        self.mode == other.mode
            && self.content == other.content
            && self.offer.is_some() == other.offer.is_some()
    }
}

fn content_of(parts: &[Text]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        for text in [Some(&part.plain), part.html.as_ref()]
            .into_iter()
            .flatten()
        {
            hash.update(text.len().to_le_bytes());
            hash.update(text.as_bytes());
        }
        hash.update([0xff]);
    }
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Room left in a message with buttons for the line that closes it.
const CLOSING_ROOM: usize = 64;

struct Known {
    state: ThreadState,
    /// Runs started from the paired chat that have finished with an answer to give.
    answers: Vec<RunId>,
    asks: Vec<Ask>,
    guest: Option<String>,
    not_stopped: Option<What>,
}

impl Known {
    fn new(projection: &ThreadProjection, recipient: Recipient) -> Self {
        let prefix = telegram_message_prefix(recipient.bot_id, recipient.account.chat_id);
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
            not_stopped: describe::not_stopped(projection),
            guest: pending_guest_message(projection)
                .map(|message| message["id"].as_str().unwrap_or_default().to_owned()),
        }
    }
}

const NO_LONGER_PENDING: &str = "No longer pending.";

/// Whether the buttons of a request still stand for something. A Terminal thread's request can go
/// on waiting for its terminal alone.
fn takes_answers(request: &RuntimeRequest) -> bool {
    request.status == RuntimeRequestStatus::Pending
        && !matches!(
            request.response_capability,
            ResponseCapability::NotResumable { .. }
        )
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
                        if self.topic_is_misnamed(recipient, &id, &projection.thread.title) {
                            let _ = jobs.send(Job::Rename(id.clone()));
                        }
                        if projection
                            .runtime_requests
                            .iter()
                            .any(|request| !takes_answers(request))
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

            // An ask held back by a snooze is sent when the snooze runs out.
            let now = Utc::now();
            let unsnooze = observer
                .threads
                .values()
                .filter_map(|known| known.state.snoozed_until)
                .filter(|at| *at > now)
                .min();
            let wake = observer
                .watcher
                .next_wake()
                .into_iter()
                .chain(unsnooze)
                .min()
                .map(|at| (at - now).to_std().unwrap_or_default());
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
                    wait = (wait * 2).min(BACKOFF_CAP);
                }
            }
        }
    }

    /// A thread as it is now; `None` once deleted.
    pub(super) async fn load(&self, id: &ThreadId) -> Option<ThreadProjection> {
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
        let states: Vec<ThreadState> = observer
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
                *state = state.clone().as_begun();
            }
            alerts = observer.watcher.observe(&begun, now);
        }
        alerts.append(&mut observer.watcher.observe(&states, now));
        alerts.append(&mut observer.watcher.poll(now));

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
                    queued: self.0.gate.grant(),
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
        let (mode, muted, grant) = {
            let state = self.0.state.lock().unwrap();
            (
                state.config.mode,
                state.config.completions_muted,
                self.0.gate.grant(),
            )
        };
        for (id, known) in &observer.threads {
            if known.state.archived {
                continue;
            }
            if let Some(what) = &known.not_stopped {
                queue(id, what.clone());
            }
            for run in &known.answers {
                let what = What::Answer(run.clone());
                match mode {
                    Mode::FullContent if !self.answer_suppressed(recipient, id, run) => {
                        queue(id, what)
                    }
                    Mode::FullContent => {}
                    Mode::AlertsOnly if muted => self.give_up(recipient, &what.key(id), grant),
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

    /// Settles an alert that may not be sent, so that it is not sent later either.
    fn give_up(&self, recipient: Recipient, key: &str, grant: Grant) {
        let _state = self.0.state.lock().unwrap();
        if !self.0.gate.holds(grant) {
            return;
        }
        let (bot_id, chat_id) = (recipient.bot_id, recipient.account.chat_id);
        let store = &self.0.storage.store;
        if matches!(store.telegram_alert_sent(bot_id, chat_id, key), Ok(false))
            && let Err(error) = store.save_telegram_alert(bot_id, chat_id, key, 0)
        {
            tracing::warn!(%error, "Could not drop a Telegram alert");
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
                Job::Alert {
                    thread,
                    what,
                    queued: under,
                } => {
                    let key = what.key(&thread);
                    let result = self
                        .deliver(recipient, &client, &thread, &what, under)
                        .await;
                    // One Telegram refused stays queued, so that the next event does not
                    // try it again; a restart does.
                    if result.is_ok() {
                        queued.drop(&key);
                        if what.is_ask() && !self.0.gate.holds_content(under) {
                            self.0.question_changed.notify_one();
                        }
                    }
                    result
                }
                Job::Rename(thread) => self.rename_topic(recipient, &client, &thread).await,
                Job::Settle(thread) => self.settle(recipient, &client, &thread).await,
            };
            match result {
                Ok(true) => self.set_send_problem(&connection, None),
                Ok(false) => {}
                Err(error) => self.set_send_problem(&connection, Some(error.message())),
            }
        }
    }

    fn answer_suppressed(&self, recipient: Recipient, thread: &ThreadId, run: &RunId) -> bool {
        // If the marker cannot be read, keep the full answer private.
        self.0
            .storage
            .store
            .telegram_answer_suppressed(recipient.bot_id, recipient.account.chat_id, thread, run)
            .unwrap_or(true)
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
        title: Option<&str>,
    ) -> Option<Composed> {
        // Taken first: a change while this is composed leaves it stale.
        let grant = self.0.gate.grant();
        let (mut mode, muted, approvals) = {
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
        if mode == Mode::FullContent
            && let What::Answer(run) | What::Completion(run) = what
            && self.answer_suppressed(recipient, thread, run)
        {
            if matches!(what, What::Answer(_)) {
                return None;
            }
            mode = Mode::AlertsOnly;
        }
        if muted && mode == Mode::AlertsOnly && matches!(what, What::Answer(_)) {
            self.give_up(recipient, &what.key(thread), grant);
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
        let child = match what {
            What::Ask { source, .. } if source != thread => Some(self.load(source).await?),
            _ => None,
        };
        let source = match what {
            What::Ask { .. } => child.as_ref().or(Some(&projection)),
            _ => None,
        };
        let private = match (what, source) {
            (What::Ask { ask, .. }, Some(source)) => self.private_details(source, ask),
            _ => None,
        };
        let mut alert = describe(what, &projection, source, private.as_ref(), Utc::now())?;
        let title = title.unwrap_or(&projection.thread.title).to_owned();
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
        let grant = match &offer {
            Some(offer) if offer.needs_approvals() => grant.for_approvals(),
            _ => grant,
        };
        Some(Composed {
            content: content_of(&parts),
            title,
            parts,
            mode,
            offer,
            grant,
        })
    }

    /// Sends one alert into its thread's topic, recording each part as Telegram accepts it,
    /// so that what was sent before a failure or a restart is not sent again. `Ok(false)` is
    /// one dropped as stale.
    ///
    /// A part Telegram accepts and whose answer is lost, to a timeout or a crash before it is
    /// recorded, is sent twice: the Bot API offers no way to tell.
    async fn deliver(
        &self,
        recipient: Recipient,
        client: &BotClient,
        thread: &ThreadId,
        what: &What,
        queued: Grant,
    ) -> Result<bool, Error> {
        let patience = Patience::Persist(self.0.options.retry);
        let (bot_id, chat_id) = (recipient.bot_id, recipient.account.chat_id);
        let key = what.key(thread);
        // A topic the user deleted is found out by sending to it, and replaced once.
        let mut replaced = false;
        let Some(mut alert) = self.compose(recipient, thread, what, None).await else {
            return Ok(false);
        };
        let progress = || {
            self.0
                .storage
                .store
                .telegram_alert_progress(bot_id, chat_id, &key)
                .map_err(|_| Error::Unavailable)
        };
        let saved = progress()?;
        let mut resume_title = None;
        if let Some(saved) = &saved
            && let Some(title) = &saved.title
            && alert.title != *title
            && let Some(original) = self.compose(recipient, thread, what, Some(title)).await
            && original.content == saved.content
        {
            // A rename alone does not change parts the chat has already seen. Split the
            // same body with its original title so a different title length cannot move a
            // word across the boundary between the sent and unsent parts.
            alert = original;
            resume_title = Some(title.clone());
        }
        if self.outlawed(what, &alert, queued) {
            self.give_up(recipient, &key, alert.grant);
            return Ok(false);
        }
        let mut sent = saved
            .filter(|saved| saved.content == alert.content)
            .map_or(0, |saved| saved.sent);
        while sent < alert.parts.len() {
            if sent == 0
                && let What::Ask {
                    source,
                    ask: Ask::Question(request),
                    step,
                } = what
                && let Some(prompt) = self
                    .0
                    .storage
                    .store
                    .telegram_prompts(bot_id, chat_id, source)
                    .map_err(|_| Error::Unavailable)?
                    .into_iter()
                    .find(|prompt| &prompt.request_id == request)
            {
                if *step > 0 {
                    self.rewrite_prompt(recipient, client, &prompt, "Answer recorded.")
                        .await?;
                } else {
                    self.clear_revoked_keyboard(client, chat_id, prompt.message_id)
                        .await;
                }
            }
            // Still wanted, and still to be said this way.
            let applies = async || {
                self.compose(recipient, thread, what, resume_title.as_deref())
                    .await
                    .is_some_and(|now| now.says_the_same(&alert))
            };
            let last = sent + 1 == alert.parts.len();
            let question = alert.offer.as_ref().and_then(|offer| offer.question_step);
            let mut part = alert.parts[sent].clone();
            if last && let Some(offer) = &alert.offer {
                part.buttons = self.buttons(recipient, thread, offer, alert.grant)?;
            }
            // Text typed meanwhile waits to hear whether the question is all there.
            let _showing = match question.filter(|_| last) {
                Some(_) => Some(self.0.showing.lock().await),
                None => None,
            };
            let topic = self
                .ensure_topic(recipient, client, thread, patience, alert.grant, &applies)
                .await?;
            let outcome = match topic {
                Some(topic) => {
                    let to = (chat_id, Some(topic));
                    self.0
                        .outbox
                        .send(client, to, &part, patience, alert.grant, &applies)
                        .await
                }
                None => Ok(None),
            };
            match outcome {
                Ok(Some(message)) => {
                    self.0
                        .options
                        .pauses
                        .reach(super::pauses::RECORD_PART)
                        .await;
                    let keyboard = !part.buttons.is_empty();
                    if self
                        .record_part(recipient, &key, sent + 1, &alert, message.message_id, part)
                        .await
                    {
                        sent += 1;
                        continue;
                    }
                    if keyboard {
                        self.clear_revoked_keyboard(client, chat_id, message.message_id)
                            .await;
                    }
                }
                Err(Error::TopicGone) if !replaced => {
                    replaced = true;
                    if let Some(topic) = topic {
                        self.forget_topic(recipient, topic)?;
                    }
                    continue;
                }
                Err(error) => return Err(error),
                Ok(None) => {}
            }
            // The grant may have changed before the request went out or before recording it.
            let Some(now) = self.again(recipient, thread, what, &alert, queued).await else {
                return Ok(sent > 0);
            };
            sent = progress()?
                .filter(|saved| saved.content == now.content)
                .map_or(0, |saved| saved.sent);
            resume_title = None;
            alert = now;
        }
        Ok(true)
    }

    /// Whether this may no longer be told in full. A request still waiting is told under
    /// whatever holds now. Anything else is over once the chat has been allowed less than
    /// when it was queued, even if the setting has since been put back.
    fn outlawed(&self, what: &What, alert: &Composed, queued: Grant) -> bool {
        !what.is_ask() && alert.mode == Mode::FullContent && self.0.gate.narrowed_since(queued)
    }

    /// How to go on with an alert that may no longer be said as composed; `None` to stop.
    async fn again(
        &self,
        recipient: Recipient,
        thread: &ThreadId,
        what: &What,
        was: &Composed,
        queued: Grant,
    ) -> Option<Composed> {
        let now = self.compose(recipient, thread, what, None).await?;
        if self.outlawed(what, &now, queued) {
            self.give_up(recipient, &what.key(thread), now.grant);
            return None;
        }
        let changed = !now.says_the_same(was) || now.grant != was.grant;
        changed.then_some(now)
    }

    async fn record_part(
        &self,
        recipient: Recipient,
        key: &str,
        sent: usize,
        alert: &Composed,
        message_id: i64,
        part: Text,
    ) -> bool {
        let complete = sent == alert.parts.len();
        let offer = alert.offer.as_ref();
        let prompt = offer.map(|offer| {
            let prompt = TelegramPrompt {
                request_id: offer.request.clone(),
                message_id,
                text: part.plain,
                html: part.html,
            };
            (&offer.thread, prompt)
        });
        let shown = offer
            .filter(|_| complete)
            .and_then(|offer| Some((&offer.thread, &offer.request, offer.question_step?)));
        let part = TelegramPart {
            key,
            sent,
            content: &alert.content,
            title: &alert.title,
            message_id,
            complete,
            prompt,
            shown,
        };
        let connection = self.0.revision.subscribe();
        let mut backoff = self.0.options.retry;
        loop {
            let saved = {
                let _state = self.0.state.lock().unwrap();
                if !self.0.gate.holds(alert.grant) {
                    return false;
                }
                self.0.storage.store.save_telegram_part(
                    recipient.bot_id,
                    recipient.account.chat_id,
                    &part,
                )
            };
            match saved {
                Ok(()) => return true,
                Err(error) => {
                    tracing::warn!(%error, "Could not record a Telegram alert");
                    self.set_send_problem(&connection, Some("Could not record a Telegram alert."));
                }
            }
            // Telegram already accepted this part. Retry its record without sending it again.
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(BACKOFF_CAP);
        }
    }

    async fn clear_revoked_keyboard(&self, client: &BotClient, chat_id: i64, message_id: i64) {
        let text = Text::from("Telegram settings changed. Open Kiln to view this request.");
        let _ = self
            .0
            .outbox
            .run(
                Patience::Brief,
                None,
                async || true,
                || client.edit(chat_id, message_id, &text, false),
            )
            .await;
    }

    /// Record the offer before sending it so the chat can answer as soon as it lands.
    fn buttons(
        &self,
        recipient: Recipient,
        topic_thread: &ThreadId,
        offer: &Offer,
        grant: Grant,
    ) -> Result<Vec<Vec<Button>>, Error> {
        // Held so that revoking cannot fall between the check and the record.
        let state = self.0.state.lock().unwrap();
        let approval = offer.needs_approvals();
        if state.config.mode != Mode::FullContent
            || !self.0.gate.holds(grant)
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
                        step: 0,
                        shown: None,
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
            if request.is_some_and(takes_answers) {
                continue;
            }
            let note = match request {
                Some(request) => match (request.status, &request.response_capability) {
                    (
                        RuntimeRequestStatus::Pending,
                        ResponseCapability::NotResumable { reason },
                    ) => reason,
                    (RuntimeRequestStatus::Resolved, _) => match request.decision {
                        Some(ApprovalDecision::Cancel) => "Dismissed.",
                        _ => "Answered.",
                    },
                    _ => NO_LONGER_PENDING,
                },
                None => NO_LONGER_PENDING,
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
        let grant = self.0.gate.grant();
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
        let applies = async || self.recipient() == Some(recipient);
        let to = (chat, prompt.message_id);
        match self
            .0
            .outbox
            .edit(client, to, &text, patience, grant, applies)
            .await
        {
            Ok(edited) => Ok(edited.map(|()| true)),
            // The message is gone or too old to change.
            Err(Error::Rejected) => Ok(Some(false)),
            Err(error) => Err(error),
        }
    }
}
