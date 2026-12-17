use anyhow::{Context, Result, ensure};
use protocol::{Method, RootId, ThreadId, Version, WorkspaceId};
use rusqlite::params;
use serde::Serialize;
use serde_json::{Value, json};

use super::thread::{page_index, page_size};
use super::{Thread, checked, string};

const LIST_THREADS_QUERY: &str =
    "SELECT branch_id,parent_id,kind,version,created_at,updated_at,inherited_through
     FROM thread_metadata WHERE (?1 OR kind<>'subagent')
     ORDER BY updated_at DESC,revision DESC LIMIT ?2 OFFSET ?3";

#[derive(Serialize)]
struct ThreadMetadata {
    thread_id: ThreadId,
    version: Version,
    parent_id: Option<ThreadId>,
    kind: String,
    created_at: i64,
    updated_at: i64,
    inherited_through: i64,
}

#[derive(Serialize)]
struct ThreadHead {
    workspace_id: WorkspaceId,
    root_id: RootId,
    thread_id: ThreadId,
    version: Version,
    parent: Option<Value>,
    stream_id: String,
    through: i64,
    inherited_through: i64,
}

fn page_bounds(input: &Value, head: i64, kind: &str) -> Result<(i64, i64)> {
    let after = page_index(input, "after")?;
    let through = if input.get("through").is_some() {
        page_index(input, "through")?
    } else {
        head
    };
    ensure!(
        after <= through && through <= head,
        "resnapshot: invalid {kind} cursor"
    );
    Ok((after, through))
}

impl Thread {
    pub(super) fn thread_query(&self, method: Method, input: &Value) -> Result<Value> {
        if method == Method::ThreadList {
            return self.list_threads(input);
        }
        let selected = match input.get("thread_id") {
            None if method != Method::ThreadHistory => self.id(),
            _ => ThreadId::parse(string(input, "thread_id")?, "thread_id")?,
        };
        if method == Method::ThreadAncestry {
            return self.thread_ancestry(selected, input);
        }
        let branch = (selected != self.primary_thread_id()).then_some(selected);
        let (parent, inherited_through) = match branch {
            None => (None, 0),
            Some(id) => {
                let point = self.fork_point(id)?;
                (Some(point.parent_json()), point.inherited_through)
            }
        };
        if method == Method::ThreadChildren {
            return self.thread_children(selected, input);
        }
        let mut statement = self.connection.prepare_cached(
            "SELECT version,
                    (SELECT coalesce(max(sequence),0) FROM thread_history_entries WHERE thread_id=?1)
             FROM thread_metadata WHERE branch_id IS ?2",
        )?;
        let mut rows = statement.query(params![
            selected.to_string(),
            branch.map(|id| id.to_string()),
        ])?;
        let row = rows.next()?.context("thread_mismatch: unknown Thread")?;
        let head = ThreadHead {
            workspace_id: self.context.workspace_id,
            root_id: self.root_id(),
            thread_id: selected,
            version: self.checked_version(selected, row.get_ref(0)?.as_str()?)?,
            parent,
            stream_id: self.stream_for(branch),
            inherited_through,
            through: row.get(1)?,
        };
        if method == Method::ThreadHistory {
            return self.thread_history(input, &head);
        }
        checked(serde_json::to_value(head)?)
    }

    fn thread_history(&self, input: &Value, head: &ThreadHead) -> Result<Value> {
        let thread = head.thread_id.to_string();
        ensure!(
            string(input, "stream_id")? == head.stream_id,
            "resnapshot: wrong history stream"
        );
        let (after, through) = page_bounds(input, head.through, "history")?;
        let limit = page_size(input)?;
        let mut statement = self.connection.prepare(
            "SELECT e.sequence,d.source,d.metadata,c.before_version,c.after_version,d.thread_id
            FROM thread_history_entries e JOIN thread_deltas d USING(delta_id)
            JOIN workspace_changes c ON c.sequence=d.change_sequence
            WHERE e.thread_id=? AND e.sequence>? AND e.sequence<=? ORDER BY e.sequence LIMIT ?",
        )?;
        let mut rows = statement.query(params![thread, after, through, limit])?;
        let mut items = Vec::new();
        let mut next = after;
        while let Some(row) = rows.next()? {
            let mut item: Value = serde_json::from_str(row.get_ref(2)?.as_str()?)?;
            super::actor::upgrade(&mut item)?;
            next = row.get(0)?;
            if let Some(id) = self.integration_id(string(&item, "delta_id")?)? {
                item["candidate_id"] = id.into();
            }
            item["sequence"] = next.into();
            item["source"] = row.get::<_, String>(1)?.into();
            item["before_version"] = row.get::<_, String>(3)?.into();
            item["after_version"] = row.get::<_, String>(4)?.into();
            let origin: String = row.get(5)?;
            item["inherited"] = (origin != thread).into();
            item["origin_thread_id"] = origin.into();
            items.push(item);
        }
        checked(
            json!({"thread_id":thread,"stream_id":head.stream_id,"through":through,
            "parent":head.parent,"inherited_through":head.inherited_through,
            "next":next,"done":next>=through,"items":items}),
        )
    }

