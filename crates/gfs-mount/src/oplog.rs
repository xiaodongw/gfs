//! The operation log: one JSON line per request, for "which file, which
//! process, how long".
//!
//! Two files under the log directory, both size-capped with one rotated
//! generation (`<name>.1`):
//!
//! * `slow.jsonl` -- every request that took at least the slow threshold, on
//!   every mount, always. Cheap because it is rare, and it is what catches the
//!   first incident: on 2026-10-09 the request that stalled `gfs unmount` for
//!   eight minutes left no trace anywhere.
//! * `ops.jsonl` -- every request, but only while `gfs oplog start` has it on,
//!   for a bounded time, optionally for one process. Not the default: a status
//!   storm on universe is ~27 000 requests a second, ~5 MB/s of log written to
//!   the disk that was already the bottleneck.
//!
//! Records are encoded on the thread that finished the request and handed to
//! one writer thread over a bounded queue. A full queue drops the record and
//! counts it: the log must never be the reason a FUSE thread waits.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Requests at least this slow go to `slow.jsonl`, unless the host says
/// otherwise.
pub const DEFAULT_SLOW: Duration = Duration::from_millis(10);
/// What `gfs oplog start` logs for when no duration is given.
pub const DEFAULT_WINDOW: Duration = Duration::from_secs(300);
/// The cap on `ops.jsonl` when `gfs oplog start` names none. Each file may
/// reach it once, so the log holds at most twice this.
pub const DEFAULT_ALL_BYTES: u64 = 1 << 30;
const SLOW_BYTES: u64 = 64 << 20;
/// Records in flight to the writer; ~2 s of a status storm.
const QUEUE: usize = 65_536;

pub const SLOW_FILE: &str = "slow.jsonl";
pub const ALL_FILE: &str = "ops.jsonl";

/// `$XDG_STATE_HOME/gfs/oplog`, or under `~/.local/state`: beside the
/// workspace registry, on disk rather than the tmpfs the host socket lives on,
/// because `ops.jsonl` may reach gigabytes.
pub fn default_dir() -> PathBuf {
  crate::registry::default_path()
    .parent()
    .map(|p| p.join("oplog"))
    .unwrap_or_else(|| PathBuf::from("oplog"))
}

/// One request, as a line of the log.
#[derive(Debug, serde::Serialize)]
pub struct Record<'a> {
  /// Unix seconds, microsecond precision, when the request finished.
  pub time: f64,
  pub workspace: &'a str,
  pub op: &'a str,
  /// The inode the request named: for a name-taking request, the parent
  /// directory's. Absent for a control request.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub ino: Option<u64>,
  /// Relative to the workspace root, which is the empty path. For a
  /// name-taking request (`lookup`, `create`, `unlink`, ...), the name under
  /// the parent the request named.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub path: Option<String>,
  /// The second name of a `rename` or `link`.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub to: Option<String>,
  pub uid: u32,
  pub pid: u32,
  /// The calling thread, which is what the kernel reports; `pid` is its process.
  pub tid: u32,
  pub comm: &'a str,
  /// Daemon-side time, from the request's arrival to its reply.
  pub us: u64,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub bytes: Option<u64>,
  #[serde(skip_serializing_if = "std::ops::Not::not")]
  pub negative: bool,
  #[serde(skip_serializing_if = "std::ops::Not::not")]
  pub git: bool,
}

pub fn now() -> f64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map(|d| d.as_secs_f64())
    .unwrap_or(0.0)
}

/// Which file a record goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Which {
  Slow,
  All,
}

struct Line {
  which: Which,
  json: String,
}

/// The host's writer: one thread and the two files, shared by every mount
/// logging to the same directory.
#[derive(Debug)]
pub struct Writer {
  dir: PathBuf,
  tx: SyncSender<Line>,
  all_cap: Arc<AtomicU64>,
  dropped: AtomicU64,
  queued: AtomicU64,
}

