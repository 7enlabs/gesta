//! The history commands.

use super::*;

/// The ids a revset names, as a set the log forms filter with.
///
/// One helper so the text and JSON forms cannot disagree about what a revset means: a set that
/// printed differently in `--oneline` and in `--json` would be two features with one name.
fn revset_ids(
    conn: &rusqlite::Connection,
    revset: &str,
) -> ZResult<std::collections::HashSet<String>> {
    let chosen = crate::repo::revset::select(conn, revset).map_err(bad)?;
    // An empty result is an answer, not an error: a range that is empty means the branch has
    // nothing the other one lacks.
    Ok(chosen.into_iter().map(|n| n.id).collect())
}

/// Build the `WHERE` clause the two log forms share.
///
/// `--author` and `--grep` are the two questions a log is asked that `--limit` cannot answer: which
/// agent wrote this, and when did we change that. Both are substring matches, case-insensitive,
/// because a person types `--author alice` and not `--author ALICE` or a regex.
///
/// The values go in as bound parameters: an author named `x' OR 1=1 --` is a name, not a query.
fn log_filters(
    author: Option<&str>,
    grep: Option<&str>,
    path: Option<&str>,
) -> (String, Vec<String>) {
    let mut clauses: Vec<String> = Vec::new();
    let mut args: Vec<String> = Vec::new();
    if let Some(a) = author.filter(|a| !a.is_empty()) {
        clauses.push("instr(lower(author), lower(?)) > 0".to_string());
        args.push(a.to_string());
    }
    if let Some(g) = grep.filter(|g| !g.is_empty()) {
        clauses.push("instr(lower(message), lower(?)) > 0".to_string());
        args.push(g.to_string());
    }
    if let Some(p) = path.filter(|p| !p.is_empty()) {
        // The covering `(path, changeset_id)` index answers this EXISTS without reading the
        // changeset's file rows one by one, which is the same index path history already uses.
        clauses.push(
            "EXISTS (SELECT 1 FROM changeset_files_bin cf \
             WHERE cf.changeset_id = changesets.id AND cf.path = ?)"
                .to_string(),
        );
        args.push(p.to_string());
    }
    let where_clause = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };
    (where_clause, args)
}

