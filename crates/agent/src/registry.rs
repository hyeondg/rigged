use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use protocol::{Actor, Grants};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    #[serde(flatten)]
    grants: Grants,
    pub name: Option<String>,
    pub command: PathBuf,
    #[serde(default)]
    pub args: Vec<String>,
}

impl Command {
    pub fn actor(&self, replica: &str, id: &str) -> Actor {
        Actor::agent(replica, id, self.name.as_deref()).with_grants(self.grants.clone())
    }

    pub fn grants(&self) -> Grants {
        self.grants.clone().effective()
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registry {
    default: Option<String>,
    agents: BTreeMap<String, Command>,
}

impl Registry {
    pub fn load() -> Result<Self> {
        if let Some(path) = std::env::var_os("TEAMMATES_ACP_CONFIG") {
            return Self::read(Path::new(&path));
        }
        let Some(home) = std::env::var_os("HOME") else {
            return Ok(Self::default());
        };
        let path = PathBuf::from(home).join(".config/teammates/agents.json");
        if path.try_exists()? {
            Self::read(&path)
        } else {
            Ok(Self::default())
        }
    }

    fn read(path: &Path) -> Result<Self> {
        let path = path
            .canonicalize()
            .with_context(|| format!("cannot open ACP configuration {}", path.display()))?;
        let mut registry: Self = serde_json::from_slice(&std::fs::read(&path)?)
            .context("invalid ACP agent configuration")?;
        ensure!(registry.agents.len() <= 128, "too many ACP agents");
        for (id, agent) in &mut registry.agents {
            ensure!(
                (1..=64).contains(&id.len())
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)),
                "invalid ACP agent id {id}"
            );
            ensure!(
                agent.name.as_deref().is_none_or(Actor::valid_name),
                "invalid ACP agent name for {id}"
            );
            ensure!(
                !agent.command.as_os_str().is_empty(),
                "empty command for {id}"
            );
            if agent.command.is_relative() && agent.command.components().count() > 1 {
                agent.command = path
                    .parent()
                    .context("invalid configuration path")?
                    .join(&agent.command);
            }
        }
        if let Some(id) = &registry.default {
            ensure!(
                registry.agents.contains_key(id),
                "unknown default ACP agent {id}"
            );
        } else if registry.agents.len() == 1 {
            registry.default = registry.agents.keys().next().cloned();
        }
        Ok(registry)
    }

    pub fn info(&self) -> Value {
        json!({"agents":self.agents.keys().collect::<Vec<_>>(),"default":self.default})
    }

    pub fn info_for(&self, replica: &str) -> Value {
        let actors = self
            .agents
            .iter()
            .map(|(id, command)| (id, command.actor(replica, id)))
            .collect::<BTreeMap<_, _>>();
        let access = actors
            .iter()
            .map(|(id, actor)| (id, actor.access_metadata()))
            .collect::<BTreeMap<_, _>>();
        let mut info = self.info();
        info["access"] = json!(access);
        info["actors"] = json!(actors);
        info
    }

    pub fn resolve(&self, id: &str) -> Result<(String, Command)> {
        ensure!(
            !self.agents.is_empty(),
            "agent_configuration: configure an ACP agent in ~/.config/teammates/agents.json and restart the owner"
        );
        let id = if id.is_empty() {
            self.default
                .as_deref()
                .context("agent_configuration: select an ACP agent")?
        } else {
            id
        };
        let command = self
            .agents
            .get(id)
            .with_context(|| format!("unknown_agent: {id}"))?;
        Ok((id.to_owned(), command.clone()))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture() -> Self {
        Self {
            default: Some("teammates".into()),
            agents: BTreeMap::from([(
                "teammates".into(),
                Command {
                    grants: Grants {
                        allow_read_file: true,
                        allow_read_context: true,
                        ..Grants::HUMAN
                    },
                    name: None,
                    command: "false".into(),
                    args: Vec::new(),
                },
            )]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_implicit_only_for_one_agent() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("agents.json");
        let read = |config: Value| -> Result<Registry> {
            std::fs::write(&path, config.to_string())?;
            Registry::read(&path)
        };
        let agent = json!({"command":"./example","args":["private"]});
        let single = read(json!({"agents":{"one":agent}}))?;
        assert_eq!(single.resolve("")?.0, "one");
        assert!(single.resolve("one")?.1.command.is_absolute());
        assert!(!single.resolve("one")?.1.grants.allow_read_file);
        assert!(read(json!({"agents":{"one":{"command":"runner","role":"human"}}})).is_err());
        let multi = read(json!({"agents":{"one":agent,"two":agent}}))?;
        assert_eq!(multi.info(), json!({"agents":["one","two"],"default":null}));
        let named = read(
            json!({"agents":{"one":{"name":"Code Reviewer","command":"runner","args":["secret"]}}}),
        )?;
        let info = named.info_for("owner");
        assert_eq!(info["actors"]["one"]["name"], "Code Reviewer");
        assert_eq!(
            info["actors"]["one"]["id"],
            single.info_for("owner")["actors"]["one"]["id"]
        );
        assert!(!info.to_string().contains("secret"));
        assert!(read(json!({"agents":{"one":{"name":" ","command":"runner"}}})).is_err());
        assert!(multi.resolve("").is_err());
        assert!(multi.resolve("three").is_err());
        assert!(read(json!({"agents":{"bad id":agent}})).is_err());
        assert!(read(json!({"default":"two","agents":{"one":agent}})).is_err());
        assert!(Registry::default().resolve("").is_err());
        Ok(())
    }
}
