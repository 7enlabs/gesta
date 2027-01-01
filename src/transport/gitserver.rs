//! The git smart HTTP protocol, enough of it that `git clone` works against a gesta server.
//!
//! Three layers, and each is separate on purpose:
//!
//! - `pkt-line`, the framing git uses for every message it sends.
//! - `ref_advertisement`, what the server says it has, which is the first thing `git clone` reads.
//! - `pack`, the object transfer. Written here rather than delegated, because the whole point of a
//!   server is that a client with no gesta binary can read from it.
//!
//! `receive-pack` is here too, so a plain `git push` works. It hands the pack to git to unpack and
//! then imports the result through the same path `git import` uses; a second pack reader for objects
//! that arrive over the wire would be a second implementation to keep in step.
//!
//! A push sends a thin pack: the objects the server is known to hold are left out and named as
//! bases. Unpacking into an empty repository therefore fails on an object the client never sent, so
//! the server's own history is exported into the scratch repository first. That one detail is the
//! difference between a push that works and a push that reports a missing object.
//!
//! What is served: protocol v2 (`ls-refs`, `fetch` with `acknowledgments` and `deepen`),
//! `multi_ack_detailed` negotiation, `ofs-delta` in the packs, and ref deletion. What is
//! deliberately absent: multipack indexes, partial-clone filters, and `wait-for-done`. A repository
//! that advertises a capability it does not implement is worse than one that advertises less: the
//! client takes the offer and then hangs.
//!
//! Packs carry deltas. `store::delta_pack::encode` tries each object against a candidate base and
//! keeps the copy only when it measures smaller; a delta that does not verify against its hash is
//! dropped rather than shipped, because a wrong delta produces a pack git refuses with a message
//! about a bad object number, and that failure looks like a protocol bug rather than an encoder bug.
//! This paragraph used to say the opposite, and said it long after the encoder landed.

use crate::ZResult;

/// A request that this server cannot serve, with the part of it that made no sense.
fn bad(msg: String) -> Box<crate::support::error::Error> {
    Box::new(crate::support::error::Error::new(
        crate::support::error::Code::Usage,
        msg,
    ))
}

/// One git object, as the pack writer needs it.
pub struct Entry {
    /// The object's name. A pack does not carry it, but the server needs it to answer "does the
    /// client already hold this", which is the whole of a fetch negotiation.
    pub sha: String,
    /// 1 commit, 2 tree, 3 blob, 4 tag.
    pub kind: u8,
    /// The object body, uncompressed.
    pub body: Vec<u8>,
}

/// A partial-clone filter, as a v2 `filter` argument names one.
///
/// Only the forms this server can apply to a pack are represented. A spec outside them is reported
/// rather than ignored: a client that asked for a filter and received the whole pack would believe
/// the missing objects are absent, not filtered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectFilter {
    /// No blobs: the client fetches each one when it needs it.
    BlobNone,
    /// Blobs at or below this many bytes.
    BlobLimit(u64),
    /// No trees and no blobs: commits only.
    TreeDepthZero,
}

impl ObjectFilter {
    /// Whether the pack keeps this object.
    pub fn keeps(&self, e: &Entry) -> bool {
        match self {
            ObjectFilter::BlobNone => e.kind != 3,
            ObjectFilter::BlobLimit(limit) => e.kind != 3 || e.body.len() as u64 <= *limit,
            ObjectFilter::TreeDepthZero => e.kind == 1 || e.kind == 4,
        }
    }
}

/// Parse the value of a `filter` line. `None` means the spec is not one this server honours.
pub fn parse_filter_value(spec: &str) -> Option<ObjectFilter> {
    match spec.trim() {
        "blob:none" => Some(ObjectFilter::BlobNone),
        "tree:0" => Some(ObjectFilter::TreeDepthZero),
        other => other
            .strip_prefix("blob:limit=")
            .and_then(parse_size)
            .map(ObjectFilter::BlobLimit),
    }
}

/// A size in a filter spec, which git lets carry a k, m or g suffix.
fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let (digits, multiplier) = match s.chars().last()? {
        'k' | 'K' => (&s[..s.len() - 1], 1024u64),
        'm' | 'M' => (&s[..s.len() - 1], 1024 * 1024),
        'g' | 'G' => (&s[..s.len() - 1], 1024 * 1024 * 1024),
        _ => (s, 1),
    };
    digits.parse::<u64>().ok()?.checked_mul(multiplier)
}

/// Whether a filtered pack keeps this object.
///
/// A directly wanted object always survives. A partial clone's lazy fetch names the blob it is
/// missing while the request still carries the filter that omitted it the first time; dropping it
/// again would answer "did not send all necessary objects" to a client asking for exactly that.
pub fn filter_keeps(e: &Entry, filter: Option<&ObjectFilter>, wanted: &[String]) -> bool {
    wanted.iter().any(|w| w == &e.sha) || filter.is_none_or(|f| f.keeps(e))
}

/// Frame one pkt-line: a four byte hex length that counts itself, then the payload.
///
/// The length includes the header, which is the detail that makes a hand-built pkt-line fail with
/// the client reporting a protocol error and no clue which message was wrong.
pub fn pkt_line(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 4);
    out.extend_from_slice(format!("{:04x}", payload.len() + 4).as_bytes());
    out.extend_from_slice(payload);
    out
}

/// The delimiter packet, which separates sections of one v2 response.
///
/// Distinct from `flush`: a flush ends the response, a delimiter says another section follows. A
/// reader that sends a flush after `acknowledgments` makes the client stop before the pack.
pub fn delimiter() -> Vec<u8> {
    b"0001".to_vec()
}

/// The flush packet, which ends a section of the conversation.
pub fn flush() -> Vec<u8> {
    b"0000".to_vec()
}

/// What the server offers a client that has not asked for anything yet.
///
/// Whether a string could be an object name in either format this repository knowledge allows.
///
/// The two lengths are 40 (SHA-1) and 64 (SHA-256). This is deliberately a shape check and not a
/// per-repository one: these functions receive names from a client before any repository has been
/// consulted, and rejecting a 64 character name outright turns a format mismatch into "the server
/// holds nothing", which is the failure that took longest to diagnose elsewhere.
fn is_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// Is this a ref name that can only name a ref?
///
/// The server turns a pushed ref into a file under its scratch repository (`refs/heads/<name>`), and
/// the name arrives in the request body. `Path::join` does not sanitise: a name of `../../../etc/x`
/// resolves outside the scratch directory, and an absolute name discards the prefix entirely, so a
/// push could create or overwrite any file the server process can write. That is a remote file write
/// on a route that is authenticated but scoped only by role.
///
/// The rules are git's own (`git check-ref-format`), so anything a real client sends is accepted and
/// anything that is not a ref is refused here rather than relied on to fail later when the path is
/// built. Checking at the parse site means the refusal names the offending ref, and nothing is
/// written before the push is considered.
fn is_ref_name(name: &str) -> bool {
    if name.is_empty() || name == "@" {
        return false;
    }
    // `..` anywhere, and `@{` which is revision syntax rather than a name.
    if name.contains("..") || name.contains("@{") {
        return false;
    }
    // Control characters, and the set git refuses because a shell or a glob would read them.
    if name.chars().any(|c| {
        c.is_ascii_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\')
    }) {
        return false;
    }
    if name.starts_with('/')
        || name.ends_with('/')
        || name.ends_with('.')
        || name.ends_with(".lock")
    {
        return false;
    }
    if name.contains("//") {
        return false;
    }
    // No component may be empty, start with a dot, or end with `.lock`.
    for part in name.split('/') {
        if part.is_empty() || part.starts_with('.') || part.ends_with(".lock") {
            return false;
        }
    }
    true
}

/// `git-upload-pack` wants the first ref annotated with the capabilities, and every line terminated
/// by NUL only on that first one. A client that receives capabilities on the wrong line ignores them
/// and then asks for a side-band it was never offered.
pub fn ref_advertisement(refs: &[(String, String)], capabilities: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    let caps = capabilities.join(" ");
    for (i, (name, sha)) in refs.iter().enumerate() {
        let line = if i == 0 {
            format!("{} {}\0{}\n", sha, name, caps)
        } else {
            format!("{} {}\n", sha, name)
        };
        out.extend_from_slice(&pkt_line(line.as_bytes()));
    }
    out.extend_from_slice(&flush());
    out
}

