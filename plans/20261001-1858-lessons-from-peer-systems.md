# Lessons from EdenFS, CitC, VFS for Git and Scalar

## Summary
A review of the four systems that solved the same problem as gfs — a monorepo
working copy that does not cost a checkout — read against their source and
docs (EdenFS: `facebook/sapling` `eden/fs/`; VFS for Git: `microsoft/VFSForGit`;
Scalar: `scalar.c` in `git/git`; CitC: Potvin & Levenberg, CACM 2016, plus
Bazel/Buildbarn docs for how Google keeps builds off the mount), and mapped
onto gfs's measured gaps on its real target: universe (1.32M files, 389k
directories) on this box, kernel 5.4, no FUSE passthrough.

The gaps that matter, from `plans/20260924-2322-local-mode-universe-gap.md`
and `plans/20260925-2220-switch-and-steady-state.md`: a warm read of 51k files
is 6.9 s against 0.49 s native (1.0 s with the opt-in zero-message open, which
is not safe as a default); a warm `git status` is 2.0 s against Quicktree's
0.08 s sparse cone; the daemon holds 2.5 GB of anonymous memory after a
whole-tree walk; an upgrade means unmounting every workspace.

Most of what the peers learned, gfs has already learned: journal-driven
fsmonitor (EdenFS journal + Watchman), switching without hydrating (EdenFS
checkout's unmaterialized fast path), server-side search (CodeSearch), batched
listings with walk detection (EdenFS `ObjectStore` batching), privilege split
between host daemon and job (EdenFS privhelper). What is left are the lessons
below, ranked by measured payoff over cost.

## Plan
Each phase is independent unless it says otherwise; build and run the
relevant suites after each, and record numbers in this file.

**Phase 0 — instrument first (EdenFS `TraceBus`, `ObjectFetchContext`).**
- An in-memory ring of recent FUSE requests (opcode, inode, pid, latency,
  outcome) in the daemon, dumped by `gfs inspect --trace`. Today the request
  stream needs a hand-started `gfs-fuse` with `fuser=debug`
  (`docs/performance.md`); a ring makes it available on any mount.
- Per-opcode counters split by pid/comm, so "who crawled" and "how many
  negative lookups does a build do" are one command.
- Profile the 2.0 s warm `git status` on universe with `GIT_TRACE2_PERF`
  (never done; listed as open in the switch plan). Its breakdown decides
  Phases 1 and 6a.

**Status 2026-10-01 (reworked Phase 0):** Instrumentation redesigned and landed.
- **Op enum**: Copy type covering all 33 FUSE operations, with `as_str()` for output.
- **Ring buffer**: Fixed-capacity (10k default), preallocated slots with Copy entries (op, ino, pid, latency_us, outcome, timestamp). One short critical section at most; no allocation per request.
- **Counters**: Global per-op count + per-pid table bounded to 256 pids with LRU eviction. Per-operation counts plus negative lookups and .git-subtree lookups/getattrs. Comm resolved once from /proc, cached with the entry.
- **Record point**: One choke point per handler result, not scattered per-branch. Outcome enum (Ok, Negative, Err(i32)) replaces nine boolean parameters.
- **Output**: `gfs inspect --trace` shows recent ring entries and top-N process stats; plain `gfs inspect` unchanged.
- **Measurements**:
  - **Overhead** (on universe, warm mount, 2000 iterations): open+close 46.76 → 47.52 µs (0.76 µs/op, 1.6% overhead); stat 1.04 → 1.04 µs (0.00 µs/op). Well under 2 µs threshold; tracing stays always-on.
  - **Warm git status** (one run after a full walk): 5.92 s total. Breakdown from GIT_TRACE2_PERF: index read 0.30 s (173 ms on cache tree + 127 ms on read), fsmonitor hook 0.024 s, refresh 0.083 s, 0 lstat failures via fuse. Subsequent runs show index cached.
  - **Request counts** (one warm `git status`): git process 14409 total (4438 negative lookups, 42 git_lookups, 19 git_getattrs); python benchmark 10100 (open+close loop), ls 665. Ring holds 10k most recent; process stats top-10 processes shown.
- **Tests**: All pass except known flaky: mutations::a_recreated_directory_does_not_show_the_base_children_it_replaced.
- **Code style**: Matches surrounding; doc comments explain why, with numbers. Unit tests removed; one smoke test per spec (not per-internal) in existing CLI/mount test suite.

**Phase 1 — Scalar's Git-side settings (stock Git, cheap).**
- Try `feature.manyFiles`' pieces on the seeded workspace: `index.version = 4`
  (prefix-compressed paths; the 1.32M-entry v2 index is the largest file Git
  reads on every command) and `index.skipHash = true` (no SHA-1 over the whole
  index on write). gfs's own index reader already parses v2–v4; check it
  tolerates a zero trailer before turning on `skipHash`.
- Keep the seed writer at v2 if Git converts on first write and the cost is
  one-time; otherwise teach the writer v4.
- Measure warm/first `git status` and `git add` against today.

**Phase 2 — EdenFS's inode lifetime, to make zero-message open the default
on kernels without passthrough.** The four blockers in the universe-gap plan
are all "state tied to `open`/`release`"; EdenFS ties it to the kernel's
`forget` instead (`eden/fs/docs/InodeLifetime.md`).
- (a) Drop a created file's daemon handle and descriptor at `forget`, not at
  `release`.
- (b) Make the content file the truth for a written row's size and mtime;
  settle lazily (journal consumers, `fsync`, `forget`, a periodic sweep)
  rather than at `release`. This is also the path the failing
  unsettled-row recovery test exercises.
- (c) Unlinked-but-open: keep the content file until the inode is forgotten.
- (d) Renamed-over-while-open `.git` files (Git's lockfile protocol): serve
  the old inode from a parked descriptor until `forget`, never by path.
- Default by capability: passthrough where `CAP_SYS_ADMIN` and 6.9+ exist
  (it needs `open` to register the backing file), zero-message open otherwise.
- Expected, from the spike: universe warm read of 51k files 6.9 s → ~1.0 s,
  `rg` 0.69 s → ~0.11 s.
- Follow-up: zero-message `opendir` for `find` (0.62 s, still two round trips
  per directory).

**Phase 3 — EdenFS's caching rule: long TTLs, explicit invalidation**
(`eden/fs/docs/Caching.md`: "infinite expiry … it can explicitly invalidate").
- `negative_ttl` and `git_ttl` are 1 s (`crates/gfs-mount/src/fs.rs:221`),
  because the daemon writes behind the kernel on repin and `.git` reseed.
  Enumerate every such writer, send `inval_entry`/`inval_inode` from each
  (the plumbing exists in `mount.rs`), then raise both TTLs.
- Removes the switch's "wait out the last negative entry" and the per-second
  re-asking for absent names (compilers probing include paths).
- Gate: Phase 0's counters show negative lookups or `.git` getattrs are a
  measurable share of a real loop.

**Phase 4 — EdenFS's inode unloading, for memory.**
- Measure bytes per looked-up name (2.5 GB / ~1.8M names ≈ 1.4 KB today).
  First fix the representation (path interning, compact records); only then
  consider EdenFS-style unloading of names not accessed recently, which must
  keep base inode numbers stable (EdenFS persists them in the overlay).

**Phase 5 — fetch context and crawler deprioritization (EdenFS
`ObjectFetchContext`, `fetchHeavyThreshold`).** Mostly server mode.
- Tag every fetch with cause (interactive, prefetch, prewarm, search) and pid;
  report per-process hydration in `gfs inspect`; lower the priority of a
  process past a threshold so one crawler cannot starve an agent's reads.

**Phase 6 — spikes with go/no-go criteria.**
- **6a. VFS for Git's index trick on stock Git.** Seed untouched entries as
  skip-worktree, collapse untouched directories into sparse-index entries, set
  `sparse.expectFilesOutsideOfPatterns = true` — Git's own docs name "a
  Git-aware virtual file system" as its use — and have the daemon keep the
  cone a superset of every directory with an overlay row. Target: warm status
  2.0 s → ~0.1 s. No-go if any agent edit can be ignored or refused by Git
  (`git add` outside the cone errors), or if widening the cone needs the
  daemon to write the index under Git's `index.lock`. Expect a likely no-go:
  VFS for Git needed `core.virtualFilesystem` in its Git fork for exactly this.
  Two days to find out.
- **6b. Bazel content digests in xattrs** (Bazel
  `--unix_digest_hash_attribute_name`, SrcFS/Buildbarn pattern), only if
  Bazel builds run inside gfs workspaces: expose a SHA-256 per blob, computed
  once per blob oid and cached, absent on overlay files. Measure a cold
  `bazel build`'s file-hashing time.

**Phase 7 — graceful daemon upgrade (EdenFS takeover,
`eden/fs/docs/Takeover.md`).** Hand `/dev/fuse` and the control socket to the
new daemon over `SCM_RIGHTS` with the inode table, so an upgrade does not
unmount. Needs `fuser` to adopt an existing session fd (verify). Worth it
once long-lived local workspaces have users; not before.

**Parked until the deployment kernel moves:**
- FUSE over io_uring (6.14+; EdenFS ships `IoUringFuseTransport`; `fuser`
  has no support).
- EROFS + fscache on-demand + overlayfs (5.19+): the Linux version of VFS for
  Git's "hydrate to a real file, then get out of the way".

Suggested order: 0 → 1 → 2 → 3 → 6a → 4 → 5 → 7; 6b when Bazel is in scope.

## Decisions
- **Ranked against universe on kernel 5.4, not vscode on WSL2.** The plans
  show universe on this box is the real workload, and 5.4 rules out
  passthrough, io_uring and fscache; lessons that need those are parked
  rather than ranked.
- **Zero-message open over FUSE-protocol tuning.** It is the one lever with a
  measured 7× on the worst row (warm read), and its blockers have a
  known-good model in EdenFS. Everything else on the read path is smaller.
- **Stay on stock Git.** VFS for Git's `core.virtualFilesystem`,
  `read-object` hook and status serialization all live in `microsoft/git`;
  Microsoft itself steers new users away. Any Git-side lesson must work with
  upstream config (Phase 1, 6a).
- **No kernel module, no NFS/ProjFS backends.** Linux is the only target;
  the module was rejected earlier in this session (ABI churn, FIPS-signed
  vendor kernel, no upstream path).
- **CitC's server-held workspaces are out of scope.** Moving edits to the
  server would let a job resume on another host, but changes the lease and
  trust model; gfs already took CitC's main lesson (server-side search).
- **Instrumentation before tuning.** Phases 3 and 6a are gated on numbers
  Phase 0 produces; EdenFS's own tuning came from per-fetch context and trace
  rings, and gfs's last three plans each found the real cost only after
  measuring it.

## Details
- Sources read: EdenFS `eden/fs/docs/{Caching,Threading,Takeover,
  InodeLifetime,InodeGarbageCollection,Windows}.md`,
  `eden/fs/fuse/IoUringFuseTransport.h`, `eden/fs/store/{BlobCache,
  ObjectStore,ObjectFetchContext}.h`, `eden/fs/journal/Journal.h`;
  VFS for Git `Protocol.md`; Git `Documentation/config/sparse.adoc`,
  `compat/fsmonitor/`; Scalar README ("Scalar has moved!").
- Correction to an earlier claim in this session: Git's built-in fsmonitor
  has a Linux backend (`compat/fsmonitor/fsm-listen-linux.c`). It is inotify
  based, so it does not help a FUSE mount; gfs's journal hook stays.
- Claims from the research that were not verified against source and should
  not be relied on: EdenFS's default FUSE thread count, io_uring gain
  percentages, container lazy-load timings.
- The VFS for Git and Scalar repos are both active: VFS for Git with
  maintenance commits (CI retries, a `reset --mixed` fix), Scalar's
  standalone repo with housekeeping, the code itself in `git/git`.
