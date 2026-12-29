//! Live provider sessions: one per thread, opened by the first turn and reused until the thread's
//! workspace or provider changes, a model change it cannot take, the session ends, or the server
//! stops.
//!
//! Callers name a thread, never a session. [`run_turn`] is how a turn starts: it opens, resumes
//! or reuses the session, and runs the pump that carries the session's events into the thread.
//! [`steer_turn`], [`interrupt_turn`], [`respond_to_request`], [`await_background_tasks`] and
//! the MCP sign-ins reach the open session, and say why they could not ([`SessionError`]).
//! [`end_session`] (rollback), [`detach_session`] (the thread left the provider) and
//! [`end_all_sessions`] (shutdown) end them; every ending, a replaced session's and a provider's
//! own included, goes through one routine.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use kiln_domain::{ForkDelivery, NativeFork, ProviderInput, TurnStarted, handoff};
use kiln_protocol::ids::{
    self, ProviderInstanceId, ProviderSessionId, ProviderTurnId, RunId, RuntimeRequestId, ThreadId,
};
use kiln_protocol::orchestration::{
    Actor, AppThread, ChatAttachment, ContextHandoff, CreationSource, HandoffStrategy, ProviderRef,
    ProviderSessionStatus, Run, ThreadProjection,
};
use kiln_protocol::time::Timestamp;
use kiln_providers::error::{ProviderError, Result};
use kiln_providers::events::{PrivateDetails, ProviderEvent};
use kiln_providers::models::ModelSelection;
use kiln_providers::provider::{
    McpServerConfig, NativeThread, OpenSessionInput, ProviderSession, RuntimePolicy,
    RuntimeRequestResponse, SteerInput, TurnInput, TurnMessage,
};
use serde_json::{Value, json};
use tokio::sync::RwLock;
use tokio::task::JoinSet;

use crate::orchestrator::{EventMapper, Orchestrator, failure};
use crate::terminal_turns::Outside;
use crate::{terminal_threads, terminal_turns};

/// How long a provider takes, at most, to start a turn for background work that has ended. The
/// server doesn't stop by itself meanwhile.
const WAKE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// What the runs of a provider that ended by itself fail with.
const ENDED_MID_TURN: &str = "The provider session ended before the turn finished.";

const TERMINAL_TURNS_INCLUDED: &str = "Turns added to this conversation outside Kiln, for example in a terminal, were included. They are not shown in this thread.";

const TERMINAL_TURNS_LEFT_BEHIND: &str = "Turns added to this conversation outside Kiln, for example in a terminal, are not part of it any more: Claude went on here without them, for example when background work reported back. It does not know what was said in them.";

/// What a message fails with when the reopen it needs would end background work.
const TERMINAL_TURNS_WOULD_END_WORK: &str = "This was not sent. Turns were added to this conversation outside Kiln, for example in a terminal, and including them would end the background work still running here. Send your message again to end it and carry on with those turns.";

struct LiveSession {
    instance_id: String,
    provider_session_id: ProviderSessionId,
    cwd: PathBuf,
    native_thread_id: String,
    mapper: Mutex<EventMapper>,
    /// The model and options the session runs with.
    selection: Mutex<ModelSelection>,
    /// When the thread was told that reopening this session would end its background work.
    warned_at: Mutex<Option<Timestamp>>,
    session: RwLock<Option<Box<dyn ProviderSession>>>,
    /// The session began as a native fork of another thread's conversation.
    forked: bool,
    pump: Mutex<Option<tokio::task::AbortHandle>>,
}

impl LiveSession {
    fn new(
        instance_id: String,
        provider_session_id: ProviderSessionId,
        cwd: PathBuf,
        selection: ModelSelection,
        session: Box<dyn ProviderSession>,
        mapper: EventMapper,
    ) -> Self {
        LiveSession {
            instance_id,
            provider_session_id,
            cwd,
            native_thread_id: session.native_thread_id().to_owned(),
            mapper: Mutex::new(mapper),
            selection: Mutex::new(selection),
            warned_at: Mutex::new(None),
            session: RwLock::new(Some(session)),
            forked: false,
            pump: Mutex::new(None),
        }
    }

    /// Whether this session still owns the provider turn (it has not ended).
    fn has_turn(&self, provider_turn_id: &str) -> bool {
        self.mapper
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .has_turn(provider_turn_id)
    }

    fn set_pump(&self, handle: tokio::task::AbortHandle) {
        *self.pump.lock().unwrap() = Some(handle);
    }

    async fn with<R, F>(&self, f: F) -> Result<R>
    where
        F: for<'a> FnOnce(
            &'a dyn ProviderSession,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<R>> + Send + 'a>,
        >,
    {
        let guard = self.session.read().await;
        match guard.as_deref() {
            Some(session) => f(session).await,
            None => Err(ProviderError::SessionClosed),
        }
    }

    fn selection(&self) -> ModelSelection {
        self.selection
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Changes what the open session runs with, from its next turn on.
    async fn apply_model_selection(&self, selection: ModelSelection) -> Result<()> {
        let wanted = selection.clone();
        self.with(|s| Box::pin(s.apply_model_selection(wanted)))
            .await?;
        *self.selection.lock().unwrap_or_else(|e| e.into_inner()) = selection;
        Ok(())
    }

    async fn start_turn(&self, input: TurnInput) -> Result<()> {
        self.with(|s| Box::pin(s.start_turn(input))).await
    }

    async fn start_wake_turn(&self, input: TurnInput) -> Result<()> {
        self.with(|s| Box::pin(s.start_wake_turn(input))).await
    }

    async fn await_background_tasks(
        &self,
        task_ids: Vec<String>,
        awaited: bool,
    ) -> Result<Vec<String>> {
        self.with(|s| Box::pin(s.await_background_tasks(task_ids, awaited)))
            .await
    }

    async fn steer_turn(&self, input: SteerInput) -> Result<()> {
        self.with(|s| Box::pin(s.steer_turn(input))).await
    }

    async fn interrupt_turn(&self, provider_turn_id: String) -> Result<()> {
        self.with(|s| Box::pin(async move { s.interrupt_turn(&provider_turn_id).await }))
            .await
    }

    async fn respond(&self, response: RuntimeRequestResponse) -> Result<()> {
        self.with(|s| Box::pin(s.respond_to_runtime_request(response)))
            .await
    }

    async fn mcp_sign_in_start(&self, server: String) -> Result<Option<String>> {
        self.with(|s| Box::pin(async move { s.mcp_sign_in_start(&server).await }))
            .await
    }

    async fn mcp_sign_in_complete(&self, server: String, callback_url: String) -> Result<()> {
        self.with(|s| Box::pin(async move { s.mcp_sign_in_complete(&server, &callback_url).await }))
            .await
    }

    /// Stops the event pump, then the provider process.
    async fn close(&self) {
        if let Some(pump) = self.pump.lock().unwrap().take() {
            pump.abort();
        }
        if let Some(session) = self.session.write().await.take() {
            session.close().await;
        }
    }
}

/// The server's live sessions. The orchestrator holds it. Only this module reaches the sessions
/// themselves; the orchestrator also reads what providers said privately about a request.
#[derive(Default)]
pub(crate) struct Sessions {
    live: Mutex<HashMap<String, Arc<LiveSession>>>,
    /// What providers told the server alone about pending requests, by provider session and
    /// request. In memory is enough: a restart cancels live requests.
    private: Mutex<HashMap<(ProviderSessionId, RuntimeRequestId), PrivateDetails>>,
}

impl Sessions {
    fn get(&self, thread_id: &str) -> Option<Arc<LiveSession>> {
        self.live.lock().unwrap().get(thread_id).cloned()
    }

