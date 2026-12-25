//! Whose a native conversation is, and who is in it. One belongs to the thread, Chat or Terminal,
//! that is or has been in it, and no thread takes another's: resumed from two threads it would have
//! two writers, and what one of them says would be lost.
//!
//! Codex's CLI asks before it opens one ([`Conversations`]), and is refused. Claude Code's can only
//! be followed there ([`claim`]): the thread is told, and keeps its own conversation. Until that CLI
//! leaves, the owner neither starts a CLI nor sends a turn ([`open_elsewhere`]).

use async_trait::async_trait;
use kiln_protocol::ids::{self, ThreadId};
use kiln_providers::cli::{Owner, Owners, SessionChange};
use kiln_store::SessionClaim;

use super::notices;
use crate::orchestrator::Orchestrator;

/// Has the thread go on in the conversation its CLI is in now, if it may. Returns whether it does,
/// and the notice to give.
pub(super) async fn claim(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
    driver: &str,
    native_thread_id: String,
    why: SessionChange,
) -> Result<(bool, String), String> {
    let id = thread_id.clone();
    let claim = orchestrator
        .blocking(move |store| store.claim_terminal_session(&id, &native_thread_id))
        .await
        .map_err(|error| error.to_string())?;
    Ok(match claim {
        SessionClaim::Claimed => (true, notices::changed(driver, why)),
        // Only after one that was another thread's.
        SessionClaim::Kept => (true, notices::back(driver)),
        SessionClaim::Refused(owner) => {
            let owner = title(orchestrator, &owner).await;
            (false, notices::belongs_elsewhere(driver, &owner))
        }
    })
}

/// The thread whose CLI is in this conversation, if that is not `thread_id`, by its title.
pub(crate) async fn open_elsewhere(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
    native_thread_id: &str,
) -> Option<String> {
    let recordings = &orchestrator.inner.recordings;
    let visitor = recordings.others_in(native_thread_id, thread_id)?;
    Some(title(orchestrator, &visitor).await)
}

async fn title(orchestrator: &Orchestrator, thread_id: &ThreadId) -> String {
    let id = thread_id.clone();
    let shell = orchestrator
        .blocking(move |store| store.thread_shell(&id))
        .await;
    let title = shell.ok().flatten().map(|shell| shell.title);
    title.unwrap_or_else(|| thread_id.to_string())
}

/// Whose conversations the native ids are, for a thread's CLI.
pub(super) struct Conversations {
    pub orchestrator: Orchestrator,
    pub thread_id: ThreadId,
}

#[async_trait]
impl Owners for Conversations {
    async fn owner(&self, native_thread_id: &str) -> Owner {
        let (id, ours) = (native_thread_id.to_owned(), self.thread_id.clone());
        let owner = self
            .orchestrator
            .blocking(move |store| {
                let threads = store.threads_in_conversation(&id)?;
                if threads.is_empty() {
                    return Ok(Owner::Nobody);
                }
                if threads.contains(&ours) {
                    return Ok(Owner::ThisThread);
                }
                for thread in &threads {
                    if ids::is_subagent_thread(thread)
                        && store
                            .thread_shell(thread)?
                            .is_some_and(|shell| shell.lineage.root_thread_id == ours)
                    {
                        return Ok(Owner::Subagent);
                    }
                }
                Ok(Owner::AnotherThread)
            })
            .await;
        owner.unwrap_or_else(|error| {
            // Better than two threads in one conversation.
            tracing::warn!(%error, "can't tell whose conversation the CLI wants to open");
            Owner::AnotherThread
        })
    }
}
