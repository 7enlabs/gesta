# Releases

This page is the release decision written down once, so the next release does not re-decide it.

Measured on 10/12/2026 against `main` at `ebe4d23`, and re-measured on 12/12/2026 against `main` at `02bc2f0`,
and again on 13/12/2026 against `main` at `36559d5`, and once more on 13/12/2026 against `main` at `a5af2fc`, the `0.16.0` release commit, and a last time on 13/12/2026 against `main` at `60a6f8c`, the `0.16.1` release commit.

## Where the project stands

The table is the 13/12/2026 snapshot, carried forward: what changed after it, including the tag count,
the installer run and the checksums for all seven 0.17.0 assets, is in "Status on 14/12: 0.17.0"
below, and the 0.17.1 follow-up is in "Status on 14/12: 0.17.1" after it. The rows naming the newest
tag, the newest release and the version in `Cargo.toml` are rewritten with each release, because a
stale number there is a claim the page cannot back; every other row is left as it was measured.

| Fact | Value | What it means |
|---|---|---|
| Tags | 26, latest `v0.17.2` | 0.17.0 made `status` read a packed blob instead of walking the whole worktree, and 0.17.1 fixed the two ways that cache could lie: it switched itself off forever after one deleted path, and `gc` left one tree blob per commit behind. 0.17.2 moves `winfsp` to 0.13.3, which drops the archived `paste` crate and the advisory against it, so `cargo audit` has nothing to suppress. Seventeen of the twenty-six tags carry an SSH signature |
| Last release | 2026-12-14, `v0.17.2`, seven assets | published 18:57Z from `66b94a7`; `sha256sum -c` on all six archives, `gh attestation verify`, `install.sh` and a smoke run on the downloaded binary were re-measured on 14/12 after the download |
| Commits in `v0.12.0` | **554** since `v0.11.2` (71 feat, 225 fix, 36 perf, 60 docs, 34 bench) | released, not carried |
| Version in `Cargo.toml` | `0.17.2` | the tag is cut from this commit, which is the check the checklist names; 0.17.2 is the `winfsp` 0.13.3 bump that drops `paste` from the graph |
| Assets per release | 7: six archives plus `SHA256SUMS.txt` | linux gnu, linux musl, linux arm64, macOS Intel, macOS arm64, windows |
| `CHANGELOG.md` | `[Unreleased]` holds the encrypted store | entries are written per version, after the fact |
| Checksums | 0.16.1 carries `SHA256SUMS.txt` with six lines | all six downloaded on 13/12/2026 pass `sha256sum -c`: six OK. The negative case was measured on 0.12.0: FAILED after a byte was appended |
| Signatures | none | release assets are unsigned |
| Provenance | 0.16.1 carries one attestation per archive | `gh attestation verify --format json` on the Linux archive exits 0 and prints a sigstore bundle with a certificate; `GET /repos/7enlabs/gesta/attestations/sha256:<digest>` answers 1 for 0.16.1 and 1 for 0.12.0, payload `application/vnd.in-toto+json` |
| Installer verification | `install.sh` ran against the published 0.16.1 on 13/12/2026, three ways: `GESTA_VERSION=0.16.1`, `GESTA_VERSION=v0.16.1` and no version at all | each exited 0, downloaded the prebuilt archive, matched `SHA256SUMS.txt`, installed, and `gesta --version` printed 0.16.1. The first of those is the case that used to fail before 0.14.0: the URL was built from `0.14.1` while the tag is `v0.14.1` |
| Actions pinning | by commit SHA, on current majors: checkout v7.0.1, upload-artifact v7.0.2, download-artifact v8.0.2, attest v4.2.2 | 14 uses across six workflows |
| Tag signing | every tag from `v0.12.0` on is signed, 13 of 22: SSH, `ed25519`, fingerprint `SHA256:HExRUM8Gsc5sJTr6qlenUGF2jgqQ4lTsoir+oVyddBM` | `git tag -v` says Good signature for all thirteen, re-checked on 13/12/2026; GitHub reports `verified: true` with `reason: valid`; the signing key is registered on the `7enlab` account, and the tagger email is `7enlab@gmail.com`. `v0.16.1` was signed on `60a6f8c` before the tag was pushed, so tag object `d027452d` reached the remote already signed. The nine unsigned tags are `v0.7.0` to `v0.11.2`, which predate the policy |
| Branch protection | two rulesets, both `active`: `main is protected` (deletions, non-fast-forward) and `release tags are not deleted` (`refs/tags/v*`, deletions) | verified live: a force-push that rewinds `main` was refused with `push declined due to repository rule violations`, and `main` did not move. The tag ruleset blocks deletion only, so re-signing a published tag is a force update and is accepted: `git push --force origin v0.14.0` moved it from `75054c5` to the signed object |

