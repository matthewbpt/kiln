//! The skills Codex reports for a folder (`skills/list`), as a probe of the adapter returns them.
//! `skills_list.json` is what Codex 0.177.4 answered for two folders, with a plugin installed of
//! which one skill was switched off; most of the machine's own skills are left out.

use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use kiln_providers::codex::{CodexAdapter, CodexAdapterConfig};
use kiln_providers::error::Result;
use kiln_providers::models::ProviderSkill;
use kiln_providers::transport::{LaunchSpec, Launcher, Transport};
use serde_json::{Value, json};
use tokio::sync::mpsc;

const SKILLS_LIST: &str = include_str!("fixtures/codex/skills_list.json");

/// How the app-server answers `skills/list`.
#[derive(Clone)]
enum Skills {
    Reply(Value),
    Refuse,
    Silence,
}

/// An app-server with one model, and what it was asked and launched with.
#[derive(Clone)]
struct AppServer {
    skills: Skills,
    asked: Arc<Mutex<Vec<Value>>>,
    launches: Arc<Mutex<Vec<LaunchSpec>>>,
}

impl AppServer {
    fn new(skills: Skills) -> Self {
        AppServer {
            skills,
            asked: Arc::default(),
            launches: Arc::default(),
        }
    }

    /// Answers as recorded, for the folders asked about.
    fn recorded() -> Self {
        Self::new(Skills::Reply(serde_json::from_str(SKILLS_LIST).unwrap()))
    }

    fn adapter(&self) -> CodexAdapter {
        let config = CodexAdapterConfig {
            env: vec![("CODEX_HOME".into(), "/codex-home".into())],
            ..CodexAdapterConfig::default()
        };
        CodexAdapter::new(config, Arc::new(self.clone()))
    }

    fn answer(&self, frame: &Value) -> Option<Value> {
        let result = match frame["method"].as_str()? {
            "initialize" => json!({"userAgent": "T3 Code/0.177.4"}),
            "model/list" => json!({"data": [{"model": "gpt-6-luna", "displayName": "Luna"}]}),
            "account/rateLimits/read" => {
                json!({"rateLimits": {"planType": "plus", "primary": {"usedPercent": 5.0}}})
            }
            "skills/list" => {
                self.asked.lock().unwrap().push(frame["params"].clone());
                match &self.skills {
                    Skills::Reply(reply) => reply.clone(),
                    Skills::Refuse => {
                        let error =
                            json!({"code": -32600, "message": "unknown variant `skills/list`"});
                        return Some(json!({"id": frame["id"], "error": error}));
                    }
                    Skills::Silence => return None,
                }
            }
            _ => return None,
        };
        (!frame["id"].is_null()).then(|| json!({"id": frame["id"], "result": result}))
    }
}

#[async_trait]
impl Launcher for AppServer {
    async fn launch(&self, spec: LaunchSpec) -> Result<Transport> {
        self.launches.lock().unwrap().push(spec);
        let (outbound, mut requests) = mpsc::channel::<Value>(16);
        let (replies, inbound) = mpsc::channel(16);
        let server = self.clone();
        tokio::spawn(async move {
            while let Some(frame) = requests.recv().await {
                if let Some(reply) = server.answer(&frame)
                    && replies.send(reply).await.is_err()
                {
                    return;
                }
            }
        });
        Ok(Transport::new(outbound, inbound, Box::new(())))
    }
}

fn names(skills: &[ProviderSkill]) -> Vec<&str> {
    skills.iter().map(|skill| skill.name.as_str()).collect()
}

#[tokio::test]
async fn a_probe_returns_the_skills_codex_reports_for_the_folder() {
    let codex = AppServer::recorded();
    let probe = codex.adapter().probe(Path::new("/src/work")).await.unwrap();

    // The shared app-server outlives a probe, so it is told to read the folders again.
    assert_eq!(
        *codex.asked.lock().unwrap(),
        [json!({"cwds": ["/src/work"], "forceReload": true})]
    );
    let launches = codex.launches.lock().unwrap();
    assert_eq!(launches.len(), 1);
    assert!(
        launches[0]
            .env
            .contains(&("CODEX_HOME".into(), "/codex-home".into()))
    );
    assert_eq!(
        serde_json::to_value(&probe.skills).unwrap(),
        json!([
            {"name": "deploy", "description": "Deploy it", "scope": "repo", "enabled": true,
             "path": "/src/work/.agents/skills/deploy/SKILL.md"},
            {"name": "herdr", "scope": "user", "enabled": true,
             "description": "Control Herdr, a terminal multiplexer for coding agents.",
             "path": "/home/dev/.agents/skills/herdr/SKILL.md"},
            {"name": "mattpocock-skills:hidden", "description": "A switched-off skill.",
             "scope": "user", "enabled": false,
             "path": "/codex-home/plugins/cache/kiln-fixture/mattpocock-skills/1.0.0/skills/hidden/SKILL.md"},
            {"name": "mattpocock-skills:to-spec", "scope": "user", "enabled": true,
             "description": "Turn the conversation into a spec.",
             "path": "/codex-home/plugins/cache/kiln-fixture/mattpocock-skills/1.0.0/skills/to-spec/SKILL.md"},
            {"name": "skill-creator", "displayName": "Skill Creator",
             "description": "Create or update a Codex skill with appropriately scoped instructions and any needed supporting resources.",
             "shortDescription": "Create or update a skill", "scope": "system", "enabled": true,
             "path": "/codex-home/skills/.system/skill-creator/SKILL.md"},
        ])
    );
}

#[tokio::test]
async fn each_folder_gets_its_own_skills() {
    let codex = AppServer::recorded();
    let adapter = codex.adapter();
    let work = adapter.skills(Path::new("/src/work")).await.unwrap();
    let other = adapter.skills(Path::new("/src/other")).await.unwrap();
    assert!(names(&work).contains(&"deploy") && !names(&work).contains(&"lint"));
    assert!(names(&other).contains(&"lint") && !names(&other).contains(&"deploy"));
    // One app-server answers for both.
    assert_eq!(codex.launches.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn an_answer_that_spells_the_folder_differently_still_counts() {
    // `parseCodexSkillsListResponse`: without an entry for the folder, every entry's skills.
    let reply = json!({"data": [{"cwd": "/private/src/work", "errors": [], "skills": [
        {"name": "deploy", "description": "", "path": "/p/SKILL.md", "scope": "repo", "enabled": true}
    ]}]});
    let codex = AppServer::new(Skills::Reply(reply));
    let skills = codex
        .adapter()
        .skills(Path::new("/src/work"))
        .await
        .unwrap();
    assert_eq!(names(&skills), ["deploy"]);
    assert_eq!(skills[0].description, None);
}

#[tokio::test(start_paused = true)]
async fn a_codex_that_cannot_list_skills_still_reports_the_rest() {
    for skills in [
        Skills::Refuse,
        Skills::Silence,
        Skills::Reply(json!({"unexpected": true})),
    ] {
        let codex = AppServer::new(skills);
        let probe = codex.adapter().probe(Path::new("/src/work")).await.unwrap();
        assert_eq!(probe.skills, []);
        assert_eq!(probe.models[0].slug, "gpt-6-luna");
        assert!(probe.usage.is_some());
    }
}
