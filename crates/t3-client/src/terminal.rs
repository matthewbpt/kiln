//! Typed helpers for the terminal RPC methods (`terminal.*`, `subscribeTerminalMetadata`) over an
//! [`RpcSession`]. The terminals live on the server; this is how a client drives them.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use t3_protocol::terminal::{
    TerminalAttachStreamEvent, TerminalError, TerminalMetadataStreamEvent, TerminalSessionSnapshot,
};

use crate::session::{RpcError, RpcSession, RpcStream};

/// Why a terminal call failed.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum TerminalClientError {
    /// The server refused with one of the terminal errors.
    #[error("{0}")]
    Terminal(TerminalError),
    /// Anything else: scope, defect, disconnect.
    #[error(transparent)]
    Rpc(RpcError),
    /// The server sent something that is not a terminal frame.
    #[error("undecodable terminal frame: {0}")]
    Decode(String),
}

impl From<RpcError> for TerminalClientError {
    fn from(error: RpcError) -> Self {
        if let RpcError::Fail(value) = &error
            && let Ok(terminal) = serde_json::from_value::<TerminalError>(value.clone())
        {
            return TerminalClientError::Terminal(terminal);
        }
        TerminalClientError::Rpc(error)
    }
}

/// A terminal: a thread's terminal id, such as `term-1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalRef {
    pub thread_id: String,
    pub terminal_id: String,
}

impl TerminalRef {
    pub fn new(thread_id: impl Into<String>, terminal_id: impl Into<String>) -> Self {
        TerminalRef {
            thread_id: thread_id.into(),
            terminal_id: terminal_id.into(),
        }
    }

    fn payload(&self) -> Value {
        json!({"threadId": self.thread_id, "terminalId": self.terminal_id})
    }
}

/// How to start a terminal (`terminal.open` and `terminal.attach`).
#[derive(Debug, Clone, Default)]
pub struct LaunchOptions {
    pub cwd: Option<String>,
    pub worktree_path: Option<String>,
    pub cols: Option<u16>,
    pub rows: Option<u16>,
    pub env: BTreeMap<String, String>,
    /// `attach` only: a terminal closed meanwhile stays closed.
    pub resume: bool,
    /// `attach` only: start a terminal whose shell has exited.
    pub restart_if_not_running: bool,
    /// `attach` only: the most history the snapshot should carry.
    pub max_history_bytes: Option<u64>,
}

impl LaunchOptions {
    pub fn in_dir(cwd: impl Into<String>) -> Self {
        LaunchOptions {
            cwd: Some(cwd.into()),
            ..Default::default()
        }
    }

    pub fn size(mut self, cols: u16, rows: u16) -> Self {
        self.cols = Some(cols);
        self.rows = Some(rows);
        self
    }

    fn payload(&self, terminal: &TerminalRef) -> Value {
        let mut payload = terminal.payload();
        let map = payload.as_object_mut().expect("object");
        if let Some(cwd) = &self.cwd {
            map.insert("cwd".into(), json!(cwd));
        }
        if let Some(path) = &self.worktree_path {
            map.insert("worktreePath".into(), json!(path));
        }
        if let Some(cols) = self.cols {
            map.insert("cols".into(), json!(cols));
        }
        if let Some(rows) = self.rows {
            map.insert("rows".into(), json!(rows));
        }
        if !self.env.is_empty() {
            map.insert("env".into(), json!(self.env));
        }
        if self.resume {
            map.insert("resume".into(), json!(true));
        }
        if self.restart_if_not_running {
            map.insert("restartIfNotRunning".into(), json!(true));
        }
        if let Some(bytes) = self.max_history_bytes {
            map.insert("maxHistoryBytes".into(), json!(bytes));
        }
        payload
    }
}

/// The terminal methods of one connected environment.
#[derive(Clone)]
pub struct TerminalClient {
    session: RpcSession,
}

impl TerminalClient {
    pub fn new(session: RpcSession) -> Self {
        TerminalClient { session }
    }

