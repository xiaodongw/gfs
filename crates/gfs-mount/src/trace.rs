//! What the kernel asked, who asked it, and how long the answer took.
//!
//! Every FUSE handler opens a [`Span`] on entry and the span records itself
//! when it is dropped -- at the end of a synchronous handler, or when the
//! future a handler spawned completes, whichever thread that happens on. That
//! puts the whole of a request's daemon-side time in one number without a
//! recording call on every reply branch, and makes "the handler forgot to
//! trace" a missing line at the top rather than a missing line in one arm.
//!
//! Two products, both bounded and both free of per-request allocation:
//!
//! * a ring of the most recent requests, for "what was the kernel doing just
//!   now" -- the question `RUST_LOG=fuser=debug` on a hand-started daemon used
//!   to be the only answer to (`docs/performance.md`);
//! * request counts per operation, overall and per process, for "who crawled"
//!   and "how many absent names does a build probe". The per-process table
//!   keeps [`MAX_PROCESSES`] entries; a build spawns thousands of short-lived
//!   processes, so a newcomer past the bound evicts the quietest one.
//!
//! The kernel names the calling *thread*, not its process, so a threaded tool
//! -- `rg`, Git's preload and checkout workers -- arrives as many ids. Each id
//! is mapped to its process once, from `/proc/<tid>/status`, and the tables
//! are kept per process. A reused id inherits the old mapping until the
//! thread map is cleared; that is the price of not reading `/proc` per
//! request.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Recent requests kept in the ring.
pub const RING_CAPACITY: usize = 16_384;
/// Processes kept in the per-process table.
pub const MAX_PROCESSES: usize = 256;
/// Thread-to-process mappings kept before the map starts over.
const MAX_THREADS: usize = 8_192;

macro_rules! ops {
  ($($variant:ident => $name:literal),* $(,)?) => {
    /// A FUSE operation, as the kernel names it.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Op { $($variant),* }

    impl Op {
      pub const ALL: &'static [Op] = &[$(Op::$variant),*];

      pub fn as_str(self) -> &'static str {
        match self { $(Op::$variant => $name),* }
      }
    }
  };
}

ops! {
  Lookup => "lookup", Forget => "forget", Getattr => "getattr", Setattr => "setattr",
  Readlink => "readlink", Mknod => "mknod", Mkdir => "mkdir", Unlink => "unlink",
  Rmdir => "rmdir", Symlink => "symlink", Rename => "rename", Link => "link",
  Open => "open", Read => "read", Write => "write", Flush => "flush",
  Release => "release", Fsync => "fsync", Opendir => "opendir", Readdir => "readdir",
  Readdirplus => "readdirplus", Releasedir => "releasedir", Fsyncdir => "fsyncdir",
  Statfs => "statfs", Setxattr => "setxattr", Getxattr => "getxattr",
  Listxattr => "listxattr", Removexattr => "removexattr", Access => "access",
  Create => "create", Lseek => "lseek", Fallocate => "fallocate",
}

const OPS: usize = Op::ALL.len();

/// Set on a span by the handler when the answer was "no such name".
const NEGATIVE: u8 = 1;
/// Set on a span by the handler when the request was for the `.git` subtree.
const GIT: u8 = 2;

#[derive(Clone, Copy)]
struct Slot {
  seq: u64,
  op: Op,
  ino: u64,
  pid: u32,
  micros: u32,
  flags: u8,
}

struct Process {
  comm: String,
  total: u64,
  ops: [u64; OPS],
  negative_lookups: u64,
  git: u64,
}

/// One recent request, as `gfs inspect --trace` reports it.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct TraceEntry {
  pub seq: u64,
  pub op: String,
  pub ino: u64,
  pub pid: u32,
  pub micros: u32,
  pub negative: bool,
  pub git: bool,
}

/// Request counts for one operation.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct OpCount {
  pub op: String,
  pub count: u64,
  pub micros: u64,
}

/// Request counts for one process.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ProcessCount {
  pub pid: u32,
  pub comm: String,
  pub total: u64,
  pub negative_lookups: u64,
  /// Requests for the `.git` subtree.
  pub git: u64,
  /// Non-zero operations only.
  pub ops: Vec<(String, u64)>,
}

/// Everything `gfs inspect --trace` shows.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct TraceReport {
  /// Newest first.
  pub recent: Vec<TraceEntry>,
  pub ops: Vec<OpCount>,
  /// Busiest first.
  pub processes: Vec<ProcessCount>,
}

pub struct RequestTrace {
  seq: AtomicU64,
  count: [AtomicU64; OPS],
  micros: [AtomicU64; OPS],
  ring: Mutex<Box<[Option<Slot>]>>,
  processes: Mutex<Processes>,
}

#[derive(Default)]
struct Processes {
  /// Thread id, as the kernel reports it, to process id.
  threads: HashMap<u32, u32>,
  by_pid: HashMap<u32, Process>,
}

impl std::fmt::Debug for RequestTrace {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("RequestTrace").finish_non_exhaustive()
  }
}

impl Default for RequestTrace {
  fn default() -> Self {
    RequestTrace {
      seq: AtomicU64::new(0),
      count: std::array::from_fn(|_| AtomicU64::new(0)),
      micros: std::array::from_fn(|_| AtomicU64::new(0)),
      ring: Mutex::new(vec![None; RING_CAPACITY].into_boxed_slice()),
      processes: Mutex::default(),
    }
  }
}

