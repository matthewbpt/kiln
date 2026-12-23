//! Live provider sessions: one per thread, opened by the first turn and reused until the thread's
//! workspace or provider changes, a model change it cannot take, the session ends, or the server
//! stops.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use kiln_protocol::ids::{ProviderSessionId, RuntimeRequestId};
use kiln_providers::error::{ProviderError, Result};
use kiln_providers::events::{CodexChildRequestEvent, PrivateDetails, ProviderEvent};
use kiln_providers::models::ModelSelection;
use kiln_providers::provider::{ProviderSession, RuntimeRequestResponse, SteerInput, TurnInput};
use tokio::sync::RwLock;

use crate::orchestrator::EventMapper;

pub(crate) struct LiveSession {
    pub instance_id: String,
    pub provider_session_id: ProviderSessionId,
    pub cwd: PathBuf,
    pub native_thread_id: String,
    pub mapper: Mutex<EventMapper>,
    /// The model and options the session runs with.
    selection: Mutex<ModelSelection>,
    session: RwLock<Option<Box<dyn ProviderSession>>>,
    pump: Mutex<Option<tokio::task::AbortHandle>>,
}

impl LiveSession {
    pub fn new(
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
            session: RwLock::new(Some(session)),
            pump: Mutex::new(None),
        }
    }

    /// Whether this session still owns the provider turn (it has not ended).
    pub fn has_turn(&self, provider_turn_id: &str) -> bool {
        self.mapper
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .has_turn(provider_turn_id)
    }

    pub fn set_pump(&self, handle: tokio::task::AbortHandle) {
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

    pub fn selection(&self) -> ModelSelection {
        self.selection
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Changes what the open session runs with, from its next turn on.
    pub async fn apply_model_selection(&self, selection: ModelSelection) -> Result<()> {
        let wanted = selection.clone();
        self.with(|s| Box::pin(s.apply_model_selection(wanted)))
            .await?;
        *self.selection.lock().unwrap_or_else(|e| e.into_inner()) = selection;
        Ok(())
    }

    pub async fn start_turn(&self, input: TurnInput) -> Result<()> {
        self.with(|s| Box::pin(s.start_turn(input))).await
    }

    pub async fn start_wake_turn(&self, input: TurnInput) -> Result<()> {
        self.with(|s| Box::pin(s.start_wake_turn(input))).await
    }

    pub async fn await_background_tasks(
        &self,
        task_ids: Vec<String>,
        awaited: bool,
    ) -> Result<Vec<String>> {
        self.with(|s| Box::pin(s.await_background_tasks(task_ids, awaited)))
            .await
    }

    pub async fn steer_turn(&self, input: SteerInput) -> Result<()> {
        self.with(|s| Box::pin(s.steer_turn(input))).await
    }

    pub async fn interrupt_turn(&self, provider_turn_id: String) -> Result<()> {
        self.with(|s| Box::pin(async move { s.interrupt_turn(&provider_turn_id).await }))
            .await
    }

    pub async fn respond(&self, response: RuntimeRequestResponse) -> Result<()> {
        self.with(|s| Box::pin(s.respond_to_runtime_request(response)))
            .await
    }

    pub async fn mcp_sign_in_start(&self, server: String) -> Result<Option<String>> {
        self.with(|s| Box::pin(async move { s.mcp_sign_in_start(&server).await }))
            .await
    }

    pub async fn mcp_sign_in_complete(&self, server: String, callback_url: String) -> Result<()> {
        self.with(|s| Box::pin(async move { s.mcp_sign_in_complete(&server, &callback_url).await }))
            .await
    }

    /// Stops the provider process and the event pump.
    pub async fn close(&self) {
        if let Some(pump) = self.pump.lock().unwrap().take() {
            pump.abort();
        }
        if let Some(session) = self.session.write().await.take() {
            session.close().await;
        }
    }
}

#[derive(Default)]
pub(crate) struct Sessions {
    live: Mutex<HashMap<String, Arc<LiveSession>>>,
    /// What providers told the server alone about pending requests, by provider session and
    /// request. In memory is enough: a restart cancels live requests.
    private: Mutex<HashMap<(ProviderSessionId, RuntimeRequestId), PrivateDetails>>,
}

impl Sessions {
    pub fn get(&self, thread_id: &str) -> Option<Arc<LiveSession>> {
        self.live.lock().unwrap().get(thread_id).cloned()
    }

    pub fn insert(&self, thread_id: &str, session: Arc<LiveSession>) -> Option<Arc<LiveSession>> {
        self.live
            .lock()
            .unwrap()
            .insert(thread_id.to_owned(), session)
    }

    /// Removes the thread's session only if it is still `session`.
    pub fn remove_if(&self, thread_id: &str, session: &Arc<LiveSession>) -> bool {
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
    pub fn remember(&self, session: &ProviderSessionId, event: &ProviderEvent) {
        let request = match event {
            ProviderEvent::RuntimeRequestUpdated { runtime_request } => runtime_request,
            ProviderEvent::CodexSubagentRequest { event, .. } => match &**event {
                CodexChildRequestEvent::Request(request) => request,
                CodexChildRequestEvent::Item(_) => return,
            },
            _ => return,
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

    pub fn drain(&self) -> Vec<(String, Arc<LiveSession>)> {
        self.live.lock().unwrap().drain().collect()
    }
}
