# Daemon metrics and an operation log

## Summary
Investigating the 2026-10-09 status storm (plans/20261009-2300-daemon-under-load.md)
needed `ps`, `/proc/*/wchan`, `sudo cat /proc/*/stack`, `perf` with DWARF
unwinding, and guesswork, and still could not answer "what is the fsmonitor
request waiting on" or "which mount owns the 9.4 GB". The daemon needs two
instruments: Prometheus metrics for trends (latency distributions, cache sizes,
memory, queue depth over time), and an operation log for individual requests
(which op, on which file, from which process, how long).

What exists: `trace.rs` opens a `Span` on every FUSE request and records it on
drop into a 16 384-entry ring (op, inode, pid, µs, negative/.git flags) and
per-op and per-process counts, read by `gfs inspect --trace`. It has no
latency distribution (mean only), no names, no uid, no errno, nothing for
control-socket requests, nothing over time, and it takes two process-wide
mutexes per request. The server (`gfs-service`) already uses `metrics` and
`metrics-exporter-prometheus`; the daemon does not.

## Plan
Done, as below, except where noted.

**Phase 1 — one recording point, three sinks.** The `Span` stays the single
place a request is recorded; it gains uid, errno, byte count, and the name
for name-taking ops (`lookup`, `create`, `mkdir`, `unlink`, `rmdir`,
`rename`, `symlink`, `link`). On drop it feeds the ring (as today), the
metrics, and the operation log when one is on. Control-socket requests
(`FsMonitorChanges`, `Status`, `Unmount`, …) get spans too: the slowest
request of 2026-10-09 was one of those, not a FUSE op. Replace the two global
mutexes with per-thread or sharded state so recording does not become the
contention it is meant to measure.

**Phase 2 — Prometheus.** Per mount (label `workspace`), never per process or
path (unbounded cardinality):
* `gfs_fuse_requests_total{op,outcome}` and
  `gfs_fuse_request_seconds{op}` histograms; `outcome` is ok / negative /
  error, and `.git` vs tree as a label.
* `gfs_control_request_seconds{request}`.
* Gauges: live inodes, numbered names, listing-cache dirs/entries, overlay
  rows, parked/unopened descriptors, FUSE requests in flight, blocking-pool
  tasks queued and running.
* Host-wide: live Rust heap (`heap::Counting`), `RssAnon`, threads, mounts,
  FUSE sessions still running after unmount.
* Lock wait time for the overlay and inode-table locks, as histograms: the
  direct answer to "what was fsmonitor waiting on".

**Phase 3 — the operation log.** A JSON line per request: wall time, mount,
op, inode, path (or parent + name), uid, pid, tid, process name, µs total,
µs waiting for the runtime/pool before the handler ran, errno, bytes, flags.
Written by one background thread from a bounded channel: a full channel drops
the record and counts the drop, so the log can never stall a FUSE thread.
Size-capped rotating files under the host's state directory.

**Phase 4 — smoke tests.** A mount's metrics endpoint answers with the
request counters after a read; an operation log started on a mount records a
`lookup` with its name, pid and uid.

## Decisions
_Important decisions made during this feature_

* **Extend the existing span rather than add a parallel mechanism.** Every
  handler already opens one at entry and it records on drop on whichever
  thread finishes the reply, so the new sinks cost no change to the 32
  handlers beyond passing the name.
* **No per-process or per-path metric labels.** A build spawns thousands of
  processes; Prometheus series are forever. Per-process detail belongs in the
  operation log and the existing `inspect --trace` table.
* **The operation log is not on for every request by default** (user's choice,
  2026-10-09). On 2026-10-09 one mount served ~80 M requests in 50 minutes
  (~27 k/s); at ~200 bytes a line that is ~5 MB/s, ~19 GB/hour, written to
  the disk that was already the bottleneck. Requests slower than a threshold
  are always logged; everything is logged only on demand (`gfs oplog`), with
  a cap. Rejected: everything always (cost distorts the measurement), on
  demand only (the first incident is never captured).
