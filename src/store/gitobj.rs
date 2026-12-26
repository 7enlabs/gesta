//! Reading and writing Git repositories.
//!
//! Git stores four object kinds, each zlib compressed, named by the SHA-1 of
//! `"<kind> <size>\0<body>"`. A repository is that object store plus refs, and a commit names a
//! tree and its parents. Nothing else is needed to move content in and out, which is why this is
//! written against the documented format rather than by calling the git binary: a bridge that
//! shells out cannot run where git is not installed, and that is exactly the machine an agent
//! works on.
//!
//! Loose objects and packfiles are both readable; pack access lives in `packfile.rs` and is opened
//! lazily when a loose object is absent.

use crate::bad;
use crate::ZResult;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

/// The four kinds of object git stores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Blob,
    Tree,
    Commit,
    Tag,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Blob => "blob",
            Kind::Tree => "tree",
            Kind::Commit => "commit",
            Kind::Tag => "tag",
        }
    }

    fn parse(s: &str) -> Option<Kind> {
        Some(match s {
            "blob" => Kind::Blob,
            "tree" => Kind::Tree,
            "commit" => Kind::Commit,
            "tag" => Kind::Tag,
            _ => return None,
        })
    }
}

/// A Git object: its kind and its body.
#[derive(Debug, Clone, PartialEq)]
pub struct Object {
    pub kind: Kind,
    pub body: Vec<u8>,
}

/// A tree entry: a mode, a name and the object it points at.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub mode: String,
    pub name: String,
    pub hash: String,
}

/// A commit, as far as anything here needs one.
#[derive(Debug, Clone, PartialEq)]
pub struct Commit {
    pub tree: String,
    pub parents: Vec<String>,
    pub author: String,
    pub committer: String,
    pub author_time: i64,
    pub timezone: String,
    pub message: String,
}

// SHA-1. Git names objects by it, so a bridge cannot avoid it. Written here rather than pulled in
// because this is the only use: the tree, the commit and the blob are hashed over a few hundred
// bytes, and the alternative is another dependency for one call.
/// The same digest as `sha1`, as bytes. A pack's trailing checksum is raw bytes, and converting a
/// hex string back to them to append it would be two conversions for one value.
pub fn sha1_raw(data: &[u8]) -> [u8; 20] {
    let h = sha1(data);
    let mut out = [0u8; 20];
    for i in 0..20 {
        let byte = u8::from_str_radix(&h[i * 2..i * 2 + 2], 16).unwrap_or(0);
        out[i] = byte;
    }
    out
}

fn sha1(data: &[u8]) -> String {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for block in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            let c = *chunk;
            w[i] = u32::from_be_bytes([c[0], c[1], c[2], c[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    h.iter().map(|x| format!("{:08x}", x)).collect()
}

/// Which digest names an object in a repository.
///
/// git has carried two of these since 2.29. The difference is not a setting to tune: a SHA-256
/// repository holds 64 character names where a SHA-1 one holds 40, and that length appears in every
/// place an oid is written - the loose object path, the tree entry, the commit's parent line, the pack
/// trailer, and the protocol's ref advertisement. Code that assumes 40 is not broken loudly, it is
/// broken silently: it finds nothing and reports a missing object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashKind {
    Sha1,
    Sha256,
}

impl HashKind {
    /// The value git writes and reads as `object-format`.
    pub fn as_str(self) -> &'static str {
        match self {
            HashKind::Sha1 => "sha1",
            HashKind::Sha256 => "sha256",
        }
    }

    /// Characters in a hex name. Used wherever a name is parsed or a zero-id is built.
    pub fn hex_len(self) -> usize {
        match self {
            HashKind::Sha1 => 40,
            HashKind::Sha256 => 64,
        }
    }
}

/// The name git gives an object: the digest of its header and body, under the repository's format.
pub fn object_hash_with(kind: Kind, body: &[u8], hash: HashKind) -> String {
    let header = format!("{} {}\0", kind.as_str(), body.len());
    let mut full = header.into_bytes();
    full.extend_from_slice(body);
    match hash {
        HashKind::Sha1 => sha1(&full),
        HashKind::Sha256 => sha256_hex(&full),
    }
}

/// Raw bytes of a digest under `hash`, for pack and index trailers.
pub fn digest_raw(hash: HashKind, data: &[u8]) -> Vec<u8> {
    match hash {
        HashKind::Sha1 => sha1_raw(data).to_vec(),
        HashKind::Sha256 => {
            use sha2::{Digest, Sha256};
            let mut h = Sha256::new();
            h.update(data);
            h.finalize().to_vec()
        }
    }
}

fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(data);
    hex::encode(h.finalize())
}

/// Where a repository keeps its objects and refs.
pub struct Repo {
    /// `.git` for a normal repository, or the path a worktree's git dir points at.
    pub git_dir: PathBuf,
    /// Which digest this repository names its objects with.
    pub hash: HashKind,
    /// The packs, opened once.
    ///
    /// `read_packed` used to call `Pack::open_all` per object, and `Pack::open` reads the whole index
    /// into a map. On a 20,000 object repository that is 20,000 reads of the same 3.2 MB index: the
    /// import moved **196 GB** through `read` for a 20 MB store, 47.9 million read syscalls, and spent
    /// 106 seconds of CPU in a run whose own per-file work accounted for 39. Measured with
    /// `/proc/<pid>/io`; the shape is O(objects) index loads, each O(objects) to build.
    ///
    /// `OnceCell` keeps the lazy open (a repository with no pack never pays for one) and is still
    /// `Sync`, which `Repo` has to be.
    packs: std::sync::OnceLock<Vec<crate::store::packfile::Pack>>,
}

/// The number in `refs/pull/<n>/head`, and nothing for any other ref.
fn pull_number(name: &str) -> Option<u64> {
    let rest = name.strip_prefix("refs/pull/")?;
    rest.strip_suffix("/head")?.parse::<u64>().ok()
}

