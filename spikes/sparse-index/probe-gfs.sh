#!/usr/bin/env bash
# Phase 6a: the agent-edit cases, in a private gfs workspace whose index is a
# hand-installed sparse index (see the plan for how it was built). Uses only
# commands proven on a throwaway clone not to touch out-of-cone files: no
# `git sparse-checkout`, ever, in a gfs workspace.
# Usage: probe-gfs.sh <workspace> <outside-file> <delete-file> <inside-file> <new-dir>
set -u
ws=$1; outside=$2; gone=$3; inside=$4; newdir=$5
cd "$ws" || exit 1
idx() { python3 "$(dirname "$0")/untr.py" stats .git/index 2>/dev/null | head -1; }
show() {
  echo "  \$ $*"
  local trace s e
  trace=$(mktemp); s=$(date +%s.%N)
  GIT_TRACE2_PERF=$trace "$@" >"$trace.out" 2>&1; local rc=$?
  e=$(date +%s.%N)
  sed 's/^/    /' "$trace.out" | head -${LINES_SHOWN:-8}
  printf '    [rc=%d, %.2f s' "$rc" "$(echo "$e - $s" | bc)"
  grep -q "label:ensure_full_index" "$trace" && printf ', index expanded'
  grep -o "directories-visited:[0-9]*" "$trace" | tail -1 | sed 's/^/, /' | tr -d '\n'
  echo "]"
  rm -f "$trace" "$trace.out"
}
git config advice.updateSparsePath false
echo "== index: $(idx)"
echo "== control: edit inside the cone ($inside)"
echo "# probe" >>"$inside"
show git status --porcelain
echo "== edit outside the cone ($outside)"
echo "# probe" >>"$outside"
show git status --porcelain
show git diff --stat
show git diff HEAD --stat
echo "   index: $(idx)"
show git add "$outside"
show git add --sparse "$outside"
show git status --porcelain
show git add -A
show git status --porcelain
show git commit -qam "probe: commit -a"
show git log -1 --stat --format=%s
echo "== git stash with the inside and outside edits"
show git stash
show git status --porcelain
show tail -c 8 "$outside"
show git stash pop
echo "== git checkout -- / git restore of the outside edit"
show git checkout -- "$outside"
show git restore "$outside"
show tail -c 8 "$outside"
echo "== git grep over the tree (pattern from the outside file's first line)"
pat=$(git show HEAD:"$outside" | grep -m1 -oE '[A-Za-z_]{8,}' | head -1)
show git grep -c -F "$pat"
show git grep -c -F "$pat" -- "$outside"
show sh -c "grep -c -F '$pat' '$outside'"
echo "== delete outside the cone ($gone)"
rm "$gone"
show git status --porcelain
show git add -A
show git status --porcelain
echo "== new file in a new directory outside the cone ($newdir)"
mkdir -p "$newdir" && echo new >"$newdir/new.txt"
show git status --porcelain
echo "   index: $(idx)"
show git status --porcelain
echo "   index: $(idx)"
show git add -A
show git status --porcelain