impl Writer {
  /// The writer for `dir`, started on first use. Held weakly here, so the
  /// thread ends when the last mount using it goes.
  pub fn shared(dir: &Path) -> std::io::Result<Arc<Writer>> {
    static WRITERS: OnceLock<Mutex<HashMap<PathBuf, Weak<Writer>>>> = OnceLock::new();
    let mut writers = WRITERS.get_or_init(Mutex::default).lock().expect("oplog writers");
    if let Some(writer) = writers.get(dir).and_then(Weak::upgrade) {
      return Ok(writer);
    }
    std::fs::create_dir_all(dir)?;
    let (tx, rx) = std::sync::mpsc::sync_channel(QUEUE);
    let all_cap = Arc::new(AtomicU64::new(DEFAULT_ALL_BYTES));
    let files = Files {
      slow: Rotating::open(dir.join(SLOW_FILE), SLOW_BYTES)?,
      all: None,
      all_path: dir.join(ALL_FILE),
      all_cap: Arc::clone(&all_cap),
    };
    std::thread::Builder::new()
      .name("gfs-oplog".into())
      .spawn(move || write_lines(rx, files))?;
    let writer = Arc::new(Writer {
      dir: dir.to_path_buf(),
      tx,
      all_cap,
      dropped: AtomicU64::new(0),
      queued: AtomicU64::new(0),
    });
    writers.insert(dir.to_path_buf(), Arc::downgrade(&writer));
    Ok(writer)
  }

  fn send(&self, which: Which, record: &Record<'_>) {
    let Ok(json) = serde_json::to_string(record) else {
      return;
    };
    match self.tx.try_send(Line { which, json }) {
      Ok(()) => {
        self.queued.fetch_add(1, Ordering::Relaxed);
      }
      Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
        self.dropped.fetch_add(1, Ordering::Relaxed);
      }
    }
  }
}

/// A file that starts over once it reaches its cap, keeping one previous
/// generation as `<path>.1`.
struct Rotating {
  path: PathBuf,
  out: BufWriter<File>,
  len: u64,
  cap: u64,
}

impl Rotating {
  fn open(path: PathBuf, cap: u64) -> std::io::Result<Rotating> {
    let file = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
    let len = file.metadata()?.len();
    Ok(Rotating {
      path,
      out: BufWriter::with_capacity(256 << 10, file),
      len,
      cap,
    })
  }

  fn write(&mut self, json: &str) -> std::io::Result<()> {
    let size = json.len() as u64 + 1;
    if self.len > 0 && self.len + size > self.cap {
      self.out.flush()?;
      let mut old = self.path.clone().into_os_string();
      old.push(".1");
      std::fs::rename(&self.path, old)?;
      let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&self.path)?;
      self.out = BufWriter::with_capacity(256 << 10, file);
      self.len = 0;
    }
    self.out.write_all(json.as_bytes())?;
    self.out.write_all(b"\n")?;
    self.len += size;
    Ok(())
  }
}

struct Files {
  slow: Rotating,
  /// Opened at the first record, so a host that never runs `gfs oplog start`
  /// leaves no empty `ops.jsonl` behind.
  all: Option<Rotating>,
  all_path: PathBuf,
  all_cap: Arc<AtomicU64>,
}

