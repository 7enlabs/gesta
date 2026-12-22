use super::*;

// How many ancestry walks this thread has run, for the statement-counting tests. Counted per
// thread so two tests running in parallel do not share the number.
#[cfg(test)]
thread_local! {
    pub(super) static WALK_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn walk_calls_during_for_test(f: impl FnOnce()) -> usize {
    WALK_CALLS.with(|c| c.set(0));
    f();
    WALK_CALLS.with(|c| c.get())
}

// How many nodes an ancestry walk actually expanded, for the test that proves the generation
// floor prunes. Counted per thread for the same reason as WALK_CALLS.
#[cfg(test)]
thread_local! {
    pub(super) static NODES_EXPANDED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn nodes_expanded_during_for_test(f: impl FnOnce()) -> usize {
    NODES_EXPANDED.with(|c| c.set(0));
    f();
    NODES_EXPANDED.with(|c| c.get())
}

// How many changeset rows a graph read materialised, for the test that proves `is_ancestor` no
// longer builds the whole map. Counted per thread, like the other counters here.
#[cfg(test)]
thread_local! {
    pub(super) static ROWS_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn rows_read_during_for_test(f: impl FnOnce()) -> usize {
    ROWS_READ.with(|c| c.set(0));
    f();
    ROWS_READ.with(|c| c.get())
}

#[cfg(test)]
fn count_row() {
    ROWS_READ.with(|c| c.set(c.get() + 1));
}

/// Parents of a changeset. Public so a history walk outside this module can
/// follow the chain without duplicating the query.
pub fn parents_of_public(conn: &Connection, id: &str) -> ZResult<(Option<String>, Option<String>)> {
    parents_of(conn, id)
}

pub(super) fn parents_of(conn: &Connection, id: &str) -> ZResult<(Option<String>, Option<String>)> {
    Ok(conn
        .query_row(
            "SELECT parent, parent2 FROM changesets WHERE id = ?1",
            params![id],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                ))
            },
        )
        .optional()?
        .unwrap_or((None, None)))
}

/// Every changeset id reachable from `branch`'s head, following both parents so
/// a merge keeps its full history.
pub fn reachable_from(conn: &Connection, branch: &str) -> ZResult<Vec<String>> {
    match branch_head(conn, branch)? {
        Some(head) => Ok(ancestors(conn, &head)?),
        None => Ok(Vec::new()),
    }
}

/// `id` plus all its ancestors, in discovery order (newest first).
///
/// At the sizes this store was measured at the plain walk is under 10 ms, so this stays a walk and
/// the only thing it saves is the repeated SELECT: the whole parent map is read once instead of one
/// query per visited changeset. Generation numbers would let it prune, and each row now carries one
/// (see `changesets.generation`), but pruning only pays when the walk is long enough to matter and a
/// repository that has not been backfilled has no numbers to prune with. Reading the map first is the
/// part that helps every repository, old or new, so it is the part that shipped.
pub fn ancestors(conn: &Connection, id: &str) -> ZResult<Vec<String>> {
    Ok(walk_ancestors(&parent_map(conn)?, id))
}

/// The walk itself, over a parent map the caller already holds.
///
/// Split out so `merge_bases` can walk several roots without re-reading the table each time; the
/// public `ancestors` is the one-shot form with the read included.
pub(super) fn walk_ancestors(parents: &ParentMap, id: &str) -> Vec<String> {
    #[cfg(test)]
    WALK_CALLS.with(|c| c.set(c.get() + 1));
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut stack = vec![id.to_string()];
    while let Some(cur) = stack.pop() {
        if !seen.insert(cur.clone()) {
            continue;
        }
        #[cfg(test)]
        NODES_EXPANDED.with(|c| c.set(c.get() + 1));
        out.push(cur.clone());
        if let Some((p1, p2)) = parents.get(&cur) {
            if let Some(p) = p1 {
                stack.push(p.clone());
            }
            if let Some(p) = p2 {
                stack.push(p.clone());
            }
        }
    }
    out
}

