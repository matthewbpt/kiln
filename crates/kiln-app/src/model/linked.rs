//! Threads in linked environments, read through the environment that holds the link (T3's
//! `LinkedThreadPane`; the client side is [`kiln_client::linked`]).
//!
//! A task delegated to another machine has no thread here, so clicking it reads the remote
//! thread over the link instead: its transcript, live, with a bar where the composer would be
//! saying it is read-only. A client that is itself connected to that machine opens the thread
//! in place (`resolveLinkedThreadOpen`: its own connection always wins, since it can do more
//! than read).
//!
//! The read is held as a *stand-in thread*: a hidden [`ThreadShell`] whose id is made from the
//! pair of environments and the remote thread's id, a child of the thread that delegated the
//! task. Everything that draws a thread (header, transcript, status) then works on it
//! unchanged; this module is what makes it read-only and not a thing of the thread lists.

use std::collections::HashMap;

use kiln_client::linked::ReadError;

use super::tasks::RemoteTask;
use super::{AppState, Command, EnvironmentId, Lineage, ThreadActivity, ThreadId, ThreadShell};

/// Where the turns before a read's window stand.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LinkedHistory {
    #[default]
    Idle,
    Loading,
    Failed,
}

/// How the read is going. What was read stays on screen through a failure.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LinkedRead {
    /// The stream is up and caught up.
    pub live: bool,
    /// Why the read stopped, until it starts again.
    pub error: Option<ReadError>,
    /// The thread has work under way (`isLinkedThreadWorking`).
    pub working: bool,
    /// The thread's own title, once the first snapshot names it.
    pub title: Option<String>,
    /// Whether turns before the ones shown can still be loaded.
    pub more_history: bool,
    pub history: LinkedHistory,
    /// Whether anything has been read yet.
    pub loaded: bool,
}

/// One read of a thread in a linked environment.
#[derive(Clone, Debug, PartialEq)]
pub struct LinkedThread {
    /// The stand-in thread's id.
    pub id: ThreadId,
    /// The environment this client is connected to, which reads the thread over its link.
    pub via: EnvironmentId,
    /// The linked environment the thread lives in.
    pub environment_id: String,
    pub thread_id: ThreadId,
    /// What to call the linked environment until the server names it.
    pub label: String,
    /// The thread that delegated the task: where the way back leads.
    pub parent: ThreadId,
    pub read: LinkedRead,
}

/// What clicking a task on another machine does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteOpening {
    /// This client is connected to that machine: the thread opens as any thread does.
    Direct(ThreadId),
    /// Read through the machine that holds the link.
    Linked(ThreadId),
}

/// The stand-in thread's id: one per thread and the environment it is read through, so opening
/// it again finds the same one.
pub fn linked_thread_id(via: &EnvironmentId, environment_id: &str, thread: &str) -> ThreadId {
    ThreadId::new(format!("linked:{}:{environment_id}:{thread}", via.as_str()))
}

#[derive(Debug, Default)]
pub(super) struct LinkedThreads {
    threads: HashMap<ThreadId, LinkedThread>,
}

impl LinkedThreads {
    pub(super) fn ids(&self) -> impl Iterator<Item = &ThreadId> {
        self.threads.keys()
    }

    pub(super) fn remove(&mut self, id: &ThreadId) {
        self.threads.remove(id);
    }
}

impl AppState {
    /// The read behind a stand-in thread.
    pub fn linked(&self, id: &ThreadId) -> Option<&LinkedThread> {
        self.linked.threads.get(id)
    }

    /// Whether the thread is a read of one on another machine (not a thread of this client).
    pub fn is_linked(&self, id: &ThreadId) -> bool {
        self.linked.threads.contains_key(id)
    }

    /// Opens a task that runs on another machine. `title` names it until the read does.
    /// Queues the [`Command::OpenLinkedThread`] the backend needs; returns `None` when the
    /// delegating thread is not known here.
    pub fn open_remote_task(
        &mut self,
        parent: &ThreadId,
        remote: &RemoteTask,
        title: &str,
    ) -> Option<RemoteOpening> {
        let remote_thread = ThreadId::new(remote.thread_id.clone());
        // This client's own connection always wins.
        if self
            .environment_of(&remote_thread)
            .is_some_and(|env| env.id.as_str() == remote.environment_id)
        {
            return Some(RemoteOpening::Direct(remote_thread));
        }
        let parent_shell = self.threads.get(parent)?;
        let via = self.environment_of(parent)?.id.clone();
        let id = linked_thread_id(&via, &remote.environment_id, &remote.thread_id);
        let label = remote
            .label
            .clone()
            .or_else(|| {
                self.environments
                    .iter()
                    .find(|env| env.id.as_str() == remote.environment_id)
                    .map(|env| env.label.clone())
            })
            .unwrap_or_else(|| "another machine".to_owned());
        if !self.linked.threads.contains_key(&id) {
            let shell = ThreadShell {
                id: id.clone(),
                title: title.to_owned(),
                session: None,
                has_pending_approval: false,
                last_error: None,
                branch: None,
                worktree_path: None,
                archived: false,
                activity: ThreadActivity::default(),
                pull_requests: Default::default(),
                issues: Default::default(),
                lineage: Lineage {
                    parent: Some(parent.clone()),
                    subagent: true,
                    ..Lineage::default()
                },
                ..parent_shell.clone()
            };
            self.threads.insert(id.clone(), shell);
            self.linked.threads.insert(
                id.clone(),
                LinkedThread {
                    id: id.clone(),
                    via: via.clone(),
                    environment_id: remote.environment_id.clone(),
                    thread_id: remote_thread.clone(),
                    label,
                    parent: parent.clone(),
                    read: LinkedRead::default(),
                },
            );
        }
        self.pending_loads.push(Command::OpenLinkedThread {
            id: id.clone(),
            via,
            environment_id: remote.environment_id.clone(),
            thread_id: remote_thread,
        });
        Some(RemoteOpening::Linked(id))
    }

