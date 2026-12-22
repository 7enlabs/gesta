//! The tree commands.

use super::*;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

/// `sparse set|list|clear`.
pub fn cmd_sparse(sub: crate::SparseCmd) -> ZResult<()> {
    match sub {
        crate::SparseCmd::List => {
            let (_root, conn) = open_repo()?;
            let scope = crate::store::sparse::SparseScope::load(&conn)?;
            if scope.is_empty() {
                println!("working set: everything (no sparse scope)");
            } else {
                println!("working set: {} pattern(s)", scope.patterns.len());
                for p in &scope.patterns {
                    println!("  {}", p);
                }
            }
            Ok(())
        }
        crate::SparseCmd::Set { patterns, prune } => {
            let (root, conn) = open_repo()?;
            let scope = crate::store::sparse::SparseScope {
                patterns: patterns.clone(),
            };
            if scope.is_empty() {
                return Err(bad("give at least one pattern, or use 'sparse clear'"));
            }
            scope.validate()?;
            let branch = current_branch(&conn)?;
            let (written, kept) =
                store::with_retry(|| scope.checkout_sparse(&conn, &root, &branch, prune))?;
            scope.save(&conn)?;
            ops::record(&conn, "sparse set", None, Some(&scope.patterns.join(",")))?;
            println!(
                "working set: {} pattern(s). {} file(s) written, {} left in the branch but not checked out.",
                scope.patterns.len(),
                written,
                kept
            );
            if prune {
                println!(
                    "Files outside the scope were deleted from disk; they are still on the branch."
                );
            } else {
                println!(
                    "Files outside the scope are not treated as deleted and were left on disk.\n\
                     Pass --prune to delete them and make the working tree actually small."
                );
            }
            Ok(())
        }
        crate::SparseCmd::Clear => {
            let (root, conn) = open_repo()?;
            crate::store::sparse::SparseScope::clear(&conn)?;
            ops::record(&conn, "sparse clear", None, None)?;
            let branch = current_branch(&conn)?;
            let n = repo::materialise(&conn, &root, &branch)?.0;
            println!("working set: everything. {} file(s) restored.", n);
            Ok(())
        }
    }
}

/// Show renames recorded by a changeset, so `changeset diff` can label them.
pub fn print_renames(conn: &rusqlite::Connection, id: &str) -> ZResult<()> {
    for r in history::detect_renames(conn, id, 0.5)? {
        println!(
            "  renamed {} -> {} ({:.0}% similar)",
            r.from,
            r.to,
            r.similarity * 100.0
        );
    }
    Ok(())
}

/// Replace the author on existing changesets.
///
/// The dry run exists because this is not a change to file content: a person asks for it after
/// discovering that an identity went somewhere it should not have, and wants to see the size of the
/// problem before agreeing to it.
pub fn cmd_anonymise(authors: &[String], to: &str, branch: &str, dry_run: bool) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    if dry_run {
        // The same query the rewrite uses, so the preview and the action cannot disagree.
        let mut stmt = conn
            .prepare("SELECT id, author FROM changesets WHERE branch = ?1 ORDER BY created_at")?;
        let rows: Vec<(String, String)> = stmt
            .query_map(rusqlite::params![branch], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let hit: Vec<&(String, String)> = rows
            .iter()
            .filter(|(_, a)| {
                if authors.is_empty() {
                    a.contains('@') || a.contains('<') || !a.is_empty()
                } else {
                    authors.iter().any(|m| m == a)
                }
            })
            .collect();
        if hit.is_empty() {
            println!("nothing on {} carries that author", branch);
            return Ok(());
        }
        println!("would rewrite {} changeset(s) on {}", hit.len(), branch);
        let mut seen: Vec<&str> = Vec::new();
        for (_, a) in &hit {
            if !seen.contains(&a.as_str()) {
                seen.push(a.as_str());
            }
        }
        for a in seen {
            println!("  {} -> {}", a, to);
        }
        return Ok(());
    }

    let report = crate::support::privacy::rewrite_authors(&conn, branch, authors, to)?;
    if report.rewritten == 0 {
        println!("nothing on {} carries that author", branch);
        return Ok(());
    }
    for a in &report.authors {
        println!("  {} -> {}", a, to);
    }
    println!("rewrote {} changeset(s) on {}", report.rewritten, branch);
    if report.dropped_signatures > 0 {
        // Saying this plainly matters: the changesets are no longer signed, and a reader who
        // assumes they still are would trust something that no longer holds.
        println!(
            "  {} signature(s) dropped, because each one covered the author it just lost",
            report.dropped_signatures
        );
    }
    Ok(())
}

