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

## Plan
Phases, each built, tested and measured before the next:

1. **Mount**: skip the per-ref header read where `packed-refs` is
   `fully-peeled` (a packed ref with no `^` line is not a tag); header-read
   only loose refs. Log per-step mount timings.
2. **Parallel pack reader** (`gfs-git`): `pread`-based, no process-wide locks,
   pack idx v2 + multi-pack-index + alternates + loose objects, OFS/REF deltas,
   a per-thread delta-base cache. Every object it returns is verified against
   its id; anything it cannot read or verify falls back to libgit2. Local mode
   reads blobs through it.
3. **Tree snapshot**: per commit, one immutable file (directories, entries,
   names, modes, oids, sizes) built from the commit's cached index, cached
   beside it, mapped read-only and shared by every mount of the commit.
   Local-mode listings, entries, and sizes come from it; no libgit2, no
   listing-cache misses.
4. **readdir**: keep the built directory state across the calls of one
   listing (zero-message opendir), skip per-entry overlay resolution for a
   directory the overlay has nothing under.
5. **Walk prefetch**: a process that lists directories and reads what they
   hold gets each newly listed directory's blobs inflated ahead, in parallel,
   most recently listed first, into the bounded blob memory.
6. **readdirplus, per request**: advertise it, and answer with attributes
   only for callers that stat what they list; others get dirent-only entries
   (`nodeid` 0, which the kernel passes through as a plain dirent), so
   ADR 0014's objection (inodes for walks that never stat) does not apply.
   Needs a small fuser patch.
7. **Memory**: base inode records reference the snapshot instead of copying
   entries; tree cache and libgit2 caches shrunk; libgit2's mmap limit set.
8. Re-measure every row of the table against a fresh worktree baseline.

## Decisions
* **No on-disk blob cache (the proposal to save every read object as a file),
  for now.** Parallel inflate runs at ~170 k blobs/s (2 GB/s), faster than
  any reader here; a disk copy would add 19 GB of writes and a second
  page-cache copy for a whole-tree read, and a file per blob is 1.9 M creates.
  What makes cold reads slow is that inflation is serialized and on the
  reader's critical path, which phases 2 and 5 address. A disk cache becomes
  worth it with kernel passthrough (6.9+), where the kernel would read the
  cache file directly; this host runs 5.4. Revisit if phase 5 misses the
  cold-grep goal.
* **Own pack reader rather than gitoxide or a `git cat-file` pool.** gix maps
  every pack (RSS) and is a large dependency; a process pool moves memory into
  children and adds IPC per read. A reader verified against object ids, with
  libgit2 as the fallback, cannot serve wrong bytes.
* **Memory goal measured as RSS, reported anon/file separately.** File-backed
  pages of mapped packs are page cache the kernel can drop, but they count in
  RSS, so the daemon stops mapping packs for reads.

## Details
* Bench setup: `/ephemeral/gfs-bazel-bench/` (scripts/, logs/, results.txt);
  isolated host on `h.sock` there, started/stopped by `scripts/host.sh` by PID
  only. Production host (`/run/user/1000/gfs/host.sock`) untouched.
* Bazel must not have its output base under `/tmp` (linux-sandbox mounts a
  tmpfs there).
* A "warm" run hours later is not warm: the host has 0 GB free and the kernel
  drops dentries and page cache; warm runs must follow their cold run directly.
