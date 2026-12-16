use store::Store;
use tempfile::TempDir;

use super::*;

struct TestWorkspace {
    directory: TempDir,
    root: PathBuf,
    db: PathBuf,
    workspace: Workspace,
}

impl TestWorkspace {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("project");
        fs::create_dir(&root).unwrap();
        let db = directory.path().join("state.sqlite3");
        drop(Store::open(&db, &root).unwrap());
        let workspace = Workspace::open(&db, &root).unwrap();
        Self { directory, root, db, workspace }
    }

    fn restart(&mut self) {
        self.workspace = Workspace::open(&self.db, &self.root).unwrap();
    }

    fn request(&mut self, method: &str, mut input: Value) -> Value {
        if !input.as_object().unwrap().contains_key("op_id") {
            input["op_id"] = uuid().into();
        }
        self.workspace.request(method, input).unwrap()
    }

    fn create(&mut self, path: &str, text: &str) -> Value {
        self.request("document.open", json!({"path":path,"text":text}))
    }

    fn read(&self, id: &str) -> DocumentView {
        self.workspace.document(id, None).unwrap()
    }

    fn edit(&mut self, id: &str, start: usize, end: usize, text: &str) -> Value {
        let base = self.read(id).version;
        self.request(
            "document.edit",
            json!({"document_id":id,"base_version":base,
            "edits":[{"start":start,"end":end,"text":text}]}),
        )
    }

    fn export(&mut self) -> Value {
        self.request("workspace.export", json!({}))
    }

    fn import(&mut self, envelope: Value) -> Value {
        self.request("workspace.import", json!({"envelope":envelope}))
    }
}

#[test]
fn offline_edits_converge_and_survive_duplicate_import_and_restart() {
    let mut a = TestWorkspace::new();
    let doc = a.create("main.rs", "abc");
    let id = doc["document_id"].as_str().unwrap();
    let mut b = TestWorkspace::new();
    b.import(a.export());
    a.edit(id, 1, 1, "α");
    b.edit(id, 1, 1, "한");
    let from_a = a.export();
    let from_b = b.export();
    a.import(from_b.clone());
    b.import(from_a);
    assert_eq!(a.read(id).text, b.read(id).text);
    assert!(a.read(id).text.contains('α'));
    assert!(a.read(id).text.contains('한'));
    let before = a.read(id).text;
    a.import(from_b);
    assert_eq!(a.read(id).text, before);
    let replica = a.workspace.replica_id();
    a.restart();
    assert_eq!(a.read(id).text, before);
    assert_eq!(a.workspace.replica_id(), replica);
    assert_ne!(a.workspace.replica_id(), b.workspace.replica_id());
}

#[test]
fn unicode_anchors_survive_edits_restart_and_keep_original_deletion_evidence() {
    let mut a = TestWorkspace::new();
    let doc = a.create("unicode.rs", "ab한🙂z");
    let id = doc["document_id"].as_str().unwrap();
    let annotation = a.request(
        "annotation.create",
        json!({
            "document_id":id,"version":doc["version"],"start":2,"end":9,"body":"Inspect Unicode",
            "semantic":{"symbol_id":"symbol-1","intent":"selected_subtree"},
        }),
    );
    let annotation_id = annotation["annotation_id"].as_str().unwrap();
    assert_eq!(annotation["original"]["quote"], "한🙂");
    a.edit(id, 0, 0, "é");
    a.restart();
    let attached = a.workspace.annotation(annotation_id, None).unwrap();
    assert_eq!(attached["resolution"]["status"], "present_unchanged");
    assert_eq!(attached["resolution"]["targets"][0]["start"], 4);
    assert_eq!(attached["resolution"]["targets"][0]["end"], 11);
    assert_eq!(attached["semantic"]["symbol_id"], "symbol-1");
    a.edit(id, 4, 11, "");
    let deleted = a.workspace.annotation(annotation_id, None).unwrap();
    assert_eq!(deleted["resolution"]["status"], "deleted");
    assert_eq!(deleted["original"]["quote"], "한🙂");
    assert_eq!(deleted["original"]["start"], 2);
    assert_eq!(a.workspace.document(id, Some(doc["version"].as_str().unwrap())).unwrap().text, "ab한🙂z");
}

#[test]
fn invalid_or_stale_edits_are_atomic() {
    let mut a = TestWorkspace::new();
    let doc = a.create("a.txt", "a🙂b");
    let id = doc["document_id"].as_str().unwrap();
    let before = a.export();
    let bad = a.workspace.request(
        "document.edit",
        json!({"op_id":"invalid-boundary","document_id":id,
        "base_version":doc["version"],"edits":[{"start":0,"end":1,"text":"x"},{"start":2,"end":3,"text":"y"}]}),
    );
    assert!(bad.unwrap_err().to_string().contains("UTF-8"));
    assert_eq!(before, a.export());
    a.edit(id, 0, 1, "x");
    let before = a.export();
    let stale = a.workspace.request(
        "document.edit",
        json!({"op_id":"stale","document_id":id,
        "base_version":doc["version"],"edits":[{"start":0,"end":1,"text":"z"}]}),
    );
    assert!(stale.unwrap_err().to_string().starts_with("stale_version:"));
    assert_eq!(before, a.export());
    assert_eq!(a.read(id).text, "x🙂b");
    a.edit(id, 0, 1, "a");
    assert_eq!(a.read(id).text, "a🙂b");
    assert!(
        a.workspace
            .validate_text_base(id, doc["version"].as_str().unwrap())
            .unwrap_err()
            .to_string()
            .starts_with("stale_version:"),
        "equal bytes must not hide intervening edit history"
    );
}

