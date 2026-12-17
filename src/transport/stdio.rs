//! Serving git's wire protocol on stdin and stdout, for an sshd to run.
//!
//! This is the missing half of an ssh remote. An OpenSSH server already authenticates the user,
//! allocates a channel and runs one command; git's own protocol is what that command reads and
//! writes. `git-upload-pack` is such a command, and this module is gesta's:
//!
//! ```text
//! command="gesta serve --stdio",no-port-forwarding,no-pty ssh-ed25519 AAAA...
//! ```
//!
//! The client's requested command arrives in `SSH_ORIGINAL_COMMAND` (`git-upload-pack '/repo'`),
//! which is the same contract `git-shell` implements. The path is checked against the repository the
//! process was started in: an sshd forced command that serves one repository must not become a way
//! to read every repository on the host.
//!
//! Two protocol versions are answered. With `GIT_PROTOCOL=version=2` - which sshd passes only when
//! `AcceptEnv GIT_PROTOCOL` is configured - the connection starts with the v2 capability
//! advertisement and carries one request per command until the client closes it. Without it, the
//! connection starts with the v0 ref advertisement and carries one upload-pack request.
//!
//! Both services are answered: `git-upload-pack` for clone and fetch, and `git-receive-pack` for a
//! push. The client closes its write half after the pack, which is what ends the request on a pipe.
//! v2 is used for upload-pack when `GIT_PROTOCOL=version=2`; receive-pack is v0, which is what git
//! speaks for a push.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crate::support::error::{Code, Error};
use crate::transport::gitserver::{self, pkt_line};
use crate::transport::protocol_v2;
use crate::ZResult;

/// The largest protocol request accepted on the pipe.
///
/// The request is pkt-lines naming wants, haves and shallow boundaries; a real one is kilobytes.
/// Without a ceiling a client that never sends the terminating flush grows this process until the
/// kernel kills it, which is the same defence the HTTP body cap provides.
const MAX_REQUEST_BYTES: usize = 64 * 1024 * 1024;

/// The largest push pack accepted on the pipe.
///
/// The pack has no length prefix and the client closes its write half to end it, so the reader has
/// to stop somewhere. This matches the 512 MB non-streaming HTTP body cap in `docs/limits.md`.
const MAX_PACK_BYTES: usize = 512 * 1024 * 1024;

/// Refuse a body that grew past its ceiling, naming the limit rather than dying on an allocation.
fn too_large(what: &str, limit: usize) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("{what} is larger than the {limit} byte limit this server accepts"),
    )
}

/// Answer the command sshd was asked to run, reading and writing the git protocol on stdio.
pub fn serve_stdio(root: &Path) -> ZResult<()> {
    let (service, requested) = original_command();
    // `git-lfs-transfer <path> <operation>` carries two arguments, not one, and the operation is
    // spelled separately. Parse it before the path check so the repository argument stays the only
    // path that reaches the comparison.
    if service == "git-lfs-transfer" {
        let raw = requested.as_deref().unwrap_or("");
        let (path, operation) = raw.rsplit_once(char::is_whitespace).ok_or_else(|| {
            Box::new(Error::new(
                Code::Usage,
                "git-lfs-transfer needs a repository path and an operation".to_string(),
            )) as Box<dyn std::error::Error>
        })?;
        let path = unquote(path.trim());
        check_requested_path(root, Some(&path))?;
        return crate::transport::lfs_ssh::serve(root, operation.trim());
    }
    check_requested_path(root, requested.as_deref())?;
    match service.as_str() {
        "git-upload-pack" => serve_upload(root),
        "git-receive-pack" => serve_receive(root),
        other => Err(Box::new(Error::new(
            Code::Usage,
            format!(
                "sshd asked for {other}, which is not a service this server speaks: use \
                 git-upload-pack, git-receive-pack or git-lfs-transfer"
            ),
        ))),
    }
}