    fn insert(&self, thread_id: &str, session: Arc<LiveSession>) -> Option<Arc<LiveSession>> {
        self.live
            .lock()
            .unwrap()
            .insert(thread_id.to_owned(), session)
    }

    /// Removes the thread's session only if it is still `session`.
    fn remove_if(&self, thread_id: &str, session: &Arc<LiveSession>) -> bool {
        let mut live = self.live.lock().unwrap();
        if live.get(thread_id).is_some_and(|s| Arc::ptr_eq(s, session)) {
            live.remove(thread_id);
            let id = &session.provider_session_id;
            // Some providers share one session id between threads.
            if !live.values().any(|other| other.provider_session_id == *id) {
                self.private.lock().unwrap().retain(|(of, _), _| of != id);
            }
            true
        } else {
            false
        }
    }

    /// Keeps what `event` says privately about a request, if anything.
    fn remember(&self, session: &ProviderSessionId, event: &ProviderEvent) {
        let Some(request) = event.request() else {
            return;
        };
        if let Some(details) = &request.private {
            self.private.lock().unwrap().insert(
                (session.clone(), request.id.as_str().into()),
                details.clone(),
            );
        }
    }

    pub fn private_details(
        &self,
        session: &ProviderSessionId,
        request: &RuntimeRequestId,
    ) -> Option<PrivateDetails> {
        let key = (session.clone(), request.clone());
        self.private.lock().unwrap().get(&key).cloned()
    }

    fn drain(&self) -> Vec<(String, Arc<LiveSession>)> {
        self.live.lock().unwrap().drain().collect()
    }
}

/// Why a request to a thread's session was not carried out. Each caller has its own words for
/// these; only [`SessionError::Input`] and [`SessionError::Provider`] carry one.
#[derive(Debug)]
pub(crate) enum SessionError {
    /// The thread has no live session.
    NoSession,
    /// The session no longer owns the turn.
    TurnOver,
    /// The caller could not build what the provider was to be sent.
    Input(String),
    Provider(ProviderError),
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionError::NoSession => f.write_str("the thread has no live session"),
            SessionError::TurnOver => f.write_str("the session no longer owns the turn"),
            SessionError::Input(error) => f.write_str(error),
            SessionError::Provider(error) => error.fmt(f),
        }
    }
}

impl From<ProviderError> for SessionError {
    fn from(error: ProviderError) -> Self {
        SessionError::Provider(error)
    }
}

fn live_session(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
) -> std::result::Result<Arc<LiveSession>, SessionError> {
    orchestrator
        .inner
        .sessions
        .get(thread_id.as_str())
        .ok_or(SessionError::NoSession)
}

/// The thread's live session, if it still owns the turn.
fn session_of_turn(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
    provider_turn_id: &ProviderTurnId,
) -> std::result::Result<Arc<LiveSession>, SessionError> {
    let live = live_session(orchestrator, thread_id)?;
    if !live.has_turn(provider_turn_id.as_str()) {
        return Err(SessionError::TurnOver);
    }
    Ok(live)
}

/// Adds a message to a running turn. `message` is called only once the turn is known to be live.
pub(crate) async fn steer_turn(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
    provider_turn_id: &ProviderTurnId,
    message: impl FnOnce() -> std::result::Result<TurnMessage, String>,
) -> std::result::Result<(), SessionError> {
    let live = session_of_turn(orchestrator, thread_id, provider_turn_id)?;
    let input = SteerInput {
        provider_turn_id: provider_turn_id.to_string(),
        message: message().map_err(SessionError::Input)?,
    };
    Ok(live.steer_turn(input).await?)
}

/// Stops a running turn. Its end arrives on the session's pump.
pub(crate) async fn interrupt_turn(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
    provider_turn_id: &ProviderTurnId,
) -> std::result::Result<(), SessionError> {
    let live = session_of_turn(orchestrator, thread_id, provider_turn_id)?;
    Ok(live.interrupt_turn(provider_turn_id.to_string()).await?)
}

/// Passes a person's answer to the thread's session.
pub(crate) async fn respond_to_request(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
    response: RuntimeRequestResponse,
) -> std::result::Result<(), SessionError> {
    Ok(live_session(orchestrator, thread_id)?
        .respond(response)
        .await?)
}

/// Marks background work as waited for (or not), and returns the ids that are running.
pub(crate) async fn await_background_tasks(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
    task_ids: Vec<String>,
    awaited: bool,
) -> std::result::Result<Vec<String>, SessionError> {
    Ok(live_session(orchestrator, thread_id)?
        .await_background_tasks(task_ids, awaited)
        .await?)
}

/// The thread's live session, when it is the provider session the caller expects: any other has
/// taken its place, so for the caller it is over.
fn expected_session(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
    provider_session_id: &ProviderSessionId,
) -> std::result::Result<Arc<LiveSession>, SessionError> {
    let live = live_session(orchestrator, thread_id)?;
    if live.provider_session_id != *provider_session_id {
        return Err(SessionError::NoSession);
    }
    Ok(live)
}