#[test]
fn idempotent_retry_is_exact_and_mismatched_retry_is_rejected() {
    let mut a = TestWorkspace::new();
    let input = json!({"op_id":"create-once","path":"a.txt","text":"original"});
    let first = a.workspace.request("document.open", input.clone()).unwrap();
    assert_eq!(a.workspace.request("document.open", input.clone()).unwrap(), first);
    a.restart();
    assert_eq!(a.workspace.request("document.open", input).unwrap(), first);
    let conflicting = a
        .workspace
        .request(
            "document.open",
            json!({
                "op_id":"create-once","path":"a.txt","text":"different",
            }),
        )
        .unwrap_err();
    assert!(conflicting.to_string().starts_with("idempotency_conflict:"));
    assert_eq!(a.workspace.documents().unwrap().len(), 1);
}

#[test]
fn concurrent_rebindings_remain_ambiguous_until_explicitly_acknowledged() -> Result<()> {
    let mut a = TestWorkspace::new();
    let doc = a.create("a.rs", "one two three");
    let id = doc["document_id"].as_str().unwrap();
    let annotation = a.request(
        "annotation.create",
        json!({"document_id":id,"version":doc["version"],
        "start":0,"end":3,"body":"Question"}),
    );
    let annotation_id = annotation["annotation_id"].as_str().unwrap();
    let mut b = TestWorkspace::new();
    b.import(a.export());
    a.request(
        "annotation.rebind",
        json!({"op_id":"claim-A","annotation_id":annotation_id,
        "document_id":id,"version":a.read(id).version,"start":4,"end":7,"supersedes":[]}),
    );
    b.request(
        "annotation.rebind",
        json!({"op_id":"claim-B","annotation_id":annotation_id,
        "document_id":id,"version":b.read(id).version,"start":8,"end":13,"supersedes":[]}),
    );
    let before = a.workspace.threads_in(id, &a.workspace.version(), 0, 13).unwrap();
    assert!(matches!(before.as_slice(), [ThreadSpan { ambiguous: false, .. }]));
    let ea = a.export();
    let eb = b.export();
    a.import(eb);
    b.import(ea);
    let candidates = a.workspace.threads_in(id, &a.workspace.version(), 0, 13).unwrap();
    assert_eq!(candidates.len(), 2);
    assert!(candidates.iter().all(|span| span.ambiguous));
    assert_eq!(candidates, b.workspace.threads_in(id, &b.workspace.version(), 0, 13).unwrap());
    let page = a
        .workspace
        .request("context.selection", json!({"document_id":id,"version":a.workspace.version(),"start":0,"end":13}))?;
    assert_eq!(page["total"], 1);
    assert_eq!(page["threads"][0]["matches"], json!(candidates));
    let merged = a.workspace.annotation(annotation_id, None).unwrap();
    assert_eq!(merged["resolution"]["status"], "ambiguous");
    assert_eq!(merged["resolution"]["claim_ids"], json!(["claim-A", "claim-B"]));
    assert_eq!(merged["resolution"], b.workspace.annotation(annotation_id, None).unwrap()["resolution"]);
    let resolved = a.request(
        "annotation.rebind",
        json!({"annotation_id":annotation_id,"document_id":id,
        "version":a.read(id).version,"start":4,"end":7,"supersedes":["claim-A","claim-B"]}),
    );
    assert_eq!(resolved["resolution"]["status"], "present_unchanged");
    assert_eq!(resolved["claims"].as_array().unwrap().len(), 3);
    assert_eq!(resolved["original"]["quote"], "one");
    Ok(())
}

#[test]
fn selective_undo_excludes_other_documents_metadata_and_imported_edits() {
    let mut a = TestWorkspace::new();
    let first = a.create("first.txt", "A");
    let second = a.create("second.txt", "B");
    let first_id = first["document_id"].as_str().unwrap();
    let second_id = second["document_id"].as_str().unwrap();
    let mut b = TestWorkspace::new();
    b.import(a.export());
    a.edit(first_id, 1, 1, "local");
    a.edit(second_id, 1, 1, "other");
    let annotation = a.request(
        "annotation.create",
        json!({"document_id":first_id,
        "version":a.read(first_id).version,"start":0,"end":1,"body":"Keep this"}),
    );
    b.edit(first_id, 0, 0, "remote");
    a.import(b.export());
    a.request("document.undo", json!({"document_id":first_id}));
    assert_eq!(a.read(first_id).text, "remoteA");
    assert_eq!(a.read(second_id).text, "Bother");
    assert!(a.workspace.annotation(annotation["annotation_id"].as_str().unwrap(), None).is_ok());
    a.request("document.redo", json!({"document_id":first_id}));
    assert_eq!(a.read(first_id).text, "remoteAlocal");
    a.restart();
    assert!(
        a.workspace
            .request("document.undo", json!({"op_id":uuid(),"document_id":first_id}))
            .unwrap_err()
            .to_string()
            .starts_with("undo_unavailable:")
    );
}

#[test]
fn agent_replacement_preserves_unchanged_anchors_and_is_excluded_from_user_undo() {
    let mut a = TestWorkspace::new();
    let doc = a.create("a.txt", "first KEEP last");
    let id = doc["document_id"].as_str().unwrap();
    let annotation = a.request(
        "annotation.create",
        json!({"document_id":id,"version":doc["version"],
        "start":6,"end":10,"body":"Preserve identity"}),
    );
    a.edit(id, 0, 0, "local ");
    let current = a.read(id);
    a.request(
        "document.replace",
        json!({"document_id":id,"base_version":current.version,
        "text":"local changed KEEP ending","origin":"agent:run-1"}),
    );
    let resolved = a.workspace.annotation(annotation["annotation_id"].as_str().unwrap(), None).unwrap();
    assert_eq!(resolved["resolution"]["status"], "present_unchanged");
    assert_eq!(resolved["resolution"]["targets"][0]["surviving_original_characters"], 4);
    a.request("document.undo", json!({"document_id":id}));
    assert_eq!(a.read(id).text, "changed KEEP ending");
    a.request("document.redo", json!({"document_id":id}));
    assert_eq!(a.read(id).text, "local changed KEEP ending");
}

