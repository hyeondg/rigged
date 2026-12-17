use anyhow::{Context, Result, ensure};
use protocol::{Method, RootId, ThreadId, ThreadVersion, Version, VersionScope, WorkspaceId};
use rusqlite::params;
use serde::Serialize;
use serde_json::{Value, json};

use super::branch::{page_index, page_size};
use super::{Thread, checked, string};

const LIST_THREADS_QUERY: &str =
    "SELECT branch_id,parent_id,kind,version,created_at,updated_at,inherited_through
     FROM thread_metadata WHERE (?1 OR kind<>'subagent')
     ORDER BY updated_at DESC,revision DESC LIMIT ?2 OFFSET ?3";

#[derive(Serialize)]
struct ThreadMetadata {
    thread_id: ThreadId,
    parent_id: Option<ThreadId>,
    kind: String,
    version: Version,
    created_at: i64,
    updated_at: i64,
    inherited_through: i64,
}

#[derive(Serialize)]
pub(super) struct ThreadHead {
    workspace_id: WorkspaceId,
    root_id: RootId,
    #[serde(flatten)]
    checkout: ThreadVersion,
    pub(super) parent: Option<ThreadVersion>,
    pub(super) stream_id: String,
    pub(super) through: i64,
    pub(super) inherited_through: i64,
}

#[derive(Serialize)]
struct ForkPoint {
    thread_id: ThreadId,
    initial_version: Version,
    parent: ThreadVersion,
    inherited_through: i64,
}

impl Thread {
    fn stored_checkout(&self, thread_id: ThreadId, token: &str) -> Result<ThreadVersion> {
        let scope = if thread_id == self.primary_thread_id() {
            VersionScope::primary(self.context.workspace_id)
        } else {
            VersionScope::fork(thread_id)
        };
        let version = Version::parse(token)?;
        version.checked_frontiers(scope)?;
        Ok(ThreadVersion { thread_id, version })
    }

    pub(super) fn thread_query(&self, method: Method, input: &Value) -> Result<Value> {
        if method == Method::ThreadList {
            return self.list_threads(input);
        }
        let root = self.primary_thread_id();
        let selected = match input.get("thread_id") {
            None => self.branch.as_ref().map_or(root, |branch| branch.id),
            Some(_) => ThreadId::parse(string(input, "thread_id")?, "thread_id")?,
        };
        if method == Method::ThreadAncestry {
            return self.thread_ancestry(selected, input);
        }
        let branch = (selected != root).then_some(selected);
        let mut statement = self.connection.prepare(
            "SELECT m.version,f.parent_id,f.parent_version,m.inherited_through,
                    (SELECT coalesce(max(sequence),0) FROM thread_history_entries WHERE thread_id=?1)
             FROM thread_metadata m LEFT JOIN thread_forks f ON f.thread_id=m.branch_id
             WHERE m.branch_id IS ?2 AND (m.branch_id IS NULL OR f.workspace_id=?3)",
        )?;
        let mut rows = statement.query(params![
            selected.to_string(),
            branch.map(|id| id.to_string()),
            self.context.workspace_id.to_string(),
        ])?;
        let row = rows.next()?.context("thread_mismatch: unknown Thread")?;
        if method == Method::ThreadChildren {
            return self.thread_children(selected, input);
        }
        let parent = match branch {
            None => None,
            Some(_) => Some(self.stored_checkout(
                ThreadId::parse(row.get_ref(1)?.as_str()?, "parent_id")?,
                row.get_ref(2)?.as_str()?,
            )?),
        };
        let head = ThreadHead {
            workspace_id: self.context.workspace_id,
            root_id: self.root_id(),
            checkout: self.stored_checkout(selected, row.get_ref(0)?.as_str()?)?,
            parent,
            stream_id: self.stream_for(branch),
            inherited_through: row.get(3)?,
            through: row.get(4)?,
        };
        if method == Method::ThreadHistory {
            return self.thread_history(input, &head);
        }
        checked(serde_json::to_value(head)?)
    }

