//! Model picker visibility as advertised by T3's provider catalog and server settings.

use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;

use super::catalog::{Catalog, ModelEntry, ProviderInstance};

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Preferences {
    favorites: Vec<Favorite>,
    provider_model_preferences: HashMap<String, ProviderPreferences>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
struct Favorite {
    provider: String,
    model: String,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ProviderPreferences {
    hidden_models: Vec<String>,
    model_order: Vec<String>,
}

impl Preferences {
    pub fn from_settings(settings: &Value) -> Self {
        Self {
            favorites: serde_json::from_value(settings["favorites"].clone()).unwrap_or_default(),
            provider_model_preferences: serde_json::from_value(
                settings["providerModelPreferences"].clone(),
            )
            .unwrap_or_default(),
        }
    }

    pub fn favorite(&self, provider: &str, model: &str) -> bool {
        self.favorites
            .iter()
            .any(|entry| entry.provider == provider && entry.model == model)
    }

    pub fn toggle_patch(&self, provider: &str, model: &str) -> Value {
        json!({"setModelFavorites": [{
            "provider": provider, "model": model, "favorite": !self.favorite(provider, model)
        }]})
    }
}

pub struct Row<'a> {
    pub provider: &'a ProviderInstance,
    pub provider_label: Option<&'a str>,
    pub model: &'a ModelEntry,
    pub favorite: bool,
}

pub fn visible<'a>(
    catalog: &'a Catalog,
    provider: Option<&str>,
    query: &str,
    expanded: bool,
) -> (Vec<Row<'a>>, usize) {
    let words: Vec<_> = query.split_whitespace().map(str::to_lowercase).collect();
    let searching = !words.is_empty();
    let show_provider_labels = searching || provider.is_none();
    let preferences = &catalog.preferences;
    let mut rows = Vec::new();
    let mut older = Vec::new();
    for instance in catalog.instances() {
        if !searching && provider.is_some_and(|id| id != instance.instance_id) {
            continue;
        }
        let preferences_for_instance = preferences
            .provider_model_preferences
            .get(&instance.instance_id);
        let mut models: Vec<_> = instance
            .models
            .iter()
            .filter(|model| {
                model.custom
                    || !preferences_for_instance
                        .is_some_and(|prefs| prefs.hidden_models.contains(&model.slug))
            })
            .collect();
        if let Some(prefs) = preferences_for_instance {
            models.sort_by_key(|model| {
                prefs
                    .model_order
                    .iter()
                    .position(|slug| slug == &model.slug)
                    .unwrap_or(prefs.model_order.len())
            });
        }
        for model in models {
            let favorite = preferences.favorite(&instance.instance_id, &model.slug);
            if !searching && provider.is_none() && !favorite {
                continue;
            }
            let row = Row {
                provider: instance,
                provider_label: show_provider_labels.then_some(instance.name.as_str()),
                model,
                favorite,
            };
            // T3's catalog classifies each family; the picker folds legacy entries.
            if !searching && model.legacy && !favorite {
                older.push(row);
            } else {
                rows.push(row);
            }
        }
    }
    if searching {
        let query = words.join(" ");
        let mut ranked: Vec<_> = rows
            .into_iter()
            .filter_map(|row| {
                let score = search_score(&row, &words, &query)?;
                Some((score, row))
            })
            .collect();
        ranked.sort_by_key(|(score, row)| (*score, !row.favorite));
        rows = ranked.into_iter().map(|(_, row)| row).collect();
    } else {
        rows.sort_by_key(|row| !row.favorite);
    }
    let count = older.len();
    if expanded {
        rows.extend(older);
    }
    (rows, count)
}

