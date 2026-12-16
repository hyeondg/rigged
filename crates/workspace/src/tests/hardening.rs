use super::*;

struct History(u64);

impl History {
    fn pick(&mut self, length: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 as usize % length
    }

    fn range(&mut self, text: &str) -> (usize, usize) {
        let offsets = text.char_indices().map(|(offset, _)| offset).chain([text.len()]).collect::<Vec<_>>();
        let first = self.pick(offsets.len());
        let last = first + self.pick((offsets.len() - first).min(6));
        (offsets[first], offsets[last])
    }

    fn edit(&mut self, instance: &mut TestWorkspace, id: &str, step: usize) {
        let mut expected = instance.read(id).text;
        let (start, end) = self.range(&expected);
        let fragments = ["한", "🙂", "e\u{301}", "\n", "ab", "", "{}", "\t", "é"];
        let inserted = match step % 7 {
            0 if end > start => &expected[start..end],
            _ if end == start => "β",
            _ => fragments[self.pick(fragments.len())],
        }
        .to_owned();
        expected.replace_range(start..end, &inserted);
        instance.edit(id, start, end, &inserted);
        assert_eq!(instance.read(id).text, expected, "step {step}");
    }
}

// Derive the oracle from complete discussion views without consulting the
// interval tree, its summary bounds or the selection pagination code.
fn exhaustive(workspace: &mut Workspace, version: &str, id: &str) -> Result<Vec<ThreadSpan>> {
    let result = workspace.request("annotation.list", json!({"version":version}))?;
    let mut spans = Vec::new();
    for note in result["annotations"].as_array().context("missing threads")? {
        let resolution = &note["resolution"];
        let claims = resolution["claim_ids"].as_array().context("missing claim IDs")?;
        for (position, target) in resolution["targets"].as_array().context("missing targets")?.iter().enumerate() {
            if target["document_id"] != id
                || !matches!(
                    target["status"].as_str(),
                    Some("present_unchanged" | "present_modified" | "partially_deleted")
                )
            {
                continue;
            }
            spans.push(ThreadSpan {
                annotation_id: string(note, "annotation_id")?.into(),
                claim_id: claims.get(position).and_then(Value::as_str).map(str::to_owned),
                ambiguous: resolution["status"] == "ambiguous",
                start: integer(target, "start")?,
                end: integer(target, "end")?,
            });
        }
    }
    spans.sort();
    Ok(spans)
}

fn check(workspace: &mut Workspace, version: &str, id: &str, ranges: &[(usize, usize)]) -> Result<()> {
    let all = exhaustive(workspace, version, id)?;
    let text = workspace.document(id, Some(version))?.text;
    for &(start, end) in ranges {
        let expected = all
            .iter()
            .filter(|span| {
                let selected = |offset| if start == end { offset == start } else { (start..end).contains(&offset) };
                if span.start == span.end { selected(span.start) } else { (span.start..span.end).any(selected) }
            })
            .cloned()
            .collect::<Vec<_>>();
        let actual = workspace.threads_in(id, version, start, end)?;
        assert_eq!(actual, expected, "{id} {version} {start}..{end} {text:?}");
        let mut page = workspace
            .request("context.selection", json!({"version":version,"document_id":id,"start":start,"end":end}))?;
        assert_eq!(page["root"]["text"], text[start..end]);
        let mut ids = BTreeSet::new();
        let mut matches = Vec::new();
        loop {
            for thread in page["threads"].as_array().context("missing threads")? {
                assert!(ids.insert(string(thread, "annotation_id")?.to_owned()));
                matches.extend(thread["matches"].as_array().context("missing matches")?.iter().cloned());
            }
            if page["next"].is_null() {
                break;
            }
            assert_eq!(page["next"]["offset"], ids.len());
            page = workspace.request("context.page", page["next"].take())?;
        }
        assert_eq!(ids.len(), integer(&page, "total")?);
        let mut expected = expected.iter().map(serde_json::to_value).collect::<std::result::Result<Vec<_>, _>>()?;
        matches.sort_by_cached_key(Value::to_string);
        expected.sort_by_cached_key(Value::to_string);
        assert_eq!(matches, expected, "{version} {start}..{end}");
    }
    Ok(())
}

fn annotate(instance: &mut TestWorkspace, id: &str, start: usize, end: usize) -> Result<String> {
    let note = instance.request(
        "annotation.create",
        json!({"document_id":id,
        "version":instance.workspace.version(),"start":start,"end":end,"body":"reason"}),
    );
    Ok(string(&note, "annotation_id")?.into())
}

