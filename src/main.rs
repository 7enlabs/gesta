//! gesta: source control for AI agents.
//!
//! Server-side changesets, content-addressed compressed objects, derived blame
//! and history, three-way merge, remote sync, and an operation log for undo.

// `unwrap` in shipped code is a panic waiting for a caller, and a panic in a version control client
// leaves a store half-written. Measured with `cargo clippy --release --bins -- -W clippy::unwrap_used`
// on this tree: 0 sites. The same lint reports 3,179 inside `#[cfg(test)]`, which is correct there - a
// test that cannot panic cannot fail.
//
// Cargo cannot scope this to "the binary but not its tests": `[lints.clippy] unwrap_used = "deny"` in
// Cargo.toml, a crate-level `#![deny(...)]` here, and `#![cfg_attr(not(test), deny(...))]` all fail
// on the test module under `--all-targets`, because cargo compiles the `bin` and the `bin test` target
// with the same crate-level attributes. Measured: 3180 errors, every one inside `#[cfg(test)]`.
//
// So the rule is enforced where it can be, and the enforcement is a command rather than an attribute:
// `cargo clippy --release --bins -- -D warnings -W clippy::unwrap_used` answers 0 on this tree, and
// `bench/gate.py no-panic` runs exactly that. Nothing is left in Cargo.toml, because a repo-wide `warn`
// there becomes an error under `-D warnings` and lands right back on the test module.

mod cli;
mod repo;
mod store;
mod support;
mod transport;

use clap::Parser;
use cli::args::*;
// The subcommand enums are named as `crate::XxxCmd` by the handler modules, because that is where
// they lived when the interface was declared in this file. Re-exporting them keeps every call site
// unchanged now that the declarations moved to `cli::args` (#379) - a split should move code, not
// rename a path twenty files away.
pub use cli::args::{
    BisectCmd, HookCmd, NotesCmd, SecretCmd, StashCmd, SubCmd, SubmoduleCmd, WorktreeCmd,
};
use cli::cli_remote;
use std::error::Error;
use std::path::PathBuf;
use support::clock;
use support::error;

use store::{init_schema, migrate, open_db};

/// Directory that holds the repository. Named after the tool, and the old name is
/// still recognised so repositories created before the rename keep working.
pub const ZF_DIR: &str = ".gesta";
/// The directory this project used before it was renamed. Reading it is
/// supported; nothing ever writes to it.
pub const LEGACY_DIR: &str = ".zenforge";

/// The repository directory in `root`, whatever name it was created under.
///
/// Every path built against `ZF_DIR` would look in `.gesta/` and miss a
/// repository made before the rename, so callers ask here instead. When neither
/// exists the new name is returned, which is what `init` then creates.
/// The database file for the repository in `root`, under whichever name the
/// repository was created with.
///
/// The directory name and the file name changed together, so a repository made
/// before the rename has `.zenforge/zenforge.db`. Looking only for `.gesta` and
/// `gesta.db` finds nothing inside an existing repository, and the schema init
/// then creates an empty database next to the real one, which looks like every
/// file went missing.
pub fn repo_db(root: &std::path::Path) -> PathBuf {
    let new = store_dir(root).join(ZF_DB);
    let legacy = root.join(LEGACY_DIR).join(LEGACY_DB);

    // Size, not existence. An empty file of the new name is what a failed or
    // interrupted start leaves behind, and preferring it over the real database
    // next to it makes every repository look empty.
    let size = |p: &std::path::Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    if size(&new) > 0 {
        return new;
    }
    if size(&legacy) > 0 {
        return legacy;
    }
    new
}

pub fn repo_dir(root: &std::path::Path) -> PathBuf {
    let new = root.join(ZF_DIR);
    if new.is_dir() {
        return new;
    }
    let old = root.join(LEGACY_DIR);
    if old.is_dir() {
        return old;
    }
    new
}
pub const ZF_DB: &str = "gesta.db";
/// Database file name used before the rename, inside `LEGACY_DIR`.
pub const LEGACY_DB: &str = "zenforge.db";

pub type ZResult<T> = std::result::Result<T, Box<dyn Error>>;

/// A failure caused by what the caller asked for, not by the store.
///
/// It carried no `Code` at all: `msg.into().into()` produced a bare `String` inside
/// `Box<dyn Error>`, so `code_of` answered `Other` for all 494 uses and every one of them reached an
/// HTTP caller as **500 Internal Server Error**:
///
///     POST /v1/changeset {"branch":"main","files":[...]}  ->  500 "nothing changed: every file
///                                                             matches the branch head"
///
/// That sentence is the caller's request being a no-op, not the server failing. `Code::Usage` is what
/// it always meant: the command was understood and the arguments are wrong. The message is unchanged,
/// so nothing a person reads on a terminal moves.
pub fn bad(msg: impl Into<String>) -> Box<dyn Error> {
    Box::new(error::Error::new(error::Code::Usage, msg))
}

pub fn now() -> i64 {
    clock::unix_now()
}

fn fmt_ts(ts: i64) -> String {
    clock::format_minute(ts)
}

pub fn fmt_ts_short(ts: i64) -> String {
    clock::format_short(ts)
}

pub fn normalise(file: &str) -> String {
    // The separator is a platform fact. On Windows a user types `src\\main.rs` and means the
    // directory separator. On Unix a backslash is an ordinary character in a file name, so
    // rewriting it turns `back\\slash.txt` into a different file that may not exist, and a read
    // that worked before the path fix stopped working after it.
    if cfg!(windows) {
        file.replace('\\', "/")
    } else {
        file.to_string()
    }
}

