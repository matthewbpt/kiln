//! An owner-configured Telegram bot, running independently of desktop clients.

mod client;
mod pairing;
mod storage;
mod updates;

use std::{sync::{Arc, Mutex}, time::Duration};

use kiln_protocol::{auth::AuthScope, telegram::{self, Action, Status}};
use kiln_store::{Clock, Store, TelegramBot, TelegramConfiguration, TelegramOffset};
use serde_json::{Value, json};
use tokio::{sync::watch, time::{Instant, sleep, sleep_until}};

use self::{client::{Api, BotClient, Error}, pairing::Challenge, storage::Storage, updates::{Handled, Reply, Update}};
use crate::rpc::{Registry, RpcError};

const TOPICS_HELP: &str = "Open the @BotFather Mini App, choose your bot, and turn on topics in private chats. Then try pairing again.";
const SAVE_ERROR: &str = "Could not save Telegram settings.";

#[derive(Clone)]
pub(crate) struct Service(Arc<Inner>);

struct Inner {
    api: Api,
    storage: Storage,
    clock: Arc<dyn Clock>,
    state: Mutex<State>,
    changed: watch::Sender<u64>,
    status: watch::Sender<Status>,
    // Both Settings' test messages and update replies use the same private chat.
    send_slot: tokio::sync::Mutex<Instant>,
}

struct State {
    config: TelegramConfiguration,
    challenge: Option<Challenge>,
    problem: Option<&'static str>,
}

impl Service {
    pub(crate) fn new(store: Store, options: &crate::ServerOptions) -> Self {
        let (config, problem) = match store.telegram_configuration() {
            Ok(config) => (config, None),
            Err(_) => (TelegramConfiguration::default(), Some("Could not read Telegram settings.")),
        };
        let service = Self(Arc::new(Inner {
            api: Api::new(options.telegram_api_base.clone()),
            storage: Storage::new(store, &options.home),
            clock: options.telegram_clock.clone().map(|clock| clock as Arc<dyn Clock>)
                .unwrap_or_else(|| Arc::new(kiln_store::SystemClock)),
            state: Mutex::new(State { config, challenge: None, problem }),
            changed: watch::channel(0).0,
            status: watch::channel(Status::default()).0,
            send_slot: tokio::sync::Mutex::new(Instant::now()),
        }));
        service.publish(&service.0.state.lock().unwrap());
        service
    }

    fn now(&self) -> i64 {
        self.0.clock.now().timestamp()
    }

    fn status(&self, state: &State) -> Status {
        let bot = state.config.bot.as_ref();
        Status {
            bot_name: bot.map(|bot| bot.name.clone()),
            chat_url: bot.map(|bot| format!("https://t.me/{}", bot.username)),
            topics_enabled: bot.is_some_and(|bot| bot.topics_enabled),
            paired_user_id: state.config.paired.map(|account| account.user_id),
            mode: state.config.mode,
            problem: state.problem.or_else(|| bot.filter(|bot| !bot.topics_enabled).map(|_| TOPICS_HELP)).map(str::to_owned),
            pairing_code: state.challenge.as_ref().and_then(|code| code.code(self.now())).map(str::to_owned),
        }
    }

    fn publish(&self, state: &State) {
        let status = self.status(state);
        self.0.status.send_if_modified(|previous| {
            if *previous == status { return false; }
            *previous = status;
            true
        });
    }

    fn invalidate(&self) {
        self.0.changed.send_modify(|revision| *revision += 1);
    }