pub fn cmd_status() -> ZResult<()> {
    let t_open = std::time::Instant::now();
    let (root, conn) = open_repo()?;
    let ms_open = t_open.elapsed().as_millis();
    if is_docker() && is_bind_mount(&root) {
        eprintln!(
            "warning: this repository sits on a Docker/WSL2 bind mount; SQLite I/O there can be \
             16x slower than native, and status pays it. Run gesta on the host filesystem for speed."
        );
    }
    let branch = current_branch(&conn)?;

    println!("On branch {}", branch);
    match branch_head(&conn, &branch)? {
        Some(h) => println!("HEAD: {}", h),
        None => println!("HEAD: (empty branch)"),
    }

    let total: i64 = conn.query_row("SELECT COUNT(*) FROM changesets", [], |r| r.get(0))?;
    let pending: i64 = conn.query_row(
        "SELECT COUNT(*) FROM changesets WHERE status = 'pending'",
        [],
        |r| r.get(0),
    )?;
    println!("changesets: {} total, {} pending", total, pending);

    // A pending changeset is a snapshot of an earlier moment. If the file it recorded has
    // changed since, or another writer produced a changeset against the same base, committing
    // it stores content that no longer describes what is on disk. Saying so is the difference
    // between a confusing history and an explainable one.
    if pending > 0 {
        let stale = pending_out_of_date(&conn, &root, total)?;
        if !stale.is_empty() {
            println!(
                "\nwarning: {} pending changeset(s) no longer match the working tree:",
                stale.len()
            );
            for (id, paths) in stale.iter().take(5) {
                println!("  {} ({})", &id[..id.len().min(14)], paths.join(", "));
            }
            if stale.len() > 5 {
                // Same rule as every other capped list here: the reader is told the rest exists and
                // where to see it, rather than being left with a count they cannot act on.
                println!(
                    "  ... and {} more (gesta changeset list shows every pending one)",
                    stale.len() - 5
                );
            }
            // `commit` refuses a stale changeset, so "commit them" would be an instruction that
            // fails. The two things that do work are named instead.
            println!(
                "commit refuses these: snapshot the tree again with `gesta changeset create`, \
                 or put the recorded bytes back on disk"
            );
        }
    }

    let ms_branch = t_open.elapsed().as_millis();
    let t_diff = std::time::Instant::now();
    let d = repo::diff_worktree(&conn, &root, &branch)?;
    let ms_diff = t_diff.elapsed().as_millis();

    if std::env::var_os("GESTA_PROFILE").is_some() {
        eprintln!(
            "[p] status: open {ms_open} ms, header {} ms, diff {ms_diff} ms",
            ms_branch - ms_open
        );
        eprintln!(
            "[p] hash_file calls {}",
            crate::store::HASH_FILE_CALLS.load(std::sync::atomic::Ordering::Relaxed)
        );
    }

    if d.added.is_empty() && d.modified.is_empty() && d.deleted.is_empty() && d.absent.is_empty() {
        println!("working tree clean ({} files tracked)", d.unchanged);
    } else {
        if !d.added.is_empty() {
            println!("\nnew files ({}):", d.added.len());
            for f in &d.added {
                println!("  A {}", crate::support::quote::path(f));
            }
        }
        if !d.modified.is_empty() {
            println!("\nmodified ({}):", d.modified.len());
            for f in &d.modified {
                println!("  M {}", crate::support::quote::path(f));
            }
        }
        if !d.deleted.is_empty() {
            println!("\ndeleted ({}):", d.deleted.len());
            for f in &d.deleted {
                println!("  D {}", crate::support::quote::path(f));
            }
        }
        // Not `D`: `D` means the user removed the file, and here the user never had it. A push put
        // it on the branch, or a restore replaced the history under a tree that never held it.
        // Calling it deleted made `brief` advise committing, which records a deletion of content
        // that was never theirs to delete (#342).
        if !d.absent.is_empty() {
            println!("\nnot checked out ({}):", d.absent.len());
            for f in &d.absent {
                println!("  - {}", crate::support::quote::path(f));
            }
            println!("  these are on the branch but were never written here; `gesta checkout .` brings them");
        }
    }

    let scope = crate::store::sparse::SparseScope::load(&conn)?;
    if !scope.is_empty() {
        println!(
            "\nsparse: {} pattern(s), files outside it are not treated as deleted",
            scope.patterns.len()
        );
        for p in &scope.patterns {
            println!("  {}", p);
        }
    }

    if d.cached + d.rehashed > 0 {
        println!(
            "\nscan: {} from the stat cache, {} re-hashed",
            d.cached, d.rehashed
        );
    }

    // Named, not silent. These directories are skipped for speed - measured at 23.8 ms per 10,000
    // files - and a tree with a populated `build/` would otherwise read as clean with no hint that
    // anything was passed over. `gesta clean --ignored` does not reach inside them either, and the
    // one thing a user cannot do about an invisible directory is decide.
    if !d.skipped_dirs.is_empty() {
        let mut names = d.skipped_dirs.clone();
        names.sort();
        names.dedup();
        println!(
            "\nskipped {} director{} by convention (not read at all): {}",
            names.len(),
            if names.len() == 1 { "y" } else { "ies" },
            names.join(", ")
        );
    }

    Ok(())
}

pub fn cmd_diff(changeset: Option<&str>, name_only: bool) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let branch = current_branch(&conn)?;

    match changeset {
        Some(cs) => {
            let diffs = repo::changeset_diff(&conn, cs)?;
            if diffs.is_empty() {
                println!("changeset {} changes no files", cs);
            }
            for (path, removed, added) in diffs {
                if name_only {
                    println!("{}", path);
                    continue;
                }
                println!("\n--- {}", path);
                for l in &removed {
                    println!("-{}", l);
                }
                for l in &added {
                    println!("+{}", l);
                }
            }
        }
        None => {
            // Only the files whose stat entry changed get read and hashed.
            // Scanning and reading every file made `diff` 16x slower than git on
            // a 2000 file repository, because one edited file still meant 2000
            // reads. diff_worktree is the same path `status` uses, so the two
            // commands cannot disagree about what changed either.
            let d = repo::diff_worktree(&conn, &root, &branch)?;
            let mut changed: Vec<String> = Vec::new();
            changed.extend(d.added.iter().cloned());
            changed.extend(d.modified.iter().cloned());
            changed.sort();

            let mut any = false;
            for rel in changed {
                let full = root.join(&rel);
                // A file that is not text is still a change. Skipping it here - before `any` was set -
                // made a tree whose only edits were binary print "no changes", while `status` listed
                // the same files as modified: the two commands disagreed about whether the tree was
                // clean, and `diff` is the one people trust before a commit.
                let content = match walk::read_text(&full) {
                    Some(text) => text,
                    None => {
                        any = true;
                        if name_only {
                            println!("{}", rel);
                        } else {
                            println!("\n--- {}", rel);
                            println!("binary files differ");
                        }
                        continue;
                    }
                };
                let old_hash = store::latest_hash(&conn, &rel, &branch)?;
                any = true;
                if name_only {
                    println!("{}", rel);
                    continue;
                }
                let old_text = match &old_hash {
                    Some(h) => get_object(&conn, h)?,
                    None => String::new(),
                };
                println!("\n--- {}", rel);
                // Hunks, numbered, because a number is what `stash save --hunk` takes. `line_diff`
                // reports every change in a file as one block, which is right for reading and
                // useless for selecting: two edits a hundred lines apart came out as one hunk and
                // there was no way to name either of them.
                let old_lines: Vec<&str> = old_text.lines().collect();
                let new_lines: Vec<&str> = content.lines().collect();
                let hunks = merge::diff_hunks(&old_text, &content);
                for (i, h) in hunks.iter().enumerate() {
                    println!("@{}({}) ", i + 1, rel);
                    for l in old_lines.iter().skip(h.old_start).take(h.old_len) {
                        println!("-{}", l);
                    }
                    for l in new_lines.iter().skip(h.new_start).take(h.new_len) {
                        println!("+{}", l);
                    }
                }
            }
            if !any {
                println!("no changes");
            }
        }
    }
    Ok(())
}

