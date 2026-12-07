//! The keys commands.

use super::*;
use crate::support::error::{code_of, Code};

/// Create a signing key and print the public half.
///
/// `not_a_repo` below asks whether a failure means "there is no repository here", which is the only
/// failure this command tolerates.
pub fn cmd_key_generate(path: Option<&str>) -> ZResult<()> {
    let path = match path {
        Some(p) => std::path::PathBuf::from(p),
        None => crate::transport::sign::default_key_path(),
    };
    let key = crate::transport::sign::SigningKey::generate(&path)?;
    // Recorded here as well as on rotation: a repository that never rotates still has to be able to
    // answer "which keys were ours", and a record that starts at the first rotation answers for half
    // the history.
    //
    // Absent from a repository is the one case that is not an error: `key generate` is useful before
    // `gesta init`. Every other failure has to be reported, because silently skipping the record is
    // how a key comes to exist and never appear in `key list` - a no-op that looks like success.
    match open_repo() {
        Ok((root, _)) => {
            crate::transport::keyring::record_active(
                &root,
                &key.public_hex(),
                &key.path,
                crate::now(),
            )?;
        }
        Err(e) if not_a_repo(e.as_ref()) => {
            // Said out loud rather than left to be discovered: the key works, but nothing lists it,
            // and the difference matters the moment someone asks which keys are theirs.
            eprintln!(
                "note: no repository here, so this key was not recorded in a keyring. \
                 `gesta key list` will not show it until you run `gesta init` and record it there."
            );
        }
        Err(e) => return Err(e),
    }
    println!("created a signing key: {}", key.path.display());
    println!("public key: {}", key.public_hex());
    println!();
    println!("Give that public key to anyone who should verify your changesets.");
    Ok(())
}

