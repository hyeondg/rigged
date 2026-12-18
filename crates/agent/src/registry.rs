use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use protocol::{Actor, Grants, Permission};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::{Host, Url};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) command: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) args: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) base_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) api_key_env: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) instructions: String,
    #[serde(flatten)]
    pub grants: Grants,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_schedules: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accept_handoffs_from: Vec<String>,
}

impl Profile {
    pub fn available(&self) -> bool {
        self.command.is_some() || self.credential().is_some()
    }

    pub fn actor(&self, replica: &str, id: &str) -> Actor {
        Actor::agent(replica, id, self.name.as_deref()).with_grants(self.grants.clone())
    }

    pub fn grants(&self) -> Grants {
        self.grants.clone().effective()
    }

    pub fn restrict(&mut self, limit: usize) {
        if limit == 0 {
            self.peers.clear();
            self.subagents.clear();
        } else {
            self.peers.retain(|id| {
                self.grants.decision(Permission::Message, id) != protocol::ToolPermissionMode::Deny
            });
            self.subagents.retain(|id| {
                self.grants.decision(Permission::SpawnAgent, id)
                    != protocol::ToolPermissionMode::Deny
            });
        }
    }

    pub fn restrict_to(&mut self, source: Grants) {
        self.restrict(0);
        self.grants = self.grants.clone().intersect(source);
    }

    pub(crate) fn credential(&self) -> Option<String> {
        std::env::var(&self.api_key_env)
            .ok()
            .filter(|value| !value.trim().is_empty())
    }

    pub fn revision(&self) -> Result<String> {
        Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(self)?)))
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registry {
    default: Option<String>,
    agents: BTreeMap<String, Profile>,
}

impl Registry {
    pub fn load() -> Result<Self> {
        let path = std::env::var_os("TEAMMATES_ACP_CONFIG").map(PathBuf::from);
        let mut registry = if let Some(path) = path {
            Self::read(&path)?
        } else if let Some(home) = std::env::var_os("HOME") {
            let path = PathBuf::from(home).join(".config/teammates/agents.json");
            if path.try_exists()? {
                Self::read(&path)?
            } else {
                Self::default()
            }
        } else {
            Self::default()
        };
        // Preserve existing actor UUIDs and stored delegation targets on upgrade.
        if let Some(path) = std::env::var_os("TEAMMATES_NATIVE_CONFIG") {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Legacy {
                profiles: BTreeMap<String, Profile>,
            }
            let legacy: Legacy = serde_json::from_slice(&std::fs::read(path)?)?;
            for (id, profile) in legacy.profiles {
                ensure!(
                    profile.command.is_none(),
                    "legacy profiles cannot launch commands"
                );
                ensure!(
                    registry
                        .agents
                        .insert(format!("native:{id}"), profile)
                        .is_none(),
                    "duplicate agent profile"
                );
            }
        }
        registry.validate()?;
        Ok(registry)
    }

    fn read(path: &Path) -> Result<Self> {
        let path = path
            .canonicalize()
            .with_context(|| format!("cannot open ACP configuration {}", path.display()))?;
        let mut registry: Self = serde_json::from_slice(&std::fs::read(&path)?)
            .context("invalid ACP agent configuration")?;
        for profile in registry.agents.values_mut() {
            if let Some(command) = &mut profile.command
                && command.is_relative()
                && command.components().count() > 1
            {
                *command = path
                    .parent()
                    .context("invalid configuration path")?
                    .join(&*command);
            }
        }
        Ok(registry)
    }

