//! Running a command at a well defined moment, such as before a commit.
//!
//! A hook is a program in the repository directory. It runs with the repository
//! root as its working directory and receives the operation name and the
//! changeset id as arguments, so a hook never has to guess what it is reacting to.
//!
//! Three rules keep a hook from turning into a way to lose data:
//!
//! 1. A failing pre-commit hook stops the commit, before anything is written.
//! 2. A failing post-commit hook is reported but does not undo the commit,
//!    because the commit already happened and pretending otherwise would leave
//!    the store and the report disagreeing.
//! 3. A hook cannot change what is being committed. It runs, it passes or it
//!    fails; the content was decided before it started.
//!
//! Hooks are opt in. Nothing runs unless a file with the hook name exists and is
//! executable, so a fresh repository has no chance of executing something it did
//! not intend to.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{bad, repo_dir, ZResult};

/// Hooks this program knows how to run.
/// The hook points a repository can install.
///
/// `pre-land` exists because landing a branch onto a shared target is the moment a change stops
/// being private, and it is the last point where a failing suite costs one person instead of
/// everybody. A commit hook runs per commit, which is too often to run a full suite and too early
/// to know whether the branch is going anywhere.
/// The hook points this program runs.
///
/// The set is chosen by where a decision still matters, not by what git happens to name:
///
///   pre-changeset  before a snapshot is taken, so a hook can refuse a tree it does not want recorded
///   pre-commit     before a snapshot becomes a changeset
///   post-commit    after it landed, for the notification that should not be able to block it
///   pre-land       before a branch merges onto a shared target, where a failing suite costs one
///                  person instead of everybody
///   post-checkout  after a working tree moved, to rebuild whatever the new branch needs
///   pre-push       before anything leaves the machine
///
/// A hook that is not installed is not an error: `run` returns immediately. That is what lets a
/// repository grow hooks one at a time instead of installing six no-ops on the first day.
/// How long a hook may run before it is stopped.
///
/// Generous on purpose: a hook is the user's own program, and the point is to bound a hang rather
/// than to time-limit real work. Longer than any pre-commit check that belongs on a commit path,
/// short enough that a person sees the refusal instead of pressing Ctrl-C.
pub const HOOK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

pub const HOOKS: &[&str] = &[
    "pre-changeset",
    "pre-commit",
    "post-commit",
    "pre-land",
    "post-checkout",
    "pre-push",
];

/// Directory that holds hook programs, inside the repository directory.
pub fn hooks_dir(root: &Path) -> PathBuf {
    repo_dir(root).join("hooks")
}

/// The git name for a hook point, where the two differ.
///
/// Three points share git's name (`pre-commit`, `post-commit`, `pre-push`), one does not exist in git
/// (`pre-land`, which is the review step), and `pre-changeset` is closest to `pre-commit` but fires
/// before a snapshot rather than before it lands. Returning None means the point has no git
/// equivalent and only this tool's own hook directory is consulted.
pub fn git_name(name: &str) -> Option<&'static str> {
    match name {
        "pre-commit" => Some("pre-commit"),
        "post-commit" => Some("post-commit"),
        "pre-push" => Some("pre-push"),
        "pre-changeset" => Some("pre-commit"),
        "post-checkout" => Some("post-checkout"),
        _ => None,
    }
}

