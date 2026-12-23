//! An owner-configured Telegram bot, running in the server whether or not a desktop is open.
//!
//! - `client`: the Bot API methods Kiln uses. The token is in every URL, so no HTTP error
//!   leaves that module.
//! - `updates`: parsing and the paired-user, private-chat check.
//! - `pairing`: the one-time code.
//! - `poll`: the long poll; `messages` and `buttons` are what the paired account's updates do.
//! - `gate`: what makes a settings change final for work already under way.
//! - `commands`: slash commands, and the menu that lists them.
//! - `thread_menu`: `/threads`, and opening a thread's topic from it.
//! - `questions`: answering a provider's questions by button or typed text.
//! - `new_thread`: `/new`, from the list of projects to the thread its next message starts.
//! - `notify`: watching threads and sending alerts into their topics; `describe` words them.
//! - `topics`: the forum topic each thread has in the chat.
//! - `native`: an approval's own input, as far as it can be shown whole.
//! - `content`: splitting and formatting.
//! - `outbox`: the rate-limited queue everything is sent through.
//! - `storage`: the token (an owner-only secret file) and the SQLite state.
//! - `rpc`: the `kiln.telegram.*` methods.

mod buttons;
mod client;
mod commands;
mod content;
mod describe;
mod gate;
mod messages;
mod native;
mod new_thread;
mod notify;
mod outbox;
mod pairing;
pub mod pauses;
mod poll;
mod questions;
mod rpc;
mod storage;
mod thread_menu;
mod topics;
mod updates;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use kiln_protocol::{
    orchestration::Command,
    telegram::{Action, Mode, Status},
};
use kiln_store::{Clock, SystemClock, TelegramBot, TelegramConfiguration};
use tokio::sync::{Notify, watch};

use crate::{
    ServerState,
    orchestrator::{CommitPrecondition, DispatchError, Orchestrator},
};

use self::{
    client::{Api, BotClient, BotInfo, Error},
    gate::{Gate, Grant},
    outbox::{Outbox, Patience},
    pairing::Challenge,
    storage::Storage,
};

/// Where the bot talks to and how it waits.
#[derive(Clone)]
pub struct Options {
    /// The Bot API origin. `KILN_TELEGRAM_API_BASE` overrides Telegram's own.
    pub api_base: String,
    /// What pairing expiry and update checkpoints read the time from.
    pub clock: Arc<dyn Clock>,
    /// The first wait after a failed poll. It doubles up to a minute.
    pub retry: Duration,
    /// The wait after finding another consumer of the token.
    pub conflict_retry: Duration,
    /// Holds a step open for a test.
    pub pauses: pauses::Pauses,
}

impl std::fmt::Debug for Options {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Options")
            .field("api_base", &self.api_base)
            .finish_non_exhaustive()
    }
}

impl Default for Options {
    fn default() -> Self {
        Self {
            api_base: std::env::var("KILN_TELEGRAM_API_BASE")
                .unwrap_or_else(|_| "https://api.telegram.org".into()),
            clock: Arc::new(SystemClock),
            retry: Duration::from_secs(1),
            conflict_retry: Duration::from_secs(60),
            pauses: Default::default(),
        }
    }
}

const TOPICS_HELP: &str = "Topic mode is off. Open the @BotFather Mini App, choose your bot, and turn on topics in private chats. Then get a pairing code.";
const SAVE_ERROR: &str = "Could not save Telegram settings.";
const CHANGED: &str = "Telegram settings changed. Try again.";
const NOT_CONNECTED: &str = "Connect a Telegram bot first.";
const UNTITLED: &str = "Untitled thread";
/// The longest wait between retries of anything.
const BACKOFF_CAP: Duration = Duration::from_secs(60);

/// How a command from the chat ended.
enum Committed {
    Done,
    Rejected(String),
    /// The settings changed first, so it was not made.
    Revoked,
}

/// Asks for the topic settings Kiln needs, if the bot lacks either, and returns what
/// Telegram says of the bot afterwards.
async fn settle_topics(client: &BotClient, info: BotInfo) -> BotInfo {
    if info.has_topics_enabled && !info.allows_users_to_create_topics {
        return info;
    }
    client.enable_topics().await;
    client.identity().await.unwrap_or(info)
}

#[derive(Clone)]
pub(crate) struct Service(Arc<Inner>);

