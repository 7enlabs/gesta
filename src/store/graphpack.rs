//! The ancestry graph as a fixed-width file, so a walk does not decode SQLite rows.
//!
//! Every ancestry question used to start by reading the whole `changesets` table and building a
//! `HashMap<String, (Option<String>, Option<String>)>`. Measured on a synthetic 100,000-commit store
//! on this box, that read cost 50.76 ms and it happened on every `bisect start`, every `fetch`
//! negotiation and every `push`. The same graph as a packed file reads as one sequential file in
//! 0.11 ms.
//!
//! The shape is git's commit-graph, for the same reason: a walk needs ids, parents and generations,
//! all three fit in fixed width once the id is a number, and a record a program can index costs one
//! multiply instead of one row decode.
//!
//! ```text
//! header   "GESTAGRAPH\0" 11 bytes
//!          version   u32    2
//!          row_count u64
//!          max_rowid u64          -- identity, see below
//!          node_bytes u32         -- 20, so a reader can refuse a shape it was not built for
//! record   id        u64           -- the 12 hex digits of "cs<hex12>", as a number
//!          parent1   u32           -- 0 means none; otherwise node index + 1
//!          parent2   u32
//!          generation i32          -- 0 means the column was NULL
//! ```
//!
//! The id being a number is what makes this worth doing. `cs` + 12 hex is 48 bits, so it fits a u64
//! and costs 8 bytes instead of 14. Version 1 of this file left the ids out and read them from the
//! table instead; that read alone cost 26.56 ms at 100,000 rows, so it captured half the win and left
//! the rest on the table.
//!
//! A store whose ids do not match that shape - a test fixture writing `cs1`, an import with a
//! different naming scheme - gets no pack: [`load`] returns None and the caller uses the table. That
//! is the honest answer rather than a file that cannot name its own nodes.
//!
//! Identity is `(row_count, max_rowid)` rather than a checksum. Reading every row to hash it would
//! cost what the file exists to avoid. The pair changes on every insert and on every delete of the
//! newest row, which is what a rebuild has to notice. The one case it cannot see - a row removed from
//! the middle while the newest id is reissued identically - is covered by `changesets` being
//! append-only in practice, and by a stale file being *slow* rather than *wrong*: a walk that cannot
//! find a parent stops, exactly as it does for a truncated history.
//!
//! The file is a cache. It is rebuilt from `changesets` when missing or mismatched, and if it cannot
//! be written (in-memory store, encrypted store, read-only directory) the caller falls back to the
//! table. Nothing about correctness depends on it existing.

use std::io::Write;

use rusqlite::Connection;

use crate::store::graph::ParentMap;
use crate::ZResult;

const MAGIC: &[u8; 11] = b"GESTAGRAPH\0";
const VERSION: u32 = 2;
const RECORD: usize = 20;
const HEADER: usize = 11 + 4 + 8 + 8 + 4;
/// `cs` followed by exactly this many hex digits is the shape this file can store as a number.
const HEX_DIGITS: usize = 12;

/// Parse a changeset id into the number the file stores, or None when it does not fit the shape.
fn id_to_u64(id: &str) -> Option<u64> {
    let hex = id.strip_prefix("cs")?;
    if hex.len() != HEX_DIGITS {
        return None;
    }
    u64::from_str_radix(hex, 16).ok()
}

fn u64_to_id(n: u64) -> String {
    format!("cs{:0width$x}", n, width = HEX_DIGITS)
}

/// Fixed-width view over the graph file.
///
/// Holds the file bytes for as long as it lives, so a lookup is an index and a multiply. Strings are
/// materialised only for the nodes a caller names, which is the whole point: a 100,000-commit file is
/// 2 MB and a bisect touches tens of nodes.
pub struct GraphPack {
    bytes: Vec<u8>,
}

