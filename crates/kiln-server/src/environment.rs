//! Environment identity (`docs/reference/protocol.md` §6.1) and the descriptors built from it.

use std::path::Path;

use kiln_protocol::auth::{
    AuthScope, ServerAuthBootstrapMethod, ServerAuthDescriptor, ServerAuthPolicy,
    ServerAuthSessionMethod,
};
use kiln_protocol::http::ORCHESTRATION_PROTOCOL_VERSION;
use kiln_protocol::server_config::{
    EnvironmentCapabilities, EnvironmentPlatform, ExecutionEnvironmentDescriptor,
};

/// File in the Kiln home holding the environment id (same name as T3's state dir).
pub const ENVIRONMENT_ID_FILE: &str = "environment-id";

/// Reads the persisted environment id, creating it once. Concurrent initializers agree: the id is
/// published with a hard link, which fails if another process got there first.
pub fn load_or_create_environment_id(home: &Path) -> std::io::Result<String> {
    std::fs::create_dir_all(home)?;
    let path = home.join(ENVIRONMENT_ID_FILE);
    if let Some(id) = read_id(&path)? {
        return Ok(id);
    }
    let candidate = uuid::Uuid::new_v4().to_string();
    let temp = home.join(format!(".{ENVIRONMENT_ID_FILE}.{candidate}"));
    std::fs::write(&temp, format!("{candidate}\n"))?;
    let published = std::fs::hard_link(&temp, &path);
    let _ = std::fs::remove_file(&temp);
    match published {
        Ok(()) => Ok(candidate),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            read_id(&path)?.ok_or_else(|| std::io::Error::other("environment id file is empty"))
        }
        Err(error) => Err(error),
    }
}

fn read_id(path: &Path) -> std::io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text.trim().to_owned()).filter(|id| !id.is_empty())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// A display label for this machine: its host name, without `.local`.
pub fn default_label() -> String {
    let raw = std::env::var("HOSTNAME").ok().or_else(|| {
        std::process::Command::new("hostname")
            .output()
            .ok()
            .and_then(|out| String::from_utf8(out.stdout).ok())
    });
    raw.map(|name| name.trim().trim_end_matches(".local").to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "kiln".to_owned())
}

pub fn descriptor(
    environment_id: &str,
    label: &str,
    server_version: &str,
) -> ExecutionEnvironmentDescriptor {
    ExecutionEnvironmentDescriptor {
        environment_id: environment_id.to_owned(),
        label: label.to_owned(),
        platform: EnvironmentPlatform::current(),
        server_version: server_version.to_owned(),
        orchestration_protocol_version: Some(ORCHESTRATION_PROTOCOL_VERSION),
        database_migration: None,
        capabilities: EnvironmentCapabilities {
            repository_identity: true,
            connection_probe: Some(true),
            // No DPoP yet, so no `accessTokenRenewal`: mobile pairs with bearer tokens.
            access_token_renewal: None,
            // Peer links (docs/reference/mcp-and-peers.md §3): another environment links to this
            // one only when it enforces a linked agent's limits and keeps its work within the link.
            other: [
                "peerLinks",
                "mcpModeLimitHeader",
                "linkFence",
                "linkThreadStream",
                "mcpApprovalCodes",
                "peerLinkPairingCodes",
                "threadProjectFromScratch",
                "linkClientPairing",
                "linkPairingForLink",
                "attachmentUploads",
                "oneTimeSchedules",
                "scheduledTaskThreadModes",
                // Kiln-only (#71): the server runs a Telegram bot.
                kiln_protocol::telegram::CAPABILITY,
                // PRW1: pull request watches wake the agent.
                "threadPullRequestWatch",
                // `pullRequests.checks`. Not `pullRequests`: T3 mobile offers its pull request
                // browser with that, which this server does not serve.
                "pullRequestChecks",
                // Kiln-only (LINK2): delegated tasks in a worktree of their own.
                kiln_mcp::forward::KILN_REMOTE_WORKTREE_TASKS,
            ]
            .into_iter()
            .map(|flag| (flag.to_owned(), serde_json::Value::Bool(true)))
            .chain([(
                "fileAttachments".to_owned(),
                serde_json::json!({"maxUploadBytes": crate::attachments::MAX_FILE_BYTES}),
            )])
            .chain([(
                // Kiln-only (#109): threads that run in the provider's own CLI.
                kiln_protocol::terminal_thread::CAPABILITY.to_owned(),
                serde_json::json!(terminal_support([])),
            )])
            .collect(),
        },
    }
}

/// Where Terminal threads are possible, given each usable instance's id, driver and whether its CLI
/// can run one. Claude Code always can; another driver is listed once one of its instances can.
pub fn terminal_support<'a>(
    instances: impl IntoIterator<Item = (&'a str, &'a str, bool)>,
) -> kiln_protocol::terminal_thread::Support {
    let claude = kiln_providers::provider::driver_kind::CLAUDE_AGENT;
    let instances: Vec<_> = instances
        .into_iter()
        .filter(|(_, driver, _)| *driver != claude)
        .collect();
    let mut drivers = vec![claude.to_owned()];
    for (_, driver, can) in &instances {
        if *can && !drivers.iter().any(|known| known == driver) {
            drivers.push((*driver).to_owned());
        }
    }
    let except = instances
        .iter()
        .filter(|(_, driver, can)| !can && drivers.iter().any(|known| known == driver))
        .map(|(id, _, _)| (*id).to_owned())
        .collect();
    kiln_protocol::terminal_thread::Support { drivers, except }
}

/// The auth descriptor: bearer tokens from one-time pairing codes.
pub fn auth_descriptor(loopback_only: bool) -> ServerAuthDescriptor {
    ServerAuthDescriptor {
        policy: if loopback_only {
            ServerAuthPolicy::LoopbackBrowser
        } else {
            ServerAuthPolicy::RemoteReachable
        },
        bootstrap_methods: vec![ServerAuthBootstrapMethod::OneTimeToken],
        session_methods: vec![ServerAuthSessionMethod::BearerAccessToken],
        session_cookie_name: "t3_session".into(),
        server_update_scope: Some(AuthScope::EnvironmentMaintain),
    }
}
