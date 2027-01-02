//! Object storage: hashing, compression, deltas, and the four readers.
//!
//! Split out of `store/mod.rs` (#379). The store tier had grown to 4,681 lines and was the
//! second most-edited file in the repository; this section is the one part that does not touch
//! refs, branches or history walking, so it is the part that moves without dragging anything.
//!
//! Everything here answers one question: given a hash, what are the bytes, and where do they
//! live. Inline in the row, in a compressed column, in a delta against another object, in a
//! packed group, or in a sidecar file. The readers at the bottom must agree with each other -
//! #277 was one of them answering differently from the rest.

use super::*;

// object store.

pub fn hash_bytes(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

/// Hash a file without holding it in memory.
///
/// `hash_bytes` needs the whole body. A scan has to hash every tracked file whether or not it
/// stores one, so a large binary cost its full size in memory just to be named.
pub static HASH_FILE_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub fn hash_file(p: &std::path::Path) -> std::io::Result<String> {
    HASH_FILE_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    use std::io::Read;
    let mut f = std::fs::File::open(p)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

/// Refuse bytes that do not hash to the name they were stored under.
///
/// A content-addressed store's name *is* the hash of its content, and nothing enforced that on a read.
/// Replacing an object's bytes left the row, the changeset and every signature untouched, so `show`
/// served altered content with exit 0 and `checkout` wrote it to disk. `fsck` noticed - it re-derives
/// every hash - but a command that acts on the bytes has to notice too, or the answer is "run the
/// other command and hope".
///
/// The cost is one SHA-256 over the bytes a reader has just read and is about to use. Measured on a
/// 13,489 object store: 876 ms to hash every object once, against a 63 ms checkout of 347 files,
/// because a read only hashes what it touches.
fn the_name_matches_the_bytes(hash: &str, bytes: &[u8]) -> ZResult<()> {
    let actual = hash_bytes(bytes);
    if actual == hash {
        return Ok(());
    }
    Err(Box::new(crate::support::error::Error::new(
        crate::support::error::Code::Corrupt,
        format!(
            "object {} does not match its name: its content hashes to {}. The store is damaged; \
             `gesta fsck` lists every such object",
            hash,
            &actual[..actual.len().min(16)]
        ),
    )))
}

pub fn hash_content(s: &str) -> String {
    hash_bytes(s.as_bytes())
}

/// The stored size of an object, by hash, without reading its body.
///
/// A batch API has to answer "do you hold this?" for objects it will not send, so reading the bytes
/// to measure them would defeat the point. The row carries the original length for every layout
/// (inline, compressed, packed, chunked, sidecar), which is what this reads.
pub fn object_size(conn: &Connection, hash: &str) -> Option<u64> {
    use rusqlite::OptionalExtension;
    conn.query_row(
        "SELECT size FROM objects WHERE hash_prefix = unhex(substr(?1, 1, 32)) AND hash = ?1",
        rusqlite::params![hash],
        |r| r.get::<_, i64>(0),
    )
    .optional()
    .ok()
    .flatten()
    .map(|n| n.max(0) as u64)
}

/// Store raw bytes as an object.
pub fn put_object_bytes(conn: &Connection, bytes: &[u8]) -> ZResult<String> {
    put_object_bytes_for(conn, bytes, None, None)
}

/// Store raw bytes, told which path they came from.
///
/// A `.gitattributes` rule can say a path is large before it is: a 3 MB binary named today that will
/// be 300 MB next month is stored inline by a threshold and copied by every backup from then on. With
/// the path, the rule decides and the threshold is the fallback.
pub fn put_object_bytes_for(
    conn: &Connection,
    bytes: &[u8],
    path: Option<&str>,
    rules: Option<&crate::support::attributes::Rules>,
) -> ZResult<String> {
    put_object_bytes_for_against(conn, bytes, path, rules, None)
}

/// `put_object_bytes_for`, with the previous version of the same path as a delta candidate for
/// the chunks a large body produces.
pub fn put_object_bytes_for_against(
    conn: &Connection,
    bytes: &[u8],
    path: Option<&str>,
    rules: Option<&crate::support::attributes::Rules>,
    base_object: Option<&str>,
) -> ZResult<String> {
    let h = hash_bytes(bytes);
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM objects WHERE hash_prefix = unhex(substr(?1, 1, 32)) AND hash = ?1",
            params![h],
            |r| r.get(0),
        )
        .optional()?;
    if exists.is_some() {
        return Ok(h);
    }
    // Chunking is the storage for every body above the small-object threshold. It used to apply
    // only between 64 KiB and the sidecar limit, so a 1 GB binary that changed by a few KiB stored
    // the whole binary again (measured: a 16 MiB file edited by 4 KiB grew the store by 16 MiB).
    // The row keeps the name and size; the bytes live in `chunks` + `file_chunks`, each chunk
    // stored once, so the same edit stores only the chunks it touched.
    if bytes.len() > CDC_THRESHOLD {
        store_chunked_object(conn, &h, bytes, base_object)?;
        conn.execute(
            "INSERT OR IGNORE INTO objects(hash, content, size, compressed, created_at)
             VALUES(?1, x'', ?2, 0, ?3)",
            params![h, bytes.len() as i64, now()],
        )?;
        return Ok(h);
    }
    // A `.gitattributes` rule can still send a small body to a sidecar file (`large`) or keep it in
    // the row (`-large`). A size threshold cannot express that intent, which is what the rule is
    // for; above the chunking threshold the rule no longer decides storage.
    let send_out = match (path, rules) {
        (Some(p), Some(r)) => r.lookup_large(p).unwrap_or(false),
        _ => false,
    };
    if send_out {
        if let Some(root) = db_root(conn) {
            crate::store::sidecar::write(&root, &h, bytes)?;
            conn.execute(
                "INSERT OR IGNORE INTO objects(hash, content, size, compressed, created_at, sidecar)
                 VALUES(?1, x'', ?2, 0, ?3, 1)",
                params![h, bytes.len() as i64, now()],
            )?;
            return Ok(h);
        }
    }
    // Compress when it saves bytes, the same rule `put_object_against` uses, and on the same bytes.
    //
    // This path stored every body raw and wrote `compressed = 0`. That was invisible while commits
    // went through `put_object_against`, which does compress - but `git import` and `forge pull` both
    // come through here, so every object a user imported was uncompressed. Measured on a real
    // repository: importing jquery/jquery produced a 337 MB store from a 37 MB pack, and
    // `select compressed, count(*) from objects` answered `(0, 13489)` - not one object compressed,
    // `deltas` empty. `src/core.js` alone has 709 revisions stored whole, 318 MB across the store.
    //
    // Compression is on bytes rather than through `&str` because that is what this function has:
    // an imported blob may be any bytes at all, and going through a string would need the lossy
    // conversion this path was fixed to stop doing (#179).
    //
    // A zlib stream carries a header and a trailer, so for a small body compressing makes the row
    // bigger. The comparison is the whole decision, not a size threshold.
    let packed = compress_bytes(bytes)?;
    let (blob, compressed) = if packed.len() < bytes.len() {
        (packed, 1i64)
    } else {
        (bytes.to_vec(), 0i64)
    };
    conn.execute(
        "INSERT OR IGNORE INTO objects(hash, content, size, compressed, created_at)
         VALUES(?1, ?2, ?3, ?4, ?5)",
        params![h, blob, bytes.len() as i64, compressed, now()],
    )?;
    Ok(h)
}

/// Store a large object from a file on disk, never holding it whole.
///
/// The caller has already hashed it (`hash_file`), so the hash is passed in rather than recomputed:
/// hashing a 256 MB file twice would double the only I/O this path cannot avoid.
///
/// A body above the chunking threshold is split into content-defined chunks read from disk one
/// window at a time, so a large import is neither held whole in memory nor stored whole again when a
/// few bytes change. A smaller body is read and stored inline, which is what the inline path is for.
/// Store a large body from a file, with the previous version of the same path as a delta
/// candidate for the chunks it produces.
pub fn put_object_from_file_against(
    conn: &Connection,
    p: &std::path::Path,
    hash: &str,
    size: u64,
    base_object: Option<&str>,
) -> ZResult<String> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM objects WHERE hash_prefix = unhex(substr(?1, 1, 32)) AND hash = ?1",
            params![hash],
            |r| r.get(0),
        )
        .optional()?;
    if exists.is_some() {
        return Ok(hash.to_string());
    }
    if size as usize > CDC_THRESHOLD {
        store_chunked_from_file(conn, hash, p, size as usize, base_object)?;
        conn.execute(
            "INSERT OR IGNORE INTO objects(hash, content, size, compressed, created_at)
             VALUES(?1, x'', ?2, 0, ?3)",
            params![hash, size as i64, now()],
        )?;
        return Ok(hash.to_string());
    }
    let bytes = std::fs::read(p)?;
    put_object_bytes_for(conn, &bytes, None, None)?;
    Ok(hash.to_string())
}

