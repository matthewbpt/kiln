//! MCP sign-in for Codex (`CodexAdapterV2.ts` `mcpSignIn`, `mcpServer/oauthLogin/completed`).
//!
//! Codex runs the OAuth flow itself: `mcpServer/oauth/login` returns the page to approve on and
//! starts a listener on the redirect address; once a browser reaches it Codex stores the token
//! and tells every client with `mcpServer/oauthLogin/completed`. Sign-ins are keyed by server
//! name because the app-server is shared by every thread.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;
use url::Url;

use super::server::AppServer;
use crate::error::{ProviderError, Result};
use crate::jsonrpc::CallError;

const LOGIN_DEADLINE: Duration = Duration::from_secs(60);
const STATUS_DEADLINE: Duration = Duration::from_secs(20);
const DELIVERY_DEADLINE: Duration = Duration::from_secs(10);
/// How long Codex gets to finish a sign-in whose callback reached it.
const FINISH_DELIVERED: Duration = Duration::from_secs(30);
/// How long to wait when the callback could not be delivered: a browser may have got there first.
const FINISH_UNDELIVERED: Duration = Duration::from_secs(2);

/// A sign-in Codex started, waiting for its callback page on this machine to be opened.
pub(super) struct SignIn {
    redirect_uri: Url,
    state: String,
    /// `None` until Codex reports the outcome.
    outcome: watch::Sender<Option<bool>>,
}

/// The sign-ins in flight, by native thread and server name: each thread signs in on its own,
/// and a second thread's start must not spoil the first one's `state`.
#[derive(Default)]
pub(super) struct SignIns {
    by_server: Mutex<HashMap<(String, String), Arc<SignIn>>>,
}

impl SignIns {
    fn begin(&self, thread: &str, server: &str, redirect_uri: Url, state: String) {
        let sign_in = Arc::new(SignIn {
            redirect_uri,
            state,
            outcome: watch::channel(None).0,
        });
        self.by_server
            .lock()
            .expect("sign-ins")
            .insert((thread.to_owned(), server.to_owned()), sign_in);
    }

    fn get(&self, thread: &str, server: &str) -> Option<Arc<SignIn>> {
        self.by_server
            .lock()
            .expect("sign-ins")
            .get(&(thread.to_owned(), server.to_owned()))
            .cloned()
    }

    /// A newer start may have replaced this sign-in while it finished.
    fn forget(&self, thread: &str, server: &str, sign_in: &Arc<SignIn>) {
        let mut by_server = self.by_server.lock().expect("sign-ins");
        let key = (thread.to_owned(), server.to_owned());
        if by_server
            .get(&key)
            .is_some_and(|current| Arc::ptr_eq(current, sign_in))
        {
            by_server.remove(&key);
        }
    }

    /// `mcpServer/oauthLogin/completed`. Older Codex omits the thread, then every thread's
    /// sign-in to the server hears of it.
    pub fn finish(&self, thread: Option<&str>, server: &str, success: bool) {
        let by_server = self.by_server.lock().expect("sign-ins");
        for ((sign_in_thread, name), sign_in) in by_server.iter() {
            if name == server && thread.is_none_or(|thread| thread == sign_in_thread) {
                sign_in.outcome.send_replace(Some(success));
            }
        }
    }
}

/// Codex names an expired sign-in, but a missing one only in text that says to run
/// `codex mcp login` (`codexMcpStartupNeedsSignIn`).
pub(super) fn startup_needs_sign_in(params: &Value) -> bool {
    params["failureReason"] == "reauthenticationRequired"
        || params["error"]
            .as_str()
            .is_some_and(|error| error.contains("mcp login"))
}

fn failure(detail: impl Into<String>) -> ProviderError {
    ProviderError::McpSignIn(detail.into())
}

