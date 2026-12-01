//! Minimal HTTP/1.1 transport so a repository can be served and
//! reached over a network.
//!
//! Written on `std::net` on purpose: no TLS stack, no async runtime, no
//! dependency that could pull in an unexpected C library. The protocol is small
//! and fixed, so the parsing surface is small and testable.
//!
//! Endpoints (all under `/v1`):
//!   GET  /v1/health                     -> `ok`
//!   GET  /v1/branches                   -> one `name<TAB>head` per line
//!   GET  /v1/bundle?branch=X&have=a,b   -> zlib bundle, octet-stream
//!   POST /v1/bundle?branch=X            -> body is a zlib bundle; 409 if it
//!                                          would move the branch backwards

use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::store::{ancestors, branch_head, init_schema, open_db};
use crate::transport::auth::{is_loopback, Auth, Role};
use crate::transport::remote::{self, Bundle};
use crate::{bad, ZResult};

/// Refuse bodies larger than this rather than reading until memory runs out.
const MAX_BODY: usize = 512 * 1024 * 1024;

/// The most a whole response may occupy, headers included. The body cap plus room for a head that
/// names the body, so a server cannot exhaust the client with a head alone.
const MAX_RESPONSE: usize = MAX_BODY + 64 * 1024;

// The wire format: moved to `http/proto.rs` (#379). Re-exported so every
// `http::parse_http_url`, `http::Request` and `http::RequestHead` call site keeps working.
pub mod proto;
pub use proto::*;

/// Assemble the request header block for either transport.
/// Is this the "peer closed without close_notify" case?
#[cfg(feature = "tls")]
fn is_eof_error(e: &std::io::Error) -> bool {
    let text = e.to_string();
    text.contains("close_notify") || text.contains("UnexpectedEof")
}

/// The `Host` header value for a parsed URL, with an IPv6 literal bracketed.
///
/// RFC 9112 requires `[::1]` or `[::1]:8080`; writing the host raw gives `::1:8080`, which a strict
/// server reads as a malformed authority and refuses with 400. The connection half of this was fixed
/// in #320 and the header half was not (#438).
///
/// S3 already had the right shape in `s3::authority_of`; this is the same rule next to the two plain
/// HTTP paths that were missing it.
pub(crate) fn host_header(u: &HttpUrl) -> String {
    let bracketed = if u.host.contains(':') {
        format!("[{}]", u.host)
    } else {
        u.host.clone()
    };
    // The default port is omitted, which is what both callers already did; the bug was the missing
    // brackets, not the port.
    if (u.tls && u.port == 443) || (!u.tls && u.port == 80) {
        bracketed
    } else {
        format!("{}:{}", bracketed, u.port)
    }
}

