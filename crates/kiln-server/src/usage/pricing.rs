//! What a token costs: LiteLLM's public price list (T3's `usagePricing.ts`, less the fast and
//! ultrafast rates), fetched at most daily and kept in the Kiln home.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{SecondsFormat, TimeZone as _, Utc};
use kiln_protocol::usage::{UsageCategoryCost, UsagePricing, UsagePricingStatus, UsageTokenTotals};
use serde_json::{Map, Value, json};

const RATES_URL: &str =
    "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";
const RATES_API_URL: &str = "https://api.github.com/repos/BerriAI/litellm/contents/model_prices_and_context_window.json?ref=main";
const CACHE_FILE: &str = "usage-model-rates.json";
const LIFETIME_MS: i64 = 24 * 60 * 60 * 1000;
const REFRESH_FLOOR_MS: i64 = 60 * 1000;

/// Where the price list comes from. Injectable so that tests use no network.
#[async_trait]
pub trait PriceSource: std::fmt::Debug + Send + Sync {
    /// The LiteLLM document, or `None` when it cannot be had.
    async fn fetch(&self) -> Option<Value>;
}

/// LiteLLM's list on GitHub: the raw file, else the contents API.
#[derive(Debug, Default)]
pub struct LiteLlm;

#[async_trait]
impl PriceSource for LiteLlm {
    async fn fetch(&self) -> Option<Value> {
        // A plain GET: nothing about the user or their work goes with it.
        let client = reqwest::Client::builder()
            .user_agent("usage-rates-client")
            .timeout(Duration::from_secs(10))
            .build()
            .ok()?;
        for (url, accept) in [
            (RATES_URL, "application/json"),
            (RATES_API_URL, "application/vnd.github.raw+json"),
        ] {
            let sent = client.get(url).header("accept", accept).send().await;
            let Ok(response) = sent.and_then(reqwest::Response::error_for_status) else {
                continue;
            };
            if let Ok(document) = response.json::<Value>().await
                && !RateTable::parse(&document).is_empty()
            {
                return Some(document);
            }
        }
        None
    }
}

/// A fixed answer, for tests and demos.
#[derive(Debug, Default)]
pub struct StaticPrices(pub Option<Value>);

#[async_trait]
impl PriceSource for StaticPrices {
    async fn fetch(&self) -> Option<Value> {
        self.0.clone()
    }
}

/// Dollars per token.
#[derive(Clone, Copy, Debug, PartialEq)]
struct TokenRates {
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
    /// Cache writes kept for an hour; the five-minute rate when unpublished.
    cache_write_1h: f64,
}

#[derive(Clone, Debug, PartialEq)]
struct ModelRate {
    base: TokenRates,
    /// A request whose prompt exceeds the threshold bills every token at the tier. Largest first.
    tiers: Vec<(u64, TokenRates)>,
}

#[derive(Debug, Default)]
pub(super) struct RateTable(HashMap<String, ModelRate>);

/// Missing cache rates fall back to input pricing (or, for a tier, to the base's ratio to input),
/// and a missing 1-hour write rate to the 5-minute one.
fn token_rates(
    entry: &Map<String, Value>,
    suffix: &str,
    base: Option<&TokenRates>,
) -> Option<TokenRates> {
    let number = |name: &str| {
        entry
            .get(&format!("{name}{suffix}"))
            .and_then(Value::as_f64)
    };
    let input = number("input_cost_per_token")?;
    let output = number("output_cost_per_token").or(base.map(|b| b.output))?;
    let cache = |name: &str, of_base: fn(&TokenRates) -> f64, fallback: f64| {
        number(name).unwrap_or_else(|| match base {
            Some(base) if base.input > 0.0 => of_base(base) / base.input * input,
            _ => fallback,
        })
    };
    let cache_write = cache("cache_creation_input_token_cost", |r| r.cache_write, input);
    Some(TokenRates {
        input,
        output,
        cache_read: cache("cache_read_input_token_cost", |r| r.cache_read, input),
        cache_write,
        cache_write_1h: cache(
            "cache_creation_input_token_cost_above_1hr",
            |r| r.cache_write_1h,
            cache_write,
        ),
    })
}

