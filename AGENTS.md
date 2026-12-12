# Working in this repository

The rules here are the ones a check cannot enforce. Everything else is a gate, and a gate that is not
listed under Gates is not a rule.

## Commits carry the maintainer's identity, never an agent's

A commit with an agent in the author field gets asked to change it when it goes to an outside project;
that is what happened on `SnowflakePowered/winfsp-rs#62`. Use the configured identity and no `-c`
overrides:

```sh
git config user.name     # 7enlabs
git config user.email    # 7enlab@gmail.com
```

The address is `7enlab@gmail.com`, not `7enltd@gmail.com`. A squash merge made through the API is
authored by the token's account (`zencli <7enltd@gmail.com>`), so land locally with the right identity
instead of pressing the button; #776 measured the difference. One published commit, `7e59d77`, keeps an
agent identity because fixing it means force-pushing a branch 16 commits behind `main`.

## One change per commit, and never `git add -A`

`git add -A` has put a helper script into a commit here twice. Stage the paths the change is about. A
dot-prefixed Python file at the root is a script written in a hurry, never source.

## Gates

`bash bench/check-docs.sh` (no plan files in `docs/`, every markdown link resolves),
`python3 bench/index.py --check` (the bench index is generated), `cargo test`, `cargo clippy`, and the
workflow in `.github/workflows/ci.yml`. `.githooks/pre-push` runs the fast half.

## Where behaviour is defined

| Question | Where |
|---|---|
| git protocol over HTTP and stdio | `src/transport/http/`, `src/transport/gitserver.rs`, `stdio.rs` |
| the store, packing, gc | `src/store/` |
| the data model (branch tree, changesets, blame) | `src/store/`, `docs/model.md` |
| the command surface | `src/cli/`, `docs/commands.md` |
| the limits that are deliberate | `docs/limits.md`, `docs/git-parity.md` |
| why a decision was taken | `docs/decisions.md` |

Plans and studies live in issues; `bench/check-docs.sh` refuses them in `docs/`. The open work carried
out of the old plan pages is issue #791.
