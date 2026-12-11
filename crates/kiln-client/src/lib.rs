//! Connection runtime for T3 servers: pair with any T3 server (ours or a real T3 Code one),
//! keep a supervised connection to each, and maintain local projections of its shell and threads.
//! UI-agnostic (tokio only); a UI bridges [`observable::Observable`]s to its own notifications.
//!
//! Layers, bottom up:
//!
//! - [`session`]: one RPC session over a socket: request ids, unary calls, streams with an `Ack`
//!   per consumed chunk, interrupts, ping/timeout, frame-part reassembly. Socket-agnostic
//!   ([`session::SocketIo`]); [`ws`] adapts a real WebSocket.
//! - [`pairing`] and [`credentials`]: pairing link / host + code → bearer token →
//!   [`credentials::EnvironmentRecord`], kept in a [`credentials::CredentialStore`].
//! - [`connection`]: descriptor check → WS ticket → `/ws` → first config snapshot = ready.
//! - [`supervisor`]: the one retry owner per environment; observable
//!   [`supervisor::ConnectionState`].
//! - [`shell`] / [`thread`] / [`reducer`]: the projections and how stream items are applied.
//! - [`terminal`]: typed helpers for the server-side terminal methods.
//! - [`environment`]: one environment's client (connection + shell + thread subscriptions +
//!   mutations); [`registry`]: all environments, keyed by environment id.
//!
//! ```no_run
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! use std::sync::Arc;
//! use kiln_client::{connection::WsConnector, credentials::FileCredentialStore,
//!     pairing::{ClientIdentity, PairingTarget}, registry::EnvironmentRegistry,
//!     supervisor::BackoffPolicy};
//!
//! let registry = EnvironmentRegistry::new(
//!     Arc::new(FileCredentialStore::new("/path/to/environments")),
//!     Arc::new(WsConnector::default()),
//!     BackoffPolicy::default(),
//! );
//! registry.load()?; // reconnect to every stored environment
//! let target = PairingTarget::parse("https://host:3773/pair#token=ABCDEFGH2345")?;
//! let env = registry.pair(&target, &ClientIdentity::default()).await?;
//! let mut changes = env.shell().subscribe();
//! while changes.changed().await {
//!     println!("{} threads", env.shell().read().threads.len());
//! }
//! # Ok(()) }
//! ```

pub mod access;
pub mod access_requests;
pub mod attachments;
pub mod connection;
pub mod credentials;
pub mod discovery;
pub mod environment;
mod http;
pub mod import;
pub mod linked;
pub mod observable;
pub mod pairing;
pub mod peer_links;
pub mod reducer;
pub mod registry;
pub mod scheduled;
pub mod session;
pub mod shell;
mod subscription;
pub mod supervisor;
pub mod terminal;
pub mod thread;
pub mod usage;
pub mod ws;
