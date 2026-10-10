# Large-repo spike: four universe mounts under real workloads

## Summary
Spike on 2026-10-10 against ~/universe (1 438 078 paths, 416 445 directories,
local mode, pinned at 11874c5c): one isolated host (own socket, oplog,
metrics port, no registry) serving four mounts, with a subagent per workload
running concurrently — scans (find/grep/rg/stat, content hashes against the
object DB), `git status` including Omnigent's poll, history moves (switch,
rebase, cherry-pick, merge, stash, reset), and a Bazel build plus write churn.
Each confirmed issue went to its own investigation/fix agent. The focus was
Omnigent's poll, the command behind the 2026-10-09 storm
(plans/20261009-2300-daemon-under-load.md):
`git status --porcelain --untracked-files=all ':(exclude).eggs' … ':(exclude)venv'`,
30 s timeout, no `--no-optional-locks`.

## Plan
Done, as below.
1. Isolated host + four mounts; four workload agents in parallel; a 30 s
   health sampler (heap, RSS, threads, mounts, disk).
2. Triage each report against the evidence; one fix agent per confirmed
   issue (git worktrees when two touched the code at once); review each diff
   and measure it before it lands on main.
3. End to end on main: single polls cold/warm, an 8- and a 20-poller storm
   over four mounts with a `git add` writer per mount, then unmount and
   host exit.

## Decisions
* **Measure on a private host, never the production one.** The user's
  workspaces run on /run/user/1000/gfs/host.sock. Despite a written rule, a
  fix agent ran `pkill -9 gfs-fuse` and killed the production daemons and the
  shared spike host (no live workspace was mounted on them at the time).
  docs/performance.md's traps section, which advised killing stale hosts,
  now says to stop your own by PID (c212b7d).
* **Rejected: a bigger listing cache** (44131ec, reverted in 97093cd). 512 k
  directories bought −14 % warm for +760 MiB per mount and reversed ADR
  0009. The repeat-walk cost was in the kernel, not in gfs's listing cache.
* **Rejected: skipping per-file rows when renaming a clean base
  directory.** The moved directory row is opaque and its children arrive as
  explicit rows; without them every moved file disappears. A clean-mount
  rename of 103 k files is 5.9 s, which is acceptable.
* **Rejected: answering full_rescan immediately after the vanished cap**
  (first fsmonitor attempt). That only moved the cost: git then lstat'd 1.43 M
  entries on every status, forever.
* **Rejected: readdirplus.** Measured slower: 38 µs per call against 34.9 µs
  for readdir, and more daemon time.
* **Not changed: zero-message opendir stays off by default.** It is the
  biggest warm-walk lever measured (below), but without a handle a paged
  listing is rebuilt per `readdir`, so offsets can shift under a concurrent
  unlink. Making it the default needs stable offsets first: the user's call.

## Details
Committed:

| Commit | What | Measured |
|---|---|---|
| b3c2f9c | fsmonitor answers stay deltas after the 4 096-path vanished cap | 3 statuses after 5 000 created+deleted files: 88/16/3.3 s → 10.6/1.5/0.6 s |
| 5a1673f, 93e8102 | `NEGATIVE_NAMES_CAP` 131 072 → 500 000 | pathspec walk probes ~160 k absent `.gitignore`s; each walk overflowed and flushed them. Warm poll 30 s → 11–15 s, +11 MB |
| 5d55042, 378f28e | abort a FUSE connection whose session outlives the lazy unmount, from the mount table's device | after a storm, 4/4 unmounts leaked their session and the host ignored SIGTERM; now ~10 s each, host exits |
| c212b7d | docs: never `pkill gfs-fuse` | — |

Omnigent poll, clean mount (main 378f28e, machine shared with other agents):

| | before | after |
|---|---|---|
| cold | 57–102 s | ~57 s |
| warm | 30–43 s | 11–15 s |
| warm, `--zero-message-opendir` | — | 6.5 s, zero daemon requests |
| storm, 8 pollers, cold mounts | — | 54 % of polls time out; ~30 % of `git add`s fail on index.lock |
| storm, 20 pollers, warm mounts | — | 0 timeouts, p50 20 s / p95 27 s under load 30–38; ~30 % of `git add`s fail |

Verified correct (no gfs bug): byte-exact file list (1 438 078 paths incl.
907 symlinks), sampled content hashes, `gfs switch` (4–12 s), stock switch
(25–32 s), rebase (30 s, conflict and abort included), cherry-pick, merge,
revert, reset, `stash -u` (139 s → 39 s with the fixes), Bazel build
(162 s cold, 0.8 s warm), 226 k-file copy (74 s). Full-repo `find` 8.8 s, `rg`
36–52 s.

Still open:
* **index.lock contention is inherent to the poll.** Plain `git status` holds
  index.lock for its whole walk. While a walk takes seconds, writers in that
  workspace fail. The only complete fixes: the poller sets
  `GIT_OPTIONAL_LOCKS=0` / `--no-optional-locks` (a one-line Omnigent
  change), or a sub-second walk (not reachable through FUSE for 416 k
  directories; zero-message opendir is the next lever).
* **Cold poll ~57 s.** About 835 k readdir at ~51 µs and 576 k lookups. A
  timed-out first poll still warms the kernel caches, so later polls
  converge, but the first one after a mount, switch or restart fails.
* **First status after a daemon restart on a big overlay.** The fallback
  `Overlay::status()` hashes every local-content file (~250 µs each, 51 s for
  ~200 k rows). Fix: persist the row's object id when its content settles,
  or hash in parallel.
* **Why the unmount is "busy" at all.** Nothing visible to this user holds
  the detached mounts: no fd, cwd, root or mapping, no mount namespace, and
  `waiting=0`. Root-owned processes were not inspected. ~100 live FUSE
  connections exist on this machine. `gfs_filesystems_alive` stays at 1 after
  the last unmount.
* **Rename of a directory whose subtree is already overlay rows**: 43 s for
  103 k (5.9 s when clean).
* **Test harness on this machine:** gfs-fuse integration tests need
  `/opt/databricks/command_shims` off PATH. The gfs `git` shim in target/*
  passes through to that wrapper, which flags recursion. This was the real
  cause of the "pre-existing" `gfs_switch_leaves_local_commits_on_their_branch`
  failure listed in plans/20261009-2320-metrics-and-operation-log.md.

Workload reports: ~/gfs-corpus/spike/reports/{scan,status,branch,build,rebase}.md.
