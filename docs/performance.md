# Performance: what is measured, how to run it again, and the numbers today

This page is the runbook for the two benchmark suites and a record of what
they measured on 2026-09-03. Everything below is meant to be repeated on
another repository and another machine by editing one config line and
running the same commands; the tables then rebuild themselves from the raw
runs.

## What is measured

Two suites, both in `spikes/corpus/`, both against repositories named in
`spikes/corpus/corpus.conf`:

| suite | question | script | results |
| --- | --- | --- | --- |
| local mode against the alternatives | is a lazily mounted workspace over a clone a better `git worktree add`, and what does the server mount cost on top | `benchmark-local.sh` | [`../benchmarks/local-mode.md`](../benchmarks/local-mode.md) |
| the FUSE levers | what each kernel-side lever buys on the local mount, and how far from a native checkout the result is | `benchmark-levers.sh` + `merge-levers.py` | [`../benchmarks/fuse-levers.md`](../benchmarks/fuse-levers.md), raw runs in [`../benchmarks/fuse-levers/`](../benchmarks/fuse-levers/) |

Both run one task in a working tree and time each step with wall-clock
seconds, one run per configuration, a fresh mount and a fresh host per run.
The levers suite's task, in order: read 2 000 files through (the largest
top-level directory, capped), read them again, `rg -F TODO` over the tree
twice, read the largest blob twice, write 64 MiB in 4 KiB pieces with `dd`,
`cp -r` one source directory in from the clone, read both back, `git status`,
`git add -A` + commit; then a per-operation loop in Python (2 000 iterations
each of `open`+`close`, `open`+`read`+`close`, `stat`, and `pwrite` of 4 KiB
on a fresh file) on one base file and one overlay file. Steps are ordered so
that "cold" means the first touch since the mount.

## Prerequisites

- A release build: `cargo build --release --workspace`. The scripts refuse
  to run against a debug build.
- `rg` (ripgrep), `python3`, `bc`, `git` 2.4x+, FUSE 3 (`fusermount3`), and
  `/dev/fuse` writable by the user.
- Disk for the corpus: a bare mirror plus a non-bare clone per repository
  (vscode: 2.8 GiB clone; django: 0.9 GiB).
- For the passthrough columns, the kernel needs `CONFIG_FUSE_PASSTHROUGH`
  (6.9+; check `zcat /proc/config.gz | grep FUSE_PASSTHROUGH`) and the
  daemon binary needs the capability:

  ```sh
  sudo setcap cap_sys_admin+ep target/release/gfs-fuse
  getcap target/release/gfs-fuse    # cap_sys_admin=ep
  ```

  Every `cargo build --release` that rewrites the binary drops it; set it
  again before a passthrough run. Without it the daemon logs that it lacks
  the capability and takes the unprivileged path, and `gfs inspect` shows
  `kernel 0 opens served by passthrough` — that is how to tell which column
  you actually measured.

## Adding a repository

1. Add a line to `spikes/corpus/corpus.conf`: `<id> <role> <url>`. The id is
   what every script takes on its command line.
2. Fetch the mirror: `./spikes/corpus/fetch-corpus.sh <id>` (bare, under
   `~/gfs-corpus/mirrors/<id>.git`; `GFS_CORPUS_DIR` moves the root).
3. Make the non-bare clone the local-mode suites mount from by running the
   local-mode suite once: `./spikes/corpus/benchmark-local.sh <id>`. It
   clones `~/gfs-corpus/local/<id>` from the mirror with LFS smudging
   disabled (the mirror has no LFS endpoint) and `gc.auto` off, and reuses
   it afterwards. `GFS_LOCAL_DIR` moves it.

A private monorepo works the same way: a `file://` or SSH URL in
`corpus.conf`, and nothing in the scripts names a repository.

## Recording the machine

Every results page states the machine. Capture it with:

```sh
uname -r; nproc; free -g | awk '/Mem/ {print $2 " GiB"}'
git --version; rustc --version
cat /sys/block/$(lsblk -no PKNAME "$(df --output=source ~/gfs-corpus | tail -1)")/queue/rotational  # 0 = SSD
```

and the per-round-trip floor that anchors every per-file number: `fuser`'s
hello filesystem does `open`+`close` in 48 µs on the 2026-09-03 machine
(WSL2, Linux 6.18, 32 cores, 46 GiB, Git 2.53, Rust 1.97); a different
kernel or virtualization layer moves everything by that ratio.