// T3's modelSearch ranks exact display names first, then scores every query token
// against the display fields, applying a favorite boost to ordinary matches.
fn search_score(row: &Row<'_>, words: &[String], query: &str) -> Option<i32> {
    let model = row.model;
    let normalized = |name: &str| {
        name.to_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    if normalized(&model.name) == query
        || model
            .short_name
            .as_deref()
            .is_some_and(|name| normalized(name) == query)
    {
        return Some(-1000);
    }
    let mut fields: Vec<_> = std::iter::once(model.name.as_str())
        .chain(model.short_name.as_deref())
        .chain(model.sub_provider.as_deref())
        .chain([
            row.provider.kind.default_instance_id(),
            row.provider.name.as_str(),
        ])
        .map(|field| field.trim().to_lowercase())
        .collect();
    fields.push(fields.join(" "));
    fields.push(model.slug.to_lowercase());

    let mut score = if row.favorite { -24 } else { 0 };
    for token in words {
        score += fields
            .iter()
            .enumerate()
            .filter_map(|(index, field)| Some(index as i32 * 10 + token_score(field, token)?))
            .min()?;
    }
    Some(score)
}

fn token_score(field: &str, token: &str) -> Option<i32> {
    if field == token {
        return Some(0);
    }
    if field.starts_with(token) {
        return Some(2);
    }
    if field
        .match_indices(token)
        .any(|(index, _)| field[..index].ends_with([' ', '-', '_', '/']))
    {
        return Some(4);
    }
    if field.contains(token) {
        return Some(6);
    }
    if token.encode_utf16().count() < 3 {
        return None;
    }
    let mut field = field.chars();
    let mut skipped = 0;
    for (index, wanted) in token.chars().enumerate() {
        loop {
            let character = field.next()?;
            if character == wanted {
                break;
            }
            if index > 0 {
                skipped += character.len_utf16() as i32;
            }
        }
    }
    Some(100 + skipped * 4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn favorites_and_search_label_each_instance_and_keep_favorites_per_row() {
        let mut catalog = Catalog::from_wire(&[
            json!({
                "instanceId": "claudeAgent", "driver": "claudeAgent", "displayName": "Claude",
                "models": [{"slug": "opus", "name": "Opus 5.5"}, {"slug": "sonnet", "name": "Sonnet 5.5"}]
            }),
            json!({
                "instanceId": "claudeWork", "driver": "claudeAgent",
                "models": [{"slug": "opus", "name": "Opus 5.5"}, {"slug": "sonnet", "name": "Sonnet 5.5"}]
            }),
        ]);
        catalog.preferences = Preferences::from_settings(&json!({
            "favorites": [
                {"provider": "claudeAgent", "model": "opus"},
                {"provider": "claudeWork", "model": "sonnet"}
            ]
        }));
        let labels_and_favorites = |provider, query| {
            visible(&catalog, provider, query, false)
                .0
                .into_iter()
                .map(|row| (row.provider_label, row.favorite))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            labels_and_favorites(None, ""),
            vec![(Some("Claude"), true), (Some("Claude Work"), true)]
        );
        assert_eq!(
            labels_and_favorites(Some("claudeWork"), "opus"),
            vec![(Some("Claude"), true), (Some("Claude Work"), false)]
        );
        assert_eq!(
            labels_and_favorites(Some("claudeWork"), "  "),
            vec![(None, true), (None, false)]
        );
    }

    #[test]
    fn favorites_preferences_and_legacy_classification_control_the_visible_models() {
        let mut catalog = Catalog::from_wire(&[json!({
            "instanceId": "codex", "driver": "codex", "displayName": "Codex", "enabled": true,
            "models": [
                {"slug": "sol", "name": "Sol"},
                {"slug": "astra", "name": "Astra"},
                {"slug": "old-sol", "name": "Older Sol", "isLegacy": true},
                {"slug": "old-astra", "name": "Older Astra", "isLegacy": true},
                {"slug": "hidden", "name": "Hidden"},
                {"slug": "custom", "name": "Custom", "isCustom": true}
            ]
        })]);
        catalog.preferences = Preferences::from_settings(&json!({
            "favorites": [{"provider": "codex", "model": "old-sol"}],
            "providerModelPreferences": {"codex": {
                "hiddenModels": ["hidden", "custom"], "modelOrder": ["astra", "sol"]
            }}
        }));
        let list = |provider, query, expanded| {
            let (rows, older) = visible(&catalog, provider, query, expanded);
            (
                rows.into_iter()
                    .map(|row| row.model.slug.as_str())
                    .collect::<Vec<_>>(),
                older,
            )
        };
        assert_eq!(
            list(Some("codex"), "", false),
            (vec!["old-sol", "astra", "sol", "custom"], 1)
        );
        assert_eq!(
            list(Some("codex"), "", true),
            (vec!["old-sol", "astra", "sol", "custom", "old-astra"], 1)
        );
        assert_eq!(list(None, "", false), (vec!["old-sol"], 0));
        assert_eq!(list(None, "older astra", false), (vec!["old-astra"], 0));
        assert!(list(None, "hidden", false).0.is_empty());
        assert_eq!(
            catalog.preferences.toggle_patch("codex", "old-sol")["setModelFavorites"][0]["favorite"],
            false
        );
        assert_eq!(
            catalog.preferences.toggle_patch("codex", "astra")["setModelFavorites"][0]["favorite"],
            true
        );
    }
}
