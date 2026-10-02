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

**Status 2026-10-01: landed.** `crates/gfs-mount/src/trace.rs`: every FUSE
handler opens a span on entry that records when dropped (at the end of the
handler or of the future it spawned), into a fixed 16 384-slot ring and
per-op atomics, plus a per-process table (256 processes; the kernel reports
thread ids, mapped to their process once from `/proc/<tid>/status`).
`gfs inspect --trace` (a separate `Trace` control request) prints both.
Measured on universe, this box (kernel 5.4, 32 cores), local mode:
- Overhead, 2 000-iteration loops on a base file, median of 5, two
  back-to-back rounds against `fcebd5d`: `open`+`close` 14.6 → 15.3–15.7 µs
  (two requests, so ~0.4 µs each); `stat` 1.03 µs both (kernel-cached).
  Always on.
- Warm `git status`: 2.03 s (3 runs, 2.03–2.05). `GIT_TRACE2_PERF`:
  **`read_directory` 1.51 s** — 404 255 directories visited from the
  untracked cache, `opendir: 0`, so it is Git's own CPU walking the cache,
  not FUSE; index read 0.31 s (1 390 363 entries, v2); refresh 0.08 s
  (0 lstat); fsmonitor hook 0.016 s.
- Requests per warm `git status` (~8 800): 4 252 negative lookups (`.gitattributes`
  probed in every directory that holds a `.gitignore` and its ancestors),
  2 592 `open` + 1 923 `read` + 2 592 `release` (every one of universe's 2 483
  `.gitignore` files, re-read each run to validate the untracked cache),
  ~50 `.git` requests. The negatives repeat on every run only because the
  negative TTL is 1 s.
- `rg -F TODO agentbricks/` (4 416 files): first 119 788 requests (100 133
  `read`), second 8 821 (3 816 `open`/`release` pairs, 591 `opendir`/
  `releasedir`). `find agentbricks -type f`: 1 223 requests, all but 13
  `opendir`/`releasedir` pairs.
- `release`/`forget` arrive with pid 0 (the kernel sends them without a
  caller), so they are not attributed to a process.

What this decides: Phase 3 is justified (4 252 repeated negatives per status,
~0.06–0.2 s at 15–50 µs each). Phase 2 removes the `.gitignore` and `rg`
opens. The warm status is dominated by Git walking 404k untracked-cache
directories, which neither FUSE lever touches; only a smaller index or cache
(Phase 6a) does. Phase 1's index format addresses the 0.31 s index read.

**Phase 1 — Scalar's Git-side settings (stock Git, cheap).**
- Try `feature.manyFiles`' pieces on the seeded workspace: `index.version = 4`
  (prefix-compressed paths; the 1.32M-entry v2 index is the largest file Git
  reads on every command) and `index.skipHash = true` (no SHA-1 over the whole
  index on write). gfs's own index reader already parses v2–v4; check it
  tolerates a zero trailer before turning on `skipHash`.
- Keep the seed writer at v2 if Git converts on first write and the cost is
  one-time; otherwise teach the writer v4.
- Measure warm/first `git status` and `git add` against today.

**Status 2026-10-01: landed.** Git does *not* convert: `index.version`
applies only to an index Git creates, and the first status after a mount
rewrote the seeded index still at v2. So the seed builds v2 as before (every
invariant check is written against it) and `gfs_git::index::to_v4`
re-encodes it, with `skipHash`'s zero trailer, when `.git/index` is written;
`index.skipHash = true` in `gfs/config` keeps Git's own writes hash-free.
gitstatusd v1.5.4 reads the v4/zero-trailer index identically to v2.
Universe, master, warm, medians:

| | v2 (before) | v4 + skipHash |
|---|---:|---:|
| `.git/index` | 248 MB | 154 MB |
| `do_read_index` | 0.30 s | 0.28 s |
| warm `git status` | 2.11 s | 2.05 s |
| `git add` one file | 1.84 s | 1.26 s |

