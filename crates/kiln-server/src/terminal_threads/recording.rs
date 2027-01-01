//! Recording what a Terminal thread's CLI does, as ordinary runs.
//!
//! [`begin`] prepares one launch: a token of its own, and the [`HookEndpoint`] the CLI posts its
//! hooks to. [`Recording::watch`] adds what hooks don't say ([`Watch`]). The provider's
//! [`HookReader`] says what each hook means; the [`Recorder`] carries
//! that out in order, through the event mapper sessions use. [`Recording::finish`] closes the
//! launch when the CLI is gone.
//!
//! The endpoint listens on loopback only, whatever address the server is on. Most hooks are
//! answered at once, before their events are stored. One that begins a turn is held until the
//! baseline checkpoint is taken, for [`TerminalWaits::start`] at most. One that
//! asks for permission is kept until someone answers ([`super::held`]).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use kiln_domain::{ProviderInput, TurnStarted};
use kiln_protocol::ids::{RunId, RuntimeRequestId, ThreadId};
use kiln_protocol::orchestration::{
    AppThread, MessageDispatch, NativeRefStrength, ProviderRef, ProviderSessionStatus, Run,
    ThreadProjection,
};
use kiln_protocol::terminal_thread::ANSWER_REFUSED;
use kiln_providers::background::WakeNotice;
use kiln_providers::claude::hooks::{self, HookReader, Step, TurnState, Wanted};
use kiln_providers::events::{PrivateDetails, ProviderEvent};
use kiln_providers::provider::{HookEndpoint, ProviderInstance, RuntimeRequestResponse};
use kiln_store::NewEvent;
use rand::Rng as _;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::attached::Attached;
use super::conversations;
use super::held::{self, Asked, Held};
use super::launches::Launching;
use super::notices;
use super::reopen;
use super::watch::{Watch, last_rows};
use crate::effects::{self, BaselineSnapshot};
use crate::orchestrator::{EventMapper, Orchestrator};
use crate::sessions::session_record;
use crate::terminal::{AgentExit, AgentNews};

/// How long Kiln and a CLI wait for each other.
#[derive(Clone, Copy, Debug)]
pub struct TerminalWaits {
    /// The longest a CLI waits at the start of a turn for Kiln to record it.
    pub start: Duration,
    /// How long what a CLI asks can be answered from elsewhere.
    pub answer: Duration,
    /// How long a CLI has to stop a turn before the user is told that it did not.
    pub stop: Duration,
}

impl Default for TerminalWaits {
    fn default() -> Self {
        TerminalWaits {
            start: Duration::from_secs(8),
            // The longest Claude Code itself gives a hook that sets no limit of its own.
            answer: Duration::from_secs(600),
            stop: Duration::from_secs(10),
        }
    }
}

const PATH: &str = "/hooks";
/// The largest payload taken: a tool's whole input and response are in it.
const MAX_PAYLOAD: usize = 64 * 1024 * 1024;

/// The launches whose hooks are accepted. The orchestrator holds it.
#[derive(Default)]
pub(crate) struct Recordings {
    /// By the hash of each launch's token.
    launches: Mutex<HashMap<TokenHash, Arc<Launch>>>,
    /// Set once the server listens for hooks.
    endpoint: OnceLock<Endpoint>,
    /// One task for each CLI that runs, which ends once its exit is recorded.
    running: Mutex<JoinSet<()>>,
    /// The CLIs that run attached to their provider's server, which have no launch above.
    attached: Mutex<HashMap<ThreadId, Arc<Attached>>>,
    /// Each thread's latest launch.
    latest: Mutex<HashMap<ThreadId, Unfinished>>,
    /// Why the first start of a thread's CLI failed, until one succeeds.
    start_errors: Mutex<HashMap<ThreadId, String>>,
    /// See [`conversations::Reserved`].
    pub(super) reserved: conversations::Reserved,
    /// The launches being carried out for clients.
    pub(super) launching: Launching,
}

/// A launch whose [`LaunchGuard`] may still be held.
#[derive(Clone, Debug)]
pub(super) struct Unfinished(watch::Receiver<()>);

