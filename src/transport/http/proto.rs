//! The HTTP wire format: request and response values, head parsing, and the URL form.
//!
//! Split out of `transport/http.rs` (#379). Nothing here opens a socket or knows what a route is -
//! it turns bytes into a `Request` and a `Request` into bytes. Keeping it apart means the framing
//! can be read and tested without the server in the way.

use super::*;

/// Read to the end, but never past `limit`, and refuse a response that goes over it.
///
/// `read_to_end` grows until the peer stops, which lets a server that never ends its body exhaust
/// the client's memory (#154). Reading one chunk past the limit is deliberate: it is how "bigger
/// than the cap" is told apart from "exactly the cap".
pub(super) fn read_capped(
    stream: &mut dyn Read,
    raw: &mut Vec<u8>,
    limit: usize,
) -> std::io::Result<()> {
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Ok(());
        }
        raw.extend_from_slice(&chunk[..n]);
        if raw.len() > limit {
            // Name the size, the cap, and the way out. A bare "exceeds the limit" leaves the reader
            // with a repository they cannot clone and no idea whether the tool is broken or the
            // repository is simply too big.
            //
            // Measured on a 700 MB repository: `remote clone` over loopback failed with this message
            // after 26 s. Nothing was corrupted and nothing ran out of memory, so the refusal is
            // correct; the message was the part that did not help.
            let have_mb = raw.len() as f64 / (1024.0 * 1024.0);
            let cap_mb = limit as f64 / (1024.0 * 1024.0);
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "this response is larger than {cap_mb:.0} MB (read {have_mb:.0} MB of it), and \
                     every response is held whole in memory, so a bigger one is refused rather \
                     than allowed to exhaust the machine. `remote clone --depth N` asks for a \
                     bounded amount of history and is the way in for a repository this large"
                ),
            ));
        }
    }
}

/// A parsed request line plus headers and body.
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Raw `Authorization` header value, if the client sent one.
    pub authorization: Option<String>,
    /// Raw `Git-Protocol` header value. A v2 client sends `version=2` on every request,
    /// and that header is the only way to tell a v2 body from a v0 one before parsing it.
    pub git_protocol: Option<String>,
    /// Holds this body's share of the in-flight budget for as long as the body is in memory.
    ///
    /// It used to live in the reader, where it was dropped when the `Request` was returned - at which
    /// point the body was still very much in memory, so the budget reported bytes it had already
    /// handed on. Measured: three 512 MB bodies left the budget spent, and the next 8 MB request was
    /// refused.
    pub(crate) _body_budget: Option<super::BodyReservation>,
}

impl Request {
    /// The body as UTF-8 text, or `None` when it is not valid UTF-8.
    pub fn body_text(&self) -> Option<String> {
        String::from_utf8(self.body.clone()).ok()
    }