#[test]
fn selected_span_excludes_external_boundary_insertions_and_keeps_internal_insertions() {
    let mut a = TestWorkspace::new();
    let doc = a.create("a.txt", "a한🙂z");
    let id = doc["document_id"].as_str().unwrap();
    let annotation = a.request(
        "annotation.create",
        json!({"document_id":id,"version":doc["version"],
        "start":1,"end":8,"body":"Selected span"}),
    );
    let annotation_id = annotation["annotation_id"].as_str().unwrap();
    a.edit(id, 8, 8, "outside-right");
    a.edit(id, 1, 1, "outside-left");
    let resolved = a.workspace.annotation(annotation_id, None).unwrap();
    assert_eq!(resolved["resolution"]["targets"][0]["quote"], "한🙂");
    assert_eq!(resolved["resolution"]["status"], "present_unchanged");
    let start = resolved["resolution"]["targets"][0]["start"].as_u64().unwrap() as usize;
    a.edit(id, start + 3, start + 3, "inside");
    let resolved = a.workspace.annotation(annotation_id, None).unwrap();
    assert_eq!(resolved["resolution"]["targets"][0]["quote"], "한inside🙂");
    assert_eq!(resolved["resolution"]["status"], "present_modified");
    let at_creation = a.workspace.documents_at_version(doc["version"].as_str().unwrap()).unwrap();
    assert_eq!(at_creation[0].text, "a한🙂z");
}

#[test]
fn import_cannot_delete_an_existing_immutable_claim() {
    let mut a = TestWorkspace::new();
    let doc = a.create("a.txt", "abc");
    let annotation = a.request(
        "annotation.create",
        json!({"document_id":doc["document_id"],
        "version":doc["version"],"start":0,"end":1,"body":"Retain evidence"}),
    );
    let before = a.export();
    let before_documents = serde_json::to_value(a.workspace.documents().unwrap()).unwrap();
    let before_annotation = a.workspace.annotation(annotation["annotation_id"].as_str().unwrap(), None).unwrap();
    let before_records: BTreeMap<_, _> =
        MAPS.iter().map(|namespace| (*namespace, read_map(&a.workspace.doc, namespace).unwrap())).collect();
    let forged = LoroDoc::new();
    forged.import(&BASE64.decode(before["data"].as_str().unwrap()).unwrap()).unwrap();
    forged.get_map(map_root("annotations")).delete(annotation["annotation_id"].as_str().unwrap()).unwrap();
    forged.commit();
    let bad = json!({"format":FORMAT,"workspace_id":before["workspace_id"],
        "data":BASE64.encode(forged.export(ExportMode::Snapshot).unwrap())});
    let error = a.workspace.request("workspace.import", json!({"op_id":"bad-import","envelope":bad})).unwrap_err();
    assert!(error.to_string().contains("deletes or overwrites immutable"));
    // Native snapshots are not canonical encodings: reading a previously lazy
    // empty container can change exported bytes without creating an operation.
    // Compare causal frontiers and authoritative records to test atomicity.
    assert_eq!(a.workspace.version(), before["version"].as_str().unwrap());
    assert_eq!(serde_json::to_value(a.workspace.documents().unwrap()).unwrap(), before_documents);
    assert_eq!(a.workspace.annotation(annotation["annotation_id"].as_str().unwrap(), None).unwrap(), before_annotation);
    for (namespace, records) in &before_records {
        assert_eq!(read_map(&a.workspace.doc, namespace).unwrap(), *records);
    }
    let rejected_receipts: i64 = a
        .workspace
        .connection
        .query_row("SELECT count(*) FROM workspace_receipts WHERE op_id='bad-import'", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rejected_receipts, 0);
    a.restart();
    assert_eq!(a.workspace.version(), before["version"].as_str().unwrap());
    assert_eq!(a.workspace.annotation(annotation["annotation_id"].as_str().unwrap(), None).unwrap(), before_annotation);
}

#[test]
fn concurrent_reply_reopens_resolution_without_discarding_the_decision() {
    let mut a = TestWorkspace::new();
    let document = a.create("a.txt", "text");
    let annotation = a.request(
        "annotation.create",
        json!({"document_id":document["document_id"],
        "version":document["version"],"start":0,"end":4,"body":"Discussion"}),
    );
    let id = annotation["annotation_id"].as_str().unwrap();
    let mut b = TestWorkspace::new();
    b.import(a.export());
    let resolved = a.request("annotation.set_status", json!({"annotation_id":id,"status":"resolved"}));
    assert_eq!(resolved["status"], "resolved");
    b.request("annotation.reply", json!({"op_id":"offline-reply","annotation_id":id,"body":"An additional concern"}));
    let ea = a.export();
    let eb = b.export();
    a.import(eb);
    b.import(ea);
    for replica in [&a, &b] {
        let thread = replica.workspace.annotation(id, None).unwrap();
        assert_eq!(thread["status"], "open");
        assert_eq!(thread["reopened_by_reply_ids"], json!(["offline-reply"]));
        assert_eq!(thread["status_claims"][0]["status"], "resolved");
    }
    let resolved = a.request("annotation.set_status", json!({"annotation_id":id,"status":"resolved"}));
    assert_eq!(resolved["status"], "resolved");
    assert_eq!(resolved["status_claims"][0]["observed_reply_ids"], json!(["offline-reply"]));
}

