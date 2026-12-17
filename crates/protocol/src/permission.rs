use serde::{Deserialize, Serialize};
#[derive(Clone, Copy, Debug)]
pub enum Permission {
    Control,
    ReadFile,
    ReadContext,
    ProposeEdit,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Grants {
    pub allow_read_file: bool,
    pub allow_read_context: bool,
    pub allow_drafts: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(from = "WireAccess", into = "WireAccess")]
pub enum Access {
    Human,
    Agent(Grants),
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case", deny_unknown_fields)]
enum WireAccess {
    Human { grants: Grants },
    Agent { grants: Grants },
}

impl From<WireAccess> for Access {
    fn from(value: WireAccess) -> Self {
        match value {
            WireAccess::Human { .. } => Self::Human,
            WireAccess::Agent { grants } => Self::Agent(grants),
        }
    }
}

impl From<Access> for WireAccess {
    fn from(access: Access) -> Self {
        let grants = Grants {
            allow_read_file: access.allows(Permission::ReadFile),
            allow_read_context: access.allows(Permission::ReadContext),
            allow_drafts: access.allows(Permission::ProposeEdit),
        };
        match access {
            Access::Human => Self::Human { grants },
            Access::Agent(_) => Self::Agent { grants },
        }
    }
}

impl Access {
    pub fn allows(self, permission: Permission) -> bool {
        match self {
            Self::Human => true,
            Self::Agent(grants) => grants.allows(permission),
        }
    }
}

impl Grants {
    pub fn intersect(self, other: Self) -> Self {
        Self {
            allow_read_file: self.allow_read_file && other.allow_read_file,
            allow_read_context: self.allow_read_context && other.allow_read_context,
            allow_drafts: self.allow_drafts && other.allow_drafts,
        }
    }

    pub fn allows(self, permission: Permission) -> bool {
        match permission {
            Permission::Control => false,
            Permission::ReadFile => self.allow_read_file,
            Permission::ReadContext => self.allow_read_context,
            Permission::ProposeEdit => self.allow_read_file && self.allow_drafts,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn access_preserves_wire_format() -> anyhow::Result<()> {
        let human = json!({"role":"human","grants":{"allow_read_file":true,"allow_read_context":true,"allow_drafts":true}});
        assert_eq!(json!(Access::Human), human);
        assert!(matches!(
            serde_json::from_value::<Access>(human)?,
            Access::Human
        ));
        let agent: Access =
            serde_json::from_value(json!({"role":"agent","grants":{"allow_drafts":true}}))?;
        assert_eq!(
            json!(agent),
            json!({"role":"agent","grants":{"allow_read_file":false,"allow_read_context":false,"allow_drafts":false}})
        );
        assert!(
            serde_json::from_value::<Access>(json!({"role":"agent","grants":{},"control":true}))
                .is_err()
        );
        Ok(())
    }
    #[test]
    fn delegation_never_expands_either_set_of_grants() {
        let grants = |bits: u8| Grants {
            allow_read_file: bits & 1 != 0,
            allow_read_context: bits & 2 != 0,
            allow_drafts: bits & 4 != 0,
        };
        for parent in (0..8).map(grants) {
            for child in (0..8).map(grants) {
                for permission in [
                    Permission::Control,
                    Permission::ReadFile,
                    Permission::ReadContext,
                    Permission::ProposeEdit,
                ] {
                    assert_eq!(
                        parent.intersect(child).allows(permission),
                        parent.allows(permission) && child.allows(permission)
                    );
                }
            }
        }
    }

    #[test]
    fn role_defaults_and_grants() {
        use Permission::*;
        for permission in [Control, ReadFile, ReadContext, ProposeEdit] {
            assert!(Access::Human.allows(permission));
            assert!(!Access::Agent(Grants::default()).allows(permission));
        }
        let grants = Grants {
            allow_read_file: true,
            ..Grants::default()
        };
        assert!(grants.allows(ReadFile));
        assert!(!grants.allows(ReadContext));
        assert!(!grants.allows(ProposeEdit));
        let grants = Grants {
            allow_read_file: true,
            allow_read_context: true,
            allow_drafts: true,
        };
        assert!(grants.allows(ProposeEdit));
        assert!(!grants.allows(Control));
    }
}
