//! Reading a linked environment's thread from a client of this one (`PeerThreadRelay.ts`).
//!
//! The stream is the linked environment's own thread subscription, passed on item by item over
//! the link this environment already holds; nothing is kept here once the client stops
//! listening.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::stream::{self, BoxStream, StreamExt};
use kiln_protocol::peer::{
    PEER_LINK_THREAD_HISTORY_ROUTE, PEER_LINK_THREAD_ITEM_ROUTE, PEER_LINK_THREAD_STREAM_ROUTE,
    PeerLinkFailure,
};
use serde_json::{Value, json};

use super::links::{LINKED_ENVIRONMENTS_OFF, PeerLinks, probe_timeout};

/// The linked environment sends a heartbeat every 20 seconds, so a stream this quiet has lost
/// its connection without closing it.
const SILENT_STREAM_TIMEOUT: Duration = Duration::from_secs(75);
const LINK_EXPIRES_AT_HEADER: &str = "t3-link-expires-at";

/// `PeerLinkThreadReadError`: why a linked environment's thread could not be read.
#[derive(Debug, Clone, PartialEq)]
pub struct ThreadReadError {
    pub reason: &'static str,
    pub label: Option<String>,
    pub message: String,
}

impl ThreadReadError {
    pub fn to_json(&self) -> Value {
        json!({
            "_tag": "PeerLinkThreadReadError",
            "reason": self.reason,
            "label": self.label,
            "message": self.message,
        })
    }

    fn unreachable(label: &str) -> Self {
        ThreadReadError {
            reason: "unreachable",
            label: Some(label.to_owned()),
            message: format!("{label} did not answer."),
        }
    }

    /// The linked environment's refusal, as the client that asked hears it.
    fn from_status(status: u16, code: Option<&str>, label: &str) -> Self {
        let error = |reason, message: String| ThreadReadError {
            reason,
            label: Some(label.to_owned()),
            message,
        };
        match (status, code) {
            (404, Some("thread_not_found")) => error(
                "thread_not_found",
                format!("That thread is no longer on {label}."),
            ),
            // An address that stopped serving the route, as after a downgrade there.
            (404, _) => error(
                "incompatible",
                format!(
                    "{label} runs a T3 Code version that does not share its threads over a link. Update it to read its threads from here."
                ),
            ),
            (401 | 403, code) => error(
                "rejected",
                if code == Some("linked_environments_off") {
                    format!(
                        "{label} has Linked environments turned off. Turn it on in its Settings → Labs."
                    )
                } else {
                    format!(
                        "{label} refused the read. Its link may have been revoked there; link it again."
                    )
                },
            ),
            _ => ThreadReadError::unreachable(label),
        }
    }
}

pub struct PeerThreadRelay {
    links: Arc<PeerLinks>,
}

struct Opened {
    label: String,
    response: reqwest::Response,
    timeout: Duration,
}

impl PeerThreadRelay {
    pub fn new(links: Arc<PeerLinks>) -> Self {
        PeerThreadRelay { links }
    }