The gap that used to matter most was not any single row: `main` carried 554 unreleased commits while
the version string stayed at `0.11.2`. That gap is now closed. `main` was at the release commit when
`v0.16.1` was cut, so `git rev-list --count v0.16.1..main` was 0 at that moment, and the 635 commits
since `v0.11.2` are released across
0.12.x, 0.13.x, 0.14.x, 0.15.0, 0.16.0 and 0.16.1 rather than waiting behind the number. 0.16.0 carries
four commits over 0.15.0: the push precondition in the client and the server, the bench that holds a
push to its base, and the documentation for both. 0.16.1 carries five over 0.16.0: the compare-and-swap
that decides the head inside the transaction which writes it, the quoting of paths that would break a
line, and the notes for both, on top of the page that recorded where 0.16.0 left the project.

## Version policy

Versioning is Semantic Versioning 2.0.0. For this project the public surface, and therefore what counts
as breaking, is exactly five things:

1. **The store format.** `SCHEMA_VERSION` in `src/store/mod.rs`, currently 16. A migration upgrades
   older stores on open; see the downgrade gap below.
2. **The JSON contract.** Every document carries `"schema": "gesta@1"`. Changing a field name, or
   removing one, is breaking.
3. **MCP tool names and their input shapes.** 25 tools today, protocol `2026-07-28`.
4. **CLI flags and exit codes.** An exit code that changes meaning is breaking even when the output
   looks the same.
5. **The git-facing behaviour.** Export, import, bundle and LFS routes that a real `git` client calls.

Anything else, including internal module layout, database indexes, log wording and bench scripts, is
free to change in a patch.

Until 1.0.0 the minor number carries the breaking changes, as semver section 4 allows. That is a
licence to break, not a reason to: every breaking change still gets a line in the changelog under
`### Changed` or `### Removed`.

**When 1.0.0.** Not on a date. When all four hold: the store has survived one upgrade cycle in the
field (a store written by 0.12 read by 0.13), the JSON contract has not changed for two minor
versions, no `### Removed` entry has appeared for two minor versions, and the install path has been
exercised from a published release by someone other than the author. Until then, 0.x is honest.

## Release cadence

A release is cut when **any** of these is true:

- 50 commits have landed since the last tag, or
- 14 days have passed, or
- a security advisory touches a dependency.

At 554 commits the project is 11 releases behind its own cadence. The debt is drained by releasing
`0.12.0` from the current tree as it stands, not by reconstructing eleven releases. The changelog
section for `0.12.0` is therefore long, and that is correct: it reports what shipped, not what was
planned.

## The 0.12.0 release

**Bump: minor, `0.11.2` to `0.12.0`.** 71 new features and a schema change are not a patch.

Cut on 10/12 from `a3a0ee1`. What the release run and the checks after it produced:

```
release workflow        success (build 6 targets, publish)
assets                 7: six archives plus SHA256SUMS.txt
sha256sum -c            OK on a downloaded archive, FAILED after a byte was appended
attestation             1 for the linux archive, in-toto payload
install.sh against it   downloaded, matched the checksum, installed, --version printed 0.12.0
smoke on that binary    init, create, commit, status, log, fsck all exit 0
```

The named risks it carried:

- **Schema 8.** The tree is now named by `tree_id` with an overlay, and `paths_in_tree` answers the
  status question through `changeset_files`. Migration from older stores runs automatically on open.
