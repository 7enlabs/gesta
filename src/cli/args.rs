//! The command surface, as data.
//!
//! Every `#[derive(...)]` block that describes what a user can type lives here: the top-level `Cli`,
//! every subcommand enum, and nothing that runs. `main.rs` keeps the dispatch that turns these values
//! into work.
//!
//! Why split at all: `main.rs` was 2,081 lines and the most-edited file in the repository - 91
//! commits in 12 months, 2.5x the next file. Declaring the interface and implementing it are two
//! different jobs and were competing for the same file. Adding a flag should be a diff in one file
//! and a diff in the other, and separating them makes that visible instead of hiding it inside a
//! 2,000-line file.
//!
//! Nothing here is `pub(crate)`-only for taste: the enums are re-exported through `cli` so a call
//! site names `cli::Cmd` and never the module path. Splitting a module moves code without changing
//! a call site.

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "gesta", version, about = "Source control for AI agents")]
pub struct Cli {
    /// Print machine-readable JSON instead of text
    #[arg(long, global = true, conflicts_with = "quiet")]
    pub json: bool,
    /// Suppress stdout entirely; errors still go to stderr
    #[arg(long, global = true)]
    pub quiet: bool,
    /// Read from a remote server instead of the local repository (one of the read commands)
    ///
    // Field is not named `remote`: subcommands such as `git pull` have a positional with that id,
    // and clap treats a global arg and a positional sharing an id as the same argument.
    #[arg(long = "remote", global = true, value_name = "REMOTE")]
    pub from_remote: Option<String>,
    #[command(subcommand)]
    pub cmd: Cmd,
}

/// A depth of at least one, and git's own wording when it is not.
///
/// `git clone --depth 0` answers `fatal: depth 0 is not a positive number` and does nothing. A
/// separate function rather than clap's `range`, because the message is the part worth matching: a
/// caller migrating a script gets the sentence git gave them.
/// Validate `--strategy` in clap rather than in the handler, so a typo is refused by the same code
/// that prints the usage line and the exit code is the usage one.
pub fn merge_strategy(s: &str) -> Result<String, String> {
    match s {
        "merge" | "no-ff" | "ff-only" | "squash" => Ok(s.to_string()),
        other => Err(format!(
            "unknown merge strategy {:?}: expected merge, no-ff, ff-only or squash",
            other
        )),
    }
}

fn depth_at_least_one(s: &str) -> Result<usize, String> {
    let n: usize = s
        .parse()
        .map_err(|_| format!("depth {s} is not a positive number"))?;
    if n == 0 {
        return Err("depth 0 is not a positive number".to_string());
    }
    Ok(n)
}

#[derive(Subcommand)]
pub enum GitCmd {
    /// Read a git repository into this one
    Import {
        /// The git repository, or a directory inside it
        #[arg(default_value = ".")]
        path: String,
        /// Only paths under this prefix
        #[arg(long)]
        path_prefix: Option<String>,
        /// Take the newest N `refs/pull/*` refs as branches named `pull/<n>`
        #[arg(long, default_value_t = 0)]
        pulls: usize,
    },
    /// Write this repository out as a git repository git can read
    Export {
        /// Where to write it; created if missing
        path: String,
        /// One branch, or every branch when omitted
        #[arg(long)]
        branch: Option<String>,
    },
    /// Push branches to a git remote through the git binary
    Push {
        /// Any git remote: a URL, an ssh path, or a forge
        remote: String,
        #[arg(long)]
        branch: Option<String>,
    },
    /// Fetch branches from a git remote and import them
    Pull {
        /// Any git remote: a URL, an ssh path, or a forge
        remote: String,
        /// Only paths under this prefix
        #[arg(long)]
        path_prefix: Option<String>,
        /// Take the newest N `refs/pull/*/head` refs as branches named `pull/<n>`
        #[arg(long, default_value_t = 0)]
        pulls: usize,
    },
}

/// What `gesta mcp` does when it is not simply serving stdio.
#[derive(Subcommand)]
pub enum McpAction {
    /// Call one MCP tool from a shell, using the same dispatch as the server
    Call {
        /// Tool name, for example gesta_status
        tool: Option<String>,
        /// Tool arguments as one JSON object; defaults to {}
        input: Option<String>,
        /// List the tools and their schemas instead of calling one
        #[arg(long)]
        list: bool,
        /// Print the structured result as JSON instead of its text form
        #[arg(long)]
        json: bool,
    },
    /// Find a tool by a literal match on its name or description
    Search {
        /// Text to find
        term: String,
    },
}

