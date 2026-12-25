//! Provider core (traits, runtime events, pending requests, NDJSON transport, replay harness,
//! model catalog types) and the Claude Code adapter. Independent of `kiln-protocol`: the
//! orchestrator maps these events onto wire types.

pub mod acp;
pub mod antigravity;
pub mod background;
pub mod capabilities;
pub mod claude;
pub mod cli;
pub mod codex;
pub mod error;
pub mod events;
pub mod jsonrpc;
pub mod models;
mod oauth;
pub mod pending;
pub mod process;
pub mod provider;
pub mod replay;
pub mod skills;
pub mod text_generation;
pub mod transport;
pub mod vibe;

pub use error::{ProviderError, Result};
