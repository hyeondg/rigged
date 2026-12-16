use semantic::SemanticIndex;

use super::*;

fn lookup(instance: &mut TestWorkspace, method: &str, params: Value) -> Result<Value> {
    instance.workspace.memory(method, &params, &SemanticIndex::default())
}

fn item<'a>(page: &'a Value, file: &Value) -> Result<&'a Value> {
    page["items"]
        .as_array()
        .context("items")?
        .iter()
        .find(|entry| entry["file_id"] == file["document_id"])
        .context("missing File ID")
}

#[test]
fn renamed_and_replaced_paths_survive_index_replay_without_aliasing() -> Result<()> {
    let mut instance = TestWorkspace::new();
    let file = instance.create("src/client.rs", "café λ");
    let old = json!({"path":"src/client.rs"});
    let original = lookup(&mut instance, "memory.for_file", old.clone())?;
    let renamed =
        instance.request("document.rename", json!({"document_id":file["document_id"],"path":"src/transport.rs"}));
    let by_old = lookup(&mut instance, "memory.for_file", old.clone())?;
    assert_eq!(item(&by_old, &file)?["match"], json!(["historical_path"]));
    assert_eq!(item(&by_old, &file)?["path"], "src/transport.rs");
    let by_new = lookup(&mut instance, "memory.for_file", json!({"path":"src/transport.rs"}))?;
    let result = item(&by_new, &file)?;
    assert_eq!(result["match"], json!(["current_path"]));
    assert_eq!(result["evidence"][0]["delta_id"], renamed["delta_id"]);
    assert_eq!(result["evidence"][1]["path"], "src/client.rs");
    assert_eq!(result["evidence"][1]["version"], file["version"]);
    let other = instance.create("src/client.rs", "another file");
    let both = lookup(&mut instance, "memory.for_file", old.clone())?;
    assert_eq!(both["ambiguous"], true);
    assert_eq!(item(&both, &other)?["match"], json!(["current_path"]));
    assert_eq!(item(&both, &file)?["match"], json!(["historical_path"]));
    let query = json!({"query":"café"});
    let hit = lookup(&mut instance, "memory.related", query.clone())?;
    assert_eq!(hit["items"].as_array().context("items")?.len(), 1);
    assert_eq!(item(&hit, &file)?["path"], "src/transport.rs");
    for _ in 0..2 {
        instance.restart();
        assert_eq!(lookup(&mut instance, "memory.for_file", old.clone())?, both);
        assert_eq!(lookup(&mut instance, "memory.related", query.clone())?, hit);
        assert_eq!(
            lookup(&mut instance, "memory.for_file", json!({"path":"src/client.rs","version":file["version"]}))?,
            original
        );
    }
    instance.request("document.retire", json!({"document_id":other["document_id"],"base_version":other["version"]}));
    let fresh = instance.create("src/client.rs", "new incarnation");
    let all = lookup(&mut instance, "memory.for_file", old)?;
    assert_eq!(item(&all, &fresh)?["retired"], false);
    assert_eq!(item(&all, &other)?["match"], json!(["retired_path"]));
    assert_eq!(lookup(&mut instance, "memory.related", json!({"query":"another"}))?["items"], json!([]));
    Ok(())
}