#[derive(Subcommand)]
pub enum Cmd {
    /// Snapshot the working tree and commit it in one step, the way git spells it
    ///
    /// `changeset create` then `changeset commit` is two commands and an id to carry between them.
    /// Measured with an agent A/B: on `branch-and-land` the model typed `gesta commit -m` and spent
    /// its remaining turns finding out the verb is absent. The two-step form stays for a caller that
    /// wants to look at the snapshot before storing it.
    Commit {
        /// The message. Required, but optional in the parser so the refusal can carry an
        /// example: clap prints `Usage: gesta commit --message <MESSAGE>`, which is a shape and not
        /// a line a caller can copy.
        #[arg(short, long)]
        message: Option<String>,
        #[arg(long, default_value = "agent")]
        author: String,
    },
    /// Merge a branch into another, the way git spells it
    ///
    /// `branch merge` is where the code lives and it takes `--target main` as a default; this is the
    /// name a git user types. Measured with an agent A/B: after `switch` was added, the model still had
    /// to be told `gesta branch merge <source> --target <target>` in its system prompt, which is a fact
    /// git users get for free. One word, and the prompt hint is unnecessary.
    Merge {
        /// Branch to merge into the current one
        source: Option<String>,
        #[arg(long, default_value = "main")]
        target: String,
        #[arg(long, default_value = "agent")]
        author: String,
        /// How to land: merge, no-ff, ff-only or squash
        #[arg(long, value_parser = crate::cli::args::merge_strategy)]
        strategy: Option<String>,
    },
    /// Resolve a conflicted merge region by region on stdin
    ///
    /// Runs the merge, shows ours and theirs for each region, asks `o` or `t`, then lands the merge
    /// changeset with the choices. This is the terminal counterpart to the structured JSON conflict
    /// report an agent receives.
    ///
    /// Example: `gesta resolve feature --target main`
    Resolve {
        /// Branch being merged in
        source: String,
        #[arg(long, default_value = "main")]
        target: String,
        #[arg(long, default_value = "agent")]
        author: String,
    },
    /// Switch to a branch, the way git spells it
    ///
    /// `branch switch` is where the code lives; this is the name a git user types and the name a model
    /// reaches for. Measured on an agent A/B: the model wrote `gesta switch tidy`, got
    /// "unrecognized subcommand 'switch'" with a tip pointing at `stash`, and spent four of six turns
    /// on it. Every other command here follows git's word (`diff`, `restore`, `rebase`,
    /// `cherry-pick`, `bisect`, `revert`), so the missing one was an inconsistency rather than a
    /// design choice.
    Switch {
        /// Branch to check out. Defaults to a list of what is there, so a bare `switch` teaches instead
        /// of guessing.
        name: Option<String>,
    },
    /// Create a repository in the current directory
    Init {
        /// Create a bare repository with no working tree
        #[arg(long)]
        bare: bool,
    },
    /// Take over a git repository where it stands, and write commits back to it
    Attach {
        /// Directory holding the git repository (default: the current directory)
        #[arg(default_value = ".")]
        path: String,
    },
    /// Replace the author on existing changesets, for a push that already disclosed one
    Anonymise {
        /// Author string to replace. Repeat for several. With none, every changeset on the branch.
        #[arg(long = "author")]
        authors: Vec<String>,
        /// The author string to put in its place
        #[arg(long, default_value = "anonymous")]
        to: String,
        #[arg(long, default_value = "main")]
        branch: String,
        /// Report what would change without changing it
        #[arg(long)]
        dry_run: bool,
    },
    /// Show repository state and working-tree changes
    Status,
    /// Show changes not yet staged in a changeset (like git diff)
    Diff {
        /// Compare against this changeset instead of the branch head
        #[arg(long)]
        changeset: Option<String>,
        /// Compare from this revision (a branch, tag or changeset) to --to
        #[arg(long)]
        from: Option<String>,
        /// Compare to this revision. Defaults to the working tree
        #[arg(long)]
        to: Option<String>,
        /// Only report names
        #[arg(long)]
        name_only: bool,
    },
    /// List changesets, newest first
    Log {
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// One line per changeset
        #[arg(long)]
        oneline: bool,
        /// Only changesets whose author contains this text
        #[arg(long)]
        author: Option<String>,
        /// Only changesets whose message contains this text
        #[arg(long)]
        grep: Option<String>,
        /// Only changesets that touched this path, the way `git log -- <path>` asks
        #[arg(long)]
        path: Option<String>,
        /// A revset: a set expression over the history, for example `main..feature` or
        /// `branch:agent/* and not author:bot`
        #[arg(long)]
        revset: Option<String>,
        /// With --json, wrap the list in an object that names its schema
        #[arg(long)]
        envelope: bool,
    },
    /// Changeset operations
    Changeset {
        #[command(subcommand)]
        sub: ChangesetCmd,
    },
    /// Take, list and restore checkpoints: trees an agent can return to after its process dies
    Checkpoint {
        #[command(subcommand)]
        sub: CheckpointCmd,
    },
    /// Show which changeset introduced each line of a file
    Blame {
        file: Option<String>,
        /// Revision to attribute to the change before it, instead of itself. Repeat for several,
        /// or name a file of revisions. With none, .gesta-blame-ignore-revs at the root is read.
        #[arg(long = "ignore-rev")]
        ignore_rev: Vec<String>,
    },
    /// Show a derived value for a changeset, computing and caching missing ancestors first
    Derived {
        kind: Option<String>,
        changeset: Option<String>,
    },
    /// Show version history of a file
    History { file: Option<String> },
    /// Find the common ancestor of two revisions
    MergeBase {
        a: Option<String>,
        b: Option<String>,
    },
    /// Show a file as of a changeset or branch
    Show {
        /// Path, optionally as `rev:path`
        spec: Option<String>,
        /// Print a JSON object instead of the file's bytes. A binary body is base64, and `binary`
        /// says so, because a terminal writes raw bytes without a word about what they are.
        #[arg(long)]
        json: bool,
    },
    /// List the files a revision holds
    Ls {
        /// A branch, a tag or a changeset; the working branch when omitted
        rev: Option<String>,
        /// Only paths under this prefix
        #[arg(long)]
        path: Option<String>,
        /// Print the content hash beside each path
        #[arg(long)]
        long: bool,
    },
    /// Write a changeset as a patch a mail client can carry and `git apply` can read
    #[command(name = "format-patch")]
    FormatPatch {
        /// The changeset to write out
        changeset: Option<String>,
    },
    /// Name a changeset after the nearest tag, the way `git describe` does
    Describe {
        /// A branch, a tag or a changeset; the working branch when omitted
        rev: Option<String>,
    },
    /// Write a revision out as a tar archive, the way `git archive` does
    Archive {
        /// A branch, a tag or a changeset; the working branch when omitted
        rev: Option<String>,
        /// Where to write it; stdout when omitted, so `| tar xf -` works
        #[arg(long, short)]
        output: Option<String>,
    },
    /// Import from or export to a git repository, without calling git
    Git {
        #[command(subcommand)]
        sub: GitCmd,
    },
    /// Everything a session needs before its first edit, in one call
    Guide,
    /// Show a compact repository snapshot, and what needs attention before the next edit
    Brief {
        /// Print the object instead of a short summary
        #[arg(long)]
        json: bool,
        /// Do the safe part: commit snapshots that match the disk, drop ones it moved past
        #[arg(long)]
        fix: bool,
        /// With --fix, set uncommitted work aside as a stash instead of refusing it
        #[arg(long, requires = "fix")]
        stash: bool,
    },
    /// Search the working tree, or every version in the history
    Grep {
        /// Text to find
        pattern: Option<String>,
        /// Search every recorded version instead of the files on disk
        #[arg(long)]
        history: bool,
        #[arg(long)]
        ignore_case: bool,
        /// Match whole words only
        #[arg(long)]
        word: bool,
        /// Read the pattern as a regular expression
        #[arg(long)]
        regex: bool,
        /// Only paths starting with this prefix
        #[arg(long)]
        path: Option<String>,
        /// How many versions to read when searching history
        #[arg(long, default_value_t = 5000)]
        limit: i64,
        /// Print `path:line` only, for piping into another tool
        #[arg(long)]
        files_with_matches: bool,
        /// Cut each matching line to this many characters. Zero keeps lines whole.
        #[arg(long = "max-line", default_value_t = 0)]
        max_line: usize,
    },
    /// Write files back to disk from a changeset
    Checkout {
        /// A file to write back, or `.` for everything on the branch. Defaults to `.`, because
        /// writing the branch out is the reason the command exists and it cannot lose work that
        /// was never committed - the branch already holds it
        file: Option<String>,
        #[arg(long)]
        changeset: Option<String>,
    },
    /// Discard uncommitted changes (like git restore)
    Restore {
        /// File to put back, or `.` for the whole working tree. Required on purpose: with no
        /// argument this command would discard everything uncommitted, and a safety net that
        /// fires on a typo is not a safety net
        file: Option<String>,
    },
    /// Delete files the repository does not track, the way git spells it
    ///
    /// `status` reports these as "new files", `restore .` puts tracked content back, but nothing here
    /// removed them: a tree full of build output had to be cleaned by hand. Defaults to a dry run
    /// because the command is destructive and irreversible - git chose the same default for the same
    /// reason, and `--force` is the same word git uses to mean "yes, actually".
    Clean {
        /// Also delete files the ignore rules would have hidden. Git spells this `-x`; `status` never
        /// reports them, so removing them needs asking for them by name.
        #[arg(long)]
        ignored: bool,
        /// Delete for real. Without this the command lists what it would remove and deletes nothing.
        #[arg(long)]
        force: bool,
        /// Limit to one path or directory instead of the whole tree
        path: Option<String>,
    },
    /// Which branch a changeset sits on, and how far back, the way git spells it
    ///
    /// `log` shows history forwards; this answers the other direction. "Which branch is this change on,
    /// and how many changesets deep" has no answer today except reading `log` on every branch and
    /// comparing, which is the kind of question that gets answered wrong by hand.
    NameRev {
        /// Changeset, branch, tag or HEAD. Defaults to HEAD, like git.
        rev: Option<String>,
    },
    /// How many changesets each author made, the way git spells it
    ///
    /// The first question a team report asks. Answering it today means `log --json` and counting by
    /// hand, which is a JSON parse per reader and a place to get the count wrong.
    Shortlog {
        /// Limit to changesets whose message contains this text
        #[arg(long)]
        grep: Option<String>,
        /// Count a range of history instead of the whole repository
        #[arg(long)]
        range: Option<String>,
    },
    /// Where every ref pointed after each operation, the way git spells it
    ///
    /// `ops` lists what happened; this lists what it did to the refs. The snapshot has been stored on
    /// every recorded operation since undo was written, and nothing read it: recovering a lost commit
    /// meant reading the SQLite file by hand. `git reflog` answers the same question with the same
    /// shape, so the name and the columns are git's.
    Reflog {
        /// How many entries, newest first
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Only entries where this ref moved
        ref_name: Option<String>,
    },
    /// Encrypt or decrypt the store at rest. The passphrase comes from GESTA_STORE_PASSPHRASE
    Store {
        #[command(subcommand)]
        sub: StoreCmd,
    },
    /// Write the whole repository to one file: every branch, tag and blame range
    Backup {
        /// Destination file. Replaced if it exists
        dest: Option<String>,
        #[arg(long)]
        json_backup: bool,
    },
    /// Encrypted backups to an S3 bucket, and back
    BackupRemote {
        #[command(subcommand)]
        sub: BackupRemoteCmd,
    },
    /// Check a backup file without touching the repository
    VerifyBackup {
        /// The backup file
        file: Option<String>,
    },
    /// Replace this repository with the one in a backup file
    RestoreRepo {
        /// The backup file
        file: Option<String>,
        /// Required. A restore replaces the store, so it refuses without this and asks nothing:
        /// read the counts it prints back, then run it again with --yes
        #[arg(long)]
        yes: bool,
    },
    /// Replay this branch's changesets onto another point
    Rebase {
        /// Branch or changeset to replay onto. Not needed with --continue or
        /// --abort, which work from the saved state.
        onto: Option<String>,
        /// Branch to rebase. Defaults to the current branch.
        #[arg(long)]
        branch: Option<String>,
        #[arg(long, default_value = "agent")]
        author: String,
        /// Finish a stopped rebase using what is on disk
        #[arg(long)]
        continue_: bool,
        /// Put the branch back where the rebase started
        #[arg(long = "abort")]
        abort: bool,
    },
    /// Apply the change one changeset made onto the current branch
    CherryPick {
        /// Changeset id, tag, or branch name
        source: Option<String>,
        /// Branch to apply onto. Defaults to the current branch.
        #[arg(long)]
        onto: Option<String>,
        #[arg(long, default_value = "agent")]
        author: String,
    },
    /// Search the history for the changeset that introduced a fault
    Bisect {
        #[command(subcommand)]
        sub: BisectCmd,
    },
    /// Manage paths that point at other repositories
    Sub {
        #[command(subcommand)]
        sub: SubCmd,
    },
    /// Save the working tree aside and reset it to the head
    Stash {
        /// A subcommand; with none, `save`, as `git stash` itself does
        #[command(subcommand)]
        sub: Option<StashCmd>,
    },
    /// Manage hooks that run before and after a commit
    Hook {
        #[command(subcommand)]
        sub: HookCmd,
    },
    /// Undo the last operation (like git reset but reversible both ways)
    Undo {
        /// Undo the log entry but leave the files on disk exactly as they are, the way a soft
        /// reset does: undo a commit and keep its change, ready to be committed differently
        #[arg(long)]
        keep: bool,
    },
    /// Put back the most recently undone operation
    Redo,
    /// Undo the effect of one changeset by recording a new one
    Revert {
        id: Option<String>,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long, default_value = "agent")]
        author: String,
    },
    /// Show the operation log
    Ops {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Tag a changeset
    Tag {
        /// Name of the tag. Omit it with --list.
        name: Option<String>,
        /// Revision to tag: a changeset, a branch or another tag. Defaults to the branch head.
        #[arg(long)]
        changeset: Option<String>,
        #[arg(long)]
        list: bool,
        /// Move the tag if it already exists, instead of refusing
        #[arg(long)]
        force: bool,
        /// Sign the tag's name and target with the Ed25519 signing key
        #[arg(long)]
        sign: bool,
        /// Private key to sign with; defaults to ~/.gesta/signing.key
        #[arg(long)]
        key: Option<String>,
        /// Check the stored signature instead of writing the tag
        #[arg(long)]
        verify: bool,
        /// Public key to verify against, hex; defaults to the active key of this repository
        #[arg(long)]
        public: Option<String>,
    },
    /// Branch operations
    Branch {
        #[command(subcommand)]
        sub: BranchCmd,
    },
    /// Annotations attached to a changeset, kept apart from it
    Notes {
        #[command(subcommand)]
        sub: NotesCmd,
    },
    /// Additional working trees that share this repository's store
    Worktree {
        #[command(subcommand)]
        sub: WorktreeCmd,
    },
    /// Remote operations (push, pull, clone, replicate)
    Remote {
        #[command(subcommand)]
        sub: RemoteCmd,
    },
    /// Push to a forge (GitHub, GitLab, Gitea, Gitee) without the git binary
    Forge {
        #[command(subcommand)]
        sub: ForgeCmd,
    },
    /// Manage stored credentials for remotes
    Secret {
        #[command(subcommand)]
        sub: SecretCmd,
    },
    /// Check out one revision's files through the object cache, without fetching history
    ///
    /// The client asks the remote for one subtree, then fetches only the blobs whose hashes are
    /// missing from `.gesta/cache/objects`. No changesets are downloaded, so a sparse checkout in
    /// CI pays for the files it writes rather than for the repository.
    FetchTree {
        /// A branch, a tag or a changeset
        rev: Option<String>,
        /// Only paths under this prefix
        #[arg(long)]
        path: Option<String>,
        /// Directory to write the files into
        #[arg(long)]
        dest: Option<String>,
        /// Bearer token, when the remote requires one
        #[arg(long)]
        token: Option<String>,
    },
    /// Fetch one object by its hash, through a cache, instead of the whole bundle
    ///
    /// An object is the unit a lazy reader needs: immutable, content addressed, and safe to
    /// keep. The second call for the same id answers from `.gesta/cache/objects` and moves no
    /// bytes at all.
    FetchObject {
        /// The 64-hex id of the object, which is the hash of its contents
        id: Option<String>,
        /// Base URL of the remote, for example http://127.0.0.1:8787
        #[arg(long)]
        remote: Option<String>,
        /// Bearer token, when the remote requires one
        #[arg(long)]
        token: Option<String>,
    },
    /// Land branches in the order they were queued
    ///
    /// `land` protects one landing from another; the queue protects a series. Entries land from
    /// the front, and the first one that cannot land stops the rest instead of being skipped.
    Queue {
        #[command(subcommand)]
        sub: QueueCmd,
    },
    /// Land a branch onto a target, refusing if the target moved since it was read
    Land {
        /// Branch whose changes are being landed
        source: Option<String>,
        /// Branch being landed onto
        #[arg(long, default_value = "main")]
        onto: String,
        /// The head read before the merge, which the write must still find
        #[arg(long)]
        expect: Option<String>,
        #[arg(long, default_value = "agent")]
        author: String,
    },
    /// Which merge brought a changeset into a branch, and when
    ///
    /// Answers "was this landed, and where" from the recorded generations when it can and from a
    /// walk of the first-parent chain when it cannot. Not finding it is an answer, not an error:
    /// work that was never landed reads as such.
    Landed {
        /// The changeset to look for
        changeset: Option<String>,
        /// The branch it should be on
        #[arg(long, default_value = "main")]
        branch: String,
        /// Print machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Show a stack of changesets step by step, with a risk read on each
    Review {
        /// Start after this revision; everything after it is shown
        #[arg(long)]
        from: Option<String>,
        /// End at this revision. Defaults to the branch head
        #[arg(long)]
        to: Option<String>,
        /// Show only steps at this band or above: low, medium, high
        #[arg(long)]
        min_risk: Option<String>,
    },
    /// Run an MCP server on stdio, or call one of its tools
    Mcp {
        /// Optional action; without one, serve stdio
        #[command(subcommand)]
        action: Option<McpAction>,
    },
    /// Serve this repository over HTTP
    Serve {
        #[arg(long, default_value = "127.0.0.1")]
        bind: String,
        #[arg(long, default_value_t = 8787)]
        port: u16,
        /// Serve the git protocol on stdin and stdout, for an sshd forced command
        ///
        /// The client's `git-upload-pack '<path>'` arrives in SSH_ORIGINAL_COMMAND, the same way
        /// `git-shell` reads it. The path must resolve to the repository this command was started
        /// in; anything else is refused. `--bind`, `--port` and `--tls` do not apply.
        #[arg(long)]
        stdio: bool,
        /// Serve reads only, refusing every write
        ///
        /// For a replica of a primary. A replica that accepted a write would diverge with no merge
        /// protocol behind it, so the refusal is in the route table, not in a document.
        #[arg(long)]
        read_only: bool,
        /// Serve over TLS. Give `self-signed` to generate a certificate, or the
        /// path to a PEM certificate.
        #[arg(long)]
        tls: Option<String>,
        /// Private key for `--tls`, required when the certificate is given as a
        /// path. Ignored for `self-signed`.
        #[arg(long)]
        key: Option<String>,
        /// Directory whose immediate subdirectories are repositories to serve under `/<name>/`
        ///
        /// Each repository keeps its own `.gesta/auth`, audit log and audit forwarder. The root
        /// repository in the current directory is not used in this mode. Plain HTTP only.
        #[arg(long)]
        repos: Option<String>,
    },
    /// Watch the working tree and record changed paths, so `status` can skip the walk
    ///
    /// Runs in the foreground until interrupted. Linux only: it uses inotify.
    Watch,
    /// Present a branch as a read-only drive or directory, without checking it out
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    Mount {
        /// Where to mount: a drive letter or a directory on Windows, a directory on Linux
        #[arg(
            long_help = "Optional here so the missing form can carry an example instead of a bare \
                         `required arguments were not provided` from clap.",
            required = false
        )]
        target: Option<String>,
        /// Branch to show; defaults to the current one
        #[arg(long)]
        branch: Option<String>,
        /// Which driver: `fuse` or `nfs`
        ///
        /// Default is the platform's own: FUSE on Linux and Windows, NFS on macOS where FUSE needs a
        /// kernel extension. `--via nfs` works on both unices and is how the NFS path is tested on a
        /// runner that is free to schedule.
        #[arg(long)]
        via: Option<String>,
        /// Serve a revision from this URL without cloning it first; objects are fetched on read
        /// and cached under `.gesta/cache/objects` of the current repository (or current directory)
        #[arg(long)]
        remote: Option<String>,
        /// Token for `--remote`
        #[arg(long)]
        token: Option<String>,
    },
    /// Limit the working tree to a set of paths
    Sparse {
        #[command(subcommand)]
        sub: SparseCmd,
    },
    /// Remove unreachable objects and vacuum the database
    Gc {
        /// Pack and vacuum even when the store is on the `large` profile
        #[arg(long)]
        inline: bool,
    },
    /// Manage the key that signs changesets
    Key {
        #[command(subcommand)]
        sub: KeyCmd,
    },
    /// Check a changeset's signature against a public key
    Verify {
        /// Changeset id, or the current branch head when omitted
        id: Option<String>,
        /// The public key to check against, hex. Defaults to the one recorded with it.
        #[arg(long)]
        key: Option<String>,
    },
    /// Verify repository integrity
    Fsck {
        /// Delete objects nothing references
        #[arg(long)]
        prune: bool,
        /// Also compare the working tree with the head. Off by default because it reads
        /// every tracked file.
        #[arg(long)]
        worktree: bool,
        /// Re-read every object and hash it, to prove the content matches its name.
        ///
        /// Off by default, and that is the point. On a 20,000-object store this step is the whole cost
        /// of `fsck` - measured 8,310 ms with it and 210 ms without - which is why nobody ran a
        /// command that only answers "is this store sound" when it takes that long. The cheap half
        /// answers the question people actually ask day to day: is anything referenced that is not
        /// here. `--prune` refuses without this flag, because deleting on the strength of a check that
        /// never read the content is how a store loses the objects it was supposed to keep.
        #[arg(long)]
        verify: bool,
    },
    /// Report storage statistics
    Stats,
    /// Manage git submodules
    Submodule {
        #[command(subcommand)]
        sub: SubmoduleCmd,
    },
    /// Ignore patterns
    Ignore {
        #[command(subcommand)]
        sub: IgnoreCmd,
    },
}