- **Downgrade was unguarded, and is guarded now.** `migrate` used to return early when
  `user_version >= SCHEMA_VERSION`, so an older binary opened a newer store and read it as if it were
  its own shape. `migrate` now refuses when `user_version` is greater than the binary's
  `SCHEMA_VERSION`, with `Code::TooNew` (`store-too-new` in JSON, exit 1, HTTP 409) and a message
  naming both numbers. Verified both ways: a store at version 9 opened by this binary prints the
  message and exits 1, and setting it back to 8 makes the same command succeed. The unit test is
  `a_store_from_a_newer_binary_is_refused_and_a_current_one_is_not_re_migrated`, and it fails when the
  guard is disabled.
- **Behaviour changes worth a `### Changed` line:** `checked_out_tree` is gone, replaced by
  `paths_in_tree`; `status` on a 100,000-file tree measures 191 to 210 ms, which is over the 150 ms
  budget the previous release claimed.

## The action majors, and how they were proven

0.12.0 shipped pinned to `checkout@v5`, `upload-artifact@v4`, `download-artifact@v4` and
`attest-build-provenance@v2`. Pinning by commit SHA answers "will this tag move under me"; it does not
answer "is this the version with the fixes". Checked against the platform documentation and then
against the API for the tag each major points at, four of those were behind, and `checkout@v5.1.0`
carried a breaking backport about unsafe `pull_request_target` checkouts that the resolved pin
predated.

The current pins are `checkout@v7.0.1`, `upload-artifact@v7.0.2`, `download-artifact@v8.0.2` and
`actions/attest@v4.2.2`. `checkout` is exercised on every push; the artifact and attestation actions
only run when a release is built, so `v0.12.1` was cut partly to run them: it produced seven assets,
`sha256sum -c` returns OK against the published file, and the archive carries one attestation.

## Pipeline changes, in the order they block a release

Each item states what is missing and the smallest change that closes it.

1. **`SHA256SUMS.txt` per release.** Add a step in `release.yml` after packaging that writes
   `sha256sum dist/*.tar.gz dist/*.zip > dist/SHA256SUMS.txt` and uploads it. Without it a user cannot
   check what they downloaded, and the team rule requires it on every release.
2. **Verify in the installer.** `install.sh` and `install.ps1` download an archive and execute a
   binary from it with no check. Fetch `SHA256SUMS.txt` alongside, compare before unpacking, and stop
   on a mismatch. A failed check must be an error, not a fallback to building from source, which is
   how a supply-chain failure would currently read as a slow success.
3. **Artifact attestation.** One step, `actions/attest@v4.2.2` on the packaged archives, with
   `id-token: write` and `attestations: write`. This is SLSA Build Level 2 from the platform, no
   key to manage, and it makes the archive's origin checkable with `gh attestation verify`. Level 3
   needs a reusable workflow; not worth it at this size.
4. **Pin actions by commit SHA, on current majors.** They were pinned by tag in thirteen places; they
   are now pinned by SHA, and the SHA is the current major rather than the one that happened to be
   resolved first. A tag is a moving pointer its owner can retarget, and this workflow is the one place
   where that means arbitrary code in a job holding `contents: write`.
5. **Sign the tag.** SSH signing (`git config gpg.format ssh`, `user.signingkey`) is less work than
   GPG and verifiable with the same key GitHub already has. A signed tag plus an attested archive
   covers both "who said to release" and "what the build produced".
6. **Protect `main` and the `v*` tags.** A ruleset refusing force pushes and tag deletion, done on
   10/12 as two rulesets. **Requiring the gate before a merge is one setting away and not a code change**:
   `gate.yml` already runs on `pull_request`, so the check exists on every PR; what a ruleset would add is
   "this check must pass", and that setting also refuses a direct push to `main`, which is how every change
   lands today. The choice is the workflow's, not the gate's: enable it when changes start arriving as
   pull requests, and not before, or the next direct push is refused with no way to satisfy the check.
7. **Write into `[Unreleased]` as work lands.** The `0.12.0` section should be assembled from the
   `[Unreleased]` section at cut time, not reconstructed from 554 commit subjects. The section is
   created by its first entry rather than opened empty, because the gate refuses a version section
   with no bullet in it, and it is right to: an empty heading is a version that says nothing.

