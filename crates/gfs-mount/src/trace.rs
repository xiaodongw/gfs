//! Request tracing: recent FUSE requests in a bounded ring buffer and per-opcode counters.
//!
//! Always-on trace ring that records recent FUSE requests with minimal allocation overhead.
//! Each entry is a Copy struct capturing the operation, inode, pid, latency, and outcome.
//!
//! Per-pid counters track per-operation counts and special metrics (negative lookups, git
//! operations). The pid table is bounded (max 256 pids) with LRU eviction. Comm names are
//! resolved from /proc once per pid and cached with the entry in the table.

use std::collections::HashMap;
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// Operation type recorded in the trace ring.
/// Copy and sized for cache-friendly entries.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Op {
  Lookup,
  Forget,
  Getattr,
  Setattr,
  Readlink,
  Mknod,
  Mkdir,
  Unlink,
  Rmdir,
  Symlink,
  Rename,
  Link,
  Open,
  Read,
  Write,
  Flush,
  Release,
  Fsync,
  Opendir,
  Readdir,
  Readdirplus,
  Releasedir,
  Fsyncdir,
  Statfs,
  Setxattr,
  Getxattr,
  Listxattr,
  Removexattr,
  Access,
  Create,
  Lseek,
  Fallocate,
}

impl Op {
  pub fn as_str(self) -> &'static str {
    match self {
      Op::Lookup => "lookup",
      Op::Forget => "forget",
      Op::Getattr => "getattr",
      Op::Setattr => "setattr",
      Op::Readlink => "readlink",
      Op::Mknod => "mknod",
      Op::Mkdir => "mkdir",
      Op::Unlink => "unlink",
      Op::Rmdir => "rmdir",
      Op::Symlink => "symlink",
      Op::Rename => "rename",
      Op::Link => "link",
      Op::Open => "open",
      Op::Read => "read",
      Op::Write => "write",
      Op::Flush => "flush",
      Op::Release => "release",
      Op::Fsync => "fsync",
      Op::Opendir => "opendir",
      Op::Readdir => "readdir",
      Op::Readdirplus => "readdirplus",
      Op::Releasedir => "releasedir",
      Op::Fsyncdir => "fsyncdir",
      Op::Statfs => "statfs",
      Op::Setxattr => "setxattr",
      Op::Getxattr => "getxattr",
      Op::Listxattr => "listxattr",
      Op::Removexattr => "removexattr",
      Op::Access => "access",
      Op::Create => "create",
      Op::Lseek => "lseek",
      Op::Fallocate => "fallocate",
    }
  }
}

/// Outcome of a request: success, negative result, or error.
#[derive(Copy, Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Outcome {
  Ok,
  Negative,
  Err(i32),
}

/// A single recorded FUSE request: Copy, cache-friendly, no allocations.
#[derive(Copy, Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct TraceEntry {
  pub op: Op,
  pub ino: u64,
  pub pid: u32,
  pub latency_us: u64,
  pub outcome: Outcome,
  pub ts: u64, // Monotonic timestamp, for ordering within the ring.
}

/// Per-pid counters: tracks per-operation counts and special metrics.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct PidCounters {
  pub pid: u32,
  pub comm: String,
  pub total_requests: u64,
  pub negative_lookups: u64,
  pub git_lookups: u64,
  pub git_getattrs: u64,
  pub errors: u64,
}

/// Request trace: fixed-capacity ring and bounded per-pid counters.
#[derive(Debug)]
pub struct RequestTrace {
  // Ring buffer: fixed-capacity array with write index.
  ring: Mutex<Vec<TraceEntry>>,
  ring_capacity: usize,
  global_ts: AtomicU64,

  // Per-pid counters: bounded to MAX_PIDS, with comm cached alongside.
  // Key is pid; LRU eviction on overflow.
  counters: Mutex<HashMap<u32, PidCounters>>,
  comm_cache: Mutex<HashMap<u32, String>>,
}

const MAX_PIDS: usize = 256;

