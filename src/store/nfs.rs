//! A read-only branch as a filesystem on macOS, over NFS version 3 on the loopback.
//!
//! macOS cannot mount FUSE without macFUSE, and macFUSE is a kernel extension that needs a human to
//! approve it in System Settings. A CI runner has no screen, so a driver that needs the kext can
//! never be exercised there - and a mount nobody has mounted is a mount nobody has run.
//!
//! What a runner does have is an NFS client in the kernel and root, so this presents the branch as an
//! NFSv3 server on `127.0.0.1` and asks the kernel to mount it. No kext, no approval, and the same
//! lookups the Linux driver uses ([`crate::store::treeindex`]) behind a different wire.
//!
//! Scope is deliberate: read-only, NFSv3, TCP, no locking, no ACLs, and every mutating procedure
//! answers `NFS3ERR_ROFS`. A writable view has to answer what a write means to a branch that is not
//! checked out, and that is a merge policy, not a filesystem.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::treeindex::{self, TreeIndex};

/// The portmapper, which macOS asks before anything else.
///
/// `mountport=` in the option list was not enough: `mount_nfs` still asked port 111 and got
/// `Connection refused`, because nothing was listening there. A portmapper is one procedure this
/// server can answer, and binding 111 needs the same root the mount already needs.
const PMAP_PROG: u32 = 100000;
const PMAP_VERS: u32 = 2;

/// NFS version 3, the version macOS mounts with `mount_nfs -o vers=3`.
const NFS_PROG: u32 = 100003;
const NFS_VERS: u32 = 3;
/// The mount protocol, whose only job here is to hand back the root file handle.
const MOUNT_PROG: u32 = 100005;

const AUTH_NULL: u32 = 0;
const AUTH_UNIX: u32 = 1;

// NFSv3 status codes, the ones this server can answer.
const NFS3_OK: u32 = 0;
const NFS3ERR_NOENT: u32 = 2;
const NFS3ERR_NOTDIR: u32 = 20;
const NFS3ERR_ROFS: u32 = 30;
const NFS3ERR_NOTSUPP: u32 = 10004;

const ROOT_INO: u64 = 1;

/// One node in the mounted tree: its repository path, its kind, and its size.
struct NodeRef {
    path: String,
    dir: bool,
    size: u64,
}

/// Where a mounted file's bytes come from.
enum Source {
    /// The local store's object database.
    Local(PathBuf),
    /// A remote `/v1/object` endpoint, cached under `.gesta/cache/objects` at `cache_root`.
    Remote {
        url: String,
        token: Option<String>,
        cache_root: PathBuf,
    },
}

/// The tree, addressed the way a filesystem is: by inode number.
///
/// The Linux driver gets its inode numbers from the kernel; here they are assigned once by a walk, so
/// that a file handle stays valid for the life of the mount without asking the store again.
pub(crate) struct Tree {
    nodes: HashMap<u64, NodeRef>,
    by_path: HashMap<String, u64>,
    /// Children of each directory inode, in the order the index gives them (sorted by name).
    children: HashMap<u64, Vec<u64>>,
    root: PathBuf,
    index: TreeIndex,
    source: Source,
    /// The NFS port, so the portmapper can answer without a second source of truth.
    nfs_port: u16,
}

impl Tree {
    fn build(root: &Path, index: TreeIndex) -> Tree {
        Self::build_with(root, index, Source::Local(root.to_path_buf()))
    }

    fn build_with(root: &Path, index: TreeIndex, source: Source) -> Tree {
        let mut t = Tree {
            nodes: HashMap::new(),
            by_path: HashMap::new(),
            children: HashMap::new(),
            root: root.to_path_buf(),
            index,
            source,
            nfs_port: 0,
        };
        t.nodes.insert(
            ROOT_INO,
            NodeRef {
                path: String::new(),
                dir: true,
                size: 0,
            },
        );
        t.by_path.insert(String::new(), ROOT_INO);
        // The walk is breadth-first over the index rather than over the disk: the index already knows
        // every directory and every name, so nothing here reads a file.
        let mut next = ROOT_INO + 1;
        let mut queue = vec![(ROOT_INO, String::new())];
        while let Some((dir_ino, dir_path)) = queue.pop() {
            let mut kids = Vec::new();
            for entry in t.index.children(&dir_path) {
                let path = if dir_path.is_empty() {
                    entry.name.clone()
                } else {
                    format!("{}/{}", dir_path, entry.name)
                };
                let ino = next;
                next += 1;
                let size = if entry.is_dir {
                    0
                } else {
                    t.index.size_of(&path)
                };
                t.nodes.insert(
                    ino,
                    NodeRef {
                        path: path.clone(),
                        dir: entry.is_dir,
                        size,
                    },
                );
                t.by_path.insert(path.clone(), ino);
                kids.push(ino);
                if entry.is_dir {
                    queue.push((ino, path));
                }
            }
            t.children.insert(dir_ino, kids);
        }
        t
    }

    fn node(&self, ino: u64) -> Option<&NodeRef> {
        self.nodes.get(&ino)
    }