/// A changeset's two parents, by id. A merge has both; everything else has one or none.
pub type ParentMap = std::collections::HashMap<String, (Option<String>, Option<String>)>;

/// The parent map plus each changeset's generation, for a walk that can prune.
///
/// The generation is "longest distance to a root plus one", recorded at commit time, so an ancestor
/// always has a strictly smaller number than its descendant. That is the property a walk uses to
/// stop: once a node's generation is at or below the target's, nothing above it can reach the
/// target, so its parents cannot either.
///
/// Kept as the readable reference the walk test compares against: `generation_floor_prunes_the_ancestry_walk`
/// asserts that the map-based walk and the row-at-a-time walk expand the same nodes, so the flat
/// version cannot quietly change the answer. Production ancestry questions now go through
/// `walk_above_bounded`, which does not build this map.
#[derive(Default)]
#[cfg_attr(not(test), allow(dead_code))]
pub struct GraphIndex {
    pub parents: ParentMap,
    pub generation: std::collections::HashMap<String, i64>,
}

impl GraphIndex {
    /// Generation of `id`, or 0 when the row predates the column. 0 means "unknown", never "root".
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn generation_of(&self, id: &str) -> i64 {
        self.generation.get(id).copied().unwrap_or(0)
    }
}

/// Read the parent map and the generation column in one query.
///
/// Test-only reference now: `is_ancestor` walks rows instead of materialising this map, and this
/// exists so the test can prove the two agree.
#[cfg_attr(not(test), allow(dead_code))]
pub fn graph_index(conn: &Connection) -> ZResult<GraphIndex> {
    let mut stmt =
        conn.prepare("SELECT id, parent, parent2, COALESCE(generation, 0) FROM changesets")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;
    let mut index = GraphIndex::default();
    for row in rows {
        #[cfg(test)]
        count_row();
        let (id, p1, p2, gen) = row?;
        index.parents.insert(id.clone(), (p1, p2));
        index.generation.insert(id, gen);
    }
    Ok(index)
}

/// Ancestors of `id`, expanding only nodes above `floor` in generation order.
///
/// `floor` is exclusive: a node whose generation is at or below it can only reach changesets at or
/// below it too, so it is never an answer to a question about something newer. `None` walks
/// everything, which is what an unbackfilled store gets.
///
/// Nodes at or below the floor are still *returned* when they are the start; they are simply not
/// expanded. For `is_ancestor` the start is the descendant, which is always above the target.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn walk_ancestors_above(
    index: &GraphIndex,
    id: &str,
    floor: Option<i64>,
) -> Vec<String> {
    #[cfg(test)]
    WALK_CALLS.with(|c| c.set(c.get() + 1));
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut stack = vec![id.to_string()];
    while let Some(cur) = stack.pop() {
        if !seen.insert(cur.clone()) {
            continue;
        }
        #[cfg(test)]
        NODES_EXPANDED.with(|c| c.set(c.get() + 1));
        out.push(cur.clone());
        // Unknown generations (0) disable pruning for that node rather than pretending it is a
        // root: a store mid-backfill still answers correctly, only slower.
        let cur_generation = index.generation_of(&cur);
        if let Some(floor) = floor {
            if cur_generation > 0 && cur_generation <= floor {
                continue;
            }
        }
        if let Some((p1, p2)) = index.parents.get(&cur) {
            if let Some(p) = p1 {
                stack.push(p.clone());
            }
            if let Some(p) = p2 {
                stack.push(p.clone());
            }
        }
    }
    out
}

/// Every changeset's parents, for a caller that will walk more than once.
///
/// `is_ancestor` is the one-shot answer and builds this map per call. A caller that asks ancestry
/// repeatedly against one history - `landed` does, at every step of its search - has to hold the map
/// itself or pay a full table read per question.
pub fn parent_map_for(conn: &Connection) -> ZResult<ParentMap> {
    parent_map_packed(conn)
}

