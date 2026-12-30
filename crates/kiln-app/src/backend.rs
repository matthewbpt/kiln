//! The seam between the UI and wherever threads live.
//!
//! [`Backend`] is deliberately tiny: a stream of [`Update`]s (starting with a
//! [`Snapshot`](crate::model::Snapshot)) and a sink for [`Command`]s. The real implementation will
//! wrap `kiln-client`; until then [`DemoBackend`](crate::demo::DemoBackend) fakes a server in
//! memory.

use crate::model::{Command, EnvironmentId, ThreadId, Update};
use crate::terminal::remote::RemoteLink;

pub trait Backend: 'static {
    /// Opens the update stream. The first update is an [`Update::Snapshot`].
    fn subscribe(&self) -> async_channel::Receiver<Update>;
    /// Forwards a user intent (send, stop, approval response, new thread).
    fn execute(&self, command: Command);
    /// The thread the UI is showing (or none). A backend that streams thread detail
    /// subscribes to exactly this one and drops the previous subscription.
    fn select_thread(&self, _thread: Option<ThreadId>) {}
    /// The children of the shown thread that wait on the user (all of them, each time). A
    /// backend that streams thread detail reads these too and reports what each asks as
    /// [`Update::RequestsLoaded`].
    fn watch_requests(&self, _threads: Vec<ThreadId>) {}
    /// Opens Telegram configuration against a server that advertises it.
    /// No default: a wrapper that forgot to forward it would leave Settings loading for ever.
    fn telegram_session(
        &self,
        environment: &EnvironmentId,
    ) -> Option<kiln_client::session::RpcSession>;
    /// Attaches to a terminal that runs on a server (starting it in `request.cwd` if needed).
    /// `None` when this backend has no servers to run one on.
    fn open_terminal(&self, _request: TerminalRequest) -> Option<RemoteLink> {
        None
    }
}

/// A server-side terminal to attach to: a thread's terminal, `term-N`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalRequest {
    pub environment_id: EnvironmentId,
    pub thread_id: ThreadId,
    pub terminal_id: String,
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
}
