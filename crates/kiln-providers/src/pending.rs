//! Pending runtime requests (approvals and questions) awaiting the user's answer.
//!
//! Every adapter follows the same shape (fa800c2:docs/reference/providers.md §1.6): a native callback arrives, the
//! adapter records it here under its runtime request id and emits the request; the user's
//! response takes it back out and the adapter answers the native side. A native withdrawal or
//! the end of the turn removes the entry and the adapter reports it cancelled.
//! Entries keep insertion order so cancellations are reported deterministically.

pub struct PendingRequests<T> {
    entries: Vec<(String, T)>,
}

impl<T> Default for PendingRequests<T> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
        }
    }
}

impl<T> PendingRequests<T> {
    pub fn insert(&mut self, request_id: impl Into<String>, entry: T) {
        let request_id = request_id.into();
        self.entries.retain(|(id, _)| *id != request_id);
        self.entries.push((request_id, entry));
    }

    pub fn contains(&self, request_id: &str) -> bool {
        self.entries.iter().any(|(id, _)| id == request_id)
    }

    /// Removes and returns the entry for a request the user answered.
    pub fn take(&mut self, request_id: &str) -> Option<T> {
        let index = self.entries.iter().position(|(id, _)| id == request_id)?;
        Some(self.entries.remove(index).1)
    }

    /// Removes the first entry matching `predicate`, e.g. by its native request id.
    pub fn take_where(&mut self, predicate: impl Fn(&T) -> bool) -> Option<(String, T)> {
        let index = self.entries.iter().position(|(_, e)| predicate(e))?;
        Some(self.entries.remove(index))
    }

    /// Removes every entry, oldest first.
    pub fn drain(&mut self) -> Vec<(String, T)> {
        std::mem::take(&mut self.entries)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