pub fn repo_root() -> ZResult<PathBuf> {
    let cur = std::env::current_dir()?;
    let mut probe = cur.clone();
    loop {
        // A repository made before the rename has the old directory name. Reading
        // it keeps every existing repository usable; `gesta init` and every write
        // path use the new name, so nothing new lands in the old directory.
        if probe.join(ZF_DIR).is_dir() || probe.join(LEGACY_DIR).is_dir() {
            // The root of the working tree, not the directory the process started in: run from a
            // subdirectory and the files still belong at the top. Where the STORE is, is a separate
            // question that `store_dir` answers.
            return Ok(probe);
        }
        // A linked worktree marks itself with a `.gesta` FILE naming the main store, the way git uses
        // a `.git` file. That is what makes a second tree cost a pointer instead of a copy of every
        // object.
        if probe.join(ZF_DIR).is_file() {
            let text = std::fs::read_to_string(probe.join(ZF_DIR)).map_err(|e| {
                Box::new(error::Error::new(
                    error::Code::NotARepo,
                    format!("cannot read {}: {e}", probe.join(ZF_DIR).display()),
                ))
            })?;
            if text.trim().is_empty() {
                return Err(Box::new(error::Error::new(
                    error::Code::NotARepo,
                    format!(
                        "{} is empty, so this worktree does not name a repository",
                        probe.join(ZF_DIR).display()
                    ),
                )));
            }
            return Ok(probe);
        }
        if !probe.pop() {
            return Err(Box::new(error::Error::new(
                error::Code::NotARepo,
                format!(
                    "not a repository: {} and no directory above it holds one (run `gesta init` here)",
                    cur.display()
                ),
            )));
        }
    }
}

/// The store a working tree belongs to.
///
/// For an ordinary repository this is `<root>/.gesta`. For a linked worktree it is the path written in
/// the `.gesta` file, which points at the main tree's store: one database, two working trees, so a
/// commit made in either is immediately visible in the other.
pub fn store_dir(root: &std::path::Path) -> PathBuf {
    let marker = root.join(ZF_DIR);
    if marker.is_file() {
        if let Ok(text) = std::fs::read_to_string(&marker) {
            let target = text.trim();
            if !target.is_empty() {
                let p = std::path::PathBuf::from(target);
                return if p.is_absolute() { p } else { root.join(p) };
            }
        }
    }
    repo_dir(root)
}

/// Open the repository at the current directory, running any pending migration.
fn open_repo() -> ZResult<(PathBuf, rusqlite::Connection)> {
    let root = repo_root()?;
    let conn = open_db(&root)?;
    let migrated = migrate(&conn)?;
    if migrated {
        init_schema(&conn)?;
    }
    // A linked worktree holds its own branch. Read it once, here, so every command in this process
    // that asks "which branch am I on" gets this tree's answer rather than the main tree's.
    if root.join(crate::repo::worktree::ZF_BRANCH).is_file() {
        let branch = crate::repo::worktree::branch_of(&root, &conn)?;
        crate::store::set_worktree_branch(&branch);
    }
    Ok((root, conn))
}

// CLI.

/// Exit quietly when the reader closed the pipe.
///
/// `println!` panics on a broken pipe, so `gesta status | head -1` printed a
/// panic message and a backtrace from inside the standard library. Every tool
/// that writes to stdout is piped into something eventually, and git exits
/// silently in the same situation, so a closed pipe is normal use rather than an
/// error worth a stack trace.
///
/// Only a broken pipe is swallowed. Any other panic keeps the default message,
/// because hiding a real bug would be worse than the noise.
/// Escape a message for the one-line JSON error, so a quote or a newline in a path does not
/// produce a broken object.
fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn quiet_broken_pipe() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info.payload();
        let text = payload
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        if text.contains("Broken pipe") {
            std::process::exit(0);
        }
        default(info);
    }));
}

/// Whether `--json` was asked for and no document was printed.
///
/// The condition for the refusal at the end of `run` (#326). Its own function so the rule can be
/// stated in a test without driving a command: the state that decides is two flags, and that is a
/// value.
/// Commands that change something and have no JSON form, so `--json` must be refused before they run.
///
/// A command that cannot answer in JSON is not a reason to do the work first and complain after: the
/// caller asked for a document and got an exit code, while the branch had already moved.
fn cmd_has_json_form(cmd: &Cmd) -> bool {
    !matches!(
        cmd,
        Cmd::Init { .. }
            | Cmd::Anonymise { .. }
            | Cmd::Checkout { .. }
            | Cmd::Undo
            | Cmd::Redo
            | Cmd::Gc
            | Cmd::Fsck { .. }
            | Cmd::Archive { .. }
            | Cmd::Stats
    )
}

fn json_asked_and_unanswered() -> bool {
    cli::JSON_REQUESTED.load(std::sync::atomic::Ordering::Relaxed)
        && !cli::JSON_PRINTED.load(std::sync::atomic::Ordering::Relaxed)
}

fn main() {
    quiet_broken_pipe();
    if let Err(e) = run() {
        // The code decides the exit status, so a caller can tell "nothing there" from "the store
        // is damaged" without reading English. The message still goes to a person unchanged.
        let code = error::code_of(e.as_ref());
        // With --json the failure goes to stdout as one object, so a caller that asked for JSON
        // does not have to parse English out of stderr. Without it the sentence is unchanged.
        // Only when nothing was printed yet. `merge --json` prints the conflicted files and then
        // returns an error to keep the exit code non-zero; a second object after that document
        // makes the output unparseable, which is worse than having no error object at all.
        if cli::JSON_REQUESTED.load(std::sync::atomic::Ordering::Relaxed)
            && !cli::JSON_PRINTED.load(std::sync::atomic::Ordering::Relaxed)
        {
            if let Some(ours) = e.downcast_ref::<error::Error>() {
                println!("{}", ours.json());
            } else {
                println!(
                    "{{\"schema\":\"{}\",\"error\":{{\"code\":\"{}\",\"message\":\"{}\",\"advice\":\"{}\"}}}}",
                    cli::SCHEMA_VERSION,
                    code.name(),
                    escape_json(&e.to_string()),
                    escape_json(code.advice())
                );
            }
        }
        eprintln!("gesta: {}", e);
        std::process::exit(match code {
            error::Code::NotFound | error::Code::PathNotFound => 3,
            error::Code::Usage => 2,
            error::Code::Auth => 4,
            error::Code::DirtyWorktree | error::Code::Unmerged => 5,
            _ => 1,
        });
    }
}

