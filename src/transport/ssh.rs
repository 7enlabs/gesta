//! Speaking git's wire protocol over ssh, the way git itself does it.
//!
//! `git@github.com:owner/repo` and `ssh://git@host:port/owner/repo` both mean one thing: run
//! `git-upload-pack '<path>'` on the remote and talk the same pkt-line protocol down the pipe. The
//! protocol is already implemented here (`transport::gitclient`) and is transport-agnostic; what was
//! missing was a way to obtain the byte stream.
//!
//! # Why an `ssh` child, and not a linked library
//!
//! `russh` is the obvious dependency and it is the wrong trade here. It would bring tokio: this
//! binary has no async runtime, and adding one to serve a feature behind a flag is the sort of
//! decision that changes how every other module is written afterwards. git itself, and every git
//! client on this machine, spawns the system `ssh`, so the child approach is also what the reference
//! implementation does.
//!
//! What it costs, stated plainly:
//!
//!   - the user's `~/.ssh/config`, keys, `known_hosts` and agent all work, because it IS their ssh
//!   - a host key prompt goes to the child's stderr, and an interactive prompt cannot be answered
//!     from here. `BatchMode=yes` is passed so ssh fails with a message instead of hanging forever
//!     waiting on a terminal that is not there. The cost: an unknown host key is an error, not a
//!     question. That is the right default for anything a CI job runs.
//!   - the exit status has to be checked. A child that failed after writing half an advertisement
//!     would otherwise look like a short but valid response.
//!
//! # What this module does NOT do
//!
//! It does not implement SSH. It does not read a private key, prompt for a passphrase, or add a host
//! to `known_hosts`. Those are the user's ssh's job, and duplicating them is how a tool ends up with
//! its own key management and its own class of bug.

use std::io::{Read, Write};
use std::process::{Command, Stdio};

use crate::support::error::Error;

/// One ssh remote, split out of a url a person typed.
///
/// Every field here is content a user chose, and `path` reaches a shell-adjacent place: it becomes
/// one argument of the remote command. It is NOT interpolated into a shell string - see
/// `remote_command` - but it is still validated, because a path starting with `-` would be read as an
/// option by the remote `git-upload-pack` and `..` in it is worth refusing loudly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshRemote {
    /// The user to log in as. `None` lets ssh decide from its config, which is what a plain
    /// `host:path` url means.
    pub user: Option<String>,
    pub host: String,
    pub port: Option<u16>,
    /// The repository path on the remote, without a leading slash.
    pub path: String,
}

impl SshRemote {
    /// Parse the two url shapes git accepts, or return `None` when the string is not an ssh remote.
    ///
    /// Accepted:
    ///   `user@host:path`         (scp-like; no port possible, and `path` may be relative to home)
    ///   `ssh://user@host:port/path`
    ///
    /// Refused as "not ssh" (returns `None`, so the caller reports what it does support):
    ///   `https://...`, `http://...`, a bare filesystem path, a bare hostname.
    pub fn parse(url: &str) -> Option<SshRemote> {
        let url = url.trim();
        if url.is_empty() {
            return None;
        }

        // `ssh://user@host:port/path`
        if let Some(rest) = url.strip_prefix("ssh://") {
            let (authority, path) = match rest.find('/') {
                Some(i) => (&rest[..i], &rest[i + 1..]),
                // `ssh://host` with no path names the user's home as the repository, which git
                // refuses too: there is nothing to upload-pack.
                None => (rest, ""),
            };
            let (user, hostport) = match authority.rsplit_once('@') {
                Some((u, hp)) => (Some(u.to_string()).filter(|s| !s.is_empty()), hp),
                None => (None, authority),
            };
            // A bracketed IPv6 literal has colons of its own, so the port separator is looked for
            // after the closing bracket.
            let (host, port) = split_host_port(hostport)?;
            if host.is_empty() || path.is_empty() {
                return None;
            }
            return Some(SshRemote {
                user,
                host,
                port,
                path: path.to_string(),
            });
        }

        // An explicit scheme that is not ssh is not an ssh remote. Checked BEFORE the scp-like form,
        // because `https://host/path` also contains a `:`.
        if url.contains("://") {
            return None;
        }

        // `user@host:path` or `host:path`. The colon has to come before any slash: `C:/x` and
        // `./a:b` are paths, not remotes, and a Windows path is exactly the shape that breaks a
        // naive split.
        let colon = url.find(':')?;
        // A Windows drive path is the shape that breaks a naive split, and checking "a slash comes
        // before the colon" does not catch it: `C:/Users/x/repo` puts the colon at index 1 and the
        // first slash at index 2. The rule that does catch it is the drive letter itself - one
        // alphabetic character followed by a colon - which is also what git refuses to treat as a
        // host.
        if colon == 1 && url.as_bytes()[0].is_ascii_alphabetic() {
            return None;
        }
        let slash = url.find('/');
        if slash.is_some_and(|s| s < colon) {
            return None;
        }
        let (authority, path) = (&url[..colon], &url[colon + 1..]);
        if authority.is_empty() || path.is_empty() {
            return None;
        }
        let (user, host) = match authority.rsplit_once('@') {
            Some((u, h)) => (Some(u.to_string()).filter(|s| !s.is_empty()), h),
            None => (None, authority),
        };
        if host.is_empty() || host.contains('@') {
            return None;
        }
        Some(SshRemote {
            user,
            host: host.to_string(),
            // The scp-like form has no way to name a port; git uses ssh's own config for that, and so
            // does this.
            port: None,
            path: path.to_string(),
        })
    }