#[test]
fn root_binding_immutable_records_and_replicated_assignments() {
    let mut a = TestWorkspace::new();
    a.create("a.txt", "a");
    a.workspace
        .put_record(
            "assignments",
            "assignment-1",
            json!({"assignment_id":"assignment-1",
        "executor_replica":a.workspace.replica_id(),"agent":"reviewer"}),
        )
        .unwrap();
    assert!(a.workspace.put_record("assignments", "assignment-1", json!({"different":true})).is_err());
    let mut b = TestWorkspace::new();
    b.import(a.export());
    assert_eq!(a.workspace.records("assignments").unwrap(), b.workspace.records("assignments").unwrap());
    let wrong_root = a.directory.path().join("wrong-root");
    fs::create_dir(&wrong_root).unwrap();
    assert!(Workspace::open(&a.db, &wrong_root).err().unwrap().to_string().starts_with("root_mismatch:"));
    let connection = Connection::open(&a.db).unwrap();
    assert!(connection.execute("DELETE FROM workspace_receipts", []).is_err());
    assert!(connection.execute("UPDATE workspace_changes SET method='tampered'", []).is_err());
}

#[test]
fn projections_share_unchanged_documents_and_keep_historical_unicode_ranges() -> Result<()> {
    let mut instance = TestWorkspace::new();
    let first = instance.create("first.rs", "a한🙂\r\n");
    let second = instance.create("second.rs", "b");
    let id = string(&first, "document_id")?;
    let other = string(&second, "document_id")?;
    let version = instance.workspace.snapshot.version.clone();
    let original = instance.workspace.projected(&instance.workspace.doc, id)?;
    let unrelated = instance.workspace.projected(&instance.workspace.doc, other)?;

    assert_eq!(original.text_in(1, 8)?, "한🙂");
    assert!(original.text_in(2, 8).is_err());
    assert!(original.text_in(0, 10).is_err());
    assert_eq!(instance.read(id).line_count, 2);
    let thread = instance.request(
        "annotation.create",
        json!({
            "document_id":id,"version":version,"start":1,"end":8,"body":"unicode"
        }),
    );
    instance.request("annotation.reply", json!({"annotation_id":thread["annotation_id"],"body":"reply"}));
    assert!(Arc::ptr_eq(&original, &instance.workspace.projected(&instance.workspace.doc, id)?));
    instance.edit(id, 1, 8, "c");
    assert!(Arc::ptr_eq(&unrelated, &instance.workspace.projected(&instance.workspace.doc, other)?));
    assert_eq!(instance.read(id).text, "ac\n");
    assert_eq!(original.text_in(1, 8)?, "한🙂");
    assert_eq!(instance.workspace.capture_range(id, &version, 1, 8)?["quote"], "한🙂");
    instance.restart();
    assert_eq!(instance.workspace.document(id, Some(&version))?.text, "a한🙂\n");
    assert_eq!(instance.read(id).text, "ac\n");
    Ok(())
}

#[test]
fn failed_checkpoint_keeps_the_published_projection() -> Result<()> {
    let mut instance = TestWorkspace::new();
    let document = instance.create("rollback.rs", "before");
    let id = string(&document, "document_id")?;
    let before = instance.workspace.projected(&instance.workspace.doc, id)?;
    instance.workspace.connection.execute_batch(
        "CREATE TEMP TRIGGER fail_receipt BEFORE INSERT ON workspace_receipts
         BEGIN SELECT RAISE(ABORT, 'injected receipt failure'); END;",
    )?;
    let error = instance
        .workspace
        .request(
            "document.edit",
            json!({
                "op_id":"failed-edit", "document_id":id, "base_version":document["version"],
                "edits":[{"start":0,"end":6,"text":"after"}]
            }),
        )
        .expect_err("receipt should fail");
    assert!(error.to_string().contains("injected receipt failure"));
    assert_eq!(instance.workspace.snapshot.version, document["version"]);
    assert_eq!(instance.workspace.version(), instance.workspace.snapshot.version);
    assert!(Arc::ptr_eq(&before, &instance.workspace.projected(&instance.workspace.doc, id)?));
    assert_eq!(instance.read(id).text, "before");
    instance.restart();
    assert_eq!(instance.read(id).text, "before");
    Ok(())
}

