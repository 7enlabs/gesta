use super::*;

/// The server is the only place that knows the authenticated identity, so the
/// audit trail has to be written here rather than on the client.
pub fn log_access(root: &Path, who: &str, action: &str, branch: &str, detail: &str) {
    use std::io::Write;
    let path = crate::repo_dir(root).join("access.log");
    let line = format!(
        "{}\t{}\t{}\t{}\t{}\n",
        crate::support::clock::format_rfc3339(crate::support::clock::unix_now()),
        who,
        action,
        branch,
        detail
    );
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = f.write_all(line.as_bytes());
    }
}

/// URL a client should hit for a given repository base and branch.
pub fn bundle_url(base: &str, branch: &str, have: &[String]) -> String {
    bundle_url_depth(base, branch, have, None)
}

/// The bundle URL, optionally asking the server to cut the history to `depth` changesets.
pub fn bundle_url_depth(base: &str, branch: &str, have: &[String], depth: Option<usize>) -> String {
    bundle_url_with(base, branch, have, depth, false, &[])
}

/// The streaming bundle URL, for a caller that writes the answer to a file.
///
/// `clone`, `pull` and `fetch` use it because the buffered route builds the whole bundle in memory
/// on both sides. `delta_pull` keeps the buffered route: it asks for a range by name and reads the
/// answer as one value.
pub fn bundle_stream_url(base: &str, branch: &str, have: &[String]) -> String {
    bundle_stream_url_depth(base, branch, have, None)
}

pub fn bundle_stream_url_depth(
    base: &str,
    branch: &str,
    have: &[String],
    depth: Option<usize>,
) -> String {
    bundle_url_with(base, branch, have, depth, true, &[])
}

/// Streaming bundle URL restricted to comma-joined sparse patterns.
///
/// Patterns are part of the cache key server-side; the bundle omits every path outside them.
pub fn bundle_stream_url_sparse(
    base: &str,
    branch: &str,
    have: &[String],
    depth: Option<usize>,
    sparse: &[String],
) -> String {
    bundle_url_with(base, branch, have, depth, true, sparse)
}

fn bundle_url_with(
    base: &str,
    branch: &str,
    have: &[String],
    depth: Option<usize>,
    stream: bool,
    sparse: &[String],
) -> String {
    let endpoint = if stream {
        "/v1/bundle/stream"
    } else {
        "/v1/bundle"
    };
    let mut url = format!(
        "{}{}?branch={}",
        base.trim_end_matches('/'),
        endpoint,
        url_encode(branch)
    );
    // The `have` list is an optimisation: it lets the server leave out changesets this store already
    // holds. It travels in the query string, so its length is capped by the server's URI limit - and
    // a repository with a long history blows through that. Pulling jquery/jquery a second time built
    // a **116,915 character** URL from 6,874 ancestors and GitHub answered `414 URI Too Long`,
    // which the caller reported as "cannot fetch branch main". A second pull of a large repository
    // could therefore never succeed at all.
    //
    // Above the cap the list is dropped instead of shortened. A partial list is still a valid
    // optimisation - the server sends what was not named - but a truncated one at an arbitrary
    // boundary is harder to reason about than none, and the cost of none is bandwidth, not
    // correctness. 6,000 characters leaves room for the scheme, host, path and the other parameters
    // under every limit met in practice (GitHub and nginx both accept 8 KB).
    const MAX_HAVE_IN_URL: usize = 6000;
    if !have.is_empty() {
        let joined = have.join("%2C");
        if joined.len() <= MAX_HAVE_IN_URL {
            url.push_str("&have=");
            url.push_str(&joined);
        }
    }
    if let Some(d) = depth {
        url.push_str(&format!("&depth={}", d));
    }
    if !sparse.is_empty() {
        // Commas separate patterns in this one query value, and the server URL-decodes the value
        // before splitting it. A pattern with a comma cannot be expressed; spaces and percent signs
        // decode back to the path text.
        let joined: Vec<String> = sparse.iter().map(|p| url_encode(p)).collect();
        url.push_str("&path=");
        url.push_str(&joined.join(","));
    }
    url
}

