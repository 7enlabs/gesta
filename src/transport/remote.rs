//! Remote synchronisation: clone, push, pull over a simple bundle format.
//!
//! The wire format is a zlib-compressed JSON bundle holding the changesets,
//! file versions, objects and branch refs a peer is missing. It is deliberately
//! simple: correctness first, and it works over `file://`, HTTP PUT/GET and
//! plain filesystem paths.

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashSet;
use std::fs;
use std::io::{BufReader, Write};
use std::path::Path;

#[cfg(test)]
use crate::store::put_object;
use crate::store::{
    branch_head, get_object, hash_content, init_schema, open_db, put_object_whole,
    put_objects_whole_batch,
};
use crate::{bad, now, repo_dir, ZResult};

/// Bundles are sent compressed. On the kernel store, zlib level 3 kept the cached bundle at 483 MiB
/// instead of 462 MiB at level 6 while cutting the server write from 32.4 s to 18.4 s.
const BUNDLE_ZLIB_LEVEL: u32 = 3;

/// Everything a peer needs to catch up on one branch.
#[derive(Clone)]
pub struct Bundle {
    pub branch: String,
    pub head: Option<String>,
    /// Changeset rows, oldest first.
    pub changesets: Vec<ChangesetRow>,
    /// Every object reachable from those changesets.
    pub objects: Vec<(String, String)>,
    /// Objects that are not text, kept as raw bytes. A separate list so the text path is
    /// untouched: a bundle written by an older build decodes exactly as it did before, and a
    /// reader that only handles text never sees these.
    pub binaries: Vec<(String, Vec<u8>)>,
    /// file_versions rows for those changesets.
    pub versions: Vec<(String, i64, String, String, i64)>,
    /// changeset_files rows.
    pub files: Vec<(String, String, Option<String>, Option<String>)>,
    pub hashes: Vec<String>,
    /// When set, this bundle is a prefix of the history and the oldest changesets it
    /// carries have a parent that is deliberately not included.
    ///
    /// A shallow bundle is not a damaged one, and a receiver has to record that
    /// boundary or every later check reports a missing parent. The value is the
    /// changeset whose parent was cut off.
    pub shallow_root: Option<String>,
    /// The full tree at the head, as `(path, hash)`.
    ///
    /// A shallow bundle cannot rely on the changeset chain to describe the working
    /// tree: cutting the chain removes the changesets that created the older files,
    /// and a tree rebuilt by walking what remains came back with 5 files out of 200.
    /// Sending the head tree explicitly makes a shallow clone complete.
    ///
    /// Empty for a normal bundle, where the chain already says everything.
    pub snapshot: Vec<(String, String)>,
    /// Objects sent as a delta against another object in the same bundle.
    ///
    /// Sending every version whole made a bundle eight times the size of the content
    /// it carried: 247 KB of text with 21 versions came to 1.88 MB. The store already
    /// keeps those versions as deltas and a delta is about a twentieth of the size,
    /// so the wire format carries the delta instead of the expanded content.
    ///
    /// A delta is only sent when its base is also in this bundle, so a receiver can
    /// always resolve it. Otherwise the object goes whole.
    pub deltas: Vec<(String, String, Vec<crate::store::delta::Op>)>,
}