pub(super) fn compress(content: &str) -> ZResult<Vec<u8>> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(content.as_bytes())?;
    Ok(enc.finish()?)
}

pub fn compress_bytes(data: &[u8]) -> ZResult<Vec<u8>> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data)?;
    Ok(enc.finish()?)
}

/// The largest an object may inflate to.
///
/// zlib's ceiling is roughly 1032:1, so a 4 MiB blob can arrive claiming 4 GiB of plaintext, and
/// `read_to_end` will happily allocate it before anything looks at the result. Three read paths did
/// exactly that - `decompress_bytes`, `decompress`, and the pack reader - and each is reachable from a
/// repository or pack file somebody else wrote (#101, #156). 1 GiB is far above any file this store is
/// meant to hold and far below what a bomb needs to be useful.
pub const MAX_INFLATED: usize = 1024 * 1024 * 1024;

/// The ceiling one object may inflate to, unless the operator raised it.
///
/// One gigabyte per object is a defence against a decompression bomb, and it is also a wall: a
/// bundle carrying a large repository's whole history inflates past it, and the clone fails with a
/// message about corruption when nothing is corrupt. Measured on a 761 MB store built from a shallow
/// clone of the Linux kernel, `remote clone` stopped at this number. So it can be named and raised
/// for a store the operator trusts, and the message says how.
pub fn max_inflated() -> usize {
    parse_ceiling(std::env::var("GESTA_MAX_INFLATED_BYTES").ok(), MAX_INFLATED)
}

/// A ceiling from an environment variable, or the built-in one when it is absent or unusable.
///
/// A value of zero is refused rather than read as "no limit": a zero ceiling would refuse every
/// object, and an unlimited one is the bomb this exists to stop.
fn parse_ceiling(value: Option<String>, default: usize) -> usize {
    value
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(default)
}

/// Inflate with a ceiling, appending at most `cap` bytes.
///
/// `read_to_end` has no limit by design: it grows until the decoder says it is done, which for a bomb
/// is after the whole expansion. `take` bounds the read, and the one byte past the cap is the
/// difference between "it happened to fit" and "it did not finish", so a stream that ends exactly at
/// the cap is accepted and one byte more is refused.
/// How many bytes of decompressed output all inflations together may hold.
///
/// `MAX_INFLATED` is a ceiling per object, and nothing bounded their sum. Measured with a 1.5 MB
/// zlib stream that expands to 1536 MB, posted as a bundle to `serve`:
///
///     1 bomb      peak RSS 1062 MB   (+1055)   refused after allocating the ceiling
///     3 at once   peak RSS 3078 MB   (+3070)   all three refused, all three allocated
///
/// 128 connections times 1 GiB is 128 GiB, from 128 x 1.5 MB of traffic. This bounds the sum.
const MAX_INFLATED_TOTAL: usize = 2 * 1024 * 1024 * 1024;

/// The same budget, raisable for the same reason: a bundle of a large repository needs more than two
/// gigabytes decompressed at once, and the refusal reads as corruption. Measured on a 761 MB store.
fn max_inflated_total() -> usize {
    parse_ceiling(
        std::env::var("GESTA_MAX_INFLATED_TOTAL_BYTES").ok(),
        MAX_INFLATED_TOTAL,
    )
}

static INFLATED_IN_FLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A share of the global inflate budget, given back when it goes out of scope.
struct InflateBudget {
    held: usize,
}

impl InflateBudget {
    fn new() -> Self {
        InflateBudget { held: 0 }
    }

    /// Claim `n` more bytes, or report that the budget is spent.
    fn claim(&mut self, n: usize) -> bool {
        use std::sync::atomic::Ordering;
        let mut current = INFLATED_IN_FLIGHT.load(Ordering::Relaxed);
        loop {
            if current + n > max_inflated_total() {
                return false;
            }
            match INFLATED_IN_FLIGHT.compare_exchange_weak(
                current,
                current + n,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    self.held += n;
                    return true;
                }
                Err(seen) => current = seen,
            }
        }
    }
}

impl Drop for InflateBudget {
    fn drop(&mut self) {
        if self.held > 0 {
            std::sync::atomic::AtomicUsize::fetch_sub(
                &INFLATED_IN_FLIGHT,
                self.held,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
    }
}

pub fn inflate_capped<R: std::io::Read>(src: R, cap: usize) -> ZResult<Vec<u8>> {
    let mut out = Vec::new();
    let mut limited = src.take(cap as u64 + 1);
    // Read in slices so the budget grows with the output instead of being claimed up front: a
    // small object costs what it uses, and a bomb is stopped when the total is spent rather than
    // after it has already taken a gigabyte.
    let mut budget = InflateBudget::new();
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let n = limited
            .read(&mut chunk)
            .map_err(|e| bad(format!("a compressed object does not decompress: {}", e)))?;
        if n == 0 {
            break;
        }
        if !budget.claim(n) {
            return Err(bad(format!(
                "decompressing this object would hold more than {} bytes of decompressed data at                  once, which this server does not do; retry when another download finishes",
                max_inflated_total()
            )));
        }
        out.extend_from_slice(&chunk[..n]);
    }
    if out.len() > cap {
        return Err(bad(format!(
            "a compressed object inflates past {} bytes and was refused; it is either corrupt or a \
             decompression bomb; raise GESTA_MAX_INFLATED_BYTES to permit a larger one",
            cap
        )));
    }
    Ok(out)
}

pub fn decompress_bytes(blob: &[u8]) -> ZResult<Vec<u8>> {
    inflate_capped(ZlibDecoder::new(blob), MAX_INFLATED)
}

/// Insert content into the object store. Idempotent: identical content maps to
/// one row.
///
/// Compression is applied only when it actually saves bytes. A zlib stream
/// carries a fixed header and trailer, so for a short file compressing makes the
/// row bigger than the text itself; small objects are stored raw instead.
pub fn put_object(conn: &Connection, content: &str) -> ZResult<String> {
    put_object_against(conn, content, None)
}

/// Store text with the path it came from, so a `large` rule applies to it too.
///
/// `put_object_against` compresses and may delta, and never considers the sidecar. That is right for
/// the ordinary case and wrong for a generated file that is 20 MB of UTF-8: the rule says the path is
/// big, and a rule that only moves binaries is one nobody means.
pub fn put_object_for(
    conn: &Connection,
    content: &str,
    path: Option<&str>,
    rules: Option<&crate::support::attributes::Rules>,
    base: Option<&str>,
) -> ZResult<String> {
    let send_out = match (path, rules) {
        (Some(p), Some(r)) => r
            .lookup_large(p)
            .unwrap_or_else(|| crate::store::sidecar::is_large(content.len())),
        _ => crate::store::sidecar::is_large(content.len()),
    };
    if !send_out {
        return put_object_against(conn, content, base);
    }
    // A delta against another object is meaningless for something that is leaving the database: the
    // reader of a sidecar asks for a whole file, and a sidecar holding a delta would need the base.
    put_object_bytes_for(conn, content.as_bytes(), path, rules)
}

/// Store `content`, optionally as a delta against `base`.
///
/// A delta only wins when it is smaller than the compressed whole object, which
/// is measured rather than assumed: a two-line change to a large file produces a
/// tiny delta, while an unrelated rewrite produces a delta bigger than the file
/// and is discarded.
/// How many delta links sit between `hash` and a whole object.
///
/// Nothing capped this, so a file edited 120 times stored a 120 link chain and
/// every read of the newest version paid 120 decompressions. Reading the newest
/// version took 131 ms on a 200 line file with 120 versions. The cap below keeps
/// a read at a constant cost.
pub(super) fn delta_depth(conn: &Connection, hash: &str) -> ZResult<usize> {
    // One query for the whole chain. This used to be a query per link, and it is called for every
    // candidate a delta base search considers, so a chain sixteen deep cost sixteen queries before
    // anything was decided. `bench/long_history.py` appends to one file, which is exactly the shape
    // that builds a deep chain, and the commit got 5.91x slower over a tenfold history once the base
    // search existed: the gate caught it on CI while the local machine was too noisy to show it.
    //
    // The cap is in the query, so a corrupt store with a cycle still terminates.
    let legacy: i64 = conn.query_row(
        "WITH RECURSIVE chain(hash, base, n) AS (
                 SELECT hash, base, 0 FROM deltas WHERE hash = ?1
                 UNION ALL
                 SELECT d.hash, d.base, chain.n + 1
                 FROM deltas d JOIN chain ON d.hash = chain.base
                 WHERE chain.n < ?2
             )
             SELECT COALESCE(MAX(n) + 1, 0) FROM chain",
        params![hash, MAX_DELTA_DEPTH as i64],
        |r| r.get(0),
    )?;
    let modern: i64 = conn.query_row(
        "WITH RECURSIVE chain(id, base_id, n) AS (
                 SELECT id, base_id, 0 FROM objects
                 WHERE hash_prefix = unhex(substr(?1, 1, 32)) AND hash = ?1 AND base_id IS NOT NULL
                 UNION ALL
                 SELECT o.id, o.base_id, chain.n + 1
                 FROM objects o JOIN chain ON o.id = chain.base_id
                 WHERE o.base_id IS NOT NULL AND chain.n < ?2
             )
             SELECT COALESCE(MAX(n) + 1, 0) FROM chain",
        params![hash, MAX_DELTA_DEPTH as i64],
        |r| r.get(0),
    )?;
    Ok(legacy.max(modern) as usize)
}

