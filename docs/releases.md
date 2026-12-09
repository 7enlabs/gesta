# Releases

This page is the release decision written down once, so the next release does not re-decide it.

Measured on 10/12/2026 against `main` at `ebe4d23`.

## Where the project stands

| Fact | Value | What it means |
|---|---|---|
| Tags | 9, latest `v0.11.2` | |
| Last release | 2026-11-22, 18 days before this page | |
| Commits on `main` since `v0.11.2` | **554** (71 feat, 225 fix, 36 perf, 60 docs, 34 bench) | three minor versions of work is unreleased |
| Version in `Cargo.toml` | `0.11.2` | the same number has covered 554 commits |
| Assets per release | 6, one per target, 6 targets | linux gnu, linux musl, linux arm64, macOS Intel, macOS arm64, windows |
| `CHANGELOG.md` | no `[Unreleased]` section | entries are written per version, after the fact |
| Checksums | none | no `SHA256SUMS.txt` in any release |
| Signatures | none | release assets are unsigned |
| Provenance | none | no artifact attestation |
| Installer verification | none | `install.sh` and `install.ps1` download and run with no hash check |
| Actions pinning | by tag (`@v5`, `@v4`) | a moved tag changes what runs |
| Tag signing | annotated only | `git tag -v` finds no signature |
| Branch protection | none | `main` accepts any push; no ruleset exists |

The gap that matters most is not any single row: it is that `main` has carried 554 unreleased commits
while the version string stayed at `0.11.2`. A version number that covers that much work is not a
version, it is a bookmark.

## Version policy

Versioning is Semantic Versioning 2.0.0. For this project the public surface, and therefore what counts
as breaking, is exactly five things:

1. **The store format.** `SCHEMA_VERSION` in `src/store/mod.rs`, currently 8. A migration upgrades
   older stores on open; see the downgrade gap below.
2. **The JSON contract.** Every document carries `"schema": "gesta@1"`. Changing a field name, or
   removing one, is breaking.
3. **MCP tool names and their input shapes.** 21 tools today, protocol `2026-07-28`.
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

Scope is the current `main`. The named risks it carries:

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

## Pipeline changes, in the order they block a release

Each item states what is missing and the smallest change that closes it.

1. **`SHA256SUMS.txt` per release.** Add a step in `release.yml` after packaging that writes
   `sha256sum dist/*.tar.gz dist/*.zip > dist/SHA256SUMS.txt` and uploads it. Without it a user cannot
   check what they downloaded, and the team rule requires it on every release.
2. **Verify in the installer.** `install.sh` and `install.ps1` download an archive and execute a
   binary from it with no check. Fetch `SHA256SUMS.txt` alongside, compare before unpacking, and stop
   on a mismatch. A failed check must be an error, not a fallback to building from source, which is
   how a supply-chain failure would currently read as a slow success.
3. **Artifact attestation.** One step, `actions/attest-build-provenance@v2` on the packaged archives,
   with `id-token: write` and `attestations: write`. This is SLSA Build Level 2 from the platform, no
   key to manage, and it makes the archive's origin checkable with `gh attestation verify`. Level 3
   needs a reusable workflow; not worth it at this size.
4. **Pin actions by commit SHA.** Three actions appear by tag in thirteen places today. A tag is a moving pointer its owner can
   retarget, and this workflow is the one place where that means arbitrary code in a job holding
   `contents: write`.
5. **Sign the tag.** SSH signing (`git config gpg.format ssh`, `user.signingkey`) is less work than
   GPG and verifiable with the same key GitHub already has. A signed tag plus an attested archive
   covers both "who said to release" and "what the build produced".
6. **Protect `main` and the `v*` tags.** A ruleset requiring the gate to pass and refusing force
   pushes and tag deletion. Today `main` accepts any push and has no protection at all.
7. **Write into `[Unreleased]` as work lands.** The `0.12.0` section should be assembled from the
   `[Unreleased]` section at cut time, not reconstructed from 554 commit subjects.

Items 1, 3, 4, 6 and 7 are mechanical. Item 2 is code in two installers. Item 5 needs a key decision
from the maintainer. None of the seven is implemented as of this page.

## Checklist for a release

Mapped to the team release process, so this page and that process cannot disagree.

| Step | Pass condition | Evidence to keep |
|---|---|---|
| Version bump | `Cargo.toml` equals the tag without `v` | `grep version Cargo.toml`, `git describe --tags` |
| Changelog | `## [X.Y.Z]` section exists, `[Unreleased]` emptied | section rendered in the release body |
| Gate | 425/425 on the release commit | gate log |
| Fresh clone | build, test, clippy in a clone of the tag | command output |
| Dependencies | `cargo audit` clean, or a named accepted advisory | audit output |
| Build matrix | all 6 targets green on the tag | check-runs for the tag sha |
| Smoke at the tag | `gesta --version`, `init`, `status` from the downloaded archive | terminal output |
| Checksums | `SHA256SUMS.txt` attached, matches the archives | `sha256sum -c` in a temp dir |
| Attestation | `gh attestation verify <archive> --repo` passes | command output |
| Install | `install.sh` on a clean machine, checksum enforced | transcript |
| Rollback | previous tag still downloadable | release list |

## Rollback

Trigger, any one of: a release that cannot be installed, a smoke test that fails at the tag after
publishing, or an advisory that touches the dependency stack.

Action: mark the release as a pre-release or delete it, publish a patch from the previous tag plus the
fix, and state the reason in English on the release. Never delete a tag that has been published
without replacing it with one that explains itself; a vanished tag tells a user nothing.

The store is the part rollback cannot undo. A downgrade from 0.12.0 to 0.11.2 after writing with
0.12.0 is exactly the case the schema guard exists to refuse.

## What this page does not claim

No target dates. No release of `0.12.0` has been cut, and none of the seven pipeline changes are
implemented; each is a proposal with a stated pass condition. The one thing on this page that is
implemented rather than proposed is the downgrade guard, and it says so where it is described. The measurements above are from this
container on 10/12 and will drift, which is why they carry a date.
