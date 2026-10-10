//! The crash-safe copy-on-write overlay.
//!
//! DESIGN.md section 6.4 fixes the model: the mounted base is immutable, and
//! every local mutation is recorded in a per-job overlay — a journal of path
//! state, content files for created and copied-up data, and whiteouts for deleted
//! base paths. This crate is that overlay. It is deliberately network-free and
//! deliberately synchronous: it knows nothing about gRPC, blobs, or FUSE, and its
//! caller reaches it from async code through `spawn_blocking`, the same way
//! `gfs-server` reaches its catalog.
//!
//! # The base is a parameter, not a dependency
//!
//! Every mutation that needs to know what the pinned commit holds at a path is
//! *told*, through [`BaseFacts`]. That is what keeps the crate synchronous while
//! still letting it own the whole state machine: the FUSE layer has already
//! resolved the path (it had to, to answer `lookup`), so passing the answer down
//! costs nothing and buys a library that a property test can drive against an
//! in-memory base tree.
//!
//! The one thing the overlay does *not* validate is whether an ancestor exists in
//! the base. The kernel resolves a parent inode before it ever issues `create`,
//! and re-deriving that would require the network the crate is arranged to avoid.
//! Ancestors the overlay itself knows about — whiteouts, non-directories, opaque
//! directories — are checked here.
//!
//! # Memory is the index; SQLite is the truth
//!
//! Every row is held in memory and mirrored to `overlay.sqlite`. Reads never
//! touch the database. A mutation writes the transaction, commits it, and only
//! then updates memory, so a crash mid-transaction leaves neither. The entry
//! count is bounded by what one job edits rather than by the size of the
//! repository, which is what makes holding all of it affordable — a monorepo has
//! millions of paths and a job changes thousands.
//!
//! The one exception is a `write`. Its bytes are already in the content file,
//! so the row's size and mtime move in memory only and the content id is
//! marked dirty; the row is committed once, when the descriptor is released
//! ([`Overlay::settle_content`]), lazily ([`Overlay::settle`]) on a mount
//! whose kernel sends no `release`, or on `sync`. A daemon that dies with a dirty
//! row leaves a journal row behind the file, and the next open reads the
//! file's size and mtime back into the row — the file is the truth for the
//! two fields it holds.
//!
//! # Ordering
//!
//! Content is published before the journal row that names it, and released after
//! the journal row that named it is gone. See [`store`] for the sequence and the
//! invariant it maintains.

pub mod diff;
pub mod error;
pub mod export;
pub mod fault;
pub mod hash;
pub mod journal;
pub mod merge;
pub mod model;
pub mod state;
pub mod status;
pub mod store;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use gfs_types::{BytePath, ObjectId, Timestamp};

pub use error::{Condition, OverlayError, Result};

pub use export::{ExportReport, Exporter};
pub use journal::{Binding, Change, Journal, OVERLAY_FORMAT_VERSION};
pub use merge::{BaseChild, Resolution};
pub use state::{
  ancestors_of, is_within, parent_of, BaseFacts, Content, OverlayEntry, OverlayKind,
};
pub use status::{ChangeKind, Status};
pub use store::{ContentStore, SweepReport};

/// Validate a path for a syscall caller, splitting "too long" from "malformed".
///
/// [`BytePath::validate`] answers in the *service* vocabulary, where both are
/// `InvalidArgument`. A syscall caller needs `ENAMETOOLONG` for one and `EINVAL`
/// for the other, so the length question is asked first and separately.
///
/// Every overlay entry point that takes a caller-supplied path goes through
/// here. Calling `validate` directly is what produced the bug this replaces: a
/// 4 097-byte path reached `open` as `EIO`.
pub fn path_condition(path: &BytePath) -> Result<()> {
  if path.exceeds_length_limits() {
    return Err(OverlayError::name_too_long(format!(
      "path is longer than this filesystem can represent: {}",
      path.escaped()
    )));
  }
  path.validate()?;
  Ok(())
}

/// Where overlay inode numbers start.
///
/// Base inodes are handed out from 2 upward by the client's inode table, and a
/// mount that walks a monorepo will use millions of them. Overlay numbers come
/// from `2^48` so the two ranges cannot meet, which means a created file's inode
/// number is stable without the two allocators having to coordinate.
///
/// A **copied-up** path keeps the number it already had. An editor that stats a
/// file, writes it, and stats it again must see one identity; changing the number
/// under it is how "the file was replaced" gets reported for an ordinary write.
pub const OVERLAY_INO_BASE: u64 = 1 << 48;

#[derive(Clone, Debug)]
pub struct OverlayConfig {
  /// The per-job overlay quota, in bytes of local content.
  pub quota_bytes: u64,
  /// The most journal rows one `rename` of a base directory may materialize.
  ///
  /// A directory rename is metadata-only — the moved entries still point at base
  /// blobs — but it is proportional to the subtree, and renaming the root of a
  /// monorepo would write millions of rows before the caller could interrupt it.
  pub max_rename_entries: usize,
}

impl Default for OverlayConfig {
  fn default() -> Self {
    OverlayConfig {
      quota_bytes: 4 << 30,
      max_rename_entries: 1_000_000,
    }
  }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OverlayStats {
  /// Rows in the journal, whiteouts included.
  pub entries: u64,
  /// Rows that hide a base path.
  pub whiteouts: u64,
  /// Bytes of local content.
  pub local_bytes: u64,
  pub quota_bytes: u64,
}

/// Bytes for a copy-up, or the absence of them.
pub enum Source<'a> {
  /// `O_TRUNC` and `create`: nothing to copy, so nothing is fetched.
  Empty,
  /// The base blob, streamed rather than buffered.
  Reader(&'a mut dyn std::io::Read),
}

impl std::fmt::Debug for Source<'_> {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Source::Empty => f.write_str("Empty"),
      Source::Reader(_) => f.write_str("Reader(..)"),
    }
  }
}

/// A base directory's descendants, supplied by the caller for a directory rename.
#[derive(Clone, Debug)]
pub struct BaseDescendant {
  /// Relative to the directory being renamed.
  pub relative: BytePath,
  pub facts: BaseFacts,
  pub symlink_target: Option<Vec<u8>>,
}

/// The directory a name is created in or removed from, as the caller resolved it.
///
/// POSIX advances a directory's mtime and ctime when an entry appears in it or
/// leaves, and pjdfstest's `rmdir/00` and `symlink/00` check exactly that. The
/// overlay records the bump in the same transaction as the child's row, which
/// needs two things only the caller knows about a base-only directory: its
/// inode number (the caller owns the live inode table, and adopting the
/// directory under a fresh number would change its identity under anything
/// holding it open) and what the pinned commit has there. `base` is also what
/// the existence check for the parent consults, as before.
///
/// The root is described by an empty parent path and needs neither field: its
/// times live in the journal's meta table ([`Overlay::touch_root`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Parent {
  pub ino: u64,
  pub base: Option<BaseFacts>,
}

impl Parent {
  pub fn new(ino: u64, base: Option<BaseFacts>) -> Self {
    Parent { ino, base }
  }
}

/// The rows a re-pin keeps ([`Overlay::rebind`]), planned against the
/// overlay at `sequence`, and the directories it creates for them: a kept
/// path's directories the new commit does not have, with the inode number
/// each is to have.
#[derive(Clone, Debug, Default)]
pub struct Carry {
  pub rows: Vec<Carried>,
  pub directories: Vec<(BytePath, u64)>,
  pub sequence: u64,
}

/// One kept row: its path, what the new commit has there, whether the new
/// commit's children show through it (a directory), and whether Git must be
/// told about it. `rehome` is set when the row's bytes are the new commit's
/// blob at its own path (an edit since committed): the row becomes a
/// reference to it and its copy is freed, unless a writer still holds it.
#[derive(Clone, Debug)]
pub struct Carried {
  pub path: BytePath,
  pub base: Option<BaseFacts>,
  pub opaque: bool,
  pub report: bool,
  pub rehome: Option<ObjectId>,
}

/// What a mutation does to its parent directory's timestamps, decided while the
/// transaction is being assembled.
enum ParentTouch {
  /// The root, whose times are two meta rows.
  Root,
  /// A directory row to write: the existing one with new times, or an adopted
  /// base directory.
  Row(Box<OverlayEntry>),
  /// Nothing to record: the parent is unknown to the overlay and the caller
  /// could not say what the base has there.
  Nothing,
}

/// Drop a content id's owner only if it is still the path being removed.
///
/// A rename is one transaction of `Put(new)` then `Delete(old)`, and both mention
/// the same content id. Removing the index entry unconditionally on the delete
/// would erase the mapping the put had just established, and every subsequent
/// write through the still-open descriptor would land in a content file no row
/// could be found for -- so the size would stop advancing and a read through a
/// fresh descriptor would stop short.
/// The rows strictly under `dir`, in path order: a range of the sorted map,
/// since every path below `dir` starts with `dir/` and `0` is the byte after
/// `/`. A scan of every row here made each `rmdir` cost the size of the
/// overlay -- 44% of the daemon's CPU through a stock 161k-file checkout.
fn rows_under<'a>(
  entries: &'a BTreeMap<Vec<u8>, OverlayEntry>,
  dir: &BytePath,
) -> Box<dyn Iterator<Item = &'a OverlayEntry> + 'a> {
  if dir.is_empty() {
    return Box::new(entries.values());
  }
  let mut start = dir.as_bytes().to_vec();
  start.push(b'/');
  let mut end = dir.as_bytes().to_vec();
  end.push(b'/' + 1);
  Box::new(entries.range(start..end).map(|(_, entry)| entry))
}

fn release_content(index: &mut HashMap<u64, Vec<u8>>, id: u64, path: &[u8]) {
  if index.get(&id).is_some_and(|owner| owner == path) {
    index.remove(&id);
  }
}

