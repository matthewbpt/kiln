//! Pairing: turn a pairing link (or host + code) into a stored bearer token
//! (`fa800c2:docs/reference/protocol.md` §4.2–4.3).

use kiln_protocol::auth::{
    ACCESS_TOKEN_TYPE, AuthAccessTokenResult, AuthTokenExchangeRequest, BootstrapTokenType,
    ClientDeviceType, TOKEN_EXCHANGE_GRANT_TYPE, normalize_pairing_code,
};
use kiln_protocol::http::WELL_KNOWN_ENVIRONMENT_PATH;
use kiln_protocol::server_config::ExecutionEnvironmentDescriptor;
use serde_json::Value;
use url::Url;

use crate::credentials::EnvironmentRecord;
use crate::http::{base_url, check_descriptor};

#[derive(Debug, thiserror::Error)]
pub enum PairingError {
    #[error("not a pairing link: {0}")]
    InvalidLink(String),
    #[error("could not reach the server: {0}")]
    Network(String),
    #[error("{0}")]
    Incompatible(String),
    /// The server refused the code (used, expired or wrong) or the request.
    #[error("the server rejected the pairing code ({status}): {message}")]
    Rejected { status: u16, message: String },
    #[error("unexpected response from the server: {0}")]
    Protocol(String),
}

/// Where to pair and with what code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingTarget {
    /// HTTP origin of the server.
    pub base_url: Url,
    pub code: String,
    /// A display label suggested by the link (`label=` on hosted links).
    pub label: Option<String>,
}

impl PairingTarget {
    /// Parses what a user pastes or scans: a pairing URL (`https://host/pair#token=CODE`), a hosted
    /// link carrying `host=<backend>`, or an app link (`t3code://pair?pairingUrl=…`).
    pub fn parse(input: &str) -> Result<PairingTarget, PairingError> {
        let input = input.trim();
        let invalid = || PairingError::InvalidLink(input.to_owned());
        let url = Url::parse(input).map_err(|_| invalid())?;
        if url.scheme().starts_with("t3code") {
            let inner = url
                .query_pairs()
                .find(|(key, _)| key == "pairingUrl")
                .map(|(_, value)| value.into_owned())
                .ok_or_else(invalid)?;
            return Self::parse(&inner);
        }
        if !matches!(url.scheme(), "http" | "https") {
            return Err(invalid());
        }
        // The code rides in the fragment so it never reaches a server log; `?token=` is the fallback.
        let code = fragment_param(&url, "token")
            .or_else(|| query_param(&url, "token"))
            .ok_or_else(invalid)?;
        // A hosted pairing page names the backend in `host=`.
        let backend = match query_param(&url, "host") {
            Some(host) => Url::parse(&host).map_err(|_| invalid())?,
            None => url.clone(),
        };
        Ok(PairingTarget {
            base_url: origin_of(&backend),
            code: normalize_pairing_code(&code),
            label: query_param(&url, "label"),
        })
    }

    /// Manual entry: a host (`192.168.1.5:3773`, `box.tailnet.ts.net`, or a full origin) and a code.
    /// A bare host gets `http://` for an IP literal and `https://` otherwise.
    pub fn from_host_and_code(host: &str, code: &str) -> Result<PairingTarget, PairingError> {
        let host = host.trim();
        let invalid = || PairingError::InvalidLink(host.to_owned());
        if host.is_empty() {
            return Err(invalid());
        }
        let with_scheme = if host.contains("://") {
            host.to_owned()
        } else {
            let bare = host.split(['/', '?', '#']).next().unwrap_or(host);
            let hostname = bare.rsplit_once(':').map_or(bare, |(name, port)| {
                if port.chars().all(|c| c.is_ascii_digit()) {
                    name
                } else {
                    bare
                }
            });
            let hostname = hostname.trim_matches(['[', ']']);
            let scheme = if hostname.parse::<std::net::IpAddr>().is_ok() || hostname == "localhost"
            {
                "http"
            } else {
                "https"
            };
            format!("{scheme}://{host}")
        };
        let url = Url::parse(&with_scheme).map_err(|_| invalid())?;
        if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
            return Err(invalid());
        }
        Ok(PairingTarget {
            base_url: origin_of(&url),
            code: normalize_pairing_code(code.trim()),
            label: None,
        })
    }
}

fn origin_of(url: &Url) -> Url {
    let mut origin = url.clone();
    origin.set_path("/");
    origin.set_query(None);
    origin.set_fragment(None);
    origin
}

