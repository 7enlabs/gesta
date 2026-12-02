#!/usr/bin/env bash
# Move a branch without losing work, or refuse and say why.
#
# `git reset --hard` threw away uncommitted edits three times in three sessions, twice in the same
# command as the edit it erased. A rule written in a file did not stop it, so the rule is a program:
# every reset goes through here, and this refuses while the tree has anything uncommitted.
#
#     bench/safe_reset.sh --to origin/main
#     bench/safe_reset.sh --force --to main      throw the work away on purpose
#     bench/safe_reset.sh --self-test            prove both answers in a throwaway repo
#
# Every step is checked: a `git` that fails must stop the script, not fall through to a success
# message. `set -e` was missing in the first version and the self-test caught it here rather than in
# someone's repository.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root="${GESTA_SAFE_RESET_ROOT:-$here/..}"

if [ "${1:-}" = "--self-test" ]; then
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    cp "$here/safe_reset.sh" "$tmp/safe_reset.sh"
    export GESTA_SAFE_RESET_ROOT="$tmp"
    git -C "$tmp" init -q .
    git -C "$tmp" -c user.name=t -c user.email=t@t commit -q --allow-empty -m one
    echo work > "$tmp/dirty.txt"

    if "$tmp/safe_reset.sh" --to HEAD >/dev/null 2>&1; then
        echo "self-test FAILED: it reset a tree holding an uncommitted file" >&2
        exit 1
    fi
    echo "  [ok] refuses while the tree holds work"

    # Committed, not stashed: `stash -u` would take the script itself away with the other untracked
    # files, and the next call would be "command not found" rather than "a clean tree was refused".
    git -C "$tmp" add -A >/dev/null 2>&1
    git -C "$tmp" -c user.name=t -c user.email=t@t commit -q -m "work" >/dev/null 2>&1
    if ! "$tmp/safe_reset.sh" --to HEAD >/dev/null 2>&1; then
        echo "self-test FAILED: a clean tree was refused" >&2
        exit 1
    fi
    echo "  [ok] a clean tree goes through"

    echo work > "$tmp/dirty.txt"
    if ! "$tmp/safe_reset.sh" --force --to HEAD >/dev/null 2>&1; then
        echo "self-test FAILED: --force did not go through" >&2
        exit 1
    fi
    echo "  [ok] --force goes through"

    if "$tmp/safe_reset.sh" --to no-such-ref >/dev/null 2>&1; then
        echo "self-test FAILED: a ref that does not exist was reported as done" >&2
        exit 1
    fi
    echo "  [ok] a failing reset is not reported as done"
    echo "the guard answers both ways"
    exit 0
fi

cd "$root" || { echo "safe_reset: no repository at $root" >&2; exit 2; }

force=0
target=""
while [ $# -gt 0 ]; do
    case "$1" in
        --force) force=1 ;;
        --to) shift; target="${1:-}" ;;
        *) echo "safe_reset: unknown argument $1" >&2; exit 2 ;;
    esac
    shift
done
if [ -z "$target" ]; then
    echo "usage: bench/safe_reset.sh [--force] --to <ref>" >&2
    exit 2
fi

if [ "$force" -eq 0 ]; then
    dirty=$(git status --porcelain)
    if [ -n "$dirty" ]; then
        echo "safe_reset: refusing - these changes are not committed:" >&2
        echo "$dirty" | sed 's/^/    /' >&2
        echo "" >&2
        echo "    git stash                                   keep them, then reset" >&2
        echo "    bench/safe_reset.sh --force --to $target    throw them away on purpose" >&2
        exit 1
    fi
fi

git reset --hard "$target"
echo "safe_reset: now at $(git log --oneline -1)"