/// Read the pkt-lines in a request body, skipping the ones a client sends as progress.
pub fn read_pkt_lines(body: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 4 <= body.len() {
        let hex = match std::str::from_utf8(&body[i..i + 4]) {
            Ok(h) => h,
            Err(_) => break,
        };
        let len = match usize::from_str_radix(hex, 16) {
            Ok(0) => {
                // A flush ends a section, not the request. A fetch sends `want`s, a flush, then its
                // `have`s and `done`. Stopping at the first flush dropped every `have`, which made a
                // negotiation that reads the list behave exactly like one that ignores it: 100% of a
                // full pack, with nothing to say why.
                i += 4;
                continue;
            }
            // 0001 is a delimiter and 0002 the end of the request, and neither is a payload length.
            // Protocol v2 uses both: the command section ends with 0001, the arguments follow, and a
            // reader that treats 0001 as a length reads one byte of the next header as data and then
            // finds no command at all.
            Ok(1) | Ok(2) => {
                i += 4;
                continue;
            }
            Ok(n) => n,
            Err(_) => break,
        };
        if len < 4 || i + len > body.len() {
            break;
        }
        let payload = &body[i + 4..i + len];
        out.push(String::from_utf8_lossy(payload).trim_end().to_string());
        i += len;
    }
    out
}

/// Every object the named commits reach, walking parents, trees and their entries.
///
/// The export holds objects without history, so reachability is computed here from the commit and
/// tree bodies rather than asked of the store. A `have` that names something absent is skipped: the
/// client is allowed to name a commit this server does not have.
pub(crate) fn reachable_from(
    entries: &[Entry],
    have: &[String],
    hash: crate::store::gitobj::HashKind,
) -> std::collections::HashSet<String> {
    use std::collections::{HashMap, HashSet};

    let mut by_sha: HashMap<&str, &Entry> = HashMap::with_capacity(entries.len());
    for e in entries {
        by_sha.insert(e.sha.as_str(), e);
    }

    let mut seen: HashSet<String> = HashSet::new();
    let mut stack: Vec<String> = have.to_vec();
    while let Some(sha) = stack.pop() {
        if !seen.insert(sha.clone()) {
            continue;
        }
        let Some(e) = by_sha.get(sha.as_str()) else {
            continue;
        };
        match e.kind {
            // A commit names its tree and its parents.
            1 => {
                if let Ok(c) = crate::store::gitobj::parse_commit(&e.body) {
                    if !c.tree.is_empty() {
                        stack.push(c.tree);
                    }
                    for p in c.parents {
                        stack.push(p);
                    }
                }
            }
            // A tree names blobs and subtrees.
            2 => {
                if let Ok(parsed) = crate::store::gitobj::parse_tree_with(&e.body, hash) {
                    for ent in parsed {
                        stack.push(ent.hash);
                    }
                }
            }
            _ => {}
        }
    }
    seen
}

/// The pack and the boundary lines a `deepen` request needs.
pub struct ShallowPack {
    /// The objects within the requested depth, in a pack git can read.
    pub pack: Vec<u8>,
    /// Commits whose parents are not in the pack, for the `shallow-info` section.
    pub shallow: Vec<String>,
    /// Client boundaries that are now inside the cut, for the same section.
    pub unshallow: Vec<String>,
}

/// Build the pack a `deepen` request needs.
///
/// Git counts depth from the tip along the ancestry: `--depth 1` is the tip alone, and the commit
/// it would have walked to becomes a shallow boundary. The boundary has to be named in the
/// `shallow-info` section, or the client stores a commit whose parent it does not have and every
/// later walk fails.
///
/// Objects come from the same export the ordinary fetch uses, so the pack is built by the one
/// writer that also handles deltas. Parent edges are followed only while the parent is within
/// `depth`; a tree is always followed whole, because a shallow commit still carries its full tree.
#[cfg(test)]
pub fn shallow_pack(
    entries: Vec<Entry>,
    wants: &[String],
    haves: &[String],
    depth: usize,
    client_shallow: &[String],
) -> ZResult<ShallowPack> {
    shallow_pack_with_filter(entries, wants, haves, depth, client_shallow, None)
}

/// The same cut, with the objects a partial-clone filter leaves out.
#[cfg(test)]
pub fn shallow_pack_with_filter(
    entries: Vec<Entry>,
    wants: &[String],
    haves: &[String],
    depth: usize,
    client_shallow: &[String],
    filter: Option<&ObjectFilter>,
) -> ZResult<ShallowPack> {
    shallow_pack_with_filter_hash(
        entries,
        wants,
        haves,
        depth,
        client_shallow,
        filter,
        crate::store::gitobj::HashKind::Sha1,
    )
}

/// The same cut, with the pack trailer hashed in the repository's object format.
pub fn shallow_pack_with_filter_hash(
    entries: Vec<Entry>,
    wants: &[String],
    haves: &[String],
    depth: usize,
    client_shallow: &[String],
    filter: Option<&ObjectFilter>,
    hash: crate::store::gitobj::HashKind,
) -> ZResult<ShallowPack> {
    use std::collections::{HashMap, HashSet, VecDeque};

    let depth = depth.max(1);
    // What the client already holds, read before the entries are moved into the map.
    let held = if haves.is_empty() {
        HashSet::new()
    } else {
        reachable_from_respecting_shallow(&entries, haves, client_shallow, hash)
    };

    let mut by_sha: HashMap<String, Entry> =
        entries.into_iter().map(|e| (e.sha.clone(), e)).collect();

    // The commit graph, read from the bodies: the export holds no history index.
    let mut parents: HashMap<String, Vec<String>> = HashMap::new();
    for (sha, e) in &by_sha {
        if e.kind == 1 {
            if let Ok(c) = crate::store::gitobj::parse_commit(&e.body) {
                parents.insert(sha.clone(), c.parents);
            }
        }
    }

    // Level is the shortest distance from a want along parent edges. Parents at `depth` are cut,
    // which makes the commit at `depth - 1` the boundary.
    let mut level: HashMap<String, usize> = HashMap::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    for w in wants {
        if by_sha.contains_key(w) && !level.contains_key(w) {
            level.insert(w.clone(), 0);
            queue.push_back(w.clone());
        }
    }
    while let Some(sha) = queue.pop_front() {
        let d = level[&sha];
        if d + 1 >= depth {
            continue;
        }
        if let Some(ps) = parents.get(&sha) {
            for p in ps {
                if !level.contains_key(p) && by_sha.contains_key(p) {
                    level.insert(p.clone(), d + 1);
                    queue.push_back(p.clone());
                }
            }
        }
    }

    let kept: HashSet<String> = level.keys().cloned().collect();
    let mut shallow: Vec<String> = Vec::new();
    for sha in &kept {
        if let Some(ps) = parents.get(sha) {
            if ps.iter().any(|p| !kept.contains(p)) {
                shallow.push(sha.clone());
            }
        }
    }
    shallow.sort();

    let mut unshallow: Vec<String> = Vec::new();
    for s in client_shallow {
        if kept.contains(s) {
            if let Some(ps) = parents.get(s) {
                if ps.iter().all(|p| kept.contains(p)) {
                    unshallow.push(s.clone());
                }
            }
        }
    }
    unshallow.sort();

    // Every kept commit and its whole tree. Parent commits are not followed: that is the cut the
    // shallow lines announce.
    let mut needed: HashSet<String> = HashSet::new();
    let mut stack: Vec<String> = kept.iter().cloned().collect();
    while let Some(sha) = stack.pop() {
        if !needed.insert(sha.clone()) {
            continue;
        }
        let Some(e) = by_sha.get(&sha) else { continue };
        match e.kind {
            1 => {
                if let Ok(c) = crate::store::gitobj::parse_commit(&e.body) {
                    if !c.tree.is_empty() {
                        stack.push(c.tree);
                    }
                }
            }
            2 => {
                if let Ok(ents) = crate::store::gitobj::parse_tree_with(&e.body, hash) {
                    for ent in ents {
                        stack.push(ent.hash);
                    }
                }
            }
            _ => {}
        }
    }
    needed.retain(|s| !held.contains(s));

    let mut pack_entries: Vec<Entry> = Vec::with_capacity(needed.len());
    for sha in &needed {
        if let Some(e) = by_sha.remove(sha) {
            if filter_keeps(&e, filter, wants) {
                pack_entries.push(e);
            }
        }
    }
    let pack = write_pack_with(&pack_entries, hash)?;
    Ok(ShallowPack {
        pack,
        shallow,
        unshallow,
    })
}