    /// The `user@host` half, for ssh's own diagnostics and for the error messages here.
    pub fn destination(&self) -> String {
        match &self.user {
            Some(u) => format!("{}@{}", u, self.host),
            None => self.host.clone(),
        }
    }

    /// The remote command, as ONE argument.
    ///
    /// `git-upload-pack` is given the path as a single quoted word because ssh joins the remaining
    /// arguments with spaces and hands the result to the remote shell. Quoting here means the remote
    /// shell sees the path as one word whatever is in it - the alternative, pasting the path into a
    /// command string, is a shell injection with the user's own remote as the victim.
    pub fn remote_command(&self) -> String {
        format!("git-upload-pack {}", shell_quote(&self.path))
    }

    /// The remote command for a push: the same path, the receiving end of the protocol.
    ///
    /// A push is the same pkt-line dialogue in the other direction, so the transport is the same
    /// child process with one word changed. Reading a push advertisement is still reading an
    /// advertisement; the caller is what differs.
    pub fn push_command(&self) -> String {
        format!("git-receive-pack {}", shell_quote(&self.path))
    }
}

/// Split `host:port` or `host`, honouring `[v6]:port`.
fn split_host_port(s: &str) -> Option<(String, Option<u16>)> {
    if let Some(rest) = s.strip_prefix('[') {
        let close = rest.find(']')?;
        let host = rest[..close].to_string();
        let after = &rest[close + 1..];
        let port = match after.strip_prefix(':') {
            Some(p) if !p.is_empty() => Some(p.parse::<u16>().ok()?),
            Some(_) => return None,
            None => None,
        };
        return Some((host, port));
    }
    match s.rsplit_once(':') {
        Some((h, p)) => Some((h.to_string(), Some(p.parse::<u16>().ok()?))),
        None => Some((s.to_string(), None)),
    }
}