pub fn cmd_revert(id: &str, reason: Option<&str>, author: &str) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    // A revision is whatever `show` accepts: HEAD, a branch, a tag, a changeset id or its prefix.
    // `revert` looked the argument up as a raw id, so `gesta revert HEAD` answered "no such
    // changeset: HEAD" while `gesta show HEAD:file` worked, and the refusal in `show` itself says a
    // revision may be HEAD. Resolving here keeps `revert_changeset` on real ids and the CLI on the
    // spelling the other commands read.
    let target = store::resolve_rev(&conn, id)?.ok_or_else(|| {
        crate::support::error::Error::not_found(format!("no such changeset: {}", id))
    })?;
    let outcome =
        store::with_retry(|| history::revert_changeset(&conn, &root, &target, author, reason))?;
    let revert_id = outcome.id;
    ops::record(&conn, "revert", Some(&revert_id), Some(&target))?;
    println!("reverted {} as {}", target, revert_id);
    println!("\nThe revert is a normal changeset: `gesta log` shows both, and");
    println!("reverting the revert restores the change.");
    // Said after the good news, and without the word "failed": the revert is in the history and the
    // branch points at it. Only the disk disagrees, and the caller needs to know that before they
    // trust the working tree they are about to read.
    if let Some(problem) = outcome.materialise_error {
        println!();
        println!("but the working tree did not follow: {}", problem);
        println!(
            "the history is correct; `gesta checkout {}` writes the files again.",
            revert_id
        );
    }
    Ok(())
}

/// List the files a revision holds, the way `git ls-tree -r --name-only` does.
///
/// An agent that has just been handed a repository needs this before it can name a path:
/// without it the only way to discover the tree is to read every file the log mentions or to
/// guess. Printing one path per line is also what makes the output pipeable.
pub fn cmd_ls(rev: Option<&str>, prefix: Option<&str>, long: bool) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    ls_walk(&conn, rev, prefix, |path, hash| {
        if long {
            writeln!(out, "{} {}", &hash[..hash.len().min(12)], path)?;
        } else {
            writeln!(out, "{}", path)?;
        }
        Ok(())
    })?;
    out.flush()?;
    Ok(())
}

/// The same list as one JSON value, so a caller does not parse lines.
pub fn ls_json_value(
    conn: &rusqlite::Connection,
    rev: Option<&str>,
    prefix: Option<&str>,
) -> ZResult<crate::support::json::Json> {
    let mut files = Vec::new();
    ls_walk(conn, rev, prefix, |path, hash| {
        files.push(crate::support::json::Json::obj(vec![
            ("path", crate::support::json::Json::str(path.to_string())),
            ("hash", crate::support::json::Json::str(hash.to_string())),
        ]));
        Ok(())
    })?;
    let count = files.len() as i64;
    Ok(crate::support::json::Json::obj(vec![
        ("files", crate::support::json::Json::arr(files)),
        ("count", crate::support::json::Json::int(count)),
    ]))
}

/// Like [`ls_json_value`], with each file's recorded size.
///
/// The HTTP `/v1/tree` endpoint uses this so a lazy mount can report the size a reader asks for in
/// `getattr` without fetching the object first. Local `ls --json` keeps its published shape.
pub fn ls_json_sized_value(
    conn: &rusqlite::Connection,
    rev: Option<&str>,
    prefix: Option<&str>,
) -> ZResult<crate::support::json::Json> {
    let mut stmt = conn.prepare_cached("SELECT size FROM objects WHERE hash = ?1")?;
    let mut files = Vec::new();
    ls_walk(conn, rev, prefix, |path, hash| {
        let size: i64 = stmt
            .query_row(rusqlite::params![hash], |r| r.get(0))
            .optional()?
            .unwrap_or(0)
            .max(0);
        files.push(crate::support::json::Json::obj(vec![
            ("path", crate::support::json::Json::str(path.to_string())),
            ("hash", crate::support::json::Json::str(hash.to_string())),
            ("size", crate::support::json::Json::int(size)),
        ]));
        Ok(())
    })?;
    let count = files.len() as i64;
    Ok(crate::support::json::Json::obj(vec![
        ("files", crate::support::json::Json::arr(files)),
        ("count", crate::support::json::Json::int(count)),
    ]))
}

/// The same list as one JSON object, so a caller does not parse lines.
pub fn cmd_ls_json(rev: Option<&str>, prefix: Option<&str>) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let value = ls_json_value(&conn, rev, prefix)?;
    emit(value);
    Ok(())
}

/// Walk a revision's tree and its submodules in path order, handing each entry to `sink`.
///
/// One walk, three shapes of answer: a line per path, a JSON array, a JSON array with sizes. The
/// tree arrives sorted from the store and the submodule list is sorted here, so the two are
/// merge-joined and no entry is copied into an intermediate vector. On 100,000 files that copy was
/// 100,000 allocations of a path string the caller printed and dropped.
fn ls_walk<F>(
    conn: &rusqlite::Connection,
    rev: Option<&str>,
    prefix: Option<&str>,
    mut sink: F,
) -> ZResult<()>
where
    F: FnMut(&str, &str) -> ZResult<()>,
{
    let (head, branch) = match rev {
        Some(r) => (
            crate::store::resolve_rev(conn, r)?.ok_or_else(|| {
                crate::support::error::Error::not_found(format!(
                    "no such revision: {}. A revision may be HEAD, a branch, a tag, a changeset id, or an unambiguous prefix of one.",
                    r
                ))
            })?,
            None,
        ),
        None => {
            let branch = current_branch(conn)?;
            let head = crate::store::branch_head(conn, &branch)?.ok_or_else(|| {
                Box::new(crate::support::error::Error::new(
                    crate::support::error::Code::NotFound,
                    format!("branch {} has no changesets yet", branch),
                )) as Box<dyn std::error::Error>
            })?;
            (head, Some(branch))
        }
    };
    // A branch head has its tree prebuilt; walking the whole changeset chain to answer `ls` cost
    // 104 ms on 100k files against 2 ms from the tree. Any revision that names a branch head gets
    // the same fast path, not only the default branch.
    let branch = match branch {
        Some(b) => Some(b),
        None => conn
            .query_row(
                "SELECT name FROM branches WHERE head = ?1 LIMIT 1",
                rusqlite::params![&head],
                |r| r.get::<_, String>(0),
            )
            .ok(),
    };
    // A gitlink is a tree entry in git, but this store keeps it in `subrepos` rather than in the
    // object tree. `ls` is the command a reader uses to discover paths, so a submodule must appear
    // there; its hash is the pinned changeset, the same value `git ls-tree` prints for mode 160000.
    let mut subs = crate::repo::subrepo::visible_at(conn, &head)?;
    subs.sort_by(|a, b| a.0.cmp(&b.0));
    let prefix = prefix.map(crate::normalise);
    let under = prefix
        .as_ref()
        .map(|p| format!("{}/", p.trim_end_matches('/')));
    let keep = |path: &str| match (&prefix, &under) {
        (Some(p), Some(u)) => path == p.as_str() || path.starts_with(u.as_str()),
        _ => true,
    };
    let mut next_sub = 0usize;
    match branch {
        Some(b) => {
            let view = crate::repo::committed_tree_view(conn, &b)?;
            for i in 0..view.len() {
                let path = view.path(i);
                while next_sub < subs.len() && subs[next_sub].0.as_str() < path {
                    if keep(&subs[next_sub].0) {
                        sink(&subs[next_sub].0, &subs[next_sub].1)?;
                    }
                    next_sub += 1;
                }
                // A path in both the tree and the submodule list is the tree's: the same rule the
                // sorted-vector version applied when it skipped the duplicate.
                if next_sub < subs.len() && subs[next_sub].0 == path {
                    next_sub += 1;
                }
                if keep(path) {
                    sink(path, view.hash(i))?;
                }
            }
        }
        None => {
            for (path, hash) in crate::store::tree_at(conn, &head)? {
                while next_sub < subs.len() && subs[next_sub].0.as_str() < path.as_str() {
                    if keep(&subs[next_sub].0) {
                        sink(&subs[next_sub].0, &subs[next_sub].1)?;
                    }
                    next_sub += 1;
                }
                if next_sub < subs.len() && subs[next_sub].0 == path {
                    next_sub += 1;
                }
                if keep(&path) {
                    sink(&path, &hash)?;
                }
            }
        }
    }
    while next_sub < subs.len() {
        if keep(&subs[next_sub].0) {
            sink(&subs[next_sub].0, &subs[next_sub].1)?;
        }
        next_sub += 1;
    }
    Ok(())
}

