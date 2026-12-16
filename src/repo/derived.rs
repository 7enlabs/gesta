//! Derived data: values computed from a changeset and the values of its parents.
//!
//! Every kind owns its own encoding and computation. The registry stores the result in one table,
//! keyed by `(kind, version, changeset_id)`, so adding a kind is a trait implementation and a
//! registration, not a new table and another hand-written update path.
//!
//! Blame is the first migrated kind. Its value is the map of blame ranges written for the paths a
//! changeset touched; `blame_ranges` remains the indexed projection readers query.

use std::io::{Read, Write};

use rusqlite::{params, Connection, OptionalExtension};

use crate::{bad, ZResult};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DerivedState {
    Eager,
    /// Computed when first asked for, then stored for later reads.
    Lazy,
}

impl DerivedState {
    pub fn as_str(self) -> &'static str {
        match self {
            DerivedState::Eager => "eager",
            DerivedState::Lazy => "lazy",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParentNeed {
    /// The value depends only on the changeset itself.
    None,
    First,
    All,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedPath {
    pub path: String,
    pub old_hash: Option<String>,
    pub new_hash: Option<String>,
    /// What the caller knows about a prior version (`Some(false)` means new). None for a change
    /// loaded from the store, where the kind checks the history itself.
    pub prior: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DerivedChange {
    pub changeset_id: String,
    pub parents: Vec<String>,
    pub paths: Vec<ChangedPath>,
}

pub struct DerivedCtx<'a> {
    pub conn: &'a Connection,
}

pub trait DerivedKind {
    fn name(&self) -> &'static str;
    fn version(&self) -> u32;
    fn state(&self) -> DerivedState;
    fn parents(&self) -> ParentNeed {
        ParentNeed::First
    }
    /// Compute this kind's value from the changeset change and the values of the parents it asked
    /// for. The connection is available because some kinds read blobs through it.
    fn compute(
        &self,
        ctx: &DerivedCtx,
        parent_values: &[String],
        change: &DerivedChange,
    ) -> ZResult<String>;
}

static BLAME_KIND: crate::repo::blame::BlameKind = crate::repo::blame::BlameKind;
static RENAMES_KIND: crate::repo::history::RenamesKind = crate::repo::history::RenamesKind;
static COPIES_KIND: crate::repo::history::CopiesKind = crate::repo::history::CopiesKind;
static SKIP_LIST_KIND: crate::repo::skip_list::SkipListKind = crate::repo::skip_list::SkipListKind;

#[cfg(test)]
pub struct ChainLength;

#[cfg(test)]
impl DerivedKind for ChainLength {
    fn name(&self) -> &'static str {
        "test_chain_length"
    }
    fn version(&self) -> u32 {
        1
    }
    fn state(&self) -> DerivedState {
        DerivedState::Lazy
    }
    fn compute(
        &self,
        _ctx: &DerivedCtx,
        parent_values: &[String],
        _change: &DerivedChange,
    ) -> ZResult<String> {
        let previous: u64 = parent_values
            .first()
            .map(|v| v.parse().unwrap_or(0))
            .unwrap_or(0);
        Ok((previous + 1).to_string())
    }
}

#[cfg(test)]
static TEST_LAZY_KIND: ChainLength = ChainLength;

pub fn kinds() -> Vec<&'static dyn DerivedKind> {
    #[cfg(test)]
    {
        vec![
            &BLAME_KIND,
            &RENAMES_KIND,
            &COPIES_KIND,
            &SKIP_LIST_KIND,
            &TEST_LAZY_KIND,
        ]
    }
    #[cfg(not(test))]
    {
        vec![&BLAME_KIND, &RENAMES_KIND, &COPIES_KIND, &SKIP_LIST_KIND]
    }
}

pub fn kind_by_name(name: &str) -> Option<&'static dyn DerivedKind> {
    kinds().into_iter().find(|k| k.name() == name)
}

fn pack(value: &str) -> ZResult<Vec<u8>> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder
        .write_all(value.as_bytes())
        .map_err(|e| bad(format!("compressing derived value: {e}")))?;
    encoder
        .finish()
        .map_err(|e| bad(format!("compressing derived value: {e}")))
}

fn unpack(bytes: &[u8]) -> ZResult<String> {
    let mut out = String::new();
    flate2::read::ZlibDecoder::new(bytes)
        .read_to_string(&mut out)
        .map_err(|e| bad(format!("reading derived value: {e}")))?;
    Ok(out)
}