impl RequestTrace {
  pub fn new(ring_capacity: usize) -> Self {
    RequestTrace {
      ring: Mutex::new(Vec::with_capacity(ring_capacity)),
      ring_capacity,
      global_ts: AtomicU64::new(0),
      counters: Mutex::new(HashMap::with_capacity(MAX_PIDS)),
      comm_cache: Mutex::new(HashMap::new()),
    }
  }

  /// Record a request at a choke point. Called once per handler result.
  /// op: operation type
  /// ino: inode number
  /// pid: process id
  /// latency_us: elapsed time in microseconds
  /// outcome: success, negative, or error code
  /// is_negative_lookup: true if a lookup returned negative (for tracking)
  /// is_git_op: true if in the .git subtree (for tracking git operations)
  pub fn record(
    &self,
    op: Op,
    ino: u64,
    pid: u32,
    latency_us: u64,
    outcome: Outcome,
    is_negative_lookup: bool,
    is_git_op: bool,
  ) {
    let ts = self.global_ts.fetch_add(1, Ordering::Relaxed);
    let entry = TraceEntry {
      op,
      ino,
      pid,
      latency_us,
      outcome,
      ts,
    };

    // Add to ring buffer with fixed capacity: write index wraps, no allocations.
    {
      let mut ring = self.ring.lock().expect("trace ring");
      let idx = (ts as usize) % self.ring_capacity;
      if ring.len() < self.ring_capacity {
        ring.push(entry);
      } else {
        ring[idx] = entry;
      }
    }

    // Update per-pid counters, evicting LRU if over capacity.
    let comm = self.get_comm(pid);
    let mut counters = self.counters.lock().expect("trace counters");
    if !counters.contains_key(&pid) && counters.len() >= MAX_PIDS {
      // Evict the pid with the fewest requests (simple LRU proxy).
      if let Some(evict_pid) = counters
        .iter()
        .min_by_key(|(_, c)| c.total_requests)
        .map(|(p, _)| *p)
      {
        counters.remove(&evict_pid);
      }
    }

    let counter = counters
      .entry(pid)
      .or_insert_with(|| PidCounters {
        pid,
        comm: comm.clone(),
        total_requests: 0,
        negative_lookups: 0,
        git_lookups: 0,
        git_getattrs: 0,
        errors: 0,
      });

    counter.total_requests += 1;
    if is_negative_lookup && op == Op::Lookup {
      counter.negative_lookups += 1;
    }
    if is_git_op && op == Op::Lookup {
      counter.git_lookups += 1;
    }
    if is_git_op && op == Op::Getattr {
      counter.git_getattrs += 1;
    }
    if let Outcome::Err(_) = outcome {
      counter.errors += 1;
    }
  }

  /// Get recent trace entries in reverse chronological order.
  pub fn recent_entries(&self, limit: Option<usize>) -> Vec<TraceEntry> {
    let ring = self.ring.lock().expect("trace ring");
    let mut entries: Vec<_> = ring.clone();
    // Sort by timestamp descending to get most recent first.
    entries.sort_by(|a, b| b.ts.cmp(&a.ts));
    let limit = limit.unwrap_or(entries.len());
    entries.into_iter().take(limit).collect()
  }

  /// Get top-N processes by request count.
  pub fn process_counters(&self, top_n: Option<usize>) -> Vec<PidCounters> {
    let counters = self.counters.lock().expect("trace counters");
    let mut result: Vec<_> = counters.values().cloned().collect();
    result.sort_by(|a, b| b.total_requests.cmp(&a.total_requests));
    if let Some(n) = top_n {
      result.truncate(n);
    }
    result
  }

  /// Resolve /proc/{pid}/comm once and cache it.
  fn get_comm(&self, pid: u32) -> String {
    let mut cache = self.comm_cache.lock().expect("comm cache");
    if let Some(cached) = cache.get(&pid) {
      return cached.clone();
    }
    let comm_path = format!("/proc/{}/comm", pid);
    let comm = fs::read_to_string(&comm_path)
      .map(|s| s.trim().to_string())
      .unwrap_or_else(|_| format!("(pid {})", pid));
    cache.insert(pid, comm.clone());
    comm
  }
}

impl Default for RequestTrace {
  fn default() -> Self {
    Self::new(10000)
  }
}
