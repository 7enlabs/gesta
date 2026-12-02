use super::*;
use crate::support::error::Error;
use rusqlite::params;

/// `gesta format-patch <changeset>`: a patch a person can mail and `git apply` can read.
///
/// The diff body comes from `repo::unified`, which builds `@@` hunks from the same longest common
/// subsequence the merge uses. The header is the shape git's own `format-patch` writes, because the
/// point of the command is that the recipient's tools already know how to read it.
pub fn cmd_format_patch(id: Option<&str>) -> ZResult<()> {
    // Written out rather than left to clap: every other command here names the shape it wants and an
    // example, and a clap refusal is a usage line with no `gesta ` in front of it, which the refusal
    // bench reads as "this command tells you nothing".
    let id = id.ok_or_else(|| {
        Error::new(
            crate::support::error::Code::Usage,
            "format-patch needs a changeset, for example `gesta format-patch cs0123456789ab`",
        )
    })?;
    let (_root, conn) = open_repo()?;
    let row: Option<(String, String, i64, Option<String>)> = conn
        .query_row(
            "SELECT message, author, created_at, parent FROM changesets WHERE id = ?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let (message, author, created_at, parent) =
        row.ok_or_else(|| Error::not_found(format!("no such changeset: {}", id)))?;

    let files: Vec<(String, Option<String>)> = {
        let mut stmt = conn.prepare(
            "SELECT path, new_hash FROM changeset_files WHERE changeset_id = ?1 ORDER BY path",
        )?;
        let rows = stmt.query_map(params![id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    let mut body = String::new();
    for (path, new) in &files {
        let old_text = match &parent {
            Some(p) => match crate::store::hash_at_point(&conn, path.as_str(), p.as_str())? {
                Some(h) => crate::store::get_object(&conn, h.as_str())?,
                None => String::new(),
            },
            None => String::new(),
        };
        let new_text = match new {
            Some(h) => crate::store::get_object(&conn, h.as_str())?,
            None => String::new(),
        };
        let diff = crate::repo::unified::unified_diff(
            path.as_str(),
            old_text.as_str(),
            new_text.as_str(),
            3,
        );
        if !diff.is_empty() {
            body.push_str(&diff);
        }
    }

    let subject = message.lines().next().unwrap_or("").to_string();
    let rest: String = message.lines().skip(1).collect::<Vec<_>>().join("\n");

    println!("From {} Mon Sep 17 00:00:00 2001", id);
    println!("From: {}", author);
    println!("Date: {} +0000", created_at);
    println!("Subject: [PATCH] {}", subject);
    println!();
    println!("---");
    println!();
    if !rest.is_empty() {
        println!("{}", rest);
        println!();
    }
    print!("{}", body);
    println!("-- ");
    println!("gesta {}", env!("CARGO_PKG_VERSION"));
    Ok(())
}