pub fn cmd_show(spec: &str, json: bool) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    // `show <changeset>` is what a git user types, and it answered "cs... was read as a file, and no
    // file by that name is at main" - a true sentence about a question nobody asked. A changeset id
    // is not a path, so it is answered as a changeset: the same document `changeset diff <id>` prints.
    //
    // Measured: `gesta show cs21b7b2485b2b` on a real id returned 3 with that message, and the only
    // way to see the change was to know `changeset diff` exists.
    if !spec.contains(':') && spec.starts_with("cs") {
        let known = conn
            .query_row(
                "SELECT 1 FROM changesets WHERE id = ?1",
                rusqlite::params![spec],
                |_| Ok(()),
            )
            .is_ok();
        if known {
            return if json {
                crate::cli::cmd_changeset_diff_json(spec)
            } else {
                crate::cli::cmd_changeset_diff(spec)
            };
        }
    }
    let (rev, path, named_path) = match spec.split_once(':') {
        Some((r, p)) => (r.to_string(), normalise(p), true),
        None => (current_branch(&conn)?, normalise(spec), false),
    };
    // `show v2` with no path: a version label belongs to a file, so this is a question with no answer
    // rather than a name that does not exist. Checked against `spec`, because without a colon the
    // revision is the current branch and `spec` is the path.
    if !named_path {
        if let Some(rest) = spec.strip_prefix('v') {
            if rest.parse::<i64>().is_ok() {
                return Err(crate::support::error::Error::new(
                    crate::support::error::Code::Usage,
                    format!(
                        "{} is a per-file version, so it needs a path: `gesta show {}:<file>`",
                        spec, spec
                    ),
                )
                .into());
            }
        }
    }
    // A `vN` label names a version of one file. Here the file is named too, so it resolves; the
    // ambiguous form is refused by `resolve_rev` with the paths it could mean.
    let cs = match store::resolve_version_for_path(&conn, &rev, &path)? {
        Some(id) => id,
        None => match store::resolve_rev(&conn, &rev) {
            Ok(Some(id)) => id,
            // The resolver already refuses an ambiguous `vN` with the paths it could mean. Anything
            // else is a name that matches nothing, and the message says which forms exist.
            Err(e) => return Err(e),
            Ok(None) => {
                // Three different questions land here and each needs its own sentence.
                //
                // With a colon the reader named a revision and it does not resolve, so the message
                // is about the revision. Without a colon the name was read as a path against the
                // current branch, so the message is about the file - and a repository with no
                // changesets has no tree to look in, which is a third case again. Naming the wrong
                // one sends the reader to look at the thing that was never in question.
                let branch = current_branch(&conn)?;
                let empty = crate::store::branch_head(&conn, &branch)?.is_none();
                let hint = if named_path {
                    format!(
                        "no such branch, tag or changeset: {}. A revision may be HEAD, a branch, a tag, a changeset id, or an unambiguous prefix of one",
                        rev
                    )
                } else if empty {
                    format!(
                        "branch {} has no changesets yet, so there is nothing to show; make one with `gesta changeset create` and `gesta changeset commit`",
                        branch
                    )
                } else {
                    format!(
                        "{} was read as a file, and no file by that name is at {}; to read a path from another revision, write `gesta show <revision>:{}`",
                        rev, branch, rev
                    )
                };
                return Err(crate::support::error::Error::not_found(hint).into());
            }
        },
    };
    // Computed before the closure because it is a fallible query and `ok_or_else` cannot carry `?`.
    let was_deleted = crate::store::last_deletion(&conn, &path)?;
    let hash = hash_at_point(&conn, &path, &cs)?.ok_or_else(|| {
        // "Does not exist" is true of two different histories: a path that was never in the tree, and
        // a path that was there and then deleted. The store records the difference - a delete writes a
        // row with `new_hash IS NULL` - and a reader who deleted a file last week reads the first
        // sentence as "you typed it wrong".
        //
        // Measured: after a commit that dropped `a.txt`, `gesta show main:a.txt` answered
        // "a.txt does not exist at main" with no hint that the file had been tracked.
        let message = if let Some((which, when)) = was_deleted.clone() {
            let at = crate::support::clock::format_short(when);
            format!(
                "{} is not at {}, because it was deleted there. The last delete is in {} ({})",
                path, rev, which, at
            )
        } else if named_path {
            // Without a colon, the name the reader typed went in as a path against the current branch.
            // Saying so here is what separates "this file is not in the tree" from "this branch does
            // not exist", which the bare `does not exist at main` leaves the reader to guess between.
            format!("{} does not exist at {}", path, rev)
        } else {
            // A hint that contains `<file>` is a template, and a reader who pastes it gets a shell
            // redirect. Both forms are spelled out instead, with the name they actually typed.
            format!(
                "{} was read as a file, and no file by that name is at {}; to read a path from another revision, write `gesta show <revision>:{}`",
                path, rev, path
            )
        };
        crate::support::error::Error::new(crate::support::error::Code::PathNotFound, message)
    })?;
    // Bytes, not text. `show` on a binary file failed with a message about UTF-8 because it went
    // through the text reader, and a large binary is exactly the file somebody shows.
    let bytes = crate::store::get_object_bytes(&conn, &hash)?;
    if json {
        // `--json` printed the file's bytes and called it JSON, so a caller piping into a parser got
        // the file's contents where an object should be and had no way to tell. A body that is not
        // UTF-8 cannot be a JSON string at all.
        let text = std::str::from_utf8(&bytes).ok();
        let mut fields = vec![
            ("path", crate::support::json::Json::str(path.clone())),
            ("rev", crate::support::json::Json::str(rev.clone())),
            ("changeset", crate::support::json::Json::str(cs.clone())),
            ("hash", crate::support::json::Json::str(hash.clone())),
            ("size", crate::support::json::Json::int(bytes.len() as i64)),
            ("binary", crate::support::json::Json::Bool(text.is_none())),
        ];
        match text {
            Some(t) => fields.push(("content", crate::support::json::Json::str(t))),
            None => fields.push((
                "content_base64",
                crate::support::json::Json::str(crate::transport::remote::enc_base64(&bytes)),
            )),
        }
        emit_object(fields);
        return Ok(());
    }
    use std::io::Write;
    std::io::stdout().write_all(&bytes)?;
    Ok(())
}

