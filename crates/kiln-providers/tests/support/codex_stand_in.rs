//! A small Codex for tests of Terminal threads: an app-server that many clients share over its
//! socket ([`Server`]), and a CLI that attaches to it ([`Cli`]). They speak the frames Codex
//! 0.177 does and keep its rules that matter here: a thread can't be resumed before it has been
//! named or used, only a thread that nobody holds takes a new `config`, and a server request goes
//! to every client, of which the first to answer counts.
//!
//! What a turn does is written in its prompt, as steps separated by `;` (see [`Server::act`]).

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpStream, UnixListener, UnixStream};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use kiln_providers::error::{ProviderError, Result};
use kiln_providers::transport::{LaunchSpec, Launcher, Transport};

/// The app-server. Threads are kept in `home`, so another one finds them.
#[derive(Clone)]
pub struct Server(Arc<State>);

struct State {
    home: PathBuf,
    inner: Mutex<Inner>,
    ended: Notify,
}

#[derive(Default)]
struct Inner {
    next: u64,
    clients: HashMap<u64, mpsc::UnboundedSender<Value>>,
    threads: HashMap<String, Thread>,
    asked: HashMap<u64, (String, oneshot::Sender<Value>)>,
    /// Every request and answer, with the client that sent it.
    received: Vec<(u64, Value)>,
}

struct Thread {
    subscribers: BTreeSet<u64>,
    params: Value,
    settings: Value,
    ephemeral: bool,
    active: Option<(String, Arc<Notify>)>,
}

impl Thread {
    /// Codex unloads a thread that nobody holds and that does nothing, however its last client left.
    fn is_done_with(&self) -> bool {
        self.subscribers.is_empty() && self.active.is_none()
    }
}

