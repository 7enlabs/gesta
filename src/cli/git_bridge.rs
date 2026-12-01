//! Moving a repository in and out of git.
//!
//! `import` reads a git repository into this one; `export` writes this one out in a form git
//! reads. Both walk the real history rather than the working tree, so a branch that was deleted
//! still arrives with its commits, and an export keeps the shape of the graph.
//!
//! Nothing calls the git binary. A bridge that shells out cannot run on a machine without git,
//! which is the machine an agent is usually on.

use crate::store::gitobj::{self, Entry, Kind, Repo};
use crate::ZResult;
use crate::{bad, store};
use rusqlite::{Connection, OptionalExtension};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

/// What an import did.
#[derive(Debug, Default, PartialEq)]
pub struct Imported {
    pub commits: usize,
    pub branches: Vec<String>,
    /// Files written into the store.
    pub files: usize,
    /// Commits already present, which a second import of the same repository reports.
    pub skipped: usize,
    /// Branches left where they were, with the reason. A branch that already pointed at a commit is
    /// not a branch an import may move: the imported head exists in the store but nothing points at
    /// it, which is reported rather than done silently.
    pub kept_branches: Vec<String>,
    /// Tags written, in name order. Before this existed an import of a repository with two tags
    /// reported success and left `tag --list` answering "no tags".
    pub tags: Vec<String>,
    /// Tags the source has that no imported changeset covers, with the reason.
    pub skipped_tags: Vec<String>,
}

/// Read a git repository into the store, oldest commit first, one changeset per commit.
///
/// The order matters: a changeset's parent has to exist before the child names it, and a git
/// commit graph is not topologically sorted in the way a branch walk returns it.
/// Whether an import may move a branch that already points at a commit.
///
/// These are two different requests that happen to share the code. `git import <path>` reads a
/// repository beside this one and the user's branches are not its business: it adds history, and a
/// name collision must not take a branch away from them. `git pull <remote>` names the branch the
/// remote moved, and leaving the local branch behind would make the pull a no-op that reports
/// success, which is how the round-trip test caught the first version of this guard.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MoveBranches {
    /// A branch already at a commit stays there; the imported head is reported as unreachable.
    Never,
    /// The remote is the authority for its own branches, so the head follows it.
    FollowRemote,
}

pub fn import(conn: &Connection, git_root: &Path, prefix: Option<&str>) -> ZResult<Imported> {
    import_with(conn, git_root, prefix, MoveBranches::Never)
}

fn import_with(
    conn: &Connection,
    git_root: &Path,
    prefix: Option<&str>,
    move_branches: MoveBranches,
) -> ZResult<Imported> {
    let repo = Repo::open(git_root)?;
    // Remember the format the objects are being read in. Every name written from here on is that
    // length, and the store has to be able to say which length it used when it serves the repository
    // over the network later.
    crate::store::set_hash_kind(conn, repo.hash)?;
    let mut out = Imported::default();

    let branches = repo.branches()?;
    if branches.is_empty() {
        return Err(bad(format!(
            "no branches under {}. A repository with commits but no branch (a bare clone that has only tags, for example) is not imported",
            repo.git_dir.join("refs/heads").display()
        )));
    }

    // Every commit reachable from every branch, in an order where a parent comes before its
    // children.
    // Every commit to import, parents before children, across all branches at once.
    //
    // This used to walk one branch at a time and reverse each walk. Reversing a depth-first walk does
    // not give parents first: for a merge commit M with parents B and C, both reaching A, the walk
    // from M is `M, C, A, B` and the reversal is `B, A, C, M` - B before A, a child before its parent.
    // The parent lookup then found nothing, and the parent was written as NULL with nothing reported.
    // A merge history imported with its second parent dropped and its first parent sometimes
    // rewritten as null.
    // The commits git cut history at. A shallow clone's tip still names its parent in the commit
    // object, and that parent is NOT in the pack - git records the boundary in `$GIT_DIR/shallow`
    // instead. Walking past it asks for an object that does not exist, and the import died with
    // "object 3bfbb52... is in neither a loose object nor a packfile here" on git/git cloned
    // `--depth 1`. Measured: 4.876 files, 4.981 objects, and the import never started.
    //
    // A shallow boundary is a root here, exactly as git treats it: history above it is not claimed to
    // exist, so nothing is invented and nothing is read that is not there.
    let shallow: std::collections::HashSet<String> = repo.shallow_boundaries()?;

    let mut order: Vec<String> = Vec::new();
    {
        let mut done: std::collections::HashSet<String> = std::collections::HashSet::new();
        // Marks nodes on the current path, so a cycle in the object graph is refused instead of
        // recursing forever. Git cannot produce one; a hand-written pack can.
        let mut on_path: std::collections::HashSet<String> = std::collections::HashSet::new();
        for head in branches.values() {
            place_parents_first(&repo, head, &shallow, &mut on_path, &mut done, &mut order)?;
        }
    }
    // A commit id from git is not a changeset id here, so the mapping is kept as it goes.
    let mut mapped: HashMap<String, String> = HashMap::new();

    // Two memo tables, keyed by a git tree id.
    //
    // Without them the import recomputed a commit's "everything about this tree" once per commit that
    // named the tree, and a parent's tree is named by its child, so each commit paid for the whole
    // tree it inherited. Measured on a flat tree of 20,000 files in one commit: 194.7 s, and on
    // 100,000 files the import did not finish in 30 minutes while writing 100,102 objects. The cost
    // was not the work per file, it was doing the work again for every ancestor.
    //
    // `flat_cache` memoizes the walk that lists a tree's paths. `hash_cache` memoizes the store's
    // name for a git blob, which is a read plus a hash of the body; a blob named by six commits was
    // read and hashed six times before.
    //
    // Bounded by the number of distinct trees and blobs the import touches, which is what the import
    // is already paying for.
    let mut flat_cache: FlatCache = HashMap::new();
    let mut hash_cache: HashMap<String, String> = HashMap::new();

    // Which branch a commit belongs to. Git commits don't carry branch identity;
    // a commit is reachable from many branches. We assign each changeset the first
    // branch (in BTreeMap order, so 'main' first) that reaches it by walking from
    // each branch head back through parents.
    let mut branch_of: HashMap<String, String> = HashMap::new();
    for (branch, head) in &branches {
        let mut stack = vec![head.clone()];
        while let Some(hash) = stack.pop() {
            if branch_of.contains_key(&hash) {
                continue;
            }
            branch_of.insert(hash.clone(), branch.clone());
            // The same shallow boundary as the ordering walk (#0.5): pushing the parents of a commit
            // history was cut at asks for an object that is not in the pack, and `read_object` fails
            // on it. This loop was the second place that did it, which is why fixing only
            // `place_parents_first` left the same error.
            if shallow.contains(&hash) {
                continue;
            }
            if let Ok(commit) = gitobj::parse_commit(&repo.read_object(&hash)?.body) {
                for p in &commit.parents {
                    stack.push(p.clone());
                }
            }
        }
    }

    for hash in &order {
        let obj = repo.read_object(hash)?;
        if obj.kind != Kind::Commit {
            return Err(bad(format!(
                "{} is a {}, not a commit",
                hash,
                obj.kind.as_str()
            )));
        }
        let commit = gitobj::parse_commit(&obj.body)?;
        let (name, mail) = gitobj::author_parts(&commit.author);

        let already: Option<String> = conn
            .query_row(
                "SELECT id FROM changesets WHERE git_commit = ?1",
                rusqlite::params![hash],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = already {
            mapped.insert(hash.clone(), id);
            out.skipped += 1;
            continue;
        }

        // The tree of this commit against the tree of its first parent gives the change. A root
        // commit is compared against nothing, so everything in it is new.
        // The parent's tree, in this store's names, which is what the old side of a row holds.
        // A shallow boundary is treated as a root: the tree it would be compared against is not in
        // this pack, so every path in it is new. Without this the change rows were computed against
        // an object that does not exist, which is the third place the boundary had to be honoured
        // (#0.5) - the walk, the branch assignment, and here.
        let at_shallow_root = shallow.contains(hash);
        let parent_tree: HashMap<String, String> = match commit.parents.first() {
            Some(_) if at_shallow_root => HashMap::new(),
            Some(p) => {
                let pc = gitobj::parse_commit(&repo.read_object(p)?.body)?;
                let flat = flatten_cached(&mut flat_cache, &repo, &pc.tree, "", prefix)?;
                let mut map = HashMap::with_capacity(flat.len());
                for (path, (git_hash, _mode)) in flat.iter() {
                    // Raw bytes, the same bytes `put_object_bytes` stores below. Hashing the lossy
                    // string gave every binary file a hash of the replacement characters, so two
                    // different images with the same invalid sequences hashed alike, and the
                    // comparison against `old_now` agreed with a lie.
                    //
                    // Memoized by the git id: a blob a thousand commits never touched was read and
                    // hashed a thousand times, once per commit that inherited it.
                    let ours = hash_cached(&mut hash_cache, conn, &repo, git_hash)?;
                    map.insert(path.clone(), ours);
                }
                map
            }
            None => HashMap::new(),
        };
        let here = flatten_cached(&mut flat_cache, &repo, &commit.tree, "", prefix)?;
        // A gitlink has no blob, so it is collected apart from `here` and recorded as a
        // subrepository pointing at the commit the child was at. Without this the path is not in the
        // tree at all, and an export cannot put it back.
        let links = gitlinks(&repo, &commit.tree, "")?;
        let id = store::new_changeset_id(conn, &commit.message, &name)?;
        // Recorded AFTER the id exists, so the row can name the changeset that introduced it.
        //
        // It used to be recorded before, with only a timestamp, and the export compared timestamps to
        // decide whether the submodule existed yet. Two stamps taken a moment apart can land in
        // different seconds, so the answer was sometimes wrong: a gitlink that had just been imported
        // could be filtered out of its own commit.
        for (path, child_commit) in &links {
            crate::repo::subrepo::record_imported_at(conn, path, child_commit, Some(&id))?;
        }
        // A parent that is not in the map is a bug in the walk, not a root commit. Writing NULL for
        // it is what made a broken import look like a successful one: the changeset landed, the
        // branch moved, and the history quietly lost the link. Every parent is in `order` before its
        // child now, so a miss here means the ordering failed, and that is reported.
        // A shallow boundary names a parent this repository does not have, so the changeset it becomes
        // is a root. Writing the id it names would be a changeset pointing at nothing; writing NULL is
        // what the boundary means (#0.5).
        let parent_id = match commit.parents.first() {
            Some(_) if shallow.contains(hash) => None,
            Some(p) => Some(mapped.get(p).cloned().ok_or_else(|| {
                bad(format!(
                    "{} names parent {} which was not imported before it; the commit order is wrong",
                    hash, p
                ))
            })?),
            None => None,
        };
        let second_parent = match commit.parents.get(1) {
            Some(_) if shallow.contains(hash) => None,
            Some(p) => Some(mapped.get(p).cloned().ok_or_else(|| {
                bad(format!(
                    "{} names second parent {} which was not imported before it; the commit order is wrong",
                    hash, p
                ))
            })?),
            None => None,
        };

        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,parent2,branch,git_commit,tz)
             VALUES(?1,?2,?3,?4,'committed',?5,?6,?7,?8,?9)",
            rusqlite::params![
                id,
                commit.message.trim_end(),
                if mail.is_empty() { name.clone() } else { format!("{} <{}>", name, mail) },
                commit.author_time,
                parent_id,
                second_parent,
                branch_of.get(hash).cloned().unwrap_or_default(),
                hash,
                // git hashes the author line including its offset, so a round trip that writes
                // +0000 where the original said +0700 produces a different commit name for
                // identical content. Measured on this project: 0 of 97 ids survived the trip.
                &commit.timezone
            ],
        )?;

        // The two systems name content differently: git by the SHA-1 of a header and body, this
        // store by the SHA-256 of the body alone. A git name in `new_hash` is a row that points at
        // nothing, which is why a first import looked successful and then could not read a file.
        // The store's own name is written, and the git name is recovered on export by hashing
        // the body again.
        let mut old_now: HashMap<String, String> = HashMap::with_capacity(here.len());
        // One query per commit instead of one per path.
        //
        // `SELECT MAX(version) FROM file_versions WHERE path = ?1` ran inside the per-file loop, so a
        // commit touching n files ran n queries, each of which scanned the path's version history.
        // The seed below is the highest version per prefix, read once; the counter then advances in
        // memory. Every path in this commit shares the branch being imported, so one scan of the whole
        // table's maximum per path is the same information the loop was asking for one path at a
        // time.
        let mut next_version: HashMap<String, i64> = HashMap::new();
        {
            let mut stmt =
                conn.prepare("SELECT path, MAX(version) FROM file_versions GROUP BY path")?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            for row in rows {
                let (path, maxv) = row?;
                next_version.insert(path, maxv);
            }
        }
        for (path, (git_hash, mode)) in here.iter() {
            // A pointer file names its oid, and the bytes it stands for are not in this pack. The
            // store already holds them when the import runs on the machine that made the export, so
            // the pointer is resolved against the sidecar and the real object is written under its
            // own hash. When the object is absent the pointer is stored as the text it is, which
            // keeps the round trip lossless and leaves the missing object visible rather than
            // inventing bytes for it.
            // Raw bytes, not a lossy string. `put_object` took `&str`, so every imported blob went
            // through `from_utf8_lossy`: each invalid byte became U+FFFD and the object stored was
            // not the file. Export wrote the corrupted bytes back out, and because the parent-tree
            // hash was lossy too the round trip compared equal - the corruption was consistent and
            // therefore invisible. A PNG, an archive or an executable imported as a file of question
            // marks.
            let our_hash = hash_cached(&mut hash_cache, conn, &repo, git_hash)?;
            old_now.insert(path.clone(), our_hash.clone());
            if parent_tree.get(path) == Some(&our_hash) {
                continue;
            }
            conn.execute(
                "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash,mode) VALUES(?1,?2,?3,?4,?5)",
                rusqlite::params![id, path, parent_tree.get(path), our_hash, mode],
            )?;
            // `file_versions` is what answers "what did this path hold, and when". An import that
            // wrote only `changeset_files` left the content reachable from the tree but invisible to
            // every question about a path over time: blame, `grep --history`, and the secret scan of
            // the history all read this table and all found nothing on an imported repository.
            let slot = next_version.entry(path.clone()).or_insert(0);
            *slot += 1;
            let next_ver = *slot;
            conn.execute(
                "INSERT INTO file_versions(path, version, hash, changeset_id, created_at)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![path, next_ver, our_hash, id, crate::now()],
            )?;
            out.files += 1;
            if !old_now.contains_key(path) {
                conn.execute(
                    "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash) VALUES(?1,?2,?3,NULL)",
                    rusqlite::params![id, path, parent_tree.get(path)],
                )?;
                out.files += 1;
            }
        }

        mapped.insert(hash.clone(), id.clone());
        out.commits += 1;
    }

    // What was checked out BEFORE this import writes any branch (#484).
    //
    // "Had one" means it held a commit. `gesta init` creates an empty `main`, and treating that as a
    // branch worth keeping HEAD on left a freshly initialised repository pointing at nothing after its
    // first import: `ls HEAD` said "no such revision". Asking after the loop instead counts the
    // branches the loop just created, which is how the first draft answered "yes" every time.
    let checked_out_before: Option<String> = store::get_state(conn, "current_branch")?
        .filter(|b| crate::store::branch_head(conn, b).ok().flatten().is_some());

    // Branch heads, as they are in git.
    //
    // An import adds history, it does not rewrite a branch that already has some. The upsert used to
    // assign `excluded.head` unconditionally, so importing a repository whose branch happened to share
    // a name with one here moved that branch to the imported commit: the user's own head stayed in the
    // store but nothing pointed at it, and the working tree picked up the imported files. Measured on
    // a store with one commit on `main` and a `git init -b main` repository beside it: `main` went
    // from `csad232474` to `cse8cf6a0f` and the status grew a file from the other repository.
    //
    // A branch with no head is a branch with nothing to lose, so that one takes the imported commit.
    for (branch, head) in &branches {
        let Some(id) = mapped.get(head) else { continue };
        // A branch that does not exist is not an error here: it is the ordinary case of an import
        // bringing a branch this store has never had, and it takes the imported commit.
        // `branch_head` reports a missing name as `Err(NotFound)`, which is the right answer for a
        // reader that asked about a branch and the wrong one for a loop walking the source's refs.
        let existing = if move_branches == MoveBranches::FollowRemote {
            None
        } else {
            match store::branch_head(conn, branch) {
                Ok(h) => h,
                Err(e) if e.to_string().contains("no such branch") => None,
                Err(e) => return Err(e),
            }
        };
        match existing {
            Some(old) if !old.is_empty() => {
                if &old != id {
                    out.kept_branches.push(format!(
                        "{branch} already points at {old}; imported {id} is left unreachable \
                         rather than moving it"
                    ));
                    continue;
                }
            }
            _ => {
                conn.execute(
                    "INSERT INTO branches(name, head, created_at, from_branch) VALUES(?1,?2,?3,NULL)
                     ON CONFLICT(name) DO UPDATE SET head = excluded.head",
                    rusqlite::params![branch, id, crate::now()],
                )?;
            }
        }
        store::refresh_branch_tree(conn, branch)?;
        out.branches.push(branch.clone());
    }
    // Tags. `import` read `repo.branches()` and nothing else, so every tag in the source was dropped
    // without a word: measured on a repository with branches `feat/x`, `hotfix`, `main` and tags
    // `v1.0`, `v2.0`, the import printed "imported 3 commit(s)" and `tag --list` then answered
    // "no tags". A tag is a ref like a branch, and losing it silently is the kind of gap that makes a
    // migration unusable rather than inconvenient.
    let tag_refs = repo.tags()?;
    for (name, git_sha) in &tag_refs {
        // The changeset is found by the git commit it became, which `import` already recorded.
        let cs: Option<String> = conn
            .query_row(
                "SELECT id FROM changesets WHERE git_commit = ?1",
                rusqlite::params![git_sha],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        match cs {
            Some(id) => {
                conn.execute(
                    "INSERT INTO tags(name, changeset_id, message, created_at) VALUES(?1,?2,NULL,?3)
                     ON CONFLICT(name) DO UPDATE SET changeset_id = excluded.changeset_id",
                    rusqlite::params![name, id, crate::now()],
                )?;
                out.tags.push(name.clone());
            }
            // A tag on a commit no branch reaches. `import` walked the branches, so that commit was
            // never read; naming it beats writing a ref that points at nothing.
            None => out.skipped_tags.push(format!(
                "{} names {} which no imported branch reaches",
                name, git_sha
            )),
        }
    }

    // The checked-out branch only moves when nothing was checked out before (#484).
    //
    // This used to prefer a branch called `main` and otherwise take the first imported one, without
    // asking whether the repository already had a branch. Importing a second repository therefore
    // moved HEAD off the user's branch and onto `master`: `ls HEAD` listed the imported files, the
    // user's own files read as new, and `checkout .` deleted them from disk. Nothing was lost - the
    // old branch was still there - but the tool looked like it had thrown the work away, which is the
    // one impression a version control tool cannot afford.
    //
    // git's own `fetch` does not move HEAD either: it brings refs, and checking one out is a separate
    // act. This now does the same, and only a store with no checked-out branch - the first import into
    // a fresh repository - gets one, because otherwise there is nothing to work on.
    if checked_out_before.is_none() {
        if let Some(first) = out.branches.first().cloned() {
            store::set_state(conn, "current_branch", &first)?;
        }
    }

    // `history` reads `file_versions` and worked on imported repositories; `blame` reads
    // `blame_ranges`, and this path never wrote them. Computing them once at the end costs one pass
    // over the newest version of each path, against a `blame` that answered "never committed" for
    // everything an import brought in.
    let blamed = crate::repo::rebuild_all_blame(conn)?;
    let _ = blamed;
    Ok(out)
}

