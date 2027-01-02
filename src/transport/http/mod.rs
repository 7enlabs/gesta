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

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::store::{branch_head, init_schema, open_db};
use crate::transport::auth::{is_loopback, Auth, Role};
use crate::transport::http::proto::{ChunkedReader, ChunkedWriter};
use crate::transport::remote::{self, Bundle};
use crate::{bad, ZResult};

/// Refuse bodies larger than this rather than reading until memory runs out.
const MAX_BODY: usize = 512 * 1024 * 1024;

/// The most a streamed upload may write to disk. This is a disk guard, not a memory one: the body
/// never sits in memory, so the reason to cap it is that a repository copy has to fit somewhere.
const MAX_STREAM_BODY: u64 = 64 * 1024 * 1024 * 1024;

/// A path no other upload shares. The process id separates servers and the counter separates
/// connections in one process; the clock keeps a reused pid from finding an old file.
fn upload_temp_path() -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "gesta-upload-{}-{}-{}.bundle",
        std::process::id(),
        nanos,
        n
    ))
}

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

/// The request line and headers for one call.
///
/// `extra` carries the headers a caller must add to the request itself; today that is only
/// `Expect-Head` on a push, which the server reads before it decodes anything.
fn build_request_head(
    method: &str,
    u: &HttpUrl,
    body: Option<&[u8]>,
    token: Option<&str>,
    extra: &[(&str, &str)],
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
    for (name, value) in extra {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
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
/// Hard upper bound for operator overrides. Beyond this, one thread per connection can exhaust the
/// host before the body budget has a chance to help.
const MAX_CONNECTIONS_OVERRIDE: usize = 1024;

/// The connection ceiling, unless the operator raised it.
///
/// The 128 in this file is a default, and a wall: the server refuses the 129th socket with `503`,
/// and the number a deployment actually needs depends on how long its requests run rather than on
/// anything this code can know. Measured on the box this was tuned for, a clone holds a slot for
/// seconds while a `status` holds one for milliseconds, so the same 128 is generous for one workload
/// and tight for the other.
///
/// `GESTA_MAX_CONNECTIONS` names the ceiling so it can be raised without a rebuild. A value that is
/// absent, unparseable or zero keeps the built-in number. Values above `MAX_CONNECTIONS_OVERRIDE`
/// are clamped to that hard upper bound, because one thread per connection can exhaust the host.
pub(crate) fn max_connections() -> usize {
    parse_connections(std::env::var("GESTA_MAX_CONNECTIONS").ok())
}

/// The number a value names, or the built-in one.
///
/// Split from the environment read so it can be checked without setting a process-wide variable:
/// a test that sets one is a test that races every other test in the binary.
fn parse_connections(value: Option<String>) -> usize {
    value
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .map(|n| n.min(MAX_CONNECTIONS_OVERRIDE))
        .unwrap_or(MAX_CONNECTIONS)
}

/// Whether this process serves reads only.
///
/// A replica that accepts a write diverges from the primary and there is no merge protocol behind
/// it, so the mode is enforced at the route table rather than left to the operator's curl. The flag
/// is process-wide because one `gesta serve` process serves one repository in one mode.
static READ_ONLY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Put this process into read-only replica mode before it starts accepting connections.
pub fn set_read_only(on: bool) {
    READ_ONLY.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Whether this process is a read-only replica.
pub fn read_only() -> bool {
    READ_ONLY.load(std::sync::atomic::Ordering::Relaxed)
}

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

/// How many requests have been refused for lack of a connection slot since this process started.
///
/// A ceiling nobody can observe is a ceiling nobody can tune. The 128 limit answers `503` with a
/// `Retry-After`, which a client sees once and a human never sees at all: a server that refused
/// four thousand requests looks exactly like one that refused none, and the first sign of trouble is
/// a complaint rather than a number. This counter is reported by `/v1/metrics` so the ceiling can be
/// raised on evidence.
static REFUSED_OVER_CEILING: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// The number of requests refused for lack of a slot since this process started.
pub(crate) fn refused_over_ceiling() -> usize {
    REFUSED_OVER_CEILING.load(std::sync::atomic::Ordering::Relaxed)
}

/// The number of requests answered 503 because the store's write lock was held past `busy_timeout`.
///
/// A 503 is retried by the client, so a busy store looks like a slow one from the outside and the
/// server's own view of how often it said "not now" is the only count an operator can tune
/// `GESTA_BUSY_TIMEOUT_MS` against. Reported by `/v1/metrics`.
static BUSY_503: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub(crate) fn note_busy_503() {
    BUSY_503.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// The number of busy 503 answers since this process started.
pub(crate) fn busy_503() -> usize {
    BUSY_503.load(std::sync::atomic::Ordering::Relaxed)
}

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

#[cfg(test)]
mod request_body_tests {
    use super::*;

    fn chunked(bytes: &[u8]) -> Vec<u8> {
        let mut wire = format!("{:x}\r\n", bytes.len()).into_bytes();
        wire.extend_from_slice(bytes);
        wire.extend_from_slice(b"\r\n0\r\n\r\n");
        wire
    }

    #[test]
    fn request_reader_refuses_oversized_content_length_before_reading_body() {
        let headers = b"POST /v1/changeset HTTP/1.1\r\nContent-Length: 9\r\n\r\n";
        let err = match read_request_generic_with_limit(&mut std::io::Cursor::new(headers), 8) {
            Ok(_) => panic!("oversized Content-Length was accepted"),
            Err(err) => err.to_string(),
        };
        assert!(err.contains("larger than"), "{err}");
    }

    #[test]
    fn request_reader_caps_decoded_chunked_changeset_body() {
        let mut wire =
            b"POST /v1/changeset HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        wire.extend_from_slice(b"9\r\n123456789\r\n0\r\n\r\n");
        let err = match read_request_generic_with_limit(&mut std::io::Cursor::new(wire), 8) {
            Ok(_) => panic!("oversized chunked body was accepted"),
            Err(err) => err.to_string(),
        };
        assert!(err.contains("larger than"), "{err}");
    }

    #[test]
    fn chunked_body_accepts_exact_cap_and_refuses_cap_plus_one() {
        let exact = vec![b'x'; 8];
        assert_eq!(
            read_chunked_body_capped(std::io::Cursor::new(chunked(&exact)), 8)
                .unwrap()
                .len(),
            8
        );
        let mut over = vec![b'x'; 8];
        over.push(b'x');
        let err = read_chunked_body_capped(std::io::Cursor::new(chunked(&over)), 8).unwrap_err();
        assert!(err.to_string().contains("larger than"), "{err}");
    }
}

/// Per-repository request quota, read once at startup from `.gesta/rate-limit`.
///
/// The file holds one positive integer: requests allowed per minute for that repository. Missing file
/// means no quota. Burst capacity equals the minute allowance, so an idle repository can spend its
/// full quota at once and then refills at `limit / 60` requests per second.
pub struct RateLimiter {
    per_minute: u32,
    token_per_sec: f64,
    bucket: std::sync::Mutex<(f64, f64)>,
    started: std::time::Instant,
}

impl RateLimiter {
    pub fn from_repo(root: &Path) -> ZResult<Self> {
        let path = crate::repo_dir(root).join("rate-limit");
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::unlimited()),
            Err(e) => return Err(bad(format!("cannot read {}: {}", path.display(), e))),
        };
        let line = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'))
            .unwrap_or("");
        let per_minute: u32 = line.parse().ok().filter(|n| *n > 0).ok_or_else(|| {
            bad(format!(
                "{} must contain a positive number of requests per minute, got {:?}",
                path.display(),
                line
            ))
        })?;
        Ok(Self::with_limit(per_minute))
    }

    fn unlimited() -> Self {
        Self::with_limit(0)
    }

    fn with_limit(per_minute: u32) -> Self {
        Self {
            per_minute,
            token_per_sec: per_minute as f64 / 60.0,
            bucket: std::sync::Mutex::new((per_minute as f64, 0.0)),
            started: std::time::Instant::now(),
        }
    }

    /// `None` when allowed, otherwise whole seconds until one token is available.
    fn check(&self) -> Option<u32> {
        let now = self.started.elapsed().as_secs_f64();
        self.check_at(now)
    }

    fn check_at(&self, now: f64) -> Option<u32> {
        if self.per_minute == 0 {
            return None;
        }
        let mut b = self.bucket.lock().unwrap_or_else(|e| e.into_inner());
        let elapsed = (now - b.1).max(0.0);
        b.0 = (b.0 + elapsed * self.token_per_sec).min(self.per_minute as f64);
        b.1 = now;
        if b.0 >= 1.0 {
            b.0 -= 1.0;
            None
        } else {
            Some(((1.0 - b.0) / self.token_per_sec).ceil().max(1.0) as u32)
        }
    }

    fn refusal(&self, wait: u32) -> Response {
        Response::error(
            429,
            "Too Many Requests",
            format!(
                "repository rate limit of {} requests per minute reached; retry in about {} s\n",
                self.per_minute, wait
            ),
        )
    }
}

/// Health stays exempt so a monitor does not spend the quota it is meant to observe.
fn over_quota(limiter: &RateLimiter, path: &str) -> Option<Response> {
    if path.trim_end_matches('/') == "/v1/health" {
        return None;
    }
    limiter.check().map(|wait| limiter.refusal(wait))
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
/// **Never waits.** This function is called from the accept loop, so a blocking wait here would
/// stop the loop that accepts everybody. A caller past the ceiling gets `None` and answers the
/// refusal itself, which is what `refuse_over_ceiling` is for.
fn take_slot(slots: &Arc<std::sync::Mutex<usize>>) -> Option<SlotGuard> {
    let mut n = slots.lock().unwrap_or_else(|e| e.into_inner());
    if *n >= max_connections() {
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
    REFUSED_OVER_CEILING.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let body = format!(
        "the server is handling {} connections, its ceiling; retry shortly\n",
        max_connections()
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

    let limiter = Arc::new(RateLimiter::from_repo(&root)?);
    let cfg = crate::transport::tls::server_config(cert, key)?;
    let listener = TcpListener::bind((bind.as_str(), port))
        .map_err(|e| bad(format!("cannot bind {}:{}: {}", bind, port, e)))?;
    let local = listener.local_addr()?;
    println!("gesta listening on https://{}", local);
    println!("certificate: configured");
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
        let limiter = Arc::clone(&limiter);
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
                    let _ = handle_tls_connection(tls, &root, &auth, &auth_path, None, &limiter);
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
    limiter: &RateLimiter,
) -> ZResult<()> {
    let resp = match read_request_generic(&mut stream) {
        Ok(req) => {
            if let Some(resp) = over_quota(limiter, &req.path) {
                resp
            } else {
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
                route_with_scheme(root, &req, &snapshot, forward, "https")
            }
        }
        Err(e) => Response::error(400, "Bad Request", e.to_string()),
    };
    if resp.chunked {
        // Write headers first
        let headers = resp.to_bytes();
        stream.write_all(&headers)?;
        stream.flush()?;
        // Stream the body in chunks
        if let Some(stream_fn) = resp.stream_body {
            let mut chunked_stream = ChunkedWriter::new(&mut stream);
            stream_fn(&mut chunked_stream)?;
            chunked_stream.finish()?;
        }
        stream.flush()?;
    } else {
        stream.write_all(&resp.to_bytes())?;
        stream.flush()?;
    }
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

    let limiter = Arc::new(RateLimiter::from_repo(&root)?);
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
            let limiter = Arc::clone(&limiter);
            // Claimed on this thread, so a refusal still owns the socket to answer it.
            let Some(slot) = take_slot(&accept_slots) else {
                refuse_over_ceiling(stream);
                continue;
            };
            spawn_bounded(slot, move || {
                let _ = handle_connection(
                    stream,
                    &root,
                    &auth,
                    &auth_path,
                    forward.as_ref().as_ref(),
                    &limiter,
                );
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

/// One repository in a multi-repository server, already validated and with its auth entries read.
pub struct MountedRepo {
    pub name: String,
    pub root: PathBuf,
    pub auth: Auth,
    pub forward: Option<crate::support::audit_forward::Forwarder>,
}

struct ServedRepo {
    root: PathBuf,
    auth_path: PathBuf,
    auth: std::sync::Mutex<Auth>,
    forward: Option<crate::support::audit_forward::Forwarder>,
    limiter: RateLimiter,
}

fn mounted_states(mounts: Vec<MountedRepo>) -> ZResult<HashMap<String, Arc<ServedRepo>>> {
    let mut states = HashMap::new();
    for mount in mounts {
        let auth_path = crate::repo_dir(&mount.root).join("auth");
        let limiter = RateLimiter::from_repo(&mount.root)?;
        states.insert(
            mount.name,
            Arc::new(ServedRepo {
                root: mount.root,
                auth_path,
                auth: std::sync::Mutex::new(mount.auth),
                forward: mount.forward,
                limiter,
            }),
        );
    }
    Ok(states)
}

/// Serve several repositories from one port, each at `/<name>/`.
///
/// Authentication, audit logs and audit forwarders are per repository: a token in one repository's
/// `.gesta/auth` opens nothing in another. `/v1/health` answers for the process itself.
pub fn serve_repos(bind: String, port: u16, mounts: Vec<MountedRepo>) -> ZResult<()> {
    if mounts.is_empty() {
        return Err(bad("no repositories to serve"));
    }
    let loopback = is_loopback(&bind);
    let mut total_tokens = 0usize;
    let mut open = 0usize;
    for mount in &mounts {
        if !mount.auth.required {
            if !loopback {
                return Err(bad(format!(
                    "refusing to serve {} without tokens: add entries to {}, or bind 127.0.0.1",
                    mount.name,
                    crate::repo_dir(&mount.root).join("auth").display()
                )));
            }
            open += 1;
        }
        total_tokens += mount.auth.token_count();
    }
    let count = mounts.len();
    let any_forward = mounts.iter().any(|m| m.forward.is_some());
    let states = Arc::new(mounted_states(mounts)?);
    let listener = TcpListener::bind((bind.as_str(), port))
        .map_err(|e| bad(format!("cannot bind {}:{}: {}", bind, port, e)))?;
    let local = listener.local_addr()?;
    println!("gesta listening on http://{}", local);
    println!("repositories: {} at /<name>/", count);
    if open > 0 {
        println!(
            "access: {} open (loopback only), {} with tokens",
            open,
            count - open
        );
    } else {
        println!(
            "access: {} token(s) across {} repositories",
            total_tokens, count
        );
    }
    if any_forward {
        println!("audit: forwarding configured per repository");
    }
    println!("press Ctrl-C to stop");

    crate::transport::signal::install();
    let accept_states = Arc::clone(&states);
    let accept_slots = Arc::new(std::sync::Mutex::new(0usize));
    std::thread::spawn(move || {
        for incoming in listener.incoming() {
            let stream = match incoming {
                Ok(s) => s,
                Err(_) => continue,
            };
            let states = Arc::clone(&accept_states);
            let Some(slot) = take_slot(&accept_slots) else {
                refuse_over_ceiling(stream);
                continue;
            };
            spawn_bounded(slot, move || {
                let _ = handle_multi_connection(stream, &states);
            });
        }
    });
    crate::transport::signal::wait_until_stopped(crate::transport::signal::wait_for_stop);
    println!("stopping: a stop signal was received");
    Ok(())
}

fn serve_mounted(states: &HashMap<String, Arc<ServedRepo>>, mut req: Request) -> Response {
    let trimmed = req.path.trim_end_matches('/');
    if trimmed == "/v1/health" {
        return Response::ok_text("ok");
    }
    let trimmed = trimmed.strip_prefix('/').unwrap_or(trimmed);
    let (segment, rest) = match trimmed.split_once('/') {
        Some((segment, rest)) => (segment, rest),
        None => (trimmed, ""),
    };
    let state = states
        .get(segment)
        .or_else(|| segment.strip_suffix(".git").and_then(|n| states.get(n)));
    let Some(state) = state else {
        return Response::error(404, "Not Found", format!("unknown repository: {}", segment));
    };
    // LFS links are built from the request path, so keep the mount prefix there. Every other
    // route resolves against the repository root and gets the path with the prefix removed.
    if !req.path.contains("/info/lfs/") {
        req.path = if rest.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", rest)
        };
    }
    if let Some(resp) = over_quota(&state.limiter, &req.path) {
        return resp;
    }
    let snapshot = {
        let mut guard = match state.auth.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.reload_if_changed(&state.auth_path);
        guard.clone()
    };
    route(&state.root, &req, &snapshot, state.forward.as_ref())
}

fn handle_multi_connection(
    mut stream: TcpStream,
    states: &Arc<HashMap<String, Arc<ServedRepo>>>,
) -> ZResult<()> {
    stream.set_read_timeout(Some(Duration::from_secs(60)))?;
    let resp = match read_request(&mut stream) {
        Ok(req) => serve_mounted(states, req),
        Err(e) => Response::error(400, "Bad Request", e.to_string()),
    };
    write_response(&mut stream, resp)
}

fn write_response(stream: &mut TcpStream, mut resp: Response) -> ZResult<()> {
    if resp.chunked {
        let headers = resp.to_bytes();
        stream.write_all(&headers)?;
        stream.flush()?;
        if let Some(stream_fn) = resp.stream_body.take() {
            let mut chunked_stream =
                crate::transport::http::proto::ChunkedWriter::new(&mut *stream);
            stream_fn(&mut chunked_stream)?;
            chunked_stream.finish()?;
        }
        stream.flush()?;
    } else {
        stream.write_all(&resp.to_bytes())?;
        stream.flush()?;
    }
    Ok(())
}

/// The part of a path before `/info/lfs/`, so the batch href resolves to the same prefix the client
/// called. A client that asked `/x/repo.git/info/lfs/objects/batch` needs `/x/repo.git/info/lfs/...`,
/// and building the link from a fixed string loses whatever the repository is mounted under.
/// An absolute git-lfs object href.
///
/// git-lfs 3.4.1 rejects a path-only href with "missing protocol". The Host header is the name the
/// client used, so the link stays correct behind a proxy that preserves it; a request with no Host
/// (unit tests, or a malformed client) keeps the old path-only shape.
fn lfs_object_href(req: &Request, prefix: &str, oid: &str, scheme: &str) -> String {
    match req.host.as_deref() {
        Some(host) => format!("{scheme}://{host}{prefix}/info/lfs/objects/{oid}"),
        None => format!("{prefix}/info/lfs/objects/{oid}"),
    }
}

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
    limiter: &RateLimiter,
) -> ZResult<()> {
    stream.set_read_timeout(Some(Duration::from_secs(60)))?;
    let mut resp = match read_request(&mut stream) {
        Ok(req) => {
            if let Some(resp) = over_quota(limiter, &req.path) {
                resp
            } else {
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
        }
        Err(e) => Response::error(400, "Bad Request", e.to_string()),
    };
    if resp.chunked {
        // Write headers first
        let headers = resp.to_bytes();
        stream.write_all(&headers)?;
        stream.flush()?;
        // Stream the body in chunks
        if let Some(stream_fn) = resp.stream_body.take() {
            let mut chunked_stream = crate::transport::http::proto::ChunkedWriter::new(&mut stream);
            stream_fn(&mut chunked_stream)?;
            chunked_stream.finish()?;
        }
        stream.flush()?;
    } else {
        stream.write_all(&resp.to_bytes())?;
        stream.flush()?;
    }
    Ok(())
}

/// The status and reason for a failure on its way to a response.
///
/// A handler returns `Box<dyn Error>`, so the classification has to be recovered before it can become
/// a status. A boxed error that is not a `gesta` `Error` came from somewhere the code did not
/// classify, and 500 is the honest answer for it.
fn status_of(e: &(dyn std::error::Error + 'static)) -> (u16, &'static str) {
    // A store that was busy is not a store that is broken. The write lock is held by another
    // writer for at most `busy_timeout`, and the same request succeeds once it is released, so
    // telling the client 500 sends it looking for a bug in code that is right. The driver's own
    // classification is checked before the gesta error, because a busy error reaches a handler as
    // a bare `rusqlite::Error` (the store returns `Box<dyn Error>`).
    if let Some(err) = e.downcast_ref::<rusqlite::Error>() {
        if crate::store::is_busy(err) {
            return (503, "Service Unavailable");
        }
    }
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

/// Read a request body using chunked transfer encoding.
/// Returns the body bytes decoded from chunks. Unlike read_capped, this does
/// not enforce MAX_BODY on the raw wire bytes; the decoded size is what
/// matters for memory. Callers should still enforce their own limits.
fn read_chunked_body_capped(source: impl std::io::Read, limit: usize) -> ZResult<Vec<u8>> {
    let mut reader = ChunkedReader::new(source);
    let mut body = Vec::new();
    while let Some(chunk) = reader
        .read_chunk()
        .map_err(|e| bad(format!("chunked request body: {}", e)))?
    {
        if chunk.len() > limit.saturating_sub(body.len()) {
            return Err(bad(format!(
                "a decoded chunked request body is larger than the {:.0} MB this server accepts",
                limit as f64 / (1024.0 * 1024.0)
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn read_request_generic<S: Read>(stream: &mut S) -> ZResult<Request> {
    read_request_generic_with_limit(stream, MAX_BODY)
}

fn read_request_generic_with_limit<S: Read>(stream: &mut S, max_body: usize) -> ZResult<Request> {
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
    let host = head.header("host").map(|s| s.to_string());
    let authorization = head.header("authorization").map(|s| s.to_string());
    // A v2 client says which protocol it speaks on every request, including the advertisement.
    // Read here, beside the credential, and before `head` is destructured.
    let git_protocol = head.header("Git-Protocol").map(|v| v.to_string());
    let expect_head = head.header("Expect-Head").map(|v| v.trim().to_string());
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
    let is_chunked = head_text
        .split("\r\n")
        .filter_map(|l| l.split_once(':'))
        .any(|(k, v)| {
            k.eq_ignore_ascii_case("transfer-encoding") && v.trim().eq_ignore_ascii_case("chunked")
        });

    // A streamed upload goes to a file as it arrives. Every other route keeps its body in memory,
    // where the size cap and the in-flight budget apply; this route exists because those two were
    // the reason a 5 GB repository could not be pushed at all.
    if method == "POST" && path == "/v1/bundle/stream" {
        if !is_chunked && want as u64 > MAX_STREAM_BODY {
            return Err(bad(format!(
                "an upload of {:.0} MB is larger than the {} GB this server accepts",
                want as f64 / (1024.0 * 1024.0),
                MAX_STREAM_BODY / (1024 * 1024 * 1024)
            )));
        }
        let file_path = upload_temp_path();
        // The body is repository content: readable by the user running the server and nobody else.
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = std::io::BufWriter::new(
            options
                .open(&file_path)
                .map_err(|e| bad(format!("cannot create an upload file: {e}")))?,
        );
        // Bytes read with the headers belong to the body. The buffered path keeps them in `body`;
        // a chunked reader built on the socket alone would drop them.
        let rest = buf[head_end..].to_vec();
        let written = if is_chunked {
            let source = std::io::Cursor::new(rest).chain(stream);
            let reader = ChunkedReader::new(source);
            std::io::copy(&mut reader.take(MAX_STREAM_BODY + 1), &mut file)
                .map_err(|e| bad(format!("chunked request body: {e}")))?
        } else {
            let mut left = want;
            let head = rest.len().min(left);
            file.write_all(&rest[..head])
                .map_err(|e| bad(format!("cannot write an upload: {e}")))?;
            left -= head;
            let mut written = head as u64;
            let mut chunk = [0u8; 64 * 1024];
            while left > 0 {
                let n = stream.read(&mut chunk)?;
                if n == 0 {
                    let _ = fs::remove_file(&file_path);
                    return Err(bad("connection closed mid-body"));
                }
                let take = n.min(left);
                file.write_all(&chunk[..take])
                    .map_err(|e| bad(format!("cannot write an upload: {e}")))?;
                left -= take;
                written += take as u64;
            }
            written
        };
        file.flush()?;
        drop(file);
        if written > MAX_STREAM_BODY {
            let _ = fs::remove_file(&file_path);
            return Err(bad(format!(
                "an upload is larger than the {} GB this server accepts",
                MAX_STREAM_BODY / (1024 * 1024 * 1024)
            )));
        }
        return Ok(Request {
            method,
            path,
            query,
            body: Vec::new(),
            body_file: Some(file_path),
            host: host.clone(),
            authorization,
            git_protocol,
            expect_head,
            _body_budget: None,
        });
    }

    if want > max_body {
        return Err(bad(format!(
            "a request body of {:.0} MB is larger than the {:.0} MB this server accepts, because the \
             whole body is held in memory before it is parsed",
            want as f64 / (1024.0 * 1024.0),
            max_body as f64 / (1024.0 * 1024.0)
        )));
    }

    // Held for as long as this body lives, so the total across connections is what the budget
    // measures. `want` is bounded by MAX_BODY above, so the claim cannot be larger than that.
    // Held to the end of this function on purpose: the guard gives the bytes back when the body
    // is no longer in memory, which is when this reader's result has been handed on.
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
    if is_chunked {
        // Bytes read with the headers belong to the body: git sends a push chunked once it passes
        // `http.postBuffer`, and the first chunk can arrive in the same read as the headers.
        // Feeding the socket alone drops them, and the reader then takes pack data for a chunk
        // size and answers 400. The streamed upload route 70 lines up already does this.
        body = read_chunked_body_capped(std::io::Cursor::new(body).chain(stream), max_body)?;
    } else {
        while body.len() < want {
            let n = stream.read(&mut chunk)?;
            if n == 0 {
                return Err(bad("connection closed mid-body"));
            }
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(want);
    }

    Ok(Request {
        method,
        path,
        query,
        body,
        body_file: None,
        host,
        authorization,
        git_protocol,
        expect_head,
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
mod read_api;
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
        // The branch check, for reads (#159 covered the path; the branch was left to writes). A
        // token scoped to `agent/*` could read `main` through this handler until now, so the scope
        // named a namespace it could not actually confine anyone to.
        let over = rev.unwrap_or("main");
        if !g.permits_branch(over) {
            audit_scope_refusal(
                root,
                &g.name,
                false,
                "GET",
                over,
                "branch outside the scope",
            );
            return Response::error(
                403,
                "Forbidden",
                format!(
                    "token {} may not read branch {}; its scope is {}",
                    g.name,
                    over,
                    if g.branches.is_empty() {
                        "unrestricted".to_string()
                    } else {
                        g.branches.join(", ")
                    }
                ),
            );
        }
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
                crate::support::audit::record(
                    root,
                    &crate::support::audit::Event {
                        who,
                        decision: crate::support::audit::Decision::Allowed,
                        action: "GET",
                        target: &path,
                        reason: &format!("{} bytes", content.len()),
                        remote: None,
                    },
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
mod tests;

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
    /// Object format the served objects were hashed with.
    pub hash: crate::store::gitobj::HashKind,
}

/// Pull the pack out of a v0 upload-pack response.
///
/// v0 sends `NAK` then side-band chunks. A v2 fetch needs the same bytes under a different header, so
/// the framing is removed and the pack returned whole. Doing it this way keeps one implementation of
/// what objects to send, which is the part with the reasoning in it.
pub(crate) fn strip_v0_framing(raw: &[u8]) -> Vec<u8> {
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
    let hash = crate::store::hash_kind(&conn)?;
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
            hash,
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
    Ok(ServedRepository {
        refs,
        objects,
        hash,
    })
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