* **Metrics on an opt-in localhost port** (user's choice): `gfs-fuse
  --metrics-listen 127.0.0.1:<port>`, off by default, plus `gfs metrics` over
  the 0600 control socket. A TCP port is readable by any local user, which is
  why it is opt-in and carries no file names. Rejected: socket-only (nothing
  can scrape it), a node_exporter textfile (needs node_exporter).

* **Prometheus text rendered by hand, not through `metrics-exporter-prometheus`.**
  The server's recorder keeps raw histogram samples until a scrape or an
  upkeep pass drains them; an unscraped daemon at ~27 k requests/s would grow
  without bound. Fixed buckets in atomics (`gfs_types::latency`) cost the same
  scraped or not, and need no global recorder.
* **Lock waits count only contended acquisitions** (`TimedMutex`): an
  uncontended lock costs one `try_lock`, so timing the inode table -- taken
  several times per request -- adds no shared cache line to the hot path.

## Details
What was built:
* `crates/gfs-mount/src/oplog.rs`: `slow.jsonl` (always, >= `--slow-request-ms`,
  default 10, 64 MiB cap) and `ops.jsonl` (`gfs oplog start [--seconds]
  [--pid] [--max-bytes]`, default 300 s, 1 GiB cap), each with one rotated
  `.1`. Default directory `$XDG_STATE_HOME/gfs/oplog` (`--oplog-dir`). One
  writer thread per directory, a 65 536-record queue; full means dropped and
  counted (`gfs oplog status`, `gfs_oplog_dropped_total`).
* Record fields: `time` (unix s), `workspace`, `op` (`control:<request>` for
  the control socket), `ino` (the parent, for a name-taking op), `path` and
  `to` (relative to the workspace), `uid`, `pid`, `tid`, `comm`, `us`, `bytes`
  (read/write size), `negative`, `git`.
* `crates/gfs-mount/src/prometheus.rs` + `MountHost::metrics`: `gfs-fuse
  --metrics-listen 127.0.0.1:<port>` serves `/metrics`; `gfs daemon metrics`
  prints the same page over the host socket. Rendered on the blocking pool.
  Families: `gfs_fuse_request_seconds{workspace,op,area}`,
  `gfs_control_request_seconds{workspace,request}`,
  `gfs_lock_wait_seconds{workspace,lock=overlay|inode_table}`, per-mount
  gauges (inodes, listing cache, overlay rows/bytes, parked/unopened
  descriptors), every `FsStats` field as `gfs_fs_<field>_total`, and
  host-wide `gfs_mounts`, `gfs_filesystems_alive`, `gfs_heap_live_bytes`,
  `gfs_resident_anonymous_bytes`, `gfs_threads`, Tokio worker/task/queue
  gauges, op log counters.
* Smoke tests: `the_operation_log_records_each_request_with_its_name_process_and_user`
  (`tests/local.rs`), `the_metrics_page_reports_each_workspace_and_declares_each_family_once`
  (`tests/host.rs`).

Not done:
* **errno** is not recorded: the span does not see the reply, and the ~200
  `reply.error` sites would each need a call. `negative` covers ENOENT on
  lookup, the common case.
* **Blocking-pool queue depth**: Tokio exposes it only under `tokio_unstable`.
* **Time queued before the handler ran** is not separated from `us`.
* The trace ring and per-process table still take two process-wide mutexes
  per request; `gfs_lock_wait_seconds` can be extended to them to see whether
  that matters before changing it.

Pre-existing test failures (identical on HEAD + the uncommitted inode-table
work, without this change), not fixed here:
* `faults::a_deleted_base_directory_recreated_and_refilled_stays_consistent`,
  `mutations::a_recreated_directory_does_not_show_the_base_children_it_replaced`,
  `prefetch::reading_a_directory_through_fetches_the_rest_of_it`: flaky,
  roughly half the runs.
* `gfs-fuse` `fsmonitor::gfs_switch_leaves_local_commits_on_their_branch`:
  the test puts `target/debug` on `PATH` for the hook, which also holds the
  gfs `git` shim, so the daemon's `check_branch_name` runs the shim's
  `check-ref-format` and fails.
* `gfs-fuse` `show_untracked_all::a_new_file_deep_below_a_leaf_is_seen_with_show_untracked_files_all`:
  "the seeded untracked cache was not trusted" (1 112 `opendir`s, expected 0).
