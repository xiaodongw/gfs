#!/usr/bin/env bash
# Phase 6a: warm `git status` in a workspace, median of N, with the
# GIT_TRACE2_PERF regions that decide where the time goes.
# Usage: measure-status.sh <workspace> [runs=5] [extra git -c args...]
set -u
ws=$1; runs=${2:-5}; shift 2 2>/dev/null || shift $#
cd "$ws" || exit 1
git "$@" status --porcelain >/dev/null 2>&1   # settle: the run before is not measured
times=()
for i in $(seq 1 "$runs"); do
  trace=$(mktemp)
  s=$(date +%s.%N)
  GIT_TRACE2_PERF=$trace git "$@" status --porcelain >/dev/null 2>&1
  e=$(date +%s.%N)
  times+=("$(echo "$e - $s" | bc)")
  last=$trace
  [ "$i" -lt "$runs" ] && rm -f "$trace"
done
printf '%s\n' "${times[@]}" | sort -n | awk '{a[NR]=$1} END {printf "status: median %.3f s (min %.3f, max %.3f, n=%d)\n", a[int((NR+1)/2)], a[1], a[NR], NR}'
# Region totals (seconds) and data points from the last run.
awk -F'|' '
  /region_leave/ { lab=$9; gsub(/^ *\.*label:| *$/,"",lab); t=$7+0; if (lab ~ /^(do_read_index|refresh|read_directory|ensure_full_index|convert_to_sparse|untracked|worktrees|index|fsmonitor|do_write_index|clear_skip_worktree.*)/) printf "  %-55s %8.3f\n", lab, t }
  /data/ { d=$9; gsub(/^ *\.*/,"",d); if (d ~ /cache_nr|version|directories-visited|opendir|sum_lstat|untracked|sparse/) printf "  %s\n", d }
' "$last" | sort | uniq
ls -l .git/index | awk '{printf "  .git/index %d bytes\n", $5}'
rm -f "$last"