pub fn cmd_log(
    limit: usize,
    oneline: bool,
    author: Option<&str>,
    grep: Option<&str>,
    revset: Option<&str>,
    path: Option<&str>,
) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    // One row of the log: id, message, author, time, status, parent, session, intent.
    type LogRow = (
        String,
        String,
        String,
        i64,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let all: Vec<LogRow> = {
        let (filter, fargs) = log_filters(author, grep, path);
        let sql = format!(
            "SELECT id, message, author, created_at, status, parent, session, intent
             FROM changesets{} ORDER BY created_at DESC, rowid DESC LIMIT ?{}",
            filter,
            fargs.len() + 1
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut bound: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        for a in &fargs {
            bound.push(Box::new(a.clone()));
        }
        // A revset filters after the query, so the query must not truncate first: a limit of 20
        // rows would hide every match past the twentieth.
        bound.push(Box::new(if revset.is_some() {
            i64::MAX
        } else {
            limit as i64
        }));
        let refs: Vec<&dyn rusqlite::ToSql> = bound.iter().map(|b| b.as_ref()).collect();
        let rows = stmt.query_map(refs.as_slice(), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    // The set the revset names, applied to what the query returned.
    let all = match revset {
        Some(r) => {
            let keep = revset_ids(&conn, r)?;
            all.into_iter()
                .filter(|row| keep.contains(&row.0))
                .take(limit)
                .collect()
        }
        None => all,
    };
    let mut n = 0;
    for (id, msg, author, ts, status, parent, session, intent) in all {
        if oneline {
            // `--oneline` prints the id the way `git log --oneline` does: what a reader needs to
            // name this changeset, and nothing else.
            //
            // It used to print the full 14 character id, a calendar timestamp and, when one was
            // set, the intent. On a ten changeset repository that made one line `cs6bbd26da693a
            // 2026-11-29 10:21 e10` against git's `3953400 e10`: 35 bytes against 11 for the same
            // answer. The harness measured the whole job at 115 bytes against git's 43, and an
            // agent pays that difference on every history question it asks.
            //
            // Eight characters still names the changeset uniquely for any repository this holds a
            // few thousand of, and a caller that needs the whole id has the full form.
            // Two characters of prefix and eight of id, which is `git log --oneline`'s seven plus
            // the tag every gesta id carries. Taking eight characters of the whole id would leave
            // six of hash and read as a shorter name than it is.
            let short: String = id.chars().take(10).collect();
            let when = fmt_ts_short(ts);
            // The intent rides along on one line, because a reason that needs a second
            // command to see is a reason nobody reads.
            match &intent {
                Some(i) => println!("{:<10} {} {}  ({})", short, when, msg, i),
                None => println!("{:<10} {} {}", short, when, msg),
            }
        } else {
            println!("changeset {:<14}", id);
            println!("Author:  {}", author);
            println!("Date:    {}", fmt_ts(ts));
            println!("Status:  {}", status);
            if let Some(p) = parent {
                println!("Parent:  {}", p);
            }
            if let Some(s) = session {
                println!("Session: {}", s);
            }
            if let Some(i) = intent {
                println!("Intent:  {}", i);
            }
            for line in msg.lines() {
                println!("    {}", line);
            }
            println!();
        }
        n += 1;
    }
    if n == 0 {
        // Two different empty answers, and the sentence has to say which. `--grep zzzz` on a
        // repository with four changesets answering "no changesets yet" tells the reader their
        // history is gone, when the filter simply matched nothing.
        let filtered = author.is_some_and(|a| !a.is_empty()) || grep.is_some_and(|g| !g.is_empty());
        if filtered {
            println!("no changeset matches that filter");
        } else {
            println!("no changesets yet");
        }
    }
    Ok(())
}

/// Revisions whose lines should be attributed to whatever came before them.
///
/// The file lives at the repository root so a project can commit it and every clone inherits the
/// same answer, which is the point: a blame that depends on local configuration gives two people
/// two different histories.
const IGNORE_REVS_FILE: &str = ".gesta-blame-ignore-revs";

fn parse_rev_list(text: &str) -> Vec<String> {
    text.lines()
        .map(|l| l.trim())
        // A comment is how a project explains why a revision is on the list, and a list nobody
        // can explain stops being maintained.
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| l.to_string())
        .collect()
}

fn read_ignore_revs(root: &Path) -> Vec<String> {
    match std::fs::read_to_string(root.join(IGNORE_REVS_FILE)) {
        Ok(text) => parse_rev_list(&text),
        Err(_) => Vec::new(),
    }
}

/// The changeset that should carry a line, walking back past revisions the project chose to skip.
///
/// `blame` holds one row per line, keyed by path and line number, so the skipped revision is
/// already the only answer stored. Walking back means asking which changeset last had that line
/// before the ignored one, which is a question `changeset_files` can answer: the ignored changeset
/// recorded both the file before and after, and its parent recorded the content it started from.
fn blame_through(
    conn: &Connection,
    path: &str,
    line_no: i64,
    ignored: &[String],
) -> ZResult<Option<(String, String, Option<String>)>> {
    let current: Option<(String, String, Option<String>)> = conn
        .query_row(
            "SELECT b.changeset_id, c.author, c.intent
             FROM blame_ranges b LEFT JOIN changesets c ON c.id = b.changeset_id
             WHERE b.path = ?1 AND b.start_line <= ?2 AND b.end_line >= ?2",
            rusqlite::params![path, line_no],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?;
    let cs = match &current {
        Some(found) => found.0.clone(),
        None => return Ok(None),
    };
    if !ignored.iter().any(|i| i == &cs) {
        return Ok(current);
    }
    // The line's content did not change in the ignored revision, so blame it on the newest
    // changeset before it that touched this file at all. That is an approximation of what git
    // computes by re-running the diff, and it is the honest one to report: the line came from
    // somewhere earlier, and this names where.
    //
    // "Before" is ordered by (created_at, rowid), not by created_at alone. Two commits in the same
    // second carry the same timestamp, so `created_at <=` let a changeset made *after* the ignored
    // one count as earlier, and its rowid tiebreak picked the later of the two. The ordering is
    // strict: a changeset is earlier only if its stamp is smaller, or equal with a smaller rowid.
    //
    // The walk continues while the answer is itself ignored. Skipping one revision when the caller
    // named three would report the second one, which is still a revision they asked not to see.
    //
    // There is deliberately no fallback to `current`. `current` is the row this branch was reached
    // for, so it is in the ignore list by definition; returning it answers with the changeset the
    // caller asked to skip. A line whose every writer is ignored has no earlier author, and `None`
    // says that.
    let (stamp, rid): (i64, i64) = conn.query_row(
        "SELECT created_at, rowid FROM changesets WHERE id = ?1",
        rusqlite::params![cs],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut at_stamp = stamp;
    let mut at_rowid = rid;
    let mut skip: Vec<String> = ignored.to_vec();
    loop {
        let earlier: Option<(String, String, Option<String>)> = conn
            .query_row(
                "SELECT cf.changeset_id, c.author, c.intent
                 FROM changeset_files cf JOIN changesets c ON c.id = cf.changeset_id
                 WHERE cf.path = ?1
                   AND (c.created_at < ?2 OR (c.created_at = ?2 AND c.rowid < ?3))
                 ORDER BY c.created_at DESC, c.rowid DESC LIMIT 1",
                rusqlite::params![path, at_stamp, at_rowid],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((found_cs, author, intent)) = earlier else {
            return Ok(None);
        };
        if !skip.iter().any(|i| i == &found_cs) {
            return Ok(Some((found_cs, author, intent)));
        }
        // Step past it: ask for the newest changeset strictly before this one.
        let (s2, r2): (i64, i64) = conn.query_row(
            "SELECT created_at, rowid FROM changesets WHERE id = ?1",
            rusqlite::params![found_cs],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        skip.push(found_cs);
        at_stamp = s2;
        at_rowid = r2;
    }
}

pub fn cmd_blame(file: &str, ignore: &[String]) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let rel = normalise(file);
    // An import records that blame is owed for its paths; the first reader pays for the file it
    // asks about, not for the whole import.
    crate::repo::blame::ensure_blame(&conn, &rel)?;

    // Following a revision through a rewrite is what keeps blame useful. A tree-wide reformat or a
    // rename of every symbol makes every line point at one changeset, which is true and useless:
    // the reader wants the change that last touched the line in substance. Git settled on a file
    // at the repository root listing those revisions, read without being asked, and the same
    // convention here means a project does not have to teach every tool about its own list.
    let ignore = resolve_ignore_list(&root, ignore);
    let content = read_blame_content(&root, &conn, &rel)?;

    // A blame row answers who wrote a line. With provenance it can also answer which
    // session wrote it and why, which is the question that actually comes up when an
    // agent produced most of the file.
    let rows = read_blame_rows(&conn, &rel)?;

    if rows.is_empty() {
        println!("no blame data for {} (never committed)", rel);
        return Ok(());
    }
    let map: BlameMap = rows
        .into_iter()
        .map(|(n, c, a, i)| (n, (c, a, i)))
        .collect();
    // Report how many lines the ignore list moved, because a silently different answer is how a
    // reader loses trust in the attribution without knowing why it changed.
    let mut skipped = 0usize;

    let mut unattributed = 0usize;
    let mut intents: Vec<String> = Vec::new();
    for (i, line) in content.lines().enumerate() {
        let n = (i + 1) as i64;
        let looked = match map.get(&n) {
            Some(found) if ignore.iter().any(|i| i == &found.0) => {
                skipped += 1;
                blame_through(&conn, &rel, n, &ignore)?
            }
            Some(found) => Some(found.clone()),
            None => blame_through(&conn, &rel, n, &ignore)?,
        };
        match looked.as_ref() {
            Some((cs, author, intent)) => {
                println!("{:<14} {:<10} {:>4} | {}", cs, author, n, line);
                // Collected rather than printed per line, because a reason repeated on
                // every line of a block is noise. It is listed once, at the end.
                if let Some(it) = intent {
                    let entry = format!("{}: {}", &cs[..cs.len().min(14)], it);
                    if !intents.contains(&entry) {
                        intents.push(entry);
                    }
                }
            }
            None => {
                unattributed += 1;
                println!("{:<14} {:<10} {:>4} | {}", "?", "?", n, line)
            }
        }
    }
    if skipped > 0 {
        println!(
            "\n{} line(s) would point at an ignored revision; attributed to the change before it",
            skipped
        );
    }
    if !intents.is_empty() {
        println!("\nwhy these lines exist:");
        for i in &intents {
            println!("  {}", i);
        }
    }
    if unattributed > 0 {
        eprintln!(
            "warning: {} line(s) have no attributed changeset",
            unattributed
        );
    }
    Ok(())
}

pub fn cmd_history(file: &str) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let rel = normalise(file);

    // Follow renames backwards so a file that was moved still shows the history
    // it earned under its old name.
    let chain = history::rename_history(&conn, &rel, 10)?;

    let mut all: Vec<(String, i64, String, i64, String, String)> = Vec::new();
    for name in &chain {
        // The second column is the changeset that wrote this version, not the version's content
        // hash. A reader copies that column into `show`, and a content hash is a name no command
        // resolves: it looked like the commit and was the file's own hash.
        let mut stmt = conn.prepare(
            "SELECT fv.path, fv.version, cs.id, fv.created_at, cs.message, cs.author
             FROM file_versions fv JOIN changesets cs ON cs.id = fv.changeset_id
             WHERE fv.path = ?1 ORDER BY fv.version DESC",
        )?;
        let rows = stmt.query_map(rusqlite::params![name], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        for r in rows {
            all.push(r?);
        }
    }

    if all.is_empty() {
        println!("no history for {}", rel);
        return Ok(());
    }
    if chain.len() > 1 {
        println!("following renames: {}", chain.join(" <- "));
    }
    for (name, ver, hash, ts, msg, author) in all {
        println!(
            "v{:<3} {} {} {:<10} {:<20} {}",
            ver,
            &hash[..8.min(hash.len())],
            fmt_ts(ts),
            author,
            name,
            msg
        );
    }
    Ok(())
}

pub fn log_json_value(
    conn: &rusqlite::Connection,
    limit: usize,
    envelope: bool,
    author: Option<&str>,
    grep: Option<&str>,
    revset: Option<&str>,
    path: Option<&str>,
) -> ZResult<Json> {
    let (filter, fargs) = log_filters(author, grep, path);
    let sql = format!(
        "SELECT id, message, author, created_at, status, parent, session, intent FROM changesets{} \
         ORDER BY created_at DESC, rowid DESC LIMIT ?{}",
        filter,
        fargs.len() + 1
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut bound: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    for a in &fargs {
        bound.push(Box::new(a.clone()));
    }
    bound.push(Box::new(if revset.is_some() {
        i64::MAX
    } else {
        limit as i64
    }));
    let refs: Vec<&dyn rusqlite::ToSql> = bound.iter().map(|b| b.as_ref()).collect();
    let rows = stmt.query_map(refs.as_slice(), |r| {
        Ok(Json::obj(vec![
            ("id", Json::str(r.get::<_, String>(0)?)),
            ("message", Json::str(r.get::<_, String>(1)?)),
            ("author", Json::str(r.get::<_, String>(2)?)),
            ("created_at", Json::int(r.get::<_, i64>(3)?)),
            ("status", Json::str(r.get::<_, String>(4)?)),
            (
                "parent",
                r.get::<_, Option<String>>(5)?
                    .map(Json::str)
                    .unwrap_or(Json::Null),
            ),
            (
                "session",
                r.get::<_, Option<String>>(6)?
                    .map(Json::str)
                    .unwrap_or(Json::Null),
            ),
            (
                "intent",
                r.get::<_, Option<String>>(7)?
                    .map(Json::str)
                    .unwrap_or(Json::Null),
            ),
        ]))
    })?;
    let mut items = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    if let Some(r) = revset {
        let keep = revset_ids(conn, r)?;
        items.retain(|doc| match crate::support::json::field(doc, "id") {
            Some(crate::support::json::Json::Str(id)) => keep.contains(id),
            _ => false,
        });
        items.truncate(limit);
    }
    Ok(if envelope {
        super::envelope("changesets", items)
    } else {
        Json::arr(items)
    })
}

pub fn cmd_log_json(
    limit: usize,
    envelope: bool,
    author: Option<&str>,
    grep: Option<&str>,
    revset: Option<&str>,
    path: Option<&str>,
) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    emit(log_json_value(
        &conn, limit, envelope, author, grep, revset, path,
    )?);
    Ok(())
}

pub fn blame_json_value(
    conn: &Connection,
    rel: &str,
    content: &str,
    ignore: Vec<String>,
) -> ZResult<Json> {
    let map = read_blame_map(conn, rel)?;

    let mut lines = Vec::new();
    for (i, _line) in content.lines().enumerate() {
        let n = (i + 1) as i64;
        let looked = match map.get(&n) {
            Some(found) if ignore.iter().any(|i| i == &found.0) => {
                blame_through(conn, rel, n, &ignore)?
            }
            Some(found) => Some(found.clone()),
            None => blame_through(conn, rel, n, &ignore)?,
        };
        let (cs, author) = match looked {
            Some((cs, author, _intent)) => (Json::str(cs), Json::str(author)),
            None => (Json::Null, Json::Null),
        };
        lines.push(Json::obj(vec![
            ("line", Json::int(n)),
            ("changeset", cs),
            ("author", author),
        ]));
    }
    let count = lines.len();
    Ok(Json::obj(vec![
        ("path", Json::str(rel)),
        ("line_count", Json::int(count as i64)),
        (
            "ignored",
            Json::arr(ignore.into_iter().map(Json::str).collect()),
        ),
        ("lines", Json::arr(lines)),
    ]))
}

pub fn cmd_blame_json(file: &str, ignore: &[String]) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let rel = normalise(file);
    crate::repo::blame::ensure_blame(&conn, &rel)?;
    let ignore = resolve_ignore_list(&root, ignore);
    let content = read_blame_content(&root, &conn, &rel)?;
    emit(blame_json_value(&conn, &rel, &content, ignore)?);
    Ok(())
}

/// Turn the caller's `--ignore-rev` values into a list of changesets.
///
/// A value may name a revision directly or a file holding revisions, and with none given the
/// repository's own `.gesta-blame-ignore-revs` is read. Shared by the text and JSON paths so the
/// two cannot disagree about which changesets were skipped.
pub(crate) fn resolve_ignore_list(root: &Path, ignore: &[String]) -> Vec<String> {
    if ignore.is_empty() {
        return read_ignore_revs(root);
    }
    ignore
        .iter()
        .flat_map(|v| match std::fs::read_to_string(root.join(v)) {
            Ok(text) => parse_rev_list(&text),
            Err(_) => vec![v.clone()],
        })
        .collect()
}

/// The file's lines, from the working tree or, failing that, the last committed body.
pub(crate) fn read_blame_content(root: &Path, conn: &Connection, rel: &str) -> ZResult<String> {
    match walk::read_text(&root.join(rel)) {
        Some(c) => Ok(c),
        None => {
            let branch = current_branch(conn)?;
            let h = store::latest_hash(conn, rel, &branch)?
                .ok_or_else(|| bad(format!("file not found: {}", rel)))?;
            get_object(conn, &h)
        }
    }
}

type BlameRow = (i64, String, String, Option<String>);
type BlameMap = std::collections::HashMap<i64, (String, String, Option<String>)>;

pub(crate) fn read_blame_map(conn: &Connection, rel: &str) -> ZResult<BlameMap> {
    let rows = read_blame_rows(conn, rel)?;
    Ok(rows
        .into_iter()
        .map(|(n, c, a, i)| (n, (c, a, i)))
        .collect())
}

/// One entry per line, expanded from the stored ranges.
fn read_blame_rows(conn: &Connection, rel: &str) -> ZResult<Vec<BlameRow>> {
    let mut stmt = conn.prepare(
        "SELECT b.start_line, b.end_line, b.changeset_id, c.author, c.intent
         FROM blame_ranges b LEFT JOIN changesets c ON c.id = b.changeset_id
         WHERE b.path = ?1 ORDER BY b.start_line",
    )?;
    let ranges = stmt
        .query_map(rusqlite::params![rel], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::new();
    for (start, end, cs, author, intent) in ranges {
        for line in start..=end {
            out.push((
                line,
                cs.clone(),
                author.clone().unwrap_or_default(),
                intent.clone(),
            ));
        }
    }
    Ok(out)
}

/// The versions of `file`, following renames, as the structure `history --json` prints.
///
/// Split out of the command so the MCP tool answers with exactly what the command prints: two copies
/// of this query would drift, and a client reading the two would have no way to tell which was wrong.
pub fn history_json(conn: &rusqlite::Connection, file: &str) -> ZResult<Json> {
    let rel = normalise(file);
    let chain = history::rename_history(conn, &rel, 10)?;

    let mut versions = Vec::new();
    for name in &chain {
        let mut stmt = conn.prepare(
            "SELECT fv.path, fv.version, fv.hash, fv.created_at, cs.id, cs.message, cs.author
             FROM file_versions fv JOIN changesets cs ON cs.id = fv.changeset_id
             WHERE fv.path = ?1 ORDER BY fv.version DESC",
        )?;
        let rows = stmt.query_map(rusqlite::params![name], |r| {
            Ok(Json::obj(vec![
                ("path", Json::str(r.get::<_, String>(0)?)),
                ("version", Json::int(r.get::<_, i64>(1)?)),
                ("file_hash", Json::str(r.get::<_, String>(2)?)),
                ("created_at", Json::int(r.get::<_, i64>(3)?)),
                ("changeset", Json::str(r.get::<_, String>(4)?)),
                ("message", Json::str(r.get::<_, String>(5)?)),
                ("author", Json::str(r.get::<_, String>(6)?)),
            ]))
        })?;
        for r in rows {
            versions.push(r?);
        }
    }

    Ok(Json::obj(vec![
        ("path", Json::str(rel)),
        (
            "rename_chain",
            Json::arr(chain.into_iter().map(Json::str).collect()),
        ),
        ("versions", Json::arr(versions)),
    ]))
}

pub fn cmd_history_json(file: &str) -> YResultAlias {
    let (_root, conn) = open_repo()?;
    emit(history_json(&conn, file)?);
    Ok(())
}

/// One line per author: count, then name. Git's order (count descending) and git's shape, minus the
/// message list, because a report wants the number and the message list is `log`.
pub fn cmd_shortlog(grep: Option<&str>, range: Option<&str>) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let rows = shortlog_counts(&conn, grep, range)?;
    if rows.is_empty() {
        println!("no changesets to count");
        return Ok(());
    }
    let total: i64 = rows.iter().map(|(_, n)| *n).sum();
    for (author, n) in rows {
        println!("{:>6}  {}", n, author);
    }
    let authors = rows_len(&conn, grep, range)?;
    println!("\n{} author(s), {} changeset(s)", authors, total);
    Ok(())
}

pub fn cmd_shortlog_json(grep: Option<&str>, range: Option<&str>) -> YResultAlias {
    let (_root, conn) = open_repo()?;
    let rows = shortlog_counts(&conn, grep, range)?;
    emit(Json::arr(
        rows.into_iter()
            .map(|(author, n)| {
                Json::obj(vec![
                    ("author", Json::str(author)),
                    ("changesets", Json::int(n)),
                ])
            })
            .collect(),
    ));
    Ok(())
}

/// Counts per author, most prolific first.
///
/// One GROUP BY rather than a scan of `log --json`: the answer is a count, and making a caller parse
/// every changeset to add up integers is a place to get the sum wrong.
fn shortlog_counts(
    conn: &rusqlite::Connection,
    grep: Option<&str>,
    range: Option<&str>,
) -> ZResult<Vec<(String, i64)>> {
    // Only committed changesets count. A pending changeset is work in progress that may never land,
    // and counting it would make the report disagree with `log`.
    let mut sql = String::from("SELECT author, COUNT(*) FROM changesets WHERE status='committed'");
    let mut params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    if let Some(g) = grep {
        sql.push_str(" AND message LIKE ?");
        params.push(Box::new(format!("%{}%", g)));
    }
    if let Some(r) = range {
        // `<from>..<to>` over changeset ids. Ancestors are a recursive walk, so a range that names a
        // missing id is checked first and refused rather than silently counting nothing.
        let ids = crate::store::ancestors(conn, r)?;
        if ids.is_empty() {
            return Err(bad(format!(
                "no changeset {}: a range counts history, and that id has none",
                r
            )));
        }
        let list = ids
            .iter()
            .map(|i| format!("'{}'", i.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(",");
        sql.push_str(&format!(" AND id IN ({})", list));
    }
    sql.push_str(" GROUP BY author ORDER BY COUNT(*) DESC, author ASC");
    let mut stmt = conn.prepare(&sql)?;
    let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|b| b.as_ref()).collect();
    let rows = stmt.query_map(refs.as_slice(), |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// How many distinct authors the same filter matched. The sum of the counts is the total changesets;
/// the length of the list is the author count, and the two were being confused in the summary line.
fn rows_len(
    conn: &rusqlite::Connection,
    grep: Option<&str>,
    range: Option<&str>,
) -> ZResult<usize> {
    Ok(shortlog_counts(conn, grep, range)?.len())
}

/// `name-rev`: the nearest branch that reaches a changeset, and the distance in changesets.
///
/// Git prints `main~3` for a commit three behind `main`, `main` for the tip, and `undefined` for one
/// no branch reaches. This answers the same shape, and the distance comes from a breadth-first walk
/// over parents so the nearest branch wins rather than the first one examined.
pub fn cmd_name_rev(rev: Option<&str>) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let target = {
        let want = rev.unwrap_or("HEAD");
        crate::store::resolve_rev(&conn, want)?
            .ok_or_else(|| bad(format!("no changeset, branch or tag named {}", want)))?
    };
    match nearest_branch(&conn, &target)? {
        Some((branch, 0)) => println!("{}", branch),
        Some((branch, n)) => println!("{}~{}", branch, n),
        None => {
            // `undefined` is git's word for it, and saying something else would make a script that
            // parses both tools disagree on the one case that matters: a change no ref reaches.
            println!("undefined");
        }
    }
    Ok(())
}

pub fn cmd_name_rev_json(rev: Option<&str>) -> YResultAlias {
    let (_root, conn) = open_repo()?;
    let want = rev.unwrap_or("HEAD");
    let target = crate::store::resolve_rev(&conn, want)?
        .ok_or_else(|| bad(format!("no changeset, branch or tag named {}", want)))?;
    let found = nearest_branch(&conn, &target)?;
    emit(Json::obj(vec![
        ("changeset", Json::str(target.clone())),
        (
            "branch",
            found
                .as_ref()
                .map(|(b, _)| Json::str(b.clone()))
                .unwrap_or(Json::Null),
        ),
        (
            "distance",
            found
                .as_ref()
                .map(|(_, n)| Json::int(*n as i64))
                .unwrap_or(Json::Null),
        ),
        (
            "name",
            Json::str(match &found {
                Some((b, 0)) => b.clone(),
                Some((b, n)) => format!("{}~{}", b, n),
                None => "undefined".to_string(),
            }),
        ),
    ]));
    Ok(())
}

/// The nearest branch that reaches `target`, with how many changesets back it is.
///
/// Breadth-first from every branch head at once, so the first time a branch sees `target` is the
/// shortest path from that branch, and the global minimum wins. A depth-first walk per branch would
/// return whichever branch was listed first, which is the wrong answer whenever two branches both
/// reach the change.
fn nearest_branch(conn: &rusqlite::Connection, target: &str) -> ZResult<Option<(String, usize)>> {
    let mut stmt = conn.prepare("SELECT name FROM branches ORDER BY name")?;
    let names: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut best: Option<(String, usize)> = None;
    for name in names {
        let head = match crate::store::branch_head(conn, &name) {
            Ok(Some(h)) => h,
            _ => continue,
        };
        // Level-order walk from this head, counting changesets between it and the target.
        let mut queue: std::collections::VecDeque<(String, usize)> =
            std::collections::VecDeque::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        queue.push_back((head.clone(), 0));
        let mut distance: Option<usize> = None;
        while let Some((cur, d)) = queue.pop_front() {
            if !seen.insert(cur.clone()) {
                continue;
            }
            if cur == target {
                distance = Some(d);
                break;
            }
            let (p1, p2) = crate::store::parents_of_public(conn, &cur)?;
            if let Some(p) = p1 {
                queue.push_back((p, d + 1));
            }
            if let Some(p) = p2 {
                queue.push_back((p, d + 1));
            }
        }
        if let Some(d) = distance {
            let better = match &best {
                Some((_, bd)) => d < *bd,
                None => true,
            };
            if better {
                best = Some((name, d));
            }
        }
    }
    Ok(best)
}

/// The tag a changeset is, or the nearest one it descends from and how far away that is.
///
/// git's `describe` answers "what release is this, plus how much since": `v1.0-3-gabc1234`. It is the
/// question a bug report asks, and without it a caller has to walk `log` by hand and guess.
///
/// The walk is level-order from the changeset **backwards** through its parents, so the first tagged
/// ancestor found is the nearest one. At equal distance the tag name that sorts first wins, because
/// two tags on one changeset give no reason to prefer either and a stable answer beats a fast one.
fn describe_target(conn: &rusqlite::Connection, target: &str) -> ZResult<Option<(String, usize)>> {
    let mut stmt = conn.prepare("SELECT name, changeset_id FROM tags")?;
    let tags: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if tags.is_empty() {
        return Ok(None);
    }
    // A tag pointing straight at the changeset describes it exactly, with nothing in between.
    let mut exact: Vec<&str> = tags
        .iter()
        .filter(|(_, cs)| cs == target)
        .map(|(n, _)| n.as_str())
        .collect();
    exact.sort_unstable();
    if let Some(name) = exact.first() {
        return Ok(Some(((*name).to_string(), 0)));
    }

    let by_changeset: std::collections::HashMap<&str, Vec<&str>> = {
        let mut m: std::collections::HashMap<&str, Vec<&str>> = std::collections::HashMap::new();
        for (name, cs) in &tags {
            m.entry(cs.as_str()).or_default().push(name.as_str());
        }
        for names in m.values_mut() {
            names.sort_unstable();
        }
        m
    };

    let mut queue: std::collections::VecDeque<(String, usize)> = std::collections::VecDeque::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    queue.push_back((target.to_string(), 0));
    while let Some((cur, d)) = queue.pop_front() {
        if !seen.insert(cur.clone()) {
            continue;
        }
        if let Some(names) = by_changeset.get(cur.as_str()) {
            if d > 0 {
                return Ok(Some((names[0].to_string(), d)));
            }
        }
        let (p1, p2) = crate::store::parents_of_public(conn, &cur)?;
        for p in [p1, p2].into_iter().flatten() {
            queue.push_back((p, d + 1));
        }
    }
    Ok(None)
}

pub fn cmd_describe(rev: Option<&str>) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let want = rev.unwrap_or("HEAD");
    let target = crate::store::resolve_rev(&conn, want)?
        .ok_or_else(|| bad(format!("no changeset, branch or tag named {}", want)))?;
    match describe_target(&conn, &target)? {
        Some((tag, 0)) => println!("{}", tag),
        Some((tag, distance)) => {
            println!("{}-{}-g{}", tag, distance, &target[..12.min(target.len())])
        }
        None => {
            return Err(bad(format!(
            "no tag can describe {}: it is not a tag, and no changeset it descends from is one. \
                 A release is named by tagging it: `gesta tag v1.0 --changeset {}`",
            target, target
            )))
        }
    }
    Ok(())
}

pub fn cmd_describe_json(rev: Option<&str>) -> YResultAlias {
    let (_root, conn) = open_repo()?;
    let want = rev.unwrap_or("HEAD");
    let target = crate::store::resolve_rev(&conn, want)?
        .ok_or_else(|| bad(format!("no changeset, branch or tag named {}", want)))?;
    let found = describe_target(&conn, &target)?;
    let short = &target[..12.min(target.len())];
    emit(Json::obj(vec![
        ("schema", Json::str("gesta@1".to_string())),
        ("changeset", Json::str(target.clone())),
        (
            "tag",
            found
                .as_ref()
                .map(|(t, _)| Json::str(t.clone()))
                .unwrap_or(Json::Null),
        ),
        (
            "distance",
            found
                .as_ref()
                .map(|(_, d)| Json::int(*d as i64))
                .unwrap_or(Json::Null),
        ),
        (
            "name",
            match &found {
                Some((tag, 0)) => Json::str(tag.clone()),
                Some((tag, distance)) => Json::str(format!("{}-{}-g{}", tag, distance, short)),
                None => Json::Null,
            },
        ),
    ]));
    Ok(())
}

#[cfg(test)]
mod log_filter_tests {
    use super::*;

    /// A filter builds a WHERE clause and passes its values as bound parameters.
    ///
    /// Three properties, each of which a naive implementation loses:
    ///  - no filter produces no clause, so `--limit` alone keeps the query it always had;
    ///  - the values are parameters, so an author named `x' OR 1=1 --` is a name;
    ///  - both filters together are ANDed, which is what asking two questions means.
    #[test]
    fn log_filters_build_clauses_and_bind_their_values() {
        assert_eq!(log_filters(None, None, None), (String::new(), vec![]));
        assert_eq!(log_filters(Some(""), None, None), (String::new(), vec![]));

        let (clause, args) = log_filters(Some("alice"), None, None);
        assert!(
            clause.contains("instr(lower(author), lower(?))"),
            "{clause}"
        );
        assert_eq!(args, vec!["alice".to_string()]);
        // Nothing from the value appears in the clause: a bound parameter cannot change the shape of
        // the query, which is the whole point.
        assert!(
            !clause.contains("alice"),
            "the value must not be inlined: {clause}"
        );

        let (clause, args) = log_filters(Some("alice"), Some("login"), None);
        assert_eq!(args, vec!["alice".to_string(), "login".to_string()]);
        assert!(clause.contains(" AND "), "two filters are ANDed: {clause}");
        assert!(clause.starts_with(" WHERE "), "{clause}");

        // The injection shape stays a value.
        let (clause, args) = log_filters(Some("x' OR 1=1 --"), None, None);
        assert!(
            !clause.contains("OR 1=1"),
            "the value leaked into SQL: {clause}"
        );
        assert_eq!(args, vec!["x' OR 1=1 --".to_string()]);

        // A path filter is a bound value too, and it narrows through the changeset, not the
        // changeset's message.
        let (clause, args) = log_filters(None, None, Some("src/lib.rs"));
        assert!(clause.contains("changeset_files_bin"), "{clause}");
        assert!(
            !clause.contains("src/lib.rs"),
            "the path must be bound: {clause}"
        );
        assert_eq!(args, vec!["src/lib.rs".to_string()]);
    }

    /// The path filter answers the question `git log -- <path>` answers: only changesets whose own
    /// file rows name that path. A changeset that merely mentions it in a message is not one.
    #[test]
    fn a_path_filter_keeps_only_changesets_that_touched_the_path() {
        let conn = crate::store::tests::mem_db();
        for (id, ts) in [("cs1", 1i64), ("cs2", 2i64), ("cs3", 3i64)] {
            conn.execute(
                "INSERT INTO changesets(id,message,author,created_at,status,parent,branch)
                 VALUES(?1,'m','a',?2,'committed',NULL,'main')",
                rusqlite::params![id, ts],
            )
            .unwrap();
        }
        let h = crate::store::put_object(&conn, "x\n").unwrap();
        for (cs, path) in [("cs1", "a.txt"), ("cs2", "b.txt"), ("cs3", "a.txt")] {
            conn.execute(
                "INSERT INTO changeset_files(changeset_id, path, old_hash, new_hash)
                 VALUES(?1, ?2, NULL, ?3)",
                rusqlite::params![cs, path, h],
            )
            .unwrap();
        }
        // No envelope means a bare array, which is the shape `gesta log --json` prints by default.
        let doc = log_json_value(&conn, 10, false, None, None, None, Some("a.txt")).unwrap();
        let Json::Arr(items) = doc else {
            panic!("log --json is an array without --envelope: {doc:?}")
        };
        let ids: Vec<String> = items
            .iter()
            .filter_map(|i| match crate::support::json::field(i, "id") {
                Some(Json::Str(id)) => Some(id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            ids,
            vec!["cs3".to_string(), "cs1".to_string()],
            "path history, newest first"
        );
    }
}

#[cfg(test)]
mod ignore_rev_tests {

    #[test]
    fn name_rev_picks_the_nearest_branch_not_the_first_one() {
        // A changeset reachable from two branches has one right answer: the branch it is closest to.
        // Returning `main~2` when a branch sits exactly on it is not a cosmetic difference, it is the
        // command answering a different question than the one asked.
        //
        // The walk is breadth-first from each head so the first sighting of the target is the shortest
        // path from that branch; taking whichever branch the query listed first would pass a
        // single-branch test and fail here.
        let conn = crate::store::tests::mem_db();
        let dir = crate::support::scratch::scratch("name-rev-nearest").unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let mut ids: Vec<String> = Vec::new();
        for (i, name) in ["one", "two", "three"].iter().enumerate() {
            std::fs::write(dir.join(format!("f{i}.txt")), format!("{name}\n")).unwrap();
            let cs = crate::repo::create_changeset(&conn, &dir, name, "agent")
                .unwrap()
                .unwrap();
            crate::repo::commit_one(&conn, &cs.id).unwrap();
            ids.push(cs.id);
        }
        let first = &ids[0];
        // main is now three deep, so the old commit is `main~2`.
        assert_eq!(
            nearest_branch(&conn, first).unwrap(),
            Some(("main".to_string(), 2)),
            "with one branch, the distance is the count of changesets between"
        );
        // A second branch whose head IS that changeset: distance 0 must beat main's 2.
        conn.execute(
            "INSERT INTO branches(name, head, from_branch, created_at) VALUES('zz-exact', ?1, 'main', 1)",
            rusqlite::params![first],
        )
        .unwrap();
        assert_eq!(
            nearest_branch(&conn, first).unwrap(),
            Some(("zz-exact".to_string(), 0)),
            "a branch sitting on the changeset is nearer than one two changesets ahead, and it sorts \
             AFTER main, so a walk that took the first branch it found would answer main~2"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    use super::*;

    /// A connection with two changesets a second apart (or in the same second) and a one-line range
    /// blamed on the first.
    ///
    /// Written as SQL rather than through `changeset commit` because the point is the timestamps:
    /// the bug appears when the ignored revision is older by at least a second, and the product path
    /// would need a `sleep` to arrange that. This is the "fixture needs a state the product cannot
    /// create cheaply" case, not a fixture that skips a guard.
    fn two_changesets(gap_seconds: i64) -> Connection {
        let conn = crate::store::tests::mem_db();
        conn.execute(
            "INSERT INTO changesets(id, message, author, created_at, status, branch)
             VALUES('csolder', 'first', 'agent', 1000, 'committed', 'main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO changesets(id, message, author, created_at, status, parent, branch)
             VALUES('csnewer', 'second', 'agent', ?1, 'committed', 'csolder', 'main')",
            [1000 + gap_seconds],
        )
        .unwrap();
        for cs in ["csolder", "csnewer"] {
            conn.execute(
                "INSERT INTO changeset_files(changeset_id, path) VALUES(?1, 'a.txt')",
                [cs],
            )
            .unwrap();
        }
        // Line 1 was written in `csolder` and never touched again; line 2 changed in `csnewer`.
        conn.execute(
            "INSERT INTO blame_ranges(path, start_line, end_line, changeset_id)
             VALUES('a.txt', 1, 1, 'csolder')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO blame_ranges(path, start_line, end_line, changeset_id)
             VALUES('a.txt', 2, 2, 'csnewer')",
            [],
        )
        .unwrap();
        conn
    }

    #[test]
    fn skipping_the_only_writer_of_a_line_does_not_blame_it_on_itself() {
        // It used to. The earlier-changeset query filtered `created_at <=` the ignored one and then
        // `earlier.or(current)` fell back to the ignored row itself, so a line whose only writer was
        // skipped came back attributed to the changeset the caller asked to skip. Whether it did
        // depended on whether the two changesets landed in the same second, which is why the bench
        // failed roughly one run in twenty and named a different pair each time.
        for gap in [0, 1, 5] {
            let conn = two_changesets(gap);
            let found = blame_through(&conn, "a.txt", 1, &["csolder".to_string()]).unwrap();
            match found {
                None => {} // nothing earlier wrote line 1, which is the honest answer
                Some((cs, _, _)) => assert_ne!(
                    cs, "csolder",
                    "with a {gap}s gap, skipping the only writer of line 1 blamed it on the very \
                     changeset that was skipped"
                ),
            }
        }
    }

    #[test]
    fn skipping_a_revision_leaves_lines_it_did_not_write_alone() {
        // The other half: the fix must not stop attribution working. Line 2 was written by the
        // newer changeset, so ignoring the older one changes nothing about it.
        let conn = two_changesets(5);
        let found = blame_through(&conn, "a.txt", 2, &["csolder".to_string()]).unwrap();
        assert_eq!(
            found.map(|r| r.0).as_deref(),
            Some("csnewer"),
            "a line the skipped revision never wrote lost its author"
        );
    }
}

pub fn merge_base_json_value(conn: &Connection, a: &str, b: &str) -> ZResult<Json> {
    let resolved_a = crate::store::resolve_rev(conn, a)?;
    let resolved_b = crate::store::resolve_rev(conn, b)?;
    let base = match (resolved_a, resolved_b) {
        (Some(ra), Some(rb)) => crate::store::merge_base(conn, &ra, &rb)?,
        _ => None,
    };
    Ok(Json::obj(vec![
        ("a", Json::str(a)),
        ("b", Json::str(b)),
        ("base", base.map(Json::str).unwrap_or(Json::Null)),
    ]))
}

pub fn cmd_merge_base(a: &str, b: &str, json: bool) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let doc = merge_base_json_value(&conn, a, b)?;
    if json {
        emit(doc);
    } else {
        if let Json::Obj(ref m) = doc {
            match m.get("base") {
                Some(Json::Str(base)) => println!("{}", base),
                _ => println!("no common ancestor"),
            }
        }
    }
    Ok(())
}