Entries verified equal to `git ls-tree -r` (same hash of `ls-files -s`), and a
commit on top keeps the index v4. Status barely moves because 1.51 s of it is
the untracked-cache walk (Phase 0); every command that *writes* the index
gains ~0.6 s.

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

**Status 2026-10-01: landed; zero-message open is the default for local
mode without passthrough.** `FsConfig::zero_message_open` is
`auto|on|off` (`gfs-fuse --zero-message-open`), resolved at `init`:
passthrough when the kernel offers it to a `CAP_SYS_ADMIN` daemon,
zero-message open for any other local-mode mount, `open`/`release` for
server mode (see Decisions). Per blocker, in `crates/gfs-mount/src/fs.rs`:
- (a) A handle-less `read`/`write` gets its overlay or `.git` descriptor
  from a 256-entry cache keyed by inode (`UNOPENED_DESCRIPTORS`), checked
  against the record's content id and reopened by path on a miss; `create`
  returns no handle and puts its descriptor there. `forget` drops the entry.
- (b) Rows are settled lazily with no fsmonitor stamp
  (`Overlay::settle`/`settle_one`): by `gfs status`, the commit plan, the
  switch's carry plan and the fsmonitor answer, at `fsync`, at `forget`, and
  by a 5 s sweep. Settled rows are offered to `reference_base` as `release`
  offered them (awaited by status and the plans, in the background
  otherwise). The recovery test failed on coarse file timestamps (a write
  within one jiffy of the create left the file's mtime behind the row's);
  recovery now advances the mtime to the clock.
- (c) The overlay hands released content ids to the caller
  (`Overlay::defer_releases`); the inode table counts live records per
  content id, and a file a live inode reads is kept (up to 4 096) and
  removed when the last such inode is forgotten. A write through such an
  inode goes into its own content, not the file that took its name.
- (d) Before a rename or unlink in `.git` takes the name of a regular file
  the kernel holds, a descriptor is opened on it (or moved from the cache)
  and parked on its inode until `forget` (cap 64 files / 512 MiB); reads,
  writes, `getattr` and `fsync` of that inode use it, and an inode with no
  parked descriptor whose path now names another inode answers `ESTALE`
  rather than the other file's bytes. Measured on 5.4: the parked count goes
  back to zero when the reader closes.
- Also: `switch_local`'s HEAD-only path invalidates `HEAD`, the branch ref
  and `config`, which it rewrites behind a kernel that now keeps every
  file's pages; `gfs inspect` reports the mode and the three counts.

Universe (1.32M files), master, private local mount, release builds, same
clone minutes apart: before = `b1e3309` built in a worktree, after = this
change; default config both. Request counts are `gfs inspect --trace`
deltas around each command.

| | before (`open`/`release`) | after (zero-message) |
|---|---:|---:|
| read `webapp/web` 52 250 files, cold | 7.78 s | 7.38 s |
| same, warm 1st / 2nd | 6.44 / 5.93 s | **1.09 / 0.62 s** |
| `rg -F TODO webapp/web` 1st / 2nd | 0.66 / 0.73 s | **0.15 / 0.12 s** |
| first `git status` | 4.93 s | 3.71 s |
| warm `git status` (3 runs, median) | 2.01 s (2.00–2.03) | 2.05 s (2.00–2.06) |
| `cp -r` 10 173 files into the workspace | 4.00 s | 3.63 s |
| daemon fds before / after the `cp -r` | 25 / 25 | 34 / 281 |
| requests, warm read (2nd) | 118 012 | 13 505 |
| requests, `rg` (2nd) | 117 534 | 12 887 |
| requests, warm `git status` | 10 712 | 4 278 |
| requests, `cp -r` | 105 862 | 74 946 |

The remaining read requests are `opendir`/`releasedir` (6 752 per pass,
kept by decision); for status, the 4 269 negative lookups Phase 3 targets.
The 2 600 `.gitignore` `open`/`release` pairs and 1 212 `read`s per status
are gone. Warm status stays at 2.0 s because 1.5 s of it is Git's own
untracked-cache walk (Phase 0). 281 fds after the copy is the 256-entry
cache plus what the daemon had; it does not grow with the file count.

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