/// Serve a clone or fetch.
fn serve_upload(root: &Path) -> ZResult<()> {
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    if wants_v2() {
        let format = crate::store::open_db(root)
            .and_then(|c| crate::store::hash_kind(&c))
            .unwrap_or(crate::store::gitobj::HashKind::Sha1);
        out.write_all(&protocol_v2::capability_advertisement_with(
            env!("CARGO_PKG_VERSION"),
            format,
        ))?;
        out.flush()?;
        // v2 over ssh is a sequence of complete requests on one connection: `ls-refs` then one or
        // more `fetch` rounds. Each request ends with a flush, and the client closes the channel
        // when it is done asking.
        while let Some(body) = read_request(&mut input)? {
            let response = handle_v2(root, &body)?;
            out.write_all(&response)?;
            out.flush()?;
        }
        return Ok(());
    }

    out.write_all(&strip_service_banner(gitserver::advertise(root)?))?;
    out.flush()?;
    let body = read_v0_request(&mut input)?;
    let response = gitserver::upload_pack(root, &body)?;
    out.write_all(&response)?;
    out.flush()?;
    Ok(())
}

/// Serve a push.
///
/// The advertisement and the report are the same frames smart HTTP uses; the difference is where the
/// request ends. HTTP gives a Content-Length, and an ssh channel gives the client closing its write
/// half after the pack, so the body is read to end of input and handed to the same receive path.
fn serve_receive(root: &Path) -> ZResult<()> {
    if crate::transport::http::read_only() {
        return Err(Box::new(Error::new(
            Code::Usage,
            "this server is a read-only replica: send the push to the primary".to_string(),
        )));
    }
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    out.write_all(&strip_service_banner(gitserver::advertise_receive(root)?))?;
    out.flush()?;

    let body = read_receive_request(&mut input)?;
    let pusher = std::env::var("USER").unwrap_or_else(|_| "ssh".to_string());
    let report = gitserver::receive_pack_scoped(root, &body, None, None, &pusher)?;
    out.write_all(&report)?;
    out.flush()?;
    Ok(())
}

/// The service and path an sshd forced command was asked for.
///
/// sshd puts the client's command in `SSH_ORIGINAL_COMMAND`. An empty value means the client asked
/// for an interactive shell, which has nothing to serve; it is treated as upload-pack of the
/// current repository so an operator testing the key by hand gets a protocol stream rather than a
/// hang.
fn original_command() -> (String, Option<String>) {
    let raw = std::env::var("SSH_ORIGINAL_COMMAND").unwrap_or_default();
    let raw = raw.trim();
    if raw.is_empty() {
        return ("git-upload-pack".to_string(), None);
    }
    let mut parts = raw.splitn(2, char::is_whitespace);
    let service = parts.next().unwrap_or("git-upload-pack").to_string();
    let path = parts
        .next()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(unquote);
    (service, path)
}

/// Undo the one quoting shape git uses for a repository path: `'...'`, with `'\''` for a quote.
fn unquote(raw: &str) -> String {
    let raw = raw.trim();
    let inner = raw
        .strip_prefix('\'')
        .and_then(|r| r.strip_suffix('\''))
        .unwrap_or(raw);
    inner.replace("'\\''", "'")
}

/// Refuse a path that is not the repository this process was started in.
///
/// Without this an sshd forced command for one repository answers `git-upload-pack '/etc'` for any
/// path the process can read. The comparison is on canonical paths, so `..` and a symlink cannot
/// name something outside by spelling.
fn check_requested_path(root: &Path, requested: Option<&str>) -> ZResult<()> {
    let Some(requested) = requested else {
        return Ok(());
    };
    if requested.is_empty() || requested == "." {
        return Ok(());
    }
    let root = std::fs::canonicalize(root).map_err(|e| {
        Box::new(Error::new(
            Code::Usage,
            format!(
                "could not resolve the repository at {}: {}",
                root.display(),
                e
            ),
        )) as Box<dyn std::error::Error>
    })?;
    let candidate = PathBuf::from(requested);
    let candidate = if candidate.is_absolute() {
        candidate
    } else {
        root.join(candidate)
    };
    let candidate = std::fs::canonicalize(&candidate).map_err(|e| {
        Box::new(Error::new(
            Code::Usage,
            format!(
                "the ssh client asked for {}, which does not exist: {}",
                candidate.display(),
                e
            ),
        )) as Box<dyn std::error::Error>
    })?;
    if candidate != root {
        return Err(Box::new(Error::new(
            Code::Usage,
            format!(
                "this server serves {} and refuses {}: an sshd forced command must not become a \
                 way to read other repositories",
                root.display(),
                candidate.display()
            ),
        )));
    }
    Ok(())
}