#[test]
fn search_is_pinned_to_the_explicit_branch_set_and_never_uses_future_discussions() -> Result<()> {
    let mut instance = TestWorkspace::new();
    let file = instance.create("a.txt", "🙂 구문");
    let note = instance.request(
        "annotation.create",
        json!({"document_id":file["document_id"],"version":file["version"],
        "start":0,"end":4,"body":"cancel watchdog"}),
    );
    let root = instance.request("thread.read", json!({}));
    let child = instance.request("thread.fork", json!({"version":root["version"]}));
    let other = instance.request("thread.fork", json!({"version":root["version"]}));
    let search = json!({"query":"watchdog"});
    let before = lookup(&mut instance, "memory.related", search.clone())?;
    let inherited = lookup(
        &mut instance,
        "memory.for_file",
        json!({"thread_id":child["thread_id"],"file_id":file["document_id"]}),
    )?;
    let hit = item(&inherited, &file)?;
    assert_eq!(hit["thread_id"], child["thread_id"]);
    assert_eq!(hit["evidence"][0]["thread_id"], root["thread_id"]);
    assert_eq!(hit["evidence"][0]["delta_id"], note["delta_id"]);
    assert_eq!(hit["spans"][0]["end"], 4);
    let reply = instance.request(
        "annotation.reply",
        json!({"thread_id":child["thread_id"],"annotation_id":note["annotation_id"],
        "body":"재시도 guardrail"}),
    );
    instance.request(
        "document.replace",
        json!({"thread_id":other["thread_id"],"document_id":file["document_id"],
        "base_version":other["version"],"text":"siblingprivate"}),
    );
    assert_eq!(lookup(&mut instance, "memory.related", search.clone())?, before);
    let mut query = json!({"query":"재시도"});
    assert_eq!(lookup(&mut instance, "memory.related", query.clone())?["items"], json!([]));
    query["scope"] = "selected".into();
    query["threads"] = json!([{"thread_id":child["thread_id"],"version":reply["version"]}]);
    let page = lookup(&mut instance, "memory.related", query.clone())?;
    let hit = item(&page, &file)?;
    assert_eq!(hit["thread_id"], child["thread_id"]);
    assert_eq!(hit["excerpt"]["discussion_id"], note["annotation_id"]);
    assert_eq!(hit["excerpt"]["reply_id"], reply["replies"][0]["reply_id"]);
    assert_eq!(hit["evidence"][0]["delta_id"], reply["delta_id"]);
    assert!(!page.to_string().contains(string(&other, "thread_id")?));
    let later = instance.request(
        "annotation.reply",
        json!({"thread_id":child["thread_id"],
        "annotation_id":note["annotation_id"],"body":"something else"}),
    );
    let current = lookup(&mut instance, "memory.related", json!({"thread_id":child["thread_id"],"query":"guardrail"}))?;
    let evidence = &item(&current, &file)?["evidence"];
    assert_eq!(evidence[0]["delta_id"], reply["delta_id"]);
    assert_eq!(evidence[1]["delta_id"], later["delta_id"]);
    let actor = hit["evidence"][0]["actor_id"].clone();
    let actors = lookup(&mut instance, "memory.related", json!({"query":actor,"thread_id":child["thread_id"]}))?;
    assert_eq!(item(&actors, &file)?["match"], json!(["actor_id"]));
    let uuid = &hit["evidence"][0]["actor"]["uuid"];
    let by_uuid = lookup(&mut instance, "memory.related", json!({"query":uuid,"thread_id":child["thread_id"]}))?;
    assert_eq!(item(&by_uuid, &file)?["evidence"], item(&actors, &file)?["evidence"]);
    instance.restart();
    assert_eq!(lookup(&mut instance, "memory.related", query.clone())?, page);
    query["threads"][0]["version"] = child["version"].clone();
    assert_eq!(lookup(&mut instance, "memory.related", query.clone())?["items"], json!([]));
    query["threads"][0]["version"] = root["version"].clone();
    assert!(lookup(&mut instance, "memory.related", query).is_err());
    assert_eq!(
        lookup(&mut instance, "memory.related", json!({"query":"watchdog","version":file["version"]}))?["items"],
        json!([])
    );
    Ok(())
}

#[test]
fn syntax_expands_a_discussion_to_candidate_callers_with_versioned_byte_ranges() -> Result<()> {
    let mut instance = TestWorkspace::new();
    let file = instance.create("api.rs", "fn retry() {}");
    let caller = instance.create("consumer.rs", "fn work() { retry(); }");
    let note = instance.request(
        "annotation.create",
        json!({"document_id":file["document_id"],"version":file["version"],
        "start":3,"end":8,"body":"backpressure"}),
    );
    let params = json!({"query":"backpressure"});
    let lexical = lookup(&mut instance, "memory.related", params.clone())?;
    assert_eq!(lexical["coverage"][0]["search"]["definition_coverage"], 0);
    assert_eq!(lexical["items"].as_array().context("items")?.len(), 1);
    let syntax = SemanticIndex::fixture(
        "rust",
        tree_sitter_rust::LANGUAGE.into(),
        Some(
            "(function_item name: (identifier) @name) @definition.function
        (call_expression function: (identifier) @reference.call)",
        ),
    )?;
    let results = instance.workspace.memory("memory.related", &params, &syntax)?;
    assert_eq!(results["coverage"][0]["search"]["reference_coverage"], 2);
    assert_eq!(results["items"][0]["excerpt"]["discussion_id"], note["annotation_id"]);
    let via = item(&results, &caller)?;
    assert_eq!(via["match"], json!(["symbol_candidate"]));
    assert_eq!(via["symbol"]["confidence"], "name_only");
    assert_eq!(via["symbol"]["via_file_id"], file["document_id"]);
    assert_eq!(via["symbol"]["range"], json!({"start":12,"end":17}));
    assert_eq!(via["version"], note["version"]);
    let symbols = instance.workspace.memory("memory.related", &json!({"query":"retry"}), &syntax)?;
    assert_eq!(item(&symbols, &file)?["symbol"]["confidence"], "syntax");
    assert_eq!(item(&symbols, &caller)?["symbol"]["confidence"], "name_only");
    assert_eq!(lookup(&mut instance, "memory.related", params)?, lexical);
    Ok(())
}

