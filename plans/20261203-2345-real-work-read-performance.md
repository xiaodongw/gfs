# Real-work read performance: Bazel and grep on a universe workspace

## Summary
A real `bazel build //projects:projects` and a whole-tree `grep` on a local-mode
universe workspace (1.9 M files, 518 k directories, 19.4 GiB) against a
`git worktree` of the same commit, same disk (/ephemeral NVMe), 2026-12-03,
binary at a2e4e23:

| step | worktree | gfs | ratio | goal |
|---|---:|---:|---:|---:|
| create the tree | 35 s (`git worktree add`) | 10 s (`gfs mount`, index built; 9.5 s cold page cache with the index cached; 1.4 s warm) | | ≤ 5 s |
| build, fresh output base, warm remote cache | 216 s | 372 s, 389 s | 1.75x | ≤ 1.2x |
| no-op rebuild after `bazel shutdown` | 47–52 s | 156–174 s | 3.3x | |
| `grep -rIl FeatureFlag .`, cold (page cache dropped, new host) | 222 s | 427 s | 1.9x | ≤ 1.2x |
| same grep, warm | 22.6 s | 59.9 s | 2.65x | ≤ 1.5x |
| daemon memory after the grep | | RSS 4.1 GB (anon 1.77 GB, file 2.3 GB) | | ≤ 1 GB |

Where the time goes (gfs inspect --trace deltas):
* Bazel cold build: 1.19 M `readdir` at 430 us, 2.67 M `lookup` at 96 us,
  126 k `read` at 1.2 ms. `--watchfs` walks the whole tree on every server
  start: 2.4 M lookups + 1.0 M readdirs is the restart run.
* grep: 1.94 M `read` at 111 us, 1.04 M `readdir` at 53 us, lookups 6 us.
* Mount (cold): ~8 s reading the object header of each of ~30 k visible refs
  (`visible_ref_targets`) at random offsets in a 37 GB pack.

Root causes, from the code:
1. Every listing goes through libgit2: a `repo.odb()` + `read_header` per blob,
   and libgit2 serializes pack access process-wide (`git_mwindow` locks, the
   doc on `with_git_size_lookup` measured 1.45x at best on 16 threads).
2. The listing cache holds 32 768 directories; universe has 518 k, so a walk
   re-lists (and re-reads every header of) evicted directories.
3. Under zero-message opendir every `readdir` call rebuilds the directory
   state (overlay resolve, clone, cookie hash + sort per entry), including the
   empty end-of-directory call.
4. Blob reads inflate on demand on the reader's thread, through the same
   serialized libgit2: `git cat-file --batch` reads 200 k blobs in 13.5 s on one
   process and 1.2 s on 16, so the work parallelizes; libgit2 in-process does not.
5. Memory: 337 MiB inode table, 256 MiB tree cache, 256 MiB blob LRU, libgit2's
   1 GiB mmap windows of the packs (the RssFile).

Result, 2026-12-04, binary at 650e229, against a worktree baseline re-measured
the same hour (the host was slower than the day before: Bazel 216 -> 248 s):

| step | worktree | gfs before | gfs after | ratio | goal |
|---|---:|---:|---:|---:|---:|
| create the tree | 35 s | 10 s | 1.2–1.8 s | | ≤ 5 s ✓ |
| build, fresh output base, warm remote cache | 248 s (216 s day before) | 372–389 s | 224 s (228 s) | 0.90x (1.06x) | ≤ 1.2x ✓ |
| build after `bazel shutdown` | 51 s | 156–174 s | 57 s (43 s on a mount whose kernel caches survived) | 1.1x | |
| `grep -rIl FeatureFlag .`, cold | 240 s (222 s) | 427 s | 119–156 s | 0.5–0.7x | ≤ 1.2x ✓ |
| same grep, warm | 23.6 s | 59.9 s | 44.9 s | 1.9x | ≤ 1.5x ✗ |
| daemon RSS right after the cold grep | | 4.1 GB | 0.80 GB (0.91–0.97 GB at the old 5 s decay; peak 1.24–1.29 GB) | | ≤ 1 GB ✓ |