/// The `N` of `input_cost_per_token_above_Nk_tokens`, with or without a speed suffix.
fn tier_threshold(key: &str) -> Option<u64> {
    let rest = key.strip_prefix("input_cost_per_token_above_")?;
    let (digits, tail) = rest.split_once("k_tokens")?;
    let known = matches!(tail, "" | "_priority" | "_ultrafast");
    (known && digits.len() <= 7).then(|| digits.parse().ok())?
}

fn model_rate(entry: &Map<String, Value>) -> Option<ModelRate> {
    let base = token_rates(entry, "", None)?;
    let mut thresholds: Vec<u64> = entry.keys().filter_map(|k| tier_threshold(k)).collect();
    thresholds.sort_unstable_by(|a, b| b.cmp(a));
    thresholds.dedup();
    let tiers = thresholds
        .into_iter()
        .map(|k| {
            let suffix = format!("_above_{k}k_tokens");
            let rate = token_rates(entry, &suffix, Some(&base)).unwrap_or(base);
            (k.saturating_mul(1000), rate)
        })
        .collect();
    Some(ModelRate { base, tiers })
}

/// Resellers often omit context tiers, so a missing one fills from the other entry.
fn merge_alias(held: &ModelRate, other: &ModelRate) -> Option<ModelRate> {
    let tiers = match (held.tiers.is_empty(), other.tiers.is_empty()) {
        (true, _) => other.tiers.clone(),
        (_, true) => held.tiers.clone(),
        _ if held.tiers == other.tiers => held.tiers.clone(),
        _ => return None,
    };
    (held.base == other.base).then_some(ModelRate {
        base: held.base,
        tiers,
    })
}

/// LiteLLM prefixes of the model makers' own APIs: their price beats a reseller's for a bare name.
const FIRST_PARTY: [&str; 7] = [
    "anthropic",
    "deepseek",
    "gemini",
    "meta",
    "mistral",
    "openai",
    "xai",
];

/// Synthetic messages are unbilled; bare family names say no generation.
const UNPRICEABLE: [&str; 6] = [
    "<synthetic>",
    "synthetic",
    "opus",
    "sonnet",
    "haiku",
    "fable",
];