#[test]
fn reverse_lookup_pages_remain_stable_and_reject_malformed_or_unpinned_requests() -> Result<()> {
    let mut instance = TestWorkspace::new();
    let first = instance.create("a", "one");
    instance.create("b", "two");
    let page = lookup(&mut instance, "memory.for_thread", json!({"limit":1}))?;
    instance.create("c", "three");
    let next = lookup(&mut instance, "memory.for_thread", json!({"offset":page["next"],"version":page["version"]}))?;
    assert_eq!(next["done"], true);
    assert_eq!(next["next"], 2);
    assert_ne!(next["items"][0]["file_id"], page["items"][0]["file_id"]);
    for params in [
        json!({"offset":1}),
        json!({"workspace_id":"other"}),
        json!({"root_id":"other"}),
        json!({"scope":"all"}),
        json!({"threads":[{"thread_id":page["thread_id"],"version":page["version"]}]}),
        json!({"scope":"selected","threads":[{"thread_id":page["thread_id"],"version":page["version"]}]}),
        json!({"index_revision":"changed"}),
        json!({"version":"bad"}),
        json!({"thread_id":"unknown"}),
    ] {
        assert!(lookup(&mut instance, "memory.for_thread", params).is_err());
    }
    assert!(lookup(&mut instance, "memory.for_file", json!({"file_id":first["document_id"],"path":"b"})).is_err());
    assert!(lookup(&mut instance, "memory.related", json!({"query":" "})).is_err());
    assert_eq!(lookup(&mut instance, "memory.related", json!({"query":"\"* -:()"}))?["items"], json!([]));
    Ok(())
}

#[test]
fn imports_and_rebindings_preserve_source_identity_across_multiple_renames() -> Result<()> {
    let mut peer = TestWorkspace::new();
    let file = peer.create("old", "initial");
    let target = peer.create("other", "new");
    let note = peer.request(
        "annotation.create",
        json!({"document_id":file["document_id"],"version":file["version"],
        "start":0,"end":3,"body":"reconsider"}),
    );
    let mut instance = TestWorkspace::new();
    instance.import(peer.export());
    let rebound = instance.request(
        "annotation.rebind",
        json!({"annotation_id":note["annotation_id"],"document_id":target["document_id"],
        "version":target["version"],"start":0,"end":2,"supersedes":[]}),
    );
    let alias = instance.request("document.rename", json!({"document_id":file["document_id"],"path":"middle"}));
    instance.request("document.rename", json!({"document_id":file["document_id"],"path":"new"}));
    instance.edit(string(&file, "document_id")?, 0, 0, "!");
    let hit = lookup(&mut instance, "memory.for_file", json!({"path":"middle"}))?;
    let proof = &item(&hit, &file)?["evidence"][0];
    assert_eq!(proof["delta_id"], alias["delta_id"]);
    assert_eq!(proof["path"], "middle");
    let results = lookup(&mut instance, "memory.related", json!({"query":"reconsider"}))?;
    assert_eq!(item(&results, &file)?["spans"], json!([]));
    let moved = item(&results, &target)?;
    assert_eq!(moved["spans"][0]["annotation_id"], note["annotation_id"]);
    assert_eq!(moved["evidence"][0]["file_id"], file["document_id"]);
    assert_eq!(moved["evidence"][0]["source"], "imported");
    assert_eq!(moved["evidence"][0]["delta_id"], note["delta_id"]);
    assert_eq!(moved["evidence"][1]["delta_id"], rebound["delta_id"]);
    instance.restart();
    assert_eq!(lookup(&mut instance, "memory.related", json!({"query":"reconsider"}))?, results);
    Ok(())
}