/// Held from the start of a CLI until all it did is recorded.
pub(super) struct LaunchGuard(#[expect(dead_code)] watch::Sender<()>);

impl Unfinished {
    fn finished(&self) -> bool {
        self.0.has_changed().is_err()
    }

    /// Waits until the CLI has ended and all it did is recorded.
    pub(super) async fn recorded(mut self) {
        while self.0.changed().await.is_ok() {}
    }
}

/// Where the server listens for hooks, and how long it takes over things.
#[derive(Clone)]
struct Endpoint {
    url: String,
    waits: TerminalWaits,
    /// The server's shutdown.
    stopping: watch::Receiver<bool>,
}

type TokenHash = [u8; 32];

pub(super) struct Launch {
    thread_id: ThreadId,
    reader: Mutex<HookReader>,
    work: mpsc::UnboundedSender<Work>,
    held: Held,
    /// The turns the user stopped elsewhere, by the reader's names for them. The [`Watch`] stops
    /// them.
    stops: mpsc::UnboundedSender<String>,
}

pub(super) enum Work {
    Steps(Steps),
    /// For the thread as a whole.
    Notice(String),
    /// Only the terminal still takes an answer to this request.
    Unanswerable {
        request_id: String,
        done: oneshot::Sender<()>,
    },
    /// The CLI goes on with this turn, although it was stopped `limit` ago.
    NotStopped {
        provider_turn_id: String,
        limit: Duration,
    },
    /// An answer given elsewhere was recorded, but did not reach the CLI.
    AnswerLost {
        request_id: String,
    },
    /// Kiln's own end interrupted this turn, which is recorded as over.
    CutShort {
        provider_turn_id: String,
    },
    /// Nothing more comes.
    Over,
}

pub(super) struct Steps {
    pub steps: Vec<Step>,
    /// When the CLI stops waiting for them.
    pub until: Instant,
    /// Told once they are carried out.
    pub done: Option<oneshot::Sender<()>>,
}

impl Recordings {
    pub(super) fn running(&self) -> MutexGuard<'_, JoinSet<()>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How the thread's first start went.
    pub(super) fn start_failed(&self, thread_id: &ThreadId, error: Option<String>) {
        let mut errors = self.start_errors.lock().unwrap_or_else(|e| e.into_inner());
        match error {
            Some(error) => errors.insert(thread_id.clone(), error),
            None => errors.remove(thread_id),
        };
    }

    pub(super) fn start_error(&self, thread_id: &ThreadId) -> Option<String> {
        let errors = self.start_errors.lock().unwrap_or_else(|e| e.into_inner());
        errors.get(thread_id).cloned()
    }

    /// The thread's CLI was started. Called with the thread locked.
    pub(super) fn launched(&self, thread_id: &ThreadId) -> LaunchGuard {
        self.start_failed(thread_id, None);
        self.reserve(thread_id)
    }

    /// Until this is dropped no CLI is started for the thread. Called with the thread locked.
    pub(super) fn reserve(&self, thread_id: &ThreadId) -> LaunchGuard {
        let (guard, launch) = watch::channel(());
        let mut latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        latest.retain(|_, launch| !launch.finished());
        latest.insert(thread_id.clone(), Unfinished(launch));
        LaunchGuard(guard)
    }

    /// A thread, other than `thread_id`, whose CLI is in this conversation.
    pub(super) fn others_in(&self, native_id: &str, thread_id: &ThreadId) -> Option<ThreadId> {
        let launches = self.launches.lock().unwrap_or_else(|e| e.into_inner());
        let mut others = launches.values().filter(|l| l.thread_id != *thread_id);
        let there = others.find(|launch| launch.reader().session() == Some(native_id))?;
        Some(there.thread_id.clone())
    }

    pub(super) fn unfinished(&self, thread_id: &ThreadId) -> Option<Unfinished> {
        let latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        latest
            .get(thread_id)
            .filter(|launch| !launch.finished())
            .cloned()
    }

    /// The thread's CLI runs attached, or no longer does.
    pub(super) fn attached(&self, thread_id: &ThreadId, cli: Option<Arc<Attached>>) {
        let mut attached = self.attached.lock().unwrap_or_else(|e| e.into_inner());
        match cli {
            Some(cli) => attached.insert(thread_id.clone(), cli),
            None => attached.remove(thread_id),
        };
    }

    /// The attached CLI that waits for the answer to this request.
    fn waiting(&self, request_id: &str) -> Option<Arc<Attached>> {
        let attached = self.attached.lock().unwrap_or_else(|e| e.into_inner());
        let mut attached = attached.values();
        attached.find(|cli| cli.waits_for(request_id)).cloned()
    }

    pub(super) fn waits(&self) -> TerminalWaits {
        let endpoint = self.endpoint.get();
        endpoint.map(|endpoint| endpoint.waits).unwrap_or_default()
    }

    /// Whether the server is shutting down.
    pub(super) fn stopping(&self) -> bool {
        self.until_stopping().is_some_and(|stop| *stop.borrow())
    }

    pub(super) fn until_stopping(&self) -> Option<watch::Receiver<bool>> {
        Some(self.endpoint.get()?.stopping.clone())
    }

    fn of_token(&self, headers: &HeaderMap) -> Option<Arc<Launch>> {
        let given = headers.get(header::AUTHORIZATION)?.as_bytes();
        let launches = self.launches.lock().unwrap_or_else(|e| e.into_inner());
        launches.get(&hash(given)).cloned()
    }

    /// The launch whose CLI still waits for the answer to this request.
    fn holding(&self, request_id: &str) -> Option<Arc<Launch>> {
        let launches = self.launches.lock().unwrap_or_else(|e| e.into_inner());
        let mut launches = launches.values();
        launches.find(|launch| launch.held.has(request_id)).cloned()
    }

    /// Whether an answer to a request of a Terminal thread would reach its CLI.
    pub(crate) fn takes_answer(&self, request_id: &RuntimeRequestId) -> bool {
        let request_id = request_id.as_str();
        self.holding(request_id).is_some() || self.waiting(request_id).is_some()
    }

    /// An answer from elsewhere is about to be recorded: the terminal's no longer counts, where
    /// Kiln has a say in that. `false`: the terminal's came first.
    pub(crate) fn claim_answer(&self, request_id: &RuntimeRequestId) -> bool {
        let request_id = request_id.as_str();
        match self.waiting(request_id) {
            Some(cli) => cli.claim(request_id),
            None => self.holding(request_id).is_some(),
        }
    }

    /// The answer of [`Self::claim_answer`] was not recorded after all.
    pub(crate) fn release_answer(&self, request_id: &RuntimeRequestId) {
        if let Some(cli) = self.waiting(request_id.as_str()) {
            cli.release(request_id.as_str());
        }
    }

    /// Gives the CLI an answer. `false`: it no longer waits for one ([`answer_lost`]).
    pub(crate) fn answer(&self, response: RuntimeRequestResponse) -> bool {
        if let Some(cli) = self.waiting(&response.request_id) {
            cli.answer(response);
            return true;
        }
        let launch = self.holding(&response.request_id);
        launch.is_some_and(|launch| launch.held.answer(response))
    }

    pub(crate) fn private_details(&self, request_id: &RuntimeRequestId) -> Option<PrivateDetails> {
        let request_id = request_id.as_str();
        if let Some(cli) = self.waiting(request_id) {
            return cli.private_details(request_id);
        }
        self.holding(request_id)?.held.private_details(request_id)
    }

    /// Has the thread's CLI stop the turn. The turn ends when the CLI says so.
    pub(crate) fn stop(&self, thread_id: &ThreadId, provider_turn_id: &str) {
        let attached = self.attached.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cli) = attached.get(thread_id) {
            cli.clone().stop(provider_turn_id.to_owned());
            return;
        }
        drop(attached);
        let launches = self.launches.lock().unwrap_or_else(|e| e.into_inner());
        // One without a CLI has nothing to stop: its end closes what it left open.
        for launch in launches.values().filter(|l| l.thread_id == *thread_id) {
            let _ = launch.stops.send(provider_turn_id.to_owned());
        }
    }

    fn revoke(&self, token: &TokenHash) {
        let mut launches = self.launches.lock().unwrap_or_else(|e| e.into_inner());
        launches.remove(token);
    }
}

