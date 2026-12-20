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

#[cfg(test)]
use std::collections::HashMap;
use std::io::Read;
#[cfg(not(target_os = "linux"))]
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(not(target_os = "linux"))]
use std::time::Duration;
#[cfg(test)]
use std::time::UNIX_EPOCH;

use crate::ZResult;

/// Directories whose contents `status` never reads are not watched either: the journal would fill
/// with paths the scan then drops.
fn skipped(name: &str) -> bool {
    matches!(
        name,
        ".gesta" | ".git" | "target" | "build" | "dist" | "node_modules" | "vendor"
    )
}

/// The error `inotify_add_watch` leaves behind, with the one code whose default text lies.
///
/// `ENOSPC` from inotify is not a full disk: the per-user watch budget is spent, and the bare
/// "No space left on device" sends the reader to `df`. The limit is read from the kernel so the
/// message names the number the operator has to raise.
#[cfg(target_os = "linux")]
fn watch_error(err: std::io::Error, abs: &Path) -> std::io::Error {
    if err.raw_os_error() != Some(libc::ENOSPC) {
        return err;
    }
    let limit = std::fs::read_to_string("/proc/sys/fs/inotify/max_user_watches")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "?".to_string());
    std::io::Error::other(format!(
        "the inotify watch budget is spent while watching {} (fs.inotify.max_user_watches={}): \
         raise it with `sudo sysctl fs.inotify.max_user_watches=524288`, or let `status` fall back \
         to the scan by not running the watcher",
        abs.display(),
        limit
    ))
}

#[cfg(unix)]
fn lock_exclusive(f: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
fn lock_exclusive_nonblocking(f: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
fn unlock(f: &std::fs::File) {
    use std::os::unix::io::AsRawFd;
    unsafe {
        libc::flock(f.as_raw_fd(), libc::LOCK_UN);
    }
}

/// The Windows half of the journal lock. `flock` does not exist there, and `create_new` on a lock
/// path is not enough: the watcher holds the lock for its whole life while readers take it for
/// milliseconds, so the OS has to own the arbitration. Three kernel32 calls are cheaper to review
/// than a dependency that wraps the same calls.
#[cfg(windows)]
mod win_lock {
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: *mut c_void,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LockFileEx(
            handle: *mut c_void,
            flags: u32,
            reserved: u32,
            low: u32,
            high: u32,
            overlapped: *mut Overlapped,
        ) -> i32;
        fn UnlockFileEx(
            handle: *mut c_void,
            reserved: u32,
            low: u32,
            high: u32,
            overlapped: *mut Overlapped,
        ) -> i32;
    }

    const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x0000_0001;
    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0000_0002;

    fn blank() -> Overlapped {
        // SAFETY: `Overlapped` is a plain C struct; every field accepts an all-zero bit pattern
        // (integers and a null pointer), which is also what the API documents for a fresh lock.
        unsafe { std::mem::zeroed() }
    }

    pub fn lock(f: &std::fs::File, wait: bool) -> io::Result<()> {
        let mut ov = blank();
        let mut flags = LOCKFILE_EXCLUSIVE_LOCK;
        if !wait {
            flags |= LOCKFILE_FAIL_IMMEDIATELY;
        }
        // SAFETY: the handle comes from a live `File`, and `ov` outlives the call. The byte range
        // starts at zero and covers the whole file.
        let ok = unsafe { LockFileEx(f.as_raw_handle(), flags, 0, u32::MAX, u32::MAX, &mut ov) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn unlock(f: &std::fs::File) {
        let mut ov = blank();
        // SAFETY: same handle and stack-lived `Overlapped` as `lock`; the return value is
        // deliberately ignored because dropping the journal must not turn into a panic.
        unsafe {
            UnlockFileEx(f.as_raw_handle(), 0, u32::MAX, u32::MAX, &mut ov);
        }
    }
}

#[cfg(windows)]
fn lock_exclusive(f: &std::fs::File) -> std::io::Result<()> {
    win_lock::lock(f, true)
}

#[cfg(windows)]
fn lock_exclusive_nonblocking(f: &std::fs::File) -> std::io::Result<()> {
    win_lock::lock(f, false)
}

#[cfg(windows)]
fn unlock(f: &std::fs::File) {
    win_lock::unlock(f);
}

#[cfg(not(any(unix, windows)))]
fn lock_exclusive(_f: &std::fs::File) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "no file locking on this platform",
    ))
}

