#!/usr/bin/env bash
# Move the package version, commit on a release branch and push it.
#
# Usage:
#   scripts/bump-version.sh 0.22.1          # prepare release 0.22.1
#   scripts/bump-version.sh 0.22.1 --dry-run
#
# The changelog section has to exist first: the release notes come from it.
# This never tags and never merges; open the PR, merge it, then run
# scripts/tag-release.sh on main.
set -euo pipefail

die() { echo "bump-version: $*" >&2; exit 1; }

version="${1:-}"
dry=0
[ "${2:-}" = "--dry-run" ] && dry=1
[ -n "$version" ] || die "usage: bump-version.sh <version> [--dry-run]"
version="${version#v}"

case "$version" in
  *[!0-9.]*|.*|*.|*..*) die "not a dotted numeric version: $version" ;;
esac
printf '%s' "$version" | grep -qE '^[0-9]+\.[0-9]+\.[0-9]+$' || die "expected MAJOR.MINOR.PATCH, got $version"

cd "$(dirname "$0")/.."

current=$(python3 -c "import tomllib; print(tomllib.load(open('Cargo.toml','rb'))['package']['version'])")
[ "$version" != "$current" ] || die "already at $current"

newer=$(python3 - "$current" "$version" <<'PY'
import sys
a = tuple(int(x) for x in sys.argv[1].split("."))
b = tuple(int(x) for x in sys.argv[2].split("."))
print("yes" if b > a else "no")
PY
)
[ "$newer" = "yes" ] || die "$version is not greater than the current $current"

python3 - "$version" <<'PY' || die "CHANGELOG.md has no non-empty '## [$version]' section; write it first, then rerun"
import re, sys
version = sys.argv[1]
text = open("CHANGELOG.md", encoding="utf-8").read()
m = re.search(rf"^## \[{re.escape(version)}\][^\n]*\n(.*?)(?=^## \[|\Z)", text, re.S | re.M)
if not m or not m.group(1).strip():
    sys.exit(1)
PY

[ -z "$(git status --porcelain)" ] || die "the working tree is not clean"
branch=$(git rev-parse --abbrev-ref HEAD)
[ "$branch" = "main" ] || die "expected branch main, on $branch"
git fetch -q origin main
[ "$(git rev-parse HEAD)" = "$(git rev-parse origin/main)" ] || die "main is not level with origin/main"
git rev-parse -q --verify "refs/tags/v$version" >/dev/null && die "tag v$version already exists"
git ls-remote --exit-code --heads origin "release/v$version" >/dev/null 2>&1 && die "branch release/v$version already exists on origin"

echo "version $current -> $version"
if [ "$dry" = 1 ]; then
  echo "dry run: would edit Cargo.toml and Cargo.lock, run the release build and tests, commit, push release/v$version"
  exit 0
fi

python3 - "$version" <<'PY'
import re, sys
from pathlib import Path
p = Path("Cargo.toml")
text = p.read_text(encoding="utf-8")
new, n = re.subn(
    r"(?m)^(version\s*=\s*)\"[0-9.]+\"",
    lambda m: f'{m.group(1)}"{sys.argv[1]}"',
    text,
    count=1,
)
if n != 1:
    sys.exit("could not find the package version line in Cargo.toml")
p.write_text(new, encoding="utf-8")
PY

# The lockfile records the package version, so it changes with the manifest.
cargo update -p gesta --offline >/dev/null 2>&1 || cargo update -p gesta >/dev/null 2>&1 || true

cargo build --release --quiet || die "the tree does not build at $version"
cargo test --release --quiet >/dev/null || die "the tests fail at $version"

git add Cargo.toml Cargo.lock
git commit -q -m "chore: version $version"
git push -q -u origin "release/v$version" || die "could not push release/v$version"
echo "committed $version on release/v$version and pushed it"
echo "next: gh pr create --base main --head release/v$version --title 'chore: version $version'"
echo "      after the merge: scripts/tag-release.sh $version"
