//! A value that can be read synchronously and awaited for changes: the seam a UI bridges to its
//! own notification system (`changed()` → request a repaint → `read()`).

use std::sync::{Arc, RwLock, RwLockReadGuard};

use tokio::sync::watch;

/// Shared state plus a revision counter. Writers go through [`Observable::update`]; every
/// update bumps the revision, which subscribers observe with [`Subscription::changed`].
pub struct Observable<T> {
    value: Arc<RwLock<T>>,
    revision: Arc<watch::Sender<u64>>,
}

impl<T> Clone for Observable<T> {
    fn clone(&self) -> Self {
        Observable {
            value: self.value.clone(),
            revision: self.revision.clone(),
        }
    }
}

impl<T: Default> Default for Observable<T> {
    fn default() -> Self {
        Observable::new(T::default())
    }
}

impl<T> Observable<T> {
    pub fn new(value: T) -> Self {
        Observable {
            value: Arc::new(RwLock::new(value)),
            revision: Arc::new(watch::channel(0).0),
        }
    }

    /// Reads the current value. Do not hold the guard across an `.await`.
    pub fn read(&self) -> RwLockReadGuard<'_, T> {
        self.value
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Mutates the value and notifies subscribers. `f` returns whether anything changed; a
    /// `false` leaves the revision alone.
    pub fn update<R>(&self, f: impl FnOnce(&mut T) -> (bool, R)) -> R {
        let (changed, result) = {
            let mut guard = self
                .value
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            f(&mut guard)
        };
        if changed {
            self.revision.send_modify(|revision| *revision += 1);
        }
        result
    }

    /// Replaces the value unconditionally.
    pub fn set(&self, value: T) {
        self.update(|current| {
            *current = value;
            (true, ())
        });
    }

    pub fn subscribe(&self) -> Subscription {
        Subscription {
            revision: self.revision.subscribe(),
        }
    }
}

impl<T: Clone> Observable<T> {
    pub fn get(&self) -> T {
        self.read().clone()
    }
}

/// Wakes when an [`Observable`] changes.
#[derive(Clone)]
pub struct Subscription {
    revision: watch::Receiver<u64>,
}

impl Subscription {
    /// Resolves after the next change (or immediately if one happened since the last call).
    /// `false` means the observable is gone.
    pub async fn changed(&mut self) -> bool {
        self.revision.changed().await.is_ok()
    }
}