impl Server {
    pub fn new(home: &Path) -> Self {
        let _ = std::fs::create_dir_all(home.join("threads"));
        Self(Arc::new(State {
            home: home.into(),
            inner: Mutex::default(),
            ended: Notify::new(),
        }))
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.0.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Every request with this method, by the client that sent it.
    pub fn received(&self, method: &str) -> Vec<(u64, Value)> {
        let inner = self.inner();
        let received = inner.received.iter();
        received
            .filter(|(_, frame)| frame["method"] == method)
            .map(|(client, frame)| (*client, frame["params"].clone()))
            .collect()
    }

    /// Hangs up on every client, as a server that dies does.
    pub fn end(&self) {
        self.0.ended.notify_waiters();
    }

    /// Serves until [`Self::end`].
    pub async fn serve(self, listener: UnixListener) {
        let mut clients = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                () = self.0.ended.notified() => return,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { return };
                    clients.spawn(self.clone().client(stream));
                }
            }
        }
    }

    /// Serves the one client on standard input and output.
    async fn serve_lines(self) {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        let (send, mut outbound) = mpsc::unbounded_channel::<Value>();
        self.inner().clients.insert(0, send);
        loop {
            tokio::select! {
                Some(frame) = outbound.recv() => println!("\n{frame}"),
                line = lines.next_line() => match line {
                    Ok(Some(line)) => self.on_frame(0, serde_json::from_str(&line).expect("JSON")),
                    _ => return,
                },
            }
        }
    }

    async fn client(self, stream: tokio::net::UnixStream) {
        let Ok(socket) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        let (mut sink, mut source) = socket.split();
        let (send, mut outbound) = mpsc::unbounded_channel::<Value>();
        let client = {
            let mut inner = self.inner();
            inner.next += 1;
            let client = inner.next;
            inner.clients.insert(client, send);
            client
        };
        loop {
            tokio::select! {
                frame = outbound.recv() => {
                    let Some(frame) = frame else { break };
                    if sink.send(Message::text(frame.to_string())).await.is_err() {
                        break;
                    }
                }
                message = source.next() => match message {
                    Some(Ok(Message::Text(text))) => {
                        let frame: Value = serde_json::from_str(&text).expect("JSON");
                        self.on_frame(client, frame);
                    }
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                    Some(Ok(_)) => {}
                },
            }
        }
        let mut inner = self.inner();
        inner.clients.remove(&client);
        inner.threads.retain(|_, thread| {
            let held = thread.subscribers.remove(&client);
            !(held && thread.is_done_with())
        });
    }

    fn on_frame(&self, client: u64, frame: Value) {
        self.inner().received.push((client, frame.clone()));
        let Some(method) = frame["method"].as_str() else {
            let id = frame["id"].as_u64().unwrap_or(u64::MAX);
            let asked = self.inner().asked.remove(&id);
            if let Some((thread, answer)) = asked {
                self.tell(
                    &thread,
                    "serverRequest/resolved",
                    json!({"threadId": thread, "requestId": id}),
                );
                let _ = answer.send(frame);
            }
            return;
        };
        if frame["id"].is_null() {
            return;
        }
        let (answer, then) = self.request(client, method, &frame["params"]);
        let answer = match answer {
            Ok(result) => json!({"id": frame["id"], "result": result}),
            Err(message) => {
                json!({"id": frame["id"], "error": {"code": -32600, "message": message}})
            }
        };
        if let Some(client) = self.inner().clients.get(&client) {
            let _ = client.send(answer);
        }
        if let Some((thread, turn, stop, prompt)) = then {
            tokio::spawn(self.clone().run_turn(thread, turn, stop, prompt));
        }
    }

    fn file(&self, thread: &str) -> PathBuf {
        self.0.home.join("threads").join(thread)
    }

    fn tell(&self, thread: &str, method: &str, params: Value) {
        let inner = self.inner();
        let Some(of) = inner.threads.get(thread) else {
            return;
        };
        for client in &of.subscribers {
            if let Some(client) = inner.clients.get(client) {
                let _ = client.send(json!({"method": method, "params": params}));
            }
        }
    }

    fn open(&self, client: u64, id: &str, params: &Value, ephemeral: bool) -> Value {
        let settings = json!({
            "model": params["model"].as_str().unwrap_or("default-model"),
            "effort": params["config"]["model_reasoning_effort"],
            "approvalPolicy": params["approvalPolicy"].as_object().map_or_else(
                || json!(params["approvalPolicy"].as_str().unwrap_or("on-request")),
                |policy| json!(policy),
            ),
            "sandboxPolicy": {"type": match params["sandbox"].as_str() {
                Some("danger-full-access") => "dangerFullAccess",
                Some("workspace-write") => "workspaceWrite",
                _ => "readOnly",
            }},
        });
        let mut inner = self.inner();
        let thread = inner
            .threads
            .entry(id.to_owned())
            .or_insert_with(|| Thread {
                subscribers: BTreeSet::new(),
                params: params.clone(),
                settings,
                ephemeral,
                active: None,
            });
        thread.subscribers.insert(client);
        json!({
            "thread": {"id": id, "ephemeral": thread.ephemeral, "turns": []},
            "model": thread.settings["model"],
            "reasoningEffort": thread.settings["effort"],
            "approvalPolicy": thread.settings["approvalPolicy"],
            "sandbox": thread.settings["sandboxPolicy"],
        })
    }

    #[allow(clippy::type_complexity)]
    fn request(
        &self,
        client: u64,
        method: &str,
        params: &Value,
    ) -> (
        std::result::Result<Value, String>,
        Option<(String, String, Arc<Notify>, String)>,
    ) {
        let thread = params["threadId"].as_str().unwrap_or_default().to_owned();
        let known = self.inner().threads.contains_key(&thread);
        let result = match method {
            "initialize" => json!({"userAgent": "T3 Code/0.177.4 (stand-in)"}),
            "config/read" => json!({"config": {}, "origins": {}}),
            "model/list" => json!({"data": [{
                "id": "gpt-6-luna", "model": "gpt-6-luna", "displayName": "GPT-6-Luna",
                "description": "", "hidden": false, "isDefault": true,
                "supportedReasoningEfforts": [], "defaultReasoningEffort": "low",
            }], "nextCursor": null}),
            "thread/start" => {
                let id = uuid::Uuid::new_v4().to_string();
                let opened = self.open(client, &id, params, params["ephemeral"] == true);
                let clients: Vec<_> = self.inner().clients.values().cloned().collect();
                for client in clients {
                    let _ = client.send(json!({
                        "method": "thread/started", "params": {"thread": opened["thread"]},
                    }));
                }
                opened
            }
            "thread/resume" => {
                if !self.file(&thread).exists() {
                    return (
                        Err(format!("no rollout found for thread id {thread}")),
                        None,
                    );
                }
                self.open(client, &thread, params, false)
            }
            "thread/fork" => {
                let id = uuid::Uuid::new_v4().to_string();
                let ephemeral = params["ephemeral"] == true;
                if !ephemeral {
                    let _ = std::fs::write(self.file(&id), "");
                }
                let mut params = params.clone();
                if params["cwd"].is_null() {
                    params["cwd"] = json!(self.cwd(&thread));
                }
                self.open(client, &id, &params, ephemeral)
            }
            "thread/loaded/list" => {
                let inner = self.inner();
                json!({"data": inner.threads.keys().collect::<Vec<_>>(), "nextCursor": null})
            }
            "thread/unsubscribe" => {
                let mut inner = self.inner();
                if let Some(of) = inner.threads.get_mut(&thread) {
                    of.subscribers.remove(&client);
                    if of.is_done_with() {
                        inner.threads.remove(&thread);
                    }
                }
                json!({"status": "unsubscribed"})
            }
            "thread/name/set" => {
                let _ = std::fs::write(self.file(&thread), params["name"].to_string());
                json!({})
            }
            "thread/settings/update" => {
                let settings = {
                    let mut inner = self.inner();
                    let Some(of) = inner.threads.get_mut(&thread) else {
                        return (Err(format!("thread not found: {thread}")), None);
                    };
                    for (key, value) in params.as_object().into_iter().flatten() {
                        if key != "threadId" {
                            of.settings[key] = value.clone();
                        }
                    }
                    of.settings.clone()
                };
                self.tell(
                    &thread,
                    "thread/settings/updated",
                    json!({"threadId": thread, "threadSettings": settings}),
                );
                json!({})
            }
            "turn/start" | "thread/shellCommand" if known => {
                let prompt = match params["command"].as_str() {
                    Some(command) => format!("!{command}"),
                    None => params["input"][0]["text"]
                        .as_str()
                        .unwrap_or_default()
                        .into(),
                };
                if prompt.starts_with("refuse") {
                    return (Err("refused".into()), None);
                }
                let turn = uuid::Uuid::new_v4().to_string();
                let stop = Arc::new(Notify::new());
                let mut inner = self.inner();
                let of = inner.threads.get_mut(&thread).expect("known");
                if of.active.is_some() {
                    return (Err("a turn is already running".into()), None);
                }
                if !of.ephemeral {
                    let _ = std::fs::write(self.file(&thread), "");
                }
                of.active = Some((turn.clone(), stop.clone()));
                return (
                    Ok(json!({"turn": {"id": turn, "status": "inProgress", "items": []}})),
                    Some((thread, turn, stop, prompt)),
                );
            }
            "turn/steer" if known => {
                let Some(turn) = self.active(&thread) else {
                    return (Err("no active turn to steer".into()), None);
                };
                self.user_message(&thread, &turn, params["input"][0]["text"].clone());
                json!({"turnId": turn})
            }
            "turn/interrupt" => {
                let inner = self.inner();
                match inner.threads.get(&thread).and_then(|of| of.active.as_ref()) {
                    Some((_, stop)) => stop.notify_one(),
                    None => return (Err("no active turn to interrupt".into()), None),
                }
                json!({})
            }
            _ if !thread.is_empty() && !known => {
                return (Err(format!("thread not found: {thread}")), None);
            }
            _ => json!({}),
        };
        (Ok(result), None)
    }

    fn active(&self, thread: &str) -> Option<String> {
        let inner = self.inner();
        let of = inner.threads.get(thread)?;
        of.active.as_ref().map(|(turn, _)| turn.clone())
    }

    fn item(&self, thread: &str, turn: &str, done: bool, item: Value) {
        let method = if done {
            "item/completed"
        } else {
            "item/started"
        };
        self.tell(
            thread,
            method,
            json!({"threadId": thread, "turnId": turn, "item": item}),
        );
    }

    fn user_message(&self, thread: &str, turn: &str, text: Value) {
        let item = json!({
            "type": "userMessage", "id": uuid::Uuid::new_v4().to_string(),
            "content": [{"type": "text", "text": text}],
        });
        self.item(thread, turn, false, item.clone());
        self.item(thread, turn, true, item);
    }

    /// Begins a turn that no client asked for, as a goal or a queued message does.
    pub fn begins_itself(&self, thread: &str, prompt: &str) {
        let turn = uuid::Uuid::new_v4().to_string();
        let stop = Arc::new(Notify::new());
        let mut inner = self.inner();
        let of = inner.threads.get_mut(thread).expect("a loaded thread");
        of.active = Some((turn.clone(), stop.clone()));
        drop(inner);
        tokio::spawn(
            self.clone()
                .run_turn(thread.into(), turn, stop, prompt.into()),
        );
    }

    async fn run_turn(self, thread: String, turn: String, stop: Arc<Notify>, prompt: String) {
        self.tell(
            &thread,
            "turn/started",
            json!({"threadId": thread, "turn": {"id": turn, "status": "inProgress", "items": []}}),
        );
        let status = tokio::select! {
            () = stop.notified() => "interrupted",
            () = self.play(&thread, &turn, &prompt) => "completed",
        };
        // What it still asked is withdrawn.
        let withdrawn: Vec<u64> = {
            let mut inner = self.inner();
            let ids = inner.asked.iter();
            let ids: Vec<u64> = ids
                .filter(|(_, (of, _))| *of == thread)
                .map(|(id, _)| *id)
                .collect();
            for id in &ids {
                inner.asked.remove(id);
            }
            ids
        };
        for id in withdrawn {
            self.tell(
                &thread,
                "serverRequest/resolved",
                json!({"threadId": thread, "requestId": id}),
            );
        }
        if let Some(of) = self.inner().threads.get_mut(&thread) {
            of.active = None;
        }
        self.tell(
            &thread,
            "turn/completed",
            json!({"threadId": thread, "turn": {"id": turn, "status": status, "items": []}}),
        );
        let mut inner = self.inner();
        if inner.threads.get(&thread).is_some_and(Thread::is_done_with) {
            inner.threads.remove(&thread);
        }
    }

    async fn play(&self, thread: &str, turn: &str, prompt: &str) {
        if let Some(command) = prompt.strip_prefix('!') {
            self.command(thread, turn, "userShell", command).await;
            return;
        }
        if !prompt.is_empty() {
            self.user_message(thread, turn, json!(prompt));
        }
        for step in prompt.split(';') {
            self.act(thread, turn, step.trim()).await;
        }
    }

    /// `write FILE TEXT` changes a file in the thread's folder, `ask COMMAND` runs one if it is
    /// approved, `wait` goes on until the turn is stopped, `crash` ends the server, `spawn TEXT`
    /// has a subagent say something, `spawn ask COMMAND` has one ask, `mcp` lists the tools of
    /// Kiln's MCP server, `replay FILE` does what a recorded turn did, and anything else is said
    /// back. Codex refuses a prompt that begins with `refuse`.
    async fn act(&self, thread: &str, turn: &str, step: &str) {
        let (verb, rest) = step.split_once(' ').unwrap_or((step, ""));
        match verb {
            "write" => {
                let (file, text) = rest.split_once(' ').unwrap_or((rest, ""));
                let path = self.cwd(thread).join(file);
                let old = std::fs::read_to_string(&path).unwrap_or_default();
                std::fs::write(&path, format!("{old}{text}\n")).expect("a folder to write in");
                let item = json!({
                    "type": "fileChange", "id": format!("change-{}", uuid::Uuid::new_v4()),
                    "changes": [{"path": path, "kind": {"type": "add"}, "diff": text}],
                    "status": "completed",
                });
                self.item(thread, turn, true, item);
            }
            "ask" => {
                let id = format!("exec-{}", uuid::Uuid::new_v4());
                let answer = self.ask(thread, turn, &id, rest).await;
                if answer["result"]["decision"]
                    .as_str()
                    .is_some_and(|decision| decision.starts_with("accept"))
                {
                    self.command(thread, turn, "agent", rest).await;
                } else {
                    self.say(thread, turn, "declined").await;
                }
            }
            // The same item asks again once it has its first answer.
            "twice" => {
                let id = format!("exec-{}", uuid::Uuid::new_v4());
                self.ask(thread, turn, &id, rest).await;
                self.ask(thread, turn, &id, rest).await;
            }
            "wait" => std::future::pending().await,
            "crash" => {
                self.end();
                std::future::pending().await
            }
            "spawn" => self.spawn(thread, turn, rest).await,
            "replay" => self.replay(thread, turn, Path::new(rest)).await,
            "mcp" => {
                let said = self.mcp(thread).await;
                self.say(thread, turn, &said).await;
            }
            "" => {}
            _ => self.say(thread, turn, step).await,
        }
    }

    fn cwd(&self, thread: &str) -> PathBuf {
        let inner = self.inner();
        let cwd = inner
            .threads
            .get(thread)
            .and_then(|of| of.params["cwd"].as_str());
        cwd.map_or_else(|| "/nowhere".into(), PathBuf::from)
    }

    async fn ask(&self, thread: &str, turn: &str, item: &str, command: &str) -> Value {
        self.ask_clients(
            thread,
            "item/commandExecution/requestApproval",
            json!({"threadId": thread, "turnId": turn, "itemId": item, "command": command}),
        )
        .await
    }

    /// What Codex sent in the first turn of a recording of T3's, as this turn. The start and end
    /// of the turn and its user message are this server's own.
    async fn replay(&self, thread: &str, turn: &str, recording: &Path) {
        let recording = std::fs::read_to_string(recording).expect("a recording");
        let mut started = None;
        for line in recording.lines() {
            let line: Value = serde_json::from_str(line).expect("JSON");
            let (frame, label) = (&line["frame"], &line["label"]);
            if line["type"] != "emit_inbound" {
                continue;
            }
            let Some((old_thread, old_turn)) = &started else {
                if label == "turn/started" {
                    let text = |value: &Value| value.as_str().expect("an id").to_owned();
                    let params = &frame["params"];
                    started = Some((text(&params["threadId"]), text(&params["turn"]["id"])));
                }
                continue;
            };
            let of_turn = frame["params"]["threadId"] == **old_thread;
            let params = frame["params"]
                .to_string()
                .replace(old_thread, thread)
                .replace(old_turn, turn);
            let params: Value = serde_json::from_str(&params).expect("JSON");
            match frame["method"].as_str() {
                Some("turn/completed") if of_turn => return,
                Some("serverRequest/resolved") | None => {}
                Some(_) if of_turn && params["item"]["type"] == "userMessage" => {}
                Some(method) if frame["id"].is_null() => self.tell(thread, method, params),
                Some(method) => {
                    self.ask_clients(thread, method, params).await;
                }
            }
        }
    }

    /// The first answer of the thread's clients.
    async fn ask_clients(&self, thread: &str, method: &str, params: Value) -> Value {
        let (answer, answered) = oneshot::channel();
        let (id, clients) = {
            let mut inner = self.inner();
            inner.next += 1;
            let id = inner.next;
            inner.asked.insert(id, (thread.into(), answer));
            let of = &inner.threads[thread];
            let clients: Vec<_> = of
                .subscribers
                .iter()
                .filter_map(|client| inner.clients.get(client).cloned())
                .collect();
            (id, clients)
        };
        for client in clients {
            let _ = client.send(json!({"id": id, "method": method, "params": params}));
        }
        answered.await.unwrap_or_default()
    }

    async fn command(&self, thread: &str, turn: &str, source: &str, command: &str) {
        let id = format!("command-{}", uuid::Uuid::new_v4());
        let mut item = json!({
            "type": "commandExecution", "id": id, "command": command, "source": source,
            "cwd": self.cwd(thread), "status": "inProgress",
        });
        self.item(thread, turn, false, item.clone());
        let output = tokio::process::Command::new("/bin/sh")
            .args(["-c", command])
            .current_dir(self.cwd(thread))
            .output()
            .await
            .expect("a shell");
        item["status"] = json!("completed");
        item["exitCode"] = json!(output.status.code());
        item["aggregatedOutput"] = json!(String::from_utf8_lossy(&output.stdout));
        self.item(thread, turn, true, item);
    }

    async fn say(&self, thread: &str, turn: &str, text: &str) {
        let id = format!("msg-{}", uuid::Uuid::new_v4());
        let item = |text: &str| json!({"type": "agentMessage", "id": id, "text": text, "phase": "final_answer"});
        self.item(thread, turn, false, item(""));
        let half = text.len() / 2;
        let half = (half..text.len())
            .find(|at| text.is_char_boundary(*at))
            .unwrap_or(0);
        for delta in [&text[..half], &text[half..]] {
            self.tell(
                thread,
                "item/agentMessage/delta",
                json!({"threadId": thread, "turnId": turn, "itemId": id, "delta": delta}),
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        self.item(thread, turn, true, item(text));
    }

    async fn spawn(&self, thread: &str, turn: &str, prompt: &str) {
        let child = uuid::Uuid::new_v4().to_string();
        {
            let mut inner = self.inner();
            let (subscribers, params) = {
                let of = &inner.threads[thread];
                (of.subscribers.clone(), of.params.clone())
            };
            inner.threads.insert(
                child.clone(),
                Thread {
                    subscribers,
                    params,
                    settings: Value::Null,
                    ephemeral: false,
                    active: None,
                },
            );
        }
        let id = format!("spawn-{}", uuid::Uuid::new_v4());
        let item = json!({
            "type": "subAgentActivity", "id": id, "kind": "started", "agentThreadId": child,
            "agentPath": "/root/helper", "prompt": prompt,
        });
        self.item(thread, turn, false, item.clone());
        self.item(thread, turn, true, item);
        let stop = Arc::new(Notify::new());
        let of_child = uuid::Uuid::new_v4().to_string();
        Box::pin(
            self.clone()
                .run_turn(child, of_child, stop, prompt.to_owned()),
        )
        .await;
    }

    /// The answer of Kiln's MCP server to `tools/list`, as the thread's `config` has it called.
    async fn mcp(&self, thread: &str) -> String {
        let server = {
            let inner = self.inner();
            inner.threads[thread].params["config"]["mcp_servers.t3-code"].clone()
        };
        let Some(url) = server["url"].as_str() else {
            return "no MCP server".into();
        };
        let authorization = server["http_headers"]["Authorization"]
            .as_str()
            .unwrap_or_default();
        let hello = json!({
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "codex", "version": "0.177.4"},
        });
        let opened = post(url, authorization, "", "initialize", hello).await;
        let mut headers = opened.lines().filter_map(|line| line.split_once(": "));
        let session = headers.find(|(name, _)| name.eq_ignore_ascii_case("mcp-session-id"));
        let session = session.map_or("", |(_, session)| session);
        let answer = post(url, authorization, session, "tools/list", json!({})).await;
        let status = answer.split(' ').nth(1).unwrap_or("no status");
        let waits = answer.contains("t3_thread_wait");
        format!("MCP {status}, t3_thread_wait: {waits}")
    }
}