struct Inner {
  journal: Journal,
  entries: BTreeMap<Vec<u8>, OverlayEntry>,
  children: HashMap<Vec<u8>, BTreeSet<Vec<u8>>>,
  /// Content id to the path that owns it.
  ///
  /// A write arrives with a descriptor, not a path — that is what makes an open
  /// file survive a rename, and what makes an unlinked one still writable — so
  /// the journal has to be reachable from the content id alone.
  by_content: HashMap<u64, Vec<u8>>,
  next_ino: u64,
  next_content_id: u64,
  local_bytes: u64,
  /// The overlay logical clock: the last timestamp issued.
  clock: Timestamp,
  /// Content ids no row names any more whose files were kept rather than
  /// removed, for the caller to remove once nothing can read them (see
  /// [`Overlay::defer_releases`]).
  released: Vec<u64>,
  /// Paths whose row is gone and which [`Status`] can therefore never mention.
  /// See [`Overlay::vanished`].
  vanished: HashSet<Vec<u8>>,
  /// Set once [`journal::VANISHED_LIMIT`] is passed: the names are no longer
  /// being kept, so the only honest answer left is "rescan everything".
  vanished_overflow: bool,
  /// The mount root's times, once something has changed in it.
  root_times: Option<(Timestamp, Timestamp)>,
  /// Content ids whose in-memory row is ahead of the journal: written to since
  /// the row was last committed. See [`Overlay::settle_content`].
  dirty: HashSet<u64>,
  /// Content ids published since the last [`Overlay::sync`], not yet fsynced.
  unsynced: HashSet<u64>,
  /// Content ids someone is writing, with how many writers: every writable
  /// descriptor, and a truncate or allocate in flight. A content file with a
  /// writer is never replaced by a blob reference ([`Overlay::reference_base`]),
  /// because the writer would go on writing into a file nothing names.
  writers: HashMap<u64, usize>,
  /// Committed transactions since this process opened the overlay. The
  /// fsmonitor token carries it so the token advances when the filesystem
  /// changes, which is what the v2 protocol asks of it. Initialized to 0 at
  /// open, incremented with each mutation (commit or note_written).
  sequence: u64,
  /// An identifier for this opened overlay instance, persisted in the journal's
  /// meta table and incremented on each Overlay::open. Used in the fsmonitor
  /// token to distinguish a restart: if the instance differs from what the
  /// caller's token carries, the caller is from a previous process instance
  /// and gets a full answer.
  instance_id: u64,
  /// In-memory sequence stamps for every path touched in this instance.
  /// Maps path -> the sequence at which it was last mutated (via commit or
  /// note_written). The fsmonitor hook uses these stamps to return only paths
  /// changed since the caller's sequence. Stamps are cleared on rebind/reset.
  stamps: HashMap<Vec<u8>, u64>,
}

pub struct Overlay {
  inner: gfs_types::latency::TimedMutex<Inner>,
  /// Whether released content files are handed to the caller
  /// ([`Overlay::take_released`]) instead of removed. See
  /// [`Overlay::defer_releases`].
  defer: std::sync::atomic::AtomicBool,
  /// Set when `released` is non-empty, so the caller's check after every
  /// mutation costs a load, not the lock.
  has_released: std::sync::atomic::AtomicBool,
  store: ContentStore,
  config: OverlayConfig,
  snapshot_time: Timestamp,
  state_dir: PathBuf,
  recovery: SweepReport,
}

impl std::fmt::Debug for Overlay {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Overlay")
      .field("state_dir", &self.state_dir)
      .field("snapshot_time", &self.snapshot_time)
      .finish_non_exhaustive()
  }
}

impl Overlay {
  /// Open or create the overlay for one mount, recovering whatever a previous
  /// process left behind.
  pub fn open(
    state_dir: &Path,
    binding: &Binding,
    snapshot_time: Timestamp,
    config: OverlayConfig,
  ) -> Result<Self> {
    Overlay::open_with_store_root(state_dir, state_dir, binding, snapshot_time, config)
  }

  /// Open the overlay with the journal at `state_dir` and content I/O rooted
  /// at `store_root` — two names for the same directory.
  ///
  /// The split exists for ADR 0011's shadowed layout. The journal must open
  /// at the on-disk path while it still resolves to the real directory
  /// (SQLite resolves symlinks, so a handle-relative path would not help) and
  /// keeps its connection for the mount's life. The content store opens files
  /// *per operation*, so after the workspace is mounted over, its root must
  /// be the retained-handle path — an on-disk path would resolve through the
  /// mount, and the daemon would be serving its own content I/O; the fsync
  /// half of a copy-up then deadlocks against the overlay lock the copy-up
  /// holds.
  pub fn open_with_store_root(
    state_dir: &Path,
    store_root: &Path,
    binding: &Binding,
    snapshot_time: Timestamp,
    config: OverlayConfig,
  ) -> Result<Self> {
    std::fs::create_dir_all(state_dir)
      .map_err(|e| OverlayError::io(format!("creating the overlay directory: {e}")))?;
    let journal = Journal::open(&state_dir.join(journal::OVERLAY_DB_FILE), binding)?;
    let store = ContentStore::open(store_root)?;

    let mut journal = journal;
    let mut loaded = journal.load()?;
    let referenced: HashSet<u64> = loaded.iter().filter_map(|e| e.content.local_id()).collect();
    let recovery = store.sweep(&referenced)?;

    let next_ino = journal.next_ino()?.max(OVERLAY_INO_BASE);
    let next_content_id = journal.next_content_id()?.max(1);
    let instance_id = journal.next_instance_id()?;
    let (vanished, vanished_overflow) = journal.vanished()?;
    let root_times = journal.root_times()?;

    // The clock never runs backwards across a restart. Seeded from the highest
    // time any surviving entry carries, so a mutation after recovery is still
    // newer than every mutation before it even if the host clock moved back.
    let mut clock = snapshot_time;
    for entry in &loaded {
      clock = clock.max(entry.mtime).max(entry.ctime);
    }
    if let Some((mtime, ctime)) = root_times {
      clock = clock.max(mtime).max(ctime);
    }

    // The content file is the truth for a local row's size and mtime: a write
    // moves them in memory and the row catches up at release, so a process
    // that died between the two left the row behind. Read them back here, in
    // one transaction, before anything is served from the rows.
    let mut local_bytes = 0u64;
    let mut corrections = Vec::new();
    for entry in &mut loaded {
      let Some(id) = entry.content.local_id() else {
        continue;
      };
      let Ok(meta) = std::fs::metadata(store.path_of(id)) else {
        // Reported by the sweep as missing content; nothing to correct from.
        continue;
      };
      local_bytes += meta.len();
      let file_mtime = meta
        .modified()
        .map(Timestamp::from_system_time)
        .map(|t| gfs_types::time::clamp_requested_overlay_time(t, snapshot_time))
        .unwrap_or(entry.mtime);
      if meta.len() != entry.size || file_mtime > entry.mtime {
        clock = gfs_types::time::overlay_time(Timestamp::now(), snapshot_time, Some(clock));
        entry.size = meta.len();
        // The file was written after the row was committed, so the row's
        // mtime must move past what it recorded. The file's own mtime when it
        // says so; otherwise the clock just advanced past every row -- a
        // write landing within the filesystem's coarse timestamp granularity
        // of the create leaves the file's mtime *behind* the row's.
        entry.mtime = if file_mtime > entry.mtime {
          file_mtime
        } else {
          clock
        };
        entry.ctime = clock;
        corrections.push(Change::Put(entry.clone()));
      }
    }
    if !corrections.is_empty() {
      // Recovery corrections are the first mutations in this instance.
      journal.apply(
        &corrections,
        &crate::journal::VanishedDelta::default(),
        vanished_overflow,
        next_ino,
        next_content_id,
        None,
      )?;
    }

    let mut entries = BTreeMap::new();
    let mut children: HashMap<Vec<u8>, BTreeSet<Vec<u8>>> = HashMap::new();
    let mut by_content: HashMap<u64, Vec<u8>> = HashMap::new();
    for entry in loaded {
      children
        .entry(entry.parent().into_bytes())
        .or_default()
        .insert(entry.name());
      if let Some(id) = entry.content.local_id() {
        by_content.insert(id, entry.path.as_bytes().to_vec());
      }
      entries.insert(entry.path.as_bytes().to_vec(), entry);
    }

    Ok(Overlay {
      inner: gfs_types::latency::TimedMutex::new(Inner {
        journal,
        entries,
        children,
        by_content,
        next_ino,
        next_content_id,
        local_bytes,
        clock,
        vanished: vanished.into_iter().collect(),
        vanished_overflow,
        root_times,
        sequence: 0,
        instance_id,
        dirty: HashSet::new(),
        unsynced: HashSet::new(),
        writers: HashMap::new(),
        stamps: HashMap::new(),
        released: Vec::new(),
      }),
      defer: std::sync::atomic::AtomicBool::new(false),
      has_released: std::sync::atomic::AtomicBool::new(false),
      store,
      config,
      snapshot_time,
      state_dir: state_dir.to_path_buf(),
      recovery,
    })
  }

  /// What the open sweep found. Empty when the previous process shut down
  /// cleanly, which is the only time it is empty.
  pub fn recovery(&self) -> &SweepReport {
    &self.recovery
  }

  pub fn config(&self) -> &OverlayConfig {
    &self.config
  }

  pub fn state_dir(&self) -> &Path {
    &self.state_dir
  }

  pub fn content_store(&self) -> &ContentStore {
    &self.store
  }

  pub fn snapshot_time(&self) -> Timestamp {
    self.snapshot_time
  }

  /// The instance ID for this opened overlay.
  ///
  /// Persisted in the journal's meta table and incremented on each open.
  /// Used in the fsmonitor token to detect restarts: a different instance_id
  /// means the caller is from a previous process instance.
  pub fn instance_id(&self) -> u64 {
    self.lock().instance_id
  }

  fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
    // Poisoning is recovered from rather than propagated, for the reason the
    // catalog gives: a panic in one request must not turn into a workspace that
    // refuses every subsequent write. SQLite rolls back any open transaction
    // when the guard drops, so the durable state is consistent either way.
    self.inner.lock().unwrap_or_else(|e| e.into_inner())
  }

  /// Every wait for the overlay's lock: held across content I/O by a copy-up,
  /// it is what `status` and the fsmonitor answer queue behind.
  pub fn lock_waits(&self) -> &gfs_types::latency::Latency {
    self.inner.waits()
  }

  pub fn is_empty(&self) -> bool {
    self.lock().entries.is_empty()
  }

  pub fn stats(&self) -> OverlayStats {
    let inner = self.lock();
    OverlayStats {
      entries: inner.entries.len() as u64,
      whiteouts: inner.entries.values().filter(|e| !e.present).count() as u64,
      local_bytes: inner.local_bytes,
      quota_bytes: self.config.quota_bytes,
    }
  }

  /// Force every acknowledged mutation onto stable storage.
  ///
  /// What `fsync(2)` against the mount reaches, in the order the store's
  /// invariant needs: rows that are only in memory are committed, the content
  /// files published since the last sync are fsynced along with their shard
  /// directories, and then the journal is checkpointed. Content before
  /// journal, so a power loss between the two cannot leave a row naming bytes
  /// that never reached the device.
  pub fn sync(&self) -> Result<()> {
    let mut inner = self.lock();
    self.settle_all(&mut inner)?;
    let unsynced: Vec<u64> = inner.unsynced.drain().collect();
    if let Err(e) = self.store.sync_published(unsynced.iter().copied()) {
      inner.unsynced.extend(unsynced);
      return Err(e);
    }
    inner.journal.sync()
  }

  /// Commit every row a `write` moved ahead of the journal, without telling
  /// fsmonitor: the writes already stamped their paths, and committing what
  /// memory already holds changes nothing a reader can observe. Returns the
  /// rows committed.
  ///
  /// The lazy settle a mount without `release` relies on (zero-message open):
  /// called by the journal's consumers, at `forget`, and from a periodic
  /// sweep, so the journal is never more than one sweep behind the content
  /// files -- and recovery reads a row that is behind back off its file.
  pub fn settle(&self) -> Result<Vec<OverlayEntry>> {
    let mut inner = self.lock();
    if inner.dirty.is_empty() {
      return Ok(Vec::new());
    }
    let settled: Vec<OverlayEntry> = inner
      .dirty
      .iter()
      .filter_map(|id| inner.by_content.get(id))
      .filter_map(|path| inner.entries.get(path.as_slice()))
      .cloned()
      .collect();
    inner.dirty.clear();
    if settled.is_empty() {
      return Ok(settled);
    }
    let changes = settled.iter().cloned().map(Change::Put).collect();
    self.commit_with(&mut inner, changes, Vec::new(), None, false)?;
    Ok(settled)
  }

  /// [`Overlay::settle`] for one content id. `None` when nothing was dirty or
  /// no row names the content any more.
  pub fn settle_one(&self, content_id: u64) -> Result<Option<OverlayEntry>> {
    let mut inner = self.lock();
    if !inner.dirty.remove(&content_id) {
      return Ok(None);
    }
    let Some(entry) = inner
      .by_content
      .get(&content_id)
      .and_then(|path| inner.entries.get(path.as_slice()))
      .cloned()
    else {
      return Ok(None);
    };
    self.commit_with(
      &mut inner,
      vec![Change::Put(entry.clone())],
      Vec::new(),
      None,
      false,
    )?;
    Ok(Some(entry))
  }

  /// Keep the content files no row names any more instead of removing them,
  /// and hand their ids to [`Overlay::take_released`].
  ///
  /// For a mount whose kernel reads a file by inode with no descriptor of
  /// the daemon's own behind it (zero-message open): an unlinked or
  /// replaced file the kernel still holds must stay readable, and only the
  /// caller knows when the kernel has let go (`forget`). The journal
  /// invariant is unchanged -- a file is released after the row naming it is
  /// gone -- only the removal moves to the caller.
  pub fn defer_releases(&self, defer: bool) {
    self
      .defer
      .store(defer, std::sync::atomic::Ordering::Relaxed);
  }

  /// The content ids released since the last call, under
  /// [`Overlay::defer_releases`]. Cheap when there are none.
  pub fn take_released(&self) -> Vec<u64> {
    if !self
      .has_released
      .swap(false, std::sync::atomic::Ordering::AcqRel)
    {
      return Vec::new();
    }
    std::mem::take(&mut self.lock().released)
  }

  /// Remove a content file, or hand it to the caller under
  /// [`Overlay::defer_releases`]. The row naming it is already gone.
  fn release_file(&self, inner: &mut Inner, id: u64) {
    inner.unsynced.remove(&id);
    if self.defer.load(std::sync::atomic::Ordering::Relaxed) {
      inner.released.push(id);
      self
        .has_released
        .store(true, std::sync::atomic::Ordering::Release);
    } else {
      let _ = self.store.remove(id);
    }
  }

  /// Point this overlay at a new base commit, discarding every edit except
  /// what `carry` keeps.
  ///
  /// The repin path (ADR 0011): the overlay lives at one place for the life
  /// of the mount, its SQLite connection opened before the workspace was
  /// mounted over — reopening it by path afterwards would resolve through the
  /// mount itself, which is how a daemon ends up serving its own journal.
  /// The journal clears atomically; content files are swept afterwards, and a
  /// crash between the two leaves only orphans the next open's sweep removes.
  /// Descriptors still open on discarded content keep reading — they hold the
  /// file, not the name — which is the same property `Pin::release` relied on
  /// when a superseded overlay was a directory to delete.
  ///
  /// A carried row keeps everything but its base facts and opacity, which
  /// the plan decides against the new commit; its content file, writers, and
  /// inode number stay. Carried rows marked `report`, and the directories
  /// made for them, are stamped at sequence 1, so the fsmonitor token the
  /// re-seeded index starts from (`:0`) names them: that index describes the
  /// new commit, and Git must `lstat` what differs from it. Refused when the
  /// overlay moved since the carry was planned.
  pub fn rebind(&self, binding: &Binding, carry: Option<&Carry>) -> Result<()> {
    let mut inner = self.lock();
    let mut kept = Vec::new();
    let mut report = Vec::new();
    if let Some(carry) = carry {
      if inner.sequence != carry.sequence {
        return Err(OverlayError::invalid(
          "the workspace changed while the switch was being planned; try again",
        ));
      }
      for row in &carry.rows {
        let Some(entry) = inner.entries.get(row.path.as_bytes()) else {
          return Err(OverlayError::invalid(
            "the workspace changed while the switch was being planned; try again",
          ));
        };
        let mut kept_entry = OverlayEntry {
          base: row.base.clone(),
          opaque: row.opaque,
          ..entry.clone()
        };
        if let Some(oid) = &row.rehome {
          let written = entry
            .content
            .local_id()
            .is_some_and(|id| inner.writers.get(&id).is_some_and(|n| *n > 0));
          if !written {
            kept_entry.content = Content::Base(oid.clone());
            kept_entry.renamed_from = None;
          }
        }
        kept.push(kept_entry);
        if row.report {
          report.push(row.path.as_bytes().to_vec());
        }
      }
      for (path, ino) in &carry.directories {
        let ino = Self::adopt_ino(&mut inner, *ino);
        let now = self.next_time(&mut inner);
        kept.push(OverlayEntry {
          path: path.clone(),
          present: true,
          kind: OverlayKind::Directory,
          // As `mkdir` makes one: there is no base listing to merge.
          opaque: true,
          ino,
          content: Content::None,
          symlink_target: None,
          size: 0,
          mtime: now,
          ctime: now,
          renamed_from: None,
          base: None,
        });
        report.push(path.as_bytes().to_vec());
      }
    }
    let root_times = if kept.is_empty() { None } else { inner.root_times };
    inner.journal.rebind(binding, &kept, root_times)?;
    let previous: Vec<u64> = inner.by_content.keys().copied().collect();
    inner.entries.clear();
    inner.children.clear();
    inner.by_content.clear();
    inner.local_bytes = 0;
    for entry in kept {
      inner
        .children
        .entry(entry.parent().into_bytes())
        .or_default()
        .insert(entry.name());
      if let Some(id) = entry.content.local_id() {
        inner.local_bytes = inner.local_bytes.saturating_add(entry.size);
        inner.by_content.insert(id, entry.path.as_bytes().to_vec());
      }
      inner.entries.insert(entry.path.as_bytes().to_vec(), entry);
    }
    let live: HashSet<u64> = inner.by_content.keys().copied().collect();
    inner.vanished.clear();
    inner.vanished_overflow = false;
    inner.root_times = root_times;
    inner.stamps.clear();
    inner.sequence = u64::from(!report.is_empty());
    for path in report {
      inner.stamps.insert(path, 1);
    }
    // The journal now holds exactly the rows memory holds.
    inner.dirty.clear();
    inner.writers.retain(|id, _| live.contains(id));
    inner.unsynced.retain(|id| live.contains(id));
    // The copies no row keeps, removed off the lock and off the caller: after
    // a stock checkout that is 82k files, 2.2 GB, and seconds of `unlink`
    // during which no other mutation could run. Content ids are never
    // reused, so deleting exactly these later cannot touch a newer copy; a
    // crash first leaves orphans, which the next open's sweep removes.
    if self.defer.load(std::sync::atomic::Ordering::Relaxed) {
      inner
        .released
        .extend(previous.into_iter().filter(|id| !live.contains(id)));
      if !inner.released.is_empty() {
        self
          .has_released
          .store(true, std::sync::atomic::Ordering::Release);
      }
      return Ok(());
    }
    let released: Vec<PathBuf> = previous
      .into_iter()
      .filter(|id| !live.contains(id))
      .map(|id| self.store.path_of(id))
      .collect();
    if !released.is_empty() {
      let _ = std::thread::Builder::new()
        .name("gfs-overlay-release".to_owned())
        .spawn(move || {
          for path in released {
            let _ = std::fs::remove_file(path);
          }
        });
    }
    Ok(())
  }

  /// Paths whose journal row is gone, and whether that record overflowed.
  ///
  /// The reason this exists: a file created and then deleted leaves *nothing*
  /// behind — [`Overlay::remove`] drops the row outright when the base has
  /// nothing at the path to whiteout — so [`Status`] cannot report it, and the
  /// fsmonitor hook's answer is derived from `Status`. Git, once fsmonitor is
  /// configured, stops `lstat`ing directories for its untracked cache and stops
  /// `lstat`ing index entries it was not told about, so a deletion nobody names
  /// is a deletion Git never sees: `git status` keeps printing `?? f.txt` for a
  /// file that is gone, and a staged-then-deleted path reports as present.
  ///
  /// So the names are kept until the generation ends. The boolean is the cap
  /// having been hit ([`journal::VANISHED_LIMIT`]), which the caller must turn
  /// into a full-rescan answer.
  pub fn vanished(&self) -> (Vec<BytePath>, bool) {
    let inner = self.lock();
    (
      inner
        .vanished
        .iter()
        .map(|p| BytePath::new(p.clone()))
        .collect(),
      inner.vanished_overflow,
    )
  }

  /// Every path a mutation touched after sequence `after` in this instance,
  /// and the sequence the answer is current to.
  ///
  /// Read under one lock, so a concurrent mutation lands either in the list or
  /// after the returned sequence -- never between them. `None` when `after` is
  /// ahead of this instance's sequence: the token was not issued here.
  pub fn changes_since(&self, after: u64) -> Option<(u64, Vec<BytePath>)> {
    let inner = self.lock();
    if after > inner.sequence {
      return None;
    }
    let paths = inner
      .stamps
      .iter()
      .filter(|(_, stamp)| **stamp > after)
      .map(|(path, _)| BytePath::new(path.clone()))
      .collect();
    Some((inner.sequence, paths))
  }

  /// The mount root's times, or `None` while the snapshot time still describes
  /// it. See [`Overlay::touch_root`].
  pub fn root_times(&self) -> Option<(Timestamp, Timestamp)> {
    self.lock().root_times
  }

  /// Record that the mount root's contents changed.
  ///
  /// [`Overlay::touch_directory`] cannot serve the root: it adopts the
  /// directory into the overlay as a row, and the empty path is what every
  /// ancestor walk in this crate stops at. So the root's two timestamps live in
  /// the journal's meta table instead, and the mount reads them back when it
  /// answers `getattr` for inode 1.
  ///
  /// Without this, a create or delete at the workspace root advanced nothing:
  /// the root reported the pinned commit's snapshot time forever, and Git's
  /// untracked cache — which keys a directory's extent on exactly that stat
  /// data — kept a deleted file listed as untracked.
  pub fn touch_root(&self, mtime: Option<Timestamp>) -> Result<(Timestamp, Timestamp)> {
    let mut inner = self.lock();
    let now = self.next_time(&mut inner);
    let mtime = mtime
      .map(|t| gfs_types::time::clamp_requested_overlay_time(t, self.snapshot_time))
      .unwrap_or(now);
    self.commit(&mut inner, Vec::new(), Vec::new(), Some((mtime, now)))?;
    Ok((mtime, now))
  }

  /// Committed transactions since this process opened the overlay.
  ///
  /// Carried in the fsmonitor token so it advances whenever the workspace
  /// changes. Deliberately not persisted: the token's *generation* is what
  /// decides a full rescan, and a restart that reissues a lower sequence within
  /// the same generation still gets the same cumulative answer.
  pub fn sequence(&self) -> u64 {
    self.lock().sequence
  }

  // -------------------------------------------------------------------------
  // Reading
  // -------------------------------------------------------------------------

  pub fn get(&self, path: &BytePath) -> Option<OverlayEntry> {
    self.lock().entries.get(path.as_bytes()).cloned()
  }

  /// Resolve one path against the overlay, saying what the caller should do.
  ///
  /// See [`merge::resolve`] for the rule; this is the stateful wrapper.
  pub fn resolve(&self, path: &BytePath) -> Resolution {
    let inner = self.lock();
    merge::resolve(&inner.entries, path)
  }

  /// Whether a directory's base children are hidden.
  pub fn masks_base(&self, dir: &BytePath) -> bool {
    let inner = self.lock();
    merge::masks_base(&inner.entries, dir)
  }

  /// The overlay's own children of a directory, in name order.
  pub fn children(&self, dir: &BytePath) -> Vec<OverlayEntry> {
    let inner = self.lock();
    inner
      .children
      .get(dir.as_bytes())
      .into_iter()
      .flatten()
      .filter_map(|name| {
        let path = dir.join(name);
        inner.entries.get(path.as_bytes()).cloned()
      })
      .collect()
  }

  /// Overlay children the base listing did not produce, so `readdir` appends
  /// them once it has paged the base to the end.
  ///
  /// Keyed on the names the caller actually saw rather than on whether the row
  /// records base facts. Those are not the same question after a rename — a row
  /// moved to a new path still remembers the base of the path it came from — and
  /// getting it wrong makes a moved file either invisible or listed twice.
  pub fn extra_children(&self, dir: &BytePath, base_names: &HashSet<Vec<u8>>) -> Vec<OverlayEntry> {
    self
      .children(dir)
      .into_iter()
      .filter(|entry| entry.present && !base_names.contains(&entry.name()))
      .collect()
  }

  /// Whether a directory is empty in the merged view.
  ///
  /// `base_children` is one listing of the base directory's names; the caller
  /// supplies it because only the caller can page the base.
  pub fn merged_dir_is_empty(&self, dir: &BytePath, base_children: &[Vec<u8>]) -> bool {
    let inner = self.lock();
    // Any present overlay child makes it non-empty, whether or not it shadows a
    // base name: a shadowing child is still a child.
    let has_overlay_child = inner
      .children
      .get(dir.as_bytes())
      .into_iter()
      .flatten()
      .any(|name| {
        let path = dir.join(name);
        inner
          .entries
          .get(path.as_bytes())
          .is_some_and(|entry| entry.present)
      });
    if has_overlay_child {
      return false;
    }
    if merge::masks_base(&inner.entries, dir) {
      return true;
    }
    base_children.iter().all(|name| {
      let path = dir.join(name);
      matches!(inner.entries.get(path.as_bytes()), Some(entry) if !entry.present)
    })
  }

  /// Every row, sorted by path. The input to status, diff, and export.
  pub fn entries(&self) -> Vec<OverlayEntry> {
    self.lock().entries.values().cloned().collect()
  }

  pub fn open_content(&self, entry: &OverlayEntry) -> Result<std::fs::File> {
    match entry.content.local_id() {
      Some(id) => self.store.open_read(id),
      None => Err(OverlayError::io(format!(
        "{} has no local content",
        entry.path.escaped()
      ))),
    }
  }

  // -------------------------------------------------------------------------
  // Mutating
  // -------------------------------------------------------------------------

  /// Commit a change set: journal first, memory second, released content last.
  ///
  /// `root_times`, when given, are the mount root's new timestamps and travel
  /// in the same transaction.
  fn commit(
    &self,
    inner: &mut Inner,
    changes: Vec<Change>,
    release: Vec<u64>,
    root_times: Option<(Timestamp, Timestamp)>,
  ) -> Result<()> {
    self.commit_with(inner, changes, release, root_times, true)
  }

  /// [`Overlay::commit`], optionally without telling fsmonitor. Only for a
  /// transaction nothing can observe -- the bytes, the stat data, and the name
  /// all stay what they were -- where a stamp would cost Git an `lstat`, an
  /// untracked-cache invalidation, and an index rewrite for nothing.
  fn commit_with(
    &self,
    inner: &mut Inner,
    changes: Vec<Change>,
    release: Vec<u64>,
    root_times: Option<(Timestamp, Timestamp)>,
    stamp: bool,
  ) -> Result<()> {
    // What this transaction does to the vanished set, decided before it is
    // applied so the journal writes both halves together.
    let delta = crate::journal::VanishedDelta::of(&changes);
    let overflow = inner.vanished_overflow
      || inner.vanished.len() + delta.gone.len() > crate::journal::VANISHED_LIMIT;
    // Increment the sequence first so the rows are stamped with the new sequence.
    if stamp {
      inner.sequence += 1;
    }
    let current_sequence = inner.sequence;
    inner.journal.apply(
      &changes,
      &delta,
      overflow,
      inner.next_ino,
      inner.next_content_id,
      root_times,
    )?;
    if let Some(times) = root_times {
      inner.root_times = Some(times);
    }
    if overflow {
      inner.vanished.clear();
      inner.vanished_overflow = true;
    } else {
      for path in &delta.returned {
        inner.vanished.remove(path);
      }
      for path in &delta.gone {
        inner.vanished.insert(path.clone());
      }
    }
    // Stamp gone paths regardless of overflow: changes_since() needs them in stamps
    // to report deletions on every fsmonitor call, not just before the first overflow.
    for path in &delta.gone {
      if stamp {
        inner.stamps.insert(path.clone(), current_sequence);
      }
    }
    for change in &changes {
      match change {
        Change::Put(entry) => {
          // Stamp this path as modified.
          if stamp {
            inner.stamps.insert(entry.path.as_bytes().to_vec(), current_sequence);
          }
          if let Some(previous) = inner.entries.get(entry.path.as_bytes()) {
            if let Some(id) = previous.content.local_id() {
              inner.local_bytes = inner.local_bytes.saturating_sub(previous.size);
              if Some(id) != entry.content.local_id() {
                release_content(&mut inner.by_content, id, entry.path.as_bytes());
              }
            }
          }
          if let Some(id) = entry.content.local_id() {
            inner.local_bytes = inner.local_bytes.saturating_add(entry.size);
            inner.by_content.insert(id, entry.path.as_bytes().to_vec());
            // The row the journal now holds is the one memory holds.
            inner.dirty.remove(&id);
          }
          inner
            .children
            .entry(entry.parent().into_bytes())
            .or_default()
            .insert(entry.name());
          inner
            .entries
            .insert(entry.path.as_bytes().to_vec(), entry.clone());
        }
        Change::Delete(path) => {
          // Stamp this path as modified.
          if stamp {
            inner.stamps.insert(path.as_bytes().to_vec(), current_sequence);
          }
          if let Some(previous) = inner.entries.remove(path.as_bytes()) {
            if let Some(id) = previous.content.local_id() {
              inner.local_bytes = inner.local_bytes.saturating_sub(previous.size);
              release_content(&mut inner.by_content, id, path.as_bytes());
              inner.dirty.remove(&id);
            }
            if let Some(set) = inner.children.get_mut(previous.parent().as_bytes()) {
              set.remove(&previous.name());
            }
          }
        }
      }
    }
    // After the commit, never before: a content file removed first and then a
    // failed transaction would leave a live row pointing at nothing, which is
    // the one direction the store's invariant does not allow.
    for id in release {
      self.release_file(inner, id);
    }
    Ok(())
  }

  /// The change a mutation under `path` makes to its parent's timestamps.
  ///
  /// Mirrors what adopting the directory and then setting its times did as two
  /// transactions: an overlay row gets new times; a base-only directory is
  /// adopted with the caller's inode number and the base facts, not opaque, so
  /// its base children keep showing through; the root is two meta rows.
  fn parent_touch(
    inner: &mut Inner,
    path: &BytePath,
    parent: &Parent,
    now: Timestamp,
  ) -> ParentTouch {
    let dir = parent_of(path);
    if dir.is_empty() {
      return ParentTouch::Root;
    }
    match merge::resolve(&inner.entries, &dir) {
      Resolution::Overlay(entry) if entry.present && entry.kind.is_dir() => {
        ParentTouch::Row(Box::new(OverlayEntry {
          mtime: now,
          ctime: now,
          ..*entry
        }))
      }
      Resolution::Overlay(_) | Resolution::Absent => ParentTouch::Nothing,
      Resolution::Base => {
        let Some(facts) = parent.base.as_ref() else {
          return ParentTouch::Nothing;
        };
        let Some(kind) = OverlayKind::from_entry_kind(facts.kind).filter(|k| k.is_dir()) else {
          return ParentTouch::Nothing;
        };
        ParentTouch::Row(Box::new(OverlayEntry {
          path: dir,
          present: true,
          kind,
          opaque: false,
          ino: Self::adopt_ino(inner, parent.ino),
          content: Content::None,
          symlink_target: None,
          size: facts.size,
          mtime: now,
          ctime: now,
          renamed_from: None,
          base: Some(facts.clone()),
        }))
      }
    }
  }

  /// Fold a parent touch into a transaction being assembled.
  fn push_touch(
    touch: ParentTouch,
    changes: &mut Vec<Change>,
    root_times: &mut Option<(Timestamp, Timestamp)>,
    now: Timestamp,
  ) {
    match touch {
      ParentTouch::Root => *root_times = Some((now, now)),
      ParentTouch::Row(entry) => changes.push(Change::Put(*entry)),
      ParentTouch::Nothing => {}
    }
  }

  /// Replace a row in memory only, keeping the byte accounting straight. The
  /// path and content id are unchanged, so the children and content indexes
  /// need nothing.
  fn replace_in_memory(inner: &mut Inner, updated: OverlayEntry) {
    let key = updated.path.as_bytes().to_vec();
    if let Some(previous) = inner.entries.get(&key) {
      if previous.content.local_id().is_some() {
        inner.local_bytes = inner.local_bytes.saturating_sub(previous.size);
      }
    }
    if updated.content.local_id().is_some() {
      inner.local_bytes = inner.local_bytes.saturating_add(updated.size);
    }
    inner.entries.insert(key, updated);
  }

  /// Record that a content file changed underneath its row: size and mtime
  /// move in memory, the id is marked dirty, and the sequence advances so the
  /// fsmonitor token changes. The in-memory sequence stamp is updated so
  /// `changes_since` reports this write even before settle. Nothing is journaled here.
  fn note_written(
    &self,
    inner: &mut Inner,
    entry: OverlayEntry,
    size: u64,
    mtime: Option<Timestamp>,
  ) {
    let now = self.next_time(inner);
    let updated = OverlayEntry {
      size,
      mtime: mtime.unwrap_or(now),
      ctime: now,
      ..entry
    };
    if let Some(id) = updated.content.local_id() {
      inner.dirty.insert(id);
    }
    inner.sequence += 1;
    let path_key = updated.path.as_bytes().to_vec();
    inner.stamps.insert(path_key, inner.sequence);
    Self::replace_in_memory(inner, updated);
  }

  /// Commit the in-memory row for a dirty content id. `None` when no row names
  /// the content any more (unlinked while open), `Some(row)` otherwise, whether
  /// or not anything needed committing.
  fn settle_locked(&self, inner: &mut Inner, content_id: u64) -> Result<Option<OverlayEntry>> {
    let Some(entry) = inner
      .by_content
      .get(&content_id)
      .and_then(|path| inner.entries.get(path.as_slice()))
      .cloned()
    else {
      inner.dirty.remove(&content_id);
      return Ok(None);
    };
    if inner.dirty.contains(&content_id) {
      self.commit(
        &mut *inner,
        vec![Change::Put(entry.clone())],
        Vec::new(),
        None,
      )?;
    }
    Ok(Some(entry))
  }

  /// Commit every dirty row in one transaction.
  fn settle_all(&self, inner: &mut Inner) -> Result<()> {
    if inner.dirty.is_empty() {
      return Ok(());
    }
    let changes: Vec<Change> = inner
      .dirty
      .iter()
      .filter_map(|id| inner.by_content.get(id))
      .filter_map(|path| inner.entries.get(path.as_slice()))
      .cloned()
      .map(Change::Put)
      .collect();
    inner.dirty.clear();
    if changes.is_empty() {
      return Ok(());
    }
    self.commit(inner, changes, Vec::new(), None)
  }

  fn next_time(&self, inner: &mut Inner) -> Timestamp {
    let t = gfs_types::time::overlay_time(Timestamp::now(), self.snapshot_time, Some(inner.clock));
    inner.clock = t;
    t
  }

  /// Allocate an inode number for a row the overlay creates on its own.
  ///
  /// Only a directory rename does that, for the base descendants it materializes.
  /// Everything else is told a number by the caller, because the caller owns the
  /// live inode table and the kernel's dentries are keyed on it.
  fn allocate_ino(inner: &mut Inner) -> u64 {
    let ino = inner.next_ino;
    inner.next_ino += 1;
    ino
  }

  /// Take the caller's number, or allocate one if it did not supply one.
  fn adopt_ino(inner: &mut Inner, ino: u64) -> u64 {
    if ino == 0 {
      return Self::allocate_ino(inner);
    }
    ino
  }

  fn allocate_content_id(inner: &mut Inner) -> u64 {
    let id = inner.next_content_id;
    inner.next_content_id += 1;
    id
  }

  fn check_quota(&self, inner: &Inner, added: u64) -> Result<()> {
    if inner.local_bytes.saturating_add(added) > self.config.quota_bytes {
      return Err(OverlayError::quota(format!(
        "the overlay quota of {} bytes is exhausted",
        self.config.quota_bytes
      )));
    }
    Ok(())
  }

  /// Refuse a path whose parent is not a usable directory.
  ///
  /// `parent_base` is what the pinned commit holds at the parent, which only the
  /// caller can know. Combined with [`merge::resolve`]'s own ancestor walk it is a
  /// complete check: if a deeper ancestor is broken, resolution of the parent
  /// already says so, and if the parent is base-only the caller has just told us
  /// what it is.
  fn check_parent(inner: &Inner, path: &BytePath, parent_base: Option<&BaseFacts>) -> Result<()> {
    let parent = parent_of(path);
    if parent.is_empty() {
      return Ok(());
    }
    match Self::existing(inner, &parent, parent_base) {
      None => Err(OverlayError::no_entry(format!(
        "{} does not exist",
        parent.escaped()
      ))),
      Some(kind) if !kind.is_dir_like() => Err(OverlayError::not_directory(format!(
        "{} is not a directory",
        parent.escaped()
      ))),
      Some(_) => Ok(()),
    }
  }

  /// What exists at a path in the merged view, given what the base has there.
  fn existing(
    inner: &Inner,
    path: &BytePath,
    base: Option<&BaseFacts>,
  ) -> Option<gfs_types::EntryKind> {
    match merge::resolve(&inner.entries, path) {
      Resolution::Overlay(entry) => Some(entry.kind.to_entry_kind()),
      Resolution::Absent => None,
      Resolution::Base => base.map(|b| b.kind),
    }
  }

  /// Create an empty regular file, returned with its content file open for
  /// reading and writing. The parent's timestamps move in the same transaction.
  pub fn create_file(
    &self,
    path: &BytePath,
    base: Option<BaseFacts>,
    parent: Parent,
    ino: u64,
    executable: bool,
  ) -> Result<(OverlayEntry, std::fs::File)> {
    path_condition(path)?;
    let mut inner = self.lock();
    Self::check_parent(&inner, path, parent.base.as_ref())?;
    if Self::existing(&inner, path, base.as_ref()).is_some() {
      return Err(OverlayError::exists(path.escaped()));
    }
    self.check_quota(&inner, 0)?;

    let ino = Self::adopt_ino(&mut inner, ino);
    let content_id = Self::allocate_content_id(&mut inner);
    let file = self.store.create_empty(content_id)?;
    inner.unsynced.insert(content_id);
    let now = self.next_time(&mut inner);
    let entry = OverlayEntry {
      path: path.clone(),
      present: true,
      kind: if executable {
        OverlayKind::Executable
      } else {
        OverlayKind::Regular
      },
      opaque: false,
      ino,
      content: Content::Local(content_id),
      symlink_target: None,
      size: 0,
      mtime: now,
      ctime: now,
      renamed_from: None,
      base,
    };
    let mut changes = vec![Change::Put(entry.clone())];
    let mut root_times = None;
    let touch = Self::parent_touch(&mut inner, path, &parent, now);
    Self::push_touch(touch, &mut changes, &mut root_times, now);
    self.commit(&mut inner, changes, Vec::new(), root_times)?;
    Ok((entry, file))
  }

  pub fn mkdir(
    &self,
    path: &BytePath,
    base: Option<BaseFacts>,
    parent: Parent,
    ino: u64,
  ) -> Result<OverlayEntry> {
    path_condition(path)?;
    let mut inner = self.lock();
    Self::check_parent(&inner, path, parent.base.as_ref())?;
    if Self::existing(&inner, path, base.as_ref()).is_some() {
      return Err(OverlayError::exists(path.escaped()));
    }
    let ino = Self::adopt_ino(&mut inner, ino);
    let now = self.next_time(&mut inner);
    let entry = OverlayEntry {
      path: path.clone(),
      present: true,
      kind: OverlayKind::Directory,
      // A created directory hides whatever the base has at the same path. See
      // the module docs on `state`: `rm -rf build && mkdir build` must not leave
      // the base's children showing through.
      opaque: true,
      ino,
      content: Content::None,
      symlink_target: None,
      size: 0,
      mtime: now,
      ctime: now,
      renamed_from: None,
      base,
    };
    let mut changes = vec![Change::Put(entry.clone())];
    let mut root_times = None;
    let touch = Self::parent_touch(&mut inner, path, &parent, now);
    Self::push_touch(touch, &mut changes, &mut root_times, now);
    self.commit(&mut inner, changes, Vec::new(), root_times)?;
    Ok(entry)
  }

  pub fn symlink(
    &self,
    path: &BytePath,
    target: &[u8],
    base: Option<BaseFacts>,
    parent: Parent,
    ino: u64,
  ) -> Result<OverlayEntry> {
    path_condition(path)?;
    if target.is_empty() || target.contains(&0) {
      return Err(OverlayError::invalid("a symlink target must be non-empty"));
    }
    let mut inner = self.lock();
    Self::check_parent(&inner, path, parent.base.as_ref())?;
    if Self::existing(&inner, path, base.as_ref()).is_some() {
      return Err(OverlayError::exists(path.escaped()));
    }
    let ino = Self::adopt_ino(&mut inner, ino);
    let now = self.next_time(&mut inner);
    let entry = OverlayEntry {
      path: path.clone(),
      present: true,
      kind: OverlayKind::Symlink,
      opaque: false,
      ino,
      // A symlink's target is its content, and it is small: kept in the row
      // rather than in a content file, so `readlink` never opens anything.
      content: Content::None,
      symlink_target: Some(target.to_vec()),
      size: target.len() as u64,
      mtime: now,
      ctime: now,
      renamed_from: None,
      base,
    };
    let mut changes = vec![Change::Put(entry.clone())];
    let mut root_times = None;
    let touch = Self::parent_touch(&mut inner, path, &parent, now);
    Self::push_touch(touch, &mut changes, &mut root_times, now);
    self.commit(&mut inner, changes, Vec::new(), root_times)?;
    Ok(entry)
  }

  /// Give a path local content: the copy-up.
  ///
  /// Idempotent for an entry that already has local content, so a racing second
  /// writer does not copy the blob twice or lose the first writer's bytes.
  ///
  /// `ino` is used only when the overlay has no row for the path yet, and it must
  /// be the number the caller already reported for the base entry — see
  /// [`OVERLAY_INO_BASE`] for why copy-up must not change identity.
  pub fn materialize(
    &self,
    path: &BytePath,
    base: Option<BaseFacts>,
    ino: u64,
    source: Source<'_>,
  ) -> Result<OverlayEntry> {
    path_condition(path)?;
    let mut inner = self.lock();
    // Resolved rather than looked up: a whiteout, or a path under one, is
    // *absent*, and treating it as "no row yet, use the base facts" would copy
    // up a file the workspace has already deleted.
    let existing = match merge::resolve(&inner.entries, path) {
      Resolution::Absent => return Err(OverlayError::no_entry(path.escaped())),
      Resolution::Overlay(entry) => Some(*entry),
      Resolution::Base => None,
    };

    let (kind, symlink_target, base_facts, ino, renamed_from) = match &existing {
      Some(entry) => {
        if entry.content.local_id().is_some() {
          return Ok(entry.clone());
        }
        if entry.kind.is_dir() {
          return Err(OverlayError::is_directory(path.escaped()));
        }
        if entry.kind == OverlayKind::Symlink {
          return Err(OverlayError::symlink_content(path));
        }
        (
          entry.kind,
          entry.symlink_target.clone(),
          entry.base.clone(),
          entry.ino,
          entry.renamed_from.clone(),
        )
      }
      _ => {
        let facts = base.clone().ok_or_else(|| {
          OverlayError::no_entry(format!("{} has no base entry to copy up", path.escaped()))
        })?;
        let kind = OverlayKind::from_entry_kind(facts.kind)
          .ok_or_else(|| OverlayError::not_permitted_kind(facts.kind))?;
        if kind.is_dir() {
          return Err(OverlayError::is_directory(path.escaped()));
        }
        if kind == OverlayKind::Symlink {
          return Err(OverlayError::symlink_content(path));
        }
        (kind, None, Some(facts), ino, None)
      }
    };

    let content_id = Self::allocate_content_id(&mut inner);
    let mut staged = self.store.stage(content_id)?;
    let size = match source {
      Source::Empty => 0,
      Source::Reader(reader) => {
        // The quota is checked before the copy and again with the real size:
        // the caller's declared size can be wrong, and an over-quota copy that
        // already wrote the bytes has already spent the disk.
        self.check_quota(&inner, base_facts.as_ref().map_or(0, |b| b.size))?;
        staged.copy_from(reader)?
      }
    };
    self.check_quota(&inner, size)?;
    self.store.publish(staged, content_id)?;
    inner.unsynced.insert(content_id);

    let now = self.next_time(&mut inner);
    let entry = OverlayEntry {
      path: path.clone(),
      present: true,
      kind,
      opaque: false,
      ino,
      content: Content::Local(content_id),
      symlink_target,
      size,
      mtime: now,
      ctime: now,
      renamed_from,
      base: base_facts,
    };
    let release = existing
      .as_ref()
      .and_then(|e| e.content.local_id())
      .into_iter()
      .collect();
    self.commit(&mut inner, vec![Change::Put(entry.clone())], release, None)?;
    Ok(entry)
  }

  /// Write into an already-materialized file, returning how many bytes landed.
  ///
  /// A short write is a real answer, not a failure: it is what a POSIX write
  /// against a filesystem approaching its limit returns, and it is what keeps a
  /// quota from endangering the edits already in the overlay.
  ///
  /// Nothing is journaled: the row moves in memory and is committed by
  /// [`Overlay::settle_content`] or [`Overlay::sync`].
  pub fn write_at(&self, path: &BytePath, offset: u64, data: &[u8]) -> Result<usize> {
    use std::os::unix::fs::FileExt;

    let mut inner = self.lock();
    let entry = inner
      .entries
      .get(path.as_bytes())
      .cloned()
      .filter(|e| e.present)
      .ok_or_else(|| OverlayError::no_entry(path.escaped()))?;
    let Some(id) = entry.content.local_id() else {
      return Err(OverlayError::io(format!(
        "{} has not been copied up",
        path.escaped()
      )));
    };

    // `local_bytes` already counts this file at its current size, so the only
    // thing the quota has to admit is the growth.
    let end = offset.saturating_add(data.len() as u64);
    let growth = end.saturating_sub(entry.size);
    let headroom = self.config.quota_bytes.saturating_sub(inner.local_bytes);
    let data = if growth > headroom {
      let allowed = (data.len() as u64).saturating_sub(growth - headroom) as usize;
      if allowed == 0 {
        return Err(OverlayError::quota(format!(
          "the overlay quota of {} bytes is exhausted",
          self.config.quota_bytes
        )));
      }
      &data[..allowed]
    } else {
      data
    };

    let file = self.store.open_write(id)?;
    let written = file
      .write_at(data, offset)
      .map_err(|e| OverlayError::io(format!("writing {}: {e}", path.escaped())))?;

    let size = entry.size.max(offset.saturating_add(written as u64));
    self.note_written(&mut inner, entry, size, None);
    Ok(written)
  }

  /// Write through an open descriptor rather than through a path.
  ///
  /// The descriptor is what POSIX says a write goes to, and it is why an open
  /// file keeps working after its name is renamed or removed. A row that no
  /// longer exists — the file was unlinked while open — still accepts the write:
  /// the bytes land in a content file the kernel keeps alive until the last
  /// descriptor closes, and there is simply no journal row left to update.
  pub fn write_content(
    &self,
    content_id: u64,
    file: &std::fs::File,
    offset: u64,
    data: &[u8],
  ) -> Result<usize> {
    use std::os::unix::fs::FileExt;

    let mut inner = self.lock();
    let entry = inner
      .by_content
      .get(&content_id)
      .and_then(|path| inner.entries.get(path.as_slice()))
      .cloned();

    // `local_bytes` already counts this file at its current size, so the only
    // thing the quota has to admit is the growth. An unlinked file is not
    // counted at all, so it is bounded by the quota's remaining headroom.
    let current = entry.as_ref().map_or(0, |e| e.size);
    let end = offset.saturating_add(data.len() as u64);
    let growth = end.saturating_sub(current);
    let headroom = self.config.quota_bytes.saturating_sub(inner.local_bytes);
    let data = if growth > headroom {
      let allowed = (data.len() as u64).saturating_sub(growth - headroom) as usize;
      if allowed == 0 {
        return Err(OverlayError::quota(format!(
          "the overlay quota of {} bytes is exhausted",
          self.config.quota_bytes
        )));
      }
      &data[..allowed]
    } else {
      data
    };

    let written = file
      .write_at(data, offset)
      .map_err(|e| OverlayError::io(format!("writing overlay content {content_id}: {e}")))?;

    if let Some(entry) = entry {
      let size = entry.size.max(offset.saturating_add(written as u64));
      self.note_written(&mut inner, entry, size, None);
    }
    Ok(written)
  }

  /// Record what a content file reached while the kernel wrote it directly
  /// (FUSE passthrough), and commit the row: the passthrough release.
  ///
  /// Not a quota check -- the bytes are already on disk -- but the accounting
  /// moves with the row, so the next write through the daemon sees them.
  /// `None` when no row names the content any more (unlinked while open).
  pub fn refresh_content(
    &self,
    content_id: u64,
    size: u64,
    mtime: Timestamp,
  ) -> Result<Option<OverlayEntry>> {
    let mut inner = self.lock();
    let Some(entry) = inner
      .by_content
      .get(&content_id)
      .and_then(|path| inner.entries.get(path.as_slice()))
      .cloned()
    else {
      return Ok(None);
    };
    if entry.size != size || entry.mtime != mtime {
      self.note_written(&mut inner, entry, size, Some(mtime));
    }
    self.settle_locked(&mut inner, content_id)
  }

  /// Register a writer on `path`'s content, if the row holds a local copy,
  /// and return the row. One lock for both, so a concurrent
  /// [`Overlay::reference_base`] either sees the writer or has already turned
  /// the row into a reference -- in which case this answers `None` and the
  /// caller copies up afresh. Every registration is paired with
  /// [`Overlay::writer_closed`].
  pub fn begin_write(&self, path: &BytePath) -> Option<OverlayEntry> {
    let mut inner = self.lock();
    let entry = inner
      .entries
      .get(path.as_bytes())
      .filter(|e| e.present)
      .cloned()?;
    let id = entry.content.local_id()?;
    *inner.writers.entry(id).or_default() += 1;
    Some(entry)
  }

  /// Register a writer on a content id just created for it. Nothing can
  /// reference a content id before its first writer closes, so no race.
  pub fn writer_opened(&self, content_id: u64) {
    *self.lock().writers.entry(content_id).or_default() += 1;
  }

  /// The writer registered by [`Overlay::begin_write`] or
  /// [`Overlay::writer_opened`] is done.
  pub fn writer_closed(&self, content_id: u64) {
    let mut inner = self.lock();
    if let Some(count) = inner.writers.get_mut(&content_id) {
      *count -= 1;
      if *count == 0 {
        inner.writers.remove(&content_id);
      }
    }
  }

  /// Replace a local copy whose bytes are the pinned commit's blob at the
  /// same path with a reference to that blob, keeping everything else about
  /// the row -- inode number, size, mode, and times, which Git recorded at
  /// checkout and which a build tool must never see move backwards.
  ///
  /// `hashed` is the row as it was when its content was hashed to `oid`. The
  /// swap happens only if nothing changed since: the row still names the
  /// content id, with the same size and times, is not dirty, and has no
  /// writer. The row then means exactly what a base row after `chmod` or a
  /// metadata-only change means (`Content::Base`), which every reader of the
  /// overlay already handles.
  ///
  /// Committed without a stamp and without advancing the sequence: nothing a
  /// reader can observe changes. Returns the new row; the caller republishes
  /// it and then releases the content file with [`Overlay::release_copy`], in
  /// that order, so that no reader holding the old row finds the file gone.
  pub fn reference_base(
    &self,
    content_id: u64,
    hashed: &OverlayEntry,
    oid: &ObjectId,
  ) -> Result<Option<OverlayEntry>> {
    let mut inner = self.lock();
    let Some(entry) = inner.entries.get(hashed.path.as_bytes()).cloned() else {
      return Ok(None);
    };
    let unchanged = entry.present
      && entry.content.local_id() == Some(content_id)
      && entry.size == hashed.size
      && entry.mtime == hashed.mtime
      && entry.ctime == hashed.ctime
      && entry.renamed_from.is_none()
      && entry.base.as_ref().is_some_and(|b| &b.oid == oid)
      && !inner.dirty.contains(&content_id)
      && !inner.writers.contains_key(&content_id);
    if !unchanged {
      return Ok(None);
    }
    let referenced = OverlayEntry {
      content: Content::Base(oid.clone()),
      ..entry
    };
    self.commit_with(
      &mut inner,
      vec![Change::Put(referenced.clone())],
      Vec::new(),
      None,
      false,
    )?;
    Ok(Some(referenced))
  }

  /// Remove a content file [`Overlay::reference_base`] stopped naming.
  pub fn release_copy(&self, content_id: u64) {
    let mut inner = self.lock();
    if inner.by_content.contains_key(&content_id) {
      return;
    }
    self.release_file(&mut inner, content_id);
  }

  /// Commit the row for content written through the daemon: the release of a
  /// descriptor the daemon served writes for. Cheap when nothing was written.
  /// `None` when no row names the content any more (unlinked while open).
  pub fn settle_content(&self, content_id: u64) -> Result<Option<OverlayEntry>> {
    let mut inner = self.lock();
    self.settle_locked(&mut inner, content_id)
  }

  /// Set a materialized file's length.
  pub fn truncate(&self, path: &BytePath, size: u64) -> Result<OverlayEntry> {
    let mut inner = self.lock();
    let entry = inner
      .entries
      .get(path.as_bytes())
      .cloned()
      .filter(|e| e.present)
      .ok_or_else(|| OverlayError::no_entry(path.escaped()))?;
    if entry.kind.is_dir() {
      return Err(OverlayError::is_directory(path.escaped()));
    }
    let Some(id) = entry.content.local_id() else {
      return Err(OverlayError::io(format!(
        "{} has not been copied up",
        path.escaped()
      )));
    };
    if size > entry.size {
      self.check_quota(&inner, size - entry.size)?;
    }
    self
      .store
      .open_write(id)?
      .set_len(size)
      .map_err(|e| OverlayError::io(format!("truncating {}: {e}", path.escaped())))?;
    let now = self.next_time(&mut inner);
    let updated = OverlayEntry {
      size,
      mtime: now,
      ctime: now,
      ..entry
    };
    self.commit(
      &mut inner,
      vec![Change::Put(updated.clone())],
      Vec::new(),
      None,
    )?;
    Ok(updated)
  }

  /// Record a metadata-only divergence: a mode change, or a timestamp.
  ///
  /// The resulting row keeps [`Content::Base`], so nothing is downloaded. This is
  /// the whole reason that variant exists.
  pub fn adopt(&self, path: &BytePath, base: Option<BaseFacts>, ino: u64) -> Result<OverlayEntry> {
    path_condition(path)?;
    // The root has no row and must not acquire one: the empty path terminates
    // every ancestor walk here, so a row at it would resolve as its own parent.
    // Its timestamps live in the journal's meta table instead
    // ([`Overlay::touch_root`]), and the two callers that could reach this with
    // an empty path — `setattr` and the parent-timestamp bump — route there.
    if path.is_empty() {
      return Err(OverlayError::invalid(
        "the mount root cannot be adopted into the overlay",
      ));
    }
    let mut inner = self.lock();
    // Resolved, not looked up: the path may be masked by a whiteout or an opaque
    // directory several levels above it, in which case there is nothing here to
    // adopt however much the base still holds at the same path.
    match merge::resolve(&inner.entries, path) {
      Resolution::Overlay(entry) => return Ok(*entry),
      Resolution::Absent => return Err(OverlayError::no_entry(path.escaped())),
      Resolution::Base => {}
    }
    let facts =
      base.ok_or_else(|| OverlayError::no_entry(format!("{} does not exist", path.escaped())))?;
    let kind = OverlayKind::from_entry_kind(facts.kind)
      .ok_or_else(|| OverlayError::not_permitted_kind(facts.kind))?;
    let now = self.next_time(&mut inner);
    let entry = OverlayEntry {
      path: path.clone(),
      present: true,
      kind,
      // Adopting an existing base directory must not hide its base children;
      // only a *created* directory is opaque.
      opaque: false,
      ino,
      content: if kind.is_dir() {
        Content::None
      } else {
        Content::Base(facts.oid.clone())
      },
      symlink_target: None,
      size: facts.size,
      mtime: now,
      ctime: now,
      renamed_from: None,
      base: Some(facts),
    };
    self.commit(
      &mut inner,
      vec![Change::Put(entry.clone())],
      Vec::new(),
      None,
    )?;
    Ok(entry)
  }

  /// Set the executable bit. Every other permission bit is out of scope: Git
  /// records exactly one, and pretending to store the rest would report a mode
  /// that no export could reproduce.
  pub fn set_executable(
    &self,
    path: &BytePath,
    base: Option<BaseFacts>,
    ino: u64,
    executable: bool,
  ) -> Result<OverlayEntry> {
    let entry = self.adopt(path, base, ino)?;
    if entry.kind.is_dir() || entry.kind == OverlayKind::Symlink {
      // A directory's mode is not exported and a symlink's is fixed at 0777.
      return Ok(entry);
    }
    let wanted = if executable {
      OverlayKind::Executable
    } else {
      OverlayKind::Regular
    };
    if entry.kind == wanted {
      return Ok(entry);
    }
    let mut inner = self.lock();
    let now = self.next_time(&mut inner);
    let updated = OverlayEntry {
      kind: wanted,
      ctime: now,
      ..entry
    };
    self.commit(
      &mut inner,
      vec![Change::Put(updated.clone())],
      Vec::new(),
      None,
    )?;
    Ok(updated)
  }

  /// Set an explicit modification time, clamped to the overlay floor.
  ///
  /// ADR 0006: an `mtime` below `snapshot_time + one_tick` is raised rather than
  /// honoured, and exact restoration of an older time is a documented MVP
  /// incompatibility. `ctime` still advances on the logical clock, because a
  /// metadata change happened whatever the caller asked for `mtime` to say.
  pub fn set_times(
    &self,
    path: &BytePath,
    base: Option<BaseFacts>,
    ino: u64,
    mtime: Option<Timestamp>,
  ) -> Result<OverlayEntry> {
    let entry = self.adopt(path, base, ino)?;
    let mut inner = self.lock();
    let now = self.next_time(&mut inner);
    let mtime = mtime
      .map(|t| gfs_types::time::clamp_requested_overlay_time(t, self.snapshot_time))
      .unwrap_or(now);
    let updated = OverlayEntry {
      mtime,
      ctime: now,
      ..entry
    };
    self.commit(
      &mut inner,
      vec![Change::Put(updated.clone())],
      Vec::new(),
      None,
    )?;
    Ok(updated)
  }

  /// Remove a path: a whiteout when the base has one there, a plain delete when
  /// it does not. The parent's timestamps move in the same transaction.
  ///
  /// `merged_is_empty` is only consulted for a directory, and only the caller can
  /// compute it, because only the caller can page the base listing.
  pub fn remove(
    &self,
    path: &BytePath,
    base: Option<BaseFacts>,
    parent: Parent,
    expect_dir: bool,
    merged_is_empty: bool,
  ) -> Result<()> {
    if path.is_empty() {
      return Err(OverlayError::invalid("the mount root cannot be removed"));
    }
    let mut inner = self.lock();
    let existing = inner.entries.get(path.as_bytes()).cloned();
    let kind = match Self::existing(&inner, path, base.as_ref()) {
      Some(kind) => kind,
      None => return Err(OverlayError::no_entry(path.escaped())),
    };
    let is_dir = kind.is_dir_like();
    if expect_dir && !is_dir {
      return Err(OverlayError::not_directory(path.escaped()));
    }
    if !expect_dir && is_dir {
      return Err(OverlayError::is_directory(path.escaped()));
    }
    if is_dir && !merged_is_empty {
      return Err(OverlayError::not_empty(path.escaped()));
    }

    // What the base holds here: from the row if there is one, otherwise from
    // what the caller resolved. A row's own `base` is authoritative, because it
    // was recorded when the path first diverged and the base cannot move.
    let base_facts = existing
      .as_ref()
      .and_then(|e| e.base.clone())
      .or(base.clone());

    let mut changes = Vec::new();
    let mut release = Vec::new();
    if let Some(entry) = &existing {
      if let Some(id) = entry.content.local_id() {
        release.push(id);
      }
    }
    // Removing a directory drops the rows underneath it, but **not** the
    // whiteouts. A directory can only be removed once it is empty, so the only
    // rows under it are whiteouts -- and those are the record of which base files
    // the job deleted. Dropping them would make `rm -rf src/` indistinguishable
    // from "the directory was never there", and an export would then have to walk
    // the base subtree to find out what to delete.
    if is_dir {
      let doomed: Vec<BytePath> = rows_under(&inner.entries, path)
        .filter(|e| e.present)
        .map(|e| e.path.clone())
        .collect();
      for victim in doomed {
        if let Some(entry) = inner.entries.get(victim.as_bytes()) {
          if let Some(id) = entry.content.local_id() {
            release.push(id);
          }
        }
        changes.push(Change::Delete(victim));
      }
    }

    match base_facts {
      Some(facts) => {
        let now = self.next_time(&mut inner);
        let ino = existing.as_ref().map(|e| e.ino).unwrap_or(0);
        changes.push(Change::Put(OverlayEntry {
          path: path.clone(),
          present: false,
          kind: OverlayKind::from_entry_kind(facts.kind).unwrap_or(OverlayKind::Regular),
          opaque: false,
          ino,
          content: Content::None,
          symlink_target: None,
          size: 0,
          mtime: now,
          ctime: now,
          renamed_from: None,
          base: Some(facts),
        }));
      }
      // Nothing in the base to hide, so the row goes away entirely rather than
      // becoming a whiteout of nothing. This is what keeps `present == false`
      // meaning exactly "a base entry is deleted".
      None => changes.push(Change::Delete(path.clone())),
    }
    let now = self.next_time(&mut inner);
    let mut root_times = None;
    let touch = Self::parent_touch(&mut inner, path, &parent, now);
    Self::push_touch(touch, &mut changes, &mut root_times, now);
    self.commit(&mut inner, changes, release, root_times)
  }

  /// Rename within the mount.
  ///
  /// A file rename is metadata only. A directory rename materializes the base
  /// subtree as rows that still point at base blobs — see the crate docs on why
  /// that is preferred to an overlayfs-style redirect. Both parents' timestamps
  /// move in the same transaction.
  #[allow(clippy::too_many_arguments)]
  pub fn rename(
    &self,
    from: &BytePath,
    from_ino: u64,
    from_base: Option<BaseFacts>,
    from_parent: Parent,
    to: &BytePath,
    to_base: Option<BaseFacts>,
    to_parent: Parent,
    from_descendants: &[BaseDescendant],
    to_merged_is_empty: bool,
    no_replace: bool,
  ) -> Result<()> {
    path_condition(from)?;
    path_condition(to)?;
    if from.is_empty() || to.is_empty() {
      return Err(OverlayError::invalid("the mount root cannot be renamed"));
    }
    if from == to {
      return Ok(());
    }
    if is_within(to, from) {
      return Err(OverlayError::invalid(
        "a directory cannot be renamed into itself",
      ));
    }

    let mut inner = self.lock();
    Self::check_parent(&inner, to, to_parent.base.as_ref())?;
    let source_row = inner.entries.get(from.as_bytes()).cloned();
    let source_kind = Self::existing(&inner, from, from_base.as_ref())
      .ok_or_else(|| OverlayError::no_entry(from.escaped()))?;
    let target_kind = Self::existing(&inner, to, to_base.as_ref());

    if let Some(target_kind) = target_kind {
      if no_replace {
        return Err(OverlayError::exists(to.escaped()));
      }
      match (source_kind.is_dir_like(), target_kind.is_dir_like()) {
        (true, false) => return Err(OverlayError::not_directory(to.escaped())),
        (false, true) => return Err(OverlayError::is_directory(to.escaped())),
        (true, true) if !to_merged_is_empty => return Err(OverlayError::not_empty(to.escaped())),
        _ => {}
      }
    }

    let now = self.next_time(&mut inner);
    let mut changes = Vec::new();
    let mut release = Vec::new();

    // The destination's existing content and rows go, whatever they were.
    if let Some(target_row) = inner.entries.get(to.as_bytes()) {
      if let Some(id) = target_row.content.local_id() {
        release.push(id);
      }
    }
    let doomed: Vec<BytePath> = rows_under(&inner.entries, to)
      .map(|e| e.path.clone())
      .collect();
    for victim in doomed {
      if let Some(entry) = inner.entries.get(victim.as_bytes()) {
        if let Some(id) = entry.content.local_id() {
          release.push(id);
        }
      }
      changes.push(Change::Delete(victim));
    }

    // The moved entry itself.
    let moved = match &source_row {
      Some(row) if row.present => OverlayEntry {
        path: to.clone(),
        renamed_from: Some(row.renamed_from.clone().unwrap_or_else(|| from.clone())),
        base: to_base.clone(),
        ctime: now,
        // A directory that arrives by rename brings its children as explicit
        // rows, so whatever the base holds at the destination must not show
        // through it -- even when the row being moved was an adopted base
        // directory, which was not opaque where it came from.
        opaque: row.kind.is_dir(),
        ..row.clone()
      },
      _ => {
        let facts = from_base
          .clone()
          .ok_or_else(|| OverlayError::no_entry(format!("{} has no base entry", from.escaped())))?;
        let kind = OverlayKind::from_entry_kind(facts.kind)
          .ok_or_else(|| OverlayError::not_permitted_kind(facts.kind))?;
        OverlayEntry {
          path: to.clone(),
          present: true,
          kind,
          // A base directory arriving at a new path must hide whatever the base
          // has at *that* path; its own children arrive as explicit rows below.
          opaque: kind.is_dir(),
          // The number the caller's inode table already has for the source. A
          // rename moves a name, not a file, and the kernel keeps the dentry it
          // has rather than looking the destination up again.
          ino: Self::adopt_ino(&mut inner, from_ino),
          content: if kind.is_dir() {
            Content::None
          } else {
            Content::Base(facts.oid.clone())
          },
          symlink_target: None,
          size: facts.size,
          mtime: now,
          ctime: now,
          renamed_from: Some(from.clone()),
          base: to_base.clone(),
        }
      }
    };
    let moved_is_dir = moved.kind.is_dir();
    changes.push(Change::Put(moved));

    if moved_is_dir {
      // Overlay rows already under `from` move with it.
      let movers: Vec<OverlayEntry> = rows_under(&inner.entries, from).cloned().collect();
      if movers.len() + from_descendants.len() > self.config.max_rename_entries {
        return Err(OverlayError::quota(format!(
          "renaming {} would materialize more than {} overlay entries",
          from.escaped(),
          self.config.max_rename_entries
        )));
      }
      for row in movers {
        // Whiteouts stay where they are. They record base files the job deleted
        // *before* the rename, and those deletions are still deletions -- the
        // files were never moved. Carrying them across would instead punch holes
        // in the moved subtree.
        if !row.present {
          continue;
        }
        let suffix = &row.path.as_bytes()[from.as_bytes().len()..];
        let mut target = to.as_bytes().to_vec();
        target.extend_from_slice(suffix);
        changes.push(Change::Delete(row.path.clone()));
        {
          changes.push(Change::Put(OverlayEntry {
            path: BytePath::new(target),
            ctime: now,
            opaque: row.kind.is_dir(),
            // The destination directory is opaque, so no base entry is reachable
            // at this path and there is nothing for the row to shadow. Carrying
            // the *source* path's base facts across would make status report a
            // moved file as a modification of an unrelated one.
            base: None,
            ..row
          }));
        }
      }
      // And the base's own descendants, as metadata that still points at base
      // blobs. No content is fetched.
      //
      // Filtered through the real resolution rule rather than by comparing path
      // sets: a base descendant that was deleted, or that an overlay row already
      // covers, must not be resurrected at the destination, and "deleted" can
      // mean a whiteout several levels above it.
      for descendant in from_descendants {
        let mut target = to.as_bytes().to_vec();
        target.push(b'/');
        target.extend_from_slice(descendant.relative.as_bytes());
        let mut source = from.as_bytes().to_vec();
        source.push(b'/');
        source.extend_from_slice(descendant.relative.as_bytes());
        if merge::resolve(&inner.entries, &BytePath::new(source.clone())) != Resolution::Base {
          continue;
        }
        let Some(kind) = OverlayKind::from_entry_kind(descendant.facts.kind) else {
          continue;
        };
        changes.push(Change::Put(OverlayEntry {
          path: BytePath::new(target),
          present: true,
          kind,
          opaque: kind.is_dir(),
          ino: Self::allocate_ino(&mut inner),
          content: if kind.is_dir() {
            Content::None
          } else {
            Content::Base(descendant.facts.oid.clone())
          },
          symlink_target: descendant.symlink_target.clone(),
          size: descendant.facts.size,
          mtime: now,
          ctime: now,
          // Where the blob still lives in the pinned commit. A row whose content
          // is `Content::Base` is served by fetching that blob, and the fetch
          // needs a path the base actually has -- which is no longer this row's
          // own path once it has moved.
          renamed_from: Some(BytePath::new(source)),
          base: None,
        }));
      }
    }

    // Finally the source: a whiteout when the base has something there, and a
    // plain removal when it does not.
    let source_base = source_row
      .as_ref()
      .and_then(|e| e.base.clone())
      .or(from_base);
    match source_base {
      Some(facts) => changes.push(Change::Put(OverlayEntry {
        path: from.clone(),
        present: false,
        kind: OverlayKind::from_entry_kind(facts.kind).unwrap_or(OverlayKind::Regular),
        opaque: false,
        ino: source_row.as_ref().map(|e| e.ino).unwrap_or(0),
        content: Content::None,
        symlink_target: None,
        size: 0,
        mtime: now,
        ctime: now,
        renamed_from: None,
        base: Some(facts),
      })),
      None => changes.push(Change::Delete(from.clone())),
    }

    // Both ends: the entry left one directory and arrived in another. Within a
    // single directory that is one touch, not two rows for one path.
    let mut root_times = None;
    let touch = Self::parent_touch(&mut inner, from, &from_parent, now);
    Self::push_touch(touch, &mut changes, &mut root_times, now);
    if parent_of(from) != parent_of(to) {
      let touch = Self::parent_touch(&mut inner, to, &to_parent, now);
      Self::push_touch(touch, &mut changes, &mut root_times, now);
    }
    self.commit(&mut inner, changes, release, root_times)
  }
}

impl OverlayError {
  /// A symlink's target is its content, and it is kept in the row. Copying one
  /// into a content file would make `readlink` and `read` disagree about what
  /// the link is, so it is refused rather than approximated.
  fn symlink_content(path: &BytePath) -> OverlayError {
    OverlayError::invalid(format!("{} is a symlink", path.escaped()))
  }

  fn not_permitted_kind(kind: gfs_types::EntryKind) -> OverlayError {
    OverlayError::new(
      Condition::NotPermitted,
      format!("{kind:?} entries cannot be modified through the overlay"),
    )
  }
}
