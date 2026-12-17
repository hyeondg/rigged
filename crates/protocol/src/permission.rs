use serde::{Deserialize, Serialize};
#[derive(Clone, Copy, Debug)]
pub enum Permission {
    Control,
    ReadFile,
    ReadContext,
    ProposeEdit,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Grants {
    pub allow_read_file: bool,
    pub allow_read_context: bool,
    pub allow_drafts: bool,
}

impl Grants {
    pub const HUMAN: Self = Self {
        allow_read_file: true,
        allow_read_context: true,
        allow_drafts: true,
    };

    pub fn effective(self) -> Self {
        Self {
            allow_drafts: self.allows(Permission::ProposeEdit),
            ..self
        }
    }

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
            assert!(crate::Actor::human("owner", "local", "human").allows(permission));
            assert!(!crate::Actor::agent("owner", "agent", None).allows(permission));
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