/// `id` plus all its ancestors, walking a map the caller already holds.
///
/// `ancestors` is the one-shot form that reads the table first. A caller that walks twice over
/// the same history - `bisect` subtracts the good ancestry from the bad one - holds the map across
/// both walks instead of reading the table per call.
pub fn walk_from(parents: &ParentMap, id: &str) -> Vec<String> {
    walk_ancestors(parents, id)
}

/// Does walking parents from `desc` reach `anc`?
///
/// The map is the caller's, so a loop over candidates reads the table once rather than once per
/// candidate. This is `is_ancestor` without either the generation shortcut or the per-call read.
pub fn walk_reaches(parents: &ParentMap, desc: &str, anc: &str) -> bool {
    if desc == anc {
        return true;
    }
    walk_ancestors(parents, desc).iter().any(|id| id == anc)
}

/// The first-parent chain from `id` towards the root, newest first.
///
/// The first parent is the line a branch moved along: a merge's second parent is the work that
/// arrived, and following both would answer a different question. The bound exists because a
/// corrupt history can hold a cycle - `fsck` reports one, and a walk that ran forever would report
/// it as a hang instead.
pub fn first_parent_chain(conn: &Connection, id: &str) -> ZResult<Vec<String>> {
    const CAP: usize = 1_000_000;
    let parents = parent_map(conn)?;
    let mut out = Vec::new();
    let mut cur = Some(id.to_string());
    let mut seen = std::collections::HashSet::new();
    while let Some(at) = cur {
        // A cycle would repeat; stopping at the repeat is the bounded answer and matches what the
        // walk-based caller did before this existed.
        if !seen.insert(at.clone()) || out.len() >= CAP {
            break;
        }
        let p1 = parents.get(&at).and_then(|(p1, _p2)| p1.clone());
        out.push(at);
        cur = p1;
    }
    Ok(out)
}

/// Every changeset's parents, from the packed graph file when the store has one.
///
/// The table read below decodes every row: 50.76 ms at 100,000 changesets, measured on this box, and
/// `bisect start`, `fetch` negotiation and `push` each paid it. The packed file answers the same
/// question from one sequential 2 MB read (0.11 ms), so this tries it first and falls back to the
/// table for every store the file cannot represent: in-memory fixtures, encrypted stores, and ids
/// outside the `cs` + 12 hex shape.
///
/// The returned map is identical either way, which is what lets the callers keep taking a
/// `ParentMap` instead of growing a second code path for the packed node numbering.
pub fn parent_map_packed(conn: &Connection) -> ZResult<ParentMap> {
    match crate::store::graphpack::load(conn) {
        Some(pack) if !pack.is_empty() => Ok(pack.to_parent_map()),
        _ => parent_map(conn),
    }
}

/// Every changeset's parents, in one query.
///
/// `ancestors` used to ask the database once per visited changeset, and `merge_bases` calls it once
/// for each of its inputs and again for every common ancestor. On a linear history of n, answering
/// "what is the merge base" cost n queries plus n more per candidate. One map read costs one query
/// and answers all of them.
pub(super) fn parent_map(conn: &Connection) -> ZResult<ParentMap> {
    let mut stmt = conn.prepare("SELECT id, parent, parent2 FROM changesets")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    })?;
    let mut map = std::collections::HashMap::new();
    for row in rows {
        let (id, p1, p2) = row?;
        map.insert(id, (p1, p2));
    }
    Ok(map)
}

