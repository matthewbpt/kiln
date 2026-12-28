//! Times what a user waits for, with the real server and client over each connection in turn.
//!
//! One server with a generated temporary home answers both connections, as in the app: the
//! in-process client opens its session as `kiln-app`'s local connector does, the WebSocket one as
//! for any other environment. A timing ends when the client's projection has the data, which is
//! what the UI draws from; drawing is not included. Every run uses a new client, only one is
//! connected at a time, and the connections take turns at going first.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiln_client::connection::{ConnectError, Connector, WsConnector, establish_session};
use kiln_client::credentials::EnvironmentRecord;
use kiln_client::environment::EnvironmentClient;
use kiln_client::observable::Observable;
use kiln_client::pairing::PairingTarget;
use kiln_client::session::RpcSession;
use kiln_client::shell::SyncStatus;
use kiln_client::thread::ThreadState;
use kiln_protocol::ids::ThreadId;
use kiln_protocol::orchestration::{RunStatus, TurnItemBody};
use kiln_protocol::server_config::ServerConfig;
use kiln_providers::events::{ItemStatus, ProviderEvent, TurnItem, TurnItemKind, TurnStatus};
use kiln_server::auth::{PairingOptions, issue_pairing_credential};
use kiln_server::{App, EmbeddedRpc, RunningServer, ServerOptions};
use serde_json::json;

use crate::fake_provider::{self, FakeProvider, Step, TurnCtx, assistant, terminal, turn_running};
use crate::summary::Summary;
use crate::support::{fast_policy, registry};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connection {
    InProcess,
    WebSocket,
}

impl Connection {
    pub const BOTH: [Connection; 2] = [Connection::InProcess, Connection::WebSocket];
}

/// How much data, and how often each case is timed.
pub struct Sizes {
    /// Timed runs of each case over each connection, after one that is not counted.
    pub runs: usize,
    /// Threads in the home, each with one finished turn, over [`PROJECTS`] projects.
    pub threads: usize,
    /// The threads that are opened, by their number of turns.
    pub large_thread_turns: Vec<usize>,
    /// Items in each of those turns: commands with 4 KB of output, and a message every fifth.
    pub items_per_turn: usize,
    /// Updates of the streamed message, each [`WORDS`] longer than the last.
    pub streamed_updates: usize,
    /// Time between two updates of the paced turn.
    pub pace: Duration,
}

impl Sizes {
    pub fn full() -> Sizes {
        Sizes {
            runs: 20,
            threads: 2000,
            large_thread_turns: vec![8, 15, 30],
            items_per_turn: 100,
            streamed_updates: 600,
            pace: Duration::from_millis(5),
        }
    }
}

const PROJECTS: usize = 40;
/// Added to the message by each update: with [`Sizes::pace`], some 1000 tokens a second.
const WORDS: &str = "a few more words and ";
const PATIENCE: Duration = Duration::from_secs(120);

pub struct Case {
    pub name: String,
    in_process: Vec<f64>,
    web_socket: Vec<f64>,
}

impl Case {
    /// Milliseconds.
    pub fn samples(&self, connection: Connection) -> &[f64] {
        match connection {
            Connection::InProcess => &self.in_process,
            Connection::WebSocket => &self.web_socket,
        }
    }

    fn samples_mut(&mut self, connection: Connection) -> &mut Vec<f64> {
        match connection {
            Connection::InProcess => &mut self.in_process,
            Connection::WebSocket => &mut self.web_socket,
        }
    }
}