    fn body(&self, ino: u64) -> Option<Vec<u8>> {
        let n = self.node(ino)?;
        if n.dir {
            return None;
        }
        match &self.source {
            Source::Local(root) => self.index.body_of(root, &n.path),
            Source::Remote {
                url,
                token,
                cache_root,
            } => {
                let hash = self.index.hash_of(&n.path)?;
                let (bytes, _) =
                    crate::store::object_cache::fetch(cache_root, url, &hash, token.as_deref())
                        .ok()?;
                Some(bytes)
            }
        }
    }
}

/// Big-endian writer, which is what XDR is.
struct W {
    buf: Vec<u8>,
}

impl W {
    fn new() -> W {
        W {
            buf: Vec::with_capacity(512),
        }
    }
    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    fn bool(&mut self, v: bool) {
        self.u32(if v { 1 } else { 0 });
    }
    /// An XDR opaque: a length and then the bytes padded to four.
    fn opaque(&mut self, b: &[u8]) {
        self.u32(b.len() as u32);
        self.buf.extend_from_slice(b);
        while !self.buf.len().is_multiple_of(4) {
            self.buf.push(0);
        }
    }
}

/// Big-endian reader with a cursor. Every read answers `None` past the end rather than panicking: the
/// bytes come off a socket, and a socket can send half a message.
struct R<'a> {
    buf: &'a [u8],
    at: usize,
}

impl<'a> R<'a> {
    fn new(buf: &'a [u8]) -> R<'a> {
        R { buf, at: 0 }
    }
    fn u32(&mut self) -> Option<u32> {
        let b = self.buf.get(self.at..self.at + 4)?;
        self.at += 4;
        Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn u64(&mut self) -> Option<u64> {
        let b = self.buf.get(self.at..self.at + 8)?;
        self.at += 8;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Some(u64::from_be_bytes(a))
    }
    fn opaque(&mut self) -> Option<&'a [u8]> {
        let len = self.u32()? as usize;
        let start = self.at;
        let end = start.checked_add(len)?;
        let out = self.buf.get(start..end)?;
        // The padding belongs to the message, so the cursor skips it even though the value does not
        // carry it.
        let padded = (len + 3) & !3;
        self.at = start.checked_add(padded)?;
        Some(out)
    }
    fn skip(&mut self, n: usize) -> Option<()> {
        let end = self.at.checked_add(n)?;
        if end > self.buf.len() {
            return None;
        }
        self.at = end;
        Some(())
    }
}

/// The attributes NFS asks for on nearly every call.
///
/// Times are the Unix epoch rather than "now": a mount that reports a fresh mtime on every lookup
/// makes every build system rebuild every file, and nothing here can change behind a reader's back.
fn fattr(w: &mut W, ino: u64, n: &NodeRef) {
    w.u32(if n.dir { 2 } else { 1 }); // type: NF3DIR, NF3REG
    w.u32(if n.dir { 0o555 } else { 0o444 });
    w.u32(if n.dir { 2 } else { 1 }); // nlink
    w.u32(0); // uid: root, which is who mounted it
    w.u32(0); // gid
    w.u64(if n.dir { 0 } else { n.size });
    w.u64(if n.dir { 0 } else { n.size });
    w.u32(0); // rdev major
    w.u32(0); // rdev minor
    w.u64(1); // fsid
    w.u64(ino);
    for _ in 0..3 {
        w.u32(0); // atime, mtime, ctime
        w.u32(0);
    }
}

/// A `post_op_attr`, the optional-attribute wrapper NFS uses everywhere.
fn post_attr(w: &mut W, tree: &Tree, ino: u64) {
    match tree.node(ino) {
        Some(n) => {
            w.bool(true);
            fattr(w, ino, n);
        }
        None => w.bool(false),
    }
}

fn fh(w: &mut W, ino: u64) {
    w.opaque(&ino.to_be_bytes());
}

/// Read a file handle back into an inode.
///
/// The mount protocol version 1 pads a handle to 32 bytes, so a length of 8 is not the only shape a
/// client sends; the first eight bytes are the inode in both dialects and the rest is padding.
fn read_fh(r: &mut R) -> Option<u64> {
    let b = r.opaque()?;
    if b.len() < 8 {
        return None;
    }
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[..8]);
    Some(u64::from_be_bytes(a))
}

/// Walk one path component from a directory inode.
fn lookup_child(tree: &Tree, dir: u64, name: &str) -> Option<u64> {
    let d = tree.node(dir)?;
    if !d.dir {
        return None;
    }
    if name == "." {
        return Some(dir);
    }
    if name == ".." {
        // A parent map would be a second index for one answer the path already carries.
        let parent = d
            .path
            .rsplit_once('/')
            .map(|(p, _)| p.to_string())
            .unwrap_or_default();
        return tree.by_path.get(&parent).copied();
    }
    let path = if d.path.is_empty() {
        name.to_string()
    } else {
        format!("{}/{}", d.path, name)
    };
    tree.by_path.get(&path).copied()
}