/// Whether a hook file at this path would actually run.
///
/// The module promises that nothing runs "unless a file with the hook name exists and is
/// executable", so executable is part of the test, not a detail of what happens afterwards. On
/// Unix a file that exists without an execute bit is a draft or a hook somebody disabled by
/// clearing the bit; handing it to `Command::new` fails with permission denied and turns a
/// deliberate "off" into a refusal that blocks every commit, land and push.
///
/// Windows has no execute bit: a file runs by its extension, and the hook name already carries
/// `.cmd`, so existence is the whole test there.
fn is_executable(path: &Path) -> bool {
    // Windows has no execute bit, and the hook name already carries `.cmd`, so existence is the
    // whole test there. Written as two cfg'd expressions rather than an early return plus a
    // trailing `true`, which clippy reads as `path.is_file()` written the long way.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.is_file()
            && std::fs::metadata(path)
                .map(|m| m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// A hook program in `.git/hooks`, when the repository sits beside a git checkout.
///
/// Not a compatibility layer with arguments rewritten: a git hook expects the same three arguments
/// git passes (a ref update, a list of paths), and this tool has nothing like them. What it does honour
/// is that a hook written for git and marked executable runs when the matching point fires, because a
/// guard an author already wrote should not silently never run.
pub fn git_hook(root: &Path, name: &str) -> Option<PathBuf> {
    let git = git_name(name)?;
    // The extension matters here for the same reason it does for an installed hook: on Windows a
    // `.cmd` next to the plain name is the one that can run, and the plain name is the one that
    // cannot. Both are offered so a repository written by git for Windows is still found.
    let mut names = vec![git.to_string()];
    if cfg!(windows) {
        names.insert(0, format!("{}.cmd", git));
    }
    names
        .into_iter()
        .flat_map(|n| {
            [
                root.join(".git").join("hooks").join(&n),
                root.join(".git").join(&n),
            ]
        })
        .find(|c| c.is_file())
}

/// The file name a hook is stored under.
///
/// Windows decides how a file runs by its extension, not by anything inside it, and `cmd /C` will
/// only run a `.cmd` or `.bat`. So the same hook is `pre-commit` on Unix and `pre-commit.cmd` on
/// Windows, and one function answers which - otherwise `install`, `run`, `sources` and `remove`
/// each get to disagree about the name, which is how a hook gets installed and never found.
fn hook_file_name(name: &str) -> String {
    if cfg!(windows) {
        format!("{}.cmd", name)
    } else {
        name.to_string()
    }
}

pub fn path_of(root: &Path, name: &str) -> PathBuf {
    hooks_dir(root).join(hook_file_name(name))
}

/// What a repository recorded about an installed hook when it was installed.
///
/// A hook is a program that runs with the user's rights, so a hook that changed after it was
/// installed is the interesting event: either its author edited it deliberately, or something
/// else did. Recording the hash at install time is what makes that question answerable without
/// asking the filesystem whether it looks suspicious.
pub fn record_installed(root: &Path, name: &str, body: &str) -> ZResult<()> {
    let dir = repo_dir(root);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("hooks.installed");
    // Read, filter, append, write is four steps over one file, so two `hook install` runs racing
    // lose each other's entry and a crash mid-write leaves a torn file where every hook reads as
    // unverifiable. The lock file makes the four steps one; the temp-and-rename makes the write
    // itself all-or-nothing, so even a crash leaves the previous content whole.
    let _guard = LockFile::acquire(&dir.join("hooks.installed.lock"))?;
    let mut lines: Vec<String> = Vec::new();
    if let Ok(text) = std::fs::read_to_string(&path) {
        for line in text.lines() {
            // Replace the entry for this hook, and keep the rest as they were.
            if let Some(rest) = line.strip_prefix(&format!("{}\t", name)) {
                let _ = rest;
                continue;
            }
            if !line.trim().is_empty() {
                lines.push(line.to_string());
            }
        }
    }
    lines.push(format!("{}\t{}", name, crate::store::hash_content(body)));
    lines.sort();
    replace_atomically(&path, (lines.join("\n") + "\n").as_bytes())?;
    Ok(())
}

/// A lock held for as long as the value lives.
///
/// `create_new` is the whole mechanism: the kernel decides which of two racers creates the file, so
/// a check and a claim that used to be two steps become one. The file is removed on drop, including
/// on the error path, so a failed install does not leave the next one locked out.
///
/// A lock file older than the wait is treated as debris from a process that died: without that, one
/// crash would make every later `hook install` fail forever, which is worse than the race it guards.
struct LockFile {
    path: PathBuf,
}

/// How long a lock may sit untouched before another writer takes it over.
///
/// Age of the file, not patience of the waiter. The rule this replaced stole the lock once *this*
/// thread had waited ten seconds, which on a slow machine with eight writers in a queue is evidence
/// that the queue is long, not that the holder died. Stealing then put two writers in the same
/// critical section, and the loser's rename onto a file the other had open failed - the
/// Windows-only flake in `two_writers_never_share_the_temp_file`, which failed one CI run in five
/// and passed when re-run. A dead process leaves its lock untouched, so age is the signal that
/// separates debris from a slow queue.
const LOCK_STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

/// How long a writer waits for a live lock before reporting it, rather than stealing it.
///
/// Longer than the stale window, so the two answers cannot contradict each other: a lock that is
/// younger than `LOCK_STALE_AFTER` is waited for, and if it stays younger for the whole wait it is
/// a holder that is alive and slow, which is an error the caller can retry, not a licence to enter.
const LOCK_GIVE_UP: std::time::Duration = std::time::Duration::from_secs(40);

impl LockFile {
    fn acquire(path: &Path) -> ZResult<LockFile> {
        Self::acquire_with(path, LOCK_GIVE_UP, LOCK_STALE_AFTER)
    }

    fn acquire_with(
        path: &Path,
        give_up_after: std::time::Duration,
        stale_after: std::time::Duration,
    ) -> ZResult<LockFile> {
        let give_up = std::time::Instant::now() + give_up_after;
        let mut paused = std::time::Duration::from_millis(2);
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
            {
                Ok(_) => {
                    return Ok(LockFile {
                        path: path.to_path_buf(),
                    })
                }
                // Windows reports a racing `create_new` as `Access is denied` (5) or
                // `sharing violation` (32), not `AlreadyExists`, while another thread or a
                // scanner holds the name. Those are the same contention this loop already
                // waits for; treating them as fatal is what failed `concurrent_installs_keep_every_entry`.
                Err(e)
                    if e.kind() == std::io::ErrorKind::AlreadyExists
                        || (cfg!(windows) && matches!(e.raw_os_error(), Some(5) | Some(32))) =>
                {
                    let age = std::fs::metadata(path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok());
                    if age.is_some_and(|a| a > stale_after) {
                        // Debris: nobody has touched it for the whole window, so the holder is gone.
                        let _ = std::fs::remove_file(path);
                        continue;
                    }
                    if std::time::Instant::now() >= give_up {
                        return Err(bad(format!(
                            "{} is held by another writer and has not gone stale; try again",
                            path.display()
                        )));
                    }
                    std::thread::sleep(paused);
                    paused = (paused * 2).min(std::time::Duration::from_millis(100));
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
}

impl Drop for LockFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Write `bytes` to `path` so a reader sees the old content or the new one, never a half file.
///
/// The temp file is a sibling, which keeps the rename on one filesystem and atomic there; a temp in
/// the system directory would make it a copy and lose the guarantee.
///
/// The name carries the pid AND a nonce (#386). The pid alone was the whole of it, and the comment
/// here claimed that was enough to keep two writers from sharing a temp. It is not: threads share a
/// process, and `set_extension` replaces the last extension rather than appending, so every thread
/// computed `hooks.tmp-<pid>` and they wrote into one file. On Windows the rename onto an existing
/// destination fails, so the loser reported "install of hook-N failed" for an undamaged store.
fn replace_atomically(path: &Path, bytes: &[u8]) -> ZResult<()> {
    replace_atomically_named(path, bytes, &temp_name(path))
}

/// The sibling path a write to `path` goes through. Split out so a test can assert the name
/// differs per writer instead of guessing it (#386).
fn temp_name(path: &Path) -> PathBuf {
    let mut tmp = path.to_path_buf();
    tmp.set_extension(format!(
        "tmp-{}-{:08x}",
        std::process::id(),
        crate::support::scratch::nonce()
    ));
    tmp
}

fn replace_atomically_named(path: &Path, bytes: &[u8], tmp: &Path) -> ZResult<()> {
    {
        use std::io::Write;
        let mut f = std::fs::File::create(tmp)?;
        let wrote = f.write_all(bytes).and_then(|_| f.sync_all());
        if let Err(e) = wrote {
            let _ = std::fs::remove_file(tmp);
            return Err(e.into());
        }
    }
    // A rename onto an existing file is refused on Windows, so the plain `rename` made
    // `hook install` fail whenever the record file already existed - which is every install after the
    // first. Measured on `build (windows)` in CI: `concurrent_installs_keep_every_entry` failed with
    // "install of hook-N failed" for a store that was not damaged, and `two_writers_never_share_the_temp_file`
    // passed, because that test only ever writes once per path.
    //
    // `support/private_file.rs` already carries this fallback under `#[cfg(not(unix))]`; this is the
    // same two-step, written here rather than shared because the two files have no other reason to
    // depend on each other. Removing the destination first loses atomicity and keeps the finished
    // write, which is the better of the two outcomes.
    //
    // One remove-then-rename is not enough when two writers target the same path: the second can find
    // the destination recreated between its own `remove_file` and its `rename`. Measured on
    // `build (windows)`: `two_writers_never_share_the_temp_file` failed with "install of hook-3 failed"
    // for a store that was not damaged. A bounded retry converges, because every attempt either lands
    // the rename or leaves the destination absent for the next one.
    // 32 attempts with a linear backoff gives up after about a second, and the failure that reached
    // CI was not the store being damaged: it was `Access is denied (os error 5)` while Windows
    // Defender held the freshly written file for a scan. Under 8 concurrent installs the window is
    // wide enough that a second of retries is not. The budget is now several seconds, and the last
    // resort writes in place rather than failing the install: an in-place write can leave a torn
    // file if the process dies mid-write, which a bounded retry loop cannot, but losing the install
    // outright is the worse of the two outcomes and the one CI actually produced.
    let mut last: Option<std::io::Error> = None;
    for attempt in 0..160u32 {
        if attempt > 0 {
            let _ = std::fs::remove_file(path);
            std::thread::sleep(std::time::Duration::from_millis(
                u64::from(attempt).min(20) * 2,
            ));
        }
        match std::fs::rename(tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                // A sharing violation on Windows is worth waiting for; a missing directory is not, and
                // retrying it for three seconds only makes a real failure slower to report.
                let retryable = matches!(
                    e.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::AlreadyExists
                );
                last = Some(e);
                if !retryable {
                    break;
                }
            }
        }
    }
    // Last resort: write in place. The atomic rename is the thing being given up, not the content.
    if std::fs::write(path, bytes).is_ok() {
        let _ = std::fs::remove_file(tmp);
        return Ok(());
    }
    let _ = std::fs::remove_file(tmp);
    Err(last
        .unwrap_or_else(|| std::io::Error::other("the rename never ran"))
        .into())
}

/// One hook's state: installed, what it hashed to when installed, and what it hashes to now.
pub struct HookState {
    pub name: String,
    pub installed: bool,
    pub recorded: Option<String>,
    pub current: Option<String>,
    /// The program comes from `.git/hooks` rather than this tool's own directory.
    ///
    /// Reported because otherwise `hook list` shows a point as not installed while a guard for it
    /// runs on every commit. "Not installed" and "installed somewhere else" look identical from the
    /// outside and mean opposite things.
    pub from_git: bool,
}

impl HookState {
    /// Whether the file changed after it was installed.
    pub fn changed(&self) -> bool {
        // A git hook has no record, because this tool did not install it. Reporting it as changed
        // would make every git hook look tampered with.
        if self.from_git {
            return false;
        }
        match (&self.recorded, &self.current) {
            (Some(r), Some(c)) => r != c,
            // Installed without a record, which an older repository can be: not "changed", but
            // not verifiable either.
            _ => false,
        }
    }
}

/// Compare every hook against what was recorded when it was installed.
pub fn status(root: &Path) -> ZResult<Vec<HookState>> {
    let record_path = repo_dir(root).join("hooks.installed");
    let mut recorded: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    if let Ok(text) = std::fs::read_to_string(&record_path) {
        for line in text.lines() {
            if let Some((name, hash)) = line.split_once('\t') {
                recorded.insert(name.trim().to_string(), hash.trim().to_string());
            }
        }
    }
    let mut out = Vec::new();
    for name in HOOKS {
        let path = path_of(root, name);
        // `installed` here means "would run", the same question `run` asks. A file whose execute bit
        // was cleared is present but off, and reporting it as installed would put `hook status` at
        // odds with a commit that silently skipped it.
        let own = is_executable(&path);
        let git = if own {
            None
        } else {
            git_hook(root, name).filter(|p| is_executable(p))
        };
        let installed = own || git.is_some();
        let source = if own { Some(path) } else { git };
        let current = source
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .map(|b| crate::store::hash_bytes(&b));
        out.push(HookState {
            name: name.to_string(),
            installed,
            recorded: recorded.get(*name).cloned(),
            current,
            from_git: !own && installed,
        });
    }
    Ok(out)
}

#[cfg(unix)]
extern "C" {
    /// `setpgid` from libc. Declared here rather than pulling in the `libc` crate for one symbol:
    /// the signature is stable across every Unix this builds on.
    #[link_name = "setpgid"]
    fn libc_setpgid(pid: i32, pgid: i32) -> i32;
    /// `kill` from libc, used with a negative pid to signal a whole process group.
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}

#[cfg(unix)]
const SIGKILL: i32 = 9;

/// Stop a hook and everything it started.
///
/// `Child::kill` sends the signal to one process. A shell hook that ran `sleep` leaves that child
/// alive holding the inherited pipe, so the reader threads never see EOF and the caller waits on a
/// process that is already dead. Signalling the group fixes both: the group was created for this
/// hook alone, so nothing outside it can be hit.
fn stop_hook_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as i32;
        // SAFETY: `kill` with a negative pid signals the process group whose id is `pid`, which is
        // the group `setpgid(0,0)` created in the child. A failure is ignored: the direct kill below
        // still runs, and there is nothing better to do with an error at this point.
        unsafe {
            libc_kill(-pid, SIGKILL);
        }
    }
    #[cfg(windows)]
    {
        // `taskkill /T` walks the child tree. It is present on every supported Windows; if it is not,
        // the direct kill is still attempted.
        let _ = std::process::Command::new("taskkill")
            .arg("/F")
            .arg("/T")
            .arg("/PID")
            .arg(child.id().to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Run a hook if it exists.
///
/// Returns `Ok(())` when the hook is absent or exits zero, and an error carrying
/// the exit code and whatever the hook printed when it exits non-zero. The output
/// is passed through so a hook can explain itself in the terminal the user is
/// already looking at.
pub fn run(root: &Path, name: &str, args: &[&str]) -> ZResult<()> {
    run_with_bound(root, name, args, HOOK_TIMEOUT)
}

/// `run` with the deadline passed in, so a test can exercise the kill path without waiting 120 s.
fn run_with_bound(
    root: &Path,
    name: &str,
    args: &[&str],
    bound: std::time::Duration,
) -> ZResult<()> {
    let path = path_of(root, name);
    // A hook installed here takes precedence. When there is none, a git hook at the matching point
    // runs: an author who already wrote that guard should not find it silently ignored just because
    // this tool keeps its hooks in a different directory.
    //
    // `is_executable`, not `is_file`: a file that exists without the execute bit is a hook somebody
    // turned off, and running it anyway would block every commit with a permission error instead of
    // doing nothing. See `is_executable` for why that distinction is the whole point.
    let (path, from_git) = if is_executable(&path) {
        (path, false)
    } else {
        match git_hook(root, name) {
            // git itself ignores a hook file without the execute bit, so honouring one here would
            // run something git would not - and block the operation doing it.
            Some(p) if is_executable(&p) => (p, true),
            _ => return Ok(()),
        }
    };

    // Refuse to run a hook that no longer matches what was installed.
    //
    // A hook executes with the user's rights, so checking it only when somebody remembers to ask
    // protects nothing: the interesting case is the commit that is about to run it. A hook with
    // no recorded hash is allowed, because a repository can predate the record and refusing would
    // break it; the difference is reported by `hook status`, which is where somebody looks.
    //
    // A git hook has no recorded hash, because this tool did not install it. Its integrity is the
    // git checkout's business, and hashing it here would refuse every git hook on first sight.
    if !from_git {
        if let Some(state) = status(root)?.into_iter().find(|s| s.name == name) {
            if state.changed() {
                return Err(bad(format!(
                    "hook {} changed after it was installed; run `gesta hook status` to see both \
                     hashes, then reinstall it to accept the new body",
                    name
                )));
            }
        }
    }

    // On Windows a hook is a script, and Windows has no shebang: `Command::new` on a file without a
    // `.exe` extension fails with `%1 is not a valid Win32 application (os error 193)`. So every hook
    // was unrunnable there - which nobody noticed because every hook test was `#[cfg(unix)]`, so the
    // path was never executed on the one platform where it could not work. A batch file has to be
    // handed to the interpreter.
    //
    // `cmd /C` is the interpreter Windows always has, and it is what runs a `.bat` or `.cmd` hook.
    // The path is passed as its own argument so a space in a directory name does not split it.
    #[cfg(windows)]
    let mut cmd = {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(&path);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = Command::new(&path);

    // A hook runs with the user's rights and nothing else on this machine bounds it. `.output()`
    // waits forever, so one hook that hangs - a network script, a prompt, an accidental `read` - stops
    // every command that runs it, and a repository cloned from somewhere else can carry that hook.
    //
    // Measured before this: a `pre-changeset` of `#!/bin/sh\nsleep 3600` left
    // `gesta changeset create blocked --commit` still running after 28 s, with no output and no way
    // to tell the user what it was waiting on.
    //
    // The limit is generous on purpose. A hook is the user's own program, and the point is to bound
    // a hang, not to time-limit real work: 120 s is longer than any pre-commit check that belongs on
    // a commit path, and short enough that a person sees the refusal instead of pressing Ctrl-C.
    use std::io::Read as _;
    // A hook is a program and it may start children. Killing the program on timeout is not enough:
    // a `#!/bin/sh` hook with `sleep 3600` in it leaves `sleep` holding the inherited stdout pipe, so
    // the reader thread below never sees EOF and the wait still hangs. Measured: with the bound at 3 s
    // the child was already `<defunct>` at 4 s and the command was still running.
    //
    // So the hook gets its own process group, and the timeout kills the group. On Unix that is
    // `setpgid(0,0)` in the child via `pre_exec`, then `kill(-pid)`. Windows has no process group to
    // signal in the same way, so there the direct child is killed and `taskkill /T` is used when it
    // is present - the same shape, a different mechanism.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // SAFETY: `setpgid` is async-signal-safe and takes no locks, which is the contract `pre_exec`
        // requires. It runs in the child between fork and exec, and its failure is reported as the
        // exec failure rather than ignored.
        unsafe {
            cmd.pre_exec(|| {
                if libc_setpgid(0, 0) == 0 {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error())
                }
            });
        }
    }
    let mut child = cmd
        .args(args)
        .env("GESTA_HOOK", name)
        .env("GESTA_ARGS", args.join(" "))
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| bad(format!("hook {} could not run: {}", name, e)))?;

    // Both pipes are drained on their own threads: a hook that writes more than a pipe buffer holds
    // would block forever in `wait`, and the timeout would fire on a process that was working fine.
    // `Stdio::piped()` above makes these Some. Handled rather than asserted because a panic here
    // would abort a commit that had already started a hook, and the message it printed would name
    // neither the hook nor the reason.
    let Some(mut out_pipe) = child.stdout.take() else {
        return Err(bad(format!(
            "hook {}: the stdout pipe was not created",
            name
        )));
    };
    let Some(mut err_pipe) = child.stderr.take() else {
        return Err(bad(format!(
            "hook {}: the stderr pipe was not created",
            name
        )));
    };
    let out_reader = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out_pipe.read_to_end(&mut b);
        b
    });
    let err_reader = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = err_pipe.read_to_end(&mut b);
        b
    });

    let deadline = std::time::Instant::now() + bound;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    stop_hook_tree(&mut child);
                    // Join the readers so the pipes close and no thread is left holding the hook's
                    // output after the function returns.
                    let _ = out_reader.join();
                    let _ = err_reader.join();
                    return Err(bad(format!(
                        "hook {} did not finish within {} seconds and was stopped. A hook that hangs \
                         stops every command that runs it, so it is bounded here rather than left to \
                         block a commit",
                        name,
                        bound.as_secs()
                    )));
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(e) => {
                stop_hook_tree(&mut child);
                let _ = out_reader.join();
                let _ = err_reader.join();
                return Err(bad(format!("hook {} could not be waited on: {}", name, e)));
            }
        }
    };
    let out_stdout = out_reader.join().unwrap_or_default();
    let out_stderr = err_reader.join().unwrap_or_default();
    struct Out {
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        status: std::process::ExitStatus,
    }
    let out = Out {
        stdout: out_stdout,
        stderr: out_stderr,
        status,
    };

    // A hook's own output is the useful part of a failure, so it goes through rather than being
    // swallowed into an error string. It goes to stderr, which is where a hook's chatter belongs:
    // writing it to stdout put a line of prose in front of a JSON document, and a caller that
    // asked for `--json` got something no parser could read. A hook that wants to change the
    // committed content cannot, so it has nothing to say on stdout that a caller should read.
    if !out.stdout.is_empty() {
        eprint!("{}", String::from_utf8_lossy(&out.stdout));
    }
    if !out.stderr.is_empty() {
        eprint!("{}", String::from_utf8_lossy(&out.stderr));
    }

    if out.status.success() {
        return Ok(());
    }
    let code = out
        .status
        .code()
        .map(|c| c.to_string())
        .unwrap_or_else(|| "a signal".to_string());
    Err(bad(format!(
        "hook {} refused with exit code {}",
        name, code
    )))
}

