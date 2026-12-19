use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use protocol::{Actor, Grants, Permission};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::{Host, Url};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub(super) backend: Backend,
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

/// A native profile supplies our Rig model. An external ACP agent owns its
/// model and receives only process arguments when the stdio client starts it.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Backend {
    Native(NativeConfig),
    Stdio(StdioConfig),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NativeConfig {
    pub model: String,
    pub base_url: String,
    pub api_key_env: String,
    pub instructions: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StdioConfig {
    pub executable: PathBuf,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
}

impl NativeConfig {
    pub(super) fn credential(&self) -> Option<String> {
        std::env::var(&self.api_key_env)
            .ok()
            .filter(|value| !value.trim().is_empty())
    }

    fn validate(&self) -> Result<()> {
        let url = Url::parse(&self.base_url)?;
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
            (1..=128).contains(&self.api_key_env.len())
                && self
                    .api_key_env
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                && !self.model.trim().is_empty()
                && self.model.len() <= 256
                && (1..=65536).contains(&self.instructions.len()),
            "invalid Rig profile"
        );
        Ok(())
    }
}

impl Profile {
    pub fn available(&self) -> bool {
        match &self.backend {
            Backend::Native(config) => config.credential().is_some(),
            Backend::Stdio(_) => true,
        }
    }

    pub fn model(&self) -> Option<&str> {
        match &self.backend {
            Backend::Native(config) => Some(&config.model),
            Backend::Stdio(_) => None,
        }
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
        registry.validate()?;
        Ok(registry)
    }

    fn read(path: &Path) -> Result<Self> {
        let path = path
            .canonicalize()
            .with_context(|| format!("cannot open agent configuration {}", path.display()))?;
        let mut registry: Self = serde_json::from_slice(&std::fs::read(&path)?)
            .context("invalid agent configuration")?;
        for profile in registry.agents.values_mut() {
            if let Backend::Stdio(config) = &mut profile.backend
                && config.executable.is_relative()
                && config.executable.components().count() > 1
            {
                config.executable = path
                    .parent()
                    .context("invalid configuration path")?
                    .join(&config.executable);
            }
        }
        Ok(registry)
    }

