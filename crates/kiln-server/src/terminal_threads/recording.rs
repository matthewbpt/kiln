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
//! baseline checkpoint is taken, for [`crate::ServerOptions::terminal_hook_hold`] at most.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::post;
use kiln_domain::{ProviderInput, TurnStarted};
use kiln_protocol::ids::{RunId, ThreadId};
use kiln_protocol::orchestration::{
    AppThread, MessageDispatch, NativeRefStrength, ProviderRef, ProviderSessionStatus,
    ResponseCapability, Run, ThreadProjection, TurnItemBody,
};
use kiln_protocol::terminal_thread::ANSWER_REFUSED;
use kiln_providers::background::WakeNotice;
use kiln_providers::claude::hooks::{HookReader, SessionChange, Step, TurnState, Wanted};
use kiln_providers::events::ProviderEvent;
use kiln_providers::provider::{HookEndpoint, ProviderInstance};
use kiln_store::NewEvent;
use rand::Rng as _;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::reopen;
use super::watch::Watch;
use crate::effects;
use crate::orchestrator::{EventMapper, Orchestrator};
use crate::sessions::session_record;
use crate::terminal::AgentExit;

/// Shown when the CLI is used but no hook arrives.
const NOT_REPORTING: &str = "Kiln can't follow this thread: Claude Code is running, but its hooks \
don't reach Kiln. The CLI works as usual, but its prompts, replies, status and changes aren't \
recorded here. A setting may turn hooks off, such as disableAllHooks, allowManagedHooksOnly or \
allowedHttpHookUrls, or --bare in the provider's launch arguments.";

/// Shown when the CLI goes on in another conversation.
const CLEARED: &str = "The conversation was cleared in Claude Code (/clear). This thread goes on \
with the new one: Claude no longer knows what is above.";
const RESUMED: &str = "Another conversation was opened in Claude Code (/resume). This thread goes on \
with that one, which may not include what is above. Turns it had elsewhere aren't shown here.";
const MOVED: &str =
    "Claude Code went on in another conversation. This thread goes on with that one.";

/// Shown when the CLI goes on with a turn that was stopped from elsewhere.
fn not_stopped(limit: Duration) -> String {
    format!(
        "Claude Code did not stop within {} seconds, and the turn goes on. Open this thread's \
         terminal to stop it there with Esc.",
        limit.as_secs()
    )
}

/// The longest a hook that begins a turn is kept waiting, by default.
pub(crate) const HOLD: Duration = Duration::from_secs(8);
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
    /// Each thread's latest launch.
    latest: Mutex<HashMap<ThreadId, Unfinished>>,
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
    hold: Duration,
    stop_limit: Duration,
    /// The server's shutdown.
    stopping: watch::Receiver<bool>,
}

type TokenHash = [u8; 32];

pub(super) struct Launch {
    thread_id: ThreadId,
    reader: Mutex<HookReader>,
    work: mpsc::UnboundedSender<Work>,
    /// The turns the user stopped elsewhere, by the reader's names for them. The [`Watch`] stops
    /// them.
    stops: mpsc::UnboundedSender<String>,
}

enum Work {
    Steps(Steps),
    /// The CLI goes on with this turn, although it was stopped `limit` ago.
    NotStopped {
        provider_turn_id: String,
        limit: Duration,
    },
    /// Kiln's own end interrupted this turn, which is recorded as over.
    CutShort {
        provider_turn_id: String,
    },
}

struct Steps {
    steps: Vec<Step>,
    /// When the CLI stops waiting for them.
    until: Instant,
    /// Told once they are carried out.
    done: Option<oneshot::Sender<()>>,
}

impl Recordings {
    pub(super) fn running(&self) -> MutexGuard<'_, JoinSet<()>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The thread's CLI was started. Called with the thread locked.
    pub(super) fn launched(&self, thread_id: &ThreadId) -> LaunchGuard {
        let (guard, launch) = watch::channel(());
        let mut latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        latest.retain(|_, launch| !launch.finished());
        latest.insert(thread_id.clone(), Unfinished(launch));
        LaunchGuard(guard)
    }

