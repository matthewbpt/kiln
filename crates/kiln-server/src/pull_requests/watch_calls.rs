//! The stop-race guard on `watch_pull_request` / `unwatch_pull_request`
//! (`PullRequestWatchService.setWatching`).
//!
//! A start reads the host before it registers its watch, so a stop can arrive after it and
//! finish first. Calls are ordered as they arrive; a start never registers after a later stop for
//! the same thread and pull request, or it would undo a stop that already returned. Clients stop
//! watches without this service, so the start also carries `expectedEndedWatch` for the
//! orchestrator to refuse it when the link was stopped since this call looked.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct State {
    last_call: u64,
    in_flight: BTreeSet<u64>,
    /// The latest stop that arrived, per thread and pull request.
    stopped_by: HashMap<String, u64>,
    /// The last stop from this service per thread and pull request, and the last call that had
    /// arrived when it finished, so a start that arrived after it does not take it for a later
    /// stop.
    last_stop: HashMap<String, (u64, u64)>,
}

/// Shared by every watch call of one server.
#[derive(Default, Clone)]
pub struct WatchCalls(Arc<Mutex<State>>);

/// One call in flight; dropping it ends the call.
pub struct WatchCall {
    calls: WatchCalls,
    call: u64,
    key: String,
    stopping: bool,
}

impl WatchCalls {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A call for `key` (thread and pull request) arrives.
    pub fn begin(&self, key: String, watching: bool) -> WatchCall {
        let mut state = self.state();
        state.last_call += 1;
        let call = state.last_call;
        state.in_flight.insert(call);
        if !watching {
            let latest = state.stopped_by.get(&key).copied().unwrap_or(0).max(call);
            state.stopped_by.insert(key.clone(), latest);
        }
        WatchCall {
            calls: self.clone(),
            call,
            key,
            stopping: false,
        }
    }
}

impl WatchCall {
    /// A start that a later stop overtook must not register.
    pub fn overtaken(&self) -> bool {
        self.calls
            .state()
            .stopped_by
            .get(&self.key)
            .is_some_and(|stop| *stop > self.call)
    }

    /// For a start: the `startedAt` of the link's last ended watch the orchestrator should still
    /// find (`expectedEndedWatch`). `watch` and `ended_watch` are the link's when this call
    /// looked. An earlier stop from this service that this call arrived during counts as seen.
    pub fn expected_ended_watch(
        &self,
        watch: Option<&str>,
        ended_watch: Option<&str>,
    ) -> Option<String> {
        let state = self.calls.state();
        match (watch, state.last_stop.get(&self.key)) {
            (Some(watch), Some((stop, through))) if *stop < self.call && *through >= self.call => {
                Some(watch.to_owned())
            }
            _ => ended_watch.map(str::to_owned),
        }
    }

    /// For a stop, just before it dispatches.
    pub fn stopping(&mut self) {
        self.stopping = true;
        let call = self.call;
        self.calls
            .state()
            .last_stop
            .insert(self.key.clone(), (call, u64::MAX));
    }
}

impl Drop for WatchCall {
    fn drop(&mut self) {
        let mut state = self.calls.state();
        state.in_flight.remove(&self.call);
        let through = state.last_call;
        if self.stopping
            && let Some(stop) = state.last_stop.get_mut(&self.key)
            && stop.0 == self.call
        {
            stop.1 = through;
        }
        let oldest = state.in_flight.first().copied().unwrap_or(u64::MAX);
        state.stopped_by.retain(|_, stop| *stop >= oldest);
        state.last_stop.retain(|_, (_, through)| *through >= oldest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_start_overtaken_by_a_later_stop_does_not_register() {
        let calls = WatchCalls::default();
        let start = calls.begin("t #7".into(), true);
        let mut stop = calls.begin("t #7".into(), false);
        stop.stopping();
        assert!(start.overtaken());
        drop(stop);
        assert!(start.overtaken(), "the stop finished first and still wins");
        // Another pull request is not affected.
        let other = calls.begin("t #8".into(), true);
        assert!(!other.overtaken());
    }

    #[test]
    fn a_stop_that_arrived_first_does_not_block_a_later_start() {
        let calls = WatchCalls::default();
        let first = calls.begin("t #7".into(), true);
        let mut stop = calls.begin("t #7".into(), false);
        stop.stopping();
        let start = calls.begin("t #7".into(), true);
        assert!(!start.overtaken());
        drop(stop);
        // The stop ended while this start was in flight: what the start saw as the watch is the
        // ended watch the orchestrator will find.
        assert_eq!(
            start.expected_ended_watch(Some("watch-a"), None).as_deref(),
            Some("watch-a")
        );
        drop(first);
    }

    #[test]
    fn without_a_stop_the_link_s_own_ended_watch_is_expected() {
        let calls = WatchCalls::default();
        let start = calls.begin("t #7".into(), true);
        assert_eq!(start.expected_ended_watch(Some("watch-a"), None), None);
        assert_eq!(
            start.expected_ended_watch(None, Some("ended-b")).as_deref(),
            Some("ended-b")
        );
    }

    #[test]
    fn finished_calls_leave_nothing_behind() {
        let calls = WatchCalls::default();
        {
            let mut stop = calls.begin("t #7".into(), false);
            stop.stopping();
        }
        let state = calls.state();
        assert!(state.in_flight.is_empty());
        assert!(state.stopped_by.is_empty());
        assert!(state.last_stop.is_empty());
    }
}