#[derive(Subcommand)]
pub enum CheckpointCmd {
    /// Record the working tree where it stands, without touching it
    Save {
        /// Why this checkpoint was taken
        #[arg(short, long, default_value = "")]
        note: String,
        /// Which agent session it belongs to. Defaults to GESTA_SESSION when that is set.
        #[arg(long)]
        session: Option<String>,
    },
    /// List checkpoints, newest first
    List {
        #[arg(long)]
        session: Option<String>,
    },
    /// Write a checkpoint's tree back to disk, without moving the branch
    Restore { id: i64 },
}

#[derive(Subcommand)]
pub enum ChangesetCmd {
    /// Snapshot the working tree as a pending changeset
    Create {
        message: String,
        #[arg(long, default_value = "agent")]
        author: String,
        /// Limit the snapshot to these paths. Repeat to name more. Without it the snapshot is the
        /// whole tree, which is what one person wants and what two agents in one checkout cannot
        /// share: each would record the other's work as its own.
        #[arg(long = "path", value_name = "PATH")]
        paths: Vec<String>,
        /// Record only these hunks of a file, PATH:NUMBER, as `diff` numbers them. Repeat to name
        /// more. The file stays as it is on disk, so the hunks left out are still uncommitted: that
        /// is what lets one finished edit be recorded while a second one waits.
        #[arg(long = "hunk", value_name = "PATH:NUMBER")]
        hunks: Vec<String>,
        /// Which session produced this change, so the reasoning stays attached.
        /// Defaults to GESTA_SESSION when that is set.
        #[arg(long)]
        session: Option<String>,
        /// Why the change was made, in one line
        #[arg(long)]
        intent: Option<String>,
        /// Commit the changeset as soon as it is made, so a caller that has nothing to review does
        /// not need a second command. Two commands is what a person wants (make, look, then commit);
        /// one command is what a program wants, and an agent pays for the second turn in tokens.
        /// Measured: `git` finished a first-commit task in 1 turn while gesta needed 5, and the
        /// difference showed up as 7.8x the tokens per solve.
        #[arg(long)]
        commit: bool,
    },
    /// Commit a pending changeset onto the current branch
    /// Commit a pending changeset onto the current branch. With no id, commits the only pending
    /// one, and lists them when there are several.
    Commit { id: Option<String> },
    /// Commit all pending changesets up to and including this one
    Apply { id: String },
    /// Commit every pending changeset in creation order
    CommitAll,
    /// Show what a changeset changed
    Diff { id: String },
    /// List pending changesets
    List,
    /// Sign a pending changeset with the local key
    Sign {
        id: String,
        /// Where the signing key lives; defaults to ~/.gesta/signing.key
        #[arg(long)]
        key: Option<String>,
    },
    /// Sign off a changeset so it may be pushed to a protected branch
    ///
    /// The approval names who signed it, and a protected branch refuses a push whose only approval is
    /// from the credential doing the pushing.
    Approve {
        id: String,
        /// Who is signing off. A reviewer's name, not the author's.
        #[arg(long, default_value = "reviewer")]
        by: String,
    },
    /// Show who has signed off on a changeset
    Approvals { id: String },
    /// Find the changeset that holds a given git commit
    ///
    /// A commit imported from git has a changeset id of its own, and the two names are not derivable
    /// from one another. Naming the changeset for a commit therefore needs this lookup.
    Find {
        /// The git commit id, full or abbreviated
        #[arg(long)]
        commit: String,
    },
}