pub fn cmd_checkout(file: Option<&str>, changeset: Option<&str>) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    // `checkout` writes the branch out, so the whole-tree form is what the command means and it
    // cannot lose uncommitted work - the branch already holds every file it writes. A named file
    // stays available for the narrower question.
    if let Some(cs) = changeset {
        // An explicit changeset means: restore that changeset's tree, regardless of whether a
        // file was also given. The old code ignored `changeset` when no file was provided, so
        // `gesta checkout --changeset cs123` silently restored the branch head instead of cs123.
        let written = repo::restore_at_changeset(&conn, &root, cs)?;
        println!("restored {} file(s) from changeset {}", written, cs);
        return Ok(());
    }
    let file = file.unwrap_or(".");
    if file == "." {
        let branch = current_branch(&conn)?;
        let (written, removed) = repo::restore_worktree(&conn, &root, &branch)?;
        println!(
            "restored {} file(s), removed {} stale file(s)",
            written, removed
        );
        return Ok(());
    }
    let rel = normalise(file);
    let bytes = repo::checkout_file(&conn, &root, &rel, changeset)?;
    println!("checked out {} ({} bytes)", rel, bytes);
    Ok(())
}

/// Replace this repository with a backup.
///
/// The destination is the repository this command is run inside, and the old store is kept as
/// `<db>.before-restore` until the new one has opened, so a failure puts it back.
pub fn cmd_restore_repo(file: &str, yes: bool) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let path = std::path::PathBuf::from(file);

    // A sealed backup is unsealed to a private temporary file first (#340).
    //
    // `backup` now writes a sealed container, so this command reads one. It used to open the named
    // file directly as SQLite, which was correct only while backups were plain - and a sealed file
    // handed to SQLite is "file is not a database", which is the message a person sees while trying to
    // recover from a backup they cannot read.
    //
    // The detection is the magic, not a flag: a file that starts with `gesta-backup-v1` is sealed and
    // needs a passphrase, and an older plain backup still restores without one.
    let named = path.clone();
    let raw = std::fs::read(&path)?;
    let sealed = raw.starts_with(crate::support::backup_remote::MAGIC.as_bytes());
    let mut temp_guard = None;
    let path = if sealed {
        let pass = match crate::cli::secret_not_in_argv(
            None,
            "GESTA_BACKUP_PASSPHRASE",
            "backup passphrase: ",
            false,
        ) {
            Ok(p) => p,
            Err(e) => {
                return Err(Box::new(crate::support::error::Error::new(
                    crate::support::error::Code::Usage,
                    format!("this backup is sealed, so restoring it needs its passphrase: {e}"),
                )));
            }
        };
        let plain = crate::support::backup_remote::unseal(&raw, &pass)?;
        let temp = std::env::temp_dir().join(format!(
            "gesta-restore-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let cleanup = RestoreTempFile { path: temp.clone() };
        crate::support::private_file::write_private(&temp, &plain)?;
        temp_guard = Some(cleanup);
        temp
    } else {
        path.clone()
    };
    let c = crate::support::backup::verify(&path)?;
    let here = crate::support::backup::contents(&conn)?;

    if !yes {
        // A restore replaces the store. Asking is the difference between recovering from a backup
        // and destroying a repository because the wrong file was named.
        return Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::Usage,
            format!(
                "this replaces {} change(s) here with {} from {}. Pass --yes to do it",
                here.changesets,
                c.changesets,
                named.display()
            ),
        )));
    }

    drop(conn);

    // Say what an earlier restore left behind, before this one adds to it (#294).
    //
    // A restore renames the live store to `before-restore-<pid>-<nanos>` and installs the backup. If
    // the process died in between, that file is the only copy of what the repository held - and the
    // old code deleted a fixed `before-restore` path at the start of every run, so the next restore
    // destroyed it. The name is unique now, so nothing removes it, and a file nobody is told about is
    // its own failure: this names it and says what it is.
    let leftovers = crate::support::backup::stale_asides(&root);
    if !leftovers.is_empty() {
        println!(
            "warning: {} store copy(ies) left by an earlier restore that did not finish:",
            leftovers.len()
        );
        for p in &leftovers {
            println!("  {}", p.display());
        }
        println!(
            "  that file is the repository as it was before that restore; copy it to .gesta/gesta.db \
             to go back to it, or delete it once you are sure the current store is what you want"
        );
    }

    let restored = crate::support::backup::restore(&root, &path)?;
    drop(temp_guard);
    println!(
        "restored {} change(s), {} object(s), {} branch(es), {} tag(s) from {}",
        restored.changesets,
        restored.objects,
        restored.branches,
        restored.tags,
        named.display()
    );
    Ok(())
}