    /// What the backend has read so far (its answer to [`Command::OpenLinkedThread`]).
    pub(super) fn set_linked_read(&mut self, id: &ThreadId, read: LinkedRead) {
        let Some(linked) = self.linked.threads.get_mut(id) else {
            return;
        };
        if let (Some(title), Some(shell)) = (&read.title, self.threads.get_mut(id))
            && !title.trim().is_empty()
        {
            shell.title.clone_from(title);
        }
        linked.read = read;
        // The stand-in shows as working while the remote thread does, like any thread.
        if let Some(shell) = self.threads.get_mut(id) {
            shell.session = Some(if linked.read.working {
                super::SessionStatus::Running
            } else {
                super::SessionStatus::Ready
            });
        }
    }

    /// The command that asks the remote thread again now ("Try again").
    pub fn retry_linked(&self, id: &ThreadId) -> Option<Command> {
        let linked = self.linked(id)?;
        linked
            .read
            .error
            .as_ref()
            .is_some_and(|e| e.retryable())
            .then(|| Command::RetryLinkedThread { id: id.clone() })
    }

    /// The command that loads the turns before the ones shown.
    pub fn load_earlier_linked(&self, id: &ThreadId) -> Option<Command> {
        let linked = self.linked(id)?;
        (linked.read.more_history && linked.read.history != LinkedHistory::Loading)
            .then(|| Command::LoadEarlierLinked { id: id.clone() })
    }

    /// The failure of the read in the user's words, naming both machines.
    pub fn linked_failure(&self, id: &ThreadId) -> Option<kiln_client::linked::Failure> {
        let linked = self.linked(id)?;
        let error = linked.read.error.as_ref()?;
        let via = self
            .environments
            .iter()
            .find(|env| env.id == linked.via)
            .map_or("this machine", |env| env.label.as_str());
        Some(error.describe(via, &linked.label))
    }

    /// What the bar where the composer would be says: "On Mac via Laptop · Working".
    pub fn linked_status_line(&self, id: &ThreadId) -> Option<String> {
        let linked = self.linked(id)?;
        let via = self
            .environments
            .iter()
            .find(|env| env.id == linked.via)
            .map_or("this machine", |env| env.label.as_str());
        let label = linked
            .read
            .error
            .as_ref()
            .and_then(|e| e.label.as_deref())
            .unwrap_or(&linked.label);
        Some(if linked.read.working {
            format!("On {label} via {via} · Working")
        } else {
            format!("On {label} via {via}")
        })
    }

    /// Whether a failed read left nothing on screen but the failure.
    pub fn linked_unread(&self, id: &ThreadId) -> bool {
        self.linked(id).is_some_and(|l| !l.read.loaded)
    }

    /// Drops the stand-ins of threads whose environment is gone.
    pub(super) fn forget_linked_via(&mut self, environment: &EnvironmentId) {
        let gone: Vec<ThreadId> = self
            .linked
            .threads
            .values()
            .filter(|l| &l.via == environment)
            .map(|l| l.id.clone())
            .collect();
        for id in gone {
            self.remove_thread(&id);
        }
    }
}

impl AppState {
    /// The thread a `t3-thread://` link in a message of `from` opens (T3's `MarkdownThreadLink`):
    /// the thread on the environment the link names (a v1 link names `from`'s), delegated
    /// children hidden from the sidebar included. A thread on a machine this client reaches only
    /// through `from`'s environment's link opens as a read of it there. `None` when the href is
    /// not a thread link or names nothing this client can open.
    pub fn thread_link_target(&mut self, from: &ThreadId, href: &str) -> Option<ThreadId> {
        let link = kiln_protocol::thread_link::parse_thread_link_href(href)?;
        let here = self.environment_of(from)?.id.clone();
        for (environment, thread) in link.candidates(here.as_str()) {
            if let Some(id) = self.own_thread(&environment, &thread) {
                return Some(id);
            }
        }
        self.thread_over_link(from, link.environment_id.as_deref()?, &link.thread_id)
    }

    /// The thread `thread_id` of `environment`, opened as a link in `from` would open it: this
    /// client's own, or a read of it over `from`'s environment's link.
    pub(super) fn thread_in_environment(
        &mut self,
        from: &ThreadId,
        environment: &str,
        thread_id: &str,
    ) -> Option<ThreadId> {
        self.own_thread(environment, thread_id)
            .or_else(|| self.thread_over_link(from, environment, thread_id))
    }

    fn own_thread(&self, environment: &str, thread_id: &str) -> Option<ThreadId> {
        let id = ThreadId::new(thread_id);
        self.environment_of(&id)
            .is_some_and(|env| env.id.as_str() == environment)
            .then_some(id)
    }

    fn thread_over_link(
        &mut self,
        from: &ThreadId,
        environment: &str,
        thread_id: &str,
    ) -> Option<ThreadId> {
        let here = self.environment_of(from)?.id.clone();
        let known = self
            .environments
            .iter()
            .any(|env| env.id.as_str() == environment);
        if environment == here.as_str() || known {
            return None;
        }
        let remote = RemoteTask {
            environment_id: environment.to_owned(),
            thread_id: thread_id.to_owned(),
            label: None,
        };
        match self.open_remote_task(from, &remote, "Linked thread")? {
            RemoteOpening::Direct(id) | RemoteOpening::Linked(id) => Some(id),
        }
    }
}
