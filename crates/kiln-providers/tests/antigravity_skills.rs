//! Antigravity's skill discovery, against T3's `AntigravitySkills.test.ts` fixtures in homes,
//! profiles and workspaces of their own.

use std::path::{Path, PathBuf};

use kiln_providers::antigravity::skills::{Folders, discover};
use kiln_providers::models::ProviderSkill;
use serde_json::{Value, json};

struct Machine {
    _root: tempfile::TempDir,
    cwd: PathBuf,
    home: PathBuf,
    profile: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let [cwd, home, profile] = ["workspace", "home", "profile"].map(|n| root.path().join(n));
        Machine {
            _root: root,
            cwd,
            home,
            profile,
        }
    }

    fn skills(&self) -> Result<Vec<ProviderSkill>, String> {
        discover(&Folders {
            cwd: Some(&self.cwd),
            user_home: &self.home,
            profile: &self.profile,
        })
        .map_err(|error| error.to_string())
    }

    fn names(&self) -> Vec<String> {
        self.skills().unwrap().into_iter().map(|s| s.name).collect()
    }

    fn display_names(&self) -> Vec<String> {
        let skills = self.skills().unwrap();
        skills.into_iter().filter_map(|s| s.display_name).collect()
    }
}

fn write(path: &Path, contents: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn skill(directory: &Path, contents: &str) -> String {
    let path = directory.join("SKILL.md");
    write(&path, contents);
    path.display().to_string()
}

fn named(directory: &Path, name: &str) -> String {
    skill(
        directory,
        &format!("---\nname: {name}\ndescription: From {name}.\n---\n"),
    )
}

#[test]
fn the_native_roots_are_read_with_names_descriptions_paths_and_scopes() {
    let m = Machine::new();
    let roots = [
        (m.home.join(".gemini/config/skills"), "user"),
        (m.cwd.join(".gemini/skills"), "project"),
        (m.home.join(".gemini/antigravity-cli/skills"), "user"),
        (m.cwd.join(".agents/skills"), "project"),
        (m.cwd.join(".agent/skills"), "project"),
    ];
    let mut expected = Vec::new();
    for (index, (root, scope)) in roots.iter().enumerate() {
        // YAML's own numbers stay text.
        let name = if index == 0 {
            "2026".to_owned()
        } else {
            format!("review-{index}")
        };
        let description = if index == 1 {
            "1.0".to_owned()
        } else {
            format!("Review changes in root {index}.")
        };
        let path = skill(
            &root.join(&name),
            &format!("---\nname: {name}\ndescription: {description}\n---\n# Review\n"),
        );
        expected.push(
            json!({"name": name, "description": description, "path": path,
            "scope": scope, "enabled": true}),
        );
    }
    // `.agents/skills` is a project's, never the user's.
    named(&m.home.join(".agents/skills/global"), "global");

    assert_eq!(
        serde_json::to_value(m.skills().unwrap()).unwrap(),
        Value::from(expected)
    );
}

#[test]
fn the_first_root_keeps_a_name_and_the_list_is_in_locale_order() {
    let m = Machine::new();
    let first = named(&m.home.join(".gemini/config/skills/x"), "deploy");
    named(&m.cwd.join(".gemini/skills/x"), "deploy");
    named(&m.cwd.join(".agents/skills/x"), "deploy");
    named(&m.cwd.join(".agents/skills/b"), "Zeta");
    // No name: the file names it.
    skill(
        &m.cwd.join(".agents/skills/c"),
        "---\ndescription: d\n---\n",
    );

    for (folder, name) in ["e.f", "e-f", "e_f", "éa", "ez", "E"].iter().enumerate() {
        named(&m.cwd.join(format!(".agents/skills/{folder}")), name);
    }

    assert_eq!(
        m.names(),
        [
            "deploy", "E", "e_f", "e-f", "e.f", "éa", "ez", "SKILL", "Zeta"
        ]
    );
    assert_eq!(m.skills().unwrap()[0].path, first);
}

#[test]
fn a_root_that_is_itself_a_skill_is_one_unless_it_is_an_agents_collection() {
    let m = Machine::new();
    named(&m.cwd.join(".gemini/skills"), "root-skill");
    named(&m.cwd.join(".gemini/skills/child"), "hidden-child");
    named(&m.cwd.join(".agents/skills"), "never");
    named(&m.cwd.join(".agents/skills/child"), "agent-child");
    // Deeper folders are not searched, and front matter that is not a skill's is passed over.
    named(&m.cwd.join(".agents/skills/group/nested"), "nested");
    skill(&m.cwd.join(".agents/skills/plain"), "no front matter");
    skill(
        &m.cwd.join(".agents/skills/broken"),
        "---\nname: a: b\n---\n",
    );
    skill(&m.cwd.join(".agents/skills/list"), "---\nname: [a]\n---\n");
    skill(
        &m.cwd.join(".agents/skills/spaced"),
        "---\nname: ' spaced'\n---\n",
    );

    assert_eq!(m.names(), ["agent-child", "root-skill"]);
}

#[test]
fn enabled_plugins_of_the_profile_offer_their_default_and_declared_skills() {
    let m = Machine::new();
    let plugins = m.profile.join("config/plugins");
    for plugin in ["demo", "off", "solo"] {
        let name = format!("{plugin}-skill");
        named(&plugins.join(plugin).join("skills").join(&name), &name);
    }
    write(
        &plugins.join("demo/.antigravity-plugin/plugin.json"),
        &json!({"name": "demo",
            "skills": ["./engineering", "skills/cat/listed", "./files/by-file/SKILL.md"]})
        .to_string(),
    );
    write(
        &plugins.join("demo/plugin.json"),
        &json!({"name": "demo", "skills": ["./shadowed"]}).to_string(),
    );
    for (folder, name) in [
        ("engineering/collected", "demo-collected"),
        ("skills/cat/listed", "demo-listed"),
        ("skills/cat/unlisted", "demo-unlisted"),
        ("files/by-file", "demo-by-file"),
        ("shadowed/ignored", "demo-shadowed"),
    ] {
        named(&plugins.join("demo").join(folder), name);
    }
    write(&plugins.join("off/plugin.json"), "{}");
    write(
        &plugins.join("solo/plugin.json"),
        &format!("\u{feff}{}", json!({"name": "solo", "skills": "./only"})),
    );
    named(&plugins.join("solo/only/solo-only"), "solo-only");
    write(
        &m.profile.join("config/config.json"),
        &json!({"plugins": {"off": {"enabled": false}}}).to_string(),
    );

    assert_eq!(
        m.display_names(),
        [
            "demo:demo-by-file",
            "demo:demo-collected",
            "demo:demo-listed",
            "demo:demo-skill",
            "solo:solo-only",
            "solo:solo-skill",
        ]
    );
    // The name a prompt writes stays the skill's own.
    assert!(m.names().contains(&"demo-listed".to_owned()));
}

#[test]
fn a_plugin_its_manifest_disables_is_offered_only_when_config_enables_it() {
    let m = Machine::new();
    let plugins = m.profile.join("config/plugins");
    for (plugin, manifest) in [
        ("ok", json!({"name": "ok"})),
        ("off", json!({"name": "off", "disabled": true})),
        ("back", json!({"name": "back", "disabled": true})),
        (
            "spec",
            json!({"$schema": "https://agent-plugins.org/schemas/1", "skills": "./more"}),
        ),
        ("bad", json!({"disabled": "no"})),
    ] {
        let name = format!("{plugin}-skill");
        named(&plugins.join(plugin).join("skills").join(&name), &name);
        write(
            &plugins.join(plugin).join("plugin.json"),
            &manifest.to_string(),
        );
    }
    named(&plugins.join("spec/more/extra"), "spec-extra");
    named(&plugins.join("unlisted/skills/x"), "no-manifest");
    write(
        &m.profile.join("config/config.json"),
        &json!({"plugins": {"back": {"enabled": true}}}).to_string(),
    );

    assert_eq!(
        m.display_names(),
        ["back:back-skill", "ok:ok-skill", "spec:spec-skill"]
    );
}

#[cfg(unix)]
#[test]
fn linked_skill_folders_are_followed_and_loops_passed_over() {
    use std::os::unix::fs::symlink;

    let m = Machine::new();
    let shared = m.home.join("shared-review");
    skill(&shared, "---\nname: review\n---\n");
    let root = m.cwd.join(".agents/skills");
    std::fs::create_dir_all(&root).unwrap();
    symlink(&shared, root.join("review")).unwrap();
    symlink(root.join("loop"), root.join("loop")).unwrap();
    symlink(m.home.join("gone"), root.join("dangling")).unwrap();

    let skills = m.skills().unwrap();
    assert_eq!(skills.len(), 1);
    assert_eq!(
        skills[0].path,
        root.join("review/SKILL.md").display().to_string()
    );
}

#[test]
fn only_front_matter_counts_against_the_limits() {
    let m = Machine::new();
    let root = m.cwd.join(".agents/skills");
    skill(
        &root.join("large-body"),
        &format!("---\nname: large-body\n---\n{}", "x".repeat(2_000_000)),
    );
    assert_eq!(m.names(), ["large-body"]);

    let path = skill(
        &root.join("oversized"),
        &format!(
            "---\nname: oversized\ndescription: {}\n---\n",
            "x".repeat(1_000_000)
        ),
    );
    let failure = m.skills().unwrap_err();
    assert!(failure.contains("scan limit"), "{failure}");
    assert!(failure.contains(&path), "{failure}");
}

#[test]
fn more_entries_than_the_scan_allows_fail_it() {
    let m = Machine::new();
    let root = m.cwd.join(".agents/skills");
    std::fs::create_dir_all(&root).unwrap();
    for n in 0..=10_000 {
        std::fs::write(root.join(n.to_string()), "").unwrap();
    }
    assert!(m.skills().unwrap_err().contains("scan limit"));
}

#[test]
fn skills_json_declarations_are_read_with_filters_and_inheritance() {
    let m = Machine::new();
    let shared = m.home.join(".agents/skills");
    let kept = skill(
        &shared.join("yagni"),
        "---\nname: yagni\ndescription: Keep it simple.\n---\n",
    );
    let experimental = skill(
        &shared.join("experimental-draft"),
        "---\nname: experimental-draft\n---\n",
    );
    let inherited = m.home.join("inherited-skills");
    let linter = skill(&inherited.join("linter"), "---\nname: linter\n---\n");
    skill(&inherited.join("skipped"), "---\nname: skipped\n---\n");
    skill(
        &inherited.join("lint-draft"),
        "---\nname: lint-draft\n---\n",
    );
    let project = m.cwd.join("tools/skills");
    let deploy = skill(&project.join("deploy"), "---\nname: deploy\n---\n");
    skill(&project.join("internal"), "---\nname: internal\n---\n");
    let release = skill(&project.join("public"), "---\nname: release\n---\n");
    skill(&project.join("excluded"), "---\nname: excluded-root\n---\n");
    let explicit = project.join("explicit");
    skill(&explicit.join("child"), "---\nname: not-discovered\n---\n");
    write(&explicit.join("SKILL.MD"), "---\n---\n");
    // agy does not expand `~`.
    skill(
        &m.home.join("tilde-skills/tilde"),
        "---\nname: tilde\n---\n",
    );

    let global = m.home.join(".gemini/config");
    let inherited_config = m.home.join("shared-skills.json");
    write(
        &inherited_config,
        &json!({"inherits": [{"path": global.join("skills.json")}],
            "entries": [{"path": inherited}]})
        .to_string(),
    );
    write(
        &global.join("skills.json"),
        &json!({"inherits": [{"path": inherited_config, "include_only": ["linter", "lint-.*"]}],
            "entries": [{"path": shared, "exclude": ["experimental-.*"]}, {"path": "~/tilde-skills"}]})
        .to_string(),
    );
    write(
        &m.cwd.join(".agents/skills.json"),
        &json!({"entries": null,
            "inherits": [{"path": "workspace-skills.json", "include_only": null}]})
        .to_string(),
    );
    write(
        &m.cwd.join("workspace-skills.json"),
        &json!({"inherits": null, "entries": [
            {"path": "tools/skills/deploy/SKILL.md", "exclude": null},
            {"path": "tools/skills/internal/SKILL.md", "exclude": ["internal"]},
            {"path": "tools/skills/public", "include_only": ["public"]},
            {"path": "tools/skills/excluded", "exclude": ["excluded"]},
            {"path": "tools/skills/excluded", "include_only": ["public"]},
            {"path": "tools/skills/explicit"},
        ]})
        .to_string(),
    );

    let found: Vec<(String, String, String)> = m
        .skills()
        .unwrap()
        .into_iter()
        .map(|s| (s.name, s.path, s.scope.unwrap()))
        .collect();
    let expected = [
        ("deploy", deploy, "project"),
        ("experimental-draft", experimental, "user"),
        ("linter", linter, "user"),
        ("release", release, "project"),
        ("yagni", kept, "user"),
    ]
    .map(|(name, path, scope)| (name.to_owned(), path, scope.to_owned()));
    assert_eq!(found, expected);
}

#[test]
fn inheritance_stops_at_ten_and_the_profiles_manifest_comes_before_the_users() {
    let m = Machine::new();
    for n in 0..=12 {
        named(&m.home.join(format!("declared/{n}")), &format!("at-{n:02}"));
        write(
            &m.home.join(format!("chain/{n}.json")),
            &json!({"inherits": [{"path": format!("{}.json", n + 1)}],
                "entries": [{"path": m.home.join(format!("declared/{n}"))}]})
            .to_string(),
        );
    }
    write(
        &m.cwd.join(".agent/skills.json"),
        &json!({"inherits": [{"path": m.home.join("chain/0.json")}]}).to_string(),
    );
    let mine = named(&m.home.join("profile-says/x"), "shared");
    named(&m.home.join("user-says/x"), "shared");
    write(
        &m.profile.join("config/skills.json"),
        &json!({"entries": [{"path": m.home.join("profile-says")}]}).to_string(),
    );
    write(
        &m.home.join(".gemini/config/skills.json"),
        &json!({"entries": [{"path": m.home.join("user-says")}]}).to_string(),
    );

    let skills = m.skills().unwrap();
    let chained = skills.iter().filter(|s| s.name.starts_with("at-")).count();
    assert_eq!(chained, 10);
    assert_eq!(
        skills.iter().find(|s| s.name == "shared").unwrap().path,
        mine
    );
}

#[test]
fn without_a_workspace_only_the_users_and_the_profiles_skills_are_offered() {
    let m = Machine::new();
    assert_eq!(m.names(), Vec::<String>::new());
    named(&m.home.join(".gemini/config/skills/mine"), "mine");
    named(&m.cwd.join(".agents/skills/theirs"), "theirs");
    write(
        &m.cwd.join(".agents/skills.json"),
        &json!({"entries": [{"path": ".agents/skills"}]}).to_string(),
    );

    let skills = discover(&Folders {
        cwd: None,
        user_home: &m.home,
        profile: &m.profile,
    })
    .unwrap();
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].name, "mine");
}
