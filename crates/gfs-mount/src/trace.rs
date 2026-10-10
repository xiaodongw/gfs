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
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use gfs_types::BytePath;

use crate::oplog::{OpLog, Record};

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
  comm: Arc<str>,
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

pub use gfs_types::latency::{Latency, BUCKETS_MICROS};

/// Where a request was: the merged tree, or the `.git` passthrough.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Area {
  Tree,
  Git,
}

impl Area {
  pub const ALL: [Area; 2] = [Area::Tree, Area::Git];

  pub fn as_str(self) -> &'static str {
    match self {
      Area::Tree => "tree",
      Area::Git => "git",
    }
  }
}

/// What a mount attaches once it knows its workspace: the label its records
/// carry, the operation log, and how to turn an inode into a path. Absent in
/// a filesystem nothing mounted, which then records only the ring and the
/// counts.
pub struct Observer {
  pub workspace: Arc<str>,
  pub oplog: Option<OpLog>,
  /// The inode's current path; called only for a request being logged.
  pub resolve: Box<dyn Fn(u64) -> Option<BytePath> + Send + Sync>,
}

impl std::fmt::Debug for Observer {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Observer")
      .field("workspace", &self.workspace)
      .field("oplog", &self.oplog)
      .finish_non_exhaustive()
  }
}

pub struct RequestTrace {
  seq: AtomicU64,
  count: [AtomicU64; OPS],
  micros: [AtomicU64; OPS],
  /// Indexed `op * 2 + area`.
  latency: Box<[Latency]>,
  negative: AtomicU64,
  /// Control-socket requests by name. Rare enough for a lock.
  control: Mutex<HashMap<&'static str, Arc<Latency>>>,
  ring: Mutex<Box<[Option<Slot>]>>,
  processes: Mutex<Processes>,
  observer: OnceLock<Observer>,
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
      latency: (0..OPS * Area::ALL.len()).map(|_| Latency::default()).collect(),
      negative: AtomicU64::new(0),
      control: Mutex::default(),
      ring: Mutex::new(vec![None; RING_CAPACITY].into_boxed_slice()),
      processes: Mutex::default(),
      observer: OnceLock::new(),
    }
  }
}

impl RequestTrace {
  /// Open the span for one request. It records when dropped.
  pub fn span(self: &Arc<Self>, op: Op, ino: u64, tid: u32, uid: u32) -> Span {
    Span {
      trace: Arc::clone(self),
      op,
      ino,
      tid,
      uid,
      start: Instant::now(),
      flags: 0,
      name: None,
      to: None,
      bytes: None,
    }
  }

  /// Called once, by the mount that owns this filesystem.
  pub fn attach(&self, observer: Observer) {
    let _ = self.observer.set(observer);
  }

  pub fn oplog(&self) -> Option<&OpLog> {
    self.observer.get().and_then(|o| o.oplog.as_ref())
  }

  pub fn workspace(&self) -> Option<&str> {
    self.observer.get().map(|o| &*o.workspace)
  }

  /// The latency of `op` in `area`, for the metrics.
  pub fn latency(&self, op: Op, area: Area) -> &Latency {
    &self.latency[op as usize * 2 + area as usize]
  }

  /// Lookups answered "no such name".
  pub fn negative_lookups(&self) -> u64 {
    self.negative.load(Ordering::Relaxed)
  }

  /// Control requests by name, with their latency.
  pub fn control_latency(&self) -> Vec<(&'static str, Arc<Latency>)> {
    let control = self.control.lock().expect("control latency");
    let mut all: Vec<_> = control.iter().map(|(k, v)| (*k, Arc::clone(v))).collect();
    all.sort_unstable_by_key(|(name, _)| *name);
    all
  }