/// `mcpSignIn.start`: the page to approve on, or `None` when the server is connected already.
pub(super) async fn start(
    app: &AppServer,
    native_thread_id: &str,
    server: &str,
) -> Result<Option<String>> {
    // A notice can outlive its problem, as when another client signed the server in.
    let status = app
        .peer
        .request_with_timeout(
            "mcpServerStatus/list",
            json!({"serverName": server, "threadId": native_thread_id, "detail": "toolsAndAuthOnly"}),
            STATUS_DEADLINE,
        )
        .await;
    if let Ok(status) = status
        && status["data"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|entry| entry["name"] == server && entry["runtimeStatus"] == "connected")
    {
        return Ok(None);
    }
    // With the thread, Codex reconnects the server there once the sign-in succeeds.
    let reply = app
        .peer
        .request_with_timeout(
            "mcpServer/oauth/login",
            json!({"name": server, "threadId": native_thread_id}),
            LOGIN_DEADLINE,
        )
        .await
        .map_err(|error| match error {
            CallError::Closed => ProviderError::SessionClosed,
            _ => failure(format!("Codex couldn't start the sign-in to {server}.")),
        })?;
    let authorization_url = reply["authorizationUrl"].as_str().unwrap_or_default();
    let page = Url::parse(authorization_url).map_err(|_| {
        failure(format!(
            "Codex returned a sign-in page for {server} that Kiln can't open."
        ))
    })?;
    let query = |key: &str| {
        page.query_pairs()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.into_owned())
    };
    if let (Some(redirect), Some(state)) = (query("redirect_uri"), query("state"))
        && let Ok(redirect) = Url::parse(&redirect)
    {
        app.sign_ins
            .begin(native_thread_id, server, redirect, state);
    }
    Ok(Some(authorization_url.to_owned()))
}

/// `mcpSignIn.complete`: hands the pasted address to Codex's listener (unless a browser on this
/// machine already did) and waits for Codex to report the outcome.
pub(super) async fn complete(
    app: &AppServer,
    native_thread_id: &str,
    server: &str,
    callback_url: &str,
) -> Result<()> {
    let sign_in = app
        .sign_ins
        .get(native_thread_id, server)
        .ok_or_else(|| failure(format!("Start the sign-in to {server} again.")))?;
    let mut outcome = sign_in.outcome.subscribe();
    let mut delivered = true;
    if outcome.borrow().is_none() {
        let callback = sign_in.callback(callback_url).ok_or_else(|| {
            failure(
                "That address isn't from this sign-in. Paste the address your browser went to after you approved.",
            )
        })?;
        if !is_loopback(&callback) {
            return Err(failure(format!(
                "Codex takes this sign-in at {}. Finish it in a browser that can reach that address.",
                host_with_port(&callback)
            )));
        }
        // Codex listens on the machine it runs on, which may not be the browser's. Its listener
        // closes once a browser reached it, so a refused request can still win.
        delivered = deliver(&callback).await;
    }
    let deadline = if delivered {
        FINISH_DELIVERED
    } else {
        FINISH_UNDELIVERED
    };
    let reported = tokio::time::timeout(deadline, outcome.wait_for(Option::is_some)).await;
    let succeeded = match reported {
        Ok(Ok(outcome)) => *outcome == Some(true),
        _ if delivered => {
            return Err(failure(format!(
                "Codex didn't finish the sign-in to {server}. Start again."
            )));
        }
        _ => {
            return Err(failure(format!(
                "Codex didn't take the sign-in to {server}. Start again."
            )));
        }
    };
    app.sign_ins.forget(native_thread_id, server, &sign_in);
    if succeeded {
        Ok(())
    } else {
        Err(failure(format!(
            "{server} didn't accept the sign-in. Start again."
        )))
    }
}

/// `mcpSignIn.reconnect`: Codex reconnects every loaded thread's servers from their config.
pub(super) async fn reconnect(app: &AppServer, server: &str) -> Result<()> {
    app.peer
        .request_with_timeout("config/mcpServer/reload", Value::Null, STATUS_DEADLINE)
        .await
        .map(|_| ())
        .map_err(|_| {
            failure(format!(
                "Signed in, but {server} didn't reconnect. Restart the agent session to use it."
            ))
        })
}

impl SignIn {
    /// The address a browser was sent back to, as the user pasted it, if it answers this
    /// sign-in: the redirect's own address, its one state, and one code or one error
    /// (`oauthCallbackUrl`).
    fn callback(&self, value: &str) -> Option<Url> {
        let expected = &self.redirect_uri;
        let callback = crate::oauth::pasted_url(value, expected.scheme())?;
        let all = |key: &str| -> Vec<String> {
            callback
                .query_pairs()
                .filter(|(name, _)| name == key)
                .map(|(_, value)| value.into_owned())
                .collect()
        };
        let (states, codes, errors) = (all("state"), all("code"), all("error"));
        let one_code = codes.len() == 1 && !codes[0].is_empty() && errors.is_empty();
        let one_error = errors.len() == 1 && !errors[0].is_empty() && codes.is_empty();
        let ours = value.len() <= 16_384
            && callback.origin() == expected.origin()
            && callback.path() == expected.path()
            && callback.username().is_empty()
            && callback.password().is_none()
            && callback.fragment().is_none()
            && states.len() == 1
            && states[0] == self.state
            && (one_code || one_error);
        ours.then_some(callback)
    }
}