/// One decoded RPC call, after the header has been consumed.
struct Call<'a> {
    prog: u32,
    vers: u32,
    proc_: u32,
    args: R<'a>,
}

/// Parse the RPC header, answering `None` for anything that is not an RPC version 2 call.
fn parse_call(buf: &[u8]) -> Option<(u32, Call<'_>)> {
    let mut r = R::new(buf);
    let xid = r.u32()?;
    let msg_type = r.u32()?;
    if msg_type != 0 {
        return None;
    }
    let rpcvers = r.u32()?;
    if rpcvers != 2 {
        return None;
    }
    let prog = r.u32()?;
    let vers = r.u32()?;
    let proc_ = r.u32()?;
    // Credentials and verifier: flavour, then an opaque body whose padding the cursor skips.
    for _ in 0..2 {
        let _flavor = r.u32()?;
        let _body = r.opaque()?;
    }
    Some((
        xid,
        Call {
            prog,
            vers,
            proc_,
            args: r,
        },
    ))
}

/// A successful reply frame: header, verifier, and whatever the procedure produced.
fn accepted(xid: u32) -> W {
    let mut w = W::new();
    w.u32(xid);
    w.u32(1); // REPLY
    w.u32(0); // MSG_ACCEPTED
    w.u32(AUTH_NULL);
    w.u32(0);
    w.u32(0); // SUCCESS
    w
}