    pub(super) fn unfinished(&self, thread_id: &ThreadId) -> Option<Unfinished> {
        let latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        latest
            .get(thread_id)
            .filter(|launch| !launch.finished())
            .cloned()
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

    /// Has the thread's CLI stop the turn. The turn ends when the CLI says so.
    pub(crate) fn stop(&self, thread_id: &ThreadId, provider_turn_id: &str) {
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

    /// Queues what `read` finds, in the order hooks are read. Returns when to go on, if the CLI
    /// should wait for it.
    fn report(
        &self,
        hold: Duration,
        read: impl FnOnce(&mut HookReader) -> Vec<Step>,
    ) -> Option<oneshot::Receiver<()>> {
        // Held over the send as well: what is read first is recorded first.
        let mut reader = self.reader();
        let steps = read(&mut reader);
        if steps.is_empty() {
            return None;
        }
        let starts = steps
            .iter()
            .any(|step| matches!(step, Step::StartTurn { .. }));
        let (done, wait) = oneshot::channel();
        let _ = self.work.send(Work::Steps(Steps {
            steps,
            until: Instant::now() + hold,
            done: starts.then_some(done),
        }));
        starts.then_some(wait)
    }
}

/// Listens for hooks until the server stops.
pub(crate) async fn serve(
    orchestrator: &Orchestrator,
    hold: Duration,
    stop_limit: Duration,
    mut stopping: watch::Receiver<bool>,
) -> std::io::Result<tokio::task::JoinHandle<()>> {
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let url = format!("http://{}{PATH}", listener.local_addr()?);
    let _ = orchestrator.inner.recordings.endpoint.set(Endpoint {
        url,
        hold,
        stop_limit,
        stopping: stopping.clone(),
    });
    let router = Router::new()
        .route(PATH, post(hook))
        .with_state((orchestrator.clone(), hold));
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

/// Takes one hook. The answer has no body, as Claude shows one to the user.
async fn hook(
    State((orchestrator, hold)): State<(Orchestrator, Duration)>,
    headers: HeaderMap,
    body: Body,
) -> StatusCode {
    let Some(launch) = orchestrator.inner.recordings.of_token(&headers) else {
        return StatusCode::UNAUTHORIZED;
    };
    let Ok(body) = axum::body::to_bytes(body, MAX_PAYLOAD).await else {
        return StatusCode::PAYLOAD_TOO_LARGE;
    };
    let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
        return StatusCode::BAD_REQUEST;
    };
    if let Some(done) = launch.report(hold, |reader| reader.read(&payload))
        && tokio::time::timeout(hold, done).await.is_err()
    {
        tracing::warn!("a Terminal thread's turn goes on before its start is recorded");
    }
    StatusCode::NO_CONTENT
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
    stop_limit: Duration,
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
        hold,
        stop_limit,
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
        stops,
        reader: Mutex::new(HookReader::new(
            chrono::Utc::now(),
            native_session.to_owned(),
        )),
        work,
    });
    let session_id =
        Orchestrator::provider_session_id(&thread.id, thread.provider_instance_id.as_str());
    let recorder = Recorder {
        orchestrator: orchestrator.clone(),
        thread_id: thread.id.clone(),
        driver: driver.to_owned(),
        instance,
        cwd,
        mapper: EventMapper::new(thread.id.clone(), driver.into(), session_id),
    };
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
        stop_limit,
        watch: JoinSet::new(),
        recorder: tokio::spawn(recorder.run(queue)),
    };
    let endpoint = HookEndpoint {
        url,
        authorization_header,
        hold,
    };
    Ok((recording, endpoint))
}