## Running the levers suite

One column per invocation. The label is the column header; the environment
chooses the configuration:

```sh
B=./spikes/corpus/benchmark-levers.sh
GFS_BENCH_NATIVE=1                       $B "native worktree" vscode django
                                         $B "baseline"        vscode django   # whatever is built
GFS_BENCH_MOUNT_FLAGS=--writeback-cache  $B "+ writeback cache" vscode django
GFS_BENCH_WAIT_PREWARM=1 GFS_BENCH_MOUNT_FLAGS=--prewarm $B "+ prewarm" vscode django
# after setcap:
                                         $B "passthrough" vscode django
GFS_BENCH_WAIT_PREWARM=1 GFS_BENCH_MOUNT_FLAGS=--prewarm $B "passthrough + prewarm" vscode django
```

Each run prints one `## <repo> — <label>` section per repository with a
two-column table and the `gfs inspect` lines that prove the configuration
(`kernel N opens served by passthrough`, `prewarm done, N blobs …`). Save
each run's output as a file under `benchmarks/fuse-levers/` — the prefix
orders the columns — and rebuild the tables:

```sh
$B "my label" myrepo > benchmarks/fuse-levers/06-my-label.md
./spikes/corpus/merge-levers.py benchmarks/fuse-levers/*.md
```

The merge output is what sits between the `<!-- merged tables -->` markers
in `benchmarks/fuse-levers.md`. Other knobs: `GFS_LEVERS_WORK` (scratch
root, default `~/gfs-corpus/levers-bench`), `GFS_RG_BINARY`.

Do not rebuild `target/release` while a run is in progress: the host for the
second repository is spawned from the binary on disk at that moment.

## Running the local-mode suite

```sh
./spikes/corpus/benchmark-local.sh vscode django
```

Three legs per repository — `git worktree add`, `gfs mount --local`, and a
`gfs-server` started over a copy of the mirror with `gfs mount --repo` —
running the same task, plus disk allocated per workspace and a check that
all three commits produced the same tree. It starts its own server on
`127.0.0.1:8630/8631` (`GFS_BENCH_HTTP_ADDR`, `GFS_BENCH_GRPC_ADDR`) and
its own host socket, so it never touches a developer's session.

## Per-operation measurement by hand

When a step moves and the reason is not obvious, measure the operation
alone. The recipe that found every result in
[ADR 0014](adr/0014-answer-on-the-fuse-thread-and-let-the-kernel-keep-it.md):

- a Python loop of 2 000 iterations of the one syscall pair, on a file in a
  mount that is already warm, reporting µs per iteration (the tail of
  `benchmark-levers.sh` is exactly this);
- the daemon's CPU per thread from `/proc/<pid>/task/*/schedstat` before and
  after, which separates "the daemon worked" from "the daemon waited";
- the kernel's request stream: `gfs inspect --trace` before and after
  (below); for the arguments of each request, start `gfs-fuse` by hand with
  `RUST_LOG=info,fuser=debug`;
- for a before/after of one change, build the previous commit in a
  worktree with its own `CARGO_TARGET_DIR` and run the same loop against
  both `gfs`/`gfs-fuse` pairs back to back, on the same clone, minutes
  apart — the ADR 0017 numbers were taken that way, because a probe
  written on a different day has a different shape.

Traps: `ptrace` attach to the daemon is refused (`yama=1`); a daemon started
under `strace` cannot mount (setuid `fusermount3`); a shell command that
times out kills the daemon it spawned and leaks `refs/gfs/mounts/*` anchors
in the clone — delete them with `git update-ref -d`; a host socket under a
long scratch path fails with "path must be shorter than SUN_LEN", so put
the work directory under `~/gfs-corpus`; `gfs unmount` leaves the host
process running, and a host from before a rebuild still serves the old
binary on its socket — list them with `pgrep -af '^.*/gfs-fuse --socket'`
and stop the ones on *your* scratch socket by PID before a run. Never
`pkill gfs-fuse`: the same machine may run the production host
(`/run/user/<uid>/gfs/host.sock`) serving someone's live workspaces, and
`pkill -f <pattern>` also matches the shell running it.

## Per-operation tracing