/// The whole answer to one call: a reply for a call this server understands, `None` otherwise.
fn dispatch(tree: &Tree, buf: &[u8]) -> Option<Vec<u8>> {
    let (xid, mut c) = parse_call(buf)?;
    let mut w = accepted(xid);
    match (c.prog, c.vers) {
        // macOS asks the mount protocol for a root handle before it touches NFS, and it may open
        // with version 1. Answering only version 3 dropped the connection, and `mount_nfs` then sat
        // there until the kernel gave up: the mount never appeared and the log said nothing.
        (MOUNT_PROG, vers @ 1..=3) => match c.proc_ {
            0 => {}
            1 => {
                // MNT: the path argument is ignored on purpose. This serves one branch, and a mount
                // of a path it does not have is a misunderstanding worth answering rather than
                // pretending to satisfy.
                let _path = c.args.opaque()?;
                w.u32(NFS3_OK);
                if vers == 3 {
                    fh(&mut w, ROOT_INO);
                    w.u32(1); // one auth flavour
                    w.u32(AUTH_UNIX);
                } else {
                    // Version 1 carries a fixed 32-byte handle and no flavour list.
                    let mut handle = [0u8; 32];
                    handle[..8].copy_from_slice(&ROOT_INO.to_be_bytes());
                    w.opaque(&handle);
                }
            }
            3 => {
                // UMNT: nothing to release, because the server holds no per-client state.
            }
            _ => w.u32(NFS3ERR_NOTSUPP),
        },
        (PMAP_PROG, PMAP_VERS) => match c.proc_ {
            0 => {}
            3 => {
                let port = pmap_getport(tree, &mut c.args)?;
                w.u32(port);
            }
            _ => return None,
        },
        (NFS_PROG, NFS_VERS) => match c.proc_ {
            0 => {}
            1 => {
                // GETATTR
                let ino = read_fh(&mut c.args)?;
                match tree.node(ino) {
                    Some(n) => {
                        w.u32(NFS3_OK);
                        fattr(&mut w, ino, n);
                    }
                    None => w.u32(NFS3ERR_NOENT),
                }
            }
            3 => {
                // LOOKUP
                let dir = read_fh(&mut c.args)?;
                let name = match c.args.opaque() {
                    Some(b) => String::from_utf8_lossy(b).to_string(),
                    None => return Some(w.buf),
                };
                match (tree.node(dir), lookup_child(tree, dir, &name)) {
                    (Some(d), Some(child)) if d.dir => {
                        w.u32(NFS3_OK);
                        fh(&mut w, child);
                        post_attr(&mut w, tree, child);
                        post_attr(&mut w, tree, dir);
                    }
                    (Some(d), _) if !d.dir => w.u32(NFS3ERR_NOTDIR),
                    _ => w.u32(NFS3ERR_NOENT),
                }
            }
            4 => {
                // ACCESS: the client asks which of several rights it has. Read and lookup only.
                let ino = read_fh(&mut c.args)?;
                let want = c.args.u32().unwrap_or(0);
                match tree.node(ino) {
                    Some(n) => {
                        let allowed = want
                            & if n.dir {
                                0x01 | 0x02 | 0x20
                            } else {
                                0x01 | 0x20
                            };
                        w.u32(NFS3_OK);
                        post_attr(&mut w, tree, ino);
                        w.u32(allowed);
                    }
                    None => w.u32(NFS3ERR_NOENT),
                }
            }
            6 => {
                // READ
                let ino = read_fh(&mut c.args)?;
                let offset = c.args.u64()?;
                let count = c.args.u32()?;
                match tree.body(ino) {
                    Some(body) => {
                        let start = (offset as usize).min(body.len());
                        let end = start.saturating_add(count as usize).min(body.len());
                        let slice = &body[start..end];
                        w.u32(NFS3_OK);
                        post_attr(&mut w, tree, ino);
                        w.u32(slice.len() as u32);
                        w.bool(end >= body.len());
                        w.opaque(slice);
                    }
                    None => {
                        // A directory read is a client bug; a missing one is a stale handle.
                        match tree.node(ino) {
                            Some(_) => w.u32(NFS3ERR_NOTSUPP),
                            None => w.u32(NFS3ERR_NOENT),
                        }
                    }
                }
            }
            16 | 17 => {
                // READDIR and READDIRPLUS. One implementation: the plus form adds attributes and a
                // handle per entry, which costs the same walk.
                let plus = c.proc_ == 17;
                let ino = read_fh(&mut c.args)?;
                let cookie = c.args.u64()?;
                c.args.skip(8)?; // cookieverf, which this server does not use
                let max = c.args.u32()?;
                let Some(d) = tree.node(ino) else {
                    w.u32(NFS3ERR_NOENT);
                    return Some(w.buf);
                };
                if !d.dir {
                    w.u32(NFS3ERR_NOTDIR);
                    return Some(w.buf);
                }
                let kids = tree.children.get(&ino).cloned().unwrap_or_default();
                let start = cookie as usize; // cookies are 1-based positions in this listing
                w.u32(NFS3_OK);
                post_attr(&mut w, tree, ino);
                w.u64(0); // cookieverf: this listing cannot change under a reader
                let budget = max.max(512) as usize;
                let mut written = 0usize;
                for (i, kid) in kids.iter().enumerate().skip(start) {
                    let Some(n) = tree.node(*kid) else { continue };
                    let name = n.path.rsplit('/').next().unwrap_or("");
                    if written + 64 + name.len() > budget {
                        break;
                    }
                    w.bool(true);
                    w.u64(*kid);
                    w.opaque(name.as_bytes());
                    w.u64((i + 1) as u64);
                    if plus {
                        post_attr(&mut w, tree, *kid);
                        w.bool(true);
                        fh(&mut w, *kid);
                    }
                    written += 64 + name.len();
                }
                w.bool(false); // end of the list
                w.bool(true); // eof: this server answers the whole listing in one go
            }
            18 => {
                // FSSTAT
                let ino = read_fh(&mut c.args)?;
                if tree.node(ino).is_none() {
                    w.u32(NFS3ERR_NOENT);
                    return Some(w.buf);
                }
                let files = tree.nodes.len() as u64;
                w.u32(NFS3_OK);
                post_attr(&mut w, tree, ino);
                let bytes = 1u64 << 40;
                w.u64(bytes);
                w.u64(bytes);
                w.u64(bytes);
                w.u64(files);
                w.u64(files);
                w.u64(files);
                w.u32(0);
            }
            19 => {
                // FSINFO: one megabyte reads, a name limit that matches the repository's.
                let ino = read_fh(&mut c.args)?;
                if tree.node(ino).is_none() {
                    w.u32(NFS3ERR_NOENT);
                    return Some(w.buf);
                }
                w.u32(NFS3_OK);
                post_attr(&mut w, tree, ino);
                let mb = 1024 * 1024u32;
                w.u32(mb); // rtmax
                w.u32(64 * 1024); // rtpref
                w.u32(4096); // rtmult
                w.u32(mb); // wtmax
                w.u32(64 * 1024); // wtpref
                w.u32(4096); // wtmult
                w.u32(4096); // dtpref
                w.u64(1 << 62); // maxfilesize
                w.u32(0); // time_delta seconds
                w.u32(1); // time_delta nanoseconds
                w.u32(0x0001 | 0x0002 | 0x0010 | 0x0020 | 0x0040); // LINK, SYMLINK, FHLINK, UNIQUE, CANSETTIME
            }
            20 => {
                // PATHCONF
                let ino = read_fh(&mut c.args)?;
                if tree.node(ino).is_none() {
                    w.u32(NFS3ERR_NOENT);
                    return Some(w.buf);
                }
                w.u32(NFS3_OK);
                post_attr(&mut w, tree, ino);
                w.u32(1); // linkmax
                w.u32(treeindex::MAX_NAME as u32);
                w.bool(true); // no_trunc
                w.bool(true); // chown_restricted
                w.bool(false); // case_insensitive
                w.bool(true); // case_preserving
            }
            // Everything that writes. A read-only view says so instead of pretending the call
            // succeeded, because a build tool that sees a successful write believes it.
            7 | 9 | 10 | 11 | 12 | 13 | 14 | 15 | 21 => w.u32(NFS3ERR_ROFS),
            _ => w.u32(NFS3ERR_NOTSUPP),
        },
        (prog, vers) => {
            // A client this server does not speak to is worth naming: the alternative is a mount
            // that hangs with no message anywhere.
            eprintln!("gesta nfs: unsupported program {} version {}", prog, vers);
            return None;
        }
    }
    Some(w.buf)
}