The warm grep is the one goal missed, and on this kernel it cannot be met
without risking stale reads: see Decisions.

## Plan
Phases, each built, tested and measured before the next (cold/warm grep,
Bazel cold/restart, RSS after the cold grep):

1. **Mount** (efcf787): skip the per-ref header read where `packed-refs` is
   `fully-peeled`. Cold-cache mount 9.5 s -> 1.8 s.
2. **Parallel pack reader** (ec532b4, `gfs-git`): `pread`-based, verified
   against object ids, libgit2 fallback. Cold reads first regressed (grep
   427 -> 526 s): random 4 KiB preads of the idx and pack where libgit2's
   mmap faulted 128 KiB around. Fixed in phase 5 by warming the idx
   sequentially at open and a `WILLNEED` read-around per object.
3. **Tree snapshot** (591cda2): one mmapped file per commit, built from the
   cached index, shared by every mount of the commit; listings, entries and
   sizes from it. The listing of every entry is checked equal to the
   pre-snapshot daemon's on every phase since (`verify vs-p3-gfs
   diff-lines=0`).
4. **readdir** (591cda2): listing state kept across a listing's calls
   under zero-message opendir.
5. **Walk prefetch** (591cda2): a thread that reads what it lists gets its
   next directories' blobs inflated ahead, 16 workers, single-flight.
   Grep cold 526 -> 181 s; Bazel 295 -> 278 s.
6. **readdirplus per request** (0bda775): attributes for a thread that looks
   up the files it lists, plain dirents (`nodeid` 0) for everyone else;
   fuser vendored with a one-line patch. Done without `READDIRPLUS_AUTO`
   (see Decisions). Bazel 277 -> 228 s, restart 85 -> 43 s, grep cold
   185 -> 152 s. ADR 0014 amended.
7. **Memory** (504fefc, 2b02e5f, 650e229): base inode records are a u32 into
   the snapshot (32-byte live records); local listings are not cached; blob
   memory 256 -> 96 MiB and prefetch window 64 -> 32 MiB; the seeded index is
   streamed instead of built through two copies of a 307 MB index (mount
   spike 816 -> 388 MB anon); jemalloc dirty decay 5 -> 1 s. RSS after the
   cold grep 1.22 -> 0.88 GB (records, listings, blob memory) -> 0.80 GB
   (decay).
8. Re-measured every row against a fresh worktree baseline (table above).

## Decisions
* **No on-disk blob cache (the proposal to save every read object as a file
  shared by all mounts).** Measured, it has nothing left to speed up: the
  cold grep is already 0.5–0.7x the ext4 worktree (119–156 s against
  222–240 s), so inflating from the pack is faster than reading checked-out
  files; the warm grep is served from the kernel page cache and its whole
  gap is 2.4 M `getattr` round trips (below), which a disk cache does not
  touch; the Bazel build is 0.90x. Its costs are real: 19.4 GiB written per
  whole-tree read, a second page-cache copy of everything read, 1.9 M file
  creates, and eviction and garbage collection shared across mounts. The
  part of the idea that pays -- one artifact per commit shared by every
  mount -- is the tree snapshot (phase 3), which is metadata. Revisit with
  kernel passthrough (6.9+), where the kernel would read a cache file
  directly and no `read` request would reach the daemon.
* **Prefetch blobs into memory, not files** (idea 2). Content prefetch for a
  thread that reads what it lists (phase 5) and attribute prefetch for one
  that stats what it lists (phase 6) are the two halves of it; both are
  per thread, so a build's parallel readers and a single walker do not
  confuse each other.
* **Inode size** (idea 3): done. A base record is now the entry's number in
  the snapshot (`Stored::Snap(u32)`), everything else boxed, so a live record
  is 32 bytes; the inode table after a whole-tree grep (2.42 M live) is
  ~227 MiB by the daemon's estimate, against 337 MiB before. The rest of the
  resident set is the blob memory, the snapshot mapping and allocator slack.
* **The warm-grep goal is not met, deliberately.** The warm run is 2.4 M
  `getattr` and nothing else: every FUSE `read` (and `readdir`) leaves
  `STATX_ATIME` in the inode's `inval_mask`, so grep's next `fstat` must ask
  the daemon. At ~8 µs a round trip that is ~20 s; the kernel's own share
  alone (~5.5 µs, 13 s) puts 1.5x (35 s) out of reach whatever the daemon
  does. The one way around it is to fill the page cache with
  `FUSE_NOTIFY_STORE` instead of answering reads, and under zero-message
  open that races a first write to a base file: the kernel locks the pages
  before the `write` reaches the daemon, a store blocked on them lands after
  the write and puts the base bytes back (and with `--writeback-cache` the
  stale page is written back). Making it safe needs `open` requests back,
  which cost two or three round trips per file -- more than the `getattr`.
  Not shipped; it is a correctness decision for the user, not a tuning one.
* **readdirplus without `READDIRPLUS_AUTO`.** With AUTO the kernel asks for
  `readdirplus` past a directory's first page only after lookups in
  between; fts walkers read the whole directory first, so `find -printf %s`
  still did 87 k lookups on 230 k entries. Plain `DO_READDIRPLUS` and a
  per-request answer: 4.2 k. The price for a walk that does not stat is the
  bigger entry format: 117.7 k -> 121.3 k listing requests on 339 k entries.
* **Arming a stat walker on one lookup.** Requiring two keeps a cold
  `git status -uall` at the kernel inodes plain `readdir` gives (519 k
  against 568 k) but costs `find` over a sparse tree 132 k lookups instead
  of 4.2 k; Git's run time is the same either way (35.5 s).
* **Own pack reader rather than gitoxide or a `git cat-file` pool**, and
  **memory goal measured as RSS**: as before.

## Details
* Bench setup: `/ephemeral/gfs-bazel-bench/` (scripts/, logs/, results.txt);
  isolated host on `h.sock` there, started/stopped by `scripts/host.sh` by PID
  only. Production host (`/run/user/1000/gfs/host.sock`) untouched.
  `phase.sh <bindir> <label> verify grep bazel` is one phase;
  `restart-ab.sh` an A/B of Bazel restarts; `plus-check.sh`,
  `status-check.sh`, `grep-mem.sh` the readdirplus, Git and memory checks.
* Bazel must not have its output base under `/tmp` (linux-sandbox mounts a
  tmpfs there).
* A "warm" run hours later is not warm: the host has 0 GB free and the kernel
  drops dentries and page cache; warm runs must follow their cold run directly.
* An A/B run right after a whole-tree grep is not comparable: the kernel was
  still reclaiming the previous mount's 2.4 M inodes, and the first
  per-request Bazel A/B showed 1.1 M forgets and 56 s where a rerun showed
  21 k and 43 s.
* `/home` filled up mid-way (cargo's `target/debug` at 116 GB); removing
  `target/debug/incremental` freed 42 GB.
* Tests: `a_deleted_base_directory_recreated_and_refilled_stays_consistent`
  fails on the baseline too; `reading_a_directory_through_fetches_the_rest_of_it`
  and `a_recreated_directory_does_not_show_the_base_children_it_replaced`
  are flaky under the full suite (both failed on the baseline, both pass
  alone).
* Peak memory is still 1.2–1.3 GB, for under a second: the walk prefetch's
  16 workers inflating deltified 1–6 MB JSON at once (every delta step is a
  new buffer). A byte budget on in-flight prefetch inflation would bound it;
  not done, since the goal is the resident set after the walk.
