use super::*;

fn fork(owner: &mut Workspace, parent: &Value, operation: &str) -> Result<Value> {
    owner.request("thread.fork", json!({"op_id":operation,"thread_id":parent["thread_id"],"version":parent["version"]}))
}

fn read(owner: &mut Workspace, branch: &Value, file: &Value) -> Result<Value> {
    owner.request("document.read", json!({"thread_id":branch["thread_id"],"document_id":file["document_id"]}))
}

fn replace(owner: &mut Workspace, branch: &Value, file: &Value, text: &str) -> Result<Value> {
    owner.request(
        "document.replace",
        json!({"thread_id":branch["thread_id"],"op_id":"same-command",
        "document_id":file["document_id"],"base_version":branch["version"],"text":text}),
    )
}

#[test]
fn forked_views_inherit_only_the_pinned_prefix_and_survive_restart() -> Result<()> {
    let mut instance = TestWorkspace::new();
    let file = instance.create("a.rs", "base");
    let note = instance.request(
        "annotation.create",
        json!({"version":file["version"],"document_id":file["document_id"],"start":0,"end":2,"body":"why"}),
    );
    let owner = &mut instance.workspace;
    let pinned = owner.request("thread.read", json!({}))?;
    replace(owner, &pinned, &file, "parent")?;
    let root_cursor = owner.cursor()?;
    let left = fork(owner, &pinned, "left")?;
    let right = fork(owner, &pinned, "right")?;
    assert_ne!(left["version"], right["version"]);
    assert_eq!(read(owner, &left, &file)?["text"], "base");
    assert_eq!(left["root_id"], pinned["root_id"]);
    assert_eq!(left["parent"]["version"], pinned["version"]);
    let left_edit = replace(owner, &left, &file, "left")?;
    let right_edit = replace(owner, &right, &file, "right")?;
    assert_ne!(left_edit["delta_id"], right_edit["delta_id"]);
    let tip = owner.request("thread.read", json!({"thread_id":left["thread_id"]}))?;
    let leaf = fork(owner, &tip, "left")?;
    replace(owner, &leaf, &file, "leaf")?;
    let reply = owner.request(
        "annotation.reply",
        json!({"thread_id":left["thread_id"],"annotation_id":note["annotation_id"],"op_id":"late","body":"later"}),
    )?;
    assert_eq!(reply["replies"].as_array().context("replies")?.len(), 1);
    let left_renamed = owner.request(
        "document.rename",
        json!({"thread_id":left["thread_id"],"document_id":file["document_id"],
        "observed_version":reply["version"],"op_id":"rename","path":"b.rs"}),
    )?;
    assert_eq!(left_renamed["path"], "b.rs");
    assert_eq!(owner.cursor()?, root_cursor);
    instance.restart();
    let owner = &mut instance.workspace;
    assert_eq!(root_cursor, owner.cursor()?);
    assert_eq!(fork(owner, &pinned, "left")?, left);
    let latest = owner.request("thread.read", json!({}))?;
    assert!(fork(owner, &latest, "left").is_err());
    let first = owner.request("thread.children", json!({"limit":1}))?;
    assert_eq!(first["items"], json!([left]));
    let last = owner.request("thread.children", json!({"after":first["next"],"through":first["through"]}))?;
    assert_eq!(last["items"], json!([right]));
    assert_eq!(owner.request("thread.children", json!({"thread_id":left["thread_id"]}))?["items"], json!([leaf]));
    for (branch, text, path) in
        [(&pinned, "parent", "a.rs"), (&left, "left", "b.rs"), (&right, "right", "a.rs"), (&leaf, "leaf", "a.rs")]
    {
        let view = read(owner, branch, &file)?;
        assert_eq!(view["text"], text);
        assert_eq!(view["path"], path);
    }
    let manifest = owner.request("worktree.list", left.clone())?;
    assert_eq!(manifest["files"][0]["path"], "a.rs");
    assert_eq!(manifest["files"][0]["content_hash"], file["content_hash"]);
    let leaf_note = owner
        .request("annotation.read", json!({"thread_id":leaf["thread_id"],"annotation_id":note["annotation_id"]}))?;
    assert_eq!(leaf_note["replies"], json!([]));
    assert_eq!(leaf_note["original"], note["original"]);
    let head = owner.request("thread.read", json!({"thread_id":leaf["thread_id"]}))?;
    let history = owner.request("thread.history", head)?;
    let items = history["items"].as_array().context("history")?;
    assert_eq!(items.len(), 4);
    assert!(items[..3].iter().all(|d| d["inherited"] == true));
    assert_eq!(items[2]["origin_thread_id"], left["thread_id"]);
    assert_eq!(items[2]["delta_id"], left_edit["delta_id"]);
    assert_eq!(items[3]["inherited"], false);
    assert_eq!(latest["through"], 3);
    assert!(!instance.root.join("b.rs").exists());
    Ok(())
}

