//! Places where a test can hold the bot's work open, to change a setting in the middle of it.
//! Nothing is held unless a test asks.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use tokio::sync::oneshot;

/// A text or answer is about to record its route, after reading the thread.
pub const ROUTE: &str = "route";
/// The next commit of something the paired chat asked for, after all that is slow about it.
pub const COMMIT: &str = "commit";
/// Just before the orchestrator prepares a launch workspace.
pub const WORKSPACE: &str = "workspace";
/// The next message to be sent, composed and not yet on its way.
pub const SEND: &str = "send";
/// A button answer is about to send its Bot API request.
pub const CALLBACK_SEND: &str = "callback-send";
/// Telegram accepted a part, but its delivery is not yet recorded.
pub const RECORD_PART: &str = "record-part";

type Armed = (oneshot::Sender<()>, oneshot::Receiver<()>);

#[derive(Clone, Default)]
pub struct Pauses(Arc<Mutex<HashMap<&'static str, Armed>>>);

/// One held step.
pub struct Hold {
    reached: oneshot::Receiver<()>,
    release: oneshot::Sender<()>,
}

impl Hold {
    /// Waits until the step is reached.
    pub async fn reached(&mut self) {
        let _ = (&mut self.reached).await;
    }

    /// Lets the step go on.
    pub fn release(self) {
        let _ = self.release.send(());
    }
}

impl Pauses {
    /// Holds the next arrival at `at`.
    pub fn hold(&self, at: &'static str) -> Hold {
        let (arrive, reached) = oneshot::channel();
        let (release, released) = oneshot::channel();
        self.0.lock().unwrap().insert(at, (arrive, released));
        Hold { reached, release }
    }

    pub(crate) async fn reach(&self, at: &'static str) {
        let armed = self.0.lock().unwrap().remove(at);
        if let Some((arrive, released)) = armed {
            let _ = arrive.send(());
            let _ = released.await;
        }
    }
}
