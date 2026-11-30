//! Per-key async locks that forget a key once nobody holds or awaits it, so the map's size
//! follows the number of keys in use, not every key ever seen.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::OwnedMutexGuard;

type Slots = Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>;

#[derive(Clone, Default)]
pub(crate) struct KeyedLocks {
    slots: Slots,
}

/// Holds one key's lock; dropping it releases the lock and prunes the key when idle.
pub(crate) struct KeyGuard {
    guard: Option<OwnedMutexGuard<()>>,
    slots: Slots,
    key: String,
}

impl KeyedLocks {
    pub(crate) async fn lock(&self, key: &str) -> KeyGuard {
        // Clone under the map lock: a clone in flight keeps `strong_count` above one, which
        // stops a releasing guard from removing the slot out from under its waiter.
        let slot = self
            .slots
            .lock()
            .unwrap()
            .entry(key.to_owned())
            .or_default()
            .clone();
        KeyGuard {
            guard: Some(slot.lock_owned().await),
            slots: self.slots.clone(),
            key: key.to_owned(),
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.slots.lock().unwrap().len()
    }
}

impl Drop for KeyGuard {
    fn drop(&mut self) {
        // Release first: the guard owns an `Arc` of the slot.
        self.guard.take();
        let mut slots = self.slots.lock().unwrap();
        if slots
            .get(&self.key)
            .is_some_and(|slot| Arc::strong_count(slot) == 1)
        {
            slots.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_released_key_leaves_no_slot_behind() {
        let locks = KeyedLocks::default();
        for n in 0..50 {
            drop(locks.lock(&format!("thread-{n}")).await);
        }
        assert_eq!(locks.len(), 0);
    }

    #[tokio::test]
    async fn a_key_with_a_waiter_keeps_its_slot_and_exclusion() {
        let locks = KeyedLocks::default();
        let first = locks.lock("t").await;
        let waiter = tokio::spawn({
            let locks = locks.clone();
            async move {
                let _second = locks.lock("t").await;
            }
        });
        tokio::task::yield_now().await;
        drop(first);
        waiter.await.unwrap();
        assert_eq!(locks.len(), 0);
    }

    #[tokio::test]
    async fn a_held_key_blocks_a_second_taker() {
        let locks = KeyedLocks::default();
        let held = locks.lock("t").await;
        let second = tokio::time::timeout(std::time::Duration::from_millis(50), locks.lock("t"));
        assert!(second.await.is_err());
        drop(held);
        drop(locks.lock("t").await);
        assert_eq!(locks.len(), 0);
    }
}