/// Whether the client asked for protocol v2 in the environment sshd passed through.
fn wants_v2() -> bool {
    std::env::var("GIT_PROTOCOL")
        .map(|v| v.split(':').any(|part| part.trim() == "version=2"))
        .unwrap_or(false)
}

/// Strip the `# service=` banner smart HTTP needs and ssh does not.
///
/// Both advertisements (upload-pack and receive-pack) start the same way; an ssh client would read
/// that line as a ref, so it is removed with the flush that follows it.
fn strip_service_banner(full: Vec<u8>) -> Vec<u8> {
    // The first pkt-line is `# service=git-upload-pack` or `# service=git-receive-pack`.
    let Some(len) = full
        .get(..4)
        .and_then(|h| std::str::from_utf8(h).ok())
        .and_then(|h| usize::from_str_radix(h, 16).ok())
    else {
        return full;
    };
    if len < 4 || len > full.len() {
        return full;
    }
    let mut rest = &full[len..];
    if rest.starts_with(b"0000") {
        rest = &rest[4..];
    }
    rest.to_vec()
}

/// Handle one complete v2 request.
fn handle_v2(root: &Path, body: &[u8]) -> ZResult<Vec<u8>> {
    let command = protocol_v2::command_of(body).unwrap_or_default();
    match command.as_str() {
        "ls-refs" => {
            let served = crate::transport::http::open_repo_for_serve(root)?;
            let head = head_branch(&served.refs);
            protocol_v2::ls_refs(body, &served.refs, head.as_deref())
        }
        "fetch" => fetch_v2(root, body),
        other => Ok(error_line(&format!("unknown v2 command {other:?}"))),
    }
}

/// The branch a clone should check out: `main` when it exists, otherwise the first advertised ref.
fn head_branch(refs: &[(String, String)]) -> Option<String> {
    if refs.iter().any(|(name, _)| name == "main") {
        return Some("main".to_string());
    }
    refs.first().map(|(name, _)| name.clone())
}

/// One `fetch` request: the same answers the HTTP handler gives, on a pipe.
fn fetch_v2(root: &Path, body: &[u8]) -> ZResult<Vec<u8>> {
    let (wants, haves, done) = protocol_v2::parse_fetch(body);
    let (deepen, client_shallow, unsupported) = protocol_v2::parse_shallow_request(body);
    if let Some(name) = unsupported {
        return Ok(error_line(&format!(
            "{name} is not supported by this server"
        )));
    }
    let (filter, bad_filter) = protocol_v2::parse_filter(body);
    if let Some(spec) = bad_filter {
        return Ok(error_line(&format!(
            "filter {spec} is not supported by this server"
        )));
    }
    if wants.is_empty() {
        return Ok(crate::transport::gitserver::flush());
    }

    let served = crate::transport::http::open_repo_for_serve(root)?;
    let known: Vec<String> = haves
        .iter()
        .filter(|h| served.refs.iter().any(|(_, s)| s == *h))
        .cloned()
        .collect();

    if !haves.is_empty() && !done {
        if protocol_v2::parse_wait_for_done(body) {
            return Ok(protocol_v2::acknowledgments_waiting(&haves, &known));
        }
        let mut out = if deepen.is_some() && !known.is_empty() {
            protocol_v2::acknowledgments_followed(&haves, &known)
        } else {
            protocol_v2::acknowledgments(&haves, &known)
        };
        if let Some(depth) = deepen {
            if !known.is_empty() {
                let plan = gitserver::shallow_pack_with_filter_hash(
                    served.objects,
                    &wants,
                    &haves,
                    depth,
                    &client_shallow,
                    filter.as_ref(),
                    served.hash,
                )?;
                out.extend(protocol_v2::shallow_info(&plan.shallow, &plan.unshallow));
                out.extend(protocol_v2::fetch_response(&plan.pack));
            }
        }
        return Ok(out);
    }

    if let Some(depth) = deepen {
        let plan = gitserver::shallow_pack_with_filter_hash(
            served.objects,
            &wants,
            &haves,
            depth,
            &client_shallow,
            filter.as_ref(),
            served.hash,
        )?;
        let mut out = protocol_v2::shallow_info(&plan.shallow, &plan.unshallow);
        out.extend(protocol_v2::fetch_response(&plan.pack));
        return Ok(out);
    }

    let v0 = protocol_v2::v0_fetch_body(&wants, &haves, done);
    let raw = gitserver::upload_pack_with_filter(root, &v0, filter.as_ref())?;
    let pack = crate::transport::http::strip_v0_framing(&raw);
    Ok(protocol_v2::fetch_response(&pack))
}