/// An answer given elsewhere was recorded, but the request had been answered in the terminal, or
/// its turn was over, before the CLI got it. Takes it back, and says so.
pub(crate) async fn answer_lost(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
    request_id: &str,
) {
    let inputs = [
        ProviderInput::RuntimeRequestAnswerLost {
            request_id: request_id.into(),
        },
        ProviderInput::ThreadNotice {
            id: format!("cli-answer-lost:{request_id}").into(),
            message: notices::ANSWER_LOST.into(),
        },
    ];
    for input in inputs {
        if let Err(error) = orchestrator.ingest(thread_id, input).await {
            tracing::warn!(%thread_id, %error, "an answer shows as given although the CLI never got it");
        }
    }
}

fn hash(authorization: &[u8]) -> TokenHash {
    Sha256::digest(authorization).into()
}

impl Launch {
    fn reader(&self) -> MutexGuard<'_, HookReader> {
        self.reader.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn thread_id(&self) -> &ThreadId {
        &self.thread_id
    }

    pub(super) fn held(&self) -> &Held {
        &self.held
    }

    /// Queues that only the terminal still takes an answer to a request. Tells once it is recorded.
    pub(super) fn unanswerable(&self, request_id: String) -> oneshot::Receiver<()> {
        self.reader().let_go(&request_id);
        let (done, recorded) = oneshot::channel();
        let _ = self.work.send(Work::Unanswerable { request_id, done });
        recorded
    }

    pub(super) fn wanted(&self) -> Wanted {
        self.reader().wanted()
    }

    /// See [`HookReader::state_of`].
    pub(super) fn state_of(&self, provider_turn_id: &str) -> TurnState {
        self.reader().state_of(provider_turn_id)
    }

    /// Queues that the user is to be told that the turn goes on.
    pub(super) fn not_stopped(&self, provider_turn_id: String, limit: Duration) {
        // Not between a step being read and queued.
        let _reader = self.reader();
        let _ = self.work.send(Work::NotStopped {
            provider_turn_id,
            limit,
        });
    }

