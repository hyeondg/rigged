use anyhow::{Context, Result};
use coordinates::{
    Anchors, Edit, EditBatch, Projection, Resolution, initialize, local_anchors, local_bytes,
    lsp::{Encoding, Lines},
    syntax, text_in,
};
use loro::LoroDoc;
use text::{Buffer, BufferId, BufferSnapshot, ReplicaId};
use tree_sitter::Parser;

fn snapshot(id: u64, source: &str) -> Result<BufferSnapshot> {
    Ok(Buffer::new(ReplicaId::LOCAL, BufferId::new(id)?, source).into_snapshot())
}

#[test]
fn one_selection_crosses_replicated_history_rope_lsp_and_syntax() -> Result<()> {
    let before = "/*🙂*/ fn café() {}\n";
    let doc = LoroDoc::new();
    let text = doc.get_text("file");
    initialize(&text, before)?;
    doc.commit();
    let pinned = doc.fork();
    let buffer = snapshot(1, before)?;
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_rust::LANGUAGE.into())?;
    let tree = parser.parse(before, None).context("parse")?;
    let name = tree
        .root_node()
        .named_child(1)
        .and_then(|node| node.child_by_field_name("name"))
        .context("name")?;
    let bytes = syntax::range(name);
    assert_eq!(text_in(buffer.as_rope(), bytes.clone())?, "café");
    assert_eq!(
        syntax::points(buffer.as_rope(), bytes.clone())?,
        name.start_position()..name.end_position()
    );
    let local = local_anchors(&buffer, bytes.clone())?;
    assert!(local_bytes(&snapshot(2, before)?, local.clone()).is_err());
    let anchors = Anchors::capture(&text, local_bytes(&buffer, local)?)?;
    let mirror = Lines::new(buffer.as_rope().clone());
    for (encoding, column) in [
        (Encoding::Utf8, 12),
        (Encoding::Utf16, 10),
        (Encoding::Utf32, 9),
    ] {
        let wire = mirror.encode_range(bytes.clone(), encoding)?;
        assert_eq!(wire["start"]["character"], column);
        assert_eq!(mirror.range(&wire, encoding), Some(bytes.clone()));
    }
    let prefix = "// 한\n";
    let mut edits = [
        Edit {
            range: bytes.end..bytes.end,
            replacement: "_new",
        },
        Edit {
            range: 0..0,
            replacement: prefix,
        },
    ];
    let batch = EditBatch::new(&buffer, &mut edits, 1024)?;
    let projected = batch.snapshot()?;
    batch.apply(&text)?;
    doc.commit();
    let after = projected.text();
    assert_eq!(text.to_string(), after);
    let shifted = bytes.start + prefix.len()..bytes.end + prefix.len();
    assert_eq!(
        anchors.resolve(&doc, "file")?,
        Resolution::Located(Projection {
            bytes: shifted.clone(),
            original_count: 4,
            surviving_count: 4
        })
    );
    assert_eq!(
        anchors.resolve(&pinned, "file")?,
        Resolution::Located(Projection {
            bytes,
            original_count: 4,
            surviving_count: 4
        })
    );
    assert_eq!(text_in(projected.as_rope(), shifted)?, "café");
    let updated = syntax::edited(&tree, before, &after);
    let incremental = parser
        .parse(&after, Some(&updated))
        .context("incremental")?;
    let cold = parser.parse(&after, None).context("cold")?;
    assert_eq!(
        incremental.root_node().to_sexp(),
        cold.root_node().to_sexp()
    );
    assert_eq!(tree.root_node().end_byte(), before.len());
    Ok(())
}

#[test]
fn invalid_boundaries_never_become_edits() -> Result<()> {
    let buffer = snapshot(1, "🙂a")?;
    let source = LoroDoc::new();
    let text = source.get_text("file");
    initialize(&text, "🙂a")?;
    source.commit();
    assert!(Anchors::capture(&text, 1..4).is_err());
    for range in [1..4, 0..6, usize::MAX..usize::MAX] {
        assert!(local_anchors(&buffer, range.clone()).is_err());
        assert!(syntax::points(buffer.as_rope(), range.clone()).is_err());
        let mut edits = [Edit {
            range,
            replacement: "x",
        }];
        assert!(EditBatch::new(&buffer, &mut edits, 100).is_err());
    }
    let mut edits = [
        Edit {
            range: 0..4,
            replacement: "y",
        },
        Edit {
            range: 0..0,
            replacement: "x",
        },
    ];
    assert!(EditBatch::new(&buffer, &mut edits, 100).is_err());
    assert_eq!(text.to_string(), "🙂a");
    for caret in [0, 4, 5] {
        let anchors = local_anchors(&buffer, caret..caret)?;
        assert_eq!(local_bytes(&buffer, anchors)?, caret..caret);
    }
    Ok(())
}