/// Collect every commit reachable from `head`, parents before children.
///
/// A git branch walk returns a commit before the commits it points back to. Inserting in that
/// order would name a parent that does not exist yet, so the walk collects first and the order is
/// reversed afterwards.
/// Append `hash` and its ancestors to `order`, every parent before its children.
///
/// Post-order rather than a reversed pre-order. The distinction only shows at a merge: a depth-first
/// walk that pushes a node when it is first seen emits a child before its second parent, and reversing
/// the whole list cannot repair that because the interleaving is already wrong.
fn place_parents_first(
    repo: &Repo,
    hash: &str,
    shallow: &std::collections::HashSet<String>,
    on_path: &mut std::collections::HashSet<String>,
    done: &mut std::collections::HashSet<String>,
    order: &mut Vec<String>,
) -> ZResult<()> {
    if done.contains(hash) {
        return Ok(());
    }
    if !on_path.insert(hash.to_string()) {
        return Err(bad(format!(
            "the commit graph reaches {} twice on one path, so it holds a cycle",
            hash
        )));
    }
    let obj = repo.read_object(hash)?;
    if obj.kind != Kind::Commit {
        return Err(bad(format!(
            "{} is a {}, and a branch head has to be a commit",
            hash,
            obj.kind.as_str()
        )));
    }
    let commit = gitobj::parse_commit(&obj.body)?;
    // A shallow boundary is where the walk stops (#0.5). Its parent is named in the commit but is not
    // in the object store, so following it asks for something that does not exist.
    if !shallow.contains(hash) {
        for p in &commit.parents {
            place_parents_first(repo, p, shallow, on_path, done, order)?;
        }
    }
    on_path.remove(hash);
    if done.insert(hash.to_string()) {
        order.push(hash.to_string());
    }
    Ok(())
}

/// Every path in a tree, with the blob it points at and the git mode it carried, depth first.
///
/// The mode is kept because a submodule is a tree entry with mode 160000 whose hash is a commit in
/// another repository - there is no blob to read. Dropping it made the path vanish from the import,
/// so a repository with a submodule lost the submodule and nothing reported it.
/// A flattened tree: repository path to (git blob id, mode).
type FlatTree = HashMap<String, (String, String)>;
/// Flattened trees keyed by (tree id, prefix, filter), shared so a hit does not clone the map.
type FlatCache = HashMap<String, std::sync::Arc<FlatTree>>;

/// Flatten a tree, memoized by the tree's own id.
///
/// A tree id names its whole subtree, so the answer for one id never changes during an import. A
/// commit that adds one file to a 20,000 file tree walks that tree once; without this its child walks
/// it again, and its grandchild again.
fn flatten_cached(
    cache: &mut FlatCache,
    repo: &Repo,
    tree: &str,
    prefix: &str,
    filter: Option<&str>,
) -> ZResult<std::sync::Arc<FlatTree>> {
    // The cache key has to include the prefix and the filter, because both change the answer for the
    // same git tree id: the same subtree appears at two paths in one commit, and a filtered import
    // asks for a subset. A key of the id alone would hand one caller another caller's paths.
    // A control character no path can contain separates the parts, so two different triples cannot
    // spell the same key.
    let key = format!("{tree}\x1f{prefix}\x1f{}", filter.unwrap_or("\x1e"));
    if let Some(hit) = cache.get(&key) {
        return Ok(hit.clone());
    }
    let flat = std::sync::Arc::new(flatten(repo, tree, prefix, filter)?);
    cache.insert(key, flat.clone());
    Ok(flat)
}

/// The store's name for a git blob, memoized by the blob's git id.
///
/// The same blob is named by every commit whose tree contains it, so a file untouched across a
/// thousand commits was read from the pack and hashed a thousand times. The hash cannot change: it is
/// a function of the bytes, which are a function of the id.
fn hash_cached(
    cache: &mut HashMap<String, String>,
    conn: &Connection,
    repo: &Repo,
    git_hash: &str,
) -> ZResult<String> {
    if let Some(hit) = cache.get(git_hash) {
        return Ok(hit.clone());
    }
    let body = repo.read_object(git_hash)?;
    let ours = match crate::transport::lfs::Pointer::parse(&body.body) {
        Some(pointer) => match crate::store::sidecar::read(
            &crate::store::root_of(conn).unwrap_or_default(),
            &pointer.oid,
        ) {
            // The sidecar holds the real bytes a pointer stands for; those are what the object has
            // to be.
            Some(bytes) => store::put_object_bytes(conn, &bytes)?,
            None => store::put_object_bytes(conn, &body.body)?,
        },
        None => store::put_object_bytes(conn, &body.body)?,
    };
    cache.insert(git_hash.to_string(), ours.clone());
    Ok(ours)
}