/// Every object the named commits reach, stopping at the commits the client reports as shallow.
///
/// A shallow client holds the boundary commit and its tree, not that commit's parents. Walking
/// through the boundary would subtract objects the client does not have, and the deepening fetch
/// would then send a pack that omits the very commits it was asked for.
fn reachable_from_respecting_shallow(
    entries: &[Entry],
    have: &[String],
    shallow: &[String],
    hash: crate::store::gitobj::HashKind,
) -> std::collections::HashSet<String> {
    use std::collections::{HashMap, HashSet};

    let mut by_sha: HashMap<&str, &Entry> = HashMap::with_capacity(entries.len());
    for e in entries {
        by_sha.insert(e.sha.as_str(), e);
    }
    let boundary: HashSet<&str> = shallow.iter().map(|s| s.as_str()).collect();

    let mut seen: HashSet<String> = HashSet::new();
    let mut stack: Vec<String> = have.to_vec();
    while let Some(sha) = stack.pop() {
        if !seen.insert(sha.clone()) {
            continue;
        }
        let Some(e) = by_sha.get(sha.as_str()) else {
            continue;
        };
        match e.kind {
            1 => {
                if let Ok(c) = crate::store::gitobj::parse_commit(&e.body) {
                    if !c.tree.is_empty() {
                        stack.push(c.tree);
                    }
                    if !boundary.contains(sha.as_str()) {
                        for p in c.parents {
                            stack.push(p);
                        }
                    }
                }
            }
            2 => {
                if let Ok(parsed) = crate::store::gitobj::parse_tree_with(&e.body, hash) {
                    for ent in parsed {
                        stack.push(ent.hash);
                    }
                }
            }
            _ => {}
        }
    }
    seen
}

/// Write a pack file from a list of objects.
///
/// The header is the magic, a version, and the object count; then each object's type and size as a
/// varint; then the zlib stream of its body; then a SHA-1 of everything before it. A pack whose
/// trailing checksum is wrong is rejected by git with "index-pack failed", and the client does not
/// say which object.
pub fn write_pack_with(
    entries: &[Entry],
    hash: crate::store::gitobj::HashKind,
) -> ZResult<Vec<u8>> {
    // Blobs are grouped by the size they started from and deltas are tried within a group. Two blobs
    // of very different sizes are rarely worth comparing, and the cost of trying is a scan of the
    // base per candidate.
    let bases = pick_delta_bases(entries);

    let mut out = Vec::new();
    out.extend_from_slice(b"PACK");
    out.extend_from_slice(&2u32.to_be_bytes());
    out.extend_from_slice(&(entries.len() as u32).to_be_bytes());

    // Where each entry's header starts, so an OFS_DELTA can name the distance back to its base.
    let mut offsets: Vec<u64> = Vec::with_capacity(entries.len());

    for (i, e) in entries.iter().enumerate() {
        let start = out.len() as u64;
        offsets.push(start);

        // A delta replaces the body and changes the type to OFS_DELTA, with the distance to the base
        // written between the header and the compressed bytes.
        let (kind, body, base_distance) = match bases.get(&i) {
            Some((base_index, delta)) => {
                (6u8, delta.as_slice(), Some(start - offsets[*base_index]))
            }
            None => (e.kind, e.body.as_slice(), None),
        };

        // The type and the low four bits of the size share a byte, and a size above 15 continues in
        // the following bytes, seven bits at a time, with the high bit as a continuation marker.
        let mut size = body.len();
        let mut first = ((kind & 0x7) << 4) | ((size & 0xf) as u8);
        size >>= 4;
        while size > 0 {
            first |= 0x80;
            out.push(first);
            first = (size & 0x7f) as u8;
            size >>= 7;
        }
        out.push(first);

        if let Some(distance) = base_distance {
            // The base distance uses a different continuation rule from the size: the value is
            // shifted with a bias of one per continuation byte, so a writer that used the size rule
            // produces a pack whose deltas point at the wrong object.
            let mut value = distance;
            let mut buf = vec![(value & 0x7f) as u8];
            value >>= 7;
            while value > 0 {
                value -= 1;
                buf.push(0x80 | (value & 0x7f) as u8);
                value >>= 7;
            }
            buf.reverse();
            out.extend_from_slice(&buf);
        }

        let packed = crate::store::compress_bytes(body)?;
        out.extend_from_slice(&packed);
    }

    let digest = crate::store::gitobj::digest_raw(hash, &out);
    out.extend_from_slice(&digest);
    Ok(out)
}

/// Write a pack with SHA-1 object names, matching the original single-format callers.
pub fn write_pack(entries: &[Entry]) -> ZResult<Vec<u8>> {
    write_pack_with(entries, crate::store::gitobj::HashKind::Sha1)
}

/// Which entries are sent as a delta against an earlier entry, and against which.
///
/// Only blobs are considered, and only against a blob that already travelled: a delta names its base
/// by a backward distance, so the base has to come first in the pack. Tree and commit objects are
/// small and their text is mostly hashes, which delta poorly.
fn pick_delta_bases(entries: &[Entry]) -> std::collections::HashMap<usize, (usize, Vec<u8>)> {
    // How deep a delta chain may go. Git's own pack of this history reaches 34 levels, so a low cap
    // is not a quality improvement: at 8 the pack grew from 3703 to 4147 KiB and held 36 deltas
    // instead of 688. A cap exists to bound how many steps a client walks for one object, and git's
    // own answer to that is the number to match rather than a smaller one chosen by feel.
    const MAX_DEPTH: usize = 50;

    let mut out = std::collections::HashMap::new();
    // The most recent blob at each size band, with how deep its own delta chain is. A file edited
    // between two commits has a similar size, and the size band is the cheapest way to bring the two
    // versions together without indexing paths, which the pack does not carry.
    let mut by_band: std::collections::HashMap<usize, Vec<(usize, usize)>> =
        std::collections::HashMap::new();

    for (i, e) in entries.iter().enumerate() {
        if e.kind != 3 || e.body.len() < 64 {
            // Small blobs and non-blobs are sent whole. A tree of a large directory is the one
            // exception worth having and it is not worth the code.
            continue;
        }
        let band = (e.body.len().ilog2() as usize).max(1);
        let mut chosen: Option<(usize, Vec<u8>)> = None;
        if let Some(candidates) = by_band.get(&band) {
            // Every earlier blob in this band, newest first. The cap is on how many are *tried*,
            // not on how many are considered: a file with 68 versions has its other versions in
            // this list, and a window of the last eight only finds them when the history happens to
            // be in order.
            let window: Vec<(usize, usize)> = candidates.iter().rev().take(64).copied().collect();
            for &(cand, depth) in window.iter() {
                if depth >= MAX_DEPTH {
                    continue;
                }
                if let Some(delta) = crate::store::delta_pack::encode(&entries[cand].body, &e.body)
                {
                    let better = match &chosen {
                        None => true,
                        Some((_, best)) => delta.len() < best.len(),
                    };
                    if better {
                        chosen = Some((cand, delta));
                    }
                }
            }
        }
        let depth = match &chosen {
            Some((base, _)) => by_band
                .get(&band)
                .and_then(|c| c.iter().find(|(idx, _)| idx == base).map(|(_, d)| d + 1))
                .unwrap_or(1),
            None => 0,
        };
        if let Some((base, delta)) = chosen {
            out.insert(i, (base, delta));
        }
        by_band.entry(band).or_default().push((i, depth));
    }
    out
}

