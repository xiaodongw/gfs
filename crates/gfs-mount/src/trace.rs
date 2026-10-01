//! Request tracing: recent FUSE requests in a bounded ring buffer and per-opcode counters.
//!
//! A cheap, always-on trace ring that records recent FUSE requests for inspection
//! and profiling. Each entry captures opcode, inode, pid, latency, and outcome.
//!
//! Per-opcode counters split by pid/comm provide "who crawled" and operation-specific
//! metrics like negative lookups, getattrs on .git, opens, and total requests.
//!
//! The ring is bounded to limit memory overhead and comm is resolved lazily from /proc,
//! with a small per-pid cache to amortize lookups.

use std::collections::HashMap;
use std::fs;
use std::sync::atomic::AtomicU64;
use std::sync::Mutex;
use std::time::Instant;

/// A single recorded FUSE request.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct TraceEntry {
  pub opcode: String,
  pub inode: u64,
  pub pid: u32,
  pub comm: String,
  /// Latency in microseconds.
  pub latency_us: u64,
  /// 0 for success, error code otherwise.
  pub errno: i32,
}

/// Per-opcode, per-pid counters.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ProcessCounters {
  pub pid: u32,
  pub comm: String,
  pub total_requests: u64,
  pub negative_lookups: u64,
  pub git_getattrs: u64,
  pub git_lookups: u64,
  pub opens: u64,
  pub errors: u64,
}

/// Request trace ring buffer and per-opcode counters.
#[derive(Debug)]
pub struct RequestTrace {
  /// Ring buffer of recent requests (fixed capacity).
  ring: Mutex<Vec<TraceEntry>>,
  ring_capacity: usize,
  ring_index: AtomicU64,

  /// Per-opcode, per-pid counters. Map of (opcode, pid) -> counts.
  counters: Mutex<HashMap<(String, u32), ProcessCounters>>,

  /// Lazy cache: pid -> comm. Cleared periodically as pids die.
  comm_cache: Mutex<HashMap<u32, String>>,
}

impl RequestTrace {
  pub fn new(ring_capacity: usize) -> Self {
    RequestTrace {
      ring: Mutex::new(Vec::with_capacity(ring_capacity)),
      ring_capacity,
      ring_index: AtomicU64::new(0),
      counters: Mutex::new(HashMap::new()),
      comm_cache: Mutex::new(HashMap::new()),
    }
  }

  /// Record a FUSE request. Called at the start of a handler; elapsed duration
  /// is computed at the call site.
  pub fn record(
    &self,
    opcode: &str,
    inode: u64,
    pid: u32,
    latency_us: u64,
    errno: i32,
    is_negative_lookup: bool,
    is_git_getattr: bool,
    is_git_lookup: bool,
    is_open: bool,
  ) {
    let comm = self.get_comm(pid);
    let entry = TraceEntry {
      opcode: opcode.to_string(),
      inode,
      pid,
      comm: comm.clone(),
      latency_us,
      errno,
    };

    // Add to ring buffer.
    let mut ring = self.ring.lock().expect("trace ring");
    if ring.len() >= self.ring_capacity {
      ring.remove(0);
    }
    ring.push(entry.clone());
    drop(ring);

    // Update counters.
    let mut counters = self.counters.lock().expect("trace counters");
    let key = (opcode.to_string(), pid);
    let counter = counters.entry(key).or_insert_with(|| ProcessCounters {
      pid,
      comm,
      total_requests: 0,
      negative_lookups: 0,
      git_getattrs: 0,
      git_lookups: 0,
      opens: 0,
      errors: 0,
    });

    counter.total_requests += 1;
    if is_negative_lookup {
      counter.negative_lookups += 1;
    }
    if is_git_getattr {
      counter.git_getattrs += 1;
    }
    if is_git_lookup {
      counter.git_lookups += 1;
    }
    if is_open {
      counter.opens += 1;
    }
    if errno != 0 {
      counter.errors += 1;
    }
  }

  /// Get recent trace entries. Returns the ring buffer as-is (snapshot at call time).
  pub fn recent_entries(&self, limit: Option<usize>) -> Vec<TraceEntry> {
    let ring = self.ring.lock().expect("trace ring");
    let entries = ring.clone();
    let limit = limit.unwrap_or(entries.len());
    entries.into_iter().rev().take(limit).collect()
  }

  /// Get per-opcode, per-pid counters. Returns top-N processes by total requests.
  pub fn process_counters(&self, top_n: Option<usize>) -> Vec<ProcessCounters> {
    let counters = self.counters.lock().expect("trace counters");
    let mut by_pid: HashMap<u32, ProcessCounters> = HashMap::new();

    // Aggregate all opcodes for each pid.
    for counter in counters.values() {
      let entry = by_pid.entry(counter.pid).or_insert_with(|| ProcessCounters {
        pid: counter.pid,
        comm: counter.comm.clone(),
        total_requests: 0,
        negative_lookups: 0,
        git_getattrs: 0,
        git_lookups: 0,
        opens: 0,
        errors: 0,
      });

      entry.total_requests += counter.total_requests;
      entry.negative_lookups += counter.negative_lookups;
      entry.git_getattrs += counter.git_getattrs;
      entry.git_lookups += counter.git_lookups;
      entry.opens += counter.opens;
      entry.errors += counter.errors;
    }

    let mut result: Vec<_> = by_pid.into_values().collect();
    result.sort_by(|a, b| b.total_requests.cmp(&a.total_requests));
    if let Some(n) = top_n {
      result.truncate(n);
    }
    result
  }

  /// Resolve /proc/{pid}/comm, with a cache. Returns the comm string, or a
  /// placeholder if the pid is dead.
  fn get_comm(&self, pid: u32) -> String {
    let mut cache = self.comm_cache.lock().expect("comm cache");

    if let Some(cached) = cache.get(&pid) {
      return cached.clone();
    }

    // Try to read /proc/{pid}/comm.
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
    // 10k recent requests default.
    Self::new(10000)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn ring_buffer_capacity() {
    let trace = RequestTrace::new(3);
    trace.record("lookup", 1, 100, 100, 0, false, false, false, false);
    trace.record("getattr", 2, 100, 50, 0, false, false, false, false);
    trace.record("open", 3, 101, 75, 0, false, false, false, true);
    trace.record("read", 4, 101, 200, 0, false, false, false, false);

    let entries = trace.recent_entries(None);
    assert_eq!(entries.len(), 3); // Capacity is 3, so oldest is dropped.
    assert_eq!(entries[0].opcode, "read"); // Most recent first
    assert_eq!(entries[1].opcode, "open");
    assert_eq!(entries[2].opcode, "getattr");
  }

  #[test]
  fn counters_aggregation() {
    let trace = RequestTrace::new(100);
    trace.record("lookup", 1, 100, 100, 0, true, false, false, false);
    trace.record("lookup", 2, 100, 120, 0, true, false, false, false);
    trace.record("getattr", 3, 101, 50, 0, false, true, false, false);
    trace.record("open", 4, 100, 75, 0, false, false, false, true);

    let counters = trace.process_counters(None);
    assert_eq!(counters.len(), 2);
    assert_eq!(counters[0].pid, 100); // More requests
    assert_eq!(counters[0].total_requests, 3);
    assert_eq!(counters[0].negative_lookups, 2);
    assert_eq!(counters[0].opens, 1);

    assert_eq!(counters[1].pid, 101);
    assert_eq!(counters[1].total_requests, 1);
    assert_eq!(counters[1].git_getattrs, 1);
  }
}