    pub fn param(&self, key: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

pub struct Response {
    pub status: u16,
    pub reason: &'static str,
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

impl Response {
    pub fn ok_text(s: impl Into<String>) -> Response {
        Response {
            status: 200,
            reason: "OK",
            content_type: "text/plain; charset=utf-8",
            body: s.into().into_bytes(),
        }
    }

    pub fn ok_json(v: crate::support::json::Json) -> Response {
        Response {
            status: 200,
            reason: "OK",
            content_type: "application/json; charset=utf-8",
            body: v.render().into_bytes(),
        }
    }

    /// An error whose body is JSON, which is what the git-lfs calls expect: a client parses the body
    /// of a failed lock to learn who holds it, and a plain text body loses that.
    pub fn error_with_type(status: u16, reason: &'static str, body: Vec<u8>) -> Response {
        Response {
            status,
            reason,
            content_type: "application/vnd.git-lfs+json",
            body,
        }
    }

    /// A binary answer with the content type its consumer requires. A git client refuses a
    /// response whose type is not the one it asked for, and reports it as a protocol error.
    pub fn ok_with_type(b: Vec<u8>, content_type: &'static str) -> Response {
        Response {
            status: 200,
            reason: "OK",
            content_type,
            body: b,
        }
    }

    pub fn ok_binary(b: Vec<u8>) -> Response {
        Response {
            status: 200,
            reason: "OK",
            content_type: "application/octet-stream",
            body: b,
        }
    }

    pub fn error(status: u16, reason: &'static str, msg: impl Into<String>) -> Response {
        Response {
            status,
            reason,
            content_type: "text/plain; charset=utf-8",
            body: msg.into().into_bytes(),
        }
    }

    pub(super) fn to_bytes(&self) -> Vec<u8> {
        let mut head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
            self.status,
            self.reason,
            self.content_type,
            self.body.len()
        );
        // A 401 without this header tells a browser or git to give up rather than to try. Git sends
        // no credentials on the first request by design: it waits to be asked.
        if self.status == 401 {
            head.push_str("WWW-Authenticate: Basic realm=\"gesta\"\r\n");
        }
        head.push_str("Cache-Control: no-store\r\n\r\n");
        let mut out = head.into_bytes();
        out.extend_from_slice(&self.body);
        out
    }
}

/// Parsed request line: method, path, query, headers, and bytes consumed.
pub struct RequestHead {
    pub method: String,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    pub consumed: usize,
}

impl RequestHead {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Parse the request line and headers from a raw buffer.
///
/// Returns the parsed request (body not yet read) and the number of bytes
/// consumed by the header block.
pub fn parse_head(buf: &[u8]) -> ZResult<RequestHead> {
    let end = find_subslice(buf, b"\r\n\r\n")
        .ok_or_else(|| bad("malformed request: no end of headers"))?;
    let head = std::str::from_utf8(&buf[..end]).map_err(|_| bad("headers are not UTF-8"))?;

    let mut lines = head.split("\r\n");
    let request_line = lines.next().ok_or_else(|| bad("empty request"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| bad("missing method"))?
        .to_string();
    let target = parts.next().ok_or_else(|| bad("missing path"))?.to_string();

    if method.len() > 16 || target.len() > 8192 {
        return Err(bad("request line too long"));
    }

    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), parse_query(q)),
        None => (target, Vec::new()),
    };

    Ok(RequestHead {
        method,
        path,
        query,
        headers,
        consumed: end + 4,
    })
}

pub fn parse_query(q: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        out.push((url_decode(k), url_decode(v)));
    }
    out
}

pub(super) fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

pub(super) fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

pub(super) fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    (0..=hay.len() - needle.len()).find(|&i| &hay[i..i + needle.len()] == needle)
}

/// A remote address: `http://host:port` parsed into its parts.
#[derive(Debug)]
pub struct HttpUrl {
    pub host: String,
    pub port: u16,
    pub base_path: String,
    /// True for `https://`. The scheme decides both the transport and the
    /// default port, so it is carried in the parsed form rather than re-tested.
    pub tls: bool,
}

/// True for the `user@host:path` form git accepts, which is ssh and has no scheme at all.
///
/// Checked before the generic "expected a scheme" answer so that `git@github.com:owner/repo.git`
/// gets the message about the missing transport rather than a message about a typo.
fn looks_like_scp(url: &str) -> bool {
    let Some((before, after)) = url.split_once(':') else {
        return false;
    };
    if before.contains('/') || after.starts_with("//") {
        // `https:` and `http:` have no `/` in the part before the colon, and a scheme-relative url
        // starts with `//`. Neither is scp syntax.
        return false;
    }
    before.contains('@')
}