#[cfg(not(any(unix, windows)))]
fn lock_exclusive_nonblocking(f: &std::fs::File) -> std::io::Result<()> {
    lock_exclusive(f)
}

#[cfg(not(any(unix, windows)))]
fn unlock(_f: &std::fs::File) {}

/// A file's identity for the polling watcher. Size catches truncation even when the clock has not
/// moved; mtime catches same-size edits. This is a change detector, never a content hash.
#[cfg(test)]
type Snapshot = HashMap<String, (u64, u64)>;

#[cfg(test)]
fn stamp(md: &std::fs::Metadata) -> (u64, u64) {
    let mtime = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| {
            d.as_secs()
                .saturating_mul(1_000_000_000)
                .saturating_add(u64::from(d.subsec_nanos()))
        })
        .unwrap_or(0);
    (mtime, md.len())
}

#[cfg(test)]
fn walk_snapshot(dir: &Path, rel: &str, out: &mut Snapshot) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => continue,
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if skipped(&name) {
            continue;
        }
        let child = if rel.is_empty() {
            name.to_string()
        } else {
            format!("{}/{}", rel, name)
        };
        let file_type = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if file_type.is_dir() {
            walk_snapshot(&entry.path(), &child, out)?;
        } else {
            let md = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            out.insert(child, stamp(&md));
        }
    }
    Ok(())
}

#[cfg(test)]
fn snapshot(root: &Path) -> std::io::Result<Snapshot> {
    let mut out = HashMap::new();
    walk_snapshot(root, "", &mut out)?;
    Ok(out)
}

/// Paths whose stamp changed or that disappeared. A mass change becomes the journal's `!` marker
/// because replaying ten thousand individual paths costs more than one full scan.
#[cfg(test)]
fn changed_snapshot(old: &Snapshot, new: &Snapshot) -> Vec<String> {
    const MAX_PATHS: usize = 10_000;
    let mut out = Vec::new();
    for (path, stamp) in new {
        if old.get(path) != Some(stamp) {
            out.push(path.clone());
        }
    }
    for path in old.keys() {
        if !new.contains_key(path) {
            out.push(path.clone());
        }
    }
    out.sort();
    out.dedup();
    if out.len() > MAX_PATHS {
        vec!["!".to_string()]
    } else {
        out
    }
}
#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::io::Write;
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
            if lock_exclusive_nonblocking(&lock).is_err() {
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
                return Err(watch_error(std::io::Error::last_os_error(), abs));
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
}

#[cfg(not(target_os = "linux"))]
mod platform {
    use super::*;
    use notify::{Event, EventKind, RecursiveMode, Watcher as NotifyWatcher};

    /// How long `pump` waits for one native event. Windows and macOS deliver events through
    /// ReadDirectoryChangesW and FSEvents; the timeout is only there so a dead handle cannot stop
    /// the process forever.
    const POLL_MS: u64 = 1_000;

    /// Native event delivery on Windows and macOS. The journal, lock and `pump` contract are the
    /// same as the Linux inotify watcher; `notify` owns the platform call, not the policy.
    pub struct Watcher {
        root: PathBuf,
        journal: std::fs::File,
        _inner: notify::RecommendedWatcher,
        events: std::sync::mpsc::Receiver<notify::Result<Event>>,
        _lock: std::fs::File,
        pid_file: PathBuf,
    }

