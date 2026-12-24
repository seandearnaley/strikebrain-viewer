#!/usr/bin/env bash
# Proves that a check catches a bug: with the bug in place the command must fail and say why,
# and without it the command must pass.
#
#   git add -A                 # your work, staged
#   ...edit the bug back in    # the only unstaged change
#   bash replay.sh "text the failure must show" cargo nextest run -p viewer --lib the_check
set -euo pipefail

if [ $# -lt 2 ]; then
    echo "usage: replay.sh <text the failure must show> <command...>" >&2
    exit 2
fi
expected=$1
shift
cd "$(git rev-parse --show-toplevel)"

if [ -n "$(git ls-files --others --exclude-standard)" ]; then
    echo "Untracked files would survive the replay. 'git add' the ones that are your work, 'git add -N' the ones that are the bug:" >&2
    git ls-files --others --exclude-standard >&2
    exit 2
fi

if git diff --quiet; then
    echo "No bug to replay: stage your work with 'git add -A', then edit the bug back in and leave it unstaged." >&2
    exit 2
fi
mkdir -p target
bug=target/replayed-bug.patch
log=target/replay.log
git diff --binary > "$bug"
echo "The bug, kept in $bug:"
git diff --stat

git diff -z --name-only --diff-filter=A > target/replayed-new-files
undo() {
    git restore -- .
    if [ -s target/replayed-new-files ]; then
        git rm -q --cached --pathspec-from-file=target/replayed-new-files --pathspec-file-nul
        xargs -0 rm -f -- < target/replayed-new-files
    fi
}
trap undo EXIT
status=0
"$@" > "$log" 2>&1 || status=$?
undo
trap - EXIT

tail -n 25 "$log"
if [ "$status" -eq 0 ]; then
    echo "NOT CAUGHT: the command passes with the bug in place." >&2
    exit 1
fi
if ! grep -qF -- "$expected" "$log"; then
    echo "WRONG FAILURE: it failed (exit $status), but never says '$expected'. Read $log: it may not have built, or caught something else." >&2
    exit 1
fi

if ! "$@" > "$log" 2>&1; then
    tail -n 25 "$log"
    echo "BROKEN CHECK: the command fails without the bug too." >&2
    exit 1
fi
if ! git diff --quiet; then
    echo "The command changed tracked files; look at 'git diff'." >&2
    exit 1
fi
echo "CAUGHT: exit $status with the bug ('$expected'), 0 without it."