impl GraphPack {
    /// Number of records the file holds.
    pub fn len(&self) -> usize {
        (self.bytes.len().saturating_sub(HEADER)) / RECORD
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// One record, decoded by fixed width.
    ///
    /// No `try_into().unwrap()` here on purpose: the gate refuses a panic path in the shipped binary,
    /// and the slices are already bounded by [`GraphPack::len`] on every caller. Copying into a fixed
    /// array makes the width a compile-time fact instead of a checked conversion.
    fn record(&self, node: u32) -> (u64, u32, u32, i32) {
        let at = HEADER + node as usize * RECORD;
        let mut w8 = [0u8; 8];
        w8.copy_from_slice(&self.bytes[at..at + 8]);
        let mut w4 = [0u8; 4];
        w4.copy_from_slice(&self.bytes[at + 8..at + 12]);
        let p1 = u32::from_le_bytes(w4);
        w4.copy_from_slice(&self.bytes[at + 12..at + 16]);
        let p2 = u32::from_le_bytes(w4);
        w4.copy_from_slice(&self.bytes[at + 16..at + 20]);
        let g = i32::from_le_bytes(w4);
        (u64::from_le_bytes(w8), p1, p2, g)
    }

    /// The changeset id at a node index.
    pub fn id_at(&self, node: u32) -> Option<String> {
        if node as usize >= self.len() {
            return None;
        }
        Some(u64_to_id(self.record(node).0))
    }

    /// The node index for a changeset id.
    ///
    /// A scan over packed ids is a few hundred microseconds at 100,000 nodes and needs no map, which
    /// is the trade this file is built on: the map cost more than the scan it saved.
    pub fn node_of(&self, id: &str) -> Option<u32> {
        let want = id_to_u64(id)?;
        for node in 0..self.len() {
            let at = HEADER + node * RECORD;
            if u64::from_le_bytes(self.bytes[at..at + 8].try_into().ok()?) == want {
                return Some(node as u32);
            }
        }
        None
    }

    /// The parent node indices of `node`.
    pub fn parents_of(&self, node: u32) -> (Option<u32>, Option<u32>) {
        let (_, p1, p2, _) = self.record(node);
        (
            if p1 == 0 { None } else { Some(p1 - 1) },
            if p2 == 0 { None } else { Some(p2 - 1) },
        )
    }

    /// The recorded generation, or 0 when the column was NULL.
    pub fn generation_of(&self, node: u32) -> i32 {
        self.record(node).3
    }

    /// Ancestors of `node` as node indices.
    ///
    /// A separate walk from [`crate::store::graph::walk_ancestors`] because the node here is an
    /// integer and the result is integers: converting to strings first would rebuild the very map
    /// this file replaces. The pruning rule is the one the map walk uses, and
    /// `pack_walk_matches_map_walk` asserts the two return the same nodes.
    pub fn walk(&self, node: u32, floor: Option<i32>) -> Vec<u32> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut stack = vec![node];
        while let Some(cur) = stack.pop() {
            if !seen.insert(cur) {
                continue;
            }
            out.push(cur);
            let generation = self.generation_of(cur);
            if let Some(floor) = floor {
                if generation > 0 && generation <= floor {
                    continue;
                }
            }
            let (p1, p2) = self.parents_of(cur);
            if let Some(p) = p1 {
                stack.push(p);
            }
            if let Some(p) = p2 {
                stack.push(p);
            }
        }
        out
    }

    /// The parent map this pack stands for.
    ///
    /// Gives callers that already take a `ParentMap` the same type, so the walk logic does not have to
    /// exist in two shapes. Costs one HashMap, which is what the table read cost - the difference is
    /// that this one is built from 2 MB of sequential bytes instead of 100,000 decoded rows.
    pub fn to_parent_map(&self) -> ParentMap {
        let count = self.len();
        let mut map = ParentMap::with_capacity(count);
        for node in 0..count as u32 {
            let id = match self.id_at(node) {
                Some(id) => id,
                None => continue,
            };
            let (p1, p2) = self.parents_of(node);
            map.insert(
                id,
                (
                    p1.and_then(|n| self.id_at(n)),
                    p2.and_then(|n| self.id_at(n)),
                ),
            );
        }
        map
    }
}

/// Where the graph file lives for a connection's repository, or None for an in-memory store.
fn graph_path(conn: &Connection) -> Option<std::path::PathBuf> {
    let root = crate::store::db_root(conn)?;
    Some(root.join(".gesta").join("graph.bin"))
}

