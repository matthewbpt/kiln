//! The `kiln-server` command line: `serve`, `status`, `stop`, `auth pairing create` and
//! `environment …` (links to other environments).

use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use clap::{Args, Parser, Subcommand};
use kiln_protocol::auth::{AuthScope, build_pairing_app_link, build_pairing_url};
use kiln_protocol::peer::{McpClientAccess, PairingPurpose, PeerLinkCreateInput};
use kiln_protocol::time::Timestamp;
use url::Url;

use crate::auth::{PairingOptions, issue_pairing_credential};
use crate::control::{self, Reply, StopRequests};
use crate::detached::{self, Startup};
use crate::home_lock::{self, HomeInUse, HomeLock};
use crate::peer::PeerLinks;
use crate::{
    App, DEFAULT_PORT, ServerOptions, default_home, environment, process_alive, runtime_state,
};

#[derive(Parser)]
#[command(
    name = "kiln-server",
    version,
    about = "Kiln server: an environment compatible with T3 Code"
)]
pub struct Cli {
    /// State directory (environment id, auth database). Default: $KILN_HOME or ~/.kiln.
    #[arg(long, global = true)]
    home: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server.
    Serve(ServeArgs),
    /// Whether the server of this home runs, where it listens, and its tailnet device.
    Status,
    /// Stop the server of this home, as SIGTERM does, and wait until it has stopped.
    Stop(StopArgs),
    /// Manage environment access.
    Auth {
        #[command(subcommand)]
        command: AuthCommand,
    },
    /// Link other T3 environments, so agents here can work there, or there can work here.
    Environment {
        #[command(subcommand)]
        command: EnvironmentCommand,
    },
}

#[derive(Subcommand)]
enum EnvironmentCommand {
    /// Mint a one-time code that lets another environment link to this one.
    LinkCode(LinkCodeArgs),
    /// Link another environment with a link code (`link-code` there, or `t3 pair`).
    Link(LinkArgs),
    /// List linked environments and whether each answers now.
    List,
    /// Forget a linked environment, and end its session there when it answers.
    Unlink {
        /// The linked environment's id (see `list`).
        environment_id: String,
    },
}

#[derive(Args)]
struct LinkCodeArgs {
    /// What the environment that links may do here.
    #[arg(long, default_value = "approval-required")]
    access: String,
    /// Label for the code.
    #[arg(long)]
    label: Option<String>,
    /// Address the other environment should use, e.g. http://100.64.0.5:3774. Default: this
    /// machine's address.
    #[arg(long)]
    base_url: Option<Url>,
    /// Minutes until the code expires.
    #[arg(long, default_value_t = 5)]
    ttl_minutes: u64,
}

#[derive(Args)]
struct LinkArgs {
    /// Where the other environment answers (https, Tailscale, LAN or loopback).
    url: Option<String>,
    /// A code from the other environment.
    #[arg(long)]
    pairing_code: Option<String>,
    /// What agents here may do there.
    #[arg(long, default_value = "approval-required")]
    access: String,
    /// Another address for the same environment, tried after the first.
    #[arg(long = "url")]
    alternate_urls: Vec<String>,
    /// Link several: a file with one `<url> <pairing-code>` per line, or `-` for stdin.
    /// Environments already linked are left as they are.
    #[arg(long)]
    from: Option<String>,
}