pub fn cmd_restore(file: Option<&str>) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    // No argument stays an error here, unlike `checkout`: this command throws away work that was
    // never committed, and a default that discards the whole tree would fire on a typo. The
    // refusal names the form instead of leaving the reader to find it in `--help`.
    let file = file.ok_or_else(|| {
        bad("restore needs a file, or `.` for the whole working tree: `gesta restore .` discards every uncommitted change".to_string())
    })?;
    let branch = current_branch(&conn)?;
    if file == "." {
        let (written, removed) = repo::restore_worktree(&conn, &root, &branch)?;
        println!(
            "restored {} file(s), removed {} stale file(s)",
            written, removed
        );
        return Ok(());
    }
    let rel = normalise(file);
    let bytes = repo::checkout_file(&conn, &root, &rel, None)?;
    println!("restored {} from branch {} ({} bytes)", rel, branch, bytes);
    Ok(())
}

/// Files the repository does not track, and a delete when asked for one.
///
/// The list comes from `diff_worktree`, the same call `status` makes. Counting them again here would
/// be a second definition of "untracked" that drifts from the first, and the first is the one the
/// user reads before deciding to run this.
/// Split the untracked list into what may be deleted and what a convention directory hid.
///
/// `clean --ignored --force` deleted a hand-written `build/Makefile` in a test: the walk steps into
/// `build/`, `target/`, `dist/` and friends, and with every ignore rule dropped those files looked
/// exactly like build output. Git deletes only what an ignore rule names; a directory it never looked
/// inside is not a verdict on the files there, and a file somebody wrote is not recoverable.
///
/// A convention directory is kept unless the caller named a path inside it, which is the one signal
/// that they meant these particular files.
fn split_convention_dirs(paths: Vec<String>, asked: &str) -> (Vec<String>, Vec<String>) {
    paths.into_iter().partition(|p| {
        let hidden = crate::store::walk::CONVENTION_DIRS
            .iter()
            .any(|d| p.starts_with(&format!("{}/", d)) || p.contains(&format!("/{}/", d)));
        !hidden || (!asked.is_empty() && p.starts_with(asked))
    })
}

pub fn cmd_clean(ignored: bool, force: bool, path: Option<&str>) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let branch = current_branch(&conn)?;
    let doomed: Vec<String> = if ignored {
        // `diff_worktree` applied the ignore rules, so asking it cannot see what those rules hid.
        // This scan drops every rule EXCEPT the one that hides the repository itself: `clean -x`
        // removes build output and dependencies, and deleting `.gesta/` would delete the repository
        // the command is running inside. Git keeps `.git` for the same reason.
        let only_repo_dir = crate::store::walk::IgnoreRules::new(vec!["/.gesta/".to_string()]);
        let attrs = crate::support::attributes::Rules::load(&root);
        let scanned =
            crate::store::cache::scan_with_cache_opts(&conn, &root, &only_repo_dir, &attrs, true)?;
        let committed = repo::committed_tree(&conn, &branch)?;
        scanned
            .files
            .into_iter()
            .filter(|f| !committed.contains_key(&f.rel))
            .map(|f| f.rel)
            .collect()
    } else {
        repo::diff_worktree(&conn, &root, &branch)?.added
    };
    let (mut doomed, kept_back) = if ignored {
        let asked = path.map(normalise).unwrap_or_default();
        split_convention_dirs(doomed, &asked)
    } else {
        (doomed, Vec::new())
    };

    // A path argument narrows the list rather than replacing it: `clean src/` means the untracked
    // files under `src/`, not every file under `src/`.
    if let Some(only) = path {
        let prefix = normalise(only);
        let prefix = prefix.trim_end_matches('/').to_string();
        doomed.retain(|p| p == &prefix || p.starts_with(&(prefix.clone() + "/")));
    }
    doomed.sort();

    if !kept_back.is_empty() {
        println!(
            "kept {} file(s) inside a convention directory ({}): name the path to clean them",
            kept_back.len(),
            crate::store::walk::CONVENTION_DIRS.join(", ")
        );
    }

    if doomed.is_empty() {
        println!(
            "nothing to clean: the working tree has no {} files",
            if ignored {
                "untracked or ignored"
            } else {
                "untracked"
            }
        );
        return Ok(());
    }

    if !force {
        println!(
            "would remove {} file(s); nothing was deleted. Re-run with --force:",
            doomed.len()
        );
        for f in &doomed {
            println!("  {}", f);
        }
        return Ok(());
    }

    let mut removed = 0usize;
    let mut bytes_freed: u64 = 0;
    let mut refused: Vec<(String, String)> = Vec::new();
    for rel in &doomed {
        // Same guard `restore_worktree` writes files through: an entry may not climb out of the
        // repository. A tree entry that says `../../etc/passwd` is a path, not a file to delete.
        if !crate::support::paths::is_repo_relative(rel) {
            refused.push((rel.clone(), "outside the repository".to_string()));
            continue;
        }
        let full = root.join(rel);
        let meta = match std::fs::symlink_metadata(&full) {
            Ok(m) => m,
            Err(e) => {
                refused.push((rel.clone(), e.to_string()));
                continue;
            }
        };
        // `symlink_metadata`, so a link is deleted rather than followed: removing through it would
        // delete the target, which is the file this command promised not to touch.
        if meta.is_dir() {
            refused.push((rel.clone(), "a directory".to_string()));
            continue;
        }
        bytes_freed += meta.len();
        match std::fs::remove_file(&full) {
            Ok(()) => removed += 1,
            Err(e) => refused.push((rel.clone(), e.to_string())),
        }
    }

    // Directories a removal emptied are noise, not data. Only parents of what was removed, so a
    // directory that was already empty and untracked is left for a person to decide about.
    for rel in &doomed {
        let mut dir = std::path::Path::new(rel).parent();
        while let Some(d) = dir {
            let full = root.join(d);
            if !crate::support::paths::is_repo_relative(&d.to_string_lossy()) {
                break;
            }
            if std::fs::remove_dir(&full).is_err() {
                break;
            }
            dir = d.parent();
        }
    }

    println!("removed {} file(s), {} byte(s) freed", removed, bytes_freed);
    if !refused.is_empty() {
        println!("left {} path(s) alone:", refused.len());
        for (p, why) in &refused {
            println!("  {} ({})", p, why);
        }
    }
    Ok(())
}

