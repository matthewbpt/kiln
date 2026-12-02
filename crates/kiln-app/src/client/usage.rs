//! A thread projection's context-window fill (`latestProviderTurnTokenUsage` +
//! `deriveLatestContextWindowSnapshot`, without the compaction-item and fork fallbacks).

use kiln_protocol::orchestration as wire;

use crate::model::usage::ContextWindow;

/// The newest measurement among the active provider thread's turns (ties go to the later turn,
/// since live updates append); else what the provider thread itself recorded.
pub fn context_window(projection: &wire::ThreadProjection) -> Option<ContextWindow> {
    let active = projection.thread.active_provider_thread_id.as_ref();
    let mut newest: Option<(&wire::ProviderTurnTokenUsage, chrono::DateTime<chrono::Utc>)> = None;
    for turn in &projection.provider_turns {
        let Some(usage) = &turn.token_usage else {
            continue;
        };
        if active.is_some_and(|id| id != &turn.provider_thread_id) {
            continue;
        }
        let at = parse(&usage.updated_at)?;
        if newest.is_none_or(|(_, best)| at >= best) {
            newest = Some((usage, at));
        }
    }
    if let Some((usage, at)) = newest {
        return Some(ContextWindow {
            used_tokens: usage.used_tokens,
            max_tokens: usage.max_tokens.flatten().filter(|m| *m > 0),
            auto_compact_threshold: usage.auto_compact_threshold,
            updated_at: Some(at),
        });
    }
    let provider_thread = projection
        .provider_threads
        .iter()
        .find(|thread| Some(&thread.id) == active)?;
    let usage = provider_thread.context_usage.as_ref()?.as_ref()?;
    Some(ContextWindow {
        used_tokens: usage["usedTokens"].as_u64()?,
        max_tokens: usage["maxTokens"].as_u64().filter(|m| *m > 0),
        auto_compact_threshold: usage["autoCompactThreshold"].as_u64(),
        updated_at: Some(provider_thread.updated_at.as_datetime()),
    })
}

fn parse(at: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|at| at.with_timezone(&chrono::Utc))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn projection() -> wire::ThreadProjection {
        let path = format!(
            "{}/../kiln-protocol/tests/fixtures/thread_snapshots.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let snapshots: Vec<serde_json::Value> =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        serde_json::from_value(snapshots[0]["projection"].clone()).unwrap()
    }

    fn with_usage(projection: &mut wire::ThreadProjection, turn: usize, used: u64, at: &str) {
        let usage = json!({"usedTokens": used, "maxTokens": 200_000, "updatedAt": at,
                           "autoCompactThreshold": 167_000});
        projection.provider_turns[turn].token_usage = Some(serde_json::from_value(usage).unwrap());
    }

    #[test]
    fn the_newest_measurement_of_the_active_provider_thread_wins() {
        let mut p = projection();
        assert!(
            !p.provider_turns.is_empty(),
            "the fixture has provider turns"
        );
        for turn in &mut p.provider_turns {
            turn.token_usage = None;
        }
        // Without turn reports, the provider thread's own record is used (a real one: 112k of 1m).
        let recorded = context_window(&p).unwrap();
        assert_eq!(
            (recorded.used_tokens, recorded.max_tokens),
            (112_012, Some(1_000_000))
        );
        for thread in &mut p.provider_threads {
            thread.context_usage = None;
        }
        assert_eq!(context_window(&p), None);
        with_usage(&mut p, 0, 12_000, "2026-12-02T10:00:00.000Z");
        let window = context_window(&p).unwrap();
        assert_eq!(
            (
                window.used_tokens,
                window.max_tokens,
                window.auto_compact_threshold
            ),
            (12_000, Some(200_000), Some(167_000))
        );
        if p.provider_turns.len() > 1 {
            // An older report on a later turn does not displace the newer one.
            with_usage(&mut p, 1, 9_000, "2026-12-02T09:00:00.000Z");
            assert_eq!(context_window(&p).unwrap().used_tokens, 12_000);
            with_usage(&mut p, 1, 15_000, "2026-12-02T11:00:00.000Z");
            assert_eq!(context_window(&p).unwrap().used_tokens, 15_000);
        }
    }

    #[test]
    fn an_unknown_window_size_is_none_not_zero() {
        let mut p = projection();
        for turn in &mut p.provider_turns {
            turn.token_usage = None;
        }
        let usage =
            json!({"usedTokens": 5, "maxTokens": null, "updatedAt": "2026-12-02T10:00:00.000Z"});
        p.provider_turns[0].token_usage = Some(serde_json::from_value(usage).unwrap());
        assert_eq!(context_window(&p).unwrap().max_tokens, None);
    }
}