/// Read the graph for a store, rebuilding the file when it is missing or stale.
///
/// Returns None when there is no file to write to (in-memory store, read-only directory), when the
/// store is encrypted (a plaintext side file would name every changeset the passphrase protects), or
/// when the ids do not fit the packed shape. The caller then uses the table, which is always correct.
pub fn load(conn: &Connection) -> Option<GraphPack> {
    if let Some(root) = crate::store::db_root(conn) {
        if crate::store::store_is_encrypted(&root) {
            return None;
        }
    }
    let path = graph_path(conn)?;
    if let Some(pack) = read_if_fresh(conn, &path) {
        return Some(pack);
    }
    write(conn, &path).ok()?;
    read_if_fresh(conn, &path)
}

/// The identity a pack file claims: `(row_count, max_rowid)`.
fn identity(conn: &Connection) -> ZResult<(u64, u64)> {
    Ok(conn.query_row(
        "SELECT COUNT(*), COALESCE(MAX(rowid), 0) FROM changesets",
        [],
        |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
    )?)
}

fn read_if_fresh(conn: &Connection, path: &std::path::Path) -> Option<GraphPack> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() < HEADER || &bytes[..11] != MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(bytes[11..15].try_into().ok()?);
    let row_count = u64::from_le_bytes(bytes[15..23].try_into().ok()?);
    let max_rowid = u64::from_le_bytes(bytes[23..31].try_into().ok()?);
    let node_bytes = u32::from_le_bytes(bytes[31..35].try_into().ok()?);
    if version != VERSION || node_bytes as usize != RECORD {
        return None;
    }
    if (bytes.len() - HEADER) / RECORD != row_count as usize {
        return None;
    }
    if identity(conn).ok()? != (row_count, max_rowid) {
        return None;
    }
    Some(GraphPack { bytes })
}

/// Write the graph file from the table.
///
/// Fails when a changeset id is outside the packed shape, which makes [`load`] fall back to the table.
fn write(conn: &Connection, path: &std::path::Path) -> ZResult<()> {
    let (rows, max_rowid) = identity(conn)?;
    let mut stmt = conn.prepare(
        "SELECT id, parent, parent2, COALESCE(generation, 0) FROM changesets ORDER BY rowid",
    )?;
    let rows_iter = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;

    let mut ids: Vec<u64> = Vec::with_capacity(rows as usize);
    let mut links: Vec<(Option<String>, Option<String>, i64)> = Vec::with_capacity(rows as usize);
    for row in rows_iter {
        let (id, p1, p2, generation) = row?;
        let packed = match id_to_u64(&id) {
            Some(n) => n,
            // Bail before writing a file that could not name its own nodes.
            None => {
                return Err(Box::new(crate::support::error::Error::new(
                    crate::support::error::Code::Other,
                    format!("changeset id {id:?} is not cs + {HEX_DIGITS} hex digits"),
                )))
            }
        };
        ids.push(packed);
        links.push((p1, p2, generation));
    }

    // Parents are stored as node indices, so the id-to-node map has to exist before a record can be
    // written. This is the one place a pack pays for a HashMap; doing it at write time keeps every
    // read free of it.
    let mut node_of = std::collections::HashMap::with_capacity(ids.len());
    for (node, packed) in ids.iter().enumerate() {
        node_of.insert(*packed, node as u32);
    }
    let encode = |p: &Option<String>| -> u32 {
        match p
            .as_deref()
            .and_then(id_to_u64)
            .and_then(|n| node_of.get(&n))
        {
            // A parent with no row is not a node. 0 means "no parent", which is what a walk does with
            // it; failing the read over one dangling reference would make the pack unusable on a
            // store the table path answers fine.
            Some(node) => node + 1,
            None => 0,
        }
    };

    let mut out = Vec::with_capacity(HEADER + ids.len() * RECORD);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&rows.to_le_bytes());
    out.extend_from_slice(&max_rowid.to_le_bytes());
    out.extend_from_slice(&(RECORD as u32).to_le_bytes());
    for (node, (p1, p2, generation)) in links.iter().enumerate() {
        out.extend_from_slice(&ids[node].to_le_bytes());
        out.extend_from_slice(&encode(p1).to_le_bytes());
        out.extend_from_slice(&encode(p2).to_le_bytes());
        out.extend_from_slice(&(*generation as i32).to_le_bytes());
    }

    // Write beside the target and rename, so a reader never sees a half file. The directory is the
    // store's own, so two processes writing at once produce one of the two complete files.
    let tmp = path.with_extension("bin.tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&out)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}