#[derive(Subcommand)]
pub enum BisectCmd {
    /// Begin a search between a known good and a known bad changeset
    Start {
        good: String,
        bad: String,
    },
    /// Report the changeset under test as good, or as bad
    Good,
    Bad,
    /// Drive the search by running a command at each candidate
    ///
    /// Exit 0 means good, any other exit means bad, and 125 skips a candidate that cannot be tested.
    Run {
        /// Command to run at each candidate; its exit code is the answer
        command: String,
    },
    /// Show the state of the search
    Status,
    /// Abandon the search and put the working tree back
    Cancel,
}

/// Encrypting the live store at rest with SQLCipher, and turning that off again.
#[derive(Subcommand)]
pub enum StoreCmd {
    /// Encrypt the store with the passphrase. Every command afterwards needs GESTA_STORE_PASSPHRASE
    Encrypt,
    /// Convert the store back to a plaintext SQLite file
    Decrypt,
    /// Print whether the store is encrypted
    Status,
    /// Turn the large-repository profile on or off. Without an argument, print the current profile
    ///
    /// One switch instead of ten settings: `large` keeps heavy maintenance out of the foreground,
    /// packs loose objects at the end of `gc`, and leaves glob patterns off the hot path. `default`
    /// puts a store back to the plain behaviour.
    Profile {
        /// `large` or `default`
        name: Option<String>,
    },
}

