//! A client for a Git server.
//!
//! `forge` speaks to a gesta server: it fetches `/v1/bundle`, a format this project defines. That is
//! enough to sync two gesta stores and no help at all against a repository that only speaks Git, which
//! is every repository an enterprise already has. `forge pull https://github.com/owner/repo` answers
//! 404, because the route it asks for is ours and not theirs.
//!
//! What a Git server answers instead is a pack: `GET /info/refs?service=git-upload-pack` for the refs
//! and capabilities, then `POST /git-upload-pack` with a `want` list for the objects. The rest of the
//! work already exists in this codebase. `gitserver` frames response pkt-lines to serve a push,
//! `gitserver` unpacks a received pack by calling `git unpack-objects` into a scratch repository, and
//! `git_bridge::import` turns a scratch repository into changesets. This module is the half that was
//! missing: the conversation a client has to have before any of that can start.
//!
//! It uses git the binary for one step, unpacking, the way the push path already does. A pack reader
//! that did it in Rust would be a second implementation of a format git defines and we would have to
//! keep both correct; the decision to shell out is already recorded at `gitserver`'s unpack call.

use std::io::Write;
use std::path::Path;

/// What the server said it has.
#[derive(Debug, Clone, Default)]
pub struct Refs {
    /// `(name, sha)`, in the order the server sent them. `refs/heads/main` and friends.
    pub refs: Vec<(String, String)>,
    /// The capabilities the first ref line carried, split on spaces.
    pub caps: Vec<String>,
    /// The branch `HEAD` points at, from the `symref=HEAD:refs/heads/main` capability.
    pub head_branch: Option<String>,
}

impl Refs {
    /// The sha a branch name resolves to, accepting the short name or the full ref.
    pub fn sha_of(&self, branch: &str) -> Option<&str> {
        let full = if branch.starts_with("refs/") {
            branch.to_string()
        } else if branch.starts_with("pull/") {
            format!("refs/pull/{}/head", &branch[5..])
        } else {
            format!("refs/heads/{branch}")
        };
        self.refs
            .iter()
            .find(|(n, _)| n == &full)
            .map(|(_, s)| s.as_str())
    }

    /// Pull-ref names (`refs/pull/<n>/head` -> `pull/<n>`) with their shas, for GitHub/GitLab-style remotes.
    pub fn pull_refs(&self) -> Vec<(String, String)> {
        self.refs
            .iter()
            .filter_map(|(name, sha)| {
                name.strip_prefix("refs/pull/").and_then(|rest| {
                    rest.strip_suffix("/head").map(|n| (format!("pull/{n}"), sha.clone()))
                })
            })
            .collect()
    }

    /// The branch `HEAD` advertises, falling back to whichever branch exists.
    pub fn default_branch(&self) -> Option<String> {
        if let Some(b) = &self.head_branch {
            if let Some(name) = b.strip_prefix("refs/heads/") {
                return Some(name.to_string());
            }
        }
        self.refs
            .iter()
            .find_map(|(n, _)| n.strip_prefix("refs/heads/").map(|s| s.to_string()))
    }

    /// Whether the server accepts a `want` for one sha plus the capabilities we ask for.
    ///
    /// `side-band-64k` matters: a pack larger than one pkt-line has to be split, and a server that
    /// agreed to side-band sends the split bytes with a channel byte in front. Without the agreement
    /// the same bytes arrive raw, and a reader that assumed sides would read a pack header as a
    /// length. `ofs-delta` lets the server send an object as a delta against one earlier in the same
    /// pack with an offset instead of a sha, which is smaller and which `git unpack-objects` handles.
    pub fn supports(&self, cap: &str) -> bool {
        self.caps
            .iter()
            .any(|c| c == cap || c.split('=').next() == Some(cap))
    }
}

/// Frame one pkt-line: a four byte hex length that counts itself, then the payload.
///
/// The length includes the header. Getting that wrong makes a request that looks right and is
/// rejected as a protocol error with no offset in the message.
fn pkt(payload: &[u8]) -> Vec<u8> {
    let mut out = format!("{:04x}", payload.len() + 4).into_bytes();
    out.extend_from_slice(payload);
    out
}

