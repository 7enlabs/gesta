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
        } else {
            format!("refs/heads/{branch}")
        };
        self.refs
            .iter()
            .find(|(n, _)| n == &full)
            .map(|(_, s)| s.as_str())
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

/// The body of a `POST /git-upload-pack`: what we want, which side of the negotiation, then `done`.
pub fn want_body(want: &str, caps: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    let line = if caps.is_empty() {
        format!("want {want}\n")
    } else {
        format!("want {want} {}\n", caps.join(" "))
    };
    out.extend_from_slice(&pkt(line.as_bytes()));
    out.extend_from_slice(b"0000");
    out.extend_from_slice(&pkt(b"done\n"));
    out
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
pub fn unpack_into(
    scratch: &Path,
    pack: &[u8],
    branch: &str,
    head: &str,
) -> super::super::ZResult<()> {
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
        .map_err(|e| super::super::bad(format!("the received pack could not be written: {e}")))?;
    let out = child
        .wait_with_output()
        .map_err(|e| super::super::bad(format!("git unpack-objects did not finish: {e}")))?;
    if !out.status.success() {
        return Err(super::super::bad(format!(
            "the pack the server sent could not be unpacked: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let refs = scratch.join("refs").join("heads");
    std::fs::create_dir_all(&refs)?;
    std::fs::write(refs.join(branch), format!("{head}\n"))?;
    Ok(())
}

/// The branch and head a fetch should land on, and whether the server spoke side-band.
///
/// A server that advertises no branch is a repository with no commits; asking it for a pack would
/// produce an error that says "no pack" rather than "nothing to fetch", so that is answered here.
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
        .ok_or_else(|| {
            super::super::bad(format!(
                "the server has no branch {branch}. It has: {}",
                if refs.refs.is_empty() {
                    "nothing".to_string()
                } else {
                    refs.refs
                        .iter()
                        .map(|(n, _)| n.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            ))
        })?
        .to_string();
    let sideband = refs.supports("side-band-64k") || refs.supports("side-band");
    Ok((branch, head, sideband))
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
        assert!(
            e.contains("refs/heads/master"),
            "it names the branches it has: {e}"
        );
    }

    #[test]
    fn with_no_branch_named_the_default_is_the_one_head_points_at() {
        let refs = parse_refs(REAL_ADVERTISEMENT).unwrap();
        let (branch, head, sideband) = target(&refs, None).unwrap();
        assert_eq!(branch, "master");
        assert_eq!(head, "7fd1a60b01f91b314f59955a4e4d4e80d8edf11d");
        assert!(sideband);
    }
}