Status on 10/12: **items 1 to 7 are done.** Item 5 closed when the project key was created on
`7en-server`, registered as a Signing Key on the `7enlab` account, and all three tags were signed and
verified.

Status on 12/12: **the signing backlog is closed.** Nine of eighteen tags carry signatures, and the
nine unsigned ones are `v0.7.0` to `v0.11.2`, every one of them older than the policy. `v0.14.0` was
signed after it had already been published, and `v0.13.3` was signed for the first time; both were
force-updated into place, and each release workflow re-ran and re-uploaded seven assets under the new
tag object. Checked after each push: `git tag -v` prints Good signature, `git rev-parse <tag>^{}` names
the commit the release was built from, `git ls-remote` and the API agree on the tag object, and the
API reports `verified: true` with `reason: valid`.

Status on 13/12: **ten of nineteen tags carry signatures, and 0.14.1 needed no repair.** The tag was
signed on `36559d5` and pushed once, so the tag object the remote holds, `2cf6649d`, is the signed one
and the release workflow built from it on the first run. The three fixes in 0.14.1 each went in as its
own signed commit with its own test file, the four commits were pushed to `main` in one fast-forward,
and all three workflows finished green: `gate`, `release` and the push-to-main check.

- **Item 5 is done, and the first attempt at it was wrong in a way worth recording.** Re-signing an
  existing tag with `git tag -f -s -m "<message>" <tag>` names the tag and tags `HEAD`: all three tags
  ended up on the newest commit. Nothing routine caught it. `git tag -v` said Good signature, GitHub
  said `verified: true`, the releases still showed seven assets, and the tag names had not changed. The
  only check that sees it is comparing the peeled commit, `git rev-parse <tag>^{}`, against the commit
  each release was built from. The correct form names the commit, `git tag -f -s -F <notes> <tag>
  <commit>`, and the assets were checked afterwards by reading the git commit out of each archive's
  attestation, which is the one place the file itself says which commit produced it.

- **Item 1 is done in the workflow and proven by this release.** `release.yml` collects the six
  archives into `dist/`, writes `SHA256SUMS.txt` with bare file names, fails unless it names six
  archives, attests them, uploads all seven assets, reads the asset count back from the API, and
  downloads the checksum file again to confirm it names six archives.
- **Item 6 is done.** A fine-grained token with `Administration: write` created two rulesets, both
  `active`: id `29186107` refuses deletions and non-fast-forward pushes on the default branch, and id
  `29186109` refuses deletion of `refs/tags/v*`. The default branch is named by `~DEFAULT_BRANCH`
  rather than by the string `main`, so renaming the branch does not quietly leave it unprotected. Both
  carry no bypass actors, which also means a mistaken tag cannot be deleted without editing the
  ruleset first.

## Status on 14/12: 0.17.0

`v0.17.0` is published from `71cb7a8`. The tag is signed, its object is `c5c97644`, and it peels to
that commit, which `git ls-remote` and the attested archive both confirm: the attestation records
`gitCommit` `71cb7a8`. Twenty-four tags exist and fifteen of them carry a signature.

Release run `49241457280` cancelled `aarch64-apple-darwin` on its first attempt, and the seven assets
came from one rerun of the failed jobs, which is the case the cancelled Apple job section below
describes. What the published artifacts answered:

```
assets                 7: six archives plus SHA256SUMS.txt, 654 bytes, six lines
sha256sum -c           all six archives downloaded; 6 of 6 OK. A copy with a null byte appended: FAILED
attestation            1 record, sigstore, gitCommit 71cb7a8
install.sh             0.17.0, v0.17.0 and no version at all: each exit 0 and --version prints 0.17.0
smoke on that binary   init, commit cs627c27, status, log, fsck: repository is consistent (1 object)
gate at the tag        435/435 gate steps pass, the tree is releasable, run on 71cb7a8
```

0.17.0 carries four commits over `main` at `8684394`: the packed blob that answers `status` at schema
13, the measurements written into `bench/thresholds.py` and three docs pages, the version bump, and
the correction of the store version named on this page. They are a fast-forward, so `main` reaches
`71cb7a8` with no merge commit.