/// One request to an MCP server. Returns the whole HTTP response, or nothing.
async fn post(
    url: &str,
    authorization: &str,
    session: &str,
    method: &str,
    params: Value,
) -> String {
    let (host, path) = url
        .trim_start_matches("http://")
        .split_once('/')
        .unwrap_or_default();
    // An empty one would be taken for a session.
    let session = if session.is_empty() {
        String::new()
    } else {
        format!("mcp-session-id: {session}\r\n")
    };
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
    let request = format!(
        "POST /{path} HTTP/1.1\r\nhost: {host}\r\nauthorization: {authorization}\r\n{session}\
         content-type: application/json\r\n\
         accept: application/json, text/event-stream\r\nconnection: close\r\n\
         content-length: {}\r\n\r\n{body}",
        body.len(),
    );
    let mut answer = Vec::new();
    if let Ok(mut stream) = TcpStream::connect(host).await {
        let _ = stream.write_all(request.as_bytes()).await;
        let _ = stream.read_to_end(&mut answer).await;
    }
    String::from_utf8_lossy(&answer).into_owned()
}

/// Starts the app-server in the test's own process, on the socket it is told to listen on.
#[async_trait]
impl Launcher for Server {
    async fn launch(&self, spec: LaunchSpec) -> Result<Transport> {
        let path = spec.socket.clone();
        let path = path.ok_or_else(|| ProviderError::Spawn("not asked for a socket".into()))?;
        let listener =
            UnixListener::bind(&path).map_err(|e| ProviderError::Spawn(e.to_string()))?;
        let (stdin, no_input) = mpsc::channel(1);
        let (no_output, stdout) = mpsc::channel(1);
        let server = self.clone();
        tokio::spawn(async move {
            let _process = (no_input, no_output);
            server.serve(listener).await;
            let _ = std::fs::remove_file(&path);
            let _ = path.parent().map(std::fs::remove_dir);
        });
        Ok(Transport::new(stdin, stdout, Box::new(())))
    }
}