    /// Asks the linked environment for `route` of the thread.
    async fn open(
        &self,
        environment_id: &str,
        thread_id: &str,
        route: &str,
        params: &[(&str, &str)],
    ) -> Result<Opened, ThreadReadError> {
        let read_error = |reason, label: Option<String>, message: String| ThreadReadError {
            reason,
            label,
            message,
        };
        if !self.links.enabled() {
            return Err(read_error("disabled", None, LINKED_ENVIRONMENTS_OFF.into()));
        }
        let link = self
            .links
            .get(environment_id)
            .map_err(|_| {
                read_error(
                    "unreachable",
                    None,
                    "This environment could not read its links.".into(),
                )
            })?
            .ok_or_else(|| {
                read_error(
                    "unknown_link",
                    None,
                    "This environment is no longer linked to the one this thread is on.".into(),
                )
            })?;
        let label = link.label.clone();
        let resolved = self.links.resolve(environment_id).await.map_err(|error| {
            read_error(
                match error.reason {
                    PeerLinkFailure::UnknownLink => "unknown_link",
                    PeerLinkFailure::Expired => "expired",
                    PeerLinkFailure::Incompatible => "incompatible",
                    _ => "unreachable",
                },
                Some(label.clone()),
                error.message,
            )
        })?;
        if !resolved.serves_threads {
            return Err(ThreadReadError::from_status(404, None, &label));
        }
        let timeout = probe_timeout(&resolved.url);
        let mut query = vec![("thread", thread_id)];
        query.extend_from_slice(params);
        let url = url::Url::parse_with_params(&format!("{}{route}", resolved.url), &query)
            .map_err(|_| ThreadReadError::unreachable(&label))?;
        // Bounds the headers only: an open stream stays quiet for as long as the thread does.
        let response = self
            .links
            .http()
            .get(url)
            .bearer_auth(&resolved.token)
            .send();
        let response = match tokio::time::timeout(timeout, response).await {
            Ok(Ok(response)) => response,
            _ => {
                let failure = ThreadReadError::unreachable(&label);
                self.links
                    .record_outcome(environment_id, Some(&failure.message));
                return Err(failure);
            }
        };
        if response.status() != reqwest::StatusCode::OK {
            let status = response.status().as_u16();
            // A refusal whose body never arrives is still the refusal its status names.
            let code = match tokio::time::timeout(timeout, response.json::<Value>()).await {
                Ok(Ok(body)) => body["error"].as_str().map(str::to_owned),
                _ => None,
            };
            let failure = ThreadReadError::from_status(status, code.as_deref(), &label);
            // A refusal is still an answer: the link reached the peer, except where turned away.
            self.links.record_outcome(
                environment_id,
                (failure.reason != "thread_not_found").then_some(failure.message.as_str()),
            );
            return Err(failure);
        }
        self.links.record_outcome(environment_id, None);
        // A peer renews a link each time it is used, and says when it now ends.
        if let Some(at) = response
            .headers()
            .get(LINK_EXPIRES_AT_HEADER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| DateTime::parse_from_rfc3339(v).ok())
        {
            self.links
                .record_expiry(environment_id, at.with_timezone(&Utc));
        }
        Ok(Opened {
            label,
            response,
            timeout,
        })
    }

    async fn read_json(
        &self,
        environment_id: &str,
        thread_id: &str,
        route: &str,
        params: &[(&str, &str)],
    ) -> Result<Value, ThreadReadError> {
        let opened = self.open(environment_id, thread_id, route, params).await?;
        // A peer that sends headers and then stalls must not leave the read waiting.
        match tokio::time::timeout(opened.timeout, opened.response.json::<Value>()).await {
            Ok(Ok(body)) => Ok(body),
            _ => Err(ThreadReadError::unreachable(&opened.label)),
        }
    }

    /// The turns before a snapshot's window.
    pub async fn history_page(
        &self,
        environment_id: &str,
        thread_id: &str,
        cursor: &str,
    ) -> Result<Value, ThreadReadError> {
        self.read_json(
            environment_id,
            thread_id,
            PEER_LINK_THREAD_HISTORY_ROUTE,
            &[("cursor", cursor)],
        )
        .await
    }

    /// One item in full, for a row the reader opens.
    pub async fn item(
        &self,
        environment_id: &str,
        thread_id: &str,
        item_id: &str,
    ) -> Result<Value, ThreadReadError> {
        self.read_json(
            environment_id,
            thread_id,
            PEER_LINK_THREAD_ITEM_ROUTE,
            &[("item", item_id)],
        )
        .await
    }