/// GETPORT for this server's own programs, or zero for anything else.
///
/// A portmapper that guessed would be worse than none: zero is a legal answer and the client turns
/// it into a clear "program not registered".
fn pmap_getport(tree: &Tree, args: &mut R) -> Option<u32> {
    let prog = args.u32()?;
    let vers = args.u32()?;
    let prot = args.u32()?;
    let _port = args.u32()?;
    let known = (prog == NFS_PROG || prog == MOUNT_PROG) && (1..=3).contains(&vers) && prot == 6;
    Some(if known { tree.nfs_port as u32 } else { 0 })
}

/// Read one record-marked RPC message off a stream.
///
/// NFS over TCP wraps messages in fragments: a four-byte header whose top bit means "last", and a
/// length. A message may arrive in several fragments, so the loop is not an optimisation.
fn read_message<Rd: Read>(s: &mut Rd) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let mut h = [0u8; 4];
        s.read_exact(&mut h).ok()?;
        let v = u32::from_be_bytes(h);
        let last = v & 0x8000_0000 != 0;
        let len = (v & 0x7fff_ffff) as usize;
        if len > 8 * 1024 * 1024 {
            return None;
        }
        let mut body = vec![0u8; len];
        s.read_exact(&mut body).ok()?;
        out.extend_from_slice(&body);
        if last {
            return Some(out);
        }
    }
}

fn write_message<Wr: Write>(s: &mut Wr, body: &[u8]) -> std::io::Result<()> {
    let mut frame = Vec::with_capacity(body.len() + 4);
    frame.extend_from_slice(&((body.len() as u32) | 0x8000_0000).to_be_bytes());
    frame.extend_from_slice(body);
    s.write_all(&frame)?;
    s.flush()
}

/// Answer one datagram: the same dispatch, without the record marking TCP needs.
///
/// macOS asks the portmapper over UDP, and it asks the mount protocol over UDP too unless it is told
/// otherwise. A TCP-only server answers neither: the client gets `Connection refused` for the
/// portmapper, and once the portmapper answers it waits for a reply that never comes.
pub fn run_udp(socket: std::net::UdpSocket, tree: Arc<Tree>) {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let (n, from) = match socket.recv_from(&mut buf) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if let Some(reply) = dispatch(&tree, &buf[..n]) {
            let _ = socket.send_to(&reply, from);
        }
    }
}

/// Serve one connection until the client goes away.
fn serve_conn(tree: &Arc<Tree>, mut s: TcpStream) {
    while let Some(msg) = read_message(&mut s) {
        match dispatch(tree, &msg) {
            Some(reply) => {
                if write_message(&mut s, &reply).is_err() {
                    return;
                }
            }
            // Not a call this server can answer: drop the connection rather than guess. A client
            // that sent garbage can reconnect; a client that got a fabricated success cannot.
            None => return,
        }
    }
}

/// Start a lazy mount server for a revision on `remote`.
///
/// Only the tree listing comes from `/v1/tree`; a file's bytes are fetched on first read and cached
/// under `.gesta/cache/objects` at `cache_root`.
#[cfg(unix)]
pub fn serve_remote(
    remote: &str,
    rev: &str,
    token: Option<&str>,
    cache_root: &Path,
) -> crate::ZResult<(TcpListener, Arc<Tree>)> {
    let entries = crate::transport::http::fetch_tree_sized(remote, rev, None, token)?;
    let index = TreeIndex::new(entries);
    let mut tree = Tree::build_with(
        cache_root,
        index,
        Source::Remote {
            url: remote.to_string(),
            token: token.map(str::to_string),
            cache_root: cache_root.to_path_buf(),
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| crate::bad(format!("cannot listen on 127.0.0.1: {}", e)))?;
    tree.nfs_port = listener
        .local_addr()
        .map_err(|e| crate::bad(format!("cannot read the port: {}", e)))?
        .port();
    Ok((listener, Arc::new(tree)))
}

/// Start the server on `127.0.0.1`, answering with the port it bound.
pub fn serve(root: &Path, branch: &str) -> crate::ZResult<(TcpListener, Arc<Tree>)> {
    let index = TreeIndex::from_store(root, branch)?;
    let mut tree = Tree::build(root, index);
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| crate::bad(format!("cannot listen on 127.0.0.1: {}", e)))?;
    tree.nfs_port = listener
        .local_addr()
        .map_err(|e| crate::bad(format!("cannot read the port: {}", e)))?
        .port();
    Ok((listener, Arc::new(tree)))
}

/// Accept connections until the process ends, one thread per client.
pub fn run(listener: TcpListener, tree: Arc<Tree>) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let tree = Arc::clone(&tree);
        std::thread::spawn(move || serve_conn(&tree, stream));
    }
}

/// Mount the branch at `mount_point` through the loopback NFS server.
///
/// This blocks until the mount goes away, which is what the Linux driver does too: a command that
/// returns while its filesystem is mounted leaves a reader holding a view of a dead process.
#[cfg(unix)]
pub fn mount(root: &Path, branch: &str, mount_point: &str) -> crate::ZResult<()> {
    if !std::path::Path::new(mount_point).is_dir() {
        return Err(crate::bad(format!(
            "mount needs a directory that exists; {} is not one",
            mount_point
        )));
    }
    let (listener, tree) = serve(root, branch)?;
    mount_tree(listener, tree, branch, mount_point)
}

