//! `server.getUsageSummary` and `server.refreshUsageRates`: what the agents' own transcripts say
//! about token use, by day (or hour), provider and model (T3's `UsageService`; the wire shape is
//! `fixtures/ws/oracle/usage.json`, captured from a real server).
//!
//! Reads Claude, Codex, Antigravity and Vibe session history.
//! Costs come from LiteLLM's price list ([`pricing`]): a model it does not list is `unpriced`.

// Counts come from files on disk: they saturate rather than panic or wrap (USE2 eval: unchecked
// counter arithmetic was the most common defect the judge found).
#![deny(clippy::arithmetic_side_effects)]

mod antigravity;
mod codex;
mod pricing;
mod transcripts;
mod vibe;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use chrono_tz::Tz;
use kiln_protocol::auth::AuthScope;
use kiln_protocol::usage::{
    USAGE_CONTRACT_VERSION, UsageBucket, UsageCategoryCost, UsageCostSource, UsagePricing,
    UsageProviderKind, UsageResolution, UsageSource, UsageSourceFingerprint, UsageSourceStatus,
    UsageSummary, UsageSummaryInput, UsageTokenTotals,
};
use serde_json::{Value, json};

pub use pricing::{LiteLlm, PriceSource, StaticPrices};
use pricing::{PriceBook, RateTable};
use transcripts::{Record, instant};

use crate::rpc::{Registry, RpcError};

/// The default paths for each provider history reader and the absent T3 sources.
#[derive(Clone, Debug)]
pub struct Roots {
    pub claude: PathBuf,
    pub codex: PathBuf,
    pub grok: PathBuf,
    pub pi: PathBuf,
    pub opencode: PathBuf,
    pub antigravity: PathBuf,
    pub vibe: PathBuf,
}

impl Roots {
    /// The providers' own defaults under `home`.
    pub fn within(home: &Path) -> Self {
        Self {
            claude: home.join(".claude/projects"),
            codex: home.join(".codex/sessions"),
            grok: home.join(".grok/sessions"),
            pi: home.join(".pi/agent/sessions"),
            opencode: home.join(".local/share/opencode"),
            antigravity: home.join(".gemini/antigravity/conversations"),
            vibe: home.join(".vibe/logs/session/unified"),
        }
    }

    /// [`Self::within`], moved by the variables the providers honour.
    pub fn of_home(home: &Path) -> Self {
        let moved = |variable: &str| {
            std::env::var_os(variable)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let mut roots = Self::within(home);
        if let Some(dir) = moved("CLAUDE_CONFIG_DIR") {
            roots.claude = dir.join("projects");
        }
        if let Some(dir) = moved("CODEX_HOME") {
            roots.codex = dir.join("sessions");
        }
        if let Some(dir) = moved("GROK_HOME") {
            roots.grok = dir.join("sessions");
        }
        if let Some(dir) = moved("PI_CODING_AGENT_DIR") {
            roots.pi = dir.join("sessions");
        }
        if let Some(dir) = moved("XDG_DATA_HOME") {
            roots.opencode = dir.join("opencode");
        }
        if let Some(dir) = moved("VIBE_HOME") {
            roots.vibe = dir.join(vibe::JOURNAL_ROOT);
        }
        roots
    }
}

/// `UsageReadError`.
struct UsageError {
    reason: &'static str,
    detail: String,
}

impl UsageError {
    fn invalid(detail: impl Into<String>) -> Self {
        Self {
            reason: "invalidWindow",
            detail: detail.into(),
        }
    }