    impl Drop for Watcher {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.pid_file);
            let _ = std::fs::remove_file(crate::repo_dir(&self.root).join("watch/ready"));
        }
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
            if lock_exclusive_nonblocking(&lock).is_err() {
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
            let (tx, events) = std::sync::mpsc::channel();
            let mut inner = notify::recommended_watcher(move |res| {
                let _ = tx.send(res);
            })?;
            inner.watch(root, RecursiveMode::Recursive)?;
            Ok(Watcher {
                root: root.to_path_buf(),
                journal,
                _inner: inner,
                events,
                _lock: lock,
                pid_file: dir.join("pid"),
            })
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

        fn event(&mut self, event: Event) -> std::io::Result<usize> {
            // Access events are reads, not changes; notifying them would make `status` chase its
            // own file reads.
            if matches!(event.kind, EventKind::Access(_)) {
                return Ok(0);
            }
            let mut count = 0;
            for path in event.paths {
                let Some(rel) = path.strip_prefix(&self.root).ok() else {
                    continue;
                };
                let rel = rel.to_string_lossy().replace('\\', "/");
                if rel.is_empty() {
                    continue;
                }
                self.append(&rel);
                count += 1;
            }
            Ok(count)
        }

        /// A negative timeout waits one event interval; zero drains whatever is queued.
        pub fn pump(&mut self, timeout_ms: i32) -> std::io::Result<usize> {
            let wait = if timeout_ms < 0 {
                POLL_MS
            } else {
                (timeout_ms as u64).min(POLL_MS)
            };
            let mut count = 0;
            let first = if wait == 0 {
                self.events.try_recv().ok()
            } else {
                match self.events.recv_timeout(Duration::from_millis(wait)) {
                    Ok(event) => Some(event),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::BrokenPipe,
                            "the native watcher stopped",
                        ))
                    }
                }
            };
            if let Some(Ok(event)) = first {
                count += self.event(event)?;
            }
            while let Ok(Ok(event)) = self.events.try_recv() {
                count += self.event(event)?;
            }
            Ok(count)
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
        let Ok(pid) = text.trim().parse::<u32>() else {
            return false;
        };

        #[cfg(windows)]
        {
            let Ok(out) = std::process::Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
                .output()
            else {
                return false;
            };
            let text = String::from_utf8_lossy(&out.stdout);
            let needle = pid.to_string();
            text.lines().any(|line| {
                let mut fields = line.split(',');
                let image = fields.next().unwrap_or("").trim_matches('"');
                let got = fields.next().unwrap_or("").trim_matches('"');
                image.eq_ignore_ascii_case("gesta.exe") && got == needle
            })
        }

        #[cfg(all(unix, not(target_os = "linux")))]
        {
            if unsafe { libc::kill(pid as i32, 0) } != 0 {
                return false;
            }
            let Ok(out) = std::process::Command::new("ps")
                .args(["-p", &pid.to_string(), "-o", "comm="])
                .output()
            else {
                return false;
            };
            String::from_utf8_lossy(&out.stdout).contains("gesta")
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = pid;
            false
        }
    }
}

pub use platform::{pid_alive, Watcher};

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_polling_delta_names_changed_and_deleted_paths() {
        let mut old = Snapshot::new();
        old.insert("same.txt".to_string(), (1, 10));
        old.insert("edit.txt".to_string(), (1, 10));
        old.insert("gone.txt".to_string(), (1, 10));
        let mut new = Snapshot::new();
        new.insert("same.txt".to_string(), (1, 10));
        new.insert("edit.txt".to_string(), (2, 10));
        new.insert("new.txt".to_string(), (3, 10));
        assert_eq!(
            changed_snapshot(&old, &new),
            vec![
                "edit.txt".to_string(),
                "gone.txt".to_string(),
                "new.txt".to_string()
            ]
        );
    }

    #[test]
    fn a_mass_change_becomes_one_full_scan_marker() {
        let old = Snapshot::new();
        let mut new = Snapshot::new();
        for i in 0..10_001 {
            new.insert(format!("f{i}"), (1, 1));
        }
        assert_eq!(changed_snapshot(&old, &new), vec!["!".to_string()]);
    }
    /// `inotify_add_watch` reports a spent watch budget as `ENOSPC`, whose default text names the
    /// disk. The message has to name the knob instead, and every other errno has to pass through
    /// unchanged - a blanket rewrite of every watch failure would hide a real missing directory.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_spent_watch_budget_names_the_sysctl_and_other_errors_pass_through() {
        let full = watch_error(
            std::io::Error::from_raw_os_error(libc::ENOSPC),
            Path::new("/tmp/repo/src"),
        );
        let text = full.to_string();
        assert!(text.contains("max_user_watches"), "{text}");
        assert!(text.contains("/tmp/repo/src"), "{text}");
        assert!(text.contains("sysctl"), "{text}");

        let other = std::io::Error::from_raw_os_error(libc::EACCES);
        let same = watch_error(other, Path::new("/tmp/repo"));
        assert_eq!(same.raw_os_error(), Some(libc::EACCES));
        assert_eq!(same.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn a_polling_snapshot_sees_a_new_and_a_removed_file() {
        let dir = std::env::temp_dir().join(format!("gesta-watch-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        let first = snapshot(&dir).unwrap();
        std::fs::write(dir.join("b.txt"), b"b").unwrap();
        let second = snapshot(&dir).unwrap();
        std::fs::remove_file(dir.join("a.txt")).unwrap();
        let third = snapshot(&dir).unwrap();
        assert_eq!(changed_snapshot(&first, &second), vec!["b.txt".to_string()]);
        assert_eq!(changed_snapshot(&second, &third), vec!["a.txt".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