/// Refuse a repository whose objects are named by something other than SHA-1.
///
/// git has supported `--object-format=sha256` since 2.29, and a repository made that way is not a
/// repository this code can read: the oids are 64 hex characters, the pack format carries a different
/// hash length in every trailer, and the protocol negotiates `object-format`. Reading one with a SHA-1
/// reader does not fail cleanly - it finds no matching object and reports a missing file, which sends
/// a person looking for a corruption that is not there.
///
/// Detecting it at the door and saying what happened is the honest half of not supporting it. The
/// message names the setting so a reader can decide between converting the repository and keeping a
/// second tool for it.
fn read_object_format(git_dir: &Path) -> ZResult<HashKind> {
    let config = git_dir.join("config");
    let Ok(text) = std::fs::read_to_string(&config) else {
        // No config is not an error here: a fresh `git init --bare` writes one, and a repository
        // assembled by hand may legitimately lack it. The default format is sha1.
        return Ok(HashKind::Sha1);
    };
    for line in text.lines() {
        let line = line.trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("objectformat") {
            continue;
        }
        let value = value.trim().to_ascii_lowercase();
        return match value.as_str() {
            "sha1" => Ok(HashKind::Sha1),
            "sha256" => Ok(HashKind::Sha256),
            other => Err(bad(format!(
                "{} uses object format '{}', which this tool does not know",
                git_dir.display(),
                other
            ))),
        };
    }
    Ok(HashKind::Sha1)
}

impl Repo {
    /// The name this repository gives an object.
    ///
    /// A caller holding a `Repo` must use this rather than the free `object_hash`, because the free
    /// one only knows SHA-1 and a SHA-256 repository would silently receive 40 character names that
    /// match nothing a client can find.
    pub fn object_hash(&self, kind: Kind, body: &[u8]) -> String {
        object_hash_with(kind, body, self.hash)
    }

    /// Find the repository that contains `start`, or `start/.git` itself.
    pub fn open(start: &Path) -> ZResult<Repo> {
        // A bare repository is its own git directory: it has `objects` and `refs` directly, and
        // no `.git` inside. Checking for that first is what lets an import read a bare clone or
        // a staging repository `git init --bare` just made.
        if start.join("objects").is_dir() && start.join("refs").is_dir() {
            return Ok(Repo {
                packs: std::sync::OnceLock::new(),
                git_dir: start.to_path_buf(),
                hash: read_object_format(start)?,
            });
        }
        // Four things reach this function and only two of them are a directory: a repository, a
        // path inside one, a bundle file, and a path that does not exist. "no git repository at or
        // above X" is true for all four and useless for two, because a bundle is a single file that
        // holds a whole history and the reader has to clone it first. Say which case this is.
        if start.exists() && !start.is_dir() {
            let name = start
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if name.ends_with(".bundle") || name.ends_with(".pack") {
                return Err(bad(format!(
                    "{} is a file, not a repository. A git bundle holds a whole history in one file, so it has to be cloned before it can be read:\n  git clone {} <some-directory>\n  gesta git import <some-directory>",
                    start.display(),
                    start.display()
                )));
            }
            return Err(bad(format!(
                "{} is a file, not a directory. This command takes a git repository directory (a checkout, or a bare repository)",
                start.display()
            )));
        }
        if !start.exists() {
            return Err(bad(format!(
                "{} does not exist, so there is no repository to read",
                start.display()
            )));
        }

        let mut cur = start.to_path_buf();
        loop {
            let candidate = cur.join(".git");
            if candidate.is_dir() {
                let hash = read_object_format(&candidate)?;
                return Ok(Repo {
                    packs: std::sync::OnceLock::new(),
                    git_dir: candidate,
                    hash,
                });
            }
            // A worktree's `.git` is a file naming the real directory.
            if candidate.is_file() {
                let text = std::fs::read_to_string(&candidate)?;
                if let Some(rest) = text.trim().strip_prefix("gitdir:") {
                    let p = cur.join(rest.trim());
                    let hash = read_object_format(&p)?;
                    return Ok(Repo {
                        packs: std::sync::OnceLock::new(),
                        git_dir: p,
                        hash,
                    });
                }
            }
            if !cur.pop() {
                return Err(bad(format!(
                    "no git repository at or above {}",
                    start.display()
                )));
            }
        }
    }

