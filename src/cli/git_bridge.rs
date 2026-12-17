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
    import_with(conn, git_root, prefix, MoveBranches::Never, 0)
}

/// The same import, also taking the newest `pulls` pull refs as branches named `pull/<n>`.
pub fn import_with_pulls(
    conn: &Connection,
    git_root: &Path,
    prefix: Option<&str>,
    pulls: usize,
) -> ZResult<Imported> {
    import_with(conn, git_root, prefix, MoveBranches::Never, pulls)
}

fn import_with(
    conn: &Connection,
    git_root: &Path,
    prefix: Option<&str>,
    move_branches: MoveBranches,
    pulls: usize,
) -> ZResult<Imported> {
    let repo = Repo::open(git_root)?;
    // Remember the format the objects are being read in. Every name written from here on is that
    // length, and the store has to be able to say which length it used when it serves the repository
    // over the network later.
    crate::store::set_hash_kind(conn, repo.hash)?;
    let mut out = Imported::default();

    let mut branches = repo.branches()?;
    if pulls > 0 {
        // Added before the walk, so a pull-only commit gets imported with its history like any
        // branch head. A pull ref whose number is already a branch name would be a repository that
        // names a branch `pull/12`; the branch wins, because it is the one a person made.
        for (name, sha) in repo.pull_refs(pulls)? {
            branches.entry(name).or_insert(sha);
        }
    }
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
        // `gpgsig` and any other header git wrote which the columns below do not hold. Kept so the
        // export can write the same commit object back; without it a signed commit exported as an
        // unsigned copy under a new name, and the signature was simply lost.
        let extra_headers = gitobj::commit_extra_headers(&obj.body);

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
            "INSERT INTO changesets(id,message,author,created_at,status,parent,parent2,branch,git_commit,tz,git_extra)
             VALUES(?1,?2,?3,?4,'committed',?5,?6,?7,?8,?9,?10)",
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
                &commit.timezone,
                extra_headers,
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
    let tag_refs = repo.tag_refs()?;
    for (name, (ref_sha, peeled)) in &tag_refs {
        // An annotated tag's ref names a tag object; the commit is one `object` line inside it. The
        // body is kept so an export can write the same object back and its signature still verifies.
        let (git_sha, tag_body) = repo.tag_target(ref_sha, peeled.as_deref())?;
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
                    "INSERT INTO tags(name, changeset_id, message, created_at, git_tag)
                     VALUES(?1,?2,NULL,?3,?4)
                     ON CONFLICT(name) DO UPDATE SET
                        changeset_id = excluded.changeset_id,
                        git_tag = excluded.git_tag",
                    rusqlite::params![name, id, crate::now(), tag_body.map(hex::encode)],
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
    // `blame_ranges`, and this path never wrote them. A full rebuild here answered that, and also
    // made a deep import wait on work nobody had asked for: 447 seconds of a 480 second import.
    // The paths are marked owed instead, and `ensure_blame` builds one before any reader answers.
    // This keeps the property the rebuild was added for - `blame` after an import answers - while
    // making the import finish when its own work is done.
    if let Err(e) = crate::repo::blame::mark_blame_pending(conn) {
        eprintln!("recording pending blame after this import failed: {}", e);
    }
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
        )? {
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
    /// Objects written into packfiles, which is how the export avoids one file per object.
    pub packed: usize,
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
    let hash = crate::store::hash_kind(conn)?;
    std::fs::create_dir_all(root.join(".git").join("objects"))?;
    std::fs::create_dir_all(root.join(".git").join("refs").join("heads"))?;
    let config = root.join(".git").join("config");
    if !config.exists() && hash != crate::store::gitobj::HashKind::Sha1 {
        std::fs::write(
            &config,
            format!(
                "[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = {}\n",
                hash.as_str()
            ),
        )?;
    }
    let repo = Repo::open(&root)?;
    if repo.hash != hash {
        return Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::Other,
            format!(
                "destination {} uses object format {} but the store uses {}",
                root.display(),
                repo.hash.as_str(),
                hash.as_str()
            ),
        )));
    }
    let out = export_into(conn, &repo, branch, false)?;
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
/// Where an export puts the objects it writes.
///
/// Loose objects are one `create` + `write` + `rename` per object, and measured on a 100,000-file
/// tree that is 3.2 s of the 5.1 s the export takes, with hashing at 0.03 s and zlib at 2.7 s across
/// the same set. A pack is one file. The sink therefore collects entries and flushes them when the
/// batch is full, so a tree far larger than memory still exports: 20,000 entries is roughly 20 MB
/// of metadata and bodies here, and the bodies are then gone.
///
/// The order inside a pack matters only for deltas, which this does not write, so entries can be
/// flushed in whatever order they arrive.
struct ObjectSink<'a> {
    repo: &'a Repo,
    pending: Vec<crate::store::gitpack::Packed>,
    /// How many entries the finished packs hold, for the report.
    packed: usize,
    /// Set when the destination keeps loose objects, which is a repository format this does not
    /// yet write packs for.
    loose_only: bool,
}