/// Quote one word for a POSIX shell, always - a path with no special characters comes back wrapped
/// in single quotes rather than bare, so there is one shape to reason about instead of two.
fn shell_quote(word: &str) -> String {
    let mut out = String::with_capacity(word.len() + 2);
    out.push('\'');
    for c in word.chars() {
        if c == '\'' {
            // Close, escape, reopen: the only character single quotes cannot hold.
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

/// An open `ssh` child that git's pkt-line dialogue can be read from and written to.
pub struct SshSession {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    stdout: std::process::ChildStdout,
    remote: SshRemote,
    /// Set by the watchdog when it killed the child for running past `READ_TIMEOUT_SECS`.
    ///
    /// A pipe that closes because the child was killed looks exactly like a child that finished, so
    /// without this flag a deadline would be reported as "the response was short" - which sends the
    /// reader looking for a protocol problem that is not there.
    timed_out: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl SshSession {
    /// Run the remote command and keep the pipes.
    ///
    /// `BatchMode=yes` is the one non-obvious flag: without it, an unknown host key makes ssh ask a
    /// question on a terminal this process does not have, and the read below blocks until the
    /// caller gives up. With it, ssh prints why and exits, and the caller gets a message that names
    /// the host key instead of a hang.
    pub fn open(remote: &SshRemote) -> Result<SshSession, Error> {
        Self::open_with(remote, remote.remote_command())
    }

    /// Open a session that runs `git-receive-pack` on the remote.
    pub fn open_push(remote: &SshRemote) -> Result<SshSession, Error> {
        Self::open_with(remote, remote.push_command())
    }

    fn open_with(remote: &SshRemote, command: String) -> Result<SshSession, Error> {
        if let Some(problem) = refuse_host(&remote.host) {
            return Err(problem);
        }
        let destination = remote.destination();
        let mut cmd = Command::new("ssh");
        cmd.arg("-o").arg("BatchMode=yes");
        cmd.arg("-o")
            .arg(format!("ConnectTimeout={}", CONNECT_TIMEOUT_SECS));
        if let Some(port) = remote.port {
            cmd.arg("-p").arg(port.to_string());
        }
        // No pseudo-terminal: the protocol is binary and a tty would mangle it.
        cmd.arg("-T");
        cmd.arg(&destination);
        // A separate argument, which ssh joins with spaces. It is already quoted, so the remote
        // shell sees one word.
        cmd.arg(command);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Its own process group, so the watchdog can kill ssh AND whatever it spawned. Without this a
        // helper left holding the pipe keeps the read alive past the deadline.
        #[cfg(unix)]
        unsafe {
            use std::os::unix::process::CommandExt;
            cmd.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }

        let mut child = cmd.spawn().map_err(|e| {
            Error::new(
                crate::support::error::Code::Usage,
                format!(
                "could not run ssh to reach {}: {}. This transport needs an `ssh` client on PATH.",
                destination, e
            ),
            )
        })?;
        let stdin = child.stdin.take().ok_or_else(|| {
            Error::new(
                crate::support::error::Code::Usage,
                "ssh gave no stdin".to_string(),
            )
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            Error::new(
                crate::support::error::Code::Usage,
                "ssh gave no stdout".to_string(),
            )
        })?;
        let timed_out = arm_watchdog(
            child.id(),
            std::time::Duration::from_secs(READ_TIMEOUT_SECS),
        );
        Ok(SshSession {
            child,
            stdin,
            stdout,
            remote: remote.clone(),
            timed_out,
        })
    }

    /// Read the ref advertisement `git-upload-pack` writes when it starts.
    ///
    /// The stream is a sequence of pkt-lines ending with a flush packet (`0000`), and unlike HTTP
    /// there is no length header: the terminator IS the protocol. Reading to EOF would block until
    /// the child exits, which in a protocol conversation means blocking forever.
    pub fn read_advertisement(&mut self) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        loop {
            let mut head = [0u8; 4];
            self.read_exact_all(&mut head)?;
            let hex = String::from_utf8(head.to_vec())
                .map_err(|_| self.protocol_error(&out, "a length that is not hex"))?;
            let len = usize::from_str_radix(&hex, 16)
                .map_err(|_| self.protocol_error(&out, "a length that is not hex"))?;
            out.extend_from_slice(&head);
            if len == 0 {
                break;
            }
            if len < 4 {
                return Err(self.protocol_error(&out, "a pkt-line shorter than its own header"));
            }
            // The accumulator needs a ceiling here for the same reason `read_response` has one below:
            // a peer writes the length of each pkt-line, and nothing above caps how many it may send.
            // Without this guard a server that answers with an endless stream of pkt-lines grows the
            // buffer until the process is killed, which is the one failure a version control client
            // must not have when it is talking to a host it does not control.
            //
            // Measured on the code before this: `read_response` refused at MAX_RESPONSE (1 GiB) and
            // `read_advertisement` had no check at all, so the advertisement path - the first thing a
            // `forge pull` does over ssh - was the unbounded one.
            if advertisement_exceeds(out.len(), len) {
                return Err(Error::new(
                    crate::support::error::Code::Usage,
                    format!(
                        "the ssh peer's ref advertisement is larger than {} bytes of pkt-lines, which \
                         no advertisement legitimately is. Refusing to keep reading rather than \
                         growing memory until the process is killed.",
                        MAX_ADVERTISEMENT
                    ),
                ));
            }
            let mut body = vec![0u8; len - 4];
            self.read_exact_all(&mut body)?;
            out.extend_from_slice(&body);
        }
        Ok(out)
    }

    /// Send the fetch request and read the response, up to the child exiting.
    pub fn exchange(&mut self, request: &[u8]) -> Result<Vec<u8>, Error> {
        self.stdin
            .write_all(request)
            .and_then(|_| self.stdin.flush())
            .map_err(|e| {
                Error::new(
                    crate::support::error::Code::Usage,
                    format!(
                        "ssh to {} closed before the request was sent: {}",
                        self.remote.destination(),
                        e
                    ),
                )
            })?;
        let mut out = Vec::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            match self.stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    out.extend_from_slice(&buf[..n]);
                    if out.len() > MAX_RESPONSE {
                        return Err(Error::new(
                            crate::support::error::Code::Usage,
                            format!(
                            "the response from {} passed {} bytes, which is more than a fetch may \
                             hold in memory",
                            self.remote.destination(),
                            MAX_RESPONSE
                        ),
                        ));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    return Err(Error::new(
                        crate::support::error::Code::Usage,
                        format!(
                            "reading from ssh to {} failed: {}",
                            self.remote.destination(),
                            e
                        ),
                    ))
                }
            }
        }
        // The child's status is the only signal that the remote command finished cleanly. A server
        // that died after writing half a response leaves a stream that parses as a short but valid
        // one, and reporting that as success would import a truncated history.
        if self.timed_out.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(self.deadline_error());
        }
        let status = self.child.wait().map_err(|e| {
            Error::new(
                crate::support::error::Code::Usage,
                format!(
                    "waiting for ssh to {} failed: {}",
                    self.remote.destination(),
                    e
                ),
            )
        })?;
        if !status.success() {
            return Err(Error::new(
                crate::support::error::Code::Usage,
                format!(
                    "ssh to {} exited {}: {}",
                    self.remote.destination(),
                    status,
                    self.stderr_text()
                ),
            ));
        }
        Ok(out)
    }

    fn read_exact_all(&mut self, want: &mut [u8]) -> Result<(), Error> {
        let read = self.stdout.read_exact(want);
        // A killed child closes the pipe, so a deadline arrives here as the same "failed to fill whole
        // buffer" a truncated response gives. Naming it is the difference between "the remote is
        // silent" and "a protocol bug", and those point at different people.
        if self.timed_out.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(self.deadline_error());
        }
        read.map_err(|e| {
            let extra = self.stderr_text();
            // The server speaking first is the useful case: `git-upload-pack` writes its reason to
            // stderr and exits, so "does not exist", "permission denied" and "not a git repository"
            // all arrive here. Calling that "the advertisement was incomplete" sends the reader
            // looking for a protocol bug when the answer is in the message that came with it.
            Error::new(
                crate::support::error::Code::Usage,
                if extra.is_empty() {
                    format!(
                        "ssh to {} stopped before the ref list arrived: {}. Nothing was written to \
                         this repository.",
                        self.remote.destination(),
                        e
                    )
                } else {
                    format!(
                        "{} refused the fetch: {}. Nothing was written to this repository.",
                        self.remote.destination(),
                        extra
                    )
                },
            )
        })
    }

    fn deadline_error(&self) -> Error {
        Error::new(
            crate::support::error::Code::Usage,
            format!(
                "ssh to {} sent nothing for {} s, so the transfer was abandoned. A host that accepts \
                 the connection and then stays silent cannot be told apart from a slow one, so this \
                 is a deadline rather than a diagnosis.",
                self.remote.destination(),
                READ_TIMEOUT_SECS
            ),
        )
    }

    fn stderr_text(&mut self) -> String {
        let mut why = String::new();
        if let Some(mut err) = self.child.stderr.take() {
            let _ = err.read_to_string(&mut why);
        }
        why.trim().to_string()
    }

    fn protocol_error(&self, so_far: &[u8], what: &str) -> Error {
        Error::new(
            crate::support::error::Code::Usage,
            format!(
                "the response from {} is not a git advertisement: {} after {} byte(s): {:?}",
                self.remote.destination(),
                what,
                so_far.len(),
                String::from_utf8_lossy(&so_far[..so_far.len().min(80)])
            ),
        )
    }
}