#[derive(Args)]
struct ServeArgs {
    /// Bind address. The default listens on every interface so phones on the LAN can pair.
    #[arg(long, default_value = "0.0.0.0")]
    host: String,
    #[arg(long, default_value_t = DEFAULT_PORT)]
    port: u16,
    /// Environment label shown to clients (default: host name).
    #[arg(long)]
    label: Option<String>,
    /// Also put the server on your tailnet as its own device, with Tailscale built into Kiln:
    /// `https://<hostname>.<tailnet>.ts.net`. The tailnet needs MagicDNS and HTTPS certificates.
    /// Pair with `--host 127.0.0.1` to keep the normal port off every other network.
    #[arg(long)]
    tailscale: bool,
    /// The device's name on the tailnet. Default: kiln-<this machine's name>.
    #[arg(long, value_name = "NAME", requires = "tailscale")]
    tailscale_hostname: Option<String>,
    /// Sign the device in with the Tailscale auth key in FILE (`-`: standard input) instead of
    /// a browser. Needed once: the login is kept in <home>/tailscale.
    #[arg(long, value_name = "FILE", requires = "tailscale")]
    tailscale_auth_key_file: Option<String>,
    /// The desktop app starts this server as a process of its own: it writes to
    /// <home>/logs/server.log, and apps may control it.
    #[arg(long = detached::STARTED_BY_APP, hide = true)]
    started_by_app: bool,
    /// Stop once standard input closes, as when the app that started this server ends.
    #[arg(long = detached::STOP_WITH_STDIN, hide = true, requires = "started_by_app")]
    stop_with_stdin: bool,
}

#[derive(Args)]
struct StopArgs {
    /// Seconds to wait for the server to stop.
    #[arg(long, value_name = "SECONDS", default_value_t = SHUTDOWN_PATIENCE.as_secs())]
    timeout: u64,
}

#[derive(Subcommand)]
enum AuthCommand {
    /// Pairing codes for new devices.
    Pairing {
        #[command(subcommand)]
        command: PairingCommand,
    },
}

#[derive(Subcommand)]
enum PairingCommand {
    /// Mint a one-time pairing code and print it as a link and QR code.
    Create(PairingCreateArgs),
}

#[derive(Args)]
struct PairingCreateArgs {
    /// Label for the device that will pair.
    #[arg(long)]
    label: Option<String>,
    /// Address the device should use, e.g. http://192.168.1.5:3774. Default: the running
    /// server's address on this machine's LAN interface.
    #[arg(long)]
    base_url: Option<Url>,
    /// Minutes until the code expires.
    #[arg(long, default_value_t = 5)]
    ttl_minutes: u64,
    /// Scopes to delegate (repeatable). Default: the standard client set.
    #[arg(long = "scope")]
    scopes: Vec<String>,
}

/// The `kiln-server` program.
///
/// # Safety
///
/// Changes the process environment: call it first in `main`, before any other thread exists.
pub unsafe fn main() -> anyhow::Result<()> {
    // Like T3's `fixPath`: take PATH etc. from the user's login shell.
    // SAFETY: the caller guarantees that this is the only thread.
    let shell_env = unsafe { crate::login_shell::hydrate_process_environment() };
    let cli = Cli::parse();
    let home = cli.home.unwrap_or_else(default_home);
    // Before anything is logged: this is what says where to.
    let startup = match &cli.command {
        Command::Serve(args) if args.started_by_app => Some(detached::begin(&home)?),
        _ => None,
    };
    tracing_subscriber::util::SubscriberInitExt::init(crate::log_subscriber_with(
        crate::log_filter("info"),
        std::io::stderr,
        startup.is_none(),
    ));
    crate::login_shell::log_outcome(&shell_env);
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run(home, cli.command, startup))
}

async fn run(home: PathBuf, command: Command, startup: Option<Startup>) -> anyhow::Result<()> {
    match command {
        Command::Serve(args) => {
            let app = startup.as_ref().map(Startup::app).transpose()?;
            let served = serve(home, args, startup.map(|startup| startup.lock)).await;
            if let (Some(app), Err(error)) = (&app, &served) {
                detached::report(app, error);
            }
            served
        }
        Command::Status => {
            let (running, report) = status(&home);
            print!("{report}");
            anyhow::ensure!(running, "the server is not running");
            Ok(())
        }
        Command::Stop(args) => {
            println!("{}", stop(&home, Duration::from_secs(args.timeout)).await?);
            Ok(())
        }
        Command::Auth {
            command:
                AuthCommand::Pairing {
                    command: PairingCommand::Create(args),
                },
        } => {
            print!("{}", pairing_create(&home, args)?);
            Ok(())
        }
        Command::Environment { command } => environment(&home, command).await,
    }
}