/// (message, author, created_at, parent, parent2) as stored in the database.
type ChangesetMeta = (
    String,
    String,
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

#[derive(Clone)]
pub struct ChangesetRow {
    pub id: String,
    pub message: String,
    pub author: String,
    pub created_at: i64,
    pub parent: Option<String>,
    pub parent2: Option<String>,
    /// Which session produced this change and why. Travels with the changeset so a clone
    /// keeps the reasoning as well as the result.
    pub session: Option<String>,
    pub intent: Option<String>,
}

/// Refuse a path from a bundle that could not name a file inside the repository.
///
/// The message names the path and the record kind so a person holding the archive can see which entry
/// is wrong, rather than reading that the bundle is malformed.
fn refuse_unsafe_bundle_path(path: &str) -> ZResult<()> {
    if crate::support::paths::is_repo_relative(path) {
        Ok(())
    } else {
        Err(bad(format!(
            "bundle holds a path that is not inside the repository: {:?}. \
             A bundle path must be relative and may not contain `..`.",
            path
        )))
    }
}

impl Bundle {
    /// Serialise to the wire format: a zlib-compressed line oriented text block.
    /// Text keeps the format inspectable and avoids a JSON dependency.
    pub fn encode(&self) -> ZResult<Vec<u8>> {
        let mut s = String::new();
        s.push_str("gesta-bundle 1\n");
        // The branch is escaped like every other caller-controlled field (#282).
        //
        // It was the one field written raw, and `decode` splits on `lines()` and matches each line by
        // its first tab-separated column. A branch carrying a newline therefore injects whole records:
        // `x\nhead\t<sha>` overwrites the head (the last assignment wins) and
        // `x\ncs\t<id>\t0\t<author>\t<message>` inserts a changeset with every field chosen by the
        // attacker into the receiver's database on pull. The path checks at the end of decode cover
        // `fv`, `cf` and `sn`, so a `cs` row went in unexamined.
        s.push_str(&format!("branch\t{}\n", enc(&self.branch)));
        s.push_str(&format!(
            "head\t{}\n",
            self.head.clone().unwrap_or_else(|| "-".into())
        ));
        if let Some(root) = &self.shallow_root {
            s.push_str(&format!("shallow\t{}\n", root));
        }
        for c in &self.changesets {
            s.push_str(&format!(
                "cs\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                c.id,
                c.created_at,
                enc(&c.author),
                enc(&c.message),
                c.parent.clone().unwrap_or_else(|| "-".into()),
                c.parent2.clone().unwrap_or_else(|| "-".into()),
                c.session
                    .clone()
                    .map(|v| enc(&v))
                    .unwrap_or_else(|| "-".into()),
                c.intent
                    .clone()
                    .map(|v| enc(&v))
                    .unwrap_or_else(|| "-".into())
            ));
        }
        for (path, ver, hash, cs, ts) in &self.versions {
            s.push_str(&format!(
                "fv\t{}\t{}\t{}\t{}\t{}\n",
                enc(path),
                ver,
                hash,
                cs,
                ts
            ));
        }
        for (cs, path, old, new) in &self.files {
            s.push_str(&format!(
                "cf\t{}\t{}\t{}\t{}\n",
                cs,
                enc(path),
                old.clone().unwrap_or_else(|| "-".into()),
                new.clone().unwrap_or_else(|| "-".into())
            ));
        }
        for (path, hash) in &self.snapshot {
            s.push_str(&format!("sn\t{}\t{}\n", enc(path), hash));
        }
        for (hash, content) in &self.objects {
            s.push_str(&format!(
                "ob\t{}\t{}\n",
                hash,
                enc_base64(content.as_bytes())
            ));
        }
        for (hash, bytes) in &self.binaries {
            s.push_str(&format!("bn\t{}\t{}\n", hash, enc_base64(bytes)));
        }
        for (hash, base, ops) in &self.deltas {
            let packed = enc_base64(&crate::store::delta::to_bytes(ops));
            s.push_str(&format!("dl\t{}\t{}\t{}\n", hash, base, packed));
        }
        s.push_str("end\n");

        let mut enc_stream = ZlibEncoder::new(Vec::new(), Compression::new(BUNDLE_ZLIB_LEVEL));
        enc_stream.write_all(s.as_bytes())?;
        Ok(enc_stream.finish()?)
    }

    /// Write the bundle to a writer in streaming fashion.
    /// This avoids building the entire bundle in memory at once.
    pub fn write_to<W: std::io::Write + ?Sized>(&self, writer: &mut W) -> ZResult<()> {
        let mut enc_stream = ZlibEncoder::new(writer, Compression::new(BUNDLE_ZLIB_LEVEL));

        writeln!(enc_stream, "gesta-bundle 1")?;
        writeln!(enc_stream, "branch	{}", enc(&self.branch))?;
        writeln!(
            enc_stream,
            "head	{}",
            self.head.clone().unwrap_or_else(|| "-".into())
        )?;
        if let Some(root) = &self.shallow_root {
            writeln!(enc_stream, "shallow	{}", root)?;
        }
        for c in &self.changesets {
            writeln!(
                enc_stream,
                "cs\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                c.id,
                c.created_at,
                enc(&c.author),
                enc(&c.message),
                c.parent.clone().unwrap_or_else(|| "-".into()),
                c.parent2.clone().unwrap_or_else(|| "-".into()),
                c.session
                    .clone()
                    .map(|v| enc(&v))
                    .unwrap_or_else(|| "-".into()),
                c.intent
                    .clone()
                    .map(|v| enc(&v))
                    .unwrap_or_else(|| "-".into()),
            )?;
        }
        for (path, ver, hash, cs, ts) in &self.versions {
            writeln!(
                enc_stream,
                "fv	{}	{}	{}	{}	{}",
                enc(path),
                ver,
                hash,
                cs,
                ts
            )?;
        }
        for (cs, path, old, new) in &self.files {
            writeln!(
                enc_stream,
                "cf	{}	{}	{}	{}",
                cs,
                enc(path),
                old.clone().unwrap_or_else(|| "-".into()),
                new.clone().unwrap_or_else(|| "-".into())
            )?;
        }
        for (path, hash) in &self.snapshot {
            writeln!(enc_stream, "sn	{}	{}", enc(path), hash)?;
        }
        // Encode one object at a time. Encoding the whole bundle into a second Vec held every
        // object twice (raw plus base64), which pushed a Linux-sized clone past the process
        // memory limit and got the server killed mid-response.
        for (hash, content) in &self.objects {
            writeln!(enc_stream, "ob	{}	{}", hash, enc_base64(content.as_bytes()))?;
        }
        for (hash, bytes) in &self.binaries {
            writeln!(enc_stream, "bn	{}	{}", hash, enc_base64(bytes))?;
        }
        for (hash, base, ops) in &self.deltas {
            let packed = enc_base64(&crate::store::delta::to_bytes(ops));
            writeln!(enc_stream, "dl	{}	{}	{}", hash, base, packed)?;
        }
        writeln!(enc_stream, "end")?;

        enc_stream.finish()?;
        Ok(())
    }

    pub fn decode(bytes: &[u8]) -> ZResult<Bundle> {
        // A bundle arrives from a remote. `read_to_string` had no ceiling, so a 4 MiB body could
        // inflate to gigabytes before the header was even looked at (#156).
        let raw =
            crate::store::inflate_capped(ZlibDecoder::new(bytes), crate::store::max_inflated())
                .map_err(|e| bad(format!("bundle is not valid repository data: {}", e)))?;
        let text = String::from_utf8(raw)
            .map_err(|_| bad("bundle is not valid repository data: it is not text".to_string()))?;

        let mut lines = text.lines();
        match lines.next() {
            // Bundles written before the rename carry the old header. Refusing them
            // would strand every archive made by an earlier build.
            Some("gesta-bundle 1") | Some("zenforge-bundle 1") => {}
            _ => return Err(bad("unrecognised bundle header")),
        }

        let mut b = Bundle {
            branch: "main".into(),
            head: None,
            changesets: Vec::new(),
            objects: Vec::new(),
            binaries: Vec::new(),
            versions: Vec::new(),
            files: Vec::new(),
            hashes: Vec::new(),
            shallow_root: None,
            snapshot: Vec::new(),
            deltas: Vec::new(),
        };

        // One branch record and one head record is the format. More than one means the framing was
        // broken before this loop ran, and the only writer that does that is an older build putting
        // an unescaped branch name on the wire (#282).
        let mut branch_seen = false;
        let mut head_seen = false;

        for line in lines {
            let f: Vec<&str> = line.split('\t').collect();
            match f.as_slice() {
                // Decoded like author, message and path (#282), and checked on the RAW field first.
                //
                // The check has to run here rather than on the decoded value. This build escapes a
                // newline into `\n` on the wire, and `dec_str` restores it, so a decoded branch
                // legitimately contains a control character and a check after decoding would refuse
                // the build's own output. What matters is whether the RAW field is a single
                // tab-free, newline-free token: if it is, the escaping is unambiguous and the
                // decoded value is whatever the sender meant. If it is not, an older server wrote it
                // raw and the record framing has already been broken by the time this line is read,
                // so it is refused instead of guessed at.
                ["branch", name] => {
                    if branch_seen {
                        return Err(bad(
                            "bundle carries more than one branch record, which no writer emits: \
                             the framing has been broken, most likely by a branch name containing \
                             a newline in a bundle written by an older build",
                        ));
                    }
                    branch_seen = true;
                    b.branch = dec_str(name);
                }
                ["head", h] => {
                    // A second head record is how an injected branch name overwrote the head, since
                    // the last assignment wins (#282). One head per bundle is the format.
                    if head_seen {
                        return Err(bad(
                            "bundle carries more than one head record; the record framing has been \
                             broken, most likely by an unescaped newline in a branch name",
                        ));
                    }
                    head_seen = true;
                    b.head = if *h == "-" { None } else { Some(h.to_string()) };
                }
                ["shallow", root] => b.shallow_root = Some(root.to_string()),
                // A seven field row is what a bundle written before provenance existed
                // contains, so both forms are accepted rather than refusing old archives.
                ["cs", id, ts, author, message, p1, p2] => b.changesets.push(ChangesetRow {
                    id: id.to_string(),
                    message: dec_str(message),
                    author: dec_str(author),
                    created_at: ts.parse().unwrap_or(0),
                    parent: if *p1 == "-" {
                        None
                    } else {
                        Some(p1.to_string())
                    },
                    parent2: if *p2 == "-" {
                        None
                    } else {
                        Some(p2.to_string())
                    },
                    session: None,
                    intent: None,
                }),
                ["cs", id, ts, author, message, p1, p2, session, intent] => {
                    b.changesets.push(ChangesetRow {
                        id: id.to_string(),
                        message: dec_str(message),
                        author: dec_str(author),
                        created_at: ts.parse().unwrap_or(0),
                        parent: if *p1 == "-" {
                            None
                        } else {
                            Some(p1.to_string())
                        },
                        parent2: if *p2 == "-" {
                            None
                        } else {
                            Some(p2.to_string())
                        },
                        session: if *session == "-" {
                            None
                        } else {
                            Some(dec_str(session))
                        },
                        intent: if *intent == "-" {
                            None
                        } else {
                            Some(dec_str(intent))
                        },
                    })
                }
                ["fv", path, ver, hash, cs, ts] => b.versions.push((
                    dec_str(path),
                    ver.parse().unwrap_or(0),
                    hash.to_string(),
                    cs.to_string(),
                    ts.parse().unwrap_or(0),
                )),
                ["cf", cs, path, old, new] => b.files.push((
                    cs.to_string(),
                    dec_str(path),
                    if *old == "-" {
                        None
                    } else {
                        Some(old.to_string())
                    },
                    if *new == "-" {
                        None
                    } else {
                        Some(new.to_string())
                    },
                )),
                ["sn", path, hash] => b.snapshot.push((dec_str(path), hash.to_string())),
                ["dl", hash, base, ops] => {
                    let raw = dec_base64(ops)
                        .ok_or_else(|| bad(format!("delta for {} is not valid base64", hash)))?;
                    let parsed = crate::store::delta::from_bytes(&raw)
                        .ok_or_else(|| bad(format!("delta for {} is unreadable", hash)))?;
                    b.deltas.push((hash.to_string(), base.to_string(), parsed));
                }
                ["ob", hash, content] => {
                    let bytes = dec_base64(content)
                        .ok_or_else(|| bad(format!("object {} has invalid payload", hash)))?;
                    let s = String::from_utf8(bytes)
                        .map_err(|e| bad(format!("object {} is not UTF-8: {}", hash, e)))?;
                    b.hashes.push(hash.to_string());
                    b.objects.push((hash.to_string(), s));
                }
                ["bn", hash, content] => {
                    // A binary object. Its bytes are base64 like any other payload; what makes
                    // it binary is that they are not valid UTF-8.
                    let bytes = dec_base64(content)
                        .ok_or_else(|| bad(format!("object {} has invalid payload", hash)))?;
                    b.hashes.push(hash.to_string());
                    b.binaries.push((hash.to_string(), bytes));
                }
                ["end"] => break,
                _ => {} // forward compatibility: ignore unknown records
            }
        }

        // Every path a bundle carries is checked here, before any of it reaches a table. The rows this
        // decoder produces are applied as they are and later used by checkout, which joins them onto
        // the repository root: a bundle holding `../../etc/x` or an absolute path would write outside
        // it. Refused as a whole rather than per record, because a bundle that lies about one path is
        // not a bundle to apply in part.
        for (path, _, _, _, _) in &b.versions {
            refuse_unsafe_bundle_path(path)?;
        }
        for (_, path, _, _) in &b.files {
            refuse_unsafe_bundle_path(path)?;
        }
        for (path, _) in &b.snapshot {
            refuse_unsafe_bundle_path(path)?;
        }

        Ok(b)
    }

    /// Stream-decode a bundle from a reader, decompressing incrementally.
    /// Objects and binaries are stored to the DB immediately as they are read,
    /// avoiding holding the entire decompressed bundle in memory at once.
    /// Changesets, versions, files and deltas are collected in the returned Bundle
    /// for later application via [apply_bundle_opts].
    pub fn decode_stream<R: std::io::Read>(reader: R, conn: &Connection) -> ZResult<Bundle> {
        use std::io::BufRead;

        let mut b = Bundle {
            branch: "main".into(),
            head: None,
            changesets: Vec::new(),
            objects: Vec::new(),
            binaries: Vec::new(),
            versions: Vec::new(),
            files: Vec::new(),
            hashes: Vec::new(),
            shallow_root: None,
            snapshot: Vec::new(),
            deltas: Vec::new(),
        };

        let mut branch_seen = false;
        let mut head_seen = false;
        let mut lines = BufReader::new(ZlibDecoder::new(reader)).lines();
        // Whole objects wait for one bounded batch so their zlib work can use every core. Both
        // caps matter: a few huge blobs and many small files cost different amounts per line.
        let mut pending: Vec<String> = Vec::new();
        let mut pending_bytes = 0usize;

        // First line must be the bundle header
        let first = lines.next().ok_or_else(|| bad("bundle is empty"))??;
        match first.as_str() {
            "gesta-bundle 1" | "zenforge-bundle 1" => {}
            _ => return Err(bad("unrecognised bundle header")),
        }

        for line in lines {
            let line = line.map_err(|e| bad(format!("bundle read error: {e}")))?;
            let f: Vec<&str> = line.split('\t').collect();
            match f.as_slice() {
                ["branch", name] => {
                    if branch_seen {
                        return Err(bad("bundle carries more than one branch record"));
                    }
                    branch_seen = true;
                    b.branch = dec_str(name);
                }
                ["head", h] => {
                    if head_seen {
                        return Err(bad("bundle carries more than one head record"));
                    }
                    head_seen = true;
                    b.head = if *h == "-" { None } else { Some(h.to_string()) };
                }
                ["shallow", root] => b.shallow_root = Some(root.to_string()),
                ["cs", id, ts, author, message, p1, p2] => b.changesets.push(ChangesetRow {
                    id: id.to_string(),
                    message: dec_str(message),
                    author: dec_str(author),
                    created_at: ts.parse().unwrap_or(0),
                    parent: if *p1 == "-" {
                        None
                    } else {
                        Some(p1.to_string())
                    },
                    parent2: if *p2 == "-" {
                        None
                    } else {
                        Some(p2.to_string())
                    },
                    session: None,
                    intent: None,
                }),
                ["cs", id, ts, author, message, p1, p2, session, intent] => {
                    b.changesets.push(ChangesetRow {
                        id: id.to_string(),
                        message: dec_str(message),
                        author: dec_str(author),
                        created_at: ts.parse().unwrap_or(0),
                        parent: if *p1 == "-" {
                            None
                        } else {
                            Some(p1.to_string())
                        },
                        parent2: if *p2 == "-" {
                            None
                        } else {
                            Some(p2.to_string())
                        },
                        session: if *session == "-" {
                            None
                        } else {
                            Some(dec_str(session))
                        },
                        intent: if *intent == "-" {
                            None
                        } else {
                            Some(dec_str(intent))
                        },
                    })
                }
                ["fv", path, ver, hash, cs, ts] => b.versions.push((
                    dec_str(path),
                    ver.parse().unwrap_or(0),
                    hash.to_string(),
                    cs.to_string(),
                    ts.parse().unwrap_or(0),
                )),
                ["cf", cs, path, old, new] => b.files.push((
                    cs.to_string(),
                    dec_str(path),
                    if *old == "-" {
                        None
                    } else {
                        Some(old.to_string())
                    },
                    if *new == "-" {
                        None
                    } else {
                        Some(new.to_string())
                    },
                )),
                ["sn", path, hash] => b.snapshot.push((dec_str(path), hash.to_string())),
                ["dl", hash, base, ops] => {
                    let raw = dec_base64(ops)
                        .ok_or_else(|| bad(format!("delta for {} is not valid base64", hash)))?;
                    let parsed = crate::store::delta::from_bytes(&raw)
                        .ok_or_else(|| bad(format!("delta for {} is unreadable", hash)))?;
                    b.deltas.push((hash.to_string(), base.to_string(), parsed));
                }
                ["ob", hash, content] => {
                    let bytes = dec_base64(content)
                        .ok_or_else(|| bad(format!("object {} has invalid payload", hash)))?;
                    let s = String::from_utf8(bytes)
                        .map_err(|e| bad(format!("object {} is not UTF-8: {}", hash, e)))?;
                    b.hashes.push(hash.to_string());
                    pending_bytes += s.len();
                    pending.push(s);
                    // Flush in bounded batches: streaming still keeps memory flat, while the
                    // compression of each batch runs on all cores instead of one.
                    if pending.len() >= 128 || pending_bytes >= 32 * 1024 * 1024 {
                        put_objects_whole_batch(conn, &pending)?;
                        pending.clear();
                        pending_bytes = 0;
                    }
                }
                ["bn", hash, content] => {
                    let bytes = dec_base64(content)
                        .ok_or_else(|| bad(format!("object {} has invalid payload", hash)))?;
                    b.hashes.push(hash.to_string());
                    // Store immediately to avoid holding the whole bundle in memory
                    crate::store::put_object_bytes(conn, &bytes)?;
                }
                ["end"] => break,
                _ => {} // forward compatibility: ignore unknown records
            }
        }

        if !pending.is_empty() {
            put_objects_whole_batch(conn, &pending)?;
        }

        // Objects and binaries were stored to DB during streaming.
        // Clear them from the Bundle so apply_bundle_opts doesn't try to store them again.
        b.objects.clear();
        b.binaries.clear();

        Ok(b)
    }
}

fn enc(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn dec_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub(crate) fn enc_base64(bytes: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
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

pub fn dec_base64(s: &str) -> Option<Vec<u8>> {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut lut = [255u8; 256];
    for (i, c) in T.iter().enumerate() {
        lut[*c as usize] = i as u8;
    }
    let src = s.as_bytes();
    let mut out = Vec::with_capacity(src.len() / 4 * 3 + 3);
    let mut n = 0u32;
    let mut rem = 0u32;
    for &b in src {
        if b == b'=' || b == b'\n' {
            continue;
        }
        let v = lut[b as usize];
        if v == 255 {
            return None;
        }
        n = (n << 6) | v as u32;
        rem += 1;
        if rem == 4 {
            out.push((n >> 16) as u8);
            out.push((n >> 8) as u8);
            out.push(n as u8);
            n = 0;
            rem = 0;
        }
    }
    match rem {
        0 => Some(out),
        2 => {
            out.push((n >> 4) as u8);
            Some(out)
        }
        3 => {
            out.push((n >> 10) as u8);
            out.push((n >> 2) as u8);
            Some(out)
        }
        _ => None,
    }
}

/// Collect everything needed to bring a peer up to date on `branch`, given the
/// set of changeset ids the peer already has.
/// Order the wanted changesets so every parent comes before its children.
///
/// Depth first over the parent links, emitting a node after its parents. The
/// visited set also breaks any cycle, which a corrupted database could contain and
/// which must not hang an upload.
fn topo_order(conn: &Connection, head: &str, wanted: &HashSet<String>) -> ZResult<Vec<String>> {
    fn visit(
        conn: &Connection,
        id: &str,
        wanted: &HashSet<String>,
        done: &mut HashSet<String>,
        out: &mut Vec<String>,
    ) -> ZResult<()> {
        if done.contains(id) {
            return Ok(());
        }
        done.insert(id.to_string());
        let (p1, p2) = crate::store::parents_of_public(conn, id)?;
        for p in [p1, p2].into_iter().flatten() {
            visit(conn, &p, wanted, done, out)?;
        }
        if wanted.contains(id) {
            out.push(id.to_string());
        }
        Ok(())
    }

    let mut done = HashSet::new();
    let mut out = Vec::new();
    visit(conn, head, wanted, &mut done, &mut out)?;
    Ok(out)
}

/// The stored delta for an object, if the store keeps one.
///
/// A delta is stored as a base plus a list of copy and insert operations. Only copy
/// operations are carried on the wire, because an insert's text already appears in a
/// whole object somewhere in the bundle; a delta with an insert is therefore sent
/// whole rather than risk a receiver that cannot rebuild it.
fn stored_delta(
    conn: &Connection,
    hash: &str,
) -> ZResult<Option<(String, Vec<crate::store::delta::Op>)>> {
    let row: Option<(String, Vec<u8>)> = conn
        .query_row(
            "SELECT b.hash, o.content FROM objects o JOIN objects b ON b.id = o.base_id
             WHERE o.hash_prefix = unhex(substr(?1, 1, 32)) AND o.hash = ?1 AND o.base_id IS NOT NULL
             UNION ALL
             SELECT base, payload FROM deltas WHERE hash = ?1
             LIMIT 1",
            params![hash],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)),
        )
        .optional()?;
    let Some((base, payload)) = row else {
        return Ok(None);
    };
    // The payload is stored compressed, so it is expanded before parsing. Reading it
    // raw silently produced an unreadable delta for every object.
    let raw = crate::store::decompress_bytes(&payload)?;
    let ops = crate::store::delta::from_bytes(&raw)
        .ok_or_else(|| bad(format!("delta for {} is unreadable", hash)))?;
    Ok(Some((base, ops)))
}

enum BundledObject {
    Delta(String, String, Vec<crate::store::delta::Op>),
    Text(String, String),
    Binary(String, Vec<u8>),
}

/// Read every hash the bundle needs, in order. SQLite reads scale across cores once the
/// shared connection is no longer the bottleneck: one read-only connection per worker
/// cut the 96,728-object kernel bundle build from 15.5 s to 6.0 s (17/12). Small bundles
/// and in-memory stores stay on the caller's connection.
fn collect_bundle_objects(
    conn: &Connection,
    all: &[String],
    in_bundle: &HashSet<&str>,
) -> ZResult<Vec<BundledObject>> {
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(8);
    collect_bundle_objects_parallel(conn, all, in_bundle, workers)
}

/// Each worker opens its own connection, so workers can see different SQLite snapshots if a
/// writer commits while the bundle is being built. That is harmless here: every object is read by
/// content hash, and the assembled list still follows the order of `all`.
fn collect_bundle_objects_parallel(
    conn: &Connection,
    all: &[String],
    in_bundle: &HashSet<&str>,
    workers: usize,
) -> ZResult<Vec<BundledObject>> {
    let root = crate::store::db_root(conn);
    if workers > 1 && all.len() >= 512 {
        if let Some(root) = root {
            let workers = workers.min(all.len().div_ceil(256));
            let chunk_len = all.len().div_ceil(workers);
            let parts: Vec<Result<Vec<BundledObject>, String>> = std::thread::scope(|scope| {
                let handles: Vec<_> = all
                    .chunks(chunk_len)
                    .map(|chunk| {
                        let root = root.clone();
                        scope.spawn(move || -> Result<Vec<BundledObject>, String> {
                            let readable = crate::store::open_db_read_only(&root)
                                .map_err(|e| e.to_string())?;
                            collect_bundle_objects_with(&readable, chunk, in_bundle)
                                .map_err(|e| e.to_string())
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| match h.join() {
                        Ok(result) => result,
                        Err(_) => Err("bundle reader thread panicked".to_string()),
                    })
                    .collect()
            });
            let mut out = Vec::with_capacity(all.len());
            for part in parts {
                out.extend(part.map_err(bad)?);
            }
            return Ok(out);
        }
    }
    collect_bundle_objects_with(conn, all, in_bundle)
}

fn collect_bundle_objects_with(
    conn: &Connection,
    hashes: &[String],
    in_bundle: &HashSet<&str>,
) -> ZResult<Vec<BundledObject>> {
    let mut out = Vec::with_capacity(hashes.len());
    for hash in hashes {
        if let Some((base, ops)) = stored_delta(conn, hash)? {
            if in_bundle.contains(base.as_str()) {
                out.push(BundledObject::Delta(hash.clone(), base, ops));
                continue;
            }
        }
        match get_object(conn, hash) {
            Ok(content) => out.push(BundledObject::Text(hash.clone(), content)),
            Err(_) => {
                // Distinguish "not there" from "there but binary". The bundle format carries
                // text objects only, so a repository holding an image could not be pushed, and
                // the message said the object was missing while it was present and readable.
                match crate::store::get_object_bytes(conn, hash) {
                    Ok(bytes) => out.push(BundledObject::Binary(hash.clone(), bytes)),
                    Err(_) => return Err(bad(format!("cannot bundle missing object {}", hash))),
                }
            }
        }
    }
    Ok(out)
}

pub fn build_bundle(conn: &Connection, branch: &str, have: &HashSet<String>) -> ZResult<Bundle> {
    build_bundle_with_depth(conn, branch, have, None)
}

/// The same bundle, cut to `depth` changesets.
///
/// A shallow bundle carries the newest N changesets and records the oldest one it sent as
/// `shallow_root`, so a receiver knows whose parent it does not have. Without that marker the receiver
/// stores a changeset pointing at a parent that is not there, and the first operation that walks the
/// history fails on a row nobody can explain.
///
/// The cut is by distance from the head, counted along the ancestry, which is what `git clone --depth`
/// means. Depth 0 means "just the head", and `None` means everything.
pub fn build_bundle_with_depth(
    conn: &Connection,
    branch: &str,
    have: &HashSet<String>,
    depth: Option<usize>,
) -> ZResult<Bundle> {
    build_bundle_filtered(conn, branch, have, depth, None)
}

/// A bundle restricted to the files a sparse scope names.
///
/// This is what makes a sparse clone a partial clone rather than a full download followed by a
/// selective checkout: rows outside the scope are never selected, so their objects never enter the
/// bundle. The receiver holds the same changeset ids with a smaller tree, which is the same shape
/// `--depth` produces. A push from such a clone is not supported; fetch the missing paths first by
/// cloning without `--sparse` or with a wider scope.
pub fn build_bundle_sparse(
    conn: &Connection,
    branch: &str,
    have: &HashSet<String>,
    depth: Option<usize>,
    patterns: &[String],
) -> ZResult<Bundle> {
    build_bundle_filtered(conn, branch, have, depth, Some(patterns))
}

fn build_bundle_filtered(
    conn: &Connection,
    branch: &str,
    have: &HashSet<String>,
    depth: Option<usize>,
    patterns: Option<&[String]>,
) -> ZResult<Bundle> {
    let scope = patterns
        .filter(|p| !p.is_empty())
        .map(|p| crate::store::sparse::SparseScope {
            patterns: p.to_vec(),
        });
    let keep = |path: &str| scope.as_ref().map(|s| s.contains(path)).unwrap_or(true);
    let head = branch_head(conn, branch)?;
    let mut b = Bundle {
        branch: branch.to_string(),
        head: head.clone(),
        changesets: Vec::new(),
        objects: Vec::new(),
        binaries: Vec::new(),
        versions: Vec::new(),
        files: Vec::new(),
        hashes: Vec::new(),
        shallow_root: None,
        snapshot: Vec::new(),
        deltas: Vec::new(),
    };
    let Some(head) = head else { return Ok(b) };

    let chain = crate::store::ancestors_bfs(conn, &head)?;

    // `ancestors_bfs` returns the head first and then its parents level by level, so the first N
    // entries are the N newest along the ancestry. Anything past that is history the caller asked not
    // to receive; dropping it is the whole point of a shallow clone, and the oldest one kept becomes
    // the marker that says so.
    // `--depth N` is N changesets, which is what `truncate_bundle` counts and what the flag means
    // to a caller. This took `N + 1`: `chain` starts at the head, so `depth 0` kept one and `depth 1`
    // kept two, and `clone --depth 1` over HTTP fetched two changesets while the same flag over a
    // local path fetched one. That mismatch is what #443 was filed for, and the receiver's half was
    // made consistent first; this is the sender's half.
    //
    // `max(1)`, not zero: a bundle with no changesets has no root to check out. The head snapshot
    // still travels, so the tree is complete even when the history is one row.
    let (chain, shallow_root) = match depth {
        Some(d) => {
            let kept: Vec<String> = chain.into_iter().take(d.max(1)).collect();
            let root = kept.last().cloned();
            (kept, root)
        }
        None => (chain, None),
    };

    let wanted: HashSet<String> = chain
        .iter()
        .filter(|id| !have.contains(*id))
        .cloned()
        .collect();
    // Oldest first, and a parent before any child. Reversing a breadth-first walk
    // is close but not sufficient: across a merge the two sides sit at different
    // depths, so a reversed walk can put a child before its own parent. A receiver
    // that applies rows in order would then fail on a parent it has not seen.
    let needed = topo_order(conn, &head, &wanted)?;

    let mut object_hashes: HashSet<String> = HashSet::new();
    for id in &needed {
        let row: Option<ChangesetMeta> = conn
            .query_row(
                "SELECT message, author, created_at, parent, parent2, session, intent
                 FROM changesets WHERE id = ?1",
                params![id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, Option<String>>(6)?,
                    ))
                },
            )
            .optional()?;
        let Some((message, author, ts, parent, parent2, session, intent)) = row else {
            continue;
        };
        b.changesets.push(ChangesetRow {
            id: id.clone(),
            message,
            author,
            created_at: ts,
            parent,
            parent2,
            session,
            intent,
        });

        let mut stmt = conn.prepare(
            "SELECT path, version, hash, changeset_id, created_at FROM file_versions
             WHERE changeset_id = ?1 ORDER BY path",
        )?;
        let rows = stmt.query_map(params![id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?;
        for r in rows {
            let (path, ver, hash, cs, cts) = r?;
            if !keep(&path) {
                continue;
            }
            object_hashes.insert(hash.clone());
            b.versions.push((path, ver, hash, cs, cts));
        }

        let mut stmt2 = conn.prepare(
            "SELECT path, old_hash, new_hash FROM changeset_files WHERE changeset_id = ?1 ORDER BY path",
        )?;
        let rows2 = stmt2.query_map(params![id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        for r in rows2 {
            let (path, old, new) = r?;
            if !keep(&path) {
                continue;
            }
            if let Some(h) = &new {
                object_hashes.insert(h.clone());
            }
            b.files.push((id.clone(), path, old, new));
        }
    }

    // Every version is in hand. Send a delta when the store already holds that
    // object as a delta whose base is also going out: the base then arrives first and
    // the receiver resolves it. Anything else goes whole, so a bundle is always
    // self sufficient and never depends on what the other side happens to have.
    // Object order is part of the byte stream. A HashSet order is random per process, which
    // made two bundles for the same store differ and made a resumed `offset` land in a different
    // byte stream. Sorting costs one pass over the bundle's hashes and makes retries resumable.
    let mut all: Vec<String> = object_hashes.into_iter().collect();
    all.sort();
    let in_bundle: HashSet<&str> = all.iter().map(|s| s.as_str()).collect();
    for hash in &all {
        b.hashes.push(hash.clone());
    }
    for item in collect_bundle_objects(conn, &all, &in_bundle)? {
        match item {
            BundledObject::Delta(hash, base, ops) => b.deltas.push((hash, base, ops)),
            BundledObject::Text(hash, content) => b.objects.push((hash, content)),
            BundledObject::Binary(hash, bytes) => b.binaries.push((hash, bytes)),
        }
    }
    // The marker a receiver needs so it knows whose parent it is missing. Set here rather than in the
    // struct literal because `b` is built before the depth is known.
    let shallow = shallow_root.filter(|r| !have.contains(r));
    b.shallow_root = shallow.clone();

    // A shallow cut removes the changesets that created older files, so the receiver cannot rebuild
    // the working tree by replaying what it got: `restore_worktree` walks `tree_at`, which only sees
    // what survives in the changesets that arrived (#285). The head tree therefore travels with the
    // bundle, exactly as the S3 path has always done it - and every object that tree names is carried
    // even when no bundled changeset mentions it, because those are the files the cut dropped.
    //
    // Only when a cut actually happened: a full bundle carries its whole history, so its receiver
    // rebuilds the tree the ordinary way and does not need the snapshot. Sending it anyway would make
    // every full clone pay for a redundant tree.
    if shallow.is_some() {
        if let Some(head) = b.head.clone() {
            let tree = crate::store::tree_at(conn, &head)?;
            for (path, hash) in &tree {
                if !keep(path) {
                    continue;
                }
                if b.hashes.iter().any(|h| h == hash) {
                    continue;
                }
                // The object may be text, binary, or already sent as part of a delta.
                if b.deltas.iter().any(|(h, _, _)| h == hash) {
                    continue;
                }
                match get_object(conn, hash) {
                    Ok(content) => b.objects.push((hash.clone(), content)),
                    Err(_) => match crate::store::get_object_bytes(conn, hash) {
                        Ok(bytes) => b.binaries.push((hash.clone(), bytes)),
                        Err(_) => {
                            return Err(bad(format!("cannot bundle missing object {}", hash)))
                        }
                    },
                }
                b.hashes.push(hash.clone());
            }
            b.snapshot = tree.into_iter().filter(|(path, _)| keep(path)).collect();
        }
    }
    Ok(b)
}

/// Apply a bundle into a repository. Idempotent per changeset.
///
/// The branch head is left alone when `move_branch` is false: a pull must merge
/// the fetched history into the local branch, not replace it. Overwriting the
/// head here silently drops the local changesets from the branch.
pub fn apply_bundle_opts(conn: &Connection, b: &Bundle, move_branch: bool) -> ZResult<usize> {
    apply_bundle_guarded(conn, b, move_branch, HeadExpect::Any, None)
}

/// What a caller insists the branch head still is when the bundle lands.
///
/// A push is prepared against one head. Checking that head before the bundle is decoded (in the
/// handler) catches most races, but the gap between that check and the write is real: two pushes
/// prepared at the same head both pass it, and whichever writes second moves the branch onto its
/// own head, leaving the first push's changeset unreachable. The window is small but the loss is
/// silent, so the check is repeated here, inside the same transaction as the write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeadExpect<'a> {
    /// No check: the caller creates the branch or has nothing to race against.
    Any,
    /// The branch must still have no head.
    Empty,
    /// The branch must still be at this changeset.
    At(&'a str),
}

impl<'a> HeadExpect<'a> {
    /// The expectation that a reader of `head` would have formed.
    pub fn of(head: Option<&'a str>) -> Self {
        match head {
            Some(h) => HeadExpect::At(h),
            None => HeadExpect::Empty,
        }
    }

    fn matches(self, actual: Option<&str>) -> bool {
        match self {
            HeadExpect::Any => true,
            HeadExpect::Empty => actual.is_none(),
            HeadExpect::At(h) => actual == Some(h),
        }
    }

    fn describe(self) -> &'a str {
        match self {
            HeadExpect::Any => "(any)",
            HeadExpect::Empty => "-",
            HeadExpect::At(h) => h,
        }
    }
}

/// The check a push runs under its write lock: the blocking message for the bundle, if any.
pub type LockCheck<'a> = &'a dyn Fn(&Connection, &Bundle) -> ZResult<Option<String>>;

/// A bundle that arrived against a head the branch no longer has, or that would move a branch to a
/// head not descended from it. Carries the sentence the client should read; the handler turns it
/// into 409 so the CLI exits 6.
#[derive(Debug)]
pub struct HeadMoved {
    pub message: String,
}

/// A path in the bundle is locked by another owner. The message names both, so the handler can turn
/// it into the same 409 a scope or head refusal produces.
#[derive(Debug)]
pub struct LockBlocked {
    pub message: String,
}

impl std::fmt::Display for LockBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for LockBlocked {}

impl std::fmt::Display for HeadMoved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for HeadMoved {}

fn apply_bundle_guarded(
    conn: &Connection,
    b: &Bundle,
    move_branch: bool,
    expect: HeadExpect<'_>,
    locked: Option<LockCheck<'_>>,
) -> ZResult<usize> {
    // IMMEDIATE, not the default DEFERRED. Under WAL a deferred transaction reads first and then
    // upgrades to a writer; if another writer committed in between, the upgrade fails with
    // SQLITE_BUSY straight away and `busy_timeout` does not cover it, so a push racing another
    // push surfaced as "database is locked" (400) instead of waiting its turn. Taking the write
    // lock up front makes the wait part of the normal timeout, and makes the head check below
    // hold until commit.
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let mut applied = 0usize;

    // A lock taken by another owner is checked under the same write lock that the bundle lands
    // under, before any object or ref is written.
    if let Some(check) = locked {
        if let Some(message) = check(&tx, b)? {
            return Err(Box::new(LockBlocked { message }));
        }
    }

    for (hash, content) in &b.objects {
        let expect = hash_content(content);
        if &expect != hash {
            return Err(bad(format!(
                "object {} fails its own hash check (got {})",
                hash, expect
            )));
        }
        put_object_whole(&tx, content)?;
    }

    // Binary objects, checked the same way: the hash is the contract and a payload that does not
    // reproduce it is refused rather than stored.
    for (hash, bytes) in &b.binaries {
        let expect = crate::store::hash_bytes(bytes);
        if &expect != hash {
            return Err(bad(format!(
                "object {} fails its own hash check (got {})",
                hash, expect
            )));
        }
        crate::store::put_object_bytes(&tx, bytes)?;
    }

    // A delta is resolved after the whole objects land, because its base is one of
    // them or another delta. Chain order is not known, so this runs in rounds: each
    // round applies whatever it can, and a delta whose base has not arrived waits for
    // the next one. A round that applies nothing means the bundle cannot be resolved,
    // which is refused rather than left half stored. Rebuilding the content and
    // checking it against its own hash is what makes this safe: a delta that does not
    // reproduce the expected object is an error, not something written under a hash
    // that lies about what it holds.
    let mut pending: Vec<(String, String, Vec<crate::store::delta::Op>)> = b.deltas.clone();
    while !pending.is_empty() {
        let mut progressed = false;
        let mut still: Vec<(String, String, Vec<crate::store::delta::Op>)> = Vec::new();
        for (hash, base, ops) in pending {
            let Ok(base_content) = get_object(&tx, &base) else {
                still.push((hash, base, ops));
                continue;
            };
            let content = crate::store::delta::apply(&base_content, &ops).ok_or_else(|| {
                bad(format!(
                    "delta for {} does not apply to its base {}",
                    hash, base
                ))
            })?;
            let expect = hash_content(&content);
            if expect != hash {
                return Err(bad(format!(
                    "object {} rebuilt from a delta fails its hash check (got {})",
                    hash, expect
                )));
            }
            put_object_whole(&tx, &content)?;
            progressed = true;
        }
        if !progressed {
            let names: Vec<String> = still.iter().map(|(h, _, _)| h.clone()).collect();
            return Err(bad(format!(
                "these objects arrive as deltas whose base is not in the bundle: {}",
                names.join(", ")
            )));
        }
        pending = still;
    }

    for c in &b.changesets {
        let exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM changesets WHERE id = ?1",
                params![c.id],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_some() {
            continue;
        }
        tx.execute(
            "INSERT INTO changesets(id, message, author, created_at, status, parent, parent2, branch, session, intent)
             VALUES(?1, ?2, ?3, ?4, 'committed', ?5, ?6, ?7, ?8, ?9)",
            params![
                c.id,
                c.message,
                c.author,
                c.created_at,
                c.parent,
                c.parent2,
                b.branch,
                c.session,
                c.intent
            ],
        )?;
        applied += 1;
    }

    for (path, ver, hash, cs, ts) in &b.versions {
        tx.execute(
            "INSERT OR IGNORE INTO file_versions(path, version, hash, changeset_id, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            params![path, ver, hash, cs, ts],
        )?;
    }

    for (cs, path, old, new) in &b.files {
        tx.execute(
            "INSERT OR IGNORE INTO changeset_files(changeset_id, path, old_hash, new_hash)
             VALUES(?1, ?2, ?3, ?4)",
            params![cs, path, old, new],
        )?;
    }

    // Record where a shallow bundle was cut. Without this every later check reports
    // the boundary as a missing parent, which is the difference between a deliberate
    // shallow history and a damaged one.
    if let Some(root) = &b.shallow_root {
        tx.execute(
            "INSERT OR IGNORE INTO shallow_roots(changeset_id, branch, created_at)
             VALUES(?1, ?2, ?3)",
            params![root, b.branch, now()],
        )?;
    }
    // The head tree is a reference in its own right. Recording it keeps an integrity
    // check from treating the objects behind the working tree as garbage.
    for (path, hash) in &b.snapshot {
        tx.execute(
            "INSERT OR REPLACE INTO snapshot_objects(path, hash) VALUES(?1, ?2)",
            params![path, hash],
        )?;
    }

    // The second door into `branches.name` (#439). `branch_create` is documented as the one every
    // writer goes through, and `decode` does not reject a branch name carrying control characters:
    // the bundle format escapes a newline into two characters on the wire, so the raw field is a
    // single token and `decode` accepts it, then `dec_str` restores the real newline. A hand-crafted
    // bundle therefore wrote a branch with a newline in its name into the receiving database.
    crate::cli::branch::check_branch_name(&b.branch)?;
    tx.execute(
        "INSERT INTO branches(name, head, created_at, from_branch) VALUES(?1, NULL, ?2, NULL)
         ON CONFLICT(name) DO NOTHING",
        params![b.branch, now()],
    )?;
    if move_branch {
        if let Some(head) = &b.head {
            let actual = branch_head(&tx, &b.branch)?;
            if !expect.matches(actual.as_deref()) {
                return Err(Box::new(HeadMoved {
                    message: format!(
                        "remote branch {} is at {} but this push was prepared against {}; pull first",
                        b.branch,
                        actual.as_deref().unwrap_or("-"),
                        expect.describe()
                    ),
                }));
            }
            // A push may only move a branch forward: the head it brings must contain the head the
            // branch has. When the caller stated no expectation it is not a push (clone, a local
            // apply), so the check stays out of its way and its behaviour is unchanged.
            if expect != HeadExpect::Any {
                if let Some(prev) = actual.as_deref() {
                    if head.as_str() != prev {
                        let reachable = crate::store::ancestors(&tx, head)?;
                        if !reachable.iter().any(|a| a == prev) {
                            return Err(Box::new(HeadMoved {
                                message: format!(
                                    "remote branch {} is at {} which this push does not contain; pull first",
                                    b.branch, prev
                                ),
                            }));
                        }
                    }
                }
            }
            crate::store::set_branch_head(&tx, &b.branch, head)?;
        }
    }

    tx.commit()?;
    Ok(applied)
}

/// Apply a bundle and move the branch head to it (clone and server receive).
pub fn apply_bundle(conn: &Connection, b: &Bundle) -> ZResult<usize> {
    apply_bundle_opts(conn, b, true)
}

/// Apply a bundle that arrived as a push. The branch head must still be what the pusher saw, and
/// the head it brings must contain it; both are checked in the writing transaction, so a failure
/// here left nothing behind. A refusal is a [HeadMoved] so the caller can answer 409.
///
/// `locked` runs inside that same transaction, before anything is written, and answers the first
/// path a live lock held by another owner blocks. Checking outside the transaction left a window in
/// which another owner could take the lock and the bundle still landed.
pub fn apply_bundle_checked(
    conn: &Connection,
    b: &Bundle,
    expect: HeadExpect<'_>,
    locked: LockCheck<'_>,
) -> ZResult<usize> {
    apply_bundle_guarded(conn, b, true, expect, Some(locked))
}

/// Normalise a user supplied remote into a filesystem path.
pub fn resolve_remote(url: &str) -> std::path::PathBuf {
    let s = url.strip_prefix("file://").unwrap_or(url);
    std::path::PathBuf::from(s)
}

/// Initialise a bare repository at `path` (just a repository directory with a db).
pub fn init_bare(path: &Path, branch: &str) -> ZResult<()> {
    let zf = repo_dir(path);
    fs::create_dir_all(&zf)?;
    let conn = open_db(path)?;
    init_schema(&conn)?;
    conn.execute(
        "INSERT OR IGNORE INTO branches(name, head, created_at, from_branch) VALUES(?1, NULL, ?2, NULL)",
        params![branch, now()],
    )?;
    Ok(())
}

/// Public base64 decode, used by HTTP Basic auth parsing.
pub fn decode_base64_str(s: &str) -> Option<Vec<u8>> {
    dec_base64(s)
}

/// Keep only the newest `depth` changesets of an already built bundle.
///
/// A bucket holds one object for the whole branch, so a shallow clone cuts what it
/// received rather than asking for less. Two things have to survive the cut:
///
/// The head snapshot, because the changesets that created the older files are exactly
/// what is being removed, and without it the working tree comes back with 5 files out
/// of 200.
///
/// Every delta base, because a delta whose base is gone cannot be resolved. The set of
/// wanted objects is grown until it stops growing, since a base can itself be a delta.
pub fn truncate_bundle(b: &Bundle, depth: usize) -> ZResult<Bundle> {
    // Depth 0 is "just the head", and it used to mean "everything" here.
    //
    // The two cutters sit on different transports: a server cuts before sending
    // (`build_bundle_with_depth`), and a receiver cuts what it already has (`truncate_bundle`, for a
    // local or S3 remote where there is no server to ask). So `clone --depth 0` over HTTP fetched one
    // changeset and over a local path fetched the whole history, with nothing to say which had
    // happened (#443).
    //
    // `max(1)`, not `depth + 1`: `--depth N` means N changesets on every other value, and changing
    // that to keep the head plus N would have made `--depth 1` fetch two. Only the zero case was
    // inconsistent, so only the zero case moves.
    let depth = depth.max(1);
    if b.changesets.len() <= depth {
        return Ok(b.clone());
    }
    let mut out = b.clone();
    let cut = out.changesets.len() - depth;
    let root = out.changesets[cut].id.clone();
    let keep: HashSet<String> = out.changesets[cut..].iter().map(|c| c.id.clone()).collect();
    out.changesets = out.changesets.split_off(cut);
    out.versions.retain(|(_, _, _, cs, _)| keep.contains(cs));
    out.files.retain(|(cs, _, _, _)| keep.contains(cs));

    // Seeds: what the surviving rows name, plus the whole head snapshot.
    let mut wanted: HashSet<String> = HashSet::new();
    for (_, _, hash, _, _) in &out.versions {
        wanted.insert(hash.clone());
    }
    for (_, _, _, new) in &out.files {
        if let Some(h) = new {
            wanted.insert(h.clone());
        }
    }
    let snap_hashes: HashSet<String> = out.snapshot.iter().map(|(_, h)| h.clone()).collect();
    wanted.extend(snap_hashes.iter().cloned());

    // Keep only the deltas worth keeping, then walk the bases they depend on. A base can
    // itself be a delta, so the walk repeats until nothing new is pulled in. Leaving this
    // out produced a bundle whose delta pointed at an object the cut had removed.
    out.deltas
        .retain(|(h, _, _)| wanted.contains(h) || snap_hashes.contains(h));
    loop {
        let mut add: Vec<String> = Vec::new();
        for (h, base, _) in &out.deltas {
            if wanted.contains(h) {
                add.push(base.clone());
            }
        }
        let mut grew = false;
        for a in add {
            if wanted.insert(a.clone()) {
                grew = true;
                // A newly wanted object may exist as a delta; bring it back in.
                for (h2, _, _) in &b.deltas {
                    if h2 == &a && !out.deltas.iter().any(|(x, _, _)| x == h2) {
                        if let Some(d) = b.deltas.iter().find(|(x, _, _)| x == h2) {
                            out.deltas.push(d.clone());
                        }
                    }
                }
            }
        }
        if !grew {
            break;
        }
    }

    out.objects.retain(|(h, _)| wanted.contains(h));
    out.hashes = wanted.iter().cloned().collect();
    out.hashes.sort();

    let carried: HashSet<String> = out
        .objects
        .iter()
        .map(|(h, _)| h.clone())
        .chain(out.deltas.iter().map(|(h, _, _)| h.clone()))
        .collect();
    let missing: Vec<&String> = snap_hashes.difference(&carried).collect();
    if !missing.is_empty() {
        return Err(bad(format!(
            "a shallow cut needs {} object(s) the bundle did not carry, so this remote cannot be cloned shallow",
            missing.len()
        )));
    }

    out.shallow_root = Some(root);
    Ok(out)
}

#[cfg(test)]
mod tests;