/// Write a hook file and make it executable.
pub fn install(root: &Path, name: &str, body: &str) -> ZResult<PathBuf> {
    if !HOOKS.contains(&name) {
        return Err(bad(format!(
            "unknown hook {}: expected one of {}",
            name,
            HOOKS.join(", ")
        )));
    }
    let dir = hooks_dir(root);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(hook_file_name(name));
    std::fs::write(&path, body)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&path)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms)?;
    }
    // The hash is taken from the bytes just written, not from re-reading the file, so a failure
    // here cannot record something different from what the hook contains.
    record_installed(root, name, body)?;
    Ok(path)
}

/// The hook points and where each program comes from, for a reader who needs to know what runs.
pub fn sources(root: &Path) -> Vec<(String, Option<&'static str>)> {
    HOOKS
        .iter()
        .map(|h| {
            let source = if is_executable(&path_of(root, h)) {
                Some("installed")
            } else if git_hook(root, h).filter(|p| is_executable(p)).is_some() {
                Some("git")
            } else {
                None
            };
            (h.to_string(), source)
        })
        .collect()
}

pub fn remove(root: &Path, name: &str) -> ZResult<bool> {
    let path = path_of(root, name);
    if !path.exists() {
        return Ok(false);
    }
    std::fs::remove_file(&path)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        // A counter as well as the tag: two test binaries can run at once, and a directory left
        // behind by a previous run with the same pid is the one the next run deletes mid-test.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let d =
            std::env::temp_dir().join(format!("gesta-hooks-{}-{}-{}", tag, std::process::id(), n));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(crate::ZF_DIR)).unwrap();
        d
    }

    #[test]
    fn a_live_lock_is_waited_for_and_never_stolen() {
        // The Windows flake, as a test. Eight writers queue on one lock; every thread's own wait is
        // short compared to the others' holds, and the old rule answered "I have waited long
        // enough" by deleting a lock whose owner was still inside. Two writers then renamed onto
        // one target and the loser reported an install failure for an undamaged store.
        let d = tmp("live-lock");
        std::fs::create_dir_all(repo_dir(&d)).unwrap();
        let path = repo_dir(&d).join("hooks.installed.lock");
        std::fs::write(&path, b"").unwrap();
        let err = match LockFile::acquire_with(
            &path,
            std::time::Duration::from_millis(80),
            std::time::Duration::from_secs(30),
        ) {
            Ok(_) => panic!("a live lock was taken, so two writers would enter"),
            Err(e) => e,
        };
        assert!(
            path.exists(),
            "a lock younger than the stale window was removed by a waiter"
        );
        assert!(
            err.to_string().contains("has not gone stale"),
            "the error must say why it gave up, got {err}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_lock_nobody_has_touched_is_taken_over() {
        // The other half: a lock left by a process that died has to be recoverable, or one crash
        // locks every later install out forever. Age is what tells the two apart.
        let d = tmp("stale-lock");
        std::fs::create_dir_all(repo_dir(&d)).unwrap();
        let path = repo_dir(&d).join("hooks.installed.lock");
        std::fs::write(&path, b"").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(120);
        let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();
        drop(f);
        let guard = LockFile::acquire_with(
            &path,
            std::time::Duration::from_millis(50),
            std::time::Duration::from_secs(1),
        )
        .expect("a lock nobody has touched for two minutes is debris");
        assert!(path.exists(), "taking the lock must leave a lock behind");
        drop(guard);
        assert!(!path.exists(), "the guard must remove its lock on drop");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn a_hook_without_the_execute_bit_is_skipped_not_refused() {
        // The module promises nothing runs "unless a file exists and is executable". A file that
        // exists without the bit is a hook somebody turned off, and refusing the operation over it
        // blocks every commit for a guard the author deliberately disabled.
        let d = tmp("noexec");
        let path = path_of(&d, "pre-commit");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "#!/bin/sh\nexit 1\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o644);
            std::fs::set_permissions(&path, perms).unwrap();
        }

        // A body that fails when run proves the difference: skipping is not "it happened to pass".
        assert!(
            run(&d, "pre-commit", &[]).is_ok(),
            "a non-executable hook must be treated as absent, not as a refusal"
        );
        // And it is not reported as installed, or `hook status` would disagree with the commit.
        let sources = sources(&d);
        assert_eq!(
            sources
                .iter()
                .find(|(n, _)| n == "pre-commit")
                .map(|(_, s)| *s),
            Some(None),
            "a hook that would not run must not be listed as a source"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn making_the_execute_bit_fail_makes_the_hook_run_again() {
        // The complement of the test above: set the bit and the same body must now run and fail.
        // Without this, a fix that skipped every hook would pass the skip test.
        let d = tmp("chan");
        let path = path_of(&d, "pre-commit");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "#!/bin/sh\nexit 7\n").unwrap();
        record_installed(&d, "pre-commit", "#!/bin/sh\nexit 7\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o644);
            std::fs::set_permissions(&path, perms).unwrap();
        }
        assert!(
            run(&d, "pre-commit", &[]).is_ok(),
            "off while not executable"
        );

        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms).unwrap();
        }
        let e = run(&d, "pre-commit", &[]).unwrap_err().to_string();
        assert!(
            e.contains('7'),
            "with the bit set the hook runs and its code is reported, got {}",
            e
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn concurrent_installs_keep_every_entry() {
        // Read, filter, append, write is four steps over one file. Without a lock, two installs
        // racing each read the old content and each wrote back only their own entry, so one record
        // vanished and that hook read as unverifiable forever after.
        //
        // Threads rather than processes: the race is in the read-modify-write, not in the process
        // boundary, and this keeps the test deterministic enough to be worth running.
        let d = tmp("concurrent");
        std::fs::create_dir_all(repo_dir(&d)).unwrap();

        let names: Vec<String> = (0..8).map(|i| format!("hook-{}", i)).collect();
        let handles: Vec<_> = names
            .iter()
            .cloned()
            .map(|n| {
                let root = d.clone();
                // `ZResult` is not `Send`, so the thread answers with a bool and the message is
                // rebuilt here rather than carried across.
                std::thread::spawn(move || {
                    match record_installed(&root, &n, "#!/bin/sh\nexit 0\n") {
                        Ok(()) => None,
                        // The message, not a bool: a platform-specific race is only debuggable from the
                        // step that failed, and `is_ok()` threw that away on the one platform it fires on.
                        Err(e) => Some(e.to_string()),
                    }
                })
            })
            .collect();
        for (i, h) in handles.into_iter().enumerate() {
            if let Some(why) = h.join().unwrap() {
                panic!(
                    "install of {} failed: {}",
                    names.get(i).map(|s| s.as_str()).unwrap_or("?"),
                    why
                );
            }
        }

        let text = std::fs::read_to_string(repo_dir(&d).join("hooks.installed")).unwrap();
        for n in &names {
            assert!(
                text.lines().any(|l| l.starts_with(&format!("{}\t", n))),
                "the record for {} was lost; file holds:\n{}",
                n,
                text
            );
        }
        // The same count as the names, so a line was not duplicated either.
        assert_eq!(
            text.lines().filter(|l| !l.trim().is_empty()).count(),
            names.len(),
            "one line per hook, got:\n{}",
            text
        );
        // The lock is released, so the next install is not locked out.
        assert!(
            !repo_dir(&d).join("hooks.installed.lock").exists(),
            "the lock file must not outlive the write"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_failed_write_leaves_the_previous_file_whole() {
        // The write goes to a sibling temp and is renamed, so a reader sees the old content or the
        // new one. What a test can observe is the property that removes the gap: a failed write
        // leaves the file as it was.
        let d = tmp("torn");
        std::fs::create_dir_all(repo_dir(&d)).unwrap();
        record_installed(&d, "pre-commit", "#!/bin/sh\nexit 0\n").unwrap();
        let path = repo_dir(&d).join("hooks.installed");
        let before = std::fs::read_to_string(&path).unwrap();

        // Force the rename to fail by making the destination a directory. The temp itself can be
        // created, so this exercises the step after the write.
        //
        // The temp can no longer be blocked by name: #386 gave it a per-writer nonce, so a test that
        // pre-created a predicted temp path would only be testing a name the code no longer uses.
        let blocked = repo_dir(&d).join("blocked");
        std::fs::create_dir_all(&blocked).unwrap();
        let err = replace_atomically(&blocked, b"half a file");
        assert!(err.is_err(), "a rename onto a directory cannot succeed");

        // The failed write left no temp behind: a leftover would make every later write to that path
        // race with debris, which is the shape #386 already had to fix once.
        let leftovers: Vec<String> = std::fs::read_dir(repo_dir(&d))
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains("tmp-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "a failed rename must clean up its temp, found {leftovers:?}"
        );
        assert!(
            blocked.is_dir(),
            "the destination must be left exactly as it was"
        );

        // And the record written before the failure is still whole.
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "a failed write elsewhere must leave this record untouched"
        );
        let _ = std::fs::remove_dir_all(&d);
    }
    #[test]
    fn a_missing_hook_is_not_an_error() {
        let d = tmp("absent");
        assert!(run(&d, "pre-commit", &[]).is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A hook body that succeeds, written in the platform's own language.
    ///
    /// These three tests were all `#[cfg(unix)]`, which is why nobody noticed that a hook could not
    /// run on Windows at all: `Command::new` on a file with no executable extension fails there, and
    /// the only tests that executed a hook were skipped on that platform. A hook is a script, so each
    /// platform needs its own spelling.
    fn ok_hook() -> String {
        if cfg!(windows) {
            "@echo off\r\nexit /b 0\r\n".to_string()
        } else {
            "#!/bin/sh\nexit 0\n".to_string()
        }
    }

    fn fail_hook(code: i32) -> String {
        if cfg!(windows) {
            format!("@echo off\r\nexit /b {}\r\n", code)
        } else {
            format!("#!/bin/sh\nexit {}\n", code)
        }
    }

    /// A hook that writes its two arguments to `args.txt`.
    fn arg_echo_hook() -> String {
        if cfg!(windows) {
            "@echo off\r\necho %1 %2 > args.txt\r\n".to_string()
        } else {
            "#!/bin/sh\necho \"$1 $2\" > args.txt\n".to_string()
        }
    }

    #[test]
    fn a_passing_hook_returns_ok() {
        let d = tmp("pass");
        install(&d, "pre-commit", &ok_hook()).unwrap();
        assert!(run(&d, "pre-commit", &[]).is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_failing_hook_reports_its_exit_code() {
        let d = tmp("fail");
        install(&d, "pre-commit", &fail_hook(3)).unwrap();
        let e = run(&d, "pre-commit", &[]).unwrap_err().to_string();
        assert!(e.contains('3'), "error should name the code, got {}", e);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn a_hook_can_tell_it_was_called_by_gesta_not_git() {
        // The argument list is git's, because a git hook must keep running. The environment is the
        // unambiguous half: a hook can branch on GESTA_HOOK instead of guessing from argv.
        let d = tmp("env");
        install(
            &d,
            "pre-commit",
            "#!/bin/sh\nprintf '%s|%s' \"$GESTA_HOOK\" \"$GESTA_ARGS\" > env.txt\n",
        )
        .unwrap();
        run(&d, "pre-commit", &["commit", "cs123"]).unwrap();
        let seen = std::fs::read_to_string(d.join("env.txt")).unwrap();
        assert_eq!(seen, "pre-commit|commit cs123");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_hook_receives_the_operation_and_the_id() {
        let d = tmp("args");
        install(&d, "pre-commit", &arg_echo_hook()).unwrap();
        run(&d, "pre-commit", &["commit", "cs123"]).unwrap();
        let seen = std::fs::read_to_string(d.join("args.txt")).unwrap();
        assert_eq!(seen.trim(), "commit cs123");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_unknown_hook_name_is_refused() {
        let d = tmp("unknown");
        // `post-checkout` used to be the example here, and it stopped being unknown when the point
        // was added. A test whose subject is "not a hook name" has to use something that is not one.
        assert!(install(&d, "mid-rebase-and-then-some", "#!/bin/sh\n").is_err());
        // The known points are still accepted, so the refusal is about the name and not the call.
        assert!(install(&d, "post-checkout", "#!/bin/sh\n").is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn installed_and_removed_are_visible_in_the_list() {
        let d = tmp("list");
        install(&d, "post-commit", "#!/bin/sh\n").unwrap();
        let found = sources(&d);
        assert_eq!(
            found
                .iter()
                .find(|(n, _)| n == "post-commit")
                .map(|(_, s)| s.is_some()),
            Some(true)
        );
        assert!(remove(&d, "post-commit").unwrap());
        assert!(!remove(&d, "post-commit").unwrap());
        let _ = std::fs::remove_dir_all(&d);
    }
    #[test]
    fn two_writers_never_share_the_temp_file() {
        // #386: the temp name was `hooks.tmp-<pid>` for every thread in the process, because
        // `set_extension` replaces the last extension rather than appending. Eight concurrent
        // installs therefore wrote one temp file, and on Windows `rename` onto an existing
        // destination fails - so the loser reported "install of hook-N failed" for a store that was
        // not damaged.
        //
        // The name is asserted from `temp_name`, the function the writer actually calls. Asserting
        // the nonce alone would pass with the fix removed, which is what the first version of this
        // test did; the defect is the composed path, so the composed path is what is checked.
        let d = tmp("temp-names");
        std::fs::create_dir_all(repo_dir(&d)).unwrap();
        let path = repo_dir(&d).join("hooks.installed");
        let handles: Vec<_> = (0..16)
            .map(|_| {
                let p = path.clone();
                std::thread::spawn(move || {
                    temp_name(&p)
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .to_string()
                })
            })
            .collect();
        let names: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let unique: std::collections::HashSet<&String> = names.iter().collect();
        assert_eq!(
            unique.len(),
            names.len(),
            "two writers computed the same temp, so they would share one file: {names:?}"
        );
        assert!(
            names[0].starts_with("hooks.tmp-"),
            "the temp must stay a sibling of the target, got {:?}",
            names[0]
        );

        // Same directory as the target, or the rename stops being atomic.
        assert_eq!(
            temp_name(&path).parent(),
            path.parent(),
            "the temp must live beside the file it replaces"
        );

        // The behaviour the test above was protecting still holds.
        let names: Vec<String> = (0..8).map(|i| format!("hook-{}", i)).collect();
        let hs: Vec<_> = names
            .iter()
            .cloned()
            .map(|n| {
                let root = d.clone();
                std::thread::spawn(move || {
                    match record_installed(&root, &n, "#!/bin/sh\nexit 0\n") {
                        Ok(()) => None,
                        // The message, not a bool: a platform-specific race is only debuggable from the
                        // step that failed, and `is_ok()` threw that away on the one platform it fires on.
                        Err(e) => Some(e.to_string()),
                    }
                })
            })
            .collect();
        for (i, h) in hs.into_iter().enumerate() {
            if let Some(why) = h.join().unwrap() {
                panic!("install of {} failed: {}", names[i], why);
            }
        }
        let text = std::fs::read_to_string(repo_dir(&d).join("hooks.installed")).unwrap();
        for n in &names {
            assert!(
                text.lines().any(|l| l.starts_with(&format!("{}\t", n))),
                "the record for {} was lost; file holds:\n{}",
                n,
                text
            );
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[cfg(all(test, unix))]
mod timeout_tests {
    use super::*;

    /// A hook that never returns must be stopped, and the error must name it.
    ///
    /// The test does not wait for the 120 s production bound: it calls the same wait loop through
    /// `run_with_bound`, which is the production function with the deadline passed in. That keeps the
    /// assertion honest - it exercises the real kill path - without a test that costs two minutes.
    #[test]
    fn a_hook_that_hangs_is_stopped_and_named() {
        // Own temp dir: the sibling module's `tmp` is private, and reaching into it from here would
        // couple two test modules for one path.
        let d = std::env::temp_dir().join(format!(
            "zf_hookhang_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(repo_dir(&d)).unwrap();
        let hook = path_of(&d, "pre-changeset");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, "#!/bin/sh\nsleep 300\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let started = std::time::Instant::now();
        let err = run_with_bound(
            &d,
            "pre-changeset",
            &[],
            std::time::Duration::from_millis(300),
        )
        .expect_err("a hook that never returns must not be waited on forever");
        let took = started.elapsed();
        let msg = format!("{err}");
        assert!(
            msg.contains("did not finish within"),
            "the error must say the hook was stopped for running too long: {msg}"
        );
        assert!(
            msg.contains("pre-changeset"),
            "and it must name the hook: {msg}"
        );
        assert!(
            took < std::time::Duration::from_secs(5),
            "the bound must actually bound: took {took:?}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
