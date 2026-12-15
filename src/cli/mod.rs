//! Command handlers.
//!
//! Kept out of `main.rs` so the entry point stays a thin dispatcher, and split into one module per
//! question a reader arrives with rather than by file size. A command's module is the answer to
//! "where would I look for this", and that is the only grouping that survives a reorganisation.
//!
//! `main.rs` reaches every handler through the re-exports below, so splitting a module moves code
//! without changing a call site.

// The command surface. Declarations only: `main.rs` parses them, and the handler modules take
// plain values. Splitting them out of `main.rs` is #379 - that file was 2,081 lines and the most
// edited in the repository, and adding a flag should not mean editing the dispatcher too.
pub mod archive;
pub mod args;
pub mod attach;
pub mod backup;
pub mod branch;
pub mod brief;
pub mod changeset;
pub mod checkpoint;
pub mod cipher;
pub mod cli_remote;
pub mod cmd_history;
pub mod cmd_ops;
pub mod cmd_repo;
pub mod derived;
pub mod forge_api_cmds;
pub mod git_bridge;
pub mod gitcmds;
pub mod guide;
pub mod ignore;
pub mod jsonutil;
pub mod keys;
pub mod objects;
pub mod patch;
pub mod queue;
pub mod remote_read;
pub mod review;
pub mod security_cmds;
pub mod subcmd;
pub mod tokens;
pub mod transfer;
pub mod tree;

// The handlers, re-exported so `cli::cmd_status` keeps working wherever it is named. A reader who
// wants the body follows the module; a caller does not have to know which module it landed in.
pub use attach::*;
pub use backup::*;
pub use branch::*;
pub use changeset::*;
pub use checkpoint::*;
pub use cipher::*;
pub use cmd_history::*;
pub use cmd_ops::*;
pub use cmd_repo::*;
pub use derived::*;
pub use forge_api_cmds::*;
pub use gitcmds::*;
pub use ignore::*;
pub use keys::*;
pub use objects::*;
pub use queue::*;
pub use review::*;
pub use security_cmds::*;
pub use subcmd::*;
pub use transfer::*;
pub use tree::*;

// Helpers that one module defines and another calls. Declared here rather than repeated in each
// module's `use super::{...}`, because `use super::*` then reaches them and a new module does not have
// to know which file a helper landed in.
pub(crate) use jsonutil::{emit, emit_object, envelope};
pub(crate) use keys::read_hidden;

/// Take a secret from the environment or the terminal, never from an argument.
///
/// `remote add --token`, `remote clone --token`, `forge push --token`, and
/// `backup remote push|pull --passphrase` all took the value as an argument, which puts it in the
/// process list and in the shell history. The codebase already said the opposite two files over:
/// `SecretCmd::Set` reads its value from the terminal, and `remote_target` says an environment
/// passphrase "keeps it out of shell history and out of `ps`". A documented property that the
/// flags carrying the most sensitive values ignore is worse than no property, because a reader
/// trusts it.
///
/// Order: the named environment variable wins, then the terminal, then - only when neither is
/// available and the caller explicitly allowed it - the argument, with a warning on stderr. The
/// argument stays reachable because a non-interactive caller (`bench`, CI) has no terminal, and a
/// flag that silently disappears is a flag somebody works around with something worse.
pub(crate) fn secret_not_in_argv(
    arg: Option<String>,
    env_var: &str,
    prompt: &str,
    allow_arg: bool,
) -> ZResult<String> {
    if let Ok(value) = std::env::var(env_var) {
        if !value.is_empty() {
            return Ok(value);
        }
    }
    let interactive = std::io::IsTerminal::is_terminal(&std::io::stdin());
    decide_secret_source(arg, env_var, interactive, allow_arg, prompt)
}

/// The part of `secret_not_in_argv` that can be tested without a terminal.
///
/// Split out because `IsTerminal` describes the process it runs in: a test cannot ask the harness to
/// be interactive and not be, and a branch nobody can exercise is a branch nobody knows works.
fn decide_secret_source(
    arg: Option<String>,
    env_var: &str,
    interactive: bool,
    allow_arg: bool,
    prompt: &str,
) -> ZResult<String> {
    if interactive {
        let value = read_hidden(prompt)?;
        if value.is_empty() {
            return Err(bad(format!(
                "{} is empty, which carries no secret",
                prompt.trim_end_matches(": ")
            )));
        }
        return Ok(value);
    }
    match arg {
        Some(value) if !value.is_empty() && allow_arg => {
            eprintln!(
                "warning: this value arrived in an argument, so it is in the process list and in \
                 your shell history. Pass it as {} instead; the argument form is kept for \
                 non-interactive callers.",
                env_var
            );
            Ok(value)
        }
        Some(_) => Err(bad(format!(
            "no terminal to ask on, so pass the value as {} rather than as an argument",
            env_var
        ))),
        None => Err(bad(format!(
            "no value: set {}, or run this on a terminal and type it",
            env_var
        ))),
    }
}

use std::fs;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension};

// The modules reach these through `use super::*`, so the import list lives here rather than twelve
// times over. It is the set the command handlers actually share: opening the repository, the store
// calls every command makes, and the error constructors.
use crate::repo;
use crate::repo::history;
use crate::repo::merge;
use crate::store::walk;
use crate::store::{
    self, branch_head, current_branch, get_object, hash_at_point, init_schema, open_db,
    reachable_from, set_state,
};
use crate::support::json::Json;
use crate::support::ops;
use crate::transport::mcp;
use crate::{bad, fmt_ts, fmt_ts_short, normalise, now, open_repo, repo_dir, repo_root, ZResult};