    fn validate(&mut self) -> Result<()> {
        ensure!(self.agents.len() <= 128, "too many ACP agents");
        for (id, profile) in &self.agents {
            let name = id.strip_prefix("native:").unwrap_or(id);
            ensure!(
                (1..=64).contains(&name.len())
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
                    && profile.name.as_deref().is_none_or(Actor::valid_name),
                "invalid ACP agent {id}"
            );
            for targets in [
                &profile.peers,
                &profile.subagents,
                &profile.accept_handoffs_from,
            ] {
                ensure!(
                    targets.len() <= self.agents.len()
                        && targets
                            .iter()
                            .all(|target| target != id && self.agents.contains_key(target)),
                    "invalid coordination target for {id}"
                );
            }
            if let Some(command) = &profile.command {
                ensure!(
                    !command.as_os_str().is_empty()
                        && profile.model.is_empty()
                        && profile.api_key_env.is_empty()
                        && profile.base_url.is_empty()
                        && profile.instructions.is_empty(),
                    "expected a command or a Rig endpoint for {id}"
                );
                continue;
            }
            ensure!(profile.args.is_empty(), "args require a command");
            let url = Url::parse(&profile.base_url)?;
            let local = match url.host() {
                Some(Host::Ipv4(ip)) => ip.is_loopback(),
                Some(Host::Ipv6(ip)) => ip.is_loopback(),
                _ => false,
            };
            ensure!(
                url.host().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.fragment().is_none()
                    && url.query().is_none()
                    && (url.scheme() == "https" || (url.scheme() == "http" && local)),
                "invalid Rig provider endpoint"
            );
            ensure!(
                (1..=128).contains(&profile.api_key_env.len())
                    && profile
                        .api_key_env
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                    && !profile.model.trim().is_empty()
                    && profile.model.len() <= 256
                    && (1..=65536).contains(&profile.instructions.len()),
                "invalid Rig profile"
            );
        }
        if let Some(id) = &self.default {
            ensure!(
                self.agents.contains_key(id),
                "unknown default ACP agent {id}"
            );
        } else if self.agents.len() == 1 {
            self.default = self.agents.keys().next().cloned();
        }
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<&Profile> {
        self.agents.get(id)
    }

    pub fn profiles(&self) -> impl Iterator<Item = (&String, &Profile)> {
        self.agents.iter()
    }

    pub fn info(&self) -> Value {
        json!({"agents":self.agents.keys().collect::<Vec<_>>(),"default":self.default})
    }

    pub fn info_for(&self, replica: &str) -> Value {
        let actors = self
            .agents
            .iter()
            .map(|(id, profile)| (id, profile.actor(replica, id)))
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

    pub fn resolve(&self, id: &str) -> Result<(String, Profile)> {
        ensure!(
            !self.agents.is_empty(),
            "agent_configuration: configure an ACP agent in ~/.config/teammates/agents.json and restart the ACP client"
        );
        let id = if id.is_empty() {
            self.default
                .as_deref()
                .context("agent_configuration: select an ACP agent")?
        } else {
            id
        };
        let profile = self
            .agents
            .get(id)
            .with_context(|| format!("unknown_agent: {id}"))?;
        Ok((id.to_owned(), profile.clone()))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture() -> Self {
        Self {
            default: Some("teammates".into()),
            agents: BTreeMap::from([(
                "teammates".into(),
                Profile {
                    grants: Grants {
                        allow_read_file: true,
                        allow_read_context: true,
                        ..Grants::HUMAN
                    },
                    name: None,
                    command: Some("false".into()),
                    ..Profile::default()
                },
            )]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_configuration_is_unambiguous_and_credentials_are_private() -> Result<()> {
        let rig = json!({
            "base_url": "https://provider.example/v1",
            "model": "test",
            "api_key_env": "PRIVATE_KEY",
            "instructions": "Private prompt",
            "peers": ["peer"]
        });
        let mut profiles: Registry = serde_json::from_value(json!({
            "agents":{"review":rig, "peer":{"command":"reviewer","args":["secret"]}}
        }))?;
        profiles.validate()?;
        let public = profiles.info_for("owner").to_string();
        for private in [
            "PRIVATE_KEY",
            "provider.example",
            "Private prompt",
            "secret",
        ] {
            assert!(!public.contains(private));
        }
        for (key, value) in [
            ("command", json!("reviewer")),
            ("base_url", json!("http://provider.example/v1")),
            ("peers", json!(["unknown"])),
            ("instructions", json!("")),
        ] {
            let mut entry = rig.clone();
            entry[key] = value;
            let mut profiles: Registry = serde_json::from_value(json!({
                "agents":{"review":entry,"peer":{"command":"reviewer"}}
            }))?;
            assert!(profiles.validate().is_err(), "accepted invalid {key}");
        }
        Ok(())
    }

    #[test]
    fn default_is_implicit_only_for_one_agent() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("agents.json");
        let read = |config: Value| -> Result<Registry> {
            std::fs::write(&path, config.to_string())?;
            let mut registry = Registry::read(&path)?;
            registry.validate()?;
            Ok(registry)
        };
        let agent = json!({"command":"./example","args":["private"]});
        let single = read(json!({"agents":{"one":agent}}))?;
        assert_eq!(single.resolve("")?.0, "one");
        assert!(
            single
                .resolve("one")?
                .1
                .command
                .as_ref()
                .is_some_and(|p| p.is_absolute())
        );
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