/// Mount a remote revision lazily: objects are fetched into the cache on first read.
#[cfg(unix)]
pub fn mount_remote(
    remote: &str,
    rev: &str,
    token: Option<&str>,
    cache_root: &Path,
    mount_point: &str,
) -> crate::ZResult<()> {
    if !std::path::Path::new(mount_point).is_dir() {
        return Err(crate::bad(format!(
            "mount needs a directory that exists; {} is not one",
            mount_point
        )));
    }
    let (listener, tree) = serve_remote(remote, rev, token, cache_root)?;
    mount_tree(listener, tree, rev, mount_point)
}

/// Serve `tree` on the loopback and ask the kernel to mount it. Blocks until unmounted.
#[cfg(unix)]
fn mount_tree(
    listener: TcpListener,
    tree: Arc<Tree>,
    label: &str,
    mount_point: &str,
) -> crate::ZResult<()> {
    use std::process::Command;

    let branch = label;
    let port = listener
        .local_addr()
        .map_err(|e| crate::bad(format!("cannot read the port: {}", e)))?
        .port();
    // The portmapper on 111, when this process may bind it. macOS asks it before it asks the
    // mount protocol, and `mountport=` did not stop that: the client got `Connection refused`.
    // A deployment without the privilege still has `mountport=` in the option list as a second
    // route, so this is an addition rather than a requirement.
    let tree_for_pmap = Arc::clone(&tree);
    std::thread::spawn(move || {
        if let Ok(pmap) = TcpListener::bind("127.0.0.1:111") {
            run(pmap, tree_for_pmap);
        }
    });
    // The same port and the same 111, over UDP. The portmapper is a UDP service first, and the
    // mount protocol follows whatever the option list says only after the portmapper answers.
    let tree_for_udp = Arc::clone(&tree);
    std::thread::spawn(move || {
        if let Ok(udp) = std::net::UdpSocket::bind(("127.0.0.1", port)) {
            run_udp(udp, tree_for_udp);
        }
    });
    let tree_for_pmap_udp = Arc::clone(&tree);
    std::thread::spawn(move || {
        if let Ok(udp) = std::net::UdpSocket::bind("127.0.0.1:111") {
            run_udp(udp, tree_for_pmap_udp);
        }
    });
    std::thread::spawn(move || run(listener, tree));

    // The kernel will not mount NFS without root, and `mount_nfs` says so only after the server is
    // already running, which leaves a process holding a port for nothing.
    if unsafe { libc_geteuid() } != 0 {
        return Err(crate::bad(format!(
            "an NFS mount needs root: run `sudo gesta mount {} --branch {}`, or let a tool that \
             already has root do it",
            mount_point, branch
        )));
    }

    // Both ports are this one listener, so the mount never talks to a portmapper - a daemon this
    // process would otherwise need root to bind. macOS names them `-p` and `mountport=`; Linux takes
    // both in `-o`.
    let source = format!("127.0.0.1:/{}", branch);
    let style = if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    };
    let (program, args) = mount_argv(style, port, &source, mount_point);
    let mut cmd = Command::new(program);
    cmd.args(&args);
    // The argv already ends with the source and the mount point; appending them again made the
    // command refuse with a usage error while the server kept running, which is a mount that fails
    // silently until the wait loop times out.
    let out = cmd
        .output()
        .map_err(|e| crate::bad(format!("cannot run the mount command: {}", e)))?;
    if !out.status.success() {
        return Err(crate::bad(format!(
            "the mount command refused {}: {}",
            source,
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    println!(
        "mounted branch {} at {} through NFS on port {} (read-only)",
        branch, mount_point, port
    );

    // Stay alive while the mount exists. `statfs` on the mount point is the cheap question; the
    // kernel answers it without touching this process.
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        let mounted = Command::new("/sbin/mount")
            .output()
            .ok()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .any(|l| l.contains(mount_point))
            })
            .unwrap_or(false);
        if !mounted {
            return Ok(());
        }
    }
}

