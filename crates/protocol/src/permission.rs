use std::collections::BTreeMap;

use anyhow::Result;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

/// Paths are project-relative. Coordination tools match the destination profile ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    ReadFile,
    #[serde(alias = "memory_for_file")]
    ReadContext,
    #[serde(alias = "propose_patch")]
    ProposeEdit,
    Message,
    SpawnAgent,
}

/// A deny from either participant takes precedence over confirmation and approval.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolPermissionMode {
    Allow,
    #[default]
    Confirm,
    Deny,
}

use ToolPermissionMode::{Allow, Confirm, Deny};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pattern {
    pattern: String,
    #[serde(default)]
    case_sensitive: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "Pattern")]
struct Rule {
    #[serde(flatten)]
    pattern: Pattern,
    #[serde(skip)]
    regex: Regex,
}

impl PartialEq for Rule {
    fn eq(&self, other: &Self) -> bool {
        self.pattern == other.pattern
    }
}
impl Eq for Rule {}

impl TryFrom<Pattern> for Rule {
    type Error = anyhow::Error;

    fn try_from(pattern: Pattern) -> Result<Self> {
        let regex = RegexBuilder::new(&pattern.pattern)
            .case_insensitive(!pattern.case_sensitive)
            .build()?;
        Ok(Self { pattern, regex })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ToolRules {
    #[serde(alias = "default_mode", skip_serializing_if = "Option::is_none")]
    default: Option<ToolPermissionMode>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    always_deny: Vec<Rule>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    always_confirm: Vec<Rule>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    always_allow: Vec<Rule>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolPermissions {
    #[serde(alias = "default_mode")]
    pub default: ToolPermissionMode,
    tools: BTreeMap<Permission, ToolRules>,
}

impl ToolPermissions {
    fn may_request(&self, tool: Permission) -> bool {
        let Some(rules) = self.tools.get(&tool) else {
            return self.default != Deny;
        };
        rules.default.unwrap_or(self.default) != Deny
            || !rules.always_allow.is_empty()
            || !rules.always_confirm.is_empty()
    }

    pub fn decision(&self, tool: Permission, target: &str) -> ToolPermissionMode {
        let Some(rules) = self.tools.get(&tool) else {
            return self.default;
        };
        for (patterns, mode) in [
            (&rules.always_deny, Deny),
            (&rules.always_confirm, Confirm),
            (&rules.always_allow, Allow),
        ] {
            if patterns.iter().any(|rule| rule.regex.is_match(target)) {
                return mode;
            }
        }
        rules.default.unwrap_or(self.default)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "ConfiguredGrants")]
pub struct Grants {
    pub allow_read_file: bool,
    pub allow_read_context: bool,
    pub allow_drafts: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_permissions: Option<ToolPermissions>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub inherited_permissions: Vec<ToolPermissions>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfiguredGrants {
    allow_read_file: Option<bool>,
    allow_read_context: Option<bool>,
    allow_drafts: Option<bool>,
    tool_permissions: Option<ToolPermissions>,
    #[serde(default)]
    inherited_permissions: Vec<ToolPermissions>,
}

impl From<ConfiguredGrants> for Grants {
    fn from(config: ConfiguredGrants) -> Self {
        // Legacy configurations opt in per capability. A policy can stand alone,
        // but an explicit false remains a hard limit even for matching allow rules.
        let enabled = config.tool_permissions.is_some();
        Self {
            allow_read_file: config.allow_read_file.unwrap_or(enabled),
            allow_read_context: config.allow_read_context.unwrap_or(enabled),
            allow_drafts: config.allow_drafts.unwrap_or(enabled),
            tool_permissions: config.tool_permissions,
            inherited_permissions: config.inherited_permissions,
        }
    }
}

impl Grants {
    pub const HUMAN: Self = Self {
        allow_read_file: true,
        allow_read_context: true,
        allow_drafts: true,
        tool_permissions: None,
        inherited_permissions: Vec::new(),
    };

    pub fn effective(mut self) -> Self {
        for policy in self
            .tool_permissions
            .iter()
            .chain(&self.inherited_permissions)
        {
            self.allow_read_file &= policy.may_request(Permission::ReadFile);
            self.allow_read_context &= policy.may_request(Permission::ReadContext);
            self.allow_drafts &= policy.may_request(Permission::ProposeEdit);
        }
        self.allow_drafts &= self.allow_read_file;
        self
    }

    pub fn intersect(mut self, other: Self) -> Self {
        self.allow_read_file &= other.allow_read_file;
        self.allow_read_context &= other.allow_read_context;
        self.allow_drafts &= other.allow_drafts;
        self.inherited_permissions.extend(other.tool_permissions);
        self.inherited_permissions
            .extend(other.inherited_permissions);
        self.effective()
    }

    /// Omit tools denied at the pinned path from model and ACP advertisements.
    pub fn scope_to_path(&mut self, path: &str) {
        self.allow_read_file &= self.decision(Permission::ReadFile, path) != Deny;
        self.allow_read_context &= self.decision(Permission::ReadContext, path) != Deny;
        self.allow_drafts &= self.decision(Permission::ProposeEdit, path) != Deny;
    }

    /// Capability ceiling only. Callers must resolve the target before execution.
    pub fn enabled(&self, permission: Permission) -> bool {
        match permission {
            Permission::ReadFile => self.allow_read_file,
            Permission::ReadContext => self.allow_read_context,
            Permission::ProposeEdit => self.allow_read_file && self.allow_drafts,
            // The service separately enforces destination allowlists and budgets.
            Permission::Message | Permission::SpawnAgent => true,
        }
    }

    pub fn decision(&self, permission: Permission, target: &str) -> ToolPermissionMode {
        if !self.enabled(permission)
            || (permission == Permission::ProposeEdit
                && self.decision(Permission::ReadFile, target) == Deny)
        {
            return Deny;
        }
        self.tool_permissions
            .iter()
            .chain(&self.inherited_permissions)
            .map(|policy| policy.decision(permission, target))
            .max()
            .unwrap_or(Allow)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_precedence_and_case_sensitivity() -> Result<()> {
        use serde_json::json;
        let grants: Grants = serde_json::from_value(json!({"tool_permissions":{
            "default":"deny",
            "tools":{"read_file":{
                "default":"confirm",
                "always_allow":[{"pattern":"^src/"}],
                "always_confirm":[{"pattern":"private"}],
                "always_deny":[{"pattern":"SECRET","case_sensitive":true}]
            }}
        }}))?;
        for (path, expected) in [
            ("src/private/SECRET", Deny),
            ("src/private/secret", Confirm),
            ("SRC/demo", Allow),
            ("other", Confirm),
        ] {
            assert_eq!(grants.decision(Permission::ReadFile, path), expected);
        }
        assert_eq!(grants.decision(Permission::ReadContext, "src/demo"), Deny);
        let advertised = grants.clone().effective();
        assert!(advertised.allow_read_file);
        assert!(!advertised.allow_read_context);
        assert_eq!(serde_json::from_value::<Grants>(json!(grants))?, grants);
        assert!(
            serde_json::from_value::<Grants>(json!({"tool_permissions":{"tools":{
                "read_file":{"always_deny":[{"pattern":"["}]}
            }}}))
            .is_err()
        );
        let restricted: Grants = serde_json::from_value(json!({"allow_read_file":false,
            "tool_permissions":{"default":"allow"}}))?;
        assert_eq!(
            restricted.decision(Permission::ProposeEdit, "src/demo"),
            Deny
        );
        Ok(())
    }

    #[test]
    fn delegation_never_expands_either_set_of_grants() {
        let grants = |bits: u8| Grants {
            allow_read_file: bits & 1 != 0,
            allow_read_context: bits & 2 != 0,
            allow_drafts: bits & 4 != 0,
            ..Grants::default()
        };
        for parent in (0..8).map(grants) {
            for child in (0..8).map(grants) {
                for permission in [
                    Permission::ReadFile,
                    Permission::ReadContext,
                    Permission::ProposeEdit,
                ] {
                    assert_eq!(
                        parent.clone().intersect(child.clone()).enabled(permission),
                        parent.enabled(permission) && child.enabled(permission)
                    );
                }
            }
        }
    }

    #[test]
    fn role_defaults_and_grants() {
        use Permission::*;
        for permission in [ReadFile, ReadContext, ProposeEdit] {
            assert!(
                crate::Actor::human("owner", "local", "human")
                    .grants
                    .enabled(permission)
            );
            assert!(
                !crate::Actor::agent("owner", "agent", None)
                    .grants
                    .enabled(permission)
            );
        }
        let grants = Grants {
            allow_read_file: true,
            ..Grants::default()
        };
        assert!(grants.enabled(ReadFile));
        assert!(!grants.enabled(ReadContext));
        assert!(!grants.enabled(ProposeEdit));
        let grants = Grants {
            allow_read_file: true,
            allow_read_context: true,
            ..Grants::HUMAN
        };
        assert!(grants.enabled(ProposeEdit));
    }
}
