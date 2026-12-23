//! What makes a settings change final. Work the paired chat asked for, and content composed for
//! it, carries a [`Grant`] from when it started. A commit or a send passes the gate only while
//! the grant holds, and a settings change waits for those already past it. So once a change
//! reports success, nothing older can still commit or begin sending.
//!
//! Only the last step goes through the gate. Slow work is done outside it, and it is never held
//! while waiting for Telegram.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use tokio::sync::{OwnedRwLockReadGuard, RwLock, RwLockReadGuard, RwLockWriteGuard, oneshot};

#[derive(Default)]
pub(super) struct Gate {
    lock: Arc<RwLock<()>>,
    content: AtomicU64,
    approvals: AtomicU64,
    narrowed: AtomicU64,
    sends: Mutex<Vec<SendInFlight>>,
}

struct SendInFlight {
    grant: Grant,
    cancel: oneshot::Sender<()>,
    dropped: oneshot::Receiver<()>,
}

/// The authority something was started or composed under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Grant {
    content: u64,
    approvals: u64,
    narrowed: u64,
    /// Whether it also stands on remote approvals being on.
    for_approvals: bool,
}

impl Grant {
    pub fn for_approvals(self) -> Self {
        Self {
            for_approvals: true,
            ..self
        }
    }
}

impl Gate {
    pub fn grant(&self) -> Grant {
        Grant {
            content: self.content.load(Ordering::SeqCst),
            approvals: self.approvals.load(Ordering::SeqCst),
            narrowed: self.narrowed.load(Ordering::SeqCst),
            for_approvals: false,
        }
    }

    pub fn holds(&self, grant: Grant) -> bool {
        self.holds_content(grant)
            && (!grant.for_approvals || grant.approvals == self.approvals.load(Ordering::SeqCst))
    }

    /// Whether the chat still has what it had then: the same bot, account and mode.
    pub fn holds_content(&self, grant: Grant) -> bool {
        grant.content == self.content.load(Ordering::SeqCst)
    }

    /// Whether the chat has since been allowed less: another account, or alerts only. What
    /// was to be told in full then is not to be told now, even if it has been allowed again.
    pub fn narrowed_since(&self, grant: Grant) -> bool {
        grant.narrowed != self.narrowed.load(Ordering::SeqCst)
    }

    /// Held over a commit or registration of a send. `None`: the grant no longer holds.
    pub async fn pass(&self, grant: Grant) -> Option<RwLockReadGuard<'_, ()>> {
        let pass = self.lock.read().await;
        self.holds(grant).then_some(pass)
    }

    pub fn pass_blocking(&self, grant: Grant) -> Option<OwnedRwLockReadGuard<()>> {
        let pass = tokio::runtime::Handle::current().block_on(self.lock.clone().read_owned());
        self.holds(grant).then_some(pass)
    }

    /// Held by a settings change while it takes effect.
    pub async fn change(&self) -> RwLockWriteGuard<'_, ()> {
        self.lock.write().await
    }

    /// Registers a request under the read guard, so that revocation either sees it or prevents
    /// it from starting. A button's answer may go alongside a message.
    pub async fn register_send(
        &self,
        grant: Grant,
    ) -> Option<(oneshot::Receiver<()>, oneshot::Sender<()>)> {
        let _pass = self.pass(grant).await?;
        let (cancel, cancelled) = oneshot::channel();
        let (drop_ack, dropped) = oneshot::channel();
        let mut sends = self.sends.lock().unwrap();
        // Those that have finished no longer listen.
        sends.retain(|send| !send.cancel.is_closed());
        sends.push(SendInFlight {
            grant,
            cancel,
            dropped,
        });
        Some((cancelled, drop_ack))
    }

    /// Finish revocation while holding the write guard. The acknowledgements only wait for
    /// the request futures to be dropped. Telegram may already have accepted those requests.
    pub async fn cancel_revoked_sends(&self) {
        let revoked: Vec<_> = self
            .sends
            .lock()
            .unwrap()
            .extract_if(.., |send| !self.holds(send.grant))
            .collect();
        for send in revoked {
            let _ = send.cancel.send(());
            let _ = send.dropped.await;
        }
    }

    /// Ends every grant. Call only while holding [`Self::change`].
    pub fn revoke(&self) {
        self.content.fetch_add(1, Ordering::SeqCst);
    }

    /// Marks that the chat is now allowed less. Call only while holding [`Self::change`].
    pub fn narrow(&self) {
        self.narrowed.fetch_add(1, Ordering::SeqCst);
    }

    /// Ends the grants that stand on remote approvals. Call only while holding [`Self::change`].
    pub fn revoke_approvals(&self) {
        self.approvals.fetch_add(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::Gate;

    #[tokio::test]
    async fn revocation_cancels_every_send_in_flight_and_waits_for_each() {
        let gate = std::sync::Arc::new(Gate::default());
        let mut sends = Vec::new();
        for _ in 0..2 {
            sends.push(gate.register_send(gate.grant()).await.unwrap());
        }
        let change = tokio::spawn({
            let gate = gate.clone();
            async move {
                let _change = gate.change().await;
                gate.revoke();
                gate.cancel_revoked_sends().await;
            }
        });
        for (cancelled, dropped) in sends {
            cancelled.await.expect("cancelled, not forgotten");
            assert!(!change.is_finished());
            drop(dropped);
        }
        change.await.unwrap();
    }
}