/// Starts signing the session in to an MCP server: the page to open, or `None` when the server
/// needs no sign-in.
pub(crate) async fn mcp_sign_in_start(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
    provider_session_id: &ProviderSessionId,
    server: String,
) -> std::result::Result<Option<String>, SessionError> {
    let live = expected_session(orchestrator, thread_id, provider_session_id)?;
    Ok(live.mcp_sign_in_start(server).await?)
}

/// Finishes a sign-in with the address the server's page redirected to.
pub(crate) async fn mcp_sign_in_complete(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
    provider_session_id: &ProviderSessionId,
    server: String,
    callback_url: String,
) -> std::result::Result<(), SessionError> {
    let live = expected_session(orchestrator, thread_id, provider_session_id)?;
    Ok(live.mcp_sign_in_complete(server, callback_url).await?)
}

/// One turn to run on a thread's session.
pub(crate) struct Turn<'a> {
    /// The thread as it stands, with `run` still starting.
    pub projection: &'a ThreadProjection,
    pub run: &'a Run,
    /// Where the provider works.
    pub cwd: &'a Path,
    /// What the provider is sent.
    pub message: TurnMessage,
    /// The message's attachments as stored: a context handoff leaves room for them.
    pub attachments: &'a [ChatAttachment],
    /// The provider began this turn by itself: it is shown, not sent.
    pub wake: bool,
    /// The turn's session may branch another thread's conversation.
    pub fork: Option<NativeForkTurn>,
}

/// A fork's first turn, when its provider can fork the source conversation itself.
pub(crate) struct NativeForkTurn {
    pub native: NativeFork,
    /// The source's runs, to tell the history with should the fork fail.
    pub source_runs: Vec<Run>,
    /// No attempt follows this one: a fork that fails falls back to the history.
    pub last_attempt: bool,
}

/// Finds, opens, resumes or reuses the thread's session and carries the turn through to the
/// prompt being sent; its events then arrive on the session's pump.
///
/// `baseline` is the caller's step between the session being ready and the turn being recorded
/// as started. It is not run if the session cannot be opened.
///
/// An error means the turn never started. A prompt the provider refuses is not one: the run is
/// failed and this succeeds.
pub(crate) async fn run_turn(
    orchestrator: &Orchestrator,
    turn: Turn<'_>,
    baseline: impl Future<Output = ()> + Send,
) -> std::result::Result<(), String> {
    let Turn {
        projection,
        run,
        cwd,
        message: mut turn_message,
        attachments,
        wake,
        mut fork,
    } = turn;
    let thread_id = &projection.thread.id;
    let run_id = &run.id;

    // An imported CLI session that has not run here resumes a transcript the provider may have
    // deleted since (Claude Code does, after 30 days): then a fresh session is given the
    // conversation instead.
    let session_gone = imported_session_gone(orchestrator, projection, run).await;
    let cleared;
    let for_session = if session_gone {
        let mut copy = (*projection).clone();
        for provider_thread in &mut copy.provider_threads {
            if Some(&provider_thread.id) == run.provider_thread_id.as_ref() {
                provider_thread.native_thread_ref = None;
            }
        }
        cleared = copy;
        &cleared
    } else {
        projection
    };
    // A wake shows what the open session already did, so it stays as it is.
    let Outside {
        resume_at: terminal_head,
        left_behind,
    } = if wake {
        Outside::default()
    } else {
        terminal_turns::find(orchestrator, for_session, run).await
    };
    if !wake
        && let Some(session) = native_session_id(for_session, run)
        && let Some(visitor) =
            terminal_threads::open_elsewhere(orchestrator, thread_id, &session).await
    {
        let why = format!(
            "This was not sent. This conversation is open in the terminal of the thread \
             “{visitor}”, and what it does there would be lost. Exit the CLI there, or open \
             another conversation in it, then send your message again."
        );
        return orchestrator
            .fail_run(thread_id, run_id.clone(), &why)
            .await
            .map_err(|error| error.to_string());
    }
    let ends_work = terminal_head.is_some() && open_session_works(orchestrator, for_session, run);
    if ends_work && !warned(orchestrator, for_session, run) {
        return orchestrator
            .fail_run(thread_id, run_id.clone(), TERMINAL_TURNS_WOULD_END_WORK)
            .await
            .map_err(|error| error.to_string());
    }
    let opened = session_for(
        orchestrator,
        for_session,
        run,
        cwd,
        wake,
        terminal_head.as_deref(),
        fork.as_ref().map(|fork| &fork.native),
    )
    .await;
    // A native fork that keeps failing gives way to a session of its own, told the history.
    let reloaded;
    let (for_session, live) = match opened {
        Ok(live) => (for_session, live),
        Err(reason) => {
            let Some(failed) = fork.take_if(|fork| fork.last_attempt) else {
                return Err(reason);
            };
            let input = ProviderInput::ForkResolved {
                run_id: run_id.clone(),
                delivery: ForkDelivery::NativeFailed {
                    source_runs: failed.source_runs,
                    reason,
                },
            };
            orchestrator
                .ingest(thread_id, input)
                .await
                .map_err(|error| error.to_string())?;
            reloaded = orchestrator
                .projection(thread_id)
                .await
                .map_err(|error| error.to_string())?
                .ok_or("The thread no longer exists.")?;
            let live = session_for(orchestrator, &reloaded, run, cwd, wake, None, None).await?;
            (&reloaded, live)
        }
    };
    let handoffs = if wake {
        None
    } else {
        match owed_handoffs(
            for_session,
            run,
            &live.native_thread_id,
            &turn_message.text,
            attachments,
        ) {
            Ok(planned) => planned,
            Err(error) => {
                return orchestrator
                    .fail_run(thread_id, run_id.clone(), &error.to_string())
                    .await
                    .map_err(|error| error.to_string());
            }
        }
    };
    if let Some(planned) = &handoffs {
        turn_message.text = handoff::with_inline_context(&planned.context, &turn_message.text);
    }
    let driver = orchestrator
        .inner
        .providers
        .get(&live.instance_id)
        .map(|s| s.driver.clone())
        .unwrap_or_default();
    let provider_turn_id = ids::provider_turn(&driver.as_str().into(), run_id.as_str());
    live.mapper
        .lock()
        .unwrap()
        .register_turn(provider_turn_id.as_str(), run_id.clone());

    baseline.await;

    let now = orchestrator.now();
    let session = orchestrator
        .inner
        .providers
        .get(&live.instance_id)
        .and_then(|spec| {
            session_record(
                spec.instance.as_ref(),
                &spec.driver,
                &live.provider_session_id,
                &live.instance_id,
                cwd,
                &run.model_selection.model,
                ProviderSessionStatus::Running,
                now,
            )
        });
    orchestrator
        .ingest(
            thread_id,
            ProviderInput::TurnStarted(TurnStarted {
                run_id: run_id.clone(),
                provider_turn_id: provider_turn_id.clone(),
                native_turn_ref: None,
                native_thread_ref: Some(ProviderRef {
                    driver: driver.as_str().into(),
                    native_id: Some(live.native_thread_id.clone()),
                    strength: kiln_protocol::orchestration::NativeRefStrength::Strong,
                    fingerprint: None,
                    ordinal: None,
                }),
                provider_session: session,
            }),
        )
        .await
        .map_err(|error| error.to_string())?;

    // The fork's context arrived with the session, now or on an attempt that stopped here.
    if let Some(fork) = &fork
        && (live.forked || native_session_id(for_session, run).is_some())
    {
        let input = ProviderInput::ForkResolved {
            run_id: run_id.clone(),
            delivery: ForkDelivery::Native {
                forked_from: fork.native.forked_from.clone(),
            },
        };
        orchestrator
            .ingest(thread_id, input)
            .await
            .map_err(|error| error.to_string())?;
    }

    if session_gone {
        notice(
            orchestrator,
            thread_id,
            run,
            "import:session-gone",
            "warning",
            SESSION_GONE,
        )
        .await;
    }
    if left_behind {
        notice(
            orchestrator,
            thread_id,
            run,
            terminal_turns::LEFT_BEHIND_NOTICE,
            "warning",
            TERMINAL_TURNS_LEFT_BEHIND,
        )
        .await;
    }
    if let Some(head) = terminal_head {
        // The conversation stands there from now on, even if this turn adds nothing to it.
        let input = ProviderInput::TurnCursor {
            run_id: run_id.clone(),
            native_turn_ref: ProviderRef {
                driver: driver.as_str().into(),
                native_id: Some(head),
                strength: kiln_protocol::orchestration::NativeRefStrength::Weak,
                fingerprint: None,
                ordinal: None,
            },
        };
        if let Err(error) = orchestrator.ingest(thread_id, input).await {
            tracing::warn!(%thread_id, %error, "could not record where the conversation stands");
        }
        let message = if ends_work {
            format!("{TERMINAL_TURNS_INCLUDED} The background work that was running was ended.")
        } else {
            TERMINAL_TURNS_INCLUDED.to_owned()
        };
        notice(
            orchestrator,
            thread_id,
            run,
            terminal_turns::INCLUDED_NOTICE,
            "info",
            &message,
        )
        .await;
    }

    // Written before the prompt goes out: whatever happens to this process then, a delivery
    // that was never confirmed is made again.
    let (unsent, delivered) = match handoffs {
        Some(planned) => {
            record_handoffs(orchestrator, thread_id, run_id, planned.offered).await;
            (planned.unsent, planned.delivered)
        }
        None => (Vec::new(), Vec::new()),
    };

    let input = TurnInput {
        provider_turn_id: provider_turn_id.to_string(),
        message: turn_message,
    };
    let started = if wake {
        live.start_wake_turn(input).await
    } else {
        live.start_turn(input).await
    };
    match started {
        Ok(()) if delivered.is_empty() => {}
        Ok(()) => record_handoffs(orchestrator, thread_id, run_id, delivered).await,
        // The run is already `running`. End it, as sending the prompt failed.
        Err(error) => {
            let input = ProviderInput::PromptRefused {
                run_id: run_id.clone(),
                handoffs: unsent,
                failure: failure(&error.to_string()),
            };
            if let Err(error) = orchestrator.ingest(thread_id, input).await {
                tracing::warn!(%thread_id, %error, "could not fail the run");
            }
        }
    }
    Ok(())
}