#[test]
fn native_thread_index_tracks_origins_and_historical_bindings() -> Result<()> {
    let mut instance = TestWorkspace::new();
    let first = instance.create("one.rs", "abcde");
    let second = instance.create("two.rs", "한🙂");
    let id = string(&first, "document_id")?;
    let other = string(&second, "document_id")?;
    let note = instance.request(
        "annotation.create",
        json!({
            "document_id":id,"version":first["version"],"start":1,"end":4,"body":"check"
        }),
    );
    let thread_id = string(&note, "annotation_id")?;
    let version = instance.workspace.version();
    let original = instance.workspace.threads_in(id, &version, 2, 3)?;
    assert_eq!(original.len(), 1);
    assert!(instance.workspace.threads_in(id, &version, 4, 4)?.is_empty());
    assert!(instance.workspace.threads_in(other, &version, 1, 2).is_err());
    instance.request("annotation.reply", json!({"annotation_id":thread_id,"body":"reply"}));
    assert!(instance.workspace.thread_indexes.contains_key(id));
    instance.edit(id, 0, 0, "한");
    let shifted = instance.workspace.threads_in(id, &instance.workspace.version(), 4, 5)?;
    assert!(matches!(shifted.as_slice(), [ThreadSpan { start: 4, end: 7, .. }]));
    instance.request("document.undo", json!({"document_id":id}));
    assert_eq!(instance.workspace.threads_in(id, &instance.workspace.version(), 2, 3)?, original);
    instance.request("document.redo", json!({"document_id":id}));
    assert_eq!(instance.workspace.threads_in(id, &instance.workspace.version(), 4, 5)?, shifted);
    instance.edit(id, 4, 7, "bcd");
    assert_eq!(instance.read(id).text, "한abcde");
    assert!(instance.workspace.threads_in(id, &instance.workspace.version(), 0, 8)?.is_empty());
    assert_eq!(instance.workspace.threads_in(id, &version, 2, 3)?, original);
    instance.request("document.undo", json!({"document_id":id}));
    // Undo restores the bytes using new insertion IDs, not the deleted origins.
    assert_eq!(instance.read(id).text, "한abcde");
    assert_eq!(instance.workspace.annotation(thread_id, None)?["resolution"]["status"], "deleted");
    assert!(instance.workspace.threads_in(id, &instance.workspace.version(), 4, 5)?.is_empty());
    let before = instance.workspace.version();
    assert!(instance.workspace.threads_in(other, &before, 0, 7)?.is_empty());
    instance.request(
        "annotation.rebind",
        json!({
            "op_id":"move","annotation_id":thread_id,"version":before,"document_id":other,
            "start":3,"end":7,"supersedes":[]
        }),
    );
    let after = instance.workspace.version();
    assert!(instance.workspace.threads_in(id, &after, 0, 8)?.is_empty());
    let rebound = instance.workspace.threads_in(other, &after, 3, 3)?;
    assert!(matches!(rebound.as_slice(), [ThreadSpan{claim_id:Some(claim),ambiguous:false,..}] if claim=="move"));
    instance.restart();
    assert_eq!(instance.workspace.threads_in(other, &after, 3, 7)?, rebound);
    assert_eq!(instance.workspace.threads_in(id, &version, 2, 3)?, original);
    Ok(())
}

#[test]
fn context_pages_and_detail_reads_survive_edits_and_restart() -> Result<()> {
    let mut instance = TestWorkspace::new();
    let document = instance.create("example.rs", "abc한def");
    let id = string(&document, "document_id")?;
    let mut ids = Vec::new();
    for (start, end) in [(0, 9), (2, 6), (3, 7), (6, 9)] {
        let note = instance.request(
            "annotation.create",
            json!({
                "document_id":id,"version":document["version"],"start":start,"end":end,
                "body":"x".repeat(50_000)
            }),
        );
        ids.push(note["annotation_id"].clone());
    }
    let version = instance.workspace.version();
    let seed = json!({"version":version,"document_id":id,"start":3,"end":6});
    let first = instance.workspace.request("context.selection", seed.clone())?;
    assert_eq!(first["root"]["text"], "한");
    assert_eq!(first["total"], 3);
    assert_eq!(first["threads"][0]["annotation_id"], ids[0]);
    assert_eq!(first["threads"][1]["annotation_id"], ids[1]);
    assert_eq!(first["next"]["offset"], 2);
    instance.request("annotation.reply", json!({"annotation_id":ids[0],"body":"later"}));
    instance.edit(id, 0, 9, "new");
    instance.restart();
    let page = instance.workspace.request("context.page", first["next"].clone())?;
    assert_eq!(page["threads"][0]["annotation_id"], ids[2]);
    assert!(page["next"].is_null());
    assert_eq!(page["context"], first["context"]);
    assert_eq!(instance.workspace.request("context.selection", seed)?, first);
    let read = |id: &Value| json!({"context":first["context"],"annotation_id":id});
    let detail = instance.workspace.request("context.read", read(&ids[0]))?;
    assert_eq!(detail["version"], version);
    assert_eq!(detail["replies"], json!([]));
    assert!(instance.workspace.request("context.read", read(&ids[3])).is_err());
    let mut bad = first["next"].clone();
    bad["context"]["seed"]["end"] = 9.into();
    assert!(instance.workspace.request("context.page", bad).is_err());
    let focal = instance.workspace.request(
        "context.selection",
        json!({
            "version":instance.workspace.version(),"annotation_id":ids[0]
        }),
    )?;
    assert_eq!(focal["total"], 1);
    assert_eq!(focal["focus"]["status"], "deleted");
    assert!(focal["root"].is_null());
    assert_eq!(focal["threads"][0]["original"]["quote"], "abc한def");
    Ok(())
}

#[test]
fn thread_context_is_focal_first_and_rejects_mixed_seeds() -> Result<()> {
    let mut instance = TestWorkspace::new();
    let doc = instance.create("main.rs", "abc");
    let id = string(&doc, "document_id")?;
    let mut thread = Value::Null;
    for (start, end) in [(0, 3), (1, 2)] {
        thread = instance.request(
            "annotation.create",
            json!({
                "version":doc["version"],"document_id":id,"start":start,"end":end,"body":"hello"
            }),
        );
    }
    let seed = json!({"version":thread["version"],"annotation_id":thread["annotation_id"]});
    let result = instance.workspace.request("context.selection", seed.clone())?;
    assert_eq!(result["total"], 2);
    assert_eq!(result["root"]["text"], "b");
    assert_eq!(result["threads"][0]["annotation_id"], thread["annotation_id"]);
    assert_eq!(result["threads"][0]["matches"][0]["start"], 1);
    let mut invalid = seed;
    invalid["document_id"] = id.into();
    assert!(instance.workspace.request("context.selection", invalid).is_err());
    Ok(())
}

fn symbol_provider() -> Result<semantic::SemanticIndex> {
    semantic::SemanticIndex::fixture(
        "rust",
        tree_sitter_rust::LANGUAGE.into(),
        Some(
            "(function_item name: (identifier) @name body: (block) @body) @definition.function
              (call_expression function: (identifier) @name) @reference.call",
        ),
    )
}