## Status on 14/12: 0.17.1

`v0.17.1` is published from `fa83664`. The tag is signed, its object is `1d30f08e`, and it peels to
that commit, which the attestation confirms: it records `gitCommit` `fa83664`. Twenty-five tags exist
and sixteen of them carry a signature.

0.17.1 is a cache-consistency fix, not a format change: schema 13 and the blob layout are the same as
0.17.0, so a repository written by either release is read by the other. The packed path used to switch
itself off for good after the first deleted file, and `gc` left one tree blob per commit behind. The
two commits that carry the fix are `a5c0e62`, the fix and its tests, and `fa83664`, the changelog and
the version. `4dc0fff` adds the corruption tests and landed after the tag, so it is on `main` and not
in the archive.

The release run `49317026193` is the clearest case of the cancelled Apple job below: the first attempt
cancelled `aarch64-apple-darwin` at fifteen minutes with no step started, the second attempt did the
same at fifteen minutes with no step started, and the third rerun built it. Nothing in the workflow
changed between the three attempts, and the x86_64 Apple job succeeded on the first one. What the
published artifacts answered:

```
assets                 7: six archives plus SHA256SUMS.txt, 654 bytes, six lines
sha256sum -c           all six archives downloaded; 6 of 6 OK
attestation            1 record, sigstore, gitCommit fa83664
install.sh             GESTA_VERSION=0.17.1 exit 0, --version prints 0.17.1; no version at all
                       resolves to 0.17.1 and prints the same
smoke on that binary   init, commit cs94872014fd4e, status (1 file tracked), fsck: consistent (1 object)
gate at the tag        435/435 gate steps pass, the tree is releasable, run on fa83664; the same
                       435/435 on 4dc0fff
tests                  1189 pass, 0 fail, on 4dc0fff
```

## Status on 14/12: 0.17.2

`v0.17.2` is published from `66b94a7`. The tag is signed, its object is `e535b1bb`, and it peels to
that commit, which the attestation confirms: its single SLSA provenance v1 record names `gitCommit`
`66b94a74264d35e084ef339a6feb9b73dbcf2cd3`, `refs/tags/v0.17.2`, and all seven assets as subjects.
Twenty-six tags exist and seventeen of them carry a signature.