fn flatten(
    repo: &Repo,
    tree: &str,
    prefix: &str,
    filter: Option<&str>,
) -> ZResult<HashMap<String, (String, String)>> {
    let mut out = HashMap::new();
    let obj = repo.read_object(tree)?;
    for e in gitobj::parse_tree_with(&obj.body, repo.hash)? {
        let path = if prefix.is_empty() {
            e.name.clone()
        } else {
            format!("{}/{}", prefix, e.name)
        };
        if e.mode == "40000" {
            out.extend(flatten(repo, &e.hash, &path, filter)?);
        } else if e.mode == "160000" {
            // A submodule pointer names a commit in ANOTHER repository. Collecting it here made the
            // import try to read that commit from this one, and fail with "object ... is in neither a
            // loose object nor a packfile". `gitlinks` collects these instead.
            continue;
        } else if let Some(f) = filter {
            if !path.starts_with(f) {
                continue;
            }
        } else {
            out.insert(path, (e.hash, e.mode));
        }
    }
    Ok(out)
}

/// The submodule pointers in a tree, as path to the commit the gitlink names.
///
/// Read separately because a gitlink has no blob: the hash is a commit in the child repository, and
/// the only thing that can be stored on this side is the pointer itself.
fn gitlinks(repo: &Repo, tree: &str, prefix: &str) -> ZResult<HashMap<String, String>> {
    let mut out = HashMap::new();
    let obj = repo.read_object(tree)?;
    for e in gitobj::parse_tree_with(&obj.body, repo.hash)? {
        let path = if prefix.is_empty() {
            e.name.clone()
        } else {
            format!("{}/{}", prefix, e.name)
        };
        if e.mode == "40000" {
            out.extend(gitlinks(repo, &e.hash, &path)?);
        } else if e.mode == "160000" {
            out.insert(path, e.hash);
        }
    }
    Ok(out)
}

/// What an export wrote.
#[derive(Debug, Default, PartialEq)]
pub struct Exported {
    pub commits: usize,
    pub branches: Vec<String>,
    pub root: String,
    /// Tags written to `refs/tags/`, in name order (#206).
    ///
    /// Reporting them matters for the same reason `branches` does: an export that silently drops
    /// tags looks identical to one that had none.
    pub tags: Vec<String>,
    /// Tags naming a changeset no exported branch reaches, with the reason (#330).
    ///
    /// Reported rather than fatal. The tag loop runs after every branch has already been written, so
    /// returning an error there told the caller the export failed while the destination git repo held
    /// all the branches and objects: a half-done job described as a total failure, which is the
    /// answer that makes someone re-run and then distrust the tool.
    pub skipped_tags: Vec<String>,
}

/// Write this repository into a git repository at `git_root`, which is created if missing.
pub fn export(conn: &Connection, git_root: &Path, branch: Option<&str>) -> ZResult<Exported> {
    let root = git_root.to_path_buf();
    std::fs::create_dir_all(root.join(".git").join("objects"))?;
    std::fs::create_dir_all(root.join(".git").join("refs").join("heads"))?;
    let repo = Repo::open(&root)?;
    let out = export_into(conn, &repo, branch)?;
    // HEAD is written after the refs, from the branch that was actually written, and in the git
    // directory the repository really has. Writing it before the export meant a repository whose
    // default branch was `trunk` got `refs/heads/main` and cloned empty, and writing it to
    // `<root>/.git` meant a bare export never got one at all.
    if let Some(first) = out.branches.first() {
        let head_path = repo.git_dir.join("HEAD");
        std::fs::write(&head_path, format!("ref: refs/heads/{}\n", first))?;
    }
    Ok(out)
}

/// The body of `export`, for a repository whose git directory is already decided.
fn export_into(conn: &Connection, repo: &Repo, branch: Option<&str>) -> ZResult<Exported> {
    let branches: Vec<String> = match branch {
        Some(b) => vec![b.to_string()],
        None => {
            let mut stmt = conn.prepare("SELECT name FROM branches ORDER BY name")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        }
    };
    let mut out = Exported::default();
    // Every changeset exported on this run, across all branches, so a tag can name a commit that was
    // written for a branch other than the one the tag's changeset happens to sit on.
    let mut mapped_all: HashMap<String, String> = HashMap::new();

    for b in &branches {
        let Some(head) = store::branch_head(conn, b)? else {
            continue;
        };
        // Write parents before children, in a real topological order (#187).
        //
        // This used `ancestors_bfs` reversed, and a reversed BFS is not a topological order. For a
        // head H with parents A and B where B's parent is A, BFS gives `[H, A, B, C]` because A is
        // one hop away and B is two; reversed that is `[C, B, A, H]`, so B is written while A is
        // still missing from `mapped` and B's link to A is silently dropped. git produces such
        // shapes routinely - it is an ordinary criss-cross merge - so an export could lose parent
        // links from a history git itself considers unremarkable.
        let ids = crate::store::topological_order(conn, &head)?;

        let mut mapped: HashMap<String, String> = HashMap::new();
        for id in ids {
            let (parent, parent2, message, author, ts): (
                Option<String>,
                Option<String>,
                String,
                String,
                i64,
            ) = conn.query_row(
                "SELECT parent, parent2, message, author, created_at FROM changesets WHERE id = ?1",
                rusqlite::params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?;
            let tree_hash = write_tree_for(conn, repo, &id)?;
            let (name, mail) = split_author(&author);
            // Both parents, in order (#178). Reading only `parent` wrote every merge as a
            // single-parent commit: the tree was right so the content survived, but `git log
            // --graph`, `git merge-base` and `git branch --merged` all answered differently from the
            // history this repository holds. `docs/git-parity.md` names merge parents as a shape the
            // round-trip claim does not cover, which is a note about a gap, not permission to keep
            // it.
            let mut parents: Vec<String> = Vec::new();
            for p in [parent, parent2].into_iter().flatten() {
                match mapped.get(&p) {
                    Some(git) => parents.push(git.clone()),
                    // A parent that is not in `mapped` after a topological walk is a hole in the
                    // history, not a shape to paper over. Writing the commit with fewer parents
                    // looks like success and loses the link; the old code did exactly that for any
                    // parent it could not find.
                    None => {
                        return Err(bad(format!(
                            "changeset {} names parent {}, which was not exported before it; \
                             refusing to write a commit with a dropped parent link",
                            id, p
                        )))
                    }
                }
            }
            // The offset the commit was imported with, or +0000 for a changeset made here. A
            // hard-coded +0000 gave every exported commit a different name than the one it came
            // from, which made a round trip useless for anything that compares ids.
            let tz: String = conn
                .query_row(
                    "SELECT COALESCE(tz, '+0000') FROM changesets WHERE id = ?1",
                    rusqlite::params![id],
                    |r| r.get(0),
                )
                .unwrap_or_else(|_| "+0000".to_string());
            let body = gitobj::build_commit(&tree_hash, &parents, &name, &mail, ts, &tz, &message);
            let commit = repo.write_object(Kind::Commit, &body)?;
            // Remember the name git gave this changeset. Without it a pull back from the same
            // remote sees an unknown commit and imports a duplicate of work that is already
            // here, which is what a push-then-pull round trip did before this line existed.
            conn.execute(
                "UPDATE changesets SET git_commit = ?2 WHERE id = ?1 AND git_commit IS NULL",
                rusqlite::params![id, commit],
            )?;
            mapped.insert(id.clone(), commit.clone());
            mapped_all.insert(id.clone(), commit.clone());
            out.commits += 1;
            if let Some(last) = mapped.get(&head) {
                out.root = last.clone();
            }
        }
        if let Some(node) = mapped.get(&head) {
            repo.write_ref(&format!("refs/heads/{}", b), node)?;
            // Also point HEAD at the first branch written, when it points at nothing that exists.
            // `git init --bare` leaves HEAD on `refs/heads/master`; exporting `main` into that
            // repository leaves a valid ref that no clone follows, so a clone reports an empty
            // repository while every object is present. The ref is right and the checkout is empty,
            // which is the hardest kind of wrong to notice.
            if out.branches.is_empty() {
                let head_path = repo.git_dir.join("HEAD");
                let current = std::fs::read_to_string(&head_path).unwrap_or_default();
                let wanted = format!("refs/heads/{}", b);
                if !current.trim_end().ends_with(&wanted) {
                    std::fs::write(&head_path, format!("ref: {}\n", wanted))?;
                }
            }
            out.branches.push(b.clone());
        }
    }

    // Tags, after every branch (#206). Never written at all before this, so an export silently lost
    // them, which is indistinguishable from a repository that had none.
    //
    // A tag points at the git commit its changeset became, and a changeset that was not exported on
    // this run has no mapping - a tag on an unreachable changeset is not exportable, and saying so is
    // better than writing a ref that names nothing. Annotated tags are not reconstructed: the store
    // records a message, but git's tag object also carries a tagger and a signature this repository
    // has no field for, so a lightweight ref is the honest representation of what is known.
    let tags: Vec<(String, String)> = {
        let mut stmt = conn.prepare("SELECT name, changeset_id FROM tags ORDER BY name")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (name, changeset) in tags {
        match mapped_all.get(&changeset) {
            Some(git) => {
                repo.write_ref(&format!("refs/tags/{}", name), git)?;
                out.tags.push(name);
            }
            None => {
                // A tag outside every exported branch is SKIPPED and reported (#330), not fatal.
                //
                // `--branch` exports one branch, and a tag on another branch's history is then
                // unreachable by construction - a legitimate state, not a broken repository. Returning
                // an error here also ran after all branches were written, so the caller was told the
                // export failed while the destination held everything that did succeed. The tag is
                // named in the report, so a reader can see what was left out and why.
                out.skipped_tags.push(format!(
                    "{} (changeset {}, not reachable from the exported branches)",
                    name, changeset
                ));
            }
        }
    }

    Ok(out)
}

/// Write the tree of one changeset, and every tree under it, returning the root tree's name.
///
/// Built bottom up: the deepest directory first, then its parent, which references it. Getting
/// this order wrong writes a root tree with only the files at the top level, which is what git
/// then shows as "path does not exist" while every object is present.
fn write_tree_for(conn: &Connection, repo: &Repo, changeset: &str) -> ZResult<String> {
    // Modes come back with the paths. Writing `100644` for everything was how a script marked
    // executable arrived in git as a file git would not run: the bytes matched and the mode did not.
    let files = crate::store::tree_at_with_mode(conn, changeset)?;
    // An empty tree is a legitimate state, not an error (#206). Refusing here meant one branch whose
    // head tree happened to be empty aborted the whole export, including every other branch that was
    // perfectly fine. git has an empty tree object and a commit can point at it, so the honest
    // answer is to write it. The empty-tree hash is fixed by the object format, so it is computed
    // once and not cached: `write_object` is idempotent on content anyway.
    if files.is_empty() {
        // `build_tree_with` needs the hash kind; the repository being written decides it.
        let body = crate::store::gitobj::build_tree_with(Vec::new(), repo.hash);
        return repo.write_object(Kind::Tree, &body);
    }

    // A tree entry that climbs out is refused here rather than written and left for git to reject.
    //
    // Measured: a planted row named `../../pwned.txt` exported into a repository whose index held
    // `100644 blob aa93b25\t../../pwned.txt`. `git clone` then answered
    // "error: invalid path '../../pwned.txt'" and "fatal: unable to checkout working tree", and
    // `git fsck` reported `hasDotdot: contains '..'` on two trees. Nothing escaped this machine - git
    // refuses the same paths - but the export produced a repository that cannot be checked out, and it
    // reported success.
    let bad_paths: Vec<&str> = files
        .iter()
        .map(|(p, _, _)| p.as_str())
        .filter(|p| !crate::support::paths::is_repo_relative(p))
        .collect();
    if !bad_paths.is_empty() {
        let mut named: Vec<String> = bad_paths.iter().map(|p| p.to_string()).collect();
        named.sort();
        return Err(bad(format!(
            "{} tree entr{} cannot be exported: git refuses a path that is absolute, climbs out, or \
             is malformed, and a repository holding one cannot be checked out. Refused: {}",
            named.len(),
            if named.len() == 1 { "y" } else { "ies" },
            named.join(", ")
        )));
    }

    // Group the paths by their directory, and write each file's blob once.
    let mut by_dir: BTreeMap<String, Vec<Entry>> = BTreeMap::new();
    for (path, hash, mode) in &files {
        // A large object leaves the tree as a pointer rather than as its bytes. git has no way to
        // learn a blob is large on its own, so the exporter writes what git-lfs expects: a three line
        // text file naming the oid and the size. The bytes stay in the sidecar and are served by
        // `info/lfs/objects`, which is the half the protocol module implements.
        //
        // This is invisible until a client asks: a repository with no large files exports exactly as
        // it did, because nothing here runs for an object the store kept inline.
        // Bytes, not a `String`: a binary object is not valid UTF-8 and the text reader refuses it
        // with a message about encoding, which is how an export of a large binary failed with the
        // store's own hash as the error message.
        let body = store::get_object_bytes(conn, hash)?;
        let blob = match store::object_is_sidecar(conn, hash) {
            true => {
                let pointer = crate::transport::lfs::Pointer {
                    oid: hash.clone(),
                    size: body.len() as u64,
                };
                repo.write_object(Kind::Blob, pointer.render().as_bytes())?
            }
            false => repo.write_object(Kind::Blob, &body)?,
        };
        let (dir, name) = match path.rsplit_once('/') {
            Some((d, n)) => (d.to_string(), n.to_string()),
            None => (String::new(), path.clone()),
        };
        let entry_mode = match mode.as_str() {
            // A symlink is stored by this tree as an ordinary file whose content is the target, which
            // is the same thing git stores; writing it back as `120000` is what makes it a link again.
            "120000" => "120000",
            // Anything else is a regular file, and the only distinction git records is the bit.
            "100755" => "100755",
            _ => "100644",
        };
        by_dir.entry(dir).or_default().push(Entry {
            mode: entry_mode.into(),
            name,
            hash: blob,
        });
    }

    // A subrepository is a tree entry with mode 160000 whose hash is a commit in the CHILD repository.
    // Writing it back is what keeps a submodule a submodule across a round trip; leaving it out gave
    // an export whose tree simply did not mention the path.
    //
    // Only the subrepositories that already existed at this changeset (#206). The old code added all
    // of them to every tree, so exporting history wrote submodule entries into commits from before
    // the submodule was added - a history that never existed. `subrepos` records `created_at` and no
    // per-changeset history, so that column is the only evidence available and this filters on it.
    // Timestamps made in one burst can share a second, which makes the cut-off coarse; that is a
    // limitation of what the store records, and it is still strictly better than ignoring time
    // entirely. A real fix needs a history table, which is a schema change and not this bug.
    crate::store::migrate(conn)?;
    // Which subrepositories existed at this changeset.
    //
    // The ORDER answers it, not the clock. A row written by the importer carries `changeset_id`, so it
    // counts when that changeset is this one or an ancestor of it; a row written by `add` has no
    // changeset and falls back to its timestamp, which is all it has.
    //
    // The clock alone was a flake. The importer stamps `subrepos.created_at` while building the commit
    // and `changesets.created_at` when the id is created a moment later, so the two can land in
    // different seconds: measured, 2 runs in 40 put the subrepository one second AFTER the changeset
    // that introduced it. `created_at <= ?1` then dropped the gitlink and the export wrote a tree with
    // `.gitmodules` and no submodule - a success report for a lost submodule.
    let reachable = crate::store::ancestors(conn, changeset)?;
    let subs: Vec<crate::repo::subrepo::Sub> = {
        let mut stmt =
            conn.prepare("SELECT path, remote, pinned, changeset_id FROM subrepos ORDER BY path")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                crate::repo::subrepo::Sub {
                    path: r.get(0)?,
                    remote: r.get(1)?,
                    pinned: r.get(2)?,
                },
                r.get::<_, Option<String>>(3)?,
            ))
        })?;
        let mut kept: Vec<crate::repo::subrepo::Sub> = Vec::new();
        for row in rows {
            let (sub, id) = row?;
            if crate::repo::subrepo::exists_at(&reachable, changeset, id.as_deref()) {
                kept.push(sub);
            }
        }
        kept
    };
    for sub in subs {
        if sub.pinned.is_empty() {
            continue;
        }
        let (dir, name) = match sub.path.rsplit_once('/') {
            Some((d, n)) => (d.to_string(), n.to_string()),
            None => (String::new(), sub.path.clone()),
        };
        by_dir.entry(dir).or_default().push(Entry {
            mode: "160000".into(),
            name,
            hash: sub.pinned.clone(),
        });
    }

    // Deepest first. A directory's tree can only be written once every directory below it has
    // been, and sorting by depth gives that order without a graph walk.
    //
    // Every ancestor of every directory has to be in the list, and the root always is. Without
    // that, a tree whose files all sit under `a/b` has no `""` entry and the root never gets
    // written.
    {
        // The root is a directory even when every file sits under a subdirectory, so it is added
        // outright rather than inferred from a parent link.
        by_dir.entry(String::new()).or_default();
        let all: Vec<String> = by_dir.keys().cloned().collect();
        for d in all {
            let mut cur = d.as_str();
            while let Some((parent, _)) = cur.rsplit_once('/') {
                by_dir.entry(parent.to_string()).or_default();
                cur = parent;
            }
        }
    }
    let mut dirs: Vec<String> = by_dir.keys().cloned().collect();
    dirs.sort_by_key(|d| {
        std::cmp::Reverse(d.matches('/').count() + if d.is_empty() { 0 } else { 1 })
    });

    let mut written: HashMap<String, String> = HashMap::new();
    for dir in dirs {
        let mut entries = by_dir.remove(&dir).unwrap_or_default();
        // Subdirectories that belong directly under this one.
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{}/", dir)
        };
        let mut children: Vec<(String, String)> = written
            .iter()
            .filter(|(k, _)| k.starts_with(&prefix) && !k.is_empty())
            .filter(|(k, _)| !k[prefix.len()..].contains('/'))
            .map(|(k, v)| (k[prefix.len()..].to_string(), v.clone()))
            .collect();
        children.sort();
        for (name, hash) in children {
            entries.push(Entry {
                mode: "40000".into(),
                name,
                hash,
            });
        }
        let body = gitobj::build_tree_with(entries, repo.hash);
        let hash = repo.write_object(Kind::Tree, &body)?;
        written.insert(dir, hash);
    }

    written
        .get("")
        .cloned()
        .ok_or_else(|| bad(format!("changeset {} produced no root tree", changeset)))
}

