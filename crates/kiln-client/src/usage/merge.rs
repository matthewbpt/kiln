//! Several environments' usage summaries as one (a port of T3's `usageMerge.ts`). A transcript
//! folder two servers read is counted once.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::DateTime;
use kiln_protocol::usage::{
    USAGE_CONTRACT_VERSION, USAGE_MERGE_COMPATIBLE_SINCE, UsageBucket, UsageCategoryCost,
    UsageProviderKind, UsageSource, UsageSourceFingerprint, UsageSourceStatus, UsageSummary,
    UsageTokenTotals,
};

pub struct EnvironmentUsage<'a> {
    pub environment_id: &'a str,
    pub label: &'a str,
    pub summary: &'a UsageSummary,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Amount {
    pub cost_usd: f64,
    pub total_tokens: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProviderTotals {
    pub provider: UsageProviderKind,
    pub cost_usd: f64,
    pub total_tokens: u64,
    pub records: u64,
    pub sessions: u64,
    pub cost_share: f64,
    pub token_share: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModelTotals {
    pub model: String,
    pub provider: UsageProviderKind,
    pub cost_usd: f64,
    pub total_tokens: u64,
    pub tokens: UsageTokenTotals,
    pub records: u64,
    pub unpriced_records: u64,
    pub unpriced_tokens: f64,
    pub cost_share: f64,
    pub token_share: f64,
}

impl ModelTotals {
    /// When every record lacks rates the cost is unknown, not zero.
    pub fn cost_unknown(&self) -> bool {
        self.records > 0 && self.unpriced_records >= self.records
    }

    /// Cached input over all input; cache writes count as misses.
    pub fn cache_hit_rate(&self) -> Option<f64> {
        let t = &self.tokens;
        let input = t.uncached_input_tokens + t.cached_input_tokens + t.cache_creation_tokens;
        (input > 0).then_some(t.cached_input_tokens as f64 / input as f64)
    }

    /// Dollars per million priced tokens.
    pub fn cost_per_million(&self) -> Option<f64> {
        let priced = self.total_tokens as f64 - self.unpriced_tokens;
        (priced > 0.0 && !self.cost_unknown()).then_some(self.cost_usd / priced * 1e6)
    }
}

/// One day, or one hour when `hour_start` is set.
#[derive(Clone, Debug, PartialEq)]
pub struct PeriodTotals {
    pub day: String,
    pub hour_start: Option<String>,
    pub cost_usd: f64,
    pub total_tokens: u64,
    pub by_provider: BTreeMap<UsageProviderKind, Amount>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CategoryCost {
    pub input: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub output: f64,
    /// Cost no server split by category.
    pub unsplit: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SpeedCost {
    pub standard: f64,
    pub fast: f64,
    pub ultrafast: f64,
    pub premium: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContractMismatch {
    ServerBehind,
    ClientBehind,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MergedUsage {
    pub cost_usd: f64,
    pub tokens: UsageTokenTotals,
    pub total_tokens: u64,
    pub records: u64,
    pub sessions: u64,
    /// Costliest first.
    pub providers: Vec<ProviderTotals>,
    /// Costliest first, then most tokens.
    pub models: Vec<ModelTotals>,
    pub daily: Vec<PeriodTotals>,
    pub hourly: Vec<PeriodTotals>,
    pub unpriced_share: f64,
    pub cache_savings_usd: f64,
    pub category_cost: CategoryCost,
    pub speed_cost: SpeedCost,
    /// `{environment}: {folder}` for each reading left out as already counted.
    pub duplicate_sources: Vec<String>,
    pub contributing_environments: Vec<String>,
    /// Environments left out for speaking another contract, by id.
    pub contract_mismatches: Vec<(String, ContractMismatch)>,
}

type Key = (String, UsageProviderKind, String, String);

fn fingerprint_key(f: &UsageSourceFingerprint) -> Key {
    (
        f.host_id.clone(),
        f.provider,
        f.resolved_home_path.clone(),
        f.volume_id.clone(),
    )
}

/// Which folder each source reads. Fingerprints are one folder when their legacy key or their
/// `physicalSourceId` matches (a directory seen from both Windows and WSL has two paths).
pub(super) struct SourceIdentity(HashMap<Key, Key>);

impl SourceIdentity {
    pub(super) fn of<'a>(
        fingerprints: impl IntoIterator<Item = &'a UsageSourceFingerprint>,
    ) -> Self {
        let mut identity = Self(HashMap::new());
        for fingerprint in fingerprints {
            let Some(physical) = &fingerprint.physical_source_id else {
                continue;
            };
            let legacy = identity.find(fingerprint_key(fingerprint));
            let physical = identity.find((
                String::new(),
                fingerprint.provider,
                physical.clone(),
                String::new(),
            ));
            if legacy != physical {
                identity.0.insert(legacy, physical);
            }
        }
        identity
    }

    fn find(&self, mut key: Key) -> Key {
        while let Some(parent) = self.0.get(&key) {
            key = parent.clone();
        }
        key
    }

    pub(super) fn key(&self, fingerprint: &UsageSourceFingerprint) -> Key {
        self.find(fingerprint_key(fingerprint))
    }
}

type Cell<'a> = (&'a str, Option<&'a str>, UsageProviderKind, &'a str);

fn cell(b: &UsageBucket) -> Cell<'_> {
    (&b.day, b.hour_start.as_deref(), b.provider, &b.model)
}

/// The bucket indexes a source accounts for.
fn buckets_of(summary: &UsageSummary, source: &UsageSource) -> Vec<usize> {
    let provider = source.fingerprint.provider;
    let alone = summary
        .sources
        .iter()
        .filter(|s| s.fingerprint.provider == provider)
        .count()
        == 1;
    summary
        .buckets
        .iter()
        .enumerate()
        .filter(|(_, b)| {
            b.provider == provider
                && match &b.source_path {
                    Some(path) => *path == source.fingerprint.resolved_home_path,
                    None => alone,
                }
        })
        .map(|(i, _)| i)
        .collect()
}

struct Claims {
    /// Folder → the (environment, source) whose reading counts.
    owners: HashMap<Key, (usize, usize)>,
    /// Buckets only a newer partial scan has, by environment.
    supplemental: HashMap<usize, HashSet<usize>>,
    sessions: HashMap<Key, u64>,
    duplicates: Vec<String>,
}

fn claim(environments: &[&EnvironmentUsage<'_>], identity: &SourceIdentity) -> Claims {
    let read_at = |i: usize| {
        DateTime::parse_from_rfc3339(&environments[i].summary.read_at)
            .map_or(0, |t| t.timestamp_millis())
    };
    // Newest first.
    let mut ordered: Vec<usize> = (0..environments.len()).collect();
    ordered.sort_by(|&a, &b| {
        read_at(b).cmp(&read_at(a)).then_with(|| {
            environments[a]
                .environment_id
                .cmp(environments[b].environment_id)
        })
    });
    let mut claims = Claims {
        owners: HashMap::new(),
        supplemental: HashMap::new(),
        sessions: HashMap::new(),
        duplicates: Vec::new(),
    };
    for status in [
        UsageSourceStatus::Ok,
        UsageSourceStatus::Partial,
        UsageSourceStatus::Failed,
    ] {
        for &e in &ordered {
            for (s, source) in environments[e].summary.sources.iter().enumerate() {
                if source.status != status {
                    continue;
                }
                let key = identity.key(&source.fingerprint);
                if claims.owners.contains_key(&key) {
                    claims.duplicates.push(format!(
                        "{}: {}",
                        environments[e].label, source.fingerprint.resolved_home_path
                    ));
                    continue;
                }
                claims
                    .sessions
                    .insert(key.clone(), source.distinct_sessions);
                claims.owners.insert(key, (e, s));
            }
        }
    }
    // Aggregates cannot reconcile overlapping records, so only cells the owner lacks are added.
    let mut seen: HashMap<Key, HashSet<Cell<'_>>> = HashMap::new();
    for &e in &ordered {
        let summary = environments[e].summary;
        for source in &summary.sources {
            if source.status != UsageSourceStatus::Partial {
                continue;
            }
            let key = identity.key(&source.fingerprint);
            let Some(&(owner, owned)) = claims.owners.get(&key) else {
                continue;
            };
            let held = environments[owner].summary;
            // A scan under another model filter counts different records.
            if held.sources[owned].status != UsageSourceStatus::Ok
                || read_at(e) <= read_at(owner)
                || summary.model_filter != held.model_filter
            {
                continue;
            }
            let cells = seen.entry(key.clone()).or_insert_with(|| {
                buckets_of(held, &held.sources[owned])
                    .into_iter()
                    .map(|i| cell(&held.buckets[i]))
                    .collect()
            });
            let mut added = false;
            for i in buckets_of(summary, source) {
                if cells.insert(cell(&summary.buckets[i])) {
                    claims.supplemental.entry(e).or_default().insert(i);
                    added = true;
                }
            }
            if added {
                let sessions = claims.sessions.entry(key).or_default();
                *sessions = (*sessions).max(source.distinct_sessions);
            }
        }
    }
    claims
}

fn position<T>(
    items: &mut Vec<T>,
    matches: impl Fn(&T) -> bool,
    new: impl FnOnce() -> T,
) -> &mut T {
    let at = items.iter().position(matches).unwrap_or_else(|| {
        items.push(new());
        items.len() - 1
    });
    &mut items[at]
}

fn provider_entry(
    providers: &mut Vec<ProviderTotals>,
    provider: UsageProviderKind,
) -> &mut ProviderTotals {
    position(
        providers,
        |p| p.provider == provider,
        || ProviderTotals {
            provider,
            cost_usd: 0.0,
            total_tokens: 0,
            records: 0,
            sessions: 0,
            cost_share: 0.0,
            token_share: 0.0,
        },
    )
}

fn add_period(
    periods: &mut BTreeMap<String, PeriodTotals>,
    key: &str,
    bucket: &UsageBucket,
    hour_start: Option<&str>,
    tokens: u64,
) {
    let period = periods
        .entry(key.to_owned())
        .or_insert_with(|| PeriodTotals {
            day: bucket.day.clone(),
            hour_start: hour_start.map(str::to_owned),
            cost_usd: 0.0,
            total_tokens: 0,
            by_provider: BTreeMap::new(),
        });
    period.cost_usd += bucket.cost_usd;
    period.total_tokens += tokens;
    let amount = period.by_provider.entry(bucket.provider).or_default();
    amount.cost_usd += bucket.cost_usd;
    amount.total_tokens += tokens;
}

fn add_tokens(total: &mut UsageTokenTotals, add: &UsageTokenTotals) {
    total.uncached_input_tokens += add.uncached_input_tokens;
    total.cached_input_tokens += add.cached_input_tokens;
    total.cache_creation_tokens += add.cache_creation_tokens;
    total.output_tokens += add.output_tokens;
    total.reasoning_tokens += add.reasoning_tokens;
}

pub fn merge_usage(environments: &[EnvironmentUsage<'_>]) -> MergedUsage {
    let mut merged = MergedUsage::default();
    let mut current = Vec::new();
    for environment in environments {
        let version = environment.summary.contract_version;
        if (USAGE_MERGE_COMPATIBLE_SINCE..=USAGE_CONTRACT_VERSION).contains(&version) {
            current.push(environment);
        } else {
            let direction = if version < USAGE_CONTRACT_VERSION {
                ContractMismatch::ServerBehind
            } else {
                ContractMismatch::ClientBehind
            };
            merged
                .contract_mismatches
                .push((environment.environment_id.to_owned(), direction));
        }
    }
    let identity = SourceIdentity::of(
        current
            .iter()
            .flat_map(|e| e.summary.sources.iter().map(|s| &s.fingerprint)),
    );
    let claims = claim(&current, &identity);

    let mut category = UsageCategoryCost::default();
    let mut daily = BTreeMap::new();
    let mut hourly = BTreeMap::new();
    let mut unpriced_records = 0;
    for (e, environment) in current.iter().enumerate() {
        let summary = environment.summary;
        let mut owned_providers = HashSet::new();
        let mut owned_paths = HashSet::new();
        for (s, source) in summary.sources.iter().enumerate() {
            let key = identity.key(&source.fingerprint);
            // By source, not environment: one server can reach a folder through two mounts.
            if source.status == UsageSourceStatus::Missing
                || claims.owners.get(&key) != Some(&(e, s))
            {
                continue;
            }
            let provider = source.fingerprint.provider;
            owned_providers.insert(provider);
            owned_paths.insert((provider, source.fingerprint.resolved_home_path.as_str()));
            let sessions = claims
                .sessions
                .get(&key)
                .copied()
                .unwrap_or(source.distinct_sessions);
            merged.sessions += sessions;
            if sessions > 0 {
                provider_entry(&mut merged.providers, provider).sessions += sessions;
            }
        }
        let supplemental = claims.supplemental.get(&e);
        let mut contributed = false;
        for (i, bucket) in summary.buckets.iter().enumerate() {
            let owned = supplemental.is_some_and(|s| s.contains(&i))
                || match &bucket.source_path {
                    Some(path) => owned_paths.contains(&(bucket.provider, path.as_str())),
                    None => owned_providers.contains(&bucket.provider),
                };
            if !owned {
                continue;
            }
            contributed = true;
            // Reasoning is part of output.
            let tokens = bucket.totals.processed();
            merged.cost_usd += bucket.cost_usd;
            merged.cache_savings_usd += bucket.cache_savings_usd;
            add_tokens(&mut merged.tokens, &bucket.totals);
            merged.records += bucket.records;
            unpriced_records += bucket.unpriced_records;
            if let Some(cost) = bucket.category_cost_usd {
                category.input += cost.input;
                category.cache_read += cost.cache_read;
                category.cache_write += cost.cache_write;
                category.output += cost.output;
            }
            merged.speed_cost.fast += bucket.fast_cost_usd.unwrap_or(0.0);
            merged.speed_cost.ultrafast += bucket.ultrafast_cost_usd.unwrap_or(0.0);
            merged.speed_cost.premium += bucket.speed_premium_usd.unwrap_or(0.0);

            let provider = provider_entry(&mut merged.providers, bucket.provider);
            provider.cost_usd += bucket.cost_usd;
            provider.total_tokens += tokens;
            provider.records += bucket.records;

            let model = position(
                &mut merged.models,
                |m| m.provider == bucket.provider && m.model == bucket.model,
                || ModelTotals {
                    model: bucket.model.clone(),
                    provider: bucket.provider,
                    cost_usd: 0.0,
                    total_tokens: 0,
                    tokens: UsageTokenTotals::default(),
                    records: 0,
                    unpriced_records: 0,
                    unpriced_tokens: 0.0,
                    cost_share: 0.0,
                    token_share: 0.0,
                },
            );
            model.cost_usd += bucket.cost_usd;
            model.total_tokens += tokens;
            add_tokens(&mut model.tokens, &bucket.totals);
            model.records += bucket.records;
            model.unpriced_records += bucket.unpriced_records;
            model.unpriced_tokens += match bucket.unpriced_tokens {
                Some(unpriced) => unpriced as f64,
                None if bucket.records > 0 => {
                    tokens as f64 * bucket.unpriced_records as f64 / bucket.records as f64
                }
                None => 0.0,
            };

            add_period(&mut daily, &bucket.day, bucket, None, tokens);
            if let Some(hour) = &bucket.hour_start {
                add_period(&mut hourly, hour, bucket, Some(hour), tokens);
            }
        }
        if contributed {
            merged
                .contributing_environments
                .push(environment.environment_id.to_owned());
        }
    }

    merged.total_tokens = merged.tokens.processed();
    let share = |part: f64, whole: f64| if whole == 0.0 { 0.0 } else { part / whole };
    let (cost, tokens) = (merged.cost_usd, merged.total_tokens as f64);
    for provider in &mut merged.providers {
        provider.cost_share = share(provider.cost_usd, cost);
        provider.token_share = share(provider.total_tokens as f64, tokens);
    }
    for model in &mut merged.models {
        model.cost_share = share(model.cost_usd, cost);
        model.token_share = share(model.total_tokens as f64, tokens);
    }
    merged
        .providers
        .sort_by(|a, b| b.cost_usd.total_cmp(&a.cost_usd));
    merged.models.sort_by(|a, b| {
        b.cost_usd
            .total_cmp(&a.cost_usd)
            .then(b.total_tokens.cmp(&a.total_tokens))
    });
    merged.daily = daily.into_values().collect();
    merged.hourly = hourly.into_values().collect();
    merged.unpriced_share = share(unpriced_records as f64, merged.records as f64);
    merged.category_cost = CategoryCost {
        input: category.input,
        cache_read: category.cache_read,
        cache_write: category.cache_write,
        output: category.output,
        unsplit: (cost
            - category.input
            - category.cache_read
            - category.cache_write
            - category.output)
            .max(0.0),
    };
    merged.speed_cost.standard =
        (cost - merged.speed_cost.fast - merged.speed_cost.ultrafast).max(0.0);
    merged.duplicate_sources = claims.duplicates;
    merged
}
