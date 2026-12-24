//! Everything the client knows about one environment: its connection, shell projection, thread
//! subscriptions and mutations.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use kiln_protocol::ids::ThreadId;
use kiln_protocol::orchestration::{Command, DispatchCommandResult};
use kiln_protocol::server_config::ServerConfig;
use serde_json::Value;
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

use crate::access::{self, AccessState};
use crate::connection::{self, Connector};
use crate::credentials::EnvironmentRecord;
use crate::linked::{HistoryPage, LinkedThreadState};
use crate::observable::Observable;
use crate::session::{RpcError, RpcSession, SessionClosed};
use crate::shell::ShellState;
use crate::subscription;
use crate::supervisor::{BackoffPolicy, ConnectionState, Supervisor};
use crate::thread::ThreadState;

/// Why a mutation did not go through. Mutations are never replayed after a reconnect: whether a
/// command that died with its connection took effect is for the caller to find out from state.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum MutationError {
    #[error("not connected")]
    NotConnected,
    /// The connection dropped before the answer arrived. The command may or may not have run.
    #[error("connection lost before the server answered: {0}")]
    Disconnected(SessionClosed),
    /// The server refused the request (typed error, e.g. a rejected command).
    #[error("{message}")]
    Rejected { message: String, error: Value },
    /// The server failed the request with a defect (unknown method, bad payload).
    #[error("server defect: {0}")]
    Defect(Value),
    #[error("the request was interrupted")]
    Interrupted,
    #[error("could not decode the server's answer: {0}")]
    Decode(String),
}

impl From<RpcError> for MutationError {
    fn from(error: RpcError) -> Self {
        match error {
            RpcError::Fail(error) => MutationError::Rejected {
                message: error
                    .get("message")
                    .and_then(Value::as_str)
                    .map_or_else(|| error.to_string(), str::to_owned),
                error,
            },
            RpcError::Die(defect) => MutationError::Defect(defect),
            RpcError::Interrupted => MutationError::Interrupted,
            RpcError::Disconnected(reason) => MutationError::Disconnected(reason),
        }
    }
}

struct ThreadInner {
    state: Observable<ThreadState>,
    task: JoinHandle<()>,
}

impl Drop for ThreadInner {
    fn drop(&mut self) {
        // Dropping the stream inside the task sends the server an `Interrupt`.
        self.task.abort();
    }
}

/// A live subscription to one thread. Clones share it; the stream is interrupted when the last
/// one is dropped.
#[derive(Clone)]
pub struct ThreadSubscription {
    inner: Arc<ThreadInner>,
}

impl ThreadSubscription {
    pub fn state(&self) -> &Observable<ThreadState> {
        &self.inner.state
    }
}

struct LinkedInner {
    state: Observable<LinkedThreadState>,
    task: JoinHandle<()>,
    /// Asks the stream again now: skips the wait, or restarts a stream that gave up.
    retry: Arc<Notify>,
    sessions: watch::Receiver<Option<RpcSession>>,
}

impl Drop for LinkedInner {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct ScheduledInner {
    state: Observable<crate::scheduled::ScheduledTasksState>,
    task: JoinHandle<()>,
}

impl Drop for ScheduledInner {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A live read of a thread in a linked environment, through this environment
/// (`peerLinks.subscribeThread`). Clones share it; the stream is interrupted when the last one
/// is dropped.
#[derive(Clone)]
pub struct LinkedThreadSubscription {
    inner: Arc<LinkedInner>,
}

impl LinkedThreadSubscription {
    pub fn state(&self) -> &Observable<LinkedThreadState> {
        &self.inner.state
    }

    /// Asks for the thread again now, after the read failed or while it waits to try again.
    pub fn retry(&self) {
        self.inner.retry.notify_one();
    }

