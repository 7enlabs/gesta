#!/usr/bin/env bash
# Sign and verify the release tag on the commit main already holds.
#
# Run after the version bump PR has merged: the tag names the merge commit, and
# release.yml's guard can then check the signature, main ancestry and gate run.
# Usage:
#   scripts/tag-release.sh 0.22.1
set -euo pipefail

die() { echo "tag-release: $*" >&2; exit 1; }

version="${1:-}"
[ -n "$version" ] || die "usage: scripts/tag-release.sh <version>  (for example 0.22.1)"
case "$version" in
  *[!0-9.]*|.*|*.|*..*) die "not a version: $version" ;;
esac

cd "$(dirname "$0")/.."

branch=$(git rev-parse --abbrev-ref HEAD)
[ "$branch" = "main" ] || die "expected branch main, on $branch"
[ -z "$(git status --porcelain)" ] || die "the working tree is not clean"
git fetch -q origin main
[ "$(git rev-parse HEAD)" = "$(git rev-parse origin/main)" ] || die "main is not level with origin/main"

manifest=$(python3 -c "import tomllib; print(tomllib.load(open('Cargo.toml','rb'))['package']['version'])")
[ "$manifest" = "$version" ] || die "Cargo.toml says ${manifest:-nothing}, not $version"

python3 - "$version" <<'PY' || die "CHANGELOG.md has no non-empty '## [$version]' section"
import re, sys
version = sys.argv[1]
text = open("CHANGELOG.md", encoding="utf-8").read()
m = re.search(rf"^## \[{re.escape(version)}\][^\n]*\n(.*?)(?=^## \[|\Z)", text, re.S | re.M)
if not m or not m.group(1).strip():
    sys.exit(1)
PY

git rev-parse -q --verify "refs/tags/v$version" >/dev/null && die "tag v$version already exists"
[ -f .github/allowed_signers ] || die ".github/allowed_signers is missing, so the guard job cannot check the signature"

[ -n "$(git config --get user.signingkey)" ] \
  || die "no signing key configured (git config user.signingkey <key.pub>, gpg.format=ssh); a release tag must be signed"

git tag -s "v$version" -m "v$version" || die "the tag could not be signed"
git -c gpg.format=ssh -c gpg.ssh.allowedSignersFile="$PWD/.github/allowed_signers" tag -v "v$version" >/dev/null 2>&1 \
  || die "the tag exists but its signature does not verify against .github/allowed_signers"

echo "tagged v$version on $(git rev-parse --short HEAD), signature verified"
echo "next: git push origin v$version"