    fn thread_children(&self, parent: ThreadId, input: &Value) -> Result<Value> {
        let parent = parent.to_string();
        let head: i64 = self.connection.query_row(
            "SELECT coalesce(max(ordinal),0) FROM thread_forks WHERE parent_id=?",
            [&parent],
            |row| row.get(0),
        )?;
        let (after, through) = page_bounds(input, head, "children")?;
        let mut statement = self.connection.prepare(
            "SELECT ordinal,receipt FROM thread_forks WHERE parent_id=? AND ordinal>? AND ordinal<=? ORDER BY ordinal LIMIT ?")?;
        let mut rows = statement.query(params![parent, after, through, page_size(input)?])?;
        let mut children = Vec::new();
        let mut next = after;
        while let Some(row) = rows.next()? {
            next = row.get(0)?;
            children.push(serde_json::from_str::<Value>(row.get_ref(1)?.as_str()?)?);
        }
        let done = next >= through || children.is_empty();
        checked(
            json!({"thread_id":parent,"through":through,"next":next,"done":done,"items":children}),
        )
    }

    fn list_threads(&self, input: &Value) -> Result<Value> {
        ensure!(
            self.child_id().is_none() && input.get("thread_id").is_none(),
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
                version: self.checked_version(thread_id, row.get_ref(3)?.as_str()?)?,
                parent_id: row
                    .get::<_, Option<String>>(1)?
                    .map(|id| ThreadId::parse(&id, "parent_id"))
                    .transpose()?,
                kind: row.get(2)?,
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
        while current != root && items.len() < limit {
            let point = self.fork_point(current)?;
            items.push(json!({
                "thread_id": current,
                "parent": point.parent_json(),
                "initial_version": point.initial_version,
                "inherited_through": point.inherited_through,
            }));
            current = point.parent_id;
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
    fn metadata_and_restore_reject_the_same_inconsistent_fork() -> Result<()> {
        let mut instance = TestWorkspace::new();
        instance.create("file", "base");
        let child = instance.request(Method::ThreadFork, json!({}));
        let id = string(&child, "thread_id")?;
        instance.request(
            Method::DocumentOpen,
            json!({"thread_id":id,"path":"local","text":"local"}),
        );
        instance.restart();
        let head = instance.request(Method::ThreadRead, json!({"thread_id":id}));
        assert_eq!(head["inherited_through"], 1);
        assert_eq!(head["through"], 2);
        let workspace = &mut instance.workspace;
        let parent_id = string(&child["parent"], "thread_id")?;
        for (parent, through, expected) in [
            (id, 1, "storage: inconsistent fork parent"),
            (parent_id, 0, "storage: invalid inherited history boundary"),
            (parent_id, 2, "storage: invalid inherited history boundary"),
            (parent_id, 3, "storage: invalid inherited history boundary"),
        ] {
            workspace.primary.connection.execute(
                "UPDATE thread_metadata SET parent_id=?, inherited_through=? WHERE branch_id=?",
                params![parent, through, id],
            )?;
            for method in [
                Method::ThreadRead,
                Method::ThreadHistory,
                Method::ThreadAncestry,
                Method::ThreadChildren,
            ] {
                let error = workspace
                    .request(method, head.clone())
                    .expect_err("accepted inconsistent metadata");
                assert_eq!(error.to_string(), expected);
            }
            let error = workspace
                .branch_mut(id)
                .err()
                .context("restored inconsistent fork")?;
            assert_eq!(error.to_string(), expected);
            assert!(workspace.branches.is_empty());
        }
        Ok(())
    }

    #[test]
    fn history_and_children_validate_page_bounds_without_loading_documents() -> Result<()> {
        let mut instance = TestWorkspace::new();
        instance.create("file", "base");
        let head = instance.request(Method::ThreadRead, json!({}));
        instance.request(Method::ThreadFork, json!({}));
        let workspace = &mut instance.workspace;
        let missing_id = json!({"stream_id":head["stream_id"]});
        assert!(
            workspace
                .request(Method::ThreadHistory, missing_id)
                .is_err()
        );
        for method in [Method::ThreadHistory, Method::ThreadChildren] {
            let mut page = head.clone();
            page["limit"] = json!(0);
            let result = workspace.request(method, page.clone())?;
            assert_eq!(result["items"].as_array().context("items")?.len(), 1);
            for (field, value, expected) in [
                ("through", json!(2), "resnapshot:"),
                ("after", json!(2), "resnapshot:"),
                ("after", json!(-1), "invalid_params:"),
                ("through", Value::Null, "invalid_params:"),
                ("limit", json!(u64::MAX), "invalid_params:"),
            ] {
                let mut invalid = page.clone();
                invalid[field] = value;
                let error = workspace
                    .request(method, invalid)
                    .expect_err("accepted invalid page");
                assert!(error.to_string().starts_with(expected), "{error}");
            }
        }
        assert!(workspace.branches.is_empty());
        Ok(())
    }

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