#[test]
fn empty_document_caret_and_legacy_opposing_cursors_follow_insertions() -> Result<()> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use loro::cursor::Side;

    let doc = LoroDoc::new();
    let text = doc.get_text("file");
    let caret = Anchors::capture(&text, 0..0)?;
    let mut wire = serde_json::to_value(&caret)?;
    assert_eq!(wire["start_cursor"], wire["end_cursor"]);
    let left = text.get_cursor(0, Side::Left).context("left cursor")?;
    wire["end_cursor"] = STANDARD.encode(left.encode()).into();
    wire.as_object_mut()
        .context("anchor")?
        .remove("range_policy");
    let legacy: Anchors = serde_json::from_value(wire)?;
    legacy.verify_at_origin(&text, 0..0, "")?;
    text.insert(0, "한🙂")?;
    doc.commit();
    for anchor in [caret, legacy] {
        assert_eq!(
            anchor.resolve(&doc, "file")?,
            Resolution::Located(Projection {
                bytes: 7..7,
                original_count: 0,
                surviving_count: 0,
            })
        );
    }
    Ok(())
}

#[test]
fn surviving_ids_bound_selection_until_total_deletion() -> Result<()> {
    let doc = LoroDoc::new();
    let text = doc.get_text("file");
    text.insert(0, "aB한Dz")?;
    doc.commit();
    let selection = Anchors::capture(&text, 1..6)?;
    text.delete(3, 1)?;
    text.delete(1, 1)?;
    doc.commit();
    assert_eq!(
        selection.resolve(&doc, "file")?,
        Resolution::Located(Projection {
            bytes: 1..4,
            original_count: 3,
            surviving_count: 1,
        })
    );
    text.delete(1, 1)?;
    doc.commit();
    text.insert(1, "B한D")?;
    doc.commit();
    let Resolution::Located(deleted) = selection.resolve(&doc, "file")? else {
        anyhow::bail!("missing deletion history")
    };
    assert!(deleted.is_deleted());
    assert_eq!(deleted.bytes.start, deleted.bytes.end);
    assert_eq!(deleted.original_count, 3);
    Ok(())
}

#[test]
fn imported_origins_require_unique_ids_and_match_the_original_occurrence() -> Result<()> {
    use serde_json::json;
    let doc = LoroDoc::new();
    let text = doc.get_text("file");
    text.insert(0, "abcabc")?;
    doc.commit();
    let first = Anchors::capture(&text, 0..3)?;
    let second = Anchors::capture(&text, 3..6)?;
    let mut wire = serde_json::to_value(&first)?;
    wire["origins"] = serde_json::to_value(&second)?["origins"].take();
    let forged: Anchors = serde_json::from_value(wire.clone())?;
    forged.validate(&text, "abc")?;
    assert!(forged.verify_at_origin(&text, 0..3, "abc").is_err());
    for origins in [
        json!([{"peer":"1","start":1,"end":1}]),
        json!([{"peer":"1","start":2,"end":4},{"peer":"1","start":1,"end":3}]),
    ] {
        wire["origins"] = origins;
        assert!(serde_json::from_value::<Anchors>(wire.clone()).is_err());
    }
    Ok(())
}

#[test]
fn unused_cursor_history_does_not_block_survivors() -> Result<()> {
    let doc = LoroDoc::new();
    let text = doc.get_text("file");
    text.insert(0, "abc")?;
    doc.commit();
    let selection = Anchors::capture(&text, 0..3)?;
    let other = LoroDoc::new();
    let unrelated = other.get_text("file");
    unrelated.insert(0, "xyz")?;
    other.commit();
    let missing = Anchors::capture(&unrelated, 0..3)?;
    assert_eq!(missing.resolve(&doc, "file")?, Resolution::Unavailable);
    let mut wire = serde_json::to_value(&selection)?;
    let foreign = serde_json::to_value(&missing)?;
    for field in ["end_cursor", "start_cursor"] {
        wire[field] = foreign[field].clone();
        let restored: Anchors = serde_json::from_value(wire.clone())?;
        assert_eq!(
            restored.resolve(&doc, "file")?,
            selection.resolve(&doc, "file")?
        );
    }
    Ok(())
}
