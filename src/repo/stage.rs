//! Stage chosen hunks of a file, not the whole file.
//!
//! `changeset create --path <p>` records a file as it stands on disk, which is the wrong unit when one
//! edit in that file is finished and a second one is not. Naming hunks asks for the bytes git's index
//! holds: the committed file with those hunks replaced, while the checkout keeps every hunk, so the
//! hunks left out show up as still uncommitted on the next `diff` or `status`.

use super::*;
use crate::repo::merge::{diff_hunks, Hunk};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// The bytes a selected set of hunks produces, and the hash that names them.
pub struct Staged {
    pub hash: String,
    pub text: String,
}

/// Turn `--hunk` arguments into one set of numbers per path.
///
/// The path is everything before the last colon: a repository path may hold a colon on Unix and a hunk
/// number may not, so taking the last field is what keeps `notes:a.txt:2` meaning path `notes:a.txt`.
pub fn parse_specs(specs: &[String]) -> ZResult<BTreeMap<String, BTreeSet<usize>>> {
    let mut out: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    for spec in specs {
        let Some((path, number)) = spec.rsplit_once(':') else {
            return Err(bad(format!(
                "--hunk takes PATH:NUMBER and this has no number: {spec}"
            )));
        };
        let number: usize = number.parse().map_err(|_| {
            bad(format!(
                "--hunk takes PATH:NUMBER where NUMBER is the last field: {spec}"
            ))
        })?;
        if number == 0 {
            return Err(bad(format!("hunks are numbered from 1: {spec}")));
        }
        // The key has to be the repository path the walk reports, or the staged bytes are recorded
        // under a name the tree never holds.
        let path = path.trim_start_matches("./").trim_end_matches('/');
        if path.is_empty() {
            return Err(bad(format!(
                "--hunk needs a path before the number: {spec}"
            )));
        }
        out.entry(path.to_string()).or_default().insert(number);
    }
    Ok(out)
}

/// The committed bytes of each named path with the chosen hunks applied, ready to be recorded.
///
/// Every path is checked before anything is written, so a mistyped number fails the whole changeset
/// instead of half-recording it.
pub fn build(
    conn: &Connection,
    root: &Path,
    branch: &str,
    specs: &[String],
) -> ZResult<BTreeMap<String, Staged>> {
    let wanted = parse_specs(specs)?;
    let mut out = BTreeMap::new();
    if wanted.is_empty() {
        return Ok(out);
    }
    let committed = committed_tree(conn, branch)?;
    // One rules load for the whole set: the plan is per path, the rules are per repository.
    let rules = crate::support::attributes::Rules::load(root);
    for (path, numbers) in wanted {
        let old = match committed.get(&path) {
            Some(hash) => get_object(conn, hash)?,
            None => String::new(),
        };
        let body = match crate::store::walk::read_file(&root.join(&path)) {
            crate::store::walk::ReadOutcome::Text(t) => t,
            crate::store::walk::ReadOutcome::Binary => {
                return Err(bad(format!(
                    "cannot stage hunks of {}, it is not text",
                    path
                )));
            }
            crate::store::walk::ReadOutcome::Unreadable(why) => {
                return Err(bad(format!(
                    "cannot stage hunks of {path}, it does not read: {why}"
                )));
            }
        };
        // The object holds stored bytes, so the body from disk is put in the same form the scan
        // puts it in. Without this a CRLF checkout yields hunks against an LF object, and the
        // splice then drops a carriage return from every line it copies.
        let plan = crate::support::attributes::plan_for(&rules, &path);
        let new = match String::from_utf8(plan.stored(body.as_bytes())) {
            Ok(t) => t,
            Err(_) => {
                return Err(bad(format!(
                    "cannot stage hunks of {path}, it is not text once stored"
                )));
            }
        };
        let hunks = diff_hunks(&old, &new);
        if hunks.is_empty() {
            return Err(bad(format!(
                "{} has no changes, so it has no hunks to stage",
                path
            )));
        }
        if let Some(over) = numbers.iter().find(|n| **n > hunks.len()) {
            return Err(bad(format!(
                "{} has {} hunks and --hunk names {over}",
                path,
                hunks.len()
            )));
        }
        let text = splice(&old, &new, &hunks, &numbers);
        let hash = crate::store::hash_content(&text);
        out.insert(path, Staged { hash, text });
    }
    Ok(out)
}