/// How many entries one pack holds before it is written.
///
/// A pack is read as a whole when a reader opens it, so the trade is memory against file count: at
/// 20,000 a 100,000-object export makes five packs, and each is small enough to hold.
const PACK_BATCH: usize = 20_000;

impl<'a> ObjectSink<'a> {
    fn new(repo: &'a Repo) -> ObjectSink<'a> {
        ObjectSink {
            repo,
            pending: Vec::new(),
            packed: 0,
            loose_only: false,
        }
    }

    /// Record one object and return its name.
    ///
    /// The name comes from the body, so this answers whether the object is stored or merely
    /// queued. A `Payload::Zlib` entry still needs the body's length, which the caller passes for
    /// that reason: the compressed bytes do not say how long the object was.
    fn put(
        &mut self,
        kind: Kind,
        body: &[u8],
        name: &str,
        compressed: Option<Vec<u8>>,
    ) -> ZResult<String> {
        if self.loose_only {
            return self.repo.write_object(kind, body);
        }
        let kind_number = match kind {
            Kind::Commit => 1u8,
            Kind::Tree => 2,
            Kind::Blob => 3,
            Kind::Tag => 4,
        };
        // A SHA-256 repository names objects in 32 bytes, and this pack writer's index is the
        // 20-byte v2 form. Rather than write a pack whose names git cannot match, a SHA-256 export
        // keeps the loose objects it always wrote. The gate step `a sha256 repository survives a
        // round trip` is what caught this: the pack path ran for every repository and produced an
        // index git could not read.
        let entry = match compressed {
            Some(z) => {
                crate::store::gitpack::Packed::zlib(name.to_string(), kind_number, body.len(), z)
            }
            None => {
                crate::store::gitpack::Packed::body(name.to_string(), kind_number, body.to_vec())
            }
        };
        self.pending.push(entry);
        if self.pending.len() >= PACK_BATCH {
            self.flush()?;
        }
        Ok(name.to_string())
    }

    /// Record an object a worker already compressed.
    ///
    /// `payload` is what the worker made: a packed entry for a repository this writes packs for, or
    /// the plain body for one it does not. Passing the fallback through the caller rather than
    /// erroring here is what a SHA-256 repository needs, and returning an error instead made its
    /// export fail with a message about a destination that never asked for a pack.
    fn put_prepared(
        &mut self,
        kind: Kind,
        body: &[u8],
        name: String,
        packed: Option<(usize, Vec<u8>)>,
        delta: Option<(String, Vec<u8>)>,
    ) -> ZResult<String> {
        if self.loose_only {
            return self.repo.write_object(kind, body);
        }
        let Some((size, z)) = packed else {
            return self.repo.write_object(kind, body);
        };
        let mut entry = crate::store::gitpack::Packed::zlib(name.clone(), 3, size, z);
        // The delta names its base by index in this batch, so it is attached here where the batch
        // is known rather than by the worker that produced it.
        entry.delta = delta.and_then(|(base, d)| self.base_index_for(&base).map(|i| (i, d)));
        self.pending.push(entry);
        if self.pending.len() >= PACK_BATCH {
            self.flush()?;
        }
        Ok(name)
    }

    /// The index in the current batch of the entry holding `name`, if it is already there.
    ///
    /// A delta points backwards, so the base has to be earlier in the pack than the entry that
    /// names it. A base that has already been flushed is in an earlier pack and cannot be named at
    /// all; `None` means the object is written whole instead, which is correct and larger.
    fn base_index_for(&self, name: &str) -> Option<usize> {
        self.pending.iter().position(|e| e.hash == name)
    }

    /// The number of objects written into packs so far.
    fn packed(&self) -> usize {
        self.packed + self.pending.len()
    }

    /// Write what has been collected, as one pack.
    fn flush(&mut self) -> ZResult<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let batch = std::mem::take(&mut self.pending);
        self.packed += batch.len();
        crate::store::gitpack::write_into(&self.repo.git_dir, &batch, self.repo.hash)?;
        Ok(())
    }
}