    async fn connect(&self, token: &str) -> Result<Status, &'static str> {
        let token = token.trim();
        let client = self.0.api.bot(token).map_err(Error::message)?;
        let mut info = client.identity().await.map_err(Error::message)?;
        if !info.has_topics_enabled {
            client.enable_topics().await;
            if let Ok(verified) = client.identity().await {
                info = verified;
            }
        }
        let mut state = self.0.state.lock().unwrap();
        let old = state.config.bot.clone();
        let same_token = old.as_ref().and_then(|bot| self.0.storage.token(bot)).as_deref() == Some(token);
        let config = TelegramConfiguration {
            bot: Some(TelegramBot {
                secret_name: format!("kiln-telegram-{}", uuid::Uuid::new_v4()),
                id: info.id,
                name: info.first_name.replace(token, "[redacted]"),
                username: info.username,
                topics_enabled: info.has_topics_enabled,
            }),
            mode: state.config.mode,
            paired: if same_token { state.config.paired } else { None },
        };
        self.0.storage.replace(&config, token)?;
        state.config = config;
        state.challenge = None;
        state.problem = None;
        self.invalidate();
        self.publish(&state);
        if let Some(old) = &old {
            self.0.storage.forget(old);
        }
        Ok(self.status(&state))
    }

    fn save(&self, state: &mut State, config: TelegramConfiguration) -> Result<(), &'static str> {
        self.0.storage.store.save_telegram(Some(&config), None).map_err(|_| SAVE_ERROR)?;
        state.config = config;
        self.invalidate();
        self.publish(state);
        Ok(())
    }

    async fn configure(&self, action: Action) -> Result<Status, &'static str> {
        match action {
            Action::BeginPairing => self.begin_pairing().await,
            Action::Test => self.test_message().await,
            action => {
                let mut state = self.0.state.lock().unwrap();
                let mut config = state.config.clone();
                let retired = match action {
                    Action::SetMode { mode } => { config.mode = mode; None }
                    Action::Unpair => { config.paired = None; None }
                    Action::Remove => { config.paired = None; config.bot.take() }
                    _ => unreachable!(),
                };
                self.save(&mut state, config)?;
                if matches!(action, Action::Unpair | Action::Remove) {
                    state.challenge = None;
                }
                if let Some(bot) = retired {
                    state.problem = None;
                    self.0.storage.forget(&bot);
                }
                self.publish(&state);
                Ok(self.status(&state))
            }
        }
    }

    async fn begin_pairing(&self) -> Result<Status, &'static str> {
        let (bot, client, mut changed) = self.connection()?;
        let verified = tokio::select! {
            biased;
            _ = changed.changed() => return Err("Telegram settings changed. Try again."),
            result = async {
                let mut info = client.identity().await?;
                if !info.has_topics_enabled {
                    client.enable_topics().await;
                    info = client.identity().await?;
                }
                Ok::<_, Error>(info.has_topics_enabled)
            } => result.map_err(Error::message)?,
        };
        let mut state = self.0.state.lock().unwrap();
        if changed.has_changed().unwrap_or(true) {
            return Err("Telegram settings changed. Try again.");
        }
        if state.config.paired.is_some() {
            return Err("Unpair the current Telegram account first.");
        }
        if bot.topics_enabled != verified {
            let mut config = state.config.clone();
            config.bot.as_mut().expect("connected bot").topics_enabled = verified;
            self.save(&mut state, config)?;
        }
        if !verified {
            state.challenge = None;
            self.publish(&state);
            return Err(TOPICS_HELP);
        }
        state.challenge = Some(Challenge::new(self.now()));
        self.publish(&state);
        Ok(self.status(&state))
    }

    fn connection(&self) -> Result<(TelegramBot, BotClient, watch::Receiver<u64>), &'static str> {
        let state = self.0.state.lock().unwrap();
        let bot = state.config.bot.clone().ok_or("Connect a Telegram bot first.")?;
        let token = self.0.storage.token(&bot).ok_or("The Telegram bot token is missing. Connect the bot again.")?;
        Ok((bot, self.0.api.bot(&token).map_err(Error::message)?, self.0.changed.subscribe()))
    }

    async fn test_message(&self) -> Result<Status, &'static str> {
        let (_, client, mut changed) = self.connection()?;
        let account = self.0.state.lock().unwrap().config.paired.ok_or("Pair a Telegram account first.")?;
        let reply = Reply { chat_id: account.chat_id, topic: None, text: "Test message from Kiln." };
        tokio::select! {
            biased;
            _ = changed.changed() => Err("Telegram settings changed. Try again."),
            result = self.send(&client, &reply) => {
                result.map_err(Error::message)?;
                Ok(self.status(&self.0.state.lock().unwrap()))
            }
        }
    }

    async fn send(&self, client: &BotClient, reply: &Reply) -> Result<(), Error> {
        let mut next = self.0.send_slot.lock().await;
        loop {
            sleep_until(*next).await;
            *next = Instant::now() + Duration::from_secs(1);
            match client.send(reply.chat_id, reply.topic, reply.text).await {
                Err(Error::RateLimited(delay)) => *next = Instant::now() + delay,
                result => return result,
            }
        }
    }

    fn set_problem(&self, changed: &watch::Receiver<u64>, problem: Option<&'static str>) {
        let mut state = self.0.state.lock().unwrap();
        if !changed.has_changed().unwrap_or(true) {
            state.problem = problem;
            self.publish(&state);
        }
    }

    fn handle(
        &self, bot_id: i64, update: &Update, changed: &watch::Receiver<u64>,
    ) -> Result<Option<Reply>, &'static str> {
        let mut state = self.0.state.lock().unwrap();
        if changed.has_changed().unwrap_or(true) {
            return Ok(None);
        }
        let now = self.now();
        let mut challenge = state.challenge.clone();
        let mut config = state.config.clone();
        let handled = update.handle(config.paired, config.mode, challenge.as_mut(), now);
        let pairing = matches!(handled, Handled::Pair(..));
        let reply = match handled {
            Handled::Ignore => None,
            Handled::Pair(account, reply) => {
                config.paired = Some(account);
                challenge = None;
                Some(reply)
            }
            Handled::Reply(reply) => Some(reply),
        };
        // Pairing and offset advance together. Replies are best-effort so an ambiguous send
        // response or a restart cannot send the same acknowledgement twice.
        self.0.storage.store.save_telegram(
            pairing.then_some(&config),
            Some((bot_id, TelegramOffset { update_id: update.update_id, handled_at: now })),
        ).map_err(|_| SAVE_ERROR)?;
        state.config = config;
        state.challenge = challenge;
        self.publish(&state);
        Ok(reply)
    }

    async fn poll(&self, bot: TelegramBot, client: BotClient, changed: watch::Receiver<u64>) {
        let mut backoff = Duration::from_secs(1);
        loop {
            let result = self.poll_once(&bot, &client, &changed).await;
            match result {
                Ok(problem) => {
                    self.set_problem(&changed, problem);
                    backoff = Duration::from_secs(1);
                }
                Err((problem, delay)) => {
                    self.set_problem(&changed, Some(problem));
                    sleep(delay.unwrap_or(backoff)).await;
                    backoff = (backoff * 2).min(Duration::from_secs(60));
                }
            }
        }
    }

    async fn poll_once(
        &self, bot: &TelegramBot, client: &BotClient, changed: &watch::Receiver<u64>,
    ) -> Result<Option<&'static str>, (&'static str, Option<Duration>)> {
        let offset = self.0.storage.store.telegram_offset(bot.id).map_err(|_| (SAVE_ERROR, None))?
            // Telegram can choose a fresh random update ID after one week of silence.
            .filter(|offset| self.now().saturating_sub(offset.handled_at) < 6 * 24 * 60 * 60)
            .map(|offset| offset.update_id.saturating_add(1));
        let mut updates = client.updates(offset).await.map_err(|error| {
            let delay = match error {
                Error::Conflict => Some(Duration::from_secs(60)),
                Error::RateLimited(delay) => Some(delay),
                _ => None,
            };
            (error.message(), delay)
        })?;
        updates.sort_by_key(|update| update.update_id);
        let mut next = offset.unwrap_or_default();
        let mut problem = None;
        for update in updates {
            if update.update_id < next { continue; }
            let reply = self.handle(bot.id, &update, changed).map_err(|e| (e, None))?;
            next = update.update_id.saturating_add(1);
            if let Some(reply) = reply
                && let Err(error) = self.send(client, &reply).await
            {
                problem = Some(error.message());
            }
        }
        Ok(problem)
    }

    pub(crate) fn spawn(self, mut shutdown: watch::Receiver<bool>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            let expire_code = async {
                loop {
                    ticker.tick().await;
                    self.publish(&self.0.state.lock().unwrap());
                }
            };
            let run = async {
                loop {
                    let mut changed = self.0.changed.subscribe();
                    match self.connection() {
                        Ok((bot, client, connection)) => {
                            tokio::select! {
                                biased;
                                _ = changed.changed() => {}
                                _ = self.poll(bot, client, connection) => {}
                            }
                        }
                        Err(problem) => {
                            if self.0.state.lock().unwrap().config.bot.is_some() {
                                self.set_problem(&changed, Some(problem));
                            }
                            if changed.changed().await.is_err() { break; }
                        }
                    }
                }
            };
            tokio::select! {
                biased;
                _ = shutdown.wait_for(|signal| *signal) => {}
                _ = expire_code => {}
                _ = run => {}
            }
        })
    }

    pub(crate) fn register(&self, registry: &mut Registry) {
        // Pairing codes and configuration are administrative, including status/watch.
        let s = self.clone();
        registry.register_unary(telegram::STATUS, AuthScope::SettingsWrite, move |_, _: Value| {
            let s = s.clone();
            async move { Ok(s.status(&s.0.state.lock().unwrap())) }
        });
        let s = self.clone();
        registry.register_stream(telegram::SUBSCRIBE, AuthScope::SettingsWrite, move |_, _: Value| {
            let initial = s.0.status.subscribe();
            futures::stream::unfold((initial, true), |(mut rx, first)| async move {
                if !first { rx.changed().await.ok()?; }
                let status = rx.borrow_and_update().clone();
                Some((Ok(status), (rx, false)))
            })
        });
        let s = self.clone();
        registry.register_unary(telegram::CONNECT, AuthScope::SettingsWrite, move |_, input: Value| {
            let s = s.clone();
            async move {
                let token = input["token"].as_str().ok_or_else(|| failure("Enter a Telegram bot token."))?;
                s.connect(token).await.map_err(failure)
            }
        });
        let s = self.clone();
        registry.register_unary(telegram::CONFIGURE, AuthScope::SettingsWrite, move |_, input: Action| {
            let s = s.clone();
            async move { s.configure(input).await.map_err(failure) }
        });
    }
}

fn failure(message: &'static str) -> RpcError {
    RpcError::Fail(json!({"_tag": "KilnTelegramError", "message": message}))
}