#[test]
fn randomized_origins_and_bindings_match_exhaustive_resolution() -> Result<()> {
    for seed in [0xd5ed_76bc, 0xe721_f43a] {
        let mut history = History(seed);
        let mut instance = TestWorkspace::new();
        let first = instance.create("a.rs", "a🙂b\r\ncde\u{301}f한\r\n");
        let second = instance.create("b.rs", "hello\n");
        let ids = [string(&first, "document_id")?, string(&second, "document_id")?];
        let mut threads = Vec::new();
        for id in ids {
            let length = instance.read(id).text.len();
            for (start, end) in [(0, length), (0, 0), (1, 1), (length, length), (0, 1)] {
                threads.push(annotate(&mut instance, id, start, end)?);
            }
        }
        let mut retained = Vec::new();
        for step in 0..36 {
            let id = ids[history.pick(ids.len())];
            let thread = &threads[history.pick(threads.len())];
            match step % 9 {
                1 => {
                    let (start, end) = history.range(&instance.read(id).text);
                    threads.push(annotate(&mut instance, id, start, end)?);
                }
                3 => {
                    let note = instance.workspace.annotation(thread, None)?;
                    let (start, end) = history.range(&instance.read(id).text);
                    instance.request(
                        "annotation.rebind",
                        json!({"document_id":id,"annotation_id":thread,"version":note["version"],
                        "start":start,"end":end,"supersedes":note["resolution"]["claim_ids"]}),
                    );
                }
                4 => {
                    instance.request("annotation.reply", json!({"annotation_id":thread,"body":"response"}));
                }
                6 => {
                    instance.edit(id, 0, 0, "🦀");
                    instance.request("document.undo", json!({"document_id":id}));
                    let undone = instance.workspace.version();
                    check(&mut instance.workspace, &undone, id, &[(0, 0)])?;
                    instance.request("document.redo", json!({"document_id":id}));
                }
                8 => instance.restart(),
                _ => history.edit(&mut instance, id, step),
            }
            let version = instance.workspace.version();
            for document in ids {
                let text = instance.read(document).text;
                let end = text.len();
                let caret = history.range(&text).0;
                let ranges = [(0, end), (end, end), (caret, caret), history.range(&text)];
                check(&mut instance.workspace, &version, document, &ranges)?;
                if step % 12 == 0 {
                    retained.push((document, version.clone(), ranges));
                }
            }
        }
        instance.restart();
        for (id, version, ranges) in retained {
            check(&mut instance.workspace, &version, id, &ranges)?;
        }
    }
    Ok(())
}

#[test]
fn concurrent_selection_histories_converge_after_duplicate_import_and_restart() -> Result<()> {
    let mut history = History(0x77a1_90ed);
    let mut first = TestWorkspace::new();
    let mut second = TestWorkspace::new();
    let left = first.create("left.rs", "fn one() { 한(); }\n");
    let right = first.create("right.rs", "fn two() { one(); }\n");
    let ids = [string(&left, "document_id")?, string(&right, "document_id")?];
    let focal = annotate(&mut first, ids[0], 3, 6)?;
    second.import(first.export());
    for round in 0..5 {
        let base = first.workspace.annotation(&focal, None)?;
        for (side, instance) in [&mut first, &mut second].into_iter().enumerate() {
            let id = ids[side];
            let length = instance.read(id).text.len();
            check(&mut instance.workspace, string(&base, "version")?, id, &[(0, length)])?;
            for step in 0..3 {
                history.edit(instance, id, step + round);
            }
            instance.edit(ids[0], 0, 0, if side == 0 { "α" } else { "β" });
            let length = instance.read(id).text.len();
            instance.request("annotation.rebind",json!({"document_id":id,"annotation_id":focal,
                "version":instance.workspace.version(),"start":0,"end":length,"supersedes":base["resolution"]["claim_ids"]}));
            instance.request("annotation.reply", json!({"annotation_id":focal,"body":format!("{side}-{round}")}));
        }
        let pending = second.workspace.version();
        assert!(first.workspace.threads_in(ids[0], &pending, 0, 0).is_err());
        let from_first = first.export();
        let from_second = second.export();
        first.import(from_second.clone());
        second.import(from_first.clone());
        first.import(from_second);
        second.import(from_first);
        first.restart();
        let version = first.workspace.version();
        assert_eq!(version, second.workspace.version());
        assert_eq!(first.workspace.annotation(&focal, None)?, second.workspace.annotation(&focal, None)?);
        assert_eq!(first.workspace.annotation(&focal, None)?["resolution"]["status"], "ambiguous");
        for id in ids {
            let text = first.read(id).text;
            assert_eq!(text, second.read(id).text);
            let ranges = [(0, text.len()), (0, 0), history.range(&text)];
            for instance in [&mut first, &mut second] {
                check(&mut instance.workspace, &version, id, &ranges)?;
                check(&mut instance.workspace, &pending, id, &[(0, 0)])?;
            }
            let seed = json!({"version":version,"document_id":id,"start":0,"end":text.len()});
            assert_eq!(
                first.workspace.request("context.selection", seed.clone())?,
                second.workspace.request("context.selection", seed)?
            );
        }
    }
    Ok(())
}
