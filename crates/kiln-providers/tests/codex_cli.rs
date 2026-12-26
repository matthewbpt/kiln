//! A conversation that Codex's own CLI holds: what Kiln reports of it and does in it. The
//! app-server and the CLI are stand-ins (`support/codex_stand_in.rs`), on real sockets.

#[path = "support/codex_stand_in.rs"]
#[allow(dead_code)]
mod stand_in;

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use kiln_providers::cli::{AttachCli, CliControl, Owner, Owners, Reported, SessionChange, Step};
use kiln_providers::codex::socket::SocketLauncher;
use kiln_providers::codex::{CodexAdapter, CodexAdapterConfig};
use kiln_providers::events::{
    ApprovalDecision, ChildRequestEvent, ProviderEvent, RuntimeRequest, RuntimeRequestStatus,
    TurnItemKind, TurnStatus, TurnTerminal,
};
use kiln_providers::models::ModelSelection;
use kiln_providers::provider::{
    InteractionMode, McpServerConfig, NativeThread, OpenSessionInput, ProviderAdapter, RuntimeMode,
    RuntimePolicy, RuntimeRequestResponse,
};
use kiln_providers::transport::Launcher;
use serde_json::{Value, json};
use stand_in::{Cli, Server};
use tokio::sync::mpsc;

const DEADLINE: Duration = Duration::from_secs(20);

async fn soon<T>(what: &str, wait: impl Future<Output = T>) -> T {
    match tokio::time::timeout(DEADLINE, wait).await {
        Ok(value) => value,
        Err(_) => panic!("never happened: {what}"),
    }
}