    fn rpc(self) -> RpcError {
        RpcError::Fail(
            json!({"_tag": "UsageReadError", "reason": self.reason, "detail": self.detail}),
        )
    }
}

const HOUR_MS: i64 = 60 * 60 * 1000;

/// The days or instants asked for.
#[derive(Clone, Copy)]
struct Window {
    since_day: NaiveDate,
    until_day: NaiveDate,
    zone: Tz,
    hourly: Option<(DateTime<Utc>, DateTime<Utc>)>,
}

impl Window {
    fn parse(input: &UsageSummaryInput) -> Result<Self, UsageError> {
        let day = |text: &str, name: &str| {
            NaiveDate::parse_from_str(text, "%Y-%m-%d").map_err(|_| {
                UsageError::invalid(format!("{name} '{text}' is not a YYYY-MM-DD day"))
            })
        };
        let since_day = day(&input.since_day, "sinceDay")?;
        let until_day = day(&input.until_day, "untilDay")?;
        if since_day > until_day {
            return Err(UsageError::invalid(format!(
                "sinceDay '{}' is after untilDay '{}'",
                input.since_day, input.until_day
            )));
        }
        let zone: Tz = input
            .time_zone
            .parse()
            .map_err(|_| UsageError::invalid(format!("Unknown time zone '{}'", input.time_zone)))?;
        let at = |text: &Option<String>| text.as_deref().and_then(|t| instant(&json!(t)));
        let hourly = if input.resolution == Some(UsageResolution::Hour) {
            let (Some(since), Some(until)) = (at(&input.since_time), at(&input.until_time)) else {
                return Err(UsageError::invalid(
                    "Hourly usage requires valid sinceTime and untilTime instants",
                ));
            };
            let length = until.signed_duration_since(since).num_milliseconds();
            if length <= 0 || length > 24 * HOUR_MS {
                return Err(UsageError::invalid(
                    "Hourly usage window must be greater than zero and at most 24 hours",
                ));
            }
            Some((since, until))
        } else {
            None
        };
        Ok(Self {
            since_day,
            until_day,
            zone,
            hourly,
        })
    }

    fn holds(&self, at: DateTime<Utc>) -> bool {
        match self.hourly {
            Some((since, until)) => at >= since && at < until,
            None => {
                let day = at.with_timezone(&self.zone).date_naive();
                day >= self.since_day && day <= self.until_day
            }
        }
    }

    /// Files untouched since well before the window cannot hold its records.
    fn oldest_file(&self) -> SystemTime {
        let start = self.hourly.map_or_else(
            || {
                self.since_day
                    .and_hms_opt(0, 0, 0)
                    .map_or(DateTime::<Utc>::MIN_UTC, |t| t.and_utc())
            },
            |(since, _)| since,
        );
        SystemTime::from(start)
            .checked_sub(Duration::from_secs(36 * 60 * 60))
            .unwrap_or(SystemTime::UNIX_EPOCH)
    }

    /// The hour a record falls in, counted from `sinceTime`.
    fn hour_start(&self, at: DateTime<Utc>) -> Option<String> {
        let (since, _) = self.hourly?;
        let hours = at
            .signed_duration_since(since)
            .num_milliseconds()
            .div_euclid(HOUR_MS);
        let start = since.checked_add_signed(chrono::Duration::milliseconds(
            hours.saturating_mul(HOUR_MS),
        ))?;
        Some(start.to_rfc3339_opts(SecondsFormat::Millis, true))
    }
}

#[derive(Default)]
struct Bucket {
    totals: UsageTokenTotals,
    records: u64,
    unpriced_records: u64,
    unpriced_tokens: u64,
    cost: Option<UsageCategoryCost>,
    savings: f64,
    sessions: HashSet<String>,
}

impl Bucket {
    fn add(&mut self, record: &Record, rates: &RateTable, provider: UsageProviderKind) {
        let (total, add) = (&mut self.totals, &record.totals);
        total.uncached_input_tokens = total
            .uncached_input_tokens
            .saturating_add(add.uncached_input_tokens);
        total.cached_input_tokens = total
            .cached_input_tokens
            .saturating_add(add.cached_input_tokens);
        total.cache_creation_tokens = total
            .cache_creation_tokens
            .saturating_add(add.cache_creation_tokens);
        total.output_tokens = total.output_tokens.saturating_add(add.output_tokens);
        total.reasoning_tokens = total.reasoning_tokens.saturating_add(add.reasoning_tokens);
        self.records = self.records.saturating_add(1);
        if !record.session.is_empty() {
            self.sessions.insert(record.session.clone());
        }
        let rate_model = if provider == UsageProviderKind::Antigravity {
            antigravity::rate_model(&record.model)
        } else {
            &record.model
        };
        match rates.price(rate_model, &record.totals, record.cache_write_1h) {
            Some((cost, savings)) => {
                let sum = self.cost.get_or_insert_default();
                sum.input += cost.input;
                sum.cache_read += cost.cache_read;
                sum.cache_write += cost.cache_write;
                sum.output += cost.output;
                self.savings += savings;
            }
            None => {
                self.unpriced_records = self.unpriced_records.saturating_add(1);
                self.unpriced_tokens = self.unpriced_tokens.saturating_add(add.processed());
            }
        }
    }
}

fn files_under(root: &Path, extension: &str, since: SystemTime) -> (Vec<PathBuf>, u64) {
    let mut found = Vec::new();
    let mut unread = 0_u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) => {
                // A folder that is not there holds nothing to miss.
                unread =
                    unread.saturating_add(u64::from(error.kind() != std::io::ErrorKind::NotFound));
                continue;
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => stack.push(path),
                Ok(_) if path.extension().is_some_and(|e| e == extension) => {
                    let fresh = entry
                        .metadata()
                        .and_then(|m| m.modified())
                        .map(|m| m >= since)
                        .unwrap_or(true);
                    if fresh {
                        found.push(path);
                    }
                }
                _ => {}
            }
        }
    }
    found.sort();
    (found, unread)
}