struct Inner {
    options: Options,
    api: Api,
    storage: Storage,
    orchestrator: Orchestrator,
    /// The rest of the server, for its settings.
    server: Arc<ServerState>,
    /// Held while a topic is looked up and made, so that a thread gets only one.
    topics: tokio::sync::Mutex<()>,
    /// Held while the last part of a question is sent and recorded as shown.
    showing: tokio::sync::Mutex<()>,
    state: Mutex<State>,
    /// Bumped by every change to the configuration. Work started for the old one is dropped.
    revision: watch::Sender<u64>,
    status: watch::Sender<Status>,
    outbox: Outbox,
    gate: Arc<Gate>,
    question_changed: Notify,
}

struct State {
    config: TelegramConfiguration,
    challenge: Option<Challenge>,
    poll_problem: Option<&'static str>,
    send_problem: Option<&'static str>,
}

impl Service {
    pub(crate) fn new(server: Arc<ServerState>, home: &std::path::Path, options: Options) -> Self {
        let orchestrator = server.orchestrator.clone();
        let store = orchestrator.store().clone();
        let (config, problem) = match store.telegram_configuration() {
            Ok(config) => (config, None),
            Err(_) => (
                TelegramConfiguration::default(),
                Some("Could not read Telegram settings."),
            ),
        };
        let gate = Arc::new(Gate::default());
        let outbox = Outbox::new(gate.clone(), options.pauses.clone());
        let service = Self(Arc::new(Inner {
            api: Api::new(options.api_base.clone()),
            options,
            storage: Storage::new(store, home),
            orchestrator,
            server,
            topics: Default::default(),
            showing: Default::default(),
            state: Mutex::new(State {
                config,
                challenge: None,
                poll_problem: problem,
                send_problem: None,
            }),
            revision: watch::channel(0).0,
            status: watch::channel(Status::default()).0,
            outbox,
            gate,
            question_changed: Notify::new(),
        }));
        service.publish(&service.0.state.lock().unwrap());
        service
    }

    fn now(&self) -> i64 {
        self.0.options.clock.now().timestamp()
    }

    fn status(&self, state: &State) -> Status {
        let bot = state.config.bot.as_ref();
        let problem = state
            .poll_problem
            .or(state.send_problem)
            .or_else(|| bot.filter(|bot| !bot.topics_enabled).map(|_| TOPICS_HELP));
        Status {
            bot_name: bot.map(|bot| bot.name.clone()),
            chat_url: bot.map(|bot| format!("https://t.me/{}", bot.username)),
            topics_enabled: bot.is_some_and(|bot| bot.topics_enabled),
            paired_user_id: state.config.paired.map(|account| account.user_id),
            mode: state.config.mode,
            completion_alerts: !state.config.completions_muted,
            remote_approvals: state.config.remote_approvals,
            problem: problem.map(str::to_owned),
            pairing_code: state
                .challenge
                .as_ref()
                .and_then(|challenge| challenge.code(self.now()))
                .map(str::to_owned),
        }
    }

    fn current_status(&self) -> Status {
        self.status(&self.0.state.lock().unwrap())
    }

    fn watch_status(&self) -> watch::Receiver<Status> {
        self.0.status.subscribe()
    }

    fn publish(&self, state: &State) {
        let status = self.status(state);
        self.0.status.send_if_modified(|previous| {
            let modified = *previous != status;
            *previous = status;
            modified
        });
    }

    fn invalidate(&self) {
        self.0.revision.send_modify(|revision| *revision += 1);
    }