    /// `terminal.open`: starts the terminal, or returns the running one.
    pub async fn open(
        &self,
        terminal: &TerminalRef,
        options: &LaunchOptions,
    ) -> Result<TerminalSessionSnapshot, TerminalClientError> {
        let value = self
            .session
            .call("terminal.open", options.payload(terminal))
            .await?;
        serde_json::from_value(value).map_err(|e| TerminalClientError::Decode(e.to_string()))
    }

    /// `terminal.write`: `data` is typed input (UTF-8).
    pub async fn write(
        &self,
        terminal: &TerminalRef,
        data: &str,
    ) -> Result<(), TerminalClientError> {
        let mut payload = terminal.payload();
        payload["data"] = json!(data);
        self.session.call("terminal.write", payload).await?;
        Ok(())
    }

    /// `terminal.write` with `reply: true`: a renderer's answer to a terminal query.
    pub async fn reply(
        &self,
        terminal: &TerminalRef,
        data: &str,
    ) -> Result<(), TerminalClientError> {
        let mut payload = terminal.payload();
        payload["data"] = json!(data);
        payload["reply"] = json!(true);
        self.session.call("terminal.write", payload).await?;
        Ok(())
    }

    /// `terminal.resize`.
    pub async fn resize(
        &self,
        terminal: &TerminalRef,
        cols: u16,
        rows: u16,
    ) -> Result<(), TerminalClientError> {
        let mut payload = terminal.payload();
        payload["cols"] = json!(cols);
        payload["rows"] = json!(rows);
        self.session.call("terminal.resize", payload).await?;
        Ok(())
    }

    /// `terminal.clear`: forgets the terminal's replay history.
    pub async fn clear(&self, terminal: &TerminalRef) -> Result<(), TerminalClientError> {
        self.session.call("terminal.clear", terminal.payload()).await?;
        Ok(())
    }

    /// `terminal.close`: stops the terminal's shell and removes it.
    pub async fn close(&self, terminal: &TerminalRef) -> Result<(), TerminalClientError> {
        self.session.call("terminal.close", terminal.payload()).await?;
        Ok(())
    }

    /// `terminal.close` for every terminal of a thread.
    pub async fn close_thread(&self, thread_id: &str) -> Result<(), TerminalClientError> {
        self.session
            .call("terminal.close", json!({"threadId": thread_id}))
            .await?;
        Ok(())
    }

    /// `terminal.attach`: a snapshot, then the output and lifecycle of the terminal. Starts it
    /// when `options` has a cwd and it does not exist. Dropping the stream detaches.
    pub fn attach(&self, terminal: &TerminalRef, options: &LaunchOptions) -> TerminalEvents {
        TerminalEvents {
            stream: self
                .session
                .stream("terminal.attach", options.payload(terminal)),
        }
    }

    /// `terminal.observe`: like `attach` for a terminal that must exist, without resizing it.
    pub fn observe(&self, terminal: &TerminalRef) -> TerminalEvents {
        TerminalEvents {
            stream: self.session.stream("terminal.observe", terminal.payload()),
        }
    }

    /// `subscribeTerminalMetadata`: every terminal of the server, then its changes.
    pub fn metadata(&self) -> MetadataEvents {
        MetadataEvents {
            stream: self.session.stream("subscribeTerminalMetadata", json!({})),
        }
    }
}

/// Items of `attach` / `observe`.
pub struct TerminalEvents {
    stream: RpcStream,
}

impl TerminalEvents {
    pub async fn next(&mut self) -> Option<Result<TerminalAttachStreamEvent, TerminalClientError>> {
        decode(self.stream.next().await)
    }
}

/// Items of the metadata subscription.
pub struct MetadataEvents {
    stream: RpcStream,
}

impl MetadataEvents {
    pub async fn next(&mut self) -> Option<Result<TerminalMetadataStreamEvent, TerminalClientError>> {
        decode(self.stream.next().await)
    }
}

fn decode<T: serde::de::DeserializeOwned>(
    item: Option<Result<Value, RpcError>>,
) -> Option<Result<T, TerminalClientError>> {
    Some(match item? {
        Ok(value) => serde_json::from_value(value).map_err(|e| TerminalClientError::Decode(e.to_string())),
        Err(error) => Err(error.into()),
    })
}
