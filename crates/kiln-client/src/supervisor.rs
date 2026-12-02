//! One retry owner per environment: connects, watches the session, and reconnects with jittered,
//! capped exponential backoff (`packages/client-runtime/src/connection/supervisor.ts`).

use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use kiln_protocol::server_config::ServerConfig;
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::connection::{Connection, Connector};
use crate::credentials::EnvironmentRecord;
use crate::observable::Observable;
use crate::session::RpcSession;

/// Where an environment's connection is. UIs render this directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    /// Not running (stopped).
    Offline,
    Connecting {
        attempt: u32,
    },
    /// A session is up and its first config snapshot arrived.
    Ready,
    /// Waiting to retry after a failure or a lost session.
    Backoff {
        attempt: u32,
        retry_in: Duration,
        error: String,
    },
    /// The token was refused. Nothing retries until [`Supervisor::wake`] or new credentials.
    AuthFailed {
        error: String,
    },
}

/// Retry timing. Defaults are the TS client's.
#[derive(Clone)]
pub struct BackoffPolicy {
    pub base: Duration,
    pub max: Duration,
    /// A session that lived this long counts as stable: the failure count resets.
    pub stable_after: Duration,
    /// The retry delay after a stable session ends.
    pub session_loss_delay: Duration,
    /// Source of jitter in `[0, 1]`.
    pub random: Arc<dyn Fn() -> f64 + Send + Sync>,
}

impl Default for BackoffPolicy {
    fn default() -> Self {
        BackoffPolicy {
            base: Duration::from_secs(1),
            max: Duration::from_secs(300),
            stable_after: Duration::from_secs(30),
            session_loss_delay: Duration::from_millis(250),
            random: Arc::new(rand::random::<f64>),
        }
    }
}

impl BackoffPolicy {
    /// Delay before retry number `failure_count` (0 = first retry): the ceiling doubles each time
    /// up to `max`, and the delay lands in the upper half of it.
    pub fn delay(&self, failure_count: u32) -> Duration {
        let exponent = failure_count.saturating_add(1).min(30);
        let ceiling = self
            .base
            .saturating_mul(2u32.saturating_pow(exponent))
            .min(self.max);
        let jitter = (self.random)().clamp(0.0, 1.0);
        ceiling.mul_f64(0.5 + 0.5 * jitter)
    }
}

struct Control {
    wake: Notify,
    stop: watch::Sender<bool>,
    record: watch::Sender<EnvironmentRecord>,
}

/// Handle to a running supervisor. Dropping it stops the connection.
pub struct Supervisor {
    state: Observable<ConnectionState>,
    session: watch::Receiver<Option<RpcSession>>,
    config: Observable<Option<ServerConfig>>,
    control: Arc<Control>,
    task: JoinHandle<()>,
}

impl Supervisor {
    pub fn spawn(
        record: EnvironmentRecord,
        connector: Arc<dyn Connector>,
        policy: BackoffPolicy,
    ) -> Supervisor {
        let state = Observable::new(ConnectionState::Connecting { attempt: 1 });
        let config = Observable::new(None);
        let (session_tx, session) = watch::channel(None);
        let (stop, stop_rx) = watch::channel(false);
        let (record_tx, record_rx) = watch::channel(record);
        let control = Arc::new(Control {
            wake: Notify::new(),
            stop,
            record: record_tx,
        });
        let task = tokio::spawn(run(Run {
            connector,
            policy,
            state: state.clone(),
            config: config.clone(),
            session: session_tx,
            control: control.clone(),
            stop: stop_rx,
            record: record_rx,
        }));
        Supervisor {
            state,
            session,
            config,
            control,
            task,
        }
    }

    pub fn state(&self) -> &Observable<ConnectionState> {
        &self.state
    }

    /// The latest server config; survives reconnects.
    pub fn config(&self) -> &Observable<Option<ServerConfig>> {
        &self.config
    }

    /// The current session while the state is `Ready`; changes on every reconnect.
    pub fn session(&self) -> watch::Receiver<Option<RpcSession>> {
        self.session.clone()
    }

    /// Retries now, skipping any backoff wait and forgetting past failures. The way out of
    /// `AuthFailed` for an explicit user "retry".
    pub fn wake(&self) {
        self.control.wake.notify_one();
    }

