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
    /// Where a streamed upload body was written, when the route takes one.
    ///
    /// `POST /v1/bundle/stream` used to fill `body`, which meant a 5 GB upload held 5 GB in memory
    /// before the first line was parsed. The reader writes it to a file instead and the handler reads
    /// that file; the field is `None` for every buffered route.
    pub body_file: Option<std::path::PathBuf>,
    /// Host header the client sent. Used to build an absolute git-lfs download href: git-lfs
    /// 3.4.1 rejects a path-only href with "missing protocol", so the server has to name itself.
    pub host: Option<String>,
    /// Raw `Authorization` header value, if the client sent one.
    pub authorization: Option<String>,
    /// Raw `Git-Protocol` header value. A v2 client sends `version=2` on every request,
    /// and that header is the only way to tell a v2 body from a v0 one before parsing it.
    pub git_protocol: Option<String>,
    /// `Expect-Head`, when the caller sent one: the branch head its push was prepared against.
    ///
    /// Read as a field rather than from a header table because it is the only header a route acts
    /// on as data, and because the push route needs it before it touches the body at all.
    pub expect_head: Option<String>,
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

/// A closure that writes a response body to a stream without buffering it whole.
pub type StreamBody = Box<dyn Fn(&mut dyn std::io::Write) -> std::io::Result<()> + Send + Sync>;

pub struct Response {
    pub status: u16,
    pub reason: &'static str,
    pub content_type: &'static str,
    pub body: Vec<u8>,
    /// If true, use chunked transfer encoding instead of Content-Length
    pub chunked: bool,
    /// Optional streaming body writer for chunked responses
    pub stream_body: Option<StreamBody>,
}

impl Default for Response {
    fn default() -> Self {
        Response {
            status: 200,
            reason: "OK",
            content_type: "text/plain; charset=utf-8",
            body: Vec::new(),
            chunked: false,
            stream_body: None,
        }
    }
}

impl Response {
    pub fn ok_text(s: impl Into<String>) -> Response {
        Response {
            status: 200,
            reason: "OK",
            content_type: "text/plain; charset=utf-8",
            body: s.into().into_bytes(),
            chunked: false,
            stream_body: None,
        }
    }

    pub fn ok_json(v: crate::support::json::Json) -> Response {
        Response {
            status: 200,
            reason: "OK",
            content_type: "application/json; charset=utf-8",
            body: v.render().into_bytes(),
            chunked: false,
            stream_body: None,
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
            chunked: false,
            stream_body: None,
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
            chunked: false,
            stream_body: None,
        }
    }

    pub fn ok_binary(b: Vec<u8>) -> Response {
        Response {
            status: 200,
            reason: "OK",
            content_type: "application/octet-stream",
            body: b,
            chunked: false,
            stream_body: None,
        }
    }

    /// Create a streaming binary response using chunked transfer encoding
    pub fn ok_binary_streaming<F>(stream_fn: F) -> Response
    where
        F: Fn(&mut dyn std::io::Write) -> std::io::Result<()> + Send + Sync + 'static,
    {
        Response {
            status: 200,
            reason: "OK",
            content_type: "application/octet-stream",
            body: Vec::new(),
            chunked: true,
            stream_body: Some(Box::new(stream_fn)),
        }
    }

    pub fn error(status: u16, reason: &'static str, msg: impl Into<String>) -> Response {
        Response {
            status,
            reason,
            content_type: "text/plain; charset=utf-8",
            body: msg.into().into_bytes(),
            chunked: false,
            stream_body: None,
        }
    }