    async fn connect(&self, token: &str) -> Result<Status, &'static str> {
        let token = token.trim();
        let client = self.0.api.bot(token).map_err(Error::message)?;
        // A token removed or replaced while Telegram answers must not be undone by the answer.
        let revision = self.0.revision.subscribe();
        let info = client.identity().await.map_err(Error::message)?;
        let info = settle_topics(&client, info).await;
        let _change = self.0.gate.change().await;
        let status = {
            let mut state = self.0.state.lock().unwrap();
            if revision.has_changed().unwrap_or(true) {
                return Err(CHANGED);
            }
            let old = state.config.bot.clone();
            let same_token = old
                .as_ref()
                .and_then(|bot| self.0.storage.token(bot))
                .as_deref()
                == Some(token);
            let config = TelegramConfiguration {
                bot: Some(TelegramBot {
                    secret_name: format!("kiln-telegram-{}", uuid::Uuid::new_v4()),
                    id: info.id,
                    name: info.first_name.replace(token, "[redacted]"),
                    username: info.username,
                    topics_enabled: info.has_topics_enabled,
                }),
                mode: state.config.mode,
                paired: state.config.paired.filter(|_| same_token),
                completions_muted: state.config.completions_muted,
                remote_approvals: state.config.remote_approvals && same_token,
            };
            if !same_token {
                self.revoke_buttons(false)?;
            }
            self.0.storage.replace(&config, token)?;
            if !same_token {
                self.0.gate.revoke();
                self.0.gate.narrow();
            }
            state.config = config;
            state.challenge = None;
            state.poll_problem = None;
            state.send_problem = None;
            self.invalidate();
            self.publish(&state);
            if let Some(old) = &old {
                self.0.storage.forget(old);
            }
            self.status(&state)
        };
        self.0.gate.cancel_revoked_send().await;
        Ok(status)
    }

    async fn configure(&self, action: Action) -> Result<Status, &'static str> {
        match action {
            Action::BeginPairing => self.begin_pairing().await,
            Action::Test => self.test_message().await,
            Action::SetMode { mode } => self.change(|state| state.config.mode = mode).await,
            Action::SetCompletionAlerts { enabled } => {
                self.change(|state| state.config.completions_muted = !enabled)
                    .await
            }
            Action::SetRemoteApprovals { enabled } => self.set_remote_approvals(enabled).await,
            Action::Unpair => {
                self.change(|state| {
                    state.config.paired = None;
                    state.challenge = None;
                })
                .await
            }
            Action::Remove => {
                self.change(|state| {
                    state.config.paired = None;
                    state.config.bot = None;
                    state.challenge = None;
                    state.poll_problem = None;
                    state.send_problem = None;
                })
                .await
            }
        }
    }

    async fn set_remote_approvals(&self, enabled: bool) -> Result<Status, &'static str> {
        if enabled {
            let state = self.0.state.lock().unwrap();
            if state.config.mode == Mode::AlertsOnly {
                return Err("Remote approvals need full content.");
            }
            if state.config.paired.is_none() {
                return Err("Pair a Telegram account first.");
            }
        }
        // `change` checks again, under its own lock.
        self.change(|state| state.config.remote_approvals = enabled)
            .await
    }

    fn revoke_buttons(&self, approvals_only: bool) -> Result<(), &'static str> {
        self.0
            .storage
            .store
            .revoke_telegram_buttons(approvals_only)
            .map_err(|_| SAVE_ERROR)
    }

    /// Saves a change to the configuration and revokes what was started under the old one.
    async fn change(&self, change: impl FnOnce(&mut State)) -> Result<Status, &'static str> {
        // Waits for any commit already in progress.
        let _change = self.0.gate.change().await;
        let status = {
            let mut state = self.0.state.lock().unwrap();
            let mut next = State {
                config: state.config.clone(),
                challenge: state.challenge.clone(),
                ..*state
            };
            change(&mut next);
            // Buttons die with whatever let them be tapped, and do not come back.
            let closed = next.config.paired.is_none() || next.config.mode == Mode::AlertsOnly;
            if closed {
                next.config.remote_approvals = false;
                self.revoke_buttons(false)?;
            } else if !next.config.remote_approvals {
                self.revoke_buttons(true)?;
            }
            self.0
                .storage
                .store
                .save_telegram(Some(&next.config), None)
                .map_err(|_| SAVE_ERROR)?;
            let previous = std::mem::replace(&mut *state, next).config;
            let now = &state.config;
            if previous.paired != now.paired
                || previous.mode != now.mode
                || previous.bot.as_ref().map(|bot| bot.id) != now.bot.as_ref().map(|bot| bot.id)
            {
                self.0.gate.revoke();
                // Only widening the mode takes nothing away.
                if !(previous.mode == Mode::AlertsOnly
                    && now.mode == Mode::FullContent
                    && previous.paired == now.paired)
                {
                    self.0.gate.narrow();
                }
            } else if previous.remote_approvals && !now.remote_approvals {
                self.0.gate.revoke_approvals();
            }
            // A question the chat could not answer until now is put to it again.
            if previous.mode == Mode::AlertsOnly && now.mode == Mode::FullContent {
                self.ask_again();
            }
            let old = previous.bot;
            self.invalidate();
            self.publish(&state);
            if state.config.bot.is_none()
                && let Some(old) = old
            {
                self.0.storage.forget(&old);
            }
            self.status(&state)
        };
        self.0.gate.cancel_revoked_send().await;
        Ok(status)
    }

    /// Forgets that the waiting questions were ever sent, so that each is presented afresh,
    /// with buttons that work.
    fn ask_again(&self) {
        if let Err(error) = self.0.storage.store.forget_pending_telegram_questions() {
            tracing::warn!(%error, "Could not present Telegram questions again");
        }
        self.0.question_changed.notify_one();
    }

    /// The bot as configured now, and a receiver that fires when that changes.
    fn connection(&self) -> Result<(TelegramBot, BotClient, watch::Receiver<u64>), &'static str> {
        let state = self.0.state.lock().unwrap();
        let bot = state.config.bot.clone().ok_or(NOT_CONNECTED)?;
        let token = self
            .0
            .storage
            .token(&bot)
            .ok_or("The Telegram bot token is missing. Connect the bot again.")?;
        let client = self.0.api.bot(&token).map_err(Error::message)?;
        Ok((bot, client, self.0.revision.subscribe()))
    }

    async fn begin_pairing(&self) -> Result<Status, &'static str> {
        let (_, client, revision) = self.connection()?;
        // Ask again: the owner may have changed topic mode in @BotFather since connecting.
        let info = client.identity().await.map_err(Error::message)?;
        let info = settle_topics(&client, info).await;
        let mut state = self.0.state.lock().unwrap();
        if revision.has_changed().unwrap_or(true) {
            return Err(CHANGED);
        }
        if state.config.paired.is_some() {
            return Err("Unpair the current Telegram account first.");
        }
        let mut config = state.config.clone();
        config.bot.as_mut().ok_or(NOT_CONNECTED)?.topics_enabled = info.has_topics_enabled;
        self.0
            .storage
            .store
            .save_telegram(Some(&config), None)
            .map_err(|_| SAVE_ERROR)?;
        state.config = config;
        state.challenge = info.has_topics_enabled.then(|| Challenge::new(self.now()));
        self.publish(&state);
        if info.has_topics_enabled {
            Ok(self.status(&state))
        } else {
            Err(TOPICS_HELP)
        }
    }

    async fn test_message(&self) -> Result<Status, &'static str> {
        let (_, client, revision) = self.connection()?;
        let account = self
            .0
            .state
            .lock()
            .unwrap()
            .config
            .paired
            .ok_or("Pair a Telegram account first.")?;
        let grant = self.0.gate.grant();
        let applies = async || !revision.has_changed().unwrap_or(true);
        let text = "Test message from Kiln.".into();
        let chat = (account.chat_id, None);
        self.0
            .outbox
            .send(&client, chat, &text, Patience::Brief, grant, applies)
            .await
            .map_err(Error::message)?
            .ok_or(CHANGED)?;
        let mut state = self.0.state.lock().unwrap();
        state.send_problem = None;
        self.publish(&state);
        Ok(self.status(&state))
    }

    fn set_poll_problem(&self, connection: &watch::Receiver<u64>, problem: Option<&'static str>) {
        let mut state = self.0.state.lock().unwrap();
        if connection.has_changed().unwrap_or(true) {
            return;
        }
        if state.poll_problem != problem {
            match problem {
                Some(problem) => tracing::warn!("Telegram polling is failing: {problem}"),
                None => tracing::info!("Telegram polling recovered"),
            }
        }
        state.poll_problem = problem;
        self.publish(&state);
    }

    fn set_send_problem(&self, connection: &watch::Receiver<u64>, problem: Option<&'static str>) {
        let mut state = self.0.state.lock().unwrap();
        if !connection.has_changed().unwrap_or(true) {
            state.send_problem = problem;
            self.publish(&state);
        }
    }

    /// Keeps the paired chat's command menu to what works there, and clears it on unpairing.
    async fn keep_menu(&self) {
        let mut status = self.watch_status();
        let mut shown = None;
        let mut backoff = self.0.options.retry;
        loop {
            status.borrow_and_update();
            let mode = self.0.state.lock().unwrap().config.mode;
            let wanted = self.recipient().map(|recipient| (recipient, mode));
            let mut failed = false;
            if wanted != shown
                && let Ok((bot, client, _)) = self.connection()
            {
                let mut set = true;
                if let Some((old, _)) = shown
                    && old.bot_id == bot.id
                    && wanted.is_none_or(|(new, _)| new != old)
                {
                    set &= client.set_menu(old.account.chat_id, &[]).await.is_ok();
                }
                if let Some((new, mode)) = wanted {
                    let menu = commands::menu(mode);
                    set &= client.set_menu(new.account.chat_id, menu).await.is_ok();
                }
                if set {
                    shown = wanted;
                }
                failed = !set;
            }
            // A change is acted on at once; a failure is also tried again, ever less often.
            tokio::select! {
                changed = status.changed() => if changed.is_err() {
                    return;
                },
                () = tokio::time::sleep(backoff), if failed => {
                    backoff = (backoff * 2).min(BACKOFF_CAP);
                    continue;
                }
            }
            backoff = self.0.options.retry;
        }
    }

    /// Whether what was started under `grant` may still be done for the paired chat.
    fn may_act(&self, grant: Grant) -> bool {
        let state = self.0.state.lock().unwrap();
        state.config.mode == Mode::FullContent && self.0.gate.holds(grant)
    }

    /// The pass to commit something the chat asked for, held until it is committed. `None`:
    /// the settings changed since it asked.
    async fn authorize(&self, grant: Grant) -> Option<tokio::sync::RwLockReadGuard<'_, ()>> {
        self.0.options.pauses.reach(pauses::COMMIT).await;
        let pass = self.0.gate.pass(grant).await?;
        self.may_act(grant).then_some(pass)
    }

    fn precondition(&self, grant: Grant, text: Option<messages::TextCommit>) -> CommitPrecondition {
        let service = self.clone();
        Arc::new(move |store| {
            // The lane also serializes request updates from reporting children. Do these
            // reads before taking the settings gate, which is held only over the write.
            if let Some(text) = &text {
                service.check_text_commit(store, text)?;
            }
            let pass = service
                .0
                .gate
                .pass_blocking(grant)
                .filter(|_| service.may_act(grant))
                .ok_or_else(|| DispatchError::Rejected(CHANGED.into()))?;
            Ok(Box::new(pass))
        })
    }

    /// Dispatches what the chat asked for, if it may still be done. `failed` is what to
    /// report when the server could not, which leaves the update to be handled again.
    async fn commit(
        &self,
        command: Command,
        grant: Grant,
        failed: &'static str,
    ) -> Result<Committed, &'static str> {
        self.commit_if(command, grant, failed, None).await
    }

    async fn commit_if(
        &self,
        command: Command,
        grant: Grant,
        failed: &'static str,
        text: Option<messages::TextCommit>,
    ) -> Result<Committed, &'static str> {
        self.0.options.pauses.reach(pauses::COMMIT).await;
        let precondition = self.precondition(grant, text);
        match self
            .0
            .orchestrator
            .dispatch_if(command, Some(precondition))
            .await
        {
            Ok(_) => Ok(Committed::Done),
            Err(DispatchError::Rejected(reason)) if reason == CHANGED => Ok(Committed::Revoked),
            Err(DispatchError::Rejected(reason)) => Ok(Committed::Rejected(reason)),
            Err(DispatchError::Internal(error)) => {
                tracing::warn!(%error, "A Telegram action failed");
                Err(failed)
            }
        }
    }

    pub(crate) fn spawn(self, mut shutdown: watch::Receiver<bool>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            // A code expires without any event, so look once a second.
            let expire = async {
                let mut ticker = tokio::time::interval(Duration::from_secs(1));
                loop {
                    ticker.tick().await;
                    self.publish(&self.0.state.lock().unwrap());
                }
            };
            let run = async {
                loop {
                    let mut changed = self.0.revision.subscribe();
                    match self.connection() {
                        Ok((bot, client, connection)) => {
                            // Alongside, so that polling does not wait for it.
                            let settle = async {
                                if let Ok(info) = client.identity().await
                                    && info.allows_users_to_create_topics
                                {
                                    client.enable_topics().await;
                                }
                            };
                            tokio::join!(settle, self.poll(bot, client.clone(), connection));
                        }
                        Err(problem) => {
                            if problem != NOT_CONNECTED {
                                self.set_poll_problem(&changed, Some(problem));
                            }
                            if changed.changed().await.is_err() {
                                break;
                            }
                        }
                    }
                }
            };
            tokio::select! {
                biased;
                _ = shutdown.wait_for(|stop| *stop) => {}
                () = expire => {}
                () = run => {}
                () = self.notify() => {}
                () = self.keep_menu() => {}
            }
        })
    }
}
