use std::fmt;

use anyhow::Result;
use serde::{Deserialize, Serialize};

// These names are also part of stored request fingerprints and replicated history.
macro_rules! methods {
    ($($group:ident { $($variant:ident => $wire:literal,)+ })+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
        pub enum Method {
            $($(#[serde(rename = $wire)] $variant,)+)+
            #[serde(skip_serializing)]
            Unknown,
        }

        impl Method {
            pub fn from_wire(name: &str) -> Self {
                match name {
                    $($($wire => Self::$variant,)+)+
                    _ => Self::Unknown,
                }
            }

            pub const fn as_str(self) -> &'static str {
                match self {
                    $($(Self::$variant => $wire,)+)+
                    Self::Unknown => "unknown",
                }
            }

            $(pub const fn $group(self) -> bool {
                matches!(self, $(Self::$variant)|+)
            })+
        }

        #[cfg(test)]
        const METHODS: &[(Method, &str)] = &[$($((Method::$variant, $wire),)+)+];
    };
}

methods! {
    is_review {
        SourceCapture => "source.capture",
        SourceRead => "source.read",
        SourceRevoke => "source.revoke",
        CandidateStage => "candidate.stage",
        CandidateRead => "candidate.read",
        CandidateSeal => "candidate.seal",
        CandidateCommit => "candidate.commit",
        CandidateReject => "candidate.reject",
    }
    is_hello {
        Hello => "hello",
    }
    is_access {
        AccessGrant => "access.grant",
        AccessList => "access.list",
        AccessRevoke => "access.revoke",
    }
    is_annotation {
        AnnotationCreate => "annotation.create",
        AnnotationList => "annotation.list",
        AnnotationRead => "annotation.read",
        AnnotationRebind => "annotation.rebind",
        AnnotationReply => "annotation.reply",
        AnnotationResolve => "annotation.resolve",
        AnnotationSetStatus => "annotation.set_status",
    }
    is_context {
        ContextPage => "context.page",
        ContextRead => "context.read",
        ContextSelection => "context.selection",
    }
    is_document {
        DocumentEdit => "document.edit",
        DocumentEditLocal => "document.edit_local",
        DocumentList => "document.list",
        DocumentOpen => "document.open",
        DocumentRead => "document.read",
        DocumentRedo => "document.redo",
        DocumentRename => "document.rename",
        DocumentReplace => "document.replace",
        DocumentRetire => "document.retire",
        DocumentUndo => "document.undo",
    }
    is_integration {
        IntegrationCommit => "integration.commit",
        IntegrationGet => "integration.get",
        IntegrationList => "integration.list",
        IntegrationPrepare => "integration.prepare",
        IntegrationReject => "integration.reject",
        IntegrationResolve => "integration.resolve",
        IntegrationVerify => "integration.verify",
    }
    is_lsp {
        LspStatus => "lsp.status",
        LspDefinition => "lsp.definition",
        LspDeclaration => "lsp.declaration",
        LspTypeDefinition => "lsp.type_definition",
        LspImplementation => "lsp.implementation",
        LspReferences => "lsp.references",
        LspHover => "lsp.hover",
        LspSymbols => "lsp.symbols",
        LspCodeLenses => "lsp.code_lenses",
    }
    is_treesitter {
        TreesitterStatus => "treesitter.status",
        TreesitterSymbols => "treesitter.symbols",
        TreesitterReferences => "treesitter.references",
        TreesitterEnclosing => "treesitter.enclosing",
    }
    is_memory {
        MemoryForFile => "memory.for_file",
        MemoryForThread => "memory.for_thread",
        MemoryRelated => "memory.related",
    }
    is_semantic {
        SemanticBind => "semantic.bind",
        SemanticStatus => "semantic.status",
        SemanticSymbols => "semantic.symbols",
    }
    is_shared {
        SharedList => "shared.list",
        SharedRead => "shared.read",
        SharedReply => "shared.reply",
    }
    is_thread {
        ThreadAncestry => "thread.ancestry",
        ThreadList => "thread.list",
        ThreadChildren => "thread.children",
        ThreadFork => "thread.fork",
        ThreadHistory => "thread.history",
        ThreadRead => "thread.read",
    }
    is_workspace {
        WorkspaceChanges => "workspace.changes",
        WorkspaceExport => "workspace.export",
        WorkspaceImport => "workspace.import",
        WorkspacePage => "workspace.page",
        WorkspaceRecord => "workspace.record",
        WorkspaceStatus => "workspace.status",
        WorkspaceSubscribe => "workspace.subscribe",
    }
    is_worktree {
        WorktreeList => "worktree.list",
    }
}

// Keep unknown requests routable so the transport can return the original request ID.
impl<'de> Deserialize<'de> for Method {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(|name| Self::from_wire(&name))
    }
}

