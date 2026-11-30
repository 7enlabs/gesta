//! A read-only view of a branch as a directory on Linux.
//!
//! `gesta mount <dir> [--branch b]` presents a branch's tree as a filesystem, so a tool that only
//! knows how to open files can read a repository that has no checkout. The point is not to replace a
//! working tree: it is to let an editor, a compiler or a diff tool read a commit without every file
//! being written to disk first.
//!
//! The lookup rules live in [`crate::store::treeindex`] and are tested there on every platform. This
//! file only turns those lookups into the calls the kernel makes, which is the part that cannot be
//! shared with the Windows driver.
//!
//! Everything here is read-only on purpose. A writable view has to answer what a write means when the
//! branch is not checked out, which is a merge policy, and a filesystem that silently discards a
//! write is worse than one that refuses it.

use std::ffi::OsStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use fuser::{
    Config, Errno, FileAttr, FileHandle, FileType, Filesystem, Generation, INodeNo, MountOption,
    OpenFlags, ReplyAttr, ReplyData, ReplyDirectory, ReplyEntry, Request,
};

use super::treeindex::{read_into, TreeIndex, MAX_NAME};

/// The inode number of the root. The kernel treats 1 as the root of a mounted filesystem.
const ROOT_INO: u64 = 1;

/// How long the kernel may cache an attribute or a name. Zero means it asks again for every lookup,
/// which is the right default here: the store can change underneath a mount, and a cached size or
/// name would then be a lie a reader acts on.
const TTL: Duration = Duration::from_secs(0);

/// Permission bits for every entry. A read-only view is 0444 for a file and 0555 for a directory: a
/// reader may read, and nobody may write, which is what the mount actually supports.
const PERM_FILE: u16 = 0o444;
const PERM_DIR: u16 = 0o555;

/// A fixed timestamp for every entry.
///
/// The branch does not record a per-file modification time a mount could report, and inventing "now"
/// would make every file look freshly changed on every mount, which breaks build systems that use
/// mtime to decide what to rebuild. The Unix epoch is honest: it says "unknown", and it is the same
/// value on every mount of the same branch.
fn entry_time() -> SystemTime {
    SystemTime::UNIX_EPOCH
}

/// The mounted filesystem.
pub struct BranchFs {
    index: TreeIndex,
    /// Path to inode, assigned on demand. A path is stable for the life of the mount, so the same
    /// path always answers with the same inode, which is what the kernel requires.
    inodes: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// The reverse, built at the same time.
    paths: std::sync::Mutex<std::collections::HashMap<u64, String>>,
    next_ino: AtomicU64,
    /// Where the store lives, needed to read a body when a reader asks for one.
    root: std::path::PathBuf,
}

impl BranchFs {
    pub fn new(root: std::path::PathBuf, index: TreeIndex) -> Self {
        let mut inodes = std::collections::HashMap::new();
        let mut paths = std::collections::HashMap::new();
        inodes.insert(String::new(), ROOT_INO);
        paths.insert(ROOT_INO, String::new());
        BranchFs {
            index,
            inodes: std::sync::Mutex::new(inodes),
            paths: std::sync::Mutex::new(paths),
            // Start at 2 so the root keeps its reserved number.
            next_ino: AtomicU64::new(ROOT_INO + 1),
            root,
        }
    }

    /// The inode for a path, assigning one the first time it is asked for.
    fn ino_of(&self, path: &str) -> u64 {
        let mut map = self
            .inodes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ino) = map.get(path) {
            return *ino;
        }
        let ino = self.next_ino.fetch_add(1, Ordering::SeqCst);
        map.insert(path.to_string(), ino);
        self.paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(ino, path.to_string());
        ino
    }

    /// The path an inode stands for, if the mount ever handed out that number. An unknown number is
    /// not a path: answering with the root instead would make a stale inode read the wrong file.
    fn path_of(&self, ino: u64) -> Option<String> {
        self.paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&ino)
            .cloned()
    }

    fn attr(&self, path: &str) -> Option<FileAttr> {
        match self.index.lookup(path)? {
            super::treeindex::Node::Root | super::treeindex::Node::Dir => Some(FileAttr {
                ino: INodeNo(self.ino_of(path)),
                size: 0,
                blocks: 0,
                atime: entry_time(),
                mtime: entry_time(),
                ctime: entry_time(),
                crtime: entry_time(),
                kind: FileType::Directory,
                perm: PERM_DIR,
                nlink: 2,
                uid: unsafe { libc::getuid() },
                gid: unsafe { libc::getgid() },
                rdev: 0,
                blksize: 512,
                flags: 0,
            }),
            super::treeindex::Node::File { size } => Some(FileAttr {
                ino: INodeNo(self.ino_of(path)),
                size,
                // Rounded up to whole 512-byte blocks, which is what `du` and `stat` report.
                blocks: size.div_ceil(512),
                atime: entry_time(),
                mtime: entry_time(),
                ctime: entry_time(),
                crtime: entry_time(),
                kind: FileType::RegularFile,
                perm: PERM_FILE,
                nlink: 1,
                uid: unsafe { libc::getuid() },
                gid: unsafe { libc::getgid() },
                rdev: 0,
                blksize: 512,
                flags: 0,
            }),
        }
    }

}