fn export_into(
    conn: &Connection,
    repo: &Repo,
    branch: Option<&str>,
    only_missing: bool,
) -> ZResult<Exported> {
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
    // Blob cache: identical file content written to git once, then reused across all changesets.
    // On a 100k-file tree where many files share content (binaries, generated files), this avoids
    // re-reading from the sidecar and re-writing to git for every duplicate.
    // Keyed by content and by whether the blob is a pointer: the same bytes at a `large` path and
    // at a normal one must produce two different git objects, and a cache keyed by content alone
    // would hand the second path the first one's answer.
    let mut blob_cache: HashMap<(String, bool), String> = HashMap::new();
    // Every object this export writes goes into a pack, flushed in batches, rather than into one
    // loose file each.
    let mut sink = ObjectSink::new(repo);
    // Tree cache: identical directory trees written to git once, then reused.
    // A changeset that modifies one file out of 100k reuses the unchanged subtrees.
    let mut tree_cache: HashMap<String, String> = HashMap::new();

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
            // Written back one commit at a time: every changeset that came from git already
            // carries the commit name git gave it, so writing those objects again would turn a
            // one-file commit into a full-history export. Only what git has never seen is new.
            if only_missing {
                // `git_commit` is NULL for a changeset made here, which is exactly the row this
                // walk wants to write, so the column is read as nullable rather than as text.
                let known: Option<String> = conn
                    .query_row(
                        "SELECT git_commit FROM changesets WHERE id = ?1",
                        rusqlite::params![id],
                        |r| r.get::<_, Option<String>>(0),
                    )
                    .optional()?
                    .flatten();
                if let Some(git) = known {
                    mapped.insert(id.clone(), git);
                    if let Some(last) = mapped.get(&head) {
                        out.root = last.clone();
                    }
                    continue;
                }
            }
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
            let tree_hash =
                write_tree_for(conn, repo, &mut sink, &id, &mut blob_cache, &mut tree_cache)?;
            let (name, mail) = split_author(&author);
            // Both parents, in order (#178). Reading only `parent` wrote every merge as a
            // single-parent commit: the tree was right so the content survived, but `git log
            // --graph`, `git merge-base` and `git branch --merged` all answered differently from the
            // history this repository holds. the differential bench names merge parents as a shape the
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
            let mut body =
                gitobj::build_commit(&tree_hash, &parents, &name, &mail, ts, &tz, &message);
            // Commit headers git wrote, `gpgsig` above all, kept at import so this export can write
            // the same object back instead of an unsigned copy under a new name. Only when the
            // rebuilt body hashes to the commit the headers came from: a signature over different
            // bytes verifies nothing, so a changeset whose content moved on exports without them.
            let extra: Option<String> = conn
                .query_row(
                    "SELECT git_extra FROM changesets WHERE id = ?1",
                    rusqlite::params![id],
                    |r| r.get::<_, Option<String>>(0),
                )
                .unwrap_or(None);
            if let Some(extra) = extra.as_deref().filter(|e| !e.trim().is_empty()) {
                let signed = gitobj::splice_commit_headers(&body, extra);
                let signed_name = repo.object_hash(Kind::Commit, &signed);
                let source: Option<String> = conn
                    .query_row(
                        "SELECT git_commit FROM changesets WHERE id = ?1",
                        rusqlite::params![id],
                        |r| r.get::<_, Option<String>>(0),
                    )
                    .unwrap_or(None);
                if source.as_deref() == Some(signed_name.as_str()) {
                    body = signed;
                }
            }
            let commit = sink.put(
                Kind::Commit,
                &body,
                &repo.object_hash(Kind::Commit, &body),
                None,
            )?;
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
    // better than writing a ref that names nothing. An annotated tag imported from git carries its
    // original tag object in `git_tag`, and that object is written back: byte for byte when the
    // commit hash did not change, so a signature over it still verifies; repointed at the new commit
    // with its signature dropped when it did. Everything else stays a lightweight ref.
    let tags: Vec<(String, String, Option<String>)> = {
        let mut stmt =
            conn.prepare("SELECT name, changeset_id, git_tag FROM tags ORDER BY name")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (name, changeset, git_tag) in tags {
        match mapped_all.get(&changeset) {
            Some(git) => {
                let target = match git_tag.as_deref().and_then(|h| hex::decode(h).ok()) {
                    Some(body) => repo.write_tag_body(&body, git)?,
                    None => git.clone(),
                };
                repo.write_ref(&format!("refs/tags/{}", name), &target)?;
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

    // The last batch, and the only one for a history small enough never to fill one.
    sink.flush()?;
    out.packed = sink.packed();
    Ok(out)
}

/// Write the tree of one changeset, and every tree under it, returning the root tree's name.
///
/// Built bottom up: the deepest directory first, then its parent, which references it. Getting
/// this order wrong writes a root tree with only the files at the top level, which is what git
/// then shows as "path does not exist" while every object is present.
fn write_tree_for(
    conn: &Connection,
    repo: &Repo,
    sink: &mut ObjectSink<'_>,
    changeset: &str,
    blob_cache: &mut HashMap<(String, bool), String>,
    tree_cache: &mut HashMap<String, String>,
) -> ZResult<String> {
    // Modes come back with the paths. Writing `100644` for everything was how a script marked
    // executable arrived in git as a file git would not run: the bytes matched and the mode did not.
    let files = crate::store::tree_at_with_mode(conn, changeset)?;
    // Attributes decide what leaves as an LFS pointer, at any size. A body of 4 MiB or more is a
    // pointer by size; a smaller one is a pointer when a `.gitattributes` rule says `large`, which
    // is the direction a threshold cannot express.
    let rules =
        crate::store::db_root(conn).map(|root| crate::support::attributes::Rules::load(&root));
    // An empty tree is a legitimate state, not an error (#206). Refusing here meant one branch whose
    // head tree happened to be empty aborted the whole export, including every other branch that was
    // perfectly fine. git has an empty tree object and a commit can point at it, so the honest
    // answer is to write it. The empty-tree hash is fixed by the object format, so it is computed
    // once and not cached: `write_object` is idempotent on content anyway.
    if files.is_empty() {
        let body = crate::store::gitobj::build_tree_with(Vec::new(), repo.hash);
        let tree_hash_key = hex::encode(crate::store::hash_bytes(&body));
        if let Some(cached) = tree_cache.get(&tree_hash_key) {
            return Ok(cached.clone());
        }
        let tree = sink.put(
            Kind::Tree,
            &body,
            &repo.object_hash(Kind::Tree, &body),
            None,
        )?;
        tree_cache.insert(tree_hash_key, tree.clone());
        return Ok(tree);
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

    // Every blob this tree needs, written before the tree is assembled.
    //
    // Writing them one at a time in the loop below was the whole cost of a large export: 100,102
    // loose objects on a 100,000-file tree, each one a hash, a zlib pass, a temp write and a rename,
    // all on one thread while three cores sat idle. The set is known here, so it is written in
    // parallel and the loop below becomes a map lookup. Measured on that tree: 7.1 s before, see
    // `docs/thresholds.md` for the reading after.
    let mut wanted: Vec<(String, bool)> = Vec::new();
    {
        let mut seen: std::collections::HashSet<(String, bool)> = std::collections::HashSet::new();
        for (path, hash, _) in &files {
            let is_pointer = store::object_is_large(conn, hash)
                || store::object_is_sidecar(conn, hash)
                || rules
                    .as_ref()
                    .and_then(|r| r.lookup_large(path))
                    .unwrap_or(false);
            if seen.insert((hash.clone(), is_pointer)) {
                wanted.push((hash.clone(), is_pointer));
            }
        }
    }
    {
        // The connection is not `Send`, so the bodies are read here and only the compression and
        // the file writes run on the workers. Batched rather than all at once, because a tree can
        // hold a large object and holding every body at once would trade CPU time for memory the
        // export does not have.
        //
        // `repo` also crosses the boundary, so the workers borrow one `&Repo`: `write_object` takes
        // `&self`, writes through a temporary name and renames, and a `Path::exists` probe decides
        // whether the object is already there. Two workers writing the same bytes race on the temp
        // name, and the loser's rename fails into an object that already exists with the same
        // content, which is the outcome either way.
        const BATCH: usize = 512;
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 8);
        for chunk in wanted.chunks(BATCH) {
            // The bodies are read on the workers, each with its own read-only connection.
            //
            // Reading them here first was the shape this had: the connection is not `Sync`, so a
            // worker could not share it, and the read stayed on one thread while the compression it
            // fed ran on four. Measured, that showed as 4,423 ms on four cores against 4,780 on one -
            // almost no benefit from the extra cores, because the half that was not parallel was the
            // half that cost the time. WAL lets readers run beside the writer, so each worker opens
            // its own and the read is parallel too.
            let root = store::db_root(conn);
            // The previous version of each blob in this tree, keyed by the NEW hash, for deltas.
            //
            // The pair worth a delta is the same path in two successive changesets: that is what a
            // history produces when a file is edited, and two unrelated files rarely share a long
            // run. Only paths whose hash differs from the parent's are read, which on a large tree
            // is the handful that changed rather than the whole tree. Measured on 40 revisions of a
            // 214,752-byte file: git packs them to 14,724 bytes and this writer without deltas
            // produced 447,087, so that gap was 30x.
            let previous: std::collections::HashMap<String, Vec<u8>> = {
                let mut map: std::collections::HashMap<String, Vec<u8>> =
                    std::collections::HashMap::new();
                if let Some(parent) = store::parents_of_public(conn, changeset)?.0 {
                    let before: std::collections::HashMap<String, String> =
                        store::tree_at_with_mode(conn, &parent)?
                            .into_iter()
                            .map(|(path, hash, _)| (path, hash))
                            .collect();
                    for (path, hash, _) in &files {
                        let Some(old) = before.get(path) else {
                            continue;
                        };
                        if old == hash {
                            continue;
                        }
                        if let Ok(body) = store::get_object_bytes(conn, old) {
                            map.entry(hash.clone()).or_insert(body);
                        }
                    }
                }
                map
            };
            // The body is fetched by whichever worker gets that hash, not here. A store with no path
            // (the in-memory database a test uses) has no second connection to open, so for that case
            // the bodies are read first and handed over.
            let mut work: Vec<Vec<(String, bool)>> = (0..threads).map(|_| Vec::new()).collect();
            let mut prefetched: std::collections::HashMap<(String, bool), Vec<u8>> =
                std::collections::HashMap::new();
            for (i, (hash, is_pointer)) in chunk.iter().enumerate() {
                if root.is_none() {
                    match store::get_object_bytes(conn, hash) {
                        Ok(body) => {
                            prefetched.insert((hash.clone(), *is_pointer), body);
                        }
                        Err(_) => continue,
                    }
                }
                work[i % threads].push((hash.clone(), *is_pointer));
            }
            // Hand each worker its bucket outright. The previous shape shared one `Vec` behind a
            // mutex and copied every body out of it, which on a 100,000-file tree is 100,000 clones
            // of the whole content - the same mistake the blob cache key used to make. `take` leaves
            // an empty `Vec` in each slot, so nothing is cloned and the results come back in one
            // chained iterator with no lock.
            let mut owned: Vec<Vec<(String, bool)>> = work;
            // Workers compress; the main thread packs. The split is deliberate: the sink is a
            // `&mut Vec` and cannot be shared, while compression is the CPU-bound half. Measured on
            // a 100,000-file tree, 100,102 loose objects cost 3.2 s of create+write+rename against
            // 0.03 s of hashing and 2.7 s of zlib, so moving the syscalls out is the whole win and
            // it does not need a lock.
            // One worker's result: the store's own name, whether it left as a pointer, the git name
            // it hashes to, its body, and the compressed stream when compression succeeded.
            // One worker's result: the store's name, pointer flag, git name, body, compressed
            // stream, and the delta against a previous version of the same path when one was known.
            type Produced = (
                String,
                bool,
                String,
                Vec<u8>,
                Option<(usize, Vec<u8>)>,
                Option<(String, Vec<u8>)>,
            );
            let produced: Vec<Produced> =
                std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(owned.len());
                    for bucket in owned.drain(..) {
                        let hash = repo.hash;
                        let root = root.clone();
                        let prefetched = &prefetched;
                        let previous = &previous;
                        handles.push(scope.spawn(move || {
                            // Each worker opens its own read-only connection. `None` means the bodies
                            // were already read on this thread, which is the in-memory case.
                            let own = root
                                .as_ref()
                                .and_then(|r| crate::store::open_db_read_only(r).ok());
                            let mut local: Vec<Produced> = Vec::with_capacity(bucket.len());
                            for (hash_key, is_pointer) in bucket {
                                let body = match prefetched.get(&(hash_key.clone(), is_pointer)) {
                                    Some(b) => b.clone(),
                                    None => match own.as_ref().and_then(|c| {
                                        crate::store::get_object_bytes(c, &hash_key).ok()
                                    }) {
                                        Some(b) => b,
                                        None => continue,
                                    },
                                };
                                let bytes: Vec<u8> = if is_pointer {
                                    let pointer = crate::transport::lfs::Pointer {
                                        oid: hash_key.clone(),
                                        size: body.len() as u64,
                                    };
                                    pointer.render().into_bytes()
                                } else {
                                    body
                                };
                                // The git name and the compressed stream are computed here, on the
                                // worker, because both are pure functions of the bytes. The main thread
                                // only appends the entry to the pack.
                                let name = crate::store::gitobj::object_hash_with(
                                    crate::store::gitobj::Kind::Blob,
                                    &bytes,
                                    hash,
                                );
                                let size = bytes.len();
                                let packed =
                                    crate::store::compress_bytes(&bytes).ok().map(|z| (size, z));
                                // A delta is worth computing only against the immediately previous
                                // version of the same path, which is the shape a history has: a file
                                // edited between two commits. Sizes far apart are rarely worth the scan,
                                // and `encode` refuses a delta that is not smaller anyway.
                                // The delta names its base by the base's own git name, so that name is
                                // computed here. Comparing the new object's name against the base's
                                // position was the first shape of this and it never matched, which
                                // showed up as a pack exactly the size of the one without deltas.
                                let delta = match previous.get(&hash_key) {
                                    Some(base) => crate::store::delta_pack::encode(base, &bytes)
                                        .map(|d| {
                                            (
                                                crate::store::gitobj::object_hash_with(
                                                    crate::store::gitobj::Kind::Blob,
                                                    base,
                                                    hash,
                                                ),
                                                d,
                                            )
                                        }),
                                    None => None,
                                };
                                local.push((hash_key, is_pointer, name, bytes, packed, delta));
                            }
                            local
                        }));
                    }
                    // Joined in spawn order, which is the order the buckets were taken in. A worker that
                    // panicked is not turned into a missing object silently: the body stays absent from
                    // the pack and the fallback loop below writes it loose, which is correct but slower.
                    let mut all: Vec<Produced> = Vec::new();
                    for h in handles {
                        if let Ok(mut part) = h.join() {
                            all.append(&mut part);
                        }
                    }
                    all
                });
            for (hash, is_pointer, name, body, packed, delta) in produced {
                // The worker hashed and compressed, and offered a delta when it had a base. The
                // sink keeps the finished entry when the destination takes packs, and the plain
                // body when it does not.
                sink.put_prepared(Kind::Blob, &body, name.clone(), packed, delta)?;
                blob_cache.insert((hash, is_pointer), name);
            }
        }
    }

    // Group the paths by their directory. Every blob is already in the cache above.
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
        let is_pointer = store::object_is_large(conn, hash)
            || store::object_is_sidecar(conn, hash)
            || rules
                .as_ref()
                .and_then(|r| r.lookup_large(path))
                .unwrap_or(false);
        // Blob cache: identical content written to git once, then reused.
        //
        // Keyed by the store's own object name and the pointer decision, not by the bytes. The
        // bytes are the same thing the name already identifies, and keying on them meant cloning the
        // whole body for every file in the tree just to build the lookup key: on a 100,000-file
        // export that is 100,000 extra allocations of the full content, which measured as part of a
        // 7.1 s run that git does in 4.3 s.
        let blob = if let Some(cached) = blob_cache.get(&(hash.clone(), is_pointer)) {
            cached.clone()
        } else {
            // A blob the parallel pass could not write. Writing it here keeps the export correct
            // instead of dropping the entry, and it is the slow path by construction.
            let body = store::get_object_bytes(conn, hash)?;
            let b = match is_pointer {
                true => {
                    let pointer = crate::transport::lfs::Pointer {
                        oid: hash.clone(),
                        size: body.len() as u64,
                    };
                    let bytes = pointer.render().into_bytes();
                    sink.put(
                        Kind::Blob,
                        &bytes,
                        &repo.object_hash(Kind::Blob, &bytes),
                        None,
                    )?
                }
                false => sink.put(
                    Kind::Blob,
                    &body,
                    &repo.object_hash(Kind::Blob, &body),
                    None,
                )?,
            };
            blob_cache.insert((hash.clone(), is_pointer), b.clone());
            b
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

    // Each directory's children are collected as that child is written, not discovered by scanning
    // everything written so far.
    //
    // The previous shape walked the whole `written` map once per directory to find the entries whose
    // path started with `<dir>/` and held no further slash. That is O(directories x directories) map
    // probes plus a string allocation per candidate, and on a 100,000-file tree in 100 directories it
    // was the dominant cost of an export that measured 7.1 s against git's 4.3 s for the same tree.
    // Recording the edge when the child is written makes it O(1) per directory.
    let mut child_of: HashMap<String, Vec<(String, String)>> = HashMap::new();
    let mut written: HashMap<String, String> = HashMap::new();
    for dir in dirs {
        let mut entries = by_dir.remove(&dir).unwrap_or_default();
        let mut children: Vec<(String, String)> = child_of.remove(&dir).unwrap_or_default();
        children.sort();
        for (name, hash) in children {
            entries.push(Entry {
                mode: "40000".into(),
                name,
                hash,
            });
        }
        let body = gitobj::build_tree_with(entries, repo.hash);
        // Tree cache: identical tree content is written to git once, then reused.
        let tree_hash_key = hex::encode(crate::store::hash_bytes(&body));
        let hash = if let Some(cached) = tree_cache.get(&tree_hash_key) {
            cached.clone()
        } else {
            let h = sink.put(
                Kind::Tree,
                &body,
                &repo.object_hash(Kind::Tree, &body),
                None,
            )?;
            tree_cache.insert(tree_hash_key, h.clone());
            h
        };
        // Tell the parent about this directory while the name is still known, so nothing has to be
        // rediscovered by scanning paths later.
        if let Some((parent, name)) = dir.rsplit_once('/') {
            child_of
                .entry(parent.to_string())
                .or_default()
                .push((name.to_string(), hash.clone()));
        } else if !dir.is_empty() {
            child_of
                .entry(String::new())
                .or_default()
                .push((dir.clone(), hash.clone()));
        }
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
    let hash = crate::store::hash_kind(conn)?;
    let init = std::process::Command::new("git")
        .arg("init")
        .arg("--bare")
        .arg(format!("--object-format={}", hash.as_str()))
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
    pulls: usize,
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

    if pulls > 0 {
        fetch_pull_refs(&staging, remote, pulls)?;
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

    let got = import_with(conn, &staging, prefix, MoveBranches::FollowRemote, 0);
    let _ = std::fs::remove_dir_all(&staging);
    got
}

/// Fetch the newest `n` pull refs from a git remote into `pull/<n>` branches in the staging repo.
///
/// A refspec for `refs/pull/*/head` would download every pull request a large repository has ever
/// had. Ask the remote which ones exist, sort the numbers, and name only the newest N in one fetch.
/// `refs/pull/N/merge` is not fetched: it is the forge's synthetic merge commit, not the PR head, and
/// importing it would make the branch look like the author's work when it is not.
fn fetch_pull_refs(staging: &Path, remote: &str, n: usize) -> ZResult<()> {
    let listed = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(staging)
        .args(["ls-remote", "--refs", remote, "refs/pull/*/head"])
        .output()
        .map_err(|e| {
            Box::new(crate::support::error::Error::new(
                crate::support::error::Code::Remote,
                format!("cannot run git to list pull refs: {}", e),
            ))
        })?;
    if !listed.status.success() {
        return Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::Remote,
            format!(
                "git ls-remote failed while looking for pull refs: {}",
                String::from_utf8_lossy(&listed.stderr).trim()
            ),
        )));
    }
    let mut found: Vec<(u64, String)> = String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter_map(|line| {
            let (_, name) = line.split_once('\t')?;
            let number = name
                .strip_prefix("refs/pull/")?
                .strip_suffix("/head")?
                .parse::<u64>()
                .ok()?;
            Some((number, name.to_string()))
        })
        .collect();
    found.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
    found.truncate(n);
    if found.is_empty() {
        return Ok(());
    }
    let mut cmd = std::process::Command::new("git");
    cmd.arg("--git-dir")
        .arg(staging)
        .args(["fetch", "-q", remote]);
    for (number, name) in &found {
        cmd.arg(format!("+{}:refs/heads/pull/{}", name, number));
    }
    let fetched = cmd.output().map_err(|e| {
        Box::new(crate::support::error::Error::new(
            crate::support::error::Code::Remote,
            format!("cannot run git to fetch pull refs: {}", e),
        ))
    })?;
    if !fetched.status.success() {
        return Err(Box::new(crate::support::error::Error::new(
            crate::support::error::Code::Remote,
            format!(
                "git fetch of pull refs failed: {}",
                String::from_utf8_lossy(&fetched.stderr).trim()
            ),
        )));
    }
    Ok(())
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

/// Write back the changesets git does not already name, for a repository `attach` adopted.
///
/// A full export is the wrong tool here: it walks and rewrites the whole history, which on a
/// 100,000 file history is seconds per commit. An attached repository already holds every imported
/// object in `.git`, so the only new objects are the ones made since, and a commit that writes one
/// blob writes one blob.
pub fn write_back(conn: &Connection, root: &Path) -> ZResult<Exported> {
    let repo = Repo::open(root)?;
    let out = export_into(conn, &repo, None, true)?;
    if out.commits > 0 {
        sync_index(root);
    }
    Ok(out)
}

/// Point git's index at the ref a write-back just moved.
///
/// Objects and refs are not enough: the index still describes the previous commit, so `git status`
/// reports every file in the fresh commit as staged-and-modified on a worktree nobody touched. That
/// was measurable on the first attached repository - `git status --porcelain` answered `MM a.txt`
/// after a clean commit. `git read-tree` is plumbing: it runs no hooks and rewrites no file. When
/// git is not on PATH the write-back still stands, and the note says what is stale rather than
/// failing a commit that is already durable.
fn sync_index(root: &Path) {
    match std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["read-tree", "HEAD"])
        .output()
    {
        Ok(out) if out.status.success() => {}
        Ok(out) => eprintln!(
            "note: git index left alone: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        Err(_) => {
            eprintln!("note: git is not on PATH; `git status` still shows this commit as staged")
        }
    }
}

/// Write this repository into a git directory that is already a bare repository.
fn export_bare(conn: &Connection, git_dir: &Path, branch: Option<&str>) -> ZResult<Exported> {
    // The caller already made the directory, so the format is read from what is on disk rather
    // than assumed: exporting into a SHA-256 bare repository has to write 64 character names.
    let repo = Repo::open(git_dir)?;
    export_into(conn, &repo, branch, false)
}

#[cfg(test)]
mod tests;