/// What the run's provider must be told ahead of its prompt, chosen for the room it has left.
/// `None` when it is owed nothing, or when the prompt is a command it runs itself: that is sent
/// alone, and the next prompt carries the history.
fn owed_handoffs(
    projection: &ThreadProjection,
    run: &Run,
    native_thread_id: &str,
    prompt: &str,
    attachments: &[ChatAttachment],
) -> std::result::Result<Option<handoff::PlannedDelivery>, handoff::BudgetError> {
    let pending = handoff::pending_handoffs(projection, run);
    let Some(target) = projection
        .provider_threads
        .iter()
        .find(|pt| Some(&pt.id) == run.provider_thread_id.as_ref())
        .filter(|_| !pending.is_empty() && !handoff::is_delivery_slash_command(prompt))
    else {
        return Ok(None);
    };
    let resumed = target
        .native_thread_ref
        .as_ref()
        .and_then(|native| native.native_id.as_deref())
        == Some(native_thread_id);
    let usage = projection
        .provider_turns
        .iter()
        .filter(|turn| resumed && turn.provider_thread_id == target.id)
        .filter_map(|turn| Some((turn.ordinal, turn.token_usage.as_ref()?)))
        .max_by_key(|(ordinal, _)| *ordinal)
        .map(|(_, usage)| usage);
    let used = match usage {
        Some(usage) => Some(usage.used_tokens),
        // It holds a conversation nobody measured: its text is the best guess.
        None if resumed => {
            let runs: Vec<_> = projection
                .runs
                .iter()
                .filter(|run| run.provider_thread_id.as_ref() == Some(&target.id))
                .collect();
            let history = handoff::build_history(
                &handoff::items_of(projection, &runs),
                &runs,
                &run.thread_id,
            );
            let bytes = history.messages.iter().map(|m| m.text.len()).sum();
            Some(handoff::estimate_text_tokens(bytes))
        }
        None => None,
    };
    let window = usage
        .and_then(|usage| usage.max_tokens.flatten())
        .filter(|window| *window > 0);
    handoff::plan_delivery(
        &pending,
        &run.thread_id,
        Some(native_thread_id),
        &handoff::delivered_item_ids(projection, &target.id, Some(native_thread_id)),
        handoff::delivery_budget(window, used, prompt, attachments),
    )
}

