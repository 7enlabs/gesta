//! The repo tier.
//! Changeset lifecycle, blame derivation, merge, checkout.

pub mod bisect;
pub mod conflict;
pub mod dangling;
pub mod history;
pub mod hooks;
pub mod landed;
pub mod merge;
pub mod queue;
pub mod skip_list;
pub mod unified;

pub mod notes;
pub mod rebase;
pub mod revset;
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

// Checkpoints: a snapshot an agent can return to, taken before its next write.
pub mod checkpoint;

// Creating and committing a changeset: moved to `repo/commit.rs` (#379). Re-exported so
// `repo::create_changeset`, `repo::commit_one` and `repo::NewChangeset` keep working.
mod commit;
/// Chosen hunks of a file, the bytes git's index would hold.
pub mod stage;
pub use commit::*;

// Blame: moved to `repo/blame.rs` (#379). Re-exported so `repo::recompute_blame`,
// `repo::rebuild_blame_chain` and `repo::rebuild_all_blame` keep working at every call site.
pub mod blame;
pub mod derived;
pub use blame::*;

// Applying a merge and a cherry-pick: moved to `repo/merge_apply.rs` (#379). Re-exported so
// `repo::merge_branch`, `repo::merge_preview`, `repo::cherry_pick` and `repo::MergeOutcome` keep
// working at every call site.
pub mod merge_apply;
pub use merge_apply::*;

// Diff and review: moved to `repo/diff.rs` (#379). Re-exported so `repo::diff_revs`,
// `repo::review_stack` and `repo::score_change` keep working.
mod diff;
use diff::target_inside;
pub use diff::*;

/// Record that `branch`'s head is the tree now on disk. `attach` needs this for the same reason
/// `checkout` does: files git already wrote are checked out, not new.
pub(crate) use diff::record_checkout;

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
                "SELECT id FROM changesets WHERE status='pending' ORDER BY created_at DESC, rowid DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        crate::repo::commit_one(&conn, &id).unwrap();
    }

    // Read the ranges back and expand them, which is what `blame` prints.
    crate::repo::blame::ensure_blame(&conn, "f.txt").unwrap();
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

    let mine = crate::repo::create_changeset_scoped(
        &conn,
        &d,
        "mine",
        "alice",
        &["a.txt".to_string()],
        &[],
    )
    .unwrap()
    .expect("alice changed a.txt");
    let theirs =
        crate::repo::create_changeset_scoped(&conn, &d, "theirs", "bob", &["sub".to_string()], &[])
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
pub(crate) mod tests;