/// The same list and the same deletions as `cmd_clean`, as one document.
///
/// `deleted` is what was actually removed and `would_delete` is what a dry run found. Both are
/// present in every run so a caller can read one shape instead of branching on `force`.
pub fn cmd_clean_json(ignored: bool, force: bool, path: Option<&str>) -> YResultAlias {
    let (root, conn) = open_repo()?;
    let branch = current_branch(&conn)?;
    let doomed: Vec<String> = if ignored {
        let only_repo_dir = crate::store::walk::IgnoreRules::new(vec!["/.gesta/".to_string()]);
        let attrs = crate::support::attributes::Rules::load(&root);
        let scanned =
            crate::store::cache::scan_with_cache_opts(&conn, &root, &only_repo_dir, &attrs, true)?;
        let committed = repo::committed_tree(&conn, &branch)?;
        scanned
            .files
            .into_iter()
            .filter(|f| !committed.contains_key(&f.rel))
            .map(|f| f.rel)
            .collect()
    } else {
        repo::diff_worktree(&conn, &root, &branch)?.added
    };
    let (mut doomed, kept_back) = if ignored {
        let asked = path.map(normalise).unwrap_or_default();
        split_convention_dirs(doomed, &asked)
    } else {
        (doomed, Vec::new())
    };
    if let Some(only) = path {
        let prefix = normalise(only);
        let prefix = prefix.trim_end_matches('/').to_string();
        doomed.retain(|p| p == &prefix || p.starts_with(&(prefix.clone() + "/")));
    }
    doomed.sort();

    let mut deleted: Vec<String> = Vec::new();
    // A file kept back because a convention directory hid it is refused for a reason worth naming, so
    // it joins the same list as a path that could not be deleted. Seeding here rather than emitting a
    // second key: two keys with one name in a JSON object means the last one wins and the first is
    // silently dropped, which is how this looked correct while answering nothing.
    let mut refused: Vec<(String, String)> = kept_back
        .into_iter()
        .map(|p| {
            (
                p,
                "a convention directory; name the path to clean it".to_string(),
            )
        })
        .collect();
    let mut bytes_freed: u64 = 0;
    if force {
        for rel in &doomed {
            if !crate::support::paths::is_repo_relative(rel) {
                refused.push((rel.clone(), "outside the repository".to_string()));
                continue;
            }
            let full = root.join(rel);
            match std::fs::symlink_metadata(&full) {
                Ok(meta) if !meta.is_dir() => {
                    bytes_freed += meta.len();
                    match std::fs::remove_file(&full) {
                        Ok(()) => deleted.push(rel.clone()),
                        Err(e) => refused.push((rel.clone(), e.to_string())),
                    }
                }
                Ok(_) => refused.push((rel.clone(), "a directory".to_string())),
                Err(e) => refused.push((rel.clone(), e.to_string())),
            }
        }
        for rel in &doomed {
            let mut dir = std::path::Path::new(rel).parent();
            while let Some(d) = dir {
                if std::fs::remove_dir(root.join(d)).is_err() {
                    break;
                }
                dir = d.parent();
            }
        }
    }

    emit(crate::support::json::Json::obj(vec![
        ("dry_run", crate::support::json::Json::Bool(!force)),
        (
            "would_delete",
            crate::support::json::Json::arr(
                doomed
                    .iter()
                    .cloned()
                    .map(crate::support::json::Json::str)
                    .collect(),
            ),
        ),
        (
            "deleted",
            crate::support::json::Json::arr(
                deleted
                    .iter()
                    .cloned()
                    .map(crate::support::json::Json::str)
                    .collect(),
            ),
        ),
        (
            "bytes_freed",
            crate::support::json::Json::int(bytes_freed as i64),
        ),
        (
            "refused",
            crate::support::json::Json::arr(
                refused
                    .into_iter()
                    .map(|(p, why)| {
                        crate::support::json::Json::obj(vec![
                            ("path", crate::support::json::Json::str(p)),
                            ("why", crate::support::json::Json::str(why)),
                        ])
                    })
                    .collect(),
            ),
        ),
    ]));
    Ok(())
}

pub fn cmd_status_json() -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let branch = current_branch(&conn)?;
    let head = branch_head(&conn, &branch)?;
    let d = repo::diff_worktree(&conn, &root, &branch)?;

    let pending: Vec<Json> = {
        let mut stmt = conn.prepare(
            "SELECT id, message, author, created_at FROM changesets
             WHERE status='pending' ORDER BY created_at, rowid",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Json::obj(vec![
                ("id", Json::str(r.get::<_, String>(0)?)),
                ("message", Json::str(r.get::<_, String>(1)?)),
                ("author", Json::str(r.get::<_, String>(2)?)),
                ("created_at", Json::int(r.get::<_, i64>(3)?)),
            ]))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    // stale pending check - same as text output
    let total: i64 = conn.query_row("SELECT COUNT(*) FROM changesets", [], |r| r.get(0))?;
    let stale = if !pending.is_empty() {
        pending_out_of_date(&conn, &root, total)?
    } else {
        Vec::new()
    };
    let stale_json: Vec<Json> = stale
        .into_iter()
        .map(|(id, paths)| {
            Json::obj(vec![
                ("id", Json::str(id)),
                (
                    "paths",
                    Json::arr(paths.into_iter().map(Json::str).collect()),
                ),
            ])
        })
        .collect();

    emit(Json::obj(vec![
        ("branch", Json::str(branch)),
        ("head", head.map(Json::str).unwrap_or(Json::Null)),
        ("pending_changesets", Json::arr(pending)),
        ("stale_pending", Json::arr(stale_json)),
        (
            "added",
            Json::arr(d.added.into_iter().map(Json::str).collect()),
        ),
        (
            "modified",
            Json::arr(d.modified.into_iter().map(Json::str).collect()),
        ),
        (
            "deleted",
            Json::arr(d.deleted.into_iter().map(Json::str).collect()),
        ),
        ("unchanged", Json::int(d.unchanged as i64)),
    ]));
    Ok(())
}

pub fn changeset_diff_json_value(conn: &Connection, id: &str, name_only: bool) -> ZResult<Json> {
    let files = repo::changeset_diff(conn, id)?;
    let renames = history::detect_renames(conn, id, 0.5)?;
    if name_only {
        return Ok(Json::obj(vec![
            ("changeset", Json::str(id)),
            (
                "files",
                Json::arr(files.into_iter().map(|(p, _, _)| Json::str(p)).collect()),
            ),
        ]));
    }
    Ok(Json::obj(vec![
        ("changeset", Json::str(id)),
        (
            "files",
            Json::arr(
                files
                    .into_iter()
                    .map(|(path, removed, added)| {
                        Json::obj(vec![
                            ("path", Json::str(path)),
                            (
                                "removed",
                                Json::arr(removed.into_iter().map(Json::str).collect()),
                            ),
                            (
                                "added",
                                Json::arr(added.into_iter().map(Json::str).collect()),
                            ),
                        ])
                    })
                    .collect(),
            ),
        ),
        (
            "renames",
            Json::arr(
                renames
                    .into_iter()
                    .map(|r| {
                        Json::obj(vec![
                            ("from", Json::str(r.from)),
                            ("to", Json::str(r.to)),
                            ("similarity", Json::Float(r.similarity)),
                        ])
                    })
                    .collect(),
            ),
        ),
    ]))
}