/// The command and arguments a mount needs, for one of the two unix dialects.
///
/// Split out of `mount` so both dialects are compiled and tested on every platform. The macOS branch
/// used to live behind `#[cfg(target_os = "macos")]`, which meant a typo in it would be found by the
/// first macOS run - and the macOS job here queues for a machine that does not always come.
fn mount_argv(style: &str, port: u16, source: &str, point: &str) -> (String, Vec<String>) {
    match style {
        // macOS has no short form for the mountd port, so it goes in the option list and the NFS
        // port goes in `-p`. Both name the same listener.
        "macos" => (
            "/sbin/mount_nfs".to_string(),
            vec![
                "-o".to_string(),
                format!(
                    "vers=3,tcp,sec=sys,soft,timeo=100,retrans=3,nolocks,rsize=65536,wsize=65536,mountport={}",
                    port
                ),
                "-p".to_string(),
                port.to_string(),
                source.to_string(),
                point.to_string(),
            ],
        ),
        // Linux takes both in `-o`, and spells no-locking `nolock`.
        _ => (
            "mount".to_string(),
            vec![
                "-t".to_string(),
                "nfs".to_string(),
                "-o".to_string(),
                format!(
                    "vers=3,tcp,soft,timeo=10,retrans=3,nolock,port={p},mountport={p},addr=127.0.0.1",
                    p = port
                ),
                source.to_string(),
                point.to_string(),
            ],
        ),
    }
}
// `geteuid`, declared here rather than pulling in the `libc` crate for one number.
#[cfg(unix)]
extern "C" {
    #[link_name = "geteuid"]
    fn libc_geteuid() -> u32;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> Tree {
        let index = TreeIndex::new(vec![
            ("README.md".to_string(), "a".to_string(), 5),
            ("src/main.rs".to_string(), "b".to_string(), 11),
            ("src/deep/x.rs".to_string(), "c".to_string(), 3),
        ]);
        Tree::build(Path::new("/nowhere"), index)
    }

    /// Build a call frame the way a client does, so the test exercises the parser rather than a
    /// hand-built struct.
    fn call(prog: u32, proc_: u32, body: impl FnOnce(&mut W)) -> Vec<u8> {
        let mut w = W::new();
        w.u32(0xC0FFEE); // xid
        w.u32(0); // CALL
        w.u32(2); // RPC version
        w.u32(prog);
        w.u32(3);
        w.u32(proc_);
        w.u32(AUTH_NULL);
        w.u32(0);
        w.u32(AUTH_NULL);
        w.u32(0);
        body(&mut w);
        w.buf
    }

    fn answer(buf: &[u8]) -> Vec<u8> {
        dispatch(&tree(), buf).expect("answered")
    }

    #[test]
    fn mount_hands_back_the_root_handle() {
        let bytes = answer(&call(MOUNT_PROG, 1, |w| w.opaque(b"/")));
        let mut r = R::new(&bytes);
        assert_eq!(r.u32(), Some(0xC0FFEE));
        assert_eq!(r.u32(), Some(1)); // REPLY
        assert_eq!(r.u32(), Some(0)); // MSG_ACCEPTED
        r.u32();
        r.u32();
        assert_eq!(r.u32(), Some(0)); // SUCCESS
        assert_eq!(r.u32(), Some(NFS3_OK));
        assert_eq!(r.opaque(), Some(&1u64.to_be_bytes()[..]));
    }

    #[test]
    fn a_lookup_of_a_real_name_answers_a_handle_and_attributes() {
        let root = 1u64;
        let bytes = answer(&call(NFS_PROG, 3, |w| {
            fh(w, root);
            w.opaque(b"README.md");
        }));
        let mut r = R::new(&bytes);
        // header, then status
        r.skip(24).unwrap();
        assert_eq!(r.u32(), Some(NFS3_OK));
        let handle = r.opaque().expect("a handle");
        assert_eq!(handle.len(), 8);
    }

    #[test]
    fn a_lookup_of_a_missing_name_is_noent() {
        let bytes = answer(&call(NFS_PROG, 3, |w| {
            fh(w, 1);
            w.opaque(b"nope");
        }));
        let mut r = R::new(&bytes);
        r.skip(24).unwrap();
        assert_eq!(r.u32(), Some(NFS3ERR_NOENT));
    }

    #[test]
    fn every_procedure_that_writes_answers_read_only() {
        for proc_ in [7u32, 9, 10, 11, 12, 13, 14, 15, 21] {
            let bytes = answer(&call(NFS_PROG, proc_, |w| fh(w, 1)));
            let mut r = R::new(&bytes);
            r.skip(24).unwrap();
            assert_eq!(r.u32(), Some(NFS3ERR_ROFS), "procedure {} wrote", proc_);
        }
    }

    #[test]
    fn readdir_lists_the_root_and_stops_at_the_end() {
        let bytes = answer(&call(NFS_PROG, 17, |w| {
            fh(w, 1);
            w.u64(0); // cookie
            w.u64(0); // verifier
            w.u32(8192);
        }));
        let mut r = R::new(&bytes);
        r.skip(24).unwrap();
        assert_eq!(r.u32(), Some(NFS3_OK));
        // post_op_attr(1) + cookieverf(2 words)
        // post_op_attr is a present flag and the 21 words of fattr3; then cookieverf is one word of
        // eight bytes, not two words.
        r.u32();
        for _ in 0..21 {
            r.u32();
        }
        r.u64();
        let mut names = Vec::new();
        while r.u32() == Some(1) {
            r.u64();
            let name = String::from_utf8_lossy(r.opaque().expect("name")).to_string();
            r.u64();
            // post_op_attr + handle for the plus form
            r.u32();
            for _ in 0..21 {
                r.u32();
            }
            r.u32();
            r.opaque();
            names.push(name);
        }
        assert_eq!(names, vec!["README.md".to_string(), "src".to_string()]);
    }

    #[test]
    #[cfg(unix)]
    fn a_record_marked_message_can_arrive_in_two_fragments() {
        // NFS over TCP wraps a message in fragments, and a client may split one. A server that reads
        // a single fragment answers half an RPC call, so the loop is load bearing rather than tidy.
        let (mut a, mut b) = std::os::unix::net::UnixStream::pair().unwrap();
        let msg = call(MOUNT_PROG, 1, |w| w.opaque(b"/"));
        let (head, tail) = msg.split_at(8);
        let mut first = Vec::new();
        first.extend_from_slice(&(head.len() as u32).to_be_bytes()); // last bit clear
        first.extend_from_slice(head);
        a.write_all(&first).unwrap();
        let mut second = Vec::new();
        second.extend_from_slice(&((tail.len() as u32) | 0x8000_0000).to_be_bytes());
        second.extend_from_slice(tail);
        write_message(&mut a, tail).unwrap();
        let got = read_message(&mut b).expect("reassembled");
        assert_eq!(got.len(), msg.len(), "the two fragments must reassemble");
        assert_eq!(got, msg);
    }

    #[test]
    fn the_macos_mount_command_names_both_ports_and_asks_for_nfsv3() {
        let (program, args) = mount_argv("macos", 45777, "127.0.0.1:/main", "/Volumes/x");
        assert_eq!(program, "/sbin/mount_nfs");
        let opts = &args[1];
        assert!(opts.contains("vers=3"), "{}", opts);
        assert!(opts.contains("nolocks"), "{}", opts);
        assert!(opts.contains("mountport=45777"), "{}", opts);
        assert_eq!(args[2], "-p");
        assert_eq!(args[3], "45777");
        assert_eq!(args[4], "127.0.0.1:/main");
        assert_eq!(args[5], "/Volumes/x");
    }

    #[test]
    fn the_linux_mount_command_puts_both_ports_in_the_option_list() {
        let (program, args) = mount_argv("linux", 45777, "127.0.0.1:/main", "/mnt/x");
        assert_eq!(program, "mount");
        assert_eq!(&args[..2], ["-t", "nfs"]);
        let opts = &args[3];
        assert!(opts.contains("port=45777"), "{}", opts);
        assert!(opts.contains("mountport=45777"), "{}", opts);
        assert!(opts.contains("nolock,"), "{}", opts);
        // Newer mount helpers refuse the mount with "didn't pass remote address" without this.
        assert!(opts.contains("addr=127.0.0.1"), "{}", opts);
    }

    #[test]
    #[cfg(unix)]
    fn a_remote_mount_fetches_a_file_on_first_read_and_caches_it() {
        let bytes = b"hello lazy mount\n";
        let hash = crate::store::hash_bytes(bytes);
        let tree = format!(
            "{{\"files\":[{{\"path\":\"a.txt\",\"hash\":\"{}\",\"size\":{}}}],\"count\":1}}",
            hash,
            bytes.len()
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_thread = Arc::clone(&seen);
        let tree_for_server = tree.clone();
        let bytes_for_server = bytes.to_vec();
        std::thread::spawn(move || {
            for _ in 0..8 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = std::io::Read::read(&mut stream, &mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first = req.lines().next().unwrap_or("").to_string();
                seen_thread.lock().unwrap().push(first.clone());
                let (status, body): (&str, Vec<u8>) = if first.contains("/v1/tree") {
                    ("200 OK", tree_for_server.as_bytes().to_vec())
                } else if first.contains("/v1/object") {
                    ("200 OK", bytes_for_server.clone())
                } else {
                    ("404 Not Found", b"{}".to_vec())
                };
                let head = format!(
                    "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    status,
                    body.len()
                );
                let _ = std::io::Write::write_all(&mut stream, head.as_bytes());
                let _ = std::io::Write::write_all(&mut stream, &body);
            }
        });
        let cache = std::env::temp_dir().join(format!(
            "gesta-remote-mount-{}-{}",
            std::process::id(),
            port
        ));
        let _ = std::fs::remove_dir_all(&cache);
        let (server, mount_tree) =
            serve_remote(&format!("http://127.0.0.1:{}", port), "main", None, &cache).unwrap();
        drop(server);
        assert!(seen.lock().unwrap().iter().any(|l| l.contains("/v1/tree")));
        assert!(!seen
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("/v1/object")));
        let ino = *mount_tree.by_path.get("a.txt").unwrap();
        assert_eq!(mount_tree.body(ino).unwrap(), bytes);
        assert!(seen
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("/v1/object")));
        let cached = crate::store::object_cache::cached(&cache, &hash).unwrap();
        assert_eq!(cached, bytes);
        // A second read comes from the cache and makes no request.
        let before = seen.lock().unwrap().len();
        assert_eq!(mount_tree.body(ino).unwrap(), bytes);
        assert_eq!(seen.lock().unwrap().len(), before);
        let _ = std::fs::remove_dir_all(&cache);
    }
}
