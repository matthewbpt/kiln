//! What a Terminal thread is told of its CLI, in the CLI's own words.

use std::time::Duration;

use kiln_providers::cli::SessionChange;
use kiln_providers::provider::driver_kind;

/// How a provider's CLI and what is in it are called.
struct Names {
    cli: &'static str,
    agent: &'static str,
    /// Its command for a new conversation.
    clear: &'static str,
}

fn names(driver: &str) -> Names {
    match driver {
        driver_kind::CODEX => Names {
            cli: "Codex",
            agent: "Codex",
            clear: "/new",
        },
        _ => Names {
            cli: "Claude Code",
            agent: "Claude",
            clear: "/clear",
        },
    }
}

/// What the user knows the driver's CLI as. Clients call the terminal that too.
pub(super) fn cli_name(driver: &str) -> &'static str {
    names(driver).cli
}

/// The CLI is used but no hook arrives.
pub(super) const NOT_REPORTING: &str = "Kiln can't follow this thread: Claude Code is running, but \
its hooks don't reach Kiln. The CLI works as usual, but its prompts, replies, status and changes \
aren't recorded here. A setting may turn hooks off, such as disableAllHooks, allowManagedHooksOnly \
or allowedHttpHookUrls, or --bare in the provider's launch arguments.";

pub(super) const SERVER_GONE: &str = "Codex's app-server stopped, so its CLI was closed. Resume \
this thread to go on.";

/// An answer given elsewhere was accepted, but did not count.
pub(super) const ANSWER_LOST: &str = "An answer given outside the terminal came too late: the \
request had already been answered in the terminal, or its turn was over.";

/// The CLI goes on with a turn that was stopped from elsewhere.
pub(super) fn not_stopped(driver: &str, limit: Duration) -> String {
    format!(
        "{} did not stop within {} seconds, and the turn goes on. Open this thread's \
         terminal to stop it there with Esc.",
        cli_name(driver),
        limit.as_secs()
    )
}

/// The CLI goes on in another conversation, and the thread with it.
pub(super) fn changed(driver: &str, why: SessionChange) -> String {
    let Names { cli, agent, clear } = names(driver);
    match why {
        SessionChange::Cleared => format!(
            "A new conversation was started in {cli} ({clear}). This thread goes on with it: \
             {agent} no longer knows what is above."
        ),
        SessionChange::Resumed => format!(
            "Another conversation was opened in {cli} (/resume). This thread goes on with that \
             one, which may not include what is above. Turns it had elsewhere aren't shown here."
        ),
        SessionChange::Lost => format!(
            "{cli} no longer has this thread's conversation, so it started a new one. It doesn't \
             know what is above."
        ),
        SessionChange::Other => {
            format!("{cli} went on in another conversation. This thread goes on with that one.")
        }
    }
}

/// The CLI opened the conversation of the thread called `owner`.
pub(super) fn belongs_elsewhere(driver: &str, owner: &str) -> String {
    let Names { cli, clear, .. } = names(driver);
    format!(
        "The conversation opened in {cli} belongs to the thread “{owner}”. Turns you add to it \
         here are shown here, but this thread keeps its own conversation and goes back to it when \
         the CLI is resumed. Until you leave that conversation ({clear} or /resume) or exit \
         {cli}, “{owner}” can't go on with it."
    )
}

/// The CLI was closed: the thread called `user` is at work in the conversation it opened.
pub(super) fn in_use(driver: &str, user: &str) -> String {
    let cli = cli_name(driver);
    format!(
        "The conversation opened in {cli} is in use by the thread “{user}”, so {cli} was closed \
         here: with two in it, turns would be lost. Resume this thread to go on in its own \
         conversation."
    )
}

/// The CLI has left the conversation of another thread for this thread's own.
pub(super) fn back(driver: &str) -> String {
    let cli = cli_name(driver);
    format!("{cli} is back in this thread's own conversation.")
}

/// Why the CLI isn't started: the one of the thread called `visitor` is in the conversation.
pub(super) fn occupied(visitor: &str) -> String {
    format!(
        "This thread's conversation is open in the terminal of the thread “{visitor}”. Exit the \
         CLI there, or open another conversation in it, then resume this thread."
    )
}