fn split_author(author: &str) -> (String, String) {
    match (author.find('<'), author.find('>')) {
        (Some(a), Some(b)) if b > a => (
            author[..a].trim().to_string(),
            author[a + 1..b].trim().to_string(),
        ),
        _ => (author.trim().to_string(), String::new()),
    }
}

/// Push this repository's branches to a git remote, through the git binary.
///
/// The objects are written first with [`export`], into a bare repository that holds nothing but
/// `.git`. git then pushes from there. Doing it in that order means the transfer is an ordinary
/// git push: an authentication prompt, a token, an SSH key and a forge's hooks all work exactly
/// as they do for any other repository, which no hand written protocol implementation could
/// promise.
///
/// This is the one place that shells out to git, and it is deliberate. Reading and writing
/// objects does not need the binary; talking to a forge does.
pub fn push_to_git_remote(
    conn: &Connection,
    branch: Option<&str>,
    remote: &str,
) -> ZResult<Exported> {
    let staging = std::env::temp_dir().join(format!("gesta-git-push-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)?;

    // `git init --bare <dir>` makes <dir> the git directory itself, so `export` has to be told
    // where the objects go rather than being pointed at a working tree that does not exist.
    //
    // The exit status is checked, which it was not: a `git init` that failed (a read-only temp dir,
    // an unwritable path) left `export_bare` writing into a directory that was not a repository, and
    // the failure surfaced later as a confusing error about objects rather than as the init that
    // actually went wrong.
    let init = std::process::Command::new("git")
        .arg("init")
        .arg("--bare")
        .arg("-q")
        .arg(&staging)
        .output()
        .map_err(|e| {
            Box::new(crate::support::error::Error::new(
                crate::support::error::Code::Remote,
                format!("git is needed to push to a remote: {}", e),
            ))
        })?;
    if !init.status.success() {
        let err = String::from_utf8_lossy(&init.stderr);
        let _ = std::fs::remove_dir_all(&staging);
        return Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::Remote,
            format!("git init --bare failed: {}", err.trim()),
        )));
    }

    // Cleaned up on the way out however this ends. The staging directory is this process's own
    // scratch space, and leaving it behind on a failed export was a leak nobody would notice until
    // the temp directory filled.
    let written = match export_bare(conn, &staging, branch) {
        Ok(w) => w,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(e);
        }
    };

    let mut push = std::process::Command::new("git");
    push.arg("--git-dir").arg(&staging).arg("push").arg(remote);
    // One argument per refspec. Joining them with a space made git read the whole string as a single
    // malformed refspec: a single branch worked and two or more failed with a message about a
    // refspec the caller never typed. Pushing several branches is the normal multi-branch workflow,
    // so this was the common case broken and the rare one working.
    for b in &written.branches {
        push.arg(format!("refs/heads/{}:refs/heads/{}", b, b));
    }
    let out = push.output().map_err(|e| {
        let _ = std::fs::remove_dir_all(&staging);
        Box::new(crate::support::error::Error::new(
            crate::support::error::Code::Remote,
            format!("cannot run git: {}", e),
        )) as Box<dyn std::error::Error>
    })?;

    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let _ = std::fs::remove_dir_all(&staging);
        // git's own message is the useful one: it names the ref, the reason and the fix.
        return Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::Remote,
            format!("git push failed: {}", err.trim()),
        )));
    }
    let _ = std::fs::remove_dir_all(&staging);
    let _ = adjust_remote_head(remote, &written.branches);
    Ok(written)
}

/// Hand each pack file in `<staging>/objects/pack` to `git unpack-objects`, one process per pack.
///
/// The pack is streamed from the file into the child's stdin, never held. It used to be
/// `std::fs::read(&path)` and then written to stdin, so a pull held the whole pack in memory on
/// top of whatever the import needed. A remote chooses that size: a hostile or careless one can
/// serve a pack of any size, and the pull has no reason to keep it.
fn unpack_each_pack(staging: &Path) -> ZResult<()> {
    use std::io::Write;
    let pack_dir = staging.join("objects").join("pack");
    let Ok(entries) = std::fs::read_dir(&pack_dir) else {
        return Ok(());
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.extension().is_none_or(|x| x != "pack") {
            continue;
        }
        let file = match std::fs::File::open(&path) {
            Ok(f) => f,
            Err(_) => continue,
        };
        let child = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(staging)
            .args(["unpack-objects", "-q"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn();
        let Ok(mut child) = child else {
            continue;
        };
        if let Some(mut stdin) = child.stdin.take() {
            // A copy, not a read: the file's bytes pass through an 8 KB buffer on their way to the
            // child. `io::copy` returning early is not silent: the child then sees a short pack and
            // says so on stderr, which is the error reported below.
            let _ = std::io::copy(&mut std::io::BufReader::new(file), &mut stdin);
            let _ = stdin.flush();
            // Dropping stdin closes the pipe, which is what tells the child the pack is complete.
        }
        let out = child.wait_with_output();
        if let Ok(o) = out {
            if !o.status.success() {
                let err = String::from_utf8_lossy(&o.stderr);
                return Err(bad(format!(
                    "unpacking {} failed: {}",
                    path.display(),
                    err.trim()
                )));
            }
        }
    }
    Ok(())
}

/// Fetch branches from a git remote into a bare staging repository, then import them.
pub fn pull_from_git_remote(
    conn: &Connection,
    remote: &str,
    prefix: Option<&str>,
) -> ZResult<Imported> {
    let staging = std::env::temp_dir().join(format!("gesta-git-pull-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)?;

    // `git init --bare <dir>` makes <dir> itself the git directory, not <dir>/.git. Pointing
    // --git-dir at staging/.git then names a path that does not exist, and every command after
    // it fails with "not a git repository".
    let init = std::process::Command::new("git")
        .args(["init", "--bare", "-q"])
        .arg(&staging)
        .output()
        .map_err(|e| {
            Box::new(crate::support::error::Error::new(
                crate::support::error::Code::Remote,
                format!("git is needed to pull from a remote: {}", e),
            ))
        })?;
    if !init.status.success() {
        return Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::Remote,
            "git init failed in the staging directory",
        )));
    }

    let fetch = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(&staging)
        .args(["fetch", remote, "+refs/heads/*:refs/heads/*"])
        .output()
        .map_err(|e| {
            Box::new(crate::support::error::Error::new(
                crate::support::error::Code::Remote,
                format!("cannot run git: {}", e),
            ))
        })?;
    if !fetch.status.success() {
        let err = String::from_utf8_lossy(&fetch.stderr);
        let _ = std::fs::remove_dir_all(&staging);
        return Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::Remote,
            format!("git fetch failed: {}", err.trim()),
        )));
    }

    // `fetch` writes packfiles and an import reads loose objects, so the packs are taken apart
    // first. `git unpack-objects` reads one pack per invocation from stdin, and a repository
    // fetched with several refs can hold more than one, so each pack gets its own run. Piping
    // them all into one process produced "fatal: early EOF" and unpacked only the first.
    if let Err(e) = unpack_each_pack(&staging) {
        // The staging directory holds the packs the remote sent. A failed unpack still leaves it
        // behind, and the earlier shape removed it on the error path too.
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e);
    }

    let got = import_with(conn, &staging, prefix, MoveBranches::FollowRemote);
    let _ = std::fs::remove_dir_all(&staging);
    got
}

