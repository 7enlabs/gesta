//! Git LFS pure SSH transfer protocol.
//!
//! `git-lfs` speaks pkt-line over `ssh <host> git-lfs-transfer <path> upload|download`. This module
//! implements protocol version 1 for objects. Locking is not advertised, so clients never ask for it.

use std::io::{Read, Write};
use std::path::Path;

use crate::ZResult;

/// Largest pkt-line payload: the 4-byte length header caps a line at 65520 bytes.
const MAX_DATA: usize = 65516;
/// A single LFS object still has to fit in memory for the store API, same ceiling as HTTP uploads.
const MAX_OBJECT: usize = 512 * 1024 * 1024;

enum Frame {
    Data(Vec<u8>),
    Delim,
    Flush,
}

fn read_frame<R: Read>(input: &mut R) -> std::io::Result<Option<Frame>> {
    let mut head = [0u8; 4];
    match input.read_exact(&mut head) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = std::str::from_utf8(&head)
        .ok()
        .and_then(|h| usize::from_str_radix(h, 16).ok())
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "bad pkt-line length")
        })?;
    match len {
        0 => Ok(Some(Frame::Flush)),
        1 => Ok(Some(Frame::Delim)),
        2 | 3 => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid pkt-line length",
        )),
        n => {
            let payload_len = n - 4;
            if payload_len > MAX_DATA {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "pkt-line too large",
                ));
            }
            let mut payload = vec![0u8; payload_len];
            input.read_exact(&mut payload)?;
            Ok(Some(Frame::Data(payload)))
        }
    }
}

fn send_pkt<W: Write>(out: &mut W, payload: &[u8]) -> std::io::Result<()> {
    out.write_all(&crate::transport::gitserver::pkt_line(payload))
}

fn send_flush<W: Write>(out: &mut W) -> std::io::Result<()> {
    out.write_all(b"0000")
}

fn send_delim<W: Write>(out: &mut W) -> std::io::Result<()> {
    out.write_all(b"0001")
}

/// Read data lines until `expect_delim` (delimiter) or flush, whichever the command grammar uses.
fn read_lines<R: Read>(input: &mut R, expect_delim: bool) -> std::io::Result<Vec<String>> {
    let mut lines = Vec::new();
    loop {
        match read_frame(input)? {
            Some(Frame::Data(raw)) => {
                let s = String::from_utf8_lossy(&raw);
                lines.push(s.trim_end_matches(['\r', '\n']).to_string());
            }
            Some(Frame::Delim) if expect_delim => return Ok(lines),
            Some(Frame::Flush) if !expect_delim => return Ok(lines),
            Some(Frame::Delim) | Some(Frame::Flush) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "unexpected end of section",
                ))
            }
            None => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "connection closed mid-request",
                ))
            }
        }
    }
}

fn status_data<W: Write>(
    out: &mut W,
    code: u16,
    args: &[String],
    data: &[u8],
    message: Option<&str>,
) -> std::io::Result<()> {
    send_pkt(out, format!("status {code}\n").as_bytes())?;
    for arg in args {
        send_pkt(out, arg.as_bytes())?;
    }
    send_delim(out)?;
    if let Some(msg) = message {
        send_pkt(out, format!("{msg}\n").as_bytes())?;
    }
    for chunk in data.chunks(MAX_DATA) {
        send_pkt(out, chunk)?;
    }
    send_flush(out)
}

fn status_only<W: Write>(out: &mut W, code: u16, args: &[String]) -> std::io::Result<()> {
    send_pkt(out, format!("status {code}\n").as_bytes())?;
    for arg in args {
        send_pkt(out, arg.as_bytes())?;
    }
    send_flush(out)
}

fn status_error<W: Write>(out: &mut W, code: u16, message: &str) -> std::io::Result<()> {
    send_pkt(out, format!("status {code}\n").as_bytes())?;
    send_delim(out)?;
    send_pkt(out, format!("{message}\n").as_bytes())?;
    send_flush(out)
}

fn arg_value(args: &[String], key: &str) -> Option<String> {
    args.iter().find_map(|a| {
        // Batch arguments use `key=value`; the `size` argument in transfer commands is spelled
        // `size <n>` with a space. Accept both so one request parser covers the whole protocol.
        let (k, v) = a.split_once('=').or_else(|| a.split_once(' '))?;
        (k == key).then(|| v.trim().to_string())
    })
}