    fn list_threads(&self, input: &Value) -> Result<Value> {
        ensure!(
            input.get("thread_id").is_none(),
            "invalid_params: thread.list is workspace-wide"
        );
        let include_subagents = match input.get("include_subagents") {
            None => false,
            Some(value) => value
                .as_bool()
                .context("invalid_params: expected boolean include_subagents")?,
        };
        let offset = page_index(input, "offset")?;
        let limit = page_size(input)?;
        let transaction = self.connection.unchecked_transaction()?;
        let revision: i64 =
            transaction.query_row("SELECT max(revision) FROM thread_metadata", [], |row| {
                row.get(0)
            })?;
        ensure!(
            if input.get("revision").is_some() {
                page_index(input, "revision")? == revision
            } else {
                offset == 0
            },
            "resnapshot: thread list changed or missing revision"
        );
        let mut statement = transaction.prepare(LIST_THREADS_QUERY)?;
        let mut rows = statement.query(params![include_subagents, limit + 1, offset])?;
        let mut items = Vec::new();
        while let Some(row) = rows.next()? {
            let branch = row
                .get::<_, Option<String>>(0)?
                .map(|id| ThreadId::parse(&id, "thread_id"))
                .transpose()?;
            let thread_id = branch.unwrap_or_else(|| self.primary_thread_id());
            items.push(ThreadMetadata {
                thread_id,
                parent_id: row
                    .get::<_, Option<String>>(1)?
                    .map(|id| ThreadId::parse(&id, "parent_id"))
                    .transpose()?,
                kind: row.get(2)?,
                version: self
                    .stored_checkout(thread_id, row.get_ref(3)?.as_str()?)?
                    .version,
                created_at: row.get(4)?,
                updated_at: row.get(5)?,
                inherited_through: row.get(6)?,
            });
        }
        let done = items.len() <= limit as usize;
        items.truncate(limit as usize);
        let next = offset + i64::try_from(items.len())?;
        checked(
            json!({"workspace_id":self.context.workspace_id,"revision":revision,
            "items":items,"next":next,"done":done}),
        )
    }

