//! What lies between Codex's CLI and the app-server: the CLI connects here, and everything it
//! and Codex say is passed on as it is, except for what Kiln has to know or decide first.
//!
//! - What begins a turn in the thread's conversation waits until its start is recorded.
//! - Another conversation the CLI opens (`/new`, `/resume`, `/fork`) gets the thread's
//!   configuration, and is the thread's from then on. While a turn runs it is refused, as the
//!   rest of the turn would be lost.
//! - The conversation of another Kiln thread is refused: its turns are not this thread's.
//! - Of an answer given here and one given elsewhere, only the first is passed on ([`Answers`]).
//! - One that isn't kept (`/side`) is the CLI's own, and not recorded.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};

use super::super::socket::{connect, fragments, refusal};
#[cfg(doc)]
use super::cli::Answers;
use super::cli::{Session, user_text};
use crate::cli::{Owner, SessionChange};

const CONNECT_WITHIN: Duration = Duration::from_secs(15);
const ANOTHER_THREADS: &str = "This conversation belongs to another Kiln thread. Open that \
thread in Kiln to go on with it.";
const BUSY: &str = "Codex is still working in this thread. Wait until it is done, or stop it \
with Esc, then try again.";

/// Takes the CLI's connections. It makes a new one when it has lost the last.
pub(super) async fn serve(session: Arc<Session>, listener: UnixListener, codex: PathBuf) {
    let mut connections = JoinSet::new();
    while let Ok((stream, _)) = listener.accept().await {
        while connections.try_join_next().is_some() {}
        let relay = Relay {
            session: session.clone(),
            tracked: Mutex::default(),
        };
        let codex = codex.clone();
        connections.spawn(async move { relay.run(stream, codex).await });
    }
}

struct Relay {
    session: Arc<Session>,
    /// Requests whose answer Kiln looks at, by their id as JSON.
    tracked: Mutex<HashMap<String, Tracked>>,
}

enum Tracked {
    /// Begins a turn that has been reported.
    Turn,
    /// Opens a conversation for the thread to go on with.
    Conversation {
        why: SessionChange,
        /// It was [reserved](crate::cli::Owners::reserve).
        reserved: Option<String>,
    },
    /// Opens one that is not kept.
    Aside,
}

impl Relay {
    async fn run(self, cli: UnixStream, codex: PathBuf) {
        let limits = WebSocketConfig::default()
            .max_message_size(None)
            .max_frame_size(None);
        let Ok(cli) = tokio_tungstenite::accept_async_with_config(cli, Some(limits)).await else {
            return;
        };
        let codex = match tokio::time::timeout(CONNECT_WITHIN, connect(&codex)).await {
            Ok(Ok(codex)) => codex,
            _ => {
                tracing::warn!("Codex's CLI can't be connected to its app-server");
                return;
            }
        };
        let (mut to_cli, mut from_cli) = cli.split();
        let (mut to_codex, mut from_codex) = codex.split();
        // Codex disconnects a client that falls behind, so reading never waits for the CLI.
        let (arrived, mut arrivals) = mpsc::unbounded_channel::<Utf8Bytes>();
        let (down, mut going_down) = mpsc::unbounded_channel::<Utf8Bytes>();
        let refusals = down.clone();
        let relay = &self;
        tokio::select! {
            () = async {
                while let Some(Ok(message)) = from_codex.next().await {
                    if let Message::Text(text) = message {
                        let _ = arrived.send(text);
                    }
                }
            } => {}
            () = async {
                while let Some(text) = arrivals.recv().await {
                    let _ = down.send(relay.codex_says(text).await);
                }
            } => {}
            () = async {
                while let Some(text) = going_down.recv().await {
                    if to_cli.send(Message::Text(text)).await.is_err() {
                        return;
                    }
                }
            } => {}
            () = async {
                while let Some(Ok(message)) = from_cli.next().await {
                    let Message::Text(text) = message else { continue };
                    if !relay.counts(&text) {
                        continue;
                    }
                    match relay.cli_says(&text).await {
                        Ok(changed) => {
                            let text = changed.map_or_else(|| text.to_string(), |f| f.to_string());
                            for part in fragments(text) {
                                if to_codex.send(part).await.is_err() {
                                    return;
                                }
                            }
                        }
                        Err(refusal) => {
                            let _ = refusals.send(refusal.to_string().into());
                        }
                    }
                }
            } => {}
        }
    }

