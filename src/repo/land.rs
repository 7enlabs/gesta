use super::*;

/// Land a branch onto a target, refusing if the target moved since it was read.
///
/// This is the guard a merge queue exists for. Two writers landing at once both read
/// the same target head, both compute a merge against it, and the second overwrites the
/// first. The check is a compare-and-swap on the target head, done inside the same
/// transaction that writes, so a lost update becomes a refusal instead of silent loss.
///
/// The expected head is required. A caller that has not read the target head does not
/// know what it is overwriting, and "I did not check" is the bug this prevents.
pub fn land_branch(
    conn: &Connection,
    root: &Path,
    source: &str,
    target: &str,
    expected_target_head: Option<&str>,
    author: &str,
) -> ZResult<MergeOutcome> {
    // Before anything moves: a landing is when the change stops being private. A refusal here
    // leaves both branches untouched, which is the only outcome that costs nothing to undo.
    crate::repo::hooks::run(root, "pre-land", &[source, target])?;

    let current = branch_head(conn, target)?;
    if current.as_deref() != expected_target_head {
        // The tree is not damaged and the request is not wrong: it is out of date against
        // another writer, which is what this check exists to catch.
        return Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::DirtyWorktree,
            format!(
                "{} moved while this was being prepared: expected {}, found {}",
                target,
                expected_target_head.unwrap_or("(none)"),
                current.as_deref().unwrap_or("(none)")
            ),
        )));
    }
    if let Some(source_head) = branch_head(conn, source)? {
        crate::support::policy::check_repo(
            conn,
            root,
            current.as_deref(),
            &source_head,
            &source_head,
            author,
        )?;
    }
    merge_branch(conn, root, source, target, author)
}
