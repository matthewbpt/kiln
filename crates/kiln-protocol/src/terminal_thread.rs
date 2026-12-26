//! Terminal threads (Kiln-only): a thread whose agent is the provider's own CLI, run by the server
//! in the thread's reserved terminal ([`crate::terminal::AGENT_TERMINAL_ID`]).
//!
//! What a thread runs in is its *surface*. It is Kiln's own state, read and set through these RPCs
//! alone: no T3 event, record or enum says anything of it.

use serde::{Deserialize, Serialize};

use crate::ids::ThreadId;
use crate::orchestration::{
    CreationSource, InteractionMode, ModelSelection, RuntimeMode, WorkspaceStrategy,
};

/// The environment capability whose value is a [`Support`]. Absent from T3's servers and from
/// Kiln's before Terminal threads.
pub const CAPABILITY: &str = "kilnTerminalThreads";
/// [`LaunchInput`] to [`Launched`].
pub const LAUNCH: &str = "kiln.terminalThreads.launch";
/// [`SurfaceInput`] to [`SurfaceResult`].
pub const SURFACE: &str = "kiln.terminalThreads.surface";
/// [`ResumeInput`] to [`Resumed`].
pub const RESUME: &str = "kiln.terminalThreads.resume";
/// The `_tag` of these RPCs' errors, which carry a `message`.
pub const ERROR_TAG: &str = "KilnTerminalThreadError";

/// What a message to a Terminal thread is refused with, whoever sends it.
pub const MESSAGE_REFUSED: &str = "This thread runs in the terminal. Open its terminal to reply.";
/// Why a permission request or question of a Terminal thread can't be answered from elsewhere.
pub const ANSWER_REFUSED: &str = "This thread runs in the terminal. Open its terminal to answer.";
/// What rewinding a Terminal thread is refused with.
pub const REWIND_REFUSED: &str =
    "This thread runs in the terminal. Open its terminal to rewind the conversation.";
/// What another model or provider for a Terminal thread is refused with.
pub const MODEL_REFUSED: &str = "This thread runs in the terminal. Open its terminal to change the model. The provider can't be changed.";
/// What resuming a Terminal thread by itself after a usage limit is refused with.
pub const RESUME_REFUSED: &str =
    "This thread runs in the terminal. Open its terminal to continue after the limit resets.";
/// Why a scheduled task can't be set up on a Terminal thread.
pub const SCHEDULE_REFUSED: &str = "That thread runs in the terminal, so scheduled tasks can't send to it. Pick another destination.";

/// Chosen when a thread is created and never changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Surface {
    #[default]
    Chat,
    Terminal,
}

/// Where Terminal threads are possible.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Support {
    /// The provider drivers with a CLI that Kiln can run. Any of their instances will do, but for
    /// those in `except`.
    pub drivers: Vec<String>,
    /// Provider instances of these drivers whose CLI can't be run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub except: Vec<String>,
}

impl Support {
    /// Whether a new thread of this provider instance can run in the terminal.
    pub fn offers(&self, instance_id: &str, driver: &str) -> bool {
        self.drivers.iter().any(|known| known == driver)
            && !self.except.iter().any(|except| except == instance_id)
    }
}

/// As T3's `orchestration.launchThread`, for a thread whose surface is Terminal. The answer comes
/// once the workspace is ready (a new worktree made and set up) and the CLI was started.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchInput {
    pub command_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creation_source: Option<CreationSource>,
    pub project_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generate_title: Option<bool>,
    pub model_selection: ModelSelection,
    pub runtime_mode: RuntimeMode,
    pub interaction_mode: InteractionMode,
    pub workspace_strategy: WorkspaceStrategy,
    /// The CLI's first prompt. Without one (or with a blank one) it opens at its prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_message: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Launched {
    pub thread_id: ThreadId,
    /// An earlier attempt of the same command made the thread; this one started nothing.
    pub resumed: bool,
    /// Why the CLI did not start. The thread exists all the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SurfaceInput {
    pub thread_id: ThreadId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SurfaceResult {
    pub surface: Surface,
}

/// Starts the thread's CLI again after it ended, in the conversation it was last in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumeInput {
    pub thread_id: ThreadId,
}

/// The CLI runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Resumed {
    /// It ran before this was asked: another client may have been first.
    pub already_running: bool,
}