fn round6(x: f64) -> f64 {
    (x * 1e6).round() / 1e6
}

/// `device:inode` of a folder, or empty when it cannot be statted.
fn volume_id(dir: &Path) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if let Ok(metadata) = std::fs::metadata(dir) {
            return format!("{}:{}", metadata.dev(), metadata.ino());
        }
    }
    String::new()
}

fn os_hostname() -> String {
    let mut buffer = [0u8; 256];
    #[cfg(unix)]
    // SAFETY: the buffer is writable for the length passed.
    if unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } == 0 {
        let end = buffer.iter().position(|&b| b == 0).unwrap_or(buffer.len());
        let name = String::from_utf8_lossy(&buffer[..end]).trim().to_owned();
        if !name.is_empty() {
            return name;
        }
    }
    "localhost".into()
}

/// The host id of this home: the host name when first asked, kept so that a renamed machine does
/// not count its transcripts twice.
fn host_id(home: &Path) -> String {
    let path = home.join("usage-host-id");
    let kept = || {
        std::fs::read_to_string(&path)
            .ok()
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty())
    };
    kept().unwrap_or_else(|| {
        let name = os_hostname();
        if let Err(error) = std::fs::write(&path, format!("{name}\n")) {
            tracing::warn!(%error, "could not keep the usage host id");
        }
        name
    })
}

/// Resolve all aliases, including copies that bridge two previously unrelated IDs.
fn deduplicate(histories: &mut [(UsageSource, u64, Vec<Record>)]) -> Vec<Vec<Record>> {
    fn owner(parents: &mut [usize], mut index: usize) -> usize {
        while parents[index] != index {
            parents[index] = parents[parents[index]];
            index = parents[index];
        }
        index
    }

    let mut identities = HashMap::new();
    let mut groups: Vec<Option<(usize, Record)>> = Vec::new();
    let mut parents = Vec::new();
    for (source_index, (source, _, records)) in histories.iter_mut().enumerate() {
        for record in records.drain(..) {
            let index = groups.len();
            parents.push(index);
            let mut first = index;
            for key in record.dedupe_key.iter().chain(&record.aliases) {
                if let Some(copy) =
                    identities.insert((source.fingerprint.provider, key.clone()), index)
                {
                    let previous = owner(&mut parents, copy);
                    if previous == first {
                        continue;
                    }
                    let (earlier, later) = (first.min(previous), first.max(previous));
                    parents[later] = earlier;
                    if later < index
                        && let Some((_, copy)) = groups[later].take()
                        && let Some((_, target)) = &mut groups[earlier]
                    {
                        target.absorb(&copy);
                    }
                    first = earlier;
                }
            }
            if first == index {
                groups.push(Some((source_index, record)));
            } else {
                if let Some((_, target)) = &mut groups[first] {
                    target.absorb(&record);
                }
                groups.push(None);
            }
        }
    }
    let mut unique = vec![Vec::new(); histories.len()];
    for (source, record) in groups.into_iter().flatten() {
        unique[source].push(record);
    }
    unique
}

