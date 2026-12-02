//! Orchestration v2 wire types (`packages/contracts/src/orchestrationV2.ts`).
//!
//! Field names and optionality follow the TypeScript schemas exactly; see
//! [`crate::serde_util`] for how `Schema.optional` and `Schema.NullOr` map to `Option`.
//! Nested structures this build does not interpret are kept as raw [`serde_json::Value`], so
//! they survive a decode and re-encode unchanged.

mod command;
mod common;
mod event;
mod issue;
mod provider;
mod pull_request;
mod records;
mod run;
mod search;
mod shell;
mod stream;
mod thread;
mod turn_item;

pub use command::*;
pub use common::*;
pub use event::*;
pub use issue::*;
pub use provider::*;
pub use pull_request::*;
pub use records::*;
pub use run::*;
pub use search::*;
pub use shell::*;
pub use stream::*;
pub use thread::*;
pub use turn_item::*;
