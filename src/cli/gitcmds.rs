//! The git commands: import, export, push, pull.

use super::*;

/// Push this repository's branches to a git remote.
pub fn cmd_git_push(remote: &str, branch: Option<&str>) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let out = crate::cli::git_bridge::push_to_git_remote(&conn, branch, remote)?;
    println!("pushed {} commit(s) to {}", out.commits, remote);
    if !out.branches.is_empty() {
        println!("branches: {}", out.branches.join(", "));
    }
    Ok(())
}

/// Fetch from a git remote and import what arrived.
pub fn cmd_git_pull(remote: &str, prefix: Option<&str>, pulls: usize) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let got = crate::cli::git_bridge::pull_from_git_remote(&conn, remote, prefix, pulls)?;
    println!(
        "imported {} commit(s), {} already present",
        got.commits, got.skipped
    );
    if !got.branches.is_empty() {
        println!("branches: {}", got.branches.join(", "));
    }
    Ok(())
}

/// Read a git repository into this one.
pub fn cmd_git_import(path: &str, prefix: Option<&str>, pulls: usize) -> ZResult<()> {
    // The source is checked first. Opening the destination first meant a mistyped source path
    // reported "not a repository: / and no directory above it holds one", which names the directory
    // the tool was run from rather than the argument the person got wrong.
    let git_root = Path::new(path);
    crate::store::gitobj::Repo::open(git_root)?;
    let (_root, conn) = open_repo()?;
    let got = crate::cli::git_bridge::import_with_pulls(&conn, git_root, prefix, pulls)?;
    println!(
        "imported {} commit(s) as changesets, {} path change(s), {} already present",
        got.commits, got.files, got.skipped
    );
    if !got.branches.is_empty() {
        println!("branches: {}", got.branches.join(", "));
    }
    // Named apart from branches, because a pull ref is somebody's unmerged work and a reader should
    // see that it came in as one rather than as a branch of this repository's own.
    let pull_branches: Vec<&String> = got
        .branches
        .iter()
        .filter(|b| b.starts_with("pull/"))
        .collect();
    if !pull_branches.is_empty() {
        let names: Vec<&str> = pull_branches.iter().map(|s| s.as_str()).collect();
        println!("pull refs: {}", names.join(", "));
    }
    for line in &got.kept_branches {
        println!("kept: {line}");
    }
    // Named, because a tag that vanished used to be part of a report that said nothing about tags at
    // all, which reads as "there were none".
    if !got.tags.is_empty() {
        println!("tags: {}", got.tags.join(", "));
    }
    for line in &got.skipped_tags {
        println!("skipped tag: {line}");
    }
    Ok(())
}

/// Write this repository out as a git repository.
pub fn cmd_git_export(path: &str, branch: Option<&str>) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let out = crate::cli::git_bridge::export(&conn, Path::new(path), branch)?;
    println!("exported {} commit(s)", out.commits);
    if !out.branches.is_empty() {
        println!("branches: {}", out.branches.join(", "));
    }
    if !out.root.is_empty() {
        println!("head: {}", out.root);
    }
    // Tags are reported like branches, for the same reason (#206): an export that silently drops
    // them is indistinguishable from one that had none.
    if !out.tags.is_empty() {
        println!("tags: {}", out.tags.join(", "));
    }
    // A skipped tag is said out loud rather than failing the whole export (#330). By the time the tag
    // loop runs every branch is already written, so an error there reported total failure for a
    // partial success; naming the tag lets the reader see what was left out and why.
    if !out.skipped_tags.is_empty() {
        println!(
            "tags not written ({}): {}",
            out.skipped_tags.len(),
            out.skipped_tags.join(", ")
        );
        println!(
            "  these name changesets no exported branch reaches; export the branch that has them"
        );
    }
    Ok(())
}