/// The `# service=git-upload-pack\n` banner a server sends before its refs, and a flush.
///
/// A v0 server sends it; a v1 server sends the same. v2 sends a capability advertisement instead and
/// is refused rather than half-parsed, because a v2 conversation has a different shape and reading it
/// as v0 would report "no refs" for a repository that has them.
fn skip_service_banner(raw: &[u8]) -> &[u8] {
    if raw.len() >= 4 {
        if let Ok(n) = usize::from_str_radix(String::from_utf8_lossy(&raw[..4]).as_ref(), 16) {
            if n >= 4 && n <= raw.len() {
                let payload = &raw[4..n];
                if payload.starts_with(b"# service=git-upload-pack") {
                    // The banner, then a flush, then the refs.
                    let mut at = n;
                    if raw.len() >= at + 4 && &raw[at..at + 4] == b"0000" {
                        at += 4;
                    }
                    return &raw[at..];
                }
            }
        }
    }
    raw
}

/// Parse `GET /info/refs?service=git-upload-pack`.
pub fn parse_refs(raw: &[u8]) -> super::super::ZResult<Refs> {
    let body = skip_service_banner(raw);
    let mut out = Refs::default();
    let mut at = 0usize;
    let mut first = true;
    while at + 4 <= body.len() {
        let header = match std::str::from_utf8(&body[at..at + 4]) {
            Ok(h) => h,
            Err(_) => break,
        };
        let n = match usize::from_str_radix(header, 16) {
            Ok(n) => n,
            // 0001-0003 are protocol v2's delimiters and never appear in a v0 advertisement.
            Err(_) => break,
        };
        if n == 0 {
            // Flush. The advertisement is over.
            break;
        }
        if n < 4 || at + n > body.len() {
            break;
        }
        let payload = &body[at + 4..at + n];
        at += n;
        let line = String::from_utf8_lossy(payload);
        let line = line.trim_end_matches('\n');
        let (ref_part, caps) = match line.split_once('\0') {
            Some((r, c)) => (r, Some(c)),
            None => (line, None),
        };
        if let Some(c) = caps {
            if first {
                out.caps = c.split(' ').map(|s| s.to_string()).collect();
                for cap in &out.caps {
                    if let Some(rest) = cap.strip_prefix("symref=HEAD:") {
                        out.head_branch = Some(rest.to_string());
                    }
                }
            }
        }
        first = false;
        let mut parts = ref_part.splitn(2, ' ');
        if let (Some(sha), Some(name)) = (parts.next(), parts.next()) {
            if sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit()) {
                out.refs.push((name.to_string(), sha.to_string()));
            }
        }
    }
    if out.refs.is_empty() && out.caps.is_empty() {
        return Err(super::super::bad(
            "the server sent no refs. If it only speaks protocol v2 this client cannot read it yet; \
             if the repository is private, the token was missing"
                .to_string(),
        ));
    }
    Ok(out)
}

/// Pull the pack out of a `git-upload-pack` response.
///
/// With `side-band-64k` every pkt-line carries a channel byte: 1 is pack data, 2 is progress meant
/// for a human, 3 is an error. Without it the pack follows the `NAK` line raw. Both shapes appear in
/// the wild depending on what was negotiated, so both are read rather than assuming the one we asked
/// for - a server may decline a capability and still answer.
pub fn parse_pack_response(raw: &[u8], sideband: bool) -> super::super::ZResult<Vec<u8>> {
    let mut pack = Vec::new();
    let mut at = 0usize;
    let mut saw_any_pkt = false;
    while at + 4 <= raw.len() {
        let header = match std::str::from_utf8(&raw[at..at + 4]) {
            Ok(h) => h,
            Err(_) => break,
        };
        let n = match usize::from_str_radix(header, 16) {
            Ok(n) => n,
            Err(_) => break,
        };
        if n == 0 {
            at += 4;
            continue;
        }
        if n < 4 || at + n > raw.len() {
            break;
        }
        saw_any_pkt = true;
        let payload = &raw[at + 4..at + n];
        at += n;
        // `NAK`/`ACK` may precede the pack on the raw shape; they are not pack bytes.
        if payload.starts_with(b"PACK") {
            pack.extend_from_slice(payload);
            continue;
        }
        if payload.starts_with(b"NAK") || payload.starts_with(b"ACK") {
            continue;
        }
        match payload.first() {
            Some(1) => pack.extend_from_slice(&payload[1..]),
            Some(2) => {}
            Some(3) => {
                return Err(super::super::bad(format!(
                    "the server refused the fetch: {}",
                    String::from_utf8_lossy(&payload[1..]).trim()
                )))
            }
            _ => {
                // No channel byte: this is a raw pack that arrived after a flush.
                if !sideband {
                    pack.extend_from_slice(payload);
                }
            }
        }
    }
    if pack.is_empty() {
        return Err(super::super::bad(format!(
            "the server answered {} bytes but none of them was a pack{}",
            raw.len(),
            if saw_any_pkt {
                ": the response framed as pkt-lines but carried no pack data"
            } else {
                ""
            }
        )));
    }
    if &pack[..4] != b"PACK" {
        return Err(super::super::bad(
            "the fetched pack does not start with PACK".to_string(),
        ));
    }
    Ok(pack)
}

