//! The land queue: branches landing in the order they were queued.
//!
//! `land` refuses a target that moved, which protects one landing from another. It does not protect
//! a series: five reviewed branches landed by hand race each other, and the second one to run fails
//! against a target the first one moved. The queue makes the order a stored fact, so landing is a
//! loop rather than five people reading heads.

use super::*;
use crate::cli::args::QueueCmd;

fn short(head: &str) -> String {
    head.chars().take(12).collect()
}

/// Add a branch to the end of the queue, remembering its head now.
///
/// The head is the review guarantee: `queue land` refuses a branch whose head changed after it was
/// queued, because what lands has to be what was reviewed.
pub fn cmd_queue_add(branch: &str, onto: &str) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let head = store::branch_head(&conn, branch)?.ok_or_else(|| {
        bad(format!(
            "branch `{}` has no head to land; create it with `gesta branch create {}`",
            branch, branch
        ))
    })?;
    let pos = crate::repo::queue::enqueue(
        &root,
        crate::repo::queue::Entry {
            branch: branch.to_string(),
            target: onto.to_string(),
            head: head.clone(),
            queued_at: now(),
        },
    )?;
    println!(
        "queued {} onto {} at position {} ({})",
        branch,
        onto,
        pos,
        short(&head)
    );
    Ok(())
}

/// What is waiting, and whether it still is what was queued.
pub fn cmd_queue_list(json: bool) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let entries = crate::repo::queue::read(&root)?;
    if json {
        let rows = entries
            .iter()
            .enumerate()
            .map(|(i, e)| {
                crate::support::json::Json::obj(vec![
                    ("position", crate::support::json::Json::int(i as i64 + 1)),
                    ("branch", crate::support::json::Json::str(e.branch.clone())),
                    ("target", crate::support::json::Json::str(e.target.clone())),
                    ("head", crate::support::json::Json::str(e.head.clone())),
                    ("queued_at", crate::support::json::Json::int(e.queued_at)),
                ])
            })
            .collect();
        // Through `emit`, not `println`: the store's JSON is an envelope with a schema field, and a
        // document printed beside it rather than by it is the bug the jsonutil test exists for.
        emit(crate::support::json::Json::obj(vec![
            ("schema", crate::support::json::Json::str("gesta@1")),
            ("queue", crate::support::json::Json::arr(rows)),
        ]));
        return Ok(());
    }
    if entries.is_empty() {
        println!("the land queue is empty");
        return Ok(());
    }
    for (i, e) in entries.iter().enumerate() {
        let moved = store::branch_head(&conn, &e.branch)?.as_deref() != Some(e.head.as_str());
        println!(
            "{:>2}. {} -> {} queued at {}{}",
            i + 1,
            e.branch,
            e.target,
            short(&e.head),
            if moved {
                "  (branch moved since it was queued; landing will refuse it)"
            } else {
                ""
            }
        );
    }
    Ok(())
}

/// Land the queue from the front, and stop at the first thing that cannot land.
///
/// Stopping rather than skipping is the point: the queue is an order, and landing entry three past a
/// blocked entry two is how a series stops making sense. Nothing is lost by stopping, because the
/// entry that failed is still at the front.
pub fn cmd_queue_land(author: &str) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let mut landed = 0;
    loop {
        let entries = crate::repo::queue::read(&root)?;
        let entry = match entries.first() {
            Some(e) => e.clone(),
            None => break,
        };
        let head = store::branch_head(&conn, &entry.branch)?;
        if head.as_deref() != Some(entry.head.as_str()) {
            return Err(bad(format!(
                "{} moved since it was queued: expected {}, found {}. Nothing behind it lands until \
                 the queue is corrected ({} waiting).",
                entry.branch,
                short(&entry.head),
                head.as_deref().map(short).unwrap_or_else(|| "(none)".to_string()),
                entries.len()
            )));
        }
        let target_now = store::branch_head(&conn, &entry.target)?;
        let out = crate::repo::land_branch(
            &conn,
            &root,
            &entry.branch,
            &entry.target,
            target_now.as_deref(),
            author,
        )?;
        if !out.conflicts.is_empty() {
            eprintln!(
                "{} file(s) conflict when landing {} onto {}: {}",
                out.conflicts.len(),
                entry.branch,
                entry.target,
                out.conflicts.join(", ")
            );
            return Err(bad(format!(
                "the queue stopped at {}. {} entr{} still waiting; the target was not moved.",
                entry.branch,
                entries.len(),
                if entries.len() == 1 {
                    "y is"
                } else {
                    "ies are"
                }
            )));
        }
        crate::repo::queue::pop_front(&root)?;
        landed += 1;
        println!(
            "landed {} onto {} as {}",
            entry.branch,
            entry.target,
            out.merge_changeset
                .as_deref()
                .map(short)
                .unwrap_or_else(|| "(fast-forward)".to_string())
        );
    }
    if landed == 0 {
        println!("the land queue is empty");
    } else {
        println!("{} branch(es) landed in order", landed);
    }
    Ok(())
}

/// Throw the queue away, and say how many entries that removed.
pub fn cmd_queue_clear() -> ZResult<()> {
    let (root, _conn) = open_repo()?;
    let n = crate::repo::queue::clear(&root)?;
    println!(
        "cleared {} entr{} from the land queue",
        n,
        if n == 1 { "y" } else { "ies" }
    );
    Ok(())
}

/// The `queue` command's one entry point, so dispatch has a single call site.
pub fn cmd_queue(sub: QueueCmd, json: bool) -> ZResult<()> {
    match sub {
        QueueCmd::Add {
            branch: Some(branch),
            onto,
        } => cmd_queue_add(&branch, &onto),
        // A missing argument names the shape and the next command, like every other refusal here.
        QueueCmd::Add { branch: None, .. } => Err(bad(
            "queue add needs a branch, for example `gesta queue add feature`".to_string(),
        )),
        QueueCmd::List => cmd_queue_list(json),
        QueueCmd::Land { author } => cmd_queue_land(&author),
        QueueCmd::Clear => cmd_queue_clear(),
    }
}
