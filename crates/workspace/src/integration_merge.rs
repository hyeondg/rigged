use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::ops::Range;
use text::{Edit, Patch};

fn edits(base: &[&str], lines: &[&str]) -> Result<Vec<Edit<usize>>> {
    let prefix = base.iter().zip(lines).take_while(|(a, b)| a == b).count();
    let left = base.get(prefix..).unwrap_or_default();
    let right = lines.get(prefix..).unwrap_or_default();
    let suffix = left
        .iter()
        .rev()
        .zip(right.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    // The LCS matrix is quadratic in the unmatched middle, even for a short file of blank lines.
    ensure!(
        (left.len() - suffix + 1).saturating_mul(right.len() - suffix + 1) <= 2_000_000,
        "budget_exceeded: narrow the changed region before merging"
    );
    let mut patch = Patch::empty();
    let (mut old, mut new) = (0, 0);
    for part in diff::slice(base, lines) {
        match part {
            diff::Result::Both(..) => {
                old += 1;
                new += 1;
            }
            diff::Result::Left(_) => {
                patch.push(Edit {
                    old: old..old + 1,
                    new: new..new,
                });
                old += 1;
            }
            diff::Result::Right(_) => {
                patch.push(Edit {
                    old: old..old,
                    new: new..new + 1,
                });
                new += 1;
            }
        }
    }
    Ok(patch.into_inner())
}

fn render(base: &[&str], lines: &[&str], range: Range<usize>, changes: &[Edit<usize>]) -> String {
    let mut output = String::new();
    let mut cursor = range.start;
    for edit in changes {
        output.extend(
            base.get(cursor..edit.old.start)
                .unwrap_or_default()
                .iter()
                .copied(),
        );
        output.extend(
            lines
                .get(edit.new.clone())
                .unwrap_or_default()
                .iter()
                .copied(),
        );
        cursor = edit.old.end;
    }
    output.extend(
        base.get(cursor..range.end)
            .unwrap_or_default()
            .iter()
            .copied(),
    );
    output
}

pub(super) fn merge(base: &str, parent: &str, child: &str) -> Result<(String, Vec<Value>)> {
    if base == parent || parent == child {
        return Ok((child.into(), Vec::new()));
    }
    if base == child {
        return Ok((parent.into(), Vec::new()));
    }
    let lines = base.split_inclusive('\n').collect::<Vec<_>>();
    let parent = parent.split_inclusive('\n').collect::<Vec<_>>();
    let child = child.split_inclusive('\n').collect::<Vec<_>>();
    let mut left = edits(&lines, &parent)?.into_iter().peekable();
    let mut right = edits(&lines, &child)?.into_iter().peekable();
    let mut output = String::new();
    let mut conflicts = Vec::new();
    let mut cursor = 0;
    while let Some(start) = [left.peek(), right.peek()]
        .into_iter()
        .flatten()
        .map(|edit| edit.old.start)
        .min()
    {
        let mut end = start;
        let mut local = Vec::new();
        let mut incoming = Vec::new();
        // Include transitive overlaps. Adjacent replacements remain independent.
        loop {
            let previous = end;
            for (queue, group) in [(&mut left, &mut local), (&mut right, &mut incoming)] {
                while let Some(edit) =
                    queue.next_if(|edit| edit.old.start == start || edit.old.start < end)
                {
                    end = end.max(edit.old.end);
                    group.push(edit);
                }
            }
            if previous == end {
                break;
            }
        }
        output.extend(lines.get(cursor..start).unwrap_or_default().iter().copied());
        let target = render(&lines, &parent, start..end, &local);
        let source = render(&lines, &child, start..end, &incoming);
        if local.is_empty() || target == source {
            output.push_str(&source);
        } else if incoming.is_empty() {
            output.push_str(&target);
        } else {
            ensure!(conflicts.len() < 128, "budget_exceeded: too many conflicts");
            conflicts.push(json!({"start_line":start+1,"end_line_exclusive":end+1,
                "base":lines.get(start..end).unwrap_or_default().concat(),"target":target,"source":source}));
            output.push_str("<<<<<<< Teammates parent\n");
            output.push_str(&target);
            if !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str("=======\n");
            output.push_str(&source);
            if !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str(">>>>>>> Teammates child\n");
        }
        cursor = end;
    }
    output.extend(lines.get(cursor..).unwrap_or_default().iter().copied());
    Ok((output, conflicts))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_changes_preserve_unicode_and_final_newline() -> Result<()> {
        let (text, conflicts) = merge("α\nβ\nγ\n", "α\nb\nγ\n", "a\nβ\nγ")?;
        assert!(conflicts.is_empty());
        assert_eq!(text, "a\nb\nγ");
        assert_eq!(merge("", "same", "same")?.0, "same");
        assert_eq!(merge("a\nb\n", "b\n", "a\nx\nb\n")?.0, "x\nb\n");
        Ok(())
    }

    #[test]
    fn overlaps_retain_both_alternatives_and_independent_changes() -> Result<()> {
        let (text, conflicts) = merge("a\nb\nc\nd\n", "a\nB\nc\nD\n", "A\nother\nc\nd\n")?;
        assert_eq!(conflicts.len(), 1);
        assert!(
            text.contains("<<<<<<< Teammates parent\n")
                && text.contains("A\nother\n")
                && text.ends_with("D\n")
        );
        assert_eq!(merge("a\n", "p\na\n", "s\na\n")?.1.len(), 1);
        assert_eq!(merge("a\n", "", "s\n")?.1.len(), 1);
        Ok(())
    }
}