async fn eventually(what: &str, done: impl Fn() -> bool) {
    soon(what, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

/// Who owns which conversation; the others are nobody's.
#[derive(Clone, Default)]
struct Known(Arc<Mutex<HashMap<String, Owner>>>);

#[async_trait]
impl Owners for Known {
    async fn owner(&self, native_thread_id: &str) -> Owner {
        let known = self.0.lock().unwrap();
        known
            .get(native_thread_id)
            .copied()
            .unwrap_or(Owner::Nobody)
    }

    async fn reserve(&self, _: &str) -> bool {
        true
    }

    fn release(&self, _: &str) {}
}

struct Codex {
    dir: tempfile::TempDir,
    server: Server,
    adapter: CodexAdapter,
    owners: Known,
}

impl Codex {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::new(dir.path());
        let launcher: Arc<dyn Launcher> = Arc::new(server.clone());
        let adapter = CodexAdapter::new(
            CodexAdapterConfig::default(),
            Arc::new(SocketLauncher::new(launcher)),
        );
        Codex {
            dir,
            server,
            adapter,
            owners: Known::default(),
        }
    }

    fn input(&self) -> AttachCli {
        AttachCli {
            thread_id: "thread-1".into(),
            title: "A title".into(),
            cwd: self.dir.path().into(),
            model_selection: ModelSelection::new("gpt-6-luna"),
            runtime_policy: RuntimePolicy {
                runtime_mode: RuntimeMode::ApprovalRequired,
                interaction_mode: InteractionMode::Default,
            },
            native_thread: NativeThread::Start(String::new()),
            first_prompt: None,
            mcp: Some(McpServerConfig {
                endpoint: "http://127.0.0.1:1/mcp".into(),
                authorization_header: "Bearer launch-1".into(),
            }),
            instructions: Some("Collect results yourself.".into()),
            private_dir: self.dir.path().into(),
            hold: DEADLINE,
            owners: Arc::new(self.owners.clone()),
        }
    }

    async fn open(&self) -> Terminal {
        self.open_with(self.input()).await
    }

    async fn open_with(&self, input: AttachCli) -> Terminal {
        let attached = self.adapter.attach_cli(input).await.unwrap();
        let args = attached.launch.args.clone();
        let (typing, typed) = mpsc::unbounded_channel();
        let shown = Arc::new(Mutex::new(Vec::new()));
        let show = shown.clone();
        let cli = tokio::spawn(async move {
            Cli::run(&args, typed, move |line| show.lock().unwrap().push(line)).await
        });
        let mut terminal = Terminal {
            native_thread_id: attached.native_thread_id,
            args: attached.launch.args,
            steps: attached.steps,
            control: attached.control,
            typing,
            shown,
            seen: Vec::new(),
            cli,
        };
        terminal.shows("resumed").await;
        terminal
    }

    fn all(&self, method: &str) -> Vec<Value> {
        let received = self.server.received(method).into_iter();
        received.map(|(_, params)| params).collect()
    }
}

struct Terminal {
    native_thread_id: String,
    args: Vec<String>,
    steps: mpsc::UnboundedReceiver<Reported>,
    control: Arc<dyn CliControl>,
    typing: mpsc::UnboundedSender<String>,
    shown: Arc<Mutex<Vec<String>>>,
    seen: Vec<Step>,
    cli: tokio::task::JoinHandle<i32>,
}

/// A turn, from its start to its end.
struct Turn {
    id: String,
    prompt: String,
    native_thread_id: String,
    by_itself: bool,
    steps: Vec<Step>,
    end: TurnTerminal,
}

impl Turn {
    /// The last text of each thing the agent said.
    fn said(&self) -> Vec<String> {
        let mut said: Vec<(String, String)> = Vec::new();
        for step in &self.steps {
            if let Step::Event(event) = step
                && let ProviderEvent::TurnItemUpdated { turn_item } = &**event
                && let TurnItemKind::AssistantMessage { text, .. } = &turn_item.kind
            {
                said.retain(|(id, _)| *id != turn_item.id);
                said.push((turn_item.id.clone(), text.clone()));
            }
        }
        said.into_iter().map(|(_, text)| text).collect()
    }
}

impl Terminal {
    fn types(&self, line: &str) {
        self.typing.send(line.into()).unwrap();
    }

    async fn shows(&mut self, text: &str) -> String {
        let shown = self.shown.clone();
        soon(&format!("the CLI showing {text}"), async {
            loop {
                let found = {
                    let mut shown = shown.lock().unwrap();
                    let at = shown.iter().position(|line| line.contains(text));
                    at.map(|at| shown.drain(..=at).next_back().unwrap())
                };
                match found {
                    Some(line) => return line,
                    None => tokio::time::sleep(Duration::from_millis(5)).await,
                }
            }
        })
        .await
    }

    /// The next step, which is recorded at once.
    async fn step(&mut self) -> Step {
        let reported = soon("a step", self.steps.recv()).await.expect("a step");
        if let Some(recorded) = reported.recorded {
            let _ = recorded.send(());
        }
        self.seen.push(reported.step.clone());
        reported.step
    }

    async fn until<T>(&mut self, find: impl Fn(&Step) -> Option<T>) -> T {
        loop {
            let step = self.step().await;
            if let Some(found) = find(&step) {
                return found;
            }
        }
    }

    async fn starts(&mut self) -> (String, String) {
        self.until(|step| match step {
            Step::StartTurn {
                provider_turn_id,
                prompt,
                ..
            } => Some((provider_turn_id.clone(), prompt.clone())),
            _ => None,
        })
        .await
    }

    /// The turn's end, which the CLI has seen as well.
    async fn ends(&mut self) -> TurnTerminal {
        let end = self.reported_over().await;
        if end.status != TurnStatus::Failed {
            self.shows("turn ").await;
        }
        end
    }

    async fn reported_over(&mut self) -> TurnTerminal {
        self.until(|step| match step {
            Step::Event(event) => match &**event {
                ProviderEvent::TurnTerminal(end) => Some(end.clone()),
                _ => None,
            },
            _ => None,
        })
        .await
    }

    async fn turn(&mut self) -> Turn {
        let from = self.seen.len();
        let end = self.ends().await;
        let steps = self.seen.split_off(from);
        let start = steps.iter().find_map(|step| match step {
            Step::StartTurn {
                provider_turn_id,
                native_thread_id,
                prompt,
                wake,
            } => Some((provider_turn_id, native_thread_id, prompt, wake)),
            _ => None,
        });
        let (id, native, prompt, wake) = start.expect("the turn's start before its end");
        Turn {
            id: id.clone(),
            prompt: prompt.clone(),
            native_thread_id: native.clone(),
            by_itself: wake.is_some(),
            end,
            steps: steps.clone(),
        }
    }

    async fn asks(&mut self) -> RuntimeRequest {
        self.until(|step| step.request().cloned()).await
    }

    async fn over(&mut self) -> (String, bool) {
        self.until(|step| match step {
            Step::RequestOver {
                request_id,
                answered,
            } => Some((request_id.clone(), *answered)),
            _ => None,
        })
        .await
    }

    async fn changes(&mut self) -> (String, SessionChange) {
        self.until(|step| match step {
            Step::SessionChanged {
                native_thread_id,
                why,
            } => Some((native_thread_id.clone(), *why)),
            _ => None,
        })
        .await
    }

    fn accept(&self, request: &RuntimeRequest) -> RuntimeRequestResponse {
        RuntimeRequestResponse {
            request_id: request.id.clone(),
            decision: Some(ApprovalDecision::Accept),
            answers: None,
            feedback: None,
        }
    }
}

#[tokio::test]
async fn a_turn_typed_in_the_cli_waits_until_its_start_is_recorded_and_is_reported_as_it_goes() {
    let codex = Codex::new();
    let mut terminal = codex.open().await;

    terminal.types("hello there");
    let start = soon("the start", terminal.steps.recv()).await.unwrap();
    let Step::StartTurn { prompt, .. } = &start.step else {
        panic!("{start:?}");
    };
    assert_eq!(prompt, "hello there");
    // Codex may only change files once the baseline is there.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(codex.all("turn/start").is_empty());
    terminal.seen.push(start.step);
    start.recorded.unwrap().send(()).unwrap();

    let end = terminal.ends().await;
    assert_eq!(end.status, TurnStatus::Completed);
    let texts: Vec<_> = terminal
        .seen
        .iter()
        .filter_map(|step| match step {
            Step::Event(event) => match &**event {
                ProviderEvent::TurnItemUpdated { turn_item } => match &turn_item.kind {
                    TurnItemKind::AssistantMessage { text, .. } => Some(text.as_str()),
                    kind => panic!("not reported twice: {kind:?}"),
                },
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert!(texts.contains(&"hello"), "streamed: {texts:?}");
    assert_eq!(texts.last(), Some(&"hello there"));
    // Its instructions come with the first prompt of the conversation, and only that one.
    terminal.types("again");
    terminal.turn().await;
    let turns = codex.all("turn/start");
    assert_eq!(
        turns[0]["additionalContext"]["t3_code_instructions"]["value"],
        "Collect results yourself."
    );
    assert!(turns[1]["additionalContext"].is_null());
}

#[tokio::test]
async fn the_cli_is_told_to_attach_without_asking_about_updates() {
    let codex = Codex::new();
    let mut input = codex.input();
    input.first_prompt = Some("--help me".into());
    let mut terminal = codex.open_with(input).await;

    let remote = terminal.args[3].clone();
    assert!(remote.starts_with("unix:///"), "{remote}");
    assert_eq!(
        terminal.args,
        [
            "resume",
            &terminal.native_thread_id,
            "--remote",
            &remote,
            "-c",
            "check_for_update_on_startup=false",
            "--",
            "--help me",
        ]
    );
    let turn = terminal.turn().await;
    assert_eq!(turn.prompt, "--help me");
    assert_eq!(turn.native_thread_id, terminal.native_thread_id);
}

#[tokio::test]
async fn the_thread_has_kilns_mcp_server_and_its_own_policy_before_the_cli_opens() {
    let codex = Codex::new();
    let terminal = codex.open().await;

    let start = &codex.all("thread/start")[0];
    assert_eq!(
        start["config"]["mcp_servers.t3-code"]["http_headers"]["Authorization"],
        "Bearer launch-1"
    );
    let settings = &codex.all("thread/settings/update")[0];
    assert_eq!(settings["threadId"], json!(terminal.native_thread_id));
    assert_eq!(settings["approvalPolicy"], "untrusted");
    assert_eq!(settings["sandboxPolicy"], json!({"type": "readOnly"}));
    assert_eq!(settings["model"], "gpt-6-luna");
}

#[tokio::test]
async fn a_turn_nobody_asked_for_is_reported_too() {
    let codex = Codex::new();
    let mut terminal = codex.open().await;

    codex
        .server
        .begins_itself(&terminal.native_thread_id, "from the queue");
    let queued = terminal.turn().await;
    assert_eq!(queued.prompt, "from the queue");
    assert!(!queued.by_itself);
    assert_eq!(queued.said(), ["from the queue"]);

    codex.server.begins_itself(&terminal.native_thread_id, "");
    let alone = terminal.turn().await;
    assert!(alone.by_itself);
    assert_eq!(alone.end.provider_turn_id, alone.id);
}

#[tokio::test]
async fn a_chat_session_still_ignores_a_turn_it_did_not_start() {
    let codex = Codex::new();
    let (session, mut events) = codex
        .adapter
        .open_session(OpenSessionInput {
            thread_id: "thread-1".into(),
            title: Some("A title".into()),
            resume_session_at: None,
            cwd: codex.dir.path().into(),
            model_selection: ModelSelection::new("gpt-6-luna"),
            runtime_policy: codex.input().runtime_policy,
            native_thread: NativeThread::Start(String::new()),
            additional_directories: Vec::new(),
            mcp: None,
            append_system_prompt: None,
        })
        .await
        .unwrap();

    codex
        .server
        .begins_itself(session.native_thread_id(), "hello");
    tokio::time::sleep(Duration::from_millis(200)).await;

    while let Ok(event) = events.try_recv() {
        assert!(
            matches!(event, ProviderEvent::SessionUpdated { .. }),
            "{event:?}"
        );
    }
    session.close().await;
    assert!(codex.all("thread/unsubscribe").is_empty());
}

#[tokio::test]
async fn an_approval_can_be_answered_on_either_side_and_the_other_is_told() {
    let codex = Codex::new();
    let mut terminal = codex.open().await;

    terminal.types("ask echo one;ask echo two");
    let first = terminal.asks().await;
    terminal.shows("asks").await;
    terminal
        .control
        .respond(terminal.accept(&first))
        .await
        .unwrap();
    terminal.shows("prompt gone").await;

    let second = terminal.asks().await;
    terminal.shows("asks").await;
    terminal.types("yes");
    assert_eq!(terminal.over().await, (second.id.clone(), true));

    // The first was answered here, so it is not over in the terminal.
    let over = |id: &str| {
        terminal
            .seen
            .iter()
            .any(|step| matches!(step, Step::RequestOver { request_id, .. } if request_id == id))
    };
    assert!(!over(&first.id) && over(&second.id));
    let late = terminal.control.respond(terminal.accept(&second)).await;
    assert!(late.is_err());
    assert_eq!(terminal.ends().await.status, TurnStatus::Completed);
}

impl Terminal {
    /// Answers the prompt at the terminal, and returns once that has reached Kiln and whatever
    /// Kiln passed on of it has reached Codex.
    async fn answers(&mut self, answer: &str) {
        self.types(answer);
        // Refused by Codex, which takes what one client says in order.
        self.types("/raw turn/interrupt {}");
        self.shows("error:").await;
    }

    async fn asks_in_a_subagent(&mut self) -> RuntimeRequest {
        self.until(|step| match step {
            Step::Event(event) => match &**event {
                ProviderEvent::SubagentRequest { event, .. } => match &**event {
                    ChildRequestEvent::Request(request)
                        if request.status == RuntimeRequestStatus::Pending =>
                    {
                        Some(request.clone())
                    }
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        })
        .await
    }
}

#[tokio::test]
async fn an_answer_given_in_the_cli_first_leaves_none_to_give_from_elsewhere() {
    let codex = Codex::new();
    let mut terminal = codex.open().await;

    terminal.types("ask echo one");
    let request = terminal.asks().await;
    terminal.shows("asks").await;
    terminal.types("yes");
    assert_eq!(terminal.over().await, (request.id.clone(), true));

    assert!(!terminal.control.claim_answer(&request.id));
}

#[tokio::test]
async fn an_answer_typed_after_the_prompt_is_gone_is_not_a_prompt() {
    let codex = Codex::new();
    let mut terminal = codex.open().await;

    terminal.types("ask echo one");
    let request = terminal.asks().await;
    terminal.shows("asks").await;
    terminal
        .control
        .respond(terminal.accept(&request))
        .await
        .unwrap();
    terminal.shows("prompt gone").await;
    terminal.ends().await;

    // The loser of two answers at once, too late.
    terminal.types("no");
    terminal.types("next");
    assert_eq!(terminal.turn().await.prompt, "next");
}

#[tokio::test]
async fn once_an_answer_from_elsewhere_is_on_its_way_the_clis_does_not_count() {
    let codex = Codex::new();
    let mut terminal = codex.open().await;

    terminal.types("ask echo one");
    let request = terminal.asks().await;
    terminal.shows("asks").await;
    assert!(terminal.control.claim_answer(&request.id));
    terminal.answers("yes").await;
    let mut declined = terminal.accept(&request);
    declined.decision = Some(ApprovalDecision::Decline);
    terminal.control.respond(declined).await.unwrap();

    terminal.shows("said \"declined\"").await;
}

#[tokio::test]
async fn the_clis_answer_counts_again_when_the_one_from_elsewhere_is_given_up() {
    let codex = Codex::new();
    let mut terminal = codex.open().await;

    terminal.types("ask echo one");
    let request = terminal.asks().await;
    terminal.shows("asks").await;
    assert!(terminal.control.claim_answer(&request.id));
    terminal.control.release_answer(&request.id);
    terminal.types("yes");

    assert_eq!(terminal.over().await, (request.id, true));
}

#[tokio::test]
async fn of_two_answers_to_what_a_subagent_asks_the_first_counts_as_well() {
    let codex = Codex::new();
    let mut terminal = codex.open().await;

    terminal.types("spawn ask echo one;spawn ask echo two");
    let first = terminal.asks_in_a_subagent().await;
    terminal.shows("asks").await;
    terminal.types("yes");
    assert_eq!(terminal.over().await, (first.id.clone(), true));
    assert!(!terminal.control.claim_answer(&first.id));

    let second = terminal.asks_in_a_subagent().await;
    terminal.shows("asks").await;
    assert!(terminal.control.claim_answer(&second.id));
}

#[tokio::test]
async fn what_the_same_item_asks_again_can_be_answered_on_either_side() {
    let codex = Codex::new();
    let mut terminal = codex.open().await;

    terminal.types("twice echo one");
    let first = terminal.asks().await;
    terminal.shows("asks").await;
    terminal.types("yes");
    assert_eq!(terminal.over().await, (first.id.clone(), true));

    let again = terminal.asks().await;
    terminal.shows("asks").await;
    assert_eq!(again.id, first.id);
    assert!(terminal.control.claim_answer(&again.id));
}

#[tokio::test]
async fn a_turn_can_be_stopped_from_elsewhere() {
    let codex = Codex::new();
    let mut terminal = codex.open().await;

    terminal.types("wait");
    let (turn, _) = terminal.starts().await;
    eventually("the turn", || codex.all("turn/start").len() == 1).await;
    soon("a stop that is taken", async {
        while terminal.control.interrupt_turn(&turn).await.is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;

    assert_eq!(terminal.ends().await.status, TurnStatus::Interrupted);
}

#[tokio::test]
async fn a_message_typed_during_a_turn_joins_it() {
    let codex = Codex::new();
    let mut terminal = codex.open().await;

    terminal.types("wait");
    let (turn, _) = terminal.starts().await;
    eventually("the turn", || codex.all("turn/start").len() == 1).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    terminal.types("be quick");

    let steer = terminal
        .until(|step| match step {
            Step::Steer {
                provider_turn_id,
                text,
            } => Some((provider_turn_id.clone(), text.clone())),
            _ => None,
        })
        .await;
    assert_eq!(steer, (turn, "be quick".into()));
    assert_eq!(codex.all("turn/steer").len(), 1);
}

#[tokio::test]
async fn a_shell_command_typed_in_the_cli_is_a_turn() {
    let codex = Codex::new();
    let mut terminal = codex.open().await;

    terminal.types("!echo out");
    let turn = terminal.turn().await;

    assert_eq!(turn.prompt, "!echo out");
    assert!(
        turn.steps
            .iter()
            .any(|step| matches!(step, Step::Event(event)
        if matches!(&**event, ProviderEvent::TurnItemUpdated { turn_item }
            if matches!(&turn_item.kind, TurnItemKind::CommandExecution { .. }))))
    );
}

#[tokio::test]
async fn subagents_are_reported_with_what_they_ask() {
    let codex = Codex::new();
    let mut terminal = codex.open().await;

    terminal.types("spawn ask echo hi");
    let request = terminal
        .until(|step| match step {
            Step::Event(event) => match &**event {
                ProviderEvent::SubagentRequest { event, .. } => match &**event {
                    ChildRequestEvent::Request(request)
                        if request.status == RuntimeRequestStatus::Pending =>
                    {
                        Some(request.clone())
                    }
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        })
        .await;
    terminal.shows("asks").await;
    terminal.types("yes");
    assert_eq!(terminal.over().await, (request.id, true));
    terminal.ends().await;

    let reported = |found: fn(&ProviderEvent) -> bool| {
        let mut steps = terminal.seen.iter();
        steps.any(|step| matches!(step, Step::Event(event) if found(event)))
    };
    assert!(reported(|event| matches!(
        event,
        ProviderEvent::CodexSubagentUpdated { .. }
    )));
    assert!(reported(|event| matches!(
        event,
        ProviderEvent::CodexSubagentItem { .. }
    )));
}

/// Types a turn that does what Codex did in a recording of T3's.
fn types_recorded(terminal: &Terminal, name: &str) {
    let recordings = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/codex");
    terminal.types(&format!("replay {recordings}/{name}.ndjson"));
}

#[tokio::test]
async fn a_recorded_turn_typed_in_the_cli_is_reported_with_its_streamed_output() {
    let codex = Codex::new();
    let mut terminal = codex.open().await;

    types_recorded(&terminal, "command_output_streaming");
    let turn = terminal.turn().await;

    assert_eq!(turn.end.status, TurnStatus::Completed);
    let outputs: Vec<_> = turn
        .steps
        .iter()
        .filter_map(|step| match step {
            Step::Event(event) => match &**event {
                ProviderEvent::TurnItemUpdated { turn_item } => match &turn_item.kind {
                    TurnItemKind::CommandExecution { output, .. } => output.clone(),
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        })
        .collect();
    let whole = outputs.last().expect("the command's output");
    assert!(outputs.len() > 2, "streamed: {outputs:?}");
    assert!(
        outputs
            .iter()
            .all(|output| whole.starts_with(output.as_str()))
    );
    assert!(whole.contains("stream line 2") && whole.ends_with("progress 100%\n"));
    assert_eq!(
        turn.said(),
        [
            "I’ll run the command in the foreground and wait for it to finish.",
            "command output fixture complete"
        ]
    );
}

#[tokio::test]
async fn a_recorded_approval_of_a_typed_turn_can_be_answered_from_elsewhere() {
    let codex = Codex::new();
    let mut terminal = codex.open().await;

    types_recorded(&terminal, "tool_call_read_only_on_request");
    let request = terminal.asks().await;
    terminal.shows("asks").await;
    let accept = terminal.accept(&request);
    terminal.control.respond(accept).await.unwrap();
    terminal.shows("prompt gone").await;
    assert_eq!(terminal.ends().await.status, TurnStatus::Completed);
}

#[tokio::test]
async fn a_recorded_subagent_of_a_typed_turn_is_reported_with_what_it_said() {
    let codex = Codex::new();
    let mut terminal = codex.open().await;

    types_recorded(&terminal, "subagent_v2");
    let turn = terminal.turn().await;

    assert_eq!(turn.said(), ["Hello."]);
    let subagents: Vec<_> = turn
        .steps
        .iter()
        .filter_map(|step| match step {
            Step::Event(event) => match &**event {
                ProviderEvent::CodexSubagentUpdated { .. } => Some(format!("{event:?}")),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert!(
        subagents.last().is_some_and(|last| last.contains("Hello.")),
        "{subagents:#?}"
    );
}

#[tokio::test]
async fn a_turn_codex_refuses_ends_as_failed() {
    let codex = Codex::new();
    let mut terminal = codex.open().await;

    terminal.types("refuse this");
    let turn = terminal.turn().await;

    assert_eq!(turn.end.status, TurnStatus::Failed);
    assert_eq!(turn.end.failure.unwrap().message, "refused");
    terminal.shows("error: refused").await;
    // What went with it goes with the next.
    terminal.types("this then");
    terminal.turn().await;
    let turns = codex.all("turn/start");
    assert!(turns[1]["additionalContext"]["t3_code_instructions"].is_object());
}

#[tokio::test]
async fn a_new_conversation_in_the_cli_is_the_threads_from_then_on() {
    let codex = Codex::new();
    let mut terminal = codex.open().await;
    terminal.types("first");
    terminal.turn().await;

    terminal.types("/new");
    let (new, why) = terminal.changes().await;
    assert_eq!(why, SessionChange::Cleared);
    assert_ne!(new, terminal.native_thread_id);
    let opened = terminal.shows("opened").await;
    assert!(opened.ends_with(&new));

    // It has the thread's folder, model, policy and Kiln's tools, none of which the CLI names.
    let start = &codex.all("thread/start")[1];
    assert_eq!(start["cwd"], json!(codex.dir.path()));
    assert_eq!(start["model"], "gpt-6-luna");
    assert_eq!(start["approvalPolicy"], "untrusted");
    assert_eq!(start["sandbox"], "read-only");
    assert_eq!(
        start["config"]["mcp_servers.t3-code"]["http_headers"]["Authorization"],
        "Bearer launch-1"
    );

    terminal.types("second");
    let turn = terminal.turn().await;
    assert_eq!(turn.native_thread_id, new);
    assert_eq!(turn.said(), ["second"]);
    // A new conversation knows nothing of the first one's instructions.
    let turns = codex.all("turn/start");
    assert!(turns[1]["additionalContext"]["t3_code_instructions"].is_object());

    // And back again.
    terminal.types(&format!("/resume {}", terminal.native_thread_id));
    let (back, why) = terminal.changes().await;
    assert_eq!(
        (back, why),
        (terminal.native_thread_id.clone(), SessionChange::Resumed)
    );
    terminal.types("third");
    assert_eq!(
        terminal.turn().await.native_thread_id,
        terminal.native_thread_id
    );
}

#[tokio::test]
async fn another_threads_conversation_is_refused_and_records_nothing() {
    let codex = Codex::new();
    let theirs = codex.open().await;
    let owned = [(theirs.native_thread_id.clone(), Owner::AnotherThread)];
    codex.owners.0.lock().unwrap().extend(owned);
    let mut terminal = codex.open().await;

    terminal.types(&format!("/resume {}", theirs.native_thread_id));
    terminal.shows("belongs to another Kiln thread").await;
    let raw =
        json!({"threadId": theirs.native_thread_id, "input": [{"type": "text", "text": "x"}]});
    terminal.types(&format!("/raw turn/start {raw}"));
    terminal.shows("belongs to another Kiln thread").await;
    // Looking is allowed.
    let read = json!({"threadId": theirs.native_thread_id});
    terminal.types(&format!("/raw thread/read {read}"));
    eventually("the read", || !codex.all("thread/read").is_empty()).await;

    assert!(codex.all("turn/start").is_empty());
    terminal.types("still here");
    let turn = terminal.turn().await;
    assert_eq!(turn.native_thread_id, terminal.native_thread_id);
}

#[tokio::test]
async fn the_conversation_cannot_be_left_while_a_turn_runs() {
    let codex = Codex::new();
    let mut terminal = codex.open().await;

    terminal.types("wait");
    terminal.starts().await;
    eventually("the turn", || codex.all("turn/start").len() == 1).await;
    terminal.types("/new");
    terminal.shows("still working in this thread").await;
    assert_eq!(codex.all("thread/start").len(), 1);

    terminal.types("esc");
    assert_eq!(terminal.ends().await.status, TurnStatus::Interrupted);
    terminal.types("/new");
    assert_eq!(terminal.changes().await.1, SessionChange::Cleared);
}

#[tokio::test]
async fn a_side_conversation_is_the_clis_own() {
    let codex = Codex::new();
    let mut terminal = codex.open().await;

    terminal.types("/side ask echo aside");
    terminal.shows("asks").await;
    // Kiln would have refused it by now.
    tokio::time::sleep(Duration::from_millis(100)).await;
    terminal.types("yes");
    terminal.shows("completed").await;

    terminal.types("in the thread");
    let turn = terminal.turn().await;
    assert_eq!(turn.prompt, "in the thread");
    assert!(terminal.seen.is_empty(), "{:?}", terminal.seen);
}

#[tokio::test]
async fn kiln_approves_under_full_access_only_until_the_user_leaves_it_in_the_cli() {
    let codex = Codex::new();
    let mut input = codex.input();
    input.runtime_policy.runtime_mode = RuntimeMode::FullAccess;
    let mut terminal = codex.open_with(input).await;

    terminal.types("ask echo one");
    let turn = terminal.turn().await;
    assert!(turn.steps.iter().all(|step| step.request().is_none()));

    terminal.types(r#"/set approvalPolicy "untrusted""#);
    eventually("the setting", || {
        codex.all("thread/settings/update").len() == 2
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    terminal.types("ask echo two");
    terminal.asks().await;
    terminal.shows("asks").await;
    terminal.types("no");
    terminal.ends().await;
}

#[tokio::test]
async fn a_later_launch_goes_on_in_the_conversation_with_its_own_mcp_token() {
    let codex = Codex::new();
    let mut first = codex.open().await;
    first.types("one");
    first.turn().await;
    first.types("/quit");
    assert_eq!(soon("the exit", &mut first.cli).await.unwrap(), 0);
    first.control.close().await;
    assert!(soon("the end", first.steps.recv()).await.is_none());

    let mut input = codex.input();
    input.native_thread = NativeThread::Resume(first.native_thread_id.clone());
    input.mcp.as_mut().unwrap().authorization_header = "Bearer launch-2".into();
    let mut again = codex.open_with(input).await;

    assert_eq!(again.native_thread_id, first.native_thread_id);
    again.types("mcp");
    again.turn().await;
    let resumed = &codex.all("thread/resume");
    let resumed = resumed.iter().rfind(|params| params["config"].is_object());
    assert_eq!(
        resumed.unwrap()["config"]["mcp_servers.t3-code"]["http_headers"]["Authorization"],
        "Bearer launch-2"
    );
}

#[tokio::test]
async fn a_conversation_codex_no_longer_has_is_replaced_and_that_is_said() {
    let codex = Codex::new();
    let mut input = codex.input();
    input.native_thread = NativeThread::Resume("gone".into());
    let mut terminal = codex.open_with(input).await;

    assert_eq!(
        terminal.changes().await,
        (terminal.native_thread_id.clone(), SessionChange::Lost)
    );
    terminal.types("hello");
    terminal.turn().await;
}

#[tokio::test]
async fn closing_ends_the_turn_that_runs() {
    let codex = Codex::new();
    let mut terminal = codex.open().await;
    terminal.types("wait");
    terminal.starts().await;
    eventually("the turn", || codex.all("turn/start").len() == 1).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let control = terminal.control.clone();
    let closing = tokio::spawn(async move { control.close().await });
    assert_eq!(
        terminal.reported_over().await.status,
        TurnStatus::Interrupted
    );
    soon("the close", closing).await.unwrap();
    assert_eq!(codex.all("turn/interrupt").len(), 1);
}

/// The user typed a prompt, whose start is still being recorded: Codex has not been given it.
async fn not_begun(codex: &Codex) -> (Terminal, String, Reported) {
    let mut terminal = codex.open().await;
    terminal.types("wait");
    let reported = soon("the start", terminal.steps.recv()).await.unwrap();
    let Step::StartTurn {
        provider_turn_id, ..
    } = &reported.step
    else {
        panic!("a start, not {:?}", reported.step);
    };
    let turn = provider_turn_id.clone();
    (terminal, turn, reported)
}

#[tokio::test]
async fn closing_ends_a_turn_codex_has_not_begun() {
    let codex = Codex::new();
    let (mut terminal, turn, _recording) = not_begun(&codex).await;

    soon("the close", terminal.control.close()).await;

    let end = terminal.reported_over().await;
    assert_eq!(
        (end.provider_turn_id, end.status),
        (turn, TurnStatus::Interrupted)
    );
    assert!(codex.all("turn/start").is_empty());
}

#[tokio::test]
async fn a_turn_codex_has_not_begun_fails_with_the_app_server() {
    let codex = Codex::new();
    let (mut terminal, turn, _recording) = not_begun(&codex).await;

    codex.server.end();

    let end = terminal.reported_over().await;
    assert_eq!(
        (end.provider_turn_id, end.status),
        (turn, TurnStatus::Failed)
    );
    assert!(end.failure.is_some());
}

#[tokio::test]
async fn the_reports_end_with_the_app_server() {
    let codex = Codex::new();
    let mut terminal = codex.open().await;
    terminal.types("wait");
    terminal.starts().await;
    eventually("the turn", || codex.all("turn/start").len() == 1).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    codex.server.end();

    assert_eq!(terminal.ends().await.status, TurnStatus::Failed);
    soon("the end", async {
        while terminal.steps.recv().await.is_some() {}
    })
    .await;
    // The CLI itself stays, waiting for the server.
    terminal.shows("Reconnecting").await;
}

#[tokio::test]
async fn without_a_socket_no_cli_can_attach() {
    use kiln_providers::codex::replay::CodexReplay;
    let lines = include_str!("fixtures/codex/simple.ndjson");
    let head: Vec<_> = lines.lines().take(4).collect();
    let cwd: PathBuf = std::env::temp_dir();
    let replay = CodexReplay::parse(&head.join("\n"), cwd.to_str().unwrap()).unwrap();
    let adapter = CodexAdapter::new(Default::default(), Arc::new(replay.script.clone()));

    let mut input = Codex::new().input();
    input.cwd = cwd;
    let refused = adapter.attach_cli(input).await;

    assert!(refused.is_err_and(|error| error.to_string().contains("socket")));
    assert!(!adapter.takes_cli());
}
