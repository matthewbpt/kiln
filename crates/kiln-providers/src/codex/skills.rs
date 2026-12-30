//! `skills/list` → the skills of one folder (`parseCodexSkillsListResponse`).

use serde_json::Value;

use crate::models::ProviderSkill;

/// The skills reported for `cwd`. Without an entry for it, every entry's: Codex may spell the
/// folder differently. Disabled skills are included, marked as such. `None`: not such an answer.
pub(super) fn listed_skills(reply: &Value, cwd: &str) -> Option<Vec<ProviderSkill>> {
    let entries = reply["data"].as_array()?;
    let entries = match entries.iter().position(|entry| entry["cwd"] == cwd) {
        Some(index) => &entries[index..=index],
        None => &entries[..],
    };
    let skills = entries
        .iter()
        .filter_map(|entry| entry["skills"].as_array())
        .flatten();
    Some(skills.filter_map(listed_skill).collect())
}

fn listed_skill(skill: &Value) -> Option<ProviderSkill> {
    let interface = &skill["interface"];
    Some(ProviderSkill {
        name: text(&skill["name"])?,
        description: text(&skill["description"]),
        path: text(&skill["path"])?,
        scope: text(&skill["scope"]),
        enabled: skill["enabled"].as_bool()?,
        display_name: text(&interface["displayName"]),
        short_description: text(&skill["shortDescription"])
            .or_else(|| text(&interface["shortDescription"])),
        user_invocation_only: None,
        user_invocable: None,
    })
}

fn text(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}