/// Moving an encrypted backup off the machine the repository lives on.
///
/// A backup on the same disk as the store protects against a bad commit and not against a dead disk,
/// which is the failure it most needs to survive.
#[derive(Subcommand)]
pub enum BackupRemoteCmd {
    /// Snapshot, seal and upload
    Push {
        /// S3 prefix, e.g. `backups`
        #[arg(long, default_value = "backups")]
        prefix: String,
        /// Keeps the newest N and deletes the rest
        #[arg(long, default_value_t = 7)]
        keep: usize,
        /// Passphrase the backup is sealed with. Read from GESTA_BACKUP_PASSPHRASE when omitted
        #[arg(long)]
        passphrase: Option<String>,
        #[arg(long)]
        json_remote: bool,
    },
    /// List what is in the bucket
    List {
        #[arg(long, default_value = "backups")]
        prefix: String,
        #[arg(long)]
        json_remote: bool,
    },
    /// Download, unseal and restore
    Pull {
        /// The key to restore, or `latest`
        key: String,
        #[arg(long, default_value = "backups")]
        prefix: String,
        #[arg(long)]
        passphrase: Option<String>,
        /// Skip the question. Without it, restoring asks first because it replaces the store
        #[arg(long)]
        yes: bool,
    },
    /// Delete everything past the newest N
    Prune {
        #[arg(long, default_value = "backups")]
        prefix: String,
        #[arg(long, default_value_t = 7)]
        keep: usize,
    },
    /// Check that a backup in the bucket still unseals and verifies, without restoring it
    ///
    /// A backup nobody has read back is a hope. This downloads the key (or the newest), unseals it
    /// and runs the same integrity questions `restore-repo` runs before it would replace anything.
    Verify {
        /// The key to check, or `latest`
        #[arg(default_value = "latest")]
        key: String,
        #[arg(long, default_value = "backups")]
        prefix: String,
        #[arg(long)]
        passphrase: Option<String>,
        #[arg(long)]
        json_remote: bool,
    },
}