  /// One control-socket request, from the process `pid` (as the socket's peer
  /// credentials name it).
  pub fn control(&self, request: &'static str, elapsed: Duration, uid: u32, pid: u32) {
    let micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
    let latency = Arc::clone(
      self
        .control
        .lock()
        .expect("control latency")
        .entry(request)
        .or_default(),
    );
    latency.observe(micros);
    let Some(observer) = self.observer.get() else {
      return;
    };
    let Some(oplog) = &observer.oplog else {
      return;
    };
    if let Some(which) = oplog.wants(micros, pid) {
      let (_, comm) = process_of(pid);
      let op = format!("control:{request}");
      oplog.write(
        which,
        &Record {
          time: crate::oplog::now(),
          workspace: &observer.workspace,
          op: &op,
          ino: None,
          path: None,
          to: None,
          uid,
          pid,
          tid: pid,
          comm: &comm,
          us: micros,
          bytes: None,
          negative: false,
          git: false,
        },
      );
    }
  }

  fn record(&self, span: &Span, micros: u32) {
    let (op, ino, tid, flags) = (span.op, span.ino, span.tid, span.flags);
    let i = op as usize;
    self.count[i].fetch_add(1, Ordering::Relaxed);
    self.micros[i].fetch_add(u64::from(micros), Ordering::Relaxed);
    let area = if flags & GIT != 0 { Area::Git } else { Area::Tree };
    self.latency(op, area).observe(u64::from(micros));
    if flags & NEGATIVE != 0 {
      self.negative.fetch_add(1, Ordering::Relaxed);
    }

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
              comm: comm.into(),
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
    let logged = self
      .observer
      .get()
      .and_then(|o| Some((o, o.oplog.as_ref()?)))
      .and_then(|(o, oplog)| Some((o, oplog, oplog.wants(u64::from(micros), pid)?)));
    let mut comm = None;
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
      if logged.is_some() {
        comm = Some(Arc::clone(&process.comm));
      }
    }
    drop(processes);

    let seq = self.seq.fetch_add(1, Ordering::Relaxed);
    {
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

    // Outside every lock: resolving a path takes the inode table's.
    if let Some((observer, oplog, which)) = logged {
      let named = |parent: u64, name: Option<&[u8]>| {
        let path = (observer.resolve)(parent)?;
        Some(match name {
          Some(name) => path.join(name),
          None => path,
        })
      };
      let lossy = |p: BytePath| String::from_utf8_lossy(p.as_bytes()).into_owned();
      let path = named(ino, span.name.as_deref()).map(lossy);
      let to = span
        .to
        .as_ref()
        .and_then(|(parent, name)| named(*parent, Some(name)))
        .map(lossy);
      oplog.write(
        which,
        &Record {
          time: crate::oplog::now(),
          workspace: &observer.workspace,
          op: op.as_str(),
          ino: Some(ino),
          path,
          to,
          uid: span.uid,
          pid,
          tid,
          comm: comm.as_deref().unwrap_or(""),
          us: u64::from(micros),
          bytes: span.bytes,
          negative: flags & NEGATIVE != 0,
          git: flags & GIT != 0,
        },
      );
    }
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
        comm: p.comm.to_string(),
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
  /// The inode the request named: for a name-taking request, the parent.
  ino: u64,
  tid: u32,
  uid: u32,
  start: Instant,
  flags: u8,
  name: Option<Box<[u8]>>,
  to: Option<(u64, Box<[u8]>)>,
  bytes: Option<u64>,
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

  /// The name a name-taking request gave under its parent.
  pub fn name(&mut self, name: &[u8]) {
    self.name = Some(name.into());
  }

  /// The second name of a `rename` or `link`, under its own parent.
  pub fn to(&mut self, parent: u64, name: &[u8]) {
    self.to = Some((parent, name.into()));
  }

  /// Bytes the request asked to read or write.
  pub fn bytes(&mut self, bytes: u64) {
    self.bytes = Some(bytes);
  }
}

impl Drop for Span {
  fn drop(&mut self) {
    let micros = u32::try_from(self.start.elapsed().as_micros()).unwrap_or(u32::MAX);
    let trace = Arc::clone(&self.trace);
    trace.record(self, micros);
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