fn fragment_param(url: &Url, name: &str) -> Option<String> {
    let fragment = url.fragment()?;
    url::form_urlencoded::parse(fragment.as_bytes())
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

fn query_param(url: &Url, name: &str) -> Option<String> {
    url.query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

/// How this client introduces itself to the server (shown in its session list).
#[derive(Debug, Clone)]
pub struct ClientIdentity {
    pub label: String,
    pub device_type: ClientDeviceType,
    pub os: Option<String>,
}

impl Default for ClientIdentity {
    fn default() -> Self {
        ClientIdentity {
            label: "Kiln".into(),
            device_type: ClientDeviceType::Desktop,
            os: Some(
                match std::env::consts::OS {
                    "macos" => "macOS",
                    "linux" => "Linux",
                    "windows" => "Windows",
                    other => other,
                }
                .to_owned(),
            ),
        }
    }
}

/// Exchanges the pairing code for a bearer token and returns the record to store. The code is
/// only spent after the server's identity and protocol have been checked.
pub async fn pair(
    http: &reqwest::Client,
    target: &PairingTarget,
    identity: &ClientIdentity,
) -> Result<EnvironmentRecord, PairingError> {
    let base = base_url(target.base_url.as_ref());
    let descriptor = fetch_descriptor(http, &base).await?;
    check_descriptor(&descriptor).map_err(|error| PairingError::Incompatible(error.to_string()))?;

    let form = serde_urlencoded::to_string(AuthTokenExchangeRequest {
        grant_type: TOKEN_EXCHANGE_GRANT_TYPE.into(),
        subject_token: target.code.clone(),
        subject_token_type: BootstrapTokenType::EnvironmentBootstrap,
        requested_token_type: ACCESS_TOKEN_TYPE.into(),
        scope: None,
        client_label: Some(identity.label.clone()),
        client_device_type: Some(identity.device_type),
        client_os: identity.os.clone(),
    })
    .map_err(|error| PairingError::Protocol(error.to_string()))?;
    let response = http
        .post(format!("{base}oauth/token"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(form)
        .send()
        .await
        .map_err(|error| PairingError::Network(error.to_string()))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|error| PairingError::Network(error.to_string()))?;
    if !status.is_success() {
        return Err(PairingError::Rejected {
            status: status.as_u16(),
            message: error_message(&body),
        });
    }
    let token: AuthAccessTokenResult = serde_json::from_str(&body)
        .map_err(|error| PairingError::Protocol(format!("token response: {error}")))?;
    Ok(EnvironmentRecord {
        environment_id: descriptor.environment_id,
        label: target.label.clone().unwrap_or(descriptor.label),
        base_url: base,
        token: token.access_token,
    })
}

async fn fetch_descriptor(
    http: &reqwest::Client,
    base: &str,
) -> Result<ExecutionEnvironmentDescriptor, PairingError> {
    let response = http
        .get(format!(
            "{base}{}",
            WELL_KNOWN_ENVIRONMENT_PATH.trim_start_matches('/')
        ))
        .send()
        .await
        .map_err(|error| PairingError::Network(error.to_string()))?;
    if !response.status().is_success() {
        return Err(PairingError::Protocol(format!(
            "environment descriptor returned {}",
            response.status()
        )));
    }
    response
        .json()
        .await
        .map_err(|error| PairingError::Protocol(format!("environment descriptor: {error}")))
}

/// The most useful line of a T3 error body (`reason` or `message`), else the body.
pub(crate) fn error_message(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| {
            ["error_description", "reason", "message", "error", "code"]
                .iter()
                .find_map(|key| value.get(key).and_then(Value::as_str).map(str::to_owned))
        })
        .unwrap_or_else(|| body.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_protocol::auth::{build_pairing_app_link, build_pairing_url};

    fn target(url: &str, code: &str) -> PairingTarget {
        PairingTarget {
            base_url: Url::parse(url).unwrap(),
            code: code.into(),
            label: None,
        }
    }

    #[test]
    fn parses_the_server_startup_url() {
        assert_eq!(
            PairingTarget::parse("https://box.example.com:3773/pair#token=Q8RZ3NWD5KTC").unwrap(),
            target("https://box.example.com:3773/", "Q8RZ3NWD5KTC")
        );
    }

    #[test]
    fn parses_the_urls_this_workspace_generates() {
        let base = Url::parse("http://192.168.1.5:3774/").unwrap();
        let link = build_pairing_url(&base, "Q8RZ3NWD5KTC");
        assert_eq!(
            PairingTarget::parse(&link).unwrap(),
            target("http://192.168.1.5:3774/", "Q8RZ3NWD5KTC")
        );
        assert_eq!(
            PairingTarget::parse(&build_pairing_app_link(&link)).unwrap(),
            target("http://192.168.1.5:3774/", "Q8RZ3NWD5KTC")
        );
    }

    #[test]
    fn falls_back_to_a_query_token_and_normalizes_typed_codes() {
        assert_eq!(
            PairingTarget::parse("https://h.example/pair?token=q8rz-3nwd-5ktc").unwrap(),
            target("https://h.example/", "Q8RZ3NWD5KTC")
        );
    }

    #[test]
    fn hosted_links_name_the_backend_and_label() {
        let link = "https://app.t3.codes/pair?host=https%3A%2F%2Fbox.example.com%3A3773&label=Work%20Mac#token=Q8RZ3NWD5KTC";
        let parsed = PairingTarget::parse(link).unwrap();
        assert_eq!(parsed.base_url.as_str(), "https://box.example.com:3773/");
        assert_eq!(parsed.label.as_deref(), Some("Work Mac"));
        assert_eq!(parsed.code, "Q8RZ3NWD5KTC");
    }

    #[test]
    fn rejects_links_without_a_code_or_with_other_schemes() {
        for bad in [
            "",
            "not a url",
            "https://h.example/pair",
            "ftp://h.example/#token=ABC",
            "t3code://pair",
        ] {
            assert!(
                matches!(PairingTarget::parse(bad), Err(PairingError::InvalidLink(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn host_and_code_pick_the_scheme_like_mobile() {
        let cases = [
            ("192.168.1.5:3773", "http://192.168.1.5:3773/"),
            ("localhost:3774", "http://localhost:3774/"),
            ("[::1]:3774", "http://[::1]:3774/"),
            ("box.tailnet.ts.net", "https://box.tailnet.ts.net/"),
            (
                "box.tailnet.ts.net:3773",
                "https://box.tailnet.ts.net:3773/",
            ),
            ("http://box.local:3773/some/path", "http://box.local:3773/"),
        ];
        for (host, expected) in cases {
            let parsed = PairingTarget::from_host_and_code(host, "q8rz3nwd5ktc").unwrap();
            assert_eq!(parsed.base_url.as_str(), expected, "{host}");
            assert_eq!(parsed.code, "Q8RZ3NWD5KTC");
        }
        assert!(PairingTarget::from_host_and_code("  ", "X").is_err());
    }
}
