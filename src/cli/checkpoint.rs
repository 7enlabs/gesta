//! `gesta checkpoint`: the trees an agent can return to.

use super::*;

pub fn cmd_checkpoint(sub: crate::CheckpointCmd, json: bool) -> ZResult<()> {
    use crate::CheckpointCmd;
    let (root, conn) = open_repo()?;
    match sub {
        CheckpointCmd::Save { note, session } => {
            let session = session.or_else(|| std::env::var("GESTA_SESSION").ok());
            let made = repo::checkpoint::save(&conn, &root, session.as_deref(), &note, "agent")?;
            if json {
                return match made {
                    Some(cp) => {
                        emit(Json::obj(vec![("checkpoint", view(&cp))]));
                        Ok(())
                    }
                    None => {
                        emit(Json::obj(vec![
                            ("checkpoint", Json::Null),
                            ("reason", Json::str("nothing to record")),
                        ]));
                        Ok(())
                    }
                };
            }
            match made {
                Some(cp) => {
                    println!(
                        "checkpoint {}: {} file(s) on {}, session {}",
                        cp.id,
                        cp.files,
                        cp.branch,
                        cp.session.as_deref().unwrap_or("-")
                    );
                    println!("restore with `gesta checkpoint restore {}`", cp.id);
                }
                None => {
                    println!("nothing to checkpoint: the tree matches the last checkpoint recorded")
                }
            }
            Ok(())
        }
        CheckpointCmd::List { session } => {
            let rows = repo::checkpoint::list(&conn, session.as_deref())?;
            if json {
                let all: Vec<Json> = rows.iter().map(view).collect();
                emit(Json::obj(vec![("checkpoints", Json::arr(all))]));
            } else if rows.is_empty() {
                println!("no checkpoints yet");
            } else {
                for cp in &rows {
                    println!(
                        "{:>3}  {}  {:<10}  {:>4} file(s)  {:<12}  {}",
                        cp.id,
                        stamp(cp.created_at),
                        cp.branch,
                        cp.files,
                        cp.session.as_deref().unwrap_or("-"),
                        if cp.note.is_empty() { "-" } else { &cp.note }
                    );
                }
            }
            Ok(())
        }
        CheckpointCmd::Restore { id } => {
            let (cp, written) = repo::checkpoint::restore(&conn, &root, id)?;
            if json {
                emit(Json::obj(vec![
                    ("restored", view(&cp)),
                    ("files", Json::int(written as i64)),
                ]));
            } else {
                println!(
                    "restored checkpoint {}: {} file(s) written, branch {} unchanged",
                    cp.id, written, cp.branch
                );
            }
            Ok(())
        }
    }
}

fn view(cp: &repo::checkpoint::Checkpoint) -> Json {
    Json::obj(vec![
        ("id", Json::int(cp.id)),
        (
            "session",
            cp.session.clone().map(Json::str).unwrap_or(Json::Null),
        ),
        ("branch", Json::str(&cp.branch)),
        ("head", cp.head.clone().map(Json::str).unwrap_or(Json::Null)),
        ("changeset", Json::str(&cp.changeset)),
        ("note", Json::str(&cp.note)),
        ("files", Json::int(cp.files as i64)),
        ("created_at", Json::int(cp.created_at)),
    ])
}

/// `HH:MM` of a checkpoint. A list is read by a person looking for "the one before I broke it", and
/// a full timestamp in UTC makes that harder, not easier, on a terminal at a desk.
fn stamp(at: i64) -> String {
    let secs = at.rem_euclid(86_400);
    format!("{:02}:{:02}", secs / 3600, (secs % 3600) / 60)
}