/// What the server has, for a client that is about to ask for it.
///
/// The first line needs the service banner: a client reads it to decide the protocol version, and
/// without it `git clone` reports "not a git repository" on a URL that answered 200.
pub fn advertise(root: &std::path::Path) -> ZResult<Vec<u8>> {
    let served = crate::transport::http::open_repo_for_serve(root)?;
    let format_capability = format!("object-format={}", served.hash.as_str());
    let zero_id = "0".repeat(served.hash.hex_len());
    let refs = served.refs;

    let mut out = pkt_line(b"# service=git-upload-pack\n");
    out.extend_from_slice(&flush());

    // One ref per branch, named the way git names them. A branch whose head is missing is skipped
    // rather than advertised with a zero id, which a client would try to fetch.
    let mut lines: Vec<(String, String)> = Vec::new();
    for (name, sha) in refs {
        lines.push((format!("refs/heads/{}", name), sha));
    }
    if lines.is_empty() {
        // A client needs at least one ref to ask for. An empty repository advertises the
        // capabilities line with no refs, which git reads as "nothing to clone".
        let mut empty = pkt_line(
            format!("{zero_id} capabilities^{{}}\0agent=gesta {format_capability}\n").as_bytes(),
        );
        empty.extend_from_slice(&flush());
        out.extend_from_slice(&empty);
        return Ok(out);
    }
    // `symref=HEAD:refs/heads/main` is what tells a clone which branch to check out. Without it git
    // warns "remote HEAD refers to nonexistent ref" and leaves an empty working tree, and the
    // message points at the server's HEAD rather than at the missing advertisement.
    let head_branch = if lines.iter().any(|(name, _)| name == "refs/heads/main") {
        "main"
    } else {
        lines[0].0.trim_start_matches("refs/heads/")
    };
    let symref = format!("symref=HEAD:refs/heads/{}", head_branch);
    // `HEAD` is advertised as a ref of its own as well as named by symref. A clone uses the symref
    // to decide what to check out; without a `HEAD` line it still files everything under
    // refs/remotes/origin and leaves the working tree empty with a warning about a missing ref.
    let head_sha = lines
        .iter()
        .find(|(name, _)| name.as_str() == format!("refs/heads/{}", head_branch).as_str())
        .map(|(_, sha)| sha.clone());
    let mut advert = Vec::new();
    if let Some(sha) = head_sha {
        advert.push(("HEAD".to_string(), sha));
    }
    advert.extend(lines);
    // `multi_ack_detailed` is advertised because the negotiation below now answers it. Advertising a
    // capability the code did not honour is worse than not advertising it: a client would wait for
    // ACK lines that never come and stall until its own timeout.
    out.extend_from_slice(&ref_advertisement(
        &advert,
        &[
            "ofs-delta",
            "side-band-64k",
            "multi_ack_detailed",
            &format_capability,
            &symref,
        ],
    ));
    Ok(out)
}

/// Answer `git-upload-pack`: read what the client wants, then send the objects and a status.
///
/// The client sends `want <sha>` lines, then a flush, then `done`. Everything after `done` is our
/// side. Writing the pack straight into the response without the side-band wrapper makes a client
/// that negotiated `side-band-64k` read the pack bytes as channel headers and fail.
pub fn upload_pack(root: &std::path::Path, body: &[u8]) -> ZResult<Vec<u8>> {
    upload_pack_with_filter(root, body, None)
}

/// Answer `git-upload-pack`, leaving out the objects a partial-clone filter names.
pub fn upload_pack_with_filter(
    root: &std::path::Path,
    body: &[u8],
    filter: Option<&ObjectFilter>,
) -> ZResult<Vec<u8>> {
    let lines = read_pkt_lines(body);
    let wanted: Vec<String> = lines
        .iter()
        .filter_map(|line| {
            line.strip_prefix("want ")
                .map(|rest| rest.split_whitespace().next().unwrap_or("").to_string())
        })
        .filter(|s| is_oid(s))
        .collect();

    // What the client already holds. A fetch after the first one names the commits it has, and every
    // object those commits reach is an object it does not need sent again. Ignoring this list is what
    // made a second fetch cost as much as the first.
    let have: Vec<String> = lines
        .iter()
        .filter_map(|line| {
            line.strip_prefix("have ")
                .map(|rest| rest.split_whitespace().next().unwrap_or("").to_string())
        })
        .filter(|s| is_oid(s))
        .collect();

    // One export gives both the refs and every object they reach, so nothing is walked twice.
    let served = crate::transport::http::open_repo_for_serve(root)?;
    let entries = served.objects;

    // Only what the wants reach. This is also the whole answer for a partial-clone client that asks
    // for one blob by name: sending every object in the repository would make the filter pointless.
    let reachable = reachable_from(&entries, &wanted, served.hash);
    let entries: Vec<Entry> = entries
        .into_iter()
        .filter(|e| reachable.contains(&e.sha))
        .collect();

    if wanted.is_empty() || entries.is_empty() {
        return Ok(flush());
    }

    // Subtracting what the client has is the difference between a fetch that sends the tree and one
    // that sends the change. A `have` the server does not recognise is not an error: git sends them
    // optimistically, and a client can name a commit this server has never seen.
    //
    // Under `multi_ack_detailed` the client expects an ACK for each `have` it sent and for the last
    // common one, in three forms: ACK <sha> common, ACK <sha> ready, and a final ACK <sha>. Only the
    // final ACK belongs before the pack. The others are what stop the client sending `have`s the
    // server already has, so they are written here and discarded by a client that did not ask.
    let mut negotiation_acks: Vec<u8> = Vec::new();
    if !have.is_empty() {
        let held = reachable_from(&entries, &have, served.hash);
        for h in &have {
            if held.contains(h) {
                // The last one in the list is the one the server is ready to serve from.
                let ready = h == have.last().unwrap_or(h);
                let line = if ready {
                    format!("ACK {} ready\n", h)
                } else {
                    format!("ACK {} common\n", h)
                };
                negotiation_acks.extend_from_slice(&pkt_line(line.as_bytes()));
            }
        }
    }
    let entries = if have.is_empty() {
        entries
    } else {
        let held = reachable_from(&entries, &have, served.hash);
        let before = entries.len();
        let kept: Vec<Entry> = entries
            .into_iter()
            .filter(|e| !held.contains(&e.sha))
            .collect();
        // Nothing new to send is a valid answer: the client is up to date. It still has to be
        // framed the way a client expects a fetch result, or it reports a protocol error instead of
        // "Already up to date."
        if kept.is_empty() {
            let mut out = Vec::new();
            if !negotiation_acks.is_empty() {
                out.extend_from_slice(&negotiation_acks);
                if let Some(last) = have.last() {
                    out.extend_from_slice(&pkt_line(format!("ACK {}\n", last).as_bytes()));
                }
            } else {
                out.extend_from_slice(&pkt_line(b"NAK\n"));
            }
            out.extend_from_slice(&pkt_line(&[1u8]));
            out.extend_from_slice(&flush());
            return Ok(out);
        }
        let _ = before;
        kept
    };

    let entries: Vec<Entry> = entries
        .into_iter()
        .filter(|e| filter_keeps(e, filter, &wanted))
        .collect();
    let pack = write_pack_with(&entries, served.hash)?;

    // Side-band 1 carries the pack. Each chunk is a pkt-line whose first byte is the band number,
    // and a payload above 65515 bytes overflows the four hex digits that hold the length.
    //
    // `NAK` is the only line before the pack in a stateless-rpc v0 exchange. The symref a clone
    // needs to pick a branch travels in the advertisement, and this response does not repeat it:
    // repeating the refs here made git store refs/remotes/origin/main and leave HEAD on master,
    // which is the "remote HEAD refers to nonexistent ref" warning and an empty working tree.
    let mut out = Vec::new();
    // The negotiation lines first, then the answer. A client that sent `have`s and negotiated
    // multi_ack_detailed reads these to decide what is still missing; a client that did not asked for
    // none of it and was sent none.
    if !negotiation_acks.is_empty() {
        out.extend_from_slice(&negotiation_acks);
        if let Some(last) = have.last() {
            out.extend_from_slice(&pkt_line(format!("ACK {}\n", last).as_bytes()));
        }
    } else {
        out.extend_from_slice(&pkt_line(b"NAK\n"));
    }
    for chunk in pack.chunks(65500) {
        let mut payload = Vec::with_capacity(chunk.len() + 1);
        payload.push(1u8);
        payload.extend_from_slice(chunk);
        out.extend_from_slice(&pkt_line(&payload));
    }
    // Under side-band the stream ends with a band-1 packet carrying nothing, not a bare flush. A
    // client reads `0000` as the end of the pkt-line section and stops listening, so the pack it
    // received is never acknowledged and the clone reports that the remote has no commits.
    out.extend_from_slice(&pkt_line(&[1u8]));
    out.extend_from_slice(&flush());
    Ok(out)
}

