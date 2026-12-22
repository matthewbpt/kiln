//! Linking two environments this client holds sessions on, with T3 wire only (no Kiln
//! extension), as T3's client does (`packages/client-runtime/src/linkBatch.ts`
//! `linkWithMintedCode`, `packages/client-runtime/src/state/peerPairingCode.ts`):
//!
//! 1. Mint a one-use link pairing code on the machine being linked **to** with this client's
//!    session there: `POST /api/auth/pairing-token {label: "T3 Code link", access, purpose:
//!    "peer-link"}` (needs `access:write`, and the descriptor's `peerLinkPairingCodes`). The
//!    answer must be a peer-link code at exactly that access.
//! 2. Call `peerLinks.link` on the machine that links, with the addresses this client has for
//!    the other and `expectedEnvironmentId` / `expectedLabel`, so the code is only spent on an
//!    address that answers as that machine.
//!
//! The code never leaves this call. [`session_scopes`] reads what this client's session may do
//! (`GET /api/auth/session`), so a UI can say beforehand why it cannot.

use kiln_protocol::auth::{AuthPairingCredentialResult, AuthScope, AuthSessionState};
use kiln_protocol::peer::{McpClientAccess, PairingPurpose};
use serde_json::{Value, json};

use crate::environment::{EnvironmentClient, MutationError};

/// T3's label for a code minted to link (`PEER_PAIRING_CODE_LABEL`).
pub const PEER_PAIRING_CODE_LABEL: &str = "T3 Code link";

/// Why a link could not be made.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum LinkWithCodeError {
    /// No address for the machine linked to.
    #[error("this app has no address for {0} that another machine can reach")]
    NoAddress(String),
    /// The code could not be minted there (`PeerPairingCodeError`).
    #[error("{0}")]
    NoCode(String),
    /// `peerLinks.link` failed; the server's own message.
    #[error("{0}")]
    Link(String),
}

/// The exact permissions this client's session holds on `client`'s environment.
/// Older servers only expose the legacy `scopes` field.
pub async fn session_scopes(client: &EnvironmentClient) -> Result<Vec<AuthScope>, MutationError> {
    let record = client.record();
    let url = format!(
        "{}api/auth/session",
        crate::http::base_url(&record.base_url)
    );
    let response = client
        .http
        .get(url)
        .bearer_auth(&record.token)
        .send()
        .await
        .map_err(|error| MutationError::Rejected {
            message: format!("could not reach the server: {error}"),
            error: Value::Null,
        })?;
    let state: AuthSessionState = response
        .json()
        .await
        .map_err(|error| MutationError::Decode(error.to_string()))?;
    Ok(if state.authenticated {
        state.permissions.or(state.scopes).unwrap_or_default()
    } else {
        Vec::new()
    })
}

/// Whether `client`'s environment mints link pairing codes for a client (`peerLinkPairingCodes`).
pub fn mints_link_codes(client: &EnvironmentClient) -> bool {
    client.config().read().as_ref().is_some_and(|config| {
        config
            .environment
            .capabilities
            .other
            .get("peerLinkPairingCodes")
            == Some(&Value::Bool(true))
    })
}

/// Mints a one-use link pairing code at `access` on `client`'s environment, with this client's
/// session there.
pub async fn mint_link_code(
    client: &EnvironmentClient,
    access: McpClientAccess,
) -> Result<String, LinkWithCodeError> {
    if !mints_link_codes(client) {
        return Err(LinkWithCodeError::NoCode(
            "Could not get a pairing code from there. Paste a code from there instead.".into(),
        ));
    }
    let record = client.record();
    let minted: Result<AuthPairingCredentialResult, MutationError> = crate::access::post(
        &client.http,
        &record.base_url,
        &record.token,
        "api/auth/pairing-token",
        json!({"label": PEER_PAIRING_CODE_LABEL, "access": access, "purpose": "peer-link"}),
    )
    .await;
    match minted {
        Ok(minted)
            if minted.purpose == Some(PairingPurpose::PeerLink)
                && minted.access == Some(access) =>
        {
            Ok(minted.credential)
        }
        Ok(_) => Err(LinkWithCodeError::NoCode(
            "The environment did not issue a peer-link code.".into(),
        )),
        Err(MutationError::Rejected { error, .. })
            if matches!(error["_tag"].as_str(), Some(tag) if tag.contains("Scope") || tag.contains("Forbidden"))
                || error["reason"] == "scope_required" =>
        {
            Err(LinkWithCodeError::NoCode(
                "Your session there cannot create pairing codes. Paste a code from there instead."
                    .into(),
            ))
        }
        Err(_) => Err(LinkWithCodeError::NoCode(
            "Could not get a pairing code from there. Paste a code from there instead.".into(),
        )),
    }
}

/// The machine linked to: the client whose session mints the code, and how to reach it.
pub struct LinkTarget<'a> {
    pub client: &'a EnvironmentClient,
    pub environment_id: String,
    pub label: String,
    /// Addresses the linking machine can reach it at, best first.
    pub urls: Vec<String>,
}

/// Links `linking`'s environment to `target`'s at `access`: a code minted on the target, then
/// `peerLinks.link` on `linking`. Returns the link as `linking` stored it.
pub async fn link_with_minted_code(
    linking: &EnvironmentClient,
    target: LinkTarget<'_>,
    access: McpClientAccess,
) -> Result<Value, LinkWithCodeError> {
    let Some((url, alternate)) = target.urls.split_first() else {
        return Err(LinkWithCodeError::NoAddress(target.label));
    };
    let code = mint_link_code(target.client, access).await?;
    let mut input = json!({
        "url": url,
        "expectedEnvironmentId": target.environment_id,
        "expectedLabel": target.label,
        "pairingCode": code,
        "access": access,
    });
    if !alternate.is_empty() {
        input["alternateUrls"] = json!(alternate);
    }
    linking
        .call("peerLinks.link", input)
        .await
        .map_err(|error| match error {
            // Only the linking environment's own error is passed through: anything else may
            // carry the request, and with it the code.
            MutationError::Rejected { error, .. } if error["_tag"] == "PeerLinkError" => {
                LinkWithCodeError::Link(
                    error["message"]
                        .as_str()
                        .unwrap_or("Could not link")
                        .to_owned(),
                )
            }
            _ => LinkWithCodeError::Link("Could not link".into()),
        })
}

/// The addresses a client knows for its environment, for another machine to reach it: what the
/// server reports (`directEndpoints`), then the one this client uses. Loopback goes last: only
/// another server on the same computer can use it.
pub fn reachable_urls(client: &EnvironmentClient, extra: &[String]) -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    let reported: Vec<String> = client
        .config()
        .read()
        .as_ref()
        .and_then(|config| config.other.get("directEndpoints").cloned())
        .and_then(|endpoints| endpoints.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|e| e["httpBaseUrl"].as_str().map(str::to_owned))
        .collect();
    for url in extra
        .iter()
        .cloned()
        .chain(reported)
        .chain([client.record().base_url])
    {
        let url = url.trim_end_matches('/').to_owned();
        if !url.is_empty() && !urls.contains(&url) {
            urls.push(url);
        }
    }
    let loopback = |url: &str| {
        url::Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
            .is_some_and(|host| {
                host == "localhost"
                    || host
                        .trim_matches(|c| c == '[' || c == ']')
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())
            })
    };
    urls.sort_by_key(|url| loopback(url));
    urls
}
