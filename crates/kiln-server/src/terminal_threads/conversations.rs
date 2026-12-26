//! Whose a native conversation is, and who is in it. One belongs to the thread, Chat or Terminal,
//! that is or has been in it, and no thread takes another's: resumed from two threads it would have
//! two writers, and what one of them says would be lost.
//!
//! Codex's CLI asks before it opens one ([`Conversations`]), and is refused. Claude Code's can only
//! be followed there ([`claim`]): the thread is told, and keeps its own conversation. If another
//! thread is at work in it, the CLI that came last is closed ([`in_use`]). Otherwise it may stay, and
//! until it leaves, the owner neither starts a CLI nor sends a turn ([`open_elsewhere`]).

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use async_trait::async_trait;
use kiln_protocol::ids::{self, ThreadId};
use kiln_protocol::orchestration::Run;
use kiln_providers::cli::{Owner, Owners, SessionChange};
use kiln_store::SessionClaim;

use super::notices;
use crate::effects::run_is_open;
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

/// The thread that is at work in this conversation, if that is not `thread_id`, by its title: its CLI
/// is there, or a turn of a Chat thread runs.
pub(super) async fn in_use(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
    native_thread_id: &str,
) -> Option<String> {
    if let Some(title) = open_elsewhere(orchestrator, thread_id, native_thread_id).await {
        return Some(title);
    }
    let id = native_thread_id.to_owned();
    let owners = orchestrator.blocking(move |store| store.threads_in_conversation(&id));
    for owner in owners.await.ok()? {
        if owner == *thread_id {
            continue;
        }
        let Ok(Some(projection)) = orchestrator.projection(&owner).await else {
            continue;
        };
        let there = |run: &Run| {
            projection.provider_threads.iter().any(|thread| {
                Some(&thread.id) == run.provider_thread_id.as_ref()
                    && (thread.native_thread_ref.as_ref())
                        .is_some_and(|native| native.native_id.as_deref() == Some(native_thread_id))
            })
        };
        if projection
            .runs
            .iter()
            .any(|run| run_is_open(run) && there(run))
        {
            return Some(projection.thread.title);
        }
    }
    None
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
    orchestrator: Orchestrator,
    thread_id: ThreadId,
    /// Names the launch.
    launch: uuid::Uuid,
}

/// Conversations of nobody that a CLI is opening, by the launch. They are the thread's once that is
/// recorded; until then this keeps another CLI out.
#[derive(Default)]
pub(super) struct Reserved(Mutex<HashMap<String, uuid::Uuid>>);

impl Reserved {
    fn locked(&self) -> MutexGuard<'_, HashMap<String, uuid::Uuid>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Conversations {
    pub(super) fn new(orchestrator: &Orchestrator, thread_id: &ThreadId) -> Self {
        Conversations {
            orchestrator: orchestrator.clone(),
            thread_id: thread_id.clone(),
            launch: uuid::Uuid::new_v4(),
        }
    }

    fn reserved(&self) -> &Reserved {
        &self.orchestrator.inner.recordings.reserved
    }
}

impl Drop for Conversations {
    fn drop(&mut self) {
        let mut reserved = self.reserved().locked();
        reserved.retain(|_, launch| *launch != self.launch);
    }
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

    async fn reserve(&self, native_thread_id: &str) -> bool {
        let launch = *(self.reserved().locked())
            .entry(native_thread_id.to_owned())
            .or_insert(self.launch);
        if launch != self.launch {
            return false;
        }
        // The last to have it reserved may have made it its own since the caller looked.
        if self.owner(native_thread_id).await == Owner::AnotherThread {
            self.release(native_thread_id);
            return false;
        }
        true
    }

    fn release(&self, native_thread_id: &str) {
        let mut reserved = self.reserved().locked();
        if reserved.get(native_thread_id) == Some(&self.launch) {
            reserved.remove(native_thread_id);
        }
    }
}