impl Filesystem for BranchFs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let Some(parent_path) = self.path_of(parent.0) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let Some(name) = name.to_str() else {
            // A name that is not UTF-8 cannot have come from the store, which records paths as
            // UTF-8, so no entry in the branch can match it.
            reply.error(Errno::ENOENT);
            return;
        };
        let full = if parent_path.is_empty() {
            name.to_string()
        } else {
            format!("{}/{}", parent_path, name)
        };
        match self.attr(&full) {
            Some(attr) => reply.entry(&TTL, &attr, Generation(0)),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let Some(path) = self.path_of(ino.0) else {
            reply.error(Errno::ENOENT);
            return;
        };
        match self.attr(&path) {
            Some(attr) => reply.attr(&TTL, &attr),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn open(
        &self,
        _req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: fuser::ReplyOpen,
    ) {
        let Some(path) = self.path_of(ino.0) else {
            reply.error(Errno::ENOENT);
            return;
        };
        // The view is read-only, and refusing a write here is the difference between a tool being
        // told it cannot save and a tool believing it saved. O_RDONLY is zero, so a write flag is
        // any bit set in the access mode.
        if flags.0 & 0o3 != 0 {
            reply.error(Errno::EROFS);
            return;
        }
        if !matches!(self.index.lookup(&path), Some(super::treeindex::Node::File { .. })) {
            // Opening a directory for reading is not an error in POSIX, but this driver is asked for
            // files; a directory open is answered so a caller that probes it does not fail.
            if self.index.is_dir(&path) {
                reply.opened(FileHandle(0), fuser::FopenFlags::empty());
                return;
            }
            reply.error(Errno::ENOENT);
            return;
        }
        reply.opened(FileHandle(0), fuser::FopenFlags::empty());
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<fuser::LockOwner>,
        reply: ReplyData,
    ) {
        let Some(path) = self.path_of(ino.0) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let Some(body) = self.index.body_of(&self.root, &path) else {
            // The entry is in the branch but its bytes are not in the store. Reporting an I/O error
            // is what tells a reader the data is missing; an empty reply would look like a file that
            // legitimately has no content.
            reply.error(Errno::EIO);
            return;
        };
        let mut buf = vec![0u8; size as usize];
        let n = read_into(&body, offset, &mut buf);
        reply.data(&buf[..n]);
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let Some(path) = self.path_of(ino.0) else {
            reply.error(Errno::ENOENT);
            return;
        };
        // Every directory starts with its own and its parent's entry. The kernel expects both, and a
        // listing without them makes `ls -a` and every path resolution that walks upward misbehave.
        // The parent of the root is the root: `..` from the top of a mount stays inside it, which is
        // what every POSIX filesystem does and what a tool walking upward expects.
        let parent_ino = if path.is_empty() {
            ROOT_INO
        } else {
            let parent = match path.rfind('/') {
                Some(i) => path[..i].to_string(),
                None => String::new(),
            };
            self.ino_of(&parent)
        };
        let self_ino = self.ino_of(&path);

        let mut all: Vec<(u64, FileType, String)> = Vec::with_capacity(2);
        all.push((self_ino, FileType::Directory, ".".to_string()));
        all.push((parent_ino, FileType::Directory, "..".to_string()));
        for entry in self.index.children(&path) {
            // A name too long for one entry cannot be reported at all; skipping it keeps every other
            // name readable, where failing the whole listing would hide the entire directory.
            if entry.name.len() > MAX_NAME {
                continue;
            }
            let full = if path.is_empty() {
                entry.name.clone()
            } else {
                format!("{}/{}", path, entry.name)
            };
            let kind = if entry.is_dir {
                FileType::Directory
            } else {
                FileType::RegularFile
            };
            all.push((self.ino_of(&full), kind, entry.name));
        }

        // The kernel resumes a listing by handing back the last offset it read, so the offset is an
        // index into this vector and not a byte count. Answering every call from the start made `ls`
        // print the first entries forever on systems where the buffer needed two calls.
        for (i, (ino, kind, name)) in all.iter().enumerate().skip(offset as usize) {
            if reply.add(INodeNo(*ino), (i + 1) as u64, *kind, name) {
                break;
            }
        }
        reply.ok();
    }
}

/// Mount a branch at `mount_point`, blocking until the filesystem is unmounted.
pub fn mount(root: &std::path::Path, branch: &str, mount_point: &str) -> crate::ZResult<()> {
    let index = TreeIndex::from_store(root, branch)?;
    if index.is_empty() {
        return Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::NotFound,
            format!("branch {} has no files to show", branch),
        )));
    }
    // Printed before the mount blocks, so a caller that started the mount in the background can see
    // what it is serving and how much of it: a mount of the wrong branch is otherwise silent.
    println!(
        "mounted branch {} at {} ({} files, {} directories)",
        branch,
        mount_point,
        index.file_count(),
        index.dir_count()
    );
    let fs = BranchFs::new(root.to_path_buf(), index);
    let mut config = Config::default();
    config.mount_options = vec![
        // Read-write would be a promise the view cannot keep, so the kernel is told at mount time.
        MountOption::RO,
        MountOption::FSName("gesta".to_string()),
        MountOption::Subtype(format!("gesta-{}", branch)),
        // Let the kernel check the permission bits this filesystem reports. Without it a caller
        // running as the mounting user bypasses them, and the 0444/0555 bits become decoration.
        MountOption::DefaultPermissions,
    ];
    fuser::mount(fs, mount_point, &config).map_err(|e| {
        crate::support::error::Error::new(
            crate::support::error::Code::Other,
            format!("could not mount on {}: {}", mount_point, e),
        )
    })?;
    Ok(())
}