/// What a push says it wants to do, one line per ref.
pub struct PushCommand {
    pub old: String,
    pub new: String,
    pub name: String,
}

/// Split a receive-pack body into the commands and the pack that follows them.
///
/// The body is pkt-lines up to a flush, then raw pack bytes. The pack has no length prefix and no
/// framing of its own, so everything after the flush belongs to it whether or not it starts with
/// `PACK`, and a body that ends at the flush carried no objects.
pub fn split_push(body: &[u8]) -> ZResult<(Vec<PushCommand>, Vec<u8>)> {
    let mut commands = Vec::new();
    let mut i = 0usize;
    loop {
        if i + 4 > body.len() {
            return Err(bad("a push ended before its flush".to_string()));
        }
        let len = std::str::from_utf8(&body[i..i + 4])
            .ok()
            .and_then(|h| usize::from_str_radix(h, 16).ok())
            .ok_or_else(|| bad("a push carried a length that is not hexadecimal".to_string()))?;
        if len == 0 {
            i += 4;
            break;
        }
        if i + len > body.len() {
            return Err(bad("a push carried a line longer than its body".to_string()));
        }
        let line = String::from_utf8_lossy(&body[i + 4..i + len]).to_string();
        i += len;
        // The first line carries the capabilities after a NUL, and they belong to the exchange
        // rather than to the ref.
        let line = line.split('\0').next().unwrap_or("").trim_end();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split(' ');
        let old = parts.next().unwrap_or("").to_string();
        let new = parts.next().unwrap_or("").to_string();
        let name = parts.next().unwrap_or("").to_string();
        if !is_oid(&old) || !is_oid(&new) || name.is_empty() {
            return Err(bad(format!(
                "a push named a ref in a shape that is not one: {}",
                line
            )));
        }
        // Refused before the ref is used to build a path. Without this a name of `../../x` or an
        // absolute one escapes the scratch repository and the push writes outside it.
        if !is_ref_name(&name) {
            return Err(bad(format!(
                "a push named a ref that is not a ref name: {:?}. It may not be empty, start with a \\
                 dot or a slash, contain `..` or a control character, or end with `.lock`.",
                name
            )));
        }
        commands.push(PushCommand { old, new, name });
    }
    Ok((commands, body[i..].to_vec()))
}

// Put a branch back to where it was before a push, and say what could not be done (#271).
//
// Three refusals in `receive_pack_scoped` reported `ng` and left the branch where the import had
// moved it: the branch scope, the path scope, and the stale `old` value. Only the approval refusal
// rolled anything back, and the comment on the path-scope refusal claimed it did "the same rollback
// a refused branch uses", which was the one thing it did not do. The result was a client told
// `! [remote rejected]` while the server kept the refused commit - the outcome a version control
// server must never produce.
//
// One function rather than four copies: the shapes differ only in whether the branch existed before,
// and copies of a rollback are how they came to disagree in the first place.
//
// Every failure is collected. A rollback that fails silently is worse than no rollback, because the
// report can then say the branch may have moved instead of pretending it did not.
fn rollback_branch(
    conn: &rusqlite::Connection,
    before: &[(String, Option<String>, Option<String>)],
    branch: &str,
) -> Vec<String> {
    let mut errs = Vec::new();
    let had = before
        .iter()
        .find(|(b, _, _)| b == branch)
        .and_then(|(_, _, id)| id.clone());
    match had {
        Some(prev) => {
            if let Err(e) = crate::store::set_branch_head(conn, branch, &prev) {
                errs.push(format!("restore head: {}", e));
            }
            // The tree must follow the head. Restoring the head alone leaves `branch_tree`
            // describing the refused commit, so `status` reports every file of that commit as
            // a local change - a branch whose tree contradicts its own head.
            if let Err(e) = crate::store::refresh_branch_tree(conn, branch) {
                errs.push(format!("restore tree: {}", e));
            }
        }
        // The push created the branch, so undoing the creation is the rollback.
        None => {
            if let Err(e) = conn.execute(
                "DELETE FROM branches WHERE name = ?1",
                rusqlite::params![branch],
            ) {
                errs.push(format!("drop branch: {}", e));
            }
            if let Err(e) = conn.execute(
                "DELETE FROM branch_tree WHERE branch = ?1",
                rusqlite::params![branch],
            ) {
                errs.push(format!("drop tree: {}", e));
            }
        }
    }
    errs
}

/// Whether a push would leave a branch without history it already has.
///
/// The receive-pack protocol has no force bit: git decides on the client whether a non-fast-forward
/// update may be sent, and the server only sees the `old` value the client claims and the `new` head
/// it asks for. A branch that already has a head may only move to a commit that contains it. A force
/// push is refused here the way git refuses one, and the refusal leaves the branch where it was.
/// A branch with no head has nothing to lose, so any commit is a fast-forward from nothing.
fn push_would_lose_history(
    conn: &rusqlite::Connection,
    old_head: Option<&str>,
    new_head: &str,
) -> ZResult<bool> {
    let Some(old) = old_head.filter(|old| !old.is_empty()) else {
        return Ok(false);
    };
    if old == new_head {
        return Ok(false);
    }
    Ok(!crate::store::is_ancestor(conn, old, new_head)?)
}