/// A v2 error: one `ERR` pkt-line, which the client prints instead of waiting for a section.
fn error_line(message: &str) -> Vec<u8> {
    pkt_line(format!("ERR {message}\n").as_bytes())
}

/// Read one pkt-line from a stream, or `None` at end of input.
fn read_pkt<R: Read>(input: &mut R) -> std::io::Result<Option<Vec<u8>>> {
    let mut head = [0u8; 4];
    match input.read_exact(&mut head) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = std::str::from_utf8(&head)
        .ok()
        .and_then(|h| usize::from_str_radix(h, 16).ok())
        .unwrap_or(0);
    let mut raw = head.to_vec();
    if len >= 4 {
        let mut payload = vec![0u8; len - 4];
        input.read_exact(&mut payload)?;
        raw.extend_from_slice(&payload);
    }
    Ok(Some(raw))
}

/// Read one v2 request: every pkt-line up to and including the terminating flush.
fn read_request<R: Read>(input: &mut R) -> std::io::Result<Option<Vec<u8>>> {
    read_request_capped(input, MAX_REQUEST_BYTES)
}

/// `read_request` with an explicit ceiling, so the refusal can be tested without 64 MiB.
fn read_request_capped<R: Read>(input: &mut R, limit: usize) -> std::io::Result<Option<Vec<u8>>> {
    let mut body = Vec::new();
    while let Some(raw) = read_pkt(input)? {
        if body.len().saturating_add(raw.len()) > limit {
            return Err(too_large("a protocol request", limit));
        }
        let flush = raw == b"0000";
        body.extend_from_slice(&raw);
        if flush {
            return Ok(Some(body));
        }
    }
    if body.is_empty() {
        Ok(None)
    } else {
        Ok(Some(body))
    }
}

/// Read one v0 upload-pack request: wants, a flush, haves, then `done`.
///
/// A client that sent `done` is waiting for the pack, not for another question, so the read stops
/// there. A negotiation that ends a round without `done` is answered by the HTTP path's round
/// handling; over a pipe that would need an ACK written between reads, and this reader does not
/// claim it.
fn read_v0_request<R: Read>(input: &mut R) -> std::io::Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(raw) = read_pkt(input)? {
        if body.len().saturating_add(raw.len()) > MAX_REQUEST_BYTES {
            return Err(too_large("a protocol request", MAX_REQUEST_BYTES));
        }
        let done = raw.len() > 4 && &raw[4..] == b"done\n";
        body.extend_from_slice(&raw);
        if done {
            break;
        }
    }
    Ok(body)
}

/// Read one receive-pack request: the command pkt-lines, a flush, then the pack to end of input.
///
/// The pack has no length prefix in this protocol. Over HTTP the request body ends where the server
/// stops reading; over a pipe the client shuts down its write half after the pack, so reading to end
/// of input is what the protocol means. A push that carries no objects closes at the flush and the
/// body is the commands alone.
fn read_receive_request<R: Read>(input: &mut R) -> std::io::Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(raw) = read_pkt(input)? {
        let flush = raw == b"0000";
        body.extend_from_slice(&raw);
        if flush {
            break;
        }
    }
    // A deletion, or a command that sets a ref to the id it already has, carries no pack and the
    // client keeps its write half open while it waits for the report. Reading to end of input there
    // is a deadlock, so the commands decide whether a pack follows.
    if !push_carries_objects(&body) {
        return Ok(body);
    }
    let pack = read_pack_capped(input, MAX_PACK_BYTES)?;
    body.extend_from_slice(&pack);
    Ok(body)
}