**Status 2026-10-01: landed.** `negative_ttl` 1 s → 3600 s, `git_ttl` 1 s →
3600 s, and a new `git_state_ttl` of 1 s for `.git/gfs/**` outside the
projection. `object_negative_ttl` stays at 60 s (m05c's number; nothing
writes the object namespace behind the kernel, so it could be raised too, but
nothing measured asks for it). The switch's wait for the last negative entry
is gone. Who changes what behind the kernel, and how the kernel is now told:

| writer | what changes | how the kernel is told |
| --- | --- | --- |
| re-pin (`gfs switch`, `gfs refresh`, the re-pin after `gfs commit`/`AdoptCommit`) | the base: names appear, disappear, change attributes and bytes | every live record invalidated (dentry + inode, regular files on a new generation), as before; **new:** every `(parent, name)` the merged view answered as absent since the last re-pin, recorded at the lookup (`Gfs::negative_ttl_for`) and taken after the swap |
| re-pin's `seed_git_dir` | `HEAD`, `refs/heads/<branch>` and any directory it creates, `objects/info/alternates`, hooks, `gfs/config`, `config` (when changed), `packed-refs`, `index`, `gfs.json` | **new:** the seed returns every path it wrote or created, and each name is invalidated whether the kernel holds it present or absent (`Mount::invalidate_git`, `Gfs::behind_kernel`) |
| `switch_local`, HEAD-only path | `HEAD`, a new `refs/heads/<b>` and its directories, `config` (upstream) | the same, awaited before the switch returns. Before: only names with a live record, not awaited |
| `switch_local` before its re-pin | a new branch ref, `config` (upstream); on failure the ref is removed | the same, after the re-pin, success or failure |
| `persist` | `.git/gfs/mount.json` | as before (generation + invalidation, not awaited); under the 1 s state TTL |
| the overlay | `.git/gfs/overlay/**`: journal, WAL, content files, created and removed on every commit, sweep and GC of dropped copies | not invalidated; `git_state_ttl` (1 s). Daemon-private, nothing on a hot path reads it |
| the settle sweep (Phase 2) | nothing the kernel sees: it commits rows memory already serves | nothing needed |
| blob-reference conversion (`Content::Base`) | the row's content id; size, mode, times and bytes are unchanged (`Overlay::reference_base` refuses otherwise) | nothing needed; the inode table's record is republished |
| `LocalRepository::import_objects` | reads the workspace's `.git/objects`, writes the clone | nothing in the mount changes |

"The kernel invalidates on its own creates but not on another process's":
the only other writer is the daemon. A process cannot reach the shadowed
`.git` except through the daemon's retained handle (`/proc/<daemon>/fd/<n>`,
same uid), a descriptor or working directory taken before the mount, or a
mount namespace without the FUSE mount. All three are outside the model, as
ADR 0011 already assumed for the object namespace. Every create, rename and
unlink through the mount the kernel tracks itself. Ordering with a re-pin:
the lookup reads an epoch before it reads the pin and records its absence
only if the epoch has not moved; the re-pin bumps the epoch after the swap,
and `FUSE_NOTIFY_INVAL_ENTRY` takes the parent directory's lock that an
in-flight lookup holds, so an invalidation never lands before the dentry it
targets. The record is capped at 131 072 names, and at the cap it is flushed
(invalidated in the background) and restarted.

Universe (1.32M files), private local mount of `master`, zero-message open
(the default here), release builds, same clone minutes apart, two rounds
each (second round shown, caches warm on both): before = `f93d16c` built in a
worktree, after = this change. Requests are `gfs inspect --trace` deltas.