/// Runs as the `codex` binary with these arguments, and returns the exit status. `old`: a Codex
/// from before `--listen`.
pub async fn main(args: &[String], home: &Path, old: bool) -> i32 {
    if args.first().is_some_and(|arg| arg == "app-server") {
        let listen = args.iter().find_map(|arg| arg.strip_prefix("unix://"));
        match listen {
            Some(_) if old => {
                eprintln!("error: unexpected argument '--listen' found");
                return 2;
            }
            Some(path) => {
                let listener = UnixListener::bind(path).expect("a free socket");
                Server::new(home).serve(listener).await;
            }
            None => Server::new(home).serve_lines().await,
        }
        return 0;
    }
    let (typing, typed) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let _ = typing.send(line);
        }
    });
    Cli::run(args, typed, |line| println!("{line}")).await
}

/// What a line typed in the CLI does: `/new`, `/resume ID`, `/fork`, `/side PROMPT`, `/quit`,
/// `!COMMAND`, `/set KEY JSON` (a setting), `/raw METHOD JSON`, `yes` and `no` (to a prompt),
/// `esc`. Anything else is a prompt, or joins the turn that runs.
pub struct Cli {
    socket: WebSocketStream<UnixStream>,
    thread: String,
    turn: Option<String>,
    asked: Option<Value>,
    next: u64,
}