/// Whether `desc` is `anc` or comes after it.
///
/// The cheap direction first: generations are recorded at commit time and a child is always exactly
/// one more than its highest parent, so a descendant with a generation at or below its candidate
/// ancestor's cannot be descended from it. That check settles the common "no" without reading a row,
/// which is the case a caller asks about most - a client asking whether its head is behind, a push
/// checking that the remote moved forward.
///
/// A generation number is recorded, not derived, so a row that predates the column has NULL. NULL
/// breaks the shortcut, not the answer: the walk handles it, and the walk is the correctness path
/// either way. This is why the function is not called `is_ancestor_by_generation` - it is the answer,
/// with a shortcut where the number allows one.
pub fn is_ancestor(conn: &Connection, anc: &str, desc: &str) -> ZResult<bool> {
    if anc == desc {
        return Ok(true);
    }
    // `graph_index` reads every row of `changesets`, and this function needs the rows the walk
    // actually visits. On a 1,500-commit history that was 1,500 rows read to answer one boolean, and
    // `landed` asks this before its own walk, so every `landed` paid it too. The generation of the
    // two endpoints is all the shortcut needs, and it is two indexed lookups.
    let (g_anc, g_desc) = (
        generation_of_one(conn, anc)?,
        generation_of_one(conn, desc)?,
    );
    // Zero means the column was NULL, which is also what a missing row returns. A missing row cannot
    // be an ancestor, and a NULL generation cannot be trusted, so only a non-zero pair is a shortcut.
    if g_anc > 0 && g_desc > 0 && g_desc <= g_anc {
        return Ok(false);
    }
    // Nothing at or below the candidate's generation can be one of its ancestors' ancestors, so the
    // walk stops there. That is the whole win on a long history: `is_ancestor` from a tip to a root
    // used to expand every node, and now expands only the nodes between them.
    let floor = if g_anc > 0 { Some(g_anc) } else { None };
    walk_above_bounded(conn, desc, floor, anc)
}