pub fn parse_http_url(url: &str) -> ZResult<HttpUrl> {
    let (rest, tls, default_port) = if let Some(r) = url.strip_prefix("https://") {
        (r, true, 443u16)
    } else if let Some(r) = url.strip_prefix("http://") {
        (r, false, 80u16)
    } else if url.starts_with("ssh://") || looks_like_scp(url) {
        // A caller who wrote an ssh url asked for a transport that exists for `forge pull` and not
        // for the commands that speak the protocol themselves. The old message answered "expected a
        // scheme" for `ssh://git@host/x/y.git`, which is wrong twice: it has a scheme, and it sends a
        // reader looking for a typo instead of for the limitation. Name the limitation and the
        // alternative.
        return Err(bad(format!(
            "{} is an ssh remote, and ssh transport is not available here yet. `forge pull` speaks \
             ssh; `forge push` and `serve` do not. Use an https url and a token, or run `git push`",
            url
        )));
    } else {
        return Err(bad(format!(
            "not an http or https url: {} (expected a scheme)",
            url
        )));
    };
    let (authority, base_path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, String::new()),
    };
    // An IPv6 literal is bracketed: `[::1]:8080`. Both halves here used to keep the brackets, so the
    // host became `[::1]` and `TcpStream::connect` was handed a hostname std will not resolve - every
    // request to an IPv6 literal failed at connect time (#320). The brackets are delimiters, not part
    // of the address, so they come off here and go back on only where a `host:port` string is built.
    //
    // A bracketed literal has no port after the last `:` inside it, so `rsplit_once(':')` on the whole
    // authority is wrong for `[::1]`: the split would land inside the address. The bracket is closed
    // before the port, so it is the authority that decides.
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let Some((lit, after)) = rest.split_once(']') else {
            return Err(bad(format!("unclosed bracket in host: {}", authority)));
        };
        let port = match after.strip_prefix(':') {
            Some(p) => p
                .parse::<u16>()
                .map_err(|_| bad(format!("bad port in url: {}", p)))?,
            None if after.is_empty() => default_port,
            None => return Err(bad(format!("bad host in url: {}", authority))),
        };
        (lit.to_string(), port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (
                h.to_string(),
                p.parse::<u16>()
                    .map_err(|_| bad(format!("bad port in url: {}", p)))?,
            ),
            None => (authority.to_string(), default_port),
        }
    };
    if host.is_empty() {
        return Err(bad("empty host in url"));
    }
    Ok(HttpUrl {
        host,
        port,
        base_path,
        tls,
    })
}

pub fn is_http_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

/// Same as `request_with_token`, plus a certificate pin for a private server.
///
/// `pin` is the SHA-256 fingerprint a server printed when it started. Without
/// one, the certificate is verified against the public roots, which is the only
/// safe default for a host reached over the internet.
pub fn request_with_pin(
    method: &str,
    url: &str,
    body: Option<&[u8]>,
    token: Option<&str>,
    #[allow(unused_variables)] pin: Option<&str>,
) -> ZResult<(u16, Vec<u8>)> {
    let u = parse_http_url(url)?;
    let timeout = Duration::from_secs(120);
    let head = build_request_head(method, &u, body, token);

    // Both transports run the same request bytes and the same response parser;
    // only the socket differs.
    let mut raw: Vec<u8> = Vec::new();
    if u.tls {
        #[cfg(not(feature = "tls"))]
        return Err(bad(
            "this build has no TLS support: rebuild with --features tls, or use http:// on a trusted network",
        ));
        #[cfg(feature = "tls")]
        {
            let mut stream = crate::transport::tls::connect(&u.host, u.port, pin, timeout)?;
            stream.write_all(head.as_bytes())?;
            if let Some(b) = body {
                stream.write_all(b)?;
            }
            stream.flush()?;
            if let Err(e) = read_capped(&mut stream, &mut raw, MAX_RESPONSE) {
                // A server that closes without close_notify leaves a complete
                // response that rustls refuses to hand over quietly. If bytes
                // arrived and the document is whole, say so instead of failing.
                let complete = find_subslice(&raw, b"\r\n\r\n").is_some();
                if !(complete && is_eof_error(&e)) {
                    return Err(bad(format!("reading the response failed: {}", e)));
                }
            }
        }
    } else {
        let mut stream = TcpStream::connect((u.host.as_str(), u.port))
            .map_err(|e| bad(format!("cannot connect to {}:{}: {}", u.host, u.port, e)))?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        stream.write_all(head.as_bytes())?;
        if let Some(b) = body {
            stream.write_all(b)?;
        }
        stream.flush()?;
        read_capped(&mut stream, &mut raw, MAX_RESPONSE)?;
    }

    let split =
        find_subslice(&raw, b"\r\n\r\n").ok_or_else(|| bad("response has no end of headers"))?;
    let head_text =
        std::str::from_utf8(&raw[..split]).map_err(|_| bad("response head not UTF-8"))?;
    let status = head_text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| bad("response has no status code"))?;

    let payload = raw[split + 4..].to_vec();
    let payload = complete_body(head_text, payload)?;
    Ok((status, payload))
}