/// The committed text with the chosen hunks replaced, byte for byte.
///
/// Splicing offsets rather than rebuilding from `lines()` is what keeps a missing final newline as it
/// was: the bytes outside a hunk are copied, never re-encoded.
pub fn splice(old: &str, new: &str, hunks: &[Hunk], chosen: &BTreeSet<usize>) -> String {
    let old_at = bounds(old, old.lines().count());
    let new_at = bounds(new, new.lines().count());
    let mut out = String::with_capacity(old.len());
    let mut cursor = 0usize;
    for (i, h) in hunks.iter().enumerate() {
        if !chosen.contains(&(i + 1)) {
            continue;
        }
        let start = old_at[h.old_start];
        let end = old_at[h.old_start + h.old_len];
        out.push_str(&old[cursor..start]);
        out.push_str(&new[new_at[h.new_start]..new_at[h.new_start + h.new_len]]);
        cursor = end;
    }
    out.push_str(&old[cursor..]);
    out
}

/// Byte offset of every line start, plus the end of the text.
fn bounds(text: &str, lines: usize) -> Vec<usize> {
    let mut at = vec![0usize];
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            at.push(i + 1);
        }
    }
    if at.len() < lines + 1 {
        // No final newline: the last line ends at the end of the text.
        at.push(text.len());
    }
    at.truncate(lines + 1);
    at
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::merge::diff_hunks;

    fn chosen(numbers: &[usize]) -> BTreeSet<usize> {
        numbers.iter().copied().collect()
    }

    #[test]
    fn splicing_one_of_two_hunks_leaves_the_other_edit_out() {
        let old = "one\ntwo\nthree\nfour\nfive\nsix\n";
        let new = "one\ntwo changed\nthree\nfour\nfive\nsix changed\n";
        let hunks = diff_hunks(old, new);
        assert_eq!(hunks.len(), 2);
        let first = splice(old, new, &hunks, &chosen(&[1]));
        assert_eq!(first, "one\ntwo changed\nthree\nfour\nfive\nsix\n");
        let second = splice(old, new, &hunks, &chosen(&[2]));
        assert_eq!(second, "one\ntwo\nthree\nfour\nfive\nsix changed\n");
        let both = splice(old, new, &hunks, &chosen(&[1, 2]));
        assert_eq!(both, new);
    }

    #[test]
    fn splicing_keeps_a_missing_final_newline_as_it_was() {
        let old = "a\nb\nc";
        let new = "a\nB\nc";
        let hunks = diff_hunks(old, new);
        assert_eq!(hunks.len(), 1);
        assert_eq!(splice(old, new, &hunks, &chosen(&[1])), "a\nB\nc");
    }

    #[test]
    fn staging_a_hunk_of_a_new_file_takes_only_that_hunk() {
        let old = "";
        let new = "first\nsecond\n";
        let hunks = diff_hunks(old, new);
        assert_eq!(hunks.len(), 1);
        assert_eq!(splice(old, new, &hunks, &chosen(&[1])), new);
    }

    #[test]
    fn a_spec_names_a_path_that_may_hold_a_colon() {
        let specs = parse_specs(&["notes:a.txt:2".to_string(), "b.txt:1".to_string()]).unwrap();
        assert_eq!(
            specs["notes:a.txt"].iter().copied().collect::<Vec<_>>(),
            vec![2]
        );
        assert_eq!(specs["b.txt"].iter().copied().collect::<Vec<_>>(), vec![1]);
        assert!(parse_specs(&["b.txt".to_string()]).is_err());
        assert!(parse_specs(&["b.txt:0".to_string()]).is_err());
        assert!(parse_specs(&[":2".to_string()]).is_err());
        // A leading `./` is the same path, and the key has to be the one the walk reports.
        let specs = parse_specs(&["./a.txt:3".to_string()]).unwrap();
        assert_eq!(specs["a.txt"].iter().copied().collect::<Vec<_>>(), vec![3]);
    }
}
