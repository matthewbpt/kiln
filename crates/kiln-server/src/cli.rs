//! The `kiln-server` command line: `serve`, `auth pairing create` and `environment …` (links to
//! other environments).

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
use crate::peer::PeerLinks;
use crate::{App, DEFAULT_PORT, ServerOptions, default_home, environment, runtime_state};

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

pub async fn run(cli: Cli) -> anyhow::Result<()> {
    let home = cli.home.unwrap_or_else(default_home);
    match cli.command {
        Command::Serve(args) => serve(home, args).await,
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

async fn serve(home: PathBuf, args: ServeArgs) -> anyhow::Result<()> {
    let mut options = ServerOptions::new(home.clone());
    options.host = args.host;
    options.port = args.port;
    options.label = args.label;
    let app = App::open(options)?;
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
    let server = app.serve(registry).await?;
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
    tokio::signal::ctrl_c().await?;
    server.shutdown().await;
    Ok(())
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

/// The running server's address, reachable from other devices when it listens on every interface.
fn resolve_base_url(home: &Path) -> (Url, Option<String>) {
    let (host, port, note) = match runtime_state::read(home) {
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
