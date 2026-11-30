//! The repo tier.
//! Changeset lifecycle, blame derivation, merge, checkout.

pub mod bisect;
pub mod conflict;
pub mod dangling;
pub mod history;
pub mod hooks;
pub mod landed;
pub mod merge;

pub mod notes;
pub mod rebase;
pub mod stash;
pub mod submodule;
pub mod subrepo;
pub mod worktree;

use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashSet;
use std::fs;
use std::path::Path;

use crate::repo::merge::{diff_hunks, merge3, MergeResult};
use crate::store::walk::IgnoreRules;
use crate::store::{
    branch_head, current_branch, get_object, hash_at_point, hash_content, latest_hash, merge_base,
    merge_bases, new_changeset_id, put_object, put_object_for,
};
use crate::support::safe_write;
use crate::{bad, now, repo_dir, ZResult};

/// Files loaded from the repository's ignore configuration.
pub fn load_ignore_rules(root: &Path, conn: &Connection) -> ZResult<IgnoreRules> {
    let mut extra: Vec<String> = Vec::new();

    for name in [".zenignore", ".gitignore"] {
        if let Ok(text) = fs::read_to_string(root.join(name)) {
            for line in text.lines() {
                let l = line.trim();
                if !l.is_empty() && !l.starts_with('#') {
                    extra.push(l.to_string());
                }
            }
        }
    }
    if let Ok(text) = fs::read_to_string(repo_dir(root).join("ignore")) {
        for line in text.lines() {
            let l = line.trim();
            if !l.is_empty() && !l.starts_with('#') {
                extra.push(l.to_string());
            }
        }
    }
    let mut stmt = conn.prepare("SELECT pattern FROM ignore_rules ORDER BY pattern")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    for r in rows {
        extra.push(r?);
    }
    Ok(IgnoreRules::with_defaults(&extra))
}

/// One file's diff: path, removed lines, added lines.
pub type FileDiff = (String, Vec<String>, Vec<String>);

// The working-tree diff: moved to `repo/wt_delta.rs` (#379). Named around the existing
// `repo::worktree` module (which is linked worktrees, a different thing). Re-exported so
// `repo::diff_worktree` and `repo::WorktreeDelta` keep working at every call site.
mod wt_delta;
pub use wt_delta::*;

// Creating and committing a changeset: moved to `repo/commit.rs` (#379). Re-exported so
// `repo::create_changeset`, `repo::commit_one` and `repo::NewChangeset` keep working.
mod commit;
pub use commit::*;

// Blame: moved to `repo/blame.rs` (#379). Re-exported so `repo::recompute_blame`,
// `repo::rebuild_blame_chain` and `repo::rebuild_all_blame` keep working at every call site.
mod blame;
pub use blame::*;

// Applying a merge and a cherry-pick: moved to `repo/merge_apply.rs` (#379). Re-exported so
// `repo::merge_branch`, `repo::merge_preview`, `repo::cherry_pick` and `repo::MergeOutcome` keep
// working at every call site.
mod merge_apply;
pub use merge_apply::*;

// Diff and review: moved to `repo/diff.rs` (#379). Re-exported so `repo::diff_revs`,
// `repo::review_stack` and `repo::score_change` keep working.
mod diff;
pub use diff::*;
use diff::{record_checkout, target_inside};

/// The first control character in `s`, if any, as a printable stand-in.
///
/// A symlink target with a newline in it is not something any checkout writes, and it cannot be
/// represented in a path on any platform (#334). Reported rather than stripped: a target that
/// arrived with a control character is a store problem the user should see.
fn strip_control(s: &str) -> Option<String> {
    s.chars()
        .find(|c| c.is_control())
        .map(|c| format!("{:?}", c))
}

/// Create a symlink at `link` pointing at `target`.
///
/// The two platforms differ in argument order and in what a failure means: on Windows an unprivileged
/// process may be refused outright, and that refusal is reported rather than silently writing a
/// regular file whose content is the target path - which would look like a symlink to `show` and
/// behave like a copy everywhere else.
#[cfg(unix)]
fn make_symlink(target: &str, link: &Path) -> ZResult<()> {
    std::os::unix::fs::symlink(target, link)?;
    Ok(())
}

#[cfg(windows)]
fn make_symlink(target: &str, link: &Path) -> ZResult<()> {
    // A directory target needs `symlink_dir`; a file target needs `symlink_file`. The store does not
    // record which, so the shape of the target is used: a target that exists and is a directory, or
    // one ending in a separator, is created as a directory link.
    let looks_like_dir =
        target.ends_with('/') || target.ends_with('\\') || Path::new(target).is_dir();
    let r = if looks_like_dir {
        std::os::windows::fs::symlink_dir(target, link)
    } else {
        std::os::windows::fs::symlink_file(target, link)
    };
    r.map_err(|e| {
        bad(format!(
            "cannot create the symlink {:?} -> {:?}: {}. On Windows this needs Developer Mode or \
             an elevated process; the file is left absent rather than written as a copy that would \
             behave differently from the link it replaces",
            link, target, e
        ))
    })
}

#[cfg(not(any(unix, windows)))]
fn make_symlink(target: &str, link: &Path) -> ZResult<()> {
    Err(bad(format!(
        "this platform has no symlink support, so {:?} -> {:?} cannot be restored",
        link, target
    )))
}

// Restore operations: moved to `repo/restore.rs` (#379). Re-exported so `repo::restore_worktree`,
// `repo::restore_at_changeset` keep working.
mod restore;
pub use restore::*;

/// One path's change between two revisions: the lines removed and the lines added.
pub type PathDiff = (String, Vec<String>, Vec<String>);

/// Compare two revisions and report the lines that differ per path.
///
/// `from` and `to` are anything `resolve_rev` understands: a branch, a tag, a
/// changeset id, or `head`. Either side may be empty, meaning an empty tree, which is
/// how the first changeset of a branch is shown on its own.
///
/// The comparison is between two stored trees, not between the working directory and
/// something. Reviewing a step means asking what one point in history changed against
/// another, and until now the only ways to ask were the working tree against the head
/// or one changeset against its own parent. A step in the middle of a branch could not
/// be examined at all.
/// The parent of a revision, which is the revision a "what changed" question means by "before".
///
/// A first changeset has no parent, and an empty string is returned rather than an error: the caller
/// decides whether the empty tree is the right answer for that case, and for a first commit it is.
pub fn parent_of(conn: &Connection, rev: &str) -> ZResult<Option<String>> {
    let id = match crate::store::resolve_rev(conn, rev)? {
        Some(id) => id,
        None => return Ok(None),
    };
    let parent: Option<String> = conn
        .query_row(
            "SELECT parent FROM changesets WHERE id = ?1",
            rusqlite::params![id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(parent)
}

/// Compare two revisions.
///
/// `from` of `None` means the empty tree, which is what "show me everything in `to`" means and what
/// a first commit needs. That reading is correct and it is not what a caller usually wants: asking
/// for `--to main` and receiving every file in the repository, when one file changed since its
/// parent, is a surprise that costs a reader the work of working out which of those files are new.
/// The command therefore resolves the parent itself; `diff_revs` keeps the strict reading because a
/// caller that means the empty tree says so with an explicit `--from`, and a function that guessed
/// would be unusable for the case that needs it.
pub fn diff_revs(
    conn: &Connection,
    from: Option<&str>,
    to: Option<&str>,
) -> ZResult<Vec<PathDiff>> {
    fn tree_of(conn: &Connection, rev: Option<&str>) -> ZResult<Vec<(String, String)>> {
        match rev {
            None => Ok(Vec::new()),
            Some(r) => {
                let id = crate::store::resolve_rev(conn, r)?
                    .ok_or_else(|| bad(format!("no such revision: {}", r)))?;
                crate::store::tree_at(conn, &id)
            }
        }
    }

    let before = tree_of(conn, from)?;
    let after = tree_of(conn, to)?;
    let before_map: std::collections::HashMap<String, String> = before.into_iter().collect();
    let after_map: std::collections::HashMap<String, String> = after.into_iter().collect();

    let mut paths: Vec<String> = before_map
        .keys()
        .chain(after_map.keys())
        .cloned()
        .collect::<std::collections::HashSet<String>>()
        .into_iter()
        .collect();
    paths.sort();

    let mut out = Vec::new();
    for path in paths {
        let old_hash = before_map.get(&path);
        let new_hash = after_map.get(&path);
        if old_hash == new_hash {
            continue;
        }
        let old_text = match old_hash {
            Some(h) => crate::store::get_object(conn, h)?,
            None => String::new(),
        };
        let new_text = match new_hash {
            Some(h) => crate::store::get_object(conn, h)?,
            None => String::new(),
        };
        if old_text == new_text {
            continue;
        }
        let (removed, added) = line_diff(&old_text, &new_text);
        out.push((path, removed, added));
    }
    Ok(out)
}

/// Lines removed and added between two texts.
///
/// A simple longest common subsequence over lines, which is what a review needs: it
/// shows what changed, not the smallest possible edit script. The cap keeps a
/// pathological pair of files from taking quadratic time forever; beyond it, the whole
/// old text is reported as removed and the whole new text as added, which is honest
/// about not having computed a diff.
fn line_diff(old: &str, new: &str) -> (Vec<String>, Vec<String>) {
    const MAX_LINES: usize = 4000;
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    if a.len() > MAX_LINES || b.len() > MAX_LINES {
        return (
            a.iter().map(|s| s.to_string()).collect(),
            b.iter().map(|s| s.to_string()).collect(),
        );
    }

    // table[i][j] = length of the common subsequence of a[i..] and b[j..]
    let mut table = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            table[i][j] = if a[i] == b[j] {
                table[i + 1][j + 1] + 1
            } else {
                table[i + 1][j].max(table[i][j + 1])
            };
        }
    }

    let mut removed = Vec::new();
    let mut added = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            i += 1;
            j += 1;
        } else if table[i + 1][j] >= table[i][j + 1] {
            removed.push(a[i].to_string());
            i += 1;
        } else {
            added.push(b[j].to_string());
            j += 1;
        }
    }
    while i < a.len() {
        removed.push(a[i].to_string());
        i += 1;
    }
    while j < b.len() {
        added.push(b[j].to_string());
        j += 1;
    }
    (removed, added)
}

/// One step of a stack: a changeset, its message, and what it changed.
pub struct StackStep {
    pub id: String,
    pub message: String,
    pub author: String,
    pub files: Vec<PathDiff>,
    pub risk: Risk,
}

/// A deterministic read on how much attention a change deserves.
///
/// This is the shape of what a large code host does with a learned model: score every
/// change, then send the low scores down an automated path and the high scores to a
/// person. A model needs training data this tool does not have, so the score here is
/// built from the things a reviewer looks at first, and every point it awards says
/// which rule awarded it. A score whose reason cannot be stated is not usable for
/// routing, because a wrong routing decision becomes unauditable.
#[derive(Default, Clone)]
pub struct Risk {
    pub score: i64,
    pub reasons: Vec<String>,
}

impl Risk {
    fn add(&mut self, points: i64, why: String) {
        self.score += points;
        self.reasons.push(format!("+{} {}", points, why));
    }

    /// Adjust the score from what this repository has actually reverted.
    ///
    /// The rules above encode a guess. A revert is evidence: a change that matched a shape
    /// which has been reverted before deserves a second look more than one that matched a
    /// shape nobody has ever taken back. This is the smallest honest version of learning
    /// from data, and it only ever raises a score, because the alternative is a rule that
    /// can quietly hide a change a person would have wanted to see.
    fn calibrate(&mut self, hits: usize, reverts: usize) {
        if reverts == 0 || hits == 0 {
            return;
        }
        let points = hits.min(3) as i64;
        self.add(
            points,
            format!(
                "{} of the {} reverted changeset(s) here matched this shape",
                hits.min(reverts),
                reverts
            ),
        );
    }

    /// The band a score falls in, with the same word a person would use.
    pub fn band(&self) -> &'static str {
        match self.score {
            0..=3 => "low",
            4..=8 => "medium",
            _ => "high",
        }
    }
}

/// Score one changeset from what it changed.
#[cfg(test)]
pub fn score_change(conn: &Connection, diffs: &[PathDiff]) -> ZResult<Risk> {
    score_change_calibrated(conn, diffs, None)
}

/// Score one change, optionally adjusted by what this repository has reverted.
///
/// `history` is the list of changesets that a revert named, when the caller has it. With
/// `None` the score is the plain rule set, which is what a fresh repository has.
pub fn score_change_calibrated(
    conn: &Connection,
    diffs: &[PathDiff],
    history: Option<&RevertHistory>,
) -> ZResult<Risk> {
    let mut r = Risk::default();
    let lines: usize = diffs.iter().map(|(_, rm, ad)| rm.len() + ad.len()).sum();
    let touched = diffs.len().max(1);
    let paths: Vec<&str> = diffs.iter().map(|(p, _, _)| p.as_str()).collect();

    if lines > 400 {
        r.add(4, format!("{} lines changed", lines));
    } else if lines > 100 {
        r.add(2, format!("{} lines changed", lines));
    }
    if touched > 20 {
        r.add(3, format!("{} paths touched", touched));
    } else if touched > 5 {
        r.add(1, format!("{} paths touched", touched));
    }

    let mut has_test = false;
    let mut has_dep = false;
    let mut has_binary = false;
    let mut has_ignore = false;
    for path in &paths {
        let lower = path.to_ascii_lowercase();
        let name = lower.rsplit('/').next().unwrap_or("");
        if name.contains("test") || name.contains("spec") || lower.contains("/tests/") {
            has_test = true;
        }
        if name == "cargo.toml"
            || name == "cargo.lock"
            || name == "package.json"
            || name == "package-lock.json"
            || name == "requirements.txt"
            || name == "go.mod"
        {
            has_dep = true;
        }
        if lower.contains("vendor/") || lower.contains("node_modules/") {
            has_ignore = true;
        }
    }
    // A change with no test change is not automatically risky, but a sizeable one is
    // worth a second look, which is exactly the judgement being encoded.
    if lines > 50 && !has_test {
        r.add(2, "sizeable change with no test touched".to_string());
    }
    if has_dep {
        r.add(2, "dependency manifest changed".to_string());
    }
    if has_ignore {
        r.add(1, "vendored or generated path touched".to_string());
    }

    // The object's own shape: a file that is not text cannot be reviewed line by line.
    for path in &paths {
        if let Some(hash) = file_hash_at(conn, path)? {
            if let Ok(text) = crate::store::get_object(conn, &hash) {
                if text.contains('\0') {
                    has_binary = true;
                }
            }
        }
    }
    if has_binary {
        r.add(3, "a binary file changed".to_string());
    }

    if let Some(h) = history {
        let hits = h.shapes_matching(&paths, lines, has_test, has_dep);
        r.calibrate(hits, h.reverted.len());
    }

    if r.reasons.is_empty() {
        r.reasons
            .push("small, text only, tests present or not needed".to_string());
    }
    Ok(r)
}