impl RateTable {
    /// Models without both input and output rates are dropped, so as not to understate cost.
    pub(super) fn parse(document: &Value) -> Self {
        let mut listed: Vec<(String, ModelRate)> = Vec::new();
        let mut table: HashMap<String, ModelRate> = HashMap::new();
        for (name, entry) in document.as_object().into_iter().flatten() {
            let key = name.trim().to_lowercase();
            let Some(rate) = entry.as_object().and_then(model_rate) else {
                continue;
            };
            if !key.is_empty() && table.insert(key.clone(), rate.clone()).is_none() {
                listed.push((key, rate));
            }
        }
        // Bare names for the prefixed entries. Conflicting prices leave a name unpriced.
        let mut aliases: HashMap<String, (Option<ModelRate>, bool)> = HashMap::new();
        for (key, rate) in &listed {
            let (alias, first_party) = match key.split_once('/') {
                Some((prefix, _)) => (
                    key.rsplit('/').next().unwrap_or(key),
                    FIRST_PARTY.contains(&prefix),
                ),
                // Only Bedrock's base id; its regional ids carry markups.
                None => (key.strip_prefix("anthropic.").unwrap_or(key), false),
            };
            if alias.is_empty() || alias == key || table.contains_key(alias) {
                continue;
            }
            match aliases.get_mut(alias) {
                None => {
                    aliases.insert(alias.to_owned(), (Some(rate.clone()), first_party));
                }
                Some(held) if first_party && !held.1 => *held = (Some(rate.clone()), true),
                Some(held) if first_party == held.1 => {
                    held.0 = held.0.as_ref().and_then(|a| merge_alias(a, rate));
                }
                Some(_) => {}
            }
        }
        for (alias, (rate, _)) in aliases {
            if let Some(rate) = rate {
                table.insert(alias, rate);
            }
        }
        Self(table)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn lookup(&self, model: &str) -> Option<&ModelRate> {
        let key = model.trim().to_lowercase();
        // Claude's bracketed context variants are listed under the plain name.
        let key = key.split('[').next().unwrap_or_default();
        let bare = key.rsplit('/').next().unwrap_or_default();
        if bare.is_empty() || UNPRICEABLE.contains(&bare) {
            return None;
        }
        self.0.get(key)
    }

    /// One request's cost by category and what its cached input saved; `None` when unpriced.
    pub(super) fn price(
        &self,
        model: &str,
        totals: &UsageTokenTotals,
        cache_write_1h: u64,
    ) -> Option<(UsageCategoryCost, f64)> {
        let rate = self.lookup(model)?;
        let prompt = totals
            .uncached_input_tokens
            .saturating_add(totals.cached_input_tokens)
            .saturating_add(totals.cache_creation_tokens);
        let at = rate
            .tiers
            .iter()
            .find(|(threshold, _)| prompt > *threshold)
            .map_or(rate.base, |(_, tier)| *tier);
        let hour = cache_write_1h.min(totals.cache_creation_tokens);
        let cost = UsageCategoryCost {
            input: totals.uncached_input_tokens as f64 * at.input,
            cache_read: totals.cached_input_tokens as f64 * at.cache_read,
            cache_write: totals.cache_creation_tokens.saturating_sub(hour) as f64 * at.cache_write
                + hour as f64 * at.cache_write_1h,
            output: totals.output_tokens as f64 * at.output,
        };
        let savings = totals.cached_input_tokens as f64 * (at.input - at.cache_read);
        Some((cost, savings))
    }
}

struct State {
    loaded: bool,
    table: Arc<RateTable>,
    fetched_at_ms: Option<i64>,
    failed_at_ms: Option<i64>,
    status: UsagePricingStatus,
}

/// The price list in force.
pub(super) struct PriceBook {
    source: Arc<dyn PriceSource>,
    path: PathBuf,
    state: tokio::sync::Mutex<State>,
}

impl PriceBook {
    pub(super) fn new(source: Arc<dyn PriceSource>, home: &std::path::Path) -> Self {
        Self {
            source,
            path: home.join(CACHE_FILE),
            state: tokio::sync::Mutex::new(State {
                loaded: false,
                table: Arc::default(),
                fetched_at_ms: None,
                failed_at_ms: None,
                status: UsagePricingStatus::Unavailable,
            }),
        }
    }