fn is_loopback(url: &Url) -> bool {
    use url::Host;
    match url.host() {
        Some(Host::Domain(name)) => name == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn host_with_port(url: &Url) -> String {
    match (url.host_str(), url.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_owned(),
        _ => String::new(),
    }
}

/// Sends the callback to Codex's listener without following redirects. Whether Codex took it
/// is for `mcpServer/oauthLogin/completed` to say; this only reports that the request landed.
async fn deliver(callback: &Url) -> bool {
    if callback.scheme() != "http" {
        return false;
    }
    let (Some(host), Some(port)) = (callback.host_str(), callback.port_or_known_default()) else {
        return false;
    };
    let target = match callback.query() {
        Some(query) => format!("{}?{query}", callback.path()),
        None => callback.path().to_owned(),
    };
    let request = format!(
        "GET {target} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\nUser-Agent: kiln\r\n\r\n"
    );
    let send = async {
        let address = host.trim_start_matches('[').trim_end_matches(']');
        let mut stream = tokio::net::TcpStream::connect((address, port)).await.ok()?;
        stream.write_all(request.as_bytes()).await.ok()?;
        let mut head = [0u8; 12];
        stream.read_exact(&mut head).await.ok()?;
        // `HTTP/1.1 200`: a listener that turned the address down has not taken it.
        matches!(head[9], b'2' | b'3').then_some(())
    };
    tokio::time::timeout(DELIVERY_DEADLINE, send)
        .await
        .ok()
        .flatten()
        .is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending() -> SignIn {
        SignIn {
            redirect_uri: Url::parse("http://127.0.0.1:4455/callback").unwrap(),
            state: "st4te".into(),
            outcome: watch::channel(None).0,
        }
    }

    #[test]
    fn an_address_that_answers_the_sign_in_is_accepted_without_its_scheme() {
        let sign_in = pending();
        let url = sign_in
            .callback("127.0.0.1:4455/callback?code=abc&state=st4te")
            .expect("accepted");
        assert_eq!(
            url.as_str(),
            "http://127.0.0.1:4455/callback?code=abc&state=st4te"
        );
        assert!(
            sign_in
                .callback("http://127.0.0.1:4455/callback?error=access_denied&state=st4te")
                .is_some()
        );
    }

    #[test]
    fn an_address_from_another_sign_in_is_refused() {
        let sign_in = pending();
        for wrong in [
            "http://127.0.0.1:4455/callback?code=abc&state=other",
            "http://127.0.0.1:4455/callback?code=abc",
            "http://127.0.0.1:4456/callback?code=abc&state=st4te",
            "http://127.0.0.1:4455/elsewhere?code=abc&state=st4te",
            "http://127.0.0.1:4455/callback?code=a&code=b&state=st4te",
            "http://127.0.0.1:4455/callback?code=a&error=b&state=st4te",
            "http://127.0.0.1:4455/callback?code=&state=st4te",
            "http://127.0.0.1:4455/callback?state=st4te",
            "http://127.0.0.1:4455/callback?code=a&state=st4te#frag",
            "http://user@127.0.0.1:4455/callback?code=a&state=st4te",
            "not an address",
        ] {
            assert!(sign_in.callback(wrong).is_none(), "{wrong}");
        }
    }

    #[test]
    fn codex_names_the_failures_a_sign_in_fixes() {
        assert!(startup_needs_sign_in(
            &json!({"failureReason": "reauthenticationRequired"})
        ));
        assert!(startup_needs_sign_in(
            &json!({"error": "not logged in; run `codex mcp login linear`"})
        ));
        assert!(!startup_needs_sign_in(&json!({"error": "spawn ENOENT"})));
        assert!(!startup_needs_sign_in(&json!({})));
    }

    #[test]
    fn only_loopback_addresses_can_be_delivered() {
        for (url, loopback) in [
            ("http://127.0.0.1:1/cb", true),
            ("http://localhost:1/cb", true),
            ("http://[::1]:1/cb", true),
            ("http://192.168.1.4:1/cb", false),
            ("http://example.com/cb", false),
        ] {
            assert_eq!(is_loopback(&Url::parse(url).unwrap()), loopback, "{url}");
        }
    }
}