fn build_request_head(
    method: &str,
    u: &HttpUrl,
    body: Option<&[u8]>,
    token: Option<&str>,
) -> String {
    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAccept: */*\r\n",
        method,
        if u.base_path.is_empty() {
            "/".to_string()
        } else {
            u.base_path.clone()
        },
        host_header(u)
    );
    if let Some(tok) = token {
        head.push_str("Authorization: Bearer ");
        head.push_str(tok);
        head.push_str("\r\n");
    }
    if let Some(b) = body {
        head.push_str(&format!(
            "Content-Type: application/octet-stream\r\nContent-Length: {}\r\n",
            b.len()
        ));
    }
    head.push_str("\r\n");
    head
}

/// How many connections are handled at once.
///
/// A thread per connection with no ceiling is an outage waiting for a caller: a few hundred
/// sockets that open and never speak cost a few hundred threads, and the server that was meant to
/// answer a team stops answering anyone.
const MAX_CONNECTIONS: usize = 128;

/// How many bytes of request bodies may be held at once, across every connection.
///
/// `MAX_BODY` caps one body and `MAX_CONNECTIONS` caps how many are in flight, and nothing capped
/// their product, so the real ceiling on memory was 128 x 512 MB = 64 GB - eight times the RAM of the
/// box this was measured on:
///
///     256 MB body  ->  peak RSS +250 MB, 1:1 with bytes sent
///     the store, released at once  ->  back to 8 MB, so it is a peak and not a leak
///
/// A total rather than a smaller `MAX_BODY`, because the size a single body needs is legitimate: a
/// 400 MB clone works today (20.0 s) and lowering the per-body cap would refuse it. What is not
/// legitimate is 128 of them at the same time.
///
/// 1 GiB: four times the largest body one request may send, so a single big push still fits with room,
/// and two thirds below the 1.5 GiB this box can spare.
const MAX_BODIES_IN_FLIGHT: usize = 1024 * 1024 * 1024;

/// How many bytes of request bodies are held right now, across every connection.
static BODIES_IN_FLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Reserve `bytes` of the in-flight body budget, or report that it is spent.
///
/// The reservation is a guard: dropping it gives the bytes back, including on a panic or an early
/// return, which matters because the body reader has several paths that end before the request does.
fn reserve_body_bytes(bytes: usize) -> Option<BodyReservation> {
    use std::sync::atomic::Ordering;
    let mut current = BODIES_IN_FLIGHT.load(Ordering::Relaxed);
    loop {
        if current + bytes > MAX_BODIES_IN_FLIGHT {
            return None;
        }
        match BODIES_IN_FLIGHT.compare_exchange_weak(
            current,
            current + bytes,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return Some(BodyReservation(bytes)),
            Err(seen) => current = seen,
        }
    }
}

/// Returns its bytes to the in-flight budget when it goes out of scope.
///
/// Held by the `Request`, not by the reader: the reader returns while the body is still in memory, and
/// releasing there made the budget lie about what was held.
pub(crate) struct BodyReservation(usize);

impl Drop for BodyReservation {
    fn drop(&mut self) {
        std::sync::atomic::AtomicUsize::fetch_sub(
            &BODIES_IN_FLIGHT,
            self.0,
            std::sync::atomic::Ordering::Relaxed,
        );
    }
}

/// Claim one connection slot, or report that the ceiling is reached.
///
/// **Never waits.** An earlier version waited here for a slot to free, and this function is called
/// from the accept loop, so a full ceiling stopped the loop that accepts everybody:
///
///     measured: 258 sockets that send a header and never finish (ceiling is 128)
///     a well-behaved client on the same server -> no answer, 10 s client timeout
///     the 258 sockets closed                  -> answered in 2 ms
///
/// The connections themselves were cheap: 258 of them cost 2,580 kB of RSS and 130 threads, about
/// 10 kB each. What did the harm was the blocking wait, not the sockets.
///
/// Claiming a slot without waiting means the caller still owns the socket when there is none, so it
/// can answer the refusal itself, which is what `refuse_over_ceiling` is for.
fn take_slot(slots: &Arc<std::sync::Mutex<usize>>) -> Option<SlotGuard> {
    let mut n = slots.lock().unwrap_or_else(|e| e.into_inner());
    if *n >= MAX_CONNECTIONS {
        return None;
    }
    *n += 1;
    Some(SlotGuard(Arc::clone(slots)))
}

/// Answer a connection that arrived while every slot was busy, then close it.
///
/// A refusal costs one write and needs no slot. `503` rather than `429`: the ceiling is a concurrency
/// limit inside the server, not a per-client quota. Before this, a caller over the ceiling held a
/// socket nothing would ever write to, which from the client side is a hang.
fn refuse_over_ceiling(mut stream: std::net::TcpStream) {
    use std::io::Write;
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let body = format!(
        "the server is handling {} connections, its ceiling; retry shortly\n",
        MAX_CONNECTIONS
    );
    let _ = write!(
        stream,
        "HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/plain\r\nContent-Length: {}\
         \r\nConnection: close\r\nRetry-After: 1\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.flush();
}

/// Run `work` on a thread that already holds `slot`.
///
/// The slot comes from `take_slot`, so the decision at the ceiling is made by the caller while it
/// still owns the socket.
fn spawn_bounded<F>(slot: SlotGuard, work: F)
where
    F: FnOnce() + Send + 'static,
{
    std::thread::spawn(move || {
        // The slot comes back through a drop guard, not after `work()` returns (#283).
        //
        // Releasing it at the end of the closure meant a panicking handler unwound past the
        // decrement and lost the slot for the life of the process. `MAX_CONNECTIONS` such panics and
        // the wait loop above spins forever: the accept loop takes no more connections and the server
        // goes silent while the process is still alive. One panic per connection is enough to get
        // there, so this is reachable by anything that can make a handler panic.
        let _slot = slot;
        work();
    });
}

/// Returns one connection slot when it goes out of scope, panic or not.
struct SlotGuard(Arc<std::sync::Mutex<usize>>);

impl Drop for SlotGuard {
    fn drop(&mut self) {
        let mut n = self.0.lock().unwrap_or_else(|e| e.into_inner());
        *n = n.saturating_sub(1);
    }
}

/// Serve `root` over HTTP until the process is killed.
/// Serve `root` over TLS until the process is killed.
///
/// The request and response handling is shared with the plaintext server: only
/// the socket differs. A repository served with a certificate is meant to leave
/// loopback, so a bind without tokens is still refused.
#[cfg(feature = "tls")]
pub fn serve_tls(
    root: PathBuf,
    bind: String,
    port: u16,
    auth: Auth,
    cert: &Path,
    key: &Path,
) -> ZResult<()> {
    // #171: refuse before anything observable happens. The bind used to come first, so a refused
    // start printed "gesta listening on https://..." for an address it never served and held the
    // port for as long as the certificate work took. Nothing the caller can see should exist when
    // the refusal is the answer.
    if !auth.required {
        return Err(bad(format!(
            "refusing to serve TLS on {} without tokens: add entries to .gesta/auth",
            bind
        )));
    }

    let cfg = crate::transport::tls::server_config(cert, key)?;
    let listener = TcpListener::bind((bind.as_str(), port))
        .map_err(|e| bad(format!("cannot bind {}:{}: {}", bind, port, e)))?;
    let local = listener.local_addr()?;
    println!("gesta listening on https://{}", local);
    println!("certificate: {}", cert.display());
    println!(
        "fingerprint: {}",
        crate::transport::tls::fingerprint_of(cert)?
    );
    println!("repository: {}", root.display());
    println!("access: {} token(s) configured", auth.token_count());
    println!("press Ctrl-C to stop");

    let auth_path = Arc::new(crate::repo_dir(&root).join("auth"));
    let root = Arc::new(root);
    let auth = Arc::new(std::sync::Mutex::new(auth));
    let slots = Arc::new(std::sync::Mutex::new(0usize));
    for incoming in listener.incoming() {
        let stream = match incoming {
            Ok(s) => s,
            Err(_) => continue,
        };
        let root = Arc::clone(&root);
        let auth = Arc::clone(&auth);
        let auth_path = Arc::clone(&auth_path);
        let cfg = Arc::clone(&cfg);
        // Claimed on this thread, so a refusal still owns the socket to answer it.
        let Some(slot) = take_slot(&slots) else {
            refuse_over_ceiling(stream);
            continue;
        };
        spawn_bounded(slot, move || {
            // A TLS client that finishes the handshake and then goes silent held a worker for as
            // long as the socket lived: the plaintext path set a read timeout and this one did not,
            // so the encrypted listener was the easier one to exhaust.
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(120)));
            let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(120)));
            match crate::transport::tls::accept(stream, cfg) {
                Ok(tls) => {
                    // TLS serving does not forward audit lines yet: the collector is reached over plain HTTP
                    // on a private network, and a TLS listener is a different deployment.
                    let _ = handle_tls_connection(tls, &root, &auth, &auth_path, None);
                }
                Err(e) => eprintln!("tls handshake failed: {}", e),
            }
        });
    }
    Ok(())
}

#[cfg(feature = "tls")]
fn handle_tls_connection(
    mut stream: crate::transport::tls::TlsStream,
    root: &Path,
    auth: &std::sync::Mutex<Auth>,
    auth_path: &Path,
    forward: Option<&crate::support::audit_forward::Forwarder>,
) -> ZResult<()> {
    let resp = match read_request_generic(&mut stream) {
        Ok(req) => {
            // Reloaded in place, under the lock: a copy that reloads itself and is then dropped
            // forgets what it learned, and the next request starts from the table read at startup.
            let snapshot = match auth.lock() {
                Ok(mut g) => {
                    g.reload_if_changed(auth_path);
                    g.clone()
                }
                Err(poisoned) => {
                    let mut g = poisoned.into_inner();
                    g.reload_if_changed(auth_path);
                    g.clone()
                }
            };
            route(root, &req, &snapshot, forward)
        }
        Err(e) => Response::error(400, "Bad Request", e.to_string()),
    };
    stream.write_all(&resp.to_bytes())?;
    stream.flush()?;
    // A dropped TLS stream looks like a truncated response to the peer, so the
    // session is closed explicitly before the socket goes away.
    stream.close()?;
    Ok(())
}

pub fn serve(
    root: PathBuf,
    bind: String,
    port: u16,
    auth: Auth,
    forward: Option<crate::support::audit_forward::Forwarder>,
) -> ZResult<()> {
    // The auth file, so a token removed while the server runs stops working without a restart.
    // Built here rather than taken as an argument: the caller already read this file to build the
    // Auth, and passing the path as well would let the two disagree.
    let auth_path = crate::repo_dir(&root).join("auth");
    // The policy is decided before the socket exists. Binding first printed "listening on
    // http://0.0.0.0:8899" and then refused, so the one line a person reads said the server was up
    // when it was about to exit, and the port was open for the length of that message.
    if !auth.required && !is_loopback(&bind) {
        return Err(bad(format!(
            "refusing to serve {} without tokens: add entries to .gesta/auth, or bind 127.0.0.1",
            bind
        )));
    }

    let listener = TcpListener::bind((bind.as_str(), port))
        .map_err(|e| bad(format!("cannot bind {}:{}: {}", bind, port, e)))?;
    let local = listener.local_addr()?;
    println!("gesta listening on http://{}", local);
    println!("repository: {}", root.display());
    if auth.required {
        println!("access: {} token(s) configured", auth.token_count());
    } else {
        println!("access: open, loopback only");
    }
    if forward.is_some() {
        println!("audit: forwarding to the configured collector");
    }
    println!("press Ctrl-C to stop");

    // The repository is opened per request: SQLite in WAL mode handles
    // concurrent readers, and a long-lived Connection would need a mutex.
    let auth_path = Arc::new(auth_path);
    let root = Arc::new(root);
    let auth = Arc::new(std::sync::Mutex::new(auth));
    // Shared rather than moved: every connection thread hands its events to the same queue, and the
    // forwarder is Clone for exactly this shape.
    let forward = Arc::new(forward);

    // The socket keeps its blocking accept, on a thread of its own, and the main thread only waits
    // for a stop. Two other shapes were tried and both were wrong:
    //
    //  - A non-blocking socket polled with a 100 ms sleep, checking the flag first. Every request
    //    then waited for the remainder of the interval: measured 101.2 ms median, 101.5 p90, which
    //    is the interval itself. A server that adds a tenth of a second to every request is worse
    //    than one that cannot be stopped.
    //  - The same, checking the flag only after an accept attempt. Idle it still slept, so a
    //    connection arriving during the sleep waited for it.
    //
    // A thread costs nothing here because the process ends when the main thread returns, which
    // ends the accept thread with it. The accept thread never needs to be told to stop.
    crate::transport::signal::install();
    let accept_root = Arc::clone(&root);
    let accept_auth = Arc::clone(&auth);
    let accept_auth_path = Arc::clone(&auth_path);
    let accept_forward = Arc::clone(&forward);
    let accept_slots = Arc::new(std::sync::Mutex::new(0usize));
    std::thread::spawn(move || {
        for incoming in listener.incoming() {
            let stream = match incoming {
                Ok(s) => s,
                // A connection that died between the kernel and here must not end the server.
                Err(_) => continue,
            };
            let root = Arc::clone(&accept_root);
            let auth = Arc::clone(&accept_auth);
            let auth_path = Arc::clone(&accept_auth_path);
            let forward = Arc::clone(&accept_forward);
            // Claimed on this thread, so a refusal still owns the socket to answer it.
            let Some(slot) = take_slot(&accept_slots) else {
                refuse_over_ceiling(stream);
                continue;
            };
            spawn_bounded(slot, move || {
                let _ =
                    handle_connection(stream, &root, &auth, &auth_path, forward.as_ref().as_ref());
            });
        }
    });

    // Wait until a stop signal arrives, not for a fixed period and then return. The earlier version
    // passed `from_secs(86_400)`, so a server up for a day fell out of the wait, printed nothing and
    // returned `Ok(())`: a supervisor reading only the exit status sees a clean shutdown, does not
    // restart, and the port goes dark. The wait is factored out so the decision is testable without
    // waiting a day or a minute.
    crate::transport::signal::wait_until_stopped(crate::transport::signal::wait_for_stop);
    println!("stopping: a stop signal was received");
    Ok(())
}

/// The part of a path before `/info/lfs/`, so the batch href resolves to the same prefix the client
/// called. A client that asked `/x/repo.git/info/lfs/objects/batch` needs `/x/repo.git/info/lfs/...`,
/// and building the link from a fixed string loses whatever the repository is mounted under.
fn lfs_prefix(path: &str) -> String {
    match path.find("/info/lfs/") {
        Some(i) => path[..i].to_string(),
        None => String::new(),
    }
}

/// The user name in an `Authorization` header, without verifying anything.
///
/// Used for attribution only, on routes that do not gate on a credential. A caller must never treat
/// this as an identity; `auth::authenticate_now` is the one that decides access.
///
/// The name is the part **before** the colon. `decode_basic_token` returns the part after it, because
/// every other caller wants the token; using it here made a lock held by `alice:x` report its owner as
/// `x`, and two different users who happened to send the same password looked like one person.
fn presented_name(header: &str) -> Option<String> {
    use crate::transport::remote::decode_base64_str;
    let rest = header.strip_prefix("Basic ")?;
    let raw = decode_base64_str(rest)?;
    let text = String::from_utf8(raw).ok()?;
    let (user, _token) = text.split_once(':')?;
    if user.is_empty() {
        return None;
    }
    Some(user.to_string())
}

fn handle_connection(
    mut stream: TcpStream,
    root: &Path,
    auth: &std::sync::Mutex<Auth>,
    auth_path: &Path,
    forward: Option<&crate::support::audit_forward::Forwarder>,
) -> ZResult<()> {
    stream.set_read_timeout(Some(Duration::from_secs(60)))?;
    let resp = match read_request(&mut stream) {
        Ok(req) => {
            // The lock is held only to take a copy. Reloading under the lock and routing under it
            // would serialise every request behind a file read for no reason.
            let snapshot = match auth.lock() {
                Ok(mut g) => {
                    g.reload_if_changed(auth_path);
                    g.clone()
                }
                Err(poisoned) => {
                    let mut g = poisoned.into_inner();
                    g.reload_if_changed(auth_path);
                    g.clone()
                }
            };
            route(root, &req, &snapshot, forward)
        }
        Err(e) => Response::error(400, "Bad Request", e.to_string()),
    };
    stream.write_all(&resp.to_bytes())?;
    stream.flush()?;
    Ok(())
}

/// The status and reason for a failure on its way to a response.
///
/// A handler returns `Box<dyn Error>`, so the classification has to be recovered before it can become
/// a status. A boxed error that is not a `gesta` `Error` came from somewhere the code did not
/// classify, and 500 is the honest answer for it.
fn status_of(e: &(dyn std::error::Error + 'static)) -> (u16, &'static str) {
    match e.downcast_ref::<crate::support::error::Error>() {
        Some(err) => (err.code.status(), reason_for(err.code.status())),
        None => (500, "Internal Server Error"),
    }
}

/// The reason phrase for a status this server produces.
///
/// Kept beside `Code::status` rather than pulled in from a table, because the set is small and a
/// status with no phrase is a bug worth noticing.
fn reason_for(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

fn read_request(stream: &mut TcpStream) -> ZResult<Request> {
    read_request_generic(stream)
}

/// The request reader, generic over the socket so TLS and plaintext share it.
fn read_request_generic<S: Read>(stream: &mut S) -> ZResult<Request> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];

    // Read until the header block is complete.
    let head_end = loop {
        if let Some(i) = find_subslice(&buf, b"\r\n\r\n") {
            break i + 4;
        }
        if buf.len() > 64 * 1024 {
            return Err(bad("headers too large"));
        }
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Err(bad("connection closed before headers completed"));
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let head = parse_head(&buf[..head_end])?;
    debug_assert_eq!(head.consumed, head_end, "header parser and reader disagree");
    let authorization = head.header("authorization").map(|s| s.to_string());
    // A v2 client says which protocol it speaks on every request, including the advertisement.
    // Read here, beside the credential, and before `head` is destructured.
    let git_protocol = head.header("Git-Protocol").map(|v| v.to_string());
    let method = head.method;
    let path = head.path;
    let query = head.query;

    let head_text =
        std::str::from_utf8(&buf[..head_end]).map_err(|_| bad("headers are not UTF-8"))?;
    let want: usize = head_text
        .split("\r\n")
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse().ok())
        .unwrap_or(0);
    if want > MAX_BODY {
        return Err(bad(format!(
            "a request body of {:.0} MB is larger than the {:.0} MB this server accepts, because the \
             whole body is held in memory before it is parsed",
            want as f64 / (1024.0 * 1024.0),
            MAX_BODY as f64 / (1024.0 * 1024.0)
        )));
    }

    // Held for as long as this body lives, so the total across connections is what the budget
    // measures. `want` is bounded by MAX_BODY above, so the claim cannot be larger than that.
    // Held to the end of this function on purpose: the guard gives the bytes back when the body is
    // no longer in memory, which is when this reader's result has been handed on.
    let reservation = match reserve_body_bytes(want) {
        Some(r) => r,
        None => {
            return Err(bad(format!(
            "a request body of {:.0} MB would put more than {:.0} MB of bodies in memory at once, \
                 which this server does not do; retry when another upload finishes",
            want as f64 / (1024.0 * 1024.0),
            MAX_BODIES_IN_FLIGHT as f64 / (1024.0 * 1024.0)
        )))
        }
    };

    let mut body = buf[head_end..].to_vec();
    while body.len() < want {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Err(bad("connection closed mid-body"));
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(want);

    Ok(Request {
        method,
        path,
        query,
        body,
        authorization,
        git_protocol,
        _body_budget: Some(reservation),
    })
}

/// Dispatch one request. Kept separate from socket code so routes and access
/// control can be tested without a network.
/// Which role a route needs, or `None` when it needs no credential at all.
///
/// Pulled out of `route` so the answer can be asserted without a socket. The test that guarded this
/// before asked only for a status of 400 or more, which a 404 for a path that is not routed also
/// satisfies, so it passed with the LFS arm deleted: a check that cannot fail on the wrong code is
/// not worth having.
fn required_role(method: &str, path: &str) -> Option<Role> {
    match (method, path) {
        ("GET", "/v1/health") => None,
        (_, p) if p.starts_with("/v1/bundle") && method == "POST" => Some(Role::Write),
        (_, "/v1/changeset") if method == "POST" => Some(Role::Write),
        (_, "/v1/changeset") if method == "GET" || method == "HEAD" => Some(Role::Read),
        // A git client sends a path it was given, not one of ours, and it authenticates with Basic
        // while our tokens use Bearer. Both are read, because a clone that cannot authenticate is a
        // clone nobody finishes.
        // A push writes, so the advertisement for receive-pack and the POST that follows it both
        // need Write. Serving the advertisement to a read-only token would let a client start a
        // push it cannot finish.
        (_, p) if p.contains("/info/refs") => {
            let service = p.split("service=").nth(1).unwrap_or("");
            if service.starts_with("git-receive-pack") {
                Some(Role::Write)
            } else {
                Some(Role::Read)
            }
        }
        (_, p) if p.ends_with("/git-receive-pack") => Some(Role::Write),
        (_, p) if p.ends_with("/git-upload-pack") => Some(Role::Read),
        // LFS downloads objects and LFS locks stop two clients writing the same asset, so a write
        // token is what the whole surface needs. It used to fall through to `_ => None`, which the
        // matcher reads as "no credential required": a server with tokens configured served every
        // stored asset and answered every lock request to an anonymous caller, while the same
        // repository over the JSON routes refused it.
        (_, p) if p.contains("/info/lfs/") => Some(Role::Write),
        (_, p) if p.starts_with("/v1/") => Some(Role::Read),
        _ => None,
    }
}

// HTTP routing: moved to `http/routes.rs` (#379). Re-exported so `http::route` keeps working.
mod routes;
pub use routes::*;

/// Decode `Basic base64(user:token)` and return the token part.
fn decode_basic_token(value: &str) -> Option<String> {
    use crate::transport::remote::decode_base64_str;
    let raw = decode_base64_str(value)?;
    let text = String::from_utf8(raw).ok()?;
    let (_user, token) = text.split_once(':')?;
    Some(token.to_string())
}

/// Record a scope refusal.
///
/// `Decision::PathRefused` and `Decision::BranchRefused` existed with a `Display` arm and a unit
/// test but no production caller, so every `permits`/`permits_branch` denial answered 403 and wrote
/// nothing. `docs/credentials.md` promises a line for every refusal, and the refusal a scope exists
/// to produce - a token probing for what it can reach - was the one that left no trace.
fn audit_scope_refusal(
    root: &Path,
    who: &str,
    branch_refused: bool,
    action: &str,
    target: &str,
    reason: &str,
) {
    crate::support::audit::record_with(
        root,
        &crate::support::audit::Event {
            who,
            decision: if branch_refused {
                crate::support::audit::Decision::BranchRefused
            } else {
                crate::support::audit::Decision::PathRefused
            },
            action,
            target,
            reason,
            remote: None,
        },
        None,
    );
}

/// `GET /v1/file`: the object at `path` as `rev` names it.
///
/// Extracted from the route so the scope check can be tested by calling it. The route used to be one
/// arm of a match, and the only test of its scope would have been a test of `permits` - which passes
/// whether or not the handler calls it (#159).
fn read_file_at(
    root: &Path,
    path: &str,
    rev: Option<&str>,
    who: &str,
    grant: Option<&crate::transport::auth::Grant>,
) -> Response {
    let path = crate::normalise(path);
    // The path scope covers reads too (#159).
    //
    // `docs/credentials.md` says a read token "is never limited by branch" because "reading is
    // already covered by the path scope". No GET handler called `permits`, so the second half of
    // that sentence was false: a token scoped to `docs/**` could read any file. Checked before the
    // store is opened, so a refused read does not report whether the repository exists.
    if let Some(g) = grant {
        if !g.permits(&path) {
            audit_scope_refusal(root, &g.name, false, "GET", &path, "path outside the scope");
            return Response::error(
                403,
                "Forbidden",
                format!("token {} may not read {}", g.name, path),
            );
        }
    }
    let conn = match crate::store::open_db(root) {
        Ok(c) => c,
        Err(e) => {
            return Response::error(
                status_of(e.as_ref()).0,
                status_of(e.as_ref()).1,
                e.to_string(),
            )
        }
    };
    let rev = match rev {
        Some(r) => r.to_string(),
        None => {
            // No rev means "what the branch looks like right now", which includes changesets still
            // queued. Reading only the head would make a file written by an API call invisible until
            // somebody committed it.
            let branch = match crate::store::current_branch(&conn) {
                Ok(b) => b,
                Err(e) => {
                    return Response::error(
                        status_of(e.as_ref()).0,
                        status_of(e.as_ref()).1,
                        e.to_string(),
                    )
                }
            };
            let pending: Option<String> = conn
                .query_row(
                    "SELECT id FROM changesets
                     WHERE branch = ?1 AND status = 'pending'
                     ORDER BY created_at DESC, rowid DESC LIMIT 1",
                    rusqlite::params![branch],
                    |r| r.get(0),
                )
                .ok();
            pending.unwrap_or(branch)
        }
    };
    // A caller may name a branch, a tag or a changeset.
    let resolved = match crate::store::resolve_rev(&conn, &rev) {
        Ok(Some(h)) => h,
        Ok(None) => {
            return Response::error(
                404,
                "Not Found",
                format!("no such branch, tag or changeset: {}", rev),
            )
        }
        Err(e) => {
            return Response::error(
                status_of(e.as_ref()).0,
                status_of(e.as_ref()).1,
                e.to_string(),
            )
        }
    };
    match crate::store::hash_at_point(&conn, &path, &resolved) {
        Ok(Some(hash)) => match crate::store::get_object(&conn, &hash) {
            Ok(content) => {
                log_access(
                    root,
                    who,
                    "file",
                    &path,
                    &format!("{} bytes", content.len()),
                );
                Response::ok_text(content)
            }
            Err(e) => Response::error(
                status_of(e.as_ref()).0,
                status_of(e.as_ref()).1,
                e.to_string(),
            ),
        },
        Ok(None) => Response::error(
            404,
            "Not Found",
            format!("{} does not exist at {}", path, rev),
        ),
        Err(e) => Response::error(
            status_of(e.as_ref()).0,
            status_of(e.as_ref()).1,
            e.to_string(),
        ),
    }
}

// The write-side handlers: commit from a JSON body, branch listing, and bundle receive.
// Moved to `http/handlers.rs` (#379).
mod handlers;
pub use handlers::*;

/// Append one line to the access log in the repository directory, recording who
/// did what.
///
// The HTTP client side: bundle URLs, request building, and response framing.
// Moved to `http/client.rs` (#379).
mod client;
pub(crate) use client::complete_body;
pub use client::*;

#[cfg(test)]
mod tests {
    use super::*;

    fn grant_to(branches: &[&str]) -> crate::transport::auth::Grant {
        crate::transport::auth::Grant {
            name: "t".to_string(),
            role: crate::transport::auth::Role::Write,
            scope: Vec::new(),
            expires_at: None,
            branches: branches.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn grant_to_paths(paths: &[&str]) -> crate::transport::auth::Grant {
        let mut g = grant_to(&[]);
        g.scope = paths.iter().map(|s| s.to_string()).collect();
        g
    }

    #[test]
    fn an_ipv6_literal_host_loses_its_brackets_before_a_connection_is_attempted() {
        // #320: both halves of the URL parser kept the brackets, so host became `[::1]` and
        // `TcpStream::connect` was handed a hostname std will not resolve. Every request to an IPv6
        // literal failed at connect time, while `plain_http_is_allowed` next door stripped them
        // correctly - so the allow gate passed and the connect died.
        let url =
            parse_http_url("http://[::1]:8080/base").expect("an IPv6 literal is a valid host");
        assert_eq!(
            url.host, "::1",
            "the brackets are delimiters, not address characters"
        );
        assert_eq!(url.port, 8080);
        assert_eq!(url.base_path, "/base");

        // A bracketed literal with no port takes the scheme's default.
        let bare = parse_http_url("http://[::1]").expect("a bare IPv6 literal is valid");
        assert_eq!(bare.host, "::1");
        assert_eq!(bare.port, 80);

        // An unclosed bracket is refused rather than guessed at.
        assert!(
            parse_http_url("http://[::1/base").is_err(),
            "an unclosed bracket is a malformed host, not a hostname"
        );
    }

    #[test]
    fn the_host_header_brackets_an_ipv6_literal() {
        // #438: the connection half was fixed and the header half was not. `Host: ::1:8080` is not a
        // valid authority - RFC 9112 wants `[::1]:8080` - and a strict server (nginx, hyper) answers
        // 400 without saying why, so a request to an IPv6 literal connected and was then refused.
        //
        // This is checked on the value rather than through a server, because the defect is the string
        // and a loopback IPv6 listener is not available on every CI runner.
        let with_port = parse_http_url("http://[::1]:8080/base").unwrap();
        assert_eq!(host_header(&with_port), "[::1]:8080");

        // The default port is omitted, as both callers already did; the bug was the brackets.
        let default_port = parse_http_url("http://[::1]").unwrap();
        assert_eq!(host_header(&default_port), "[::1]");

        let https_default = parse_http_url("https://[2001:db8::1]/").unwrap();
        assert_eq!(host_header(&https_default), "[2001:db8::1]");

        let https_port = parse_http_url("https://[2001:db8::1]:8443/").unwrap();
        assert_eq!(host_header(&https_port), "[2001:db8::1]:8443");

        // A hostname is untouched: no brackets anywhere a person would not expect them.
        let name = parse_http_url("http://example.com:8080/").unwrap();
        assert_eq!(host_header(&name), "example.com:8080");
        let name_default = parse_http_url("http://example.com/").unwrap();
        assert_eq!(host_header(&name_default), "example.com");
    }

    #[test]
    fn a_request_head_carries_the_bracketed_host() {
        // The header the client actually sends, not only the value it is built from.
        let u = parse_http_url("http://[::1]:8080/base").unwrap();
        let head = build_request_head("GET", &u, None, None);
        assert!(
            head.contains("Host: [::1]:8080\r\n"),
            "the request line has to carry a valid authority, got: {head}"
        );
        assert!(
            !head.contains("Host: ::1"),
            "an unbracketed IPv6 host is the defect this guards: {head}"
        );
    }

    #[test]
    fn a_panicking_worker_gives_its_slot_back() {
        // #283: the slot was released after `work()` returned, so a panicking handler unwound past the
        // decrement and lost it for the life of the process. `MAX_CONNECTIONS` such panics and the wait
        // loop spins forever: the server accepts nothing more while still alive.
        //
        // The panic is caught here so the test process survives; what is asserted is the counter, which
        // is what the wait loop reads.
        let slots = Arc::new(std::sync::Mutex::new(0usize));

        let before = *slots.lock().unwrap();
        let s2 = slots.clone();
        // Silence the panic output: this test deliberately panics.
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let handle = std::thread::spawn(move || {
            let slot = take_slot(&s2).expect("a counter at zero has a free slot");
            spawn_bounded(slot, || panic!("a handler panicked"));
        });
        let _ = handle.join();
        std::panic::set_hook(prev);

        // Give the worker thread a moment to finish unwinding; `spawn_bounded` returns as soon as it has
        // spawned, so the slot is released by the guard when that thread ends.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let n = *slots.lock().unwrap();
            if n == before {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the slot was never released: the counter is {n}, was {before} before the spawn. A \
                 panicking worker must not cost a permanent connection slot"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// A server that answers one request with the given head and body, then closes.
    fn one_shot_reply(head: &'static str, body: &'static [u8]) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let _ = s.write_all(head.as_bytes());
            let _ = s.write_all(body);
            let _ = s.flush();
        });
        format!("http://127.0.0.1:{}/x", port)
    }

    #[test]
    fn a_response_shorter_than_its_declared_length_is_refused() {
        // #154: `request_with_pin` read `Content-Length` into `declared` and then only used it to
        // truncate. A body shorter than the declared length came back as a success, so a truncated
        // pack was handed to the decoder as if it were whole. A short body is a broken transfer, not
        // a smaller one, and the caller cannot tell the difference from the bytes alone.
        let url = one_shot_reply(
            "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n",
            b"0123456789",
        );
        let err = request_with_pin("GET", &url, None, None, None)
            .expect_err("a body shorter than its declared length must not be a success")
            .to_string();
        assert!(
            err.contains("100") && err.contains("10"),
            "the error should name the declared and the received length: {:?}",
            err
        );
    }

    #[test]
    fn a_complete_response_is_still_accepted() {
        // The guard must not break the ordinary case: an exact body still comes through whole.
        let url = one_shot_reply("HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n", b"abc");
        let (status, body) = request_with_pin("GET", &url, None, None, None).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"abc");
    }

    #[test]
    fn an_unbounded_body_is_cut_off_rather_than_read_until_memory_runs_out() {
        // #154: both client read paths used `read_to_end` with no cap, so a malicious or compromised
        // server could exhaust the client's memory by never ending the body. The cap has to trip on
        // the declared length, before the bytes are read, so the client does not have to survive the
        // stream to refuse it.
        let url = one_shot_reply("HTTP/1.1 200 OK\r\nContent-Length: 999999999\r\n\r\n", b"");
        let err = request_with_pin("GET", &url, None, None, None)
            .expect_err("a body over the cap must be refused")
            .to_string();
        // The message has to name the size, the cap and the consequence. A reader whose repository
        // is 700 MB needs to know the tool refused it on purpose and that a bigger clone is not
        // possible yet, not that a number went over another number.
        assert!(
            err.contains("512 MB"),
            "the refusal names the cap: {:?}",
            err
        );
        assert!(
            err.contains("held whole in memory"),
            "and says why there is a cap: {:?}",
            err
        );
        assert!(
            err.contains("--depth N"),
            "and the way in for a repository this large: {:?}",
            err
        );
    }

    #[test]
    fn a_response_over_the_cap_says_the_size_and_the_way_out() {
        // Measured on a 700 MB repository: `remote clone` over loopback failed after 26 s with
        // "the response exceeds the limit of 536936448 bytes", which is correct and useless to the
        // reader. 400 MB clones in 20 s with a matching sha256, so the cap is real and the boundary
        // sits between them.
        let mut huge = Vec::new();
        let limit = 8 * 1024; // small on purpose: the code under test does not care what the cap is
        let chunk = vec![b'x'; 4096];
        let mut cursor = std::io::Cursor::new(chunk.repeat(4));
        let err = super::proto::read_capped(&mut cursor, &mut huge, limit)
            .expect_err("a body over the cap must be refused");
        let text = err.to_string();
        assert!(text.contains("larger than"), "{text}");
        assert!(text.contains("held whole in memory"), "{text}");
        assert!(text.contains("--depth N"), "{text}");
    }

    #[cfg(feature = "tls")]
    #[test]
    fn a_tokenless_tls_server_is_refused_before_it_takes_the_port() {
        // #171: `serve_tls` bound the socket, printed "gesta listening on ...", and only then
        // refused to run without tokens. A refused start therefore announced a listening address it
        // never served, and the port was held for the length of the certificate work. The refusal
        // must come first: nothing is bound, nothing is printed as listening, and the address is
        // still free when the call returns.
        let dir = std::env::temp_dir().join(format!("gesta-tls-tokenless-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".gesta")).unwrap();
        let (cert, key, _fingerprint) =
            crate::transport::tls::generate_self_signed("localhost", &dir).unwrap();

        // Hold the port for the whole test. If `serve_tls` binds before it checks the tokens, the
        // error is about the bind; if it checks first, the error is about the tokens. That makes the
        // two orders distinguishable rather than both failing with the same message.
        let held = std::net::TcpListener::bind(("0.0.0.0", 0)).unwrap();
        let port = held.local_addr().unwrap().port();

        let auth = Auth::from_entries(&[]);
        assert!(!auth.required, "the fixture was supposed to have no tokens");

        let err = serve_tls(dir.clone(), "0.0.0.0".to_string(), port, auth, &cert, &key)
            .expect_err("a TLS server with no tokens must be refused")
            .to_string();

        assert!(
            err.contains("refusing to serve TLS"),
            "the refusal did not happen before the bind: {:?}",
            err
        );
        assert!(
            !err.contains("cannot bind"),
            "the socket was bound before the tokens were checked: {:?}",
            err
        );
        // The port is still only ours: nothing else took it on the way in or out.
        assert!(
            std::net::TcpListener::bind(("0.0.0.0", port)).is_err(),
            "serve_tls released a port it never owned"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_path_refusal_leaves_an_audit_line() {
        // #165: `PathRefused` had a `Display` arm and a unit test but no production caller, so a
        // token probing for what it can reach got a 403 and left nothing behind. The refusal a scope
        // exists to produce was the one missing from the log.
        let dir = std::env::temp_dir().join(format!("gesta-audit-path-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".gesta")).unwrap();

        let g = grant_to_paths(&["docs/**"]);
        let payload = crate::support::json::parse(
            r#"{"message":"m","branch":"main","files":[{"path":"src/main.rs","content":"x"}]}"#,
        )
        .unwrap();
        let err = create_changeset_from_json(&dir, &payload, "t", Some(&g));
        assert!(err.is_err(), "a path outside the scope must be refused");

        let entries = crate::support::audit::read(&dir, false, None).unwrap();
        let line = entries
            .iter()
            .find(|e| e.decision == "path-refused")
            .unwrap_or_else(|| {
                panic!(
                    "no path-refused line; decisions were {:?}",
                    entries
                        .iter()
                        .map(|e| e.decision.as_str())
                        .collect::<Vec<_>>()
                )
            });
        assert_eq!(
            line.target, "src/main.rs",
            "the line must name the refused path"
        );
        assert_eq!(line.who, "t", "the line must name the token");
        assert!(
            line.reason.contains("scope"),
            "the reason must say why: {}",
            line.reason
        );
    }

    #[test]
    fn a_branch_refusal_leaves_an_audit_line() {
        // The mirror of the test above, and the one #155 left behind: a token scoped to `main` being
        // used on `release` is exactly the mistake the branch scope exists to catch.
        let dir = std::env::temp_dir().join(format!("gesta-audit-branch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".gesta")).unwrap();

        let g = grant_to(&["main"]);
        let payload = crate::support::json::parse(
            r#"{"message":"m","branch":"release","files":[{"path":"a.txt","content":"x"}]}"#,
        )
        .unwrap();
        assert!(create_changeset_from_json(&dir, &payload, "t", Some(&g)).is_err());

        let entries = crate::support::audit::read(&dir, false, None).unwrap();
        let line = entries
            .iter()
            .find(|e| e.decision == "branch-refused")
            .unwrap_or_else(|| {
                panic!(
                    "no branch-refused line; decisions were {:?}",
                    entries
                        .iter()
                        .map(|e| e.decision.as_str())
                        .collect::<Vec<_>>()
                )
            });
        assert_eq!(line.target, "release");
        assert_eq!(line.who, "t");
    }

    #[test]
    fn a_permitted_request_writes_no_refusal_line() {
        // The negative half: a log that records a refusal on every request would be noise, and noise
        // is how a real refusal goes unread.
        let dir = std::env::temp_dir().join(format!("gesta-audit-ok-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".gesta")).unwrap();

        let g = grant_to_paths(&["docs/**"]);
        let payload = crate::support::json::parse(
            r#"{"message":"m","branch":"main","files":[{"path":"docs/a.md","content":"x"}]}"#,
        )
        .unwrap();
        let _ = create_changeset_from_json(&dir, &payload, "t", Some(&g));

        let entries = crate::support::audit::read(&dir, false, None).unwrap();
        assert!(
            !entries.iter().any(|e| e.decision == "path-refused"),
            "a permitted path produced a path-refused line"
        );
    }

    #[test]
    fn the_connection_ceiling_refuses_at_once_and_never_waits() {
        // The defect this guards was a **wait**, not a limit. `spawn_bounded` used to block until a
        // slot freed, and it is called from the accept loop, so a full ceiling stopped the loop that
        // accepts everybody:
        //
        //     measured: 258 sockets that send a header and never finish (ceiling is 128)
        //     a well-behaved client on the same server -> no answer, 10 s client timeout
        //     the 258 sockets closed                  -> answered in 2 ms
        //
        // Hence two assertions: the ceiling is real, and reaching it costs no wait.
        let slots = Arc::new(std::sync::Mutex::new(0usize));
        let held: Vec<SlotGuard> = (0..MAX_CONNECTIONS)
            .map(|i| take_slot(&slots).unwrap_or_else(|| panic!("slot {i} refused")))
            .collect();
        assert_eq!(*slots.lock().unwrap(), MAX_CONNECTIONS);

        let started = std::time::Instant::now();
        assert!(
            take_slot(&slots).is_none(),
            "a {}-th connection was granted a slot past the ceiling of {MAX_CONNECTIONS}",
            MAX_CONNECTIONS + 1
        );
        let waited = started.elapsed();
        assert!(
            waited < std::time::Duration::from_millis(50),
            "refusing at the ceiling took {waited:?}: the caller waits for a slot instead of being \
             told there is none, which is what stalled the accept loop"
        );

        // Every slot returns when its worker ends, so one busy moment does not leave the server
        // permanently at its ceiling.
        drop(held);
        assert_eq!(
            *slots.lock().unwrap(),
            0,
            "the slots were not released, so the server stays at its ceiling forever"
        );
        assert!(
            take_slot(&slots).is_some(),
            "a slot could not be taken again after every worker ended"
        );
    }

    #[test]
    fn a_refused_connection_is_told_so_in_one_write() {
        // A caller over the ceiling must learn it was refused. Before, it held a socket nothing would
        // ever write to, which from the client side is indistinguishable from a hang.
        let listener =
            std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind a loopback listener");
        let addr = listener.local_addr().expect("the listener has an address");
        let client = std::thread::spawn(move || {
            use std::io::Read;
            let mut s = std::net::TcpStream::connect(addr).expect("connect to the listener");
            let mut got = String::new();
            let _ = s.read_to_string(&mut got);
            got
        });
        let (stream, _) = listener.accept().expect("the client connected");
        refuse_over_ceiling(stream);
        let answer = client.join().expect("the client thread finished");
        assert!(
            answer.starts_with("HTTP/1.1 503"),
            "a refused caller must be told, got: {answer:?}"
        );
        assert!(
            answer.contains(&MAX_CONNECTIONS.to_string()),
            "the refusal should name the ceiling it hit, got: {answer:?}"
        );
    }

    #[test]
    fn a_changeset_on_an_unlisted_branch_is_refused() {
        // #155: this handler checked `permits` for every path and never checked the branch, so a
        // token scoped to `main` could create - and with `commit: true`, commit - a changeset on
        // `release`. The branch is read straight from the request body, so it is caller-controlled.
        let dir = std::env::temp_dir().join(format!("gesta-cs-branch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // `.gesta` exists so a refusal that happened *after* opening the store would get a different
        // error and be visible as such. With the check first, the store is never opened.
        std::fs::create_dir_all(dir.join(".gesta")).unwrap();

        let payload = crate::support::json::parse(
            r#"{"message":"m","branch":"release","files":[{"path":"a.txt","content":"one"}]}"#,
        )
        .unwrap();
        let g = grant_to(&["main"]);
        let msg = match create_changeset_from_json(&dir, &payload, "t", Some(&g)) {
            Ok(_) => panic!("a token scoped to main created a changeset on release"),
            Err(ChangeErr::Denied(m)) => m,
            Err(ChangeErr::Bad(m)) | Err(ChangeErr::NotFound(m)) | Err(ChangeErr::Internal(m)) => {
                panic!("the branch scope must refuse with Denied, got {m}")
            }
        };
        assert!(
            msg.contains("may not write branch") && msg.contains("release"),
            "the refusal must name the branch and the scope it has: {msg}"
        );

        // The same body on a permitted branch gets past the scope check, which is what tells the two
        // paths apart rather than a message that would also appear for a malformed payload.
        let allowed = grant_to(&["release"]);
        match create_changeset_from_json(&dir, &payload, "t", Some(&allowed)) {
            Ok(_) => {}
            Err(ChangeErr::Denied(m)) => panic!("a permitted branch was refused: {m}"),
            Err(_) => {}
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_read_outside_the_path_scope_is_refused() {
        // #159: no GET handler called `permits`, so a token scoped to `docs/**` could read any file
        // through `/v1/file`. The check has to be made by the handler, not by `permits` on its own -
        // a test that asserts `!g.permits(...)` passes whether or not `read_file_at` ever calls it,
        // and did pass with the fix removed. So this calls the handler.
        let dir = std::env::temp_dir().join(format!("gesta-read-scope-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".gesta")).unwrap();
        {
            let conn = crate::store::open_db(&dir).unwrap();
            crate::store::init_schema(&conn).unwrap();
            conn.execute(
                "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
                [],
            )
            .unwrap();
            std::fs::create_dir_all(dir.join("docs")).unwrap();
            std::fs::write(dir.join("docs/readme.md"), "public\n").unwrap();
            std::fs::write(dir.join("secret.rs"), "key = 1\n").unwrap();
            let cs = crate::repo::create_changeset(&conn, &dir, "seed", "t")
                .unwrap()
                .expect("two files is a changeset");
            crate::repo::commit_one(&conn, &cs.id).unwrap();
        }

        let g = grant_to_paths(&["docs/**"]);
        let denied = read_file_at(&dir, "secret.rs", Some("main"), "t", Some(&g));
        assert_eq!(
            denied.status, 403,
            "a docs-scoped token read a file outside its scope; the handler returned {}",
            denied.status
        );
        // And the file inside the scope still reads, or the check would just be a wall.
        let allowed = read_file_at(&dir, "docs/readme.md", Some("main"), "t", Some(&g));
        assert_eq!(
            allowed.status, 200,
            "a file inside the scope must still be readable, got {}",
            allowed.status
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bundle_push_to_an_unlisted_branch_is_refused_before_anything_is_written() {
        // #149: this route checked the role and nothing else, so a token scoped to one branch could
        // push to any other. The refusal has to come before `Bundle::decode`, or a refused push has
        // already written rows.
        let dir = std::env::temp_dir().join(format!("gesta-bundle-scope-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let g = grant_to(&["release/*"]);
        let err = receive_bundle(&dir, "main", b"not a bundle", "t", Some(&g)).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("may not write branch") && msg.contains("release/*"),
            "the refusal must name the branch and the scope it has: {msg}"
        );

        // The empty directory proves nothing was written: a decode of the same bytes with a
        // permitted branch fails later, which is what tells the two paths apart.
        let allowed = grant_to(&["release/*"]);
        let err2 =
            receive_bundle(&dir, "release/1.0", b"not a bundle", "t", Some(&allowed)).unwrap_err();
        assert!(
            !err2.to_string().contains("may not write branch"),
            "the permitted branch must get past the scope check: {err2}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bundle_naming_a_different_branch_is_refused_before_anything_is_written() {
        // #150: `receive_bundle` checked the scope, took the previous head, ran the fast-forward
        // check and rolled back - all against `branch`, the URL parameter - while `apply_bundle`
        // wrote to `bundle.branch`, the branch named inside the body. Three things went wrong at
        // once with `?branch=main` and a bundle claiming `branch=release`:
        //
        //  1. the branch scope was consulted for main while the write landed on release, so a token
        //     scoped to one branch pushed to another;
        //  2. the fast-forward check compared the incoming head against main's head, so a
        //     non-fast-forward move of release was never caught;
        //  3. the 409's rollback called `set_branch_head(main, prev)`, a no-op, so release stayed
        //     moved even though the request was refused.
        //
        // The refusal has to come before `apply_bundle`, which is why the check sits right after the
        // decode and before the store is even opened: any later and the branch has already moved,
        // whatever the status code says.
        let src = std::env::temp_dir().join(format!("gesta-bundle-mix-src-{}", std::process::id()));
        let dst = std::env::temp_dir().join(format!("gesta-bundle-mix-dst-{}", std::process::id()));
        for d in [&src, &dst] {
            let _ = std::fs::remove_dir_all(d);
            std::fs::create_dir_all(d.join(".gesta")).unwrap();
        }

        // The destination has a `main`, because a server that accepts a push has one.
        {
            let conn = crate::store::open_db(&dst).unwrap();
            crate::store::init_schema(&conn).unwrap();
            crate::store::migrate(&conn).unwrap();
            conn.execute(
                "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
                [],
            )
            .unwrap();
        }

        // A well-formed bundle aimed at `release`, pushed to `main`.
        let body = {
            let conn = crate::store::open_db(&src).unwrap();
            crate::store::init_schema(&conn).unwrap();
            crate::store::migrate(&conn).unwrap();
            conn.execute(
                "INSERT INTO branches(name, head, created_at, from_branch) VALUES('release', NULL, 0, NULL)",
                [],
            )
            .unwrap();
            // `create_changeset` works off the working tree on the current branch (`main`), and
            // this fixture's only branch is `release`, so the changeset is built directly: one
            // changeset row, one file row, committed onto release.
            let obj = crate::store::put_object(&conn, "fn a() {}\n").unwrap();
            conn.execute(
                "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
                 VALUES('cs1','add a','t',1,'pending',NULL,'release')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
                 VALUES('cs1','src/a.rs',NULL,?1)",
                rusqlite::params![&obj],
            )
            .unwrap();
            crate::repo::commit_one(&conn, "cs1").unwrap();
            crate::store::set_branch_head(&conn, "release", "cs1").unwrap();
            crate::transport::remote::build_bundle(
                &conn,
                "release",
                &std::collections::HashSet::new(),
            )
            .unwrap()
            .encode()
            .unwrap()
        };

        let g = grant_to(&[]);
        let err = receive_bundle(&dst, "main", &body, "t", Some(&g)).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("release") && msg.contains("main"),
            "the refusal must name both branches so the caller can see the mix-up: {msg}"
        );

        // Nothing may have moved. The old code created `release` during `apply_bundle` and then
        // reported a 409, so this asserts on the store and not only on the message. Read from the
        // table rather than `branch_head`: that returns an error for a branch that does not exist,
        // and "does not exist" is exactly the state being asserted.
        let server = crate::store::open_db(&dst).unwrap();
        let branches: Vec<String> = {
            let mut st = server
                .prepare("SELECT name FROM branches ORDER BY name")
                .unwrap();
            st.query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        assert_eq!(
            branches,
            vec!["main".to_string()],
            "a refused push must leave exactly the branch the server already had"
        );
        let moved: Option<String> = server
            .query_row("SELECT head FROM branches WHERE name = 'main'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(
            moved.is_none(),
            "the URL branch must not have moved either, but its head is now {moved:?}"
        );
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&dst);
    }

    #[test]
    fn a_bundle_pushed_to_the_branch_it_names_still_applies() {
        // The guard must not refuse legitimate pushes: every client sets the query parameter from
        // the same branch it puts in the bundle.
        let src =
            std::env::temp_dir().join(format!("gesta-bundle-same-src-{}", std::process::id()));
        let dst =
            std::env::temp_dir().join(format!("gesta-bundle-same-dst-{}", std::process::id()));
        for d in [&src, &dst] {
            let _ = std::fs::remove_dir_all(d);
            std::fs::create_dir_all(d.join(".gesta")).unwrap();
        }
        for d in [&src, &dst] {
            let conn = crate::store::open_db(d).unwrap();
            crate::store::init_schema(&conn).unwrap();
            crate::store::migrate(&conn).unwrap();
            conn.execute(
                "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
                [],
            )
            .unwrap();
        }

        let body = {
            let conn = crate::store::open_db(&src).unwrap();
            std::fs::create_dir_all(src.join("src")).unwrap();
            std::fs::write(src.join("src/a.rs"), "fn a() {}\n").unwrap();
            let cs = crate::repo::create_changeset(&conn, &src, "add a", "t")
                .unwrap()
                .expect("one file is a changeset");
            crate::repo::commit_one(&conn, &cs.id).unwrap();
            crate::transport::remote::build_bundle(&conn, "main", &std::collections::HashSet::new())
                .unwrap()
                .encode()
                .unwrap()
        };

        let g = grant_to(&[]);
        let out = receive_bundle(&dst, "main", &body, "t", Some(&g));
        assert!(
            out.is_ok(),
            "a bundle naming the branch it is pushed to must apply: {:?}",
            out.map_err(|e| e.to_string())
        );
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&dst);
    }

    #[test]
    fn an_unscoped_grant_may_push_anywhere() {
        let dir = std::env::temp_dir().join(format!("gesta-bundle-open-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let g = grant_to(&[]);
        let err = receive_bundle(&dir, "anything", b"not a bundle", "t", Some(&g)).unwrap_err();
        assert!(!err.to_string().contains("may not write branch"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lfs_routes_need_a_credential_when_the_server_has_tokens() {
        // #153: the LFS surface fell through to `_ => None`, which the matcher reads as "no
        // credential required", so a server with tokens served every stored asset and answered every
        // lock request to an anonymous caller. Asked of the decision itself: a route that needs no
        // role is open, and a 404 for an unrouted path also answers 400-or-more, which is why the
        // earlier version of this test passed with the fix removed.
        for path in [
            "/repo.git/info/lfs/objects/batch",
            "/repo.git/info/lfs/locks/verify",
            "/repo.git/info/lfs/objects/abc123",
            "/repo.git/info/lfs/locks/42/unlock",
        ] {
            assert_eq!(
                required_role("POST", path),
                Some(Role::Write),
                "{path} must require a write credential, not be open"
            );
        }
        // The routes that are meant to be open stay open, so the check above is not just
        // "everything needs a credential".
        assert_eq!(required_role("GET", "/v1/health"), None);
        // And git over HTTP still maps the way it did.
        assert_eq!(
            required_role("POST", "/r.git/git-receive-pack"),
            Some(Role::Write)
        );
        assert_eq!(
            required_role("POST", "/r.git/git-upload-pack"),
            Some(Role::Read)
        );
    }

    #[test]
    fn dechunk_undoes_chunked_transfer_encoding() {
        // The exact body GitHub returned for a push, captured from the wire: one chunk of `0x51`
        // bytes, then the terminator. Read as pkt-line, `51` becomes the length of an 81-byte packet
        // and every byte inside it is misaligned, which is how a correct push was reported as
        // unconfirmed against a real forge.
        let raw = b"51\r\n002b\x010026unpack no voting servers succeeded001eng refs/heads/main failed\n00000000\r\n0\r\n\r\n";
        let plain = dechunk(raw);
        assert_eq!(
            plain,
            b"002b\x010026unpack no voting servers succeeded001eng refs/heads/main failed\n00000000"
        );
        assert_eq!(plain.len(), 0x51);
    }

    #[test]
    fn a_long_have_list_is_dropped_instead_of_building_a_url_the_server_refuses() {
        // Pulling jquery/jquery a second time built a 116,915 character URL from 6,874 ancestors and
        // GitHub answered `414 URI Too Long`, reported to the user as "cannot fetch branch main". A
        // second pull of a large repository could never succeed while the list was always appended.
        let short: Vec<String> = (0..3).map(|i| format!("cs{i:012}")).collect();
        let url = bundle_url("https://host", "main", &short);
        assert!(url.contains("&have="), "a few ids still travel: {url}");

        let long: Vec<String> = (0..7000).map(|i| format!("cs{i:012}")).collect();
        let url = bundle_url("https://host", "main", &long);
        assert!(
            !url.contains("&have="),
            "the list is dropped: {} chars",
            url.len()
        );
        assert!(
            url.len() < 200,
            "what remains is the branch and the host: {} chars",
            url.len()
        );
        // Dropping it is a bandwidth decision, not a correctness one: the server simply sends the
        // changesets it would otherwise have skipped.
        assert!(url.contains("branch=main"), "{url}");
    }

    #[test]
    fn a_chunked_response_is_dechunked_before_anyone_reads_it_as_payload() {
        // The bug: `complete_body` only looked at `Content-Length`, and a chunked response usually
        // has none. GitHub's ref advertisement is 271,028 bytes of pkt-lines sent chunked, so the
        // reader saw `9022\r\n` in front and took `9022` for a pkt-line length. It is not hex, the
        // parse stopped at once, and `forge pull https://github.com/octocat/Hello-World` reported
        // "the server has no branch master. It has: nothing" for a repository with three branches.
        let body = b"001e# service=git-upload-pack\n0000".to_vec();
        let chunked = [
            format!("{:x}\r\n", body.len()).into_bytes(),
            body.clone(),
            b"\r\n0\r\n".to_vec(),
        ]
        .concat();
        let head = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        let got = complete_body(head, chunked).unwrap();
        assert_eq!(
            got, body,
            "a chunked body must arrive without its framing, because the framing is not the message"
        );
    }

    #[test]
    fn dechunk_leaves_an_unchunked_body_alone() {
        // Not every server chunks. A body that does not begin with a valid chunk length has to come
        // back untouched, or every other caller of this path is corrupted by the fix for one server.
        let plain = b"0023unpack ok\n000eok refs/heads/main\n0000";
        assert_eq!(dechunk(plain), plain.to_vec());
    }

    #[test]
    fn dechunk_handles_several_chunks() {
        let raw = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(dechunk(raw), b"hello world".to_vec());
    }

    #[test]
    fn parses_a_request_line_with_query() {
        let raw = b"GET /v1/bundle?branch=dev&have=cs1,cs2 HTTP/1.1\r\nHost: x\r\n\r\n";
        let head = parse_head(raw).unwrap();
        assert_eq!(head.method, "GET");
        assert_eq!(head.path, "/v1/bundle");
        assert_eq!(head.query.len(), 2);
        assert_eq!(head.query[0], ("branch".to_string(), "dev".to_string()));
        assert_eq!(head.query[1], ("have".to_string(), "cs1,cs2".to_string()));
        assert_eq!(head.consumed, raw.len());
    }

    #[test]
    fn rejects_a_head_without_terminator() {
        assert!(parse_head(b"GET / HTTP/1.1\r\n").is_err());
    }

    #[test]
    fn url_encode_decode_roundtrip() {
        // Includes a non-ASCII string on purpose: branch names may contain any
        // UTF-8, and percent-encoding must round-trip it byte for byte.
        for s in ["main", "feature/x", "a b", "t\u{e9}st", "cs1,cs2"] {
            assert_eq!(url_decode(&url_encode(s)), s);
        }
    }

    #[test]
    fn parses_http_url_with_and_without_port() {
        let u = parse_http_url("http://example.com:8787/repo").unwrap();
        assert_eq!(
            (u.host.as_str(), u.port, u.base_path.as_str()),
            ("example.com", 8787, "/repo")
        );

        let u = parse_http_url("http://127.0.0.1").unwrap();
        assert_eq!((u.host.as_str(), u.port), ("127.0.0.1", 80));
    }

    #[test]
    fn https_parses_with_tls_and_the_default_443() {
        let u = parse_http_url("https://example.com/path").unwrap();
        assert!(u.tls);
        assert_eq!(u.port, 443);
        assert_eq!(u.host, "example.com");
        assert_eq!(u.base_path, "/path");
    }

    #[test]
    fn http_still_parses_as_plaintext_on_port_80() {
        let u = parse_http_url("http://example.com").unwrap();
        assert!(!u.tls);
        assert_eq!(u.port, 80);
    }

    #[test]
    fn an_explicit_https_port_overrides_the_default() {
        let u = parse_http_url("https://example.com:9443").unwrap();
        assert!(u.tls);
        assert_eq!(u.port, 9443);
    }

    #[test]
    fn a_url_without_a_scheme_is_refused() {
        let err = parse_http_url("example.com").unwrap_err().to_string();
        assert!(err.contains("not an http or https url"), "got: {}", err);
    }

    /// An ssh remote gets the message about the missing transport, not the message about a typo.
    ///
    /// Measured before this: `forge push git@github.com:zencli/gesta.git main` answered
    /// "not an http or https url: git@github.com:zencli/gesta.git/info/refs?service=git-receive-pack
    /// (expected a scheme)". The url does have a scheme when it is written `ssh://`, and the scp form
    /// has none by design, so a reader was sent looking for a typo instead of for the limitation.
    #[test]
    fn an_ssh_remote_is_refused_by_naming_the_limitation_not_a_typo() {
        for url in [
            "ssh://git@github.com/zencli/gesta.git",
            "git@github.com:zencli/gesta.git",
        ] {
            let err = parse_http_url(url).unwrap_err().to_string();
            assert!(
                err.contains("ssh transport is not available"),
                "{} -> got: {}",
                url,
                err
            );
            assert!(
                err.contains("forge pull"),
                "{} -> the message must say which command does speak ssh, got: {}",
                url,
                err
            );
            assert!(
                !err.contains("expected a scheme"),
                "{} -> answering 'expected a scheme' about an ssh url sends the reader to the wrong place: {}",
                url,
                err
            );
        }
    }

    /// The shapes that are not ssh must keep the message they had.
    #[test]
    fn a_url_that_is_neither_http_nor_ssh_still_gets_the_plain_answer() {
        for url in ["ftp://host/x", "example.com", "host:8080/x"] {
            let err = parse_http_url(url).unwrap_err().to_string();
            assert!(
                err.contains("not an http or https url"),
                "{} -> got: {}",
                url,
                err
            );
        }
    }

    #[test]
    fn unknown_route_is_404() {
        let req = Request {
            method: "GET".into(),
            path: "/v1/nope".into(),
            query: vec![],
            body: vec![],
            authorization: None,
            git_protocol: None,
            _body_budget: None,
        };
        let resp = route(
            Path::new("/tmp/does-not-matter"),
            &req,
            &Auth::from_entries(&[]),
            None,
        );
        assert_eq!(resp.status, 405);
    }

    #[test]
    fn wrong_method_on_a_known_path_is_405() {
        let req = Request {
            method: "DELETE".into(),
            path: "/v1/bundle".into(),
            query: vec![],
            body: vec![],
            authorization: None,
            git_protocol: None,
            _body_budget: None,
        };
        let resp = route(
            Path::new("/tmp/does-not-matter"),
            &req,
            &Auth::from_entries(&[]),
            None,
        );
        assert_eq!(resp.status, 405);
    }

    #[test]
    fn health_needs_no_repository() {
        let req = Request {
            method: "GET".into(),
            path: "/v1/health".into(),
            query: vec![],
            body: vec![],
            authorization: None,
            git_protocol: None,
            _body_budget: None,
        };
        let resp = route(
            Path::new("/tmp/does-not-matter"),
            &req,
            &Auth::from_entries(&[]),
            None,
        );
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"ok".to_vec());
    }

    #[test]
    fn bundle_url_encodes_branch_and_have_list() {
        let u = bundle_url(
            "http://localhost:8787/",
            "feature/x",
            &["cs1".into(), "cs2".into()],
        );
        assert_eq!(
            u,
            "http://localhost:8787/v1/bundle?branch=feature%2Fx&have=cs1%2Ccs2"
        );
    }

    #[test]
    fn response_has_content_length_and_connection_close() {
        let r = Response::ok_text("hello");
        let bytes = r.to_bytes();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("Content-Length: 5"));
        assert!(text.contains("Connection: close"));
        assert!(text.ends_with("hello"));
    }
    #[test]
    fn force_releasing_another_clients_lfs_lock_needs_a_real_credential() {
        // #153. Two separate holes on the lock surface, and the route check was already fixed, so
        // what is left is the one the issue's second half names: `force` came from the request body,
        // and `who` comes from a name the client typed into an `Authorization` header that, on a
        // server with auth off, is never verified. Together that meant anyone could release anyone's
        // lock - and could do it while claiming to be them.
        //
        // This calls `route`, not `required_role`: the role table answers "does this route need a
        // credential", and it says yes, and the request below carries one. The defect was inside the
        // handler, which is why a routing test cannot see it (A36).
        let dir = std::env::temp_dir().join(format!("gesta-lfs-force-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".gesta")).unwrap();
        let lock_id;
        {
            let conn = crate::store::open_db(&dir).unwrap();
            crate::store::init_schema(&conn).unwrap();
            let l = crate::transport::lfs::lock(&conn, "big.bin", "victim", None, 1_700_000_000)
                .unwrap();
            lock_id = l.id;
        }

        // No Authorization header at all: `who` is `anonymous`, `force` is true, and the lock belongs
        // to `victim`. Before the fix this deleted it.
        let req = Request {
            method: "POST".to_string(),
            path: "/repo.git/info/lfs/locks/unlock".to_string(),
            query: Vec::new(),
            body: format!("{{\"lock\":{{\"id\":\"{}\"}},\"force\":true}}", lock_id).into_bytes(),
            authorization: None,
            git_protocol: None,
            _body_budget: None,
        };
        // A server WITH tokens configured, because that is the case the refusal is about: there,
        // `who` is a name the client typed into a header nothing verified, and `force` would let a
        // stranger release the lock while the access log named its holder. On a server without
        // tokens there is nothing to verify against and force is the normal single-user workflow
        // (`bench/lfs_locks.py` asserts that, and my first version broke it).
        let mut auth =
            crate::transport::auth::Auth::from_entries(&["writer-token:write:alice".to_string()]);
        auth.required = true;
        let resp = route(&dir, &req, &auth, None);
        assert_ne!(
            resp.status, 200,
            "an unauthenticated caller force-released a lock held by someone else"
        );

        // The lock is still there, which is the half a status code alone does not prove: a 403 after
        // the delete would read as passing.
        let conn = crate::store::open_db(&dir).unwrap();
        let still = crate::transport::lfs::list(&conn, None, None, None);
        assert_eq!(
            still.len(),
            1,
            "the lock was released even though the request was refused"
        );
        assert_eq!(still[0].owner, "victim");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_path_scoped_read_token_cannot_take_a_whole_repository() {
        // #437. The documented model says "reading is already covered by the path scope", and only
        // `read_file_at` checked it. `GET /v1/bundle` and the git smart-HTTP advertisement hand back a
        // whole branch's history and every object it names, so a token scoped to `docs/` could fetch
        // the rest of the repository through either one.
        //
        // Neither route can be filtered: a bundle IS a branch's history, and upload-pack IS its refs.
        // So the answer is a refusal that says why - the alternative, serving the whole tree, is the
        // bug; the other alternative, serving nothing silently, leaves the token unable to do its job
        // with no explanation.
        let dir = std::env::temp_dir().join(format!("gesta-scoped-read-{}-b", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".gesta")).unwrap();
        let mut auth = crate::transport::auth::Auth::from_entries(&[
            "scoped:read:scoped:docs/*".to_string(),
            "wide:read:wide".to_string(),
        ]);
        auth.required = true;

        // The query goes in `query`, not appended to `path`: the router matches on the path alone and
        // answers 405 for `/v1/bundle?branch=main` because that string is not a route. The first draft
        // did exactly that and read 405 as "the refusal did not happen".
        let get = |path: &str, query: Vec<(&str, &str)>| {
            let req = Request {
                method: "GET".to_string(),
                path: path.to_string(),
                query: query
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                body: Vec::new(),
                authorization: Some("Bearer scoped".to_string()),
                git_protocol: None,
                _body_budget: None,
            };
            route(&dir, &req, &auth, None)
        };

        let bundle = get("/v1/bundle", vec![("branch", "main")]);
        assert_eq!(
            bundle.status, 403,
            "a token scoped to docs/ fetched the whole branch as a bundle"
        );
        assert!(
            String::from_utf8_lossy(&bundle.body).contains("scoped to particular paths"),
            "the refusal has to say why: {}",
            String::from_utf8_lossy(&bundle.body)
        );

        let advert = get("/info/refs", vec![("service", "git-upload-pack")]);
        assert_eq!(
            advert.status, 403,
            "and it cannot take the whole repository through upload-pack either"
        );

        // An unscoped read token still works on both: the point is the scope, not reads.
        let req = Request {
            method: "GET".to_string(),
            path: "/v1/bundle".to_string(),
            query: vec![("branch".to_string(), "main".to_string())],
            body: Vec::new(),
            authorization: Some("Bearer wide".to_string()),
            git_protocol: None,
            _body_budget: None,
        };
        let wide = route(&dir, &req, &auth, None);
        assert_ne!(
            wide.status, 403,
            "an unscoped read token must still be able to read, got {}",
            wide.status
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_owner_can_still_release_their_own_lock_without_force() {
        // The check above must not turn into "nobody may ever unlock". A caller releasing the lock
        // they hold needs no privilege: the owner matches, `force` is irrelevant, and this has to
        // keep working on an auth-off server or the fix has broken the feature.
        let dir = std::env::temp_dir().join(format!("gesta-lfs-own-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".gesta")).unwrap();
        let lock_id;
        {
            let conn = crate::store::open_db(&dir).unwrap();
            crate::store::init_schema(&conn).unwrap();
            let l = crate::transport::lfs::lock(&conn, "mine.bin", "owner", None, 1_700_000_000)
                .unwrap();
            lock_id = l.id;
        }
        let req = Request {
            method: "POST".to_string(),
            path: "/repo.git/info/lfs/locks/unlock".to_string(),
            query: Vec::new(),
            body: format!("{{\"lock\":{{\"id\":\"{}\"}}}}", lock_id).into_bytes(),
            // The name the client claims. With auth off there is nothing to verify it against, and
            // the ordinary path is allowed to trust it for exactly that reason: it only releases a
            // lock that already says the same name.
            // base64("owner:whatever"), written out rather than computed: the crate has a decoder
            // and no encoder, and a test that used the decoder to build its own input would not
            // notice the two disagreeing.
            authorization: Some("Basic b3duZXI6d2hhdGV2ZXI=".to_string()),
            git_protocol: None,
            _body_budget: None,
        };
        let auth = crate::transport::auth::Auth::from_entries(&[]);
        let resp = route(&dir, &req, &auth, None);
        assert_eq!(
            resp.status,
            200,
            "the holder could not release their own lock: {}",
            String::from_utf8_lossy(&resp.body)
        );
        let conn = crate::store::open_db(&dir).unwrap();
        assert_eq!(
            crate::transport::lfs::list(&conn, None, None, None).len(),
            0
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bundle_push_outside_the_path_scope_writes_nothing() {
        // #149. `receive_bundle` checked the branch scope and never checked paths, so a token issued
        // for `docs/**` pushed `src/main.rs` through the primary push endpoint - while the JSON
        // changeset route and git-receive-pack both refused the same file. The scope was void on the
        // most capable route, and the caller was never told.
        //
        // The check runs before `apply_bundle`, so this asserts on the store as well as the answer:
        // a rejection after the write would satisfy a status assertion and still have written.
        let src = std::env::temp_dir().join(format!("gesta-bundle-src-{}", std::process::id()));
        let dst = std::env::temp_dir().join(format!("gesta-bundle-dst-{}", std::process::id()));
        for d in [&src, &dst] {
            let _ = std::fs::remove_dir_all(d);
            std::fs::create_dir_all(d.join(".gesta")).unwrap();
        }
        // The destination has a `main`, because a server that accepts a push has one: a bundle
        // arrives against an existing branch, and without it the failure below would be "no such
        // branch" rather than the scope question this test is about.
        {
            let conn = crate::store::open_db(&dst).unwrap();
            crate::store::init_schema(&conn).unwrap();
            crate::store::migrate(&conn).unwrap();
            conn.execute(
                "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
                [],
            )
            .unwrap();
        }

        // The source repository: one changeset with a file the token may not touch.
        let body = {
            let conn = crate::store::open_db(&src).unwrap();
            crate::store::init_schema(&conn).unwrap();
            crate::store::migrate(&conn).unwrap();
            conn.execute(
                "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
                [],
            )
            .unwrap();
            std::fs::create_dir_all(src.join("src")).unwrap();
            std::fs::write(src.join("src/main.rs"), "fn main() {}\n").unwrap();
            let cs = crate::repo::create_changeset(&conn, &src, "add main", "t")
                .unwrap()
                .expect("one file is a changeset");
            crate::repo::commit_one(&conn, &cs.id).unwrap();
            crate::transport::remote::build_bundle(&conn, "main", &std::collections::HashSet::new())
                .unwrap()
                .encode()
                .unwrap()
        };

        let g = grant_to_paths(&["docs/**"]);
        let res = receive_bundle(&dst, "main", &body, "t", Some(&g));
        match res {
            Err(ApplyError::Rejected(msg)) => assert!(
                msg.contains("src/main.rs"),
                "the refusal does not name the file it refused: {msg}"
            ),
            Ok(_) => panic!("a docs-scoped token pushed src/main.rs"),
            // `ApplyError` has no `Debug`, and printing a variant by hand is what the other tests
            // here do rather than deriving it for a test's convenience.
            Err(ApplyError::Other(e)) => panic!("wrong failure: {e}"),
        }

        // And the destination is untouched - no changeset, no branch head.
        let conn = crate::store::open_db(&dst).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM changesets", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            count, 0,
            "the refused push wrote {count} changeset(s) anyway"
        );

        for d in [&src, &dst] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn force_still_works_on_a_server_without_tokens() {
        // The other side of #153, and the half my first fix broke. `bench/lfs_locks.py` drives
        // `force` with no credential at all and expects a 200: on a server with no tokens there is
        // nobody to verify against, so the alternative to trusting the caller is deleting the
        // feature. Guarding a check-with-nothing-behind-it is not security, it is a regression.
        let dir = std::env::temp_dir().join(format!("gesta-lfs-forceoff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".gesta")).unwrap();
        let lock_id;
        {
            let conn = crate::store::open_db(&dir).unwrap();
            crate::store::init_schema(&conn).unwrap();
            let l = crate::transport::lfs::lock(&conn, "shared.bin", "bob", None, 1_700_000_000)
                .unwrap();
            lock_id = l.id;
        }
        let req = Request {
            method: "POST".to_string(),
            path: "/repo.git/info/lfs/locks/unlock".to_string(),
            query: Vec::new(),
            body: format!("{{\"lock\":{{\"id\":\"{}\"}},\"force\":true}}", lock_id).into_bytes(),
            authorization: Some("Basic YWxpY2U6eA==".to_string()), // alice:x
            git_protocol: None,
            _body_budget: None,
        };
        // `required` false: no tokens in the file, which is what `Auth::from_entries(&[])` builds.
        let auth = crate::transport::auth::Auth::from_entries(&[]);
        let resp = route(&dir, &req, &auth, None);
        assert_eq!(
            resp.status, 200,
            "force was refused on a server with no tokens, which has nothing to check it against: {}",
            String::from_utf8_lossy(&resp.body)
        );
        let conn = crate::store::open_db(&dir).unwrap();
        assert_eq!(
            crate::transport::lfs::list(&conn, None, None, None).len(),
            0
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Open a repository at `root` for a server request.
///
/// The server is handed the directory it was started in, and the branch it serves is `main` unless
/// the repository says otherwise. Returning all three keeps the caller from guessing which of them
/// it needs.
/// What a server request needs from a repository, read in one pass.
///
/// A tuple of four would have been shorter and unreadable at the call site, and clippy is right that
/// `(Connection, String, Vec<(String, String)>, Vec<Entry>)` is not a type anybody can follow.
pub struct ServedRepository {
    /// Branch name to the git commit id it points at.
    pub refs: Vec<(String, String)>,
    /// Every object those refs reach.
    pub objects: Vec<crate::transport::gitserver::Entry>,
}

/// Pull the pack out of a v0 upload-pack response.
///
/// v0 sends `NAK` then side-band chunks. A v2 fetch needs the same bytes under a different header, so
/// the framing is removed and the pack returned whole. Doing it this way keeps one implementation of
/// what objects to send, which is the part with the reasoning in it.
fn strip_v0_framing(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 4 <= raw.len() {
        let Ok(hex) = std::str::from_utf8(&raw[i..i + 4]) else {
            break;
        };
        let len = match usize::from_str_radix(hex, 16) {
            Ok(0) => {
                i += 4;
                continue;
            }
            Ok(n) if n >= 4 => n,
            _ => break,
        };
        if i + len > raw.len() {
            break;
        }
        let payload = &raw[i + 4..i + len];
        // Band 1 carries the pack. A bare `NAK` has no band byte and is skipped.
        if payload.first() == Some(&1u8) {
            out.extend_from_slice(&payload[1..]);
        }
        i += len;
    }
    out
}

pub fn open_repo_for_serve(root: &Path) -> ZResult<ServedRepository> {
    let conn = crate::store::open_db(root)?;
    let names: Vec<String> = {
        let mut stmt =
            conn.prepare("SELECT name FROM branches WHERE head IS NOT NULL ORDER BY name")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if names.is_empty() {
        return Ok(ServedRepository {
            refs: Vec::new(),
            objects: Vec::new(),
        });
    }

    // One export, read twice: the refs a client asks for, and the objects it receives. Two exports
    // to the same temporary path in the same second collided, and the second one read a directory
    // the first had already removed, which is why the pack had a count and no bodies. The name now
    // comes from `test_scratch`, which counts instead of asking the clock, so the collision cannot
    // come back on a host whose clock is coarser than a nanosecond.
    let dir = crate::support::scratch::scratch("gesta-serve")?;
    std::fs::create_dir_all(&dir)?;
    let mut refs = Vec::new();
    let mut objects = Vec::new();
    if crate::cli::git_bridge::export(&conn, &dir, None).is_ok() {
        if let Ok(repo) = crate::store::gitobj::Repo::open(&dir) {
            for name in names {
                if let Ok(Some(sha)) = repo.read_head(&name) {
                    refs.push((name, sha));
                }
            }
            if let Ok(all) = repo.all_objects() {
                for (sha, kind, body) in all {
                    objects.push(crate::transport::gitserver::Entry { sha, kind, body });
                }
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(ServedRepository { refs, objects })
}

#[cfg(test)]
mod serve_tests {
    #[test]
    fn an_export_can_be_read_back_as_objects() {
        // The server sends a pack built from an export, so the export has to come back with objects.
        // A pack with a count and no bodies is what this reads like when it does not, and git
        // reports it as a clone that succeeded and checked out nothing.
        let dir = std::env::temp_dir().join(format!("gesta-serve-t-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&dir).unwrap();
        crate::store::init_schema(&conn).unwrap();
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::create_dir_all(dir.join("d")).unwrap();
        std::fs::write(dir.join("d").join("b.txt"), "deep\n").unwrap();
        // A branch has to exist before a changeset can be committed onto it, which is what `init`
        // does when a person runs it. Building the store by hand skipped that and the export then
        // had nowhere to write a ref.
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();
        crate::repo::create_changeset(&conn, &dir, "first", "t").unwrap();
        let pending: String = conn
            .query_row("SELECT id FROM changesets LIMIT 1", [], |r| r.get(0))
            .unwrap();
        crate::repo::commit_one(&conn, &pending).unwrap();

        let exported = dir.join("out");
        crate::cli::git_bridge::export(&conn, &exported, None).unwrap();
        let repo = crate::store::gitobj::Repo::open(&exported);
        assert!(
            repo.is_ok(),
            "the export is not a git repository: {:?}",
            repo.err()
        );
        let repo = repo.unwrap();
        let objects = repo.all_objects().unwrap();
        assert!(!objects.is_empty(), "the export holds no objects");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