    /// The table to price with. It is fetched when a day old, or on `force` (at most once a
    /// minute); a failed fetch leaves the copy held.
    pub(super) async fn current(&self, force: bool) -> (Arc<RateTable>, UsagePricing) {
        let mut state = self.state.lock().await;
        self.load(&mut state).await;
        let now = Utc::now().timestamp_millis();
        let max_age = if force { REFRESH_FLOOR_MS } else { LIFETIME_MS };
        let recent = |at: Option<i64>, age: i64| at.is_some_and(|at| now.saturating_sub(at) < age);
        if !recent(state.fetched_at_ms, max_age) && !recent(state.failed_at_ms, REFRESH_FLOOR_MS) {
            let fetched = self.source.fetch().await;
            let parsed = fetched.map(|d| (RateTable::parse(&d), d));
            match parsed {
                Some((table, document)) if !table.is_empty() => {
                    state.table = Arc::new(table);
                    state.fetched_at_ms = Some(now);
                    state.failed_at_ms = None;
                    state.status = UsagePricingStatus::Fresh;
                    let saved = json!({"fetchedAtMs": now, "document": document}).to_string();
                    if let Err(error) = tokio::fs::write(&self.path, saved).await {
                        tracing::warn!(%error, "could not keep the price list");
                    }
                }
                _ => {
                    state.failed_at_ms = Some(now);
                    if !state.table.is_empty() {
                        state.status = UsagePricingStatus::Cached;
                    }
                }
            }
        }
        let pricing = UsagePricing {
            status: state.status,
            source: RATES_URL.into(),
            fetched_at: state
                .fetched_at_ms
                .and_then(|ms| Utc.timestamp_millis_opt(ms).single())
                .map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, true)),
            known_models: state.table.0.len() as u64,
        };
        (state.table.clone(), pricing)
    }

    async fn load(&self, state: &mut State) {
        if std::mem::replace(&mut state.loaded, true) {
            return;
        }
        let Ok(text) = tokio::fs::read_to_string(&self.path).await else {
            return;
        };
        let Ok(saved) = serde_json::from_str::<Value>(&text) else {
            return;
        };
        let table = RateTable::parse(&saved["document"]);
        if let (false, Some(at)) = (table.is_empty(), saved["fetchedAtMs"].as_i64()) {
            state.table = Arc::new(table);
            state.fetched_at_ms = Some(at);
            state.status = UsagePricingStatus::Cached;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(input: u64, read: u64, write: u64, output: u64) -> UsageTokenTotals {
        UsageTokenTotals {
            uncached_input_tokens: input,
            cached_input_tokens: read,
            cache_creation_tokens: write,
            output_tokens: output,
            reasoning_tokens: 0,
        }
    }

    /// The cases of T3's `usagePricing.test.ts`.
    #[test]
    fn names_resolve_as_t3_resolves_them() {
        let rate =
            |input: f64| json!({"input_cost_per_token": input, "output_cost_per_token": 1.0});
        let table = RateTable::parse(&json!({
            "anthropic.claude-x": rate(1.0),
            "us.anthropic.claude-x": rate(9.0),
            "openai/gpt-y": rate(2.0),
            "reseller/gpt-y": rate(8.0),
            "a/split": rate(3.0),
            "b/split": rate(4.0),
            "claude-z": rate(5.0),
            "outputless": {"input_cost_per_token": 1.0},
            "opus": rate(1.0),
        }));
        let input = |model: &str| {
            table
                .price(model, &tokens(1, 0, 0, 0), 0)
                .map(|(cost, _)| cost.input)
        };
        assert_eq!(input("claude-x"), Some(1.0));
        assert_eq!(input("GPT-Y"), Some(2.0));
        assert_eq!(input("split"), None);
        assert_eq!(input("claude-z[1m]"), Some(5.0));
        assert_eq!(input("outputless"), None);
        assert_eq!(input("opus"), None);
        assert_eq!(input("<synthetic>"), None);
    }

    #[test]
    fn long_prompts_and_hour_long_cache_writes_bill_at_their_own_rates() {
        let table = RateTable::parse(&json!({"m": {
            "input_cost_per_token": 2.0, "output_cost_per_token": 10.0,
            "cache_read_input_token_cost": 0.5, "cache_creation_input_token_cost": 3.0,
            "cache_creation_input_token_cost_above_1hr": 4.0,
            "input_cost_per_token_above_200k_tokens": 4.0,
        }}));
        let (cost, savings) = table.price("m", &tokens(10, 20, 30, 5), 10).unwrap();
        assert_eq!(
            (cost.input, cost.cache_read, cost.cache_write, cost.output),
            (20.0, 10.0, 100.0, 50.0)
        );
        assert_eq!(savings, 30.0);
        // Over the threshold every token bills at the tier; its unlisted cache rates keep the
        // base's ratio to input.
        let (cost, _) = table.price("m", &tokens(200_001, 2, 2, 1), 0).unwrap();
        assert_eq!(
            (cost.input, cost.cache_read, cost.cache_write, cost.output),
            (800_004.0, 2.0, 12.0, 10.0)
        );
    }
}