    fn thread_ancestry(&self, selected: ThreadId, input: &Value) -> Result<Value> {
        let root = self.primary_thread_id();
        let limit = page_size(input)? as usize;
        let mut items = Vec::new();
        let mut current = selected;
        // Each immutable edge must point to an earlier fork or to the primary.
        // Checking the ordinal also prevents cycles crossing page boundaries.
        let mut statement = self.connection.prepare(
            "SELECT f.parent_id,f.parent_version,f.initial_version,m.inherited_through,
                    f.ordinal,p.ordinal
             FROM thread_forks f JOIN thread_metadata m ON m.branch_id=f.thread_id
             LEFT JOIN thread_forks p ON p.thread_id=f.parent_id AND p.workspace_id=f.workspace_id
             WHERE f.thread_id=? AND f.workspace_id=?",
        )?;
        while current != root && items.len() < limit {
            let mut rows = statement.query(params![
                current.to_string(),
                self.context.workspace_id.to_string()
            ])?;
            let row = rows.next()?.context("thread_mismatch: unknown Thread")?;
            let parent = self.stored_checkout(
                ThreadId::parse(row.get_ref(0)?.as_str()?, "parent_id")?,
                row.get_ref(1)?.as_str()?,
            )?;
            let initial_version = self
                .stored_checkout(current, row.get_ref(2)?.as_str()?)?
                .version;
            let inherited_through = row.get(3)?;
            let ordinal: i64 = row.get(4)?;
            let parent_ordinal: Option<i64> = row.get(5)?;
            ensure!(
                parent.thread_id == root
                    || parent_ordinal.is_some_and(|ancestor| ancestor < ordinal),
                "storage: invalid fork ancestry"
            );
            let thread_id = current;
            current = parent.thread_id;
            items.push(ForkPoint {
                thread_id,
                initial_version,
                parent,
                inherited_through,
            });
        }
        let next = (current != root).then_some(current);
        checked(
            json!({"workspace_id":self.context.workspace_id,"thread_id":selected,
            "primary_thread_id":root,"items":items,"next":next,"done":next.is_none()}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestWorkspace;
    use protocol::stable_uuid;

    #[test]
    fn recent_threads_use_only_the_covering_index() -> Result<()> {
        let instance = TestWorkspace::new();
        let connection = &instance.workspace.primary.connection;
        let mut statement =
            connection.prepare(&format!("EXPLAIN QUERY PLAN {LIST_THREADS_QUERY}"))?;
        let plan = statement
            .query_map(params![false, 64, 0], |row| row.get::<_, String>(3))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(
            plan,
            ["SCAN thread_metadata USING COVERING INDEX threads_list_metadata"]
        );
        Ok(())
    }

    #[test]
    fn migration_and_cold_history_keep_the_original_fork_points() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let file = instance.create("file", "base");
        let root = instance.request(Method::ThreadRead, json!({}));
        let parent = instance.request(Method::ThreadFork, json!({}));
        let scope = json!({"thread_id":parent["thread_id"]});
        let edit = instance.request(
            Method::DocumentReplace,
            json!({
                "thread_id":parent["thread_id"],"document_id":file["document_id"],
                "base_version":parent["version"],"text":"fork"
            }),
        );
        let child = instance.request(Method::ThreadFork, scope.clone());
        instance.request(
            Method::DocumentReplace,
            json!({
                "thread_id":parent["thread_id"],"document_id":file["document_id"],
                "base_version":edit["version"],"text":"later"
            }),
        );
        instance.edit(string(&file, "document_id")?, 0..4, "advanced");
        let selected = json!({"thread_id":child["thread_id"]});
        let head = instance.request(Method::ThreadRead, selected.clone());
        let history = instance.request(Method::ThreadHistory, head.clone());
        assert_eq!(history["inherited_through"], 2);
        assert_eq!(history["items"][1]["delta_id"], edit["delta_id"]);
        let ancestry = instance.request(Method::ThreadAncestry, selected.clone());
        assert_eq!(
            ancestry["items"],
            json!([
                {"thread_id":child["thread_id"],"initial_version":child["version"],
                 "parent":{"thread_id":parent["thread_id"],"version":edit["version"]},"inherited_through":2},
                {"thread_id":parent["thread_id"],"initial_version":parent["version"],
                 "parent":{"thread_id":root["thread_id"],"version":root["version"]},"inherited_through":1}
            ])
        );
        instance.workspace.primary.connection.execute_batch(
            "DROP TRIGGER update_thread_metadata;
             DROP TABLE thread_metadata;
             UPDATE workspace_meta SET value='5' WHERE key='schema_version';",
        )?;
        drop(store::Store::open(&instance.db, &instance.root)?);
        for _ in 0..2 {
            instance.restart();
            let list = instance.request(Method::ThreadList, json!({}));
            assert_eq!(list["items"].as_array().context("list")?.len(), 3);
            assert_eq!(
                instance.request(Method::ThreadAncestry, selected.clone()),
                ancestry
            );
            assert_eq!(instance.request(Method::ThreadRead, selected.clone()), head);
            assert_eq!(
                instance.request(Method::ThreadHistory, head.clone()),
                history
            );
            assert_eq!(
                instance.request(Method::ThreadChildren, scope.clone())["items"],
                json!([child])
            );
            assert!(instance.workspace.branches.is_empty());
        }
        let view = instance.request(
            Method::DocumentRead,
            json!({
                "thread_id":child["thread_id"],"document_id":file["document_id"]
            }),
        );
        assert_eq!(view["text"], "fork");
        assert_eq!(instance.workspace.branches.len(), 1);
        Ok(())
    }

    #[test]
    fn head_forks_are_idempotent_and_list_pages_detect_activity() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let fork = json!({"op_id":stable_uuid("test","head-fork")});
        let root = instance.request(Method::ThreadRead, json!({}));
        let child = instance.request(Method::ThreadFork, fork.clone());
        assert_eq!(child["parent"]["version"], root["version"]);
        let first = instance.request(Method::ThreadList, json!({"limit":1}));
        assert_eq!(first["items"][0]["thread_id"], child["thread_id"]);
        assert_eq!(first["items"][0]["inherited_through"], 0);
        assert_eq!(first["done"], false);
        let cursor = json!({"offset":first["next"],"revision":first["revision"]});
        let second = instance.request(Method::ThreadList, cursor.clone());
        assert_eq!(second["items"][0]["thread_id"], root["thread_id"]);
        assert_eq!(second["done"], true);
        let file = instance.create("a", "new");
        assert_eq!(instance.request(Method::ThreadFork, fork), child);
        let refreshed = instance.request(Method::ThreadList, json!({}));
        assert_eq!(refreshed["items"][0]["version"], file["version"]);
        assert_eq!(
            refreshed["items"][0]["created_at"],
            second["items"][0]["created_at"]
        );
        let error = instance
            .workspace
            .request(Method::ThreadList, cursor)
            .expect_err("the order has changed");
        assert!(error.to_string().starts_with("resnapshot:"));
        assert!(
            instance
                .workspace
                .request(
                    Method::ThreadAncestry,
                    json!({"thread_id":stable_uuid("test","absent")})
                )
                .is_err()
        );
        assert_eq!(
            instance.request(Method::ThreadAncestry, json!({}))["items"],
            json!([])
        );
        Ok(())
    }
}