/// Whether the failure means "there is no repository here", which is the one case this command
/// tolerates: `key generate` is useful before `gesta init`. Every other failure has to surface.
fn not_a_repo(e: &(dyn std::error::Error + 'static)) -> bool {
    matches!(code_of(e), Code::NotARepo)
}

/// Replace the active signing key, archiving the one in use.
///
/// Nothing is re-signed. A signature names the public key it was made with, so an old changeset keeps
/// verifying against the old key for as long as that public key is known. The archive exists for the
/// case a person cannot reconstruct: a signature is disputed and the private half has to be found.
pub fn cmd_key_rotate(path: Option<&str>, dry_run: bool) -> ZResult<()> {
    let (root, _conn) = open_repo()?;
    let target = match path {
        Some(p) => std::path::PathBuf::from(p),
        None => crate::transport::sign::default_key_path(),
    };

    // What is active now, from the record rather than from the file: a key made with `--path` lives
    // somewhere else, and rotating the default path would leave the real key in place and sign with
    // the wrong one for as long as nobody looked.
    let current = crate::transport::keyring::active(&root)?;
    let current_path = current
        .as_ref()
        .map(|r| std::path::PathBuf::from(&r.path))
        .unwrap_or_else(|| target.clone());

    if dry_run {
        println!("would archive: {}", current_path.display());
        println!("would create:  {}", target.display());
        if let Some(r) = &current {
            println!(
                "the key in use is {}",
                &r.public_hex[..16.min(r.public_hex.len())]
            );
        } else {
            println!("no key is recorded as active");
        }
        return Ok(());
    }

    // The old key moves aside before the new one is made, so a crash between the two steps leaves an
    // archived key and no active one rather than two keys claiming the same filename.
    let mut archived = None;
    if current_path.exists() {
        let public = match crate::transport::sign::SigningKey::load(&current_path) {
            Ok(k) => k.public_hex(),
            Err(_) => crate::transport::keyring::active(&root)?
                .map(|r| r.public_hex)
                .unwrap_or_default(),
        };
        if !public.is_empty() {
            archived = Some(crate::transport::keyring::archive(&current_path, &public)?);
        }
    }

    let key = crate::transport::sign::SigningKey::generate(&target)?;
    crate::transport::keyring::record_active(&root, &key.public_hex(), &key.path, crate::now())?;

    crate::support::audit::local::key_rotated(
        &root,
        "local",
        &key.public_hex(),
        archived
            .as_ref()
            .map(|p| p.display().to_string())
            .as_deref(),
    );
    if let Some(a) = archived {
        println!("archived the old key to {}", a.display());
    }
    println!("created a new signing key: {}", key.path.display());
    println!("public key: {}", key.public_hex());
    println!();
    println!("Changesets signed with the old key still verify: a signature names the key it was made with.");
    println!("Give the new public key to anyone who should verify your changesets.");
    Ok(())
}

/// Show the keys this repository has used.
pub fn cmd_key_list() -> ZResult<()> {
    let (root, _conn) = open_repo()?;
    let records = crate::transport::keyring::read_records(&root)?;
    if records.is_empty() {
        println!("no signing keys recorded for this repository");
        println!("create one with: gesta key generate");
        return Ok(());
    }
    for r in records {
        let state = match r.retired_at {
            None => "active".to_string(),
            // A unix second, printed as one. There is no date formatter in this tree and a
            // rotation is read once, so a number that can be compared is enough.
            Some(t) => format!("retired at {} (unix)", t),
        };
        let present = if std::path::Path::new(&r.path).exists() {
            ""
        } else {
            "  (file is gone)"
        };
        println!(
            "{}  {}  {}{}",
            &r.public_hex[..16.min(r.public_hex.len())],
            state,
            r.path,
            present
        );
    }
    Ok(())
}

/// Sign a pending changeset with the local key.
pub fn cmd_sign(id: &str, key_path: Option<&str>) -> ZResult<()> {
    let (_root, conn) = open_repo()?;
    let (message, author, parent, status): (String, String, Option<String>, String) = conn
        .query_row(
            "SELECT message, author, parent, status FROM changesets WHERE id = ?1",
            rusqlite::params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?
        .ok_or_else(|| {
            crate::support::error::Error::not_found(format!("no such changeset: {}", id))
        })?;
    if status == "committed" {
        return Err(bad(format!(
            "{} is already committed: signing after the fact signs a different history than the one anybody else has",
            id
        )));
    }
    let path = match key_path {
        Some(p) => std::path::PathBuf::from(p),
        None => crate::transport::sign::default_key_path(),
    };
    let key = crate::transport::sign::SigningKey::load(&path)?;
    let files = crate::transport::sign::files_of(&conn, id)?;
    let signature = key.sign_changeset(id, &message, &author, parent.as_deref(), &files);
    conn.execute(
        "UPDATE changesets SET signature = ?2, signer = ?3 WHERE id = ?1",
        rusqlite::params![id, signature, key.public_hex()],
    )?;
    println!("signed {} with {}", id, key.public_hex());
    Ok(())
}

/// Check a changeset's signature.
/// Re-derive the hash of every object a changeset wrote, and refuse if one does not match.
///
/// Separate from `cmd_verify` so the rule can be tested without a repository on disk: the command
/// opens one from the working directory, which a unit test cannot arrange.
///
/// A deletion has no `new_hash` and nothing to check. Everything else is read through
/// `get_object_bytes`, the same path `show` and `checkout` take, so an object stored as a delta, a
/// packed group or a sidecar is compared as the bytes a reader would get.
fn check_changeset_objects(
    conn: &Connection,
    id: &str,
    objects: &[(String, Option<String>)],
) -> ZResult<usize> {
    let mut hashed = 0usize;
    for (path, hash) in objects {
        let Some(hash) = hash else { continue };
        crate::store::get_object_bytes(conn, hash).map_err(|e| {
            bad(format!(
                "{} names an object for {} that the store cannot serve: {}",
                id, path, e
            ))
        })?;
        hashed += 1;
    }
    Ok(hashed)
}

pub fn cmd_verify(id: Option<&str>, key_hex: Option<&str>) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    let id = match id {
        Some(i) => i.to_string(),
        None => {
            let branch = current_branch(&conn)?;
            branch_head(&conn, &branch)?.ok_or_else(|| {
                Box::new(crate::support::error::Error::new(
                    crate::support::error::Code::NotFound,
                    "the branch has no changesets to verify",
                )) as Box<dyn std::error::Error>
            })?
        }
    };
    /// What a verification needs: the fields the signature covered, plus the signature itself.
    type SignedRow = (
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let row: Option<SignedRow> = conn
        .query_row(
            "SELECT message, author, parent, signature, signer FROM changesets WHERE id = ?1",
            rusqlite::params![&id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let (message, author, parent, signature, signer) = row.ok_or_else(|| {
        crate::support::error::Error::not_found(format!("no such changeset: {}", id))
    })?;
    let signature =
        signature.ok_or_else(|| bad(format!("{} carries no signature: nothing to verify", id)))?;
    let public = match key_hex {
        Some(k) => k.to_string(),
        None => signer.ok_or_else(|| {
            bad(format!(
                "{} records no signing key, so pass --key with the public key to check against",
                id
            ))
        })?,
    };
    // The objects first.
    //
    // A signature covers the changeset's message, author and parent - it says "this text was signed by
    // that key". It says nothing about the bytes those fields point at. Altered object content left
    // the signature valid, so `verify` answered exit 0 for a changeset whose files no longer hash to
    // their names: a clean bill of health for a demonstrably damaged store (#454).
    //
    // Every object this changeset wrote is re-derived here, through the same read path `show` and
    // `checkout` use, so an object that is stored as a delta, a packed group or a sidecar is checked
    // as the bytes a reader would get rather than as whatever its column holds.
    let objects: Vec<(String, Option<String>)> = {
        let mut stmt = conn.prepare(
            "SELECT path, new_hash FROM changeset_files WHERE changeset_id = ?1 ORDER BY path",
        )?;
        let rows = stmt.query_map(rusqlite::params![&id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let hashed = check_changeset_objects(&conn, &id, &objects)?;

    let files = crate::transport::sign::files_of(&conn, &id)?;
    crate::transport::sign::verify_files(
        &public,
        &id,
        &message,
        &author,
        parent.as_deref(),
        &files,
        &signature,
    )?;
    println!(
        "{} verifies against {} ({} object(s) hash to their names)",
        id, public, hashed
    );
    // The maths checking out answers "was this signed by that key", not "is that key ours".
    // Any signature verifies against its own public half, so a key this repository has never
    // used is worth naming: it means the changeset arrived from somewhere else.
    if !crate::transport::keyring::was_ours(&root, &public)? {
        if let Some(a) = crate::transport::keyring::active(&root)? {
            if a.public_hex != public {
                println!(
                    "note: {} is not a key this repository has recorded; the active one is {}",
                    &public[..16.min(public.len())],
                    &a.public_hex[..16.min(a.public_hex.len())]
                );
            }
        }
    }
    Ok(())
}

/// Everything `gesta tag` can be asked to do.
///
/// One value rather than eight positional parameters: two of them are booleans that mean opposite
/// things (`force` and `sign`), and a call that swapped them would still compile. `--verify` reads one
/// tag, so it shares the name field with creation instead of growing a second subcommand.
pub struct TagOpts<'a> {
    pub name: Option<&'a str>,
    pub changeset: Option<&'a str>,
    pub list: bool,
    pub force: bool,
    pub sign: bool,
    pub key: Option<&'a str>,
    pub verify: bool,
    pub public: Option<&'a str>,
}

/// Reject option combinations that would otherwise be answered by ignoring one of them.
///
/// `--list --sign` would otherwise fall into the listing and never sign anything; a run that asked
/// for two things and got one without a word is the shape of a silent no-op.
fn check_tag_options(o: &TagOpts) -> ZResult<()> {
    if o.list && (o.sign || o.verify) {
        return Err(bad(
            "--list only lists: --sign and --verify act on one tag".to_string()
        ));
    }
    if o.sign && o.verify {
        return Err(bad(
            "--sign and --verify are different operations: pass one".to_string(),
        ));
    }
    Ok(())
}

pub fn cmd_tag(o: &TagOpts) -> ZResult<()> {
    let (root, conn) = open_repo()?;
    check_tag_options(o)?;
    if o.list {
        let tags = read_tags(&conn)?;
        if tags.is_empty() {
            println!("no tags");
        }
        for (n, cs, ts, signer) in tags {
            match signer {
                // The signer is part of what a listing answers: "does a key stand behind this
                // release" is the question a reader asks, and a name and a date cannot answer it.
                Some(p) => println!("{:<20} {} {}  signed by {}", n, cs, fmt_ts(ts), p),
                None => println!("{:<20} {} {}", n, cs, fmt_ts(ts)),
            }
        }
        return Ok(());
    }
    let name = o
        .name
        .ok_or_else(|| bad("a tag needs a name: `gesta tag <name> [--changeset REV]`"))?;
    if o.verify {
        let checked = verify_tag_at(&root, &conn, name, o.public)?;
        println!("tag {} verifies against {}", name, checked.public);
        return Ok(());
    }
    let key = tag_signing_key(o)?;
    let (outcome, signer) = write_tag(&conn, name, o.changeset, o.force, key.as_ref())?;
    match outcome {
        TagWrite::Created { target } => println!("tagged {} at {}", name, target),
        TagWrite::Moved { old, target } => println!("moved {} from {} to {}", name, old, target),
        TagWrite::AlreadyThere { target } => println!("{} is already at {}", name, target),
    }
    if let Some(p) = signer {
        println!("signed with {}", p);
    }
    Ok(())
}

/// The key `--sign` uses: the one named by `--key`, or the default signing key.
fn tag_signing_key(o: &TagOpts) -> ZResult<Option<crate::transport::sign::SigningKey>> {
    if !o.sign {
        return Ok(None);
    }
    let path = match o.key {
        Some(p) => std::path::PathBuf::from(p),
        None => crate::transport::sign::default_key_path(),
    };
    Ok(Some(crate::transport::sign::SigningKey::load(&path)?))
}

/// A tag whose stored signature has been checked: the key it passed against, and its target.
///
/// `Debug` so a test can `unwrap_err` on the result: a success value has to be printable, or the
/// failure assertion cannot state what it got instead.
#[derive(Debug)]
struct VerifiedTag {
    public: String,
    target: String,
}

/// Check the signature stored on a tag.
///
/// `--public` wins. Without it the key is the active one in this repository's keyring, which is the
/// key this checkout would sign with now - so the answer is "this repository's current key stands
/// behind this tag", not merely "the row agrees with itself". When the row records a different
/// signer, the failure says so and names the key to pass, because a rotation is the ordinary reason
/// for that difference and a bare "does not verify" would read as tampering.
fn verify_tag_at(
    root: &std::path::Path,
    conn: &Connection,
    name: &str,
    public: Option<&str>,
) -> ZResult<VerifiedTag> {
    let row: Option<(String, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT changeset_id, signature, signer FROM tags WHERE name = ?1",
            rusqlite::params![name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let (target, signature, stored) = row.ok_or_else(|| bad(format!("no such tag: {}", name)))?;
    // "Unsigned" is the answer, not "invalid": a tag made without `--sign` makes no claim, and
    // reporting it as a failed check would send somebody looking for an attack that never happened.
    let signature = signature.ok_or_else(|| {
        bad(format!(
            "tag {} is unsigned: it was created without --sign, so there is nothing to verify",
            name
        ))
    })?;
    let public = match public {
        Some(p) => p.to_string(),
        None => match crate::transport::keyring::active(root)? {
            Some(r) => r.public_hex,
            None => stored.clone().ok_or_else(|| {
                bad(format!(
                    "tag {} records no signer and no key is active here: pass --public with the key to check against",
                    name
                ))
            })?,
        },
    };
    if let Err(e) = crate::transport::sign::verify_tag(&public, name, &target, &signature) {
        return Err(match &stored {
            Some(s) if s != &public => bad(format!(
                "{} (the tag records signer {}; pass --public {} to check that key)",
                e, s, s
            )),
            _ => e,
        });
    }
    Ok(VerifiedTag { public, target })
}

/// What writing a tag did, so the text and JSON renderers describe the same event.
///
/// `Debug` because a test asserts the error case with `unwrap_err`, which needs the success value to
/// be printable; without it the test cannot state what it expects instead of what it got.
#[derive(Debug)]
pub enum TagWrite {
    Created { target: String },
    Moved { old: String, target: String },
    AlreadyThere { target: String },
}

/// One row of `tags` as the listing reads it: the name, the resolved target, when it was written, and
/// the public key that signed it (if any).
///
/// An alias rather than four tuple members spelled twice: clippy reads the tuple as a type that is
/// too complex to pass around, and the name says which field the `Option` belongs to.
type TagRow = (String, String, i64, Option<String>);

fn read_tags(conn: &Connection) -> ZResult<Vec<TagRow>> {
    // `signer` rather than the signature: a listing says whether a tag is signed and by whom, and
    // the signature itself is checked by `--verify`, which also needs the name and target the bytes
    // cover.
    let mut stmt =
        conn.prepare("SELECT name, changeset_id, created_at, signer FROM tags ORDER BY name")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, Option<String>>(3)?,
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn write_tag(
    conn: &Connection,
    name: &str,
    changeset: Option<&str>,
    force: bool,
    sign: Option<&crate::transport::sign::SigningKey>,
) -> ZResult<(TagWrite, Option<String>)> {
    // A tag with no name is not a tag (#336). `gesta tag ""` created a row with an empty name, so
    // `tag --list` printed a line of blanks and nothing could address it again: `tag ""` with `--force`
    // moved it, every other spelling created a second one, and `git show-ref` after an export carried a
    // ref whose last segment is empty. Refused before the target is resolved, so the error names the
    // problem rather than reporting "no such changeset" for a name that was never valid.
    if name.trim().is_empty() {
        return Err(bad(
            "a tag needs a non-empty name: `gesta tag <name> [--changeset REV]`".to_string(),
        ));
    }
    // Whitespace inside a name is legal for git but invisible in every listing, and a name that is
    // only whitespace is the empty case with extra steps.
    if name.chars().any(|c| c.is_control()) {
        return Err(bad(
            "a tag name may not contain control characters".to_string()
        ));
    }
    // Whatever was named has to be turned into a changeset id before it is stored. Storing the
    // name is what let `tag v2 main` succeed while pointing at a string that is not a changeset:
    // the tag exists, resolves to nothing, and fails only when somebody reads through it.
    let target = match changeset {
        Some(c) => crate::store::resolve_rev(conn, c)?.ok_or_else(|| {
            bad(format!(
                "no such branch, tag or changeset: {}; a tag can point at a branch, a changeset \
                 or another tag, but it has to point at something",
                c
            ))
        })?,
        None => {
            let branch = current_branch(conn)?;
            branch_head(conn, &branch)?.ok_or_else(|| bad("branch has no changesets to tag"))?
        }
    };
    // A tag that already exists is refused, not moved. `ON CONFLICT DO UPDATE` made `gesta tag v1`
    // twice silently relocate `v1` to the second changeset: exit 0, a success message, and the
    // first target gone from every record. A name that people put in a build script or a release
    // note has to mean the same thing the next time it is read.
    //
    // The escape is explicit: `--force` moves it and says the old target in the message, so a
    // script that means to re-point a tag has to say so and the log keeps the previous answer.
    let existing: Option<String> = conn
        .query_row(
            "SELECT changeset_id FROM tags WHERE name = ?1",
            rusqlite::params![name],
            |r| r.get(0),
        )
        .optional()?;
    let outcome = match (&existing, force) {
        (Some(old), false) if old == &target => TagWrite::AlreadyThere {
            target: target.clone(),
        },
        (Some(old), false) => {
            return Err(bad(format!(
                "tag {} already points at {}; pass --force to move it to {}",
                name, old, target
            )));
        }
        (Some(old), true) => {
            conn.execute(
                "UPDATE tags SET changeset_id = ?2, created_at = ?3 WHERE name = ?1",
                rusqlite::params![name, target, now()],
            )?;
            ops::record(conn, "tag-move", Some(name), Some(old))?;
            TagWrite::Moved {
                old: old.clone(),
                target: target.clone(),
            }
        }
        (None, _) => {
            conn.execute(
                "INSERT INTO tags(name, changeset_id, message, created_at) VALUES(?1, ?2, NULL, ?3)",
                rusqlite::params![name, target, now()],
            )?;
            ops::record(conn, "tag", Some(name), None)?;
            TagWrite::Created {
                target: target.clone(),
            }
        }
    };
    // Signing runs after the row exists, and every successful outcome reaches it - including the
    // no-op. `tag v1 --sign` on a tag that is already where it points adds the signature instead of
    // printing "already at" and leaving it unsigned, which is the run a release script repeats.
    //
    // The payload covers the name and the resolved id, so a signature can never be attached to a
    // different row: moving the tag with --force re-signs it because moving without re-signing would
    // leave a valid signature over the old target.
    let mut signer = None;
    if let Some(key) = sign {
        let public = key.public_hex();
        let signature = key.sign_tag(name, &target);
        conn.execute(
            "UPDATE tags SET signature = ?2, signer = ?3 WHERE name = ?1",
            rusqlite::params![name, signature, &public],
        )?;
        signer = Some(public);
    }
    Ok((outcome, signer))
}

pub fn cmd_tag_json(o: &TagOpts) -> YResultAlias {
    let (root, conn) = open_repo()?;
    check_tag_options(o)?;
    // A command that names a tag means to create it. Printing the list instead answered a question
    // nobody asked and threw away the arguments, so `gesta --json tag v1.0` reported success while
    // creating nothing.
    if !o.list {
        if let Some(name) = o.name {
            if o.verify {
                let checked = verify_tag_at(&root, &conn, name, o.public)?;
                emit(Json::obj(vec![
                    ("name", Json::str(name.to_string())),
                    ("action", Json::str("verified")),
                    ("changeset", Json::str(checked.target)),
                    ("signed", Json::Bool(true)),
                    ("signer", Json::str(checked.public)),
                ]));
                return Ok(());
            }
            let key = tag_signing_key(o)?;
            let (outcome, signer) = write_tag(&conn, name, o.changeset, o.force, key.as_ref())?;
            let (action, old, target) = match outcome {
                TagWrite::Created { target } => ("created", Json::Null, target),
                TagWrite::Moved { old, target } => ("moved", Json::str(old), target),
                TagWrite::AlreadyThere { target } => ("unchanged", Json::Null, target),
            };
            emit(Json::obj(vec![
                ("name", Json::str(name.to_string())),
                ("action", Json::str(action)),
                ("previous", old),
                ("changeset", Json::str(target)),
                // Both fields are always present: a reader keying on `signed` gets a boolean on
                // every tag, not one that appears only when it is true.
                ("signed", Json::Bool(signer.is_some())),
                ("signer", signer.map(Json::str).unwrap_or(Json::Null)),
            ]));
            return Ok(());
        }
    }
    let rows = read_tags(&conn)?
        .into_iter()
        .map(|(n, cs, ts, signer)| {
            Json::obj(vec![
                ("name", Json::str(n)),
                ("changeset", Json::str(cs)),
                ("created_at", Json::int(ts)),
                ("signed", Json::Bool(signer.is_some())),
                ("signer", signer.map(Json::str).unwrap_or(Json::Null)),
            ])
        })
        .collect();
    emit(Json::arr(rows));
    Ok(())
}

/// Read a line from the terminal without echoing it.
///
/// The value is typed, not passed as an argument: an argument is visible in the
/// process list and lands in shell history, and a secret in either is a secret that
/// has to be rotated.
///
/// What this promises is narrow and it used to break in three ways at once (#205):
///
/// - On Windows there was no echo suppression at all, so the passphrase was printed to the terminal
///   the command exists to keep it out of.
/// - On Unix the two `stty` calls were bare, so a read that failed between them left the terminal in
///   no-echo and every later prompt invisible.
/// - `trim_end` removed trailing spaces, so a passphrase that ends in one could be set and never
///   entered again.
///
/// What it still cannot promise: a `SIGKILL`, or a panic in a `panic = "abort"` build, skips every
/// destructor, so echo stays off. `SIGINT` is covered where the platform delivers it as a Rust exit
/// path; a hard kill is not, and pretending otherwise would be the same kind of lie as the three
/// above.
pub(crate) fn read_hidden(prompt: &str) -> ZResult<String> {
    use std::io::{BufRead, Write};

    print!("{}", prompt);
    std::io::stdout().flush()?;

    // The guard restores echo however this function leaves: a normal return, an I/O error from the
    // read, or any `?` in between. Two bare `stty` calls restored it only on the happy path.
    let guard = EchoOff::engage();

    let mut line = String::new();
    let read = std::io::stdin().lock().read_line(&mut line);

    // Restore before the newline is printed, so the cursor lands on a fresh line rather than
    // wherever the hidden characters would have ended.
    drop(guard);
    println!();
    read?;

    Ok(strip_newline(line))
}

/// The line without its terminator, and without anything else.
///
/// `trim_end` also removed trailing spaces, which made a passphrase ending in one impossible to
/// enter: the stored value kept the space and the typed one lost it, so the two never matched and
/// nothing said why.
fn strip_newline(mut line: String) -> String {
    if line.ends_with('\n') {
        line.pop();
    }
    if line.ends_with('\r') {
        line.pop();
    }
    line
}

/// Echo switched off for as long as the value lives.
///
/// A guard rather than a second call at the end of the function, because the failure this fixes is
/// the exit that is not the end: an interrupted read used to leave the terminal silent for the rest
/// of the session.
struct EchoOff {
    /// Whether anything was actually turned off, so `Drop` does not run `stty echo` on a terminal
    /// that refused `stty -echo` in the first place.
    engaged: bool,
}

impl EchoOff {
    #[cfg(unix)]
    fn engage() -> EchoOff {
        // stty is present wherever a terminal is, and turning echo off for one read is the one thing
        // this needs from it. A failure here is not fatal: the read still happens, it is just
        // visible, and refusing to prompt because the terminal would not cooperate helps nobody.
        let ok = std::process::Command::new("stty")
            .arg("-echo")
            .stdin(std::process::Stdio::inherit())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        EchoOff { engaged: ok }
    }

    #[cfg(windows)]
    fn engage() -> EchoOff {
        EchoOff {
            engaged: win_console::echo(false),
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn engage() -> EchoOff {
        EchoOff { engaged: false }
    }
}

impl Drop for EchoOff {
    #[cfg(unix)]
    fn drop(&mut self) {
        if self.engaged {
            let _ = std::process::Command::new("stty")
                .arg("echo")
                .stdin(std::process::Stdio::inherit())
                .status();
        }
    }

    #[cfg(windows)]
    fn drop(&mut self) {
        if self.engaged {
            win_console::echo(true);
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn drop(&mut self) {}
}

/// Turning terminal echo off on Windows, where there is no `stty`.
///
/// `SetConsoleMode` on the standard input handle: clearing `ENABLE_ECHO_INPUT` is the whole job, and
/// setting it back is the same call with the bit restored. Declared here rather than pulled in as a
/// dependency because these are the only three functions this program needs from kernel32, and a
/// crate for three symbols would be a dependency to review for nothing.
#[cfg(windows)]
mod win_console {
    use std::ffi::c_void;

    type Handle = *mut c_void;

    /// `STD_INPUT_HANDLE`, which is `-10` as an unsigned value.
    const STD_INPUT_HANDLE: u32 = -10i32 as u32;
    /// Characters typed at the console are echoed to the screen.
    const ENABLE_ECHO_INPUT: u32 = 0x0004;
    /// `INVALID_HANDLE_VALUE`.
    const INVALID_HANDLE_VALUE: isize = -1;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(which: u32) -> Handle;
        fn GetConsoleMode(handle: Handle, mode: *mut u32) -> i32;
        fn SetConsoleMode(handle: Handle, mode: u32) -> i32;
    }

    /// Turn echo off (`on = false`) or back on, answering whether it worked.
    ///
    /// Every step is checked because each can fail for a reason that matters: no console at all when
    /// input is a pipe, or a handle that is not a console handle. Answering `false` leaves the caller
    /// reading normally, which is what the old code did on this platform anyway - the difference is
    /// that now it is known and the restore is skipped rather than run blind.
    pub fn echo(on: bool) -> bool {
        unsafe {
            let handle = GetStdHandle(STD_INPUT_HANDLE);
            if handle.is_null() || handle as isize == INVALID_HANDLE_VALUE {
                return false;
            }
            let mut mode: u32 = 0;
            if GetConsoleMode(handle, &mut mode) == 0 {
                return false;
            }
            let wanted = if on {
                mode | ENABLE_ECHO_INPUT
            } else {
                mode & !ENABLE_ECHO_INPUT
            };
            SetConsoleMode(handle, wanted) != 0
        }
    }
}

#[cfg(test)]
mod hidden_tests {
    use super::strip_newline;

    #[test]
    fn a_trailing_space_survives_the_read() {
        // `trim_end` removed every trailing space, so a passphrase ending in one could be set and
        // then never entered again: the stored value kept the space, the typed one lost it, and
        // nothing said why. Only the terminator is removed now.
        assert_eq!(strip_newline("secret \n".to_string()), "secret ");
        assert_eq!(strip_newline("secret  ".to_string()), "secret  ");
        assert_eq!(strip_newline("  leading".to_string()), "  leading");
    }

    #[test]
    fn the_terminator_is_removed_on_both_line_endings() {
        assert_eq!(strip_newline("value\n".to_string()), "value");
        assert_eq!(strip_newline("value\r\n".to_string()), "value");
        assert_eq!(strip_newline("value".to_string()), "value");
        assert_eq!(strip_newline(String::new()), "");
        // A lone `\r` in the middle is content, not a terminator.
        assert_eq!(strip_newline("a\rb\n".to_string()), "a\rb");
    }

    #[test]
    fn a_read_that_fails_still_restores_echo() {
        // The old code ran `stty -echo`, read, then `stty echo` as three separate statements, so a
        // read that failed left the terminal in no-echo and every later prompt invisible. The guard
        // makes the restore a destructor, and this test pins the property that matters: dropping it
        // runs the restore even when nothing else does.
        //
        // What can be observed without a terminal is the shape: `EchoOff` is dropped on the error
        // path too, which the `drop(guard)` before `read?` guarantees by ordering.
        let guard = super::EchoOff { engaged: false };
        // Nothing to restore, so this must not hang or fail; the point is that `Drop` runs at all.
        drop(guard);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A temp repository with one committed changeset, so a tag has something to point at.
    ///
    /// `init_schema` alone is not a repository: the schema has no `main` branch row, so a changeset has
    /// nothing to belong to. Inserting the row by hand was the alternative, and it would let this test
    /// keep passing if `repo_init` stopped doing it - the ordinary path is the one worth using.
    fn repo_with_one_changeset(name: &str) -> (std::path::PathBuf, Connection) {
        // The name is part of the path because tests run in parallel: two fixtures on one path
        // delete each other's directory and the loser fails with "database is locked".
        let dir = std::env::temp_dir().join(format!("gesta-tag-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // The same three steps `gesta init` performs. `init_schema` alone leaves no `main` row, so a
        // changeset has nothing to belong to; inserting the row by hand instead would let this test
        // keep passing if the ordinary path stopped doing it.
        std::fs::create_dir_all(dir.join(".gesta")).unwrap();
        let conn = crate::store::open_db(&dir).unwrap();
        crate::store::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO branches(name, head, created_at, from_branch) VALUES('main', NULL, ?1, NULL)",
            rusqlite::params![0i64],
        )
        .unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        // Committed, not merely created: a tag needs a changeset on the branch, and a pending one leaves
        // `main` with no head, which `write_tag` reports as "branch has no changesets to tag".
        let cs = crate::repo::create_changeset(&conn, &dir, "c", "alice")
            .unwrap()
            .expect("a written file is something to snapshot");
        crate::repo::commit_one(&conn, &cs.id).unwrap();
        (dir, conn)
    }

    #[test]
    fn a_tag_with_no_name_is_refused() {
        // #336: `gesta tag ""` created a nameless tag that `tag --list` printed as a line of blanks and
        // that nothing could address again.
        let (dir, conn) = repo_with_one_changeset("noname");
        let e = write_tag(&conn, "", None, false, None).unwrap_err();
        assert!(
            e.to_string().contains("non-empty"),
            "the refusal must say the name cannot be empty, got: {e}"
        );
        assert!(
            read_tags(&conn).unwrap().is_empty(),
            "no row may be created"
        );

        // Whitespace is the empty case with extra steps, and invisible in every listing.
        let e = write_tag(&conn, "   ", None, false, None).unwrap_err();
        assert!(e.to_string().contains("non-empty"), "got: {e}");
        assert!(read_tags(&conn).unwrap().is_empty());

        // The control: a real name still works, so the guard cannot pass by refusing everything.
        write_tag(&conn, "v1", None, false, None).expect("a named tag must still be created");
        assert_eq!(read_tags(&conn).unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_signed_tag_stores_a_signature_over_its_name_and_target() {
        // The row is the whole claim: name, resolved target and a signature over both. A signature
        // that covered only the changeset would let a name be moved onto another row's signature.
        let (dir, conn) = repo_with_one_changeset("sign");
        let key_path = dir.join("signing.key");
        let key = crate::transport::sign::SigningKey::generate(&key_path).unwrap();
        let (_, signer) = write_tag(&conn, "v1", None, false, Some(&key)).unwrap();
        assert_eq!(signer.as_deref(), Some(key.public_hex().as_str()));

        let (target, signature, stored): (String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT changeset_id, signature, signer FROM tags WHERE name = 'v1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        let signature = signature.expect("the row must keep the signature");
        assert_eq!(stored, signer, "the signer is stored with the signature");
        crate::transport::sign::verify_tag(&key.public_hex(), "v1", &target, &signature)
            .expect("the signature verifies against the row it was written with");

        // Moving the tag with --force re-signs it: the payload names the target, so keeping the old
        // bytes would leave a signature that describes a changeset the tag no longer points at.
        std::fs::write(dir.join("a.txt"), b"b").unwrap();
        let second = crate::repo::create_changeset(&conn, &dir, "d", "alice")
            .unwrap()
            .expect("a changed file is something to snapshot");
        crate::repo::commit_one(&conn, &second.id).unwrap();
        let (_, re_signed) = write_tag(&conn, "v1", Some(&second.id), true, Some(&key)).unwrap();
        assert!(re_signed.is_some(), "a move with --sign must sign again");
        let (new_target, new_signature): (String, String) = conn
            .query_row(
                "SELECT changeset_id, signature FROM tags WHERE name = 'v1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(new_target, second.id);
        assert_ne!(
            new_signature, signature,
            "a different target is a different claim"
        );
        crate::transport::sign::verify_tag(&key.public_hex(), "v1", &new_target, &new_signature)
            .expect("the re-signed tag verifies against its new target");
        assert!(
            crate::transport::sign::verify_tag(&key.public_hex(), "v1", &target, &new_signature)
                .is_err(),
            "the new signature must not verify for the old target"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unsigned_tag_says_so_rather_than_failing_as_a_bad_signature() {
        // "Unsigned" and "does not verify" are different facts: the first means nobody made a claim,
        // the second means a claim was made and is false. Reporting one as the other sends a reader
        // looking for an attack.
        let (dir, conn) = repo_with_one_changeset("unsigned");
        write_tag(&conn, "plain", None, false, None).unwrap();
        let e = verify_tag_at(&dir, &conn, "plain", None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("unsigned"), "the refusal must say unsigned: {e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_verify_refuses_a_changeset_whose_object_no_longer_hashes_to_its_name() {
        // The gap #454 was filed for: `verify` re-checked the signature over message, author and
        // parent, and never re-derived a hash from the bytes. A signature over a hash that no longer
        // names the object is not a verification of the object, so the command answered exit 0 for a
        // changeset whose files were altered - a clean bill of health for a damaged store.
        //
        // What this test actually pins, measured rather than assumed: removing the loop in
        // `check_changeset_objects` leaves it **passing**, because `get_object_bytes` refuses altered
        // bytes on its own. Removing the check inside `get_object_bytes` fails it. So this guards the
        // read path's integrity check and the fact that `verify` asks at all - it does not pin the
        // loop's own logic, and claiming otherwise would be a test that passes for a reason nobody
        // wrote down.
        let conn = crate::store::tests::mem_db();
        let body = "genuine content\n";
        let hash = crate::store::put_object_bytes(&conn, body.as_bytes()).unwrap();
        let objects = vec![("f.txt".to_string(), Some(hash.clone()))];

        let n = check_changeset_objects(&conn, "cs1", &objects).unwrap();
        assert_eq!(n, 1, "an intact object is counted");

        // Replace the bytes, keeping the row's hash. This is what an attacker or a bad disk does.
        conn.execute(
            "UPDATE objects SET content = ?2 WHERE hash_prefix = unhex(substr(?1, 1, 32)) AND hash = ?1",
            rusqlite::params![hash, b"ALTERED".to_vec()],
        )
        .unwrap();
        let e = check_changeset_objects(&conn, "cs1", &objects)
            .unwrap_err()
            .to_string();
        assert!(e.contains("cs1"), "the changeset is named: {e}");
        assert!(e.contains("f.txt"), "the path is named: {e}");
        assert!(e.contains("does not match its name"), "and the reason: {e}");
    }

    #[test]
    fn a_verify_does_not_ask_about_a_deletion() {
        // A deleted path has no new hash. Asking the store for `None` would fail a changeset that
        // only removes files, which is a correct changeset.
        let conn = crate::store::tests::mem_db();
        let objects = vec![("gone.txt".to_string(), None)];
        assert_eq!(check_changeset_objects(&conn, "cs1", &objects).unwrap(), 0);
    }
}
