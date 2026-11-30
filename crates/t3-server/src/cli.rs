//! The `t3r-server` command line: `serve` and `auth pairing create`.

use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use clap::{Args, Parser, Subcommand};
use t3_protocol::auth::{AuthScope, build_pairing_app_link, build_pairing_url};
use t3_protocol::time::Timestamp;
use url::Url;

use crate::auth::{PairingOptions, issue_pairing_credential};
use crate::{App, DEFAULT_PORT, ServerOptions, default_home, environment, runtime_state};

#[derive(Parser)]
#[command(
    name = "t3r-server",
    version,
    about = "t3-rust server: a T3 Code environment"
)]
pub struct Cli {
    /// State directory (environment id, auth database). Default: $T3R_HOME or ~/.t3r.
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
        "t3r-server {} listening on {} (environment {environment_id}, home {})",
        env!("CARGO_PKG_VERSION"),
        server.local_addr(),
        home.display()
    );
    if providers.is_empty() {
        println!("No agent CLIs found on PATH (claude, codex, agy): threads cannot run turns.");
    } else {
        println!("Providers: {}", providers.join(", "));
    }
    println!("Pair a device: t3r-server auth pairing create");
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
                "No server has run from {}; start `t3r-server serve` before pairing.",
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
