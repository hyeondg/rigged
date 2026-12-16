use anyhow::{Result, ensure};
use serde_json::{Value, json};

#[derive(Debug, PartialEq)]
struct Edit {
    start: usize,
    end: usize,
    text: String,
}

fn edits(base: &[&str], version: &str) -> Result<Vec<Edit>> {
    let lines = version.split_inclusive('\n').collect::<Vec<_>>();
    let prefix = base.iter().zip(&lines).take_while(|(a, b)| a == b).count();
    let left = base.get(prefix..).unwrap_or_default();
    let right = lines.get(prefix..).unwrap_or_default();
    let suffix = left.iter().rev().zip(right.iter().rev()).take_while(|(a, b)| a == b).count();
    // The LCS matrix is quadratic in the unmatched middle, even for a short file of blank lines.
    ensure!(
        (left.len() - suffix + 1).saturating_mul(right.len() - suffix + 1) <= 2_000_000,
        "budget_exceeded: narrow the changed region before merging"
    );
    let mut result = Vec::new();
    let mut current: Option<Edit> = None;
    let mut position = 0;
    for part in diff::slice(base, &lines) {
        match part {
            diff::Result::Both(..) => {
                if let Some(edit) = current.take() {
                    result.push(edit);
                }
                position += 1;
            }
            diff::Result::Left(_) => {
                let edit = current.get_or_insert_with(|| Edit { start: position, end: position, text: String::new() });
                position += 1;
                edit.end = position;
            }
            diff::Result::Right(line) => {
                current
                    .get_or_insert_with(|| Edit { start: position, end: position, text: String::new() })
                    .text
                    .push_str(line);
            }
        }
    }
    result.extend(current);
    Ok(result)
}

fn render(base: &[&str], start: usize, end: usize, changes: &[Edit]) -> String {
    let mut output = String::new();
    let mut cursor = start;
    for edit in changes {
        output.extend(base.get(cursor..edit.start).unwrap_or_default().iter().copied());
        output.push_str(&edit.text);
        cursor = edit.end;
    }
    output.extend(base.get(cursor..end).unwrap_or_default().iter().copied());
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
    let mut left = edits(&lines, parent)?.into_iter().peekable();
    let mut right = edits(&lines, child)?.into_iter().peekable();
    let mut output = String::new();
    let mut conflicts = Vec::new();
    let mut cursor = 0;
    while let Some(start) = [left.peek(), right.peek()].into_iter().flatten().map(|edit| edit.start).min() {
        let mut end = start;
        let mut local = Vec::new();
        let mut incoming = Vec::new();
        // Include transitive overlaps. Adjacent replacements remain independent.
        loop {
            let previous = end;
            for (queue, group) in [(&mut left, &mut local), (&mut right, &mut incoming)] {
                while let Some(edit) = queue.next_if(|edit| edit.start == start || edit.start < end) {
                    end = end.max(edit.end);
                    group.push(edit);
                }
            }
            if previous == end {
                break;
            }
        }
        output.extend(lines.get(cursor..start).unwrap_or_default().iter().copied());
        let target = render(&lines, start, end, &local);
        let source = render(&lines, start, end, &incoming);
        if local.is_empty() || target == source {
            output.push_str(&source);
        } else if incoming.is_empty() {
            output.push_str(&target);
        } else {
            ensure!(conflicts.len() < 128, "budget_exceeded: too many conflicts");
            conflicts.push(json!({"start_line":start+1,"end_line_exclusive":end+1,
                "base":lines.get(start..end).unwrap_or_default().concat(),"target":target,"source":source}));
            output.push_str("<<<<<<< Rigged parent\n");
            output.push_str(&target);
            if !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str("=======\n");
            output.push_str(&source);
            if !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str(">>>>>>> Rigged child\n");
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
        assert!(text.contains("<<<<<<< Rigged parent\n") && text.contains("A\nother\n") && text.ends_with("D\n"));
        assert_eq!(merge("a\n", "p\na\n", "s\na\n")?.1.len(), 1);
        assert_eq!(merge("a\n", "", "s\n")?.1.len(), 1);
        Ok(())
    }
}