#[test]
fn local_symbol_context_pairs_each_target_with_its_own_pinned_discussion() -> Result<()> {
    let provider = symbol_provider()?;
    let mut instance = TestWorkspace::new();
    let code = "// 한🙂\nfn retry() { work(); }\nfn caller() { retry(); unrelated(); }\nfn unrelated() {}";
    let doc = instance.create("source.rs", code);
    let id = string(&doc, "document_id")?;
    let call = code.rfind("retry").context("missing call")?;
    let body = code.find("work").context("missing body")?;
    let mut notes = Vec::new();
    for (pos, label) in [(call, "selected"), (body, "implementation")] {
        let note = instance.request(
            "annotation.create",
            json!({
                "document_id":id,"version":doc["version"],"start":pos,"end":pos+4,"body":label
            }),
        );
        notes.push(note["annotation_id"].clone());
    }
    let version = instance.workspace.version();
    let seed = json!({"annotation_id":notes[0],"version":version});
    let result = instance.workspace.selection_context(seed.clone(), &provider)?;
    assert_eq!(result["root"]["text"], "retr");
    assert_eq!(result["total"], 1);
    let semantic = &result["semantic"];
    assert_eq!(semantic["status"], "ready");
    assert_eq!(semantic["coverage"]["references_configured"], true);
    assert_eq!(semantic["regions"][0]["name"], "caller");
    assert_eq!(semantic["enclosing"], 0);
    assert_eq!(semantic["references"].as_array().map(Vec::len), Some(1));
    assert_eq!(semantic["references"][0]["name"], "retry");
    assert_eq!(semantic["references"][0]["confidence"], "inferred");
    assert_eq!(semantic["references"][0]["targets"], json!([1]));
    let target = &semantic["regions"][1];
    let preview = &target["preview"];
    assert_eq!(preview["text"], "fn retry() { work(); }");
    assert_eq!(preview["total"], 1);
    assert_eq!(preview["threads"][0]["annotation_id"], notes[1]);
    assert_eq!(preview["threads"][0]["original"]["quote"], "work");
    let direct = instance.workspace.selection_context(target["seed"].clone(), &provider)?;
    assert_eq!(direct["context"], preview["context"]);
    assert_eq!(direct["threads"], preview["threads"]);
    assert!(direct.get("semantic").is_none());
    instance.request("annotation.reply", json!({"annotation_id":notes[1],"body":"later"}));
    instance.edit(id, 0, 0, "fn retry() {}\n");
    let current = instance
        .workspace
        .selection_context(json!({"version":instance.workspace.version(),"annotation_id":notes[0]}), &provider)?;
    assert_eq!(current["semantic"]["references"][0]["confidence"], "ambiguous");
    assert_eq!(current["semantic"]["references"][0]["targets"].as_array().map(Vec::len), Some(2));
    let read =
        instance.workspace.request("context.read", json!({"context":preview["context"],"annotation_id":notes[1]}))?;
    assert_eq!(read["replies"], json!([]));
    assert_eq!(instance.workspace.selection_context(seed.clone(), &provider)?, result);
    instance.restart();
    assert_eq!(instance.workspace.selection_context(seed, &symbol_provider()?)?, result);
    Ok(())
}

#[test]
fn local_symbol_context_is_bounded_and_keeps_direct_threads_without_a_parser() -> Result<()> {
    let provider = symbol_provider()?;
    let mut instance = TestWorkspace::new();
    let code = format!("fn big() {{ /*{}*/ }}\nfn caller() {{ big(); }}", "x".repeat(140_000));
    let doc = instance.create("large.rs", &code);
    let start = code.rfind("big").context("missing call")?;
    let note = instance.request(
        "annotation.create",
        json!({"document_id":doc["document_id"],"version":doc["version"],
        "start":start,"end":start+3,"body":"why?"}),
    );
    let mut seed = json!({"version":note["version"],"document_id":doc["document_id"],"start":start,"end":start});
    let result = instance.workspace.selection_context(seed.clone(), &provider)?;
    let target = &result["semantic"]["regions"][1];
    assert_eq!(target["name"], "big");
    assert!(target.get("preview").is_none());
    assert_eq!(result["semantic"]["truncated"], true);
    let retrieved = instance.workspace.selection_context(target["seed"].clone(), &provider)?;
    assert!(string(&retrieved["root"], "text")?.len() > 140_000);
    assert_eq!(retrieved["total"], 0);
    let native = instance.workspace.selection_context(seed.clone(), &semantic::SemanticIndex::default())?;
    assert_eq!(native["coverage"]["semantic"], "unconfigured");
    assert_eq!(native["total"], 1);
    assert_eq!(native["threads"], result["threads"]);
    seed["max_depth"] = 2.into();
    assert!(instance.workspace.selection_context(seed, &provider).is_err());
    Ok(())
}

#[path = "tests_benchmark.rs"]
mod benchmark;
#[path = "tests_branches.rs"]
mod branches;
#[path = "tests_hardening.rs"]
mod hardening;
#[path = "tests_memory.rs"]
mod memory;