/// Seconds ssh may spend establishing the connection before giving up.
const CONNECT_TIMEOUT_SECS: u64 = 20;

/// Seconds a transfer may go without a byte before it is abandoned.
///
/// ssh has no deadline for the remote command, so it is enforced on this side. Measured: a stand-in
/// ssh that slept for an hour made `forge pull` sit there until an outer `timeout 25` killed it, and
/// printed nothing - for an agent that is a hung job.
const READ_TIMEOUT_SECS: u64 = 120;

/// How much of a fetch response may be held in memory.
///
/// The existing HTTP path reads a whole pack into memory too, and that is a known limit rather than a
/// good design; this one at least refuses instead of being killed.
/// Split out from the read loop so the ceiling can be tested without emitting 64 MiB of pkt-lines
/// into a pipe: the loop is 58 s of `head -c`, the predicate is instantaneous.
fn advertisement_exceeds(so_far: usize, next_pkt: usize) -> bool {
    so_far + next_pkt > MAX_ADVERTISEMENT
}

const MAX_RESPONSE: usize = 1024 * 1024 * 1024;

/// A ref advertisement is a list of refs and their capabilities, one line each, and it is the first
/// thing an ssh fetch reads. Its size is proportional to the number of refs, not to the repository.
///
/// Measured: the advertisement of a repository with 4,773 objects and every branch in it is 13,190
/// bytes. A server with a million refs at ~120 bytes a line would be ~120 MiB, which is beyond any
/// repository this tool is meant for - and is why the ceiling is here rather than at `MAX_RESPONSE`,
/// the 1 GiB that bounds a whole fetch response. Sharing that ceiling let a hostile peer grow the
/// advertisement buffer to 1 GiB before the check fired: peak RSS measured at 1,025 MiB.
const MAX_ADVERTISEMENT: usize = 64 * 1024 * 1024;