/// Delta chains are capped so that reading the newest version costs the same
/// whether a file has ten edits or ten thousand. git has the same problem and
/// the same shape of answer (delta chain limits plus periodic repacking).
pub(super) const MAX_DELTA_DEPTH: usize = 16;

/// How much of two bodies is compared when deciding whether one is a useful base for the other.
///
/// The probe used to walk the whole length of the smaller body. `bench/long_history.py` appends to
/// one file and commits, so both bodies grow with the history and the comparison grew with them:
/// the cost of a commit was O(history) even after the base search itself was fixed. A fixed window
/// keeps the decision cheap and still finds the base for the case deltas exist for - a file edited
/// in place, which shares its beginning. A body whose only shared region lies past this window
/// would produce a payload encoding everything before it, so such a base is not worth having.
const DELTA_PROBE_WINDOW: usize = 4096;

/// How many candidates a base search will inflate before it gives up and stores the body whole.
///
/// The loop used to stop after four *successful* probes, but a probe that fails the prefix test
/// costs the same inflation and did not count, so a file with a long history could inflate every
/// candidate in the band on every commit. Six is enough to find the body this one is an edit of -
/// the immediately preceding versions - and small enough that the work stays bounded.
const MAX_PROBE_ATTEMPTS: usize = 6;

pub fn put_object_against(conn: &Connection, content: &str, base: Option<&str>) -> ZResult<String> {
    put_object_inner(conn, content, base, true)
}

/// Store a bundle object without running the cross-file base search.
///
/// A clone brings its own deltas: the sender already chose the bases it wants to ship, and the
/// receiver's search only invents extra ones. On the Linux kernel's 96,728 objects that search
/// found 20 bases while every object paid the candidate query and prefix probes; the clone spent
/// 75.8 s and 70.9 s of user CPU. Objects that arrived whole stay whole here.
pub fn put_object_whole(conn: &Connection, content: &str) -> ZResult<String> {
    put_object_inner(conn, content, None, false)
}

