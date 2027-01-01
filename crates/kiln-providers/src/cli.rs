//! What a Terminal thread's CLI does, whichever way it is learned: from Claude Code's hooks
//! ([`crate::claude::hooks`]), or from the server that Codex's CLI attaches to
//! ([`ProviderInstance::attach_cli`]).
//!
//! [`ProviderInstance::attach_cli`]: crate::provider::ProviderInstance::attach_cli

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::{mpsc, oneshot};

use crate::background::WakeNotice;
use crate::error::Result;
use crate::events::{ProviderEvent, RuntimeRequest, RuntimeRequestStatus};
use crate::models::ModelSelection;
use crate::provider::{McpServerConfig, NativeThread, RuntimePolicy, RuntimeRequestResponse};
use crate::transport::LaunchSpec;

/// Something the CLI did, to be carried out for the thread, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Capture the next turn's baseline before acknowledging a Claude prompt whose author
    /// will be known only after it is released.
    PrepareTurn,
    /// The CLI begins a turn. Events that name `provider_turn_id` follow.
    StartTurn {
        provider_turn_id: String,
        native_thread_id: String,
        /// What the user typed, or what the agent was told if `wake` is there.
        prompt: String,
        /// The agent began the turn by itself, because of this.
        wake: Option<WakeNotice>,
    },
    /// The running turn read another message.
    Steer {
        provider_turn_id: String,
        text: String,
    },
    Event(Box<ProviderEvent>),
    /// The CLI went on in another conversation, which steps after this one are about.
    SessionChanged {
        native_thread_id: String,
        why: SessionChange,
    },
    /// A permission request or question the CLI raised (a pending request among the events) no
    /// longer waits: it was `answered` in the terminal, nobody says how, or whoever asked is gone. Those of a turn that ends go with it.
    RequestOver {
        request_id: String,
        answered: bool,
    },
    /// The CLI is used, but what it does does not reach Kiln: nothing of it can be recorded.
    NotReporting,
}

impl Step {
    /// The permission request or question this raises.
    pub fn request(&self) -> Option<&RuntimeRequest> {
        let Step::Event(event) = self else {
            return None;
        };
        event
            .request()
            .filter(|request| request.status == RuntimeRequestStatus::Pending)
    }
}

/// Why the CLI is in another conversation than before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionChange {
    /// `/clear` (Codex: `/new` too): a new one, which knows nothing of the last.
    Cleared,
    /// `/resume`: one from before.
    Resumed,
    /// The one the thread was in is no longer there, so Kiln started a new one.
    Lost,
    /// The CLI did not say, or made a copy.
    Other,
}

/// A [`Step`] of a CLI that attaches to its provider's server.
#[derive(Debug)]
pub struct Reported {
    pub step: Step,
    /// The CLI's turn waits for this, for [`AttachCli::hold`] at most.
    pub recorded: Option<oneshot::Sender<()>>,
}

/// Whose conversation a native id is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// No Kiln thread's.
    Nobody,
    /// The thread's own, now or before.
    ThisThread,
    /// A subagent's of the thread.
    Subagent,
    /// Another Kiln thread's, or a subagent's of one.
    AnotherThread,
}

/// Knows the conversations of every Kiln thread.
#[async_trait]
pub trait Owners: Send + Sync {
    async fn owner(&self, native_thread_id: &str) -> Owner;
    /// The CLI is about to go on in a conversation that is nobody's: no other thread's may until
    /// this is dropped, or [`Self::release`]d. `false`: another thread's came first.
    async fn reserve(&self, native_thread_id: &str) -> bool;
    /// The CLI did not go there.
    fn release(&self, native_thread_id: &str);
}

/// One launch of a CLI that attaches to the server Kiln already runs for the provider.
#[derive(Clone)]
pub struct AttachCli {
    /// The app thread id; exported to the agent as `T3CODE_THREAD_ID`.
    pub thread_id: String,
    pub title: String,
    pub cwd: PathBuf,
    pub model_selection: ModelSelection,
    pub runtime_policy: RuntimePolicy,
    pub native_thread: NativeThread,
    /// What the user typed before the CLI opened.
    pub first_prompt: Option<String>,
    /// T3's own MCP server for this thread, with this launch's token.
    pub mcp: Option<McpServerConfig>,
    /// Given to the agent with the first prompt of each conversation.
    pub instructions: Option<String>,
    /// An empty folder of this launch alone, which only the user can read.
    pub private_dir: PathBuf,
    /// The longest a turn waits for its start to be recorded.
    pub hold: Duration,
    pub owners: Arc<dyn Owners>,
}

/// A conversation Kiln follows, ready for the CLI that [`Self::launch`] starts.
pub struct AttachedCli {
    pub launch: LaunchSpec,
    /// The conversation, which the provider may have named itself.
    pub native_thread_id: String,
    /// What happens in it. Ends when the provider's server does, or after [`CliControl::close`].
    pub steps: mpsc::UnboundedReceiver<Reported>,
    pub control: Arc<dyn CliControl>,
}

/// Acts on the conversation beside the CLI, which sees what is done.
#[async_trait]
pub trait CliControl: Send + Sync {
    async fn interrupt_turn(&self, provider_turn_id: &str) -> Result<()>;
    /// An answer to this request is on its way, so the CLI's own no longer counts. `false`: that
    /// one came first.
    fn claim_answer(&self, request_id: &str) -> bool;
    /// It is not, after all.
    fn release_answer(&self, request_id: &str);
    async fn respond(&self, response: RuntimeRequestResponse) -> Result<()>;
    /// The CLI is gone: stops a turn still running and lets go of the conversation.
    async fn close(&self);
}