/// Perform one request with caller supplied headers, over TLS or plain.
///
/// S3 needs its own Authorization and x-amz-* headers, which the bearer token form
/// cannot express. The request line, framing and response parsing are the same, so
/// this shares them instead of growing a second HTTP implementation.
pub fn request_with_headers(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
) -> ZResult<(u16, Vec<u8>)> {
    let u = parse_http_url(url)?;
    let timeout = Duration::from_secs(300);
    let mut head = format!(
        "{} {} HTTP/1.1\r\nConnection: close\r\n",
        method,
        if u.base_path.is_empty() {
            "/".to_string()
        } else {
            u.base_path.clone()
        }
    );
    // HTTP/1.1 requires Host, and a forge behind nginx answers 400 without one. The existing callers
    // that sign a request (S3) pass their own Host, so this only adds it when the caller did not, and a
    // signature stays correct.
    let caller_sets_host = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host"));
    // A caller that signs Content-Length has to send the same value, so it is
    // passed in and not added again here. Two of them make nginx answer 400 with
    // no hint that framing was the problem.
    let caller_sets_length = headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("content-length"));
    if !caller_sets_host {
        // Bracket an IPv6 literal: `::1:8080` is a malformed authority and a strict server answers
        // 400 (#438).
        head.push_str(&format!("Host: {}\r\n", super::host_header(&u)));
    }
    for (k, v) in headers {
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    if let Some(b) = body {
        if !caller_sets_length {
            head.push_str(&format!("Content-Length: {}\r\n", b.len()));
        }
    }
    head.push_str("\r\n");

    let mut raw: Vec<u8> = Vec::new();
    if u.tls {
        #[cfg(not(feature = "tls"))]
        return Err(bad(
            "this build has no TLS support: rebuild with --features tls".to_string(),
        ));
        #[cfg(feature = "tls")]
        {
            let mut stream = crate::transport::tls::connect(&u.host, u.port, None, timeout)?;
            stream.write_all(head.as_bytes())?;
            if let Some(b) = body {
                stream.write_all(b)?;
            }
            stream.flush()?;
            if let Err(e) = read_capped(&mut stream, &mut raw, MAX_RESPONSE) {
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
        read_capped(&mut stream, &mut raw, MAX_RESPONSE)
            .map_err(|e| bad(format!("reading the response failed: {}", e)))?;
    }
    let (status, body) = parse_response(&raw)?;
    // Follow a redirect by hand, once per hop, up to three.
    //
    // There is no library under this client: it writes the request to a `TcpStream` and parses the
    // bytes itself, so nothing follows a `Location` for it. A Git host redirects the bare repository
    // URL to the `.git` one - `< host >/owner/repo/info/refs?service=git-upload-pack` answers 301 with
    // an empty body - and taking that empty body as the answer reported "the server has no branch
    // master. It has: nothing" for a repository that has one.
    //
    // Three is enough for the redirects a forge issues and short enough that a loop cannot hang the
    // client. Only `GET` is followed: resending a `POST` that carried a body to a new host would be a
    // different request, and a forge does not redirect one.
    fn redirect_target(head_text: &str) -> Option<String> {
        header_value(head_text, "location")
    }
    if matches!(status, 301 | 302 | 303 | 307 | 308) && method.eq_ignore_ascii_case("GET") {
        let mut current = url.to_string();
        for _ in 0..3 {
            let u = parse_http_url(&current)?;
            let mut hop = format!(
                "GET {} HTTP/1.1\r\nConnection: close\r\n",
                if u.base_path.is_empty() {
                    "/".to_string()
                } else {
                    u.base_path.clone()
                }
            );
            hop.push_str(&format!("Host: {}\r\n", super::host_header(&u)));
            for (k, v) in headers {
                if k.eq_ignore_ascii_case("host") {
                    continue;
                }
                hop.push_str(&format!("{}: {}\r\n", k, v));
            }
            hop.push_str("\r\n");
            let mut hraw: Vec<u8> = Vec::new();
            if u.tls {
                #[cfg(not(feature = "tls"))]
                {
                    return Err(bad(
                        "this build has no TLS support: rebuild with --features tls".to_string(),
                    ));
                }
                #[cfg(feature = "tls")]
                {
                    let mut stream =
                        crate::transport::tls::connect(&u.host, u.port, None, timeout)?;
                    stream.write_all(hop.as_bytes())?;
                    stream.flush()?;
                    if let Err(e) = read_capped(&mut stream, &mut hraw, MAX_RESPONSE) {
                        let complete = find_subslice(&hraw, b"\r\n\r\n").is_some();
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
                stream.write_all(hop.as_bytes())?;
                stream.flush()?;
                read_capped(&mut stream, &mut hraw, MAX_RESPONSE)
                    .map_err(|e| bad(format!("reading the response failed: {}", e)))?;
            }
            let (hstatus, hbody) = parse_response(&hraw)?;
            if matches!(hstatus, 301 | 302 | 303 | 307 | 308) {
                let split = find_subslice(&hraw, b"\r\n\r\n")
                    .ok_or_else(|| bad("a redirect had no header terminator".to_string()))?;
                let head_text = String::from_utf8_lossy(&hraw[..split]).to_string();
                let next = redirect_target(&head_text).ok_or_else(|| {
                    bad(format!(
                        "a redirect carried no Location: {}",
                        head_text.trim()
                    ))
                })?;
                current = if next.starts_with("http://") || next.starts_with("https://") {
                    next
                } else {
                    // Relative to the host we just talked to.
                    let scheme = if u.tls { "https" } else { "http" };
                    let hop_host = if (u.tls && u.port == 443) || (!u.tls && u.port == 80) {
                        u.host.clone()
                    } else {
                        format!("{}:{}", u.host, u.port)
                    };
                    format!("{}://{}{}", scheme, hop_host, next)
                };
                continue;
            }
            return Ok((hstatus, hbody));
        }
        return Err(bad(format!(
            "{} redirected more than three times without answering",
            url
        )));
    }
    Ok((status, body))
}

/// A request with HTTP Basic credentials and an explicit content type, which is the shape a forge
/// expects: git's smart HTTP protocols answer with their own media types and reject a request that
/// asks for `*/*` with a plain-text error that looks like a repository problem.
///
/// `user:password` is base64 encoded here rather than by the caller, because every forge documents the
/// header differently and every one of them means the same wire format.
pub fn request_with_auth(
    method: &str,
    url: &str,
    body: Option<&[u8]>,
    basic: Option<&str>,
    accept: Option<&str>,
) -> ZResult<(u16, Vec<u8>)> {
    let mut headers: Vec<(String, String)> = Vec::new();
    if let Some(a) = accept {
        headers.push(("Accept".to_string(), a.to_string()));
        if body.is_some() {
            headers.push((
                "Content-Type".to_string(),
                a.replace("advertisement", "request"),
            ));
        }
    }
    if let Some(userpass) = basic {
        headers.push((
            "Authorization".to_string(),
            format!("Basic {}", base64_encode(userpass.as_bytes())),
        ));
    }
    request_with_headers(method, url, &headers, body)
}

/// Read HTTP response headers from `stream` until the `\r\n\r\n` terminator.
/// Bounded at 64 KiB - headers should be small; anything larger is malformed.
fn read_http_headers(stream: &mut dyn std::io::Read) -> ZResult<Vec<u8>> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte)?;
        if n == 0 {
            return Err(bad("connection closed before response headers".to_string()));
        }
        buf.push(byte[0]);
        if buf.len() >= 4 && &buf[buf.len() - 4..] == b"\r\n\r\n" {
            return Ok(buf);
        }
        if buf.len() > 64 * 1024 {
            return Err(bad("response headers too large".to_string()));
        }
    }
}

/// Object-safe alias for `Read + Write` so both `TcpStream` and TLS streams
/// can be held in one `Box<dyn ReadWrite>`.
trait ReadWrite: std::io::Read + std::io::Write {}
impl<T: std::io::Read + std::io::Write> ReadWrite for T {}

/// Download a bundle via streaming (`Transfer-Encoding: chunked`) directly to a file,
/// without holding the whole body in memory. No `MAX_BODY` cap applies to the streamed body.
/// The server must answer `GET <url>` with `Transfer-Encoding: chunked` (e.g. `/v1/bundle/stream`).
/// Download a streaming bundle, resuming from the bytes already on disk when a transfer dies.
///
/// The server regenerates the bundle and skips the offset, so a retry pays for the missing bytes
/// rather than the whole repository. `out_path` is the partial file: callers remove it before a
/// fresh command, and a retry inside this function appends to it.
pub fn download_bundle_to_file(
    url: &str,
    token: Option<&str>,
    pin: Option<&str>,
    out_path: &std::path::Path,
) -> ZResult<()> {
    const PART: u64 = 8 * 1024 * 1024;
    let mut offset = std::fs::metadata(out_path).map(|m| m.len()).unwrap_or(0);
    loop {
        let part_start = offset;
        for attempt in 0..3 {
            let before = std::fs::metadata(out_path).map(|m| m.len()).unwrap_or(0);
            match download_bundle_attempt(url, token, pin, out_path, offset, offset > 0, PART) {
                Ok(()) => {
                    let now = std::fs::metadata(out_path).map(|m| m.len()).unwrap_or(0);
                    if now == before {
                        return Ok(());
                    }
                    offset = now;
                    break;
                }
                Err(e) => {
                    let now = std::fs::metadata(out_path).map(|m| m.len()).unwrap_or(0);
                    if now > before {
                        offset = now;
                        continue;
                    }
                    if attempt + 1 == 3 {
                        return Err(bad(format!(
                            "download failed after {} byte(s), no resumable progress: {}",
                            now, e
                        )));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
            }
        }
        if offset == part_start {
            return Err(bad("download made no progress".to_string()));
        }
        if offset - part_start < PART {
            return Ok(());
        }
    }
}

fn download_bundle_attempt(
    url: &str,
    token: Option<&str>,
    pin: Option<&str>,
    out_path: &std::path::Path,
    offset: u64,
    append: bool,
    limit: u64,
) -> ZResult<()> {
    use std::io::{Read, Write};

    let mut url = if offset == 0 {
        url.to_string()
    } else if url.contains('?') {
        format!("{}&offset={}", url, offset)
    } else {
        format!("{}?offset={}", url, offset)
    };
    if url.contains('?') {
        url.push_str(&format!("&limit={}", limit));
    } else {
        url.push_str(&format!("?limit={}", limit));
    }
    let u = parse_http_url(&url)?;
    let timeout = Duration::from_secs(300);

    let mut head = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAccept: */*\r\n",
        if u.base_path.is_empty() {
            "/".to_string()
        } else {
            u.base_path.clone()
        },
        super::host_header(&u),
    );
    if let Some(tok) = token {
        head.push_str("Authorization: Bearer ");
        head.push_str(tok);
    }
    head.push_str("\r\n\r\n");

    let mut stream: Box<dyn ReadWrite> = if u.tls {
        #[cfg(feature = "tls")]
        {
            Box::new(crate::transport::tls::connect(
                &u.host, u.port, pin, timeout,
            )?)
        }
        #[cfg(not(feature = "tls"))]
        return Err(bad(
            "this build has no TLS support: rebuild with --features tls".to_string(),
        ));
    } else {
        let tcp = TcpStream::connect((u.host.as_str(), u.port))
            .map_err(|e| bad(format!("cannot connect to {}:{}: {}", u.host, u.port, e)))?;
        tcp.set_read_timeout(Some(timeout))?;
        tcp.set_write_timeout(Some(timeout))?;
        Box::new(tcp)
    };

    // Send request
    stream.write_all(head.as_bytes())?;
    stream.flush()?;

    // Read headers only (bounded; body is streamed separately)
    let header_buf = read_http_headers(&mut *stream)?;

    // Split headers from any body bytes that arrived with them
    let split = header_buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| bad("response has no end of headers".to_string()))?;

    let head_text = std::str::from_utf8(&header_buf[..split])
        .map_err(|_| bad("response head not UTF-8".to_string()))?;
    let body_start = &header_buf[split + 4..];

    // Parse status
    let status = head_text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| bad("response has no status code".to_string()))?;

    if status != 200 {
        return Err(bad(format!(
            "cannot fetch bundle ({}): {}",
            status,
            String::from_utf8_lossy(body_start).trim()
        )));
    }

    // Check for chunked transfer encoding
    let is_chunked = head_text.split("\r\n").any(|l| {
        let (k, v) = l.split_once(':').unwrap_or(("", ""));
        k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")
    });

    let mut out = if append {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(out_path)
    } else {
        std::fs::File::create(out_path)
    }
    .map_err(|e| bad(format!("cannot open bundle output: {e}")))?;

    if is_chunked {
        // Chain any body-start bytes with the remaining stream, wrap in ChunkedReader,
        // then copy straight to the output file - nothing is held whole in memory.
        let body_reader = std::io::Cursor::new(body_start.to_vec()).chain(stream);
        let mut chunked = ChunkedReader::new(body_reader);
        std::io::copy(&mut chunked, &mut out)
            .map_err(|e| bad(format!("failed to stream bundle body: {e}")))?;
        return Ok(());
    }

    // A Content-Length response is a plain body. Write the bytes that arrived with the
    // headers, then copy the rest up to the declared length (or to EOF when none is given).
    out.write_all(body_start)
        .map_err(|e| bad(format!("cannot write bundle body: {e}")))?;
    let declared = declared_length(head_text);
    let already = body_start.len();
    match declared {
        Some(total) if total > already => {
            let need = total - already;
            let mut limited = (&mut stream).take(need as u64);
            std::io::copy(&mut limited, &mut out)
                .map_err(|e| bad(format!("failed to stream bundle body: {e}")))?;
        }
        Some(_) => {}
        None => {
            std::io::copy(&mut stream, &mut out)
                .map_err(|e| bad(format!("failed to stream bundle body: {e}")))?;
        }
    }
    Ok(())
}

/// Standard base64, which is what a Basic header carries.
fn base64_encode(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Remove side-band framing from a response body if one arrived.
///
/// v0 git wraps part of an answer in `\x01`-prefixed pkt-lines. This client does not request side-band,
/// so a body without any is returned untouched; a body that has it is unwrapped rather than parsed as
/// if the frames were the content.
/// Undo HTTP/1.1 chunked transfer encoding.
///
/// GitHub answers `git-receive-pack` with `Transfer-Encoding: chunked`, and the report-status lines
/// are the payload of that encoding. A reader that takes the body as-is sees the hex length prefixes
/// as if they were pkt-line lengths: `51\r\n002b\u{1}...` parses as a 0x51 byte pkt instead of the
/// `002b` pkt inside it, so every report is unreadable and a successful push reports as unconfirmed.
///
/// A body that does not begin with a valid chunk length is returned unchanged, because not every
/// server chunks and the caller should not have to know which one it is talking to.
pub fn dechunk(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut chunks = 0usize;
    while i < raw.len() {
        let Some(nl) = raw[i..].windows(2).position(|w| w == b"\r\n") else {
            return if chunks > 0 { out } else { raw.to_vec() };
        };
        let header = match std::str::from_utf8(&raw[i..i + nl]) {
            Ok(h) => h,
            Err(_) => return if chunks > 0 { out } else { raw.to_vec() },
        };
        // The size may carry `;ext=...`; only the hex prefix matters.
        let size_hex = header.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_hex, 16) else {
            return if chunks > 0 { out } else { raw.to_vec() };
        };
        i += nl + 2;
        if size == 0 {
            return out;
        }
        if i + size > raw.len() {
            return if chunks > 0 { out } else { raw.to_vec() };
        }
        out.extend_from_slice(&raw[i..i + size]);
        chunks += 1;
        i += size;
        // Each chunk ends with CRLF, which is not part of the payload.
        if raw[i..].starts_with(b"\r\n") {
            i += 2;
        }
    }
    if chunks > 0 {
        out
    } else {
        raw.to_vec()
    }
}

pub fn strip_side_band(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut saw_frame = false;
    while i + 5 <= raw.len() {
        let Ok(hex) = std::str::from_utf8(&raw[i..i + 4]) else {
            return raw.to_vec();
        };
        let Ok(len) = usize::from_str_radix(hex, 16) else {
            return raw.to_vec();
        };
        if len < 5 || i + len > raw.len() {
            return raw.to_vec();
        }
        let band = raw[i + 4];
        // Band 1 is data, 2 is progress, 3 is an error. Anything else means this was not framing.
        if !(1..=3).contains(&band) {
            return raw.to_vec();
        }
        saw_frame = true;
        if band == 1 {
            out.extend_from_slice(&raw[i + 5..i + len]);
        }
        i += len;
    }
    if saw_frame {
        out
    } else {
        raw.to_vec()
    }
}

/// Split an HTTP response into its status code and body.
pub(super) fn parse_response(raw: &[u8]) -> ZResult<(u16, Vec<u8>)> {
    let split = find_subslice(raw, b"\r\n\r\n")
        .ok_or_else(|| bad("response has no header terminator".to_string()))?;
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| bad(format!("cannot read status from {}", head)))?;
    // The same completeness gate as `request_with_pin`. Two client paths with two different notions
    // of a complete response is how one of them ends up trusting a truncated body (#154).
    let body = complete_body(&head, raw[split + 4..].to_vec())?;
    Ok((status, body))
}

/// One header value from a response head, matched case-insensitively.
///
/// A redirect has to be followed by hand here: the client speaks HTTP over a `TcpStream` with
/// `Connection: close` and reads the response itself, so there is no library to follow one for it.
/// GitHub answers `GET https://github.com/owner/repo/info/refs?service=git-upload-pack` with a 301
/// to the `.git` path, and taking that body as the advertisement produced "the server has no branch
/// master. It has: nothing" for a repository that plainly has one.
pub(super) fn header_value(head_text: &str, name: &str) -> Option<String> {
    head_text.split("\r\n").find_map(|l| {
        let (k, v) = l.split_once(':')?;
        if k.trim().eq_ignore_ascii_case(name) {
            Some(v.trim().to_string())
        } else {
            None
        }
    })
}

/// The `Content-Length` a response head declares, if it declares one.
pub(super) fn declared_length(head_text: &str) -> Option<usize> {
    head_text.split("\r\n").find_map(|l| {
        let (k, v) = l.split_once(':')?;
        if k.eq_ignore_ascii_case("content-length") {
            v.trim().parse::<usize>().ok()
        } else {
            None
        }
    })
}

/// Take a response body that respects both the cap and the length the server claimed.
///
/// The cap is checked against the declared length *before* the bytes are read, so a server that
/// claims a terabyte is refused without the client having to absorb it. A body that arrives shorter
/// than its declared length is an error too: a truncated pack handed to a decoder as if whole is the
/// failure this exists to prevent, and the bytes alone cannot show the difference between a short
/// body and a complete small one (#154).
pub(crate) fn complete_body(head_text: &str, payload: Vec<u8>) -> ZResult<Vec<u8>> {
    // Chunked first, because a chunked response usually declares no length and the branch below
    // would hand the framed bytes on as if they were the body.
    //
    // This is the bug `forge pull https://github.com/owner/repo` hit: GitHub answers the ref
    // advertisement with `Transfer-Encoding: chunked` and no `Content-Length`, so 271,028 bytes of
    // pkt-lines arrived wrapped as `9022\r\n<data>\r\n...`. The reader took `9022` for a pkt-line
    // length, which is not hex, and stopped at the first byte - the pull then reported "the server
    // has no branch master. It has: nothing" for a repository with three branches. `dechunk` already
    // existed for `git-receive-pack`, where GitHub does the same; it was simply never called on this
    // path.
    if header_value(head_text, "transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        let body = dechunk(&payload);
        if let Some(want) = declared_length(head_text) {
            if body.len() < want {
                return Err(bad(format!(
                    "the response declared {} bytes but only {} survived dechunking",
                    want,
                    body.len()
                )));
            }
            return Ok(body);
        }
        return Ok(body);
    }
    let Some(want) = declared_length(head_text) else {
        // No claim, nothing to verify against. A `Connection: close` response without a length is
        // the end of the stream by definition.
        return Ok(payload);
    };
    if want > MAX_BODY {
        // Same wording as `proto::read_capped`, because the reader gets whichever path their
        // server's framing reaches, and two different sentences for one limit is how a message
        // rots: this copy was still saying "exceeds the limit of 536870912" while the other two
        // had been fixed.
        return Err(bad(format!(
            "this response is larger than {:.0} MB (the server declared {:.0} MB), and every \
             response is held whole in memory, so a bigger one is refused rather than allowed to \
             exhaust the machine. `remote clone --depth N` asks for a bounded amount of history \
             and is the way in for a repository this large",
            MAX_BODY as f64 / (1024.0 * 1024.0),
            want as f64 / (1024.0 * 1024.0)
        )));
    }
    if payload.len() < want {
        return Err(bad(format!(
            "the response declared {} bytes but only {} arrived",
            want,
            payload.len()
        )));
    }
    Ok(payload[..want].to_vec())
}
/// Fetch bounded object batches in one request per batch from `/v1/objects`.
///
/// Each response item is verified against the requested content address before it is returned;
/// the server's JSON and base64 are untrusted input. Missing/duplicate/unrequested IDs fail closed.
pub fn fetch_objects_batch(
    base: &str,
    ids: &[String],
    token: Option<&str>,
) -> ZResult<Vec<(String, Vec<u8>)>> {
    use crate::support::json::{self, Json};
    if ids.is_empty() || ids.len() > 128 {
        return Err(crate::bad(
            "an object batch must contain 1..=128 IDs".to_string(),
        ));
    }
    let mut unique = std::collections::HashSet::with_capacity(ids.len());
    for id in ids {
        if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(crate::bad(format!("invalid object ID in batch: {id}")));
        }
        if !unique.insert(id.to_ascii_lowercase()) {
            return Err(crate::bad(format!("duplicate object ID in batch: {id}")));
        }
    }
    let body = Json::obj(vec![(
        "ids",
        Json::arr(ids.iter().cloned().map(Json::str).collect()),
    )])
    .render()
    .into_bytes();
    let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
    if let Some(token) = token {
        headers.push(("Authorization".to_string(), format!("Bearer {token}")));
    }
    let url = format!("{}/v1/objects", base.trim_end_matches('/'));
    let (status, response) = request_with_headers("POST", &url, &headers, Some(&body))?;
    if status != 200 {
        let detail = String::from_utf8_lossy(&response).trim().to_string();
        let message = if status == 404 || status == 405 {
            format!("the remote has no batched object route (status {status}): {detail}")
        } else {
            format!("the remote answered {status} for an object batch: {detail}")
        };
        return Err(crate::bad(message));
    }
    let text = std::str::from_utf8(&response)
        .map_err(|_| crate::bad("the remote returned non-UTF-8 object batch JSON".to_string()))?;
    let doc = json::parse(text).map_err(|e| {
        crate::bad(format!(
            "the remote returned invalid object batch JSON: {e}"
        ))
    })?;
    let missing = match json::field(&doc, "missing") {
        Some(Json::Arr(values)) => values,
        _ => {
            return Err(crate::bad(
                "the remote object batch omitted `missing`".to_string(),
            ))
        }
    };
    if !missing.is_empty() {
        let names = missing
            .iter()
            .filter_map(json::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(crate::bad(format!("the remote has no object(s): {names}")));
    }
    let objects = match json::field(&doc, "objects") {
        Some(Json::Arr(values)) if values.len() == ids.len() => values,
        _ => {
            return Err(crate::bad(
                "the remote object batch returned the wrong number of objects".to_string(),
            ))
        }
    };
    let mut seen = std::collections::HashSet::with_capacity(ids.len());
    let mut out = Vec::with_capacity(ids.len());
    for object in objects {
        let id = json::field(object, "id")
            .and_then(json::as_str)
            .ok_or_else(|| crate::bad("an object batch entry has no string ID".to_string()))?;
        if !unique.contains(&id.to_ascii_lowercase()) || !seen.insert(id.to_ascii_lowercase()) {
            return Err(crate::bad(format!(
                "the remote returned an unrequested or duplicate object ID: {id}"
            )));
        }
        let encoded = json::field(object, "content")
            .and_then(json::as_str)
            .ok_or_else(|| crate::bad(format!("object {id} has no base64 content")))?;
        let bytes = crate::transport::remote::decode_base64_str(encoded)
            .ok_or_else(|| crate::bad(format!("object {id} has invalid base64 content")))?;
        let got = crate::store::hash_bytes(&bytes);
        if got != id {
            return Err(crate::bad(format!(
                "the remote sent object {id} with content hash {got}"
            )));
        }
        out.push((id.to_string(), bytes));
    }
    if seen.len() != ids.len() {
        return Err(crate::bad(
            "the remote object batch did not return every requested ID".to_string(),
        ));
    }
    Ok(out)
}

/// Fetch one object by id from a remote that serves `/v1/object`.
///
/// The alternative is a bundle: a repository with a 1 GB of binaries hands over 2 GB for a reader
/// that wanted one file (the clone bench measures it). Objects are content addressed and
/// immutable, so one of them is a safe thing to ask for on its own and a safe thing to cache forever.
pub fn fetch_object(base: &str, id: &str, token: Option<&str>) -> ZResult<Vec<u8>> {
    let url = format!("{}/v1/object?id={}", base.trim_end_matches('/'), id);
    let mut headers: Vec<(String, String)> = Vec::new();
    if let Some(t) = token {
        headers.push(("Authorization".to_string(), format!("Bearer {}", t)));
    }
    let (status, body) = request_with_headers("GET", &url, &headers, None)?;
    match status {
        200 => Ok(body),
        403 => Err(crate::bad(format!(
            "the remote refused this token for object {}",
            id
        ))),
        404 => Err(crate::bad(format!("the remote has no object {}", id))),
        other => Err(crate::bad(format!(
            "the remote answered {} for object {}",
            other, id
        ))),
    }
}

fn encode_query(s: &str) -> String {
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

/// List one revision's files from a remote that serves `/v1/tree`.
///
/// The answer is the same `(path, hash)` list `gesta ls --json` prints locally, so a reader can
/// fetch only the blobs it needs instead of the whole bundle.
pub fn fetch_tree(
    base: &str,
    rev: &str,
    path: Option<&str>,
    token: Option<&str>,
) -> ZResult<Vec<(String, String)>> {
    Ok(fetch_tree_sized(base, rev, path, token)?
        .into_iter()
        .map(|(p, h, _)| (p, h))
        .collect())
}

/// Like [`fetch_tree`], keeping each file's recorded size.
pub fn fetch_tree_sized(
    base: &str,
    rev: &str,
    path: Option<&str>,
    token: Option<&str>,
) -> ZResult<Vec<(String, String, u64)>> {
    let mut url = format!(
        "{}/v1/tree?rev={}",
        base.trim_end_matches('/'),
        encode_query(rev)
    );
    if let Some(p) = path {
        url.push_str("&path=");
        url.push_str(&encode_query(p));
    }
    let mut headers: Vec<(String, String)> = Vec::new();
    if let Some(t) = token {
        headers.push(("Authorization".to_string(), format!("Bearer {}", t)));
    }
    let (status, body) = request_with_headers("GET", &url, &headers, None)?;
    match status {
        200 => {}
        401 | 403 => {
            return Err(crate::bad(format!(
                "the remote refused this token for tree {}: {}",
                rev,
                String::from_utf8_lossy(&body).trim()
            )))
        }
        other => {
            return Err(crate::bad(format!(
                "the remote answered {} for tree {}: {}",
                other,
                rev,
                String::from_utf8_lossy(&body).trim()
            )))
        }
    }
    let text = std::str::from_utf8(&body)
        .map_err(|_| crate::bad("the remote sent a tree list that is not UTF-8".to_string()))?;
    let doc = crate::support::json::parse(text)
        .map_err(|e| crate::bad(format!("the remote sent an unreadable tree list: {}", e)))?;
    let files = match crate::support::json::field(&doc, "files") {
        Some(crate::support::json::Json::Arr(items)) => items,
        _ => {
            return Err(crate::bad(
                "the remote's tree list has no files array".to_string(),
            ))
        }
    };
    let mut out = Vec::with_capacity(files.len());
    for item in files {
        let path = crate::support::json::field(item, "path")
            .and_then(crate::support::json::as_str)
            .ok_or_else(|| crate::bad("a tree entry has no path".to_string()))?;
        let hash = crate::support::json::field(item, "hash")
            .and_then(crate::support::json::as_str)
            .ok_or_else(|| crate::bad("a tree entry has no hash".to_string()))?;
        let size = crate::support::json::field(item, "size")
            .and_then(crate::support::json::as_i64)
            .unwrap_or(0)
            .max(0) as u64;
        out.push((path.to_string(), hash.to_string(), size));
    }
    Ok(out)
}