pub struct Report {
    pub cases: Vec<Case>,
    /// What was measured, and how busy the machine was.
    notes: Vec<String>,
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for note in &self.notes {
            writeln!(f, "- {note}")?;
        }
        writeln!(
            f,
            "\nMilliseconds: median (min–max; 95th percentile).\n\n\
             | Case | Samples | In-process | WebSocket | Median difference |\n|---|---|---|---|---|"
        )?;
        for case in &self.cases {
            let [ours, socket] = Connection::BOTH.map(|c| Summary::of(case.samples(c)));
            let cell =
                |s: Summary| format!("{:.2} ({:.2}–{:.2}; {:.2})", s.median, s.min, s.max, s.p95);
            writeln!(
                f,
                "| {} | {} | {} | {} | {:+.2} |",
                case.name,
                ours.runs,
                cell(ours),
                cell(socket),
                socket.median - ours.median,
            )?;
        }
        Ok(())
    }
}

pub async fn measure(sizes: &Sizes) -> Report {
    let mut notes = vec![load("before the home was generated")];
    let home = tempfile::tempdir().unwrap();
    let fake = FakeProvider::new();
    let large = generate(home.path(), &fake, sizes).await;
    // A new server, as after launching the app: none of the generated turns' sessions are open.
    let bench = Bench::start(home.path(), &fake).await;

    let client = bench.client(Connection::InProcess).await;
    notes.push(format!(
        "{} threads in {PROJECTS} projects",
        client.shell().read().threads.len()
    ));
    for (turns, thread) in &large {
        let bytes = client
            .call(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await
            .unwrap()
            .to_string()
            .len();
        notes.push(format!(
            "the thread of {turns} turns has {} items and is {:.1} MB of JSON",
            turns * sizes.items_per_turn,
            bytes as f64 / 1e6
        ));
    }
    notes.push(format!(
        "the streamed message grows to {:.1} KB in {} updates, paced at one every {:?}",
        (sizes.streamed_updates * WORDS.len()) as f64 / 1e3,
        sizes.streamed_updates,
        sizes.pace
    ));
    drop(client);
    notes.push(load("before timing"));

    let mut cases = vec![
        timed(
            sizes,
            "Thread list, from connecting",
            async |connection, _| {
                let started = Instant::now();
                let client = bench.client(connection).await;
                let elapsed = ms(started.elapsed());
                assert!(client.shell().read().threads.len() >= sizes.threads);
                vec![elapsed]
            },
        )
        .await,
    ];
    for (turns, thread) in &large {
        let name = format!("Open a thread of {} items", turns * sizes.items_per_turn);
        let case = timed(sizes, &name, async |connection, _| {
            let client = bench.client(connection).await;
            let started = Instant::now();
            let subscription = client.subscribe_thread(thread);
            until(subscription.state(), |s| s.status == SyncStatus::Live).await;
            let elapsed = ms(started.elapsed());
            let state = subscription.state().read();
            let items = state.projection.as_ref().unwrap().turn_items.len();
            assert!(items >= turns * sizes.items_per_turn, "{items} items");
            vec![elapsed]
        });
        cases.push(case.await);
    }
    let paced = timed(sizes, "Paced turn, delay of one update", async |c, run| {
        bench.stream(sizes, c, &format!("paced-{run}"), true).await
    });
    cases.push(paced.await);
    let unpaced = timed(sizes, "Unpaced turn, whole", async |c, run| {
        bench
            .stream(sizes, c, &format!("unpaced-{run}"), false)
            .await
    });
    cases.push(unpaced.await);

    notes.push(load("after timing"));
    bench.server.shutdown().await;
    Report { cases, notes }
}

/// Times `run` over both connections, alternating which goes first. The first pair of runs warms
/// the caches and is not counted.
async fn timed(
    sizes: &Sizes,
    name: &str,
    run: impl AsyncFn(Connection, String) -> Vec<f64>,
) -> Case {
    let mut case = Case {
        name: name.to_owned(),
        in_process: Vec::new(),
        web_socket: Vec::new(),
    };
    for round in 0..=sizes.runs {
        let mut order = Connection::BOTH;
        if round % 2 == 1 {
            order.reverse();
        }
        for connection in order {
            let samples = run(connection, format!("{connection:?}-{round}")).await;
            if round > 0 {
                case.samples_mut(connection).extend(samples);
            }
            // Let the server see the client go before the next one comes.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    case
}

struct Bench {
    server: RunningServer,
    fake: FakeProvider,
    record: EnvironmentRecord,
}

impl Bench {
    async fn start(home: &std::path::Path, fake: &FakeProvider) -> Bench {
        let app = App::open(options(home, fake)).unwrap();
        let methods = app.default_registry();
        let server = app.serve(methods).await.unwrap();
        let code = issue_pairing_credential(home, PairingOptions::default())
            .unwrap()
            .credential;
        let target =
            PairingTarget::from_host_and_code(&server.local_addr().to_string(), &code).unwrap();
        let registry = registry();
        let record = registry
            .pair(&target, &Default::default())
            .await
            .unwrap()
            .record();
        Bench {
            server,
            fake: fake.clone(),
            record,
        }
    }

    /// A new client whose thread list has loaded.
    async fn client(&self, connection: Connection) -> EnvironmentClient {
        let connector: Arc<dyn Connector> = match connection {
            Connection::InProcess => Arc::new(InProcessConnector {
                rpc: self.server.embedded_rpc(),
                ws: WsConnector::default(),
            }),
            Connection::WebSocket => Arc::new(WsConnector::default()),
        };
        let client = EnvironmentClient::start(self.record.clone(), connector, fast_policy());
        until(client.shell(), |s| s.status == SyncStatus::Live).await;
        client
    }

    /// Streams one message into a new thread that the client has open. Paced: how long after the
    /// provider sent it each update was in the client's projection. Unpaced: how long the whole
    /// message took, sent as fast as the server takes it.
    async fn stream(
        &self,
        sizes: &Sizes,
        connection: Connection,
        id: &str,
        paced: bool,
    ) -> Vec<f64> {
        let updates = sizes.streamed_updates;
        // The gate each update waits at, first to last.
        let gates: Vec<String> = (1..=updates).map(|n| format!("{id}:{n}")).collect();
        self.fake.script({
            let gates = gates.clone();
            move |ctx| {
                let mut steps = vec![turn_running(ctx)];
                for (gate, update) in gates.iter().zip(1..) {
                    if paced || update == 1 {
                        steps.push(Step::Gate(gate.clone()));
                    }
                    steps.push(assistant(ctx, "answer", &WORDS.repeat(update), true));
                }
                steps.push(assistant(ctx, "answer", &WORDS.repeat(updates), false));
                steps.push(terminal(ctx, TurnStatus::Completed));
                steps
            }
        });
        let client = self.client(connection).await;
        let thread = launch(&client, "project-0", id).await;
        let subscription = client.subscribe_thread(&thread);
        until(subscription.state(), |s| {
            s.status == SyncStatus::Live && runs(s, RunStatus::Running) == 1
        })
        .await;

        // Notes when each update was first seen.
        let watcher = tokio::spawn({
            let subscription = subscription.clone();
            async move {
                let mut seen = Vec::with_capacity(updates);
                let mut changes = subscription.state().subscribe();
                while seen.len() < updates {
                    let words = streamed_words(&subscription.state().read());
                    let now = Instant::now();
                    seen.resize(words.max(seen.len()), now);
                    if seen.len() < updates && !changes.changed().await {
                        panic!("the subscription ended");
                    }
                }
                seen
            }
        });
        let mut sent = Vec::with_capacity(updates);
        let mut ticks = tokio::time::interval(sizes.pace);
        for gate in &gates {
            if paced {
                ticks.tick().await;
            }
            sent.push(Instant::now());
            self.fake.release(gate);
            if !paced {
                break;
            }
        }
        let seen = tokio::time::timeout(PATIENCE, watcher)
            .await
            .expect("the message never arrived in full")
            .unwrap();
        until(subscription.state(), |s| runs(s, RunStatus::Completed) == 1).await;
        if paced {
            sent.iter()
                .zip(&seen)
                .map(|(sent, seen)| ms(*seen - *sent))
                .collect()
        } else {
            vec![ms(seen[updates - 1] - sent[0])]
        }
    }
}

/// How many words of the streamed message the client has.
fn streamed_words(state: &ThreadState) -> usize {
    let items = state.projection.iter().flat_map(|p| p.turn_items.iter());
    items
        .rev()
        .filter_map(|item| match &item.known()?.body {
            TurnItemBody::AssistantMessage(message) => Some(message.text.len() / WORDS.len()),
            _ => None,
        })
        .next()
        .unwrap_or(0)
}

fn runs(state: &ThreadState, status: RunStatus) -> usize {
    let runs = state.projection.iter().flat_map(|p| &p.runs);
    runs.filter(|run| run.status == status).count()
}

/// Connects as `LocalConnector` in `kiln-app` does.
struct InProcessConnector {
    rpc: EmbeddedRpc,
    ws: WsConnector,
}

#[async_trait::async_trait]
impl Connector for InProcessConnector {
    async fn connect(
        &self,
        record: &EnvironmentRecord,
        config: &Observable<Option<ServerConfig>>,
    ) -> Result<kiln_client::connection::Connection, ConnectError> {
        self.ws.verify_environment(record).await?;
        let (incoming, outgoing) = self
            .rpc
            .open(&record.token)
            .map_err(|error| ConnectError::Network(error.to_string()))?;
        establish_session(
            RpcSession::start_embedded(incoming, outgoing),
            &record.environment_id,
            config,
        )
        .await
    }
}

/// Fills `home` through the server's own commands. Returns the large threads by their turns.
async fn generate(
    home: &std::path::Path,
    fake: &FakeProvider,
    sizes: &Sizes,
) -> Vec<(usize, ThreadId)> {
    let bench = Bench::start(home, fake).await;
    let client = bench.client(Connection::InProcess).await;
    for project in 0..PROJECTS {
        let root = home.join(format!("work/project-{project}"));
        std::fs::create_dir_all(&root).unwrap();
        client
            .call(
                "projects.mutate",
                json!({
                    "type": "project.create", "commandId": format!("create-project-{project}"),
                    "projectId": format!("project-{project}"),
                    "title": format!("Project {project}"), "workspaceRoot": root,
                }),
            )
            .await
            .unwrap();
    }

    let mut large = Vec::new();
    for &turns in &sizes.large_thread_turns {
        for _ in 0..turns {
            let items = sizes.items_per_turn;
            fake.script(move |ctx| working_turn(ctx, items));
        }
        let thread = launch(&client, "project-0", &format!("large-{turns}")).await;
        let subscription = client.subscribe_thread(&thread);
        for turn in 1..=turns {
            until(subscription.state(), |s| {
                runs(s, RunStatus::Completed) == turn
            })
            .await;
            if turn < turns {
                let id = format!("large-{turns}-{turn}");
                let command = serde_json::from_value(json!({
                    "type": "message.dispatch", "createdBy": "user", "creationSource": "mobile",
                    "commandId": id, "threadId": thread, "messageId": id,
                    "text": "Carry on with the next step.", "attachments": [],
                    "dispatchMode": {"type": "start_immediately"},
                }))
                .unwrap();
                client.dispatch(&command).await.unwrap();
            }
        }
        large.push((turns, thread));
    }
    for thread in large.len()..sizes.threads {
        let project = format!("project-{}", thread % PROJECTS);
        launch(&client, &project, &format!("small-{thread}")).await;
    }
    until(client.shell(), |shell| {
        let done = |t: &kiln_protocol::orchestration::ThreadShell| {
            t.status == kiln_protocol::orchestration::ShellThreadStatus::Completed
        };
        shell.threads.values().filter(|t| done(t)).count() == sizes.threads
    })
    .await;
    drop(client);
    bench.server.shutdown().await;
    large
}

/// A finished turn of commands, with a message after every fourth.
fn working_turn(ctx: &TurnCtx, items: usize) -> Vec<Step> {
    let mut steps = vec![turn_running(ctx)];
    for item in 1..=items {
        let id = format!("{}:{item}", ctx.provider_turn_id);
        if item % 5 == 0 {
            let text = "The check passed, so I moved on to the next file. ".repeat(12);
            steps.push(assistant(ctx, &id, &text, false));
            continue;
        }
        let output = "test module::case_with_a_long_name ... ok\n".repeat(98);
        steps.push(Step::Emit(ProviderEvent::TurnItemUpdated {
            turn_item: TurnItem {
                id: id.clone(),
                provider_turn_id: ctx.provider_turn_id.clone(),
                native_item_ref: Some(id),
                parent_item_id: None,
                status: ItemStatus::Completed,
                title: None,
                kind: TurnItemKind::CommandExecution {
                    input: format!("cargo test module_{item}"),
                    output: Some(output),
                    exit_code: Some(0),
                },
            },
        }));
    }
    steps.push(terminal(ctx, TurnStatus::Completed));
    steps
}

/// Starts a thread with a first message, whose turn plays the fake's next script.
async fn launch(client: &EnvironmentClient, project: &str, id: &str) -> ThreadId {
    let launched = client
        .launch_thread(json!({
            "commandId": format!("launch-{id}"), "projectId": project,
            "title": format!("Thread {id}"), "generateTitle": false,
            "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
            "runtimeMode": "full-access", "interactionMode": "default",
            "workspaceStrategy": {"type": "root"},
            "initialMessage": {"text": "Go through the modules one by one.", "attachments": []},
        }))
        .await
        .unwrap();
    ThreadId::new(launched["threadId"].as_str().unwrap())
}

/// Nothing outside the home and this process: no CLI, no network, no transcripts of the user's.
fn options(home: &std::path::Path, fake: &FakeProvider) -> ServerOptions {
    let mut options = ServerOptions::new(home.to_path_buf());
    options.host = "127.0.0.1".into();
    options.port = 0;
    options.telegram.api_base = "http://127.0.0.1:0".into();
    options.providers = kiln_server::providers::ProviderSetup::Explicit(vec![
        kiln_server::providers::ProviderInstanceSpec {
            instance_id: "claudeAgent".into(),
            driver: "claudeAgent".into(),
            display_name: "Fake".into(),
            instance: fake.instance("claudeAgent"),
            models: fake_provider::FakeProvider::models(),
            version: None,
        },
    ]);
    options.source_control = Some(Arc::new(
        kiln_server::pull_requests::FakeSourceControl::new(),
    ));
    options.text_generation = Some(Arc::new(kiln_server::git_actions::text::Heuristic));
    options.tailscale_status = None;
    options.usage_roots = Some(kiln_server::usage::Roots::within(&home.join("agents")));
    options.usage_prices = Arc::new(kiln_server::usage::StaticPrices::default());
    options
}

/// [`crate::support::wait_for`] with the patience large data needs.
async fn until<T>(observable: &Observable<T>, holds: impl Fn(&T) -> bool) {
    let mut changes = observable.subscribe();
    let wait = async {
        while !holds(&observable.read()) {
            assert!(changes.changed().await, "observable dropped while waiting");
        }
    };
    let waited = tokio::time::timeout(PATIENCE, wait).await;
    waited.expect("timed out waiting for the client");
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e3
}

/// The machine's load averages, from `uptime`.
fn load(when: &str) -> String {
    let uptime = std::process::Command::new("uptime").output();
    let text = uptime.map_or_else(
        |error| error.to_string(),
        |out| String::from_utf8_lossy(&out.stdout).trim().to_owned(),
    );
    let load = text.rsplit("load average").next().unwrap_or_default();
    format!("load {when}: {}", load.trim_start_matches(['s', ':', ' ']))
}