    /// Reads the turns before the ones held (`peerLinks.threadHistoryPage`). Does nothing while
    /// a page is loading or none is left. Needs a Tokio runtime context.
    pub fn load_earlier(&self) {
        let state = self.inner.state.clone();
        let Some(cursor) = state.update(|s| {
            let cursor = s.next_page();
            (cursor.is_some(), cursor)
        }) else {
            return;
        };
        let session = self
            .inner
            .sessions
            .borrow()
            .clone()
            .filter(|session| !session.is_closed());
        let (environment_id, thread_id) = {
            let held = state.read();
            (held.environment_id.clone(), held.thread_id.clone())
        };
        tokio::spawn(async move {
            let page = async {
                let payload = serde_json::json!({
                    "environmentId": environment_id,
                    "threadId": thread_id,
                    "cursor": cursor,
                });
                let value = session?
                    .call("peerLinks.threadHistoryPage", payload)
                    .await
                    .ok()?;
                serde_json::from_value::<HistoryPage>(value).ok()
            }
            .await
            .ok_or(());
            state.update(|s| {
                s.apply_page(&cursor, page);
                (true, ())
            });
        });
    }
}

/// A live subscription to the environment's scheduled tasks. Clones share it; the stream is
/// interrupted when the last one is dropped.
#[derive(Clone)]
pub struct ScheduledTasksSubscription {
    inner: Arc<ScheduledInner>,
}

impl ScheduledTasksSubscription {
    pub fn state(&self) -> &Observable<crate::scheduled::ScheduledTasksState> {
        &self.inner.state
    }
}

struct AccessInner {
    state: Observable<AccessState>,
    task: JoinHandle<()>,
}

impl Drop for AccessInner {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A live subscription to who has access to the environment. Clones share it; the stream is
/// interrupted when the last one is dropped.
#[derive(Clone)]
pub struct AccessSubscription {
    inner: Arc<AccessInner>,
}

impl AccessSubscription {
    pub fn state(&self) -> &Observable<AccessState> {
        &self.inner.state
    }
}

pub struct EnvironmentClient {
    record: Mutex<EnvironmentRecord>,
    pub(crate) http: reqwest::Client,
    access: Mutex<Weak<AccessInner>>,
    scheduled: Mutex<Weak<ScheduledInner>>,
    supervisor: Supervisor,
    shell: Observable<ShellState>,
    shell_task: JoinHandle<()>,
    threads: Mutex<HashMap<ThreadId, Weak<ThreadInner>>>,
    linked: Mutex<HashMap<(String, ThreadId), Weak<LinkedInner>>>,
}

impl EnvironmentClient {
    /// Starts connecting and subscribes to the shell as soon as a session is ready.
    pub fn start(
        record: EnvironmentRecord,
        connector: Arc<dyn Connector>,
        policy: BackoffPolicy,
    ) -> EnvironmentClient {
        let supervisor = Supervisor::spawn(record.clone(), connector, policy);
        let shell = Observable::new(ShellState::default());
        let shell_task = subscription::spawn(shell.clone(), supervisor.session());
        EnvironmentClient {
            record: Mutex::new(record),
            http: reqwest::Client::new(),
            access: Mutex::new(Weak::new()),
            scheduled: Mutex::new(Weak::new()),
            supervisor,
            shell,
            shell_task,
            threads: Mutex::new(HashMap::new()),
            linked: Mutex::new(HashMap::new()),
        }
    }

    pub fn environment_id(&self) -> String {
        self.record.lock().unwrap().environment_id.clone()
    }

    pub fn record(&self) -> EnvironmentRecord {
        self.record.lock().unwrap().clone()
    }

    pub fn connection_state(&self) -> &Observable<ConnectionState> {
        self.supervisor.state()
    }

    /// The server's config; survives reconnects.
    pub fn config(&self) -> &Observable<Option<ServerConfig>> {
        self.supervisor.config()
    }

    /// Makes the providers a `server.refreshProviders` call answered with part of the config,
    /// so everyone who reads it sees them: the config stream is silent when nothing changed.
    pub fn apply_refreshed_providers(&self, answered: &[serde_json::Value]) {
        self.config().update(|config| {
            let changed = connection::apply_refreshed_providers(config.as_mut(), answered);
            (changed, ())
        });
    }

    /// The sidebar projection: projects and thread summaries.
    pub fn shell(&self) -> &Observable<ShellState> {
        &self.shell
    }

    /// Subscribes to one thread's detail. Subscribing again while a handle is alive shares it.
    pub fn subscribe_thread(&self, thread_id: &ThreadId) -> ThreadSubscription {
        let mut threads = self.threads.lock().unwrap();
        if let Some(inner) = threads.get(thread_id).and_then(Weak::upgrade) {
            return ThreadSubscription { inner };
        }
        let state = Observable::new(ThreadState::new(thread_id.clone()));
        let task = subscription::spawn(state.clone(), self.supervisor.session());
        let inner = Arc::new(ThreadInner { state, task });
        threads.insert(thread_id.clone(), Arc::downgrade(&inner));
        threads.retain(|_, weak| weak.strong_count() > 0);
        ThreadSubscription { inner }
    }

    /// Reads a thread of the linked environment `environment_id` through this one
    /// (`peerLinks.subscribeThread`). Subscribing again while a handle is alive shares it.
    pub fn subscribe_linked_thread(
        &self,
        environment_id: &str,
        thread_id: &ThreadId,
    ) -> LinkedThreadSubscription {
        let key = (environment_id.to_owned(), thread_id.clone());
        let mut linked = self.linked.lock().unwrap();
        if let Some(inner) = linked.get(&key).and_then(Weak::upgrade) {
            return LinkedThreadSubscription { inner };
        }
        let state = Observable::new(LinkedThreadState::new(environment_id, thread_id.clone()));
        let retry = Arc::new(Notify::new());
        let sessions = self.supervisor.session();
        let task = subscription::spawn_with(state.clone(), sessions.clone(), Some(retry.clone()));
        let inner = Arc::new(LinkedInner {
            state,
            task,
            retry,
            sessions,
        });
        linked.insert(key, Arc::downgrade(&inner));
        linked.retain(|_, weak| weak.strong_count() > 0);
        LinkedThreadSubscription { inner }
    }