async fn record_handoffs(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
    run_id: &RunId,
    handoffs: Vec<ContextHandoff>,
) {
    let input = ProviderInput::HandoffsUpdated {
        run_id: run_id.clone(),
        handoffs,
    };
    if let Err(error) = orchestrator.ingest(thread_id, input).await {
        tracing::warn!(%thread_id, %error, "could not record a context handoff's delivery");
    }
}

/// Why a session ends.
enum Ending {
    /// Another session takes its place.
    Replaced,
    /// The thread left its provider, for the reason given.
    Detached(Option<String>),
    /// The conversation it holds is being rewound.
    Rollback,
    /// The server is stopping.
    Shutdown,
    /// Its event stream ended: the provider is gone.
    ProviderEnded,
}

/// Ends a session, the one way there is: takes it from the map if it is still the thread's,
/// records its end, then stops it.
///
/// Only a provider that ended by itself took its turns with it, so only then are the open runs
/// failed. Otherwise they are left alone (after a shutdown, the next startup interrupts them).
///
/// A detached session's MCP token ends with it, and its record is removed rather than updated.
/// That comes last, once its pump can no longer report anything that brings the record back.
async fn end(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
    live: &Arc<LiveSession>,
    why: Ending,
) {
    let inner = &orchestrator.inner;
    let was_current = inner.sessions.remove_if(thread_id.as_str(), live);
    let open = match why {
        Ending::Detached(reason) => {
            if was_current {
                inner.mcp_tokens.revoke_thread(thread_id);
                live.close().await;
                record_detached(orchestrator, thread_id, live, reason).await;
            }
            return;
        }
        Ending::ProviderEnded => live.mapper.lock().unwrap().open_runs(),
        Ending::Replaced | Ending::Rollback | Ending::Shutdown => Vec::new(),
    };
    let (status, last_error) = if open.is_empty() {
        (ProviderSessionStatus::Stopped, None)
    } else {
        (
            ProviderSessionStatus::Error,
            Some(ENDED_MID_TURN.to_owned()),
        )
    };
    record_session_end(orchestrator, thread_id, live, status, last_error).await;
    match why {
        // The pump first: left running, it would see the stream end and fail the open runs.
        Ending::Replaced | Ending::Rollback | Ending::Shutdown => live.close().await,
        // Already over, and this is the pump's own task: aborting it would stop it here, with
        // the open runs never failed.
        Ending::ProviderEnded | Ending::Detached(_) => {}
    }
    for run_id in open {
        let _ = orchestrator
            .fail_run(thread_id, run_id, ENDED_MID_TURN)
            .await;
    }
}

/// Ends the thread's session, if it has one, for a rollback: the next turn opens another.
pub(crate) async fn end_session(orchestrator: &Orchestrator, thread_id: &ThreadId) {
    if let Some(live) = orchestrator.inner.sessions.get(thread_id.as_str()) {
        end(orchestrator, thread_id, &live, Ending::Rollback).await;
    }
}

/// Ends the session of a provider the thread has left. The provider it moved to may have a
/// session by now: only the one that was let go of is closed.
pub(crate) async fn detach_session(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
    provider_session_id: &ProviderSessionId,
    reason: Option<String>,
) {
    if let Ok(live) = expected_session(orchestrator, thread_id, provider_session_id) {
        end(orchestrator, thread_id, &live, Ending::Detached(reason)).await;
    }
}

/// Whether the thread has a live session on this provider instance.
pub(crate) fn is_open_on(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
    instance_id: &ProviderInstanceId,
) -> bool {
    live_session(orchestrator, thread_id).is_ok_and(|live| live.instance_id == instance_id.as_str())
}

/// Ends every session for a shutdown, each on a task of its own so that a slow one does not
/// keep the others from being closed. The caller bounds the wait; dropping the set abandons
/// those still ending.
pub(crate) fn end_all_sessions(orchestrator: &Orchestrator) -> JoinSet<()> {
    let mut ending = JoinSet::new();
    for (thread_id, live) in orchestrator.inner.sessions.drain() {
        let orchestrator = orchestrator.clone();
        ending.spawn(async move {
            let thread_id = ThreadId::new(thread_id);
            end(&orchestrator, &thread_id, &live, Ending::Shutdown).await;
        });
    }
    ending
}

/// Records that a provider session is over (or failed), so clients stop showing it running.
async fn record_session_end(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
    live: &LiveSession,
    status: ProviderSessionStatus,
    error: Option<String>,
) {
    let input = live
        .mapper
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .session_is(status, error, orchestrator.now());
    if let Some(input) = input
        && let Err(error) = orchestrator.ingest(thread_id, input).await
    {
        tracing::debug!(%thread_id, %error, "could not record a provider session's end");
    }
}

/// Removes a detached session's record. It went with the decision to leave, unless a last report
/// brought it back.
async fn record_detached(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
    live: &LiveSession,
    reason: Option<String>,
) {
    let input = ProviderInput::SessionDetached {
        provider_session_id: live.provider_session_id.clone(),
        reason,
    };
    if let Err(error) = orchestrator.ingest(thread_id, input).await {
        tracing::debug!(%thread_id, %error, "could not record a detached session");
    }
}

/// The native id of the run's provider thread, once it has one.
fn native_session_id(projection: &ThreadProjection, run: &Run) -> Option<String> {
    projection
        .provider_threads
        .iter()
        .filter(|pt| Some(&pt.id) == run.provider_thread_id.as_ref())
        .find_map(|pt| pt.native_thread_ref.as_ref()?.native_id.clone())
}

/// Whether `run` is the first of an imported CLI session whose transcript is gone.
async fn imported_session_gone(
    orchestrator: &Orchestrator,
    projection: &ThreadProjection,
    run: &Run,
) -> bool {
    if !projection.thread.id.as_str().starts_with("import:") {
        return false;
    }
    let Some(session) = native_session_id(projection, run) else {
        return false;
    };
    !crate::import::sessions::transcript_exists(
        orchestrator,
        run.provider_instance_id.as_str(),
        &session,
    )
    .await
}

const SESSION_GONE: &str = "The original session is no longer on this computer, so this message starts a new session. It was given the earlier conversation.";