/// Read the pack to end of input, but stop one byte past the ceiling so the refusal can name it.
///
/// The client closes its write half to end the pack, so EOF is the only terminator the protocol
/// provides. `take` bounds the allocation instead of trusting the peer to stop.
fn read_pack_capped<R: Read>(input: &mut R, limit: usize) -> std::io::Result<Vec<u8>> {
    let mut pack = Vec::new();
    let mut bounded = input.take(limit as u64 + 1);
    bounded.read_to_end(&mut pack)?;
    if pack.len() > limit {
        return Err(too_large("a push pack", limit));
    }
    Ok(pack)
}

/// Whether any command in a receive-pack request can carry objects.
///
/// A deletion names the zero id and a no-op names the id the ref already has; neither sends a pack.
fn push_carries_objects(commands: &[u8]) -> bool {
    let zero = "0".repeat(40);
    gitserver::read_pkt_lines(commands).iter().any(|line| {
        let mut parts = line.split_whitespace();
        let (Some(old), Some(new)) = (parts.next(), parts.next()) else {
            return false;
        };
        new != zero && new != old
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_service_command_is_split_from_its_path() {
        // sshd puts the client's command here unparsed; a path with a space is quoted by git.
        std::env::set_var("SSH_ORIGINAL_COMMAND", "git-upload-pack '/srv/my repo.git'");
        let (service, path) = original_command();
        assert_eq!(service, "git-upload-pack");
        assert_eq!(path.as_deref(), Some("/srv/my repo.git"));
        std::env::remove_var("SSH_ORIGINAL_COMMAND");
    }

    #[test]
    fn a_pushed_path_outside_the_served_repository_is_refused() {
        let root = std::env::temp_dir().join(format!("gesta-stdio-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let other = std::env::temp_dir();
        let err = check_requested_path(&root, Some(other.to_str().unwrap()))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("refuses"),
            "the refusal must say the path is outside: {err}"
        );
        assert!(check_requested_path(&root, Some(".")).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_deletion_or_a_noop_carries_no_pack_and_a_push_does() {
        let old = "a".repeat(40);
        let new = "b".repeat(40);
        let zero = "0".repeat(40);
        let request = |old: &str, new: &str| {
            [
                pkt_line(format!("{old} {new} refs/heads/main\0report-status\n").as_bytes()),
                crate::transport::gitserver::flush(),
            ]
            .concat()
        };
        assert!(!push_carries_objects(&request(&old, &zero)));
        assert!(!push_carries_objects(&request(&old, &old)));
        assert!(push_carries_objects(&request(&old, &new)));
    }

    #[test]
    fn a_request_past_its_ceiling_is_refused() {
        // Each pkt-line is 64 bytes of payload plus a 4 byte header. A ceiling of 100 bytes fits
        // one and refuses the second, which is the shape a client that never flushes would grow.
        let one = pkt_line(&[b'x'; 64]);
        let input = [one.clone(), one].concat();
        let mut cursor = std::io::Cursor::new(input);
        let err = read_request_capped(&mut cursor, 100)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("larger than the 100 byte limit"),
            "the refusal must name the ceiling: {err}"
        );
    }

    #[test]
    fn a_pack_past_its_ceiling_is_refused() {
        let mut exactly = std::io::Cursor::new(vec![0u8; 1024]);
        assert_eq!(read_pack_capped(&mut exactly, 1024).unwrap().len(), 1024);
        let mut over = std::io::Cursor::new(vec![0u8; 1025]);
        let err = read_pack_capped(&mut over, 1024).unwrap_err().to_string();
        assert!(
            err.contains("larger than the 1024 byte limit"),
            "the refusal must name the ceiling: {err}"
        );
    }
}