impl RequestTrace {
  /// Open the span for one request. It records when dropped.
  pub fn span(self: &Arc<Self>, op: Op, ino: u64, tid: u32) -> Span {
    Span {
      trace: Arc::clone(self),
      op,
      ino,
      tid,
      start: Instant::now(),
      flags: 0,
    }
  }

  fn record(&self, op: Op, ino: u64, tid: u32, micros: u32, flags: u8) {
    let i = op as usize;
    self.count[i].fetch_add(1, Ordering::Relaxed);
    self.micros[i].fetch_add(u64::from(micros), Ordering::Relaxed);

    let mut processes = self.processes.lock().expect("trace processes");
    let pid = match processes.threads.get(&tid) {
      Some(pid) => *pid,
      None => {
        // A thread not seen before: read `/proc` outside the lock, since it
        // is syscalls every other FUSE thread would otherwise wait behind.
        drop(processes);
        let (pid, comm) = process_of(tid);
        processes = self.processes.lock().expect("trace processes");
        if processes.threads.len() >= MAX_THREADS {
          processes.threads.clear();
        }
        processes.threads.insert(tid, pid);
        if !processes.by_pid.contains_key(&pid) {
          if processes.by_pid.len() >= MAX_PROCESSES {
            let quietest = processes
              .by_pid
              .iter()
              .min_by_key(|(_, p)| p.total)
              .map(|(pid, _)| *pid);
            if let Some(quietest) = quietest {
              processes.by_pid.remove(&quietest);
            }
          }
          processes.by_pid.insert(
            pid,
            Process {
              comm,
              total: 0,
              ops: [0; OPS],
              negative_lookups: 0,
              git: 0,
            },
          );
        }
        pid
      }
    };
    // Present unless it was evicted while its threads stayed mapped; a
    // process that quiet does not need counting.
    if let Some(process) = processes.by_pid.get_mut(&pid) {
      process.total += 1;
      process.ops[i] += 1;
      if flags & NEGATIVE != 0 {
        process.negative_lookups += 1;
      }
      if flags & GIT != 0 {
        process.git += 1;
      }
    }
    drop(processes);

    let seq = self.seq.fetch_add(1, Ordering::Relaxed);
    let mut ring = self.ring.lock().expect("trace ring");
    ring[(seq % RING_CAPACITY as u64) as usize] = Some(Slot {
      seq,
      op,
      ino,
      pid,
      micros,
      flags,
    });
  }

  pub fn report(&self, top: usize) -> TraceReport {
    let mut recent: Vec<TraceEntry> = {
      let ring = self.ring.lock().expect("trace ring");
      ring
        .iter()
        .flatten()
        .map(|s| TraceEntry {
          seq: s.seq,
          op: s.op.as_str().to_owned(),
          ino: s.ino,
          pid: s.pid,
          micros: s.micros,
          negative: s.flags & NEGATIVE != 0,
          git: s.flags & GIT != 0,
        })
        .collect()
    };
    recent.sort_unstable_by(|a, b| b.seq.cmp(&a.seq));

    let ops = Op::ALL
      .iter()
      .map(|op| OpCount {
        op: op.as_str().to_owned(),
        count: self.count[*op as usize].load(Ordering::Relaxed),
        micros: self.micros[*op as usize].load(Ordering::Relaxed),
      })
      .filter(|c| c.count > 0)
      .collect();

    let mut processes: Vec<ProcessCount> = self
      .processes
      .lock()
      .expect("trace processes")
      .by_pid
      .iter()
      .map(|(pid, p)| ProcessCount {
        pid: *pid,
        comm: p.comm.clone(),
        total: p.total,
        negative_lookups: p.negative_lookups,
        git: p.git,
        ops: Op::ALL
          .iter()
          .filter(|op| p.ops[**op as usize] > 0)
          .map(|op| (op.as_str().to_owned(), p.ops[*op as usize]))
          .collect(),
      })
      .collect();
    processes.sort_unstable_by(|a, b| b.total.cmp(&a.total));
    processes.truncate(top);

    TraceReport {
      recent,
      ops,
      processes,
    }
  }
}

/// One request in flight; recorded when dropped.
#[derive(Debug)]
pub struct Span {
  trace: Arc<RequestTrace>,
  op: Op,
  ino: u64,
  tid: u32,
  start: Instant,
  flags: u8,
}

impl Span {
  /// The answer was "no such name".
  pub fn negative(&mut self) {
    self.flags |= NEGATIVE;
  }

  /// The request was for the `.git` subtree.
  pub fn git(&mut self) {
    self.flags |= GIT;
  }
}

impl Drop for Span {
  fn drop(&mut self) {
    let micros = u32::try_from(self.start.elapsed().as_micros()).unwrap_or(u32::MAX);
    self
      .trace
      .record(self.op, self.ino, self.tid, micros, self.flags);
  }
}

/// The process a thread belongs to, and that process's name. A thread that
/// has already exited is counted as its own process with no name.
fn process_of(tid: u32) -> (u32, String) {
  let pid = std::fs::read_to_string(format!("/proc/{tid}/status"))
    .ok()
    .and_then(|status| {
      status
        .lines()
        .find_map(|line| line.strip_prefix("Tgid:"))
        .and_then(|v| v.trim().parse().ok())
    })
    .unwrap_or(tid);
  let comm = std::fs::read_to_string(format!("/proc/{pid}/comm"))
    .map(|s| s.trim_end().to_owned())
    .unwrap_or_default();
  (pid, comm)
}