pub fn get(
    conn: &Connection,
    kind: &str,
    version: u32,
    changeset_id: &str,
) -> ZResult<Option<String>> {
    let bytes: Option<Vec<u8>> = conn
        .query_row(
            "SELECT value FROM derived_data
             WHERE kind = ?1 AND version = ?2 AND changeset_id = ?3",
            params![kind, version as i64, changeset_id],
            |r| r.get(0),
        )
        .optional()?;
    match bytes {
        Some(bytes) => Ok(Some(unpack(&bytes)?)),
        None => Ok(None),
    }
}

pub fn store(
    conn: &Connection,
    kind: &dyn DerivedKind,
    changeset_id: &str,
    value: &str,
) -> ZResult<()> {
    let packed = pack(value)?;
    conn.execute(
        "INSERT INTO derived_data(kind, version, changeset_id, value, state)
         VALUES(?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(kind, version, changeset_id)
         DO UPDATE SET value = excluded.value, state = excluded.state",
        params![
            kind.name(),
            kind.version() as i64,
            changeset_id,
            packed,
            kind.state().as_str()
        ],
    )?;
    Ok(())
}

pub fn compute_and_store(
    conn: &Connection,
    kind: &dyn DerivedKind,
    changeset_id: &str,
    change: &DerivedChange,
    parent_values: &[String],
) -> ZResult<String> {
    let value = kind.compute(&DerivedCtx { conn }, parent_values, change)?;
    store(conn, kind, changeset_id, &value)?;
    Ok(value)
}

fn parent_ids(conn: &Connection, changeset_id: &str, need: ParentNeed) -> ZResult<Vec<String>> {
    let row: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT parent, parent2 FROM changesets WHERE id = ?1",
            params![changeset_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((first, second)) = row else {
        return Err(bad(format!("changeset {changeset_id} not found")));
    };
    let mut out = Vec::new();
    if need == ParentNeed::None {
        return Ok(out);
    }
    if let Some(p) = first {
        out.push(p);
    }
    if need == ParentNeed::All {
        if let Some(p) = second {
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    Ok(out)
}

fn load_change(conn: &Connection, changeset_id: &str) -> ZResult<DerivedChange> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM changesets WHERE id = ?1",
            params![changeset_id],
            |r| r.get(0),
        )
        .optional()?;
    if exists.is_none() {
        return Err(bad(format!("changeset {changeset_id} not found")));
    }
    let mut stmt = conn.prepare(
        "SELECT path, old_hash, new_hash FROM changeset_files
         WHERE changeset_id = ?1 ORDER BY path",
    )?;
    let rows = stmt.query_map(params![changeset_id], |r| {
        Ok(ChangedPath {
            path: r.get(0)?,
            old_hash: r.get(1)?,
            new_hash: r.get(2)?,
            prior: None,
        })
    })?;
    Ok(DerivedChange {
        changeset_id: changeset_id.to_string(),
        parents: parents_of(conn, changeset_id)?,
        paths: rows.collect::<rusqlite::Result<Vec<_>>>()?,
    })
}

/// Parents of a changeset, in stored order. Public so kinds that write their own test values can
/// build a `DerivedChange` that matches one loaded from the store.
pub fn parents_of(conn: &Connection, changeset_id: &str) -> ZResult<Vec<String>> {
    parent_ids(conn, changeset_id, ParentNeed::All)
}

/// Parent values already stored for the parents this kind asks for. No recursive calculation: a
/// commit path that already holds the parent state calls this before storing its own value.
pub fn stored_parent_values(
    conn: &Connection,
    kind: &dyn DerivedKind,
    changeset_id: &str,
) -> ZResult<Vec<String>> {
    let mut values = Vec::new();
    for parent in parent_ids(conn, changeset_id, kind.parents())? {
        if let Some(v) = get(conn, kind.name(), kind.version(), &parent)? {
            values.push(v);
        }
    }
    Ok(values)
}

/// Resolve a kind value for a changeset, recursively deriving missing parents first.
///
/// A stored value is returned untouched. Otherwise the first missing parent in the requested set
/// is derived, then this changeset is computed and stored. Recomputing is safe because the value is
/// a function of the changeset and its parents; bumping `version` gives a new key without touching
/// stored changesets.
pub fn derive(conn: &Connection, kind_name: &str, changeset_id: &str) -> ZResult<String> {
    let kind =
        kind_by_name(kind_name).ok_or_else(|| bad(format!("unknown derived kind: {kind_name}")))?;
    if let Some(v) = get(conn, kind.name(), kind.version(), changeset_id)? {
        return Ok(v);
    }
    let change = load_change(conn, changeset_id)?;
    let mut parent_values = Vec::new();
    for parent in parent_ids(conn, changeset_id, kind.parents())? {
        parent_values.push(derive(conn, kind_name, &parent)?);
    }
    compute_and_store(conn, kind, changeset_id, &change, &parent_values)
}