/// Kill a child that is still running after `deadline`, and say that it was a deadline.
///
/// ssh cannot bound the remote command, so it is bounded here. A thread is the cheap way without an
/// async runtime: sleep, check liveness, kill. Killing a child that already exited is a no-op, so a
/// transfer that finishes in time pays one short-lived thread and nothing else.
fn arm_watchdog(
    pid: u32,
    deadline: std::time::Duration,
) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = flag.clone();
    if pid == 0 {
        return flag;
    }
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        while started.elapsed() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(200));
            if !process_alive(pid) {
                return;
            }
        }
        if process_alive(pid) {
            seen.store(true, std::sync::atomic::Ordering::SeqCst);
            kill_pid(pid);
        }
    });
    flag
}

/// The one "stay alive for a while" program both platforms ship.
///
/// An earlier version of the deadline test used `sh -c 'sleep 60'`, which does not exist on Windows:
/// the test would have been skipped there and the stub `kill_pid` would have shipped. It did ship, CI
/// caught it at 60.04 s, and the fixture is now the portable form.
/// Is this process still running? `kill(pid, 0)` asks the kernel without sending anything.
#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

/// Windows has no `kill(pid, 0)`. `OpenProcess` plus `GetExitCodeProcess` is the equivalent, and it
/// is reached through `tasklist` rather than a new dependency: this runs once per 200 ms for at most
/// the deadline, and adding `windows-sys` to the tree for one liveness check is not a trade worth
/// making.
#[cfg(not(unix))]
fn process_alive(pid: u32) -> bool {
    use std::process::{Command, Stdio};
    let out = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {}", pid), "/NH", "/FO", "CSV"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output();
    match out {
        Ok(o) => {
            let text = String::from_utf8_lossy(&o.stdout);
            // `tasklist` prints "INFO: No tasks are running..." when nothing matches.
            text.contains(&format!("\"{}\"", pid)) || text.contains(&pid.to_string())
        }
        // A machine without `tasklist` is not a machine where this can be answered, and reporting
        // "dead" would skip the kill. Assume alive so the deadline still fires.
        Err(_) => true,
    }
}

