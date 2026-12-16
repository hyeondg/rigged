use std::hint::black_box;
use std::time::Instant;

use super::*;

const SOURCE: &str = "fn retry() { work(); }\nfn caller() { retry(); }\n// ";
const DOCUMENTS: usize = 1_000;
const THREADS: usize = 100_000;
const DENSE: usize = 10_000;

// Batch directly into Loro. Rewriting a full SQLite checkpoint per record
// would measure fixture ingestion instead of selection lookup.
fn populate(workspace: &mut Workspace, documents: usize, threads: usize, dense: usize) -> Result<()> {
    let source = format!("{SOURCE}{}\n", "abcdef".repeat(32));
    for number in 0..documents {
        let id = format!("doc-{number}");
        insert_record(
            &workspace.doc,
            "documents",
            &id,
            &json!({
                "document_id": id,"path":format!("src/file{number}.rs"),"created_at":"1"
            }),
        )?;
        workspace.doc.get_text(text_root(&id)).insert_utf8(0, &source)?;
    }
    workspace.doc.commit();
    workspace.snapshot = workspace.validate_project_at(&workspace.doc, &workspace.workspace_id, |_| true)?;
    let call = SOURCE.rfind("retry").context("missing call")?;
    let mut records = Vec::with_capacity(threads);
    for number in 0..documents {
        let id = format!("doc-{number}");
        let count = if number == 0 {
            dense
        } else {
            (threads - dense) / (documents - 1) + usize::from(number <= (threads - dense) % (documents - 1))
        };
        let mut ranges = BTreeMap::new();
        for index in 0..count {
            let start = match index {
                _ if number == 0 => call,
                0 => call,
                1 => 3,
                _ => SOURCE.len() + index % 180,
            };
            if let std::collections::btree_map::Entry::Vacant(slot) = ranges.entry(start) {
                slot.insert(workspace.original_range(&workspace.doc, &id, start, start + 5)?);
            }
            let original = ranges.get(&start).context("missing fixture range")?;
            let annotation_id = format!("{number:08x}-0000-4000-8000-{index:012x}");
            records.push((
                annotation_id.clone(),
                serde_json::to_string(&json!({
                    "annotation_id":annotation_id,"author":"benchmark","created_at":"2",
                    "original":original,"semantic":null,"body":"Keep the original retry behavior."
                }))?,
            ));
        }
    }
    assert_eq!(records.len(), threads);
    let annotations = workspace.doc.get_map(map_root("annotations"));
    for (id, record) in records {
        annotations.insert(&id, record)?;
    }
    workspace.doc.commit();
    let started = Instant::now();
    workspace.snapshot = workspace.validate_project_at(&workspace.doc, &workspace.workspace_id, |_| true)?;
    println!("projection_ms={:.3}", started.elapsed().as_secs_f64() * 1000.);
    Ok(())
}

fn measure<T>(label: &str, samples: usize, mut query: impl FnMut() -> Result<T>) -> Result<()> {
    let mut times = Vec::with_capacity(samples);
    for _ in 0..samples {
        let started = Instant::now();
        black_box(query()?);
        times.push(started.elapsed());
    }
    times.sort_unstable();
    let percentile = |percent: usize| times[(samples * percent).div_ceil(100) - 1].as_secs_f64() * 1000.;
    println!(
        "{label} n={samples} p50_ms={:.4} p95_ms={:.4} p99_ms={:.4}",
        percentile(50),
        percentile(95),
        percentile(99)
    );
    Ok(())
}