/// `lock`: the home's, when it is locked already.
async fn serve(home: PathBuf, args: ServeArgs, lock: Option<HomeLock>) -> anyhow::Result<()> {
    let mut options = ServerOptions::new(home.clone());
    options.host = args.host;
    options.port = args.port;
    options.label = args.label;
    options.started_by_app = args.started_by_app;
    if args.tailscale {
        // The app asks for what is saved, and shows why the device is missing.
        anyhow::ensure!(
            kiln_tailnet::AVAILABLE || args.started_by_app,
            "--tailscale: this kiln-server was built without the `tailscale` feature"
        );
        let auth_key = match &args.tailscale_auth_key_file {
            Some(source) => Some(read_auth_key(source, std::io::stdin().lock())?),
            None => None,
        };
        let hostname = match &args.tailscale_hostname {
            Some(name) => kiln_tailnet::device_name(name).with_context(|| {
                format!("--tailscale-hostname {name:?}: a device name needs letters or digits")
            })?,
            None => crate::tailnet::default_hostname(),
        };
        options.tailscale = Some(crate::TailscaleOptions {
            hostname,
            auth_key,
            control_url: None,
        });
    }
    // Listening before anything starts, so that no signal ends the server with providers running.
    let mut stop = StopSignals::listen()?;
    let app = match lock {
        Some(lock) => App::open_locked(options, lock)?,
        None => tokio::select! {
            app = open(options) => app?,
            _ = stop.next() => return Ok(()),
        },
    };
    let mut asked = vec![app.stop_requests()];
    if args.stop_with_stdin {
        asked.push(detached::stop_with_stdin());
    }
    // Until this process has ended its providers, which it may do after dropping the server.
    let _home_lock = app.home_lock();
    let environment_id = app.environment().environment_id.clone();
    let registry = app.default_registry();
    let providers: Vec<String> = app
        .orchestrator()
        .inner
        .providers
        .specs()
        .iter()
        .map(|spec| spec.instance_id.clone())
        .collect();
    let processes = app.orchestrator().inner.providers.processes().clone();
    let server = tokio::select! {
        server = app.serve(registry) => server?,
        () = told_to_stop(&mut stop, &mut asked) => {
            processes.shutdown().await;
            return Ok(());
        }
    };
    println!(
        "kiln-server {} listening on {} (environment {environment_id}, home {})",
        env!("CARGO_PKG_VERSION"),
        server.local_addr(),
        home.display()
    );
    if providers.is_empty() {
        println!("No agent CLIs found on PATH (claude, codex, agy): threads cannot run turns.");
    } else {
        println!("Providers: {}", providers.join(", "));
    }
    println!("Pair a device: kiln-server auth pairing create");
    let mut tailnet = server.tailnet_status();
    tokio::spawn(async move {
        let mut said = None;
        loop {
            let now = tailnet.borrow_and_update().clone();
            if let Some(line) = now.as_ref().and_then(tailnet_line)
                && said.as_ref() != Some(&line)
            {
                println!("Tailscale: {line}");
                said = Some(line);
            }
            if tailnet.changed().await.is_err() {
                return;
            }
        }
    });
    told_to_stop(&mut stop, &mut asked).await;
    tokio::select! {
        () = server.shutdown() => {}
        // A signal now: end the providers and leave the rest.
        _ = stop.next() => processes.shutdown().await,
    }
    Ok(())
}

/// A signal, `kiln-server stop`, or the end of the app that this server is to end with.
async fn told_to_stop(signals: &mut StopSignals, asked: &mut [StopRequests]) {
    let asked = asked.iter_mut().map(|asked| Box::pin(asked.requested()));
    tokio::select! {
        _ = signals.next() => {}
        _ = futures::future::select_all(asked) => {}
    }
}

/// How long to wait for a server that is stopping: longer than a shutdown takes.
const SHUTDOWN_PATIENCE: Duration = Duration::from_secs(30);