    /// Subscribes to the environment's access list (`subscribeAuthAccess`, needs `access:read`).
    /// Subscribing again while a handle is alive shares it.
    pub fn subscribe_access(&self) -> AccessSubscription {
        let mut slot = self.access.lock().unwrap();
        if let Some(inner) = slot.upgrade() {
            return AccessSubscription { inner };
        }
        let state = Observable::new(AccessState::default());
        let task = subscription::spawn(state.clone(), self.supervisor.session());
        let inner = Arc::new(AccessInner { state, task });
        *slot = Arc::downgrade(&inner);
        AccessSubscription { inner }
    }

    /// Subscribes to the environment's access requests (Kiln-only `kiln.accessRequests.subscribe`,
    /// needs `access:read`). Each call opens its own stream.
    pub fn subscribe_access_requests(&self) -> crate::access_requests::AccessRequestsSubscription {
        let state = Observable::new(crate::access_requests::AccessRequestsState::default());
        let task = subscription::spawn(state.clone(), self.supervisor.session());
        crate::access_requests::AccessRequestsSubscription {
            inner: Arc::new(crate::access_requests::AccessRequestsInner { state, task }),
        }
    }

    /// Subscribes to the environment's scheduled tasks (`scheduledTasks.subscribe`). Subscribing
    /// again while a handle is alive shares it.
    pub fn subscribe_scheduled_tasks(&self) -> ScheduledTasksSubscription {
        let mut slot = self.scheduled.lock().unwrap();
        if let Some(inner) = slot.upgrade() {
            return ScheduledTasksSubscription { inner };
        }
        let state = Observable::new(crate::scheduled::ScheduledTasksState::default());
        let task = subscription::spawn(state.clone(), self.supervisor.session());
        let inner = Arc::new(ScheduledInner { state, task });
        *slot = Arc::downgrade(&inner);
        ScheduledTasksSubscription { inner }
    }

    /// Mints a one-time pairing code (`POST /api/auth/pairing-token`, needs `access:write`).
    pub async fn create_pairing_credential(
        &self,
        label: Option<String>,
    ) -> Result<kiln_protocol::auth::AuthPairingCredentialResult, MutationError> {
        let record = self.record();
        access::create_pairing_credential(&self.http, &record.base_url, &record.token, label).await
    }

    /// Cancels an unused pairing code; `false` when it was already gone.
    pub async fn revoke_pairing_link(&self, id: &str) -> Result<bool, MutationError> {
        let record = self.record();
        access::revoke_pairing_link(&self.http, &record.base_url, &record.token, id).await
    }

    /// Ends a paired device's session; `false` when it was already gone.
    pub async fn revoke_client_session(&self, session_id: &str) -> Result<bool, MutationError> {
        let record = self.record();
        access::revoke_client(&self.http, &record.base_url, &record.token, session_id).await
    }

    /// Ends every device session but this client's; how many it ended.
    pub async fn revoke_other_client_sessions(&self) -> Result<u64, MutationError> {
        let record = self.record();
        access::revoke_other_clients(&self.http, &record.base_url, &record.token).await
    }

    /// `orchestration.dispatchCommand`: returns the commit sequence.
    pub async fn dispatch(
        &self,
        command: &Command,
    ) -> Result<DispatchCommandResult, MutationError> {
        let payload =
            serde_json::to_value(command).map_err(|e| MutationError::Decode(e.to_string()))?;
        let value = self.call("orchestration.dispatchCommand", payload).await?;
        serde_json::from_value(value).map_err(|e| MutationError::Decode(e.to_string()))
    }

    /// `orchestration.launchThread` (new thread, optionally with a first message). The payload
    /// is `OrchestrationV2ThreadLaunchInput`; the result is returned as the server sent it.
    pub async fn launch_thread(&self, input: Value) -> Result<Value, MutationError> {
        self.call("orchestration.launchThread", input).await
    }

    /// Any unary method on the current session. Fails fast when not connected.
    pub async fn call(&self, tag: &str, payload: Value) -> Result<Value, MutationError> {
        let session = self.session().ok_or(MutationError::NotConnected)?;
        Ok(session.call(tag, payload).await?)
    }

    /// The current session, if one is ready (for calls this API does not wrap).
    pub fn session(&self) -> Option<RpcSession> {
        self.supervisor
            .session()
            .borrow()
            .clone()
            .filter(|session| !session.is_closed())
    }

    /// The terminal methods on the current session, if one is ready.
    pub fn terminals(&self) -> Option<crate::terminal::TerminalClient> {
        self.session().map(crate::terminal::TerminalClient::new)
    }

    /// Retry now (leaves backoff and `AuthFailed`).
    pub fn wake(&self) {
        self.supervisor.wake();
    }

    /// Replaces the credentials after a re-pair.
    pub fn set_record(&self, record: EnvironmentRecord) {
        *self.record.lock().unwrap() = record.clone();
        self.supervisor.set_record(record);
    }

    pub fn stop(&self) {
        self.supervisor.stop();
    }
}

impl Drop for EnvironmentClient {
    fn drop(&mut self) {
        self.shell_task.abort();
        self.supervisor.stop();
    }
}