fn exercise(documents: usize, threads: usize, dense: usize, samples: usize) -> Result<()> {
    let mut instance = TestWorkspace::new();
    let workspace = &mut instance.workspace;
    populate(workspace, documents, threads, dense)?;
    let version = workspace.version();
    let start = SOURCE.rfind("retry").context("missing call")?;
    let end = start + 5;
    let provider = symbol_provider()?;
    for (id, expected) in [("doc-1", 1), ("doc-0", dense)] {
        let seed = json!({"document_id":id,"version":version,"start":start,"end":end});
        let mut native = seed.clone();
        native["max_depth"] = 0.into();
        let cold = Instant::now();
        let spans = workspace.threads_in(id, &version, start, end)?;
        println!("{id} cold_interval_ms={:.3} hits={}", cold.elapsed().as_secs_f64() * 1000., spans.len());
        assert_eq!(spans.len(), expected);
        measure(&format!("{id} interval"), samples, || workspace.threads_in(id, &version, start, end))?;
        let mut page = workspace.selection_context(native.clone(), &provider)?;
        assert_eq!(page["total"], expected);
        assert_eq!(page["next"].is_object(), expected > 64);
        measure(&format!("{id} native_page"), samples, || workspace.selection_context(native.clone(), &provider))?;
        let mut seen = Vec::new();
        loop {
            let threads = page["threads"].as_array().context("missing page")?;
            for thread in threads {
                seen.push(string(thread, "annotation_id")?.to_owned());
            }
            if page["next"].is_null() {
                break;
            }
            assert!(!threads.is_empty());
            assert_eq!(page["next"]["offset"], seen.len());
            page = workspace.request("context.page", page["next"].take())?;
        }
        assert!(seen.iter().eq(spans.iter().map(|span| &span.annotation_id)));
        let last = seen.last().context("missing final thread")?;
        let detail = workspace.request("context.read", json!({"context":page["context"],"annotation_id":last}))?;
        assert_eq!(detail["annotation_id"], *last);
        let cold = Instant::now();
        let page = workspace.selection_context(seed.clone(), &provider)?;
        println!(
            "{id} cold_syntax_ms={:.3} bytes={}",
            cold.elapsed().as_secs_f64() * 1000.,
            serde_json::to_vec(&page)?.len()
        );
        assert_eq!(page["semantic"]["references"][0]["targets"], json!([1]));
        assert_eq!(page["semantic"]["regions"][1]["preview"]["total"], usize::from(id == "doc-1"));
        measure(&format!("{id} syntax_page"), samples, || workspace.selection_context(seed.clone(), &provider))?;
        let target = page["semantic"]["regions"][1]["seed"].clone();
        measure(&format!("{id} cached_target"), samples, || workspace.selection_context(target.clone(), &provider))?;
    }
    Ok(())
}

#[test]
fn benchmark_fixture_includes_dense_pagination_and_symbol_edges() -> Result<()> {
    exercise(4, 100, 70, 3)
}

#[test]
#[ignore = "large in-memory workspace, run explicitly with --release"]
fn selection_scale() -> Result<()> {
    exercise(DOCUMENTS, THREADS, DENSE, 200)
}

#[test]
fn retained_forks_isolate_text_and_preserve_ancestry() -> Result<()> {
    let mut instance = TestWorkspace::new();
    let file = instance.create("demo.rs", "base");
    let id = string(&file, "document_id")?;
    let root = text_root(id);
    let base = instance.workspace.doc.state_frontiers();
    instance.edit(id, 4, 4, " parent");
    let parent = &instance.workspace.doc;
    let child = parent.fork_at(&base)?;
    let sibling = parent.fork_at(&base)?;
    child.get_text(root.as_str()).insert_utf8(4, " child")?;
    child.commit();
    let grandchild = child.fork_at(&child.state_frontiers())?;
    child.get_text(root.as_str()).insert_utf8(10, " later")?;
    child.commit();
    grandchild.get_text(root.as_str()).insert_utf8(10, " trial")?;
    grandchild.commit();
    assert_eq!(parent.get_text(root.as_str()).to_string(), "base parent");
    assert_eq!(sibling.get_text(root.as_str()).to_string(), "base");
    assert_eq!(child.get_text(root.as_str()).to_string(), "base child later");
    assert_eq!(grandchild.get_text(root.as_str()).to_string(), "base child trial");
    let restored = LoroDoc::new();
    restored.import(&grandchild.export(ExportMode::Snapshot)?)?;
    assert_eq!(restored.fork_at(&base)?.get_text(root.as_str()).to_string(), "base");
    assert_eq!(restored.get_text(root.as_str()).to_string(), "base child trial");
    Ok(())
}

#[test]
#[ignore = "measure retained history and fork costs on demand"]
fn retained_fork_growth() -> Result<()> {
    let mut instance = TestWorkspace::new();
    let file = instance.create("demo.rs", "base");
    let id = string(&file, "document_id")?;
    let mut count = 0;
    for edits in [1, 10, 100, 500] {
        while count < edits {
            instance.edit(id, 0, 0, "x");
            count += 1;
        }
        let parent = &instance.workspace.doc;
        let head = parent.state_frontiers();
        let bytes = parent.export(ExportMode::Snapshot)?.len();
        println!("edits={edits} snapshot_bytes={bytes}");
        measure("fork_at", 20, || Ok(parent.fork_at(&head)?))?;
    }
    Ok(())
}
