//! Skills and slash commands the providers' own composers offer.
//!
//! A skill is a folder holding a `SKILL.md` whose front matter names it (`ClaudeSkills.ts`
//! `discoverClaudeSkills`, `parseSkillFrontmatter`). Claude reports its slash commands in the
//! `initialize` reply: `commands: [{name, description, argumentHint}]`, built-ins, custom commands
//! and skills together.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::models::{ProviderSkill, ProviderSlashCommand, SlashCommandInput};

/// `initialize.response.commands[]` → slash commands, de-duplicated by name (case-insensitive,
/// first one wins, filling in what it lacks).
pub fn reported_slash_commands(initialize_response: &Value) -> Vec<ProviderSlashCommand> {
    let mut commands: Vec<ProviderSlashCommand> = Vec::new();
    for entry in initialize_response["commands"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let Some(name) = non_empty(entry["name"].as_str()) else {
            continue;
        };
        let description = non_empty(entry["description"].as_str());
        let hint = non_empty(entry["argumentHint"].as_str());
        match commands
            .iter_mut()
            .find(|c| c.name.eq_ignore_ascii_case(&name))
        {
            Some(existing) => {
                existing.description = existing.description.take().or(description);
                if existing.input.is_none() {
                    existing.input = hint.map(|hint| SlashCommandInput { hint });
                }
            }
            None => commands.push(ProviderSlashCommand {
                name,
                description,
                input: hint.map(|hint| SlashCommandInput { hint }),
            }),
        }
    }
    commands
}

fn non_empty(text: Option<&str>) -> Option<String> {
    text.map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
}

/// The skills in `<root>/<name>/SKILL.md`, in name order, each scoped `scope`.
pub fn scan_skills(root: &Path, scope: &str) -> Vec<ProviderSkill> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut folders: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    folders.sort();
    folders
        .into_iter()
        .filter_map(|folder| {
            let file = folder.join("SKILL.md");
            let text = std::fs::read_to_string(&file).ok()?;
            let front = front_matter(&text);
            let folder_name = folder.file_name()?.to_str()?.to_owned();
            Some(ProviderSkill {
                name: front.get("name").cloned().unwrap_or(folder_name),
                description: front.get("description").cloned(),
                path: file.display().to_string(),
                scope: Some(scope.to_owned()),
                enabled: true,
                display_name: None,
                short_description: None,
                user_invocation_only: (flag(front.get("disable-model-invocation")) == Some(true))
                    .then_some(true),
                user_invocable: (flag(front.get("user-invocable")) == Some(false)).then_some(false),
            })
        })
        .collect()
}

/// YAML 1.1 booleans, as Claude reads them.
fn flag(value: Option<&String>) -> Option<bool> {
    match value?.trim().to_lowercase().as_str() {
        "true" | "yes" | "on" | "y" | "1" => Some(true),
        "false" | "no" | "off" | "n" | "0" => Some(false),
        _ => None,
    }
}

/// The `key: value` lines between the first two `---` lines. Block scalars (`>`, `|`) take the
/// indented lines that follow, joined with spaces; quotes around a value come off. Nested YAML
/// is ignored: skills only use flat keys.
fn front_matter(text: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    let mut lines = text.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return map;
    }
    let mut current: Option<(String, Vec<String>, bool)> = None;
    let finish = |current: &mut Option<(String, Vec<String>, bool)>,
                  map: &mut std::collections::HashMap<String, String>| {
        if let Some((key, parts, _)) = current.take() {
            let value = parts.join(" ").trim().to_owned();
            if !value.is_empty() {
                map.insert(key, value);
            }
        }
    };
    for line in lines {
        if line.trim_end() == "---" {
            break;
        }
        let indented = line.starts_with([' ', '\t']);
        if indented {
            if let Some((_, parts, true)) = current.as_mut() {
                parts.push(line.trim().to_owned());
            }
            continue;
        }
        finish(&mut current, &mut map);
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        let block = matches!(value.chars().next(), Some('>' | '|'));
        let value = if block {
            String::new()
        } else {
            unquote(value).to_owned()
        };
        current = Some((key.trim().to_owned(), vec![value], block));
    }
    finish(&mut current, &mut map);
    map
}

fn unquote(value: &str) -> &str {
    let value = value.trim();
    for quote in ['"', '\''] {
        if let Some(inner) = value
            .strip_prefix(quote)
            .and_then(|v| v.strip_suffix(quote))
        {
            return inner;
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn claude_commands_come_from_the_initialize_reply() {
        // Shape captured from `claude` 2.1.x: skills and built-ins arrive in one list, the hint
        // as `argumentHint` (empty when the command takes none).
        let reply = json!({"commands": [
            {"name": "compact", "description": "Clear conversation history but keep a summary in context.", "argumentHint": "<optional custom summarization instructions>"},
            {"name": "ask", "description": "Ask which skill fits (user)", "argumentHint": ""},
            {"name": "  ", "description": "nameless"},
            {"name": "Compact", "description": "again", "argumentHint": "x"},
        ]});
        let commands = reported_slash_commands(&reply);
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0].name, "compact");
        assert_eq!(
            commands[0].input,
            Some(SlashCommandInput {
                hint: "<optional custom summarization instructions>".into()
            })
        );
        assert_eq!(commands[1].input, None);
        assert_eq!(
            serde_json::to_value(&commands[1]).unwrap(),
            json!({"name": "ask", "description": "Ask which skill fits (user)"})
        );
    }

    #[test]
    fn a_folder_with_a_skill_file_is_a_skill() {
        let dir = tempfile::tempdir().unwrap();
        let skill = dir.path().join("review");
        std::fs::create_dir(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: >-\n  Review the changes\n  since a point.\ndisable-model-invocation: true\n---\n# Body\n",
        )
        .unwrap();
        let plain = dir.path().join("plain");
        std::fs::create_dir(&plain).unwrap();
        std::fs::write(plain.join("SKILL.md"), "no front matter").unwrap();
        std::fs::create_dir(dir.path().join("empty")).unwrap();
        std::fs::write(dir.path().join("loose.md"), "x").unwrap();

        let skills = scan_skills(dir.path(), "user");
        assert_eq!(skills.len(), 2);
        let review = skills.iter().find(|s| s.name == "code-review").unwrap();
        assert_eq!(
            review.description.as_deref(),
            Some("Review the changes since a point.")
        );
        assert_eq!(review.user_invocation_only, Some(true));
        assert_eq!(review.scope.as_deref(), Some("user"));
        assert!(review.path.ends_with("review/SKILL.md"));
        // No front matter: the folder names it.
        assert!(
            skills
                .iter()
                .any(|s| s.name == "plain" && s.description.is_none())
        );
    }

    #[test]
    fn front_matter_flags_follow_claudes_yaml() {
        let dir = tempfile::tempdir().unwrap();
        let hidden = dir.path().join("hidden");
        std::fs::create_dir(&hidden).unwrap();
        std::fs::write(
            hidden.join("SKILL.md"),
            "---\nname: \"hidden\"\ndescription: 'Quoted'\nuser-invocable: no\n---\n",
        )
        .unwrap();
        let skills = scan_skills(dir.path(), "project");
        assert_eq!(skills[0].name, "hidden");
        assert_eq!(skills[0].description.as_deref(), Some("Quoted"));
        assert_eq!(skills[0].user_invocable, Some(false));
        assert_eq!(skills[0].user_invocation_only, None);
    }

    #[test]
    fn a_missing_folder_has_no_skills() {
        assert!(scan_skills(Path::new("/nonexistent/skills"), "user").is_empty());
    }
}