/// How a search was asked for, so the two entry points share one shape.
///
/// Gathered into a struct rather than passed as eight arguments: the call sites read as
/// `Search { pattern: "x", history: true, ..Default::default() }`, and a new flag does not change
/// every signature that carries it.
#[derive(Default, Clone)]
pub struct Search {
    pub pattern: String,
    pub history: bool,
    pub ignore_case: bool,
    pub word: bool,
    pub regex: bool,
    pub path: Option<String>,
    pub limit: i64,
    pub files_with_matches: bool,
    /// Cut each matching line to this many characters. Zero keeps whole lines.
    pub max_line: usize,
}

/// Shorthand for the JSON command return type.
pub(crate) type YResultAlias = ZResult<()>;

/// The version of every JSON document this program prints.
///
/// An agent reads this output and branches on its field names. Renaming a field without saying so
/// breaks a caller silently, which is the worst kind of break: it keeps running and does the wrong
/// thing. The version goes on every object so a caller can refuse one it does not know.
pub const SCHEMA_VERSION: &str = crate::support::json::WIRE_SCHEMA;

/// Set once the parser has accepted a command with `--json`, so the failure path in `main` can
/// decide the output shape from what was actually parsed rather than by scanning argv.
///
/// Scanning argv matched any argument equal to `--json`, including a message that happened to be
/// that word, and missed `--json=true`. The parsed flag knows both.
pub static JSON_REQUESTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Set once anything has been printed as JSON, so a later failure does not append a second object to
/// a document that already went out.
pub static JSON_PRINTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
mod pending_tests {
    /// A pending changeset is a snapshot of an earlier moment. If the file moved on before it was
    /// committed, committing it stores content that does not describe the disk, and nothing else
    /// would say so.
    #[test]
    fn a_pending_changeset_that_no_longer_matches_the_disk_is_reported() {
        let conn = crate::store::tests::mem_db();
        let dir = std::env::temp_dir().join(format!("gesta-pending-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        std::fs::write(dir.join("f.txt"), "v1\n").unwrap();
        crate::repo::tests::commit_files(&conn, "p1", "base", &[("f.txt", "v1\n")]);
        crate::store::set_branch_head(&conn, "main", "p1").unwrap();
        crate::store::set_state(&conn, "current_branch", "main").unwrap();

        // Snapshot a change without committing it.
        std::fs::write(dir.join("f.txt"), "v2\n").unwrap();
        let cs = crate::repo::create_changeset(&conn, &dir, "snapshot", "a")
            .unwrap()
            .expect("there is a change to snapshot");

        // Matching the disk, so nothing is stale yet.
        let clean = crate::cli::pending_out_of_date(&conn, &dir, 0).unwrap();
        assert!(
            clean.is_empty(),
            "a fresh snapshot must not be reported: {:?}",
            clean
        );

        // The file moves on before the commit.
        std::fs::write(dir.join("f.txt"), "v3\n").unwrap();
        let stale = crate::cli::pending_out_of_date(&conn, &dir, 0).unwrap();
        assert_eq!(stale.len(), 1, "the stale snapshot was not found");
        assert_eq!(stale[0].0, cs.id);
        assert_eq!(stale[0].1, vec!["f.txt".to_string()]);

        // Deleting the file is not the same question. A path with a recorded hash and no file on
        // disk is indistinguishable from a path a server-side write put in the changeset without
        // ever being on this disk (`POST /v1/changeset` carries its own content); refusing one
        // refuses the other, and an earlier version of this check refused 24 of 24 changesets in
        // the two-servers gate step. So the check compares only files present on both sides. A
        // deletion is still visible after the commit - the head holds the file and the disk does
        // not, which `status` reports as deleted.
        std::fs::remove_file(dir.join("f.txt")).unwrap();
        let gone = crate::cli::pending_out_of_date(&conn, &dir, 0).unwrap();
        assert!(
            gone.is_empty(),
            "a file that vanished cannot be told apart from a server-side write: {:?}",
            gone
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_argument_is_used_only_when_a_non_interactive_caller_allowed_it() {
        // The shape `bench` and CI need, kept deliberately narrow: no terminal, the argument, and a
        // caller that said yes.
        let got = decide_secret_source(
            Some("s3cr3t".into()),
            "GESTA_X_TOKEN",
            false,
            true,
            "token: ",
        )
        .expect("an allowed argument must be used");
        assert_eq!(got, "s3cr3t");
    }

    #[test]
    fn an_argument_is_refused_when_the_caller_did_not_allow_it() {
        // `allow_arg=false` is how a command says "never from argv". The message must name the
        // environment variable, because the useful answer to a refusal is where to put it instead.
        let e = decide_secret_source(
            Some("s3cr3t".into()),
            "GESTA_X_TOKEN",
            false,
            false,
            "token: ",
        )
        .expect_err("a disallowed argument must be refused");
        let msg = format!("{e}");
        assert!(msg.contains("GESTA_X_TOKEN"), "{msg}");
        assert!(msg.contains("rather than as an argument"), "{msg}");
    }

    #[test]
    fn no_terminal_and_no_argument_names_the_environment_variable() {
        let e = decide_secret_source(None, "GESTA_X_TOKEN", false, true, "token: ")
            .expect_err("nothing to use must be an error");
        assert!(format!("{e}").contains("GESTA_X_TOKEN"));
    }

    #[test]
    fn the_environment_wins_over_the_argument() {
        // Set the variable the helper reads, then hand it a different argument: a token on the
        // command line must not override the one the operator put in the environment.
        let key = "GESTA_TEST_SECRET_SOURCE_TOKEN";
        // SAFETY: this test owns the variable name; no other test reads or writes it.
        unsafe { std::env::set_var(key, "from-env") };
        let got = secret_not_in_argv(Some("from-argv".into()), key, "token: ", true).unwrap();
        unsafe { std::env::remove_var(key) };
        assert_eq!(got, "from-env");
    }
}