Every daemon keeps a trace of what the kernel asked: requests per operation
with their mean daemon time, the same per process (the kernel's thread ids
mapped to processes), and a ring of the last 16 384 requests with inode,
pid, latency and whether a lookup was negative or in `.git`. It is always on
and costs ~0.4 µs per request (measured on universe, 2026-10-01).

```sh
gfs inspect --workspace <ws> --trace          # tables
gfs inspect --workspace <ws> --trace --json   # {"mount": …, "trace": …}
```

Counts are cumulative since the mount; take one snapshot before and one
after the command being measured and subtract the per-op table. The
per-process rows are a better delta for one command, since each run is a
new pid. `release` and `forget` carry no caller and are filed under pid 0.

## The numbers on 2026-09-03

Full tables with every column are in the two results pages; this is the
shape of the answer. vscode is 17 926 files in a 2.8 GiB clone; django is
7 078 files in 871 MiB.

**Creating a workspace** (from `local-mode.md`):

| | git worktree | gfs local | gfs server |
| --- | ---: | ---: | ---: |
| one vscode workspace | 2.31 s, 298 MiB | 0.17 s, 2.8 MiB | 0.23 s, 3.2 MiB + 62 MiB cache |
| five vscode workspaces | 12.0 s, 1 490 MiB | 0.69 s, 12.8 MiB | — |

**Using it** (vscode, from `fuse-levers.md`). "ADR 0014" is the build
every lever was measured against; "best" is the current build (ADR 0017,
mutations on the FUSE thread) with the capability set and `--prewarm`;
"no cap" is the same build without the capability, which is what an
unprivileged deployment gets:

| step | native worktree | gfs, ADR 0014 | gfs, no cap | gfs, best | best ÷ native |
| --- | ---: | ---: | ---: | ---: | ---: |
| read 2 000 files, first time | 0.041 s | 0.746 s | 0.865 s | 0.460 s | 11× |
| read again | 0.040 s | 0.264 s | 0.280 s | 0.278 s | 7× |
| `rg` over the tree, first | 0.041 s | 0.654 s | 0.691 s | 0.392 s | 10× |
| `rg` again | 0.034 s | 0.158 s | 0.163 s | 0.163 s | 5× |
| 64 MiB in 4 KiB writes | 0.070 s | 3.950 s | 1.912 s | 0.874 s | 12× |
| `cp -r` 10 225 files in | 1.10 s | 29.4 s | 6.19 s | 5.79 s | 5.3× |
| read those files back | 0.20 s | 2.77 s | 2.99 s | 1.82 s | 9× |
| `git status` | 0.55 s | 0.73 s | 0.78 s | 0.84 s | 1.5× |
| `git add -A` + commit | 1.14 s | 4.92 s | 4.89 s | 3.85 s | 3.4× |
| `open`+`close`, one file | 2.7 µs | 63.5 µs | 64 µs | 67 µs | 25× |
| one 4 KiB write | 3.0 µs | 244 µs | 107 µs | 56 µs | 19× |

The write path split: ADR 0017 removes the journal work behind every
`create`, `release` and `write` (the `cp -r` row, 29.4 → 8.9 s on its
own); passthrough removes the `write` request itself (the `dd` and 4 KiB
rows). They stack: 6.4 s with both.

**What each lever bought**, in isolation, on vscode:

| lever | needs | moved | did not move |
| --- | --- | --- | --- |
| passthrough (ADR 0015) | `CAP_SYS_ADMIN` on `gfs-fuse` | 4 KiB write 244 → 52 µs; overlay reopen+read 216 → 87 µs; 64 MiB read-back 48 → 9 ms; commit 4.9 → 3.9 s | warm base-blob reads (already page-cache hits); `cp -r` |
| `--writeback-cache` (ADR 0016) | nothing; opt-in | 4 KiB write 244 → 52 µs; the `dd` 3.95 → 0.85 s | everything else; a refused write is reported at `close` |
| `--prewarm` | nothing; local mode | cold read of 2 000 files 0.75 → 0.49 s; first `rg` 0.65 → 0.40 s, for 0.38 s of background inflate | warm anything |
| the journal (ADR 0017) | nothing; always on | `cp -r` 10 225 files 29.4 → 8.9 s; 4 KiB write 244 → 155 µs; `dd` 3.95 → 2.6 s; `create`+`close` 2 350 → 416 µs | reads, `git status`, per-open rows |
| mutations on the FUSE thread (ADR 0003, 2026-09-03 amendment) | nothing; default | `cp -r` 8.9 → 6.2 s; 4 KiB write 155 → 107 µs; `dd` 2.6 → 1.9 s; `create`+`close` 413 → 330 µs wall, 406 → 225 µs CPU | reads, `git status`, commit; 16 FUSE threads make cold parallel reads worse |

