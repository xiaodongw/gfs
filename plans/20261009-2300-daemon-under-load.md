# The daemon under a status storm

## Summary
On 2026-10-09 agents in local-mode universe workspaces kept failing with
"Another git process seems to be running" (`.git/index.lock`). The holder was
never gfs itself: Omnigent's changed-files panel polls `git status --porcelain
--untracked-files=all :(exclude)…` without `--no-optional-locks`, and plain
`git status` holds `index.lock` for its whole run. What made that a constant
lock was gfs: each such status took minutes, so about twenty overlapped. The
decision is to make gfs fast and robust under that load rather than change the
client.

Observed on the host daemon (pid 1331416, 5 universe mounts, 30 min uptime),
machine at load ~30 and swapping:
* **Memory**: 9.4 GB anonymous, ~all of it in 380 glibc thread-arena regions;
  live heap unknown. 7.7 GB more is file-backed: the 797 MB
  `multi-pack-index` mapped once per libgit2 handle (8x), i.e. ~1.8 GB of
  reclaimable page cache counted repeatedly, not a leak. Unmounting the
  largest workspace freed nothing.
* **Leaked sessions**: `gfs unmount` hit the 5 s timeout, forced a lazy
  unmount, then logged "the FUSE session thread did not exit even after a lazy
  unmount" (twice: `driver-test-master`, `uc-fuse-configmap-prod-endpoint`).
  Six sets of `fuser-*` threads for four live mounts; no process held a file in
  either detached mount.
* **Control socket is serial**: `serve_control` awaits each request before
  accepting the next. An `FsMonitorChanges` from a `git status` hook waited
  5+ minutes, and `gfs unmount` queued behind it for ~8 minutes. When the
  `Unmount` finally ran, dropping the listener reset a second `gfs unmount`
  still in the backlog ("control read: connection reset").
* **Status cost**: `uc-fuse-configmap` had 127 666 overlay rows, 754 k live
  inodes, 1.96 M numbered names; each Omnigent status made ~2 M `lookup`s at
  159 µs average. A pathspec (`:(exclude)…`) disables Git's untracked cache
  outright (`validate_untracked_cache`), so `-uall` with excludes walks every
  directory regardless of what gfs seeds.
* **`nlink 0` on `.git/index`**: a `stat` racing `index.lock` → `index`. The
  daemon renames on disk and parks the old inode before replying; until the
  kernel moves its dentry, `getattr` on the old inode answers from the parked,
  now-unlinked file. Transient and cosmetic (Git never reads the index's link
  count).

## Plan
**Phase 1 — the control socket never queues behind a slow request.**
* `serve_control` handles each connection on its own task; `Unmount` stops the
  accept loop only after its reply is written, and a second `Unmount` waits
  for the first teardown instead of returning early.
* Reproduce the slow `FsMonitorChanges` in an isolated host (private socket,
  scratch universe mount, a large overlay, concurrent `-uall` statuses) and fix
  what it waits on (settle, the overlay lock, or `status()` itself).

**Phase 2 — memory.**
* `heap::Counting` (done): `gfs inspect` reports live Rust heap beside
  `RssAnon`. Measure on the isolated host under the same storm.
* Live ≪ RSS: arena fragmentation; try a different allocator or a capped arena
  count, measured. Live ≈ RSS: find and shrink the structure.
* A mount whose session thread survives teardown must not keep its tables:
  find what keeps the session alive, and drop the filesystem's state on
  shutdown regardless.

**Phase 3 — status cost.** Per-lookup latency under concurrency (159 µs), and
the forget/lookup churn the kernel's reclaim causes.

## Decisions
* **Fix gfs, not Omnigent.** The user's call: any client may run plain `git
  status` in a loop, so gfs must stay fast and keep `unmount` responsive under
  it.
* **Count the heap before choosing an allocator.** Swapping allocators on a
  guess could hide a real leak behind lower fragmentation.

## Details
* `GIT_OPTIONAL_LOCKS=0` in the environment of whatever polls `git status`
  removes the lock contention with no gfs change; it does not make the status
  faster.
* The running binary (built 2026-10-05) already contains the uncommitted
  inode-table compaction (names as `(parent, component)`), so the figures
  above are with it.