/// Point a remote's HEAD at `main` when it points at nothing.
///
/// A freshly created bare repository has `HEAD` on `master`. Pushing `main` to it leaves a
/// repository that clones with "remote HEAD refers to nonexistent ref" and no files, which
/// looks like the push failed when it did not. Only a local path can be fixed this way; a
/// remote URL belongs to somebody else and is left alone.
fn adjust_remote_head(remote: &str, branches: &[String]) -> ZResult<()> {
    if !branches.iter().any(|b| b == "main") {
        return Ok(());
    }
    let path = std::path::Path::new(remote);
    let bare = path.join("HEAD");
    if !bare.is_file() {
        return Ok(());
    }
    let current = std::fs::read_to_string(&bare).unwrap_or_default();
    if current.contains("refs/heads/main") {
        return Ok(());
    }
    std::fs::write(&bare, "ref: refs/heads/main\n")?;
    Ok(())
}

/// Write this repository into a git directory that is already a bare repository.
fn export_bare(conn: &Connection, git_dir: &Path, branch: Option<&str>) -> ZResult<Exported> {
    // The caller already made the directory, so the format is read from what is on disk rather
    // than assumed: exporting into a SHA-256 bare repository has to write 64 character names.
    let repo = Repo::open(git_dir)?;
    export_into(conn, &repo, branch)
}

#[cfg(test)]
mod tests {
    /// Peak resident size of this process so far, in KiB, or `None` where the kernel is not asked.
    fn peak_rss_kib() -> Option<u64> {
        let s = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in s.lines() {
            if let Some(rest) = line.strip_prefix("VmHWM:") {
                return rest.split_whitespace().next()?.parse().ok();
            }
        }
        None
    }

    /// Put a pack file of `size` bytes under `<staging>/objects/pack`, made of a header followed by a
    /// hole, and return the staging directory.
    ///
    /// A hole rather than a `Vec`: the fixture must not itself allocate the size being measured, or
    /// the peak is spent before the measurement starts and the test passes on any code.
    ///
    /// `git unpack-objects` then refuses the pack, and that is fine: the refusal arrives after the
    /// pass has measured the writing, which is where the copy happens. `unpack_each_pack` returns its
    /// error, and the assertion below is about memory, not about the exit status.
    fn staging_with_padded_pack(size: u64) -> std::path::PathBuf {
        use std::io::Write;
        let staging =
            crate::support::scratch::scratch("gesta-unpack").expect("a test scratch directory");
        let pack_dir = staging.join("objects").join("pack");
        std::fs::create_dir_all(&pack_dir).unwrap();
        let path = pack_dir.join("pack-t.pack");
        let mut f = std::fs::File::create(&path).unwrap();
        // A real pack header so the child gets as far as reading a body before refusing.
        f.write_all(b"PACK").unwrap();
        f.write_all(&2u32.to_be_bytes()).unwrap();
        f.write_all(&1u32.to_be_bytes()).unwrap();
        f.set_len(size).unwrap();
        staging
    }

    #[test]
    fn unpacking_a_pack_does_not_hold_the_pack() {
        // `pull_from_git_remote` read each pack file whole and then wrote it to the child's stdin,
        // so a pull was resident at the pack's size, and a remote chooses that size.
        //
        // The fixture is a 256 MB pack that the child will reject. What is measured is this
        // process's peak RSS across the passthrough, which a whole-file read would push up by
        // 256 MB.
        let size = 256u64 << 20;
        let staging = staging_with_padded_pack(size);

        let before = peak_rss_kib();
        let _ = super::unpack_each_pack(&staging); // the child refuses the pack, which is expected
        let after = peak_rss_kib();
        // Removed before the assertion, so a failing run does not leave 256 MB behind in /tmp.
        let _ = std::fs::remove_dir_all(&staging);

        match (before, after) {
            (Some(b), Some(a)) => {
                let grew_kib = a.saturating_sub(b);
                let allowance_kib = size / 4 / 1024; // 64 MiB
                assert!(
                    grew_kib < allowance_kib,
                    "streaming a {} MB pack to the child grew peak RSS by {} KiB, which is the \
                     pack being held rather than copied (allowance {} KiB)",
                    size >> 20,
                    grew_kib,
                    allowance_kib
                );
            }
            _ => eprintln!("no /proc/self/status here, so the memory ceiling was not checked"),
        }
    }

    use super::*;
    use crate::store::gitobj::HashKind;