    /// Someone is at the terminal, who can't see what a subagent asks while its hook is kept.
    pub(super) fn typed(&self) {
        self.held.typed.notify_waiters();
    }

    /// See [`HookReader::title`].
    pub(super) fn title(&self, title: &str) -> bool {
        let mut may_be_over = false;
        self.observe(|reader| {
            let steps;
            (steps, may_be_over) = reader.title(title);
            steps
        });
        may_be_over
    }

    /// Queues what `read` finds in something other than a hook, which nobody waits for.
    pub(super) fn observe(&self, read: impl FnOnce(&mut HookReader) -> Vec<Step>) {
        self.report(Duration::ZERO, read);
    }

    /// Queues what `read` finds, in the order hooks are read. Returns what the CLI should wait for.
    fn report(
        &self,
        hold: Duration,
        read: impl FnOnce(&mut HookReader) -> Vec<Step>,
    ) -> Option<WaitFor> {
        // Held over the send as well: what is read first is recorded first.
        let mut reader = self.reader();
        let steps = read(&mut reader);
        self.held.keep(|request_id| reader.awaits(request_id));
        if steps.is_empty() {
            return None;
        }
        // Before the request shows, so that it never shows as answerable while it is not.
        let mut requests = steps.iter().filter_map(Step::request);
        let asked = requests.next().map(|request| self.held.hold(request));
        let starts = steps
            .iter()
            .any(|step| matches!(step, Step::PrepareTurn | Step::StartTurn { .. }));
        let (done, wait) = oneshot::channel();
        let _ = self.work.send(Work::Steps(Steps {
            steps,
            until: Instant::now() + hold,
            done: starts.then_some(done),
        }));
        let start = starts.then_some(WaitFor::Start(wait));
        asked.map(WaitFor::Answer).or(start)
    }
}

/// What a hook is kept waiting for.
enum WaitFor {
    /// The start of a turn, to be recorded.
    Start(oneshot::Receiver<()>),
    Answer(Asked),
}

/// Listens for hooks until the server stops.
pub(crate) async fn serve(
    orchestrator: &Orchestrator,
    waits: TerminalWaits,
    mut stopping: watch::Receiver<bool>,
) -> std::io::Result<tokio::task::JoinHandle<()>> {
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let url = format!("http://{}{PATH}", listener.local_addr()?);
    let endpoint = Endpoint {
        url,
        waits,
        stopping: stopping.clone(),
    };
    let _ = orchestrator.inner.recordings.endpoint.set(endpoint.clone());
    let router = Router::new().route(PATH, post(hook)).with_state(Hooks {
        orchestrator: orchestrator.clone(),
        endpoint,
        stopping: stopping.clone(),
    });
    Ok(tokio::spawn(async move {
        let stop = async move {
            let _ = stopping.wait_for(|stop| *stop).await;
        };
        if let Err(error) = axum::serve(listener, router)
            .with_graceful_shutdown(stop)
            .await
        {
            tracing::error!(%error, "no longer listening for the hooks of Terminal threads");
        }
    }))
}

#[derive(Clone)]
struct Hooks {
    orchestrator: Orchestrator,
    endpoint: Endpoint,
    stopping: watch::Receiver<bool>,
}