/// Connects as soon as something listens at `path`.
async fn connect(path: &Path) -> std::result::Result<WebSocketStream<UnixStream>, String> {
    let stream = loop {
        match UnixStream::connect(path).await {
            Ok(stream) => break stream,
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    };
    let connecting = tokio_tungstenite::client_async("ws://localhost/", stream).await;
    connecting
        .map(|(socket, _)| socket)
        .map_err(|e| e.to_string())
}

impl Cli {
    /// Runs `codex resume ID --remote unix://PATH … [-- PROMPT]`. Tells `out` what it shows.
    /// Returns its exit status. Like Codex's own, it doesn't end when the server does.
    pub async fn run(
        args: &[String],
        mut typed: mpsc::UnboundedReceiver<String>,
        out: impl Fn(String),
    ) -> i32 {
        let after = |flag: &str| {
            let at = args.iter().position(|arg| arg == flag)?;
            args.get(at + 1).cloned()
        };
        let (Some(thread), Some(remote)) = (after("resume"), after("--remote")) else {
            out(format!("error: not understood: {args:?}"));
            return 2;
        };
        let path = PathBuf::from(remote.trim_start_matches("unix://"));
        let connecting = connect(&path);
        let Ok(Ok(socket)) = tokio::time::timeout(Duration::from_secs(10), connecting).await else {
            out("error: can't connect".into());
            return 1;
        };
        let mut cli = Cli {
            socket,
            thread: thread.clone(),
            turn: None,
            asked: None,
            next: 0,
        };
        let info = json!({"clientInfo": {"name": "codex-tui", "version": "0.177.4"}});
        let _ = cli.call("initialize", info, &out).await;
        let resumed = cli
            .call("thread/resume", json!({"threadId": thread}), &out)
            .await;
        if let Err(error) = resumed {
            out(format!("error: {error}"));
            return 1;
        }
        out(format!("resumed {thread}"));
        if let Some(prompt) = after("--") {
            cli.line(&prompt, &out).await;
        }
        loop {
            tokio::select! {
                line = typed.recv() => match line {
                    Some(line) if line == "/quit" => return 0,
                    Some(line) => cli.line(&line, &out).await,
                    None => std::future::pending().await,
                },
                message = cli.socket.next() => match message {
                    Some(Ok(Message::Text(text))) => {
                        cli.on_frame(&serde_json::from_str(&text).expect("JSON"), &out);
                    }
                    Some(Ok(_)) => {}
                    _ => {
                        out("Reconnecting to server…".into());
                        std::future::pending().await
                    }
                },
            }
        }
    }

    async fn send(&mut self, frame: Value) {
        let _ = self.socket.send(Message::text(frame.to_string())).await;
    }

    async fn call(
        &mut self,
        method: &str,
        params: Value,
        out: &impl Fn(String),
    ) -> std::result::Result<Value, String> {
        self.next += 1;
        let id = json!(self.next);
        self.send(json!({"id": id, "method": method, "params": params}))
            .await;
        while let Some(Ok(message)) = self.socket.next().await {
            let Message::Text(text) = message else {
                continue;
            };
            let frame: Value = serde_json::from_str(&text).expect("JSON");
            if frame["method"].is_null() && frame["id"] == id {
                return match frame["error"]["message"].as_str() {
                    Some(error) => Err(error.into()),
                    None => Ok(frame["result"].clone()),
                };
            }
            self.on_frame(&frame, out);
        }
        Err("the server is gone".into())
    }

    async fn line(&mut self, line: &str, out: &impl Fn(String)) {
        let thread = json!(self.thread);
        let (verb, rest) = line.split_once(' ').unwrap_or((line, ""));
        let prompt = |thread: &Value, text: &str| json!({"threadId": thread, "input": [{"type": "text", "text": text}]});
        let result = match verb {
            "/new" | "/resume" | "/fork" => {
                let (method, params) = match verb {
                    "/new" => ("thread/start", json!({"cwd": null, "config": null})),
                    "/resume" => ("thread/resume", json!({"threadId": rest})),
                    _ => ("thread/fork", json!({"threadId": thread})),
                };
                match self.call(method, params, out).await {
                    Ok(opened) => {
                        self.thread = opened["thread"]["id"].as_str().expect("an id").into();
                        self.turn = None;
                        out(format!("opened {}", self.thread));
                        self.call("thread/unsubscribe", json!({"threadId": thread}), out)
                            .await
                    }
                    failed => failed,
                }
            }
            "/side" => {
                let params = json!({"threadId": thread, "ephemeral": true});
                match self.call("thread/fork", params, out).await {
                    Ok(side) => {
                        self.call("turn/start", prompt(&side["thread"]["id"], rest), out)
                            .await
                    }
                    failed => failed,
                }
            }
            "/set" => {
                let (key, value) = rest.split_once(' ').expect("a value");
                let value: Value = serde_json::from_str(value).expect("JSON");
                self.call(
                    "thread/settings/update",
                    json!({"threadId": thread, key: value}),
                    out,
                )
                .await
            }
            "/raw" => {
                let (method, params) = rest.split_once(' ').expect("params");
                let params = serde_json::from_str(params).expect("JSON");
                self.call(method, params, out).await
            }
            // With no prompt open these do nothing: an answer can lose to one from elsewhere and
            // arrive once the prompt is gone, and it must not become a prompt of its own.
            "yes" | "no" => {
                if let Some(id) = self.asked.take() {
                    let decision = if verb == "yes" { "accept" } else { "decline" };
                    self.send(json!({"id": id, "result": {"decision": decision}}))
                        .await;
                }
                return;
            }
            "esc" => {
                let params = json!({"threadId": thread, "turnId": self.turn});
                self.call("turn/interrupt", params, out).await
            }
            _ if line.starts_with('!') => {
                let params = json!({"threadId": thread, "command": &line[1..]});
                self.call("thread/shellCommand", params, out).await
            }
            _ if self.turn.is_some() => self.call("turn/steer", prompt(&thread, line), out).await,
            _ => self.call("turn/start", prompt(&thread, line), out).await,
        };
        if let Err(error) = result {
            out(format!("error: {error}"));
        }
    }

    fn on_frame(&mut self, frame: &Value, out: &impl Fn(String)) {
        let params = &frame["params"];
        match frame["method"].as_str().unwrap_or_default() {
            "turn/started" if params["threadId"] == self.thread => {
                self.turn = params["turn"]["id"].as_str().map(String::from);
            }
            "turn/completed" => {
                if params["threadId"] == self.thread {
                    self.turn = None;
                }
                out(format!("turn {}", params["turn"]["status"]));
            }
            "item/completed" if params["item"]["type"] == "agentMessage" => {
                out(format!("said {}", params["item"]["text"]));
            }
            "item/commandExecution/requestApproval" => {
                self.asked = Some(frame["id"].clone());
                out(format!("asks {}", params["command"]));
            }
            "serverRequest/resolved" if self.asked.as_ref() == Some(&params["requestId"]) => {
                self.asked = None;
                out("prompt gone".into());
            }
            _ => {}
        }
    }
}