/// Changesets this repository has reverted, and the shapes of those changes.
///
/// The only honest training signal available: something a person took back was, by that
/// act, a change that deserved more attention than it got.
pub struct RevertHistory {
    pub reverted: Vec<String>,
    /// Per reverted change: how many lines, whether a test was touched, whether a
    /// dependency manifest was touched.
    pub shapes: Vec<(usize, bool, bool)>,
}

impl RevertHistory {
    /// Read the reverts recorded in the operation log.
    pub fn load(conn: &Connection) -> ZResult<RevertHistory> {
        let ids: Vec<String> = {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT detail FROM operations WHERE kind = 'revert' AND detail IS NOT NULL",
            )?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut history = RevertHistory {
            reverted: Vec::new(),
            shapes: Vec::new(),
        };
        for id in ids {
            let diff = match diff_revs(conn, parents_of_first(conn, &id)?.as_deref(), Some(&id)) {
                Ok(d) => d,
                Err(_) => continue,
            };
            if diff.is_empty() {
                continue;
            }
            let lines: usize = diff.iter().map(|(_, rm, ad)| rm.len() + ad.len()).sum();
            let mut has_test = false;
            let mut has_dep = false;
            for (path, _, _) in &diff {
                let lower = path.to_ascii_lowercase();
                let name = lower.rsplit('/').next().unwrap_or("");
                if name.contains("test") || lower.contains("/tests/") {
                    has_test = true;
                }
                if name == "cargo.toml" || name == "package.json" || name == "go.mod" {
                    has_dep = true;
                }
            }
            history.shapes.push((lines, has_test, has_dep));
            history.reverted.push(id);
        }
        Ok(history)
    }

    /// How many reverted changes share the shape of the change being scored.
    ///
    /// The comparison is coarse on purpose: a size band, whether a test was touched, and
    /// whether a manifest was touched. A finer match would find nothing in a small
    /// repository and would be pretending to know more than the data supports.
    fn shapes_matching(
        &self,
        paths: &[&str],
        lines: usize,
        has_test: bool,
        has_dep: bool,
    ) -> usize {
        let band = |n: usize| match n {
            0..=100 => 0,
            101..=400 => 1,
            _ => 2,
        };
        let mine = band(lines);
        let _ = (paths, has_dep);
        self.shapes
            .iter()
            .filter(|(l, t, _)| band(*l) == mine && *t == has_test)
            .count()
    }
}

/// The first parent of a changeset, if it has one.
fn parents_of_first(conn: &Connection, id: &str) -> ZResult<Option<String>> {
    let (p1, _) = crate::store::parents_of_public(conn, id)?;
    Ok(p1)
}

/// The object hash for a path at the branch head, if the path exists there.
fn file_hash_at(conn: &Connection, path: &str) -> ZResult<Option<String>> {
    conn.query_row(
        "SELECT hash FROM branch_tree WHERE branch = (SELECT value FROM repo_state WHERE key = 'current_branch') AND path = ?1",
        params![path],
        |r| r.get::<_, String>(0),
    )
    .optional()
    .map_err(Into::into)
}