/// One example of a command with its arguments filled in, for the commands an agent is most likely
/// to call with one missing.
///
/// A table rather than deriving the name from the usage line: `gesta changeset create <MESSAGE>`
/// would become `gesta changeset create MESSAGE`, which looks like a real command and fails if
/// pasted. An example has to be a value someone could actually use.
///
/// Returning None is not a failure: clap's own message already prints the usage line, so a command
/// absent from this table is no worse off than before.
/// What to say when a git verb that this tool spells differently is typed.
///
/// Only for verbs whose absence is a naming choice rather than a missing feature, and each line names
/// the command that does the work. A verb with no equivalent gets no entry: inventing one would be
/// the wrong suggestion this table exists to replace.
///
/// Not aliases. An alias would let an agent believe it is using git and hide the difference; a
/// sentence says what happened and what to type. Whether the seven are worth implementing is a
/// design decision, and the harness can measure it - it cannot measure a sentence that was never
/// written.
fn git_equivalent(argv: &[String]) -> Option<(String, &'static str)> {
    let typed = argv.get(1)?;
    let hint = match typed.as_str() {
        "add" => "Write the file, then `gesta changeset create <message>` records it.",
        "commit" => "`gesta changeset commit <id>` turns a changeset into history.",
        "push" => "`gesta forge push <url> <branch>` pushes to a git server.",
        "pull" => "`gesta forge pull <url> <branch>` fetches from a git server.",
        "clone" => "`gesta remote clone <url>` for a gesta remote, `gesta git import <path>` for a git one.",
        "merge" => "`gesta land <branch>` merges a branch into this one.",
        "reset" => "`gesta restore <path>` puts tracked files back, `gesta changeset discard` drops a pending one.",
        _ => return None,
    };
    Some((typed.clone(), hint))
}

fn example_for(argv: &[String]) -> Option<&'static str> {
    let words: Vec<&str> = argv
        .iter()
        .skip(1)
        .filter(|a| !a.starts_with('-'))
        .map(|a| a.as_str())
        .collect();
    let key = words.join(" ");
    // Longest match first, so `changeset create` wins over `changeset`.
    let table: &[(&str, &str)] = &[
        (
            "changeset create",
            "gesta changeset create \"what changed, in one line\"",
        ),
        ("changeset apply", "gesta changeset apply cs1234"),
        ("changeset diff", "gesta changeset diff cs1234"),
        ("changeset sign", "gesta changeset sign cs1234"),
        (
            "changeset approve",
            "gesta changeset approve cs1234 --by alice",
        ),
        ("changeset approvals", "gesta changeset approvals cs1234"),
        ("changeset find", "gesta changeset find --commit 3f2a1c9"),
        ("branch create", "gesta branch create feature"),
        ("branch switch", "gesta branch switch feature"),
        ("branch delete", "gesta branch delete feature"),
        ("branch info", "gesta branch info main"),
        ("branch merge", "gesta branch merge feature --target main"),
        ("branch protect", "gesta branch protect main"),
        ("branch conflicts", "gesta branch conflicts feature"),
        (
            "remote add",
            "gesta remote add origin https://example.com/repo.git",
        ),
        (
            "remote clone",
            "gesta remote clone https://example.com/repo.git",
        ),
        (
            "forge push",
            "gesta forge push https://github.com/owner/repo main",
        ),
        ("forge pull", "gesta forge pull http://127.0.0.1:8787 main"),
        ("secret set", "gesta secret set s3.access_key"),
        ("secret remove", "gesta secret remove s3.access_key"),
        ("sub add", "gesta sub add vendor/lib"),
        ("sub pin", "gesta sub pin vendor/lib"),
        ("sub remove", "gesta sub remove vendor/lib"),
        ("hook install", "gesta hook install pre-commit"),
        ("hook remove", "gesta hook remove pre-commit"),
        ("ignore add", "gesta ignore add target/"),
        ("ignore remove", "gesta ignore remove target/"),
        ("ignore attr", "gesta ignore attr src/main.rs"),
        ("ignore why", "gesta ignore why target/debug/app"),
        (
            "submodule add",
            "gesta submodule add vendor/lib https://example.com/lib.git",
        ),
        ("notes add", "gesta notes add cs1234 --message \"why\""),
        ("notes show", "gesta notes show cs1234"),
        ("notes remove", "gesta notes remove cs1234"),
        ("worktree add", "gesta worktree add ../other feature"),
        ("worktree remove", "gesta worktree remove ../other"),
        ("blame", "gesta blame src/main.rs"),
        ("history", "gesta history src/main.rs"),
        ("show", "gesta show main:src/main.rs"),
        ("grep", "gesta grep TODO --path src"),
        ("backup", "gesta backup repo.gesta"),
        ("verify-backup", "gesta verify-backup repo.gesta"),
        ("restore-repo", "gesta restore-repo repo.gesta"),
        ("cherry-pick", "gesta cherry-pick cs1234"),
        ("revert", "gesta revert cs1234"),
        ("land", "gesta land feature --onto main"),
        ("landed", "gesta landed cs1234"),
        ("tag", "gesta tag v1.0.0"),
        (
            "git export",
            "gesta git export https://example.com/upstream.git",
        ),
        (
            "git push",
            "gesta git push https://example.com/upstream.git",
        ),
        (
            "git pull",
            "gesta git pull https://example.com/upstream.git",
        ),
        (
            "backup-remote pull",
            "gesta backup-remote pull s3://bucket/key",
        ),
        ("bisect start", "gesta bisect start cs1234 cs5678"),
        ("bisect run", "gesta bisect run -- cargo test"),
    ];
    // The longest key that the argv starts with, so a subcommand beats its parent.
    table
        .iter()
        .filter(|(k, _)| key == *k || key.starts_with(&format!("{} ", k)))
        .max_by_key(|(k, _)| k.len())
        .map(|(_, v)| *v)
}