/// A notice in the run, one of each `kind`.
async fn notice(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
    run: &Run,
    kind: &str,
    level: &str,
    message: &str,
) {
    let now = orchestrator.now();
    let item = serde_json::from_value(json!({
        "id": format!("{kind}:{}", run.id),
        "threadId": thread_id, "runId": run.id, "nodeId": run.root_node_id,
        "providerThreadId": run.provider_thread_id, "providerTurnId": null,
        "nativeItemRef": null, "parentItemId": null, "ordinal": 0,
        "status": "completed", "title": null,
        "startedAt": now, "completedAt": now, "updatedAt": now,
        "type": "system_notice", "level": level, "message": message,
    }));
    let Ok(item) = item else { return };
    let input = ProviderInput::ItemUpdated {
        run_id: run.id.clone(),
        item,
        message: None,
    };
    if let Err(error) = orchestrator.ingest(thread_id, input).await {
        tracing::warn!(%thread_id, %error, kind, "could not add a notice to the run");
    }
}

/// Whether reopening the thread's session for `run` would end background work in it.
fn open_session_works(
    orchestrator: &Orchestrator,
    projection: &ThreadProjection,
    run: &Run,
) -> bool {
    is_open_on(
        orchestrator,
        &projection.thread.id,
        &run.provider_instance_id,
    ) && has_background_work(projection, run.provider_instance_id.as_str())
}

/// Whether `run` answers the warning that its session's background work would end: a person's
/// message, sent since. If not, the thread is being warned now.
fn warned(orchestrator: &Orchestrator, projection: &ThreadProjection, run: &Run) -> bool {
    let Ok(live) = live_session(orchestrator, &projection.thread.id) else {
        return true;
    };
    let mut warned_at = live.warned_at.lock().unwrap_or_else(|e| e.into_inner());
    // From the first warning on: a message queued before it was not sent knowing of it.
    let since = *warned_at.get_or_insert_with(|| orchestrator.now());
    projection
        .messages
        .iter()
        .find(|message| message.id == run.user_message_id)
        .is_some_and(|message| message.created_by == Actor::User && message.created_at > since)
}

/// What the MCP token of the thread's own agent may do.
pub(crate) fn mcp_grant(
    orchestrator: &Orchestrator,
    thread: &AppThread,
    provider_session_id: &str,
) -> kiln_mcp::TokenGrant {
    let grant = kiln_mcp::TokenGrant::new(
        orchestrator.environment_id(),
        kiln_mcp::ThreadCaller {
            thread_id: thread.id.clone(),
            project_id: thread.project_id.clone(),
            provider_session_id: provider_session_id.to_owned(),
        },
        kiln_mcp::Modes {
            runtime_mode: thread.runtime_mode,
            interaction_mode: thread.interaction_mode,
        },
    );
    // An agent in a thread a peer link started stays within that link's fence.
    match &thread.link_origin {
        Some(origin) => grant.with_link_origin(origin.clone()),
        None => grant,
    }
}