    /// `false`: the CLI answers a request that was answered elsewhere first.
    fn counts(&self, text: &str) -> bool {
        #[derive(Deserialize)]
        struct Head {
            id: Option<Value>,
            method: Option<serde::de::IgnoredAny>,
        }
        match serde_json::from_str(text) {
            Ok(Head {
                id: Some(id),
                method: None,
            }) => self.session.answers.cli_answers(&id),
            _ => true,
        }
    }

    fn track(&self, id: &Value, what: Tracked) {
        let mut tracked = self.tracked.lock().unwrap_or_else(|e| e.into_inner());
        tracked.insert(id.to_string(), what);
    }

    /// Takes the request this answers off the list.
    fn answered(&self, text: &str) -> Option<Tracked> {
        #[derive(Deserialize)]
        struct Head {
            id: Option<Value>,
            method: Option<serde::de::IgnoredAny>,
        }
        let mut tracked = self.tracked.lock().unwrap_or_else(|e| e.into_inner());
        if tracked.is_empty() {
            return None;
        }
        let head: Head = serde_json::from_str(text).ok()?;
        if head.method.is_some() {
            return None;
        }
        tracked.remove(&head.id?.to_string())
    }

    /// Passes a message from Codex on, once Kiln has done its part.
    async fn codex_says(&self, text: Utf8Bytes) -> Utf8Bytes {
        let Some(tracked) = self.answered(&text) else {
            return text;
        };
        let Ok(frame) = serde_json::from_str::<Value>(&text) else {
            return text;
        };
        let opened = &frame["result"];
        match tracked {
            Tracked::Turn => {
                if !frame["error"].is_null() {
                    let message = frame["error"]["message"].as_str();
                    let message = message.unwrap_or("Codex refused the turn.");
                    self.session.refused(message.into()).await;
                }
            }
            Tracked::Aside => {
                if let Some(id) = opened["thread"]["id"].as_str() {
                    self.session.server.leave_to_cli(id);
                }
            }
            Tracked::Conversation { why, reserved } => {
                let release = || {
                    if let Some(id) = &reserved {
                        self.session.input.owners.release(id);
                    }
                };
                if opened.is_null() {
                    release();
                } else if let Err(error) = self.session.go_to(opened, why).await {
                    release();
                    tracing::warn!(%error, "can't follow Codex's CLI to another conversation");
                    let why = format!("Kiln can't follow this conversation: {error}");
                    return refusal(&frame["id"], &why).to_string().into();
                }
            }
        }
        text
    }