/// One changeset's generation, or 0 when the row is absent or the column is NULL.
fn generation_of_one(conn: &Connection, id: &str) -> ZResult<i64> {
    Ok(conn
        .query_row(
            "SELECT COALESCE(generation, 0) FROM changesets WHERE id = ?1",
            params![id],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(0))
}

/// The same walk as [`walk_ancestors_above`], reading each node's parents from the database instead
/// of from a map the caller paid a full table scan for.
///
/// `stop_at` lets the walk end as soon as the answer is known: for `is_ancestor` there is no reason
/// to enumerate the rest of the ancestry after the target has been seen.
fn walk_above_bounded(
    conn: &Connection,
    id: &str,
    floor: Option<i64>,
    stop_at: &str,
) -> ZResult<bool> {
    #[cfg(test)]
    WALK_CALLS.with(|c| c.set(c.get() + 1));
    let mut seen = HashSet::new();
    let mut stack = vec![id.to_string()];
    while let Some(cur) = stack.pop() {
        if !seen.insert(cur.clone()) {
            continue;
        }
        #[cfg(test)]
        NODES_EXPANDED.with(|c| c.set(c.get() + 1));
        if cur == stop_at {
            return Ok(true);
        }
        // Unknown generations (0) disable pruning for that node rather than pretending it is a
        // root: a store mid-backfill still answers correctly, only slower.
        if let Some(floor) = floor {
            let g = generation_of_one(conn, &cur)?;
            if g > 0 && g <= floor {
                continue;
            }
        }
        let (p1, p2) = parents_of(conn, &cur)?;
        if let Some(p) = p1 {
            stack.push(p);
        }
        if let Some(p) = p2 {
            stack.push(p);
        }
    }
    Ok(false)
}

/// Best common ancestor of two changesets: the common ancestor that every other
/// common ancestor also reaches. This is what a three-way merge diffs against.
/// Every best common ancestor of `a` and `b`, sorted newest first.
///
/// A merge base is a common ancestor that no other common ancestor reaches. For an ordinary fork there
/// is one, and a three-way merge needs exactly that. For a criss-cross - two branches that each merged
/// the other, then diverged again - there are two or more, and picking one silently discards the
/// other's changes. git reports all of them and a recursive merge builds a virtual base from the set.
///
/// Returning the set is the honest shape. `merge_base` is the single-answer form, for callers that can
/// only use one, and it says which it picked by being a different function.
pub fn merge_bases(conn: &Connection, a: &str, b: &str) -> ZResult<Vec<String>> {
    // A changeset is its own best common ancestor with itself. Answering it before the map matters:
    // `merge-base HEAD HEAD` is how a tool asks the question, and without this guard it fell through
    // to the full walk because the generation shortcut below only runs for two different ids.
    if a == b {
        return Ok(vec![a.to_string()]);
    }
    // The common case is one side already containing the other: a push that fast-forwards, a
    // branch that has not moved. The answer is the ancestor itself, and generations settle it
    // without building a map. Answered here because the map below is the expensive part.
    {
        let gen = |id: &str| -> i64 {
            conn.query_row(
                "SELECT COALESCE(generation, 0) FROM changesets WHERE id = ?1",
                params![id],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
        };
        let (ga, gb) = (gen(a), gen(b));
        // A candidate can only be the ancestor of the other if its generation is lower. That rules
        // out half of the two cases before any walk, and the walk settles which.
        if ga > 0 && gb > 0 && ga != gb {
            let (older, newer) = if ga < gb { (a, b) } else { (b, a) };
            if is_ancestor(conn, older, newer)? {
                return Ok(vec![older.to_string()]);
            }
        }
    }

    // One parent map for the whole answer. The N+1 shape this replaces read the map once per
    // `ancestors` call: twice for the inputs, then once per common ancestor, which on a history
    // that forked and re-merged is the largest part of the cost.
    let parents = parent_map(conn)?;
    let anc_a: HashSet<String> = walk_ancestors(&parents, a).into_iter().collect();
    let common: Vec<String> = walk_ancestors(&parents, b)
        .into_iter()
        .filter(|x| anc_a.contains(x))
        .collect();
    if common.is_empty() {
        return Ok(Vec::new());
    }

    // Cheap path: one common ancestor is its own answer, and the reachability map below is the
    // expensive part of this function.
    if common.len() == 1 {
        return Ok(common);
    }

    // `common` is closed under ancestry: every ancestor of a common ancestor is one too. So a
    // candidate is best exactly when no other common ancestor has it as a direct parent - a path of
    // two or more steps passes through a common node, whose parent is marked here as well.
    // The shape this replaces walked from every common candidate to every other, which on a history
    // where both sides share most of it is n walks over n rows per candidate.
    let is_common: HashSet<&str> = common.iter().map(|s| s.as_str()).collect();
    let mut reached_by_child: HashSet<&str> = HashSet::new();
    for c in &common {
        if let Some((p1, p2)) = parents.get(c) {
            for p in [p1, p2].into_iter().flatten() {
                if is_common.contains(p.as_str()) {
                    reached_by_child.insert(p.as_str());
                }
            }
        }
    }

    let mut best: Vec<(String, i64)> = Vec::new();
    for cand in &common {
        if reached_by_child.contains(cand.as_str()) {
            continue;
        }
        let ts: i64 = conn
            .query_row(
                "SELECT created_at FROM changesets WHERE id = ?1",
                params![cand],
                |r| r.get(0),
            )
            .unwrap_or(0);
        best.push((cand.clone(), ts));
    }

    // Newest first, then by id so the order does not depend on the ancestor walk's traversal order.
    best.sort_by(|x, y| y.1.cmp(&x.1).then_with(|| x.0.cmp(&y.0)));
    Ok(best.into_iter().map(|(id, _)| id).collect())
}

/// The single best common ancestor, or none.
///
/// For a criss-cross this picks the newest and silently drops the rest, which is why `merge_bases`
/// exists. Kept for the callers whose answer is a base to diff against rather than a base to merge
/// from, and they should be audited one at a time rather than changed together.
pub fn merge_base(conn: &Connection, a: &str, b: &str) -> ZResult<Option<String>> {
    Ok(merge_bases(conn, a, b)?.into_iter().next())
}