fn canonical_model_filter(filter: Option<Value>) -> Option<Value> {
    let filter = filter?;
    let mut result = serde_json::Map::new();
    for key in ["include", "exclude"] {
        let Some(selectors) = filter[key].as_array() else {
            continue;
        };
        let selectors: BTreeMap<_, _> = selectors
            .iter()
            .filter_map(|selector| {
                let model = selector["model"].as_str()?.trim();
                let provider = selector["provider"].as_str().map(str::trim);
                let order = json!([provider, model]).to_string();
                let value = match provider {
                    Some(provider) => json!({"provider":provider,"model":model}),
                    None => json!({"model":model}),
                };
                Some((order, value))
            })
            .collect();
        if key == "include" || !selectors.is_empty() {
            result.insert(key.into(), Value::Array(selectors.into_values().collect()));
        }
    }
    (!result.is_empty()).then_some(Value::Object(result))
}

fn matches_model(filter: Option<&Value>, provider: UsageProviderKind, model: &str) -> bool {
    let Some(filter) = filter else {
        return true;
    };
    let matches = |selector: &Value| {
        selector["model"].as_str().map(str::trim) == Some(model.trim())
            && selector["provider"]
                .as_str()
                .is_none_or(|value| value.trim() == provider.as_str())
    };
    filter["include"]
        .as_array()
        .is_none_or(|include| include.iter().any(matches))
        && !filter["exclude"]
            .as_array()
            .is_some_and(|exclude| exclude.iter().any(matches))
}

struct UsageService {
    roots: Roots,
    home: PathBuf,
    prices: PriceBook,
    files: transcripts::Cache,
    orchestrator: crate::orchestrator::Orchestrator,
}

impl UsageService {
    fn source(
        &self,
        host: &str,
        provider: UsageProviderKind,
        dir: &Path,
        status: UsageSourceStatus,
    ) -> UsageSource {
        UsageSource {
            fingerprint: UsageSourceFingerprint {
                host_id: host.to_owned(),
                provider,
                resolved_home_path: dir.display().to_string(),
                volume_id: volume_id(dir),
                physical_source_id: None,
            },
            status,
            scanned_files: 0,
            skipped_files: 0,
            malformed_records: 0,
            distinct_sessions: 0,
            message: (status == UsageSourceStatus::Missing)
                .then(|| "No transcript directory on this environment.".into()),
            refreshing: None,
        }
    }

    fn history_roots(&self) -> Vec<(UsageProviderKind, PathBuf)> {
        use UsageProviderKind::{Antigravity, Claude, Codex, Vibe};
        let mut roots = vec![
            (Claude, self.roots.claude.clone()),
            (Codex, self.roots.codex.clone()),
        ];
        let registry = &self.orchestrator.inner.providers;
        let instances = registry.enabled_environments();
        let mut has_antigravity = false;
        for (_, driver, environment) in &instances {
            let env = |key: &str| {
                environment
                    .iter()
                    .rev()
                    .find(|(name, _)| name == key)
                    .map(|(_, value)| value.as_str())
                    .filter(|value| !value.trim().is_empty())
            };
            match driver.as_str() {
                "antigravity" => {
                    has_antigravity = true;
                    let configured = env("ANTIGRAVITY_DATA_DIR")
                        .map(str::to_owned)
                        .or_else(|| std::env::var("ANTIGRAVITY_DATA_DIR").ok());
                    let gemini_home = env("GEMINI_HOME")
                        .map(str::to_owned)
                        .or_else(|| std::env::var("GEMINI_HOME").ok());
                    roots.extend(
                        antigravity::roots(
                            &self.roots.antigravity,
                            configured.as_deref(),
                            gemini_home.as_deref(),
                            env("HOME"),
                        )
                        .into_iter()
                        .map(|root| (Antigravity, root)),
                    );
                }
                "vibe" => {
                    let root = env("VIBE_HOME")
                        .map(crate::provider_settings::expand_home)
                        .map(PathBuf::from)
                        .map(|home| home.join(vibe::JOURNAL_ROOT))
                        .or_else(|| {
                            env("HOME")
                                .filter(|_| std::env::var_os("VIBE_HOME").is_none())
                                .map(|home| Path::new(home).join(".vibe").join(vibe::JOURNAL_ROOT))
                        })
                        .unwrap_or_else(|| self.roots.vibe.clone());
                    roots.push((Vibe, root));
                }
                _ => {}
            }
        }
        if has_antigravity {
            use sha2::{Digest as _, Sha256};
            let profiles = self.home.join("providers/antigravity");
            let disabled: HashSet<_> = registry
                .disabled_instance_ids("antigravity")
                .into_iter()
                .map(|id| format!("{:x}", Sha256::digest(id.as_bytes())))
                .collect();
            let mut managed: Vec<_> = std::fs::read_dir(profiles)
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .filter(|entry| !disabled.contains(entry.file_name().to_string_lossy().as_ref()))
                .map(|entry| entry.path().join("antigravity-acp"))
                .filter(|path| path.is_dir())
                .collect();
            managed.sort();
            roots.extend(managed.into_iter().map(|root| {
                let nested = root.join("conversations");
                (Antigravity, if nested.is_dir() { nested } else { root })
            }));
        }

        roots
    }