impl Recording {
    /// Follows the CLI that runs now by the titles of its terminal and the transcript of the
    /// session it was started with, or whichever its hooks name.
    pub(super) fn watch(
        &mut self,
        titles: mpsc::UnboundedReceiver<String>,
        instance_id: String,
        session_id: String,
    ) {
        let Some(stops) = self.stops.take() else {
            return;
        };
        let watch = Watch {
            orchestrator: self.accepted.orchestrator.clone(),
            launch: self.launch.clone(),
            titles,
            stops,
            instance_id,
            session_id,
            stop_limit: self.stop_limit,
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
            stop_limit: _,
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

/// The CLI's prompt is what waits for the answer to a request, so nothing else can give one. The
/// reason is in the approval as well: T3's clients say why with a text of their own.
fn answer_in_terminal(input: &mut ProviderInput) {
    if let ProviderInput::RuntimeRequestOpened { request, body, .. } = input {
        request.response_capability = ResponseCapability::NotResumable {
            reason: ANSWER_REFUSED.into(),
        };
        if let TurnItemBody::ApprovalRequest(asked) = body {
            asked.reason = Some(ANSWER_REFUSED.into());
        }
    }
}

/// Carries out one launch's steps, one after another.
struct Recorder {
    orchestrator: Orchestrator,
    thread_id: ThreadId,
    driver: String,
    instance: Arc<dyn ProviderInstance>,
    cwd: PathBuf,
    mapper: EventMapper,
}

impl Recorder {
    async fn run(mut self, mut queue: mpsc::UnboundedReceiver<Work>) {
        while let Some(work) = queue.recv().await {
            let work = match work {
                Work::Steps(work) => work,
                Work::NotStopped {
                    provider_turn_id,
                    limit,
                } => {
                    if let Err(error) = self.not_stopped(&provider_turn_id, limit).await {
                        tracing::warn!(thread_id = %self.thread_id, %error, "a stop that failed was not recorded");
                    }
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
            if let Some(done) = work.done {
                let _ = done.send(());
            }
        }
        self.session_is(ProviderSessionStatus::Stopped).await;
    }

    async fn carry_out(&mut self, step: Step, until: Instant) -> Result<(), String> {
        match step {
            Step::StartTurn {
                provider_turn_id,
                native_thread_id,
                prompt,
                wake,
            } => {
                let run = self.typed(&prompt, None, wake).await?;
                self.mapper.register_turn(&provider_turn_id, run.id.clone());
                let started = self
                    .turn_started(&run, provider_turn_id, native_thread_id, until)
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
            Step::NotReporting => self.notice(NOT_REPORTING).await,
            Step::SessionChanged {
                native_thread_id,
                why,
            } => {
                // First, as it is what a later launch resumes.
                let id = self.thread_id.clone();
                self.orchestrator
                    .blocking(move |store| store.set_terminal_session(&id, &native_thread_id))
                    .await
                    .map_err(|error| error.to_string())?;
                self.notice(match why {
                    SessionChange::Cleared => CLEARED,
                    SessionChange::Resumed => RESUMED,
                    SessionChange::Other => MOVED,
                })
                .await
            }
            Step::Event(event) => {
                let ended = match &*event {
                    ProviderEvent::TurnTerminal(end) => self
                        .mapper
                        .run_of(&end.provider_turn_id)
                        .map(|run| (end.provider_turn_id.clone(), run)),
                    _ => None,
                };
                for mut input in self.mapper.map(*event, self.orchestrator.now()) {
                    answer_in_terminal(&mut input);
                    self.ingest(input).await?;
                }
                if let Some((turn, run)) = ended {
                    // The CLI may carry on with it (see `HookReader`): that is shown there too.
                    self.mapper.register_turn(&turn, run);
                    self.session_is(ProviderSessionStatus::Ready).await;
                }
                Ok(())
            }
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
            message: not_stopped(limit),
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

    async fn turn_started(
        &mut self,
        run: &Run,
        provider_turn_id: String,
        native_thread_id: String,
        until: Instant,
    ) -> Result<(), String> {
        // Once the CLI goes on, the folder is no longer as the turn found it.
        let left = until.saturating_duration_since(Instant::now());
        effects::capture_baseline(&self.orchestrator, &self.projection().await?, run, left).await;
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
            native_thread_ref: Some(ProviderRef {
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
