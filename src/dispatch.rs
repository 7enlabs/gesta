//! What a parsed command line turns into, in one match.
//!
//! `main.rs` held this match plus the error plumbing around it in one 1,355 line file, which made the
//! dispatch impossible to read as a table. Nothing here decides anything: every arm calls a function in
//! `cli`, and the two dispatch tables that must agree - this one and `cmd_has_json_form` - are now
//! findable by name.

use crate::bad;
use crate::cli;
use crate::cli::args::*;
use crate::cli::cli_remote;
use crate::repo;
use crate::ZResult;

/// Whether `--json` was asked for and no document was printed.
///
/// The condition for the refusal at the end of `run` (#326). Its own function so the rule can be
/// stated in a test without driving a command: the state that decides is two flags, and that is a
/// value.
/// Commands that change something and have no JSON form, so `--json` must be refused before they run.
///
/// A command that cannot answer in JSON is not a reason to do the work first and complain after: the
/// caller asked for a document and got an exit code, while the branch had already moved.
pub fn has_json_form(cmd: &Cmd) -> bool {
    // The check reaches the leaf. A group can answer in JSON on some subcommands and not on others,
    // and a check that stops at the group lets the refusal happen after the command has printed.
    //
    // Measured on `--json`: `remote list` wrote "no remotes configured", `hook list` wrote six lines
    // of `absent <hook>`, `bisect status` wrote "no bisect running" and `key list` wrote two
    // sentences - each followed by the refusal object on the same stdout. The stream held prose and
    // then JSON, so no parser could read it, and the exit code said failure after the prose looked
    // like a result.
    match cmd {
        Cmd::Remote { .. } => true,
        Cmd::Hook { sub } => !matches!(sub, HookCmd::List),
        Cmd::Bisect { sub } => !matches!(sub, BisectCmd::Status),
        Cmd::Key { sub } => !matches!(sub, KeyCmd::List),
        other => !matches!(
            other,
            Cmd::Init { .. }
                | Cmd::Attach { .. }
                | Cmd::Anonymise { .. }
                | Cmd::Checkout { .. }
                | Cmd::Undo { .. }
                | Cmd::Redo
                | Cmd::Gc { .. }
                | Cmd::Fsck { .. }
                | Cmd::Archive { .. }
                | Cmd::Stats
                | Cmd::Store { .. }
        ),
    }
}

