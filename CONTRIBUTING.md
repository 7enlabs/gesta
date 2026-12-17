# Contributing

## Before you start

This project is used daily by its author before it is offered to anyone else, so the bar is
"does it survive a working day", not "does it compile". Read `docs/limits.md` for what works
and what is deliberately absent; a pull request that adds a feature listed as absent is welcome,
and a pull request that claims a feature works without a check behind it is not.

## Hooks, once per clone

```bash
git config core.hooksPath .githooks
```

The pre-push hook refuses a push whose `docs/bench-index.md` is stale, because the index is generated
from the docstrings in `bench/` and regenerating it takes a fifth of a second. Without the hook, a
branch that added a bench script is found dirty by CI fifteen minutes after the push. The hook itself
is tested by `bench/pre_push_index.py`, which runs it against a scratch repository.
## Building

Rust stable. The build needs a C toolchain for the bundled SQLite.

```bash
cargo build --release
cargo test --release
cargo clippy --release --all-targets -- -D warnings
```

`cargo clippy -- -D warnings` is stricter than the gate's own warning count, and it is what CI runs
on Windows. A variable that is only used inside a `#[cfg(unix)]` block fails there and nowhere else.

There is a second build without the optional features, and it has to keep compiling:

```bash
cargo build --release --no-default-features
```

## The gate

One command decides whether a change is acceptable. Run it, do not run the steps you remember:

```bash
python3 bench/gate.py            # every step
python3 bench/gate.py git-push   # one step, by name
```

Exit codes are not two-way: `0` pass, `1` fail, `2` a step name that does not exist (nothing was
checked, so nothing passed), `3` the checks that ran passed and at least one did not run. A `3` is
not a pass.

Run a new step on its own before adding it to the full run. A step that raises inside itself aborts
the run after every earlier step has already spent its minutes, and the traceback points at a line
in the harness rather than at the defect.

## What a change needs

- **A check that fails without the change.** For anything a user or a client can observe, prove it
  by running the real thing. `git clone` from the server is checked by a real `git clone`, not by
  reading our own response back.
- **A measurement, if the change is about cost.** Comparisons are only meaningful when both sides are
  at their best and produce the same shape of output. Two rounds of this project's own history were
  spent on comparisons that measured the measurement.
- **English.** Code, comments, commit messages, documentation and issue text. Vietnamese is for
  conversation, not for the repository.
- **No other product by name.** Describe the behaviour rather than who does it.

## Commits

One change per commit, with a message that says what was wrong and why the fix is the right one. A
message that only names the file does not help the person reading the history in a year.

Do not create a release or a tag. That is the maintainer's call, and `.github/workflows/release.yml`
builds the binaries when one is made. A pull request that needs a version number changed should say so
in its description instead of editing one.

## Secrets

Nothing that looks like a credential goes into a commit. A scanner refuses the commit and writes
nothing, which is the intended behaviour. If a fixture is genuinely not a credential, add it to
`.secret-allowlist` at the top level with a comment saying what it is and why it is not one.

Do not add an entry that covers a real key. An allowlist that hides a credential is worse than no
scanner, because the project then believes it is being checked.

## Licence of a contribution

The project is MIT, held by 7EN Labs. That holds for forks too: you may take this code and ship it
under your own name, provided you keep the copyright notice and the permission notice.

There is **no contributor licence agreement to sign**, and no copyright assignment. By sending a pull
request you agree that your change is licensed under MIT, which is what inbound-equals-outbound means
in practice. You keep the copyright on what you wrote.

If your employer owns your work, check that before sending a patch rather than after.

## Reporting a problem

Open an issue with the command you ran, what you expected and what happened. For anything that looks
like a security defect, read `SECURITY.md` first and do not open a public issue.

## Sending the change

1. Fork the repository and branch from current `main`: `git fetch origin && git switch -c
   fix/<what is wrong> origin/main` (or `feat/<what is added>`). One change per branch. Do not start
   from a stale local `main`.
2. Get the checks green locally. `cargo fmt --all -- --check`, `cargo test --release`, and
   `python3 bench/gate.py` for the full run. The gate runs clippy twice: all targets with zero
   warnings, and `--bins` with `-D warnings -W clippy::unwrap_used`; do not add `-D warnings` to
   `--all-targets`, because test code carries thousands of intentional unwraps. `bench/gate.py`
   needs `cargo-audit`, `cargo-llvm-cov` and `sqlite3` installed; CI runs it on Linux and on
   Windows, so a red gate there is the answer even if the step cannot run on your machine.
3. Open the pull request against `main` and say in the description **which check fails without your
   change**. A reviewer will ask for it before anything else.
4. Keep the branch current with `main` while the checks run, since a green run on an old base does not
   describe the merge.

The review is done by a person and by an automated reviewer that comments on the diff. Automated
comments are treated as a first pass: a comment that is wrong gets answered, not silently applied.

## What makes a pull request easy to accept

- Small. A change that touches one thing is read in full; a change that touches six is skimmed.
- A commit message that a stranger can follow a year later: what was wrong, why this fix.
- No reformatting of files the change does not otherwise touch. `cargo fmt` covers the style rules.
- No new dependency without saying, in the description, what it costs and what it replaces.

## What will be refused

- A feature that claims to work without a check that fails without it.
- A change to `bench/thresholds.py` that raises a budget without a measurement showing the old one was
  wrong, rather than the code being too slow.
- A test that depends on wall-clock time or on two threads meeting at the right moment. Those fail on
  a loaded machine and teach everyone to re-run instead of read.