    /// What to pass on instead of the message, or the answer that refuses it.
    async fn cli_says(&self, text: &str) -> Result<Option<Value>, Value> {
        let Ok(mut frame) = serde_json::from_str::<Value>(text) else {
            return Ok(None);
        };
        let (Some(method), false) = (frame["method"].as_str(), frame["id"].is_null()) else {
            return Ok(None);
        };
        let method = method.to_owned();
        let id = frame["id"].clone();
        let current = self.session.native_thread_id().await;
        let thread = frame["params"]["threadId"].as_str().map(str::to_owned);
        let ours = thread.is_some() && thread == current;
        let params = &mut frame["params"];
        match method.as_str() {
            "turn/start" | "review/start" | "thread/shellCommand" | "thread/compact/start"
                if ours =>
            {
                // This one is held elsewhere.
                if params["delivery"] == "detached" {
                    return Ok(None);
                }
                if !self.begin(&method, params).await {
                    return Ok(None);
                }
                self.track(&id, Tracked::Turn);
                Ok(Some(frame))
            }
            "thread/start" | "thread/resume" | "thread/fork" => {
                let resumes = method == "thread/resume";
                if resumes && ours {
                    return Ok(None);
                }
                let owners = &self.session.input.owners;
                let mut nobodys = None;
                if !ours && let Some(thread) = &thread {
                    match owners.owner(thread).await {
                        Owner::AnotherThread => return Err(refusal(&id, ANOTHER_THREADS)),
                        // Only to look at it.
                        Owner::Subagent if resumes => return Ok(None),
                        Owner::Nobody if resumes => nobodys = Some(thread.clone()),
                        _ => {}
                    }
                }
                if params["ephemeral"] == true {
                    self.track(&id, Tracked::Aside);
                    return Ok(None);
                }
                let (busy, settings) = self.session.state().await;
                if busy {
                    return Err(refusal(&id, BUSY));
                }
                if let Some(thread) = &nobodys
                    && !owners.reserve(thread).await
                {
                    return Err(refusal(&id, ANOTHER_THREADS));
                }
                self.configure(&method, params, &settings);
                self.track(
                    &id,
                    Tracked::Conversation {
                        why: match method.as_str() {
                            "thread/start" => SessionChange::Cleared,
                            "thread/resume" => SessionChange::Resumed,
                            _ => SessionChange::Other,
                        },
                        reserved: nobodys,
                    },
                );
                Ok(Some(frame))
            }
            _ => {
                if let Some(thread) = thread.filter(|_| !ours && !only_reads(&method))
                    && self.session.input.owners.owner(&thread).await == Owner::AnotherThread
                {
                    return Err(refusal(&id, ANOTHER_THREADS));
                }
                Ok(None)
            }
        }
    }

    /// Reports the turn a request begins, and waits until that is recorded. `false`: it joins the
    /// turn that runs.
    async fn begin(&self, method: &str, params: &mut Value) -> bool {
        let prompt = match method {
            "turn/start" => user_text(&params["input"]),
            "thread/shellCommand" => {
                format!("!{}", params["command"].as_str().unwrap_or_default())
            }
            "review/start" => "/review".into(),
            _ => "/compact".into(),
        };
        let shows_prompt = matches!(method, "turn/start" | "review/start");
        let Some(begins) = self.session.begins(prompt, shows_prompt).await else {
            return false;
        };
        if let Some(instructions) = begins.instructions.filter(|_| method == "turn/start") {
            if !params["additionalContext"].is_object() {
                params["additionalContext"] = json!({});
            }
            params["additionalContext"]["t3_code_instructions"] =
                json!({"kind": "application", "value": instructions});
        }
        let hold = self.session.input.hold;
        if tokio::time::timeout(hold, begins.recorded).await.is_err() {
            tracing::warn!("a Terminal thread's turn goes on before its start is recorded");
        }
        true
    }

    /// Gives a conversation the CLI opens what the thread's own has. The CLI leaves most of it to
    /// the app-server's defaults, among them the folder.
    fn configure(&self, method: &str, params: &mut Value, settings: &Value) {
        let ours = self.session.thread_params();
        params["cwd"] = ours["cwd"].clone();
        if !params["config"].is_object() {
            params["config"] = json!({});
        }
        for (key, value) in ours["config"].as_object().into_iter().flatten() {
            params["config"][key] = value.clone();
        }
        if method != "thread/start" {
            return;
        }
        if params["model"].is_null() {
            params["model"] = settings["model"].clone();
        }
        if params["config"]["model_reasoning_effort"].is_null() && !settings["effort"].is_null() {
            params["config"]["model_reasoning_effort"] = settings["effort"].clone();
        }
        // A named profile stands for all three.
        if !params["permissions"].is_null() {
            return;
        }
        let sandbox = match settings["sandboxPolicy"]["type"].as_str() {
            Some("readOnly") => "read-only",
            Some("workspaceWrite") => "workspace-write",
            Some("dangerFullAccess") => "danger-full-access",
            _ => return,
        };
        params["sandbox"] = json!(sandbox);
        for key in ["approvalPolicy", "approvalsReviewer"] {
            if !settings[key].is_null() {
                params[key] = settings[key].clone();
            }
        }
    }
}

/// Whether a request leaves the thread it names as it is.
fn only_reads(method: &str) -> bool {
    method == "thread/unsubscribe"
        || matches!(
            method.rsplit('/').next(),
            Some("read" | "list" | "get" | "search" | "searchOccurrences")
        )
}