/// Run one command. `json` selects the machine-readable form where one exists.
pub fn run(cmd: Cmd, json: bool) -> ZResult<()> {
    match cmd {
        Cmd::Guide => {
            if json {
                cli::guide::print_guide_json();
            } else {
                cli::guide::print_guide();
            }
            Ok(())
        }
        Cmd::Commit { message, author } => {
            let message = message.ok_or_else(|| {
                bad("commit needs a message: `gesta commit -m \"what changed\"`".to_string())
            })?;
            let id =
                cli::cmd_changeset_create_paths(&message, &author, None, None, &[], &[], false)?;
            cli::cmd_changeset_commit(Some(&id))
        }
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
            revset,
            path,
            ..
        } if json => cli::cmd_log_json(
            limit,
            envelope,
            author.as_deref(),
            grep.as_deref(),
            revset.as_deref(),
            path.as_deref(),
        ),
        Cmd::Derived { kind, changeset } if json => {
            let kind = kind.ok_or_else(|| {
                bad(
                    "derived needs a kind and changeset: `gesta derived blame <changeset>`"
                        .to_string(),
                )
            })?;
            let changeset = changeset.ok_or_else(|| {
                bad("derived needs a changeset: `gesta derived blame <changeset>`".to_string())
            })?;
            cli::cmd_derived_json(&kind, &changeset)
        }
        Cmd::Blame { file, ignore_rev } if json => {
            let file = file
                .ok_or_else(|| bad("blame needs a file: `gesta blame src/main.rs`".to_string()))?;
            cli::cmd_blame_json(&file, &ignore_rev)
        }
        Cmd::MergeBase { a, b } => {
            let need = || {
                bad(
                    "merge-base needs two revisions, for example `gesta merge-base main feature`"
                        .to_string(),
                )
            };
            cli::cmd_merge_base(&a.ok_or_else(need)?, &b.ok_or_else(need)?, json)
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
            sign,
            key,
            verify,
            public,
        } if json => cli::cmd_tag_json(&cli::TagOpts {
            name: name.as_deref(),
            changeset: changeset.as_deref(),
            list,
            force,
            sign,
            key: key.as_deref(),
            verify,
            public: public.as_deref(),
        }),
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
        Cmd::Resolve {
            source,
            target,
            author,
        } => cli::cmd_resolve(&source, &target, &author),
        Cmd::Stash { sub } => {
            // `git stash` with no subcommand means save. The model typed exactly that, and a help
            // page where a stash was asked for is what six turns of guessing were made of.
            let sub = sub.unwrap_or(StashCmd::Save {
                message: "wip".to_string(),
                author: "agent".to_string(),
                paths: Vec::new(),
                hunks: Vec::new(),
                interactive: false,
            });
            cli::cmd_stash(sub, json)
        }
        Cmd::Hook { sub } => cli::cmd_hook(sub, json),
        Cmd::Checkpoint { sub } => cli::cmd_checkpoint(sub, json),
        Cmd::Init { bare } => cli::cmd_init(bare),
        Cmd::Attach { path } => cli::cmd_attach(&path),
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
            revset,
            path,
            ..
        } => cli::cmd_log(
            limit,
            oneline,
            author.as_deref(),
            grep.as_deref(),
            revset.as_deref(),
            path.as_deref(),
        ),
        Cmd::Changeset { sub } => match sub {
            ChangesetCmd::Sign { id, key } => cli::cmd_sign(&id, key.as_deref()),
            ChangesetCmd::Approve { id, by } => cli::cmd_approve(&id, &by),
            ChangesetCmd::Approvals { id } => cli::cmd_approvals(&id),
            ChangesetCmd::Find { commit } => cli::cmd_changeset_for_commit(&commit),
            ChangesetCmd::Create {
                message,
                author,
                paths,
                hunks,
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
                    &hunks,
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
        Cmd::Derived { kind, changeset } => {
            let kind = kind.ok_or_else(|| {
                bad(
                    "derived needs a kind and changeset: `gesta derived blame <changeset>`"
                        .to_string(),
                )
            })?;
            let changeset = changeset.ok_or_else(|| {
                bad("derived needs a changeset: `gesta derived blame <changeset>`".to_string())
            })?;
            cli::cmd_derived(&kind, &changeset)
        }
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
            GitCmd::Import {
                path,
                path_prefix,
                pulls,
            } => cli::cmd_git_import(&path, path_prefix.as_deref(), pulls),
            GitCmd::Export { path, branch } => cli::cmd_git_export(&path, branch.as_deref()),
            GitCmd::Push { remote, branch } => cli::cmd_git_push(&remote, branch.as_deref()),
            GitCmd::Pull {
                remote,
                path_prefix,
                pulls,
            } => cli::cmd_git_pull(&remote, path_prefix.as_deref(), pulls),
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
        Cmd::Store { sub } => cli::cmd_store(sub),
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
        Cmd::Undo { keep } => cli::cmd_undo(keep),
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
            sign,
            key,
            verify,
            public,
        } => cli::cmd_tag(&cli::TagOpts {
            name: name.as_deref(),
            changeset: changeset.as_deref(),
            list,
            force,
            sign,
            key: key.as_deref(),
            verify,
            public: public.as_deref(),
        }),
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
                force,
                json,
            } => {
                // The token comes from GESTA_FORGE_TOKEN or the terminal. It stays reachable as an
                // argument only because a non-interactive caller has no terminal, and taking it that
                // way is warned about: the flag's own documentation says "a token in an argument is a
                // token in the shell history and in `ps`".
                // Check the url before asking for a credential. An ssh remote authenticates through
                // ssh and needs no token; anything else has to be an http url and does.
                let ssh = crate::transport::ssh::SshRemote::parse(&url);
                if ssh.is_none() {
                    crate::transport::http::proto::parse_http_url(&url)
                        .map_err(|e| e.to_string())?;
                }
                let token = if ssh.is_some() {
                    None
                } else {
                    Some(
                        cli::secret_not_in_argv(token, "GESTA_FORGE_TOKEN", "token: ", true)
                            .map_err(|e| e.to_string())?,
                    )
                };
                if all {
                    cli::cmd_forge_push_all(&url, token.as_deref(), &user, force, json)
                } else {
                    cli::cmd_forge_push(
                        &url,
                        &branch,
                        &remote_ref,
                        token.as_deref(),
                        &user,
                        force,
                        json,
                    )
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
            ForgeCmd::Pr { sub } => match sub {
                ForgePrCmd::Create {
                    url,
                    title,
                    head,
                    base,
                    body,
                    draft,
                    token,
                    api,
                    json,
                } => {
                    let token =
                        cli::secret_not_in_argv(token, "GESTA_FORGE_TOKEN", "forge token: ", true)?;
                    cli::cmd_forge_pr_create(cli::PrCreate {
                        url: &url,
                        title: &title,
                        head: &head,
                        base: &base,
                        body: &body,
                        draft,
                        token: Some(&token),
                        api: api.as_deref(),
                        json,
                    })
                }
                ForgePrCmd::List {
                    url,
                    state,
                    limit,
                    token,
                    api,
                    json,
                } => {
                    let token =
                        cli::secret_not_in_argv(token, "GESTA_FORGE_TOKEN", "forge token: ", true)?;
                    cli::cmd_forge_pr_list(&url, &state, limit, Some(&token), api.as_deref(), json)
                }
                ForgePrCmd::View {
                    url,
                    number,
                    token,
                    api,
                    json,
                } => {
                    let token =
                        cli::secret_not_in_argv(token, "GESTA_FORGE_TOKEN", "forge token: ", true)?;
                    cli::cmd_forge_pr_view(&url, number, Some(&token), api.as_deref(), json)
                }
            },
            ForgeCmd::Ci {
                url,
                sha,
                pr,
                token,
                api,
                json,
            } => {
                let token =
                    cli::secret_not_in_argv(token, "GESTA_FORGE_TOKEN", "forge token: ", true)?;
                let code = cli::cmd_forge_ci(
                    &url,
                    sha.as_deref(),
                    pr,
                    Some(&token),
                    api.as_deref(),
                    json,
                )?;
                if code != 0 {
                    use std::io::Write;
                    let _ = std::io::stdout().flush();
                    std::process::exit(code);
                }
                Ok(())
            }
            ForgeCmd::Protection {
                url,
                branch,
                token,
                api,
                json,
            } => {
                let token =
                    cli::secret_not_in_argv(token, "GESTA_FORGE_TOKEN", "forge token: ", true)?;
                cli::cmd_forge_protection(&url, &branch, Some(&token), api.as_deref(), json)
            }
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
            RemoteCmd::List if json => cli_remote::cmd_remote_list_json(),
            RemoteCmd::List => cli_remote::cmd_remote_list(),
            RemoteCmd::Token { sub } => match sub {
                TokenCmd::Add {
                    role,
                    name,
                    hashed,
                    scope,
                    branches,
                    expires,
                } => cli_remote::cmd_token_add(
                    &role,
                    &name,
                    hashed,
                    scope.as_deref(),
                    branches.as_deref(),
                    expires.as_deref(),
                ),
                TokenCmd::Rotate { selector, hashed } => {
                    cli_remote::cmd_token_rotate(&selector, hashed)
                }
                TokenCmd::List => cli_remote::cmd_token_list(),
                TokenCmd::Clear { name } => cli_remote::cmd_remote_token_clear(&name),
                TokenCmd::Remove { selector } => cli_remote::cmd_token_remove(&selector),
                TokenCmd::Audit {
                    refused,
                    limit,
                    prune_before,
                } => cli::cmd_audit(refused, limit, prune_before.as_deref(), json),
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
            RemoteCmd::Fetch { remote, branch } => cli_remote::cmd_remote_fetch(&remote, &branch),
            RemoteCmd::Replicate {
                remote,
                branch,
                interval,
                retry,
                once,
                as_branch,
                bidirectional,
            } => {
                let local = as_branch.unwrap_or_else(|| branch.clone());
                cli_remote::cmd_replicate(
                    &remote,
                    &branch,
                    interval,
                    retry,
                    once,
                    Some(&local),
                    bidirectional,
                )
            }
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
                sparse,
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
                    &sparse,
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
        Cmd::Queue { sub } => cli::cmd_queue(sub, json),
        Cmd::FetchTree {
            rev,
            path,
            dest,
            token,
        } => cli::cmd_fetch_tree(
            rev.as_deref(),
            path.as_deref(),
            dest.as_deref(),
            None,
            token.as_deref(),
        ),
        Cmd::FetchObject { id, remote, token } => {
            cli::cmd_fetch_object(id.as_deref(), remote.as_deref(), token.as_deref())
        }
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
        Cmd::Mcp { action } => match action {
            None => cli::cmd_mcp(),
            Some(McpAction::Search { term }) => cli::cmd_mcp_search(&term),
            Some(McpAction::Call {
                tool,
                input,
                list,
                json,
            }) => cli::cmd_mcp_call(tool.as_deref(), input.as_deref(), list, json),
        },
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        Cmd::Mount {
            target,
            branch,
            via,
            remote,
            token,
        } => cli::cmd_mount(
            target,
            branch.as_deref(),
            via.as_deref(),
            remote.as_deref(),
            token.as_deref(),
        ),
        Cmd::Serve {
            bind,
            port,
            stdio,
            read_only,
            tls,
            key,
            repos,
        } => cli_remote::cmd_serve(
            &bind,
            port,
            stdio,
            read_only,
            tls.as_deref(),
            key.as_deref(),
            repos.as_deref(),
        ),
        Cmd::Watch => cli_remote::cmd_watch(),
        Cmd::Fsck {
            prune,
            worktree,
            verify,
        } => cli_remote::cmd_fsck(prune, worktree, verify),
        Cmd::Gc { inline } => cli_remote::cmd_gc(inline),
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
    }
}