/// The thread's live session, opening (or reopening) it when needed. `terminal_head` is where
/// another program left the conversation: the open session does not know, so it is replaced.
async fn session_for(
    orchestrator: &Orchestrator,
    projection: &ThreadProjection,
    run: &Run,
    cwd: &std::path::Path,
    wake: bool,
    terminal_head: Option<&str>,
    fork: Option<&NativeFork>,
) -> std::result::Result<Arc<LiveSession>, String> {
    let thread = &projection.thread;
    // Its CLI holds the conversation, which must never have two writers.
    if terminal_threads::is_terminal(orchestrator, &thread.id).await? {
        return Err(kiln_protocol::terminal_thread::MESSAGE_REFUSED.into());
    }
    let instance_id = run.provider_instance_id.to_string();
    if let Some(live) = orchestrator.inner.sessions.get(thread.id.as_str()) {
        // A wake shows what the open session already did: reopening would lose it.
        if live.instance_id == instance_id
            && live.cwd == cwd
            && terminal_head.is_none()
            && (wake || follow_selection(&live, projection, &run.model_selection).await?)
        {
            return Ok(live);
        }
        let why = if live.instance_id == instance_id {
            Ending::Replaced
        } else {
            Ending::Detached(None)
        };
        end(orchestrator, &thread.id, &live, why).await;
    }
    let spec = orchestrator
        .inner
        .providers
        .get(&instance_id)
        .ok_or_else(|| format!("Provider instance {instance_id} is not available."))?;
    let provider_session_id = Orchestrator::provider_session_id(&thread.id, &instance_id);
    let native = match (native_session_id(projection, run), fork) {
        (Some(session), _) => NativeThread::Resume(session),
        (None, Some(fork)) => NativeThread::Fork {
            source: fork.source_native_id.clone(),
            through: fork.through.clone(),
            id: uuid::Uuid::new_v4().to_string(),
        },
        (None, None) => NativeThread::start_new(),
    };
    let forked = matches!(native, NativeThread::Fork { .. });
    // A rewound (or just finished) Claude thread resumes at its head, not at the newest
    // message in its transcript, which a rollback may have discarded.
    let resume_session_at = match (&native, spec.driver == "claudeAgent") {
        (NativeThread::Resume(_), true) => projection
            .provider_threads
            .iter()
            .filter(|pt| Some(&pt.id) == run.provider_thread_id.as_ref())
            .find_map(|pt| pt.native_conversation_head_ref.as_ref()?.native_id.clone())
            .map(|head| terminal_head.map_or(head, str::to_owned)),
        _ => None,
    };
    let mcp = orchestrator.inner.mcp_endpoint.get().map(|endpoint| {
        orchestrator.inner.mcp_tokens.revoke_thread(&thread.id);
        let mut grant = mcp_grant(orchestrator, thread, provider_session_id.as_str());
        // Claude can hold its thread in Working for background work (`t3_background_wait`).
        if spec.driver == "claudeAgent" {
            grant = grant.with_capability(kiln_mcp::Capability::BackgroundWait);
        }
        let issued = orchestrator.inner.mcp_tokens.issue(grant);
        McpServerConfig {
            endpoint: endpoint.clone(),
            authorization_header: issued.authorization_header,
        }
    });
    // A new native session for a thread that already has turns knows none of them: it is given
    // the transcript, unless a full context handoff brings it (if not with this prompt, a
    // slash command, then with the next).
    let handed_over = handoff::pending_handoffs(projection, run)
        .iter()
        .any(|handoff| handoff.strategy == HandoffStrategy::FullThreadSummary);
    let append_system_prompt = match native {
        NativeThread::Start(_) if !handed_over => {
            crate::import::transcript::preamble(projection, run)
        }
        _ => None,
    };
    let selection = provider_model_selection(&run.model_selection);
    let input = OpenSessionInput {
        thread_id: thread.id.to_string(),
        cwd: cwd.to_path_buf(),
        model_selection: selection.clone(),
        runtime_policy: RuntimePolicy {
            runtime_mode: runtime_mode(thread.runtime_mode),
            interaction_mode: interaction_mode(thread.interaction_mode),
        },
        native_thread: native,
        mcp,
        additional_directories: Vec::new(),
        append_system_prompt,
        title: Some(thread.title.clone()),
        resume_session_at,
    };
    // Before a thread is resumed, nothing of an earlier run may still be working in it.
    orchestrator.inner.providers.processes().recover().await;
    let (session, mut events) = spec
        .instance
        .adapter()
        .open_session(input)
        .await
        .map_err(|error| error.to_string())?;
    // What the thread's last session still ran ended with it, often with nobody left to say so.
    // Before this one is the thread's, and before it reports what it runs itself.
    crate::effects::cancel_orphaned_subagents(orchestrator, vec![thread.id.clone()]).await;
    let gone = ProviderInput::BackgroundTasksGone {
        run_id: run.id.clone(),
    };
    if let Err(error) = orchestrator.ingest(&thread.id, gone).await {
        tracing::warn!(thread = %thread.id, %error, "could not clear an ended session's background work");
    }
    let mut mapper = EventMapper::new(
        thread.id.clone(),
        spec.driver.as_str().into(),
        provider_session_id.clone(),
    );
    if let Some(record) = session_record(
        spec.instance.as_ref(),
        &spec.driver,
        &provider_session_id,
        &instance_id,
        cwd,
        &run.model_selection.model,
        ProviderSessionStatus::Starting,
        orchestrator.now(),
    ) {
        mapper.set_session(record);
    }
    let live = Arc::new(LiveSession {
        forked,
        ..LiveSession::new(
            instance_id,
            provider_session_id,
            cwd.to_path_buf(),
            selection,
            session,
            mapper,
        )
    });
    orchestrator
        .inner
        .sessions
        .insert(thread.id.as_str(), live.clone());
    let pump = {
        let (orchestrator, live, thread_id) =
            (orchestrator.clone(), live.clone(), thread.id.clone());
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                let now = orchestrator.now();
                if let kiln_providers::events::ProviderEvent::WakeRequested { notice, detail } =
                    &event
                {
                    // The turn lives in this session: one the thread has left has no more.
                    if !is_current(&orchestrator, &thread_id, &live).await {
                        continue;
                    }
                    dispatch_wake(
                        &orchestrator,
                        &thread_id,
                        serde_json::json!(notice),
                        detail.as_deref(),
                        CreationSource::Provider,
                    )
                    .await;
                    continue;
                }
                if let kiln_providers::events::ProviderEvent::CodexSubagentWake { subagent } =
                    &event
                {
                    let (notice, detail) = codex_subagent_wake(subagent);
                    dispatch_wake(
                        &orchestrator,
                        &thread_id,
                        notice,
                        Some(&detail),
                        CreationSource::Server,
                    )
                    .await;
                    continue;
                }
                if let kiln_providers::events::ProviderEvent::UsageLimitsUpdated { windows } =
                    &event
                {
                    orchestrator.inner.providers.record_usage(
                        &live.instance_id,
                        windows,
                        &now.to_string(),
                    );
                }
                if let ProviderEvent::BackgroundTasksUpdated { tasks } = &event
                    && tasks.is_empty()
                {
                    let waking = orchestrator.inner.work_gate.follow_up();
                    tokio::spawn(async move {
                        let _waking = waking;
                        tokio::time::sleep(WAKE_WAIT).await;
                    });
                }
                if is_dismissed_sign_in_notice(&event, &orchestrator.inner.home) {
                    continue;
                }
                // Before the request is published, so whoever sees it can ask.
                orchestrator
                    .inner
                    .sessions
                    .remember(&live.provider_session_id, &event);
                let (target, inputs) = live.mapper.lock().unwrap().map_routed(event, now);
                for input in inputs {
                    if let Err(error) = orchestrator.ingest(&target, input).await {
                        tracing::warn!(%thread_id, %error, "provider input rejected");
                    }
                }
            }
            // The session ended: whatever turn it was running ended with it.
            end(&orchestrator, &thread_id, &live, Ending::ProviderEnded).await;
        })
    };
    live.set_pump(pump.abort_handle());
    Ok(live)
}

/// Whether the thread is still on the session's provider.
async fn is_current(orchestrator: &Orchestrator, thread_id: &ThreadId, live: &LiveSession) -> bool {
    orchestrator
        .projection(thread_id)
        .await
        .ok()
        .flatten()
        .is_some_and(|p| p.thread.provider_instance_id.as_str() == live.instance_id)
}

/// A provider session's record, as attached to a thread.
#[allow(clippy::too_many_arguments)]
pub(crate) fn session_record(
    instance: &dyn kiln_providers::provider::ProviderInstance,
    driver: &str,
    id: &kiln_protocol::ids::ProviderSessionId,
    instance_id: &str,
    cwd: &std::path::Path,
    model: &str,
    status: ProviderSessionStatus,
    now: kiln_protocol::time::Timestamp,
) -> Option<kiln_protocol::orchestration::ProviderSession> {
    let capabilities = serde_json::to_value(instance.adapter().capabilities())
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())?;
    Some(kiln_protocol::orchestration::ProviderSession {
        id: id.clone(),
        driver: driver.into(),
        provider_instance_id: instance_id.into(),
        status,
        cwd: cwd.display().to_string(),
        model: Some(model.to_owned()),
        capabilities,
        extension_statuses: None,
        startup_phase: None,
        startup_phase_thread_id: None,
        created_at: now,
        updated_at: now,
        last_error: None,
    })
}