| | before | after |
| --- | ---: | ---: |
| requests per warm `git status` (2nd–5th run) | 4 298 | 13 |
| … of which negative lookups | 4 272 | 1 |
| … other ops | 4 289 `lookup`, 2 `getattr`, `create`/`unlink` of the lock, 1 `opendir` | 3 `lookup`, 3 `getattr`, the same lock and `opendir` |
| warm `git status`, median of 5 | 2.00 s (1.99–2.04) | 1.93 s (1.93–1.97) |
| 10 in a row: negatives per run | 4 272 every run | 1 every run |
| 10 in a row: time, median | 1.99 s | 1.93 s |
| `gfs switch --detach master~60` (316 files apart) | 1.58 s | 1.52 s |
| `gfs switch master` back | 1.58 s | 1.52 s |
| re-pin phases away / back, ms: resolve, index, seed+rebind, swap, invalidate | 173, 298, 889, 32, 50 / 165, 298, 898, 28, 43 | 168, 284, 879, 26, 21 / 159, 273, 896, 28, 19 |
| names invalidated per re-pin | 7 527 | 11 973 (+4 446 recorded absences) |
| first `git status` after each switch | 3.36 / 3.50 s, 4 455 negatives | 3.35 / 3.50 s, 4 453 negatives |

The remaining negative per status is Git's own `.git/index.lock` probe before
it creates and unlinks the lock; the unlink expires that dentry itself. The
first warm status after a full one also does 2 579 `getattr`s in both builds
(the `.gitignore` files the full status read). The status after a switch is a
full rescan in both builds (the fsmonitor token names the old generation),
so its 4 453 negatives are the ones the switch invalidated, asked for once.
Invalidation got faster despite more names because past 10 000 it runs on 8
threads. The wait for the last negative entry cost nothing in this sequence:
the switch's phases add up to its total in both builds, because the last
absence came more than 1 s before the switch. It did cost up to 1 s right
after a lookup. The first round's before switch-away took 7.62 s, which was
a cold index build for `master~60` (`resolve` 3.1 s, `index` 3.4 s), so the
second round is the one compared. The time saved per status, ~70 ms, is
about 4 270 lookups at ~16 µs. The status itself is still Git walking
404k untracked-cache directories (Phase 0), which only Phase 6a addresses.

Tests: `lifecycle::switching_to_another_commit_changes_what_already_cached_paths_read`
polled for up to 4 s for a name a switch adds (`docs/guide.md`, under the
root-level absence `docs`). It now asserts it immediately.
`local::what_a_switch_changes_behind_the_kernel_is_visible_when_it_returns`
covers a re-pin in local mode (a root name appears, one goes, `HEAD`, the
new branch ref Git had found absent, `git status`) and the HEAD-only
`switch -c`, with no sleep. Both fail with the invalidations disabled.
No other test slept to wait out a TTL.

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
- **Phase 2: zero-message open is the local-mode default, not the server
  default.** The brief said "whenever passthrough is not in use". Server
  mode keeps `open`/`release`: ADR 0009 puts the hydration budget's refusal
  at `open` (with no `open` it lands at the first `read`), a copy-up that
  loses the server fails at the `open` that needed it, and a remote read
  costs a fetch, which dwarfs the two round trips. The three server-mode
  tests that pin those semantics fail with it forced on (universe-gap plan,
  Phase C probe); `--zero-message-open on` remains for experiments.
