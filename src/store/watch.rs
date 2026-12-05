//! A change journal for the working tree.
//!
//! `status` walks and stats every file. Git does the same and is faster because its index is an
//! mmap'd file; this store's cache is 100,000 SQLite rows, and the walk is at the syscall. The one
//! thing that removes the walk is a process that watches the filesystem and records what moved.
//!
//! This is that process, and it records paths, not hashes: a watcher that hashed would do the work
//! `status` was going to do anyway, and would do it for changes nobody looks at. `status` reads the
//! journal, hashes only those paths, and compares the rest from the cache.
//!
//! The journal is append-only and shared through a lock, not a queue in memory: a status that dies
//! after reading must not lose an event, so the offset moves only after the cache is written.
//! `begin` holds the lock for the whole apply; the watcher blocks for that moment rather than the
//! reader losing a path.

#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]

use std::path::Path;

use crate::ZResult;

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::io::AsRawFd;
    use std::path::PathBuf;

    /// One inotify watch, keyed by the descriptor the kernel gave us.
    struct Watch {
        abs: PathBuf,
        rel: String,
    }

    pub struct Watcher {
        fd: i32,
        root: PathBuf,
        watches: std::collections::HashMap<i32, Watch>,
        journal: std::fs::File,
        _lock: std::fs::File,
        #[allow(dead_code)]
        pid_file: PathBuf,
    }

    impl Drop for Watcher {
        fn drop(&mut self) {
            unsafe {
                libc::close(self.fd);
            }
            let _ = std::fs::remove_file(crate::repo_dir(&self.root).join("watch/pid"));
            let _ = std::fs::remove_file(crate::repo_dir(&self.root).join("watch/ready"));
        }
    }

    fn lock_exclusive(f: &std::fs::File) -> std::io::Result<()> {
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn unlock(f: &std::fs::File) {
        unsafe {
            libc::flock(f.as_raw_fd(), libc::LOCK_UN);
        }
    }

    /// Directories whose contents `status` never reads are not watched either: the journal would fill
    /// with paths the scan then drops.
    fn skipped(name: &str) -> bool {
        matches!(
            name,
            ".gesta" | ".git" | "target" | "build" | "dist" | "node_modules" | "vendor"
        )
    }

    impl Watcher {
        pub fn start(root: &Path) -> ZResult<Watcher> {
            let dir = crate::repo_dir(root).join("watch");
            std::fs::create_dir_all(&dir)?;
            let lock = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(dir.join("lock"))?;
            if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return Err(crate::bad(
                    "another `gesta watch` is already running in this repository".to_string(),
                ));
            }
            let journal = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(dir.join("journal"))?;
            std::fs::write(dir.join("offset"), "0")?;
            let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            let mut w = Watcher {
                fd,
                root: root.to_path_buf(),
                watches: std::collections::HashMap::new(),
                journal,
                _lock: lock,
                pid_file: dir.join("pid"),
            };
            w.add_tree(root, "")?;
            Ok(w)
        }

        fn add_tree(&mut self, dir: &Path, rel: &str) -> std::io::Result<()> {
            self.add_one(dir, rel)?;
            for entry in std::fs::read_dir(dir)? {
                let Ok(entry) = entry else { continue };
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if skipped(&name) {
                    continue;
                }
                let Ok(ft) = entry.file_type() else { continue };
                if !ft.is_dir() {
                    continue;
                }
                let child_rel = if rel.is_empty() {
                    name.to_string()
                } else {
                    format!("{}/{}", rel, name)
                };
                self.add_tree(&entry.path(), &child_rel)?;
            }
            Ok(())
        }

        fn add_one(&mut self, abs: &Path, rel: &str) -> std::io::Result<()> {
            let mask = libc::IN_CREATE
                | libc::IN_DELETE
                | libc::IN_MODIFY
                | libc::IN_CLOSE_WRITE
                | libc::IN_MOVED_FROM
                | libc::IN_MOVED_TO
                | libc::IN_ATTRIB
                | libc::IN_DELETE_SELF
                | libc::IN_MOVE_SELF;
            let c = std::ffi::CString::new(abs.as_os_str().as_encoded_bytes()).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has NUL")
            })?;
            let wd = unsafe { libc::inotify_add_watch(self.fd, c.as_ptr(), mask) };
            if wd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            self.watches.insert(
                wd,
                Watch {
                    abs: abs.to_path_buf(),
                    rel: rel.to_string(),
                },
            );
            Ok(())
        }

        fn append(&mut self, path: &str) {
            if path.is_empty() || path.split('/').any(skipped) {
                return;
            }
            let _ = lock_exclusive(&self.journal);
            let _ = writeln!(self.journal, "{}", path);
            let _ = self.journal.flush();
            unlock(&self.journal);
        }

        /// Read the events the kernel queued. `timeout_ms` of -1 blocks until an event, 0 drains.
        pub fn pump(&mut self, timeout_ms: i32) -> std::io::Result<usize> {
            let mut pfd = libc::pollfd {
                fd: self.fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if ready <= 0 {
                return Ok(0);
            }
            let mut total = 0usize;
            let mut buf = [0u8; 64 * 1024];
            {
                let n = unsafe {
                    libc::read(self.fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
                };
                if n <= 0 {
                    return Ok(total);
                }
                let mut at = 0usize;
                while at + std::mem::size_of::<libc::inotify_event>() <= n as usize {
                    let ev = unsafe { &*(buf.as_ptr().add(at) as *const libc::inotify_event) };
                    let size = std::mem::size_of::<libc::inotify_event>() + ev.len as usize;
                    if at + size > n as usize {
                        break;
                    }
                    at += size;
                    total += 1;
                    if ev.mask & libc::IN_Q_OVERFLOW != 0 {
                        self.append("!");
                        continue;
                    }
                    let Some(watch) = self.watches.get(&ev.wd) else {
                        continue;
                    };
                    let name = if ev.len == 0 {
                        String::new()
                    } else {
                        let bytes = &buf[at - ev.len as usize..at];
                        let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
                        String::from_utf8_lossy(&bytes[..end]).to_string()
                    };
                    let rel = if name.is_empty() {
                        watch.rel.clone()
                    } else if watch.rel.is_empty() {
                        name.clone()
                    } else {
                        format!("{}/{}", watch.rel, name)
                    };
                    // A new directory needs its own watch before its children move into it.
                    if ev.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 {
                        let abs = watch.abs.join(&name);
                        if abs.is_dir() {
                            let _ = self.add_tree(&abs, &rel);
                        }
                    }
                    self.append(&rel);
                }
                Ok(total)
            }
        }

        pub fn ready(&mut self) -> ZResult<()> {
            let dir = crate::repo_dir(&self.root).join("watch");
            std::fs::write(dir.join("pid"), std::process::id().to_string())?;
            std::fs::write(dir.join("ready"), "1")?;
            Ok(())
        }
    }

    pub fn pid_alive(root: &Path) -> bool {
        let dir = crate::repo_dir(root).join("watch");
        if !dir.join("ready").exists() {
            return false;
        }
        let Ok(text) = std::fs::read_to_string(dir.join("pid")) else {
            return false;
        };
        let Ok(pid) = text.trim().parse::<i32>() else {
            return false;
        };
        if unsafe { libc::kill(pid, 0) } != 0 {
            return false;
        }
        // A reused pid would let a stale `ready` file speak for a process that is not a watcher.
        std::fs::read_to_string(format!("/proc/{}/comm", pid))
            .map(|name| name.trim() == "gesta")
            .unwrap_or(false)
    }

    /// A batch of dirty paths, holding the journal lock until `finish`.
    pub struct DirtyBatch {
        journal: std::fs::File,
        offset_file: PathBuf,
        pub paths: Vec<String>,
        pub all: bool,
    }

    impl DirtyBatch {
        pub fn begin(root: &Path) -> ZResult<Option<DirtyBatch>> {
            if !pid_alive(root) {
                return Ok(None);
            }
            let dir = crate::repo_dir(root).join("watch");
            let journal = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(dir.join("journal"))?;
            lock_exclusive(&journal)?;
            let offset_path = dir.join("offset");
            let offset: u64 = std::fs::read_to_string(&offset_path)
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0);
            let len = journal.metadata()?.len();
            if offset > len {
                return Ok(Some(DirtyBatch {
                    journal,
                    offset_file: offset_path,
                    paths: Vec::new(),
                    all: true,
                }));
            }
            let mut f = &journal;
            use std::io::Seek;
            f.seek(std::io::SeekFrom::Start(offset))?;
            let mut text = String::new();
            f.read_to_string(&mut text)?;
            let mut paths = Vec::new();
            let mut all = false;
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                if line == "!" {
                    all = true;
                } else {
                    paths.push(line.to_string());
                }
            }
            paths.sort();
            paths.dedup();
            Ok(Some(DirtyBatch {
                journal,
                offset_file: offset_path,
                paths,
                all,
            }))
        }

        /// The cache is current, so the events can go. Offset first: a crash between the two
        /// replays the batch, and replaying is idempotent; the other order would drop it.
        pub fn finish(self) -> ZResult<()> {
            std::fs::write(&self.offset_file, "0")?;
            self.journal.set_len(0)?;
            unlock(&self.journal);
            Ok(())
        }
    }
}

#[cfg(target_os = "linux")]
pub use platform::{DirtyBatch, Watcher};

#[cfg(not(target_os = "linux"))]
pub fn pid_alive(_root: &Path) -> bool {
    false
}

#[cfg(not(target_os = "linux"))]
pub struct DirtyBatch {
    pub paths: Vec<String>,
    pub all: bool,
}

#[cfg(not(target_os = "linux"))]
impl DirtyBatch {
    pub fn begin(_root: &Path) -> ZResult<Option<DirtyBatch>> {
        Ok(None)
    }
    pub fn finish(self) -> ZResult<()> {
        Ok(())
    }
}