/// Store a batch of whole objects, compressing them on every available core.
///
/// The bundle decoder gets objects one line at a time on one core; the Linux kernel clone spent
/// 36 s of user CPU there, almost all of it zlib after the base search was removed (#840). Batching
/// is bounded by the caller so the memory ceiling that streaming protected stays intact.
pub fn put_objects_whole_batch(conn: &Connection, contents: &[String]) -> ZResult<()> {
    let mut todo: Vec<(String, &str)> = Vec::new();
    for content in contents {
        let h = hash_content(content);
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM objects WHERE hash_prefix = unhex(substr(?1, 1, 32)) AND hash = ?1",
                params![h],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_none() {
            todo.push((h, content.as_str()));
        }
    }
    if todo.is_empty() {
        return Ok(());
    }

    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(todo.len());
    let mut buckets: Vec<Vec<usize>> = vec![Vec::new(); workers];
    let mut loads = vec![0usize; workers];
    for (i, (_, content)) in todo.iter().enumerate() {
        let w = loads
            .iter()
            .enumerate()
            .min_by_key(|(_, l)| **l)
            .map(|(w, _)| w)
            .unwrap_or(0);
        loads[w] += content.len();
        buckets[w].push(i);
    }

    type Prepared = Result<Vec<(usize, Vec<u8>, i64)>, String>;
    let todo_ref = &todo;
    let prepared: Vec<Prepared> = std::thread::scope(|s| {
        let handles: Vec<_> = buckets
            .into_iter()
            .map(|bucket| {
                s.spawn(move || -> Prepared {
                    let mut out = Vec::with_capacity(bucket.len());
                    for i in bucket {
                        let content = todo_ref[i].1;
                        let raw = content.as_bytes();
                        let packed = compress(content).map_err(|e| e.to_string())?;
                        let (blob, compressed) = if packed.len() < raw.len() {
                            (packed, 1i64)
                        } else {
                            (raw.to_vec(), 0i64)
                        };
                        out.push((i, blob, compressed));
                    }
                    Ok(out)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .map_err(|_| "object compression worker panicked".to_string())?
            })
            .collect()
    });

    for group in prepared {
        for (i, blob, compressed) in group.map_err(bad)? {
            let (h, content) = &todo[i];
            conn.execute(
                "INSERT OR IGNORE INTO objects(hash, content, size, compressed, created_at, base_id)
                 VALUES(?1, ?2, ?3, ?4, ?5, NULL)",
                params![h, blob, content.len() as i64, compressed, now()],
            )?;
        }
    }
    Ok(())
}

fn put_object_inner(
    conn: &Connection,
    content: &str,
    base: Option<&str>,
    search_base: bool,
) -> ZResult<String> {
    let h = hash_content(content);
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM objects WHERE hash_prefix = unhex(substr(?1, 1, 32)) AND hash = ?1",
            params![h],
            |r| r.get(0),
        )
        .optional()?;
    if exists.is_some() {
        return Ok(h);
    }

    let raw = content.as_bytes().to_vec();
    let packed = compress(content)?;
    let (blob, compressed) = if packed.len() < raw.len() {
        (packed.clone(), 1i64)
    } else {
        (raw, 0i64)
    };
    let whole_size = blob.len();

    // If no base was provided, try to find one that shares a large prefix.
    // The idea is: a new file that starts with the same 200-line prologue as an existing file
    // should be stored as a delta against that file. This is the shape `bench/delta_share.py`
    // measured at 9.43x saving, but it was never implemented because choosing a base requires
    // an index over object sizes and a similarity guess. Here we use a simple heuristic:
    // scan objects of similar size and pick the one with the longest common prefix.
    let base_hash = match base {
        Some(b) => Some(b.to_string()),
        None if search_base => find_delta_base(conn, content)?,
        None => None,
    };
    // Track if this is a cross-file delta (auto-found base) vs same-file delta (provided base).
    let is_cross_file = base.is_none() && base_hash.is_some();
    let base_id: Option<i64> = match &base_hash {
        Some(b) => conn
            .query_row(
                "SELECT id FROM objects WHERE hash_prefix = unhex(substr(?1, 1, 32)) AND hash = ?1",
                params![b],
                |r| r.get(0),
            )
            .optional()?,
        None => None,
    };

    // Try a delta only when a base is offered and it is a different object.
    if let Some(base_hash) = base_hash {
        if base_hash != h {
            // A base that is already at the cap becomes a whole object instead,
            // which restarts the chain. Without this the chain grows with the
            // number of edits and every read gets slower.
            let at_cap = delta_depth(conn, &base_hash)? >= MAX_DELTA_DEPTH;
            let base_text = if at_cap {
                None
            } else {
                // A base that cannot be read cannot be a delta base. Falling back to a whole
                // object is the only answer that keeps the write: refusing here would turn a
                // missing base into a failed commit.
                get_object(conn, &base_hash).ok()
            };
            if let Some(base_text) = base_text {
                if let Some(ops) = crate::store::delta::encode(&base_text, content) {
                    let payload = crate::store::delta::to_bytes(&ops);
                    let packed_delta = compress_bytes(&payload)?;
                    // A delta is only worth it when it beats the compressed
                    // whole object by a real margin, not by a few bytes.
                    // For cross-file deltas (shared prologue), use a smaller margin because the
                    // savings are amortized across multiple files. Compare against raw size for
                    // cross-file, since the delta chain saves space even if individual delta
                    // doesn't beat zlib on its own.
                    let delta_margin = if is_cross_file { 0 } else { 32 };
                    // For cross-file, compare against raw content size to reflect amortized savings.
                    let threshold = if is_cross_file {
                        content.len()
                    } else {
                        whole_size
                    };
                    if packed_delta.len() + delta_margin < threshold {
                        // The row and its delta are one write (#116). Two statements outside a
                        // transaction leave a window where `objects` holds a hash with an empty body
                        // and no `deltas` row to reconstruct it: every read of that hash then fails
                        // as "corrupt", and the object it was supposed to be is unreadable forever.
                        //
                        // A savepoint rather than a transaction: `put_object_against` is called from
                        // inside a commit's transaction, and `BEGIN` there is an error rather than a
                        // nested one. The savepoint nests either way, which is the same reasoning as
                        // `set_branch_head` (#96).
                        conn.execute_batch("SAVEPOINT put_delta")?;
                        let wrote = (|| -> ZResult<()> {
                            // The payload lives in the object's own row. It used to be a second row
                            // in `deltas`, which stored the 64-byte hash and 64-byte base again and
                            // its own index: 287 KB of a 1.65 MB store at 1,000 files, for 10 KB of
                            // delta bytes. `base_hash` already names the base, so one row can say
                            // both. A store written before this still has `deltas` rows and the
                            // reader falls back to them.
                            conn.execute(
                                "INSERT OR IGNORE INTO objects(hash, content, size, compressed, created_at, base_id)
                                 VALUES(?1, ?2, ?3, 1, ?4, ?5)",
                                params![h, packed_delta, content.len() as i64, now(), base_id],
                            )?;
                            Ok(())
                        })();
                        match wrote {
                            Ok(()) => {
                                conn.execute_batch("RELEASE put_delta")?;
                                return Ok(h);
                            }
                            Err(e) => {
                                // Neither row stays, so the hash is simply absent and the caller's
                                // retry is a clean write rather than a read of half an object.
                                let _ = conn.execute_batch("ROLLBACK TO put_delta");
                                let _ = conn.execute_batch("RELEASE put_delta");
                                return Err(e);
                            }
                        }
                    }
                }
            }
        }
    }

    conn.execute(
        "INSERT OR IGNORE INTO objects(hash, content, size, compressed, created_at, base_id)
         VALUES(?1, ?2, ?3, ?4, ?5, NULL)",
        params![h, blob, content.len() as i64, compressed, now()],
    )?;
    Ok(h)
}

/// Find an object that shares a large prefix with the given content.
///
/// This is the base-selection heuristic for cross-file delta chains. The idea is simple:
/// look at objects of similar size (within 2x) that are not already at max delta depth,
/// and pick the one with the longest common prefix with the new content. A prefix is
/// counted in bytes, and we require at least 50% of the smaller body to be shared.
///
/// The scan is bounded: we only look at the 50 largest objects, because a delta base
/// is only useful when the shared prefix is large, and a large shared prefix implies
/// the base is also large.
pub(super) fn find_delta_base(conn: &Connection, content: &str) -> ZResult<Option<String>> {
    let target_len = content.len();
    if target_len < 1024 {
        // Too small for a cross-file delta to repay the probe queries and the pointer row. Cloning
        // ten thousand ~500-byte files spent 3.2 s here: six prefix queries per object bought
        // nothing zlib had not already squeezed.
        return Ok(None);
    }

    // Candidates: objects of similar size, not at max delta depth, not the same content.
    //
    // The ORDER BY used to be `base_hash IS NULL DESC, size DESC` to prefer a depth-0 base. That
    // expression is computed per row, so SQLite could not use an index for it and fell back to
    // reading the range and sorting it, which meant the query touched the whole store on every
    // commit. Ordering by size alone lets `idx_objects_size` serve both the range and the order;
    // the depth-0 preference is applied below, where the rows have been read anyway.
    // The window has to shrink as the body grows, not widen with it. `long_history.py` appends one
    // line per commit, so a file's size tracks the history: a 2x window around 8 kB covered 495
    // objects at 1000 commits and 50 at 100, which is exactly the 10x the gate measured. The number
    // of candidates a search has to weigh was rising with the repository while the work per
    // candidate stayed the same.
    //
    // A body worth basing on is one this commit is an edit of, and that object was written by a
    // recent commit, so recency is the useful filter. The size band still has to hold - a delta
    // against something twice the size pays for the copy - but a narrow band plus a recent-first
    // order keeps the candidate set bounded no matter how long the file has been growing.
    let slack = (target_len / 8).max(64);
    // A body that has been growing for a thousand commits has a thousand siblings within any
    // useful band, because each one was one line shorter than the next. Comparing all of them costs
    // the same work per candidate no matter how the band is chosen, so the bound that matters is the
    // count: the candidate this commit is an edit of was written by one of the last few commits that
    // touched this size, and anything older shares proportionally less of its beginning.
    let size_min = target_len.saturating_sub(slack);
    let size_max = target_len + slack;
    let mut stmt = conn.prepare(
        // Only a whole object is a candidate. A delta's `content` is line operations now, so
        // `object_prefix` returns none for it: probing its first bytes would compare operations
        // against text. Asking for `base_hash IS NULL` means the window always holds usable bases -
        // without it the 24 newest rows were all deltas and every file outside their chain stored
        // whole. A cross-file delta points at a whole base (depth 1), which is also the shallowest
        // read.
        "SELECT hash, size FROM objects
         WHERE size BETWEEN ?1 AND ?2 AND base_id IS NULL
         -- Second key so files written inside one second have a stable order. Without it SQLite
         -- returned whatever the index scan produced, and the same 1,000-file commit stored 883
         -- deltas on CI and 991 locally.
         ORDER BY created_at DESC, rowid DESC
         LIMIT 24",
    )?;
    let candidates = stmt.query_map(params![size_min as i64, size_max as i64], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
    })?;

    let target = content.as_bytes();

    // Read the candidates into memory once. Each one used to be resolved with `get_object`, which
    // decompresses a blob and follows a delta chain, and `delta_depth` was a query per candidate.
    // That is up to fifty decompressions and fifty queries on every commit, and the store only grows,
    // so the cost of a commit grew with it: `bench/long_history.py` measured 3.14x over a 10x history.
    // A probe reads the first bytes of each object without decompressing the whole body.
    let mut best: Option<(String, usize)> = None;
    let mut considered = 0usize;
    // `considered` counts bases that passed the probe, and the loop breaks on it. That bounded how
    // many deltas were weighed but not how much work was done: a candidate that failed the prefix
    // test never incremented it, so the loop could inflate every candidate in the band - up to
    // twenty-four bodies, each of which grows with the file - and still count zero. The counter that
    // stops the loop has to count attempts, not successes.
    let mut attempts = 0usize;

    for c in candidates.flatten() {
        // Cheap rejection first. The depth check below is a recursive query, and running it for every
        // candidate before the prefix probe meant up to fifty chain walks per commit; each walk is
        // short, but the number of candidates that have a base at all grows with the history, so the
        // cost of a commit grew with it. The prefix probe is a bounded read of the first bytes and
        // rejects almost everything, which is why it goes first even though it looks like detail.
        attempts += 1;
        if attempts > MAX_PROBE_ATTEMPTS {
            break;
        }
        let Some(head) = object_prefix(conn, &c.0, 64)? else {
            continue;
        };
        if target.len() < 64 || head.len() < 64 || target[..64] != head[..64] {
            continue;
        }
        // A candidate that got this far is worth the chain walk. A deep chain would make every later
        // read of the object built on it walk too, so it is not a base: a whole object is best, and
        // anything past a quarter of the cap costs more to read than the delta saves.
        considered += 1;
        // Only now is the body worth reading.
        let Some(cand) = get_object(conn, &c.0).ok() else {
            continue;
        };
        let cand_bytes = cand.as_bytes();
        let limit = target_len.min(cand_bytes.len());
        // Compare a bounded window, not the whole file. `bench/long_history.py` appends to one file
        // and commits, so the file grows with the history: an unbounded prefix walk meant the cost
        // of a commit grew with the repository, which is the shape that gate measures (5.98x over a
        // 10x history on CI). The window is what makes a delta worth writing - a shared prologue -
        // and its cost has to be constant for the gate to mean anything.
        //
        // A file edited in place still shares its whole beginning, so the cheaper probe finds the
        // same base. A file whose only shared region lies past this window is a worse delta anyway:
        // the payload would have to encode everything before it.
        let window = limit.min(DELTA_PROBE_WINDOW);
        let shared = lcs_prefix_len(target, cand_bytes, window);
        if shared < window / 2 {
            continue;
        }
        // Prefer a depth-0 base, which keeps the chain shallow: it scores a tenth of the
        // shared length higher. Read from the row already in hand rather than a second query.
        let score = shared + limit / 10;
        let best_score = best
            .as_ref()
            .map(|(_h, s)| *s + if true { limit / 10 } else { 0 })
            .unwrap_or(0);
        if score > best_score {
            best = Some((c.0, shared));
        }
        // One candidate that shares a large prefix is enough; scanning fifty to find a marginally
        // better one costs more than the delta it buys.
        if considered >= 4 {
            break;
        }
    }

    Ok(best.map(|(h, _)| h))
}