/// Kill the child AND anything it spawned.
///
/// Killing the pid alone is not enough and the test proved it: with `sh -c 'sleep 60'` the shell died
/// and `sleep` kept the write end of the pipe open, so the read stayed blocked for the full 60 s and
/// the deadline fired late. ssh may spawn helpers of its own, so the whole process group is killed -
/// the child is put in its own group in `open` for exactly this.
#[cfg(unix)]
fn kill_pid(pid: u32) {
    unsafe {
        // Negative pid means "the process group led by pid".
        libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
}

/// Kill the child AND its tree, which is the Windows equivalent of killing the process group.
#[cfg(not(unix))]
fn kill_pid(pid: u32) {
    use std::process::{Command, Stdio};
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Hosts this module refuses before spawning anything.
fn refuse_host(host: &str) -> Option<Error> {
    if host.is_empty() {
        return Some(Error::new(
            crate::support::error::Code::Usage,
            "an ssh remote needs a host, for example git@github.com:owner/repo".to_string(),
        ));
    }
    if host.starts_with('-') {
        // `ssh -oProxyCommand=...` is a command execution primitive. A host that begins with a dash
        // would be read as an option by ssh itself.
        return Some(Error::new(
            crate::support::error::Code::Usage,
            format!(
            "refusing host {:?}: a host may not begin with a dash, because ssh would read it as an \
             option",
            host
        ),
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scp_like_form_splits_into_user_host_and_path() {
        let r = SshRemote::parse("git@github.com:owner/repo.git").unwrap();
        assert_eq!(r.user.as_deref(), Some("git"));
        assert_eq!(r.host, "github.com");
        assert_eq!(r.port, None, "the scp form cannot name a port");
        assert_eq!(r.path, "owner/repo.git");
        assert_eq!(r.destination(), "git@github.com");
    }

    #[test]
    fn the_url_form_carries_a_port_and_a_host_without_a_user() {
        let r = SshRemote::parse("ssh://git@example.com:2222/srv/repo.git").unwrap();
        assert_eq!(r.user.as_deref(), Some("git"));
        assert_eq!(r.host, "example.com");
        assert_eq!(r.port, Some(2222));
        assert_eq!(r.path, "srv/repo.git");

        let no_user = SshRemote::parse("ssh://example.com/repo.git").unwrap();
        assert_eq!(no_user.user, None);
        assert_eq!(no_user.host, "example.com");
        assert_eq!(no_user.port, None);
        assert_eq!(no_user.path, "repo.git");
    }

    #[test]
    fn an_ipv6_literal_is_not_split_at_its_own_colons() {
        // `[::1]:2222` has three colons and only the last is the port separator. Splitting at the
        // first gives a host of `[` and a port of `:1]:2222`.
        let r = SshRemote::parse("ssh://git@[::1]:2222/srv/repo.git").unwrap();
        assert_eq!(r.host, "::1");
        assert_eq!(r.port, Some(2222));
        assert_eq!(r.path, "srv/repo.git");
    }

    #[test]
    fn things_that_are_not_ssh_remotes_are_not_claimed_as_ones() {
        for url in [
            "https://github.com/owner/repo.git",
            "http://example.com/repo",
            "/srv/git/repo.git",
            "./relative/repo",
            // A Windows path: the colon is a drive letter and the slash comes after it.
            "C:/Users/x/repo",
            "github.com",
            "git@github.com:",
            "",
        ] {
            assert!(
                SshRemote::parse(url).is_none(),
                "{url:?} must not parse as an ssh remote"
            );
        }
    }

    #[test]
    fn the_remote_command_quotes_the_path_whatever_is_in_it() {
        // The path becomes one argument of a command the remote shell runs. Quoting is what stops a
        // semicolon in a repository path from being a command.
        let r = SshRemote {
            user: Some("git".to_string()),
            host: "example.com".to_string(),
            port: None,
            path: "srv/repo.git; rm -rf ~".to_string(),
        };
        assert_eq!(
            r.remote_command(),
            "git-upload-pack 'srv/repo.git; rm -rf ~'"
        );
        assert_eq!(
            r.push_command(),
            "git-receive-pack 'srv/repo.git; rm -rf ~'",
            "a push is the same transport with the receiving end named"
        );

        // The one character single quotes cannot hold.
        let quoted = SshRemote {
            user: None,
            host: "h".to_string(),
            port: None,
            path: "it's/repo".to_string(),
        };
        assert_eq!(quoted.remote_command(), "git-upload-pack 'it'\\''s/repo'");
    }

    #[test]
    fn a_host_that_would_be_read_as_an_option_is_refused() {
        // `ssh -oProxyCommand=...` runs a command. A "host" beginning with a dash is that gap.
        let err = refuse_host("-oProxyCommand=sh").expect("a dash host must be refused");
        assert!(
            format!("{err}").contains("dash"),
            "unexpected message: {err}"
        );
        assert!(refuse_host("github.com").is_none());
    }

    #[test]
    fn the_advertisement_reader_stops_at_the_flush_packet_instead_of_waiting_for_eof() {
        // A reader that waited for EOF would block forever in a protocol conversation, because the
        // child stays alive waiting for the fetch request.
        //
        // Two earlier versions of THIS TEST hung, which is the best evidence the hazard is real.
        // Both spawned a shell and tried to write the bytes from a `printf` string, and both got the
        // escaping wrong: the first wrote nothing before blocking, the second wrote a literal
        // backslash-n. Driving the pipe from Rust removes the quoting question entirely, so the only
        // thing under test is the reader.
        let mut child = std::process::Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut writer = child.stdin.take().unwrap();
        let reader = child.stdout.take().unwrap();
        // The exact bytes a one-ref advertisement starts with: a length, a line, a flush.
        // The length has to match the payload or the reader waits for bytes that never come - which
        // is what the previous fixture did: `0011` promises 17 bytes and the line held 14, so
        // `read_exact` blocked. Third time this test found the same class of bug, and the reason is
        // always the same: a hand-written fixture that nothing checks.
        let advert: &[u8] = b"000aabcde\n0000";
        writer.write_all(advert).unwrap();
        writer.flush().unwrap();

        let remote = SshRemote {
            user: None,
            host: "test".to_string(),
            port: None,
            path: "p".to_string(),
        };
        let mut session = SshSession {
            child,
            stdin: writer,
            stdout: reader,
            remote,
            timed_out: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };

        // The reader has to return with `cat` still alive and the pipe still open. That is the whole
        // property: it stops on the flush packet, not on EOF. Before the fix this call blocked until
        // the harness gave up.
        let got = session.read_advertisement().unwrap();
        assert_eq!(
            got, advert,
            "the advertisement has to come back byte for byte, ending at the flush packet"
        );

        let _ = session.child.kill();
        let _ = session.child.wait();
    }

    /// A command that stays alive well past the deadline under test, on both platforms.
    ///
    /// Two earlier fixtures were wrong in ways that hid the thing being tested:
    ///   `sh -c 'sleep 60'` does not exist on Windows at all;
    ///   `ping -n 60 127.0.0.1` on Windows answers the first reply immediately and can exit before
    ///   the 300 ms deadline, so the watchdog found the process already gone, returned without
    ///   setting its flag, and the test failed on "the watchdog has to record that it fired" - the
    ///   fixture had raced the mechanism.
    ///
    /// The child now reads its own stdin, which blocks for as long as the parent holds the pipe open
    /// and exists on both platforms. Nothing to time, nothing to race.
    fn a_child_that_waits_on_its_pipe() -> std::process::Command {
        let mut c = if cfg!(windows) {
            let mut c = std::process::Command::new("cmd");
            c.args(["/c", "more"]);
            c
        } else {
            std::process::Command::new("cat")
        };
        c.stdin(Stdio::piped());
        c
    }

    #[test]
    fn a_silent_remote_is_abandoned_instead_of_hanging() {
        // Measured: a stand-in ssh that slept for an hour made `forge pull` sit there until an outer
        // `timeout 25` killed it, and printed nothing. For an agent that is a hung job with no
        // diagnosis, so the transfer is now bounded on this side.
        //
        // The deadline is shortened here rather than waited out: a 120 s test would be one nobody
        // runs. What is checked is the mechanism - the watchdog kills the child and the reader
        // reports a deadline rather than a short response.
        // The fixture has to keep a child alive holding the pipe, like a real ssh that spawned a
        // helper, or this test proves the wrong thing: killing a bare pid leaves that helper holding
        // the write end and the read blocks past the deadline - exactly the failure this test found
        // on Unix and again on Windows, where the first `#[cfg(not(unix))]` stub made the deadline a
        // no-op.
        //
        // `sleep` is the one process both platforms have: a fixture that only exists behind `sh -c`
        // would skip the interesting half of the matrix, which is what let the Windows failure ship.
        let mut cmd = a_child_that_waits_on_its_pipe();
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        unsafe {
            use std::os::unix::process::CommandExt;
            cmd.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }
        let mut child = cmd.spawn().unwrap();
        let writer = child.stdin.take().unwrap();
        let reader = child.stdout.take().unwrap();
        let timed_out = arm_watchdog(child.id(), std::time::Duration::from_millis(300));
        let mut session = SshSession {
            child,
            stdin: writer,
            stdout: reader,
            remote: SshRemote {
                user: None,
                host: "silent".to_string(),
                port: None,
                path: "p".to_string(),
            },
            timed_out: timed_out.clone(),
        };

        let started = std::time::Instant::now();
        let err = session
            .read_advertisement()
            .expect_err("a silent remote must not be read forever");
        let took = started.elapsed();
        assert!(
            timed_out.load(std::sync::atomic::Ordering::SeqCst),
            "the watchdog has to record that it fired"
        );
        assert!(
            took < std::time::Duration::from_secs(10),
            "the read has to give up quickly once the child is killed, took {:?}",
            took
        );
        let msg = format!("{err}");
        assert!(
            msg.contains("sent nothing") && msg.contains("120 s"),
            "the message has to name the deadline, not a short buffer: {msg}"
        );
        let _ = session.child.wait();
    }

    #[test]
    fn a_server_that_refuses_says_so_in_its_own_words() {
        // `git-upload-pack` writes its reason to stderr and exits. Measured against a stand-in that
        // printed "fatal: repository '/nope/x.git' does not exist": the message opened with "stopped
        // before the advertisement was complete", which reads as a protocol bug and buries the one
        // sentence that answers the question.
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c")
            .arg("echo \"fatal: repository '/nope/x.git' does not exist\" >&2; exit 128")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        let writer = child.stdin.take().unwrap();
        let reader = child.stdout.take().unwrap();
        let mut session = SshSession {
            child,
            stdin: writer,
            stdout: reader,
            remote: SshRemote {
                user: Some("git".to_string()),
                host: "host.invalid".to_string(),
                port: None,
                path: "x.git".to_string(),
            },
            timed_out: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };

        let err = session
            .read_advertisement()
            .expect_err("a refusing server is not an advertisement");
        let msg = format!("{err}");
        assert!(
            msg.contains("refused the fetch"),
            "the message has to say the server refused: {msg}"
        );
        assert!(
            msg.contains("does not exist"),
            "and it has to carry the server's own words: {msg}"
        );
        assert!(
            msg.contains("Nothing was written"),
            "and it has to say the store is untouched, because that is the question a caller asks \
             next: {msg}"
        );
        assert!(
            !msg.contains("advertisement was complete"),
            "the old wording reads as a protocol bug: {msg}"
        );
        let _ = session.child.wait();
    }

    #[test]
    #[ignore = "emits 64 MiB of pkt-lines; takes 58 s. The ceiling itself is covered by \
                advertisement_ceiling_boundary; run this with --ignored to see the real path fire"]
    fn an_advertisement_that_never_ends_is_refused_at_the_ceiling() {
        // A peer writes the length of each pkt-line, so the reader has to cap how many it will keep.
        // Without `MAX_ADVERTISEMENT` this path - the first thing an ssh fetch does - grew the buffer
        // until the process died. Measured on a stub ssh that emits 65,528-byte pkt-lines: peak RSS
        // 2,502 MiB with no ceiling, 68 MiB with it, and the refusal names the ceiling.
        //
        // The body is filled with `head -c` rather than `yes`, so a 65,528-byte pkt costs one write
        // and the test stays fast. Each iteration declares 0xfffc = 65,532 and sends exactly that.
        let body_len = 0xfffc - 4;
        let script = format!(
            "i=0; while [ $i -lt 1100 ]; do printf 'fffc'; head -c {body_len} /dev/zero; i=$((i+1)); done",
        );
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c")
            .arg(&script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        let writer = child.stdin.take().unwrap();
        let reader = child.stdout.take().unwrap();
        let mut session = SshSession {
            child,
            stdin: writer,
            stdout: reader,
            remote: SshRemote {
                user: Some("git".to_string()),
                host: "host.invalid".to_string(),
                port: None,
                path: "x.git".to_string(),
            },
            timed_out: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };

        let err = session
            .read_advertisement()
            .expect_err("an endless advertisement must be refused");
        let msg = format!("{err}");
        assert!(
            msg.contains("larger than"),
            "the refusal has to name the ceiling it hit: {msg}"
        );
        assert!(
            msg.contains(&MAX_ADVERTISEMENT.to_string()),
            "and it has to say which number, so a caller can tell a hostile peer from a huge one: {msg}"
        );
        // Kill, then reap. The child is still trying to write pkt-lines into a pipe this test has
        // stopped reading, so it blocks on a full buffer and `wait` would never return - measured as
        // a test run that hung until the harness killed it at 300 s.
        let _ = session.child.kill();
        let _ = session.child.wait();
    }

    #[test]
    fn advertisement_ceiling_boundary() {
        // The boundary, not the middle: a packet that lands exactly on the ceiling is allowed (a
        // server is entitled to send exactly as much as advertised), and one byte more is not. An
        // off-by-one here either refuses a legitimate advertisement or lets a hostile one through by
        // exactly one pkt-line.
        assert!(
            !advertisement_exceeds(0, MAX_ADVERTISEMENT),
            "exactly the ceiling is allowed"
        );
        assert!(
            !advertisement_exceeds(MAX_ADVERTISEMENT - 4, 4),
            "landing on it is allowed"
        );
        assert!(
            advertisement_exceeds(0, MAX_ADVERTISEMENT + 1),
            "one byte over is refused"
        );
        assert!(
            advertisement_exceeds(MAX_ADVERTISEMENT - 4, 5),
            "crossing it is refused"
        );
    }
}