fn valid_oid(oid: &str) -> bool {
    oid.len() == 64 && oid.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Run one LFS SSH connection. `operation` is `upload` or `download`.
pub fn run<R: Read, W: Write>(
    root: &Path,
    operation: &str,
    input: &mut R,
    out: &mut W,
) -> ZResult<()> {
    if operation != "upload" && operation != "download" {
        return Err(format!("unsupported git-lfs-transfer operation: {operation}").into());
    }
    let conn = crate::store::open_db(root)?;

    // Server capability advertisement, then the client states the one version it wants.
    send_pkt(out, b"version=1\n")?;
    send_flush(out)?;
    out.flush()?;

    let first = match read_frame(input)? {
        Some(Frame::Data(raw)) => String::from_utf8_lossy(&raw).trim().to_string(),
        _ => return Err("expected a version request".into()),
    };
    // Consume the flush terminating the version request before answering.
    match read_frame(input)? {
        Some(Frame::Flush) => {}
        _ => return Err("version request did not end with a flush".into()),
    }
    if first != "version 1" {
        status_error(out, 400, "only protocol version 1 is supported")?;
        out.flush()?;
        return Err(format!("unsupported protocol request: {first}").into());
    }
    status_data(out, 200, &[], &[], None)?;
    out.flush()?;

    loop {
        let line = match read_frame(input)? {
            Some(Frame::Data(raw)) => String::from_utf8_lossy(&raw).trim().to_string(),
            Some(Frame::Flush) => continue,
            Some(Frame::Delim) => {
                return Err("unexpected delimiter between commands".into());
            }
            None => return Ok(()),
        };
        if line == "quit" {
            let _ = read_lines(input, false)?;
            status_only(out, 200, &[])?;
            out.flush()?;
            return Ok(());
        }
        if line == "batch" {
            let _args = read_lines(input, true)?;
            let oid_lines = read_lines(input, false)?;
            send_pkt(out, b"status 200\n")?;
            if operation == "upload" {
                send_pkt(out, b"transfer=ssh\n")?;
            }
            send_delim(out)?;
            for oid_line in oid_lines {
                let mut it = oid_line.split_whitespace();
                let (Some(oid), Some(size)) = (it.next(), it.next()) else {
                    continue;
                };
                if !valid_oid(oid) {
                    continue;
                }
                let size: u64 = size.parse().unwrap_or(0);
                let present = crate::store::object_size(&conn, oid).is_some();
                let action = match (operation, present) {
                    ("upload", false) => "upload",
                    ("download", true) => "download",
                    _ => "noop",
                };
                send_pkt(out, format!("{oid} {size} {action}\n").as_bytes())?;
            }
            send_flush(out)?;
            out.flush()?;
            continue;
        }
        if let Some(oid) = line.strip_prefix("get-object ") {
            let oid = oid.trim();
            let _args = read_lines(input, false)?;
            if operation != "download" || !valid_oid(oid) {
                status_error(out, 400, "invalid get-object request")?;
            } else {
                match crate::store::get_object_bytes(&conn, oid) {
                    Ok(bytes) => {
                        let size = format!("size {}\n", bytes.len());
                        status_data(out, 200, &[size], &bytes, None)?;
                    }
                    Err(_) => status_error(out, 404, &format!("no object {oid}"))?,
                }
            }
            out.flush()?;
            continue;
        }
        if let Some(oid) = line.strip_prefix("put-object ") {
            let oid = oid.trim();
            let args = read_lines(input, true)?;
            let mut bytes = Vec::new();
            loop {
                match read_frame(input)? {
                    Some(Frame::Data(raw)) => {
                        if bytes.len().saturating_add(raw.len()) > MAX_OBJECT {
                            return Err("LFS object exceeds the server limit".into());
                        }
                        bytes.extend_from_slice(&raw);
                    }
                    Some(Frame::Flush) => break,
                    Some(Frame::Delim) => {
                        return Err("unexpected delimiter in put-object body".into());
                    }
                    None => return Err("connection closed mid-upload".into()),
                }
            }
            let declared = arg_value(&args, "size").and_then(|v| v.parse::<usize>().ok());
            let refuse = if operation != "upload" || !valid_oid(oid) {
                Some("invalid put-object request".to_string())
            } else if declared != Some(bytes.len()) {
                Some("size does not match the uploaded data".to_string())
            } else if crate::store::hash_bytes(&bytes) != oid {
                Some("content does not hash to the supplied oid".to_string())
            } else {
                None
            };
            if let Some(why) = refuse {
                status_error(out, 422, &why)?;
            } else {
                crate::store::put_object_bytes(&conn, &bytes)?;
                status_data(out, 200, &[], &[], None)?;
            }
            out.flush()?;
            continue;
        }
        if let Some(oid) = line.strip_prefix("verify-object ") {
            let oid = oid.trim();
            let args = read_lines(input, false)?;
            let declared = arg_value(&args, "size").and_then(|v| v.parse::<u64>().ok());
            let size = crate::store::object_size(&conn, oid);
            if operation == "upload" && valid_oid(oid) && size.is_some() && declared == size {
                status_only(out, 200, &[])?;
            } else {
                status_error(out, 404, &format!("no object {oid}"))?;
            }
            out.flush()?;
            continue;
        }
        // Unknown command: answer with an error and keep the connection usable.
        let _ = read_lines(input, false);
        status_error(out, 400, &format!("unknown command: {line}"))?;
        out.flush()?;
    }
}

pub fn serve(root: &Path, operation: &str) -> ZResult<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    run(root, operation, &mut stdin.lock(), &mut stdout.lock())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(bytes: &[u8]) -> Vec<u8> {
        crate::transport::gitserver::pkt_line(bytes)
    }

    fn tmp_repo(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("gesta-lfs-ssh-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&d).unwrap();
        crate::store::init_schema(&conn).unwrap();
        d
    }

    fn version() -> Vec<u8> {
        let mut v = pkt(b"version 1\n");
        v.extend_from_slice(b"0000");
        v
    }

    #[test]
    fn upload_batch_put_verify_then_download_round_trip() {
        let root = tmp_repo("roundtrip");
        let data = b"hello lfs\n";
        let oid = crate::store::hash_bytes(data);
        let mut req = version();
        req.extend(pkt(b"batch\n"));
        req.extend(pkt(b"transfer=ssh\n"));
        req.extend_from_slice(b"0001");
        req.extend(pkt(format!("{oid} {}\n", data.len()).as_bytes()));
        req.extend_from_slice(b"0000");
        req.extend(pkt(format!("put-object {oid}\n").as_bytes()));
        req.extend(pkt(format!("size {}\n", data.len()).as_bytes()));
        req.extend_from_slice(b"0001");
        req.extend(pkt(data));
        req.extend_from_slice(b"0000");
        req.extend(pkt(format!("verify-object {oid}\n").as_bytes()));
        req.extend(pkt(format!("size {}\n", data.len()).as_bytes()));
        req.extend_from_slice(b"0000");
        req.extend(pkt(b"quit\n"));
        req.extend_from_slice(b"0000");

        let mut out = Vec::new();
        run(&root, "upload", &mut req.as_slice(), &mut out).unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("version=1"), "{text}");
        assert!(
            text.contains(&format!("{oid} {} upload", data.len())),
            "{text}"
        );
        let conn = crate::store::open_db(&root).unwrap();
        assert_eq!(crate::store::get_object_bytes(&conn, &oid).unwrap(), data);
        drop(conn);

        let mut req = version();
        req.extend(pkt(b"batch\n"));
        req.extend(pkt(b"transfer=ssh\n"));
        req.extend_from_slice(b"0001");
        req.extend(pkt(format!("{oid} {}\n", data.len()).as_bytes()));
        req.extend_from_slice(b"0000");
        req.extend(pkt(format!("get-object {oid}\n").as_bytes()));
        req.extend_from_slice(b"0000");
        req.extend(pkt(b"quit\n"));
        req.extend_from_slice(b"0000");
        let mut out = Vec::new();
        run(&root, "download", &mut req.as_slice(), &mut out).unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(
            text.contains(&format!("{oid} {} download", data.len())),
            "{text}"
        );
        assert!(text.contains(&format!("size {}", data.len())), "{text}");
        assert!(text.contains("hello lfs"), "{text}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn put_object_rejects_a_mismatched_hash() {
        let root = tmp_repo("badhash");
        let data = b"tampered\n";
        let wrong = "0".repeat(64);
        let mut req = version();
        req.extend(pkt(format!("put-object {wrong}\n").as_bytes()));
        req.extend(pkt(format!("size {}\n", data.len()).as_bytes()));
        req.extend_from_slice(b"0001");
        req.extend(pkt(data));
        req.extend_from_slice(b"0000");
        req.extend(pkt(b"quit\n"));
        req.extend_from_slice(b"0000");
        let mut out = Vec::new();
        run(&root, "upload", &mut req.as_slice(), &mut out).unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("status 422"), "{text}");
        let conn = crate::store::open_db(&root).unwrap();
        assert!(crate::store::object_size(&conn, &wrong).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}