    fn scan(
        &self,
        input: UsageSummaryInput,
        window: Window,
        rates: &RateTable,
        pricing: UsagePricing,
    ) -> UsageSummary {
        let started = std::time::Instant::now();
        let host = host_id(&self.home);
        let model_filter = canonical_model_filter(input.model_filter);
        let mut buckets = BTreeMap::new();
        let mut sources = Vec::new();
        let mut seen_paths = HashSet::new();
        let mut histories = Vec::new();
        let mut antigravity_models = antigravity::ModelNames::default();
        for (provider, root) in self.history_roots() {
            let dir = std::fs::canonicalize(&root).unwrap_or(root);
            if !seen_paths.insert((provider, dir.clone())) {
                continue;
            }
            let status = if dir.is_dir() {
                UsageSourceStatus::Ok
            } else {
                UsageSourceStatus::Missing
            };
            let mut source = self.source(&host, provider, &dir, status);
            let mut records = Vec::new();
            let (paths, mut unread) = match provider {
                UsageProviderKind::Antigravity => files_under(&dir, "db", SystemTime::UNIX_EPOCH),
                UsageProviderKind::Vibe => vibe::sessions(&dir),
                _ => files_under(&dir, "jsonl", window.oldest_file()),
            };
            for path in paths {
                let transcript = match provider {
                    UsageProviderKind::Vibe => vibe::read(&path).map(Arc::new),
                    _ => self.files.read(&path, provider),
                };
                let Some(transcript) = transcript else {
                    source.skipped_files = source.skipped_files.saturating_add(1);
                    unread = unread.saturating_add(1);
                    continue;
                };
                source.scanned_files = source.scanned_files.saturating_add(1);
                source.malformed_records = source
                    .malformed_records
                    .saturating_add(transcript.malformed);
                antigravity_models.absorb(&transcript.antigravity_models);
                records.extend(transcript.records.iter().cloned());
            }
            histories.push((source, unread, records));
        }
        for (_, _, records) in histories
            .iter_mut()
            .filter(|(source, _, _)| source.fingerprint.provider == UsageProviderKind::Antigravity)
        {
            for record in records {
                antigravity_models.resolve(record);
            }
        }
        let unique = deduplicate(&mut histories);
        for ((mut source, unread, _), records) in histories.into_iter().zip(unique) {
            let provider = source.fingerprint.provider;
            let mut sessions = HashSet::new();
            for record in records.iter().filter(|r| window.holds(r.at)) {
                if !matches_model(model_filter.as_ref(), provider, &record.model) {
                    continue;
                }
                if !record.session.is_empty() {
                    sessions.insert(record.session.as_str());
                }
                let day = record.at.with_timezone(&window.zone).format("%Y-%m-%d");
                let key = (
                    day.to_string(),
                    window.hour_start(record.at),
                    provider,
                    record.model.clone(),
                    source.fingerprint.resolved_home_path.clone(),
                );
                buckets
                    .entry(key)
                    .or_insert_with(Bucket::default)
                    .add(record, rates, provider);
            }
            source.distinct_sessions = sessions.len() as u64;
            // As T3 does: a folder with skipped records is only partly read.
            if source.malformed_records > 0 {
                source.status = UsageSourceStatus::Partial;
                source.message = Some(format!(
                    "{} malformed or inconsistent usage record(s) were skipped; usage may be incomplete.",
                    source.malformed_records
                ));
            }
            if unread > 0 {
                source.status = UsageSourceStatus::Partial;
                source.message = Some(format!(
                    "{unread} transcript path(s) could not be read; usage may be incomplete."
                ));
            }
            sources.push(source);
        }
        if !sources
            .iter()
            .any(|source| source.fingerprint.provider == UsageProviderKind::Antigravity)
        {
            sources.push(self.source(
                &host,
                UsageProviderKind::Antigravity,
                &self.roots.antigravity,
                UsageSourceStatus::Missing,
            ));
        }
        // The providers T3 reads that this server does not: listed, as T3 lists absent ones.
        for (provider, dir) in [
            (UsageProviderKind::Grok, &self.roots.grok),
            (UsageProviderKind::Pi, &self.roots.pi),
            (UsageProviderKind::Opencode, &self.roots.opencode),
        ] {
            sources.push(self.source(&host, provider, dir, UsageSourceStatus::Missing));
        }

        let buckets = buckets
            .into_iter()
            .map(
                |((day, hour_start, provider, model, source_path), b)| UsageBucket {
                    day,
                    hour_start,
                    provider,
                    model,
                    source_path: Some(source_path),
                    totals: b.totals,
                    cost_usd: b
                        .cost
                        .map_or(0.0, |c| c.input + c.cache_read + c.cache_write + c.output),
                    cache_savings_usd: b.savings,
                    category_cost_usd: b.cost.map(|c| UsageCategoryCost {
                        input: round6(c.input),
                        cache_read: round6(c.cache_read),
                        cache_write: round6(c.cache_write),
                        output: round6(c.output),
                    }),
                    fast_cost_usd: None,
                    ultrafast_cost_usd: None,
                    speed_premium_usd: None,
                    cost_source: if b.cost.is_some() {
                        UsageCostSource::ModelPriced
                    } else {
                        UsageCostSource::Unpriced
                    },
                    records: b.records,
                    unpriced_records: b.unpriced_records,
                    unpriced_tokens: Some(b.unpriced_tokens),
                    sessions: b.sessions.len() as u64,
                },
            )
            .collect();

        UsageSummary {
            contract_version: USAGE_CONTRACT_VERSION,
            read_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            time_zone: input.time_zone,
            since_day: input.since_day,
            until_day: input.until_day,
            buckets,
            sources,
            pricing,
            scan_duration_ms: started.elapsed().as_millis() as u64,
            model_filter,
            access_requests: Vec::new(),
        }
    }
}

pub(crate) fn register(
    registry: &mut Registry,
    home: PathBuf,
    roots: Roots,
    prices: Arc<dyn PriceSource>,
    orchestrator: crate::orchestrator::Orchestrator,
) {
    let service = Arc::new(UsageService {
        roots,
        prices: PriceBook::new(prices, &home),
        home,
        files: transcripts::Cache::default(),
        orchestrator,
    });
    let summaries = service.clone();
    registry.register_unary(
        "server.getUsageSummary",
        AuthScope::DiagnosticsRead,
        move |_, input: UsageSummaryInput| {
            let service = summaries.clone();
            async move {
                let window = Window::parse(&input).map_err(UsageError::rpc)?;
                let (rates, pricing) = service.prices.current(false).await;
                tokio::task::spawn_blocking(move || service.scan(input, window, &rates, pricing))
                    .await
                    .map_err(|e| {
                        UsageError {
                            reason: "scanFailed",
                            detail: e.to_string(),
                        }
                        .rpc()
                    })
            }
        },
    );
    registry.register_unary(
        "server.refreshUsageRates",
        AuthScope::DiagnosticsRead,
        move |_, _: Value| {
            let service = service.clone();
            async move { Ok(service.prices.current(true).await.1) }
        },
    );
}