#[test]
fn branch_journals_keep_independent_sequences_previous_operations_and_undo() -> Result<()> {
    let mut instance = TestWorkspace::new();
    let file = instance.create("demo", "ab");
    let owner = &mut instance.workspace;
    let base = owner.request("thread.read", json!({}))?;
    let a = fork(owner, &base, "a")?;
    let b = fork(owner, &base, "b")?;
    let cursor = owner.request("workspace.subscribe", a.clone())?;
    let first = |branch: &Value, text: &str| {
        json!({"thread_id":branch["thread_id"],"op_id":"edit-1","_client":"editor","_external":"one",
        "base_version":branch["version"],"sequence":1,"document_id":file["document_id"],"before_hash":hash(b"ab"),
        "after_hash":hash(format!("a{text}b").as_bytes()),"edits":[{"start":1,"end":1,"text":text}]})
    };
    let first_a = owner.request("document.edit_local", first(&a, "A"))?;
    let other = owner.request("document.edit_local", first(&b, "B"))?;
    let next = json!({"thread_id":a["thread_id"],"op_id":"edit-2","_client":"editor","_external":"two","previous_op":"one",
        "sequence":2,"document_id":file["document_id"],"before_hash":hash(b"aAb"),"after_hash":hash(b"aA!b"),
        "edits":[{"start":2,"end":2,"text":"!"}]});
    let second = owner.request("document.edit_local", next.clone())?;
    assert_eq!(second["text"], "aA!b");
    assert_eq!(owner.request("document.edit_local", first(&b, "B"))?, other);
    let history = owner.request("thread.read", a.clone())?;
    assert_eq!(owner.request("thread.history", history)?["items"][2]["base_version"], first_a["authored_version"]);
    let events = owner
        .request("workspace.changes", json!({"thread_id":a["thread_id"],"after":0,"stream_id":cursor["stream_id"]}))?;
    assert_eq!(events["sequence"], 2);
    assert_eq!(events["events"][0]["client_instance_id"], "editor");
    assert_eq!(events["events"][1]["op_id"], "two");
    assert!(
        owner
            .request("workspace.changes", json!({"thread_id":b["thread_id"],"after":0,"stream_id":cursor["stream_id"]}))
            .is_err()
    );
    owner.request("document.undo",json!({"thread_id":a["thread_id"],"op_id":"undo","document_id":file["document_id"],"_client":"editor","_external":"undo"}))?;
    assert_eq!(read(owner, &a, &file)?["text"], "aAb");
    assert_eq!(read(owner, &b, &file)?["text"], "aBb");
    instance.restart();
    let owner = &mut instance.workspace;
    assert_eq!(owner.request("document.edit_local", next)?, second);
    assert_eq!(read(owner, &base, &file)?["text"], "ab");
    assert_eq!(owner.cursor()?["sequence"], 1);
    assert_eq!(owner.request("workspace.subscribe", a)?["sequence"], 3);
    Ok(())
}

