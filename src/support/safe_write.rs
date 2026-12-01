//! Write a committed file back to disk without following symlinks.
//!
//! `std::fs::write` follows symlinks: if the destination is a symlink to
//! `/etc/passwd`, the write lands outside the repository. This module opens
//! the destination with `O_NOFOLLOW` on Unix so a symlink target is refused
//! instead of overwritten, and refuses symlinked parents on all platforms.

use std::fs;
use std::io::Write;
use std::path::Path;

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

use crate::support::error::{Code, Error};

/// Write `content` to `root.join(rel)`, refusing to follow any symlink.
///
/// If the destination exists and is a symlink, the write is refused. If any
/// parent directory in the chain is a symlink that would let the write escape
/// `root`, the write is refused.
pub fn write_safe(root: &Path, rel: &str, content: &[u8]) -> crate::ZResult<usize> {
    // The path shape is checked before it is joined, because `root.join("../../x")` is a path outside
    // `root` and every check below this line is about symlinks. Measured on a store with a planted
    // row named `../../pwned.txt`: `gesta checkout ../../pwned.txt` answered "checked out
    // ../../pwned.txt (6 bytes)" and the file appeared at `/pwned.txt`, two levels above a repository
    // in `/tmp/sec4`. No component was a symlink, so every guard here was satisfied.
    //
    // A tree entry is data - it can come from a bundle, an import, or a hand-edited database - so this
    // is a boundary check, not a courtesy to the caller. One predicate, and it is the same one the
    // tree reader uses, so the two answers cannot disagree.
    if !crate::support::paths::is_repo_relative(rel) {
        return Err(Box::new(Error::new(
            Code::Usage,
            format!(
                "refusing to write {}: a file path must be relative and stay inside the repository. \
                 Refused: it is absolute, climbs out, or is malformed.",
                rel
            ),
        )));
    }
    let target = root.join(rel);

    if let Some(parent) = target.parent() {
        // Every component of the chain, not only the direct parent (#273).
        //
        // `O_NOFOLLOW` applies to the last component of the path it is given and nothing else, so a
        // write to `a/c/d.txt` still went through a symlink at `a`: the kernel resolved `a` -> `/etc`
        // while walking to `root/a/c`, and the `O_NOFOLLOW` on that final open was satisfied by an
        // ordinary `/etc/c`. The doc above promised "any parent directory in the chain"; only the
        // direct parent was ever opened.
        //
        // One pass over the components, from the repository root down, refusing at the first symlink.
        // A component that does not exist yet is not a link, so the walk stops there and
        // `create_dir_all` makes the rest. The check runs before the creation, because a symlink that
        // is already in place must be refused rather than have directories built through it.
        let mut so_far = root.to_path_buf();
        for part in rel.split('/') {
            if part.is_empty() || part == "." {
                continue;
            }
            so_far.push(part);
            // The final component is the file itself, which the open below handles; only the
            // directories leading to it are this loop's business.
            if so_far == target {
                break;
            }
            match fs::symlink_metadata(&so_far) {
                Ok(m) if m.file_type().is_symlink() => {
                    return Err(Box::new(Error::new(
                        Code::Usage,
                        format!(
                            "refusing to write {}: {} is a symlink, and a write through it would \
                             leave the repository",
                            target.display(),
                            so_far.display()
                        ),
                    )));
                }
                Ok(_) => {}
                // Missing is not a failure: the directory does not exist yet, and something that does
                // not exist cannot be a symlink. `create_dir_all` below makes it.
                Err(_) => break,
            }
        }
        // A path can be a file in one commit and a directory in another, and both are real history:
        // jquery has `build` as a file in its early tags and as a directory at HEAD, and one measured
        // repository had 710 paths that are both a file and a prefix of another. Writing
        // `build/build.js` then calls `create_dir_all("build")`, which fails with `File exists`
        // because `build` is a file - and the whole pull aborted with "File exists (os error 17)",
        // which names neither the path nor the reason.
        //
        // Clearing the way is what a checkout has to do: the file at that path is not in the target
        // tree, so its content is not being lost, and the repository still holds it at the changeset
        // that had it. Only a plain file is removed - a directory is left alone (the recursion will
        // handle it) and a symlink was refused above.
        if let Some(blocker) = first_file_where_a_directory_is_needed(root, rel) {
            match fs::symlink_metadata(&blocker) {
                Ok(m) if m.file_type().is_file() => {
                    fs::remove_file(&blocker).map_err(|e| {
                        Box::new(Error::new(
                            Code::Other,
                            format!(
                                "a file blocks the directory {}: could not remove {} ({})",
                                blocker.parent().unwrap_or(&blocker).display(),
                                blocker.display(),
                                e
                            ),
                        )) as Box<dyn std::error::Error>
                    })?;
                }
                _ => {}
            }
        }
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            // The direct parent is opened with `O_NOFOLLOW | O_DIRECTORY` as well, which closes the
            // other order: a symlink swapped in between the walk above and this open makes the open
            // fail instead of redirecting the write. Each check alone leaves a window.
            let mut opts = fs::OpenOptions::new();
            opts.read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY);
            opts.open(parent).map_err(|e| {
                Box::new(Error::new(
                    Code::Usage,
                    format!("cannot open parent directory {}: {}", parent.display(), e),
                )) as Box<dyn std::error::Error>
            })?;
        }
    }

    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);

    #[cfg(unix)]
    {
        // Reject hardlinks to files outside the repository: writing through any
        // link to a shared inode overwrites the other link's content too.
        if let Ok(meta) = fs::symlink_metadata(&target) {
            if meta.file_type().is_symlink() {
                return Err(Box::new(Error::new(
                    Code::Usage,
                    format!("{} is a symbolic link", target.display()),
                )));
            }
            if meta.nlink() > 1 {
                return Err(Box::new(Error::new(
                    Code::Usage,
                    format!("{} has multiple hard links", target.display()),
                )));
            }
        }
        opts.custom_flags(libc::O_NOFOLLOW);
    }

    let mut file = opts.open(&target).map_err(|e| {
        Box::new(Error::new(Code::Other, e.to_string())) as Box<dyn std::error::Error>
    })?;
    file.write_all(content)?;
    Ok(content.len())
}