Passthrough and the writeback cache do not combine: the kernel grants
neither when asked for both, and the daemon drops the writeback request
when it has passthrough.

**Where the remaining time is.** Per file read: two kernel round trips
(`open`, `release`) at the machine's 16–25 µs floor, which is the 10× on
whole-tree reads. Per file written by a tool like `cp`: about 0.85 ms
after ADR 0017, of which the one journal transaction is 30 µs and the two
round trips about 65 µs; the rest is daemon CPU in the `create` and
`release` paths, which wants a CPU profile rather than another lever.

## Branch switches in local mode (2026-09-30)

On `~/universe`: 1.33M files, a 236 MB index, kernel 5.4, a 32-core box
under memory pressure (0 GB free). Private workspace over the clone, the
branches 24k–161k files apart. Every `git status` was compared with
`git -c core.fsmonitor=false -c core.untrackedCache=false status`; all
matched. Plan `plans/20260925-2220-switch-and-steady-state.md` has every
run.

| | time |
| --- | ---: |
| stock `git switch`, 161k files differ | 93 s, 2.2 GB of overlay |
| the same with `checkout.workers=8` (now seeded) | 77 s |
| the same after the directory-scan fixes | 53 s |
| `gfs switch`, target index cached | 1.3–2.5 s |
| `gfs switch`, target index built (first pin of a commit) | 4–13 s |
| `gfs switch` carrying a few uncommitted edits | 2.5 s |
| `gfs switch` over 60k modified rows | 5.0 s |
| `gfs switch` right after a stock `git commit` | 2.0 s |
| `gfs switch` back after a stock switch (208k rows judged against `HEAD`) | 10.5 s, copies freed (was 19 s) |
| a refusal (conflicting edit, or something staged) | 0.4 s |
| `git status` with nothing new | 1.9–2.2 s, no index write |
| first `git status` after a `gfs switch` | 3.6–4.8 s |

Where a re-pin's time goes, from the host log's `re-pinned` line
(`resolve_ms`, `index_ms`, `seed_and_rebind_ms`, `invalidate_ms`): with the
index cached, about 0.2 s resolving, 0.2–0.9 s reading the index, 0.7 s
seeding `.git` and rebinding the overlay, and 4–5 µs per name the kernel
had cached (1.3 s for 300k). A switch right after a whole-tree walk (an
uncached `git status`) took 6–12 s, almost all of it in resolving: the
walk had pushed the clone's 752 MB pack index and 14 MB `packed-refs` out
of the page cache, and 20 s later the same step took 0.24 s.

A stock checkout's time is not in writing files (1.2 s in
`GIT_TRACE2_PERF`, 7 s in tree traversal). Most of the rest was the daemon:
`perf` put 44% of its CPU in a scan of every overlay row on each `rmdir`,
now a range lookup (93 → 53 s with the workers). What remains is per
operation: Git issues 148k unlinks, 22k rmdirs and over a million
`lstat`s, and an unlink of a base file costs about 130 us of daemon CPU
(the whiteout row, the parent's times, one journal transaction).

`gfs switch` after a stock checkout logs a `planned the carry` line:
judging 208k rows against `HEAD` is 4.2 s of tree diff and lookups (run
concurrently), 0.4 s hashing 82k copies on 16 threads, and 0.3 s
classifying; the re-pin then frees the 2.2 GB of copies in the background.

## Reading a result

- Columns are single runs; treat differences under about 10 % on the
  sub-second steps as noise, and re-run before concluding anything from
  them. The per-operation rows are stable to a few µs.
- The `gfs inspect` lines under each table are the configuration's proof.
  Zero passthrough opens in a "passthrough" column means the capability
  was not on the binary that ran.
- `anchors left: 0` is the cleanup check; a non-zero count means a daemon
  was killed mid-run and the clone holds `refs/gfs/mounts/*` to delete.
