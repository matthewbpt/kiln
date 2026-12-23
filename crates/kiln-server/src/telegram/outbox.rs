//! Everything Kiln sends to a chat goes through here, in the order asked: about one message a
//! second, and Telegram's `retry_after` honoured.
//!
//! Each item says whether it still applies. That is checked when its turn comes and again
//! before every retry, so what is stale by then is dropped instead of sent.

use std::{future::Future, sync::Arc, time::Duration};

use tokio::{
    sync::Mutex,
    time::{Instant, sleep, sleep_until},
};

use super::{
    BACKOFF_CAP,
    client::{BotClient, Error, Sent, Text},
    gate::{Gate, Grant},
    pauses::{self, Pauses},
};

const SPACING: Duration = Duration::from_secs(1);
/// The longest a [`Patience::Brief`] item waits for Telegram to allow it.
const MAX_WAIT: Duration = Duration::from_secs(30);
const ATTEMPTS: u8 = 3;

/// How long an item is worth trying for.
#[derive(Clone, Copy)]
pub(super) enum Patience {
    /// Someone is waiting: report a failure or a long rate limit.
    Brief,
    /// Wait out rate limits and outages, retrying from this delay, while the item applies.
    Persist(Duration),
}

/// One Telegram user is paired per server, so there is one chat and one queue. It holds when
/// the next item may go.
pub(super) struct Outbox {
    next: Mutex<Instant>,
    gate: Arc<Gate>,
    pauses: Pauses,
}

impl Outbox {
    pub(super) fn new(gate: Arc<Gate>, pauses: Pauses) -> Self {
        Self {
            next: Mutex::new(Instant::now()),
            gate,
            pauses,
        }
    }

    /// Runs one Bot API call in its turn. `None` means the item no longer applied, or its
    /// grant no longer held; without a grant it carries nothing a settings change revokes.
    /// Cancel-safe: a dropped item leaves the next slot where it was.
    pub(super) async fn run<T, A, C>(
        &self,
        patience: Patience,
        grant: Option<Grant>,
        applies: impl Fn() -> A,
        call: impl Fn() -> C,
    ) -> Result<Option<T>, Error>
    where
        A: Future<Output = bool>,
        C: Future<Output = Result<T, Error>>,
    {
        let mut attempts = 0;
        let mut backoff = match patience {
            Patience::Brief => Duration::ZERO,
            Patience::Persist(retry) => retry,
        };
        loop {
            let mut next = self.next.lock().await;
            if !applies().await {
                return Ok(None);
            }
            let wait = next.saturating_duration_since(Instant::now());
            if matches!(patience, Patience::Brief) && wait > MAX_WAIT {
                return Err(Error::RateLimited(wait));
            }
            sleep_until(*next).await;
            // The wait may have been long.
            if !applies().await {
                return Ok(None);
            }
            *next = Instant::now() + SPACING;
            attempts += 1;
            let result = match grant {
                Some(grant) => match self.while_granted(grant, call()).await {
                    Some(result) => result,
                    None => return Ok(None),
                },
                None => call().await,
            };
            match (result, patience) {
                (Err(Error::RateLimited(delay)), _) => {
                    *next = Instant::now() + delay;
                    if matches!(patience, Patience::Brief) && attempts == ATTEMPTS {
                        return Err(Error::RateLimited(delay));
                    }
                }
                (Err(Error::Unavailable), Patience::Persist(_)) => {
                    // Others may send while this one backs off.
                    drop(next);
                    sleep(backoff).await;
                    backoff = (backoff * 2).min(BACKOFF_CAP);
                }
                (result, _) => return result.map(Some),
            }
        }
    }

    /// Runs a request at once, dropping it if its grant ends first. `None`: it no longer held.
    pub(super) async fn while_granted<T>(
        &self,
        grant: Grant,
        request: impl Future<Output = T>,
    ) -> Option<T> {
        let (cancelled, drop_ack) = self.gate.register_send(grant).await?;
        let result = tokio::select! {
            biased;
            _ = cancelled => None,
            result = request => Some(result),
        };
        // The request future has been dropped, even if its outcome is unknown.
        drop(drop_ack);
        result
    }

    /// Sends a message, to a topic or outside any. Formatting Telegram rejects is sent again
    /// as plain text. A message that lands outside the topic asked for is deleted, and the
    /// topic is taken to be gone.
    pub(super) async fn send<A: Future<Output = bool>>(
        &self,
        client: &BotClient,
        (chat_id, topic): (i64, Option<i64>),
        text: &Text,
        patience: Patience,
        grant: Grant,
        applies: impl Fn() -> A,
    ) -> Result<Option<Sent>, Error> {
        let formatted = text.html.is_some();
        self.pauses.reach(pauses::SEND).await;
        let sent = self
            .run(patience, Some(grant), &applies, || {
                client.send(chat_id, topic, text, formatted)
            })
            .await;
        let sent = match sent {
            Err(Error::Rejected) if formatted => {
                self.run(patience, Some(grant), &applies, || {
                    client.send(chat_id, topic, text, false)
                })
                .await
            }
            sent => sent,
        };
        match sent? {
            Some(stray) if topic.is_some() && stray.topic != topic => {
                let delete = || client.delete(chat_id, stray.message_id);
                let _ = self.run(patience, None, async || true, delete).await;
                Err(Error::TopicGone)
            }
            sent => Ok(sent),
        }
    }

