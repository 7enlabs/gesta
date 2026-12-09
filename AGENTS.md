# Working in this repository

## Commits carry the maintainer's identity, never an agent's

Every commit here is authored by the person who owns the change, not by the tool that typed it. The
rule is mechanical, and breaking it is not cosmetic: a contribution to an outside project with an agent
identity in the author field gets asked to change it, which is what happened on
`SnowflakePowered/winfsp-rs#62`:

> Also please take credit for the commit under your email and not your agent's.

Use the repository's configured identity. Do not pass `-c user.name=... -c user.email=...` on the
command line, because that is how a tool's own name gets into a commit that a human then has to fix
after it is public.

```sh
git config user.name     # 7enlabs
git config user.email    # 7enlab@gmail.com
git commit               # no -c overrides
```

The address is `7enlab@gmail.com`, not `7enltd@gmail.com`. Both appeared in this repository's history,
which is how the wrong one kept being copied: 636 commits carry `zencli <7enltd@gmail.com>` and the
configured identity was `zencli` until this was corrected. `7enlabs <7enlab@gmail.com>` is the identity
the contributions are supposed to carry.

**A squash merge overrides it, and this repository cannot fix that from inside.** `7enlabs` is a separate
GitHub account from `zencli`, and the token used here belongs to `zencli`. A merge made through the API is
created by that account, so it carries `zencli <7enltd@gmail.com>` no matter what the branch commit says.
Measured on #776: the branch commit was `7enlabs <7enlab@gmail.com>`, and the squash that landed on `main`
was `zencli <7enltd@gmail.com>`.

The correct attribution only survives a merge this repository makes itself. `main` has no branch
protection and no ruleset, so that is available - merge locally with the right identity and push the
result, rather than pressing the button in the web UI.

For a commit that has already gone out, amend with `--author` **and** committer variables, then verify -
`--amend` alone keeps the old author:

```sh
GIT_COMMITTER_NAME="<name>" GIT_COMMITTER_EMAIL="<email>" \
  git commit --amend --author="<name> <email>" -F message.txt
git log -1 --format='%an <%ae> / %cn <%ce>'   # both must be the person
```

## One commit in this repository's history has an agent identity, and it stays

`7e59d77 fix(build): take the value embed-resource 3 returns` is authored by `Z Dev
<zdev@7enlabs.dev>`. It is 16 commits behind `main` and has no tag on it, so correcting it means
rewriting and force-pushing 16 commits to a branch other work is based on. The rule above exists so the
next commit does not need this paragraph; rewriting published history to fix its attribution is a worse
trade than recording it. Every commit from here on carries the maintainer's identity.

## One change per commit, and never `git add -A`

`git add -A` has put a helper script into a commit here twice. Stage the paths the change is about:

```sh
git add src/store/tree.rs src/store/tests.rs
```

A dot-prefixed Python file at the root is a script written in a hurry, never source; `.gitignore`
refuses that shape.
