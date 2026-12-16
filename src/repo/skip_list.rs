//! First-parent skip lists: the ancestors at distances 1, 2, 4, ... from a changeset.
//!
//! A lazy derived kind, so walking history never has to load every intermediate changeset. The
//! list for a node is built from the lists its ancestors already have; deriving a changeset
//! therefore derives its first-parent chain first.

use rusqlite::Connection;

use crate::repo::derived::{DerivedChange, DerivedCtx, DerivedKind, DerivedState, ParentNeed};
use crate::{bad, ZResult};

pub struct SkipListKind;

impl DerivedKind for SkipListKind {
    fn name(&self) -> &'static str {
        "skip_list"
    }
    fn version(&self) -> u32 {
        1
    }
    fn state(&self) -> DerivedState {
        DerivedState::Lazy
    }
    fn parents(&self) -> ParentNeed {
        ParentNeed::First
    }
    fn compute(
        &self,
        ctx: &DerivedCtx,
        _parent_values: &[String],
        change: &DerivedChange,
    ) -> ZResult<String> {
        let Some(parent) = change.parents.first() else {
            return Ok(encode(&[]));
        };
        let mut out: Vec<String> = vec![parent.clone()];
        // out[k] is the ancestor at distance 2^k. To extend one level, ask the node at
        // distance 2^(k-1) for its own jump of that same distance.
        loop {
            let k = out.len();
            let prev = out[k - 1].as_str();
            let stored = crate::repo::derived::get(ctx.conn, "skip_list", 1, prev)?
                .ok_or_else(|| bad(format!("skip_list missing for ancestor {prev}")))?;
            let list = decode(&stored).ok_or_else(|| {
                bad(format!(
                    "skip_list value for ancestor {prev} is not a string list"
                ))
            })?;
            match list.get(k - 1) {
                Some(next) => out.push(next.clone()),
                None => break,
            }
        }
        Ok(encode(&out))
    }
}

/// The first-parent ancestor of `changeset` exactly `distance` steps back, using stored skip
/// lists. `None` when the chain is shorter than `distance`.
#[cfg_attr(not(test), allow(dead_code))]
pub fn ancestor_at_distance(
    conn: &Connection,
    changeset: &str,
    distance: u64,
) -> ZResult<Option<String>> {
    let mut current = changeset.to_string();
    let mut remaining = distance;
    while remaining > 0 {
        let level = 63 - remaining.leading_zeros() as usize;
        let value = crate::repo::derived::derive(conn, "skip_list", &current)?;
        let list = decode(&value).ok_or_else(|| {
            bad(format!(
                "skip_list value for {current} is not a string list"
            ))
        })?;
        let Some(next) = list.get(level) else {
            return Ok(None);
        };
        current = next.clone();
        remaining -= 1u64 << level;
    }
    Ok(Some(current))
}

fn encode(list: &[String]) -> String {
    use crate::support::json::Json;
    Json::arr(list.iter().map(|s| Json::str(s.clone())).collect()).render()
}

fn decode(value: &str) -> Option<Vec<String>> {
    use crate::support::json::Json;
    let Json::Arr(items) = crate::support::json::parse(value).ok()? else {
        return None;
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Json::Str(s) = item else {
            return None;
        };
        out.push(s.clone());
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::tests::commit_files;
    use crate::store::tests::mem_db;

    fn chain() -> Connection {
        let conn = mem_db();
        for i in 1..=5 {
            commit_files(
                &conn,
                &format!("cs{i}"),
                &format!("c{i}"),
                &[("a.txt", &format!("line {i}\n"))],
            );
        }
        conn
    }

    #[test]
    fn skip_list_has_power_of_two_ancestors_and_answers_nth_ancestor() {
        let conn = chain();
        let value = crate::repo::derived::derive(&conn, "skip_list", "cs5").unwrap();
        assert!(crate::repo::derived::get(&conn, "skip_list", 1, "cs1")
            .unwrap()
            .is_some());
        assert_eq!(value, r#"["cs4","cs3","cs1"]"#);
        assert_eq!(
            ancestor_at_distance(&conn, "cs5", 0).unwrap().as_deref(),
            Some("cs5")
        );
        assert_eq!(
            ancestor_at_distance(&conn, "cs5", 1).unwrap().as_deref(),
            Some("cs4")
        );
        assert_eq!(
            ancestor_at_distance(&conn, "cs5", 2).unwrap().as_deref(),
            Some("cs3")
        );
        assert_eq!(
            ancestor_at_distance(&conn, "cs5", 3).unwrap().as_deref(),
            Some("cs2")
        );
        assert_eq!(
            ancestor_at_distance(&conn, "cs5", 4).unwrap().as_deref(),
            Some("cs1")
        );
        assert_eq!(ancestor_at_distance(&conn, "cs5", 5).unwrap(), None);
    }

    #[test]
    fn computing_a_skip_list_derives_the_first_parent_chain() {
        let conn = chain();
        let root = crate::repo::derived::derive(&conn, "skip_list", "cs1").unwrap();
        assert_eq!(root, "[]");
    }
}