/// Takes one hook. The answer has no body unless it decides something, as Claude shows one to the
/// user.
async fn hook(State(hooks): State<Hooks>, headers: HeaderMap, body: Body) -> Response {
    let Some(launch) = hooks.orchestrator.inner.recordings.of_token(&headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Ok(body) = axum::body::to_bytes(body, MAX_PAYLOAD).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let waits = hooks.endpoint.waits;
    // Read before later hooks need the prompt's attribution or the model of the last reply.
    // Sampling before a candidate also marks any rows already present as older submissions.
    let stops = payload["hook_event_name"] == "Stop";
    let submits_prompt = payload["hook_event_name"] == "UserPromptSubmit";
    let lines = if (stops || launch.reader().wants_prompt_evidence(&payload))
        && let Some(path) = payload["transcript_path"].as_str()
    {
        last_rows(path.into()).await
    } else {
        None
    };
    let sampled = lines.as_ref().is_some_and(|sample| sample.complete);
    let lines = lines
        .as_ref()
        .map(|sample| sample.lines.as_slice())
        .unwrap_or_default();
    match launch.report(waits.start, |reader| {
        let mut steps = if stops {
            reader.transcript(lines)
        } else {
            reader.prompt_evidence(lines)
        };
        steps.extend(reader.read(&payload));
        if submits_prompt {
            reader.prompt_acknowledgement_due(waits.start, sampled);
        }
        steps
    }) {
        Some(WaitFor::Start(recorded)) => {
            if tokio::time::timeout(waits.start, recorded).await.is_err() {
                tracing::warn!("a Terminal thread's turn goes on before its start is recorded");
            }
        }
        Some(WaitFor::Answer(asked)) => {
            let (orchestrator, stopping) = (&hooks.orchestrator, hooks.stopping);
            let of_subagent = payload["agent_id"].is_string();
            let answer = held::wait(
                orchestrator,
                launch.clone(),
                asked,
                of_subagent,
                waits.answer,
                stopping,
            )
            .await;
            if let Some(response) = answer {
                return axum::Json(hooks::answer(&payload, &response)).into_response();
            }
        }
        None => {}
    }
    if submits_prompt {
        launch
            .reader()
            .prompt_acknowledgement_due(Duration::ZERO, false);
    }
    StatusCode::NO_CONTENT.into_response()
}

/// The launch's hooks are accepted for as long as this lives.
struct Accepted {
    orchestrator: Orchestrator,
    token: TokenHash,
}

/// One launch being recorded. Dropping it refuses the launch's hooks from then on.
pub(super) struct Recording {
    accepted: Accepted,
    launch: Arc<Launch>,
    /// For the [`Watch`].
    stops: Option<mpsc::UnboundedReceiver<String>>,
    waits: TerminalWaits,
    /// The [`Watch`], ended with this.
    watch: JoinSet<()>,
    recorder: tokio::task::JoinHandle<()>,
}

/// Prepares to record a launch of the thread's CLI in `cwd`, in its conversation `native_session`.
pub(super) fn begin(
    orchestrator: &Orchestrator,
    thread: &AppThread,
    driver: &str,
    instance: Arc<dyn ProviderInstance>,
    cwd: PathBuf,
    native_session: &str,
) -> Result<(Recording, HookEndpoint), String> {
    let recordings = &orchestrator.inner.recordings;
    let Endpoint {
        url,
        waits,
        stopping: _,
    } = recordings
        .endpoint
        .get()
        .cloned()
        .ok_or("Kiln is not listening for the CLI's hooks yet.")?;
    let secret: [u8; 32] = rand::rng().random();
    let secret: String = secret.iter().map(|byte| format!("{byte:02x}")).collect();
    let authorization_header = format!("Bearer {secret}");
    let token = hash(authorization_header.as_bytes());
    let (work, queue) = mpsc::unbounded_channel();
    let (stops, stopped) = mpsc::unbounded_channel();
    let launch = Arc::new(Launch {
        thread_id: thread.id.clone(),
        held: Held::default(),
        stops,
        reader: Mutex::new(HookReader::new(
            chrono::Utc::now(),
            native_session.to_owned(),
        )),
        work,
    });
    let recorder = Recorder::new(orchestrator, thread, driver, instance, cwd);
    recordings
        .launches
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(token, launch.clone());
    let recording = Recording {
        accepted: Accepted {
            orchestrator: orchestrator.clone(),
            token,
        },
        launch,
        stops: Some(stopped),
        waits,
        watch: JoinSet::new(),
        recorder: tokio::spawn(recorder.run(queue)),
    };
    let endpoint = HookEndpoint {
        url,
        authorization_header,
        hold: waits.start,
        answer_hold: waits.answer,
    };
    Ok((recording, endpoint))
}

impl Recording {
    /// Follows the CLI that runs now by what its terminal tells of and the transcript of the
    /// session it was started with, or whichever its hooks name.
    pub(super) fn watch(
        &mut self,
        news: mpsc::UnboundedReceiver<AgentNews>,
        instance_id: String,
        session_id: String,
        sessions: PathBuf,
    ) {
        let Some(stops) = self.stops.take() else {
            return;
        };
        let watch = Watch {
            orchestrator: self.accepted.orchestrator.clone(),
            launch: self.launch.clone(),
            news,
            stops,
            instance_id,
            session_id,
            sessions,
            stop_limit: self.waits.stop,
        };
        self.watch.spawn(watch.run());
    }

    /// The CLI is gone: ends what it left open, and returns once that is stored. `stopping`: so
    /// is Kiln.
    pub(super) async fn finish(self, exit: AgentExit, stopping: bool) {
        let ordinary = matches!(
            exit,
            AgentExit::Stopped | AgentExit::Exited { code: 0, signal: 0 }
        );
        let Recording {
            accepted,
            launch,
            stops: _,
            waits: _,
            mut watch,
            recorder,
        } = self;
        drop(accepted);
        watch.shutdown().await;
        let mut open = None;
        launch.observe(|reader| {
            let steps = reader.exited(!ordinary && !stopping);
            open = steps.iter().find_map(ended_turn);
            steps
        });
        if stopping && let Some(provider_turn_id) = open {
            let _ = launch.work.send(Work::CutShort { provider_turn_id });
        }
        launch.held.keep(|_| false);
        // The queue then has no more senders, so the recorder ends once it is empty.
        drop(launch);
        let _ = recorder.await;
    }
}

impl Drop for Accepted {
    fn drop(&mut self) {
        self.orchestrator.inner.recordings.revoke(&self.token);
    }
}

/// The turn that `step` ends.
fn ended_turn(step: &Step) -> Option<String> {
    match step {
        Step::Event(event) => match &**event {
            ProviderEvent::TurnTerminal(end) => Some(end.provider_turn_id.clone()),
            _ => None,
        },
        _ => None,
    }
}

/// Carries out one launch's steps, one after another.
pub(super) struct Recorder {
    orchestrator: Orchestrator,
    thread_id: ThreadId,
    instance_id: String,
    driver: String,
    instance: Arc<dyn ProviderInstance>,
    cwd: PathBuf,
    mapper: EventMapper,
    baseline: Option<BaselineSnapshot>,
    /// The CLI is in a conversation of another thread.
    elsewhere: bool,
    /// The CLI was closed because its conversation is in use elsewhere.
    closed: bool,
    /// The hooks the CLI then still waits on: it must not go on with them.
    unanswered: Vec<oneshot::Sender<()>>,
}

impl Recorder {
    pub(super) fn new(
        orchestrator: &Orchestrator,
        thread: &AppThread,
        driver: &str,
        instance: Arc<dyn ProviderInstance>,
        cwd: PathBuf,
    ) -> Self {
        let session_id =
            Orchestrator::provider_session_id(&thread.id, thread.provider_instance_id.as_str());
        Recorder {
            orchestrator: orchestrator.clone(),
            thread_id: thread.id.clone(),
            instance_id: thread.provider_instance_id.to_string(),
            driver: driver.to_owned(),
            instance,
            cwd,
            mapper: EventMapper::new(thread.id.clone(), driver.into(), session_id),
            baseline: None,
            elsewhere: false,
            closed: false,
            unanswered: Vec::new(),
        }
    }

    pub(super) async fn run(mut self, mut queue: mpsc::UnboundedReceiver<Work>) {
        while let Some(work) = queue.recv().await {
            let work = match work {
                Work::Steps(work) => work,
                Work::Over => break,
                Work::Notice(message) => {
                    if let Err(error) = self.notice(&message).await {
                        tracing::warn!(thread_id = %self.thread_id, %error, "a notice was not recorded");
                    }
                    continue;
                }
                Work::Unanswerable { request_id, done } => {
                    let input = ProviderInput::RuntimeRequestUnanswerable {
                        request_id: request_id.into(),
                        reason: ANSWER_REFUSED.into(),
                    };
                    if let Err(error) = self.ingest(input).await {
                        tracing::warn!(thread_id = %self.thread_id, %error, "a request may show as answerable although it is not");
                    }
                    let _ = done.send(());
                    continue;
                }
                Work::NotStopped {
                    provider_turn_id,
                    limit,
                } => {
                    if let Err(error) = self.not_stopped(&provider_turn_id, limit).await {
                        tracing::warn!(thread_id = %self.thread_id, %error, "a stop that failed was not recorded");
                    }
                    continue;
                }
                Work::AnswerLost { request_id } => {
                    answer_lost(&self.orchestrator, &self.thread_id, &request_id).await;
                    continue;
                }
                Work::CutShort { provider_turn_id } => {
                    if let Some(run) = self.mapper.run_of(&provider_turn_id) {
                        reopen::cut_short(&self.orchestrator, &self.thread_id, &run).await;
                    }
                    continue;
                }
            };
            for step in work.steps {
                if let Err(error) = self.carry_out(step, work.until).await {
                    tracing::warn!(thread_id = %self.thread_id, %error, "a hook was not recorded");
                }
            }
            match work.done {
                Some(done) if self.closed => self.unanswered.push(done),
                Some(done) => drop(done.send(())),
                None => {}
            }
        }
        self.session_is(ProviderSessionStatus::Stopped).await;
    }

    async fn carry_out(&mut self, step: Step, until: Instant) -> Result<(), String> {
        match step {
            Step::PrepareTurn => {
                self.baseline = Some(BaselineSnapshot::Missing);
                self.baseline = Some(self.prepare_baseline(until).await?);
                Ok(())
            }
            Step::StartTurn {
                provider_turn_id,
                native_thread_id,
                prompt,
                wake,
            } => {
                let baseline = self.baseline.take();
                let by_user = wake.is_none();
                let typed = self.typed(&prompt, None, wake).await;
                if by_user && typed.is_err() {
                    self.first_message_taken().await;
                }
                let run = typed?;
                self.mapper.register_turn(&provider_turn_id, run.id.clone());
                let started = self
                    .turn_started(&run, provider_turn_id, native_thread_id, until, baseline)
                    .await;
                if let Err(error) = &started {
                    // Nothing would ever end a run that did not start.
                    let _ = self
                        .orchestrator
                        .fail_run(&self.thread_id, run.id, error)
                        .await;
                }
                started
            }
            Step::Steer {
                provider_turn_id,
                text,
            } => {
                let run = self.mapper.run_of(&provider_turn_id);
                let run = run.ok_or("the turn it joins was not recorded")?;
                self.typed(&text, Some(run), None).await.map(drop)
            }
            Step::RequestOver {
                request_id,
                answered,
            } => {
                let request_id = request_id.into();
                self.ingest(if answered {
                    ProviderInput::RuntimeRequestAnswered { request_id }
                } else {
                    ProviderInput::RuntimeRequestCancelled { request_id }
                })
                .await
            }
            Step::NotReporting => self.notice(notices::NOT_REPORTING).await,
            Step::SessionChanged {
                native_thread_id,
                why,
            } => {
                // First, as it is what a later launch resumes. Until it is known to be the
                // thread's, it is not.
                self.elsewhere = true;
                let id = native_thread_id.clone();
                let (ours, notice) = conversations::claim(
                    &self.orchestrator,
                    &self.thread_id,
                    &self.driver,
                    native_thread_id,
                    why,
                )
                .await?;
                self.elsewhere = !ours;
                let user = conversations::in_use(&self.orchestrator, &self.thread_id, &id).await;
                let Some(user) = user else {
                    return self.notice(&notice).await;
                };
                self.closed = true;
                let terminals = &self.orchestrator.inner.terminals;
                terminals.stop_agent(self.thread_id.as_str());
                self.notice(&notices::in_use(&self.driver, &user)).await
            }
            Step::Event(event) => {
                let ended = match &*event {
                    ProviderEvent::TurnTerminal(end) => self
                        .mapper
                        .run_of(&end.provider_turn_id)
                        .map(|run| (end.provider_turn_id.clone(), run)),
                    _ => None,
                };
                let now = self.orchestrator.now();
                if let ProviderEvent::UsageLimitsUpdated { windows } = &*event {
                    self.orchestrator.inner.providers.record_usage(
                        &self.instance_id,
                        windows,
                        &now.to_string(),
                    );
                }
                let (target, inputs) = self.mapper.map_routed(*event, now);
                for input in inputs {
                    let ingested = self.orchestrator.ingest(&target, input).await;
                    ingested.map_err(|error| error.to_string())?;
                }
                if let Some((turn, run)) = ended {
                    // Claude may carry on with it (see `HookReader`): that is shown there too.
                    if !self.instance.cli_attaches() {
                        self.mapper.register_turn(&turn, run);
                    }
                    self.session_is(ProviderSessionStatus::Ready).await;
                }
                Ok(())
            }
        }
    }

    /// The CLI goes on with a prompt that could not be recorded, so it is not given the thread's
    /// first message again. Recording the prompt says so otherwise.
    async fn first_message_taken(&self) {
        let id = self.thread_id.clone();
        let stored = self
            .orchestrator
            .blocking(move |store| store.first_message_taken(&id));
        if let Err(error) = stored.await {
            tracing::warn!(thread_id = %self.thread_id, %error, "the CLI may be given its first message again");
        }
    }

    /// Warns about the thread as a whole.
    async fn notice(&self, message: &str) -> Result<(), String> {
        self.ingest(ProviderInput::ThreadNotice {
            id: format!("cli-notice:{}", uuid::Uuid::new_v4()).into(),
            message: message.into(),
        })
        .await
    }

    async fn not_stopped(&self, provider_turn_id: &str, limit: Duration) -> Result<(), String> {
        let Some(run_id) = self.mapper.run_of(provider_turn_id) else {
            return Ok(());
        };
        self.ingest(ProviderInput::StopUnanswered {
            run_id,
            notice_id: format!("cli-not-stopped:{}", uuid::Uuid::new_v4()).into(),
            message: notices::not_stopped(&self.driver, limit),
        })
        .await
    }

    async fn ingest(&self, input: ProviderInput) -> Result<(), String> {
        self.orchestrator
            .ingest(&self.thread_id, input)
            .await
            .map_err(|error| error.to_string())
    }

    async fn projection(&self) -> Result<ThreadProjection, String> {
        self.orchestrator
            .projection(&self.thread_id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "the thread is gone".into())
    }

    /// Records what the user typed, as a new run or as part of `joins`, and returns the run. With
    /// `wake` nobody typed it: background work reported back, and Claude went on by itself.
    async fn typed(
        &self,
        prompt: &str,
        joins: Option<RunId>,
        wake: Option<WakeNotice>,
    ) -> Result<Run, String> {
        let by = if wake.is_some() { "agent" } else { "user" };
        let message_id = format!("message:terminal:{}", uuid::Uuid::new_v4());
        let mode = match &joins {
            Some(run) => json!({"type": "steer_active", "targetRunId": run}),
            None => {
                self.previous_run_over().await?;
                json!({"type": "start_immediately"})
            }
        };
        let mut message = json!({
            "commandId": format!("terminal-prompt:{message_id}"),
            "threadId": self.thread_id,
            "messageId": message_id,
            "text": prompt,
            "attachments": [],
            "titleSeed": effects::title_from(prompt),
            "dispatchMode": mode,
            "createdBy": by,
            "creationSource": "provider",
        });
        if let Some(notice) = wake {
            message["notification"] = json!(notice);
        }
        let message: MessageDispatch =
            serde_json::from_value(message).map_err(|error| error.to_string())?;
        self.ingest(ProviderInput::PromptTyped(Box::new(message)))
            .await?;
        self.projection()
            .await?
            .runs
            .into_iter()
            .find(|run| match &joins {
                Some(joined) => run.id == *joined,
                None => run.user_message_id.as_str() == message_id,
            })
            .ok_or_else(|| "the prompt's run is missing".into())
    }

    /// Waits until the run before has its checkpoint, which is what the next one's changes are
    /// compared with. One always lands, if only to say that it could not be taken.
    async fn previous_run_over(&self) -> Result<(), String> {
        // Subscribed first, so that nothing is missed between looking and waiting.
        let mut events = self.orchestrator.subscribe();
        while kiln_domain::blocking_run(&self.projection().await?).is_some() {
            loop {
                match events.recv().await {
                    Ok(batch) if batch.iter().any(|logged| self.is_about(&logged.event)) => break,
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => break,
                    Err(broadcast::error::RecvError::Closed) => return Err("stopping".into()),
                }
            }
        }
        Ok(())
    }

    fn is_about(&self, event: &NewEvent) -> bool {
        matches!(event, NewEvent::Thread(event) if event.thread_id == self.thread_id)
    }

    async fn prepare_baseline(&self, until: Instant) -> Result<BaselineSnapshot, String> {
        let capture = async {
            self.previous_run_over().await?;
            let projection = self.projection().await?;
            let ordinal = projection
                .runs
                .iter()
                .map(|run| run.ordinal)
                .max()
                .unwrap_or(0);
            if effects::baseline_ready(&projection, ordinal) {
                return Ok(BaselineSnapshot::Missing);
            }
            match kiln_git::checkpoint::snapshot_checkpoint(&self.cwd, "t3 checkpoint baseline")
                .await
            {
                Ok(commit) => Ok(BaselineSnapshot::Captured(commit)),
                Err(error) => {
                    tracing::debug!(%error, "no baseline checkpoint");
                    Ok(BaselineSnapshot::Missing)
                }
            }
        };
        match tokio::time::timeout_at(until, capture).await {
            Ok(snapshot) => snapshot,
            Err(_) => Ok(BaselineSnapshot::Missing),
        }
    }

    async fn turn_started(
        &mut self,
        run: &Run,
        provider_turn_id: String,
        native_thread_id: String,
        until: Instant,
        baseline: Option<BaselineSnapshot>,
    ) -> Result<(), String> {
        // Once the CLI goes on, the folder is no longer as the turn found it.
        let left = until.saturating_duration_since(Instant::now());
        effects::capture_baseline(
            &self.orchestrator,
            &self.projection().await?,
            run,
            left,
            baseline,
        )
        .await;
        let session = session_record(
            self.instance.as_ref(),
            &self.driver,
            &Orchestrator::provider_session_id(&self.thread_id, run.provider_instance_id.as_str()),
            run.provider_instance_id.as_str(),
            &self.cwd,
            &run.model_selection.model,
            ProviderSessionStatus::Running,
            self.orchestrator.now(),
        );
        if let Some(session) = &session {
            self.mapper.set_session(session.clone());
        }
        self.ingest(ProviderInput::TurnStarted(TurnStarted {
            run_id: run.id.clone(),
            provider_turn_id: provider_turn_id.into(),
            native_turn_ref: None,
            // What names a conversation holds it.
            native_thread_ref: (!self.elsewhere).then(|| ProviderRef {
                driver: self.driver.as_str().into(),
                native_id: Some(native_thread_id),
                strength: NativeRefStrength::Strong,
                fingerprint: None,
                ordinal: None,
            }),
            provider_session: session,
        }))
        .await
    }

    /// Records the session's status, once a turn has put it in the thread.
    async fn session_is(&mut self, status: ProviderSessionStatus) {
        let now = self.orchestrator.now();
        if let Some(input) = self.mapper.session_is(status, None, now)
            && let Err(error) = self.ingest(input).await
        {
            tracing::debug!(thread_id = %self.thread_id, %error, "session status not recorded");
        }
    }
}
