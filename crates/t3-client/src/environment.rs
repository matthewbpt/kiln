//! Everything the client knows about one environment: its connection, shell projection, thread
//! subscriptions and mutations.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use serde_json::Value;
use t3_protocol::ids::ThreadId;
use t3_protocol::orchestration::{Command, DispatchCommandResult};
use t3_protocol::server_config::ServerConfig;
use tokio::task::JoinHandle;

use crate::connection::Connector;
use crate::credentials::EnvironmentRecord;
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

pub struct EnvironmentClient {
    record: Mutex<EnvironmentRecord>,
    supervisor: Supervisor,
    shell: Observable<ShellState>,
    shell_task: JoinHandle<()>,
    threads: Mutex<HashMap<ThreadId, Weak<ThreadInner>>>,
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
            supervisor,
            shell,
            shell_task,
            threads: Mutex::new(HashMap::new()),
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