/// `kiln-server stop`: stops the server of `home`, and what to say about it.
async fn stop(home: &Path, patience: Duration) -> anyhow::Result<String> {
    let shown = home.display();
    let in_use =
        || home_lock::in_use(home).with_context(|| format!("looking for the server of {shown}"));
    let Some(found) = in_use()? else {
        return Ok(format!("No server is running for {shown}."));
    };
    let mut pid = found.holder.map(|holder| holder.pid);
    let stopped = async {
        let mut asked = false;
        // Until the lock is free, or another server's.
        while let Some(now) = in_use()? {
            let holder = now.holder.map(|holder| holder.pid);
            if pid.is_some() && holder.is_some() && holder != pid {
                break;
            }
            pid = pid.or(holder);
            // No answer: it is still starting, or ending already.
            if !asked && let Ok(reply) = control::request(home, &control::Request::Stop).await {
                match reply {
                    Reply::Stopping { pid: answered } => pid = Some(answered),
                    Reply::Refused { reason } => anyhow::bail!("The server refused: {reason}."),
                    Reply::Network(_) => anyhow::bail!("The server gave another request's answer."),
                }
                asked = true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(())
    };
    let in_time = tokio::time::timeout(patience, stopped).await;
    let server = match pid {
        Some(pid) => format!("the server of {shown} (process ID {pid})"),
        None => format!("the server of {shown}"),
    };
    match in_time {
        Ok(result) => result.map(|()| format!("Stopped {server}.")),
        Err(_) => anyhow::bail!(
            "{server} did not stop within {} seconds. It is still running.",
            patience.as_secs()
        ),
    }
}

/// [`App::open`], except that a home in use is only refused once the other server says where it
/// listens, so that the message can. One that was stopping leaves the home to this one.
async fn open(options: ServerOptions) -> anyhow::Result<App> {
    let deadline = tokio::time::Instant::now() + SHUTDOWN_PATIENCE;
    loop {
        let error = match App::open(options.clone()) {
            Ok(app) => return Ok(app),
            Err(error) => error,
        };
        if !unsettled(&error) || tokio::time::Instant::now() >= deadline {
            return Err(error);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Another server has the home, but does not say where it listens.
fn unsettled(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<HomeInUse>()
        .is_some_and(|in_use| in_use.holder.and_then(|holder| holder.port).is_none())
}

/// Locks the home as [`open`] does, before there is a runtime. Nothing has started, so a signal
/// may simply end the process.
pub(crate) fn wait_for_home(home: &Path) -> anyhow::Result<HomeLock> {
    let deadline = std::time::Instant::now() + SHUTDOWN_PATIENCE;
    loop {
        match crate::lock_home(home) {
            Err(error) if unsettled(&error) && std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            locked => return locked,
        }
    }
}

/// The signals that ask Kiln to stop: SIGINT, SIGTERM and SIGHUP (the terminal went away).
/// Caught from [`StopSignals::listen`] on, so each one is for the caller to act on.
pub struct StopSignals {
    received: tokio::sync::mpsc::Receiver<i32>,
}

impl StopSignals {
    /// Needs a tokio runtime. A SIGHUP that is ignored (`nohup`) stays ignored.
    pub fn listen() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        let (sender, received) = tokio::sync::mpsc::channel(2);
        let mut numbers = vec![libc::SIGINT, libc::SIGTERM];
        if !is_ignored(libc::SIGHUP) {
            numbers.push(libc::SIGHUP);
        }
        for number in numbers {
            let mut stream = signal(SignalKind::from_raw(number))?;
            let sender = sender.clone();
            tokio::spawn(async move {
                while stream.recv().await.is_some() {
                    if sender.send(number).await.is_err() {
                        return;
                    }
                }
            });
        }
        Ok(StopSignals { received })
    }

    /// The next one.
    pub async fn next(&mut self) -> i32 {
        match self.received.recv().await {
            Some(number) => number,
            None => std::future::pending().await,
        }
    }
}

fn is_ignored(number: libc::c_int) -> bool {
    // SAFETY: a null new action only reads the current one into a zeroed struct.
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        libc::sigaction(number, std::ptr::null(), &mut current) == 0
            && current.sa_sigaction == libc::SIG_IGN
    }
}

/// The auth key in the file `source`, or on `stdin` for `-`. Never echoed anywhere.
fn read_auth_key(source: &str, stdin: impl std::io::Read) -> anyhow::Result<kiln_tailnet::AuthKey> {
    let text = if source == "-" {
        std::io::read_to_string(stdin).context("reading the Tailscale auth key from stdin")?
    } else {
        std::fs::read_to_string(source)
            .with_context(|| format!("reading the Tailscale auth key from {source}"))?
    };
    kiln_tailnet::AuthKey::new(&text).context("the Tailscale auth key is empty")
}

/// What to tell the user about the tailnet device; `None` while there is nothing to do or see.
fn tailnet_line(status: &kiln_tailnet::Status) -> Option<String> {
    use kiln_tailnet::Status;
    Some(match status {
        Status::Starting | Status::Stopped | Status::NeedsLogin { url: None } => return None,
        Status::NeedsLogin { url: Some(url) } => format!("sign in at {url}"),
        Status::NeedsApproval => {
            "signed in; approve the device in the Tailscale admin console".to_owned()
        }
        Status::Running { dns_name, .. } => format!("https://{dns_name}"),
        Status::Failed { reason } => format!("not serving: {reason}"),
    })
}

/// `kiln-server status`: whether the server runs, and the report.
fn status(home: &Path) -> (bool, String) {
    let Some(state) = runtime_state::read(home).filter(|state| process_alive(state.pid)) else {
        return (
            false,
            format!("The server of {} is not running.\n", home.display()),
        );
    };
    let mut out = format!(
        "Running (pid {}, home {})\nListening: {}:{}\n",
        state.pid,
        home.display(),
        state.host,
        state.port
    );
    match &state.tailscale {
        None => out.push_str("Tailscale: off\n"),
        Some(status) => out.push_str(&format!(
            "Tailscale: {}\n",
            tailnet_line(status).unwrap_or_else(|| "starting".to_owned())
        )),
    }
    (true, out)
}

fn pairing_create(home: &Path, args: PairingCreateArgs) -> anyhow::Result<String> {
    let scopes = if args.scopes.is_empty() {
        None
    } else {
        Some(
            args.scopes
                .iter()
                .map(|s| AuthScope::parse(s).with_context(|| format!("unknown scope {s:?}")))
                .collect::<anyhow::Result<Vec<_>>>()?,
        )
    };
    let mut notes = Vec::new();
    let base_url = match args.base_url {
        Some(url) => url,
        None => {
            let (url, note) = resolve_base_url(home);
            notes.extend(note);
            url
        }
    };
    if base_url
        .host_str()
        .and_then(|h| h.trim_matches(['[', ']']).parse::<IpAddr>().ok())
        .is_some_and(|ip| ip.is_loopback())
    {
        notes.push(
            "This link points at loopback; a phone needs --base-url with a LAN or tailnet address."
                .to_owned(),
        );
    }
    let credential = issue_pairing_credential(
        home,
        PairingOptions {
            label: args.label,
            scopes,
            ttl: Some(Duration::from_secs(args.ttl_minutes * 60)),
            ..PairingOptions::default()
        },
    )?;
    let pairing_url = build_pairing_url(&base_url, &credential.credential);
    let mut out = String::new();
    out.push_str(&format!(
        "Pairing with {} ({}).\n\n",
        environment::default_label(),
        base_url.origin().ascii_serialization()
    ));
    out.push_str(&render_qr(&pairing_url)?);
    out.push_str(&format!("\nPairing URL: {pairing_url}\n"));
    out.push_str(&format!(
        "App link: {}\n",
        build_pairing_app_link(&pairing_url)
    ));
    out.push_str(&format!("Token: {}\n", credential.credential));
    out.push_str(&format!(
        "Expires: {}\n",
        Timestamp::from(credential.expires_at)
    ));
    for note in notes {
        out.push_str(&format!("\nNote: {note}\n"));
    }
    Ok(out)
}

/// The running server's address: its tailnet device's `https://…ts.net` while that serves (and
/// the server that said so still runs), else
/// its port, reachable from other devices when it listens on every interface.
fn resolve_base_url(home: &Path) -> (Url, Option<String>) {
    let state = runtime_state::read(home);
    if let Some(url) = state
        .as_ref()
        .filter(|state| process_alive(state.pid))
        .and_then(runtime_state::RuntimeState::tailnet_url)
        .and_then(|url| Url::parse(&url).ok())
    {
        return (url, None);
    }
    let (host, port, note) = match state {
        Some(state) => {
            let wildcard = state
                .host
                .parse::<IpAddr>()
                .map(|ip| ip.is_unspecified())
                .unwrap_or(state.host.is_empty());
            let host = if wildcard {
                lan_address().to_string()
            } else {
                state.host
            };
            (host, state.port, None)
        }
        None => (
            lan_address().to_string(),
            DEFAULT_PORT,
            Some(format!(
                "No server has run from {}; start `kiln-server serve` before pairing.",
                home.display()
            )),
        ),
    };
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    let url = Url::parse(&format!("http://{host}:{port}"))
        .unwrap_or_else(|_| Url::parse(&format!("http://127.0.0.1:{port}")).unwrap());
    (url, note)
}

/// The local address of the default route (no packets are sent), else loopback.
fn lan_address() -> IpAddr {
    UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .and_then(|socket| {
            socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9))?;
            socket.local_addr()
        })
        .map(|addr| addr.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
}

/// Half-block terminal QR code, as upstream's `renderTerminalQrCode` (ECC M, 2-module margin).
fn render_qr(value: &str) -> anyhow::Result<String> {
    const MARGIN: i64 = 2;
    let code = qrcode::QrCode::with_error_correction_level(value.as_bytes(), qrcode::EcLevel::M)
        .map_err(|error| anyhow::anyhow!("encoding QR code: {error:?}"))?;
    let size = code.width() as i64;
    let dark = |x: i64, y: i64| {
        (0..size).contains(&x)
            && (0..size).contains(&y)
            && code[(x as usize, y as usize)] == qrcode::Color::Dark
    };
    let mut rows = Vec::new();
    for y in (-MARGIN..size + MARGIN).step_by(2) {
        let row: String = (-MARGIN..size + MARGIN)
            .map(|x| match (dark(x, y), dark(x, y + 1)) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            })
            .collect();
        rows.push(row);
    }
    Ok(rows.join("\n") + "\n")
}

fn parse_access(access: &str) -> anyhow::Result<McpClientAccess> {
    McpClientAccess::parse(access).with_context(|| {
        format!(
            "unknown access {access:?}; use one of: {}",
            McpClientAccess::ALL.map(McpClientAccess::as_str).join(", ")
        )
    })
}

async fn environment(home: &Path, command: EnvironmentCommand) -> anyhow::Result<()> {
    match command {
        EnvironmentCommand::LinkCode(args) => {
            print!("{}", link_code(home, args)?);
            Ok(())
        }
        EnvironmentCommand::Link(args) => link(home, args).await,
        EnvironmentCommand::List => {
            let links = PeerLinks::open_in_home(home)?.list().await?;
            if links.is_empty() {
                println!("No linked environments.");
            }
            for summary in links {
                println!(
                    "{}  {}  {:?}  {}  expires {}{}",
                    summary.link.environment_id,
                    summary.link.label,
                    summary.status,
                    summary.link.access.as_str(),
                    summary.link.expires_at,
                    summary
                        .link
                        .last_error
                        .map(|e| format!("  last error: {e}"))
                        .unwrap_or_default(),
                );
            }
            Ok(())
        }
        EnvironmentCommand::Unlink { environment_id } => {
            let result = PeerLinks::open_in_home(home)?
                .unlink(&environment_id)
                .await?;
            println!(
                "{}",
                match (result.removed, result.ended_there) {
                    (false, _) => "That environment is not linked.",
                    (true, Some(true)) => "Forgotten here, and its session there is ended.",
                    (true, _) =>
                        "Forgotten here. Its session there was not reached; it expires on its own.",
                }
            );
            Ok(())
        }
    }
}

fn link_code(home: &Path, args: LinkCodeArgs) -> anyhow::Result<String> {
    let access = parse_access(&args.access)?;
    let (base_url, note) = match args.base_url {
        Some(url) => (url, None),
        None => resolve_base_url(home),
    };
    let credential = issue_pairing_credential(
        home,
        PairingOptions {
            label: args.label,
            ttl: Some(Duration::from_secs(args.ttl_minutes * 60)),
            access: Some(access),
            purpose: Some(PairingPurpose::PeerLink),
            ..PairingOptions::default()
        },
    )?;
    let origin = base_url.origin().ascii_serialization();
    let mut out = format!(
        "Link code for {} at {} access: {}\nExpires: {}\n\nOn the other environment:\n  kiln-server environment link {origin} --pairing-code {} --access <what its agents may do here>\n  t3 environment link {origin} --pairing-code {}\nIt then lists under Authorized clients here, where it can be revoked.\n",
        environment::default_label(),
        access.as_str(),
        credential.credential,
        Timestamp::from(credential.expires_at),
        credential.credential,
        credential.credential,
    );
    if let Some(note) = note {
        out.push_str(&format!("\nNote: {note}\n"));
    }
    Ok(out)
}

async fn link(home: &Path, args: LinkArgs) -> anyhow::Result<()> {
    let access = parse_access(&args.access)?;
    let links = PeerLinks::open_in_home(home)?;
    let mut targets: Vec<(String, String)> = Vec::new();
    if let Some(from) = &args.from {
        let text = if from == "-" {
            std::io::read_to_string(std::io::stdin())?
        } else {
            std::fs::read_to_string(from).with_context(|| format!("reading {from}"))?
        };
        for line in text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
        {
            let (url, code) = line
                .split_once(char::is_whitespace)
                .with_context(|| format!("expected `<url> <pairing-code>`, got {line:?}"))?;
            targets.push((url.to_owned(), code.trim().to_owned()));
        }
    } else {
        let url = args.url.clone().context("give the environment's address")?;
        let code = args
            .pairing_code
            .clone()
            .context("give a code from the other environment with --pairing-code")?;
        targets.push((url, code));
    }
    let mut failed = false;
    for (url, pairing_code) in targets {
        let input = PeerLinkCreateInput {
            url,
            alternate_urls: (!args.alternate_urls.is_empty()).then(|| args.alternate_urls.clone()),
            pairing_code,
            access,
            expected_environment_id: None,
            expected_label: None,
        };
        // With a batch, a machine already linked keeps its link and its code stays unused.
        match links.link_with(&input, args.from.is_some()).await {
            Ok((link, already)) => println!(
                "{} {} ({}) with {} access.",
                if already {
                    "Already linked to"
                } else {
                    "Linked to"
                },
                link.label,
                link.environment_id,
                link.access.as_str()
            ),
            Err(error) => {
                failed = true;
                eprintln!("{}: {}", input.url, error.message);
            }
        }
    }
    anyhow::ensure!(!failed, "some links failed");
    Ok(())
}

#[cfg(test)]
mod tailscale_tests {
    use super::*;

    #[test]
    fn the_auth_key_comes_from_a_file_or_standard_input_and_is_never_printed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("key");
        std::fs::write(&file, "tskey-auth-from-file\n").unwrap();
        let key = read_auth_key(file.to_str().unwrap(), std::io::empty()).unwrap();
        assert_eq!(key.expose(), "tskey-auth-from-file");
        assert!(!format!("{key:?}").contains("tskey"));

        let key = read_auth_key("-", "tskey-auth-from-stdin\n".as_bytes()).unwrap();
        assert_eq!(key.expose(), "tskey-auth-from-stdin");

        assert!(read_auth_key("-", "\n".as_bytes()).is_err());
        let missing = read_auth_key("/nonexistent/key", std::io::empty()).unwrap_err();
        assert!(!format!("{missing:#}").contains("tskey"));
    }
}