#[test]
fn thread_history_tracks_authored_bases_across_client_chains_and_restarts() -> Result<()> {
    let mut instance = TestWorkspace::new();
    let file = instance.create("demo.rs", "ab");
    let doc = string(&file, "document_id")?;
    let first = json!({"_client":"neovim","_external":"one","op_id":"nvim-1","document_id":doc,
        "base_version":file["version"],"sequence":1,"before_hash":hash(b"ab"),"after_hash":hash(b"aNb"),
        "edits":[{"start":1,"end":1,"text":"N"}]});
    let second = json!({"_client":"vscode","_external":"one","op_id":"code-1","document_id":doc,
        "base_version":file["version"],"sequence":1,"before_hash":hash(b"ab"),"after_hash":hash(b"aVb"),
        "edits":[{"start":1,"end":1,"text":"V"}]});
    let third = json!({"_client":"vscode","_external":"two","op_id":"code-2","document_id":doc,
        "previous_op":"one","sequence":2,"before_hash":hash(b"aVb"),"after_hash":hash(b"aV!b"),
        "edits":[{"start":2,"end":2,"text":"!"}]});
    let nvim = instance.workspace.request("document.edit_local", first)?;
    let vscode = instance.workspace.request("document.edit_local", second)?;
    let next = instance.workspace.request("document.edit_local", third.clone())?;
    let snapshot = instance.workspace.request("thread.read", json!({}))?;
    assert_eq!(snapshot["through"], 4);
    let history = instance.workspace.request("thread.history", snapshot.clone())?;
    let items = history["items"].as_array().context("missing history")?;
    assert_eq!(items.len(), 4);
    assert_eq!(items[1]["actor"]["kind"], "human");
    assert_eq!(items[1]["actor"], items[2]["actor"]);
    assert_ne!(items[1]["delta_id"], items[2]["delta_id"]);
    assert_eq!(items[2]["before_version"], nvim["version"]);
    assert_eq!(items[2]["base_version"], file["version"]);
    assert_eq!(items[3]["base_version"], vscode["authored_version"]);
    assert_eq!(items[3]["after_version"], next["version"]);
    assert_eq!(instance.workspace.document(doc, Some(string(&items[3], "authored_version")?))?.text, "aV!b");
    instance.restart();
    assert_eq!(next, instance.workspace.request("document.edit_local", third)?);
    assert_eq!(history, instance.workspace.request("thread.history", snapshot.clone())?);
    let mut cursor = snapshot;
    cursor["limit"] = json!(2);
    let page = instance.workspace.request("thread.history", cursor.clone())?;
    assert_eq!(page["done"], false);
    instance.edit(doc, 0, 0, "later");
    cursor["after"] = page["next"].clone();
    let last = instance.workspace.request("thread.history", cursor.clone())?;
    assert_eq!(last["done"], true);
    assert_eq!(last["items"], json!(items[2..]));
    cursor["stream_id"] = json!("wrong");
    assert!(instance.workspace.request("thread.history", cursor).is_err());
    Ok(())
}

#[test]
fn thread_origins_replicate_once_without_conferring_local_authority() -> Result<()> {
    let mut first = TestWorkspace::new();
    let mut second = TestWorkspace::new();
    let file = first.create("demo.rs", "original");
    let doc = string(&file, "document_id")?;
    let note = first.request(
        "annotation.create",
        json!({"version":file["version"],"document_id":doc,
        "start":0,"end":1,"body":"question","actor":{"kind":"ai_agent","id":"forged"},"author":"agent"}),
    );
    let root = first.workspace.request("thread.read", json!({}))?;
    let history = first.workspace.request("thread.history", root.clone())?;
    let envelope = first.export();
    second.import(envelope.clone());
    second.import(envelope);
    let mirror = second.workspace.request("thread.read", json!({}))?;
    assert_eq!(root["thread_id"], mirror["thread_id"]);
    assert_ne!(root["stream_id"], mirror["stream_id"]);
    second.restart();
    let remote = second.workspace.request("thread.history", mirror)?;
    let items = remote["items"].as_array().context("missing items")?;
    assert_eq!(items.len(), 2);
    for item in items {
        assert_eq!(item["source"], "imported");
        assert_eq!(item["actor"]["kind"], "human");
        assert_eq!(item["file_id"], doc);
        assert_eq!(item["actor"], history["items"][0]["actor"]);
    }
    assert!(items.iter().any(|v| v["delta_id"] == note["delta_id"] && v["discussion_id"] == note["annotation_id"]));
    assert!(items.iter().any(|v| v["delta_id"] == file["delta_id"]));
    assert!(second.workspace.request("thread.history", root).is_err());
    Ok(())
}

#[test]
fn delta_admission_rolls_back_the_entire_mutation() -> Result<()> {
    let mut instance = TestWorkspace::new();
    let before = instance.workspace.request("thread.read", json!({}))?;
    let input = json!({"op_id":"test","path":"demo","text":"original"});
    let mut wrong = input.clone();
    wrong["thread_id"] = json!("unrelated");
    assert!(instance.workspace.request("document.open", wrong).is_err());
    instance.workspace.connection.execute_batch(
        "CREATE TEMP TRIGGER reject_delta BEFORE INSERT ON thread_deltas
        BEGIN SELECT RAISE(ABORT,'injected delta failure'); END;",
    )?;
    assert!(
        instance
            .workspace
            .request("document.open", input.clone())
            .expect_err("must roll back")
            .to_string()
            .contains("injected delta failure")
    );
    assert!(instance.workspace.documents()?.is_empty());
    instance.restart();
    assert_eq!(before, instance.workspace.request("thread.read", json!({}))?);
    assert_eq!(instance.workspace.cursor()?["sequence"], 0);
    let created = instance.workspace.request("document.open", input)?;
    assert!(created["delta_id"].is_string());
    assert_eq!(instance.workspace.cursor()?["sequence"], 1);
    assert!(instance.workspace.connection.execute("DELETE FROM thread_deltas", []).is_err());
    assert!(instance.workspace.connection.execute("UPDATE thread_deltas SET source='legacy'", []).is_err());
    Ok(())
}