fn run() -> ZResult<()> {
    // `try_parse` rather than `parse`, so the missing-argument message can carry one line the
    // parser does not write: what the command is for and an example of it filled in. clap already
    // prints `Usage: gesta changeset create <MESSAGE>`, which names the shape to a reader who knows
    // how to read a usage line and says nothing to a reader who does not.
    //
    // Handled here rather than by declaring 37 arguments optional across nine files: every field
    // that came up would have changed a function signature, and the whole point of the message is
    // one sentence in one place. The commands whose argument can be inferred (the only pending
    // changeset, the current branch) keep their hand-written refusals, because those do more than
    // explain: they resolve.
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            let text = e.to_string();
            if text.contains("required arguments were not provided") {
                if let Some(hint) = example_for(&std::env::args().collect::<Vec<_>>()) {
                    eprint!("{}", text);
                    eprintln!("\n{}", hint);
                    std::process::exit(2);
                }
            }
            // A model that has used git types `gesta add` and `gesta commit`, and clap answers with
            // a Levenshtein suggestion - `gesta add` came back as "did you mean: land", which is the
            // nearest word and the wrong one. A wrong suggestion is worse than none: it sends the
            // reader to a command that does something else.
            //
            // Measured: driving the harness tasks with a model, `gate add`/`gesta commit` were the
            // first commands it tried on every task that failed, and seven of the fifteen most
            // familiar git verbs do not exist here.
            if text.contains("unrecognized subcommand") {
                if let Some((typed, hint)) = git_equivalent(&std::env::args().collect::<Vec<_>>()) {
                    eprint!("{}", text);
                    eprintln!("\ngesta has no `{}`. {}", typed, hint);
                    std::process::exit(2);
                }
            }
            // Every other parse outcome, including --help and --version, is clap's to print and clap
            // prints it: `e.exit()` writes to the right stream and uses the right status.
            e.exit()
        }
    };
    let json = cli.json;
    cli::JSON_REQUESTED.store(json, std::sync::atomic::Ordering::Relaxed);
    // A command with a side effect must refuse `--json` BEFORE it runs, not after.
    //
    // The check after the match is the right safety net for a command somebody adds later, but it is
    // the wrong first line of defence for a command that already did something. Measured on
    // `undo --json`: the undo ran (reset a branch, wrote one file) and only then printed "this command
    // has no JSON form" and exited 2 - so the caller learned nothing about what had happened to the
    // repository, from a command that reported failure.
    //
    // These eleven have a side effect or a long run, and none of them has a JSON form today. The list
    // is checked against the binary by `bench/json_surface.py`, so adding a JSON form to one of them
    // without removing it here fails a gate step rather than silently rejecting a working flag.
    if json && !cmd_has_json_form(&cli.cmd) {
        return Err(Box::new(error::Error::new(
            error::Code::Usage,
            "this command has no JSON form; drop --json, or run `gesta --help` to see the commands \
             that do. Nothing was done.",
        )));
    }

    match cli.cmd {
        Cmd::Status if json => cli::cmd_status_json(),
        Cmd::Clean {
            ignored,
            force,
            path,
        } if json => cli::cmd_clean_json(ignored, force, path.as_deref()),
        Cmd::Log {
            limit,
            envelope,
            author,
            grep,
            ..
        } if json => cli::cmd_log_json(limit, envelope, author.as_deref(), grep.as_deref()),
        Cmd::Blame { file, ignore_rev } if json => {
            let file = file
                .ok_or_else(|| bad("blame needs a file: `gesta blame src/main.rs`".to_string()))?;
            cli::cmd_blame_json(&file, &ignore_rev)
        }
        Cmd::History { file } if json => {
            let file = file.ok_or_else(|| {
                bad("history needs a file: `gesta history src/main.rs`".to_string())
            })?;
            cli::cmd_history_json(&file)
        }
        Cmd::Diff {
            changeset,
            from,
            to,
            name_only,
        } if json => {
            if from.is_some() || to.is_some() {
                cli::cmd_diff_range_json(from.as_deref(), to.as_deref(), name_only)
            } else {
                cli::cmd_diff_json(changeset.as_deref(), name_only)
            }
        }
        Cmd::Tag {
            name,
            changeset,
            list,
            force,
        } if json => cli::cmd_tag_json(name.as_deref(), changeset.as_deref(), list, force),
        Cmd::Ops { limit } if json => cli::cmd_ops_json(limit),
        Cmd::NameRev { rev } if json => cli::cmd_name_rev_json(rev.as_deref()),
        Cmd::Shortlog { grep, range } if json => {
            cli::cmd_shortlog_json(grep.as_deref(), range.as_deref())
        }
        Cmd::Reflog { limit, ref_name } if json => cli::cmd_reflog_json(limit, ref_name.as_deref()),
        // The specific arms come before the general one: a catch-all
        // `Cmd::Branch { sub } if json` would swallow them, and a match arm
        // that never runs is worse than a compile error.
        Cmd::Branch {
            sub: BranchCmd::Conflicts { source, target },
        } => cli::cmd_merge_preview(&source, &target),
        Cmd::Branch {
            sub:
                BranchCmd::Merge {
                    source,
                    target,
                    author,
                    strategy,
                },
        } if json => {
            let source = source.ok_or_else(|| {
                bad("branch merge needs the branch to merge: `gesta branch merge feature --target main`"
                    .to_string())
            })?;
            let strategy = repo::merge_apply::Strategy::from_flag(strategy.as_deref())?;
            cli::cmd_branch_merge_json(&source, &target, &author, strategy)
        }
        Cmd::Switch { name } if json => cli::cmd_branch_json(crate::BranchCmd::Switch { name }),
        Cmd::Branch { sub } if json => cli::cmd_branch_json(sub),
        Cmd::Changeset { sub } if json => cli::cmd_changeset_json(sub),
        Cmd::Notes { sub } => cli::cmd_notes(sub),
        Cmd::Worktree { sub } => cli::cmd_worktree(sub),
        Cmd::Sparse { sub } => cli::cmd_sparse(sub),
        Cmd::Rebase {
            onto,
            branch,
            author,
            continue_,
            abort,
        } => cli::cmd_rebase(
            onto.as_deref(),
            branch.as_deref(),
            &author,
            continue_,
            abort,
        ),
        Cmd::CherryPick {
            source,
            onto,
            author,
        } => {
            let source = source.ok_or_else(|| {
                bad(
                    "cherry-pick needs the changeset to apply: `gesta cherry-pick cs1234`"
                        .to_string(),
                )
            })?;
            cli::cmd_cherry_pick(&source, onto.as_deref(), &author)
        }
        Cmd::Bisect { sub } => cli::cmd_bisect(sub),
        Cmd::Sub { sub } => cli::cmd_sub(sub, json),
        Cmd::Submodule { sub } => cli::cmd_submodule(sub, json),
        Cmd::Stash { sub } => cli::cmd_stash(sub, json),
        Cmd::Hook { sub } => cli::cmd_hook(sub, json),
        Cmd::Init { bare } => cli::cmd_init(bare),
        Cmd::Anonymise {
            authors,
            to,
            branch,
            dry_run,
        } => cli::cmd_anonymise(&authors, &to, &branch, dry_run),
        Cmd::Status => cli::cmd_status(),
        Cmd::Diff {
            changeset,
            from,
            to,
            name_only,
        } => {
            if from.is_some() || to.is_some() {
                cli::cmd_diff_range(from.as_deref(), to.as_deref(), name_only)
            } else {
                cli::cmd_diff(changeset.as_deref(), name_only)
            }
        }
        Cmd::Log {
            limit,
            oneline,
            author,
            grep,
            ..
        } => cli::cmd_log(limit, oneline, author.as_deref(), grep.as_deref()),
        Cmd::Changeset { sub } => match sub {
            ChangesetCmd::Sign { id, key } => cli::cmd_sign(&id, key.as_deref()),
            ChangesetCmd::Approve { id, by } => cli::cmd_approve(&id, &by),
            ChangesetCmd::Approvals { id } => cli::cmd_approvals(&id),
            ChangesetCmd::Find { commit } => cli::cmd_changeset_for_commit(&commit),
            ChangesetCmd::Create {
                message,
                author,
                paths,
                session,
                intent,
                commit,
            } => {
                let session = session.or_else(|| std::env::var("GESTA_SESSION").ok());
                let made = cli::cmd_changeset_create_paths(
                    &message,
                    &author,
                    session.as_deref(),
                    intent.as_deref(),
                    &paths,
                    commit,
                );
                match made {
                    Ok(id) if commit => cli::cmd_changeset_commit(Some(&id)),
                    other => other.map(|_| ()),
                }
            }
            ChangesetCmd::Commit { id } => cli::cmd_changeset_commit(id.as_deref()),
            ChangesetCmd::Apply { id } => cli::cmd_changeset_apply(&id),
            ChangesetCmd::CommitAll => cli::cmd_changeset_commit_all(),
            ChangesetCmd::Diff { id } if json => cli::cmd_changeset_diff_json(&id),
            ChangesetCmd::Diff { id } => cli::cmd_changeset_diff(&id),
            ChangesetCmd::List => cli::cmd_changeset_list(),
        },
        Cmd::Blame { file, ignore_rev } => {
            let file = file
                .ok_or_else(|| bad("blame needs a file: `gesta blame src/main.rs`".to_string()))?;
            cli::cmd_blame(&file, &ignore_rev)
        }
        Cmd::History { file } => {
            let file = file.ok_or_else(|| {
                bad("history needs a file: `gesta history src/main.rs`".to_string())
            })?;
            cli::cmd_history(&file)
        }
        Cmd::Show {
            spec,
            json: show_json,
        } => {
            let spec = spec.ok_or_else(|| {
                bad("show needs a path, or `rev:path`: `gesta show main:src/main.rs`".to_string())
            })?;
            // `|| json`: the global flag means the same thing as the subcommand's own one, and it was
            // ignored here. A script that sets `--json` before the subcommand got text from `show` and
            // JSON from `status`, which is the kind of inconsistency a caller only finds in production.
            cli::cmd_show(&spec, show_json || json)
        }
        Cmd::Ls { rev, path, long: _ } if json => cli::cmd_ls_json(rev.as_deref(), path.as_deref()),
        Cmd::Ls { rev, path, long } => cli::cmd_ls(rev.as_deref(), path.as_deref(), long),
        Cmd::FormatPatch { changeset } => cli::patch::cmd_format_patch(changeset.as_deref()),
        Cmd::Describe { rev } if json => cli::cmd_history::cmd_describe_json(rev.as_deref()),
        Cmd::Describe { rev } => cli::cmd_history::cmd_describe(rev.as_deref()),
        Cmd::Archive { rev, output } => {
            cli::archive::cmd_archive(rev.as_deref(), output.as_deref())
        }
        Cmd::Git { sub } => match sub {
            GitCmd::Import { path, path_prefix } => {
                cli::cmd_git_import(&path, path_prefix.as_deref())
            }
            GitCmd::Export { path, branch } => cli::cmd_git_export(&path, branch.as_deref()),
            GitCmd::Push { remote, branch } => cli::cmd_git_push(&remote, branch.as_deref()),
            GitCmd::Pull {
                remote,
                path_prefix,
            } => cli::cmd_git_pull(&remote, path_prefix.as_deref()),
        },
        Cmd::Brief {
            json: brief_json,
            fix,
            stash,
        } => {
            // The global `--json` counts too, for the same reason as `show`: a caller that asked for
            // machine-readable output should not have to know which flag position each subcommand
            // honours.
            let brief_json = brief_json || json;
            if fix {
                cli::cmd_brief_fix(brief_json, stash)
            } else if brief_json {
                cli::cmd_brief_json()
            } else {
                cli::cmd_brief()
            }
        }
        Cmd::Grep {
            pattern,
            history,
            ignore_case,
            word,
            regex,
            path,
            limit,
            files_with_matches,
            max_line,
        } => {
            let pattern = pattern.ok_or_else(|| {
                bad("grep needs text to find: `gesta grep TODO --path src`".to_string())
            })?;
            let search = cli::Search {
                pattern,
                history,
                ignore_case,
                word,
                regex,
                path,
                limit,
                files_with_matches,
                max_line,
            };
            if json {
                cli::cmd_grep_json(search)
            } else {
                cli::cmd_grep(search)
            }
        }
        Cmd::Checkout { file, changeset } => {
            cli::cmd_checkout(file.as_deref(), changeset.as_deref())
        }
        Cmd::Restore { file } => cli::cmd_restore(file.as_deref()),
        Cmd::Clean {
            ignored,
            force,
            path,
        } => cli::cmd_clean(ignored, force, path.as_deref()),
        Cmd::Backup { dest, json_backup } => {
            let dest = dest.ok_or_else(|| {
                bad("backup needs a destination file: `gesta backup repo.gesta`".to_string())
            })?;
            cli::cmd_backup(&dest, json_backup || json)
        }
        Cmd::BackupRemote { sub } => cli::cmd_backup_remote(sub),
        Cmd::VerifyBackup { file } => {
            let file = file.ok_or_else(|| {
                bad(
                    "verify-backup needs the backup file: `gesta verify-backup repo.gesta`"
                        .to_string(),
                )
            })?;
            cli::cmd_verify_backup(&file)
        }
        Cmd::RestoreRepo { file, yes } => {
            let file = file.ok_or_else(|| {
                bad(
                    "restore-repo needs the backup file: `gesta restore-repo repo.gesta`"
                        .to_string(),
                )
            })?;
            cli::cmd_restore_repo(&file, yes)
        }
        Cmd::Undo => cli::cmd_undo(),
        Cmd::Redo => cli::cmd_redo(),
        Cmd::Revert { id, reason, author } => {
            let id = id.ok_or_else(|| {
                bad("revert needs the changeset to undo: `gesta revert cs1234`".to_string())
            })?;
            cli::cmd_revert(&id, reason.as_deref(), &author)
        }
        Cmd::Ops { limit } => cli::cmd_ops(limit),
        Cmd::NameRev { rev } => cli::cmd_name_rev(rev.as_deref()),
        Cmd::Shortlog { grep, range } => cli::cmd_shortlog(grep.as_deref(), range.as_deref()),
        Cmd::Reflog { limit, ref_name } => cli::cmd_reflog(limit, ref_name.as_deref()),
        Cmd::Tag {
            name,
            changeset,
            list,
            force,
        } => cli::cmd_tag(name.as_deref(), changeset.as_deref(), list, force),
        // The text path goes through the same dispatch as everything else: the match that used to
        // live here duplicated `dispatch_branch_text` arm for arm, so a change had to be made in
        // two places or one of them silently kept the old behaviour.
        Cmd::Merge {
            source,
            target,
            author,
            strategy,
        } => cli::dispatch_branch_text(crate::BranchCmd::Merge {
            source,
            target,
            author,
            strategy,
        }),
        Cmd::Switch { name } => cli::dispatch_branch_text(crate::BranchCmd::Switch { name }),
        Cmd::Branch { sub } => cli::dispatch_branch_text(sub),
        Cmd::Forge { sub } => match sub {
            ForgeCmd::Push {
                url,
                branch,
                remote_ref,
                all,
                token,
                user,
                json,
            } => {
                // The token comes from GESTA_FORGE_TOKEN or the terminal. It stays reachable as an
                // argument only because a non-interactive caller has no terminal, and taking it that
                // way is warned about: the flag's own documentation says "a token in an argument is a
                // token in the shell history and in `ps`".
                // Check the url before asking for a credential. A caller who wrote an ssh remote
                // cannot get past this point however good their token is, and asking for one first
                // sends them to fetch a credential for a command that will refuse it.
                crate::transport::http::proto::parse_http_url(&url).map_err(|e| e.to_string())?;
                let token = cli::secret_not_in_argv(token, "GESTA_FORGE_TOKEN", "token: ", true)
                    .map_err(|e| e.to_string())?;
                if all {
                    cli::cmd_forge_push_all(&url, Some(&token), &user, json)
                } else {
                    cli::cmd_forge_push(&url, &branch, &remote_ref, Some(&token), &user, json)
                }
            }
            ForgeCmd::Pull {
                url,
                branch,
                token,
                remote,
                author,
                json,
            } => cli::cmd_forge_pull(&url, &branch, token.as_deref(), &remote, &author, json),
        },
        Cmd::Remote { sub } => match sub {
            RemoteCmd::Add {
                name,
                url,
                token,
                pin,
            } => {
                // No `--token` means "no token", so the environment variable is consulted directly.
                // The warning `secret_not_in_argv` prints tells the user to put the value in
                // `GESTA_REMOTE_TOKEN`, and before this the variable was only read when the flag was
                // also present - so the advice named a route that did nothing on its own.
                //
                // Measured: `GESTA_REMOTE_TOKEN=<read token> gesta remote clone <url> <dir>` with no
                // `--token` answered 401 "missing or invalid token".
                let token = match token {
                    Some(_) => Some(
                        cli::secret_not_in_argv(token, "GESTA_REMOTE_TOKEN", "token: ", true)
                            .map_err(|e| e.to_string())?,
                    ),
                    None => std::env::var("GESTA_REMOTE_TOKEN")
                        .ok()
                        .filter(|v| !v.is_empty()),
                };
                cli_remote::cmd_remote_add(&name, &url, token.as_deref(), pin.as_deref())
            }
            RemoteCmd::List => cli_remote::cmd_remote_list(),
            RemoteCmd::Token { sub } => match sub {
                TokenCmd::Add {
                    role,
                    name,
                    hashed,
                    scope,
                    branches,
                } => cli_remote::cmd_token_add(
                    &role,
                    &name,
                    hashed,
                    scope.as_deref(),
                    branches.as_deref(),
                ),
                TokenCmd::Rotate { selector, hashed } => {
                    cli_remote::cmd_token_rotate(&selector, hashed)
                }
                TokenCmd::List => cli_remote::cmd_token_list(),
                TokenCmd::Clear { name } => cli_remote::cmd_remote_token_clear(&name),
                TokenCmd::Remove { selector } => cli_remote::cmd_token_remove(&selector),
                TokenCmd::Audit { refused, limit } => cli::cmd_audit(refused, limit, json),
            },
            RemoteCmd::Ls { remote } => cli_remote::cmd_remote_ls(&remote),
            RemoteCmd::Deepen {
                depth,
                unshallow,
                remote,
                branch,
                dry_run,
            } => cli_remote::cmd_deepen(depth, unshallow, &remote, &branch, dry_run),
            RemoteCmd::Inspect {
                remote,
                branch,
                json_inspect,
                check_identity,
            } => cli_remote::cmd_inspect(&remote, &branch, json_inspect || json, check_identity),
            RemoteCmd::Push { remote, branch } => cli::cmd_push(&remote, branch.as_deref()),
            RemoteCmd::Pull {
                remote,
                branch,
                author,
            } => cli::cmd_pull(&remote, &branch, &author),
            RemoteCmd::Clone {
                url,
                dir,
                token,
                pin,
                branch,
                depth,
            } => {
                // No `--token` means "no token", so the environment variable is consulted directly.
                // The warning `secret_not_in_argv` prints tells the user to put the value in
                // `GESTA_REMOTE_TOKEN`, and before this the variable was only read when the flag was
                // also present - so the advice named a route that did nothing on its own.
                //
                // Measured: `GESTA_REMOTE_TOKEN=<read token> gesta remote clone <url> <dir>` with no
                // `--token` answered 401 "missing or invalid token".
                let token = match token {
                    Some(_) => Some(
                        cli::secret_not_in_argv(token, "GESTA_REMOTE_TOKEN", "token: ", true)
                            .map_err(|e| e.to_string())?,
                    ),
                    None => std::env::var("GESTA_REMOTE_TOKEN")
                        .ok()
                        .filter(|v| !v.is_empty()),
                };
                cli::cmd_clone(
                    &url,
                    &dir,
                    token.as_deref(),
                    pin.as_deref(),
                    branch.as_deref(),
                    depth,
                )
            }
        },
        Cmd::Secret { sub } => match sub {
            // A subcommand that answers JSON on request has to answer the global flag too, or
            // `gesta --json secret scan` prints text while `gesta secret scan --json` prints JSON.
            crate::SecretCmd::Scan { history, json_scan } => {
                cli::cmd_secret_scan(history, json_scan || json)
            }
            other => cli::cmd_secret(other),
        },
        Cmd::Land {
            source,
            onto,
            expect,
            author,
        } => {
            let source = source.ok_or_else(|| {
                bad("land needs the branch to land: `gesta land feature --onto main`".to_string())
            })?;
            cli::cmd_land(&source, &onto, expect.as_deref(), &author)
        }
        Cmd::Landed {
            changeset,
            branch,
            json: landed_json,
        } => {
            let changeset = changeset.ok_or_else(|| {
                bad("landed needs the changeset to look for: `gesta landed cs1234`".to_string())
            })?;
            cli::cmd_landed(&changeset, &branch, landed_json || json)
        }
        Cmd::Review { from, to, min_risk } => {
            if json {
                cli::cmd_review_json(from.as_deref(), to.as_deref(), min_risk.as_deref())
            } else {
                cli::cmd_review(from.as_deref(), to.as_deref(), min_risk.as_deref())
            }
        }
        Cmd::Mcp => cli::cmd_mcp(),
        #[cfg(any(windows, target_os = "linux"))]
        Cmd::Mount { target, branch } => cli::cmd_mount(target, branch.as_deref()),
        Cmd::Serve {
            bind,
            port,
            tls,
            key,
        } => cli_remote::cmd_serve(&bind, port, tls.as_deref(), key.as_deref()),
        Cmd::Fsck {
            prune,
            worktree,
            verify,
        } => cli_remote::cmd_fsck(prune, worktree, verify),
        Cmd::Gc => cli_remote::cmd_gc(),
        Cmd::Key { sub } => match sub {
            KeyCmd::Generate { path } => cli::cmd_key_generate(path.as_deref()),
            KeyCmd::Rotate { path, dry_run } => cli::cmd_key_rotate(path.as_deref(), dry_run),
            KeyCmd::List => cli::cmd_key_list(),
        },
        Cmd::Verify { id, key } => cli::cmd_verify(id.as_deref(), key.as_deref()),
        Cmd::Stats => cli_remote::cmd_stats(),
        Cmd::Ignore { sub } => match sub {
            IgnoreCmd::Add { pattern } => cli::cmd_ignore_add(&pattern),
            IgnoreCmd::List => cli::cmd_ignore_list(),
            IgnoreCmd::Remove { pattern } => cli::cmd_ignore_remove(&pattern),
            IgnoreCmd::Why { path, json_why } => cli::cmd_ignore_why(&path, json_why || json),
            IgnoreCmd::Attr { path, json_attr } => {
                cli_remote::cmd_attributes_why(&path, json_attr || json)
            }
        },
    }?;

    // A command that takes `--json` and ignores it is worse than one that refuses it (#326).
    //
    // The flag is global, so `gesta worktree list --json` parses and then prints text. A caller that
    // asked for JSON gets prose, parses nothing, and - the case that matters - cannot tell that from
    // an empty result. Sixteen commands were in that state, and the list would drift: the next
    // command added without a JSON form would join it silently.
    //
    // The check is the invariant rather than a list of names. `JSON_REQUESTED` is set when the flag
    // is parsed, `JSON_PRINTED` when an emitter runs, and a command that honoured the flag has set
    // the second by the time it returns. Anything else is a command that does not honour it, named
    // in the refusal so the caller knows to drop the flag rather than to look for a bug.
    //
    // After the match rather than before each arm, so a command added later is covered without being
    // remembered.
    if json_asked_and_unanswered() {
        // A Usage error, not a plain one: the command was understood and the flag is wrong, which is
        // what exit code 2 means here. A generic failure would tell a script the repository was
        // damaged when the invocation was.
        return Err(Box::new(error::Error::new(
            error::Code::Usage,
            "this command has no JSON form; drop --json, or run `gesta --help` to see the commands \
             that do",
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_subcommand_example_beats_its_parent() {
        // A lookup keyed on the words before the first flag. `changeset create` and `changeset` both
        // match `gesta changeset create`, and the longer one is the example a reader needs: the
        // parent's would print a valid command that does not answer their error.
        let argv: Vec<String> = ["gesta", "changeset", "create"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            example_for(&argv),
            Some("gesta changeset create \"what changed, in one line\"")
        );
    }

    #[test]
    fn a_flag_before_the_argument_does_not_change_the_match() {
        // Flags are dropped before the lookup, so the same example is found whether the caller wrote
        // `--by alice` before or after the missing argument. A table keyed on raw argv would miss
        // this and fall through to the parent's example or to none.
        let argv: Vec<String> = ["gesta", "changeset", "approve", "--by", "alice"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            example_for(&argv),
            Some("gesta changeset approve cs1234 --by alice")
        );
    }

    #[test]
    fn a_command_with_no_example_returns_none_rather_than_a_wrong_one() {
        // clap already prints the usage line, so returning nothing leaves the caller no worse off.
        // Returning a fabricated example would be worse: it would look runnable and fail.
        let argv: Vec<String> = ["gesta", "fsck", "nonsense"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(example_for(&argv), None);
    }

    #[test]
    fn every_example_in_the_table_names_the_command_it_is_filed_under() {
        // The table is keyed by hand, so a typo in the key or the value is invisible until someone
        // reads it at the moment they are already stuck. This walks the same table through the same
        // lookup, so a row that cannot be found by its own key fails here.
        let keys = [
            "changeset create",
            "changeset apply",
            "changeset diff",
            "changeset sign",
            "changeset approve",
            "changeset approvals",
            "changeset find",
            "branch create",
            "branch switch",
            "branch delete",
            "branch info",
            "branch merge",
            "branch protect",
            "branch conflicts",
            "remote add",
            "remote clone",
            "forge push",
            "secret set",
            "secret remove",
            "sub add",
            "sub pin",
            "sub remove",
            "hook install",
            "hook remove",
            "ignore add",
            "ignore remove",
            "ignore attr",
            "ignore why",
            "submodule add",
            "notes add",
            "notes show",
            "notes remove",
            "worktree add",
            "worktree remove",
            "blame",
            "history",
            "show",
            "grep",
            "backup",
            "verify-backup",
            "restore-repo",
            "cherry-pick",
            "revert",
            "land",
            "landed",
            "tag",
            "git export",
            "git push",
            "git pull",
            "backup-remote pull",
            "bisect start",
            "bisect run",
        ];
        let mut broken = Vec::new();
        for key in keys {
            let mut argv = vec!["gesta".to_string()];
            argv.extend(key.split(' ').map(|s| s.to_string()));
            match example_for(&argv) {
                Some(example) => {
                    // The example must be the command it is filed under, with arguments added.
                    // Anything else means the row was filed under the wrong key.
                    let prefix = format!("gesta {key}");
                    if !example.starts_with(&prefix) {
                        broken.push(format!("{key} -> {example}"));
                    }
                }
                None => broken.push(format!("{key} -> (none)")),
            }
        }
        assert!(
            broken.is_empty(),
            "examples that do not name their own command: {:?}",
            broken
        );
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("gesta-root-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_new_repository_uses_the_current_directory_name() {
        let d = tmp("new");
        std::fs::create_dir_all(d.join(ZF_DIR)).unwrap();
        assert_eq!(repo_dir(&d), d.join(ZF_DIR));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_repository_made_before_the_rename_is_still_found() {
        // The rename touched the directory name and the database file name at
        // once. Finding the directory but not the database created an empty one
        // beside the real one, and the repository then looked empty.
        let d = tmp("old");
        std::fs::create_dir_all(d.join(LEGACY_DIR)).unwrap();
        std::fs::write(d.join(LEGACY_DIR).join(LEGACY_DB), b"not empty").unwrap();

        assert_eq!(repo_dir(&d), d.join(LEGACY_DIR));
        assert_eq!(repo_db(&d), d.join(LEGACY_DIR).join(LEGACY_DB));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_empty_database_of_the_new_name_does_not_shadow_the_real_one() {
        // An interrupted start can leave a zero byte file behind. Choosing it
        // because it exists is how a full repository reads as empty.
        let d = tmp("shadow");
        std::fs::create_dir_all(d.join(LEGACY_DIR)).unwrap();
        std::fs::write(d.join(LEGACY_DIR).join(LEGACY_DB), b"schema and data").unwrap();
        std::fs::write(d.join(LEGACY_DIR).join(ZF_DB), b"").unwrap();

        assert_eq!(repo_db(&d), d.join(LEGACY_DIR).join(LEGACY_DB));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_new_name_wins_when_both_exist_with_content() {
        let d = tmp("both");
        std::fs::create_dir_all(d.join(ZF_DIR)).unwrap();
        std::fs::create_dir_all(d.join(LEGACY_DIR)).unwrap();
        std::fs::write(d.join(ZF_DIR).join(ZF_DB), b"new data").unwrap();
        std::fs::write(d.join(LEGACY_DIR).join(LEGACY_DB), b"old data").unwrap();

        assert_eq!(repo_dir(&d), d.join(ZF_DIR));
        assert_eq!(repo_db(&d), d.join(ZF_DIR).join(ZF_DB));
        let _ = std::fs::remove_dir_all(&d);
    }
    #[test]
    fn asking_for_json_and_getting_text_is_refused() {
        // #326: the flag is global, so `gesta worktree list --json` parsed and then printed text. A
        // caller that asked for JSON got prose and could not tell that from an empty result. Sixteen
        // commands were in that state.
        //
        // The refusal keys on the invariant, not on a list of names, so a command added later without
        // a JSON form is covered without anyone remembering to add it.
        use std::sync::atomic::Ordering;

        // Not asked: no refusal, whatever was printed.
        super::cli::JSON_REQUESTED.store(false, Ordering::Relaxed);
        super::cli::JSON_PRINTED.store(false, Ordering::Relaxed);
        assert!(!super::json_asked_and_unanswered());

        // Asked and answered: no refusal.
        super::cli::JSON_REQUESTED.store(true, Ordering::Relaxed);
        super::cli::JSON_PRINTED.store(true, Ordering::Relaxed);
        assert!(!super::json_asked_and_unanswered());

        // Asked and not answered: refuse. This is the case that printed prose.
        super::cli::JSON_REQUESTED.store(true, Ordering::Relaxed);
        super::cli::JSON_PRINTED.store(false, Ordering::Relaxed);
        assert!(
            super::json_asked_and_unanswered(),
            "a command that ignored --json must be refused, not silently print text"
        );

        super::cli::JSON_REQUESTED.store(false, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod git_equivalent_tests {
    use super::git_equivalent;

    fn argv(s: &[&str]) -> Vec<String> {
        std::iter::once("gesta".to_string())
            .chain(s.iter().map(|x| x.to_string()))
            .collect()
    }

    #[test]
    fn a_git_verb_this_tool_spells_differently_gets_the_right_sentence() {
        // Measured by driving the harness tasks with a model: `gesta add` and `gesta commit` were the
        // first commands it tried on every task that failed, and clap's own answer to `add` was
        // "did you mean: land" - the nearest word by edit distance and the wrong one. A wrong
        // suggestion is worse than none, because it sends the reader to a command that does
        // something else.
        //
        // Seven of the fifteen most familiar git verbs have no command here. Each entry is checked
        // for the sentence that actually helps, not merely for being present.
        for (typed, must_mention) in [
            ("add", "changeset create"),
            ("commit", "changeset commit"),
            ("push", "forge push"),
            ("pull", "forge pull"),
            ("clone", "remote clone"),
            ("merge", "land"),
            ("reset", "restore"),
        ] {
            let got = git_equivalent(&argv(&[typed]))
                .unwrap_or_else(|| panic!("`gesta {typed}` must say what to type instead"));
            assert_eq!(got.0, typed);
            assert!(
                got.1.contains(must_mention),
                "the sentence for `{typed}` has to name `{must_mention}`, got: {}",
                got.1
            );
        }
    }

    #[test]
    fn a_word_that_is_not_a_git_verb_is_left_to_the_parser() {
        // No entry means no sentence, so clap's own message stands. Inventing a suggestion for an
        // unknown word is the failure this table exists to replace, not to repeat.
        for word in ["frobnicate", "statsu", "", "help"] {
            assert!(
                git_equivalent(&argv(&[word])).is_none(),
                "`{word}` must not get an invented suggestion"
            );
        }
    }
}