    pub(super) fn to_bytes(&self) -> Vec<u8> {
        if self.chunked {
            // For chunked responses, we only write the headers
            // The body will be streamed separately
            let mut head = format!(
                "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n",
                self.status,
                self.reason,
                self.content_type
            );
            if self.status == 401 {
                head.push_str("WWW-Authenticate: Basic realm=\"gesta\"\r\n");
            }
            if self.status == 503 || self.status == 429 {
                head.push_str("Retry-After: 1\r\n");
            }
            head.push_str("Cache-Control: no-store\r\n\r\n");
            head.into_bytes()
        } else {
            let mut head = format!(
                "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                self.status,
                self.reason,
                self.content_type,
                self.body.len()
            );
            if self.status == 401 {
                head.push_str("WWW-Authenticate: Basic realm=\"gesta\"\r\n");
            }
            // 503 means the request may be retried as it is. Saying so in a header is what lets a
            // client back off without parsing the body, and the readiness route already answered
            // 503 without it, which left every 503 ambiguous between "wait" and "give up".
            if self.status == 503 || self.status == 429 {
                head.push_str("Retry-After: 1\r\n");
            }
            head.push_str("Cache-Control: no-store\r\n\r\n");
            let mut out = head.into_bytes();
            out.extend_from_slice(&self.body);
            out
        }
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
        // A caller who wrote an ssh url asked for a transport this command does not speak. The old
        // message answered "expected a scheme" for `ssh://git@host/x/y.git`, which is wrong twice: it
        // has a scheme, and it sends a reader looking for a typo instead of at the alternative.
        return Err(bad(format!(
            "{} is an ssh remote, and this command speaks http. `forge pull` and `forge push` accept \
             ssh; use one of those for an ssh remote, or an https url and a token here",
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
    pin: Option<&str>,
) -> ZResult<(u16, Vec<u8>)> {
    request_with_pin_headers(method, url, body, token, pin, &[])
}

/// `request_with_pin` with headers the caller needs on the request itself.
///
/// A push sends `Expect-Head` here, so the server can compare it against the branch before it
/// reads the bundle. Putting it in the URL would make it a query parameter the router has to
/// know about; a header is what it is.
pub fn request_with_pin_headers(
    method: &str,
    url: &str,
    body: Option<&[u8]>,
    token: Option<&str>,
    #[allow(unused_variables)] pin: Option<&str>,
    extra: &[(&str, &str)],
) -> ZResult<(u16, Vec<u8>)> {
    let u = parse_http_url(url)?;
    let timeout = Duration::from_secs(120);
    let head = build_request_head(method, &u, body, token, extra);

    let mut attempt = 0u32;
    loop {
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

        let split = find_subslice(&raw, b"\r\n\r\n")
            .ok_or_else(|| bad("response has no end of headers"))?;
        let head_text =
            std::str::from_utf8(&raw[..split]).map_err(|_| bad("response head not UTF-8"))?;
        let status = head_text
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or_else(|| bad("response has no status code"))?;

        // 503 is the store saying "not now" with a `Retry-After`; nothing was applied, so the same
        // request can be sent again. Without this the caller had to retry by hand, which is the
        // difference between a contended push landing and a contended push failing.
        if status == 503 && attempt < BUSY_RETRIES {
            attempt += 1;
            let wait = head_text
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("retry-after")
                        .then(|| v.trim().parse::<u64>().ok())
                        .flatten()
                })
                .unwrap_or(1)
                .min(BUSY_RETRY_CAP_SECS);
            std::thread::sleep(Duration::from_secs(wait));
            continue;
        }

        let payload = raw[split + 4..].to_vec();
        let payload = complete_body(head_text, payload)?;
        return Ok((status, payload));
    }
}

/// A 503 means the store held a write lock past `busy_timeout`; the request was refused before
/// anything changed, so it is safe to send again. Bounded so a busy store delays a caller by
/// seconds, not forever. See `docs/limits.md`.
const BUSY_RETRIES: u32 = 3;
const BUSY_RETRY_CAP_SECS: u64 = 10;

/// Writer for HTTP chunked transfer encoding
pub struct ChunkedWriter<W: std::io::Write> {
    inner: W,
}

impl<W: std::io::Write> ChunkedWriter<W> {
    pub fn new(inner: W) -> Self {
        ChunkedWriter { inner }
    }

    pub fn finish(&mut self) -> std::io::Result<()> {
        // Write final chunk (0 length)
        self.inner.write_all(b"0\r\n\r\n")?;
        self.inner.flush()
    }
}

impl<W: std::io::Write> std::io::Write for ChunkedWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let size_hex = format!("{:x}\r\n", buf.len());
        self.inner.write_all(size_hex.as_bytes())?;
        self.inner.write_all(buf)?;
        self.inner.write_all(b"\r\n")?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Reader for HTTP chunked transfer encoding on incoming request bodies.
/// Parses `chunk-size\r\n chunk-data \r\n ... 0\r\n0\r\n\r\n` trailer
pub struct ChunkedReader<R: std::io::Read> {
    inner: R,
    remaining_in_chunk: usize,
    chunk_buffer: Vec<u8>,
    chunk_buffer_pos: usize,
    done: bool,
}

impl<R: std::io::Read> ChunkedReader<R> {
    pub fn new(inner: R) -> Self {
        ChunkedReader {
            inner,
            remaining_in_chunk: 0,
            chunk_buffer: Vec::new(),
            chunk_buffer_pos: 0,
            done: false,
        }
    }

    /// Read exactly one chunk's worth of data, returning the body bytes
    /// without the chunk-size header or trailing CRLF. Returns Ok(None) when
    /// the terminating 0-length chunk is reached.
    /// Read the next chunk of the body, or `None` at the terminating zero chunk.
    ///
    /// The chunk size line and the chunk data are two different reads. The first version parsed the
    /// size and then asked for another size line, so the data was parsed as a size: a body larger
    /// than one chunk either stopped early or hung. The state is `remaining_in_chunk` here, and the
    /// data is read straight from the inner stream.
    pub fn read_chunk(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        if self.done {
            return Ok(None);
        }
        if self.remaining_in_chunk == 0 && !self.next_chunk_size()? {
            return Ok(None);
        }
        let want = self.remaining_in_chunk.min(64 * 1024);
        let mut out = vec![0u8; want];
        let mut filled = 0;
        while filled < want {
            let n = self.inner.read(&mut out[filled..])?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "chunked body ended inside a chunk",
                ));
            }
            filled += n;
        }
        self.remaining_in_chunk -= filled;
        if self.remaining_in_chunk == 0 {
            self.skip_crlf()?;
        }
        Ok(Some(out))
    }

    /// Read the size line of the next chunk. `false` means the terminating zero chunk arrived.
    fn next_chunk_size(&mut self) -> std::io::Result<bool> {
        self.chunk_buffer.clear();
        self.chunk_buffer_pos = 0;
        if self.read_line()? == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "chunked body ended before its terminating chunk",
            ));
        }
        let line = String::from_utf8_lossy(&self.chunk_buffer);
        let size_str = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_str, 16).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("chunk size {:?} is not hexadecimal", size_str),
            )
        })?;
        if size == 0 {
            self.done = true;
            self.read_trailers()?;
            return Ok(false);
        }
        self.remaining_in_chunk = size;
        Ok(true)
    }

    fn read_line(&mut self) -> std::io::Result<usize> {
        let mut byte = [0u8; 1];
        let mut read = 0usize;
        loop {
            let n = self.inner.read(&mut byte)?;
            if n == 0 {
                return Ok(read);
            }
            read += 1;
            self.chunk_buffer.push(byte[0]);
            if byte[0] == b'\n' {
                return Ok(read);
            }
        }
    }

    fn skip_crlf(&mut self) -> std::io::Result<()> {
        let mut byte = [0u8; 1];
        // Skip up to 2 bytes (CRLF)
        let mut skipped = 0;
        while skipped < 2 {
            let n = self.inner.read(&mut byte)?;
            if n == 0 {
                break;
            }
            skipped += 1;
        }
        Ok(())
    }

    fn read_trailers(&mut self) -> std::io::Result<()> {
        // Read trailers until empty line
        loop {
            self.chunk_buffer.clear();
            if self.read_line()? == 0 {
                break;
            }
            if self.chunk_buffer == b"\r\n" || self.chunk_buffer == b"\n" {
                break;
            }
        }
        Ok(())
    }

    /// Read all remaining body data into a Vec
    pub fn read_all(&mut self) -> std::io::Result<Vec<u8>> {
        let mut out = Vec::new();
        while let Some(chunk) = self.read_chunk()? {
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }
}

impl<R: std::io::Read> std::io::Read for ChunkedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        if self.remaining_in_chunk == 0 && !self.next_chunk_size()? {
            return Ok(0);
        }
        let want = self.remaining_in_chunk.min(buf.len());
        let n = self.inner.read(&mut buf[..want])?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "chunked body ended inside a chunk",
            ));
        }
        self.remaining_in_chunk -= n;
        if self.remaining_in_chunk == 0 {
            self.skip_crlf()?;
        }
        Ok(n)
    }
}