/// Unpack a received pack into loose objects under `scratch`, and point one branch at `head`.
///
/// The same two step the push path takes: `git unpack-objects` because the importer reads loose
/// objects and not a pack, then a ref write because `import` reads `refs/heads` and a pack carries no
/// refs.
/// Write one `refs/heads/<branch>` into a scratch repository.
///
/// Split out of `unpack_into` because a batched fetch unpacks several packs into ONE scratch and
/// writes the refs once at the end. Writing the ref inside the unpack meant the ref followed whichever
/// pack arrived last, which for a multi-request fetch is an arbitrary choice.
pub fn write_ref(scratch: &Path, branch: &str, head: &str) -> super::super::ZResult<()> {
    let refs = scratch.join("refs").join("heads");
    std::fs::create_dir_all(&refs)?;
    std::fs::write(refs.join(branch), format!("{head}\n"))?;
    Ok(())
}

/// Unpack one or more packs into a single scratch repository, initialising it once.
///
/// A pack is self-contained, so several can be unpacked into the same object store: `unpack-objects`
/// skips an object it already holds. That is what makes a batched fetch possible at all - the server
/// will not honour a hundred `want` lines in one conversation, so the refs have to arrive in several
/// requests, and every response is a complete pack of its own.
pub fn unpack_packs_into(scratch: &Path, packs: &[Vec<u8>]) -> super::super::ZResult<()> {
    // `git` is an undeclared dependency of every git-transport fetch: the pack is unpacked by
    // `git unpack-objects`, not by this program. Measured with a stand-in ssh whose remote HAS git
    // while the local PATH does not: the transfer succeeded, the pack arrived, and the command died
    // with "a fetch needs git to unpack it: No such file or directory" - which names the symptom and
    // not the requirement.
    //
    // Checked once, before the work, so the message can say what is missing and why it is needed.
    if std::process::Command::new("git")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_err()
    {
        return Err(super::super::bad(
            "reading a git repository needs `git` on PATH: the pack is unpacked by `git \
             unpack-objects`. Install git, or use a gesta remote, which does not need it."
                .to_string(),
        ));
    }
    std::fs::create_dir_all(scratch)?;
    let init = std::process::Command::new("git")
        .arg("init")
        .arg("--bare")
        .arg("-q")
        .arg(scratch)
        .output()
        .map_err(|e| super::super::bad(format!("a fetch needs git to unpack it: {e}")))?;
    if !init.status.success() {
        return Err(super::super::bad(format!(
            "git could not prepare a scratch repository: {}",
            String::from_utf8_lossy(&init.stderr).trim()
        )));
    }
    for (i, pack) in packs.iter().enumerate() {
        let mut child = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(scratch)
            .arg("unpack-objects")
            .arg("-q")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| super::super::bad(format!("a fetch needs git to unpack it: {e}")))?;
        child
            .stdin
            .as_mut()
            .ok_or_else(|| super::super::bad("git unpack-objects got no stdin".to_string()))?
            .write_all(pack)
            .map_err(|e| super::super::bad(format!("pack {} could not be written: {e}", i + 1)))?;
        let out = child
            .wait_with_output()
            .map_err(|e| super::super::bad(format!("git unpack-objects did not finish: {e}")))?;
        if !out.status.success() {
            return Err(super::super::bad(format!(
                "pack {} of {} could not be unpacked: {}",
                i + 1,
                packs.len(),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
    }
    Ok(())
}

/// The branch and head a fetch should land on, and whether the server spoke side-band.
///
/// A server that advertises no branch is a repository with no commits; asking it for a pack would
/// produce an error that says "no pack" rather than "nothing to fetch", so that is answered here.
/// What to say when the branch asked for is not there.
///
/// A hosted repository advertises every pull request as a ref, and one real repository sent 3,000 of
/// them: naming all of them turned the error into 89 KB of `refs/pull/...`. The reader wanted the name
/// of the default branch and a short list of the branches, so that is what this builds. HEAD's own
/// symref is the answer to "which branch should I have asked for", and it is one line.
fn no_such_branch(refs: &Refs, branch: &str) -> String {
    if refs.refs.is_empty() {
        return format!("the server has no branch {branch}. It advertises nothing");
    }
    let default = refs.default_branch();
    let branches: Vec<&str> = refs
        .refs
        .iter()
        .filter_map(|(n, _)| n.strip_prefix("refs/heads/"))
        .collect();
    let mut out = match &default {
        Some(d) => format!("the server has no branch {branch}. Its default branch is {d}"),
        None => format!("the server has no branch {branch}"),
    };
    match branches.len() {
        0 => out.push_str(", and it advertises no branch at all"),
        1..=10 => {
            out.push_str(", and it has: ");
            out.push_str(&branches.join(", "));
        }
        n => {
            out.push_str(&format!(", and it has {n} branches, beginning with: "));
            out.push_str(&branches[..10].join(", "));
        }
    }
    out
}

pub fn target(refs: &Refs, asked: Option<&str>) -> super::super::ZResult<(String, String, bool)> {
    let branch = match asked {
        Some(b) => b.to_string(),
        None => refs.default_branch().ok_or_else(|| {
            super::super::bad(
                "the repository has no branch to fetch. A server whose HEAD points at nothing has no \
                 commits yet"
                    .to_string(),
            )
        })?,
    };
    let head = refs
        .sha_of(&branch)
        .ok_or_else(|| super::super::bad(no_such_branch(refs, &branch)))?
        .to_string();
    let sideband = refs.supports("side-band-64k") || refs.supports("side-band");
    Ok((branch, head, sideband))
}

/// A tag as the server advertised it, with the commit it resolves to.
#[derive(Debug, Clone, PartialEq)]
pub struct Tag {
    /// The tag name without `refs/tags/`.
    pub name: String,
    /// The commit the tag finally names.
    ///
    /// An annotated tag names a *tag object*, not a commit, and the server advertises that object's
    /// sha under `refs/tags/<name>` plus a peeled `refs/tags/<name>^{}` line carrying the commit.
    /// Taking the first line as the commit is the mistake this field exists to prevent: the sha is
    /// real and the fetch succeeds, and the resulting tag points at an object that is not a commit.
    /// A lightweight tag has no peeled line and its own sha is already the commit.
    pub commit: String,
}

/// Every tag the advertisement carried, name to commit.
///
/// `refs/pull/*` is deliberately not returned. It is most of what a forge advertises - 177 of 245 refs
/// on one measured repository - and none of it is history to store: a pull ref names a commit that
/// belongs to somebody's unmerged branch. Fetching them would import work that is not on any branch.
pub fn tags(refs: &Refs) -> Vec<Tag> {
    let mut peeled: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for (name, sha) in &refs.refs {
        if let Some(rest) = name.strip_prefix("refs/tags/") {
            if let Some(n) = rest.strip_suffix("^{}") {
                peeled.insert(n, sha.as_str());
            }
        }
    }
    let mut out: Vec<Tag> = Vec::new();
    for (name, sha) in &refs.refs {
        let Some(short) = name.strip_prefix("refs/tags/") else {
            continue;
        };
        if short.ends_with("^{}") {
            continue;
        }
        let commit = peeled
            .get(short)
            .copied()
            .unwrap_or(sha.as_str())
            .to_string();
        out.push(Tag {
            name: short.to_string(),
            commit,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The `want` lines for a set of objects, in one request.
///
/// A tag that is not an ancestor of a fetched branch carries its own commit, so it has to be asked
/// for by name even when the branch is already present.
pub fn wants_body(shas: &[String], caps: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, sha) in shas.iter().enumerate() {
        // The capabilities ride on the first `want` line and nowhere else; a server rejects a
        // request that repeats them, and one that omits them answers without side-band framing.
        let line = if i == 0 && !caps.is_empty() {
            format!("want {sha} {}\n", caps.join(" "))
        } else {
            format!("want {sha}\n")
        };
        out.extend_from_slice(&pkt(line.as_bytes()));
    }
    out.extend_from_slice(b"0000");
    out.extend_from_slice(&pkt(b"done\n"));
    out
}

/// How many `want` lines to put in one request.
///
/// Measured on jquery/jquery against GitHub: asking for 99 tag commits in one conversation did not
/// return them - the response carried the branch and dropped the rest, with no error. Twenty per
/// request is comfortably inside what the servers tested here honour, and the cost of being wrong
/// downward is one extra round trip rather than a lost ref.
pub const WANTS_PER_REQUEST: usize = 20;

/// Split the commits to fetch into requests a server will actually honour.
///
/// The branch head always goes first and always in its own batch leader position: the first request
/// carries the capabilities, and a server that receives `want <sha>` with no capabilities answers
/// without side-band framing, which parses differently.
///
/// Duplicates are removed first. A tag on the branch head names the same commit, and asking for it
/// twice makes the server send the same pack twice.
pub fn request_batches(wants: &[String], per_request: usize) -> Vec<Vec<String>> {
    let per = per_request.max(1);
    let mut seen = std::collections::HashSet::new();
    let unique: Vec<String> = wants
        .iter()
        .filter(|w| seen.insert((*w).clone()))
        .cloned()
        .collect();
    unique.chunks(per).map(|c| c.to_vec()).collect()
}

/// The `Accept` header for the refs request. A server that sees the dumb protocol headers answers
/// with a 200 and static file listing, which parses as no refs and reads like a broken repository.
pub const REFS_ACCEPT: &str = "application/x-git-upload-pack-advertisement";

/// The `Content-Type` for the fetch request.
pub const FETCH_CONTENT_TYPE: &str = "application/x-git-upload-pack-request";

#[cfg(test)]
mod tests {
    use super::*;

    /// A v0 advertisement captured from `GET /info/refs?service=git-upload-pack` against
    /// github.com/octocat/Hello-World on 2026-11-29, banner and flush included, checked by reading it
    /// back pkt by pkt so every declared length matches.
    ///
    /// Bytes rather than a hand-written literal: the first version of this test spelled the pkt
    /// lengths out by hand, got one wrong, and failed as though the parser were broken. The fixture is
    /// what the server sent, so a failure here is the parser.
    const REAL_ADVERTISEMENT: &[u8] = include_bytes!("gitclient_hello_world.txt");

    #[test]
    fn a_real_github_advertisement_keeps_its_refs_and_capabilities() {
        let refs = parse_refs(REAL_ADVERTISEMENT).unwrap();
        // `HEAD` is a ref line too, so four: HEAD plus three branches.
        assert_eq!(
            refs.refs.len(),
            4,
            "HEAD and three branches: {:?}",
            refs.refs
        );
        assert_eq!(refs.refs[0].0, "HEAD");
        assert_eq!(refs.refs[1].0, "refs/heads/master");
        assert_eq!(
            refs.sha_of("master"),
            Some("7fd1a60b01f91b314f59955a4e4d4e80d8edf11d")
        );
        assert_eq!(
            refs.sha_of("refs/heads/test"),
            Some("b3cbd5bbd7e81436d2eee04537ea2b4c0cad4cdf")
        );
        assert_eq!(refs.head_branch.as_deref(), Some("refs/heads/master"));
        // The two that decide how the response is read.
        assert!(refs.supports("side-band-64k"), "caps: {:?}", refs.caps);
        assert!(refs.supports("ofs-delta"));
        // A capability with a value is matched by its name, because `object-format=sha1` is what a
        // caller asks about and the value is what it reads afterwards.
        assert!(refs.supports("object-format"));
        assert!(!refs.supports("filter-out-everything"));
    }

    #[test]
    fn a_server_that_answers_with_no_refs_says_so_instead_of_returning_an_empty_list() {
        // A private repository with no token answers 200 with an empty body on some hosts, and a v2
        // server answers a capability list this client does not read. Both used to look like "no
        // refs", and a caller then reported the branch did not exist, which is the wrong answer to
        // give someone whose token expired.
        let e = parse_refs(b"").unwrap_err().to_string();
        assert!(
            e.contains("no refs") && e.contains("protocol v2"),
            "the message names both causes: {e}"
        );
    }

    #[test]
    fn the_side_band_channels_are_separated_from_the_pack() {
        // Channel 2 is progress and channel 3 is an error. A reader that kept 2 would append human
        // text to a pack and the unpack would fail with a checksum error that names nothing.
        let mut raw = Vec::new();
        raw.extend_from_slice(&pkt(b"NAK\n"));
        raw.extend_from_slice(&pkt(b"\x02Counting objects: 7\n"));
        let mut pack = b"PACK".to_vec();
        pack.extend_from_slice(&[0, 0, 0, 2, 0, 0, 0, 1]);
        raw.extend_from_slice(&pkt(&[&[1u8][..], &pack].concat()));
        let got = parse_pack_response(&raw, true).unwrap();
        assert_eq!(&got[..4], b"PACK");
        assert_eq!(got.len(), pack.len(), "progress must not be in the pack");
    }

    #[test]
    fn an_error_on_channel_three_is_reported_rather_than_returned_as_a_short_pack() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&pkt(b"\x03fatal: not our ref\n"));
        let e = parse_pack_response(&raw, true).unwrap_err().to_string();
        assert!(e.contains("not our ref"), "{e}");
    }

    #[test]
    fn a_response_with_no_pack_in_it_says_what_was_wrong() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&pkt(b"NAK\n"));
        let e = parse_pack_response(&raw, false).unwrap_err().to_string();
        assert!(e.contains("no pack") || e.contains("none of them"), "{e}");
    }

    #[test]
    fn asking_for_a_branch_the_server_does_not_have_lists_the_ones_it_does() {
        let refs = parse_refs(REAL_ADVERTISEMENT).unwrap();
        let e = target(&refs, Some("nope")).unwrap_err().to_string();
        assert!(e.contains("no branch nope"), "{e}");
        // The branch name without its `refs/heads/` prefix, because that is what the reader types on
        // the next command, and the default branch named up front, because that is the branch they
        // probably wanted.
        assert!(e.contains("master"), "it names the branches it has: {e}");
        assert!(
            e.contains("default branch is master"),
            "it names the branch HEAD points at: {e}"
        );
        assert!(!e.contains("refs/heads/"), "raw ref names: {e}");
    }

    #[test]
    fn a_hosted_repository_with_thousands_of_pull_refs_does_not_get_them_all_listed() {
        // A real advertisement from a hosted repository carries one `refs/pull/N/head` per pull
        // request. Naming every ref turned this error into 89,236 bytes on a repository that had
        // three branches, which is unreadable and hides the one fact the reader needs.
        let mut raw: Vec<u8> = Vec::new();
        raw.extend(pkt(
            b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa HEAD\0side-band-64k symref=HEAD:refs/heads/main\n",
        ));
        raw.extend(pkt(
            b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa refs/heads/main\n",
        ));
        for n in 0..2000 {
            raw.extend(pkt(format!(
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb refs/pull/{n}/head\n"
            )
            .as_bytes()));
        }
        raw.extend(pkt(b""));
        let refs = parse_refs(&raw).unwrap();
        let e = target(&refs, Some("trunk")).unwrap_err().to_string();
        assert!(e.len() < 300, "error is {} bytes: {e}", e.len());
        assert!(e.contains("default branch is main"), "{e}");
        assert!(!e.contains("refs/pull"), "pull refs leaked: {e}");
    }

    #[test]
    fn with_no_branch_named_the_default_is_the_one_head_points_at() {
        let refs = parse_refs(REAL_ADVERTISEMENT).unwrap();
        let (branch, head, sideband) = target(&refs, None).unwrap();
        assert_eq!(branch, "master");
        assert_eq!(head, "7fd1a60b01f91b314f59955a4e4d4e80d8edf11d");
        assert!(sideband);
    }

    #[test]
    fn an_annotated_tag_resolves_to_its_commit_and_not_to_the_tag_object() {
        // Real shape: the server sends both lines for every annotated tag. The first sha names a tag
        // object, the peeled line names the commit. Using the first would make a tag that points at
        // something no branch can be compared against.
        let raw = [
            pkt(b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa HEAD\0side-band-64k\n"),
            pkt(b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa refs/heads/master\n"),
            pkt(b"1111111111111111111111111111111111111111 refs/tags/v1.0\n"),
            pkt(b"2222222222222222222222222222222222222222 refs/tags/v1.0^{}\n"),
            pkt(b"3333333333333333333333333333333333333333 refs/tags/light\n"),
            b"0000".to_vec(),
        ]
        .concat();
        let refs = parse_refs(&raw).unwrap();
        let got = tags(&refs);
        assert_eq!(
            got,
            vec![
                Tag {
                    name: "light".to_string(),
                    commit: "3333333333333333333333333333333333333333".to_string()
                },
                Tag {
                    name: "v1.0".to_string(),
                    commit: "2222222222222222222222222222222222222222".to_string()
                },
            ],
            "v1.0 is the peeled commit, light is its own sha, and no ^{{}} entry appears"
        );
    }

    #[test]
    fn a_lightweight_tag_is_its_own_commit() {
        let raw = [
            pkt(b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa refs/heads/master\n"),
            pkt(b"4444444444444444444444444444444444444444 refs/tags/v2\n"),
            b"0000".to_vec(),
        ]
        .concat();
        let refs = parse_refs(&raw).unwrap();
        assert_eq!(
            tags(&refs)[0].commit,
            "4444444444444444444444444444444444444444"
        );
    }

    #[test]
    fn pull_refs_are_not_tags_and_are_not_returned() {
        // A forge advertises `refs/pull/N/head` and `refs/pull/N/merge` for every open pull request.
        // They are most of the advertisement and none of them is history to store.
        let raw = [
            pkt(b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa refs/heads/master\n"),
            pkt(b"5555555555555555555555555555555555555555 refs/pull/1/head\n"),
            pkt(b"6666666666666666666666666666666666666666 refs/pull/1/merge\n"),
            b"0000".to_vec(),
        ]
        .concat();
        let refs = parse_refs(&raw).unwrap();
        assert!(tags(&refs).is_empty(), "got {:?}", tags(&refs));
    }

    #[test]
    fn every_want_line_carries_one_sha_and_only_the_first_carries_capabilities() {
        let body = wants_body(&["a".repeat(40), "b".repeat(40)], &["side-band-64k"]);
        let text = String::from_utf8_lossy(&body);
        assert_eq!(text.matches("want ").count(), 2, "{text}");
        // Repeating capabilities on a later line is a protocol error, and omitting them is a server
        // that answers unframed, so the count matters.
        assert_eq!(text.matches("side-band-64k").count(), 1, "{text}");
        // The flush sits between the wants and `done`, not at the end: a request whose last bytes are
        // the flush never sends `done` and a server waits for one it will not get.
        assert!(
            text.contains("0000"),
            "the wants are closed by a flush: {text:?}"
        );
        assert!(
            text.ends_with("done\n"),
            "and the request ends with done: {text:?}"
        );
    }

    #[test]
    fn wants_are_split_into_batches_a_server_will_honour() {
        // #0.2. One request asking for 99 tag commits was measured on jquery/jquery and the server
        // dropped them silently - the response carried the branch and nothing else, with no error. A
        // pack is self-contained, so several requests can be unpacked into one object store and
        // imported once.
        let wants: Vec<String> = (0..45).map(|i| format!("{:040x}", i)).collect();
        let batches = request_batches(&wants, 20);
        assert_eq!(
            batches.len(),
            3,
            "45 wants at 20 per request is three requests"
        );
        assert_eq!(batches[0].len(), 20);
        assert_eq!(batches[1].len(), 20);
        assert_eq!(batches[2].len(), 5, "the remainder is its own request");
        // Nothing may be dropped, and the order has to be preserved: the first batch carries the
        // capabilities and the branch head.
        let flat: Vec<String> = batches.into_iter().flatten().collect();
        assert_eq!(flat, wants);
    }

    #[test]
    fn a_commit_named_twice_is_asked_for_once() {
        // A tag on the branch head names the same commit, and asking twice makes the server send the
        // same pack twice - twice the bytes for one answer.
        let wants = vec![
            "a".repeat(40),
            "b".repeat(40),
            "a".repeat(40),
            "c".repeat(40),
        ];
        let batches = request_batches(&wants, 20);
        assert_eq!(batches.len(), 1);
        assert_eq!(
            batches[0].len(),
            3,
            "the duplicate is gone: {:?}",
            batches[0]
        );
        assert_eq!(batches[0][0], "a".repeat(40), "and the first stays first");
    }

    #[test]
    fn several_packs_unpack_into_one_scratch_and_keep_every_object() {
        // The point of batching is that N packs land in ONE object store. A version that built a
        // fresh scratch per pack would leave only the last pack's objects, so the import would find a
        // branch whose history is missing.
        //
        // Two real packs are built with git: a base commit, then a second commit that builds on it.
        // Unpacking both must leave both objects readable.
        let src = crate::support::scratch::scratch("gesta-batch-src").unwrap();
        std::fs::create_dir_all(&src).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&src)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "a@b.c"]);
        git(&["config", "user.name", "a"]);
        std::fs::write(src.join("a.txt"), "one\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "one"]);
        let first = String::from_utf8(git(&["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim()
            .to_string();
        std::fs::write(src.join("b.txt"), "two\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "two"]);
        let second = String::from_utf8(git(&["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim()
            .to_string();

        // One pack per commit, exactly the shape a batched fetch receives.
        let pack_of = |rev: &str| {
            let out = std::process::Command::new("git")
                .args([
                    "-C",
                    src.to_str().unwrap(),
                    "pack-objects",
                    "--stdout",
                    "--revs",
                ])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let mut child = out;
            use std::io::Write;
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(format!("{rev}\n").as_bytes())
                .unwrap();
            let done = child.wait_with_output().unwrap();
            assert!(done.status.success());
            done.stdout
        };
        let packs = vec![pack_of(&first), pack_of(&second)];

        let scratch = crate::support::scratch::scratch("gesta-batch-dst").unwrap();
        std::fs::remove_dir_all(&scratch).ok();
        unpack_packs_into(&scratch, &packs).unwrap();
        write_ref(&scratch, "main", &second).unwrap();

        // Both objects have to be there: `cat-file -e` fails on a missing one.
        for rev in [&first, &second] {
            let out = std::process::Command::new("git")
                .args([
                    "--git-dir",
                    scratch.to_str().unwrap(),
                    "cat-file",
                    "-e",
                    rev,
                ])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "object {rev} is missing after unpacking {} pack(s): {}",
                packs.len(),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn a_fetch_without_git_names_the_dependency_instead_of_the_symptom() {
        // `git` is an undeclared dependency of every git-transport fetch: the pack is unpacked by
        // `git unpack-objects`. Measured with a stand-in ssh whose remote HAS git while the local PATH
        // does not - the transfer succeeded, the pack arrived, and the command died with "a fetch
        // needs git to unpack it: No such file or directory", which names the symptom and not the
        // requirement.
        //
        // Checked against a real absent binary rather than by reading the source: the child's PATH is
        // set to a directory that holds no `git`, and the error is inspected. Reading the source is
        // not a test - it passes when the message is there and the check is not wired in.
        let bin = crate::support::scratch::scratch("gesta-empty-bin").unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let scratch = crate::support::scratch::scratch("gesta-nogit").unwrap();
        std::fs::remove_dir_all(&scratch).ok();

        // `unpack_packs_into` spawns `git` through the ambient PATH, so the check is run in a child
        // of this process rather than by mutating the test process's own environment, which would
        // race with every other test in the binary.
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "transport::gitclient::tests::a_git_less_child_reports_the_dependency",
                "--nocapture",
                "--ignored",
            ])
            .env("PATH", &bin)
            .env("GESTA_NOLOGIT_CHILD", "1")
            .output()
            .expect("the test binary has to be runnable");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            text.contains("needs `git` on PATH"),
            "the child had to name git as the requirement, got: {text}"
        );
        assert!(
            text.contains("a gesta remote"),
            "and to name the way out of it, got: {text}"
        );
        let _ = std::fs::remove_dir_all(&bin);
        let _ = std::fs::remove_dir_all(&scratch);
    }

    /// The child half of `a_fetch_without_git_names_the_dependency_instead_of_the_symptom`.
    ///
    /// Ignored so it only runs when the parent asks for it by name, with a PATH that has no `git`.
    #[test]
    #[ignore]
    fn a_git_less_child_reports_the_dependency() {
        let scratch = crate::support::scratch::scratch("gesta-nogit-child").unwrap();
        std::fs::remove_dir_all(&scratch).ok();
        let err = unpack_packs_into(&scratch, &[]).expect_err("git is not on this PATH");
        println!("CHILD_ERROR={err}");
        assert!(
            format!("{err}").contains("needs `git` on PATH"),
            "unexpected: {err}"
        );
    }
}
