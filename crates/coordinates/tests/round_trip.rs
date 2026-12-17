use anyhow::{Context, Result};
use coordinates::{
    Anchors, Edit, EditBatch, Resolution, initialize, local_anchors, local_bytes,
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
        Resolution::Located {
            bytes: shifted.clone(),
            total: 4,
            surviving: 4
        }
    );
    assert_eq!(
        anchors.resolve(&pinned, "file")?,
        Resolution::Located {
            bytes,
            total: 4,
            surviving: 4
        }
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
