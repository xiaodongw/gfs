#!/usr/bin/env bash
# Phase 6a: what stock Git does with skip-worktree entries whose files are
# present on disk (a gfs workspace presents the whole tree). Run on a plain,
# throwaway clone only -- never on a gfs workspace: `git sparse-checkout set`
# and `reapply` delete clean out-of-cone files, which through gfs would become
# whiteouts.
#
# Usage: probe-throwaway.sh <template-dir>
#   <template-dir>: a non-gfs clone with core.sparseCheckout, cone patterns
#   naming `scripts/` only, every file still present, and the index either
#   sparse or full (both carry skip-worktree on everything outside the cone).
# Each case runs on a fresh copy of the template and prints what Git reported.
set -u
tpl=$1
work=$(mktemp -d /tmp/gfsp6/case.XXXX)
outside=crates/gfs-git/src/index.rs   # tracked, outside the cone
inside=scripts/check.sh               # tracked, inside the cone

fresh() { rm -rf "$work/w"; cp -a "$tpl" "$work/w"; cd "$work/w" || exit 1; git update-index -q --refresh 2>/dev/null; }
show() { echo "  \$ $*"; "$@" 2>&1 | sed 's/^/    /' | head -12; echo "    [rc=${PIPESTATUS[0]}]"; }
case_() { echo; echo "== $1"; fresh; }

case_ "baseline"
show git status --porcelain
show git ls-files --sparse
case_ "edit a tracked file outside the cone"
echo "// edit" >>"$outside"
show git status --porcelain
show git diff --stat
show git diff HEAD --stat
show git commit -qam edit
show git log -1 --stat --format=%s
case_ "create a file in a new directory outside the cone"
mkdir -p crates/newdir && echo new >crates/newdir/new.txt
show git status --porcelain
show git status --porcelain --untracked-files=all
show git add -A
show git status --porcelain
case_ "create a file in an existing directory outside the cone"
echo new >crates/gfs-git/src/new.rs
show git status --porcelain
case_ "delete a tracked file outside the cone"
rm "$outside"
show git status --porcelain
show git add -A
show git status --porcelain
case_ "git add <edited outside path>"
echo "// edit" >>"$outside"
show git add "$outside"
show git status --porcelain
show git add --sparse "$outside"
show git status --porcelain
case_ "git add <unmodified outside path>"
show git add docs/ARCHITECTURE.md
case_ "git add -A / git add . with an outside edit"
echo "// edit" >>"$outside"
show git add -A
show git status --porcelain
show git add .
show git status --porcelain
case_ "git stash / pop with an inside and an outside edit"
echo "# edit" >>"$inside"; echo "// edit" >>"$outside"
show git stash
show git status --porcelain
show git diff --stat
show tail -c 20 "$outside"
show git stash pop
case_ "git checkout -- <outside path> / git restore"
echo "// edit" >>"$outside"
show git checkout -- "$outside"
show tail -c 20 "$outside"
show git restore "$outside"
show tail -c 20 "$outside"
show git restore --ignore-skip-worktree-bits "$outside"
show tail -c 20 "$outside"
case_ "git grep over the tree"
show git grep -c with_workspace_caches
show git grep -c with_workspace_caches -- crates
show git ls-files crates/gfs-git/src
case_ "widen: edit outside, then only info/sparse-checkout gains the directory"
echo "// edit" >>"$outside"
printf '/*\n!/*/\n/scripts/\n/crates/\n!/crates/*/\n/crates/gfs-git/\n' >.git/info/sparse-checkout
show git status --porcelain
show git ls-files --sparse -t crates
show git add "$outside"
show git status --porcelain
case_ "widen: edit outside, then git sparse-checkout add (does it touch the edited file?)"
echo "// edit" >>"$outside"
show git sparse-checkout add crates/gfs-git
show tail -c 20 "$outside"
show git status --porcelain
show find . -path ./.git -prune -o -type f -print -quit
show sh -c 'find . -path ./.git -prune -o -type f -print | wc -l'
case_ "reapply after widening the pattern file by hand"
echo "// edit" >>"$outside"
printf '/*\n!/*/\n/scripts/\n/crates/\n!/crates/*/\n/crates/gfs-git/\n' >.git/info/sparse-checkout
show git sparse-checkout reapply
show tail -c 20 "$outside"
show git status --porcelain
show sh -c 'find . -path ./.git -prune -o -type f -print | wc -l'
rm -rf "$work"