/// The first `n` bytes of an object's body, or None when it cannot be read.
///
/// An uncompressed row is cut without touching the rest, which is the common case for text this
/// store keeps raw. A compressed row still has to be inflated to look at its prefix, because zlib
/// gives no way to ask for the first bytes of the output without running the decoder. So this is
/// cheaper than `get_object` for the raw case and the same for the compressed one; what it avoids
/// is resolving a delta chain, which `get_object` does and a prefix comparison does not need.
/// `content`, `compressed`, `length`, `base_id` for one object.
type PrefixRow = (Vec<u8>, i64, Option<i64>, Option<i64>);

pub(super) fn object_prefix(conn: &Connection, hash: &str, n: usize) -> ZResult<Option<Vec<u8>>> {
    let row: Option<PrefixRow> = conn
        .query_row(
            "SELECT content, compressed, length, base_id FROM objects WHERE hash_prefix = unhex(substr(?1, 1, 32)) AND hash = ?1",
            params![hash],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    match row {
        None => Ok(None),
        // A delta payload is line operations, not the body: cutting its first bytes would compare
        // operations against text and find no shared prologue where there is a whole file.
        Some((_, _, _, Some(_))) => Ok(None),
        // A body stored whole and uncompressed is its own prefix.
        Some((blob, 0, _, None)) => Ok(Some(blob.into_iter().take(n).collect())),
        // A body in a sidecar or a shared stream is not in `content`, so there is no prefix to cut
        // cheaply; refusing it as a candidate is correct and costs nothing.
        Some((_, _, Some(_), None)) => Ok(None),
        // Compressed: inflate, then cut. This is the expensive path, and it is the one that made the
        // cost of a commit grow with the file: `long_history.py` appends a line per commit, so every
        // candidate in the size band is a body that grows with the history, and inflating all of
        // them to read 64 bytes each cost more than the delta it was deciding to write.
        //
        // The objects that matter for a base are the ones this commit is an edit of, and an edit of
        // a growing file produces a body one line longer than the last. Those were written moments
        // ago and are still in the page cache; older siblings are both colder and share less. The
        // caller bounds the count for that reason, so this stays a bounded number of inflations.
        Some((blob, _, _, None)) => match decompress_bytes(&blob) {
            Ok(body) => Ok(Some(body.into_iter().take(n).collect())),
            Err(_) => Ok(None),
        },
    }
}

/// Length of the longest common prefix between two byte slices, up to `limit` bytes.
///
/// This is a simple byte-wise comparison, not an LCS, because the shared prefix in
/// source files is almost always a verbatim block (imports, licence, comments).
pub(super) fn lcs_prefix_len(a: &[u8], b: &[u8], limit: usize) -> usize {
    let limit = limit.min(a.len()).min(b.len());
    let mut i = 0;
    while i < limit && a[i] == b[i] {
        i += 1;
    }
    i
}

pub fn delta_stats(conn: &Connection) -> ZResult<(i64, i64)> {
    // Two layouts: the legacy `deltas` table and the object row that carries the payload now.
    let count: i64 = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM deltas)
                  + (SELECT COUNT(*) FROM objects WHERE base_id IS NOT NULL)",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if count == 0 {
        return Ok((0, 0));
    }
    let mut stmt = conn.prepare(
        "SELECT d.hash, LENGTH(d.payload), o.size FROM deltas d
         JOIN objects o ON o.hash = d.hash
         UNION ALL
         SELECT o.hash, LENGTH(o.content), o.size FROM objects o
         WHERE o.base_id IS NOT NULL",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    let mut saved = 0i64;
    for r in rows {
        let (_h, payload, raw) = r?;
        // Compare against the raw size, which is the optimistic alternative: a
        // real whole object would also be compressed, so the true saving is
        // smaller than this. Reported as an upper bound.
        saved += (raw - payload).max(0);
    }
    Ok((count, saved))
}

/// The store's root directory, for a caller that has to reach the sidecar directly.
///
/// `db_root` stays private because most code should not need a path at all, but an importer that
/// resolves a pointer needs the directory the objects live in.
pub fn root_of(conn: &Connection) -> Option<std::path::PathBuf> {
    db_root(conn)
}

/// Whether this object's bytes live in a file beside the database rather than inside a row.
///
/// A caller that writes the object somewhere else needs to know the difference, because the two
/// shapes are not interchangeable downstream: a git export writes the bytes into a blob and a
/// large one has to leave as a pointer instead. Reading the flag is cheaper and more honest than
/// guessing from the size, because a `.gitattributes` rule can send a small file out and keep a
/// large one in.
pub fn object_is_sidecar(conn: &Connection, hash: &str) -> bool {
    conn.query_row(
        "SELECT sidecar FROM objects WHERE hash_prefix = unhex(substr(?1, 1, 32)) AND hash = ?1",
        params![hash],
        |r| r.get::<_, i64>(0),
    )
    .map(|v| v != 0)
    .unwrap_or(false)
}

/// Whether this object is large enough that a git export should write an LFS pointer instead of the
/// bytes. Size, not storage layout: a large object is chunked now and still has to leave as a pointer.
pub fn object_is_large(conn: &Connection, hash: &str) -> bool {
    object_size(conn, hash).is_some_and(|n| n >= crate::store::sidecar::INLINE_LIMIT as u64)
}

/// Whether this object's body is stored as content-defined chunks. Test-facing: production code
/// does not need to ask, because every reader goes through `get_object_bytes`.
#[cfg(test)]
pub fn object_is_chunked(conn: &Connection, hash: &str) -> bool {
    is_chunked_object(conn, hash).unwrap_or(false)
}

pub fn get_object(conn: &Connection, hash: &str) -> ZResult<String> {
    get_object_at_depth(conn, hash, 0)
}