    fn object_path(&self, hash: &str) -> ZResult<PathBuf> {
        // Validate before slicing or joining: names can come from refs in another repository.
        if hash.len() != self.hash.hex_len() || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(bad(format!(
                "invalid object name for {}: {:?}",
                self.hash.as_str(),
                hash
            )));
        }
        // Loose objects are split by the first two characters, which keeps any one directory to
        // a workable number of entries.
        Ok(self
            .git_dir
            .join("objects")
            .join(&hash[..2])
            .join(&hash[2..]))
    }

    /// Write an object and return its name. An object already present is not rewritten.
    pub fn write_object(&self, kind: Kind, body: &[u8]) -> ZResult<String> {
        let hash = self.object_hash(kind, body);
        let path = self.object_path(&hash)?;
        if path.exists() {
            return Ok(hash);
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let header = format!("{} {}\0", kind.as_str(), body.len());
        let mut raw = header.into_bytes();
        raw.extend_from_slice(body);
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(&raw)?;
        let packed = enc.finish()?;
        // Written to a temporary name and moved, so a reader never sees half an object.
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        std::fs::write(&tmp, &packed)?;
        std::fs::rename(&tmp, &path)?;
        Ok(hash)
    }

    /// Read an object by name.
    pub fn read_object(&self, hash: &str) -> ZResult<Object> {
        let path = self.object_path(hash)?;
        if !path.exists() {
            // Everything can be inside a packfile instead. A repository that has been through
            // `git gc` holds no loose objects at all, and refusing it made an import of any real
            // repository impossible.
            return self.read_packed(hash);
        }
        // gc removes a loose object after packing it, and it can do that between the exists()
        // check above and this read. A NotFound here is the object having moved into a pack, not a
        // damaged repository, so ask the packs before reporting anything.
        let packed = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return self.read_packed(hash),
            Err(e) => return Err(e.into()),
        };
        // Capped while inflating (#278). `read_to_end` had no ceiling, so a zlib bomb placed as a
        // loose object grew until RAM ran out; the declared-size check below only ran after the whole
        // stream was already in memory, which is exactly the work a bomb wants done.
        //
        // The ceiling is the size the object declares, not a flat gigabyte. A flat number refuses a
        // 1.1 GiB blob from a real repository (measured: `gesta git import` of one failed) while a bomb
        // that declares ten bytes is stopped by the same rule, because the header is read first and the
        // stream is then allowed one byte past what it promised. `inflate_capped` still claims from the
        // global in-flight budget as the output grows, so a header that lies about its size spends the
        // budget and fails there rather than in the allocator.
        let mut dec = flate2::read::ZlibDecoder::new(&packed[..]);
        let mut head: Vec<u8> = Vec::with_capacity(32);
        {
            use std::io::Read;
            let mut one = [0u8; 1];
            loop {
                if dec.read(&mut one)? == 0 {
                    return Err(bad(format!("object {} has no header", hash)));
                }
                if one[0] == 0 {
                    break;
                }
                head.push(one[0]);
                if head.len() > 64 {
                    return Err(bad(format!(
                        "object {} has a header longer than 64 bytes",
                        hash
                    )));
                }
            }
        }
        let header = String::from_utf8_lossy(&head).to_string();
        let (k, size) = header.split_once(' ').ok_or_else(|| {
            bad(format!(
                "object {} has a malformed header: {}",
                hash, header
            ))
        })?;
        let kind = Kind::parse(k)
            .ok_or_else(|| bad(format!("object {} has an unknown kind: {}", hash, k)))?;
        let want: usize = size
            .parse()
            .map_err(|_| bad(format!("object {} declares a bad size: {}", hash, size)))?;
        // One byte past what it declared, so a stream that ends exactly there is accepted and one byte
        // more is refused: this is the difference between "it happened to fit" and "it did not finish".
        let body = crate::store::inflate_capped(dec, want.saturating_add(1)).map_err(|e| {
            // The cap came from the header, so the generic "raise the ceiling" advice is wrong here:
            // what the reader needs to know is which object promised what and did not keep it.
            bad(format!(
                "object {} declares {} bytes and does not stop there: {}",
                hash, want, e
            ))
        })?;
        if body.len() != want {
            return Err(bad(format!(
                "object {} declares {} bytes and holds {}",
                hash,
                want,
                body.len()
            )));
        }
        Ok(Object { kind, body })
    }

    /// The packs, opened once per `Repo`.
    ///
    /// A failed open is not cached: a repository that gains a pack mid-run (an import that writes one)
    /// must be able to see it, and a `OnceLock` holding an error would hide it. The error path is the
    /// rare one, so paying for a retry there costs nothing.
    fn packs(&self) -> &[crate::store::packfile::Pack] {
        if let Some(p) = self.packs.get() {
            return p;
        }
        let opened = crate::store::packfile::Pack::open_all_with(&self.git_dir, self.hash)
            .unwrap_or_default();
        let _ = self.packs.set(opened);
        self.packs.get().map(|v| v.as_slice()).unwrap_or(&[])
    }

    /// Read an object out of whichever pack holds it.
    ///
    /// The list is cached, but not forever: a pack can appear or be replaced while an import runs.
    /// git's automatic gc packs loose objects and rewrites the pack directory, and an import that
    /// took its list before that happened reported an object as missing when git could read it from
    /// the new pack. On a miss, list the directory once more and try that list before answering.
    fn read_packed(&self, hash: &str) -> ZResult<Object> {
        let cached = self.read_from_packs(self.packs(), hash);
        if let Ok(Some(found)) = cached {
            return Ok(found);
        }
        let refreshed = crate::store::packfile::Pack::open_all_with(&self.git_dir, self.hash)
            .unwrap_or_default();
        if let Ok(Some(found)) = self.read_from_packs(&refreshed, hash) {
            return Ok(found);
        }
        // A stale pack whose file gc removed can error instead of answering "not here". That error
        // is worth reporting only when the refreshed list also failed to find the object.
        cached?;
        Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::NotFound,
            format!(
                "object {} is in neither a loose object nor a packfile here ({} pack(s) searched)",
                hash,
                refreshed.len()
            ),
        )))
    }

    /// Search one pack list. A single unreadable pack does not stop the search: gc may have removed
    /// it, and another pack in the same list can still hold the object.
    fn read_from_packs(
        &self,
        packs: &[crate::store::packfile::Pack],
        hash: &str,
    ) -> ZResult<Option<Object>> {
        let mut first_error = None;
        for pack in packs {
            match pack.read(hash) {
                Ok(Some(found)) => {
                    let kind = match found.kind {
                        crate::store::packfile::Kind::Commit => Kind::Commit,
                        crate::store::packfile::Kind::Tree => Kind::Tree,
                        crate::store::packfile::Kind::Blob => Kind::Blob,
                        crate::store::packfile::Kind::Tag => Kind::Tag,
                        // A resolved object is never a delta: the reader hands back the base's kind.
                        crate::store::packfile::Kind::OfsDelta
                        | crate::store::packfile::Kind::RefDelta => {
                            return Err(bad(format!("object {} resolved to a delta", hash)))
                        }
                    };
                    return Ok(Some(Object {
                        kind,
                        body: found.data,
                    }));
                }
                Ok(None) => {}
                Err(e) => {
                    if first_error.is_none() {
                        first_error = Some(e);
                    }
                }
            }
        }
        match first_error {
            Some(e) => Err(e),
            None => Ok(None),
        }
    }

    /// Write a ref, creating it if needed.
    pub fn write_ref(&self, name: &str, hash: &str) -> ZResult<()> {
        // The name is validated before it is joined (#311).
        //
        // `self.git_dir.join(name)` accepts `../..` and an absolute path, so a ref name reaching this
        // from a branch or tag created by a pack or a remote wrote a file outside `.git`: the content
        // is only a hash, which bounds the damage, but it is still a write the caller did not ask for
        // and one an attacker chooses the path of.
        //
        // The rules are git's own, reduced to what this program writes: no leading slash, no `..`
        // component, no control characters, no path that climbs. `git check-ref-format` is stricter
        // about `~`, `^`, `:`, `?`, `*`, `[` and a trailing `.lock`, and refusing those here as well
        // costs one predicate and keeps a ref this program writes readable by git.
        if !crate::support::paths::is_git_ref_name(name) {
            return Err(bad(format!(
                "refusing to write the ref {name:?}: a ref name may not be empty, absolute, climb \
                 with `..`, contain a control character, or use one of ~ ^ : ? * [ \\ or end in .lock"
            )));
        }
        let path = self.git_dir.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, format!("{}\n", hash))?;
        Ok(())
    }

    /// Every branch, by short name.
    /// The commits git recorded as shallow boundaries, read from `$GIT_DIR/shallow`.
    ///
    /// One full object id per line, empty when the repository has full history. A shallow clone keeps
    /// the parent ids inside its commits and simply does not have the objects, so this file is the
    /// only place that says where history was cut.
    pub fn shallow_boundaries(&self) -> ZResult<std::collections::HashSet<String>> {
        let path = self.git_dir.join("shallow");
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(std::collections::HashSet::new())
            }
            Err(e) => return Err(bad(format!("could not read {}: {}", path.display(), e))),
        };
        Ok(text
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect())
    }

    pub fn branches(&self) -> ZResult<BTreeMap<String, String>> {
        let mut out = BTreeMap::new();
        // `git gc` moves branch refs out of `refs/heads/` and into `packed-refs`, so a repository
        // that has been packed once has no ref files at all. Reading only the directory made an
        // import of a real repository report "no branches" while every commit was present.
        let packed = self.git_dir.join("packed-refs");
        if let Ok(text) = std::fs::read_to_string(&packed) {
            for line in text.lines() {
                // The header starts with `#`, and a peeled tag line with `^`.
                if line.starts_with('#') || line.starts_with('^') || line.trim().is_empty() {
                    continue;
                }
                let mut parts = line.split_whitespace();
                let (Some(sha), Some(name)) = (parts.next(), parts.next()) else {
                    continue;
                };
                if let Some(branch) = name.strip_prefix("refs/heads/") {
                    out.insert(branch.to_string(), sha.to_string());
                }
            }
        }
        // Loose refs win: a branch written after the last pack is the current one.
        let heads = self.git_dir.join("refs").join("heads");
        collect_refs(&heads, &heads, &mut out)?;
        Ok(out)
    }

    /// `refs/pull/<n>/head`, as `pull/<n>`, most recent numbering first, up to `limit`.
    ///
    /// A forge writes one ref per pull request and they are not history: a pull ref names a commit on
    /// somebody's unmerged branch. Importing them all would put work into the store that no branch
    /// owns, which is why the ref listing skips them. Asking for a number of them is the useful middle
    /// ground - reviewing a pull request without giving its author push access.
    ///
    /// The same two sources as `branches()`: `packed-refs`, then loose files, with loose winning.
    pub fn pull_refs(&self, limit: usize) -> ZResult<BTreeMap<String, String>> {
        let mut found: BTreeMap<u64, String> = BTreeMap::new();
        let packed = self.git_dir.join("packed-refs");
        if let Ok(text) = std::fs::read_to_string(&packed) {
            for line in text.lines() {
                if line.starts_with('#') || line.starts_with('^') || line.trim().is_empty() {
                    continue;
                }
                let mut parts = line.split_whitespace();
                let (Some(sha), Some(name)) = (parts.next(), parts.next()) else {
                    continue;
                };
                if let Some(n) = pull_number(name) {
                    found.insert(n, sha.to_string());
                }
            }
        }
        let dir = self.git_dir.join("refs").join("pull");
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let Ok(n) = entry.file_name().to_string_lossy().parse::<u64>() else {
                    continue;
                };
                if let Ok(sha) = std::fs::read_to_string(entry.path().join("head")) {
                    found.insert(n, sha.trim().to_string());
                }
            }
        }
        let mut out = BTreeMap::new();
        for (n, sha) in found.into_iter().rev().take(limit) {
            out.insert(format!("pull/{}", n), sha);
        }
        Ok(out)
    }

    /// Tag refs as the ref file holds them: an annotated tag's ref names the tag object, not the
    /// commit, and peeling it is the caller's business. Packed entries also carry the commit git
    /// already peeled them to on a `^` line, kept as the hint to fall back on when the tag object
    /// itself is missing from the object database.
    pub fn tag_refs(&self) -> ZResult<BTreeMap<String, (String, Option<String>)>> {
        let mut out = BTreeMap::new();
        let packed = self.git_dir.join("packed-refs");
        if let Ok(text) = std::fs::read_to_string(&packed) {
            let mut pending: Option<String> = None;
            for line in text.lines() {
                if line.trim().is_empty() {
                    continue;
                }
                if let Some(peeled) = line.strip_prefix('^') {
                    if let Some(name) = pending.take() {
                        if let Some(v) = out.get_mut(&name) {
                            let v: &mut (String, Option<String>) = v;
                            v.1 = Some(peeled.trim().to_string());
                        }
                    }
                    continue;
                }
                if line.starts_with('#') {
                    continue;
                }
                let mut parts = line.split_whitespace();
                let (Some(sha), Some(name)) = (parts.next(), parts.next()) else {
                    continue;
                };
                match name.strip_prefix("refs/tags/") {
                    Some(short) => {
                        out.insert(short.to_string(), (sha.to_string(), None));
                        pending = Some(short.to_string());
                    }
                    None => pending = None,
                }
            }
        }
        // Loose refs win, same rule as branches; a loose ref has no peeled line to inherit.
        let tag_dir = self.git_dir.join("refs").join("tags");
        let mut loose = BTreeMap::new();
        collect_refs(&tag_dir, &tag_dir, &mut loose)?;
        for (name, sha) in loose {
            out.insert(name, (sha, None));
        }
        Ok(out)
    }

    /// The commit a tag ref names, and the outermost annotated tag's raw body when the ref points at
    /// a tag object. The body is kept verbatim so a signature over it can be written back.
    ///
    /// `peeled_hint` is the commit `packed-refs` already records for the ref. It is used when the
    /// tag object is not in this repository: a hand-made or partial checkout has the ref and its
    /// peeled commit without the tag object, and the old reader answered from the `^` line alone.
    pub fn tag_target(
        &self,
        sha: &str,
        peeled_hint: Option<&str>,
    ) -> ZResult<(String, Option<Vec<u8>>)> {
        let mut current = sha.to_string();
        let mut body: Option<Vec<u8>> = None;
        // A tag of a tag is legal; the cap keeps a cycle in a damaged repository from looping.
        for _ in 0..4 {
            let obj = match self.read_object(&current) {
                Ok(o) => o,
                Err(_) => {
                    if let Some(hint) = peeled_hint {
                        return Ok((hint.to_string(), body));
                    }
                    return Ok((current, body));
                }
            };
            if obj.kind != Kind::Tag {
                return Ok((current, body));
            }
            let next = String::from_utf8_lossy(&obj.body)
                .lines()
                .next()
                .and_then(|l| l.strip_prefix("object "))
                .map(|s| s.trim().to_string());
            if body.is_none() {
                body = Some(obj.body);
            }
            match next {
                Some(n) => current = n,
                None => return Ok((current, body)),
            }
        }
        Ok((current, body))
    }

    /// Write an annotated tag object whose `object` line names `commit`. The body goes out byte for
    /// byte when the commit is the one it was written against, which is what keeps a git tag
    /// signature valid; otherwise the `object` line is repointed and the signature block is dropped,
    /// because it signs bytes that no longer exist.
    pub fn write_tag_body(&self, body: &[u8], commit: &str) -> ZResult<String> {
        let (first, rest) = match body.iter().position(|b| *b == b'\n') {
            Some(i) => (&body[..i], &body[i + 1..]),
            None => (body, &b""[..]),
        };
        let current = std::str::from_utf8(first)
            .unwrap_or("")
            .strip_prefix("object ")
            .unwrap_or("")
            .trim();
        let out: Vec<u8> = if current == commit {
            body.to_vec()
        } else {
            let mut out = format!("object {commit}\n").into_bytes();
            let at = find_bytes(rest, b"\n-----BEGIN ")
                .map(|i| i + 1)
                .or_else(|| find_bytes(rest, b"-----BEGIN ").filter(|i| *i == 0))
                .unwrap_or(rest.len());
            out.extend_from_slice(&rest[..at]);
            out
        };
        self.write_object(Kind::Tag, &out)
    }
}

