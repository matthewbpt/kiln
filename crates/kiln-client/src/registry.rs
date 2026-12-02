//! All environments this client talks to (the embedded local server and remote ones), keyed by
//! environment id.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::connection::Connector;
use crate::credentials::{CredentialStore, EnvironmentRecord};
use crate::environment::EnvironmentClient;
use crate::observable::Observable;
use crate::pairing::{ClientIdentity, PairingError, PairingTarget, pair};
use crate::supervisor::BackoffPolicy;

#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    #[error(transparent)]
    Pairing(#[from] PairingError),
    #[error("credential store: {0}")]
    Store(#[from] std::io::Error),
}

pub struct EnvironmentRegistry {
    store: Arc<dyn CredentialStore>,
    connector: Arc<dyn Connector>,
    policy: BackoffPolicy,
    http: reqwest::Client,
    environments: Observable<BTreeMap<String, Arc<EnvironmentClient>>>,
}

impl EnvironmentRegistry {
    pub fn new(
        store: Arc<dyn CredentialStore>,
        connector: Arc<dyn Connector>,
        policy: BackoffPolicy,
    ) -> Self {
        EnvironmentRegistry {
            store,
            connector,
            policy,
            http: reqwest::Client::new(),
            environments: Observable::new(BTreeMap::new()),
        }
    }

    /// Starts a client for every stored record.
    pub fn load(&self) -> std::io::Result<()> {
        for record in self.store.list()? {
            self.start(record);
        }
        Ok(())
    }

    /// The set of environments; subscribe to hear about additions and removals.
    pub fn environments(&self) -> &Observable<BTreeMap<String, Arc<EnvironmentClient>>> {
        &self.environments
    }

    pub fn get(&self, environment_id: &str) -> Option<Arc<EnvironmentClient>> {
        self.environments.read().get(environment_id).cloned()
    }

    /// Persists `record` and connects to it. A known environment keeps its client and gets the
    /// new credentials (and a wake-up), so its projections survive a re-pair.
    pub fn add(&self, record: EnvironmentRecord) -> Result<Arc<EnvironmentClient>, RegistryError> {
        self.store.put(&record)?;
        if let Some(existing) = self.get(&record.environment_id) {
            existing.set_record(record);
            existing.wake();
            return Ok(existing);
        }
        Ok(self.start(record))
    }

    /// Pairs with a server (link or host + code), stores the credentials and connects.
    pub async fn pair(
        &self,
        target: &PairingTarget,
        identity: &ClientIdentity,
    ) -> Result<Arc<EnvironmentClient>, RegistryError> {
        let record = pair(&self.http, target, identity).await?;
        self.add(record)
    }

    /// Whether the server still accepts `record`'s token (`GET /api/auth/session`): `false` for a
    /// revoked or expired session, and when the server cannot be reached.
    pub async fn session_is_live(&self, record: &EnvironmentRecord) -> bool {
        let url = format!(
            "{}api/auth/session",
            crate::http::base_url(&record.base_url)
        );
        let Ok(response) = self
            .http
            .get(url)
            .bearer_auth(&record.token)
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
        else {
            return false;
        };
        let Ok(body) = response.json::<serde_json::Value>().await else {
            return false;
        };
        body.get("authenticated")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
    }

    /// Changes an environment's display label (persisted; the connection is untouched).
    pub fn rename(&self, environment_id: &str, label: &str) -> Result<(), RegistryError> {
        let Some(client) = self.get(environment_id) else {
            return Ok(());
        };
        let mut record = client.record();
        record.label = label.to_owned();
        self.store.put(&record)?;
        client.set_record(record);
        Ok(())
    }

    /// Disconnects and forgets an environment, including its stored credentials.
    pub fn remove(&self, environment_id: &str) -> Result<(), RegistryError> {
        self.store.remove(environment_id)?;
        let removed = self.environments.update(|map| {
            let removed = map.remove(environment_id);
            (removed.is_some(), removed)
        });
        if let Some(client) = removed {
            client.stop();
        }
        Ok(())
    }

    fn start(&self, record: EnvironmentRecord) -> Arc<EnvironmentClient> {
        let client = Arc::new(EnvironmentClient::start(
            record.clone(),
            self.connector.clone(),
            self.policy.clone(),
        ));
        self.environments.update(|map| {
            map.insert(record.environment_id, client.clone());
            (true, ())
        });
        client
    }
}