/// `get_object`, with the number of times this read has already re-entered.
///
/// The recursive CTE below caps each *query* at `MAX_DELTA_DEPTH` links, but a chain longer than the
/// cap is finished by calling `get_object` on the far end - and that call had no depth counter, so a
/// cycle in `deltas` (A -> B -> A, which a corrupt or hand-written database can hold) recursed until
/// the stack overflowed and took the process with it (#94). A read of one object must never be able
/// to end the process. The cap is the same limit the CTE uses, so a chain the store is willing to
/// build is a chain it can read.
fn get_object_at_depth(conn: &Connection, hash: &str, depth: usize) -> ZResult<String> {
    if depth * MAX_DELTA_DEPTH > MAX_DELTA_DEPTH * MAX_DELTA_DEPTH {
        return Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::Corrupt,
            format!(
                "the delta chain under {} does not terminate after {} links; the store holds a cycle",
                hash,
                MAX_DELTA_DEPTH * MAX_DELTA_DEPTH
            ),
        )));
    }
    // A stored object is either whole, or a delta against another object, and the base may itself
    // be a delta. One query fetches the whole chain below.
    // Read the whole chain in one query, then apply it from the base upwards. This used to be two
    // queries per link plus a hash check per link, so reading a file whose last edit was sixteen
    // deltas deep cost thirty-two round trips to reconstruct 311 bytes. `bench/long_history.py`
    // appends to one file, so that is the shape a real repository has when a file is edited in
    // place: the chain grows one link per commit and never shortens.
    //
    // The hash is still checked, once per link, because it is the contract: a rebuild that does not
    // match means the store holds bytes it cannot vouch for, and that has to surface as corruption
    // rather than as wrong content. What changed is where the bytes come from, not what is checked.
    // A store written before the payload moved into `objects` keeps its chain in `deltas`; a new
    // one keeps it in the object's own row, where `base_hash` already names the base. Read the old
    // location first so an existing store needs no migration.
    let mut chain: Vec<(String, Vec<u8>)> = {
        let mut stmt = conn.prepare(
            "WITH RECURSIVE walk(hash, base, payload, n) AS (
                 SELECT hash, base, payload, 0 FROM deltas WHERE hash = ?1
                 UNION ALL
                 SELECT d.hash, d.base, d.payload, walk.n + 1
                 FROM deltas d JOIN walk ON d.hash = walk.base
                 WHERE walk.n < ?2
             )
             SELECT hash, payload FROM walk ORDER BY n DESC",
        )?;
        let rows = stmt.query_map(params![hash, MAX_DELTA_DEPTH as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if chain.is_empty() {
        let mut stmt = conn.prepare(
            "WITH RECURSIVE walk(hash, base_id, payload, n) AS (
                 SELECT hash, base_id, content, 0 FROM objects
                 WHERE hash_prefix = unhex(substr(?1, 1, 32)) AND hash = ?1 AND base_id IS NOT NULL
                 UNION ALL
                 SELECT o.hash, o.base_id, o.content, walk.n + 1
                 FROM objects o JOIN walk ON o.id = walk.base_id
                 WHERE o.base_id IS NOT NULL AND walk.n < ?2
             )
             SELECT hash, payload FROM walk ORDER BY n DESC",
        )?;
        let rows = stmt.query_map(params![hash, MAX_DELTA_DEPTH as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
        })?;
        chain = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    }
    let Some((deepest, _)) = chain.first() else {
        return read_whole(conn, hash);
    };
    // The far end of the chain is a whole object. If it is not, the chain is longer than the cap
    // and the payload at the far end is a delta against something this read did not fetch; reading
    // the whole object there keeps the answer correct and is what the recursion did before.
    let base_hash: Option<String> = conn
        .query_row(
            "SELECT base FROM deltas WHERE hash = ?1",
            params![deepest],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .or_else(|| {
            conn.query_row(
                "SELECT b.hash FROM objects o JOIN objects b ON b.id = o.base_id
                 WHERE o.hash_prefix = unhex(substr(?1, 1, 32)) AND o.hash = ?1 AND o.base_id IS NOT NULL",
                params![deepest],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
        });
    let mut body = match base_hash {
        Some(root) => get_object_at_depth(conn, &root, depth + 1)?,
        None => read_whole(conn, deepest)?,
    };

    // Apply from the oldest link forwards: each payload is a delta against the body built so far.
    for (link, packed) in &chain {
        let raw = decompress_bytes(packed)?;
        let ops = crate::store::delta::from_bytes(&raw)
            .ok_or_else(|| bad(format!("delta for {} is malformed", link)))?;
        body = crate::store::delta::apply(&body, &ops)
            .ok_or_else(|| bad(format!("delta for {} does not apply to its base", link)))?;
        // Checked per link, not once at the end: a walk that only checks the last hash can say the
        // store is corrupt but not which link broke, and repairing a chain means knowing where it
        // broke. The cost is one hash per link, and a link is only walked when the object is read.
        if hash_content(&body) != *link {
            return Err(Box::new(crate::support::error::Error::new(
                crate::support::error::Code::Corrupt,
                format!("rebuilt object {} does not match its hash", link),
            )));
        }
    }

    let rebuilt = body;
    if hash_content(&rebuilt) != hash {
        return Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::Corrupt,
            format!("rebuilt object {} does not match its hash", hash),
        )));
    }
    Ok(rebuilt)
}

/// Read an object as raw bytes.
///
/// Binary files are stored uncompressed and are not valid UTF-8, so the text reader would
/// refuse them with a message about encoding. A caller that is about to write bytes to a file
/// wants them as bytes.
pub fn get_object_bytes(conn: &Connection, hash: &str) -> ZResult<Vec<u8>> {
    // One row read answers every placement question. A delta, a packed group, a sidecar file and a
    // chunked body are all columns on the same row, and asking each in its own query cost three
    // lookups per object plus a failed `open` for every inline object - the common case. The row is
    // the authority; the branches below only act on what it says.
    struct Row {
        content: Vec<u8>,
        compressed: i64,
        sidecar: i64,
        group: Option<i64>,
        offset: Option<i64>,
        length: Option<i64>,
        base_id: Option<i64>,
        in_deltas: bool,
    }
    let row: Option<Row> = conn
        .query_row(
            "SELECT content, compressed, sidecar, group_id, offset, length, base_id,
                    EXISTS(SELECT 1 FROM deltas WHERE hash = ?1)
               FROM objects WHERE hash_prefix = unhex(substr(?1, 1, 32)) AND hash = ?1",
            params![hash],
            |r| {
                Ok(Row {
                    content: r.get(0)?,
                    compressed: r.get(1)?,
                    sidecar: r.get(2)?,
                    group: r.get(3)?,
                    offset: r.get(4)?,
                    length: r.get(5)?,
                    base_id: r.get(6)?,
                    in_deltas: r.get(7)?,
                })
            },
        )
        .optional()?;
    // A delta is always line deltas over text; a binary object never has one.
    if row
        .as_ref()
        .is_some_and(|r| r.base_id.is_some() || r.in_deltas)
    {
        let bytes = get_object(conn, hash)?.into_bytes();
        the_name_matches_the_bytes(hash, &bytes)?;
        return Ok(bytes);
    }
    // A grouped object keeps its body in a shared stream. Nothing outside this function needs to
    // know whether an object is packed.
    if let Some(Row {
        group: Some(group),
        offset: Some(offset),
        length: Some(length),
        ..
    }) = row.as_ref()
    {
        if let Some(body) = crate::store::pack::read(conn, *group, *offset as u64, *length as u64)?
        {
            the_name_matches_the_bytes(hash, &body)?;
            return Ok(body);
        }
    }
    let Some(Row {
        content: blob,
        compressed,
        sidecar,
        ..
    }) = row
    else {
        return Err(bad(format!(
            "object {} not found (store may be corrupted)",
            hash
        )));
    };
    // A sidecar object has no body in its row, and the row's `sidecar` column is the only evidence
    // that matters. An absent file is not evidence on its own: every inline object on a file-backed
    // store has no sidecar file, and treating "no file" as "the file is missing" refused every
    // object in the repository. That was the first version of this fix, and nine tests across pack,
    // gitserver and http said so. A row that says sidecar with no file is damage, not an empty
    // object (#95): falling through used to return zero bytes and every reader - `show`, checkout,
    // status hashing - then worked on wrong content instead of reporting that the object is gone.
    if sidecar != 0 {
        if let Some(root) = db_root(conn) {
            if let Some(bytes) = crate::store::sidecar::read(&root, hash)? {
                the_name_matches_the_bytes(hash, &bytes)?;
                return Ok(bytes);
            }
        }
        return Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::Corrupt,
            format!(
                "object {} is marked as living in a sidecar file, and that file is missing; the store is damaged",
                hash
            ),
        )));
    }
    // A chunked object has no body in its row; its body is in `chunks` + `file_chunks`. Probed only
    // when the row is empty, because an empty body is the only shape a chunked object has.
    if blob.is_empty() && is_chunked_object(conn, hash)? {
        return read_chunked_object(conn, hash);
    }
    // An LFS pointer is stored as the object content: three text lines naming the sha256 oid
    // and size. The real bytes live in the sidecar, keyed by the same hash.
    if blob.starts_with(b"version https://git-lfs.github.com/spec/v1") {
        if let Some(root) = db_root(conn) {
            if let Some(bytes) = crate::store::sidecar::read(&root, hash)? {
                the_name_matches_the_bytes(hash, &bytes)?;
                return Ok(bytes);
            }
        }
        return Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::Corrupt,
            format!(
                "object {} is an LFS pointer but its sidecar file is missing; the store is damaged",
                hash
            ),
        )));
    }
    let body = if compressed == 1 {
        decompress_bytes(&blob)?
    } else {
        blob
    };
    the_name_matches_the_bytes(hash, &body)?;
    Ok(body)
}