pub fn receive_pack_scoped(
    root: &std::path::Path,
    body: &[u8],
    allowed: Option<&dyn Fn(&str) -> bool>,
    grant: Option<&crate::transport::auth::Grant>,
    pusher: &str,
) -> ZResult<Vec<u8>> {
    let (commands, pack) = split_push(body)?;

    // Refused refs, remembered so the import's own branch creation can be undone. The import walks
    // the scratch repository's refs and creates a branch for each, so a forbidden branch was created
    // and left behind pointing at a commit the caller may not write to.
    let refused: Vec<String> = commands
        .iter()
        .filter(|c| match allowed {
            Some(permitted) => {
                let branch = c.name.strip_prefix("refs/heads/").unwrap_or(&c.name);
                !permitted(branch)
            }
            None => false,
        })
        .map(|c| {
            c.name
                .strip_prefix("refs/heads/")
                .unwrap_or(&c.name)
                .to_string()
        })
        .collect();
    if commands.is_empty() {
        return Ok(flush());
    }
    if pack.is_empty() {
        // A push with no objects is a ref deletion, or a move to a commit the server already holds.
        // Nothing to unpack, and git's own reader would reject an empty file.
        //
        // This path used to answer `ok` for every command without doing anything, which is the worst
        // answer a server can give: git printed `- [deleted] branch` and the branch was still there.
        // A deletion is now performed here, and only refs the caller may write are touched.
        let served = crate::transport::http::open_repo_for_serve(root)?;
        let before = served.refs;
        let mut out = pkt_line(b"unpack ok\n");
        for c in &commands {
            let branch = c.name.strip_prefix("refs/heads/").unwrap_or(&c.name);
            if refused.iter().any(|r| r == branch) {
                out.extend_from_slice(
                    pkt_line(
                        format!("ng {} this token may not write that branch\n", c.name).as_bytes(),
                    )
                    .as_slice(),
                );
                continue;
            }
            let zero = "0".repeat(40);
            if c.new == zero {
                // The client believes the branch holds `old`. Deleting something that moved on
                // would discard whatever arrived in between, so a mismatch is refused.
                let was = before
                    .iter()
                    .find(|(b, _)| b == branch)
                    .map(|(_, sha)| sha.clone());
                match was {
                    None => {
                        out.extend_from_slice(
                            pkt_line(
                                format!("ng {} no such branch on the server\n", c.name).as_bytes(),
                            )
                            .as_slice(),
                        );
                    }
                    Some(was) if c.old != zero && was != c.old => {
                        out.extend_from_slice(
                            pkt_line(
                                format!(
                                    "ng {} the branch moved on the server since the client last fetched\n",
                                    c.name
                                )
                                .as_bytes(),
                            )
                            .as_slice(),
                        );
                    }
                    Some(_) => {
                        let conn = crate::store::open_db(root)?;
                        // A repository with no branches holds history nothing points at. `status`
                        // reports "there are no branches yet" and every command that needs a branch
                        // refuses, which is a repository nobody can work in. Deleting the last
                        // branch is refused here, the way deleting the checked-out branch is refused
                        // locally.
                        let count: i64 =
                            conn.query_row("SELECT COUNT(*) FROM branches", [], |r| r.get(0))?;
                        if count <= 1 {
                            out.extend_from_slice(
                                pkt_line(
                                    format!(
                                        "ng {} this is the last branch; deleting it would leave a repository with no branch to work on\n",
                                        c.name
                                    )
                                    .as_bytes(),
                                )
                                .as_slice(),
                            );
                            continue;
                        }
                        conn.execute(
                            "DELETE FROM branches WHERE name = ?1",
                            rusqlite::params![branch],
                        )?;
                        conn.execute(
                            "DELETE FROM branch_tree WHERE branch = ?1",
                            rusqlite::params![branch],
                        )?;
                        crate::support::ops::record(&conn, "push delete", Some(&c.name), None)?;
                        out.extend_from_slice(&pkt_line(format!("ok {}\n", c.name).as_bytes()));
                    }
                }
                continue;
            }
            // Not a deletion and nothing to unpack: the client says the branch should point at
            // `c.new`, and claims the server already holds those objects (#440).
            //
            // This used to answer `ok` without looking, on the reasoning that a push carrying no
            // objects must be a move to a commit the server already has. That is the assumption the
            // client is allowed to be wrong about: a client whose own store disagrees, or a
            // hand-written request, claims a head the server has never seen, and the server answered
            // `ok <ref>` anyway while the branch stayed where it was. git then prints
            // `- [new branch]` and the next fetch shows the old head again.
            //
            // So the claim is checked: the target must already be a changeset here. `ng` is the honest
            // answer when it is not, and it is the answer git already knows how to report.
            let conn = crate::store::open_db(root)?;
            // The stale check the packed path already had (`c.old` must match what is there now).
            // Without it a push from a client whose view is behind overwrites nothing - the branch is
            // not moved - but gets `ok` and stops trying, and the skew is only discovered on the next
            // fetch. #440 counted this as the third missing gate.
            if c.old != zero {
                let was = before
                    .iter()
                    .find(|(b, _)| b == branch)
                    .map(|(_, sha)| sha.clone());
                if was.as_deref() != Some(c.old.as_str()) {
                    out.extend_from_slice(
                        pkt_line(
                            format!(
                                "ng {} the branch moved on the server since the client last fetched\n",
                                c.name
                            )
                            .as_bytes(),
                        )
                        .as_slice(),
                    );
                    continue;
                }
            }
            // The same mapping the packed path uses: the client names a git commit id, and the
            // changeset that carries it is the thing a branch head can point at
            // (`changesets.git_commit`). Looking in `changesets.id` here was the first draft of this
            // fix and it could never match: ids look like `csdeadbeefdead`, and the parser upstream
            // refuses anything that is not forty or sixty-four hex digits.
            let target: Option<String> = conn
                .query_row(
                    "SELECT id FROM changesets WHERE git_commit = ?1",
                    rusqlite::params![c.new],
                    |r| r.get(0),
                )
                .ok();
            match target {
                None => {
                    out.extend_from_slice(
                        pkt_line(
                            format!(
                                "ng {} the objects for {} are not here, and this push carried none\n",
                                c.name, c.new
                            )
                            .as_bytes(),
                        )
                        .as_slice(),
                    );
                }
                Some(id) => {
                    // A client can name a head the server holds and still be rewinding the branch:
                    // `old` matching says the client read the current head, not that the new one
                    // contains it. Without this rule a force push moved a branch to an older
                    // commit through this path and reported success.
                    let old_head = crate::store::branch_head(&conn, branch).ok().flatten();
                    if push_would_lose_history(&conn, old_head.as_deref(), &id)? {
                        let reason =
                            "this push is not a fast-forward; the branch would lose history";
                        out.extend_from_slice(
                            pkt_line(format!("ng {} {}\n", c.name, reason).as_bytes()).as_slice(),
                        );
                        crate::support::audit::local::push_refused(root, branch, pusher, reason);
                        continue;
                    }
                    // The branch is moved to it. Answering ok and leaving the old head in place is
                    // the same lie in a quieter form.
                    //
                    // `set_branch_head` plus `refresh_branch_tree`, not a bare UPDATE: the tree has to
                    // follow the head or every file of the new commit reads as a local change, which
                    // is what #271 was about on the refusing side.
                    crate::store::set_branch_head(&conn, branch, &id)?;
                    crate::store::refresh_branch_tree(&conn, branch)?;
                    crate::support::ops::record(&conn, "push move", Some(&c.name), Some(&c.new))?;
                    out.extend_from_slice(&pkt_line(format!("ok {}\n", c.name).as_bytes()));
                }
            }
        }
        out.extend_from_slice(&flush());
        return Ok(out);
    }

    let scratch = crate::support::scratch::scratch("gesta-push")?;
    let result = (|| -> ZResult<Vec<u8>> {
        std::fs::create_dir_all(&scratch)?;
        let init = std::process::Command::new("git")
            .arg("init")
            .arg("--bare")
            .arg("-q")
            .arg(&scratch)
            .output()
            .map_err(|e| bad(format!("a push needs git to unpack it: {}", e)))?;
        if !init.status.success() {
            return Err(bad(format!(
                "git could not prepare a scratch repository: {}",
                String::from_utf8_lossy(&init.stderr).trim()
            )));
        }

        // `index-pack` reads a pack from a file and writes the objects beside it. `--stdin` would
        // read from the process, and the pack is already in memory.
        let pack_file = scratch.join("objects").join("pack").join("incoming.pack");
        let pack_dir = scratch.join("objects").join("pack");
        std::fs::create_dir_all(&pack_dir)?;
        std::fs::write(&pack_file, &pack)?;
        // `index-pack` would leave the objects inside a pack, and the import reads loose objects. So
        // the pack is unpacked loose here. One extra write of the same bytes, and the alternative is
        // teaching the importer to walk a pack it did not write.
        let idx = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(&scratch)
            .arg("unpack-objects")
            .arg("-q")
            .stdin(std::process::Stdio::from(
                std::fs::File::open(&pack_file)
                    .map_err(|e| bad(format!("the pack a push sent could not be read: {}", e)))?,
            ))
            .output()
            .map_err(|e| bad(format!("a push needs git to unpack it: {}", e)))?;
        if !idx.status.success() {
            return Err(bad(format!(
                "the pack a push sent could not be read: {}",
                String::from_utf8_lossy(&idx.stderr).trim()
            )));
        }
        // The pack itself is not a loose object and the importer does not look at it.
        let _ = std::fs::remove_file(&pack_file);

        // A push sends a thin pack: the objects the server is already known to hold are left out,
        // and the pack names them as bases. Unpacking into an empty repository therefore fails with
        // a missing object that the client never sent. The existing history is exported into the
        // scratch first, so the bases are there when the new objects arrive.
        let conn = crate::store::open_db(root)?;
        if let Err(e) = crate::cli::git_bridge::export(&conn, &scratch, None) {
            return Err(bad(format!(
                "the server's own history could not be staged for a push: {}",
                e
            )));
        }

        // The refs have to be in the scratch repository before the import walks them, because the
        // import starts from branch heads rather than from a list of objects.
        //
        // Checked here as well as at the parse site. Two guards for one rule is deliberate: the parse
        // site is where a bad name is refused with a useful message, and this is the place that would
        // actually write outside the directory if the rule were ever relaxed or a second caller
        // appeared. The cost of the second check is one comparison per ref.
        let branch_dir = scratch.join("refs").join("heads");
        for c in &commands {
            let short = c.name.strip_prefix("refs/heads/").unwrap_or(&c.name);
            let ref_file = branch_dir.join(short);
            // `join` with an absolute path discards the prefix, so the result is compared against the
            // directory it is supposed to be in rather than trusted.
            if !ref_file.starts_with(&branch_dir) || !is_ref_name(short) {
                return Err(bad(format!(
                    "a push named a ref that would resolve outside the scratch repository: {:?}",
                    c.name
                )));
            }
            std::fs::create_dir_all(&branch_dir)?;
            std::fs::write(&ref_file, format!("{}\n", c.new))?;
        }

        // The client's `old` value is checked against the branch as it was before this push. Reading
        // it after the import would compare the client's expectation with the result of applying the
        // push, which always differs and rejects every push that is correct.
        // The branches the push names and the ones that already existed are different questions. A
        // refused push must not delete history, and the map of names in the request answers the
        // wrong one: it lists every ref the client offered, whether the server ever had it or not.
        let existed: Vec<String> = commands
            .iter()
            .map(|c| {
                c.name
                    .strip_prefix("refs/heads/")
                    .unwrap_or(&c.name)
                    .to_string()
            })
            .filter(|b| {
                conn.query_row(
                    "SELECT COUNT(*) FROM branches WHERE name = ?1",
                    rusqlite::params![b],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0)
                    > 0
            })
            .collect();

        // The git sha and the changeset id the branch pointed at. The id is what a refusal needs: the
        // import moves the branch as it creates changesets, so a gate that only refuses the `ok` line
        // leaves the branch where the import put it, and git reports a rejected push that landed.
        let before: Vec<(String, Option<String>, Option<String>)> = commands
            .iter()
            .map(|c| {
                let branch = c
                    .name
                    .strip_prefix("refs/heads/")
                    .unwrap_or(&c.name)
                    .to_string();
                let head = crate::store::branch_head(&conn, &branch).ok().flatten();
                let sha = head.as_ref().and_then(|id| {
                    conn.query_row(
                        "SELECT git_commit FROM changesets WHERE id = ?1",
                        rusqlite::params![id],
                        |r| r.get::<_, Option<String>>(0),
                    )
                    .ok()
                    .flatten()
                });
                (branch, sha, head)
            })
            .collect();

        crate::cli::git_bridge::import(&conn, &scratch, None)?;

        // A branch the import created for a refused ref did not exist before this push, so removing
        // it puts the repository back. Checking first whether the push created it is what keeps a
        // refused push to an existing branch from deleting that branch's history.
        for name in &refused {
            // Only a branch that did not exist before this push is removed. One that already existed
            // belongs to the repository, and a refused push to it must leave it alone.
            let existed_before = existed.iter().any(|b| b == name);
            if !existed_before {
                let _ = conn.execute(
                    "DELETE FROM branches WHERE name = ?1",
                    rusqlite::params![name],
                );
            }
        }

        // After the import every pushed commit has a changeset, so the branch can point at it.
        let mut out = pkt_line(b"unpack ok\n");
        for c in &commands {
            // Filled when a refusal could not be undone. A refusal is only honest if the branch really
            // did not move, so a failed rollback has to reach the client rather than a log.
            let mut rollback_errors: Vec<String> = Vec::new();
            let branch = c
                .name
                .strip_prefix("refs/heads/")
                .unwrap_or(&c.name)
                .to_string();

            // A token scoped to a path could still rewrite every branch. The branch is the part a
            // mistake costs the most to undo, so it is refused by name and the other refs in the
            // same push still apply.
            if let Some(permitted) = allowed {
                if !permitted(&branch) {
                    // The import moved this branch before the check ran, so a refusal that only sends
                    // `ng` leaves the token-scoped-out commit on the branch (#271).
                    rollback_errors = rollback_branch(&conn, &before, &branch);
                    let reason = if rollback_errors.is_empty() {
                        "this token may not write that branch".to_string()
                    } else {
                        format!(
                            "this token may not write that branch (and the branch could not be put \
                             back: {})",
                            rollback_errors.join("; ")
                        )
                    };
                    out.extend_from_slice(
                        pkt_line(format!("ng {} {}\n", c.name, reason).as_bytes()).as_slice(),
                    );
                    crate::support::audit::local::push_refused(root, &branch, pusher, &reason);
                    continue;
                }
            }
            let changeset: Option<String> = conn
                .query_row(
                    "SELECT id FROM changesets WHERE git_commit = ?1",
                    rusqlite::params![c.new],
                    |r| r.get(0),
                )
                .ok();

            // A path-scoped token was checked for the branch and never for the paths, so a token that
            // may write `docs/**` could push any file on any branch it was allowed to name. The paths
            // only exist once the import has run, which is why this check lands here rather than with
            // the branch check above; the rollback is the same one a refused branch uses, so a refusal
            // leaves the branch where it was.
            if let (Some(g), Some(cs)) = (grant, &changeset) {
                let written: Vec<String> = {
                    let mut v = Vec::new();
                    if let Ok(mut q) =
                        conn.prepare("SELECT path FROM changeset_files WHERE changeset_id = ?1")
                    {
                        if let Ok(rows) =
                            q.query_map(rusqlite::params![cs], |r| r.get::<_, String>(0))
                        {
                            for p in rows.flatten() {
                                v.push(p);
                            }
                        }
                    }
                    v
                };
                // An empty scope is unrestricted and `permits` answers true for every path, so this
                // refuses only when the token was actually narrowed.
                let outside: Vec<String> = written.into_iter().filter(|p| !g.permits(p)).collect();
                if !outside.is_empty() {
                    // The refusal went out as an `ng` line and left no audit entry, which is the one
                    // record that would show a token probing for what it can reach.
                    crate::support::audit::record_with(
                        root,
                        &crate::support::audit::Event {
                            who: pusher,
                            decision: crate::support::audit::Decision::PathRefused,
                            action: "push",
                            target: outside.first().map(|s| s.as_str()).unwrap_or(""),
                            reason: "path outside the scope",
                            remote: None,
                        },
                        None,
                    );
                    // The shared rollback, not a bare `UPDATE branches SET head` (#271).
                    //
                    // That statement moved the head and left `branch_tree` describing the refused
                    // commit, so the branch's tree contradicted its own head and every file of the
                    // refused commit read as a local change. It also covered only a branch that
                    // existed before: on a new branch the import's creation was never undone. And the
                    // error was discarded with `let _ =`, so a rollback that failed left the branch
                    // moved while the client was told it had been refused.
                    rollback_errors = rollback_branch(&conn, &before, &branch);
                    let reason = format!(
                        "this token may not write {} ({} of the pushed files are outside its path scope){}",
                        outside.first().map(|s| s.as_str()).unwrap_or(""),
                        outside.len(),
                        if rollback_errors.is_empty() {
                            String::new()
                        } else {
                            format!(
                                " (and the branch could not be put back: {})",
                                rollback_errors.join("; ")
                            )
                        }
                    );
                    out.extend_from_slice(
                        pkt_line(format!("ng {} {}\n", c.name, reason).as_bytes()).as_slice(),
                    );
                    continue;
                }
            }

            // A protected branch needs a sign-off from a credential other than the one pushing.
            // Checked here, after the import, because the approval names a changeset and the
            // changeset only exists once the objects have landed. A refusal leaves the branch where
            // it was: the row is reported `ng` and the history is not moved.
            if let Some(cs) = &changeset {
                let old = before
                    .iter()
                    .find(|(b, _, _)| b == &branch)
                    .and_then(|(_, _, id)| id.clone());
                if let Err(e) = crate::support::approval::check_push(
                    &conn,
                    &branch,
                    cs,
                    pusher,
                    Some(root),
                    old.as_deref(),
                ) {
                    // The import already moved the branch. Putting it back is what makes the refusal
                    // true: git prints `! [remote rejected]` and the branch is where it was.
                    let had = before
                        .iter()
                        .find(|(b, _, _)| b == &branch)
                        .and_then(|(_, _, id)| id.clone());
                    match had {
                        Some(prev) => {
                            // A rollback that fails silently leaves the branch moved while the client is
                            // told `! [remote rejected]`: the refusal is then a lie, and the store is in
                            // a state nobody knows about. The failures are collected rather than
                            // discarded so the report can say the branch may have moved.
                            if let Err(e) = crate::store::set_branch_head(&conn, &branch, &prev) {
                                rollback_errors.push(format!("restore head: {}", e));
                            }
                            if let Err(e) = crate::store::refresh_branch_tree(&conn, &branch) {
                                rollback_errors.push(format!("restore tree: {}", e));
                            }
                        }
                        // A push that created the branch: undo the creation.
                        None => {
                            if let Err(e) = conn.execute(
                                "DELETE FROM branches WHERE name = ?1",
                                rusqlite::params![branch],
                            ) {
                                rollback_errors.push(format!("drop branch: {}", e));
                            }
                            if let Err(e) = conn.execute(
                                "DELETE FROM branch_tree WHERE branch = ?1",
                                rusqlite::params![branch],
                            ) {
                                rollback_errors.push(format!("drop tree: {}", e));
                            }
                        }
                    }
                    let reason = if rollback_errors.is_empty() {
                        format!("{}", e)
                    } else {
                        format!(
                            "{} (and the branch could not be put back: {})",
                            e,
                            rollback_errors.join("; ")
                        )
                    };
                    out.extend_from_slice(
                        pkt_line(format!("ng {} {}\n", c.name, reason).as_bytes()).as_slice(),
                    );
                    crate::support::audit::local::push_refused(root, &branch, pusher, &reason);
                    continue;
                }
            }
            // The `old` value is what the client believed the branch held. If the server moved on
            // since, applying the push would silently discard whatever arrived in between, which is
            // the one outcome a version control server must never produce. A new branch sends zeros.
            let zero = "0".repeat(40);

            // A new id of all zeroes is a deletion. The `old` check below still runs first, so a
            // client deleting a branch it has not fetched is refused rather than deleting whatever
            // arrived in between.
            if c.new == zero {
                if c.old != zero {
                    let was = before
                        .iter()
                        .find(|(b, _, _)| b == &branch)
                        .and_then(|(_, sha, _)| sha.clone());
                    if let Some(was) = was {
                        if was != c.old {
                            out.extend_from_slice(
                                pkt_line(
                                    format!(
                                        "ng {} the branch moved on the server since the client last fetched\n",
                                        c.name
                                    )
                                    .as_bytes(),
                                )
                                .as_slice(),
                            );
                            continue;
                        }
                    }
                }
                let known: Option<String> = conn
                    .query_row(
                        "SELECT name FROM branches WHERE name = ?1",
                        rusqlite::params![branch],
                        |r| r.get(0),
                    )
                    .ok();
                if known.is_none() {
                    out.extend_from_slice(
                        pkt_line(
                            format!("ng {} no such branch on the server\n", c.name).as_bytes(),
                        )
                        .as_slice(),
                    );
                    continue;
                }
                let count: i64 =
                    conn.query_row("SELECT COUNT(*) FROM branches", [], |r| r.get(0))?;
                if count <= 1 {
                    out.extend_from_slice(
                        pkt_line(
                            format!(
                                "ng {} this is the last branch; deleting it would leave a repository with no branch to work on\n",
                                c.name
                            )
                            .as_bytes(),
                        )
                        .as_slice(),
                    );
                    continue;
                }
                conn.execute(
                    "DELETE FROM branches WHERE name = ?1",
                    rusqlite::params![branch],
                )?;
                // The derived tree goes with the branch: leaving it would make a branch created
                // later under the same name start from a tree nobody wrote.
                conn.execute(
                    "DELETE FROM branch_tree WHERE branch = ?1",
                    rusqlite::params![branch],
                )?;
                crate::support::ops::record(&conn, "push delete", Some(&c.name), None)?;
                out.extend_from_slice(&pkt_line(format!("ok {}\n", c.name).as_bytes()));
                continue;
            }
            if c.old != zero {
                let was = before
                    .iter()
                    .find(|(b, _, _)| b == &branch)
                    .and_then(|(_, sha, _)| sha.clone());
                if let Some(was) = was {
                    if was != c.old {
                        // The import already moved the branch to the stale push's commit, so refusing
                        // without a rollback kept the commit the client was told had been rejected
                        // (#271). Newer server work then fell off the branch: its changesets are still
                        // in the store, but nothing points at them, so the branch silently lost
                        // history that the server had accepted a moment earlier.
                        rollback_errors = rollback_branch(&conn, &before, &branch);
                        let reason = if rollback_errors.is_empty() {
                            "the branch moved on the server since the client last fetched"
                                .to_string()
                        } else {
                            format!(
                                "the branch moved on the server since the client last fetched (and \
                                 the branch could not be put back: {})",
                                rollback_errors.join("; ")
                            )
                        };
                        out.extend_from_slice(
                            pkt_line(format!("ng {} {}\n", c.name, reason).as_bytes()).as_slice(),
                        );
                        crate::support::audit::local::push_refused(root, &branch, pusher, &reason);
                        continue;
                    }
                }
            }
            match changeset {
                Some(id) => {
                    // The packed path needs the same rule as the empty one. The import has already
                    // landed the objects; the branch is still where it was, so the refusal costs
                    // only the unreachable objects a refused push leaves behind.
                    let old_head = before
                        .iter()
                        .find(|(b, _, _)| b == &branch)
                        .and_then(|(_, _, head)| head.clone());
                    if push_would_lose_history(&conn, old_head.as_deref(), &id)? {
                        let reason =
                            "this push is not a fast-forward; the branch would lose history";
                        out.extend_from_slice(
                            pkt_line(format!("ng {} {}\n", c.name, reason).as_bytes()).as_slice(),
                        );
                        crate::support::audit::local::push_refused(root, &branch, pusher, reason);
                        continue;
                    }
                    // A branch that does not exist yet is created by the push, which is what a
                    // client expects when it pushes a branch the server has never seen.
                    let known: Option<String> = conn
                        .query_row(
                            "SELECT name FROM branches WHERE name = ?1",
                            rusqlite::params![branch],
                            |r| r.get(0),
                        )
                        .ok();
                    if known.is_none() {
                        conn.execute(
                            "INSERT INTO branches(name, head, created_at, from_branch) VALUES(?1, NULL, ?2, NULL)",
                            rusqlite::params![branch, crate::support::clock::unix_now()],
                        )?;
                    }
                    crate::store::set_branch_head(&conn, &branch, &id)?;
                    crate::store::refresh_branch_tree(&conn, &branch)?;
                    // A push is where a branch moves for somebody else's work, which is the event
                    // an operator most wants in one place.
                    crate::support::audit::local::push(
                        root,
                        &branch,
                        pusher,
                        &format!("{} -> {}", c.old, c.new),
                    );
                    out.extend_from_slice(&pkt_line(format!("ok {}\n", c.name).as_bytes()));
                }
                None => {
                    out.extend_from_slice(
                        pkt_line(
                            format!("ng {} the commit was unpacked but not imported\n", c.name)
                                .as_bytes(),
                        )
                        .as_slice(),
                    );
                }
            }
        }
        out.extend_from_slice(&flush());
        Ok(out)
    })();
    let _ = std::fs::remove_dir_all(&scratch);
    result
}