/// Walk the chain from `from` (exclusive) to `to` (inclusive) and diff each step.
///
/// This is the answer to reviewing a stack: the changes arrive as a series of small
/// steps, and a reviewer wants each step separately, in order, rather than the net
/// effect. Comparing the endpoints alone loses the intermediate reasoning, which is
/// most of what there is to review when an agent wrote the change.
pub fn review_stack(conn: &Connection, from: Option<&str>, to: &str) -> ZResult<Vec<StackStep>> {
    let head = crate::store::resolve_rev(conn, to)?
        .ok_or_else(|| bad(format!("no such revision: {}", to)))?;

    // Collect the chain oldest first, stopping at the point the two branches parted.
    //
    // Comparing against `from`'s own head stops only when the branch happens to contain that
    // exact changeset, so reviewing a feature against a main that has moved one commit includes
    // every changeset main already has. The merge base is the commit both sides share, which is
    // the boundary a review actually means.
    let stop = match from {
        Some(f) => {
            let from_head = crate::store::resolve_rev(conn, f)?;
            match from_head {
                Some(fh) => crate::store::merge_base(conn, &head, &fh)?,
                None => None,
            }
        }
        None => None,
    };
    let mut chain: Vec<String> = Vec::new();
    let mut cur = Some(head.clone());
    // Guarded at the same bound and with the same message as `rebase::to_replay` and
    // `bisect::range`. A corrupt or crafted store can hold a parent cycle, and an unguarded walk
    // then loops forever growing `chain`, so `review` hangs instead of saying what is wrong. One
    // wording across the three walks means a reader who has seen it once knows what it is.
    let mut guard = 0usize;
    while let Some(id) = cur {
        if Some(&id) == stop.as_ref() {
            break;
        }
        chain.push(id.clone());
        guard += 1;
        if guard > 100_000 {
            return Err(bad(
                "history walk did not end: the parent chain contains a cycle".to_string(),
            ));
        }
        let (p1, _p2) = crate::store::parents_of_public(conn, &id)?;
        cur = p1;
    }
    chain.reverse();

    let mut out = Vec::new();
    for id in chain {
        let (p1, _) = crate::store::parents_of_public(conn, &id)?;
        let diff = diff_revs(conn, p1.as_deref(), Some(&id))?;
        let history = RevertHistory::load(conn)?;
        let risk = score_change_calibrated(conn, &diff, Some(&history))?;
        let (message, author): (String, String) = conn
            .query_row(
                "SELECT message, author FROM changesets WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .unwrap_or_else(|| ("(unknown)".to_string(), "(unknown)".to_string()));
        out.push(StackStep {
            id,
            message,
            author,
            files: diff,
            risk,
        });
    }
    Ok(out)
}

// Landing a branch: moved to `repo/land.rs` (#379). Re-exported so `repo::land_branch` keeps working.
mod land;
pub use land::*;

#[test]
fn blame_survives_a_line_inserted_in_the_middle() {
    // The rewrite only touches the span whose owner changed. A prefix and suffix that kept
    // their author must stay untouched, and the inserted line must belong to the commit that
    // added it, not to the one before.
    let d = std::env::temp_dir().join(format!("gesta-blame-mid-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join(".gesta")).unwrap();
    let conn = crate::store::open_db(&d).unwrap();
    crate::store::init_schema(&conn).unwrap();
    conn.execute(
        "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
        [],
    )
    .unwrap();

    let steps = [
        ("1\n2\n3\n4\n5\n", "alice"),
        ("1\nNEW\n2\n3\n4\n5\n", "bob"),
        ("1\nNEW\n2\n4\n5\n", "carol"),
        ("1\nNEW\n2\n4\n5\n6\n", "dave"),
    ];
    for (content, author) in steps {
        std::fs::write(d.join("f.txt"), content).unwrap();
        crate::repo::create_changeset(&conn, &d, "step", author).unwrap();
        let id: String = conn
            .query_row(
                "SELECT id FROM changesets WHERE status='pending' ORDER BY created_at DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        crate::repo::commit_one(&conn, &id).unwrap();
    }

    // Read the ranges back and expand them, which is what `blame` prints.
    let mut stmt = conn
        .prepare(
            "SELECT b.start_line, b.end_line, c.author FROM blame_ranges b
                 JOIN changesets c ON c.id = b.changeset_id
                 WHERE b.path = 'f.txt' ORDER BY b.start_line",
        )
        .unwrap();
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    let mut authors: Vec<String> = Vec::new();
    for (start, end, author) in rows {
        for _ in start..=end {
            authors.push(author.clone());
        }
    }

    // The shape that matters: line 1 is alice, line 2 (NEW) is bob, the last is dave, and the
    // author of a middle line that never changed is still alice.
    assert_eq!(
        authors.first().map(|s| s.as_str()),
        Some("alice"),
        "first: {:?}",
        authors
    );
    assert_eq!(
        authors.get(1).map(|s| s.as_str()),
        Some("bob"),
        "inserted line: {:?}",
        authors
    );
    assert_eq!(
        authors.last().map(|s| s.as_str()),
        Some("dave"),
        "appended line: {:?}",
        authors
    );
    assert_eq!(authors.len(), 6, "one entry per line: {:?}", authors);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_scoped_snapshot_leaves_another_writer_files_alone() {
    // Two writers in one checkout is the case the whole feature exists for. Without the path
    // filter each snapshot records every changed file, so the second writer's commit carries the
    // first writer's work under its own name.
    let d = std::env::temp_dir().join(format!("gesta-scope-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join(".gesta")).unwrap();
    std::fs::create_dir_all(d.join("sub")).unwrap();
    let conn = crate::store::open_db(&d).unwrap();
    crate::store::init_schema(&conn).unwrap();
    conn.execute(
        "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
        [],
    )
    .unwrap();

    std::fs::write(d.join("a.txt"), "a\n").unwrap();
    std::fs::write(d.join("sub/c.txt"), "c\n").unwrap();
    let base = crate::repo::create_changeset(&conn, &d, "base", "base").unwrap();
    crate::repo::commit_one(&conn, &base.unwrap().id).unwrap();

    std::fs::write(d.join("a.txt"), "a2\n").unwrap();
    std::fs::write(d.join("sub/c.txt"), "c2\n").unwrap();

    let mine =
        crate::repo::create_changeset_scoped(&conn, &d, "mine", "alice", &["a.txt".to_string()])
            .unwrap()
            .expect("alice changed a.txt");
    let theirs =
        crate::repo::create_changeset_scoped(&conn, &d, "theirs", "bob", &["sub".to_string()])
            .unwrap()
            .expect("bob changed sub/c.txt");

    let paths_of = |id: &str| -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT path FROM changeset_files WHERE changeset_id = ?1 ORDER BY path")
            .unwrap();
        let rows = stmt
            .query_map(params![id], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        rows
    };

    assert_eq!(paths_of(&mine.id), vec!["a.txt".to_string()]);
    assert_eq!(paths_of(&theirs.id), vec!["sub/c.txt".to_string()]);

    // And with no paths, the snapshot is the whole tree, which is what one writer wants.
    std::fs::write(d.join("a.txt"), "a3\n").unwrap();
    let all = crate::repo::create_changeset(&conn, &d, "all", "carol")
        .unwrap()
        .unwrap();
    assert!(paths_of(&all.id).contains(&"a.txt".to_string()));

    let _ = std::fs::remove_dir_all(&d);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::store::tests::mem_db;

    #[test]
    fn a_pruned_sparse_checkout_removes_tracked_files_and_leaves_untracked_ones() {
        // `sparse set` used to narrow what the tool considered without narrowing anything on disk: a
        // 2 module scope of a 100,000 file tree still held 100,000 files and 393 MB afterwards. The
        // default still leaves them (a file outside the scope may hold uncommitted work), so this
        // checks both halves: nothing is deleted without the flag, and with it only tracked paths go.
        let dir = std::env::temp_dir().join(format!("gesta-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let conn = mem_db();
        for d in ["keep", "drop"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
            std::fs::write(dir.join(d).join("f.txt"), format!("{d}\n")).unwrap();
        }
        create_changeset(&conn, &dir, "seed", "alice").unwrap();
        let id: String = conn
            .query_row(
                "SELECT id FROM changesets ORDER BY created_at DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        commit_one(&conn, &id).unwrap();

        let scope = crate::store::sparse::SparseScope {
            patterns: vec!["keep".to_string()],
        };
        // Written after the commit, so it is untracked: the user's own work, not history.
        std::fs::write(dir.join("drop").join("mine.txt"), "my own work\n").unwrap();

        // Without the flag, the out-of-scope file stays.
        scope.checkout_sparse(&conn, &dir, "main", false).unwrap();
        assert!(
            dir.join("drop").join("f.txt").exists(),
            "without --prune nothing outside the scope may be deleted"
        );

        let (written, kept) = scope.checkout_sparse(&conn, &dir, "main", true).unwrap();
        assert_eq!(written, 1, "the in-scope file is materialised");
        assert_eq!(
            kept, 1,
            "the out-of-scope tracked path is still on the branch"
        );
        assert!(
            !dir.join("drop").join("f.txt").exists(),
            "the tracked out-of-scope file is gone"
        );
        assert!(
            dir.join("drop").join("mine.txt").exists(),
            "an untracked file is the user's own work and must survive pruning"
        );
        assert!(
            dir.join("keep").join("f.txt").exists(),
            "the in-scope file stays"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_parent_cycle_in_the_store_is_reported_rather_than_walked_forever() {
        // `review_stack` walked the first-parent chain with no bound, so a store holding a cycle
        // made `review` hang and grow `chain` without limit. `rebase::to_replay` and
        // `bisect::range` have been guarded at 100_000 with one message; this is the third walk.
        let conn = mem_db();
        // Two changesets that are each other's parent: a cycle nothing about a real history allows,
        // which is exactly why the walk has to survive it.
        for (id, parent) in [("a", "b"), ("b", "a")] {
            conn.execute(
                "INSERT INTO changesets(id, message, author, created_at, status, parent, branch)
                 VALUES (?1, 'm', 't', 1, 'committed', ?2, 'main')",
                params![id, parent],
            )
            .unwrap();
        }
        // `mem_db` already holds a `main` branch; point it at the cycle rather than adding one.
        conn.execute("UPDATE branches SET head = 'a' WHERE name = 'main'", [])
            .unwrap();

        let err = match review_stack(&conn, None, "main") {
            Ok(steps) => panic!("a cycle must be reported, got {} steps", steps.len()),
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains("contains a cycle"),
            "the message must name the cycle, got: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn changeset_stores_symlink_target_bytes_and_mode() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::symlink;
        let tmpdir = |tag: &str| {
            let p = std::env::temp_dir().join(format!("gesta_repo_{tag}_{}", std::process::id()));
            fs::create_dir_all(&p).unwrap();
            p
        };
        let root = tmpdir("changeset_links");
        fs::create_dir(root.join(".gesta")).unwrap();
        let outside = tmpdir("changeset_link_targets");
        fs::write(outside.join("secret"), "private target content\n").unwrap();
        fs::write(root.join(".gitattributes"), "* text eol=lf\n").unwrap();
        let targets = [
            ("file_link", outside.join("secret")),
            ("directory_link", outside.clone()),
            ("dangling_link", outside.join("missing")),
            (
                "raw_link",
                std::path::PathBuf::from(std::ffi::OsStr::from_bytes(b"raw\xff")),
            ),
            ("crlf_link", std::path::PathBuf::from("missing\r\nname")),
        ];
        for (name, target) in &targets {
            symlink(target, root.join(name)).unwrap();
        }
        let conn = mem_db();
        let changeset = crate::repo::create_changeset(&conn, &root, "links", "test")
            .unwrap()
            .expect("new symlinks produce a changeset");
        for (name, target) in targets {
            let (hash, mode): (String, String) = conn
                .query_row(
                    "SELECT new_hash, mode FROM changeset_files WHERE changeset_id=?1 AND path=?2",
                    params![changeset.id, name],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(mode, "120000");
            assert_eq!(
                crate::store::get_object_bytes(&conn, &hash).unwrap(),
                target.as_os_str().as_bytes()
            );
        }
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn a_checkout_writes_a_symlink_as_a_symlink_and_never_through_it() {
        // #334: the store recorded a link correctly as mode 120000 with the target path as its blob,
        // and `restore_worktree` then called `fs::write(path)`, which followed the link. A repository
        // could therefore overwrite any file its user could write: a committed link to
        // /tmp/victim.txt made `gesta checkout .` put the link text into that file.
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!("gesta-symlink-write-{}", std::process::id()));
        let outside =
            std::env::temp_dir().join(format!("gesta-symlink-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let victim = outside.join("victim.txt");
        fs::write(&victim, "ORIGINAL\n").unwrap();
        symlink(&victim, root.join("link.txt")).unwrap();
        fs::write(root.join("normal.txt"), "plain\n").unwrap();

        let conn = mem_db();
        let cs = create_changeset(&conn, &root, "links", "t")
            .unwrap()
            .unwrap();
        commit_one(&conn, &cs.id).unwrap();

        // The store side was already right; assert it so a future change cannot quietly break it.
        let mode: String = conn
            .query_row(
                "SELECT mode FROM changeset_files WHERE changeset_id=?1 AND path='link.txt'",
                params![cs.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(mode, "120000");

        // Change the target from outside, then check out. The target's bytes must be untouched.
        fs::write(&victim, "CHANGED-FROM-OUTSIDE\n").unwrap();
        // And the link on disk is now pointed somewhere else, which is the shape the bug needed:
        // an existing symlink at the path that the checkout will write.
        let other = outside.join("other.txt");
        fs::write(&other, "OTHER\n").unwrap();
        fs::remove_file(root.join("link.txt")).unwrap();
        symlink(&other, root.join("link.txt")).unwrap();

        restore_worktree(&conn, &root, "main").unwrap();

        assert_eq!(
            fs::read_to_string(&victim).unwrap(),
            "CHANGED-FROM-OUTSIDE\n",
            "the checkout must not write through a symlink into a file outside the repository"
        );
        assert_eq!(
            fs::read_to_string(&other).unwrap(),
            "OTHER\n",
            "and it must not write into the other link target either"
        );

        // The path itself is a symlink again, pointing where the store says it points.
        let md = std::fs::symlink_metadata(root.join("link.txt")).unwrap();
        assert!(
            md.file_type().is_symlink(),
            "the tracked path must be restored as a symlink, not as a regular file"
        );
        assert_eq!(
            fs::read_link(root.join("link.txt")).unwrap(),
            victim,
            "and it must point at the committed target"
        );
        assert_eq!(
            fs::read_to_string(root.join("normal.txt")).unwrap(),
            "plain\n"
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    #[cfg(unix)]
    fn a_regular_file_replaces_a_stale_symlink_rather_than_writing_through_it() {
        // The other direction: the store says regular file, the disk holds a symlink. Writing through
        // it would write outside the repository; the link has to be removed and a real file created.
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!("gesta-symlink-stale-{}", std::process::id()));
        let outside =
            std::env::temp_dir().join(format!("gesta-symlink-stale-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        fs::write(root.join("f.txt"), "committed\n").unwrap();
        let conn = mem_db();
        let cs = create_changeset(&conn, &root, "one", "t").unwrap().unwrap();
        commit_one(&conn, &cs.id).unwrap();

        // Replace the file with a link to a file outside, then check out.
        let target = outside.join("elsewhere.txt");
        fs::write(&target, "MUST-NOT-CHANGE\n").unwrap();
        fs::remove_file(root.join("f.txt")).unwrap();
        symlink(&target, root.join("f.txt")).unwrap();

        restore_worktree(&conn, &root, "main").unwrap();

        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "MUST-NOT-CHANGE\n",
            "a regular file must not be written through a stale symlink"
        );
        let md = std::fs::symlink_metadata(root.join("f.txt")).unwrap();
        assert!(
            md.file_type().is_file(),
            "the tracked path must be a regular file again"
        );
        assert_eq!(
            fs::read_to_string(root.join("f.txt")).unwrap(),
            "committed\n"
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    // `std::os::unix::fs::symlink` does not exist on Windows, and the property is Unix's: the
    // Windows equivalent needs a privilege the CI runner may not hold, so this is not portable
    // rather than skipped.
    #[cfg(unix)]
    #[test]
    fn a_checkout_refuses_to_write_through_a_symlinked_directory() {
        // #433: the final path component was handled (#334) but a symlinked PARENT was passed
        // through. `create_dir_all` follows a symlink, and the plain `fs::write` after it lands
        // wherever that link pointed.
        //
        // No attacker needed. A repository that once had a symlink at `a` and later has a directory
        // `a/` is ordinary evolution; the leftover link is still on disk when the checkout runs, and
        // the write loop runs before the delete loop that would have removed it.
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!("gesta-symdir-{}", std::process::id()));
        let outside = std::env::temp_dir().join(format!("gesta-symdir-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        // A real repository with a file inside a directory.
        fs::write(root.join("a.txt"), "x\n").unwrap();
        std::fs::create_dir_all(root.join("d")).unwrap();
        fs::write(root.join("d/b.txt"), "IN THE REPO\n").unwrap();
        let conn = mem_db();
        let cs = create_changeset(&conn, &root, "tree", "t")
            .unwrap()
            .unwrap();
        commit_one(&conn, &cs.id).unwrap();

        // Now the dangerous state: `d` on disk is a symlink pointing outside, as a leftover from an
        // earlier tree that had `d` as a symlink. Nothing in the repository mentions it any more.
        std::fs::remove_dir_all(root.join("d")).unwrap();
        symlink(&outside, root.join("d")).unwrap();

        // The checkout must refuse rather than write the repository's bytes into `outside`.
        let result = restore_worktree(&conn, &root, "main");

        assert_eq!(
            std::fs::read_dir(&outside).map(|d| d.count()).unwrap_or(0),
            0,
            "no repository content may be written outside the repository"
        );
        assert!(
            result.is_err(),
            "a checkout through a symlinked directory must be refused, not performed silently"
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn no_write_in_the_merge_file_bypasses_the_safe_helper() {
        // #427a. This is a source check and the reason is worth stating: an end-to-end test cannot
        // reach the vulnerable line any more, because the #429 guard refuses to move a branch over a
        // tree whose tracked path is a symlink. Two drafts tried and both passed with `fs::write`
        // restored - one because a conflict elsewhere returned before the write loop ran, the other
        // because that guard stopped it first.
        //
        // The property is mechanical and the compiler cannot express it: no write in merge_apply.rs
        // may bypass the symlink-safe helper. A plain `fs::write` there IS the defect, whichever path
        // reaches it, so the check is on the call sites rather than on a scenario.
        let src = include_str!("merge_apply.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let loose: Vec<&str> = body
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .filter(|l| l.contains("fs::write(") && !l.contains("write_safe"))
            .collect();
        assert!(
            loose.is_empty(),
            "these lines write without the symlink-safe helper: {loose:?}"
        );
        assert!(
            body.contains("safe_write::write_safe"),
            "the write loops have to call write_safe; counting zero loose writes means nothing if \
             nothing here writes at all"
        );
    }

    pub fn commit_files(conn: &Connection, id: &str, msg: &str, files: &[(&str, &str)]) {
        // The parent is the current head, which is what a real commit does. With
        // NULL the fixture only ever exercised the rebuild path, so a defect in
        // the incremental path could not appear in any test.
        let head = crate::store::branch_head(conn, "main").unwrap();
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES(?1,?2,'a',1,'pending',?3,'main')",
            params![id, msg, head],
        )
        .unwrap();
        for (path, content) in files {
            let h = put_object(conn, content).unwrap();
            conn.execute(
                "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
                 VALUES(?1,?2,NULL,?3)",
                params![id, path, h],
            )
            .unwrap();
        }
        commit_one(conn, id).unwrap();
    }

    /// Commit one version of one file with a chosen author, so blame can be
    /// checked against who actually wrote each line.
    fn commit_as(conn: &Connection, id: &str, author: &str, path: &str, content: &str) {
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES(?1,?1,?2,1,'pending',NULL,'main')",
            params![id, author],
        )
        .unwrap();
        let h = put_object(conn, content).unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES(?1,?2,NULL,?3)",
            params![id, path, h],
        )
        .unwrap();
        commit_one(conn, id).unwrap();
    }

    /// Authors in line order, one per line of the current file.
    /// One author per line, which is what every caller of this helper means.
    ///
    /// Blame is stored as ranges, so a helper that returned one entry per row would report one
    /// author for a file written in one commit and three for a file written in three. The tests
    /// below are about which line belongs to whom, so the expansion belongs here.
    fn authors(conn: &Connection, path: &str) -> Vec<String> {
        let mut stmt = conn
            .prepare(
                "SELECT b.start_line, b.end_line, c.author FROM blame_ranges b
                 JOIN changesets c ON c.id = b.changeset_id
                 WHERE b.path = ?1 ORDER BY b.start_line",
            )
            .unwrap();
        let rows = stmt
            .query_map(params![path], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .unwrap();
        let mut out = Vec::new();
        for row in rows {
            let (start, end, author) = row.unwrap();
            for _ in start..=end {
                out.push(author.clone());
            }
        }
        out
    }

    #[test]
    fn blame_keeps_the_author_of_a_line_that_survived() {
        let conn = mem_db();
        commit_as(&conn, "c1", "alice", "f.txt", "alpha\nbeta\ngamma\n");
        commit_as(&conn, "c2", "bob", "f.txt", "alpha\nBETA\ngamma\n");
        commit_as(&conn, "c3", "carol", "f.txt", "alpha\nBETA\ngamma\ndelta\n");

        assert_eq!(
            authors(&conn, "f.txt"),
            vec!["alice", "bob", "alice", "carol"],
            "only the replaced line and the added line change owner"
        );
    }

    #[test]
    fn blame_keeps_duplicate_lines_with_their_own_author() {
        // Two identical lines must not be matched by content alone: the first one
        // belongs to whoever wrote it, and so does the second.
        let conn = mem_db();
        commit_as(&conn, "c1", "alice", "f.txt", "same\nx\nsame\n");
        commit_as(&conn, "c2", "bob", "f.txt", "same\nx\nsame\ny\n");

        assert_eq!(
            authors(&conn, "f.txt"),
            vec!["alice", "alice", "alice", "bob"]
        );
    }

    #[test]
    fn blame_attributes_an_inserted_line_alone() {
        let conn = mem_db();
        commit_as(&conn, "c1", "alice", "f.txt", "one\ntwo\nthree\n");
        commit_as(&conn, "c2", "bob", "f.txt", "one\nINSERTED\ntwo\nthree\n");

        assert_eq!(
            authors(&conn, "f.txt"),
            vec!["alice", "bob", "alice", "alice"]
        );
    }

    #[test]
    fn a_fast_forward_merge_refuses_rather_than_discard_uncommitted_work() {
        // #270: the fast-forward moved the head and called `restore_worktree`, which writes every
        // tracked file with the committed bytes. An uncommitted edit to any of them vanished with no
        // error, no stash and no warning, and the merge exited successfully.
        let conn = mem_db();
        let root = std::env::temp_dir().join(format!("gesta-ff-dirty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        commit_as(&conn, "c1", "alice", "f.txt", "A");
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('side','c1',1,'main')",
            [],
        )
        .unwrap();
        commit_as(&conn, "c2", "bob", "f.txt", "A,B");
        crate::store::set_branch_head(&conn, "side", "c2").unwrap();
        crate::store::set_branch_head(&conn, "main", "c1").unwrap();
        crate::repo::restore_worktree(&conn, &root, "main").unwrap();
        assert_eq!(std::fs::read_to_string(root.join("f.txt")).unwrap(), "A");

        // The edit that must survive.
        std::fs::write(root.join("f.txt"), "A-local").unwrap();

        let err = merge_branch(&conn, &root, "side", "main", "t")
            .expect_err("a fast-forward over uncommitted work must refuse");
        let msg = err.to_string();
        assert!(
            msg.contains("uncommitted"),
            "the refusal must say why: {msg}"
        );
        assert!(msg.contains("f.txt"), "it must name the file: {msg}");

        // Both halves of "refused": nothing was written and the head did not move.
        assert_eq!(
            std::fs::read_to_string(root.join("f.txt")).unwrap(),
            "A-local",
            "the uncommitted edit must still be on disk, byte for byte"
        );
        assert_eq!(
            branch_head(&conn, "main").unwrap().as_deref(),
            Some("c1"),
            "the head must not have moved"
        );
    }

    #[test]
    fn a_conflicted_merge_does_not_overwrite_a_cleanly_merged_file_that_is_dirty() {
        // #429c: on conflict, every entry of `merged_files` was written to disk and then the function
        // returned - before the dirty check on the landing path, which only a landing merge reaches.
        // That list holds the conflicted files (markers, this tool's own output) AND the ones that
        // merged cleanly. A dirty clean-merged file was overwritten.
        //
        // The marker files stay exempt on purpose: `bench/conflicts.py` runs a second merge over an
        // already-conflicted tree and must succeed, because those markers are not uncommitted work.
        let conn = mem_db();
        // base has two files; side changes both. Main changes one of them differently (conflict) and
        // is untouched on the other (clean merge).
        commit_files(
            &conn,
            "base",
            "base",
            &[("conflict.txt", "a\nb\nc\n"), ("clean.txt", "x\ny\n")],
        );
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('side','base',1,'main')",
            [],
        )
        .unwrap();
        commit_files(
            &conn,
            "side1",
            "side",
            &[("conflict.txt", "a\nSIDE\nc\n"), ("clean.txt", "x\nSIDE\n")],
        );
        conn.execute("UPDATE changesets SET parent='base' WHERE id='side1'", [])
            .unwrap();
        crate::store::set_branch_head(&conn, "side", "side1").unwrap();
        commit_files(&conn, "main1", "main", &[("conflict.txt", "a\nMAIN\nc\n")]);
        conn.execute("UPDATE changesets SET parent='base' WHERE id='main1'", [])
            .unwrap();
        crate::store::set_branch_head(&conn, "main", "main1").unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();

        let root = std::env::temp_dir().join(format!("gesta-c-dirty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        crate::repo::restore_worktree(&conn, &root, "main").unwrap();
        // The cleanly-merged file gets an edit that must survive.
        std::fs::write(root.join("clean.txt"), "x\nLOCAL\n").unwrap();

        let out = merge_branch(&conn, &root, "side", "main", "t");
        match out {
            Err(e) => {
                let msg = e.to_string();
                assert!(msg.contains("uncommitted"), "it must say why: {msg}");
                assert!(msg.contains("clean.txt"), "it must name the file: {msg}");
                assert_eq!(
                    std::fs::read_to_string(root.join("clean.txt")).unwrap(),
                    "x\nLOCAL\n",
                    "the edit must still be on disk"
                );
            }
            Ok(o) => panic!(
                "a conflicted merge must not overwrite a dirty clean-merged file, got {:?}",
                o
            ),
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_merge_refuses_to_delete_a_file_with_uncommitted_edits() {
        // #429b: the landing path checked `merged_files` only. A path in `removed` - one side deleted
        // it, the other left it as the base had it - is `fs::remove_file`d after the commit with no
        // check at all, so an uncommitted edit to it went with the file.
        //
        // Diverged branches, because a fast-forward takes the other path (covered above).
        let conn = mem_db();
        commit_files(
            &conn,
            "base",
            "base",
            &[("gone.txt", "original\n"), ("f.txt", "a\nb\n")],
        );
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('side','base',1,'main')",
            [],
        )
        .unwrap();
        // Side deletes gone.txt and leaves f.txt alone.
        commit_files(&conn, "side1", "side", &[("f.txt", "a\nb\n")]);
        conn.execute(
            "INSERT INTO changeset_files(changeset_id, path, old_hash, new_hash)
             VALUES('side1','gone.txt',(SELECT new_hash FROM changeset_files
                WHERE changeset_id='base' AND path='gone.txt'), NULL)",
            [],
        )
        .unwrap();
        crate::store::set_branch_head(&conn, "side", "side1").unwrap();
        // Main moves too, but only on f.txt: `gone.txt` stays exactly as the base had it, which is
        // what puts it in `removed` rather than a conflict.
        //
        // The head is set explicitly. `commit_files` re-parents onto the live branch head, so
        // committing after side1 made main1 a CHILD of side1 - the merge then had nothing to do and
        // returned `applied: []`, which reads as "refused nothing" and would have passed a test that
        // only checked for an error.
        commit_files(&conn, "main1", "main moves", &[("f.txt", "a\nB\n")]);
        conn.execute("UPDATE changesets SET parent='base' WHERE id='main1'", [])
            .unwrap();
        crate::store::set_branch_head(&conn, "main", "main1").unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();

        let root = std::env::temp_dir().join(format!("gesta-m-del-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        crate::repo::restore_worktree(&conn, &root, "main").unwrap();
        std::fs::write(root.join("gone.txt"), "original\nLOCAL EDIT\n").unwrap();

        let err = merge_branch(&conn, &root, "side", "main", "t")
            .expect_err("a merge that deletes an edited file must refuse");
        let msg = err.to_string();
        assert!(msg.contains("uncommitted"), "it must say why: {msg}");
        assert!(msg.contains("gone.txt"), "it must name the file: {msg}");
        assert_eq!(
            std::fs::read_to_string(root.join("gone.txt")).unwrap(),
            "original\nLOCAL EDIT\n",
            "the edit must still be on disk"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_fast_forward_refuses_to_delete_a_file_with_uncommitted_edits() {
        // #429a: the guard checked the incoming tree only, and `restore_worktree` also DELETES tracked
        // files the new tree does not name. A dirty file present only in the old tree was never
        // checked and was removed silently - the same loss #270 fixed for overwriting.
        let conn = mem_db();
        let root = std::env::temp_dir().join(format!("gesta-ff-del-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        // c1 on main has gone.txt; side deletes it.
        commit_files(
            &conn,
            "c1",
            "alice",
            &[("gone.txt", "original\n"), ("stay.txt", "s\n")],
        );
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('side','c1',1,'main')",
            [],
        )
        .unwrap();
        // A deletion changeset: gone.txt with no new hash.
        commit_files(&conn, "c2", "bob", &[("stay.txt", "s\n")]);
        conn.execute(
            "INSERT INTO changeset_files(changeset_id, path, old_hash, new_hash)
             VALUES('c2', 'gone.txt', (SELECT new_hash FROM changeset_files
                WHERE changeset_id='c1' AND path='gone.txt'), NULL)",
            [],
        )
        .unwrap();
        crate::store::set_branch_head(&conn, "side", "c2").unwrap();
        crate::store::set_branch_head(&conn, "main", "c1").unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();
        crate::repo::restore_worktree(&conn, &root, "main").unwrap();

        // The edit that must survive - on the file the fast-forward would delete.
        std::fs::write(root.join("gone.txt"), "original\nLOCAL EDIT\n").unwrap();

        let err = merge_branch(&conn, &root, "side", "main", "t")
            .expect_err("a fast-forward that deletes an edited file must refuse");
        let msg = err.to_string();
        assert!(msg.contains("uncommitted"), "it must say why: {msg}");
        assert!(msg.contains("gone.txt"), "it must name the file: {msg}");
        assert_eq!(
            std::fs::read_to_string(root.join("gone.txt")).unwrap(),
            "original\nLOCAL EDIT\n",
            "the edit must still be on disk"
        );
        assert_eq!(
            branch_head(&conn, "main").unwrap().as_deref(),
            Some("c1"),
            "and the head must not have moved"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_fast_forward_still_goes_through_when_the_tree_is_clean() {
        // The guard must not make the ordinary case fail: a clean tree fast-forwards.
        let conn = mem_db();
        let root = std::env::temp_dir().join(format!("gesta-ff-clean-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        commit_as(&conn, "c1", "alice", "f.txt", "A");
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('side','c1',1,'main')",
            [],
        )
        .unwrap();
        commit_as(&conn, "c2", "bob", "f.txt", "A,B");
        crate::store::set_branch_head(&conn, "side", "c2").unwrap();
        crate::store::set_branch_head(&conn, "main", "c1").unwrap();
        crate::repo::restore_worktree(&conn, &root, "main").unwrap();

        let out = merge_branch(&conn, &root, "side", "main", "t")
            .expect("a clean tree must fast-forward");
        assert_eq!(out.applied, vec!["c2".to_string()]);
        assert_eq!(std::fs::read_to_string(root.join("f.txt")).unwrap(), "A,B");
    }

    #[test]
    fn a_fast_forward_merge_writes_the_files_it_brings_in() {
        // The fast-forward branch moved the head and returned. The comment above it said
        // "materialise the files" and nothing did, so the branch pointed at changesets whose files
        // were not on disk: `status` reported every one as an uncommitted addition and every file the
        // move removed as still present.
        let conn = mem_db();
        let root = std::env::temp_dir().join(format!("gesta-ff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        // `main` holds one file; `side` is ahead by two changesets, one adding a file and one
        // deleting the first, so a correct fast-forward has to write one and remove one.
        commit_as(&conn, "c1", "alice", "stays.txt", "keep\n");
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('side','c1',1,'main')",
            [],
        )
        .unwrap();
        commit_as(&conn, "c2", "bob", "added.txt", "new\n");
        // `commit_as` always commits onto `main`, so the fork is stated afterwards: `side` holds the
        // newer changeset and `main` is the one behind it, which is the shape a fast-forward merges.
        // `set_branch_head`, not raw SQL: it moves the head and the `branch_tree` row together, and
        // `committed_tree` reads that row. Writing the head alone left the tree describing `c2`
        // while the head said `c1`, so every file compared as modified (#96's failure mode).
        crate::store::set_branch_head(&conn, "side", "c2").unwrap();
        crate::store::set_branch_head(&conn, "main", "c1").unwrap();
        // Put the working tree where `main` is, which is the state a person is in when they run
        // `gesta merge side` from the main tree.
        crate::repo::restore_worktree(&conn, &root, "main").unwrap();
        assert!(
            !root.join("added.txt").exists(),
            "side's file is not on disk yet"
        );

        let out = merge_branch(&conn, &root, "side", "main", "t").unwrap();
        assert_eq!(out.applied, vec!["c2".to_string()]);
        assert_eq!(
            branch_head(&conn, "main").unwrap().as_deref(),
            Some("c2"),
            "the head moved"
        );
        // The property the bug broke: the files follow the head.
        assert!(
            root.join("added.txt").is_file(),
            "the fast-forward must write the files it brings in; working tree holds {:?}",
            std::fs::read_dir(&root).map(|d| {
                d.filter_map(|e| e.ok())
                    .map(|e| e.file_name())
                    .collect::<Vec<_>>()
            })
        );
        assert_eq!(
            std::fs::read_to_string(root.join("stays.txt")).unwrap(),
            "keep\n",
            "a file the move does not touch keeps its content"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_failed_rebuild_blame_chain_leaves_the_previous_blame_intact() {
        // `rebuild_blame_chain` used to run the DELETE and then the rebuild as separate writes. A
        // failure partway through the rebuild left the path with no blame at all: worse than the
        // stale rows it had, because `blame` then had nothing to answer with and nothing said so.
        //
        // The failure is forced with a trigger rather than by corrupting a table. Corrupting a
        // changeset row makes the whole rebuild fail on its first step, so it never proves the part
        // that matters: that a failure AFTER work has been written still rolls back. `version 3` is
        // the point where two versions have already been inserted, so the rollback has something to
        // undo.
        let conn = mem_db();
        commit_as(&conn, "c1", "alice", "f.txt", "a\nb\nc\n");
        commit_as(&conn, "c2", "bob", "f.txt", "a\nB\nc\n");
        commit_as(&conn, "c3", "carol", "f.txt", "a\nB\nc\nd\n");

        rebuild_blame_chain(&conn, "f.txt").unwrap();
        let before = authors(&conn, "f.txt");
        assert_eq!(before, vec!["alice", "bob", "alice", "carol"]);

        // `recompute_blame_at` writes its ranges for one version at a time, so this fires after the
        // first version's rows are already in the table.
        conn.execute_batch(
            "CREATE TRIGGER fail_late BEFORE INSERT ON blame_ranges
             WHEN NEW.path = 'f.txt' AND NEW.end_line >= 4
             BEGIN SELECT RAISE(ABORT, 'forced failure for the rollback test'); END",
        )
        .unwrap();

        let err = rebuild_blame_chain(&conn, "f.txt")
            .expect_err("the trigger must make the rebuild fail");
        assert!(
            format!("{err}").contains("forced failure"),
            "the trigger's own error must surface, got: {err}"
        );

        // The old blame is back exactly as it was, not empty and not half-written.
        assert_eq!(
            authors(&conn, "f.txt"),
            before,
            "a failed rebuild must roll back to the previous blame"
        );
    }
    #[test]
    fn blame_gives_a_moved_line_back_to_the_author_who_wrote_it() {
        // Matching only forward would hand the moved line to whoever moved it.
        let conn = mem_db();
        commit_as(&conn, "c1", "dave", "f.txt", "A\nB\nC\n");
        commit_as(&conn, "c2", "erin", "f.txt", "B\nC\nA\n");

        assert_eq!(authors(&conn, "f.txt"), vec!["dave", "dave", "dave"]);
    }

    #[test]
    fn blame_survives_deleting_a_line() {
        let conn = mem_db();
        commit_as(&conn, "c1", "alice", "f.txt", "one\ntwo\nthree\n");
        commit_as(&conn, "c2", "bob", "f.txt", "one\nINSERTED\ntwo\nthree\n");
        commit_as(&conn, "c3", "carol", "f.txt", "one\ntwo\nthree\n");

        assert_eq!(authors(&conn, "f.txt"), vec!["alice", "alice", "alice"]);
    }

    #[test]
    fn commit_creates_versions_head_and_blame() {
        let conn = mem_db();
        commit_files(&conn, "cs1", "first", &[("f.txt", "alpha\nbeta\n")]);

        let versions: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM file_versions WHERE path='f.txt'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(versions, 1);
        // Two lines written by one changeset are one range now. The count of rows is not the count
        // of lines, and a test that asserted otherwise was asserting the old storage shape rather
        // than the answer.
        let blamed: i64 = conn
            .query_row(
                "SELECT SUM(end_line - start_line + 1) FROM blame_ranges WHERE path='f.txt'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(blamed, 2);
        assert_eq!(branch_head(&conn, "main").unwrap().as_deref(), Some("cs1"));
    }

    #[test]
    fn commit_is_idempotent() {
        let conn = mem_db();
        commit_files(&conn, "cs1", "m", &[("f.txt", "x\n")]);
        assert_eq!(commit_one(&conn, "cs1").unwrap(), 0);
        let versions: i64 = conn
            .query_row("SELECT COUNT(*) FROM file_versions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(versions, 1);
    }

    #[test]
    fn committing_unchanged_content_adds_no_version() {
        let conn = mem_db();
        commit_files(&conn, "cs1", "m", &[("f.txt", "same\n")]);
        commit_files(&conn, "cs2", "m2", &[("f.txt", "same\n")]);
        let versions: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM file_versions WHERE path='f.txt'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(versions, 1, "identical content must not add a version");
    }

    #[test]
    fn blame_attributes_by_sequence_not_content() {
        let conn = mem_db();
        commit_files(&conn, "cs1", "v1", &[("f.txt", "keep\nold\nend\n")]);
        commit_files(&conn, "cs2", "v2", &[("f.txt", "keep\nnew\nend\n")]);

        let line1: String = conn
            .query_row("SELECT changeset_id FROM blame_ranges WHERE path='f.txt' AND start_line<=1 AND end_line>=1", [], |r| r.get(0))
            .unwrap();
        let line2: String = conn
            .query_row("SELECT changeset_id FROM blame_ranges WHERE path='f.txt' AND start_line<=2 AND end_line>=2", [], |r| r.get(0))
            .unwrap();
        assert_eq!(line1, "cs1", "unchanged line keeps its original changeset");
        assert_eq!(line2, "cs2", "changed line belongs to the new changeset");
    }

    #[test]
    fn blame_does_not_credit_a_duplicate_line_to_an_earlier_author() {
        let conn = mem_db();
        // agentA writes two identical lines.
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs1','a','agentA',1,'pending',NULL,'main')",
            [],
        )
        .unwrap();
        let h1 = put_object(&conn, "return None\nother\nreturn None\n").unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs1','f.txt',NULL,?1)",
            params![h1],
        )
        .unwrap();
        commit_one(&conn, "cs1").unwrap();

        // agentB appends a third identical line.
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs2','b','agentB',2,'pending','cs1','main')",
            [],
        )
        .unwrap();
        let h2 = put_object(&conn, "return None\nother\nreturn None\nreturn None\n").unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs2','f.txt',NULL,?1)",
            params![h2],
        )
        .unwrap();
        commit_one(&conn, "cs2").unwrap();

        // Through the helper, so this test asks the same question as the others: which line
        // belongs to whom, not how the answer is stored.
        let blamed = authors(&conn, "f.txt");
        assert_eq!(
            blamed,
            vec!["agentA", "agentA", "agentA", "agentB"],
            "the appended duplicate belongs to agentB"
        );
    }

    #[test]
    fn a_one_sided_deletion_removes_the_file_instead_of_emptying_it() {
        // #118: every absent path was read as `String::new()`, so a deletion on one side and an
        // untouched file on the other merged into an empty file, and the caller was told the merge
        // was clean. `cherry_pick` handled this by looking at the hash rather than the text; this is
        // the same question asked of `merge_branch`.
        let tmp = std::env::temp_dir().join(format!("zf_merge_del_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let conn = mem_db();
        fs::write(tmp.join("gone.txt"), "keep me\n").unwrap();
        commit_files(&conn, "cs1", "base", &[("gone.txt", "keep me\n")]);
        conn.execute(
            "INSERT INTO branches(name,head,created_at,from_branch) VALUES('dev','cs1',0,'main')",
            [],
        )
        .unwrap();

        // main adds a second file and does not touch gone.txt
        fs::write(tmp.join("other.txt"), "ours\n").unwrap();
        commit_files(
            &conn,
            "cs2",
            "ours",
            &[("gone.txt", "keep me\n"), ("other.txt", "ours\n")],
        );
        conn.execute("UPDATE changesets SET parent='cs1' WHERE id='cs2'", [])
            .unwrap();

        // dev deletes gone.txt
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs3','delete','a',2,'pending','cs1','dev')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs3','gone.txt','whatever',NULL)",
            [],
        )
        .unwrap();
        commit_one(&conn, "cs3").unwrap();

        let out = merge_branch(&conn, &tmp, "dev", "main", "a").unwrap();
        assert!(
            out.conflicts.is_empty(),
            "deletion against an untouched file is not a conflict: {:?}",
            out.conflicts
        );

        // The tree no longer holds the path, and neither does the working copy.
        let tree =
            crate::store::tree_at(&conn, &branch_head(&conn, "main").unwrap().unwrap()).unwrap();
        assert!(
            !tree.iter().any(|(p, _)| p == "gone.txt"),
            "the merged tree still lists the deleted path: {tree:?}"
        );
        assert!(
            !tmp.join("gone.txt").exists(),
            "the working copy still holds a file the merge removed"
        );
        // And the other side's file survived.
        assert_eq!(fs::read_to_string(tmp.join("other.txt")).unwrap(), "ours\n");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_deletion_against_a_changed_file_is_a_conflict_not_a_silent_choice() {
        // The delete/modify question has two defensible answers, so it is reported rather than
        // chosen. Before, it came out as an empty file with no conflict.
        let tmp = std::env::temp_dir().join(format!("zf_merge_dm_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let conn = mem_db();
        fs::write(tmp.join("f.txt"), "base\n").unwrap();
        commit_files(&conn, "cs1", "base", &[("f.txt", "base\n")]);
        conn.execute(
            "INSERT INTO branches(name,head,created_at,from_branch) VALUES('dev','cs1',0,'main')",
            [],
        )
        .unwrap();

        // main changes it
        fs::write(tmp.join("f.txt"), "changed by main\n").unwrap();
        commit_files(&conn, "cs2", "ours", &[("f.txt", "changed by main\n")]);
        conn.execute("UPDATE changesets SET parent='cs1' WHERE id='cs2'", [])
            .unwrap();

        // dev deletes it
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs3','delete','a',2,'pending','cs1','dev')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs3','f.txt','x',NULL)",
            [],
        )
        .unwrap();
        commit_one(&conn, "cs3").unwrap();

        let out = merge_branch(&conn, &tmp, "dev", "main", "a").unwrap();
        assert_eq!(
            out.conflicts,
            vec!["f.txt".to_string()],
            "delete against modify must be reported"
        );
        assert!(
            out.merge_changeset.is_none(),
            "a conflicted merge is not a merge"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn merge_of_disjoint_edits_moves_head_and_writes_disk() {
        let tmp = std::env::temp_dir().join(format!("zf_merge_ok_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let conn = mem_db();
        fs::write(tmp.join("shared.txt"), "one\ntwo\nthree\n").unwrap();
        commit_files(&conn, "cs1", "base", &[("shared.txt", "one\ntwo\nthree\n")]);

        conn.execute(
            "INSERT INTO branches(name,head,created_at,from_branch) VALUES('dev','cs1',0,'main')",
            [],
        )
        .unwrap();

        // ours on main
        //
        // `commit_files` records the changeset and computes blame but never moves the branch head,
        // which is fine for tests that only read history. This one runs a merge, and the merge guard
        // compares the disk against `branch_tree` - the table `set_branch_head` maintains. Without
        // the head move the tree still described `cs1`, every file compared as modified, and the
        // merge refused. Moving the head here is what a real commit does.
        fs::write(tmp.join("shared.txt"), "ONE\ntwo\nthree\n").unwrap();
        commit_files(&conn, "cs2", "ours", &[("shared.txt", "ONE\ntwo\nthree\n")]);
        conn.execute("UPDATE changesets SET parent='cs1' WHERE id='cs2'", [])
            .unwrap();
        crate::store::set_branch_head(&conn, "main", "cs2").unwrap();

        // theirs on dev
        fs::write(tmp.join("shared.txt"), "one\ntwo\nTHREE\n").unwrap();
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs3','theirs','a',2,'pending','cs1','dev')",
            [],
        )
        .unwrap();
        let h = put_object(&conn, "one\ntwo\nTHREE\n").unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs3','shared.txt',NULL,?1)",
            params![h],
        )
        .unwrap();
        commit_one(&conn, "cs3").unwrap();

        // `cs3` belongs to `dev`, so the disk has to go back to what `main` holds before the merge:
        // a person running `gesta merge dev` while on `main` has main's content on disk, not dev's.
        // The fixture left dev's bytes there, which reads as an uncommitted edit to the merge guard.
        fs::write(tmp.join("shared.txt"), "ONE\ntwo\nthree\n").unwrap();

        let out = merge_branch(&conn, &tmp, "dev", "main", "a").unwrap();
        assert!(out.conflicts.is_empty(), "disjoint edits must not conflict");
        assert!(out.merge_changeset.is_some());

        let on_disk = fs::read_to_string(tmp.join("shared.txt")).unwrap();
        assert_eq!(
            on_disk, "ONE\ntwo\nTHREE\n",
            "merged content must reach the working copy"
        );
        let head = branch_head(&conn, "main").unwrap().unwrap();
        assert_eq!(Some(head), out.merge_changeset);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn conflicting_merge_writes_theirs_and_leaves_head_alone() {
        let tmp = std::env::temp_dir().join(format!("zf_merge_bad_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let conn = mem_db();
        fs::write(tmp.join("s.txt"), "base\n").unwrap();
        commit_files(&conn, "cs1", "base", &[("s.txt", "base\n")]);
        conn.execute(
            "INSERT INTO branches(name,head,created_at,from_branch) VALUES('dev','cs1',0,'main')",
            [],
        )
        .unwrap();

        fs::write(tmp.join("s.txt"), "OURS\n").unwrap();
        commit_files(&conn, "cs2", "ours", &[("s.txt", "OURS\n")]);
        conn.execute("UPDATE changesets SET parent='cs1' WHERE id='cs2'", [])
            .unwrap();

        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs3','theirs','a',2,'pending','cs1','dev')",
            [],
        )
        .unwrap();
        let h = put_object(&conn, "THEIRS\n").unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs3','s.txt',NULL,?1)",
            params![h],
        )
        .unwrap();
        commit_one(&conn, "cs3").unwrap();

        let before_head = branch_head(&conn, "main").unwrap();
        let out = merge_branch(&conn, &tmp, "dev", "main", "a").unwrap();

        assert_eq!(
            out.conflicts,
            vec!["s.txt".to_string()],
            "must report the conflict"
        );
        assert_eq!(
            branch_head(&conn, "main").unwrap(),
            before_head,
            "head must not move"
        );
        assert!(
            tmp.join("s.txt.theirs").exists(),
            "theirs must be preserved on disk"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn tree_at_drops_a_path_that_a_later_changeset_deleted() {
        let conn = mem_db();
        commit_files(
            &conn,
            "cs1",
            "two files",
            &[("gone.txt", "bye\n"), ("stay.txt", "hi\n")],
        );

        // A deletion is recorded with new_hash = NULL and no file_version row.
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('cs2','remove gone','a',2,'pending','cs1','main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('cs2','gone.txt',NULL,NULL)",
            [],
        )
        .unwrap();
        commit_one(&conn, "cs2").unwrap();

        let tree = crate::store::tree_at(&conn, "cs2").unwrap();
        let paths: Vec<&str> = tree.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            vec!["stay.txt"],
            "a deleted path must leave the tree"
        );

        // The earlier changeset still sees both.
        let old = crate::store::tree_at(&conn, "cs1").unwrap();
        assert_eq!(old.len(), 2, "history keeps the file it had");
    }

    #[test]
    fn a_deleted_file_is_still_a_deletion_without_a_second_stat() {
        // The deletion loop used to ask the filesystem whether each tracked path still existed, which
        // was one stat per file on every status. It now trusts the scan: a path the scan did not
        // report is missing. This pins that the answer is the same, including for a path that is
        // missing because its directory was removed rather than the file alone.
        let d = std::env::temp_dir().join(format!("gesta-del-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".gesta")).unwrap();
        std::fs::create_dir_all(d.join("sub")).unwrap();
        let conn = crate::store::open_db(&d).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();

        for rel in ["keep.txt", "gone.txt", "sub/deep.txt"] {
            std::fs::write(d.join(rel), "x\n").unwrap();
        }
        let cs = crate::repo::create_changeset(&conn, &d, "base", "a")
            .unwrap()
            .unwrap();
        crate::repo::commit_one(&conn, &cs.id).unwrap();

        std::fs::remove_file(d.join("gone.txt")).unwrap();
        std::fs::remove_dir_all(d.join("sub")).unwrap();

        let delta = crate::repo::diff_worktree(&conn, &d, "main").unwrap();
        let mut deleted = delta.deleted.clone();
        deleted.sort();
        assert_eq!(
            deleted,
            vec!["gone.txt".to_string(), "sub/deep.txt".to_string()],
            "both removals must be reported"
        );
        assert!(
            delta.added.is_empty() && delta.modified.is_empty(),
            "nothing was added or changed"
        );
        assert_eq!(delta.unchanged, 1, "keep.txt is unchanged");

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn committed_tree_is_one_lookup_and_matches_tree_at() {
        let conn = mem_db();
        commit_files(&conn, "cs1", "two", &[("a.txt", "a\n"), ("b.txt", "b\n")]);
        let tree = committed_tree(&conn, "main").unwrap();
        assert_eq!(tree.len(), 2);
        assert_eq!(tree.get("a.txt"), Some(&hash_content("a\n")));
    }

    #[test]
    fn changing_branch_never_orphans_a_changeset() {
        let conn = mem_db();
        commit_files(&conn, "cs1", "one", &[("a.txt", "a\n")]);
        commit_files(&conn, "cs2", "two", &[("b.txt", "b\n")]);
        let r = crate::store::reachable_from(&conn, "main").unwrap();
        assert!(r.contains(&"cs1".to_string()));
        assert!(r.contains(&"cs2".to_string()));
        let parent: Option<String> = conn
            .query_row("SELECT parent FROM changesets WHERE id='cs2'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(parent.as_deref(), Some("cs1"));
    }

    /// Make two branches from one base, each with its own edit to `f.txt`.
    fn two_branches(conn: &Connection, main_text: &str, side_text: &str) -> (String, String) {
        commit_files(conn, "base", "base", &[("f.txt", "a\nb\nc\n")]);
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch)
             VALUES('side', 'base', 1, 'main')",
            [],
        )
        .unwrap();

        commit_files(conn, "side1", "side edit", &[("f.txt", side_text)]);
        conn.execute("UPDATE branches SET head = 'side1' WHERE name = 'side'", [])
            .unwrap();
        conn.execute(
            "UPDATE changesets SET branch = 'side' WHERE id = 'side1'",
            [],
        )
        .unwrap();

        commit_files(conn, "main1", "main edit", &[("f.txt", main_text)]);
        ("side1".to_string(), "main1".to_string())
    }

    #[test]
    fn cherry_pick_applies_a_change_onto_the_current_branch() {
        let conn = mem_db();
        let (side, _main) = two_branches(&conn, "a\nb\nc\n", "a\nSIDE\nc\n");

        let d = std::env::temp_dir().join(format!("gesta-pick-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("f.txt"), "a\nb\nc\n").unwrap();

        let out = cherry_pick(&conn, &d, &side, "main", "t").unwrap();
        assert!(
            out.conflicts.is_empty(),
            "a change to a clean base must not conflict"
        );
        let id = out.merge_changeset.expect("pick must record a changeset");
        assert_eq!(
            branch_head(&conn, "main").unwrap().as_deref(),
            Some(id.as_str())
        );

        let content = std::fs::read_to_string(d.join("f.txt")).unwrap();
        assert_eq!(content, "a\nSIDE\nc\n");

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_cherry_pick_refuses_rather_than_discard_uncommitted_work() {
        // #426: `cherry_pick` wrote picked files and removed deleted ones with no `refuse_if_dirty`
        // anywhere. The guard existed in this file only on the two merge paths, so a standalone
        // `gesta cherry-pick` on a dirty tree overwrote uncommitted work and exited successfully.
        //
        // The dirty file has to be one the pick would write, and the merge has to be clean, or the
        // test proves the wrong thing: a path the pick does not touch is deliberately left alone by
        // `refuse_if_dirty`, and a conflicting path is refused by the conflict branch whether or not
        // this guard exists. So the local edit is on a different line from the picked change - both
        // survive a 3-way merge, which is exactly the case where the write would happen.
        let conn = mem_db();
        commit_files(&conn, "base", "base", &[("f.txt", "a\nb\nc\nd\ne\n")]);
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('side','base',1,'main')",
            [],
        )
        .unwrap();
        commit_files(&conn, "edit", "edit", &[("f.txt", "a\nb\nc\nd\nE\n")]);
        crate::store::set_branch_head(&conn, "side", "edit").unwrap();
        crate::store::set_branch_head(&conn, "main", "base").unwrap();

        let d = std::env::temp_dir().join(format!("gesta-pick-dirty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // The checked-out tree matches main, then line 1 is edited without committing. The pick
        // changes line 5, so the merge is clean and only the dirty guard stands in the way.
        std::fs::write(d.join("f.txt"), "A\nb\nc\nd\ne\n").unwrap();

        let head_before = branch_head(&conn, "main").unwrap();

        let err = cherry_pick(&conn, &d, "edit", "main", "t")
            .expect_err("a pick over uncommitted work must refuse");
        let msg = err.to_string();
        assert!(
            msg.contains("uncommitted"),
            "the refusal must say why: {msg}"
        );
        assert!(msg.contains("f.txt"), "it must name the file: {msg}");

        assert_eq!(
            std::fs::read_to_string(d.join("f.txt")).unwrap(),
            "A\nb\nc\nd\ne\n",
            "the uncommitted edit must still be on disk, byte for byte"
        );
        assert_eq!(
            branch_head(&conn, "main").unwrap(),
            head_before,
            "the head must not have moved"
        );
    }

    #[test]
    fn a_three_way_merge_keeps_a_newly_added_empty_file() {
        // #430: the regression test for #315 only ever ran through the fast-forward path, where
        // `restore_worktree` writes the whole tree and an empty file comes along for free. The 3-way
        // path compares text, so a source-only empty file never entered `merged_files`.
        //
        // The fixture has to be genuinely diverged, and it builds the changesets the way the product
        // does - `commit_files` writes rows directly and skips the decision under test.
        let d = std::env::temp_dir().join(format!("gesta-merge-empty3w-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&d).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, ?1, NULL)",
            params![0i64],
        )
        .unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO branches(name, head, created_at, from_branch) VALUES('side', NULL, ?1, 'main')",
            params![0i64],
        )
        .unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();

        std::fs::write(d.join("base.txt"), b"base\n").unwrap();
        let cs = crate::repo::create_changeset(&conn, &d, "base", "alice")
            .unwrap()
            .expect("a written file is something to snapshot");
        crate::repo::commit_one(&conn, &cs.id).unwrap();
        let base_head = crate::store::branch_head(&conn, "main").unwrap().unwrap();

        // Side adds the empty file.
        crate::store::set_state(&conn, "current_branch", "side").unwrap();
        conn.execute(
            "UPDATE branches SET head = ?1 WHERE name='side'",
            params![base_head],
        )
        .unwrap();
        std::fs::write(d.join("empty.txt"), b"").unwrap();
        let side_cs = crate::repo::create_changeset(&conn, &d, "add empty", "alice")
            .unwrap()
            .expect("an empty file is still a file to snapshot");
        crate::repo::commit_one(&conn, &side_cs.id).unwrap();
        let side_head = crate::store::branch_head(&conn, "side").unwrap().unwrap();

        // Main moves too, on another path, so the merge cannot take the fast-forward branch.
        std::fs::remove_file(d.join("empty.txt")).unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();
        std::fs::write(d.join("other.txt"), b"main moves\n").unwrap();
        let main_cs = crate::repo::create_changeset(&conn, &d, "main moves", "alice")
            .unwrap()
            .expect("a written file is something to snapshot");
        crate::repo::commit_one(&conn, &main_cs.id).unwrap();
        let main_head = crate::store::branch_head(&conn, "main").unwrap().unwrap();
        assert_ne!(main_head, base_head, "main has to have moved");
        assert_ne!(side_head, base_head, "and so has side");

        let out = crate::repo::merge_branch(&conn, &d, "side", "main", "alice")
            .expect("the merge itself must succeed");
        assert!(
            out.conflicts.is_empty(),
            "adding an empty file must not conflict: {:?}",
            out.conflicts
        );

        let merged_head = crate::store::branch_head(&conn, "main").unwrap().unwrap();
        let tree = crate::store::tree_at(&conn, &merged_head).unwrap();
        assert!(
            tree.iter().any(|(p, _)| p == "empty.txt"),
            "a 3-way merge must record the added empty file, got: {:?}",
            tree.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>()
        );
        assert!(d.join("empty.txt").is_file(), "and it must be on disk");

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_cherry_pick_refuses_instead_of_overwriting_a_conflicting_change() {
        // The target edited the same line. Writing their version over ours would
        // destroy a change the user can see, with nothing recording it.
        let conn = mem_db();
        let (side, _main) = two_branches(&conn, "a\nMAIN\nc\n", "a\nSIDE\nc\n");

        let d = std::env::temp_dir().join(format!("gesta-pick-c-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("f.txt"), "a\nMAIN\nc\n").unwrap();

        let head_before = branch_head(&conn, "main").unwrap();
        let out = cherry_pick(&conn, &d, &side, "main", "t").unwrap();

        assert_eq!(out.conflicts, vec!["f.txt".to_string()]);
        assert!(
            out.merge_changeset.is_none(),
            "a conflicted pick must not record"
        );
        assert_eq!(
            branch_head(&conn, "main").unwrap(),
            head_before,
            "the head must not move"
        );
        assert_eq!(
            std::fs::read_to_string(d.join("f.txt")).unwrap(),
            "a\nMAIN\nc\n",
            "the target content is untouched"
        );
        assert!(
            d.join("f.txt.theirs").exists(),
            "their side must be preserved next to the file"
        );

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn picking_a_change_that_is_already_present_records_nothing() {
        let conn = mem_db();
        commit_files(&conn, "base", "base", &[("f.txt", "a\nb\n")]);
        commit_files(&conn, "edit", "edit", &[("f.txt", "a\nB\n")]);

        let d = std::env::temp_dir().join(format!("gesta-pick-idem-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("f.txt"), "a\nB\n").unwrap();

        let before = branch_head(&conn, "main").unwrap();
        let out = cherry_pick(&conn, &d, "edit", "main", "t").unwrap();
        assert!(
            out.merge_changeset.is_none(),
            "nothing changed, so nothing recorded"
        );
        assert_eq!(branch_head(&conn, "main").unwrap(), before);

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_cherry_pick_can_delete_a_file() {
        let conn = mem_db();
        commit_files(
            &conn,
            "base",
            "base",
            &[("f.txt", "x\n"), ("keep.txt", "k\n")],
        );
        // Record a deletion on a second commit the same way a commit does.
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('del','remove f','a',1,'committed','base','main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('del','f.txt',NULL,NULL)",
            [],
        )
        .unwrap();
        conn.execute("UPDATE branches SET head='del' WHERE name='main'", [])
            .unwrap();

        let d = std::env::temp_dir().join(format!("gesta-pick-del-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("f.txt"), "x\n").unwrap();

        // Pick the deletion onto a point that still has the file.
        conn.execute("UPDATE branches SET head='base' WHERE name='main'", [])
            .unwrap();
        let out = cherry_pick(&conn, &d, "del", "main", "t").unwrap();
        assert!(out.conflicts.is_empty());
        assert!(out.merge_changeset.is_some());
        assert!(
            !d.join("f.txt").exists(),
            "the picked deletion removes the file"
        );

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn picking_an_unknown_changeset_is_an_error() {
        let conn = mem_db();
        commit_files(&conn, "base", "base", &[("f.txt", "x\n")]);
        let d = std::env::temp_dir().join(format!("gesta-pick-none-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        assert!(cherry_pick(&conn, &d, "nope", "main", "t").is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The maintained tree must equal a rebuild from history.
    fn assert_tree_is_honest(conn: &Connection, branch: &str) {
        let head = crate::store::branch_head(conn, branch).unwrap();
        let mut expected = match head {
            Some(h) => crate::store::tree_at(conn, &h).unwrap(),
            None => Vec::new(),
        };
        expected.sort();
        let mut stored: Vec<(String, String)> = {
            let mut stmt = conn
                .prepare("SELECT path, hash FROM branch_tree WHERE branch = ?1")
                .unwrap();
            let rows = stmt
                .query_map(params![branch], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .unwrap();
            rows.collect::<rusqlite::Result<Vec<_>>>().unwrap()
        };
        stored.sort();
        assert_eq!(
            stored, expected,
            "branch_tree for {} drifted from history",
            branch
        );
    }

    #[test]
    fn the_maintained_tree_follows_a_commit() {
        let conn = mem_db();
        commit_files(&conn, "c1", "one", &[("a.txt", "a\n")]);
        assert_tree_is_honest(&conn, "main");
        commit_files(&conn, "c2", "two", &[("b.txt", "b\n")]);
        assert_tree_is_honest(&conn, "main");
    }

    #[test]
    fn a_deletion_leaves_the_maintained_tree_alone() {
        // A deleted path must not linger in the tree, or `status` reports a file
        // that is already gone as present.
        let conn = mem_db();
        commit_files(&conn, "c1", "one", &[("a.txt", "a\n"), ("b.txt", "b\n")]);
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('c2','x','a',2,'pending','c1','main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('c2','a.txt',NULL,NULL)",
            [],
        )
        .unwrap();
        commit_one(&conn, "c2").unwrap();

        assert_tree_is_honest(&conn, "main");
        let stored: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT path FROM branch_tree WHERE branch = 'main'")
                .unwrap();
            let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
            rows.collect::<rusqlite::Result<Vec<_>>>().unwrap()
        };
        assert_eq!(
            stored,
            vec!["b.txt".to_string()],
            "the deleted path is gone"
        );
    }

    #[test]
    fn the_maintained_tree_follows_an_undo() {
        // Undo moves a head without committing. It was the path that left the
        // tree stale, and nothing else in the program would have noticed.
        let conn = mem_db();
        commit_files(&conn, "c1", "one", &[("a.txt", "a\n")]);
        let before = crate::support::ops::RepoSnapshot::capture(&conn).unwrap();
        commit_files(&conn, "c2", "two", &[("b.txt", "b\n")]);
        assert_tree_is_honest(&conn, "main");

        before.restore(&conn).unwrap();
        assert_tree_is_honest(&conn, "main");
    }

    /// The incremental update must match a full rebuild after every kind of
    /// change. A drift here makes `status` report committed files as new, and
    /// nothing else in the program would notice.
    #[test]
    fn the_incremental_tree_matches_a_rebuild_over_a_long_history() {
        let conn = mem_db();

        // A history that adds, edits and deletes, so every branch of the
        // incremental path runs at least once.
        commit_files(&conn, "c1", "one", &[("a.txt", "a\n"), ("b.txt", "b\n")]);
        assert_tree_is_honest(&conn, "main");

        commit_files(&conn, "c2", "edit", &[("a.txt", "a2\n")]);
        assert_tree_is_honest(&conn, "main");

        commit_files(&conn, "c3", "add", &[("c.txt", "c\n")]);
        assert_tree_is_honest(&conn, "main");

        // A deletion: recorded with a null hash and no file_version row.
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('c4','del','a',4,'pending','c3','main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('c4','b.txt',NULL,NULL)",
            [],
        )
        .unwrap();
        commit_one(&conn, "c4").unwrap();
        assert_tree_is_honest(&conn, "main");

        // Adding a path back after deleting it.
        commit_files(&conn, "c5", "readd", &[("b.txt", "b again\n")]);
        assert_tree_is_honest(&conn, "main");
    }

    #[test]
    fn a_merge_rebuilds_the_tree_instead_of_applying_it() {
        // A merge has two parents, so it is not an incremental step. The fallback
        // has to produce the same answer as a rebuild, which this asserts.
        let conn = mem_db();
        commit_files(&conn, "base", "base", &[("f.txt", "x\n"), ("g.txt", "y\n")]);
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch)
             VALUES('side','base',1,'main')",
            [],
        )
        .unwrap();
        crate::store::refresh_branch_tree(&conn, "side").unwrap();

        let d = std::env::temp_dir().join(format!("gesta-inc-merge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("f.txt"), "x\n").unwrap();
        std::fs::write(d.join("g.txt"), "y\n").unwrap();

        let out = cherry_pick(&conn, &d, "base", "side", "t").unwrap();
        let _ = out;
        assert_tree_is_honest(&conn, "main");
        assert_tree_is_honest(&conn, "side");

        let _ = std::fs::remove_dir_all(&d);
    }

    /// Reviewing a step means comparing two points in history, not the working tree
    /// against the head. This covers a modified file, an added file, a deleted file,
    /// and a range that spans several changesets.
    #[test]
    fn diff_between_two_revisions_reports_changes_on_both_sides() {
        let conn = mem_db();
        commit_files(
            &conn,
            "r1",
            "one",
            &[("a.txt", "alpha\n"), ("b.txt", "beta\n")],
        );

        // A removal and an addition in the second commit.
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,parent2,branch)
             VALUES('r2','two','a',2,'pending','r1',NULL,'main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('r2','b.txt',NULL,NULL)",
            [],
        )
        .unwrap();
        commit_one(&conn, "r2").unwrap();

        commit_files(
            &conn,
            "r3",
            "three",
            &[("a.txt", "alpha changed\n"), ("c.txt", "gamma\n")],
        );

        // One step: b.txt deleted, and nothing else. r2 records only that, so a.txt
        // must not appear even though r3 changes it later.
        let one = diff_revs(&conn, Some("r1"), Some("r2")).unwrap();
        let names: Vec<&str> = one.iter().map(|(p, _, _)| p.as_str()).collect();
        assert_eq!(
            names,
            vec!["b.txt"],
            "expected only the deletion, got {:?}",
            names
        );

        // Spanning two steps: c.txt appears as well.
        let all = diff_revs(&conn, Some("r1"), Some("r3")).unwrap();
        let names: Vec<&str> = all.iter().map(|(p, _, _)| p.as_str()).collect();
        assert!(names.contains(&"c.txt"), "c.txt missing from {:?}", names);

        // The same revision on both sides is no difference at all.
        assert!(diff_revs(&conn, Some("r3"), Some("r3")).unwrap().is_empty());

        // An empty left side compares against nothing, which is how a first changeset
        // is shown on its own.
        let from_nothing = diff_revs(&conn, None, Some("r1")).unwrap();
        assert_eq!(
            from_nothing.len(),
            2,
            "expected both files, got {:?}",
            from_nothing
        );
    }

    #[test]
    fn an_unknown_revision_is_an_error_not_an_empty_result() {
        let conn = mem_db();
        commit_files(&conn, "r1", "one", &[("a.txt", "alpha\n")]);
        let err = diff_revs(&conn, Some("does-not-exist"), Some("r1")).unwrap_err();
        assert!(err.to_string().contains("no such revision"), "got: {}", err);
    }

    #[test]
    fn a_diff_shows_the_lines_that_changed_and_nothing_else() {
        let (removed, added) = line_diff("a\nb\nc\n", "a\nB\nc\n");
        assert_eq!(removed, vec!["b".to_string()]);
        assert_eq!(added, vec!["B".to_string()]);

        // An append reports only the new line.
        let (removed, added) = line_diff("a\nb\n", "a\nb\nc\n");
        assert!(
            removed.is_empty(),
            "an append removes nothing, got {:?}",
            removed
        );
        assert_eq!(added, vec!["c".to_string()]);
    }
    /// Reviewing a stack is the question an agent-written change raises: what happened,
    /// in what order, and which steps deserve a person's attention.
    #[test]
    fn a_stack_is_reviewed_step_by_step_with_a_risk_read() {
        let conn = mem_db();
        commit_files(&conn, "s1", "one", &[("a.txt", "alpha\n")]);

        // A large change to a manifest, which is what the score is meant to catch.
        let long: String = (0..500).map(|i| format!("line {}\n", i)).collect();
        commit_files(
            &conn,
            "s2",
            "two",
            &[("big.txt", &long), ("package.json", "{}\n")],
        );

        let steps = review_stack(&conn, None, "main").unwrap();
        assert_eq!(steps.len(), 2, "expected both steps, got {}", steps.len());

        // Oldest first, so the review reads in the order things happened.
        assert_eq!(steps[0].id, "s1");
        assert_eq!(steps[1].id, "s2");

        // The small first step scores low, the large one does not.
        assert_eq!(
            steps[0].risk.band(),
            "low",
            "reasons: {:?}",
            steps[0].risk.reasons
        );
        assert!(
            steps[1].risk.score >= 4,
            "a 500 line manifest change scored {}",
            steps[1].risk.score
        );

        // Every point is explained, because a score nobody can audit cannot route work.
        assert!(
            !steps[1].risk.reasons.is_empty(),
            "the risk came with no reasons"
        );
        assert!(steps[1]
            .risk
            .reasons
            .iter()
            .any(|r| r.contains("lines changed")));

        // Starting after the first step leaves only the second.
        let tail = review_stack(&conn, Some("s1"), "main").unwrap();
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].id, "s2");
    }

    #[test]
    fn a_small_text_change_is_not_flagged() {
        let conn = mem_db();
        commit_files(&conn, "t1", "one", &[("a.txt", "alpha\n")]);
        commit_files(&conn, "t2", "two", &[("a.txt", "alpha changed\n")]);
        let steps = review_stack(&conn, Some("t1"), "main").unwrap();
        assert_eq!(steps.len(), 1);
        assert_eq!(
            steps[0].risk.score, 0,
            "reasons: {:?}",
            steps[0].risk.reasons
        );
        assert_eq!(steps[0].risk.band(), "low");
    }

    #[test]
    fn a_test_change_does_not_raise_the_score_for_size() {
        // Changing code and its test together is the normal healthy shape, and the
        // score must not punish it the way it punishes a large change with no test.
        let conn = mem_db();
        commit_files(&conn, "u1", "one", &[("a.txt", "alpha\n")]);
        let body: String = (0..120).map(|i| format!("v{}\n", i)).collect();
        commit_files(
            &conn,
            "u2",
            "two",
            &[("src/lib.rs", &body), ("src/lib_test.rs", "test\n")],
        );
        let steps = review_stack(&conn, Some("u1"), "main").unwrap();
        let reasons = &steps[0].risk.reasons;
        assert!(
            !reasons.iter().any(|r| r.contains("no test")),
            "a change that touched a test was still flagged: {:?}",
            reasons
        );
    }
    /// The rules are a guess. A revert is evidence, and a change that matches a shape this
    /// repository has taken back before should score higher than the same shape in a
    /// repository that never has.
    #[test]
    fn a_revert_raises_the_score_of_a_change_with_the_same_shape() {
        let conn = mem_db();
        commit_files(&conn, "h1", "base", &[("a.txt", "alpha\n")]);
        let body: String = (0..200).map(|i| format!("line {}\n", i)).collect();
        commit_files(&conn, "h2", "big", &[("big.txt", &body)]);
        commit_files(&conn, "h3", "big again", &[("big2.txt", &body)]);

        // With nothing reverted, the two big changes score the same.
        let plain = diff_revs(&conn, Some("h2"), Some("h3")).unwrap();
        let without = score_change(&conn, &plain).unwrap();
        let second = diff_revs(&conn, Some("h2"), Some("h3")).unwrap();
        let without2 = score_change(&conn, &second).unwrap();
        assert_eq!(
            without.score, without2.score,
            "with no history the same shape must score the same"
        );

        // Record h2 as reverted.
        conn.execute(
            "INSERT INTO operations(kind, target, detail, snapshot, created_at)
             VALUES('revert', 'h2', 'h2', '{}', 1)",
            [],
        )
        .unwrap();
        let history = RevertHistory::load(&conn).unwrap();
        assert_eq!(history.reverted.len(), 1, "the revert was not read back");

        let third = diff_revs(&conn, Some("h2"), Some("h3")).unwrap();
        let with = score_change_calibrated(&conn, &third, Some(&history)).unwrap();
        assert!(
            with.score > without.score,
            "a matching revert did not raise the score: {} vs {}",
            with.score,
            without.score
        );
        assert!(
            with.reasons.iter().any(|r| r.contains("reverted")),
            "the calibration must say where the extra point came from: {:?}",
            with.reasons
        );
        // It never lowers anything, and never adds more than a few points.
        assert!(
            with.score - without.score <= 3,
            "the adjustment is too large"
        );
    }

    #[test]
    fn an_unrelated_revert_does_not_raise_the_score() {
        let conn = mem_db();
        commit_files(&conn, "u1", "base", &[("a.txt", "alpha\n")]);
        // A reverted change that touched a test, at a very different size.
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('rev1','small','a',2,'committed','u1','main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('rev1','a_test.rs',NULL,NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO operations(kind, target, detail, snapshot, created_at)
             VALUES('revert', 'rev1', 'rev1', '{}', 1)",
            [],
        )
        .unwrap();

        let body: String = (0..200).map(|i| format!("line {}\n", i)).collect();
        commit_files(&conn, "u2", "big, no test", &[("big.txt", &body)]);
        let diff = diff_revs(&conn, Some("u1"), Some("u2")).unwrap();
        let plain = score_change(&conn, &diff).unwrap();
        let history = RevertHistory::load(&conn).unwrap();
        let calibrated = score_change_calibrated(&conn, &diff, Some(&history)).unwrap();
        assert_eq!(
            plain.score, calibrated.score,
            "a revert of a different shape must not move the score"
        );
    }
    /// Two writers landing at once is the failure a merge queue exists for. The second
    /// must be refused, not silently overwrite the first.
    #[test]
    fn landing_is_refused_when_the_target_moved() {
        let conn = mem_db();
        let root = std::env::temp_dir().join(format!("gesta-land-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("f.txt"), "base\n").unwrap();
        commit_files(&conn, "L0", "base", &[("f.txt", "base\n")]);

        // Two side branches from the same point.
        for name in ["left", "right"] {
            conn.execute(
                "INSERT INTO branches(name, head, created_at, from_branch)
                 VALUES(?1,'L0',1,'main')",
                rusqlite::params![name],
            )
            .unwrap();
            crate::store::refresh_branch_tree(&conn, name).unwrap();
        }
        // `commit_files` commits onto main, so the side branch is built explicitly.
        std::fs::write(root.join("l.txt"), "left\n").unwrap();
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('L1','left','a',2,'pending','L0','left')",
            [],
        )
        .unwrap();
        // A null new_hash means a deletion, so the added content has to be stored and
        // named here. Getting this wrong made the merge apply nothing, which the test
        // then reported as a missing file.
        let l_hash = crate::store::put_object(&conn, "left\n").unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('L1','l.txt',NULL,?1)",
            rusqlite::params![l_hash],
        )
        .unwrap();
        commit_one(&conn, "L1").unwrap();
        // Back to main's content: `L1` belongs to `left`, and the disk is on `main`.
        std::fs::remove_file(root.join("l.txt")).ok();
        std::fs::write(root.join("r.txt"), "right\n").unwrap();
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
             VALUES('R1','right','a',2,'pending','L0','right')",
            [],
        )
        .unwrap();
        let r_hash = crate::store::put_object(&conn, "right\n").unwrap();
        conn.execute(
            "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
             VALUES('R1','r.txt',NULL,?1)",
            rusqlite::params![r_hash],
        )
        .unwrap();
        commit_one(&conn, "R1").unwrap();

        // `R1` belongs to `right`, so the disk goes back to what `main` holds.
        std::fs::remove_file(root.join("r.txt")).ok();

        // First writer lands with the head it read.
        let read = crate::store::branch_head(&conn, "main").unwrap();
        land_branch(&conn, &root, "left", "main", read.as_deref(), "a").unwrap();
        let after_first = crate::store::branch_head(&conn, "main").unwrap();
        assert_ne!(after_first, read, "the first landing must move main");

        // Second writer prepared against the same head and must be refused.
        let err = land_branch(&conn, &root, "right", "main", read.as_deref(), "b").unwrap_err();
        assert!(
            err.to_string()
                .contains("moved while this was being prepared"),
            "got: {}",
            err
        );
        assert_eq!(
            crate::store::branch_head(&conn, "main").unwrap(),
            after_first,
            "a refused landing must not move the target"
        );

        // Re-reading and retrying succeeds.
        let fresh = crate::store::branch_head(&conn, "main").unwrap();
        land_branch(&conn, &root, "right", "main", fresh.as_deref(), "b").unwrap();
        let final_head = crate::store::branch_head(&conn, "main").unwrap().unwrap();
        let tree = crate::store::tree_at(&conn, &final_head).unwrap();
        let names: Vec<&str> = tree.iter().map(|(p, _)| p.as_str()).collect();
        assert!(names.contains(&"l.txt"), "left is missing from {:?}", names);
        assert!(
            names.contains(&"r.txt"),
            "right is missing from {:?}",
            names
        );

        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn committing_one_edit_reads_the_parent_table_once_whatever_the_tree_size() {
        // The gate step `write-flat` timed `changeset commit` at 200 and 2000 files and failed about
        // one run in three on 52 -> 184 ms, which is the host: the same probe measured 36 to 148 ms
        // for the *identical* size across runs (see A56). A commit that walked the tree per file would
        // show up as a statement count growing with the tree, and a count does not move when the
        // machine is busy.
        //
        // What the claim is: the cost of a write follows the change, not the tree. So the number of
        // statements a one-file commit runs must not depend on how many files the tree holds.
        fn count_commit(files: usize) -> usize {
            let d = std::env::temp_dir().join(format!(
                "gesta-write-flat-{}-{}",
                files,
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(d.join(".gesta")).unwrap();
            let mut conn = crate::store::open_db(&d).unwrap();
            crate::store::init_schema(&conn).unwrap();
            crate::store::migrate(&conn).unwrap();
            conn.execute(
                "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
                [],
            )
            .unwrap();

            for i in 0..files {
                std::fs::write(d.join(format!("f{i}.txt")), format!("file {i}\n")).unwrap();
            }
            let seed = crate::repo::create_changeset(&conn, &d, "seed", "b")
                .unwrap()
                .expect("a fresh tree has files to record");
            crate::repo::commit_one(&conn, &seed.id).unwrap();

            // One edit, then commit through the traced connection.
            std::fs::write(d.join("f0.txt"), "changed\n").unwrap();
            let cs = crate::repo::create_changeset(&conn, &d, "edit", "b")
                .unwrap()
                .expect("one changed file is a changeset");
            let id = cs.id.clone();
            let n = crate::store::statements_during_for_test(&mut conn, |c| {
                crate::repo::commit_one(c, &id).unwrap();
            });
            let _ = std::fs::remove_dir_all(&d);
            n
        }

        // The sizes the gate's `scale` step used, so the count is a drop-in for the timer it
        // replaced rather than a claim about a smaller tree.
        let small = count_commit(300);
        let large = count_commit(3000);
        assert_eq!(
            small, large,
            "committing one edit ran {small} statements over 300 files and {large} over 3000: the \
             write is reading the tree again"
        );
        // A ceiling, so the reader knows what correct looks like rather than only that the two agree.
        assert!(
            large <= 60,
            "a one-file commit took {large} statements, which is a per-file walk"
        );
    }
    #[test]
    fn committing_after_a_long_history_runs_the_same_statements() {
        // `long_history` timed commits at 3000 of them against 300 and failed about one run in three
        // on an idle container - the same shape as `write-flat` before it (A56). The claim is "the
        // cost of a commit stays flat as the history grows", which is a count: a commit that walked
        // the changeset table would run more SQL, and a count does not move when the machine is busy.
        //
        // The history is built first and then reopened, because the CLI does that on every command and
        // `migrate` was once the thing that grew: a store at 1000 commits paid 31 ms per open against
        // 6.7 ms at 100, which read as "the cost of a commit grows with the history" (see the comment
        // in `store::migrate`). So the count covers the open as well as the write.
        fn count_after(history: usize) -> (usize, usize) {
            let d = std::env::temp_dir().join(format!(
                "gesta-hist-flat-{}-{}",
                history,
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(d.join(".gesta")).unwrap();
            {
                let conn = crate::store::open_db(&d).unwrap();
                crate::store::init_schema(&conn).unwrap();
                // `migrate` is what stamps `user_version`, and the stamp is what lets a later open
                // skip the DDL body. A fixture that only calls `init_schema` leaves the database at
                // version 0, so every reopen pays the whole body - 46 statements at 300 changesets
                // against the 12 this store is supposed to cost once settled. The stamp belongs to
                // the setup, not to the measurement.
                crate::store::migrate(&conn).unwrap();
                conn.execute(
                    "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
                    [],
                )
                .unwrap();
                std::fs::write(d.join("f.txt"), "line\n").unwrap();
                for i in 0..history {
                    std::fs::write(d.join("f.txt"), format!("line {i}\n")).unwrap();
                    let cs = crate::repo::create_changeset(&conn, &d, &format!("h{i}"), "b")
                        .unwrap()
                        .expect("one changed file is a changeset");
                    crate::repo::commit_one(&conn, &cs.id).unwrap();
                }
            }

            // Reopened exactly as the CLI does, and the open is counted apart from the write.
            //
            // They are two different claims and mixing them made this measurement incoherent:
            // `migrate` runs a fixed pile of idempotent DDL only when `user_version` is behind, so a
            // store built by this build skips it and a store from the fixture's own first commit does
            // not. The first version of this test read 109 after 10 changesets and 105 after 300 -
            // *fewer* statements for *more* history, which is the shape of a one-off, not of a walk.
            let mut conn = crate::store::open_db(&d).unwrap();
            let opened = crate::store::statements_during_for_test(&mut conn, |c| {
                let _ = crate::store::migrate(c);
            });
            std::fs::write(d.join("f.txt"), "the measured edit\n").unwrap();
            let written = crate::store::statements_during_for_test(&mut conn, |c| {
                let cs = crate::repo::create_changeset(c, &d, "measured", "b")
                    .unwrap()
                    .expect("one changed file is a changeset");
                crate::repo::commit_one(c, &cs.id).unwrap();
            });
            let _ = std::fs::remove_dir_all(&d);
            (opened, written)
        }

        let (short_open, short_write) = count_after(10);
        let (long_open, long_write) = count_after(300);
        assert_eq!(
            short_write, long_write,
            "the write ran {short_write} statements after 10 changesets and {long_write} after 300: \
             it is reading the history"
        );
        // The open is the other half, and the one `store::migrate` was fixed for: a settled store
        // must not pay the DDL body. A ceiling rather than equality, because the first open of a
        // fresh file legitimately runs schema creation.
        assert!(
            long_open <= 12,
            "opening a store at 300 changesets ran {long_open} statements; the DDL body is running \
             on a store that is already at the current schema"
        );
        assert!(
            short_open <= 12,
            "opening a store at 10 changesets ran {short_open} statements"
        );
    }
    #[test]
    fn a_tree_entry_that_climbs_out_is_not_written_or_deleted() {
        // #275: `restore_at_changeset` joined the tree's path onto the root and wrote it, and the
        // delete loop did the same with `remove_file`. A tree entry is data from a pack, so `../../x`
        // and `/etc/passwd` both passed `root.join` and reached the filesystem. `materialise` and
        // `restore_worktree` already used `target_inside`; these two paths were the ones missed.
        let d = std::env::temp_dir().join(format!("gesta-climb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&d).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, ?1, NULL)",
            rusqlite::params![0i64],
        )
        .unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();

        std::fs::write(d.join("ok.txt"), b"fine").unwrap();
        let cs = crate::repo::create_changeset(&conn, &d, "one", "alice")
            .unwrap()
            .expect("a written file is something to snapshot");
        crate::repo::commit_one(&conn, &cs.id).unwrap();

        // Two hostile entries and one ordinary one, in the committed changeset.
        let payload = crate::store::put_object_bytes(&conn, b"escaped").unwrap();
        let outside_climb = d.parent().unwrap().join("escaped-climb.txt");
        let outside_abs = std::env::temp_dir().join("escaped-abs.txt");
        let _ = std::fs::remove_file(&outside_climb);
        let _ = std::fs::remove_file(&outside_abs);
        conn.execute(
            "INSERT OR REPLACE INTO changeset_files(changeset_id, path, old_hash, new_hash, mode)
             VALUES(?1, ?2, NULL, ?3, 33188)",
            rusqlite::params![cs.id, "../../escaped-climb.txt", payload],
        )
        .unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO changeset_files(changeset_id, path, old_hash, new_hash, mode)
             VALUES(?1, ?2, NULL, ?3, 33188)",
            rusqlite::params![cs.id, outside_abs.to_string_lossy(), payload],
        )
        .unwrap();

        // What the tree reader actually returns, printed so a test that never reaches the guard is
        // visible instead of passing for the wrong reason.
        let tree = crate::store::tree_at(&conn, &cs.id).unwrap();
        eprintln!(
            "TREE = {:?}",
            tree.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>()
        );
        assert!(
            tree.iter().any(|(p, _)| p.contains("escaped-climb")),
            "the fixture must put the hostile entry into the tree the restore reads, \
             otherwise this test proves nothing. tree = {:?}",
            tree.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>()
        );

        // The restore refuses, and nothing is written outside the repository.
        let e = crate::repo::restore_at_changeset(&conn, &d, &cs.id).unwrap_err();
        assert!(
            e.to_string().contains("not inside the repository"),
            "the refusal must name the rule, got: {e}"
        );
        assert!(
            !outside_climb.exists(),
            "a climbing entry must not be written: {}",
            outside_climb.display()
        );
        assert!(
            !outside_abs.exists(),
            "an absolute entry must not be written: {}",
            outside_abs.display()
        );

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_ordinary_tree_still_restores() {
        // The control: the guard must not refuse a tree whose paths are ordinary.
        let d = std::env::temp_dir().join(format!("gesta-restore-ok-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&d).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, ?1, NULL)",
            rusqlite::params![0i64],
        )
        .unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();

        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("sub/deep.txt"), b"deep").unwrap();
        let cs = crate::repo::create_changeset(&conn, &d, "one", "alice")
            .unwrap()
            .expect("a written file is something to snapshot");
        crate::repo::commit_one(&conn, &cs.id).unwrap();

        std::fs::remove_file(d.join("sub/deep.txt")).unwrap();
        let n = crate::repo::restore_at_changeset(&conn, &d, &cs.id)
            .expect("an ordinary tree must restore");
        assert!(n >= 1, "at least one file must be written, got {n}");
        assert_eq!(std::fs::read(d.join("sub/deep.txt")).unwrap(), b"deep");

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_merge_keeps_a_newly_added_empty_file() {
        // #315: a changeset that adds an empty file has `new_hash` = hash of "". `merge3` returns ""
        // and our side is absent, which the loop read as `""` too, so `result.text() != our_text` was
        // false: no `changeset_files` row was written, the file never appeared on the target, and the
        // merge reported success. The addition vanished with nothing said.
        let d = std::env::temp_dir().join(format!("gesta-merge-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&d).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, ?1, NULL)",
            params![0i64],
        )
        .unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO branches(name, head, created_at, from_branch) VALUES('side', NULL, ?1, 'main')",
            params![0i64],
        )
        .unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();

        // A base commit on main, so the branch has a parent.
        std::fs::write(d.join("base.txt"), b"base\n").unwrap();
        let cs = crate::repo::create_changeset(&conn, &d, "base", "alice")
            .unwrap()
            .expect("a written file is something to snapshot");
        crate::repo::commit_one(&conn, &cs.id).unwrap();

        // On `side`, add an empty file and commit it there.
        crate::store::set_state(&conn, "current_branch", "side").unwrap();
        conn.execute("UPDATE branches SET head = (SELECT head FROM branches WHERE name='main') WHERE name='side'", []).unwrap();
        std::fs::write(d.join("empty.txt"), b"").unwrap();
        let side_cs = crate::repo::create_changeset(&conn, &d, "add empty", "alice")
            .unwrap()
            .expect("an empty file is still a file to snapshot");
        crate::repo::commit_one(&conn, &side_cs.id).unwrap();

        // Back to main and merge. The file the branch added is on disk from the commit; main's tree
        // does not hold it, so `refuse_if_dirty` (#270) sees it as an uncommitted change that the move
        // would overwrite. Removing it first is what a person merging into a clean main would see.
        std::fs::remove_file(d.join("empty.txt")).unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();
        let out = crate::repo::merge_branch(&conn, &d, "side", "main", "alice")
            .expect("the merge itself must succeed");
        assert!(
            out.conflicts.is_empty(),
            "adding an empty file must not conflict: {:?}",
            out.conflicts
        );

        // The file is on the target, in the tree and on disk.
        let main_head = crate::store::branch_head(&conn, "main").unwrap().unwrap();
        let tree = crate::store::tree_at(&conn, &main_head).unwrap();
        assert!(
            tree.iter().any(|(p, _)| p == "empty.txt"),
            "the merged tree must hold the added empty file, got: {:?}",
            tree.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>()
        );
        assert!(
            d.join("empty.txt").exists(),
            "the added empty file must be on disk after the merge"
        );

        let _ = std::fs::remove_dir_all(&d);
    }
    #[test]
    fn a_file_the_user_removed_and_one_that_never_arrived_are_not_both_deleted() {
        // #342: `status` called both `D`. `D` means the user removed the file, and for a file a push
        // put on the branch the user never had it. Acting on that advice - `changeset create` then
        // `commit` - recorded a deletion of content they wanted, and after an unrelated push it
        // deleted the pushed file from the branch.
        //
        // The two are told apart by the tree the disk was last written from. `checkout_head` records
        // it, written only where files are put on disk: `materialise`, `restore_worktree`. A path in
        // the branch, missing from the disk and absent from that tree never arrived here.
        let d = std::env::temp_dir().join(format!("gesta-absent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&d).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, ?1, NULL)",
            params![0i64],
        )
        .unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();

        std::fs::write(d.join("kept.txt"), b"kept\n").unwrap();
        std::fs::write(d.join("removed.txt"), b"removed\n").unwrap();
        let cs = crate::repo::create_changeset(&conn, &d, "two files", "alice")
            .unwrap()
            .expect("two files are something to snapshot");
        crate::repo::commit_one(&conn, &cs.id).unwrap();

        // The checkout is what records which tree the disk describes.
        crate::repo::materialise(&conn, &d, "main").unwrap();

        // The user removes one of them.
        std::fs::remove_file(d.join("removed.txt")).unwrap();

        // A push then adds a path this disk never had, and the branch tree moves with it.
        let pushed = "cspushed0000000000000000";
        let blob = crate::store::put_object(&conn, "from-remote\n").unwrap();
        let head = crate::store::branch_head(&conn, "main").unwrap().unwrap();
        conn.execute(
            "INSERT INTO changesets(id, message, author, created_at, status, parent, branch, generation)
             VALUES(?1, 'pushed', 'them', ?2, 'committed', ?3, 'main', 2)",
            params![pushed, 0i64, head],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO branch_tree(branch, path, hash) VALUES('main', 'from-remote.txt', ?1)",
            params![blob],
        )
        .unwrap();
        conn.execute(
            "UPDATE branches SET head = ?1 WHERE name = 'main'",
            params![pushed],
        )
        .unwrap();

        let delta = crate::repo::diff_worktree(&conn, &d, "main").unwrap();
        assert_eq!(
            delta.deleted,
            vec!["removed.txt".to_string()],
            "the file the user removed is a deletion"
        );
        assert_eq!(
            delta.absent,
            vec!["from-remote.txt".to_string()],
            "the file the push added was never on this disk, so it is not a deletion"
        );

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn without_a_recorded_checkout_a_missing_file_is_still_called_deleted() {
        // The fallback half of #342: an older repository has no `checkout_head`, and there the
        // previous behaviour is the safe answer. Calling it "never arrived" would be a guess, and a
        // wrong one for the common case of a user who did remove the file.
        let d = std::env::temp_dir().join(format!("gesta-norec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&d).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, ?1, NULL)",
            params![0i64],
        )
        .unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();

        std::fs::write(d.join("gone.txt"), b"x\n").unwrap();
        let cs = crate::repo::create_changeset(&conn, &d, "one", "alice")
            .unwrap()
            .expect("one file is something to snapshot");
        crate::repo::commit_one(&conn, &cs.id).unwrap();
        std::fs::remove_file(d.join("gone.txt")).unwrap();

        let delta = crate::repo::diff_worktree(&conn, &d, "main").unwrap();
        assert_eq!(delta.deleted, vec!["gone.txt".to_string()]);
        assert!(
            delta.absent.is_empty(),
            "with no recorded checkout there is nothing to tell the two apart, so nothing is claimed"
        );

        let _ = std::fs::remove_dir_all(&d);
    }
}
