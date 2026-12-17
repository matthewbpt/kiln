//! Ending a process together with everything it started.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use super::os::{self, Proc};

/// How long a process has to exit after SIGTERM before SIGKILL.
pub(super) const GRACE: Duration = Duration::from_secs(2);
/// How long to wait for SIGKILL to take.
const KILL_WAIT: Duration = Duration::from_secs(2);
/// The longest [`Tree::finish`] takes, with room to spare.
pub(super) const LONGEST_END: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(25);

/// The processes of the trees rooted at some pids: each root's process group and every
/// descendant, including those that started groups of their own. Members are remembered, so
/// one whose parent has since exited stays part of the tree.
pub(super) struct Tree {
    roots: Vec<i32>,
    members: Vec<Proc>,
}

impl Tree {
    /// Each root is a pid this Kiln recorded, with its start time when known. A pid now held by
    /// another process is dropped, group and all.
    pub fn of(roots: &[(i32, Option<u64>)]) -> Tree {
        let roots = roots
            .iter()
            .filter(|(pid, start)| match (os::read(*pid), start) {
                (Some(now), Some(start)) => now.start == *start,
                _ => true,
            })
            .map(|(pid, _)| *pid)
            .filter(|pid| *pid > 1)
            .collect();
        let mut tree = Tree {
            roots,
            members: Vec::new(),
        };
        tree.look();
        tree
    }

    /// Adds what has joined the tree since the last look and drops what has exited.
    fn look(&mut self) {
        let all = os::all();
        // A pid matches a member only with its start time: otherwise it is someone else.
        self.members.retain(|member| {
            all.iter()
                .any(|now| now.pid == member.pid && now.start == member.start)
        });
        let mut found: HashSet<i32> = self.members.iter().map(|member| member.pid).collect();
        // SAFETY: neither call can fail or touches memory.
        let (me, my_group) = unsafe { (libc::getpid(), libc::getpgrp()) };
        loop {
            let before = self.members.len();
            for process in &all {
                let ours = self.roots.contains(&process.pid)
                    || self.roots.contains(&process.group)
                    || found.contains(&process.parent);
                if ours
                    && process.pid != me
                    && process.group != my_group
                    && found.insert(process.pid)
                {
                    self.members.push(*process);
                }
            }
            if self.members.len() == before {
                return;
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    fn signal(&self, signal: libc::c_int) {
        for member in &self.members {
            // Checked again right before signalling: the pid may have been reused.
            if os::read(member.pid).is_some_and(|now| now.start == member.start) {
                // SAFETY: only sends a signal.
                unsafe { libc::kill(member.pid, signal) };
            }
        }
    }

    /// Asks every member to exit.
    pub fn terminate(&self) {
        self.signal(libc::SIGTERM);
    }

    /// After [`Tree::terminate`]: waits out the grace period, then kills what is left.
    /// Blocks. Returns whether the tree is gone.
    pub fn finish(mut self, mut reap: impl FnMut()) -> bool {
        for (signal, wait) in [(None, GRACE), (Some(libc::SIGKILL), KILL_WAIT)] {
            if let Some(signal) = signal {
                self.look();
                self.signal(signal);
            }
            let started = Instant::now();
            loop {
                reap();
                self.look();
                if self.is_empty() {
                    return true;
                }
                if started.elapsed() >= wait {
                    break;
                }
                std::thread::sleep(POLL);
            }
        }
        tracing::warn!(left = ?self.members, "processes outlived SIGKILL");
        false
    }
}