#[derive(Subcommand)]
pub enum SubCmd {
    /// Record a path as a subrepository
    Add {
        path: String,
        /// Where the child repository lives
        remote: String,
    },
    /// Show the subrepositories and what each is pinned to
    List,
    /// Pin a subrepository to the child's current head
    Pin { path: String },
    /// Stop tracking a path as a subrepository
    Remove { path: String },
}

#[derive(Subcommand)]
pub enum SubmoduleCmd {
    /// Add a submodule from a remote URL
    Add {
        /// Path where the submodule will be checked out
        path: String,
        /// Remote URL to clone from
        url: String,
        /// Branch to track (optional)
        #[arg(long)]
        branch: Option<String>,
    },
    /// Initialize submodules: clone missing ones at their pinned commit
    Init,
    /// Update submodules to their pinned commit
    Update,
    /// Show status of submodules
    Status,
    /// Sync submodule URLs from .gitmodules to the local config
    Sync,
}
#[derive(Subcommand)]
pub enum StashCmd {
    /// Save the working tree aside and reset it to the head
    Save {
        #[arg(long, default_value = "wip")]
        message: String,
        #[arg(long, default_value = "agent")]
        author: String,
        /// Stash only these paths, leaving everything else in place
        ///
        /// Repeat the flag to name several. This is the whole-file form: a caller that knows which
        /// files to set aside says so. To keep part of one file, use `--hunk`.
        #[arg(long = "path")]
        paths: Vec<String>,
        /// Stash one hunk of a file, as `path:number` where the number comes from `gesta diff`
        ///
        /// Repeat the flag to name several, in one file or across files. This is the case `--path`
        /// cannot express: two unrelated edits in one file, one finished and one an experiment.
        #[arg(long = "hunk")]
        hunks: Vec<String>,
        /// Ask about each hunk on stdin instead of naming it with --hunk
        ///
        /// `y` takes it, `n` leaves it, `a` takes the rest, `q` stops. The preview is printed to
        /// stderr so `--json` stays a document on stdout.
        #[arg(long)]
        interactive: bool,
    },
    /// List saved stashes, newest first
    List,
    /// Write the newest stash back, or a chosen one by id
    Pop {
        #[arg(long)]
        id: Option<i64>,
    },
    /// Delete a stash without applying it
    Drop {
        #[arg(long)]
        id: Option<i64>,
    },
}

#[derive(Subcommand)]
pub enum HookCmd {
    /// List the hooks and whether each one is installed
    List,
    /// Write a hook from a file or from standard input
    Install {
        name: String,
        /// Path to a script. Without it, the body is read from standard input.
        #[arg(long)]
        file: Option<String>,
    },
    /// Remove a hook
    Remove { name: String },
    /// Show each hook and whether it changed since it was installed
    Status {
        /// Answer as JSON
        #[arg(long)]
        json_status: bool,
    },
}

#[derive(Subcommand)]
pub enum SparseCmd {
    /// Set the working set and check those paths out
    Set {
        patterns: Vec<String>,
        /// Delete the files outside the scope from disk.
        ///
        /// Off by default: a file outside the scope may hold work that was never committed, and a
        /// narrow checkout is not a licence to delete it. With this flag the tree really shrinks,
        /// which is the reason to use a sparse checkout at all - a 2 module scope of a 100,000
        /// file monorepo left 96,000 files and 377 MB on disk without it.
        #[arg(long)]
        prune: bool,
    },
    /// Show the current working set
    List,
    /// Return to a full checkout
    Clear,
}

#[derive(Subcommand)]
pub enum NotesCmd {
    /// Attach a note to a changeset, replacing any note it already carries
    Add {
        /// The changeset the note belongs to
        changeset: String,
        /// The text of the note
        #[arg(short, long)]
        message: String,
    },
    /// Print the note a changeset carries
    Show { changeset: String },
    /// Drop the note a changeset carries, leaving the changeset alone
    Remove { changeset: String },
}