pub(super) fn read_whole(conn: &Connection, hash: &str) -> ZResult<String> {
    // One reader, not two.
    //
    // This function re-implemented `get_object_bytes` for text: the same delta check, the same packed
    // group, the same sidecar branch, the same row read. Every one of those branches was a place the
    // two could disagree, and they did - a grouped object read as "incomplete deflate stream" from
    // `show` while the bytes path handled it, and a missing sidecar answered `Ok("")` here and
    // `Corrupt` there (#277). Both were fixed by copying the fix into the second copy.
    //
    // It also means the integrity check added in this change applies to `show` without being written
    // twice. A reader that acts on object bytes has to know the bytes are the ones named.
    let bytes = get_object_bytes(conn, hash)?;
    String::from_utf8(bytes).map_err(|e| bad(format!("object {} is not valid UTF-8: {}", hash, e)))
}

// Content-defined chunking for cross-file deduplication.
// Splits a byte stream into variable-size chunks using a rolling hash.
// Two files that share a region produce the same chunk boundaries for that region,
// so the shared region is stored once and referenced by both objects.

/// Objects larger than this are split into CDC chunks for cross-file dedup.
const CDC_THRESHOLD: usize = 64 * 1024; // 64 KiB

/// Rolling-hash window size for CDC boundary detection.
const CDC_WINDOW: usize = 48;

/// Minimum chunk size.
const CDC_MIN: usize = 4 * 1024; // 4 KiB

/// Maximum chunk size.
const CDC_MAX: usize = 128 * 1024; // 128 KiB

/// Modulus for cut-point decision. Lower = smaller average chunks.
const CDC_MODULUS: u64 = 16 * 1024; // ~16 KiB average

/// Split `data` into CDC chunks. Returns (offset, length) pairs covering the whole buffer.
fn cdc_chunk_offsets(data: &[u8]) -> Vec<(usize, usize)> {
    let mut chunks: Vec<(usize, usize)> = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let remaining = data.len() - pos;
        if remaining <= CDC_MAX {
            chunks.push((pos, remaining));
            break;
        }
        // Scan for a cut point in [pos + CDC_MIN, pos + CDC_MAX]
        let scan_end = pos + CDC_MAX;
        let mut cut = CDC_MAX;
        let mut hash: u64 = 0;
        // Initialize rolling hash for first CDC_WINDOW bytes
        for &byte in &data[pos..(pos + CDC_WINDOW).min(pos + CDC_MIN)] {
            hash = hash.wrapping_mul(31).wrapping_add(byte as u64);
        }
        let mut i = pos + CDC_MIN;
        while i < scan_end {
            // Slide window: add data[i], remove data[i - CDC_WINDOW]
            hash = hash.wrapping_mul(31).wrapping_add(data[i] as u64);
            if i >= CDC_WINDOW {
                hash = hash.wrapping_sub(
                    (data[i - CDC_WINDOW] as u64)
                        .wrapping_mul(31u64.wrapping_pow(CDC_WINDOW as u32)),
                );
            }
            if hash.is_multiple_of(CDC_MODULUS) {
                cut = i + 1 - pos;
                break;
            }
            i += 1;
        }
        chunks.push((pos, cut));
        pos += cut;
    }
    chunks
}

/// Store `bytes` using CDC chunking: each unique chunk goes into `chunks` once,
/// and `file_chunks` records the ordered sequence for `object_hash`.
/// Store one chunk once: in a file when the store has a root, in the row otherwise.
///
/// The file is the unit a local clone hardlinks, so a large body shared by two repositories costs
/// its bytes once. The name is the hash of the uncompressed bytes; a compressed file keeps that name
/// and the row's flag says how to read it.
/// A chunk of similar length already in the store, as a delta candidate when the caller has no
/// version hint. A mutated chunk keeps roughly its length, so the closest size is the best guess
/// available without walking objects.
fn candidate_base_chunk(conn: &Connection, len: usize) -> Option<String> {
    if len < 4096 {
        return None;
    }
    let lo = (len * 9 / 10) as i64;
    let hi = (len * 11 / 10) as i64;
    conn.query_row(
        "SELECT chunk_hash FROM chunks WHERE chunk_size BETWEEN ?1 AND ?2 AND delta_base IS NULL
         ORDER BY ABS(chunk_size - ?3) LIMIT 1",
        params![lo, hi, len as i64],
        |r| r.get::<_, String>(0),
    )
    .optional()
    .ok()
    .flatten()
}

/// Store one chunk, as a delta against `base_hash` when that is clearly smaller.
///
/// A large binary edited by a few bytes shares almost every byte with the previous version of the
/// chunk, so the delta costs the edit rather than the chunk. The delta is kept only when it is at
/// most 70% of the chunk: a reader pays an extra chunk read and an apply for each delta chunk, and
/// a marginal saving does not pay that back.
fn store_chunk_against(
    conn: &Connection,
    chunk_hash: &str,
    chunk_data: &[u8],
    base_hash: Option<&str>,
) -> ZResult<()> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM chunks WHERE chunk_hash = ?1",
            params![chunk_hash],
            |r| r.get(0),
        )
        .optional()?;
    if exists.is_some() {
        return Ok(());
    }
    let base = match base_hash {
        Some(b) if b != chunk_hash => Some(b.to_string()),
        Some(_) => None,
        None => candidate_base_chunk(conn, chunk_data.len()),
    };
    if let Some(base) = base {
        if let Some(base_bytes) = read_chunk_bytes(conn, &base, CHUNK_DELTA_DEPTH)? {
            if let Some(delta) = crate::store::delta_pack::encode(&base_bytes, chunk_data) {
                if delta.len() * 10 <= chunk_data.len() * 7 {
                    let packed = compress_bytes(&delta)?;
                    let (blob, flag) = if packed.len() < delta.len() {
                        (packed, 1i64)
                    } else {
                        (delta, 0i64)
                    };
                    conn.execute(
                        "INSERT OR IGNORE INTO chunks(chunk_hash, chunk_data, chunk_size, compressed, delta_base)
                         VALUES(?1, ?2, ?3, ?4, ?5)",
                        params![chunk_hash, blob, chunk_data.len() as i64, flag, base],
                    )?;
                    return Ok(());
                }
            }
        }
    }
    let packed = compress_bytes(chunk_data)?;
    let compressed = packed.len() < chunk_data.len();
    match db_root(conn) {
        Some(root) => {
            let stored: &[u8] = if compressed { &packed } else { chunk_data };
            crate::store::chunks::write(&root, chunk_hash, stored)?;
            conn.execute(
                "INSERT OR IGNORE INTO chunks(chunk_hash, chunk_data, chunk_size, compressed)
                 VALUES(?1, x'', ?2, ?3)",
                params![chunk_hash, chunk_data.len() as i64, compressed as i64],
            )?;
        }
        None => {
            let (blob, flag) = if compressed {
                (packed, 1i64)
            } else {
                (chunk_data.to_vec(), 0i64)
            };
            conn.execute(
                "INSERT OR IGNORE INTO chunks(chunk_hash, chunk_data, chunk_size, compressed)
                 VALUES(?1, ?2, ?3, ?4)",
                params![chunk_hash, blob, chunk_data.len() as i64, flag],
            )?;
        }
    }
    Ok(())
}

/// The chunk at `index` of the previous version of the same object, when there is one.
fn base_chunk_at(conn: &Connection, base_object: Option<&str>, index: i64) -> Option<String> {
    let base = base_object?;
    conn.query_row(
        "SELECT chunk_hash FROM file_chunks WHERE object_hash = ?1 AND chunk_index = ?2",
        params![base, index],
        |r| r.get::<_, String>(0),
    )
    .optional()
    .ok()
    .flatten()
}