/// What the server accepts, for a client that is about to push.
pub fn advertise_receive(root: &std::path::Path) -> ZResult<Vec<u8>> {
    let served = crate::transport::http::open_repo_for_serve(root)?;
    let format_capability = format!("object-format={}", served.hash.as_str());
    let zero_id = "0".repeat(served.hash.hex_len());
    let mut out = pkt_line(b"# service=git-receive-pack\n");
    out.extend_from_slice(&flush());

    let mut lines: Vec<(String, String)> = Vec::new();
    for (name, sha) in served.refs {
        lines.push((format!("refs/heads/{}", name), sha));
    }
    if lines.is_empty() {
        // A push to a repository with no branches still needs an advertisement, and git writes the
        // capabilities on a zero-id line when there is nothing to advertise. `ref_advertisement`
        // reads each entry as `(name, sha)` and writes `"{sha} {name}"`, so the fields go in that
        // order: the name is the literal `capabilities^{}` and the sha is the zero id. Handing them
        // over swapped put a NUL inside the sha field and made the client parse a ref called
        // `capabilities^{}` with no capabilities at all (#172).
        lines.push(("capabilities^{}".to_string(), zero_id));
    }
    // `delete-refs` is advertised because a push whose new id is all zeroes is a deletion and this
    // server now performs it. Advertising a capability the code does not honour is worse than not
    // advertising it: a client would send a deletion and be told the push succeeded.
    out.extend_from_slice(&ref_advertisement(
        &lines,
        &["report-status", "delete-refs", &format_capability],
    ));
    Ok(out)
}

#[cfg(test)]
mod tests;