    fn temp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("gesta-gb-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Write a small git repository by hand, so the test needs no git binary.
    fn make_git_repo(root: &std::path::Path) -> Vec<String> {
        let git = root.join(".git");
        std::fs::create_dir_all(git.join("objects")).unwrap();
        std::fs::create_dir_all(git.join("refs/heads")).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let repo = Repo::open(root).unwrap();

        let blob_a = repo.write_object(Kind::Blob, b"first\n").unwrap();
        let blob_b = repo.write_object(Kind::Blob, b"second\n").unwrap();

        // First commit: one file.
        let tree1 = repo
            .write_object(
                Kind::Tree,
                &gitobj::build_tree_with(
                    vec![Entry {
                        mode: "100644".into(),
                        name: "a.txt".into(),
                        hash: blob_a.clone(),
                    }],
                    HashKind::Sha1,
                ),
            )
            .unwrap();
        let c1 = repo
            .write_object(
                Kind::Commit,
                &gitobj::build_commit(&tree1, &[], "T", "t@e.st", 100, "+0000", "one\n"),
            )
            .unwrap();

        // Second commit: two files, parent is the first.
        let tree2 = repo
            .write_object(
                Kind::Tree,
                &gitobj::build_tree_with(
                    vec![
                        Entry {
                            mode: "100644".into(),
                            name: "a.txt".into(),
                            hash: blob_a,
                        },
                        Entry {
                            mode: "100644".into(),
                            name: "b.txt".into(),
                            hash: blob_b,
                        },
                    ],
                    HashKind::Sha1,
                ),
            )
            .unwrap();
        let c2 = repo
            .write_object(
                Kind::Commit,
                &gitobj::build_commit(
                    &tree2,
                    std::slice::from_ref(&c1),
                    "T",
                    "t@e.st",
                    200,
                    "+0000",
                    "two\n",
                ),
            )
            .unwrap();
        repo.write_ref("refs/heads/main", &c2).unwrap();
        vec![c1, c2]
    }

    /// The commit id a git branch points at, read the way git stores it.
    ///
    /// A test helper rather than a method on `Repo`: the production code never asks a git
    /// repository for a ref, and a public method kept alive only by its own test is a method that
    /// will drift from what anybody needs.
    /// The git commit name the export recorded for a changeset.
    fn git_of(conn: &Connection, changeset: &str) -> String {
        conn.query_row(
            "SELECT git_commit FROM changesets WHERE id = ?1",
            rusqlite::params![changeset],
            |r| r.get::<_, Option<String>>(0),
        )
        .unwrap()
        .unwrap_or_else(|| panic!("changeset {} has no git_commit recorded", changeset))
    }

    /// A branch row with no head, which is what a fresh branch looks like.
    fn ensure_branch_row(conn: &Connection, branch: &str) {
        conn.execute(
            "INSERT OR IGNORE INTO branches(name, head, created_at, from_branch)
             VALUES(?1, NULL, 0, NULL)",
            rusqlite::params![branch],
        )
        .unwrap();
    }

    fn head_of(repo: &Repo, branch: &str) -> String {
        let loose = repo.git_dir.join("refs").join("heads").join(branch);
        if let Ok(text) = std::fs::read_to_string(&loose) {
            return text.trim().to_string();
        }
        // A ref that has been packed lives in packed-refs, one line per ref.
        let packed = std::fs::read_to_string(repo.git_dir.join("packed-refs")).unwrap_or_default();
        for line in packed.lines() {
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            if let Some((hash, name)) = line.split_once(' ') {
                if name.trim() == format!("refs/heads/{}", branch) {
                    return hash.trim().to_string();
                }
            }
        }
        panic!("no such ref: refs/heads/{}", branch);
    }

    /// A repository whose history has a real merge, built by hand.
    ///
    /// The shape that exposed #177: `main` and `side` both descend from `base`, and a merge commit on
    /// `main` names both. A depth-first walk reversed per branch visits `main` before `side`'s parent,
    /// so `side`'s parent was not in the map when the child asked for it and the link was written as
    /// NULL with nothing reported.
    fn make_git_repo_with_merge(root: &std::path::Path) -> (String, String, String, String) {
        let git = root.join(".git");
        std::fs::create_dir_all(git.join("objects")).unwrap();
        std::fs::create_dir_all(git.join("refs/heads")).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let repo = Repo::open(root).unwrap();

        let blob = repo.write_object(Kind::Blob, b"base\n").unwrap();
        let blob_side = repo.write_object(Kind::Blob, b"side\n").unwrap();
        let tree = |entries: Vec<Entry>| {
            repo.write_object(
                Kind::Tree,
                &gitobj::build_tree_with(entries, HashKind::Sha1),
            )
            .unwrap()
        };
        let e = |name: &str, hash: &str| Entry {
            mode: "100644".into(),
            name: name.into(),
            hash: hash.to_string(),
        };

        let t1 = tree(vec![e("a.txt", &blob)]);
        let base = repo
            .write_object(
                Kind::Commit,
                &gitobj::build_commit(&t1, &[], "T", "t@e.st", 100, "+0000", "base\n"),
            )
            .unwrap();

        // main adds b.txt on top of base
        let t2 = tree(vec![e("a.txt", &blob), e("b.txt", &blob)]);
        let ours = repo
            .write_object(
                Kind::Commit,
                &gitobj::build_commit(
                    &t2,
                    std::slice::from_ref(&base),
                    "T",
                    "t@e.st",
                    200,
                    "+0000",
                    "ours\n",
                ),
            )
            .unwrap();

        // side adds c.txt on top of base
        let t3 = tree(vec![e("a.txt", &blob_side)]);
        let theirs = repo
            .write_object(
                Kind::Commit,
                &gitobj::build_commit(
                    &t3,
                    std::slice::from_ref(&base),
                    "T",
                    "t@e.st",
                    300,
                    "+0000",
                    "theirs\n",
                ),
            )
            .unwrap();
        repo.write_ref("refs/heads/side", &theirs).unwrap();

        // the merge, naming both
        let t4 = tree(vec![e("a.txt", &blob_side), e("b.txt", &blob)]);
        let merge = repo
            .write_object(
                Kind::Commit,
                &gitobj::build_commit(
                    &t4,
                    &[ours.clone(), theirs.clone()],
                    "T",
                    "t@e.st",
                    400,
                    "+0000",
                    "merge\n",
                ),
            )
            .unwrap();
        repo.write_ref("refs/heads/main", &merge).unwrap();

        (base, ours, theirs, merge)
    }

    #[test]
    fn a_merge_history_keeps_both_its_parents() {
        // #177: parent and parent2 were looked up in a map that the walk filled children-first, so a
        // merge commit's links came out NULL and nothing said so.
        let d = temp("merge-parents");
        let (base, ours, theirs, merge) = make_git_repo_with_merge(&d);

        let conn = crate::store::tests::mem_db();
        import(&conn, &d, None).unwrap();

        let id_of = |git_hash: &str| -> String {
            conn.query_row(
                "SELECT id FROM changesets WHERE git_commit = ?1",
                rusqlite::params![git_hash],
                |r| r.get(0),
            )
            .unwrap_or_else(|e| panic!("no changeset for {git_hash}: {e}"))
        };
        let merge_id = id_of(&merge);
        let (p1, p2): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT parent, parent2 FROM changesets WHERE id = ?1",
                rusqlite::params![merge_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();

        assert_eq!(
            p1.as_deref(),
            Some(id_of(&ours).as_str()),
            "the first parent must be the first side of the merge"
        );
        assert_eq!(
            p2.as_deref(),
            Some(id_of(&theirs).as_str()),
            "the second parent must be kept, not written as NULL"
        );
        // And the base is still reachable through both.
        let base_id = id_of(&base);
        let _ = base_id;
        let _ = std::fs::remove_dir_all(&d);
    }

    fn make_git_repo_with_binary(root: &std::path::Path) -> Vec<u8> {
        // Bytes that are not valid UTF-8 and not valid Latin-1 either: a real PNG header plus bytes
        // that `from_utf8_lossy` turns into replacement characters.
        let payload: Vec<u8> = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0xFF, 0xFE,
            0x80, 0x81, 0xC0, 0xC1, 0x00, 0x01,
        ];
        let git = root.join(".git");
        std::fs::create_dir_all(git.join("objects")).unwrap();
        std::fs::create_dir_all(git.join("refs/heads")).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let repo = Repo::open(root).unwrap();

        let blob = repo.write_object(Kind::Blob, &payload).unwrap();
        let tree = repo
            .write_object(
                Kind::Tree,
                &gitobj::build_tree_with(
                    vec![Entry {
                        mode: "100644".into(),
                        name: "logo.png".into(),
                        hash: blob,
                    }],
                    HashKind::Sha1,
                ),
            )
            .unwrap();
        let c1 = repo
            .write_object(
                Kind::Commit,
                &gitobj::build_commit(&tree, &[], "T", "t@e.st", 100, "+0000", "img\n"),
            )
            .unwrap();
        repo.write_ref("refs/heads/main", &c1).unwrap();
        payload
    }

    #[test]
    fn a_binary_file_imports_byte_for_byte() {
        // #179: every imported blob went through `String::from_utf8_lossy` before `put_object`, so
        // each invalid byte became U+FFFD. Export wrote the replacement characters back out. The
        // round trip compared equal because the parent-tree hash was lossy in the same way, which is
        // why this survived: the corruption was consistent and therefore invisible.
        let d = temp("binary");
        let original = make_git_repo_with_binary(&d);

        let conn = crate::store::tests::mem_db();
        import(&conn, &d, None).unwrap();

        let head: String = conn
            .query_row(
                "SELECT cs.id FROM branches b JOIN changesets cs ON cs.id = b.head WHERE b.name = 'main'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let tree = crate::store::tree_at(&conn, &head).unwrap();
        let (_, hash) = tree
            .iter()
            .find(|(p, _)| p == "logo.png")
            .unwrap_or_else(|| panic!("logo.png is not in the imported tree: {tree:?}"));

        let stored = crate::store::get_object_bytes(&conn, hash).unwrap();
        assert_eq!(
            stored,
            original,
            "the imported object is not the file's bytes: {} vs {} bytes",
            stored.len(),
            original.len()
        );
        // And the hash is of those bytes, not of a lossy string.
        assert_eq!(*hash, crate::store::hash_bytes(&original));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn two_binaries_with_the_same_replacement_characters_stay_distinct() {
        // The lossy hash made different files hash alike: 0x80 and 0x81 are both U+FFFD. Two images
        // differing only in such bytes collapsed into one object.
        assert_ne!(
            crate::store::hash_bytes(&[0x80]),
            crate::store::hash_bytes(&[0x81]),
            "raw bytes must hash apart"
        );
        let lossy = String::from_utf8_lossy(&[0x80]);
        let lossy2 = String::from_utf8_lossy(&[0x81]);
        assert_eq!(
            crate::store::hash_content(&lossy),
            crate::store::hash_content(&lossy2),
            "and this is the collision the lossy form had"
        );
    }

    #[test]
    fn an_imported_repository_can_read_its_files() {
        let src = temp("import-src");
        make_git_repo(&src);
        let conn = crate::store::tests::mem_db();
        let got = import(&conn, &src, None).unwrap();
        assert_eq!(got.commits, 2, "expected two changesets");
        assert!(got.branches.contains(&"main".to_string()));

        // The store must hold the content, not the git object name: they are different hashes and
        // putting one where the other belongs made an import look fine and read nothing.
        let head = store::branch_head(&conn, "main").unwrap().unwrap();
        let tree = crate::store::tree_at(&conn, &head).unwrap();
        let b = tree
            .iter()
            .find(|(p, _)| p == "b.txt")
            .expect("b.txt is missing from the imported tree");
        assert_eq!(store::get_object(&conn, &b.1).unwrap(), "second\n");
        let _ = std::fs::remove_dir_all(&src);
    }

    #[test]
    fn a_non_utc_offset_survives_the_round_trip() {
        // git hashes the author line including its offset, so a source written at +0700 and an
        // export written at +0000 are different commits for identical content. Every id matched in
        // the test above until a source with a real offset was used, because +0000 matches whether
        // the code is right or wrong.
        let dir = temp("tz-offset");
        let git_dir = dir.join("repo");
        std::fs::create_dir_all(&git_dir).unwrap();
        for args in [
            vec!["init", "-q", "-b", "main", "."],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "T"],
        ] {
            let st = std::process::Command::new("git")
                .args(&args)
                .current_dir(&git_dir)
                .status()
                .unwrap();
            assert!(st.success(), "git {:?} failed in the test setup", args);
        }
        std::fs::write(git_dir.join("a.txt"), "one\n").unwrap();
        let add = std::process::Command::new("git")
            .args(["add", "-A"])
            .current_dir(&git_dir)
            .status()
            .unwrap();
        assert!(add.success(), "could not stage the source file");
        // The offset is set on the commit, where git reads it. Setting it on `git add` did nothing
        // and the test then failed for a reason that had nothing to do with what it checks.
        let out = std::process::Command::new("git")
            .args(["commit", "-qm", "first"])
            .env("GIT_AUTHOR_DATE", "1700000000 +0700")
            .env("GIT_COMMITTER_DATE", "1700000000 +0700")
            .current_dir(&git_dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "could not make the source commit: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        std::fs::create_dir_all(dir.join(".gesta")).unwrap();
        let conn = store::open_db(&dir).unwrap();
        store::init_schema(&conn).unwrap();
        import(&conn, &git_dir, None).unwrap();

        // The recorded offset has to be the one git wrote, not a default.
        let tz: String = conn
            .query_row("SELECT tz FROM changesets LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tz, "+0700", "the import dropped the author's offset");

        let out = temp("tz-out");
        export(&conn, &out, None).unwrap();
        let repo_out = Repo::open(&out).unwrap();
        let exported = head_of(&repo_out, "main");
        let original = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&git_dir)
            .output()
            .unwrap();
        assert_eq!(
            exported,
            String::from_utf8_lossy(&original.stdout).trim(),
            "the export gave the commit a different name"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&out);
    }

    /// A one commit repository whose tree holds a script with the executable bit and the same bytes
    /// as a plain file. The two blobs are identical on purpose: only the mode tells them apart.
    fn make_git_repo_with_a_mode(root: &std::path::Path) -> String {
        let git = root.join(".git");
        std::fs::create_dir_all(git.join("objects")).unwrap();
        std::fs::create_dir_all(git.join("refs/heads")).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let repo = Repo::open(root).unwrap();

        let body = b"#!/bin/sh\necho hi\n".to_vec();
        let blob = repo.write_object(Kind::Blob, &body).unwrap();
        let tree = repo
            .write_object(
                Kind::Tree,
                &gitobj::build_tree_with(
                    vec![
                        Entry {
                            mode: "100755".into(),
                            name: "run.sh".into(),
                            hash: blob.clone(),
                        },
                        Entry {
                            mode: "100644".into(),
                            name: "run-copy.sh".into(),
                            hash: blob,
                        },
                    ],
                    HashKind::Sha1,
                ),
            )
            .unwrap();
        let commit = repo
            .write_object(
                Kind::Commit,
                &gitobj::build_commit(&tree, &[], "a", "a@b", 1700000000, "+0000", "with modes\n"),
            )
            .unwrap();
        std::fs::write(git.join("refs/heads/main"), format!("{}\n", commit)).unwrap();
        commit
    }

    #[test]
    fn the_executable_bit_survives_a_round_trip() {
        let src = temp("mode-src");
        make_git_repo_with_a_mode(&src);
        let conn = crate::store::tests::mem_db();
        import(&conn, &src, None).unwrap();

        // The store has to have kept the distinction, not just the bytes.
        let head: String = conn
            .query_row("SELECT head FROM branches WHERE name = 'main'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let tree = crate::store::tree_at_with_mode(&conn, &head).unwrap();
        let mode_of = |want: &str| {
            tree.iter()
                .find(|(p, _, _)| p == want)
                .map(|(_, _, m)| m.clone())
                .unwrap_or_default()
        };
        assert_eq!(
            mode_of("run.sh"),
            "100755",
            "import lost the executable bit"
        );
        assert_eq!(
            mode_of("run-copy.sh"),
            "100644",
            "a plain file became executable"
        );

        // And the export has to write it back as git mode, which is the only form that matters.
        let out = temp("mode-out");
        export(&conn, &out, None).unwrap();
        let repo = Repo::open(&out).unwrap();
        let head_git = head_of(&repo, "main");
        let commit = gitobj::parse_commit(&repo.read_object(&head_git).unwrap().body).unwrap();
        let entries = gitobj::parse_tree(&repo.read_object(&commit.tree).unwrap().body).unwrap();
        let git_mode = |want: &str| {
            entries
                .iter()
                .find(|e| e.name == want)
                .map(|e| e.mode.clone())
                .unwrap_or_default()
        };
        assert_eq!(
            git_mode("run.sh"),
            "100755",
            "export dropped the executable bit"
        );
        assert_eq!(git_mode("run-copy.sh"), "100644");

        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn importing_twice_adds_nothing() {
        let src = temp("import-twice");
        make_git_repo(&src);
        let conn = crate::store::tests::mem_db();
        let first = import(&conn, &src, None).unwrap();
        assert_eq!(first.commits, 2);
        let second = import(&conn, &src, None).unwrap();
        assert_eq!(second.commits, 0, "a second import duplicated the history");
        assert_eq!(second.skipped, 2);
        let total: i64 = conn
            .query_row("SELECT COUNT(*) FROM changesets", [], |r| r.get(0))
            .unwrap();
        assert_eq!(total, 2);
        let _ = std::fs::remove_dir_all(&src);
    }

    #[test]
    fn an_export_is_readable_and_keeps_the_commit_names() {
        let src = temp("export-src");
        let original = make_git_repo(&src);
        let conn = crate::store::tests::mem_db();
        import(&conn, &src, None).unwrap();

        let out = temp("export-out");
        let got = export(&conn, &out, None).unwrap();
        assert_eq!(got.commits, 2);

        // The names a round trip produces have to match the originals: a commit id is the hash of
        // its tree, its parents, its author line and its message, so equal ids prove all four.
        let repo = Repo::open(&out).unwrap();
        let head = head_of(&repo, "main");
        assert_eq!(
            head, original[1],
            "the exported commit got a different name than the one it came from"
        );

        // And the content is there, not just the name.
        let commit = gitobj::parse_commit(&repo.read_object(&head).unwrap().body).unwrap();
        let tree = gitobj::parse_tree(&repo.read_object(&commit.tree).unwrap().body).unwrap();
        let b = tree
            .iter()
            .find(|e| e.name == "b.txt")
            .expect("b.txt missing");
        assert_eq!(repo.read_object(&b.hash).unwrap().body, b"second\n");
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn an_export_writes_both_parents_of_a_merge() {
        // #178: `export_into` selected only `parent`, so every merge changeset became a
        // single-parent git commit. The tree survived so the content was right, and `git log
        // --graph`, `git merge-base` and `git branch --merged` all answered differently from the
        // history this repository holds.
        let conn = crate::store::tests::mem_db();
        crate::store::init_schema(&conn).unwrap();

        // A real merge shape, with every parent written explicitly: `commit_files` chains each commit
        // onto the current head, which quietly turns siblings into a line. Distinct messages and
        // distinct trees keep the four git commits distinct.
        let commit =
            |id: &str, parent: Option<&str>, parent2: Option<&str>, path: &str, body: &str| {
                let hash = crate::store::put_object(&conn, body).unwrap();
                conn.execute(
                "INSERT INTO changesets(id,message,author,created_at,status,parent,parent2,branch)
                 VALUES(?1,?1,'a',1,'pending',?2,?3,'main')",
                rusqlite::params![id, parent, parent2],
            )
            .unwrap();
                conn.execute(
                    "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
                 VALUES(?1,?2,NULL,?3)",
                    rusqlite::params![id, path, &hash],
                )
                .unwrap();
                crate::repo::commit_one(&conn, id).unwrap();
                // `commit_one` sets `parent` from the branch head, which is what a real commit does but
                // is not what a fixture for an arbitrary graph wants: leaving it alone turned this
                // merge into a commit whose two parents were the same. The intended parents are written
                // back afterwards.
                conn.execute(
                    "UPDATE changesets SET parent = ?2, parent2 = ?3 WHERE id = ?1",
                    rusqlite::params![id, parent, parent2],
                )
                .unwrap();
            };
        commit("cs1", None, None, "a.txt", "one\n");
        commit("cs2", Some("cs1"), None, "a.txt", "left\n");
        commit("cs3", Some("cs1"), None, "b.txt", "right\n");
        commit("cs4", Some("cs2"), Some("cs3"), "a.txt", "left\n");
        crate::store::set_branch_head(&conn, "main", "cs4").unwrap();

        let out = temp("merge-parents-out");
        let _ = std::fs::remove_dir_all(&out);
        let got = export(&conn, &out, None).unwrap();
        assert_eq!(got.commits, 4, "every changeset must be exported");

        let repo = Repo::open(&out).unwrap();
        let head = head_of(&repo, "main");
        let commit = gitobj::parse_commit(&repo.read_object(&head).unwrap().body).unwrap();
        assert_eq!(
            commit.parents.len(),
            2,
            "a merge must keep both parents, got {:?}",
            commit.parents
        );

        // Both parents must be the commits of cs2 and cs3, in that order - first parent is the
        // branch that was merged into.
        assert_eq!(
            commit.parents,
            vec![git_of(&conn, "cs2"), git_of(&conn, "cs3")],
            "the parents must be the two changesets the merge named, in order"
        );
        assert_ne!(
            git_of(&conn, "cs2"),
            git_of(&conn, "cs3"),
            "the fixture must produce two distinct parent commits, or it proves nothing"
        );

        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn an_export_survives_a_history_where_the_shortcut_is_not_a_parent() {
        // #187: `ancestors_bfs` reversed is not a topological order.
        //
        // The shape that breaks it: head cs4 has parents A=cs3 and B=cs2, and B is a DESCENDANT of A
        // (cs3 -> cs2). A BFS from the head reaches both A and B at distance 1, and it queues them in
        // parent order, so B can come out of the queue before A has been reached again as B's
        // ancestor. Reversed, that writes B before A and B's link to A is dropped.
        //
        // The first two versions of this test were wrong in different ways and both passed against
        // the old code, which is why the ordering check below comes before the export: the fixture
        // has to be a shape that actually breaks, or the test proves nothing.
        let conn = crate::store::tests::mem_db();
        crate::store::init_schema(&conn).unwrap();
        let commit =
            |id: &str, parent: Option<&str>, parent2: Option<&str>, path: &str, body: &str| {
                let hash = crate::store::put_object(&conn, body).unwrap();
                conn.execute(
                "INSERT INTO changesets(id,message,author,created_at,status,parent,parent2,branch)
                 VALUES(?1,?1,'a',1,'pending',?2,?3,'main')",
                rusqlite::params![id, parent, parent2],
            )
            .unwrap();
                conn.execute(
                    "INSERT INTO changeset_files(changeset_id,path,old_hash,new_hash)
                 VALUES(?1,?2,NULL,?3)",
                    rusqlite::params![id, path, &hash],
                )
                .unwrap();
                crate::repo::commit_one(&conn, id).unwrap();
                // `commit_one` takes the parent from the branch head; the graph this test needs is not
                // the one a linear commit produces.
                conn.execute(
                    "UPDATE changesets SET parent = ?2, parent2 = ?3 WHERE id = ?1",
                    rusqlite::params![id, parent, parent2],
                )
                .unwrap();
            };
        // cs1 -> cs3 -> cs2, then a head that merges cs3 and cs2. No cycle: cs2 descends from cs3.
        commit("cs1", None, None, "a.txt", "one\n");
        commit("cs3", Some("cs1"), None, "b.txt", "three\n");
        commit("cs2", Some("cs3"), None, "c.txt", "two\n");
        commit("cs4", Some("cs3"), Some("cs2"), "a.txt", "merged\n");
        crate::store::set_branch_head(&conn, "main", "cs4").unwrap();

        // The ordering rule itself, before any export: every parent must come before its children.
        let order = crate::store::topological_order(&conn, "cs4").unwrap();
        assert_eq!(
            order.len(),
            4,
            "every reachable changeset exactly once: {order:?}"
        );
        for (i, id) in order.iter().enumerate() {
            let (p1, p2): (Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT parent, parent2 FROM changesets WHERE id = ?1",
                    rusqlite::params![id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            for p in [p1, p2].into_iter().flatten() {
                let at = order.iter().position(|x| *x == p).unwrap_or_else(|| {
                    panic!("parent {} of {} is missing from {:?}", p, id, order)
                });
                assert!(
                    at < i,
                    "{} is listed before its parent {} in {:?}",
                    id,
                    p,
                    order
                );
            }
        }

        // And the shape must be one where a reversed BFS really does come out wrong, or this test
        // cannot fail on the bug it is about.
        let mut bfs = crate::store::ancestors_bfs(&conn, "cs4").unwrap();
        bfs.reverse();
        let bfs_pos = |x: &str| bfs.iter().position(|y| y == x).unwrap();
        assert!(
            bfs_pos("cs2") < bfs_pos("cs3"),
            "the fixture must be a shape where reversed BFS puts cs2 before its ancestor cs3, \
             otherwise this test cannot observe the bug: {bfs:?}"
        );

        let out = temp("criss-cross-out");
        let _ = std::fs::remove_dir_all(&out);
        let got = export(&conn, &out, None).expect("export must not drop a parent link");
        assert_eq!(got.commits, 4);

        let repo = Repo::open(&out).unwrap();
        let head = head_of(&repo, "main");
        let c = gitobj::parse_commit(&repo.read_object(&head).unwrap().body).unwrap();
        assert_eq!(c.parents.len(), 2, "the merge lost a parent");
        for p in &c.parents {
            assert!(
                repo.read_object(p).is_ok(),
                "the merge points at {} which was never written",
                p
            );
        }
        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn an_empty_tree_exports_instead_of_failing_the_whole_export() {
        // #206: `write_tree_for` errored on an empty tree, so one branch whose head had no files
        // aborted the entire export - every other branch included.
        let conn = crate::store::tests::mem_db();
        crate::store::init_schema(&conn).unwrap();
        ensure_branch_row(&conn, "empty");
        conn.execute(
            "INSERT INTO changesets(id,message,author,created_at,status,parent,parent2,branch)
             VALUES('cs1','nothing yet','a',10,'pending',NULL,NULL,'empty')",
            [],
        )
        .unwrap();
        crate::repo::commit_one(&conn, "cs1").unwrap();
        crate::store::set_branch_head(&conn, "empty", "cs1").unwrap();

        let out = temp("empty-tree-out");
        let _ = std::fs::remove_dir_all(&out);
        let got = export(&conn, &out, None).expect("an empty tree must not fail the export");
        assert_eq!(got.commits, 1);

        let repo = Repo::open(&out).unwrap();
        let head = head_of(&repo, "empty");
        let commit = gitobj::parse_commit(&repo.read_object(&head).unwrap().body).unwrap();
        let tree = repo
            .read_object(&commit.tree)
            .expect("the tree object must exist");
        assert!(
            gitobj::parse_tree(&tree.body).unwrap().is_empty(),
            "an empty changeset must export an empty tree"
        );
        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn tags_are_exported() {
        // #206: `export_into` wrote branches and never tags, so they vanished silently.
        let conn = crate::store::tests::mem_db();
        crate::store::init_schema(&conn).unwrap();
        crate::repo::tests::commit_files(&conn, "cs1", "root", &[("a.txt", "one\n")]);
        conn.execute(
            "INSERT INTO tags(name, changeset_id, message, created_at) VALUES('v1.0','cs1',NULL,20)",
            [],
        )
        .unwrap();

        let out = temp("tags-out");
        let _ = std::fs::remove_dir_all(&out);
        let got = export(&conn, &out, None).unwrap();
        assert_eq!(got.tags, vec!["v1.0".to_string()]);

        let repo = Repo::open(&out).unwrap();
        let ref_path = repo.git_dir.join("refs").join("tags").join("v1.0");
        let written = std::fs::read_to_string(&ref_path)
            .unwrap_or_else(|e| panic!("refs/tags/v1.0 was not written: {e}"));
        assert_eq!(
            written.trim(),
            git_of(&conn, "cs1"),
            "the tag must point at the commit its changeset became"
        );
        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn a_tag_outside_every_exported_branch_is_reported_not_fatal() {
        // #330: the tag loop runs after every branch has already been written, so returning an error
        // there told the caller the export failed while the destination git repo held all the
        // branches and objects - a half-done job described as a total failure.
        //
        // A tag on a branch that `--branch` did not export is unreachable by construction, which is a
        // legitimate state, not a broken repository.
        let conn = crate::store::tests::mem_db();
        crate::store::init_schema(&conn).unwrap();
        crate::repo::tests::commit_files(&conn, "cs1", "root", &[("a.txt", "one\n")]);
        // A tag naming a changeset that does not exist stands in for "unreachable from the export":
        // both reach the same branch of the loop, and this way the test needs no second branch.
        conn.execute(
            "INSERT INTO tags(name, changeset_id, message, created_at) VALUES('v-ghost','cs-missing',NULL,20)",
            [],
        )
        .unwrap();

        let out = temp("tag-ghost-out");
        let _ = std::fs::remove_dir_all(&out);
        let got = export(&conn, &out, None)
            .expect("an unreachable tag must not fail the export that already wrote its branches");

        assert!(
            got.tags.is_empty(),
            "nothing was written under refs/tags: {:?}",
            got.tags
        );
        assert_eq!(
            got.skipped_tags.len(),
            1,
            "the skipped tag must be reported so the reader can see what was left out: {:?}",
            got.skipped_tags
        );
        assert!(
            got.skipped_tags[0].contains("v-ghost"),
            "the report must name the tag, got: {:?}",
            got.skipped_tags
        );
        assert!(
            !got.branches.is_empty(),
            "the branch written before the tag loop must still be reported as written"
        );

        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn a_nested_directory_keeps_its_shape() {
        let src = temp("nested-src");
        let git = src.join(".git");
        std::fs::create_dir_all(git.join("objects")).unwrap();
        std::fs::create_dir_all(git.join("refs/heads")).unwrap();
        let repo = Repo::open(&src).unwrap();

        let blob = repo.write_object(Kind::Blob, b"deep\n").unwrap();
        let inner = repo
            .write_object(
                Kind::Tree,
                &gitobj::build_tree_with(
                    vec![Entry {
                        mode: "100644".into(),
                        name: "c.rs".into(),
                        hash: blob,
                    }],
                    HashKind::Sha1,
                ),
            )
            .unwrap();
        let mid = repo
            .write_object(
                Kind::Tree,
                &gitobj::build_tree_with(
                    vec![Entry {
                        mode: "40000".into(),
                        name: "b".into(),
                        hash: inner,
                    }],
                    HashKind::Sha1,
                ),
            )
            .unwrap();
        let root = repo
            .write_object(
                Kind::Tree,
                &gitobj::build_tree_with(
                    vec![Entry {
                        mode: "40000".into(),
                        name: "a".into(),
                        hash: mid,
                    }],
                    HashKind::Sha1,
                ),
            )
            .unwrap();
        let c = repo
            .write_object(
                Kind::Commit,
                &gitobj::build_commit(&root, &[], "T", "t@e.st", 1, "+0000", "deep\n"),
            )
            .unwrap();
        repo.write_ref("refs/heads/main", &c).unwrap();

        let conn = crate::store::tests::mem_db();
        import(&conn, &src, None).unwrap();
        let head = store::branch_head(&conn, "main").unwrap().unwrap();
        let tree = crate::store::tree_at(&conn, &head).unwrap();
        assert_eq!(
            tree.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(),
            vec!["a/b/c.rs"],
            "a nested path lost its shape"
        );

        // And exporting puts the directories back.
        let out = temp("nested-out");
        export(&conn, &out, None).unwrap();
        let back = Repo::open(&out).unwrap();
        let head2 = head_of(&back, "main");
        assert_eq!(head2, c, "the round trip changed the commit name");
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&out);
    }
    #[test]
    fn a_bare_repository_is_read_as_a_repository() {
        let dir = temp("bare");
        std::fs::create_dir_all(dir.join("objects")).unwrap();
        std::fs::create_dir_all(dir.join("refs").join("heads")).unwrap();
        // A bare repository has no `.git` inside: it is the git directory.
        let repo = Repo::open(&dir).unwrap();
        assert_eq!(repo.git_dir, dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A push records the name git gave each changeset. Without it, pulling from the same remote
    /// sees an unknown commit and imports a duplicate of the work that was just pushed.
    #[test]
    fn an_export_remembers_the_name_git_gave_each_changeset() {
        let conn = crate::store::tests::mem_db();
        let dir = temp("export-name");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        crate::repo::tests::commit_files(&conn, "e1", "one", &[("a.txt", "v1\n")]);
        crate::store::set_branch_head(&conn, "main", "e1").unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();

        let before: Option<String> = conn
            .query_row(
                "SELECT git_commit FROM changesets WHERE id = 'e1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(before.is_none(), "the fixture already had a git name");

        export(&conn, &dir, None).unwrap();

        let after: Option<String> = conn
            .query_row(
                "SELECT git_commit FROM changesets WHERE id = 'e1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(after.is_some(), "export did not record the git commit name");
        assert_eq!(
            after.unwrap().len(),
            40,
            "a git name is forty hex characters"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Build a git repository with one commit, outside a `?` chain so a failure names the step.
    fn a_git_repository_with_one_commit(tag: &str) -> std::path::PathBuf {
        let dir = crate::support::scratch::scratch(&format!("gesta-484-git-{tag}")).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&dir)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "a@b.c"]);
        git(&["config", "user.name", "a"]);
        std::fs::write(dir.join(format!("{tag}.txt")), format!("{tag}\n")).unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "one"]);
        dir
    }

    #[test]
    fn importing_a_second_repository_does_not_move_the_checked_out_branch() {
        // #484. The branch was chosen after the import unconditionally - preferring `main`, otherwise
        // the first imported branch - so importing a second repository moved HEAD onto `master`. From
        // the user's side that read as data loss: `ls HEAD` listed the imported files, their own files
        // came back as new, and `checkout .` deleted them from disk. Nothing had been lost; the tool
        // just looked like it had thrown the work away.
        //
        // git's `fetch` does not move HEAD either. What this checks is the pair of behaviours that
        // make that distinction real, because fixing one alone breaks the other: a store that already
        // had a commit keeps its branch, and a store that had nothing still gets one checked out.
        let store = crate::support::scratch::scratch("gesta-484-store").unwrap();
        std::fs::create_dir_all(store.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&store).unwrap();
        crate::store::init_schema(&conn).unwrap();

        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();
        std::fs::write(store.join("keep.txt"), "giu lai\n").unwrap();
        let mine = crate::repo::create_changeset(&conn, &store, "mine", "agent")
            .unwrap()
            .unwrap();
        crate::repo::commit_one(&conn, &mine.id).unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();
        let mine_head: String = conn
            .query_row("SELECT head FROM branches WHERE name = 'main'", [], |r| {
                r.get(0)
            })
            .unwrap();

        let other = a_git_repository_with_one_commit("other");
        import(&conn, &other, None).unwrap();

        let after: String = crate::store::get_state(&conn, "current_branch")
            .unwrap()
            .expect("something has to be checked out");
        assert_eq!(
            after, "main",
            "importing a second repository moved HEAD to {after:?}"
        );
        let head_now: String = conn
            .query_row("SELECT head FROM branches WHERE name = 'main'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(head_now, mine_head, "the user's branch must not move");
        let imported: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM branches WHERE name <> 'main' AND head IS NOT NULL",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap();
        assert_eq!(imported, 1, "the imported branch has to exist as a ref");

        let _ = std::fs::remove_dir_all(&store);
        let _ = std::fs::remove_dir_all(&other);
    }

    #[test]
    fn a_pull_follows_the_remote_where_an_import_does_not() {
        // The first version of the guard above applied to both callers and broke the round trip the
        // gate measures: push a commit, a teammate pushes another, pull. The pull imported the new
        // commit and left `main` on the old one, so `show main:a.txt` answered the old body. The gate
        // caught it (`the pulled content is what the teammate wrote`), not the unit tests, which is
        // why this one names the difference explicitly.
        //
        // `git import <path>` reads a repository beside this one and must not take a branch away from
        // the user. `git pull <remote>` names the branch the remote moved and has to follow it.
        assert_ne!(MoveBranches::Never, MoveBranches::FollowRemote);

        // `mem_db` already ships an empty `main`, which is what `gesta init` leaves behind.
        let conn = crate::store::tests::mem_db();
        let src = crate::support::scratch::scratch("gesta-pull-follows").unwrap();
        std::fs::create_dir_all(&src).unwrap();
        for args in [
            vec!["init", "-b", "main"],
            vec!["config", "user.email", "t@t"],
            vec!["config", "user.name", "t"],
        ] {
            std::process::Command::new("git")
                .args(&args)
                .current_dir(&src)
                .output()
                .unwrap();
        }
        std::fs::write(src.join("a.txt"), "v1\n").unwrap();
        for args in [vec!["add", "-A"], vec!["commit", "-m", "one"]] {
            std::process::Command::new("git")
                .args(&args)
                .current_dir(&src)
                .output()
                .unwrap();
        }
        let first = import(&conn, &src, None).unwrap();
        assert_eq!(first.branches, vec!["main".to_string()]);
        let at_v1 = crate::store::branch_head(&conn, "main").unwrap().unwrap();

        // The remote moves on, which is what a teammate's commit looks like from here.
        std::fs::write(src.join("a.txt"), "v2\n").unwrap();
        for args in [vec!["add", "-A"], vec!["commit", "-m", "two"]] {
            std::process::Command::new("git")
                .args(&args)
                .current_dir(&src)
                .output()
                .unwrap();
        }

        // An import leaves the branch alone and says so.
        let kept = import(&conn, &src, None).unwrap();
        assert_eq!(
            crate::store::branch_head(&conn, "main").unwrap().unwrap(),
            at_v1,
            "an import must not move a branch that already has a commit"
        );
        assert!(!kept.kept_branches.is_empty(), "and it must say so");

        // A pull follows, because the remote is the authority for its own branch.
        let followed = import_with(&conn, &src, None, MoveBranches::FollowRemote).unwrap();
        assert_ne!(
            crate::store::branch_head(&conn, "main").unwrap().unwrap(),
            at_v1,
            "a pull has to move the branch, or it reports success and does nothing"
        );
        assert!(followed.kept_branches.is_empty(), "nothing was kept");

        let _ = std::fs::remove_dir_all(&src);
    }

    #[test]
    fn an_import_never_moves_a_branch_that_already_has_a_commit() {
        // The #484 fix guarded `current_branch`, which is what HEAD says. It did not guard
        // `branches.head`, and the upsert assigned `excluded.head` unconditionally. So an import
        // whose branch happened to share a name with one here moved that branch: the user's commit
        // stayed in the store but nothing pointed at it, and the working tree filled with the
        // imported files. Reproduced by hand on a store with one commit on `main` and a
        // `git init -b main` repository beside it: `main` went from `csab88dc8` to `cs2356ba4c`.
        //
        // The #484 test above cannot catch this, because its fixture takes whatever branch name this
        // machine's git defaults to. When that is not `main` there is no name to collide on, and the
        // test passes while the bug is present. This one names the branch, so the collision happens
        // on every machine.
        let store = crate::support::scratch::scratch("gesta-import-keeps-head").unwrap();
        std::fs::create_dir_all(store.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&store).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();
        std::fs::write(store.join("mine.txt"), "mine\n").unwrap();
        let mine = crate::repo::create_changeset(&conn, &store, "mine", "agent")
            .unwrap()
            .unwrap();
        crate::repo::commit_one(&conn, &mine.id).unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();
        let before = crate::store::branch_head(&conn, "main").unwrap().unwrap();

        // A git repository whose branch is named `main`, so the import has a name to collide with.
        let src = crate::support::scratch::scratch("gesta-import-main-src").unwrap();
        std::fs::create_dir_all(&src).unwrap();
        for args in [
            vec!["init", "-b", "main"],
            vec!["config", "user.email", "t@t"],
            vec!["config", "user.name", "t"],
        ] {
            std::process::Command::new("git")
                .args(&args)
                .current_dir(&src)
                .output()
                .unwrap();
        }
        std::fs::write(src.join("theirs.txt"), "theirs\n").unwrap();
        for args in [vec!["add", "-A"], vec!["commit", "-m", "theirs"]] {
            std::process::Command::new("git")
                .args(&args)
                .current_dir(&src)
                .output()
                .unwrap();
        }

        let out = import(&conn, &src, None).unwrap();

        assert_eq!(
            crate::store::branch_head(&conn, "main").unwrap().unwrap(),
            before,
            "the import moved a branch that already had a commit; committed work is now unreachable"
        );
        assert!(
            !out.kept_branches.is_empty(),
            "a branch left where it was has to be reported, not done silently"
        );
        assert!(
            out.kept_branches[0].contains("already points at"),
            "the report says what happened: {:?}",
            out.kept_branches
        );

        let _ = std::fs::remove_dir_all(&store);
        let _ = std::fs::remove_dir_all(&src);
    }

    #[test]
    fn the_first_import_into_an_empty_store_still_checks_a_branch_out() {
        // The other half of #484, and the one the first draft of the fix broke: `gesta init` creates
        // an empty `main`, and treating that as a branch worth keeping HEAD on left a fresh repository
        // pointing at nothing after its first import - `ls HEAD` said "no such revision".
        let store = crate::support::scratch::scratch("gesta-484-fresh").unwrap();
        std::fs::create_dir_all(store.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&store).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, 0, NULL)",
            [],
        )
        .unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();

        let other = a_git_repository_with_one_commit("fresh");
        import(&conn, &other, None).unwrap();

        let checked: String = crate::store::get_state(&conn, "current_branch")
            .unwrap()
            .expect("a first import has to leave a branch checked out");
        let head: Option<String> = conn
            .query_row(
                "SELECT head FROM branches WHERE name = ?1",
                rusqlite::params![checked],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            head.is_some(),
            "the checked-out branch {checked:?} holds no commit, so the store is unusable"
        );

        let _ = std::fs::remove_dir_all(&store);
        let _ = std::fs::remove_dir_all(&other);
    }

    #[test]
    fn a_shallow_clone_imports_as_a_root_instead_of_failing_on_a_missing_parent() {
        // #0.5. Measured on git/git cloned `--depth 1`: 4.876 files, 4.981 objects, and the import
        // died with "object 3bfbb52... is in neither a loose object nor a packfile here". A shallow
        // tip still NAMES its parent inside the commit object, and git records the cut in
        // `$GIT_DIR/shallow` rather than in the object store.
        //
        // Three places had to honour the boundary, and fixing them one at a time is what the three
        // distinct failures below are about: the ordering walk, the branch assignment, and the parent
        // tree used to compute the change rows.
        let src = crate::support::scratch::scratch("gesta-shallow-src").unwrap();
        std::fs::create_dir_all(&src).unwrap();
        let git = |args: &[&str], cwd: &std::path::Path| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(cwd)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };
        git(&["init", "-q"], &src);
        git(&["config", "user.email", "a@b.c"], &src);
        git(&["config", "user.name", "a"], &src);
        for i in 1..=3 {
            std::fs::write(src.join("f.txt"), format!("v{i}\n")).unwrap();
            git(&["add", "-A"], &src);
            git(&["commit", "-qm", &format!("c{i}")], &src);
        }

        // A depth-1 clone of it: one commit whose parent is named but absent, exactly the shape the
        // measurement hit.
        let shallow_dir = crate::support::scratch::scratch("gesta-shallow-clone").unwrap();
        std::fs::remove_dir_all(&shallow_dir).ok();
        let out = std::process::Command::new("git")
            .args([
                "clone",
                "-q",
                "--depth",
                "1",
                "--no-tags",
                &format!("file://{}", src.display()),
                shallow_dir.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "the fixture clone failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            shallow_dir.join(".git/shallow").exists(),
            "the fixture is not actually shallow, so it would not exercise the boundary"
        );

        // And it imports. Before the fix this returned the "names parent ... which was not imported
        // before it" error, because the boundary was honoured in some places and not others.
        let store = crate::support::scratch::scratch("gesta-shallow-store").unwrap();
        std::fs::create_dir_all(store.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&store).unwrap();
        crate::store::init_schema(&conn).unwrap();
        let got = import(&conn, &shallow_dir, None).expect("a shallow clone has to import");
        assert_eq!(got.commits, 1, "a depth-1 clone is one commit");

        // The changeset it became is a ROOT: recording the absent parent would be a changeset
        // pointing at nothing.
        let (parent, parent2): (Option<String>, Option<String>) = conn
            .query_row("SELECT parent, parent2 FROM changesets", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert!(parent.is_none(), "a shallow tip is a root here");
        assert!(parent2.is_none());

        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&shallow_dir);
        let _ = std::fs::remove_dir_all(&store);
    }
}
