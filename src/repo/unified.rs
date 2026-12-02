/// One step of an edit script over two files.
#[derive(Clone, Copy)]
enum Op {
    Equal(usize, usize),
    Delete(usize),
    Insert(usize),
}

/// A `git diff`-shaped unified diff of one file, with `context` lines around each change.
///
/// `gesta diff` prints its own shape - a path, then the lines that went and came - which is readable
/// and cannot be applied by anything. `git apply` needs `@@ -a,b +c,d @@` hunks with context, so this
/// builds them from the same longest-common-subsequence the merge uses.
///
/// Returns an empty string when the two texts are equal: a hunk with no changes is not a diff.
pub fn unified_diff(path: &str, old: &str, new: &str, context: usize) -> String {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    if a == b {
        return String::new();
    }

    // The edit script: walk the matching pairs and everything between two matches is a change.
    let matches = crate::repo::merge::lcs_matches(&a, &b);
    let mut ops: Vec<Op> = Vec::new();
    let (mut ai, mut bi) = (0usize, 0usize);
    for (am, bm) in matches
        .iter()
        .copied()
        .chain(std::iter::once((a.len(), b.len())))
    {
        while ai < am {
            ops.push(Op::Delete(ai));
            ai += 1;
        }
        while bi < bm {
            ops.push(Op::Insert(bi));
            bi += 1;
        }
        if am < a.len() && bm < b.len() {
            ops.push(Op::Equal(am, bm));
            ai = am + 1;
            bi = bm + 1;
        }
    }

    // Group the changes, pulling `context` lines of quiet text into each group and merging groups
    // whose context would overlap, which is what git does rather than printing two hunks that share
    // lines.
    let changed: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter(|(_, op)| !matches!(op, Op::Equal(_, _)))
        .map(|(i, _)| i)
        .collect();
    if changed.is_empty() {
        return String::new();
    }
    let mut groups: Vec<(usize, usize)> = Vec::new();
    for &i in &changed {
        let start = i.saturating_sub(context);
        let end = (i + context + 1).min(ops.len());
        match groups.last_mut() {
            Some(last) if start <= last.1 => last.1 = end.max(last.1),
            _ => groups.push((start, end)),
        }
    }

    // A file that did not exist, or stopped existing, needs the same `dev/null` framing git writes;
    // without it `git apply` answers "No such file or directory" and refuses the whole patch.
    let created = a.is_empty() && !b.is_empty();
    let deleted = !a.is_empty() && b.is_empty();

    let mut out = String::new();
    out.push_str(&format!("diff --git a/{p} b/{p}\n", p = path));
    if created {
        out.push_str("new file mode 100644\n");
    }
    if deleted {
        out.push_str("deleted file mode 100644\n");
    }
    if created {
        out.push_str("--- /dev/null\n");
    } else {
        out.push_str(&format!("--- a/{}\n", path));
    }
    if deleted {
        out.push_str("+++ /dev/null\n");
    } else {
        out.push_str(&format!("+++ b/{}\n", path));
    }
    for (start, end) in groups {
        let (mut old_from, mut old_count, mut new_from, mut new_count) =
            (0usize, 0usize, 0usize, 0usize);
        for op in &ops[start..end] {
            match *op {
                Op::Equal(oa, ob) => {
                    if old_count == 0 {
                        old_from = oa;
                    }
                    if new_count == 0 {
                        new_from = ob;
                    }
                    old_count += 1;
                    new_count += 1;
                }
                Op::Delete(oa) => {
                    if old_count == 0 {
                        old_from = oa;
                    }
                    if new_count == 0 {
                        new_from = bi_at(&ops, start);
                    }
                    old_count += 1;
                }
                Op::Insert(ob) => {
                    if old_count == 0 {
                        old_from = ai_at(&ops, start);
                    }
                    if new_count == 0 {
                        new_from = ob;
                    }
                    new_count += 1;
                }
            }
        }
        out.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            old_from + 1,
            old_count,
            new_from + 1,
            new_count
        ));
        for op in &ops[start..end] {
            match *op {
                Op::Equal(_, ob) => out.push_str(&format!(" {}\n", b[ob])),
                Op::Delete(oa) => out.push_str(&format!("-{}\n", a[oa])),
                Op::Insert(ob) => out.push_str(&format!("+{}\n", b[ob])),
            }
        }
    }
    out
}

/// Where the *new* side starts when a group opens with a deletion.
fn bi_at(ops: &[Op], from: usize) -> usize {
    for op in &ops[from..] {
        if let Op::Equal(_, ob) | Op::Insert(ob) = *op {
            return ob;
        }
    }
    0
}

/// Where the *old* side starts when a group opens with an insertion.
fn ai_at(ops: &[Op], from: usize) -> usize {
    for op in &ops[from..] {
        if let Op::Equal(oa, _) | Op::Delete(oa) = *op {
            return oa;
        }
    }
    0
}