/// The notice and detail of the wake a finished Codex subagent causes.
fn codex_subagent_wake(subagent: &kiln_providers::events::CodexSubagent) -> (Value, String) {
    use kiln_providers::background::{BackgroundKind, BackgroundReport, NoticeOutcome, WakeNotice};
    let (status, outcome) = if subagent.status == kiln_providers::events::ItemStatus::Failed {
        ("failed", NoticeOutcome::Failed)
    } else {
        ("completed", NoticeOutcome::Completed)
    };
    let id = ids::node_from_provider_item(&"codex".into(), &subagent.native_item_id);
    let label = [
        subagent.title.as_deref().unwrap_or_default(),
        &subagent.prompt,
    ]
    .into_iter()
    .map(str::trim)
    .find(|label| !label.is_empty())
    .unwrap_or(id.as_str());
    let mut detail = format!("Subagent {status}: {label}");
    if let Some(result) = subagent
        .result
        .as_deref()
        .map(str::trim)
        .filter(|result| !result.is_empty())
    {
        detail.push_str("\n\nResult:\n");
        detail.push_str(result);
    }
    let notice = WakeNotice::from_reports(&[BackgroundReport {
        kind: BackgroundKind::Subagent,
        label: Some(label.to_owned()),
        outcome,
        exit_code: None,
    }]);
    let mut notice = serde_json::json!(notice);
    notice["source"]["childThreadId"] = serde_json::json!(ids::subagent_thread(
        &"codex".into(),
        &subagent.native_thread_id,
    ));
    (notice, detail)
}

/// The provider began a turn on its own (background work reported back): a message for it
/// starts a run, at once on an idle thread or after the active one
/// (`ProviderContinuationService.dispatchContinuation`). Its text is what the provider said
/// about it; its notification is what the transcript shows.
async fn dispatch_wake(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
    notice: Value,
    detail: Option<&str>,
    source: CreationSource,
) {
    let message_id = format!("message:provider-continuation:{}", uuid::Uuid::new_v4());
    let command = serde_json::from_value(serde_json::json!({
        "type": "message.dispatch",
        "commandId": format!("provider-continuation:{message_id}"),
        "threadId": thread_id,
        "messageId": message_id,
        "text": detail.unwrap_or("Background task completed."),
        "notification": notice,
        "attachments": [],
        "dispatchMode": {"type": "queue_after_active"},
        "createdBy": "agent",
        "creationSource": source,
    }));
    let command = match command {
        Ok(command) => command,
        Err(error) => {
            tracing::warn!(%thread_id, %error, "wake message does not decode");
            return;
        }
    };
    if let Err(error) = orchestrator.dispatch(command).await {
        tracing::warn!(%thread_id, %error, "could not start the provider's wake turn");
    }
}

pub(crate) fn runtime_mode(
    mode: kiln_protocol::orchestration::RuntimeMode,
) -> kiln_providers::provider::RuntimeMode {
    use kiln_protocol::orchestration::RuntimeMode as Wire;
    use kiln_providers::provider::RuntimeMode as Provider;
    match mode {
        Wire::ApprovalRequired => Provider::ApprovalRequired,
        Wire::AutoAcceptEdits => Provider::AutoAcceptEdits,
        Wire::Auto => Provider::Auto,
        Wire::FullAccess => Provider::FullAccess,
    }
}

pub(crate) fn interaction_mode(
    mode: kiln_protocol::orchestration::InteractionMode,
) -> kiln_providers::provider::InteractionMode {
    use kiln_protocol::orchestration::InteractionMode as Wire;
    use kiln_providers::provider::InteractionMode as Provider;
    match mode {
        Wire::Default => Provider::Default,
        Wire::Plan => Provider::Plan,
    }
}

fn has_background_work(projection: &ThreadProjection, instance_id: &str) -> bool {
    projection.provider_threads.iter().any(|provider| {
        provider.provider_instance_id.as_str() == instance_id
            && provider
                .pending_background_tasks
                .as_ref()
                .is_some_and(|tasks| !tasks.is_empty())
    })
}

/// Brings the open session to the run's model and options. `false`: it must be reopened.
async fn follow_selection(
    live: &LiveSession,
    projection: &ThreadProjection,
    selection: &kiln_protocol::orchestration::ModelSelection,
) -> std::result::Result<bool, String> {
    let wanted = provider_model_selection(selection);
    let current = live.selection();
    if wanted == current {
        return Ok(true);
    }
    match live.apply_model_selection(wanted.clone()).await {
        Ok(()) => Ok(true),
        Err(ProviderError::Unsupported { .. }) => {
            if !has_background_work(projection, &live.instance_id) {
                return Ok(false);
            }
            // Reopening would end the background work: the old options stay for this turn, with
            // the new model if the session takes that alone.
            let model_only = kiln_providers::models::ModelSelection {
                model: wanted.model,
                options: current.options.clone(),
            };
            if model_only != current
                && let Err(error) = live.apply_model_selection(model_only).await
            {
                tracing::debug!(%error, "the model changes once the background work ends");
            }
            Ok(true)
        }
        // The session may have taken part of the change, so what it runs with is unknown: a
        // reopened one is not.
        Err(error) => {
            tracing::warn!(%error, "could not change the open session's model; reopening it");
            Ok(false)
        }
    }
}

pub(crate) fn provider_model_selection(
    selection: &kiln_protocol::orchestration::ModelSelection,
) -> kiln_providers::models::ModelSelection {
    let mut out = kiln_providers::models::ModelSelection::new(selection.model.clone());
    if let Some(Value::Array(options)) = &selection.options {
        for option in options {
            let (Some(id), value) = (option["id"].as_str(), &option["value"]) else {
                continue;
            };
            match value {
                Value::String(v) => {
                    out = out.with_option(id, kiln_providers::models::OptionValue::Text(v.clone()))
                }
                Value::Bool(v) => {
                    out = out.with_option(id, kiln_providers::models::OptionValue::Flag(*v))
                }
                _ => {}
            }
        }
    }
    out
}

/// A sign-in notice for an MCP server whose notice the user turned off (`dismissedMcpSignIns`).
fn is_dismissed_sign_in_notice(
    event: &kiln_providers::events::ProviderEvent,
    home: &std::path::Path,
) -> bool {
    use kiln_providers::events::{ProviderEvent, TurnItemKind};
    let ProviderEvent::TurnItemUpdated { turn_item } = event else {
        return false;
    };
    let TurnItemKind::SystemNotice {
        mcp_sign_in: Some(sign_in),
        ..
    } = &turn_item.kind
    else {
        return false;
    };
    crate::server_settings::dismissed_mcp_sign_ins(home).contains(&sign_in.server)
}