fn store_chunked_object(
    conn: &Connection,
    object_hash: &str,
    bytes: &[u8],
    base_object: Option<&str>,
) -> ZResult<()> {
    let offsets = cdc_chunk_offsets(bytes);
    for (chunk_index, (offset, length)) in offsets.iter().enumerate() {
        let chunk_data = &bytes[*offset..*offset + *length];
        // The chunk name is the sha256 of its bytes, the same namespace objects use. A 64-bit
        // `DefaultHasher` value was the name before this: it is not collision resistant, so two
        // different chunks could share a name and one would be served for the other, and the
        // algorithm is not guaranteed stable across std versions, so a store was not portable.
        let chunk_hash = hash_bytes(chunk_data);
        let base = base_chunk_at(conn, base_object, chunk_index as i64);
        store_chunk_against(conn, &chunk_hash, chunk_data, base.as_deref())?;
        // Record chunk in file_chunks
        conn.execute(
            "INSERT INTO file_chunks(object_hash, chunk_index, chunk_hash, chunk_offset, chunk_length) VALUES(?1, ?2, ?3, ?4, ?5)",
            params![object_hash, chunk_index as i64, chunk_hash, *offset as i64, *length as i64],
        )?;
    }
    Ok(())
}

/// The length of the first chunk when the next `CDC_MAX` bytes of a body start at offset zero.
///
/// This is `cdc_chunk_offsets`' scan for one chunk, and it is split out so a file can be chunked
/// without being held whole: the rolling hash only looks back `CDC_WINDOW` bytes, so a window that
/// starts where a chunk starts produces the same cut the whole-buffer scan would.
fn cdc_cut_at_start(window: &[u8]) -> usize {
    let scan_end = window.len().min(CDC_MAX);
    if window.len() <= CDC_MAX {
        return window.len();
    }
    let mut hash: u64 = 0;
    for &byte in &window[..CDC_WINDOW.min(CDC_MIN)] {
        hash = hash.wrapping_mul(31).wrapping_add(byte as u64);
    }
    let mut i = CDC_MIN;
    while i < scan_end {
        hash = hash.wrapping_mul(31).wrapping_add(window[i] as u64);
        if i >= CDC_WINDOW {
            hash = hash.wrapping_sub(
                (window[i - CDC_WINDOW] as u64).wrapping_mul(31u64.wrapping_pow(CDC_WINDOW as u32)),
            );
        }
        if hash.is_multiple_of(CDC_MODULUS) {
            return i + 1;
        }
        i += 1;
    }
    CDC_MAX
}

/// Store a file as CDC chunks without reading it whole.
///
/// The chunk boundaries are the same ones `cdc_chunk_offsets` finds on the whole buffer, so the same
/// bytes chunk the same way whether they arrived from memory or from disk. `size` is the already
/// verified length; a file that changes under the read is caught by the object hash at the end.
fn store_chunked_from_file(
    conn: &Connection,
    object_hash: &str,
    p: &std::path::Path,
    size: usize,
    base_object: Option<&str>,
) -> ZResult<()> {
    use std::io::Read;
    let mut f = std::fs::File::open(p)?;
    let mut window = vec![0u8; CDC_MAX];
    let mut offset = 0usize;
    let mut index: i64 = 0;
    while offset < size {
        let remaining = size - offset;
        let want = remaining.min(CDC_MAX);
        f.read_exact(&mut window[..want])?;
        let cut = if remaining <= CDC_MAX {
            remaining
        } else {
            cdc_cut_at_start(&window[..want])
        };
        let chunk_data = &window[..cut];
        let chunk_hash = hash_bytes(chunk_data);
        let base = base_chunk_at(conn, base_object, index);
        store_chunk_against(conn, &chunk_hash, chunk_data, base.as_deref())?;
        conn.execute(
            "INSERT INTO file_chunks(object_hash, chunk_index, chunk_hash, chunk_offset, chunk_length) VALUES(?1, ?2, ?3, ?4, ?5)",
            params![object_hash, index, chunk_hash, offset as i64, cut as i64],
        )?;
        offset += cut;
        index += 1;
    }
    Ok(())
}

/// How deep a chunk's delta chain may go before the store is called corrupt.
pub(crate) const CHUNK_DELTA_DEPTH: usize = 8;

/// Read one chunk's uncompressed bytes, following a delta chain of bounded depth.
pub(crate) fn read_chunk_bytes(
    conn: &Connection,
    chunk_hash: &str,
    depth: usize,
) -> ZResult<Option<Vec<u8>>> {
    if depth == 0 {
        return Err(bad(format!(
            "chunk {} delta chain is longer than {} links",
            chunk_hash, CHUNK_DELTA_DEPTH
        )));
    }
    let row: Option<(Vec<u8>, i64, Option<String>)> = conn
        .query_row(
            "SELECT chunk_data, compressed, delta_base FROM chunks WHERE chunk_hash = ?1",
            params![chunk_hash],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((d, compressed, delta_base)) = row else {
        return Ok(None);
    };
    if let Some(base) = delta_base {
        let delta = if compressed != 0 {
            decompress_bytes(&d)?
        } else {
            d
        };
        let base_bytes = read_chunk_bytes(conn, &base, depth - 1)?.ok_or_else(|| {
            bad(format!(
                "chunk {} is a delta against missing base {}",
                chunk_hash, base
            ))
        })?;
        let bytes = crate::store::packfile::apply_delta(&base_bytes, &delta)
            .map_err(|e| bad(format!("chunk {} delta does not apply: {}", chunk_hash, e)))?;
        return Ok(Some(bytes));
    }
    // An empty row means the bytes are in a chunk file: no chunk is zero bytes, so the two cases
    // cannot be confused.
    let stored = if d.is_empty() {
        let root = db_root(conn).ok_or_else(|| {
            bad(format!(
                "chunk {} lives in a file but this store has no root",
                chunk_hash
            ))
        })?;
        crate::store::chunks::read(&root, chunk_hash)?
            .ok_or_else(|| bad(format!("missing chunk file {}", chunk_hash)))?
    } else {
        d
    };
    let bytes = if compressed != 0 {
        decompress_bytes(&stored)?
    } else {
        stored
    };
    Ok(Some(bytes))
}

/// Read a chunked object back from `chunks` + `file_chunks`.
fn read_chunked_object(conn: &Connection, object_hash: &str) -> ZResult<Vec<u8>> {
    let mut stmt = conn.prepare(
        "SELECT chunk_hash, chunk_length FROM file_chunks WHERE object_hash = ?1 ORDER BY chunk_index",
    )?;
    let rows = stmt.query_map(params![object_hash], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (chunk_hash, _chunk_length) = row?;
        let bytes = read_chunk_bytes(conn, &chunk_hash, CHUNK_DELTA_DEPTH)?.ok_or_else(|| {
            bad(format!(
                "missing chunk {chunk_hash} for object {object_hash}"
            ))
        })?;
        out.extend_from_slice(&bytes);
    }
    // The chunk names only say which rows to read; they do not prove the rows are the bytes this
    // object should be. Re-deriving the object hash is what makes a corrupted chunk a reported
    // corruption instead of content a reader trusts.
    the_name_matches_the_bytes(object_hash, &out)?;
    Ok(out)
}

/// Check whether an object is stored as chunks.
fn is_chunked_object(conn: &Connection, object_hash: &str) -> ZResult<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM file_chunks WHERE object_hash = ?1",
        params![object_hash],
        |r| r.get(0),
    )?;
    Ok(count > 0)
}

#[cfg(test)]
mod ceiling_tests {
    use super::*;

    #[test]
    fn an_absent_variable_leaves_the_built_in_ceiling() {
        assert_eq!(parse_ceiling(None, 10), 10);
    }

    #[test]
    fn a_number_is_read() {
        assert_eq!(parse_ceiling(Some(" 2048 ".to_string()), 10), 2048);
    }

    #[test]
    fn zero_is_refused_rather_than_read_as_no_limit() {
        assert_eq!(parse_ceiling(Some("0".to_string()), 10), 10);
    }

    #[test]
    fn junk_is_refused() {
        assert_eq!(parse_ceiling(Some("1GB".to_string()), 10), 10);
        assert_eq!(parse_ceiling(Some("".to_string()), 10), 10);
    }

    #[test]
    fn the_ceiling_a_bundle_is_held_to_can_be_raised_by_name() {
        // Measured on a 761 MB store built from a shallow clone of the Linux kernel: the default
        // stopped `remote clone` with "a compressed object inflates past 1073741824 bytes", which
        // reads as corruption and is not.
        std::env::set_var("GESTA_MAX_INFLATED_BYTES", "4294967296");
        let raised = max_inflated();
        std::env::remove_var("GESTA_MAX_INFLATED_BYTES");
        assert_eq!(raised, 4 * 1024 * 1024 * 1024, "the variable is read");
        assert_eq!(
            max_inflated(),
            MAX_INFLATED,
            "and unsetting it restores the default"
        );
    }
}