    /// A snapshot of the thread, then its live items, until the client or the peer ends it. When
    /// the peer closes the stream the client hears `unreachable` and asks again.
    pub fn subscribe(
        self: Arc<Self>,
        environment_id: String,
        thread_id: String,
    ) -> BoxStream<'static, Result<Value, ThreadReadError>> {
        enum State {
            Closed,
            Start(Arc<PeerThreadRelay>, String, String),
            Open(Opened, String, Vec<Value>),
        }
        stream::unfold(
            State::Start(self, environment_id, thread_id),
            |state| async move {
                let mut state = state;
                loop {
                    match state {
                        State::Closed => return None,
                        State::Start(relay, environment_id, thread_id) => {
                            match relay
                                .open(
                                    &environment_id,
                                    &thread_id,
                                    PEER_LINK_THREAD_STREAM_ROUTE,
                                    &[],
                                )
                                .await
                            {
                                Ok(opened) => {
                                    state = State::Open(opened, String::new(), Vec::new())
                                }
                                Err(error) => return Some((Err(error), State::Closed)),
                            }
                        }
                        State::Open(mut opened, mut buffer, mut ready) => {
                            if let Some(item) = ready.pop() {
                                return Some((Ok(item), State::Open(opened, buffer, ready)));
                            }
                            let chunk = tokio::time::timeout(
                                SILENT_STREAM_TIMEOUT,
                                opened.response.chunk(),
                            )
                            .await;
                            match chunk {
                                Ok(Ok(Some(bytes))) => {
                                    buffer.push_str(&String::from_utf8_lossy(&bytes));
                                    let mut items = drain_events(&mut buffer);
                                    items.reverse();
                                    ready = items;
                                    state = State::Open(opened, buffer, ready);
                                }
                                // The peer closed the stream, or it fell silent.
                                _ => {
                                    return Some((
                                        Err(ThreadReadError::unreachable(&opened.label)),
                                        State::Closed,
                                    ));
                                }
                            }
                        }
                    }
                }
            },
        )
        .boxed()
    }
}

/// The complete server-sent events in `buffer`, as JSON. A comment (the heartbeat) is skipped,
/// and so is an item this version cannot read, such as an event type from a newer peer.
fn drain_events(buffer: &mut String) -> Vec<Value> {
    let mut items = Vec::new();
    while let Some(end) = buffer.find("\n\n") {
        let event: String = buffer.drain(..end + 2).collect();
        let data: String = event
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(|line| line.strip_prefix(' ').unwrap_or(line))
            .collect::<Vec<_>>()
            .join("\n");
        if data.is_empty() {
            continue;
        }
        if let Ok(item) = serde_json::from_str::<Value>(&data)
            && item["kind"] != "unknown-event"
        {
            items.push(item);
        }
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_are_cut_at_blank_lines_and_heartbeats_are_skipped() {
        let mut buffer = ": ping\n\ndata: {\"kind\":\"synchronized\"}\n\ndata: {\"kind\":\"unknown-event\"}\n\ndata: {\"kind\":\"sna".to_owned();
        assert_eq!(
            drain_events(&mut buffer),
            vec![json!({"kind": "synchronized"})]
        );
        assert_eq!(
            buffer, "data: {\"kind\":\"sna",
            "a partial event waits for the rest"
        );
        buffer.push_str("pshot\"}\n\n");
        assert_eq!(drain_events(&mut buffer), vec![json!({"kind": "snapshot"})]);
    }

    #[test]
    fn refusals_are_named_like_upstream() {
        let e = ThreadReadError::from_status(404, Some("thread_not_found"), "Mac");
        assert_eq!(
            (e.reason, e.message.as_str()),
            ("thread_not_found", "That thread is no longer on Mac.")
        );
        assert_eq!(
            ThreadReadError::from_status(404, None, "Mac").reason,
            "incompatible"
        );
        let off = ThreadReadError::from_status(403, Some("linked_environments_off"), "Mac");
        assert_eq!(
            off.message,
            "Mac has Linked environments turned off. Turn it on in its Settings → Labs."
        );
        assert_eq!(
            ThreadReadError::from_status(500, None, "Mac").reason,
            "unreachable"
        );
    }
}
