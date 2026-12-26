//! Server-side terminals: PTYs the server owns and streams to any client over RPC.

pub mod history;
mod manager;
pub mod pty;
mod rpc;

pub use manager::agent::{AgentExit, AgentLaunch, AgentNews, AgentRun, AgentStartError};
pub use manager::{ManagerOptions, Subscription, TerminalManager};
pub(crate) use rpc::register;