#[derive(Subcommand)]
pub enum WorktreeCmd {
    /// Add a working tree on another branch
    Add {
        /// Where to put it; created if missing
        path: Option<String>,
        /// The branch to check out there
        branch: Option<String>,
    },
    /// List the working trees of this repository
    List,
    /// Remove a working tree, leaving its store alone
    Remove {
        /// The working tree to remove
        path: Option<String>,
        /// Remove it even though it holds uncommitted work
        ///
        /// Without this, a tree with edits that are not in a changeset is refused: those edits exist
        /// only on disk, and removing the directory deletes the only copy with no way back.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
pub enum BranchCmd {
    Create {
        name: Option<String>,
        #[arg(long, default_value = "main")]
        from: String,
    },
    List,
    Switch {
        name: Option<String>,
    },
    Delete {
        name: Option<String>,
    },
    Merge {
        source: Option<String>,
        #[arg(long, default_value = "main")]
        target: String,
        #[arg(long, default_value = "agent")]
        author: String,
        /// How to land: merge, no-ff, ff-only or squash
        #[arg(long, value_parser = crate::cli::args::merge_strategy)]
        strategy: Option<String>,
    },
    Info {
        name: Option<String>,
    },
    /// Protect a branch so a push to it needs a sign-off from another credential
    Protect {
        name: String,
        /// Remove the protection instead of adding it
        #[arg(long)]
        unset: bool,
    },
    /// Report what a merge would conflict on, without touching anything
    Conflicts {
        source: String,
        #[arg(long, default_value = "main")]
        target: String,
    },
}

#[derive(Subcommand)]
pub enum SecretCmd {
    /// Ask for a passphrase and create the encrypted store
    Init,
    /// Set one entry; the value is read from the terminal, never from an argument
    Set {
        /// Entry name, for example s3.e2.access_key
        name: String,
    },
    /// List entry names. Values are never printed.
    List,
    /// Remove one entry
    Remove { name: String },
    /// Look for anything that looks like a credential
    Scan {
        /// Read every stored version, so a secret that was deleted still shows up
        #[arg(long)]
        history: bool,
        /// Machine readable
        #[arg(long = "json")]
        json_scan: bool,
    },
}

#[derive(Subcommand)]
pub enum KeyCmd {
    /// Create a signing key, refusing to overwrite one that exists
    Generate {
        /// Where to write it; defaults to ~/.gesta/signing.key
        #[arg(long)]
        path: Option<String>,
    },
    /// Replace the active signing key, archiving the old one instead of deleting it
    ///
    /// A signature names the public key it was made with, so nothing has to be re-signed. The old
    /// private key is kept because a disputed signature is worth being able to check by hand.
    Rotate {
        /// Where to write the new key; defaults to the one in use
        #[arg(long)]
        path: Option<String>,
        /// Report what would happen without touching a file
        #[arg(long)]
        dry_run: bool,
    },
    /// Show the keys this repository has used and which one is active
    List,
}

#[derive(Subcommand)]
pub enum ForgeCmd {
    /// Fetch a branch from a remote, whether it speaks this tool's bundle route or Git's protocol
    ///
    /// It asks for `/v1/bundle` first, and speaks `git-upload-pack` when that route is not there. So
    /// it reads from another gesta server and from any Git host - GitHub, GitLab, Gitea, Gitee, a bare
    /// repository behind nginx - and the caller does not have to know which is on the other end.
    ///
    /// Tags come with the branch. A tag whose commit is not an ancestor of the fetched branch does
    /// not travel, which is the same rule `git clone --branch` follows: those tags live on release
    /// branches this branch never merged.
    Pull {
        /// The repository URL, without a trailing slash: http://host:port
        url: String,
        /// The branch to fetch
        #[arg(default_value = "main")]
        branch: String,
        /// A token the server accepts. Falls back to GESTA_FORGE_TOKEN.
        #[arg(long)]
        token: Option<String>,
        /// The name to record this remote under locally
        #[arg(long, default_value = "forge")]
        remote: String,
        /// The author recorded on changesets the merge arrives through
        #[arg(long, default_value = "forge")]
        author: String,
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
    /// Push one branch to a forge over the git smart HTTP protocol
    Push {
        /// The repository URL, without a trailing slash: https://github.com/owner/repo
        url: String,
        /// The branch to push
        #[arg(default_value = "main")]
        branch: String,
        /// The ref name on the remote
        #[arg(long, default_value = "refs/heads/main")]
        remote_ref: String,
        /// Push every branch, each to a ref of the same name, in one request
        ///
        /// One command carrying several refs is what `git push --all` sends, and it is one pack. A
        /// branch the remote already has at the same commit is skipped rather than sent again.
        #[arg(long)]
        all: bool,
        /// Allow a non-fast-forward update, as `git push --force` does
        ///
        /// By default a push whose new tip is not a descendant of the remote's tip is refused
        /// before anything is sent. The remote cannot enforce this itself: the receive-pack
        /// protocol has no force bit, so the decision belongs to the client.
        #[arg(long)]
        force: bool,
        /// A token with write access. Falls back to GESTA_FORGE_TOKEN.
        #[arg(long)]
        token: Option<String>,
        /// The username paired with the token. GitHub, Gitea and Gitee ignore it; GitLab wants oauth2.
        #[arg(long, default_value = "x-access-token")]
        user: String,
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
    /// Open, list or read a pull request on the forge
    Pr {
        #[command(subcommand)]
        sub: ForgePrCmd,
    },
    /// Report the forge's CI checks for a commit or a pull request
    Ci {
        /// Repository URL, for example https://github.com/owner/repo
        url: String,
        /// Commit to report
        #[arg(long)]
        sha: Option<String>,
        /// Pull request whose head commit to report
        #[arg(long)]
        pr: Option<i64>,
        /// A token. Falls back to GESTA_FORGE_TOKEN.
        #[arg(long)]
        token: Option<String>,
        /// REST base, for GitHub Enterprise or a test server
        #[arg(long)]
        api: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Show what the forge enforces on a branch
    Protection {
        /// Repository URL, for example https://github.com/owner/repo
        url: String,
        #[arg(long, default_value = "main")]
        branch: String,
        /// A token. Falls back to GESTA_FORGE_TOKEN.
        #[arg(long)]
        token: Option<String>,
        /// REST base, for GitHub Enterprise or a test server
        #[arg(long)]
        api: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

/// The pull request calls: one write, two reads.
#[derive(Subcommand)]
pub enum ForgePrCmd {
    /// Open a pull request
    Create {
        /// Repository URL, for example https://github.com/owner/repo
        url: String,
        #[arg(long)]
        title: String,
        /// Branch the changes live on, as the forge knows it
        #[arg(long)]
        head: String,
        #[arg(long, default_value = "main")]
        base: String,
        #[arg(long, default_value = "")]
        body: String,
        #[arg(long)]
        draft: bool,
        /// A token. Falls back to GESTA_FORGE_TOKEN.
        #[arg(long)]
        token: Option<String>,
        /// REST base, for GitHub Enterprise or a test server
        #[arg(long)]
        api: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// List pull requests
    List {
        /// Repository URL, for example https://github.com/owner/repo
        url: String,
        #[arg(long, default_value = "open")]
        state: String,
        #[arg(long, default_value_t = 30)]
        limit: usize,
        /// A token. Falls back to GESTA_FORGE_TOKEN.
        #[arg(long)]
        token: Option<String>,
        /// REST base, for GitHub Enterprise or a test server
        #[arg(long)]
        api: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Read one pull request
    View {
        /// Repository URL, for example https://github.com/owner/repo
        url: String,
        number: i64,
        /// A token. Falls back to GESTA_FORGE_TOKEN.
        #[arg(long)]
        token: Option<String>,
        /// REST base, for GitHub Enterprise or a test server
        #[arg(long)]
        api: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum RemoteCmd {
    Add {
        name: String,
        url: String,
        /// Token the server requires, stored with the remote.
        #[arg(long)]
        token: Option<String>,
        /// SHA-256 fingerprint of the server certificate, for a self-signed one.
        #[arg(long)]
        pin: Option<String>,
    },
    List,
    /// Manage access tokens for serving over HTTP
    Token {
        #[command(subcommand)]
        sub: TokenCmd,
    },
    /// List the branches a remote holds, for remotes that can be asked
    Ls {
        #[arg(default_value = "origin")]
        remote: String,
    },
    /// Extend the history of a shallow clone by taking older changesets
    Deepen {
        #[arg(long)]
        depth: Option<usize>,
        /// Take everything, removing the shallow boundary
        #[arg(long)]
        unshallow: bool,
        #[arg(long, default_value = "origin")]
        remote: String,
        #[arg(long, default_value = "main")]
        branch: String,
        /// Only report what would be fetched
        #[arg(long)]
        dry_run: bool,
    },
    /// Say what a push would send, without sending it
    Inspect {
        #[arg(default_value = "origin")]
        remote: String,
        #[arg(long, default_value = "main")]
        branch: String,
        /// Answer as JSON
        #[arg(long)]
        json_inspect: bool,
        /// Exit non-zero when the payload would carry author identities
        #[arg(long)]
        check_identity: bool,
    },
    /// Send this repository's branch to a remote
    Push {
        #[arg(default_value = "origin")]
        remote: String,
        /// The branch to send; the one you are on when omitted
        #[arg(long)]
        branch: Option<String>,
    },
    /// Fetch a remote branch without touching the working tree
    ///
    /// Downloads objects from the remote and records them in the local store, updating
    /// remote-tracking refs, but does not check out or merge anything. Use `gesta remote merge`
    /// afterwards to integrate the fetched changes.
    Fetch {
        #[arg(default_value = "origin")]
        remote: String,
        #[arg(long, default_value = "main")]
        branch: String,
    },
    /// Follow a remote branch forever, so this store answers reads from a copy
    ///
    /// The read-only half of replication: this store holds the same objects and serves the same
    /// answers, and never writes upstream. Run it beside the server, not instead of it.
    Replicate {
        #[arg(default_value = "origin")]
        remote: String,
        #[arg(long, default_value = "main")]
        branch: String,
        /// Seconds to wait between rounds when the branch has not moved
        #[arg(long, default_value_t = 30)]
        interval: u64,
        /// Seconds to wait after a failed round before trying again
        #[arg(long, default_value_t = 5)]
        retry: u64,
        /// Do one round and exit, for a timer to drive instead of a loop
        #[arg(long)]
        once: bool,
        /// Publish the fetched head as this local branch, so clients see the name the origin serves
        ///
        /// Defaults to the remote branch's own name: replicating `origin/main` publishes `main`.
        /// Without it the replica serves only the tracking ref, which no plain clone asks for.
        #[arg(long)]
        as_branch: Option<String>,
        /// Also push local commits the remote lacks, so two writable servers follow each other
        #[arg(long)]
        bidirectional: bool,
    },
    /// Fetch a remote branch and merge it into the current branch
    Pull {
        #[arg(default_value = "origin")]
        remote: String,
        #[arg(long, default_value = "main")]
        branch: String,
        #[arg(long, default_value = "agent")]
        author: String,
    },
    /// Copy a remote repository into a new directory
    Clone {
        url: String,
        dir: String,
        #[arg(long)]
        token: Option<String>,
        /// SHA-256 fingerprint of the server certificate, for a self-signed one.
        #[arg(long)]
        pin: Option<String>,
        /// Branch to check out, for a remote that holds more than one. Defaults to main
        #[arg(long)]
        branch: Option<String>,
        /// Take only the newest N changesets, for a history too long to download whole
        ///
        /// Zero is refused, as git refuses `--depth 0` with "depth 0 is not a positive number". A
        /// clone with no changesets has no head to check out, and treating zero as one would be a
        /// third meaning for a flag that already had two.
        #[arg(long, value_parser = depth_at_least_one)]
        depth: Option<usize>,
        /// Fetch only files matching these comma-separated sparse patterns
        ///
        /// The server leaves out every other path before compressing the bundle, so this cuts
        /// transfer as well as checkout. The clone keeps the branch history of the selected paths.
        /// Pushes from a sparse clone are not supported; clone wide enough for the work you push.
        #[arg(long, value_delimiter = ',')]
        sparse: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum TokenCmd {
    /// Generate a token and write it to .gesta/auth
    Add {
        /// read or write
        //
        // Required, not `default_value = "write"`. This positional sits before `name`, and clap refuses
        // a non-required positional followed by a required one - in debug builds it panics in
        // `debug_asserts`, which `cargo test` hits and the release gate does not:
        //
        //     Found non-required positional argument with a lower index than a required positional
        //     argument: "role" index Some(1)
        //
        // The default was also unreachable: with it, `token add agent` consumed `agent` as the role
        // and then reported that NAME was missing. Every call in the tree already passes both - the
        // docs, the tests and the benches all say `token add write <name>`.
        role: String,
        /// Label shown in `token list`
        name: String,
        /// Store only the digest, so a leaked auth file cannot be replayed
        #[arg(long)]
        hashed: bool,
        /// Paths this token may write, comma separated globs. Empty means every path. A pattern starting with ! is a deny rule and wins over any allow
        #[arg(long)]
        scope: Option<String>,
        /// Branches this token may write, comma separated globs. Empty means every branch. A pattern starting with ! is a deny rule and wins over any allow
        #[arg(long)]
        branches: Option<String>,
        /// When the token stops working: a unix timestamp, `2027-03-01`, or `never`.
        /// A missing or unparseable value is refused, because a typo must not create a permanent token.
        #[arg(long)]
        expires: Option<String>,
    },
    /// Replace a token's secret, keeping its role, scope and name
    Rotate {
        /// Name of the token, or the last four characters `token list` shows
        selector: String,
        /// Store only the digest of the new secret
        #[arg(long)]
        hashed: bool,
    },
    /// List configured tokens without revealing them
    List,
    /// Erase a plaintext remote token a store built before #201 still carries
    Clear {
        /// Remote whose stored token should be erased
        name: String,
    },
    /// Show what the server decided: allowed, refused, and why
    Audit {
        /// Only the requests that were turned away
        #[arg(long)]
        refused: bool,
        /// Show only the last N events
        #[arg(long)]
        limit: Option<usize>,
        /// Delete events older than this date or timestamp before printing. Keeps unreadable lines.
        #[arg(long)]
        prune_before: Option<String>,
    },
    /// Remove a token by name or by its last four characters
    Remove { selector: String },
}

#[derive(Subcommand)]
pub enum IgnoreCmd {
    /// Add a pattern
    Add { pattern: String },
    /// List patterns
    List,
    /// Remove a pattern
    Remove { pattern: String },
    /// Say which attribute rule decides how a path is stored and checked out
    Attr {
        /// Path relative to the repository root
        path: String,
        /// Machine readable
        #[arg(long = "json")]
        json_attr: bool,
    },
    /// Say whether a path is ignored, and which rule decides it
    Why {
        path: String,
        /// Answer as JSON
        #[arg(long)]
        json_why: bool,
    },
}

#[derive(Subcommand)]
pub enum QueueCmd {
    /// Put a branch at the end of the queue, recording its head now
    Add {
        /// Branch to land
        branch: Option<String>,
        /// Branch it lands onto
        #[arg(long, default_value = "main")]
        onto: String,
    },
    /// Show what is waiting, and whether each branch still is what was queued
    List,
    /// Land from the front, stopping at the first entry that cannot land
    Land {
        #[arg(long, default_value = "agent")]
        author: String,
    },
    /// Throw the queue away
    Clear,
}