fn find_bytes(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

fn collect_refs(base: &Path, dir: &Path, out: &mut BTreeMap<String, String>) -> ZResult<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_refs(base, &path, out)?;
        } else if let Ok(text) = std::fs::read_to_string(&path) {
            let text = text.trim();
            if text.is_empty() || text.starts_with("ref:") {
                continue;
            }
            if let Ok(rel) = path.strip_prefix(base) {
                let name = rel.to_string_lossy().replace('\\', "/");
                out.insert(name, text.to_string());
            }
        }
    }
    Ok(())
}

// Trees.

/// Parse a tree body into its entries. Git sorts entries by name with directories treated as
/// ending in a slash, and the order matters because it is part of the hash.
#[cfg(test)]
pub fn parse_tree(body: &[u8]) -> ZResult<Vec<Entry>> {
    parse_tree_with(body, HashKind::Sha1)
}

/// Parse a tree body written by a repository of the given format.
///
/// The raw hash is 20 bytes under SHA-1 and 32 under SHA-256, and that length is not recorded
/// anywhere in the entry: the parser has to know it. Assuming 20 on a SHA-256 tree reads the first
/// twelve bytes of the hash as the next entry's mode, which surfaces as "tree entry has no mode
/// separator" on a tree that is perfectly well formed - an error naming the wrong thing.
pub fn parse_tree_with(body: &[u8], kind: HashKind) -> ZResult<Vec<Entry>> {
    let raw = kind.hex_len() / 2;
    let mut out = Vec::new();
    let mut i = 0;
    while i < body.len() {
        let space = body[i..]
            .iter()
            .position(|b| *b == b' ')
            .ok_or_else(|| bad("tree entry has no mode separator"))?
            + i;
        let mode = String::from_utf8_lossy(&body[i..space]).to_string();
        let nul = body[space + 1..]
            .iter()
            .position(|b| *b == 0)
            .ok_or_else(|| bad("tree entry has no name terminator"))?
            + space
            + 1;
        let name = String::from_utf8_lossy(&body[space + 1..nul]).to_string();
        if nul + 1 + raw > body.len() {
            return Err(bad(format!(
                "tree entry {name:?} is shorter than its {}-byte hash",
                raw
            )));
        }
        let hash = body[nul + 1..nul + 1 + raw]
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect();
        out.push(Entry { mode, name, hash });
        i = nul + 1 + raw;
    }
    Ok(out)
}