0.17.2 changes no source of gesta's own. It moves `winfsp` from 0.13.2 to 0.13.3 on both Windows
dependency blocks, which swaps the archived `paste` crate for `pastey` and takes `RUSTSEC-2024-0436`
out of the graph instead of suppressing it, so the allowlist that used to hold that advisory is empty
now. Schema 13 and the blob layout are unchanged: a repository written by 0.17.1 is read by 0.17.2
and the other way round. The commits are `cef9afa` (the dependency bump), `66b94a7` (the version and
the changelog) and `c03c077` (this page's table), each signed.

The release run `49348050935` cancelled `build (x86_64-apple-darwin)` on four attempts and built it on
the fifth, so `publish` was skipped four times and ran once. What the published artifacts answered:

```
assets                 7: six archives plus SHA256SUMS.txt, 654 bytes, six lines
sha256sum -c           all six archives downloaded from the release; 6 of 6 OK
attestation            one SLSA provenance v1 record, refs/tags/v0.17.2, seven subjects,
                       gitCommit 66b94a74264d35e084ef339a6feb9b73dbcf2cd3; all six archives verify
install.sh             GESTA_VERSION=0.17.2 exit 0, --version prints 0.17.2; with no version at
                       all it resolved the newest tag and printed the same
smoke on that binary   init, status (empty branch), add of one file staged as A f.txt, and a scan
                       that reports "0 from the stat cache, 1 re-hashed"
gate at the tag        435/435 gate steps pass on c03c077, run 49344084527, with the linux gate and
                       the windows build job both success
tests                  1189 pass, 0 fail, on the same tree
audit                  cargo audit over 192 crates, no advisory left to suppress
not tested             the Intel macOS archive is a cross-build from the arm64 `macos-latest`
                       image, and nothing here ran it on an Intel Mac; the Windows archive was
                       built, not mounted
```

The release workflow runs a guard job before any build. It refuses a tag that is not signed by a
key in `.github/allowed_signers`, is not on `main`, does not match `Cargo.toml`, or has no completed
successful `gate` run on that commit. `workflow_dispatch` on `main` skips the guard steps because it
cannot publish.

## Checklist for a release

The `bump` workflow (`workflow_dispatch`, dry run by default) and `scripts/bump-version.sh X.Y.Z`
prepare a release branch for a PR: they require the changelog section `## [X.Y.Z]` first, write the
version into `Cargo.toml` and `Cargo.lock`, run `cargo build --release` and `cargo test --release`, and
push `release/vX.Y.Z`. They never tag or merge. After the PR merges, on `main`, run
`scripts/tag-release.sh X.Y.Z` to create and verify the SSH-signed tag against `.github/allowed_signers`
and print the push command.

Mapped to the team release process, so this page and that process cannot disagree.

| Step | Pass condition | Evidence to keep |
|---|---|---|
| Version bump | `Cargo.toml` equals the tag without `v` | `grep version Cargo.toml`, `git describe --tags` |
| Changelog | `## [X.Y.Z]` section exists, `[Unreleased]` emptied | section rendered in the release body |
| Gate | every step passes on the release commit, and the `gate` workflow green on it | gate log; run 49129573515 succeeded on `60a6f8c` at 432 steps, before `push-lost-update` and `path-adversarial` were added |
| Fresh clone | build, test, clippy in a clone of the tag | command output |
| Dependencies | `cargo audit` clean, or a named accepted advisory | audit output |
| Build matrix | all 6 targets green on the tag | check-runs for the tag sha |
| Smoke at the tag | `gesta --version`, `init`, `status` from the downloaded archive | terminal output |
| Checksums | `SHA256SUMS.txt` attached, matches the archives | `sha256sum -c` in a temp dir |
| Attestation | `gh attestation verify <archive> --repo` passes | command output |
| Install | `install.sh` on a clean machine, checksum enforced | transcript |
| Rollback | previous tag still downloadable | release list |

## A cancelled Apple job is the pool, not the workflow

`v0.12.2` needed three attempts. The first run cancelled both `build (…-apple-darwin)` jobs while the
four Linux and Windows jobs finished; the second cancelled only the arm64 one, with the x86_64 Apple job
on the same `macos-latest` label succeeding. Nothing in the workflow changed between attempts, and
`POST /repos/{owner}/{repo}/actions/runs/{id}/rerun-failed-jobs` completed everything on the third: seven
assets, `sha256sum -c` OK on the arm64 archive.

So a cancelled Apple job is worth one rerun before it is worth an edit. The archive that proves the
point is the arm64 macOS one, which is exactly the job that kept being cancelled and cannot be built
locally here.

`v0.17.1` repeated it with one detail worth keeping: two attempts were cancelled at fifteen minutes
with `started_at` set and zero steps run, so the runner was assigned and never began; the third rerun
built the same commit from the same workflow. Timing alone does not separate a dead runner from a slow
build, the step list does.

`v0.17.2` added the control that was missing. A `workflow_dispatch` run of the same workflow on `main`,
which publishes nothing, left both macOS jobs queued with zero steps while the four Linux and Windows
jobs started within four seconds and finished in three minutes; the tag run's next rerun then got a
runner and built in twelve steps. A shortage that holds both `macos-latest` jobs while every other
label is served is a pool shortage, not a label that disagrees with one target.

## Rollback

Trigger, any one of: a release that cannot be installed, a smoke test that fails at the tag after
publishing, or an advisory that touches the dependency stack.

Action: mark the release as a pre-release or delete it, publish a patch from the previous tag plus the
fix, and state the reason in English on the release. Never delete a tag that has been published
without replacing it with one that explains itself; a vanished tag tells a user nothing.

The store is the part rollback cannot undo. A downgrade from 0.12.0 to 0.11.2 after writing with
0.12.0 is exactly the case the schema guard exists to refuse.

## What this page does not claim

No target dates. `0.12.0` is cut, and the pipeline changes are marked where each stands: five done
and proven against the published artifacts, two open with the reason named. The measurements above are
from this container on 10/12 and will drift, which is why they carry a date.