    /// Replaces the credentials (a re-pair). Wakes an `AuthFailed` supervisor at once.
    pub fn set_record(&self, record: EnvironmentRecord) {
        self.control.record.send_replace(record);
    }

    /// Stops reconnecting and closes the session.
    pub fn stop(&self) {
        self.control.stop.send_replace(true);
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        // Aborting the task alone would leave the socket (and its config stream) open.
        if let Some(session) = self.session.borrow().as_ref() {
            session.close();
        }
        self.task.abort();
    }
}

struct Run {
    connector: Arc<dyn Connector>,
    policy: BackoffPolicy,
    state: Observable<ConnectionState>,
    config: Observable<Option<ServerConfig>>,
    session: watch::Sender<Option<RpcSession>>,
    control: Arc<Control>,
    stop: watch::Receiver<bool>,
    record: watch::Receiver<EnvironmentRecord>,
}

enum Wait {
    Elapsed,
    Woken,
    Stopped,
}

impl Run {
    fn publish(&self, state: ConnectionState) {
        self.state.update(|current| {
            let changed = *current != state;
            *current = state;
            (changed, ())
        });
    }

    /// Resolves once [`Supervisor::stop`] was called. Owns its receiver so it can be raced
    /// against futures that borrow `self`.
    fn stopped(&self) -> impl std::future::Future<Output = ()> + use<> {
        let mut stop = self.stop.clone();
        async move {
            let _ = stop.wait_for(|stop| *stop).await;
        }
    }

    /// Sleeps for `delay`, or until woken or stopped.
    async fn sleep(&self, delay: Duration) -> Wait {
        tokio::select! {
            _ = tokio::time::sleep(delay) => Wait::Elapsed,
            _ = self.control.wake.notified() => Wait::Woken,
            _ = self.stopped() => Wait::Stopped,
        }
    }
}

async fn run(mut run: Run) {
    let mut failures: u32 = 0;
    loop {
        run.publish(ConnectionState::Connecting {
            attempt: failures + 1,
        });
        let record = run.record.borrow_and_update().clone();
        let connector = run.connector.clone();
        let config = run.config.clone();
        let attempt = tokio::select! {
            result = connector.connect(&record, &config) => result,
            _ = run.stopped() => break,
        };
        let (error, delay) = match attempt {
            Ok(connection) => match serve_connection(&run, connection).await {
                Served::Stopped => break,
                Served::Lost { lived } if lived >= run.policy.stable_after => {
                    failures = 0;
                    ("connection lost".to_owned(), run.policy.session_loss_delay)
                }
                Served::Lost { .. } => {
                    failures += 1;
                    ("connection lost".to_owned(), run.policy.delay(failures - 1))
                }
            },
            Err(error) if error.is_auth() => {
                run.publish(ConnectionState::AuthFailed {
                    error: error.to_string(),
                });
                failures = 0;
                // A wake sent before this failure is stale: it must not skip the wait.
                let _ = run.control.wake.notified().now_or_never();
                // Only new credentials or an explicit retry can help.
                let mut record_changed = run.record.clone();
                tokio::select! {
                    _ = run.control.wake.notified() => {}
                    changed = record_changed.changed() => if changed.is_err() { break },
                    _ = run.stopped() => break,
                }
                continue;
            }
            Err(error) => {
                failures += 1;
                (error.to_string(), run.policy.delay(failures - 1))
            }
        };
        run.publish(ConnectionState::Backoff {
            attempt: failures + 1,
            retry_in: delay,
            error,
        });
        match run.sleep(delay).await {
            Wait::Elapsed => {}
            Wait::Woken => failures = 0,
            Wait::Stopped => break,
        }
    }
    run.session.send_replace(None);
    run.publish(ConnectionState::Offline);
}

enum Served {
    Lost { lived: Duration },
    Stopped,
}