#[test]
fn thread_upgrade_keeps_v1_receipts_and_discussion_sources() -> Result<()> {
    let mut instance = TestWorkspace::new();
    let file = instance.create("demo.rs", "before");
    let doc = string(&file, "document_id")?;
    let input = json!({"op_id":"comment","version":file["version"],"document_id":doc,"start":0,"end":2,"body":"why?"});
    let note = instance.workspace.request("annotation.create", input.clone())?;
    let cursor = instance.workspace.cursor()?;
    instance.workspace.connection.execute_batch(
        "DROP TRIGGER publish_workspace;
         DROP TRIGGER publish_branch;
         DROP TRIGGER append_thread_history;
         DROP TABLE thread_history_entries;
         DROP TABLE thread_updates;
         DROP INDEX thread_change_versions;
         ALTER TABLE workspace_changes DROP COLUMN branch_id;
         DROP TABLE thread_heads;
         DROP TABLE thread_forks;
         DROP TABLE thread_deltas;
         UPDATE workspace_meta SET value='1' WHERE key='schema_version';",
    )?;
    for _ in 0..2 {
        instance.restart();
        assert_eq!(cursor, instance.workspace.cursor()?);
        assert_eq!(instance.workspace.request("annotation.create", input.clone())?, note);
        let head = instance.workspace.request("thread.read", json!({}))?;
        let history = instance.workspace.request("thread.history", head)?;
        let item = &history["items"][1];
        assert_eq!(item["source"], "legacy");
        assert!(item["actor"].is_null());
        assert!(item["base_version"].is_null());
        assert_eq!(item["discussion_id"], note["annotation_id"]);
        assert_eq!(item["file_id"], doc);
        assert_eq!(item["delta_id"], note["delta_id"]);
        assert_eq!(instance.workspace.document(doc, Some(string(&file, "version")?))?.text, "before");
    }
    Ok(())
}

#[test]
fn thread_retirement_fences_delayed_edits_and_keeps_the_original_file() -> Result<()> {
    let mut instance = TestWorkspace::new();
    let file = instance.create("demo.rs", "a");
    let id = string(&file, "document_id")?;
    let retired = instance.request("document.retire", json!({"document_id":id, "base_version":file["version"]}));
    let replacement = instance.create("demo.rs", "other");
    let snapshot = instance.workspace.request("thread.read", json!({}))?;
    let delayed = json!({"_client":"editor","_external":"first","op_id":"edit-1","document_id":id,
        "sequence":1, "base_version":file["version"], "before_hash":hash(b"a"),"after_hash":hash(b"ab"),
        "edits":[{"start":1,"end":1,"text":"b"}]});
    let error = instance.workspace.request("document.edit_local", delayed).expect_err("the original file was retired");
    assert!(error.to_string().starts_with("retired:"));
    assert_eq!(instance.workspace.request("thread.read", json!({}))?, snapshot);
    let history = instance.workspace.request("thread.history", snapshot)?;
    let item = &history["items"][1];
    assert_eq!(item["delta_id"], retired["delta_id"]);
    assert_eq!(item["file_id"], id);
    assert_ne!(item["file_id"], replacement["document_id"]);
    let before = instance.workspace.document(id, Some(string(item, "base_version")?))?;
    assert!(!before.retired);
    assert_eq!(before.text, "a");
    assert!(instance.workspace.document(id, Some(string(item, "authored_version")?))?.retired);
    Ok(())
}

#[test]
fn thread_rejects_inconsistent_delta_metadata_before_adopting_a_replica() -> Result<()> {
    let mut first = TestWorkspace::new();
    let mut second = TestWorkspace::new();
    let original = second.workspace.request("thread.read", json!({}))?;
    first.request("document.open", json!({"op_id":"seed","path":"demo.rs","text":"a"}));
    let record = require_record(&first.workspace.doc, "operations", "seed")?;
    for key in ["delta_id", "base_version", "authored_version"] {
        let mut altered = record.clone();
        altered["delta"][key] = json!("wrong");
        first.workspace.doc.get_map(map_root("operations")).insert("seed", serde_json::to_string(&altered)?)?;
        first.workspace.doc.commit();
        let packet = first.export();
        let result = second.workspace.request("workspace.import", json!({"op_id":"attempt","envelope":packet}));
        assert!(result.expect_err("invalid Delta must fail").to_string().starts_with("invalid_params:"));
        assert_eq!(original, second.workspace.request("thread.read", json!({}))?);
        assert!(second.workspace.documents()?.is_empty());
    }
    Ok(())
}

#[test]
fn actor_identity_survives_renames_and_legacy_records() -> Result<()> {
    let mut instance = TestWorkspace::new();
    let reviewer = instance.workspace.agent_actor("native:review", Some("First name"));
    let legacy: Actor = serde_json::from_value(json!({"kind":"ai_agent","id":reviewer.id}))?;
    assert_eq!(legacy.uuid, reviewer.uuid);
    assert_eq!(legacy.name, "review");
    instance.restart();
    let renamed = instance.workspace.agent_actor("native:review", Some("Second name"));
    assert_eq!(reviewer.uuid, renamed.uuid);
    assert_ne!(reviewer.name, renamed.name);
    let first = Actor::delegated_agent("Reviewer", "native:review");
    let second = Actor::delegated_agent("Reviewer", "native:review");
    assert_ne!(first.uuid, second.uuid);
    let mut forged = json!(first);
    forged["uuid"] = json!(second.uuid);
    assert!(serde_json::from_value::<Actor>(forged).is_err());
    let mut invalid = json!(reviewer);
    invalid["name"] = "bad\nname".into();
    assert!(serde_json::from_value::<Actor>(invalid).is_err());
    Ok(())
}