#[test]
fn identical_native_operations_converge_in_opposite_orders_only_on_their_own_thread() -> Result<()> {
    let mut instance = TestWorkspace::new();
    let file = instance.create("doc", "abc");
    let owner = &mut instance.workspace;
    let root = owner.request("thread.read", json!({}))?;
    let child = fork(owner, &root, "child")?;
    let sibling = fork(owner, &root, "sibling")?;
    let copy = |label: &str| -> Result<Workspace> {
        let path = instance.directory.path().join(label);
        owner.connection.execute("VACUUM INTO ?", [path.to_string_lossy()])?;
        Workspace::open(&path, &instance.root)
    };
    let mut first = copy("one")?;
    let mut second = copy("two")?;
    let mut reversed = copy("reversed")?;
    let writer = |replica: &mut Workspace, operation: &str, position: usize| -> Result<Value> {
        replica.request(
            "document.edit",
            json!({"op_id":operation,"thread_id":child["thread_id"],"base_version":child["version"],
            "document_id":file["document_id"],"edits":[{"start":position,"end":position,"text":operation}]}),
        )?;
        replica.request("workspace.export", json!({"thread_id":child["thread_id"]}))
    };
    let a = writer(&mut first, "A", 1)?;
    let b = writer(&mut second, "B", 2)?;
    for (target, packets) in [(owner, [&a, &b, &a]), (&mut reversed, [&b, &a, &b])] {
        for (index, packet) in packets.into_iter().enumerate() {
            target.request(
                "workspace.import",
                json!({"thread_id":child["thread_id"],"op_id":format!("import-{index}"),"envelope":packet}),
            )?;
        }
        let head = target.request("thread.read", child.clone())?;
        assert_eq!(head["through"], 3);
        assert_eq!(read(target, &child, &file)?["text"], "aAbBc");
        for wrong in [&root, &sibling] {
            let mut packet = a.clone();
            if wrong == &root {
                packet.as_object_mut().context("envelope")?.remove("thread_id");
            } else {
                packet["thread_id"] = wrong["thread_id"].clone();
            }
            assert!(
                target
                    .request(
                        "workspace.import",
                        json!({"thread_id":wrong["thread_id"],"op_id":"forged","envelope":packet})
                    )
                    .is_err()
            );
            assert!(target.request("document.read",json!({"thread_id":wrong["thread_id"],"document_id":file["document_id"],"version":child["version"]})).is_err());
            assert_eq!(read(target, wrong, &file)?["text"], "abc");
        }
    }
    Ok(())
}

#[test]
fn failed_forks_do_not_publish_a_partial_head_or_consume_a_receipt() -> Result<()> {
    let mut instance = TestWorkspace::new();
    instance.create("a", "abc");
    let owner = &mut instance.workspace;
    let root = owner.request("thread.read", json!({}))?;
    owner.connection.execute_batch(
        "CREATE TEMP TRIGGER abort_fork BEFORE INSERT ON thread_heads
        BEGIN SELECT RAISE(ABORT,'failed fork'); END;",
    )?;
    assert!(fork(owner, &root, "fork").expect_err("fault injection").to_string().contains("failed fork"));
    assert_eq!(owner.request("thread.children", json!({}))?["items"], json!([]));
    owner.connection.execute_batch("DROP TRIGGER abort_fork")?;
    let child = fork(owner, &root, "fork")?;
    assert_eq!(fork(owner, &root, "fork")?, child);
    assert_eq!(owner.request("thread.read", json!({}))?, root);
    Ok(())
}

#[test]
fn forks_and_writes_share_operation_identity_and_preserve_the_empty_root() -> Result<()> {
    let mut instance = TestWorkspace::new();
    let owner = &mut instance.workspace;
    let empty = owner.request("thread.read", json!({}))?;
    owner.request("document.open", json!({"op_id":"first","path":"a","text":"hello"}))?;
    assert!(fork(owner, &empty, "first").is_err());
    let child = fork(owner, &empty, "fork")?;
    assert!(owner.request("document.open", json!({"op_id":"fork","path":"b","text":"no"})).is_err());
    assert_eq!(owner.request("worktree.list", child.clone())?["files"], json!([]));
    let head = owner.request("thread.read", child.clone())?;
    assert_eq!(head["through"], 0);
    assert!(owner.request("worktree.list", json!({"thread_id":child["thread_id"],"root_id":"absent"})).is_err());
    assert!(owner.request("document.open", json!({"thread_id":child["thread_id"],"op_id":"open","path":"a"})).is_err());
    assert!(owner.request("annotation.assign", child).is_err());
    Ok(())
}