async fn serve_connection(run: &Run, connection: Connection) -> Served {
    let started = Instant::now();
    run.session.send_replace(Some(connection.session.clone()));
    run.publish(ConnectionState::Ready);
    let outcome = tokio::select! {
        reason = connection.session.closed() => {
            tracing::info!(%reason, "session ended");
            Served::Lost { lived: started.elapsed() }
        }
        _ = run.stopped() => {
            connection.session.close();
            Served::Stopped
        }
    };
    run.session.send_replace(None);
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use serde_json::json;
    use tokio::sync::mpsc;

    use crate::connection::ConnectError;
    use crate::session::{SessionConfig, SocketIo};

    /// Hands out scripted outcomes. `Ok` yields a session on a fake socket that stays silent but
    /// open (the peer ends are parked here so the socket does not close).
    struct FakeConnector {
        script: Mutex<VecDeque<Result<(), ConnectError>>>,
        attempts: Mutex<u32>,
        parked: Mutex<Vec<(mpsc::Sender<String>, mpsc::Receiver<String>)>>,
    }

    impl FakeConnector {
        fn new(script: Vec<Result<(), ConnectError>>) -> Arc<Self> {
            Arc::new(FakeConnector {
                script: Mutex::new(script.into()),
                attempts: Mutex::new(0),
                parked: Mutex::new(Vec::new()),
            })
        }

        fn attempts(&self) -> u32 {
            *self.attempts.lock().unwrap()
        }
    }

    fn descriptor() -> kiln_protocol::server_config::ExecutionEnvironmentDescriptor {
        serde_json::from_value(json!({
            "environmentId": "env-1", "label": "fake",
            "platform": {"os": "linux", "arch": "x64"}, "serverVersion": "0",
            "orchestrationProtocolVersion": 2,
            "capabilities": {"repositoryIdentity": false}
        }))
        .unwrap()
    }

    #[async_trait]
    impl Connector for FakeConnector {
        async fn connect(
            &self,
            _record: &EnvironmentRecord,
            _config: &Observable<Option<ServerConfig>>,
        ) -> Result<Connection, ConnectError> {
            *self.attempts.lock().unwrap() += 1;
            let next = self.script.lock().unwrap().pop_front();
            match next {
                Some(Ok(())) => {
                    let (to_client, incoming) = mpsc::channel(1);
                    let (outgoing, sent) = mpsc::channel(1024);
                    self.parked.lock().unwrap().push((to_client, sent));
                    let session = RpcSession::start(
                        SocketIo { incoming, outgoing },
                        SessionConfig {
                            // The fake peer never speaks; only the supervisor decides when it ends.
                            ping_timeout: Duration::from_secs(1_000_000),
                            ..SessionConfig::default()
                        },
                    );
                    Ok(Connection {
                        session,
                        environment: descriptor(),
                    })
                }
                Some(Err(error)) => Err(error),
                None => std::future::pending().await,
            }
        }
    }

    fn record() -> EnvironmentRecord {
        EnvironmentRecord {
            environment_id: "env-1".into(),
            label: "fake".into(),
            base_url: "http://x/".into(),
            token: "t".into(),
        }
    }

    fn policy() -> BackoffPolicy {
        BackoffPolicy {
            random: Arc::new(|| 1.0),
            ..BackoffPolicy::default()
        }
    }

    fn net() -> ConnectError {
        ConnectError::Network("down".into())
    }

    async fn settle() {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }

    #[test]
    fn delay_doubles_to_the_cap_and_jitters_in_the_upper_half() {
        let at = |random: f64| BackoffPolicy {
            random: Arc::new(move || random),
            ..BackoffPolicy::default()
        };
        // TS: ceiling = min(300 s, 1 s * 2^(n+1)); delay = ceiling/2 + ceiling/2 * random.
        assert_eq!(at(0.0).delay(0), Duration::from_secs(1));
        assert_eq!(at(1.0).delay(0), Duration::from_secs(2));
        assert_eq!(at(1.0).delay(1), Duration::from_secs(4));
        assert_eq!(at(1.0).delay(4), Duration::from_secs(32));
        assert_eq!(at(1.0).delay(20), Duration::from_secs(300));
        assert_eq!(at(0.0).delay(20), Duration::from_secs(150));
        assert_eq!(at(1.0).delay(u32::MAX), Duration::from_secs(300));
    }

    #[tokio::test(start_paused = true)]
    async fn failures_back_off_exponentially_and_a_later_connect_goes_ready() {
        let connector = FakeConnector::new(vec![Err(net()), Err(net()), Err(net()), Ok(())]);
        let supervisor = Supervisor::spawn(record(), connector.clone(), policy());
        settle().await;
        let backoff = |attempt, secs| ConnectionState::Backoff {
            attempt,
            retry_in: Duration::from_secs(secs),
            error: net().to_string(),
        };
        assert_eq!(supervisor.state().get(), backoff(2, 2));
        tokio::time::sleep(Duration::from_secs(2)).await;
        settle().await;
        assert_eq!(supervisor.state().get(), backoff(3, 4));
        tokio::time::sleep(Duration::from_secs(4)).await;
        settle().await;
        assert_eq!(supervisor.state().get(), backoff(4, 8));
        tokio::time::sleep(Duration::from_secs(8)).await;
        settle().await;
        assert_eq!(supervisor.state().get(), ConnectionState::Ready);
        assert!(supervisor.session().borrow().is_some());
        assert_eq!(connector.attempts(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn auth_failure_waits_for_an_explicit_wakeup() {
        let connector = FakeConnector::new(vec![Err(ConnectError::Auth("revoked".into())), Ok(())]);
        let supervisor = Supervisor::spawn(record(), connector.clone(), policy());
        settle().await;
        assert!(matches!(
            supervisor.state().get(),
            ConnectionState::AuthFailed { .. }
        ));
        // Hours pass; nothing retries.
        tokio::time::sleep(Duration::from_secs(36_000)).await;
        settle().await;
        assert_eq!(connector.attempts(), 1);
        supervisor.wake();
        settle().await;
        assert_eq!(supervisor.state().get(), ConnectionState::Ready);
        assert_eq!(connector.attempts(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn new_credentials_end_an_auth_failure() {
        let connector = FakeConnector::new(vec![Err(ConnectError::Auth("revoked".into())), Ok(())]);
        let supervisor = Supervisor::spawn(record(), connector.clone(), policy());
        settle().await;
        let mut fresh = record();
        fresh.token = "new".into();
        supervisor.set_record(fresh);
        settle().await;
        assert_eq!(supervisor.state().get(), ConnectionState::Ready);
    }

    #[tokio::test(start_paused = true)]
    async fn wake_cuts_a_backoff_short_and_forgets_failures() {
        let connector = FakeConnector::new(vec![Err(net()), Err(net()), Err(net()), Ok(())]);
        let supervisor = Supervisor::spawn(record(), connector.clone(), policy());
        settle().await;
        supervisor.wake();
        settle().await;
        // Each wake forgives the failures so far, so the backoff does not grow.
        assert!(matches!(
            supervisor.state().get(),
            ConnectionState::Backoff { attempt: 2, .. }
        ));
        supervisor.wake();
        settle().await;
        assert!(matches!(
            supervisor.state().get(),
            ConnectionState::Backoff { attempt: 2, .. }
        ));
        supervisor.wake();
        settle().await;
        assert_eq!(supervisor.state().get(), ConnectionState::Ready);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stable_session_resets_backoff_but_a_flapping_one_does_not() {
        let connector = FakeConnector::new(vec![Ok(()), Ok(()), Ok(())]);
        let supervisor = Supervisor::spawn(record(), connector.clone(), policy());
        settle().await;
        let session = supervisor.session().borrow().clone().unwrap();
        // The first session dies after 5 s: a failure, so a 2 s backoff before the next attempt.
        tokio::time::sleep(Duration::from_secs(5)).await;
        session.close();
        settle().await;
        assert!(matches!(
            supervisor.state().get(),
            ConnectionState::Backoff { retry_in, .. } if retry_in == Duration::from_secs(2)
        ));
        tokio::time::sleep(Duration::from_secs(2)).await;
        settle().await;
        assert_eq!(supervisor.state().get(), ConnectionState::Ready);
        // The second lives past the stable threshold: the next retry is the quick session-loss one.
        let session = supervisor.session().borrow().clone().unwrap();
        tokio::time::sleep(Duration::from_secs(31)).await;
        session.close();
        settle().await;
        assert!(matches!(
            supervisor.state().get(),
            ConnectionState::Backoff { retry_in, .. } if retry_in == Duration::from_millis(250)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn stop_goes_offline_and_closes_the_session() {
        let connector = FakeConnector::new(vec![Ok(())]);
        let supervisor = Supervisor::spawn(record(), connector, policy());
        settle().await;
        let session = supervisor.session().borrow().clone().unwrap();
        supervisor.stop();
        settle().await;
        assert_eq!(supervisor.state().get(), ConnectionState::Offline);
        assert!(session.is_closed());
        assert!(supervisor.session().borrow().is_none());
    }
}