/// The first path component of `rel` that exists as a plain file where a directory is needed.
///
/// Walking `build/build.js` against a tree where `build` is a file answers `build`. Returning the
/// path rather than a bool lets the caller name it in the error, which is what the bare
/// `File exists (os error 17)` did not do.
fn first_file_where_a_directory_is_needed(root: &Path, rel: &str) -> Option<std::path::PathBuf> {
    let mut so_far = root.to_path_buf();
    let parts: Vec<&str> = rel.split('/').collect();
    for part in parts.iter().take(parts.len().saturating_sub(1)) {
        if part.is_empty() || *part == "." {
            continue;
        }
        so_far.push(part);
        match fs::symlink_metadata(&so_far) {
            Ok(m) if m.file_type().is_file() => return Some(so_far),
            _ => {}
        }
    }
    None
}

// Both tests below are `#[cfg(unix)]`, and an empty module with a wildcard import is an unused import
// on Windows - an error under `-D warnings`, which the Windows build job runs. The module is gated the
// same way its tests are, so the file compiles on a platform where neither can run.
#[cfg(all(test, unix))]
mod tests {

    #[test]
    fn a_path_that_climbs_out_is_refused_before_it_is_joined() {
        // Measured before this check: a planted tree row named `../../pwned.txt` made
        // `gesta checkout ../../pwned.txt` answer "checked out ../../pwned.txt (6 bytes)" and create
        // the file at `/pwned.txt` - two levels above a repository in `/tmp/sec4`. Every guard in this
        // module is about symlinks, and no component of that path was one, so the write went through.
        //
        // The assertion is on the FILESYSTEM, not only on the error: a check that refuses with a
        // message but still writes would pass an error-only test.
        let root = std::env::temp_dir().join(format!("zf_sw_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let outside = root
            .parent()
            .unwrap()
            .join(format!("zf_sw_escaped_{}", std::process::id()));
        let _ = std::fs::remove_file(&outside);

        // The path that would land on the file above: one level up, then that name.
        let rel = format!("../{}", outside.file_name().unwrap().to_string_lossy());
        let err = write_safe(&root, &rel, b"pwned\n").unwrap_err().to_string();
        assert!(
            err.contains("must be relative") && err.contains("climbs out"),
            "the refusal must name the rule and the path: {err}"
        );
        assert!(
            !outside.exists(),
            "nothing may be written outside the repository: {}",
            outside.display()
        );

        // And the same path spelled with more climbs, which `root.join` also resolves outside.
        assert!(write_safe(&root, "../../pwned.txt", b"x").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn a_file_where_a_directory_is_needed_is_cleared_rather_than_failing_the_checkout() {
        // jquery has `build` as a file in its early tags and as a directory at HEAD; one measured
        // repository had 710 paths that are both a file and a prefix of another. Writing
        // `build/build.js` called `create_dir_all("build")`, which fails with `File exists` while
        // `build` is a file, and the whole pull aborted with a message naming neither the path nor
        // the reason.
        let root = std::env::temp_dir().join(format!("gesta-safe-fbd-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        // A file at `build`, then a write that needs `build` to be a directory.
        std::fs::write(root.join("build"), b"a file, not a directory").unwrap();
        write_safe(&root, "build/build.js", b"content").unwrap();
        let got = std::fs::read(root.join("build/build.js")).unwrap();
        assert_eq!(got, b"content", "the nested file was written");
        assert!(
            std::fs::metadata(root.join("build")).unwrap().is_dir(),
            "the blocker is a directory now"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_directory_where_a_file_is_being_written_is_not_silently_destroyed() {
        // The mirror of the case above: a path that is a directory while the tree names it a file.
        // Removing it would delete every file under it, so the write fails and says why.
        let root = std::env::temp_dir().join(format!("gesta-safe-dbf-{}", std::process::id()));
        std::fs::create_dir_all(root.join("thing/inner")).unwrap();
        std::fs::write(root.join("thing/inner/keep.txt"), b"user data").unwrap();
        let e = write_safe(&root, "thing", b"now a file")
            .unwrap_err()
            .to_string();
        assert!(
            std::fs::metadata(root.join("thing")).unwrap().is_dir(),
            "the directory is untouched: {e}"
        );
        assert!(
            root.join("thing/inner/keep.txt").exists(),
            "its contents survive"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    use super::*;

    #[test]
    #[cfg(unix)]
    fn a_mid_chain_symlink_is_refused_not_walked_through() {
        // #273: the doc promised "if any parent directory in the chain is a symlink ... the write is
        // refused", and the code opened only the DIRECT parent with O_NOFOLLOW. That flag applies to
        // the last component of the path it is given, so a link at `a` in `a/c/d.txt` was walked
        // normally: the kernel resolved `a` -> outside while getting to `root/a/c`.
        let root = std::env::temp_dir().join(format!("gesta-safe-mid-{}", std::process::id()));
        let outside = std::env::temp_dir().join(format!("gesta-safe-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        // `a` is a symlink pointing out of the repository.
        std::os::unix::fs::symlink(&outside, root.join("a")).unwrap();

        let err = write_safe(&root, "a/c/d.txt", b"escaped").expect_err(
            "a write whose parent chain leaves the repository through a symlink must be refused",
        );
        let msg = err.to_string();
        assert!(
            msg.contains("symlink"),
            "the refusal must name the symlink: {msg}"
        );
        assert!(
            !outside.join("c/d.txt").exists(),
            "nothing may be created outside the repository"
        );
        assert!(
            !outside.join("c").exists(),
            "no directory may be created outside the repository either"
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    #[cfg(unix)]
    fn an_ordinary_nested_path_still_writes() {
        // The control: the walk must not refuse a path that is simply nested.
        let root = std::env::temp_dir().join(format!("gesta-safe-ok-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let n = write_safe(&root, "a/b/c.txt", b"fine").expect("a nested path must be writable");
        assert_eq!(n, 4);
        assert_eq!(std::fs::read(root.join("a/b/c.txt")).unwrap(), b"fine");

        let _ = std::fs::remove_dir_all(&root);
    }
}