pub fn worktree_diff_json_value(conn: &Connection, root: &Path, branch: &str) -> ZResult<Json> {
    let d = repo::diff_worktree(conn, root, branch)?;
    Ok(Json::obj(vec![
        ("branch", Json::str(branch)),
        (
            "added",
            Json::arr(d.added.into_iter().map(Json::str).collect()),
        ),
        (
            "modified",
            Json::arr(d.modified.into_iter().map(Json::str).collect()),
        ),
        (
            "deleted",
            Json::arr(d.deleted.into_iter().map(Json::str).collect()),
        ),
        ("unchanged", Json::int(d.unchanged as i64)),
    ]))
}

pub fn cmd_diff_json(changeset: Option<&str>, name_only: bool) -> YResultAlias {
    let (root, conn) = open_repo()?;
    match changeset {
        Some(id) => emit(changeset_diff_json_value(&conn, id, name_only)?),
        None => {
            let branch = current_branch(&conn)?;
            emit(worktree_diff_json_value(&conn, &root, &branch)?);
        }
    }
    Ok(())
}

/// `gesta diff --from A --to B`: compare two revisions.
/// What "before" means when a caller names only what "after" is.
///
/// `diff --to main` reads as "what is in main that differs", and the answer a caller wants is what
/// changed since its parent. Treating the missing side as the empty tree answers a different
/// question, and the caller discovers the difference by counting files. A first changeset has no
/// parent, so the empty tree is the right answer there and is returned.
fn resolve_from(
    conn: &rusqlite::Connection,
    from: Option<&str>,
    to: Option<&str>,
) -> ZResult<Option<String>> {
    // An explicit empty string means the empty tree, which is how a caller asks for everything in
    // a revision. Without it the earlier behaviour had no way to be requested at all, and removing
    // a capability to fix a default is not a fix.
    if let Some(f) = from {
        return Ok(if f.is_empty() {
            None
        } else {
            Some(f.to_string())
        });
    }
    let to = match to {
        Some(t) => t,
        // Neither side named: comparing nothing with nothing, which has no parent to resolve.
        None => return Ok(None),
    };
    match crate::repo::parent_of(conn, to)? {
        Some(parent) => Ok(Some(parent)),
        // A first changeset has no parent. The empty tree is then the honest answer, and the
        // function returns None rather than inventing a revision that does not exist.
        None => Ok(None),
    }
}

pub fn cmd_diff_range(from: Option<&str>, to: Option<&str>, name_only: bool) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let from = resolve_from(&conn, from, to)?;
    let diffs = crate::repo::diff_revs(&conn, from.as_deref(), to)?;
    if diffs.is_empty() {
        println!(
            "no difference between {} and {}",
            from.as_deref().unwrap_or("an empty tree"),
            to.unwrap_or("an empty tree")
        );
        return Ok(());
    }
    for (path, removed, added) in diffs {
        if name_only {
            println!("{}", path);
            continue;
        }
        println!("\n--- {}", path);
        for l in &removed {
            println!("-{}", l);
        }
        for l in &added {
            println!("+{}", l);
        }
    }
    Ok(())
}

/// The same as `cmd_diff_range` with `--json`.
pub fn diff_range_json_value(
    conn: &Connection,
    from: Option<&str>,
    to: Option<&str>,
    name_only: bool,
) -> ZResult<Json> {
    let from = resolve_from(conn, from, to)?;
    let diffs = crate::repo::diff_revs(conn, from.as_deref(), to)?;
    let files: Vec<Json> = diffs
        .into_iter()
        .map(|(path, removed, added)| {
            if name_only {
                return Json::str(path);
            }
            Json::obj(vec![
                ("path", Json::str(path)),
                (
                    "removed",
                    Json::arr(removed.into_iter().map(Json::str).collect()),
                ),
                (
                    "added",
                    Json::arr(added.into_iter().map(Json::str).collect()),
                ),
            ])
        })
        .collect();
    Ok(Json::obj(vec![
        ("from", from.map(Json::str).unwrap_or(Json::Null)),
        ("to", Json::str(to.unwrap_or("an empty tree"))),
        ("files", Json::arr(files)),
    ]))
}

pub fn cmd_diff_range_json(from: Option<&str>, to: Option<&str>, name_only: bool) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    emit(diff_range_json_value(&conn, from, to, name_only)?);
    Ok(())
}

struct RestoreTempFile {
    path: std::path::PathBuf,
}

impl Drop for RestoreTempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Detect if running inside Docker (or a container that behaves like Docker).
/// Checks for /.dockerenv or "docker" in /proc/1/cgroup.
fn is_docker() -> bool {
    std::path::Path::new("/.dockerenv").exists()
        || std::fs::read_to_string("/proc/1/cgroup")
            .ok()
            .map(|c| c.lines().any(|l| l.contains("docker")))
            .unwrap_or(false)
}

/// Detect if `root` is on a bind mount by comparing its device number with
/// its parent's. If they differ, the directory is a mount point (likely a
/// Docker/WSL2 bind mount).
#[cfg(unix)]
fn is_bind_mount(root: &Path) -> bool {
    let parent = match root.parent() {
        Some(p) => p,
        None => return false,
    };
    let root_meta = match root.symlink_metadata() {
        Ok(m) => m,
        Err(_) => return false,
    };
    let parent_meta = match parent.symlink_metadata() {
        Ok(m) => m,
        Err(_) => return false,
    };
    root_meta.dev() != parent_meta.dev()
}

#[cfg(not(unix))]
fn is_bind_mount(_root: &Path) -> bool {
    false
}

#[cfg(test)]
mod restore_temp_tests {
    use super::*;

    #[test]
    fn unsealed_restore_temp_is_removed_on_every_exit_path() {
        let dir = crate::support::scratch::scratch("gesta-restore-temp-drop").unwrap();
        let path = dir.join("plain.db");
        std::fs::write(&path, b"private plaintext").unwrap();
        {
            let _cleanup = RestoreTempFile { path: path.clone() };
            assert!(path.exists());
        }
        assert!(!path.exists(), "unsealed backup temp file survived return");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