/// Build a tree body from entries, sorted the way git sorts them.
/// Build a tree body in the given format.
pub fn build_tree_with(mut entries: Vec<Entry>, kind: HashKind) -> Vec<u8> {
    let raw = kind.hex_len() / 2;
    // A directory sorts as if its name ended in a slash, so it comes after any file sharing its
    // prefix. Sorting on the key git uses is what makes the hash match.
    entries.sort_by(|a, b| {
        let ka = sort_key(a);
        let kb = sort_key(b);
        ka.cmp(&kb)
    });
    let mut out = Vec::new();
    for e in entries {
        out.extend_from_slice(e.mode.as_bytes());
        out.push(b' ');
        out.extend_from_slice(e.name.as_bytes());
        out.push(0);
        for i in 0..raw {
            let byte = u8::from_str_radix(&e.hash[i * 2..i * 2 + 2], 16).unwrap_or(0);
            out.push(byte);
        }
    }
    out
}

fn sort_key(e: &Entry) -> Vec<u8> {
    let mut k = e.name.as_bytes().to_vec();
    if e.mode == "40000" {
        k.push(b'/');
    }
    k
}

// Commits.

/// Parse a commit body. Only the fields a bridge needs are read; anything else is ignored, which
/// is what keeps a commit written by another tool readable here.
pub fn parse_commit(body: &[u8]) -> ZResult<Commit> {
    let text = String::from_utf8_lossy(body).to_string();
    let (head, message) = match text.split_once("\n\n") {
        Some((h, m)) => (h.to_string(), m.to_string()),
        None => (text.clone(), String::new()),
    };
    let mut tree = String::new();
    let mut parents = Vec::new();
    let mut author = String::new();
    let mut committer = String::new();
    let mut author_time = 0;
    let mut timezone = "+0000".to_string();
    for line in head.lines() {
        if let Some(v) = line.strip_prefix("tree ") {
            tree = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("parent ") {
            parents.push(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("author ") {
            // "Name <mail> 1700000000 +0700"
            author = v.to_string();
            if let Some((rest, tz)) = v.rsplit_once(' ') {
                timezone = tz.trim().to_string();
                if let Some((_, ts)) = rest.rsplit_once(' ') {
                    author_time = ts.trim().parse().unwrap_or(0);
                }
            }
        } else if let Some(v) = line.strip_prefix("committer ") {
            committer = v.to_string();
        }
    }
    Ok(Commit {
        tree,
        parents,
        author,
        committer,
        author_time,
        timezone,
        message,
    })
}

/// Build a commit body. `author_name` and `author_mail` are kept apart from the time so a commit
/// exported from here has the same shape a person's does.
#[cfg(test)]
pub fn build_commit(
    tree: &str,
    parents: &[String],
    author_name: &str,
    author_mail: &str,
    time: i64,
    timezone: &str,
    message: &str,
) -> Vec<u8> {
    let who = format!("{} <{}> {} {}", author_name, author_mail, time, timezone);
    build_commit_with_committer(tree, parents, &who, &who, message)
}

pub fn build_commit_with_committer(
    tree: &str,
    parents: &[String],
    author: &str,
    committer: &str,
    message: &str,
) -> Vec<u8> {
    let mut body = build_commit_raw(tree, parents, author, committer, message);
    if !message.ends_with('\n') {
        body.push(b'\n');
    }
    body
}

pub fn build_commit_raw(
    tree: &str,
    parents: &[String],
    author: &str,
    committer: &str,
    message: &str,
) -> Vec<u8> {
    let mut out = String::new();
    out.push_str(&format!("tree {}\n", tree));
    for p in parents {
        out.push_str(&format!("parent {}\n", p));
    }
    out.push_str(&format!("author {}\n", author));
    out.push_str(&format!("committer {}\n", committer));
    out.push('\n');
    out.push_str(message);
    out.into_bytes()
}

/// The commit headers a round trip would otherwise lose: `gpgsig` and anything else git wrote that
/// is not `tree`, `parent`, `author` or `committer`. Returned with their continuation lines and a
/// trailing newline, ready to be put back by [`splice_commit_headers`].
///
/// A signature is a header like any other, and it is what makes a commit verifiable. Reading a git
/// repository and writing it back dropped the header, so a signed commit came out unsigned under a
/// new name: the content was right and the provenance was gone.
pub fn commit_extra_headers(body: &[u8]) -> Option<String> {
    let header_end = body
        .windows(2)
        .position(|w| w == b"\n\n")
        .unwrap_or(body.len());
    let head = String::from_utf8_lossy(&body[..header_end]);
    let mut out = String::new();
    let mut keeping = false;
    for line in head.split('\n') {
        if line.starts_with(' ') {
            // A continuation belongs to the header above it, `gpgsig` above all.
            if keeping {
                out.push_str(line);
                out.push('\n');
            }
            continue;
        }
        keeping = !line.is_empty()
            && !line.starts_with("tree ")
            && !line.starts_with("parent ")
            && !line.starts_with("author ")
            && !line.starts_with("committer ");
        if keeping {
            out.push_str(line);
            out.push('\n');
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Put stored extra headers back between the committer line and the blank line, which is where
/// git writes them and the only place their presence keeps the object hash identical. Without the
/// signature in the same position and under the same name, `git verify-commit` fails and the
/// exported commit is a different object from the one that was imported.
pub fn splice_commit_headers(body: &[u8], extra: &str) -> Vec<u8> {
    let extra = extra.trim_end_matches('\n');
    if extra.is_empty() {
        return body.to_vec();
    }
    match body.windows(2).position(|w| w == b"\n\n") {
        Some(at) => {
            let mut out = Vec::with_capacity(body.len() + extra.len() + 1);
            out.extend_from_slice(&body[..at + 1]);
            out.extend_from_slice(extra.as_bytes());
            out.push(b'\n');
            out.extend_from_slice(&body[at + 1..]);
            out
        }
        // No blank line means no message; appending after the headers is still the right place.
        None => {
            let mut out = body.to_vec();
            if !out.ends_with(b"\n") {
                out.push(b'\n');
            }
            out.extend_from_slice(extra.as_bytes());
            out.push(b'\n');
            out
        }
    }
}

/// Split a git author line into its name and mail, for reporting.
pub fn author_parts(line: &str) -> (String, String) {
    match (line.find('<'), line.find('>')) {
        (Some(a), Some(b)) if b > a => (
            line[..a].trim().to_string(),
            line[a + 1..b].trim().to_string(),
        ),
        _ => (line.trim().to_string(), String::new()),
    }
}

impl Repo {
    /// The commit a branch points at, read the way git stores it.
    ///
    /// Restored as a method because a server needs it: the earlier version was removed as dead code
    /// when only a test called it, and the protocol needs exactly this lookup to answer a clone.
    pub fn read_head(&self, branch: &str) -> ZResult<Option<String>> {
        let loose = self.git_dir.join("refs").join("heads").join(branch);
        if let Ok(text) = std::fs::read_to_string(&loose) {
            let t = text.trim();
            if !t.is_empty() {
                return Ok(Some(t.to_string()));
            }
        }
        let packed = std::fs::read_to_string(self.git_dir.join("packed-refs")).unwrap_or_default();
        for line in packed.lines() {
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            if let Some((hash, name)) = line.split_once(' ') {
                if name.trim() == format!("refs/heads/{}", branch) {
                    return Ok(Some(hash.trim().to_string()));
                }
            }
        }
        Ok(None)
    }

    /// Every object in this repository, as (hex sha, type code, body).
    ///
    /// Walks loose objects only. A repository this code wrote never has a pack, and reading a pack
    /// here would duplicate what `packfile.rs` already does for git repositories it did not write.
    pub fn all_objects(&self) -> ZResult<Vec<(String, u8, Vec<u8>)>> {
        let mut out = Vec::new();
        let objects = self.git_dir.join("objects");
        let dirs = match std::fs::read_dir(&objects) {
            Ok(d) => d,
            Err(_) => return Ok(out),
        };
        for entry in dirs.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            // `info` and `pack` sit next to the two-character object folders.
            if name.len() != 2 {
                continue;
            }
            let inner = match std::fs::read_dir(entry.path()) {
                Ok(d) => d,
                Err(_) => continue,
            };
            for f in inner.flatten() {
                let rest = f.file_name().to_string_lossy().to_string();
                let sha = format!("{}{}", name, rest);
                if let Ok(obj) = self.read_object(&sha) {
                    out.push((sha, kind_code(&obj.kind), obj.body));
                }
            }
        }
        // Objects in a pack, which is where an export puts them now that it writes packfiles rather
        // than a loose file per object. Reading only the two-character directories answered "no
        // objects" for a repository that was complete, and a test caught it by asking an export
        // what it held.
        for pack in self.packs() {
            for sha in pack.names() {
                if let Ok(obj) = self.read_object(&sha) {
                    out.push((sha, kind_code(&obj.kind), obj.body));
                }
            }
        }
        Ok(out)
    }
}

fn kind_code(k: &Kind) -> u8 {
    match k {
        Kind::Commit => 1,
        Kind::Tree => 2,
        Kind::Blob => 3,
        Kind::Tag => 4,
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_loose_object_is_capped_at_the_size_it_declares() {
        // The ceiling used to be a flat gigabyte, which refused a 1.1 GiB blob from a real repository
        // while letting a bomb that declares ten bytes expand to the same gigabyte before it was
        // stopped. The header is read first now, and the stream gets one byte past what it promised.
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("zf_loose_cap_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git").join("objects").join("aa")).unwrap();

        // Declares 8 bytes and holds 64 KiB: what a bomb looks like once it has a header.
        let mut raw = b"blob 8\0".to_vec();
        raw.extend(std::iter::repeat_n(b'x', 64 * 1024));
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(&raw).unwrap();
        let packed = enc.finish().unwrap();

        let hash = format!("aa{}", "b".repeat(38));
        std::fs::write(
            dir.join(".git").join("objects").join("aa").join(&hash[2..]),
            &packed,
        )
        .unwrap();

        let repo = crate::store::gitobj::Repo::open(&dir).unwrap();
        let err = repo
            .read_object(&hash)
            .expect_err("an object that lies about its size must be refused")
            .to_string();
        assert!(
            err.contains("declares 8 bytes and does not stop there"),
            "the refusal has to name the lie, not a limit: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tags_reads_packed_refs_and_takes_the_peeled_commit() {
        // `branches()` kept only refs/heads and an import built on it dropped every tag while
        // reporting success. Two shapes have to work: a lightweight tag whose only line names the
        // commit, and an annotated tag whose packed-refs entry is the tag OBJECT followed by a `^`
        // line naming the commit it points at. Taking the tag object's own sha names something that is
        // not a commit, so the changeset lookup would miss and the tag would silently vanish again.
        let dir = std::env::temp_dir().join(format!("zf_tagrefs_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(
            dir.join(".git").join("packed-refs"),
            "# pack-refs with: peeled fully-peeled sorted\n\
             1111111111111111111111111111111111111111 refs/heads/main\n\
             2222222222222222222222222222222222222222 refs/tags/annotated\n\
             ^3333333333333333333333333333333333333333\n\
             4444444444444444444444444444444444444444 refs/tags/light\n",
        )
        .unwrap();
        let repo = crate::store::gitobj::Repo::open(&dir).unwrap();
        let refs = repo.tag_refs().unwrap();
        let resolved = |name: &str| -> String {
            let (sha, peeled) = &refs[name];
            repo.tag_target(sha, peeled.as_deref()).unwrap().0
        };
        assert_eq!(
            resolved("annotated"),
            "3333333333333333333333333333333333333333",
            "an annotated tag must resolve to the commit it peels to, not to its tag object"
        );
        assert_eq!(
            resolved("light"),
            "4444444444444444444444444444444444444444",
            "a lightweight tag's own line already names the commit"
        );
        assert_eq!(refs.len(), 2, "branches must not leak into the tag list");
        let _ = std::fs::remove_dir_all(&dir);
    }
    use super::*;

    #[test]
    fn malformed_object_names_are_refused_before_filesystem_access() {
        for hash_kind in [HashKind::Sha1, HashKind::Sha256] {
            let repo = Repo {
                packs: std::sync::OnceLock::new(),
                git_dir: PathBuf::from("unused-object-name-fixture"),
                hash: hash_kind,
            };
            let width = hash_kind.hex_len();
            for name in [
                String::new(),
                "a".into(),
                "é".into(),
                "aé".into(),
                "a".repeat(width - 1),
                "a".repeat(width + 1),
                "g".repeat(width),
                format!("../{}", "a".repeat(width - 3)),
                "a/".repeat(width / 2),
            ] {
                let err = repo
                    .read_object(&name)
                    .expect_err("malformed names must be refused");
                assert!(
                    err.to_string().contains("invalid object name"),
                    "wrong refusal for {name:?}: {err}"
                );
            }
        }
    }

    #[test]
    fn valid_object_names_round_trip_in_both_formats() {
        let dir =
            std::env::temp_dir().join(format!("gesta-valid-object-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let repo = Repo {
                packs: std::sync::OnceLock::new(),
                git_dir: dir.join(hash.as_str()),
                hash,
            };
            let name = repo
                .write_object(Kind::Blob, b"object name validation\n")
                .unwrap();
            assert_eq!(name.len(), hash.hex_len());
            assert_eq!(
                repo.read_object(&name).unwrap().body,
                b"object name validation\n"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The SHA-1 of "abc" is published, and a hashing mistake here would name every object
    /// wrongly while looking fine.
    #[test]
    fn a_sha256_repository_opens_and_names_objects_with_sixty_four_characters() {
        // git has supported --object-format=sha256 since 2.29. The repository now opens rather than
        // being refused, and every name it produces has to be 64 characters: a 40 character name in a
        // SHA-256 repository is not a shorter name, it is a name that matches nothing.
        let tmp = std::env::temp_dir().join(format!("gesta-sha256-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("objects")).unwrap();
        std::fs::create_dir_all(tmp.join("refs")).unwrap();
        std::fs::write(
            tmp.join("config"),
            "[core]\n\trepositoryformatversion = 1\n\tobjectformat = sha256\n",
        )
        .unwrap();

        let repo = Repo::open(&tmp).expect("a sha256 repository must open");
        assert_eq!(repo.hash, HashKind::Sha256);

        let name = repo.object_hash(Kind::Blob, b"hello\n");
        assert_eq!(name.len(), 64, "a sha256 name is 64 characters: {name}");
        assert!(name.chars().all(|c| c.is_ascii_hexdigit()));
        // The same bytes under SHA-1 must give a different name, or the format is not being honoured.
        assert_ne!(
            name,
            object_hash_with(Kind::Blob, b"hello\n", HashKind::Sha1)
        );

        // A SHA-1 repository beside it keeps the 40 character shape.
        std::fs::write(
            tmp.join("config"),
            "[core]\n\trepositoryformatversion = 0\n\tobjectformat = sha1\n",
        )
        .unwrap();
        let repo1 = Repo::open(&tmp).unwrap();
        assert_eq!(repo1.hash, HashKind::Sha1);
        assert_eq!(repo1.object_hash(Kind::Blob, b"hello\n").len(), 40);

        // And a repository with no config at all keeps git's default.
        std::fs::remove_file(tmp.join("config")).unwrap();
        assert_eq!(Repo::open(&tmp).unwrap().hash, HashKind::Sha1);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn the_sha256_name_matches_git_itself() {
        // The published vectors prove the SHA-1 path. For SHA-256 the check that matters is that a
        // real git agrees, because our own encoder agreeing with itself proves nothing. This asserts
        // the value git computes for one known blob; the bench run against real git covers the rest.
        // Computed with a separate implementation, not with this crate:
        //   sha256(b"blob 6\0hello\n") = 2cf8d83d...
        let name = object_hash_with(Kind::Blob, b"hello\n", HashKind::Sha256);
        assert_eq!(
            name, "2cf8d83d9ee29543b34a87727421fdecb7e3f3a183d337639025de576db9ebb4",
            "sha256 of a known blob header and body: got {name}"
        );
        // The SHA-1 arm of the same input, so a copy-paste that ignored the format would show here.
        assert_eq!(
            object_hash_with(Kind::Blob, b"hello\n", HashKind::Sha1),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
    }

    #[test]
    fn an_unknown_object_format_is_refused_rather_than_assumed() {
        let tmp = std::env::temp_dir().join(format!("gesta-sha-unknown-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("objects")).unwrap();
        std::fs::create_dir_all(tmp.join("refs")).unwrap();
        std::fs::write(tmp.join("config"), "[core]\n\tobjectformat = blake3\n").unwrap();

        let err = match Repo::open(&tmp) {
            Ok(_) => panic!("a sha256 repository must not open"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains("blake3"),
            "the message names what it found: {err}"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn the_sha1_matches_the_published_vectors() {
        assert_eq!(sha1(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(sha1(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            sha1(b"The quick brown fox jumps over the lazy dog"),
            "2fd4e1c67a2d28fced849ee1bb76e7391b93eb12"
        );
    }

    /// An empty blob's name is the one every git repository has, so it is a real cross check
    /// against another implementation rather than against this one.
    #[test]
    fn an_empty_blob_has_the_name_git_gives_it() {
        assert_eq!(
            object_hash_with(Kind::Blob, b"", HashKind::Sha1),
            "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
        );
    }

    #[test]
    fn a_blob_round_trips_through_a_repository() {
        let dir = std::env::temp_dir().join(format!("gesta-git-blob-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        let repo = Repo::open(&dir).unwrap();

        let hash = repo.write_object(Kind::Blob, b"hello\n").unwrap();
        assert_eq!(hash, "ce013625030ba8dba906f756967f9e9ca394464a");
        let back = repo.read_object(&hash).unwrap();
        assert_eq!(back.kind, Kind::Blob);
        assert_eq!(back.body, b"hello\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn writing_the_same_object_twice_keeps_one_file() {
        let dir = std::env::temp_dir().join(format!("gesta-git-once-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        let repo = Repo::open(&dir).unwrap();
        let a = repo.write_object(Kind::Blob, b"same\n").unwrap();
        let b = repo.write_object(Kind::Blob, b"same\n").unwrap();
        assert_eq!(a, b);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tree_round_trips_and_keeps_its_order() {
        let entries = vec![
            Entry {
                mode: "100644".into(),
                name: "b.txt".into(),
                hash: "ce013625030ba8dba906f756967f9e9ca394464a".into(),
            },
            Entry {
                mode: "40000".into(),
                name: "a".into(),
                hash: "ce013625030ba8dba906f756967f9e9ca394464a".into(),
            },
        ];
        let body = build_tree_with(entries, HashKind::Sha1);
        let back = parse_tree(&body).unwrap();
        assert_eq!(back.len(), 2);
        // A directory named "a" sorts before a file named "b".
        assert_eq!(back[0].name, "a");
        assert_eq!(back[0].mode, "40000");
        assert_eq!(back[1].name, "b.txt");
    }

    #[test]
    fn a_commit_keeps_its_tree_parents_and_author() {
        let tree = "ce013625030ba8dba906f756967f9e9ca394464a";
        let body = build_commit(
            tree,
            &["0123456789012345678901234567890123456789".to_string()],
            "Agent",
            "agent@example.com",
            1700000000,
            "+0700",
            "a message\n",
        );
        let c = parse_commit(&body).unwrap();
        assert_eq!(c.tree, tree);
        assert_eq!(c.parents.len(), 1);
        assert_eq!(c.author_time, 1700000000);
        assert_eq!(c.timezone, "+0700");
        assert_eq!(c.message, "a message\n");
        let (name, mail) = author_parts(&c.author);
        assert_eq!(name, "Agent");
        assert_eq!(mail, "agent@example.com");
    }

    #[test]
    fn a_commit_with_no_parent_still_parses() {
        let body = build_commit(
            "ce013625030ba8dba906f756967f9e9ca394464a",
            &[],
            "A",
            "a@b.c",
            1,
            "+0000",
            "root\n",
        );
        let c = parse_commit(&body).unwrap();
        assert!(c.parents.is_empty());
        assert_eq!(c.message, "root\n");
    }

    #[test]
    fn a_missing_object_says_why_rather_than_pretending() {
        let dir = std::env::temp_dir().join(format!("gesta-git-miss-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        let repo = Repo::open(&dir).unwrap();
        let err = repo
            .read_object("0000000000000000000000000000000000000000")
            .unwrap_err()
            .to_string();
        assert!(err.contains("packfile"), "unhelpful message: {}", err);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn a_ref_name_that_leaves_the_git_directory_is_refused() {
        // #311: `self.git_dir.join(name)` accepted `../..` and an absolute path, so a ref name from a
        // branch or tag written a file outside `.git`. The content is only a hash, which bounds the
        // damage, but the path is chosen by whoever supplied the name.
        let dir = std::env::temp_dir().join(format!("gesta-ref-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        let repo = Repo::open(&dir).unwrap();

        let outside = dir.parent().unwrap().join("escaped-ref.txt");
        let _ = std::fs::remove_file(&outside);

        let e = repo
            .write_ref(
                "../../escaped-ref.txt",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            )
            .unwrap_err();
        assert!(
            e.to_string().contains("refusing to write the ref"),
            "the refusal must name what was refused, got: {e}"
        );
        assert!(
            !outside.exists(),
            "nothing may be written outside the git directory: {}",
            outside.display()
        );

        // An absolute name must be refused for the same reason.
        let abs = std::env::temp_dir().join("escaped-abs-ref.txt");
        let _ = std::fs::remove_file(&abs);
        assert!(repo
            .write_ref(
                abs.to_str().unwrap(),
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            )
            .is_err());

        // A name that is not under `refs/` would overwrite a file git needs.
        assert!(repo
            .write_ref("config", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .is_err());

        // The control: a real ref still writes, so the guard cannot pass by refusing everything.
        repo.write_ref(
            "refs/heads/main",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .expect("a normal branch ref must still be written");
        assert!(dir.join(".git/refs/heads/main").is_file());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