    /// Rewrites a sent message, with the same fallback as [`Self::send`].
    pub(super) async fn edit<A: Future<Output = bool>>(
        &self,
        client: &BotClient,
        (chat_id, message_id): (i64, i64),
        text: &Text,
        patience: Patience,
        grant: Grant,
        applies: impl Fn() -> A,
    ) -> Result<Option<()>, Error> {
        let formatted = text.html.is_some();
        let edited = self
            .run(patience, Some(grant), &applies, || {
                client.edit(chat_id, message_id, text, formatted)
            })
            .await;
        match edited {
            Err(Error::Rejected) if formatted => {
                self.run(patience, Some(grant), &applies, || {
                    client.edit(chat_id, message_id, text, false)
                })
                .await
            }
            Err(Error::NotModified) => Ok(Some(())),
            edited => edited,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::{Json, Router, extract::State, routing::post};
    use serde_json::{Value, json};

    use super::{super::client::Api, Outbox, Patience, Text};

    type Payloads = Arc<Mutex<Vec<Value>>>;

    struct HeldDns {
        reached: tokio::sync::Notify,
        release: Arc<tokio::sync::Notify>,
        dropped: Arc<tokio::sync::Notify>,
        address: std::net::SocketAddr,
    }

    struct LookupGuard(Arc<tokio::sync::Notify>);

    impl Drop for LookupGuard {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }

    impl reqwest::dns::Resolve for HeldDns {
        fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
            let release = self.release.clone();
            let address = self.address;
            let lookup = LookupGuard(self.dropped.clone());
            self.reached.notify_one();
            Box::pin(async move {
                let _lookup = lookup;
                release.notified().await;
                Ok(Box::new(std::iter::once(address)) as reqwest::dns::Addrs)
            })
        }
    }

    #[tokio::test]
    async fn revoked_content_never_reaches_a_cold_connection() {
        use std::{
            sync::atomic::{AtomicUsize, Ordering},
            time::Duration,
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let url = format!("http://telegram.test:{}/sendMessage", address.port());
        let seen = Arc::new(AtomicUsize::new(0));
        let router = Router::new().route(
            "/sendMessage",
            post({
                let seen = seen.clone();
                move || async move {
                    seen.fetch_add(1, Ordering::SeqCst);
                }
            }),
        );
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let dns = Arc::new(HeldDns {
            reached: Default::default(),
            release: Default::default(),
            dropped: Default::default(),
            address,
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .dns_resolver(dns.clone())
            .build()
            .unwrap();
        let gate = Arc::new(super::Gate::default());
        let outbox = Outbox::new(gate.clone(), Default::default());
        let grant = gate.grant();
        let sending = tokio::spawn(async move {
            outbox
                .run(
                    Patience::Brief,
                    Some(grant),
                    async || true,
                    || async {
                        client
                            .post(&url)
                            .body("private answer")
                            .send()
                            .await
                            .map_err(|_| super::Error::Unavailable)
                    },
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(3), dns.reached.notified())
            .await
            .unwrap();
        {
            let _change = gate.change().await;
            gate.revoke();
            tokio::time::timeout(Duration::from_secs(3), gate.cancel_revoked_sends())
                .await
                .expect("revocation does not wait for the connection");
        }
        // Observe the unresolved lookup being dropped before making the address available.
        // This rules out a detached request arriving after the assertion below.
        tokio::time::timeout(Duration::from_secs(3), dns.dropped.notified())
            .await
            .expect("the original connection attempt was cancelled");
        dns.release.notify_one();
        let result = tokio::time::timeout(Duration::from_secs(3), sending)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(seen.load(Ordering::SeqCst), 0);
        assert!(matches!(result, Ok(None)));
    }

    #[tokio::test]
    async fn an_edit_falls_back_to_plain_text_and_a_stale_one_is_dropped() {
        let payloads = Payloads::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let router = Router::new()
            .route(
                "/{bot}/editMessageText",
                post(
                    async |State(seen): State<Payloads>, Json(payload): Json<Value>| {
                        let formatted = !payload["parse_mode"].is_null();
                        seen.lock().unwrap().push(payload);
                        Json(if formatted {
                            json!({"ok": false, "error_code": 400})
                        } else {
                            json!({"ok": true, "result": true})
                        })
                    },
                ),
            )
            .with_state(payloads.clone());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = Api::new(base).bot("1:token").map_err(|_| ()).unwrap();
        let gate = Arc::new(super::Gate::default());
        let grant = gate.grant();
        let outbox = Outbox::new(gate, Default::default());
        let text = Text {
            plain: "a < b".into(),
            html: Some("a &lt; b".into()),
            buttons: Vec::new(),
        };

        let edited = outbox
            .edit(&client, (1, 2), &text, Patience::Brief, grant, async || {
                true
            })
            .await;
        assert!(matches!(edited, Ok(Some(()))));
        let stale = outbox
            .edit(&client, (1, 2), &text, Patience::Brief, grant, async || {
                false
            })
            .await;
        assert!(matches!(stale, Ok(None)));
        let texts: Vec<_> = payloads
            .lock()
            .unwrap()
            .iter()
            .map(|payload| payload["text"].clone())
            .collect();
        assert_eq!(texts, ["a &lt; b", "a < b"]);
    }
}