impl Method {
    /// Selects workspace dispatch after the transport has enforced its own access rules.
    pub const fn is_workspace_request(self) -> bool {
        self.is_thread()
            || self.is_workspace()
            || matches!(self, Self::WorktreeList)
            || self.is_document()
            || self.is_annotation()
    }

    pub const fn is_evidence(self) -> bool {
        self.is_context() || self.is_lsp() || self.is_treesitter() || self.is_memory()
    }

    pub const fn is_thread_query(self) -> bool {
        matches!(
            self,
            Self::ThreadList
                | Self::ThreadRead
                | Self::ThreadAncestry
                | Self::ThreadChildren
                | Self::ThreadHistory
        )
    }

    pub fn is_workspace_mutation(self) -> bool {
        matches!(
            self,
            Self::DocumentOpen
                | Self::DocumentRetire
                | Self::DocumentEditLocal
                | Self::DocumentEdit
                | Self::DocumentReplace
                | Self::DocumentRename
                | Self::DocumentUndo
                | Self::DocumentRedo
                | Self::WorkspaceImport
                | Self::AnnotationCreate
                | Self::AnnotationReply
                | Self::AnnotationRebind
                | Self::AnnotationSetStatus
                | Self::WorkspaceRecord
        )
    }
}

impl fmt::Display for Method {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retired_commands_are_unknown_and_retained_names_are_stable() {
        let retired = [
            "agent.start",
            "agent.cancel",
            "agent.events",
            "agent.get",
            "agent.list",
            "actor.list",
            "task.list",
            "task.get",
            "task.handoff",
            "task.accept",
            "permission.respond",
            "annotation.assign",
            "responsibility.activate",
            "responsibility.approve_feedback",
            "responsibility.events",
            "responsibility.get",
            "responsibility.list",
            "responsibility.pause",
            "responsibility.run",
            "responsibility.set",
            "responsibility.templates",
            "buffer.capture",
            "document.capture",
            "memory.search",
            "permission.grant",
            "permission.revoke",
            "proposal.commit",
            "proposal.get",
            "proposal.prepare",
            "proposal.record",
            "proposal.reject",
            "run.cancel",
            "run.context",
            "run.start",
            "session.events",
            "session.list",
            "session.open",
            "session.resume",
        ];
        for name in retired {
            assert_eq!(Method::from_wire(name), Method::Unknown);
        }
        let names = METHODS
            .iter()
            .filter(|(method, _)| {
                !method.is_review() && !method.is_lsp() && !method.is_treesitter()
            })
            .map(|(_, name)| *name)
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            include_str!("../../../tests/v1-methods.txt")
                .lines()
                .filter(|name| !retired.contains(name))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn methods_round_trip_on_the_wire_and_in_storage() -> Result<()> {
        for &(method, wire) in METHODS {
            assert_eq!(Method::from_wire(wire), method);
            assert_eq!(method.as_str(), wire);
            assert_eq!(serde_json::to_value(method)?, wire);
            assert_eq!(serde_json::from_value::<Method>(wire.into())?, method);
        }
        Ok(())
    }

    #[test]
    fn unknown_methods_can_be_rejected_with_the_request_id() -> Result<()> {
        let request: crate::Request =
            serde_json::from_str(r#"{"v":1,"id":"42","method":"document.unsupported"}"#)?;
        assert_eq!(request.id, "42");
        assert_eq!(request.method, Method::Unknown);
        assert!(!request.method.is_workspace_mutation());
        assert!(serde_json::to_value(request.method).is_err());
        assert!(serde_json::from_str::<Method>(r#"{"hello":null}"#).is_err());
        Ok(())
    }
}