fn write_lines(rx: Receiver<Line>, mut files: Files) {
  loop {
    // Block for the first line; flush once the queue is drained, so a quiet
    // log is on disk within a second and a busy one is written in large
    // pieces.
    let line = match rx.recv_timeout(Duration::from_secs(1)) {
      Ok(line) => line,
      Err(RecvTimeoutError::Timeout) => continue,
      Err(RecvTimeoutError::Disconnected) => break,
    };
    let mut next = Some(line);
    while let Some(line) = next.take() {
      let written = match line.which {
        Which::Slow => files.slow.write(&line.json),
        Which::All => {
          let cap = files.all_cap.load(Ordering::Relaxed);
          match &mut files.all {
            Some(all) => {
              all.cap = cap;
              all.write(&line.json)
            }
            None => Rotating::open(files.all_path.clone(), cap).and_then(|mut all| {
              let written = all.write(&line.json);
              files.all = Some(all);
              written
            }),
          }
        }
      };
      if let Err(e) = written {
        tracing::warn!(error = %e, "writing the operation log failed");
      }
      next = rx.try_recv().ok();
    }
    let _ = files.slow.out.flush();
    if let Some(all) = &mut files.all {
      let _ = all.out.flush();
    }
  }
  let _ = files.slow.out.flush();
  if let Some(all) = &mut files.all {
    let _ = all.out.flush();
  }
}

/// One mount's switch on the log: the slow threshold, and whether everything
/// is being logged, until when, for which process.
#[derive(Debug)]
pub struct OpLog {
  writer: Arc<Writer>,
  slow_micros: u64,
  /// Unix seconds `ops.jsonl` logs this mount until; 0 when off.
  all_until: AtomicU64,
  /// The one process logged to `ops.jsonl`; 0 for every process.
  pid: AtomicU32,
}

/// What `gfs oplog` reports.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct OpLogStatus {
  pub dir: PathBuf,
  pub slow_threshold_micros: u64,
  /// Unix seconds; absent when `ops.jsonl` is not being written for this mount.
  pub all_until: Option<u64>,
  pub pid: Option<u32>,
  pub max_bytes: u64,
  /// Host-wide: records handed to the writer, and records dropped because
  /// its queue was full.
  pub queued: u64,
  pub dropped: u64,
}

impl OpLog {
  pub fn new(writer: Arc<Writer>, slow: Duration) -> OpLog {
    OpLog {
      writer,
      slow_micros: u64::try_from(slow.as_micros()).unwrap_or(u64::MAX),
      all_until: AtomicU64::new(0),
      pid: AtomicU32::new(0),
    }
  }

  /// Where a request this slow, from this process, should be logged.
  pub fn wants(&self, micros: u64, pid: u32) -> Option<Which> {
    let until = self.all_until.load(Ordering::Relaxed);
    if until != 0 {
      let wanted = self.pid.load(Ordering::Relaxed);
      if (wanted == 0 || wanted == pid) && (now() as u64) < until {
        return Some(Which::All);
      }
    }
    (micros >= self.slow_micros).then_some(Which::Slow)
  }

  pub fn write(&self, which: Which, record: &Record<'_>) {
    self.writer.send(which, record);
  }

  /// Log every request to `ops.jsonl` for `window`, optionally only `pid`'s.
  pub fn start(&self, window: Duration, pid: Option<u32>, max_bytes: Option<u64>) {
    self.writer.all_cap.store(max_bytes.unwrap_or(DEFAULT_ALL_BYTES), Ordering::Relaxed);
    self.pid.store(pid.unwrap_or(0), Ordering::Relaxed);
    let until = (now() as u64).saturating_add(window.as_secs().max(1));
    self.all_until.store(until, Ordering::Relaxed);
  }

  pub fn stop(&self) {
    self.all_until.store(0, Ordering::Relaxed);
  }

  pub fn status(&self) -> OpLogStatus {
    let until = self.all_until.load(Ordering::Relaxed);
    let pid = self.pid.load(Ordering::Relaxed);
    let active = until != 0 && (now() as u64) < until;
    OpLogStatus {
      dir: self.writer.dir.clone(),
      slow_threshold_micros: self.slow_micros,
      all_until: active.then_some(until),
      pid: (active && pid != 0).then_some(pid),
      max_bytes: self.writer.all_cap.load(Ordering::Relaxed),
      queued: self.writer.queued.load(Ordering::Relaxed),
      dropped: self.writer.dropped.load(Ordering::Relaxed),
    }
  }
}