- **Phase 2: `opendir` keeps its messages.** Zero-message `opendir` was
  already built behind the same flag; it is now its own flag, off. Without a
  handle every `readdir` rebuilds the listing (quadratic in a large
  directory's pages) and nothing pins its offsets while it is paged; it buys
  `find` 0.19 → 0.11 s. Follow-up, as planned.
- **Phase 2: descriptors from a bounded cache, not one per inode until
  `forget`** (as briefed): the kernel keeps inodes as long as it likes. 256
  because a miss is one `openat` and the box's default soft limit may be
  1 024; base blobs never use it (local mode serves them from memory).
- **Phase 2: settle without stamping fsmonitor.** The write already stamped
  its path; committing what memory holds changes nothing Git can observe,
  and a stamp per sweep would cost Git an `lstat` and an index write each.
- **Phase 2: deferred deletion lives in the filesystem, decided by the
  inode table**, because only it knows which inodes the kernel holds; the
  overlay only stops deleting (`defer_releases`) and keeps its "row first,
  file after" order. Lock order is deferred set, then inode table, so a
  forget racing a release can neither leak nor delete early.
- **Phase 2: an orphaned `.git` inode with no parked descriptor answers
  `ESTALE`.** When the cap evicts a parked descriptor, or the victim was not
  held when renamed, the only other answer is the file now at the path,
  which is exactly the bug (d) is about.
- **Phase 3: record absences rather than wait them out, or invalidate their
  parents.** A re-pin already invalidates every live directory. `d_invalidate`
  then prunes that directory's unused children, negative ones included, so
  most absences would go anyway. That leaves the root (never invalidated) and
  depends on dcache behaviour the FUSE protocol does not promise. Recording
  `(parent, name)` costs one hash insert per negative answer and roughly
  70 bytes per name (estimated, not measured), and does not depend on the
  kernel's pruning. The local-mode switch test passed its re-pin's `.git` half with the
  seed's invalidation disabled for exactly this reason: `refs/heads` was
  invalidated as a live directory.
- **Phase 3: `.git/gfs/` keeps a short TTL.** The overlay commits its
  journal and creates and removes content files behind the kernel all the
  time, and invalidating each would put notifications on the write path for
  a directory nobody reads through the mount. Everything else in `.git` is
  written by Git through the kernel or by a daemon writer that now reports
  its paths, so it gets the long TTL.
- **Phase 3: flush the absence record at a cap, not degrade.** The
  alternatives were a short TTL or none for names past the cap (which brings
  back the wait or the round trips) and an unbounded set. A flush is 131k
  notifications at the measured ~1.5 µs each, about 0.2 s (an estimate; not
  measured as a flush), off the FUSE threads. The kernel then asks each
  name once more.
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
- **Phase 2 limits that remain.** A path keeps its inode number across
  delete and re-create, so the kernel shares one inode between a descriptor
  on an unlinked file and a file re-created at the same path; under
  zero-message open the old descriptor then reads the new file (with
  `open`/`release` the two share the page cache, which was already wrong).
  A `gfs switch` re-seeds `.git/index` and friends behind the kernel; a
  reader holding the old index across the switch reads the new one (with a
  handle it kept the old). `ftruncate`/`fallocate` on an unlinked or
  renamed-over descriptor act on the path, on both paths, as before.
- **Phase 2 tests.** `crates/gfs-mount/tests/zero_message.rs`, one per
  blocker, pass in both modes. Found by them on the old path and fixed: a
  write through a descriptor whose file was renamed over republished the
  new file's row, so the old inode's size went stale.
- **Phase 3 limits.** A hard link inside `.git` gets two inode numbers (one
  per path), so a write through one name leaves the other's cached
  attributes stale for `git_ttl` (an hour, was 1 s). Git links only to
  rename a temporary object into place and then unlinks the temporary name,
  so no lasting pair exists in practice. A process that writes the shadowed
  `.git` through the daemon's `/proc/<pid>/fd` handle is not seen for an
  hour.
- **Phase 3 test runs** (`cargo test -p gfs-overlay -p gfs-git -p gfs-mount
  -p gfs-cli -p gfs-fuse --no-fail-fast`). Default: 473 passed, 3 failed:
  `mutations::a_recreated_directory_does_not_show_the_base_children_it_replaced`,
  `prefetch::reading_a_directory_through_fetches_the_rest_of_it`,
  `faults::a_deleted_base_directory_recreated_and_refilled_stays_consistent`.
  `GFS_TEST_ZERO_MESSAGE_OPEN=off`: 474 passed, 2 failed (the first two).
  The `faults` test is flaky on both paths and is not new: run as its whole
  binary, it failed in 8 of 10 runs after this change and 9 of 10 at
  `f93d16c`, and it passed 15 of 15 alone in both builds.
- The VFS for Git and Scalar repos are both active: VFS for Git with
  maintenance commits (CI retries, a `reset --mixed` fix), Scalar's
  standalone repo with housekeeping, the code itself in `git/git`.