    fn validate(&mut self) -> Result<()> {
        ensure!(self.agents.len() <= 128, "too many agents");
        for (id, profile) in &self.agents {
            ensure!(
                (1..=64).contains(&id.len())
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
                    && profile.name.as_deref().is_none_or(Actor::valid_name),
                "invalid agent {id}"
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
            match &profile.backend {
                Backend::Native(config) => config
                    .validate()
                    .with_context(|| format!("invalid native agent {id}"))?,
                Backend::Stdio(config) => ensure!(
                    !config.executable.as_os_str().is_empty(),
                    "missing ACP executable for {id}"
                ),
            }
        }
        if let Some(id) = &self.default {
            ensure!(self.agents.contains_key(id), "unknown default agent {id}");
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
        let mut info = self.info();
        info["actors"] = json!(actors);
        info
    }

    pub fn resolve(&self, id: &str) -> Result<(String, Profile)> {
        ensure!(
            !self.agents.is_empty(),
            "agent_configuration: configure an agent in ~/.config/teammates/agents.json and restart automation"
        );
        let id = if id.is_empty() {
            self.default
                .as_deref()
                .context("agent_configuration: select an agent")?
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
                    backend: Backend::Stdio(StdioConfig {
                        executable: "false".into(),
                        args: Vec::new(),
                    }),
                    allow_schedules: false,
                    peers: Vec::new(),
                    subagents: Vec::new(),
                    accept_handoffs_from: Vec::new(),
                },
            )]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn native() -> Value {
        json!({
            "kind": "native",
            "base_url": "https://provider.example/v1",
            "model": "test",
            "api_key_env": "PRIVATE_KEY",
            "instructions": "Private prompt"
        })
    }

    #[test]
    fn backend_is_required_and_exclusive() -> Result<()> {
        let stdio = json!({"kind":"stdio","executable":"reviewer"});
        let rig = native();
        let mut old = rig.clone();
        old.as_object_mut()
            .context("native fixture")?
            .remove("kind");
        for invalid in [
            old,
            json!({"command":"reviewer","args":["review"]}),
            json!({"backend":{"executable":"reviewer"}}),
            json!({"backend":{"kind":"api"}}),
            json!({"backend":{"kind":"stdio"}}),
            json!({"backend":{"kind":"stdio","command":"reviewer"}}),
            json!({"backend":stdio, "args":[]}),
            json!({"backend":rig,"command":"reviewer"}),
            json!({"backend":rig,"model":"override"}),
        ] {
            assert!(
                serde_json::from_value::<Profile>(invalid.clone()).is_err(),
                "accepted {invalid}"
            );
        }
        for key in ["model", "base_url", "api_key_env", "instructions"] {
            let mut missing = rig.clone();
            missing
                .as_object_mut()
                .context("native fixture")?
                .remove(key);
            let mut mixed = stdio.clone();
            mixed[key] = rig[key].clone();
            for backend in [missing, mixed] {
                assert!(
                    serde_json::from_value::<Profile>(json!({"backend":backend})).is_err(),
                    "accepted {backend}"
                );
            }
        }
        for (key, value) in [("executable", json!("reviewer")), ("args", json!([]))] {
            let mut mixed = rig.clone();
            mixed[key] = value;
            assert!(serde_json::from_value::<Profile>(json!({"backend":mixed})).is_err());
        }
        Ok(())
    }

    #[test]
    fn registry_validates_backends_and_keeps_configuration_private() -> Result<()> {
        let profiles = json!({"agents":{
            "review":{"backend":native(),"peers":["peer"]},
            "peer":{"backend":{"kind":"stdio","executable":"reviewer","args":["secret"]}}
        }});
        let mut registry: Registry = serde_json::from_value(profiles.clone())?;
        registry.validate()?;
        let (_, review) = registry.resolve("review")?;
        let (_, peer) = registry.resolve("peer")?;
        assert_eq!(review.model(), Some("test"));
        assert_eq!(peer.model(), None);
        assert!(peer.available());
        assert_eq!(serde_json::to_value(&review)?["backend"], native());
        assert_eq!(
            serde_json::to_value(&peer)?["backend"],
            profiles["agents"]["peer"]["backend"]
        );
        let public = registry.info_for("owner").to_string();
        for private in [
            "PRIVATE_KEY",
            "provider.example",
            "Private prompt",
            "reviewer",
            "secret",
        ] {
            assert!(!public.contains(private));
        }
        for (id, field, value) in [
            ("review", "base_url", "http://provider.example/v1"),
            ("review", "api_key_env", "bad-name"),
            ("review", "model", " "),
            ("review", "instructions", ""),
            ("peer", "executable", ""),
        ] {
            let mut invalid = profiles.clone();
            invalid["agents"][id]["backend"][field] = json!(value);
            let mut registry: Registry = serde_json::from_value(invalid)?;
            assert!(registry.validate().is_err(), "accepted invalid {field}");
        }
        let mut changed = profiles;
        changed["agents"]["review"]["backend"]["model"] = json!("updated");
        changed["agents"]["peer"]["backend"]["args"] = json!(["another"]);
        let mut registry: Registry = serde_json::from_value(changed)?;
        registry.validate()?;
        assert_ne!(
            review.revision()?,
            registry.resolve("review")?.1.revision()?
        );
        assert_ne!(peer.revision()?, registry.resolve("peer")?.1.revision()?);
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
        let agent = json!({"backend":{"kind":"stdio","executable":"./example","args":["a b"]}});
        let single = read(json!({"agents":{"one":agent}}))?;
        let (id, profile) = single.resolve("")?;
        assert_eq!(id, "one");
        assert!(!profile.grants.allow_read_file);
        let Backend::Stdio(config) = profile.backend else {
            anyhow::bail!("expected external ACP agent");
        };
        assert_eq!(
            config.executable,
            directory.path().canonicalize()?.join("example")
        );
        assert_eq!(config.args, ["a b"]);
        let backend = json!({"kind":"stdio","executable":"runner"});
        for invalid in [
            json!({"role":"human"}),
            json!({"name":" "}),
            json!({"peers":["missing"]}),
        ] {
            let mut entry = invalid;
            entry["backend"] = backend.clone();
            assert!(read(json!({"agents":{"one":entry}})).is_err());
        }
        let multi = read(json!({"agents":{"one":agent,"two":agent}}))?;
        assert_eq!(multi.info(), json!({"agents":["one","two"],"default":null}));
        let named = read(json!({"agents":{"one":{"name":"Code Reviewer","backend":backend}}}))?;
        let Backend::Stdio(config) = named.resolve("one")?.1.backend else {
            anyhow::bail!("expected external ACP agent");
        };
        assert_eq!(config.executable, Path::new("runner"));
        assert!(config.args.is_empty());
        let info = named.info_for("owner");
        assert_eq!(info["actors"]["one"]["name"], "Code Reviewer");
        assert_eq!(
            info["actors"]["one"]["id"],
            single.info_for("owner")["actors"]["one"]["id"]
        );
        assert!(multi.resolve("").is_err());
        assert!(multi.resolve("three").is_err());
        assert!(read(json!({"agents":{"bad id":agent}})).is_err());
        assert!(read(json!({"default":"two","agents":{"one":agent}})).is_err());
        assert!(Registry::default().resolve("").is_err());
        Ok(())
    }
}
