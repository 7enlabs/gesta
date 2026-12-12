//! Adopting a repository git already holds, in place.
//!
//! Every other way into gesta copies the history across: `init`, then `git import`, then a
//! `checkout` that rewrites every file over the ones git already left on disk. That is a
//! migration, and a 100,000 file history pays for it once per machine. `attach` is the other door:
//! the store is built beside `.git` from the history git holds, the working tree is not touched,
//! and every commit gesta makes afterwards is written back into `.git`, so `git log`, `git diff`
//! and anything else reading refs keep working.
//!
//! What `attach` deliberately does not do is own the branch: git remains the place refs are first
//! written, and gesta's store is the one that keeps the reasoning, the session and the checkpoints.

use super::*;

/// Marker inside `.gesta` naming the git directory this repository writes back to.
pub const MARKER: &str = "attached";

/// Whether this repository was attached to git, and if so the directory `Repo::open` wants.
///
/// A marker that names a directory which has since been deleted is reported rather than treated as
/// "not attached": silently committing into the store while the `.git` it promised to update is
/// gone is how a person loses the history they thought was in git.
pub fn attached_root(root: &std::path::Path) -> ZResult<Option<std::path::PathBuf>> {
    let marker = repo_dir(root).join(MARKER);
    match fs::read_to_string(&marker) {
        Ok(text) => {
            let git = root.join(text.trim());
            if !git.exists() {
                return Err(bad(format!(
                    "this repository is attached to {}, which is gone. Restore it, or delete {} to detach",
                    git.display(),
                    marker.display()
                )));
            }
            Ok(Some(root.to_path_buf()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Box::new(e)),
    }
}

/// Keep `.gesta` out of git's view without editing a tracked `.gitignore`.
///
/// `.git/info/exclude` is per checkout and unpublished, which is the right home for a tool's own
/// directory: writing to `.gitignore` would show up as a change the person did not make and would
/// travel to everyone who clones.
fn keep_store_out_of_git(root: &std::path::Path) -> ZResult<()> {
    let repo = crate::store::gitobj::Repo::open(root)?;
    let info = repo.git_dir.join("info");
    fs::create_dir_all(&info)?;
    let exclude = info.join("exclude");
    let current = fs::read_to_string(&exclude).unwrap_or_default();
    if current.lines().any(|l| l.trim() == ".gesta/") {
        return Ok(());
    }
    let mut next = current;
    if !next.is_empty() && !next.ends_with('\n') {
        next.push('\n');
    }
    next.push_str(".gesta/\n");
    fs::write(&exclude, next)?;
    Ok(())
}

/// `gesta attach [path]`: index a git repository where it stands.
///
/// Running it twice is not an error: a second run picks up commits git made since the first, which
/// is what a person does after pulling with git instead of gesta.
pub fn cmd_attach(path: &str) -> ZResult<()> {
    let dir = fs::canonicalize(path)
        .map_err(|e| bad(format!("no such directory: {path} ({e})")))?;
    let zf = repo_dir(&dir);
    let fresh = !zf.join("gesta.db").is_file();
    if fresh {
        if !dir.join(".git").exists() {
            return Err(bad(format!(
                "not a git repository: {} has no .git. Use `gesta init` for a directory git does not track",
                dir.display()
            )));
        }
        // A worktree's `.git` is a file naming a directory elsewhere; `Repo::open` resolves that,
        // so this check is only about failure happening before the store is created.
        crate::store::gitobj::Repo::open(&dir)?;
        create_store(&dir, false)?;
    }
    let conn = open_db(&dir)?;
    keep_store_out_of_git(&dir)?;
    let got = crate::cli::git_bridge::import_with_pulls(&conn, &dir, None, 0)?;
    fs::write(zf.join(MARKER), ".git\n")?;
    let branch = crate::store::current_branch(&conn)?;
    if crate::store::branch_head(&conn, &branch)?.is_some() {
        // The files are already on disk exactly as git left them. Recording the imported head as
        // the tree this disk was written from is what makes `status` answer "clean" instead of
        // listing every tracked file as deleted.
        crate::repo::record_checkout(&conn, &branch)?;
    }
    println!("attached {} to {}", dir.display(), zf.display());
    println!(
        "{} commit(s), {} branch(es), {} file(s), {} already present",
        got.commits,
        got.branches.len(),
        got.files,
        got.skipped
    );
    println!("branch: {branch}");
    // A second `attach` is also how a repository heals: a write-back that failed (a permission, a
    // disk) left the store ahead of git, and this writes the differences back rather than asking a
    // person to export the whole history again.
    let written = crate::cli::git_bridge::write_back(&conn, &dir)?;
    if written.commits > 0 {
        println!("{} changeset(s) written back to .git", written.commits);
    }
    println!("commits made here are written back to .git");
    Ok(())
}
