//! The `fuser::Filesystem` implementation.
//!
//! # The dispatch rule is the architecture
//!
//! ADR 0003 measured what happens when a FUSE callback blocks: 64 files, 16
//! reader threads, 20 ms of origin latency.
//!
//! | Dispatch | Event-loop threads | Wall time | Peak concurrent fetches |
//! | --- | --- | ---: | ---: |
//! | Blocking | 1 | **1321 ms** | 1 |
//! | Blocking | 8 | 170 ms | 8 |
//! | Pooled (reply from a worker) | 1 | **123 ms** | 16 |
//!
//! 1321 ms is exactly 64 × 20 ms — one blocking callback thread turns a parallel
//! build into a sequential one. The ADR adopts **both** remedies, not either: more
//! than one event-loop thread *and* never blocking a callback. `n_threads` alone
//! caps concurrency at the thread count; it is the pooled model that reaches 16
//! concurrent fetches from a single event-loop thread.
//!
//! Every callback here that can touch the network or the disk therefore moves its
//! reply handle onto the tokio runtime and returns immediately. `fuser` 0.18 makes
//! this possible: the reply handles are `Send`, and the trait takes `&self`.
//!
//! The overlay is local SQLite rather than network. Its mutations — one
//! `openat`, one buffered WAL write, a few tens of microseconds — run on the
//! FUSE thread that took the request (`Gfs::mutation`, ADR 0003's 2026-09-03
//! amendment): the two thread hops they used to cross were half of a
//! `create`'s cost, and a rare ext4 stall parks one of four threads rather
//! than the mount. What can wait for real — a fetch, a copy-up that streams a
//! whole blob, a cold inflate, an `fsync` — still goes to the blocking pool
//! through `Gfs::blocking`, for the reason the table gives.
//!
//! # Four worlds, routed by subtree
//!
//! ADR 0011's rule: the mount has exactly two subtree behaviours besides the
//! projected tree, and nothing merged. `.git/**` is pure passthrough to the
//! retained real directory; `.git/gfs/objects/**` is the pure object-store
//! projection; everything else is the merged overlay-over-base view. The
//! routing happens once per callback, on the parent's world, and inside the
//! merged view the resolution order lives in `Gfs::resolve_path` — the
//! overlay's answer *replaces* the base's, including the answer "this path is
//! gone" — so `readdir` and every mutation agree with `lookup` about what
//! exists.
//!
//! # Caching TTLs are long, and the overlay is what makes that need care
//!
//! The pinned commit is immutable, so a cached *base* attribute can never be
//! stale. ADR 0003 measured 1000 `stat(2)` calls on one path producing **zero**
//! `getattr` upcalls at a 60-second TTL. The overlay changes that for paths it
//! touches, so a mutation replies with the new attributes and the kernel's own
//! write path keeps the page cache coherent; entries the overlay has never seen
//! keep the long TTL.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use fuser::{
  AccessFlags, Errno, FileAttr, FileHandle, Filesystem, Generation, INodeNo, OpenAccMode,
  OpenFlags, Request,
};
use gfs_overlay::{
  BaseDescendant, BaseFacts, Overlay, OverlayEntry, OverlayError, OverlayKind, Parent, Resolution,
  Source,
};
use gfs_types::error::{ErrorCode, GfsError};
use gfs_types::{BytePath, EntryKind, ObjectId, Timestamp, TreeEntryInfo};

use crate::attr::{attr_of, errno_of, errno_of_overlay, Ownership};
use crate::cache::{BlobCache, CacheStats};
use crate::trace::{Op, Span};
use crate::inode::{InodeTable, Node, Record, ROOT_INO};
use crate::listing::Listing;
use crate::passthrough::{
  errno_io, git_rel, in_object_namespace, in_state_dir, odb_rel, GitMeta, GitPassthrough, OdbNode,
  GIT_DIR_NAME,
};
use crate::source::SnapshotSource;

/// Inode numbers are never reused for a different path, so there is nothing for a
/// generation to disambiguate. See the module docs on [`crate::inode`].
/// The generation of a negative entry and of a directory's own `.`/`..`
/// entries: nothing the kernel could hold stale. Every real entry carries
/// its record's generation (see `Record::generation`).
const GENERATION: Generation = Generation(0);

fn generation(record: &Record) -> Generation {
  Generation(record.generation)
}

/// Where the work behind a request runs, after ADR 0003 and ADR 0014.
///
/// `MutationsInline`, the default since ADR 0003's 2026-09-03 amendment, runs
/// the overlay's journal and content-file work (create, mkdir, symlink,
/// unlink, rmdir, rename, setattr, write, the release of a local writer) on
/// the FUSE thread that took the request: one `openat` and one buffered WAL
/// write, a few tens of microseconds, at the price that an ext4 stall parks
/// that thread. Anything that may wait for real still goes to the blocking
/// pool. `Pool` is the rule before the amendment: every overlay mutation
/// crosses to the pool too. `AllInline` runs every `Gfs::blocking` call on
/// the FUSE thread, which is the fully blocking model ADR 0003 measured
/// against; it caps concurrency at the FUSE thread count and is kept as an
/// experiment knob.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Dispatch {
  Pool,
  #[default]
  MutationsInline,
  AllInline,
}

impl std::str::FromStr for Dispatch {
  type Err = String;
  fn from_str(s: &str) -> Result<Self, String> {
    match s {
      "pool" => Ok(Dispatch::Pool),
      "mutations-inline" => Ok(Dispatch::MutationsInline),
      "all-inline" => Ok(Dispatch::AllInline),
      other => Err(format!(
        "unknown dispatch {other:?} (pool, mutations-inline, all-inline)"
      )),
    }
  }
}

#[derive(Clone, Debug)]
pub struct FsConfig {
  /// Where a handler's blocking work runs. See [`Dispatch`].
  pub dispatch: Dispatch,
  /// How long the kernel may cache attributes and directory entries.
  pub ttl: Duration,
  /// How long the kernel may cache the absence of a name, in the merged view
  /// and in `.git` outside the object namespace and the state directory.
  ///
  /// Long, for the reason EdenFS gives (`eden/fs/docs/Caching.md`): every
  /// change to the namespace either goes through the kernel, which drops its
  /// own negative dentry on a create, or is made by the daemon, which tells
  /// the kernel. The daemon's changes are a re-pin (`gfs switch`, `gfs
  /// refresh`, the re-pin after `gfs commit`) and its `.git` writes; no other
  /// process can reach the shadowed state (ADR 0011). A re-pin invalidates
  /// every name the merged view answered as absent since the last one
  /// ([`Gfs::repin`]), and every `.git` name the daemon writes is
  /// invalidated by the writer (`Mount::invalidate_git`). Phase 0 of
  /// plans/20261001-1858-lessons-from-peer-systems.md measured the 1 s this
  /// used to be: 4 252 negative lookups repeated by every warm `git status`
  /// on universe.
  pub negative_ttl: Duration,
  /// How long the kernel may cache `.git` passthrough entries and attributes,
  /// outside the state directory (see [`FsConfig::git_state_ttl`]).
  ///
  /// Long, on the same argument as [`FsConfig::negative_ttl`]: Git's own
  /// writes go through the kernel, and every file the daemon writes behind it
  /// -- the re-seed's `HEAD`, branch ref, `config`, `gfs/config`,
  /// `packed-refs`, index, `gfs.json`, hooks and alternates, and the
  /// HEAD-only switch's `HEAD`, ref and `config` -- is named by its writer
  /// and invalidated, its generation bumped.
  pub git_ttl: Duration,
  /// How long the kernel may cache entries, attributes and absences under
  /// `.git/gfs/` outside the object projection: the overlay's journal and
  /// content files, `mount.json`. Short, because the daemon writes there
  /// continuously and invalidating every journal commit would cost more than
  /// it saves; nothing on a hot path looks there.
  pub git_state_ttl: Duration,
  /// How long the kernel may cache the absence of a name in the **object
  /// namespace**: `.git/objects/**` and the `.git/gfs/objects/**` projection.
  ///
  /// This is ADR 0011's requirement, not an optimization: Git probes its
  /// primary loose-object directories before packs and alternates — 6,524
  /// ENOENT lookups for one linux `read-tree` (m05c) — and each probe is a
  /// FUSE round trip unless the kernel remembers the absence. Coherent by
  /// construction: the kernel drops a negative dentry when a name is created
  /// through the mount, nothing mutates the shadowed state behind the
  /// daemon's back, and the daemon itself never writes loose objects.
  pub object_negative_ttl: Duration,
  pub directory_page_size: u32,
  /// How many base directories the daemon keeps complete listings of.
  ///
  /// The pinned commit is immutable, so a complete listing answers every
  /// metadata question about its directory — children, attributes, and
  /// definitive negatives — for the life of the pin, with zero server round
  /// trips. Bounded so a monorepo walk cannot pin the whole tree's metadata
  /// in daemon memory; see [`crate::listing`].
  pub listing_cache_dirs: usize,
  /// How many *entries* those listings may hold in total. The bound that
  /// actually describes memory, since one directory can carry thousands.
  pub listing_cache_entries: usize,
  /// Listing misses inside a two-second window that make the daemon call a
  /// walk a walk and fetch the subtree in one request. Zero disables it.
  pub walk_prefetch_threshold: usize,
  /// Entries per `ListTree` page.
  pub tree_page_entries: u32,
  /// Entries one recognized walk may prefetch before it stops.
  pub tree_prefetch_max_entries: usize,
  /// Distinct files read from one directory that make the daemon fetch the
  /// rest of that directory's content. Zero disables it.
  pub read_prefetch_threshold: usize,
  /// Bytes one directory's content prefetch may move.
  pub read_prefetch_max_bytes: u64,
  /// The largest file a content prefetch will speculate on.
  pub read_prefetch_max_file_bytes: u64,
  /// Blob fetches in flight during a content prefetch.
  pub read_prefetch_concurrency: usize,
  /// The percentage of the hydration budget prefetching will not spend.
  pub prefetch_budget_reserve_percent: u64,
  /// Attempts for a retryable failure, including the first.
  pub attempts: u32,
  /// Bytes a job may hydrate from the server before reads are refused with
  /// `EDQUOT`. Zero is unlimited. See [`crate::budget`] for why this is
  /// mandatory rather than opt-in.
  pub hydration_budget_bytes: u64,
  /// Ask the kernel for `FUSE_WRITEBACK_CACHE` (ADR 0016): writes are
  /// gathered in the page cache and sent in large requests at `close`,
  /// `fsync` or memory pressure. Off by default because it changes when a
  /// refused write is reported -- at `close`, not at `write(2)` -- and a
  /// program that ignores `close`'s result loses the bytes silently.
  pub writeback_cache: bool,
  /// Whether `open` answers `ENOSYS`, so the kernel (5.1+) stops sending
  /// `open` and `release` for every file on the connection and opens each
  /// with `FOPEN_KEEP_CACHE` (plans/20261001-1858-lessons-from-peer-systems.md
  /// Phase 2). Reads and writes then arrive with no handle and are served by
  /// inode: overlay and `.git` files through a bounded descriptor cache, a
  /// written row settled lazily, a removed file's content kept until the
  /// kernel forgets the inode. See [`ZeroMessageOpen`] for when `Auto` picks
  /// it.
  pub zero_message_open: ZeroMessageOpen,
  /// Answer `opendir` with `ENOSYS` too, under zero-message open: no
  /// `opendir`/`releasedir` per directory, and every `readdir` rebuilds the
  /// listing from the inode. On by default: a `readdir` offset is a per-name
  /// cookie, so a listing rebuilt between two pages resumes where the reader
  /// was. The kernel (5.1+) still caches the listing of a directory opened
  /// this way. A warm pathspec `git status` on universe: 11.0 s -> 6.6 s.
  pub zero_message_opendir: ZeroMessageOpendir,
  /// Where the operation log is written ([`crate::oplog`]); `None` writes
  /// none. The host daemon passes [`crate::oplog::default_dir`].
  pub oplog_dir: Option<std::path::PathBuf>,
  /// Requests at least this slow are always logged, to `slow.jsonl`.
  pub slow_request: Duration,
}

/// When the kernel is told this filesystem has no `open`.
///
/// `Auto` picks it for a local-mode mount (ADR 0013, blobs served from
/// memory) whose kernel did not offer passthrough to this daemon: passthrough
/// needs `open` to register a backing file, and does strictly more. A
/// server-mode mount keeps `open`, because the hydration budget refuses at
/// `open` (ADR 0009) and a copy-up there reports a lost server at the file
/// that needed it; its per-file cost is a fetch, not a round trip.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ZeroMessageOpen {
  #[default]
  Auto,
  On,
  Off,
}

impl std::str::FromStr for ZeroMessageOpen {
  type Err = String;
  fn from_str(s: &str) -> Result<Self, String> {
    match s {
      "auto" => Ok(ZeroMessageOpen::Auto),
      "on" | "true" => Ok(ZeroMessageOpen::On),
      "off" | "false" => Ok(ZeroMessageOpen::Off),
      other => Err(format!("unknown zero-message open {other:?} (auto, on, off)")),
    }
  }
}

/// Configuration for zero-message opendir: whether to answer `opendir` with
/// `ENOSYS` when zero-message open is enabled. `On` by default now that stable
/// readdir offsets are implemented.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ZeroMessageOpendir {
  #[default]
  On,
  Off,
}

impl std::str::FromStr for ZeroMessageOpendir {
  type Err = String;
  fn from_str(s: &str) -> Result<Self, String> {
    match s {
      "on" | "true" => Ok(ZeroMessageOpendir::On),
      "off" | "false" => Ok(ZeroMessageOpendir::Off),
      other => Err(format!("unknown zero-message opendir {other:?} (on, off)")),
    }
  }
}

impl Default for FsConfig {
  fn default() -> Self {
    FsConfig {
      dispatch: Dispatch::MutationsInline,
      // One hour. The commit is immutable, so the only cost of a long TTL is
      // memory the kernel is free to reclaim, and the benefit is the metadata
      // sweep that never reaches the network.
      ttl: Duration::from_secs(3600),
      // As long as the positive TTL: the daemon invalidates every name it
      // changes behind the kernel (see the field docs), and everything else
      // goes through the kernel.
      negative_ttl: Duration::from_secs(3600),
      git_ttl: Duration::from_secs(3600),
      git_state_ttl: Duration::from_secs(1),
      // The m05c number: with 60 s every measured command lands within a few
      // ms of local disk on the worst-case repository.
      object_negative_ttl: Duration::from_secs(60),
      directory_page_size: gfs_types::limits::DEFAULT_DIRECTORY_PAGE_SIZE as u32,
      // Sized to hold a monorepo's whole directory structure, because that is
      // now a thing that happens in one operation: vscode is 4 318 directories
      // and 22 243 entries, and a walk prefetch fills all of them at once. The
      // entry bound is what caps memory — 150 000 entries is ~25 MB of paths
      // and object IDs, well past every measured corpus and still far from
      // pinning a million-entry tree, which is what ADR 0009 refused.
      listing_cache_dirs: 32_768,
      listing_cache_entries: 150_000,
      // Four misses inside two seconds. A job opening a handful of known files
      // never reaches it; a `git status` reaches it in the first few
      // directories and pays one `ListTree` for the rest of the tree.
      walk_prefetch_threshold: 4,
      tree_page_entries: gfs_types::limits::DEFAULT_TREE_PAGE_ENTRIES as u32,
      // Above every corpus measured (vscode 22 243, linux ~90 000) so a walk is
      // one prefetch, and far enough below a pathological tree that the daemon
      // stops rather than streaming a million entries into memory.
      tree_prefetch_max_entries: 200_000,
      // Three distinct files out of one directory is a read-through; two is a
      // build reading a header and its source.
      read_prefetch_threshold: 3,
      read_prefetch_max_bytes: 32 << 20,
      read_prefetch_max_file_bytes: 8 << 20,
      read_prefetch_concurrency: 4,
      prefetch_budget_reserve_percent: 25,
      attempts: 3,
      // 1 GiB, on by default, which is the point of ADR 0009: a budget that has
      // to be switched on is not enforcement. The number is chosen from
      // `spikes/reports/m05b-git-projection.md` to sit between the two behaviours
      // it has to tell apart -- a full re-hash of the Linux kernel's working tree
      // is 1 540 MiB and trips it, while every measured well-behaved command is
      // orders of magnitude below it. Retune from real jobs (PLAN.md M6.2); do not
      // turn it off to make a workload fit.
      hydration_budget_bytes: 1 << 30,
      writeback_cache: false,
      zero_message_open: ZeroMessageOpen::Auto,
      zero_message_opendir: ZeroMessageOpendir::On,
      oplog_dir: None,
      slow_request: crate::oplog::DEFAULT_SLOW,
    }
  }
}

/// Counters DESIGN.md section 8.4 requires the client to keep.
#[derive(Clone, Copy, Default, Debug, serde::Serialize, serde::Deserialize)]
pub struct FsStats {
  pub lookups: u64,
  pub negative_lookups: u64,
  pub metadata_requests: u64,
  pub directory_pages: u64,
  /// Metadata questions answered from a cached base listing, server-free.
  pub listing_hits: u64,
  /// Recognized walks that were answered by a recursive subtree fetch.
  pub tree_prefetches: u64,
  /// `ListTree` pages received.
  pub tree_pages: u64,
  /// Directory listings filled by those pages, rather than one call each.
  pub prefetched_listings: u64,
  /// Directories whose remaining content was fetched on a read-through.
  pub content_prefetches: u64,
  pub prefetched_blobs: u64,
  pub prefetched_bytes: u64,
  pub opens: u64,
  /// Opens the kernel serves itself from a backing file (passthrough): no
  /// `read` or `write` request for them ever reaches the daemon.
  pub passthrough_opens: u64,
  pub reads: u64,
  pub read_bytes: u64,
  pub writes: u64,
  pub written_bytes: u64,
  /// Reads refused because the job's hydration budget was spent.
  pub hydration_refusals: u64,
  pub copy_ups: u64,
  pub copy_up_bytes: u64,
  /// Local copies replaced by a reference to the identical base blob after
  /// their last writer closed (a checkout back to the pinned commit).
  #[serde(default)]
  pub base_references: u64,
  /// Inode names swept because nothing had used them for two sweeps.
  #[serde(default)]
  pub names_swept: u64,
  pub errors: u64,
}

/// A resolved child in a directory listing.
#[derive(Clone, Debug)]
enum Child {
  Base(TreeEntryInfo),
  Overlay(Box<OverlayEntry>),
  Git { name: Vec<u8>, meta: GitMeta },
  Odb { name: Vec<u8>, node: OdbNode },
}

impl Child {
  fn name(&self) -> Vec<u8> {
    match self {
      Child::Base(entry) => entry.path.file_name().unwrap_or_default().to_vec(),
      Child::Overlay(entry) => entry.name(),
      Child::Git { name, .. } | Child::Odb { name, .. } => name.clone(),
    }
  }

  fn node(&self) -> Node {
    match self {
      Child::Base(entry) => Node::Base(entry.clone()),
      Child::Overlay(entry) => Node::Overlay(entry.clone()),
      Child::Git { meta, .. } => Node::Git(*meta),
      Child::Odb { node, .. } => Node::Odb(node.clone()),
    }
  }

  fn file_type(&self) -> fuser::FileType {
    match self {
      Child::Base(entry) => file_type(entry.kind),
      Child::Overlay(entry) => file_type(entry.kind.to_entry_kind()),
      Child::Git { meta, .. } => meta.kind,
      Child::Odb { node, .. } => {
        if node.is_dir() {
          fuser::FileType::Directory
        } else {
          fuser::FileType::RegularFile
        }
      }
    }
  }
}

#[derive(Debug)]
struct DirState {
  /// The directory's own path, used to build child paths.
  path: BytePath,
  children: Vec<Child>,
  /// Parallel to `children`: stable readdir offset cookie for each child.
  /// Computed once after fill_directory completes and cached here.
  cookies: Vec<u64>,
  /// Whether `children` is the whole merged listing. Filled by the first
  /// `fill_directory` call; base children always precede overlay extras, so a
  /// child's offset never moves for the life of the handle.
  complete: bool,
  /// A passthrough directory (git-relative path) whose real listing is still
  /// pending. Deferred out of `opendir` so the `read_dir` walk runs on a
  /// blocking worker inside `fill_directory`, never on the event loop.
  git_pending: Option<Vec<u8>>,
}

/// Threads that read the files of the directories they list -- `grep -r`,
/// `rg`, a content indexer -- told apart from those that only list (`find`,
/// a build tool's file-system watcher) or only read (a compiler), so that a
/// walker's next directory can have its files inflated before it asks
/// ([`SnapshotSource::prefetch_blobs`]) and nobody else's does.
///
/// Per thread, because FUSE reports the calling thread: a walker is one that
/// read a base file in at least [`WALKER_READ_DIRS`] of the last
/// [`WALKER_DIRS`] directories it listed. Forgotten after
/// [`WALKER_IDLE`] without a listing.
///
/// The same record tells a *stat* walker -- one that looks up the files it
/// listed: `find -printf %s`, `ls -lR`, Bazel's `--watchfs` walk, `grep -r`
/// -- from one that only lists and descends (`find -name`, Git's untracked
/// scan), and that decides what a `readdirplus` reply carries (see
/// [`GfsFilesystem::readdirplus`]). A thread that looked up half the files
/// of a directory it listed, or [`STAT_WALK_LOOKUPS`] of them, is given
/// attributes for its next [`STAT_WALK_LISTINGS`] listings that hold files:
/// once it has them it stops looking up, so there is nothing left to watch,
/// and the one plain listing after them is what re-arms it. Git's untracked
/// scan arms it in a directory of one or two files whose `.gitignore` it
/// reads: on universe, 9% more inodes than plain `readdir`, in the same
/// time. Asking for two lookups everywhere keeps Git plain and costs a stat
/// walk of a sparse tree 30x the lookups.
#[derive(Default)]
struct Walkers {
  by_thread: HashMap<u32, Walker>,
}

struct Walker {
  /// Recently listed directories, most recent last.
  listed: std::collections::VecDeque<Listed>,
  last: std::time::Instant,
  /// Listings holding files still to be answered with attributes.
  stat_listings: u32,
}

struct Listed {
  /// The path's hash.
  dir: u64,
  /// Children that are not directories.
  files: u32,
  /// Whether a file in it was read since it was listed.
  read: bool,
  /// Files in it looked up since it was listed.
  looked_up: u32,
}

/// What [`Walkers::listed`] found the thread to be, before this listing.
#[derive(Clone, Copy, Debug, Default)]
struct Walking {
  /// Reads the files it lists: its next directory's files are inflated
  /// ahead of it.
  reads: bool,
  /// Looks up the files it lists: its listings carry their attributes.
  stats: bool,
}

const WALKER_DIRS: usize = 8;
const WALKER_READ_DIRS: usize = 2;
const WALKER_IDLE: Duration = Duration::from_secs(30);
const WALKER_THREADS: usize = 1024;
const STAT_WALK_LOOKUPS: u32 = 4;
const STAT_WALK_LISTINGS: u32 = 64;

impl Walkers {
  /// Note a listing of `files` files; returns what the thread was walking
  /// like before it.
  fn listed(&mut self, thread: u32, dir: u64, files: u32) -> Walking {
    let now = std::time::Instant::now();
    if self.by_thread.len() >= WALKER_THREADS {
      self
        .by_thread
        .retain(|_, w| now.duration_since(w.last) < WALKER_IDLE);
    }
    let walker = self.by_thread.entry(thread).or_insert_with(|| Walker {
      listed: std::collections::VecDeque::new(),
      last: now,
      stat_listings: 0,
    });
    if now.duration_since(walker.last) >= WALKER_IDLE {
      walker.listed.clear();
      walker.stat_listings = 0;
    }
    walker.last = now;
    let walking = walker.walking();
    if files > 0 {
      walker.stat_listings = walker.stat_listings.saturating_sub(1);
    }
    if walker.listed.back().map(|l| l.dir) != Some(dir) {
      walker.listed.push_back(Listed {
        dir,
        files,
        read: false,
        looked_up: 0,
      });
      if walker.listed.len() > WALKER_DIRS {
        walker.listed.pop_front();
      }
    }
    walking
  }

  /// What the thread walks like now, without noting anything.
  fn walking(&self, thread: u32) -> Walking {
    self
      .by_thread
      .get(&thread)
      .filter(|w| w.last.elapsed() < WALKER_IDLE)
      .map(Walker::walking)
      .unwrap_or_default()
  }

  /// Note a base file read in `dir`.
  fn read(&mut self, thread: u32, dir: u64) {
    if let Some(walker) = self.by_thread.get_mut(&thread) {
      for listed in walker.listed.iter_mut().filter(|l| l.dir == dir) {
        listed.read = true;
      }
    }
  }

  /// Note a file (not a directory) looked up in `dir`.
  fn looked_up(&mut self, thread: u32, dir: u64) {
    let Some(walker) = self.by_thread.get_mut(&thread) else {
      return;
    };
    let mut armed = false;
    for listed in walker.listed.iter_mut().filter(|l| l.dir == dir) {
      listed.looked_up = listed.looked_up.saturating_add(1);
      armed |= listed.looked_up >= STAT_WALK_LOOKUPS.min(listed.files.div_ceil(2)).max(1);
    }
    if armed {
      walker.stat_listings = STAT_WALK_LISTINGS;
    }
  }
}

impl Walker {
  fn walking(&self) -> Walking {
    Walking {
      reads: self.listed.iter().filter(|l| l.read).count() >= WALKER_READ_DIRS,
      stats: self.stat_listings > 0,
    }
  }
}

/// Filled listing states of recently read directories, by inode.
///
/// Under zero-message opendir the kernel sends no `opendir`, so there is no
/// handle to keep a listing's state behind, and every `readdir` call -- one
/// per page of a big directory, plus the empty one that ends every listing
/// -- rebuilt it: the base listing copied, the overlay consulted, a cookie
/// hashed and sorted per child. Kept here instead, under a key that changes
/// whenever what the state was built from may have: the pin (a re-pin swaps
/// [`Pinned`]) and the overlay's commit sequence. Only states of base
/// children alone are kept -- an overlay row carries a size and times that
/// move with writes the sequence does not count -- and only merged-view
/// directories: the passthrough trees change behind the kernel's back.
#[derive(Default)]
struct ListingStates {
  states: HashMap<u64, (ListingKey, Arc<tokio::sync::Mutex<DirState>>)>,
  order: std::collections::VecDeque<u64>,
}

/// What a kept listing state was built from: the pin's generation and the
/// overlay's sequence.
type ListingKey = (u64, u64);

/// Directories whose listing state is kept. A walk reads each directory to
/// the end before moving on, so a handful would do; this covers the
/// parallel walkers of a build.
const LISTING_STATES: usize = 256;

impl ListingStates {
  fn get(&self, ino: u64, key: ListingKey) -> Option<Arc<tokio::sync::Mutex<DirState>>> {
    match self.states.get(&ino) {
      Some((kept, state)) if *kept == key => Some(Arc::clone(state)),
      _ => None,
    }
  }

  fn insert(&mut self, ino: u64, key: ListingKey, state: Arc<tokio::sync::Mutex<DirState>>) {
    if self.states.insert(ino, (key, state)).is_none() {
      self.order.push_back(ino);
    }
    while self.order.len() > LISTING_STATES {
      if let Some(old) = self.order.pop_front() {
        self.states.remove(&old);
      }
    }
  }
}

#[derive(Debug)]
enum FileState {
  /// A cached base blob, opened once and read with `pread`.
  Blob {
    oid: ObjectId,
    file: Arc<std::fs::File>,
  },
  /// A base blob held in memory for the life of the descriptor: what a source
  /// that serves from a local object store hands out instead of a cache file
  /// (local mode, ADR 0013).
  Memory { bytes: Arc<Vec<u8>> },
  /// Overlay content. Held open, which is what keeps an unlinked file readable
  /// through a descriptor that outlives its name — the overlay removes the
  /// content file, and the kernel keeps the inode alive until this closes.
  Local {
    content_id: u64,
    file: Arc<std::fs::File>,
    writable: bool,
  },
  /// A real file of the shadowed `.git`, held open through the passthrough.
  /// The handle keeps working across rename and unlink, exactly as a local
  /// descriptor would — because it is one.
  Git {
    file: Arc<std::fs::File>,
    writable: bool,
  },
  /// A projected object-store file, read block-wise from the shared store.
  Odb { path: String },
  /// A descriptor the kernel serves itself (passthrough): every read and
  /// write goes to the backing file and none reaches the daemon. `blob` is a
  /// server-mode cache file to unpin at `release`; `writer` is the overlay
  /// content file behind a writable handle, whose size and mtime the daemon
  /// reads back when the handle closes.
  Kernel {
    backing: Arc<Backing>,
    blob: Option<ObjectId>,
    writer: Option<KernelWriter>,
  },
}

/// A file the kernel reads and writes directly (FUSE passthrough).
///
/// Dropping the id closes the registration; the kernel keeps the file itself
/// alive for as long as any open descriptor uses it, so the daemon need not.
#[derive(Debug)]
pub struct Backing {
  id: fuser::BackingId,
  key: BackingKey,
  /// Memory the backing pins: the memfd's size, zero for a file on disk.
  bytes: u64,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
enum BackingKey {
  Blob(String),
  Content(u64),
}

/// A writer registered for the length of one mutation that does not go
/// through a descriptor -- `truncate(2)`, `fallocate` -- released on drop.
struct WriteClaim {
  overlay: Arc<Overlay>,
  id: u64,
}

impl WriteClaim {
  fn new(overlay: Arc<Overlay>, id: u64) -> Self {
    Self { overlay, id }
  }
}

impl Drop for WriteClaim {
  fn drop(&mut self) {
    self.overlay.writer_closed(self.id);
  }
}

#[derive(Debug)]
struct KernelWriter {
  ino: u64,
  content_id: u64,
  file: Arc<std::fs::File>,
}

/// Where the mount stands with passthrough. `Offered`: the kernel accepted
/// the flag at `init` and no registration has been tried. `Active`: one
/// succeeded, so every later open of a blob or overlay file must use it too
/// (the kernel refuses to mix passthrough and cached opens on one inode).
/// `Refused`: the first one failed, and the mount never asks again.
const PASSTHROUGH_UNAVAILABLE: u8 = 0;
const PASSTHROUGH_OFFERED: u8 = 1;
const PASSTHROUGH_ACTIVE: u8 = 2;
const PASSTHROUGH_REFUSED: u8 = 3;

/// A blob this size or smaller is copied into its memfd on the FUSE thread;
/// a larger one on a blocking worker.
const INLINE_MEMFD_BYTES: u64 = 1024 * 1024;
/// Memory the registered memfds may pin per mount, and how many backing files
/// of any kind stay registered between opens. The entry cap has to exceed
/// the file count of a tree a tool walks whole: at 4 096, a second `rg` over
/// vscode's 17 926 files missed on every open and re-inflated the tree
/// (0.16 s became 0.66 s). A registration is a kernel-side file reference,
/// not a daemon descriptor, so the count is cheap; the bytes cap bounds the
/// memory.
const BACKING_CACHE_BYTES: u64 = 256 * 1024 * 1024;
const BACKING_CACHE_ENTRIES: usize = 65_536;

/// A bounded LRU of registered backing files, keyed by what they hold.
#[derive(Debug, Default)]
struct BackingCache {
  bytes: u64,
  tick: u64,
  entries: HashMap<BackingKey, (u64, Arc<Backing>)>,
  order: BTreeMap<u64, BackingKey>,
}

impl BackingCache {
  fn get(&mut self, key: &BackingKey) -> Option<Arc<Backing>> {
    let (tick, backing) = self.entries.get_mut(key)?;
    self.order.remove(tick);
    self.tick += 1;
    *tick = self.tick;
    self.order.insert(self.tick, key.clone());
    Some(Arc::clone(backing))
  }

  fn insert(&mut self, key: BackingKey, backing: Arc<Backing>) {
    if backing.bytes > BACKING_CACHE_BYTES || self.entries.contains_key(&key) {
      return;
    }
    while self.bytes + backing.bytes > BACKING_CACHE_BYTES
      || self.entries.len() >= BACKING_CACHE_ENTRIES
    {
      let Some((_, oldest)) = self.order.pop_first() else {
        break;
      };
      if let Some((_, evicted)) = self.entries.remove(&oldest) {
        self.bytes -= evicted.bytes;
      }
    }
    self.tick += 1;
    self.order.insert(self.tick, key.clone());
    self.bytes += backing.bytes;
    self.entries.insert(key, (self.tick, backing));
  }

  fn remove(&mut self, key: &BackingKey) {
    if let Some((tick, evicted)) = self.entries.remove(key) {
      self.order.remove(&tick);
      self.bytes -= evicted.bytes;
    }
  }
}

/// Filesystems alive in this process. More than the host's mount count means
/// a filesystem outlived its unmount -- on 2026-10-09, a FUSE session thread
/// that did not exit even after a lazy unmount, holding the whole inode table.
static FILESYSTEMS_ALIVE: AtomicUsize = AtomicUsize::new(0);

pub fn filesystems_alive() -> usize {
  FILESYSTEMS_ALIVE.load(Ordering::Relaxed)
}

#[derive(Debug)]
struct Alive;

impl Alive {
  fn new() -> Alive {
    FILESYSTEMS_ALIVE.fetch_add(1, Ordering::Relaxed);
    Alive
  }
}

impl Drop for Alive {
  fn drop(&mut self) {
    FILESYSTEMS_ALIVE.fetch_sub(1, Ordering::Relaxed);
  }
}

/// Descriptors the zero-message read and write paths keep, keyed by inode.
///
/// Bounded, and that is the point: with no `release` the kernel never says
/// a file is closed, and it may keep an inode cached for as long as it likes,
/// so one descriptor per inode until `forget` is still unbounded -- a `cp -r`
/// would run the daemon out of descriptors. A miss reopens the file by its
/// path (an `openat`, a few microseconds). Base blobs are not here: local mode
/// serves them from memory.
pub const UNOPENED_DESCRIPTORS: usize = 256;
/// Descriptors parked on `.git` inodes whose name a rename or unlink took,
/// and the bytes they may pin on disk. The kernel forgets such an inode once
/// its last descriptor or mapping goes (measured on 5.4: the parked count
/// returns to zero at `close`), so these hold only what a reader still has
/// open -- but Git's lockfile protocol replaces a 154 MB `.git/index` on
/// universe at every write of it, and a long-lived reader must not be able
/// to pin one per write.
const PARKED_GIT_FILES: usize = 64;
const PARKED_GIT_BYTES: u64 = 512 << 20;
/// Content files kept past their row for an inode the kernel still holds.
const DEFERRED_CONTENT: usize = 4096;
/// How often written rows are settled on a mount with no `release`.
pub const SETTLE_INTERVAL: Duration = Duration::from_secs(5);

/// How often the inode table's unused names are swept. A name goes on the
/// second sweep that finds it unused, so five to ten minutes after its last
/// lookup: a workspace polled more often than that keeps every number, and
/// one left alone gives its names back. See `inode.rs`.
pub const NAME_SWEEP_INTERVAL: Duration = Duration::from_secs(300);

/// Names dropped per hold of the inode table: ~10 ms, so requests waiting on
/// the table get in between batches rather than after the whole sweep.
const NAME_SWEEP_BATCH: usize = 16_384;

/// Recorded absences past which the record is flushed. A walk that cannot use
/// the untracked cache -- any `git status` with a pathspec, Omnigent's poll --
/// probes `.gitignore` in every directory: ~160k absences on universe. Below
/// that, each walk overflowed the record, the flush made the kernel re-ask
/// every name, and the next walk overflowed again (158k lookups per warm
/// walk, 30 s instead of 11-15 s). ~11 MB of names per mount at the cap.
const NEGATIVE_NAMES_CAP: usize = 500_000;

/// The merged view's negative dentries, by `(parent inode, name)`: what the
/// kernel may be caching as absent for `negative_ttl`. A negative dentry is
/// not otherwise enumerable, and a re-pin can make any of them present.
/// `epoch` counts re-pins, so a lookup that raced one is not cached.
#[derive(Default)]
struct NegativeNames {
  epoch: u64,
  names: HashSet<(u64, Box<[u8]>)>,
}

/// Tell the kernel to drop each entry: the dentry (positive or negative),
/// then the inode's attributes and pages when there is one. Blocking, and
/// never on a FUSE thread: `FUSE_NOTIFY_INVAL_ENTRY` waits for the kernel to
/// finish with the dentry, which may need this filesystem to answer first.
///
/// On eight threads past 10 000 entries: each notification is a synchronous
/// round trip into the kernel (~1.5 µs), and after a stock checkout a re-pin
/// sends 560k of them (2.3 s on one thread on universe). Failures are
/// dropped: `ENOENT` means the kernel had already forgotten the name, which
/// is the outcome being asked for.
pub(crate) fn send_invalidations(
  notifier: &fuser::Notifier,
  entries: Vec<crate::inode::StaleEntry>,
) {
  let count = entries.len();
  if count == 0 {
    return;
  }
  let threads = if count < 10_000 { 1 } else { 8 };
  let chunk = count.div_ceil(threads).max(1);
  std::thread::scope(|scope| {
    for part in entries.chunks(chunk) {
      let notifier = notifier.clone();
      scope.spawn(move || {
        for entry in part {
          // The dentry first, then the inode's pages: with `KEEP_CACHE` and
          // `CACHE_DIR` the kernel may hold the old bytes or listing under an
          // inode number the same path keeps.
          let _ = notifier.inval_entry(INodeNo(entry.parent), OsStr::from_bytes(&entry.name));
          if let Some(ino) = entry.ino {
            let _ = notifier.inval_inode(INodeNo(ino), 0, 0);
          }
        }
      });
    }
  });
}

/// What a cached unopened descriptor reads: an overlay content file, or the
/// real `.git` file at the inode's path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backed {
  Content(u64),
  Git,
}

#[derive(Debug, Default)]
struct DescriptorLru {
  tick: u64,
  entries: HashMap<u64, (u64, Backed, bool, Arc<std::fs::File>)>,
  order: BTreeMap<u64, u64>,
}

impl DescriptorLru {
  /// The descriptor for `ino`, if it still reads what the record says and
  /// can write when the caller must.
  fn get(&mut self, ino: u64, backed: Backed, write: bool) -> Option<Arc<std::fs::File>> {
    let (tick, held, writable, file) = self.entries.get_mut(&ino)?;
    if *held != backed || (write && !*writable) {
      return None;
    }
    self.order.remove(tick);
    self.tick += 1;
    *tick = self.tick;
    self.order.insert(self.tick, ino);
    Some(Arc::clone(file))
  }

  fn insert(&mut self, ino: u64, backed: Backed, writable: bool, file: Arc<std::fs::File>) {
    self.remove(ino);
    while self.entries.len() >= UNOPENED_DESCRIPTORS {
      let Some((_, oldest)) = self.order.pop_first() else {
        break;
      };
      self.entries.remove(&oldest);
    }
    self.tick += 1;
    self.order.insert(self.tick, ino);
    self.entries.insert(ino, (self.tick, backed, writable, file));
  }

  fn remove(&mut self, ino: u64) -> Option<(Backed, Arc<std::fs::File>)> {
    let (tick, backed, _, file) = self.entries.remove(&ino)?;
    self.order.remove(&tick);
    Some((backed, file))
  }

  fn clear(&mut self) {
    self.entries.clear();
    self.order.clear();
  }
}

/// `.git` files whose name was taken while the kernel held their inode: the
/// descriptor serves that inode until `forget`, so it reads the bytes it
/// had, never the file that replaced it.
#[derive(Debug, Default)]
struct ParkedGit {
  seq: u64,
  bytes: u64,
  files: HashMap<u64, (u64, u64, Arc<std::fs::File>)>,
  order: BTreeMap<u64, u64>,
  warned: bool,
}

impl ParkedGit {
  fn get(&self, ino: u64) -> Option<Arc<std::fs::File>> {
    self.files.get(&ino).map(|(_, _, file)| Arc::clone(file))
  }

  fn park(&mut self, ino: u64, file: Arc<std::fs::File>) {
    self.remove(ino);
    let bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
    while !self.files.is_empty()
      && (self.files.len() >= PARKED_GIT_FILES || self.bytes + bytes > PARKED_GIT_BYTES)
    {
      if !self.warned {
        self.warned = true;
        tracing::warn!(
          files = self.files.len(),
          bytes = self.bytes,
          "too many replaced .git files are still held by the kernel; the oldest is \
           let go, and reading it through an old descriptor now fails (ESTALE)"
        );
      }
      let Some((_, oldest)) = self.order.pop_first() else {
        break;
      };
      if let Some((_, size, _)) = self.files.remove(&oldest) {
        self.bytes -= size;
      }
    }
    self.seq += 1;
    self.order.insert(self.seq, ino);
    self.bytes += bytes;
    self.files.insert(ino, (self.seq, bytes, file));
  }

  fn remove(&mut self, ino: u64) {
    if let Some((seq, size, _)) = self.files.remove(&ino) {
      self.order.remove(&seq);
      self.bytes -= size;
    }
  }
}

/// Overlay content files no row names, kept because a live inode reads them.
#[derive(Debug, Default)]
struct DeferredContent {
  seq: u64,
  ids: HashMap<u64, u64>,
  order: BTreeMap<u64, u64>,
  warned: bool,
}

impl DeferredContent {
  /// Keep `id`; returns what the bound evicted, for the caller to remove.
  fn keep(&mut self, id: u64) -> Vec<u64> {
    let mut evicted = Vec::new();
    while self.ids.len() >= DEFERRED_CONTENT {
      let Some((_, oldest)) = self.order.pop_first() else {
        break;
      };
      self.ids.remove(&oldest);
      evicted.push(oldest);
    }
    if !evicted.is_empty() && !self.warned {
      self.warned = true;
      tracing::warn!(
        kept = self.ids.len(),
        "too many removed files are still held by the kernel; the oldest content is \
         deleted, and reading it through an old descriptor now fails"
      );
    }
    self.seq += 1;
    self.order.insert(self.seq, id);
    self.ids.insert(id, self.seq);
    evicted
  }

  fn take(&mut self, id: u64) -> bool {
    match self.ids.remove(&id) {
      Some(seq) => {
        self.order.remove(&seq);
        true
      }
      None => false,
    }
  }
}

/// The two replies that can carry a backing id.
trait OpenReply: Sync {
  fn open_backing(&self, fd: std::os::fd::BorrowedFd<'_>) -> std::io::Result<fuser::BackingId>;
}

impl OpenReply for fuser::ReplyOpen {
  fn open_backing(&self, fd: std::os::fd::BorrowedFd<'_>) -> std::io::Result<fuser::BackingId> {
    fuser::ReplyOpen::open_backing(self, fd)
  }
}

impl OpenReply for fuser::ReplyCreate {
  fn open_backing(&self, fd: std::os::fd::BorrowedFd<'_>) -> std::io::Result<fuser::BackingId> {
    fuser::ReplyCreate::open_backing(self, fd)
  }
}

/// An anonymous memory file holding `bytes`, for the kernel to read directly.
fn memfd_holding(bytes: &[u8]) -> std::io::Result<std::fs::File> {
  use std::io::Write;
  use std::os::fd::FromRawFd;
  // The workspace denies `unsafe_code`; this is the documented opt-out, on the
  // same reasoning as `host::SingletonLock`. `memfd_create` reads a C string
  // and a flag word, touches no other memory, and returns a descriptor this
  // process owns, which the `File` below takes over.
  #[allow(unsafe_code)]
  let fd = unsafe { libc::memfd_create(c"gfs-blob".as_ptr(), libc::MFD_CLOEXEC) };
  if fd < 0 {
    return Err(std::io::Error::last_os_error());
  }
  #[allow(unsafe_code)]
  let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
  file.write_all(bytes)?;
  Ok(file)
}

/// Whether this process may register backing files: the kernel gates the
/// ioctl on `CAP_SYS_ADMIN` in the initial user namespace.
fn has_cap_sys_admin() -> bool {
  const CAP_SYS_ADMIN: u32 = 21;
  std::fs::read_to_string("/proc/self/status")
    .ok()
    .and_then(|status| {
      status
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:"))
        .and_then(|hex| u64::from_str_radix(hex.trim(), 16).ok())
    })
    .is_some_and(|effective| effective & (1 << CAP_SYS_ADMIN) != 0)
}

/// What `open_blob` produced: a descriptor on a verified cache file, or the
/// blob itself when the source serves from memory.
enum OpenedBlob {
  File(std::fs::File),
  Memory(Arc<Vec<u8>>),
}

impl OpenedBlob {
  fn into_state(self, oid: &ObjectId) -> FileState {
    match self {
      OpenedBlob::File(file) => FileState::Blob {
        oid: oid.clone(),
        file: Arc::new(file),
      },
      OpenedBlob::Memory(bytes) => FileState::Memory { bytes },
    }
  }
}

/// What a path is, and what the pinned base has there.
#[derive(Debug)]
struct Resolved {
  /// The merged view's answer. `None` means the path does not exist.
  node: Option<Node>,
  /// What the pinned commit holds at this path, whether or not it is visible.
  /// A mutation needs this to record where it diverged from.
  base: Option<BaseFacts>,
}

/// Everything about the pinned commit, swapped as one value.
///
/// One struct behind one lock rather than three locks, because these are only
/// meaningful together: a reader that got the new commit's client and the old
/// commit's overlay would answer about a tree neither describes. The `.git`
/// passthrough is deliberately *not* in here: a repin re-seeds the real git
/// dir on disk, but where the git dir lives never changes.
#[derive(Debug)]
pub struct Pinned {
  pub client: Arc<dyn SnapshotSource>,
  pub overlay: Arc<Overlay>,
  pub snapshot_time: Timestamp,
  /// Complete base listings for this pin. Living *inside* `Pinned` is the
  /// invalidation strategy: a repin swaps the whole struct, so the cache is
  /// born empty with the new commit, and a fetch still running against the
  /// old client can only ever insert into the old generation's cache.
  pub(crate) listings: crate::listing::ListingCache,
  /// Access-pattern detectors and the subtree fetches they started, for the
  /// same generation and for the same reason.
  pub(crate) prefetch: crate::prefetch::Prefetcher,
  /// Unique to this pin in the process, so state derived from it can tell.
  pub(crate) generation: u64,
}

fn next_pin_generation() -> u64 {
  static NEXT: AtomicU64 = AtomicU64::new(1);
  NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The filesystem. Shared behind an `Arc` so a callback can hand it to a worker.
pub struct Gfs {
  /// Replaced wholesale by [`Gfs::repin`]. Read through [`Gfs::pinned`], which
  /// clones the `Arc` and releases the lock — a guard held across an `await`
  /// would let a re-pin block every reader on the mount.
  pinned: RwLock<Arc<Pinned>>,
  /// The `.git` passthrough and the embedded object projection (ADR 0011).
  /// Constant across repins.
  git: Arc<GitPassthrough>,
  cache: Arc<BlobCache>,
  config: FsConfig,
  owner: Ownership,
  inodes: gfs_types::latency::TimedMutex<InodeTable>,
  dirs: Mutex<HashMap<u64, Arc<tokio::sync::Mutex<DirState>>>>,
  /// Listing states of recently read directories, for `readdir` without a
  /// handle (zero-message opendir). See [`ListingStates`].
  listing_states: Mutex<ListingStates>,
  walkers: Mutex<Walkers>,
  files: Mutex<HashMap<u64, Arc<FileState>>>,
  next_handle: AtomicU64,
  /// Every name the merged view answered as absent since the last re-pin:
  /// the negative dentries a re-pin must invalidate, since nothing else
  /// records them. See [`NegativeNames`].
  negatives: Mutex<NegativeNames>,
  /// The connection's notifier, once the session exists: how a full
  /// [`NegativeNames`] is flushed without waiting for a re-pin.
  notifier: std::sync::OnceLock<fuser::Notifier>,
  /// Shared rather than owned: a prefetch runs after the call that triggered it
  /// has returned, and what it fetched still belongs in this mount's counters.
  stats: Arc<Mutex<FsStats>>,
  /// Deliberately not inside [`Pinned`]: a re-pin changes which commit the job is
  /// looking at and does not refund what it has already spent.
  budget: Arc<crate::budget::HydrationBudget>,
  /// Kernel passthrough: where the mount stands (`PASSTHROUGH_*`), the
  /// backing files it has registered, and the content files passthrough
  /// writers hold open per inode -- what `attr` must `fstat` while the kernel
  /// writes them behind the daemon.
  passthrough: AtomicU8,
  backings: Mutex<BackingCache>,
  writers: Mutex<HashMap<u64, (usize, Arc<std::fs::File>)>>,
  writer_count: AtomicUsize,
  /// Zero-message open as `init` resolved it ([`ZeroMessageOpen`]), and
  /// zero-message `opendir` with it. Fixed for the connection.
  zero_message: AtomicBool,
  zero_message_dirs: AtomicBool,
  /// The zero-message paths' state, all of it tied to the kernel's `forget`
  /// rather than to `release` (EdenFS's inode lifetime): the descriptor
  /// cache, the parked `.git` victims, and the content files kept past
  /// their rows. Lock order: `deferred` before `inodes`.
  unopened: Mutex<DescriptorLru>,
  parked: Mutex<ParkedGit>,
  deferred: Mutex<DeferredContent>,
  /// Settled rows not yet offered to [`Gfs::reference_base`].
  candidates: Mutex<Vec<OverlayEntry>>,
  /// Every request the kernel sent, for `gfs inspect --trace`.
  pub trace: Arc<crate::trace::RequestTrace>,
  _alive: Alive,
}

impl std::fmt::Debug for Gfs {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Gfs")
      .field("config", &self.config)
      .field("snapshot_time", &self.snapshot_time())
      .finish_non_exhaustive()
  }
}

impl Gfs {
  pub fn new(
    client: Arc<dyn SnapshotSource>,
    cache: Arc<BlobCache>,
    git: Arc<GitPassthrough>,
    overlay: Arc<Overlay>,
    root: TreeEntryInfo,
    config: FsConfig,
  ) -> Arc<Self> {
    let snapshot_time = client.binding().snapshot_time;
    let budget = crate::budget::HydrationBudget::new(config.hydration_budget_bytes);
    let mut inodes = InodeTable::new(root);
    inodes.set_snapshot(client.tree_snapshot());
    // The numbers a previous process handed out, before any new one is issued.
    inodes.seed(&overlay.entries());
    Arc::new(Gfs {
      pinned: RwLock::new(Arc::new(Pinned {
        client,
        overlay,
        snapshot_time,
        listings: crate::listing::ListingCache::new(
          config.listing_cache_dirs,
          config.listing_cache_entries,
        ),
        prefetch: crate::prefetch::Prefetcher::new(config.walk_prefetch_threshold),
        generation: next_pin_generation(),
      })),
      git,
      cache,
      config,
      owner: Ownership::current(),
      inodes: gfs_types::latency::TimedMutex::new(inodes),
      dirs: Mutex::new(HashMap::new()),
      listing_states: Mutex::new(ListingStates::default()),
      walkers: Mutex::new(Walkers::default()),
      files: Mutex::new(HashMap::new()),
      next_handle: AtomicU64::new(1),
      negatives: Mutex::new(NegativeNames::default()),
      notifier: std::sync::OnceLock::new(),
      stats: Arc::new(Mutex::new(FsStats::default())),
      budget: Arc::new(budget),
      passthrough: AtomicU8::new(PASSTHROUGH_UNAVAILABLE),
      backings: Mutex::new(BackingCache::default()),
      writers: Mutex::new(HashMap::new()),
      writer_count: AtomicUsize::new(0),
      zero_message: AtomicBool::new(false),
      zero_message_dirs: AtomicBool::new(false),
      unopened: Mutex::new(DescriptorLru::default()),
      parked: Mutex::new(ParkedGit::default()),
      deferred: Mutex::new(DeferredContent::default()),
      candidates: Mutex::new(Vec::new()),
      trace: Arc::default(),
      _alive: Alive::new(),
    })
  }

  /// Whether the kernel was told this filesystem has no `open` (resolved at
  /// `init`; see [`ZeroMessageOpen`]).
  pub fn zero_message_open(&self) -> bool {
    self.zero_message.load(Ordering::Relaxed)
  }

  /// Whether `opendir` answers `ENOSYS` as well (see
  /// [`FsConfig::zero_message_opendir`]).
  pub fn zero_message_dirs(&self) -> bool {
    self.zero_message_dirs.load(Ordering::Relaxed)
  }

  /// What the zero-message paths hold right now: cached descriptors, parked
  /// `.git` victims, and content files kept past their rows.
  pub fn unopened_state(&self) -> (usize, usize, usize) {
    (
      self.unopened.lock().expect("unopened descriptors").entries.len(),
      self.parked.lock().expect("parked descriptors").files.len(),
      self.deferred.lock().expect("deferred content").ids.len(),
    )
  }

  /// A descriptor on overlay content `id` for inode `ino`, from the cache or
  /// opened now. Read-write: content files are the daemon's own.
  fn content_descriptor(&self, ino: u64, id: u64) -> Result<Arc<std::fs::File>, Errno> {
    if let Some(file) = self
      .unopened
      .lock()
      .expect("unopened descriptors")
      .get(ino, Backed::Content(id), true)
    {
      return Ok(file);
    }
    let file = Arc::new(
      self
        .overlay()
        .content_store()
        .open_write(id)
        .map_err(|e| errno_of_overlay(&e))?,
    );
    self
      .unopened
      .lock()
      .expect("unopened descriptors")
      .insert(ino, Backed::Content(id), true, Arc::clone(&file));
    Ok(file)
  }

  /// A descriptor on the real `.git` file behind `record`: the one parked on
  /// the inode when its name was taken, else the cache's, else opened by
  /// path. Never the file at the path when the path now names another inode
  /// -- that would serve the replacement's bytes to a reader of the original.
  fn git_descriptor(&self, record: &Record, write: bool) -> Result<Arc<std::fs::File>, Errno> {
    if let Some(file) = self.parked.lock().expect("parked descriptors").get(record.ino) {
      return Ok(file);
    }
    let named = self.inodes.lock().expect("inode table").ino_of_path(&record.path);
    if named != Some(record.ino) {
      return Err(Errno::ESTALE);
    }
    if let Some(file) = self
      .unopened
      .lock()
      .expect("unopened descriptors")
      .get(record.ino, Backed::Git, write)
    {
      return Ok(file);
    }
    let rel = git_rel(&record.path).ok_or(Errno::ESTALE)?;
    let real = self.git.real(rel);
    // Read-write when the file allows it, so one descriptor serves both; a
    // loose object or a pack is 0444 and is only ever read.
    let (file, writable) = match std::fs::OpenOptions::new().read(true).write(true).open(&real) {
      Ok(file) => (file, true),
      Err(_) if !write => (std::fs::File::open(&real).map_err(|e| errno_io(&e))?, false),
      Err(e) => return Err(errno_io(&e)),
    };
    let file = Arc::new(file);
    self
      .unopened
      .lock()
      .expect("unopened descriptors")
      .insert(record.ino, Backed::Git, writable, Arc::clone(&file));
    Ok(file)
  }

  /// The inode the kernel holds at `path` in `.git`, when a rename or unlink
  /// is about to take its name: the descriptor to park on it, from the cache
  /// if there is one (`None` for the file means: open it before the
  /// operation). Only regular files; only under zero-message open, where
  /// nothing else would keep the original reachable.
  fn git_victim(&self, path: &BytePath) -> Option<(u64, Option<Arc<std::fs::File>>)> {
    if !self.zero_message_open() {
      return None;
    }
    let ino = {
      let table = self.inodes.lock().expect("inode table");
      let ino = table.ino_of_path(path)?;
      let record = table.get(ino)?;
      if !(table.is_held(ino) && record.node.is_git() && record.node.is_regular_file()) {
        return None;
      }
      ino
    };
    let cached = match self.unopened.lock().expect("unopened descriptors").remove(ino) {
      Some((Backed::Git, file)) => Some(file),
      _ => None,
    };
    Some((ino, cached))
  }

  fn park_git(&self, ino: u64, file: Arc<std::fs::File>) {
    self.parked.lock().expect("parked descriptors").park(ino, file);
  }

  /// The kernel let go of an inode: drop what was kept for it. Its written
  /// row is settled, its cached and parked descriptors close, and content no
  /// row names any more is removed once no other live inode reads it.
  fn forgotten(&self, record: Record) {
    self.unopened.lock().expect("unopened descriptors").remove(record.ino);
    self.parked.lock().expect("parked descriptors").remove(record.ino);
    let Node::Overlay(entry) = &record.node else {
      return;
    };
    let Some(id) = entry.content.local_id() else {
      return;
    };
    let overlay = self.overlay();
    match overlay.settle_one(id) {
      Ok(settled) => self.note_settled(settled),
      Err(e) => tracing::warn!(error = %e, "settling a written row at forget failed"),
    }
    let release = {
      let mut deferred = self.deferred.lock().expect("deferred content");
      let held = self.inodes.lock().expect("inode table").holds_content(id);
      !held && deferred.take(id)
    };
    if release {
      let _ = overlay.content_store().remove(id);
    }
  }

  /// Decide what happens to content files the overlay released: kept while
  /// a live inode reads them, removed otherwise.
  fn reap_released(&self) {
    let overlay = self.overlay();
    let released = overlay.take_released();
    if released.is_empty() {
      return;
    }
    let mut doomed = Vec::new();
    {
      let mut deferred = self.deferred.lock().expect("deferred content");
      let table = self.inodes.lock().expect("inode table");
      for id in released {
        if table.holds_content(id) {
          doomed.extend(deferred.keep(id));
        } else {
          doomed.push(id);
        }
      }
    }
    if doomed.len() <= 64 {
      for id in doomed {
        let _ = overlay.content_store().remove(id);
      }
      return;
    }
    // A re-pin after a checkout releases tens of thousands: off the caller.
    let store = overlay.content_store().clone();
    let _ = std::thread::Builder::new()
      .name("gfs-content-release".to_owned())
      .spawn(move || {
        for id in doomed {
          let _ = store.remove(id);
        }
      });
  }

  /// Commit the rows writes moved ahead of the journal, for a consumer of
  /// the journal (status, commit, export, fsmonitor, a re-pin). Every row is
  /// already right in memory; this is what makes it durable without an
  /// `fsync` or a `release`.
  ///
  /// The settled rows are offered to [`Gfs::reference_base_later`] in the
  /// background, as `release` offered them: the fsmonitor answer does not
  /// depend on them, and after a checkout the hashing is seconds.
  pub async fn settle_journal(self: &Arc<Self>) {
    self.settle_rows().await;
    let candidates = std::mem::take(&mut *self.candidates.lock().expect("reference candidates"));
    for entry in candidates {
      self.reference_base_later(entry);
    }
  }

  /// [`Gfs::settle_journal`], waiting for the offers: for a consumer that
  /// compares rows with a commit (status, a commit plan, a switch's carry
  /// plan), which must see a file written back to its base's bytes as the
  /// reference `release` would have made it.
  pub async fn settle_and_reference(self: &Arc<Self>) {
    self.settle_rows().await;
    self.offer_settled().await;
  }

  async fn settle_rows(&self) {
    let overlay = self.overlay();
    match tokio::task::spawn_blocking(move || overlay.settle()).await {
      Ok(Ok(settled)) => self.note_settled(settled),
      Ok(Err(e)) => tracing::warn!(error = %e, "settling written rows failed"),
      Err(e) => tracing::warn!("the settle task failed: {e}"),
    }
  }

  /// One pass of the periodic sweep: settle written rows, offer each to
  /// [`Gfs::reference_base_later`] (what `release` did for a written file),
  /// and reap released content.
  /// The periodic sweep, every [`SETTLE_INTERVAL`] while the filesystem
  /// lives, on a mount whose kernel sends no `release`: the bound on how far
  /// the journal can fall behind the content files, and the trigger for
  /// [`Gfs::reference_base_later`] that `release` was.
  pub async fn run_settle_sweep(fs: std::sync::Weak<Gfs>) {
    let mut ticks = tokio::time::interval(SETTLE_INTERVAL);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticks.tick().await;
    loop {
      ticks.tick().await;
      let Some(fs) = fs.upgrade() else {
        return;
      };
      if fs.zero_message_open() {
        fs.sweep().await;
      }
    }
  }

  async fn sweep(self: &Arc<Self>) {
    self.settle_and_reference().await;
    self.reap_released();
  }

  /// Sweep the inode table's unused names every [`NAME_SWEEP_INTERVAL`]
  /// while the filesystem lives.
  pub async fn run_name_sweep(fs: std::sync::Weak<Gfs>) {
    let mut ticks = tokio::time::interval(NAME_SWEEP_INTERVAL);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticks.tick().await;
    loop {
      ticks.tick().await;
      let Some(fs) = fs.upgrade() else {
        return;
      };
      if let Err(e) = tokio::task::spawn_blocking(move || fs.sweep_names()).await {
        tracing::warn!("the name sweep failed: {e}");
      }
    }
  }

  /// One name sweep: plan under the inode table's lock, then drop in
  /// batches of [`NAME_SWEEP_BATCH`], letting requests in between. Returns
  /// the names dropped.
  pub fn sweep_names(&self) -> usize {
    let started = std::time::Instant::now();
    let plan = self.inodes.lock().expect("inode table").plan_sweep();
    if plan.is_empty() {
      return 0;
    }
    let mut dropped = 0;
    for batch in plan.chunks(NAME_SWEEP_BATCH) {
      dropped += self.inodes.lock().expect("inode table").drop_idle(batch);
    }
    let (pages, named) = {
      let mut table = self.inodes.lock().expect("inode table");
      (table.compact(), table.assigned())
    };
    self.bump(|s| s.names_swept += dropped as u64);
    tracing::info!(
      dropped,
      pages,
      named,
      ms = started.elapsed().as_millis() as u64,
      "swept unused inode names"
    );
    dropped
  }

  /// The daemon created, rewrote or removed `path` under the mount without
  /// going through the kernel. Returns the entry to invalidate -- whether the
  /// kernel holds the name as present or as absent -- with a held regular
  /// file's record on a new generation, so the kernel replaces the inode
  /// rather than trusting the size it cached (writeback cache, see
  /// `Record::generation`).
  pub fn behind_kernel(&self, path: &BytePath) -> Option<crate::inode::StaleEntry> {
    let stale = self
      .inodes
      .lock()
      .expect("inode table")
      .behind_kernel(path)?;
    // A cached descriptor may hold the file the rewrite replaced.
    if let Some(ino) = stale.ino {
      self
        .unopened
        .lock()
        .expect("unopened descriptors")
        .remove(ino);
    }
    Some(stale)
  }

  /// Hand the filesystem the connection's notifier, once the session exists.
  pub fn set_notifier(&self, notifier: fuser::Notifier) {
    let _ = self.notifier.set(notifier);
  }

  /// The epoch a merged-view lookup resolves under: read *before* the
  /// lookup reads the pin, so an absence resolved against a commit a re-pin
  /// has since replaced is never cached (see [`Gfs::negative_ttl_for`]).
  fn negative_epoch(&self) -> u64 {
    self.negatives.lock().expect("negative names").epoch
  }

  /// The TTL for a merged-view absence of `name` under `parent`, resolved
  /// in `epoch`: the long one, with the name recorded for the next re-pin to
  /// invalidate, unless a re-pin started since the lookup began -- then
  /// zero, because the re-pin's invalidation may already have run and the
  /// answer may describe the old commit.
  ///
  /// Recorded before the reply is sent, which is what makes the race with a
  /// re-pin's invalidation safe: the kernel holds the parent directory's
  /// lock across a lookup until it has the reply, and
  /// `FUSE_NOTIFY_INVAL_ENTRY` takes the same lock, so an invalidation of a
  /// recorded name always lands after the dentry it targets exists.
  fn negative_ttl_for(&self, epoch: u64, parent: u64, name: &[u8]) -> Duration {
    let flushed = {
      let mut negatives = self.negatives.lock().expect("negative names");
      if negatives.epoch != epoch {
        return Duration::ZERO;
      }
      let full = negatives.names.len() >= NEGATIVE_NAMES_CAP;
      let flushed = full.then(|| std::mem::take(&mut negatives.names));
      negatives.names.insert((parent, name.into()));
      flushed
    };
    if let Some(names) = flushed {
      // Bounded memory: past the cap, every recorded absence is invalidated
      // now (the kernel re-asks each once) and the record starts over. Off
      // the FUSE threads, as every invalidation must be.
      match self.notifier.get().cloned() {
        Some(notifier) => {
          let entries = names
            .into_iter()
            .map(|(parent, name)| crate::inode::StaleEntry {
              parent,
              name: name.into_vec(),
              ino: None,
            })
            .collect();
          std::thread::Builder::new()
            .name("gfs-negative-flush".to_owned())
            .spawn(move || send_invalidations(&notifier, entries))
            .ok();
        }
        // No session: nothing can be holding these.
        None => {}
      }
    }
    self.config.negative_ttl
  }

  /// Whether the kernel is serving opens from backing files on this mount.
  pub fn passthrough_active(&self) -> bool {
    self.passthrough.load(Ordering::Relaxed) == PASSTHROUGH_ACTIVE
  }

  /// The commit this mount is currently looking at, as one consistent value.
  pub fn pinned(&self) -> Arc<Pinned> {
    Arc::clone(&self.pinned.read().expect("pinned commit"))
  }

  /// A thread started listing a directory (see [`Walkers`]): if it reads
  /// what it lists, its base files are what it reads next.
  fn note_listing(&self, thread: u32, state: &DirState) {
    let dir = entry_hash_base(state.path.as_bytes());
    let files = state
      .children
      .iter()
      .filter(|child| child.file_type() != fuser::FileType::Directory)
      .count();
    let walking = self.walkers.lock().expect("walkers").listed(
      thread,
      dir,
      u32::try_from(files).unwrap_or(u32::MAX),
    );
    let client = self.client();
    if !walking.reads || !client.serves_blobs_in_memory() {
      return;
    }
    let blobs: Vec<ObjectId> = state
      .children
      .iter()
      .filter_map(|child| match child {
        Child::Base(entry)
          if matches!(entry.kind, EntryKind::Regular | EntryKind::Executable)
            && entry.size <= crate::local::PREFETCH_MAX_FILE_BYTES =>
        {
          Some(entry.oid.clone())
        }
        _ => None,
      })
      .collect();
    if blobs.is_empty() {
      return;
    }
    self.bump(|s| {
      s.content_prefetches += 1;
      s.prefetched_blobs += blobs.len() as u64;
    });
    client.prefetch_blobs(blobs);
  }

  /// A thread looked up a file (not a directory: descending is what every
  /// walker does, stat-ing what it found is not) in `dir`: if it listed
  /// `dir` lately, it is walking what it lists (see [`Walkers`]).
  fn note_lookup(&self, thread: u32, dir: &BytePath) {
    let dir = entry_hash_base(dir.as_bytes());
    self.walkers.lock().expect("walkers").looked_up(thread, dir);
  }

  /// Whether a `readdirplus` reply to this thread carries attributes and
  /// kernel entries, or plain dirents (see [`GfsFilesystem::readdirplus`]).
  fn readdirplus_full(&self, thread: u32) -> bool {
    self.walkers.lock().expect("walkers").walking(thread).stats
  }

  /// What a kept listing state must have been built from to be current.
  fn listing_key(&self) -> ListingKey {
    let pinned = self.pinned();
    (pinned.generation, pinned.overlay.sequence())
  }

  /// Look at a different commit, without ending the mount.
  ///
  /// This is `gfs switch`, and the shape is the one `git switch` has: the
  /// working tree a job is standing in changes underneath it, and the path it is
  /// standing in does not. Returns the kernel dentries the caller must now
  /// invalidate: every name the kernel may hold, and every name the merged
  /// view answered as absent since the last re-pin (the new commit may have
  /// it) -- see [`InodeTable::repin`] for why the caller does that rather
  /// than this.
  ///
  /// Open descriptors are deliberately untouched. A `FileState` holds an open
  /// handle on a materialized cache file or an overlay content file, so a
  /// descriptor obtained before the re-pin goes on reading the bytes it opened,
  /// owing nothing to the old commit's lease. That is what `git switch` leaves
  /// behind too: replacing a file does not reach into a reader's descriptor.
  pub fn repin(
    &self,
    client: Arc<dyn SnapshotSource>,
    overlay: Arc<Overlay>,
    snapshot_time: Timestamp,
    root: TreeEntryInfo,
  ) -> Vec<crate::inode::StaleEntry> {
    // Assembled here rather than by the caller so the listing cache is always
    // born empty and sized from this mount's config.
    let pinned = Pinned {
      client,
      overlay,
      snapshot_time,
      listings: crate::listing::ListingCache::new(
        self.config.listing_cache_dirs,
        self.config.listing_cache_entries,
      ),
      prefetch: crate::prefetch::Prefetcher::new(self.config.walk_prefetch_threshold),
      generation: next_pin_generation(),
    };
    // The inode table first, and under both locks, so no lookup can resolve
    // against the new commit and then be recorded against the old root.
    let mut stale = {
      let mut inodes = self.inodes.lock().expect("inode table");
      let mut slot = self.pinned.write().expect("pinned commit");
      inodes.seed(&pinned.overlay.entries());
      let snapshot = pinned.client.tree_snapshot();
      *slot = Arc::new(pinned);
      inodes.repin(root, snapshot)
    };
    // Every absence the kernel may cache, taken *after* the swap: a lookup
    // that resolved against the old commit either recorded its name before
    // this (and it is invalidated with the rest) or finds the epoch moved
    // and is not cached at all.
    let negatives = {
      let mut negatives = self.negatives.lock().expect("negative names");
      negatives.epoch += 1;
      std::mem::take(&mut negatives.names)
    };
    stale.extend(
      negatives
        .into_iter()
        .map(|(parent, name)| crate::inode::StaleEntry {
          parent,
          name: name.into_vec(),
          ino: None,
        }),
    );
    // The re-seed replaced `.git` files behind every cached descriptor, and
    // the rebind released the content no carried row keeps.
    self.unopened.lock().expect("unopened descriptors").clear();
    self.reap_released();
    stale
  }

  pub fn stats(&self) -> FsStats {
    *self.stats.lock().expect("fs stats")
  }

  /// What the hydration budget has admitted and refused.
  pub fn budget_report(&self) -> crate::budget::BudgetReport {
    self.budget.report()
  }

  /// The stable sanitized time every base entry reports.
  pub fn snapshot_time(&self) -> Timestamp {
    self.pinned().snapshot_time
  }

  pub fn cache_stats(&self) -> CacheStats {
    self.cache.stats()
  }

  /// The snapshot client, for callers that search rather than read files.
  ///
  /// Handed out rather than duplicated because the client holds the *mount
  /// capability*, which is refreshed by every heartbeat renewal. A second client
  /// built for search would hold a copy that goes stale, and its first read
  /// after a force push -- the exact moment a mount must not break -- would fail.
  pub fn client(&self) -> Arc<dyn SnapshotSource> {
    Arc::clone(&self.pinned().client)
  }

  pub fn overlay(&self) -> Arc<Overlay> {
    Arc::clone(&self.pinned().overlay)
  }

  /// The `.git` passthrough, for the daemon's odb attribution report.
  pub fn git(&self) -> &Arc<GitPassthrough> {
    &self.git
  }

  /// Live inodes and named numbers. Reported by `gfs inspect`.
  pub fn inode_counts(&self) -> (usize, usize) {
    let table = self.inodes.lock().expect("inode table");
    (table.live(), table.assigned())
  }

  /// The inode table's heap, estimated (see [`InodeTable::heap_bytes`]).
  pub fn inode_table_bytes(&self) -> usize {
    self.inodes.lock().expect("inode table").heap_bytes()
  }

  /// Absent names recorded for the kernel's negative dentries.
  pub fn negative_names(&self) -> usize {
    self.negatives.lock().expect("negative names").names.len()
  }

  /// Directories and entries the current pin's listing cache holds.
  pub fn listing_counts(&self) -> (usize, usize) {
    self.pinned().listings.size()
  }

  /// Open file and directory handles.
  ///
  /// `gfs refresh` reads this: PLAN.md M2.1 requires the old mount generation
  /// and its lease to survive until every handle opened through it has closed,
  /// so that no reader ever observes a mixture of two generations.
  pub fn open_handles(&self) -> usize {
    self.files.lock().expect("file handles").len() + self.dirs.lock().expect("dir handles").len()
  }

  fn bump(&self, f: impl FnOnce(&mut FsStats)) {
    f(&mut self.stats.lock().expect("fs stats"));
  }

  fn attr(&self, record: &Record) -> FileAttr {
    let mut attr = attr_of(record, self.snapshot_time(), self.owner);
    // The root is the one directory with no journal row to carry its times (see
    // `Overlay::touch_root`), so they are applied here instead. Skipping this
    // is what left a workspace whose root reported the pinned commit's snapshot
    // time however many files a job created in it — and Git's untracked cache
    // keys a directory's extent on exactly that stat data.
    if record.path.is_empty() {
      if let Some((mtime, ctime)) = self.overlay().root_times() {
        attr.mtime = crate::attr::to_system_time(mtime);
        attr.ctime = crate::attr::to_system_time(ctime);
        attr.atime = attr.mtime;
      }
    }
    // A file the kernel is writing directly has a size the journal row does
    // not know yet; the content file does.
    if let Node::Overlay(entry) = &record.node {
      if entry.content.local_id().is_some() {
        if let Some(file) = self.writer_file(record.ino) {
          if let Ok(meta) = file.metadata() {
            attr.size = meta.len();
            attr.blocks = meta.len().div_ceil(512);
            if let Ok(mtime) = meta.modified() {
              attr.mtime = mtime;
            }
            attr.ctime = std::time::UNIX_EPOCH
              + Duration::new(meta.ctime().max(0) as u64, meta.ctime_nsec() as u32);
          }
        }
      }
    }
    attr
  }

  /// Every wait for the inode table's lock, which nearly every request takes.
  pub fn inode_lock_waits(&self) -> &gfs_types::latency::Latency {
    self.inodes.waits()
  }

  /// The inode's current path, for the operation log.
  pub fn path_of(&self, ino: u64) -> Option<BytePath> {
    self.record(ino).map(|record| record.path)
  }

  fn record(&self, ino: u64) -> Option<Record> {
    self.inodes.lock().expect("inode table").get(ino)
  }

  /// The number the inode table will report for a path, assigned now.
  ///
  /// Taken before the journal row is written so the row can record it: a row
  /// whose number disagreed with the live table would make the path change
  /// identity after a daemon restart for no reason.
  pub(crate) fn number_for(&self, path: &BytePath) -> u64 {
    self
      .inodes
      .lock()
      .expect("inode table")
      .number_for_path(path)
  }

  fn new_handle(&self) -> u64 {
    self.next_handle.fetch_add(1, Ordering::Relaxed)
  }

  /// Run blocking overlay work off the event loop. See the module docs.
  async fn blocking<T, F>(&self, f: F) -> Result<T, OverlayError>
  where
    F: FnOnce() -> Result<T, OverlayError> + Send + 'static,
    T: Send + 'static,
  {
    if self.config.dispatch == Dispatch::AllInline {
      return f();
    }
    match tokio::task::spawn_blocking(f).await {
      Ok(result) => result,
      Err(e) => Err(OverlayError::io(format!("the overlay task failed: {e}"))),
    }
  }

  /// Run an overlay mutation: on the pool under [`Dispatch::Pool`], on the
  /// calling thread otherwise. See [`Dispatch`] for the trade.
  async fn mutation<T, F>(&self, f: F) -> Result<T, OverlayError>
  where
    F: FnOnce() -> Result<T, OverlayError> + Send + 'static,
    T: Send + 'static,
  {
    if self.config.dispatch != Dispatch::Pool {
      return f();
    }
    match tokio::task::spawn_blocking(f).await {
      Ok(result) => result,
      Err(e) => Err(OverlayError::io(format!("the overlay task failed: {e}"))),
    }
  }

  /// Retry a retryable service failure.
  ///
  /// Bounded and short. The mount is in a job with a deadline, and a read that
  /// hangs behind an unbounded retry is worse for the job than a read that fails:
  /// ADR 0006's failure policy makes an uncached read during a server outage a
  /// retryable `EIO`, not an indefinite stall.
  async fn retrying<T, F, Fut>(&self, mut operation: F) -> Result<T, GfsError>
  where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, GfsError>>,
  {
    let mut delay = Duration::from_millis(20);
    let mut attempt = 1;
    loop {
      match operation().await {
        Ok(value) => return Ok(value),
        Err(e) if e.is_retryable() && attempt < self.config.attempts => {
          tokio::time::sleep(delay).await;
          delay *= 2;
          attempt += 1;
        }
        Err(e) => return Err(e),
      }
    }
  }

  /// One base lookup, with retries and accounting.
  ///
  /// This reaches the server. Metadata questions go through [`Gfs::base_node`]
  /// and the listing cache instead; what is left here is the root (which has
  /// no parent listing) and [`Gfs::open_blob`]'s ticket request, because a
  /// blob ticket is short-lived authorization state, not metadata.
  async fn base_entry(
    &self,
    path: &BytePath,
    want_ticket: bool,
  ) -> Result<Option<TreeEntryInfo>, GfsError> {
    path.validate()?;
    self.bump(|s| s.metadata_requests += 1);
    let client = self.client();
    self.retrying(|| client.get_entry(path, want_ticket)).await
  }

  /// The complete base listing of a directory: cached, or paged to the end
  /// and then cached.
  ///
  /// The pinned commit is immutable, so a complete listing is the permanent
  /// answer to every metadata question about its directory — children,
  /// attributes, and definitive negatives. See [`crate::listing`] for the
  /// lifetime and bounds.
  async fn base_listing(&self, dir: &BytePath) -> Result<Arc<Listing>, GfsError> {
    // One `Pinned` for the whole operation: the client that fetches and the
    // cache that stores must belong to the same generation.
    let pinned = self.pinned();
    if let Some(listing) = pinned.listings.get(dir) {
      self.bump(|s| s.listing_hits += 1);
      return Ok(listing);
    }
    // The whole tree is on hand: a listing is a copy out of it, cheaper to
    // make again than to keep -- the snapshot is the cache.
    if let Some(snapshot) = pinned.client.tree_snapshot() {
      return Ok(Arc::new(Listing::new(snapshot.list(dir)?)));
    }

    // A recursive fetch may already be on its way to this directory. Waiting for
    // it is the whole point: the walk that missed here will ask for thousands
    // more directories, and one traversal answers all of them.
    if let Some(listing) = crate::prefetch::await_subtree(&pinned, dir).await {
      self.bump(|s| s.listing_hits += 1);
      return Ok(listing);
    }

    // Not covered, so this miss is evidence in its own right.
    if self.config.walk_prefetch_threshold > 0 {
      if let Some(root) = pinned.prefetch.note_listing_miss(dir) {
        crate::prefetch::spawn_subtree(
          Arc::clone(&pinned),
          root,
          self.prefetch_limits(),
          Arc::clone(&self.stats),
        );
      }
    }

    let client = Arc::clone(&pinned.client);
    let mut entries = Vec::new();
    let mut token = Vec::new();
    loop {
      let page = self
        .retrying(|| {
          client.list_directory(dir, token.clone(), self.config.directory_page_size, false)
        })
        .await?;
      self.bump(|s| s.directory_pages += 1);
      entries.extend(page.entries);
      if page.next_page_token.is_empty() {
        break;
      }
      token = page.next_page_token;
    }
    let listing = Arc::new(Listing::new(entries));
    pinned.listings.insert(dir, Arc::clone(&listing));
    Ok(listing)
  }

  /// One base entry, answered from its parent's cached listing.
  ///
  /// A cold deep lookup pays one listing per ancestor — the count the
  /// kernel's component walk forces anyway — and every later question about
  /// those directories, including the absence of any name they lack, is
  /// answered without the server.
  async fn base_node(&self, path: &BytePath) -> Result<Option<TreeEntryInfo>, GfsError> {
    path.validate()?;
    if let Some(snapshot) = self.pinned().client.tree_snapshot() {
      return Ok(snapshot.info_at(path));
    }
    let Some(name) = path.file_name().map(<[u8]>::to_vec) else {
      // The root has no parent listing; its entry came with the pin.
      return self.base_entry(path, false).await;
    };
    let listing = self.base_listing(&parent_of(path)).await?;
    Ok(listing.get(&name).cloned())
  }

  /// Resolve a path across all three worlds. The single place the order lives.
  async fn resolve_path(&self, path: &BytePath) -> Result<Resolved, GfsError> {
    match self.pinned().overlay.resolve(path) {
      Resolution::Overlay(entry) => {
        let base = entry.base.clone();
        Ok(Resolved {
          node: Some(Node::Overlay(entry)),
          base,
        })
      }
      // Deleted or masked. The base is *not* consulted -- that is the whole point
      // of a whiteout -- but the row still remembers what it hid, which is what a
      // re-creation at the same path needs in order to be reported as a
      // replacement rather than an addition.
      Resolution::Absent => Ok(Resolved {
        node: None,
        base: self.pinned().overlay.get(path).and_then(|entry| entry.base),
      }),
      Resolution::Base => {
        let entry = self.base_node(path).await?;
        let base = entry.as_ref().and_then(base_facts);
        Ok(Resolved {
          node: entry.map(Node::Base),
          base,
        })
      }
    }
  }

  /// Whether a lookup goes to the `.git` passthrough or the projection.
  ///
  /// True for the root's `.git` entry and for anything under a git or odb
  /// parent. Everything else is the merged overlay-over-base view.
  fn routes_to_git(parent: &Record, name: &[u8]) -> bool {
    (parent.ino == ROOT_INO && name == GIT_DIR_NAME.as_bytes())
      || parent.node.is_git()
      || parent.node.is_odb()
  }

  /// Resolve one name inside the git subtree, and pick the negative TTL the
  /// caller must use when the answer is "absent".
  ///
  /// The stat runs on a blocking worker: it is local disk, but ADR 0003's rule
  /// is checked in one place and this keeps it checkable.
  async fn lookup_git(&self, path: &BytePath) -> Result<Option<Node>, fuser::Errno> {
    let Some(rel) = git_rel(path) else {
      return Err(fuser::Errno::ENOENT);
    };
    // The projection boundary: `.git/gfs/objects` and everything below it is
    // the manifest's tree, never the disk — the on-disk `gfs/` has no
    // `objects`, and a real one would be skipped rather than merged.
    if let Some(orel) = odb_rel(rel) {
      return Ok(self.git.odb_node(orel).map(Node::Odb));
    }
    let git = Arc::clone(&self.git);
    let rel = rel.to_vec();
    let stat = tokio::task::spawn_blocking(move || git.stat(&rel))
      .await
      .map_err(|_| fuser::Errno::EIO)?;
    match stat {
      Ok(meta) => Ok(Some(Node::Git(meta))),
      Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
      Err(e) => Err(errno_io(&e)),
    }
  }

  /// The negative-entry TTL for an absent name under a git-subtree parent.
  fn git_negative_ttl(&self, parent_rel: &[u8]) -> Duration {
    if in_object_namespace(parent_rel) {
      self.config.object_negative_ttl
    } else if in_state_dir(parent_rel) {
      // The overlay's journal sidecars and content files come and go behind
      // the kernel with every commit; nobody probes for them.
      self.config.git_state_ttl
    } else {
      // Every name the daemon creates here is invalidated by its writer
      // (`Mount::invalidate_git`); everything else is Git's, through the
      // kernel.
      self.config.negative_ttl
    }
  }

  /// The TTL for a `.git` entry and its attributes: short in the state
  /// directory, which the daemon writes behind the kernel without saying so,
  /// long everywhere else, where every daemon write is invalidated.
  fn git_ttl(&self, path: &BytePath) -> Duration {
    if git_rel(path).is_some_and(in_state_dir) {
      self.config.git_state_ttl
    } else {
      self.config.git_ttl
    }
  }

  /// Resolve one name under a parent in the merged view.
  async fn lookup_child(&self, parent: &Record, name: &[u8]) -> Result<Option<Node>, GfsError> {
    Ok(self.resolve_path(&parent.path.join(name)).await?.node)
  }

  /// What the pinned base holds at a directory that is about to be mutated in.
  ///
  /// Taken from the parent's own record rather than fetched: the kernel resolved
  /// the parent inode before issuing the mutation, so the answer is already here.
  fn parent_base(parent: &Record) -> Option<BaseFacts> {
    match &parent.node {
      Node::Base(entry) => base_facts(entry),
      // The overlay resolves the parent itself in that case, so the value is
      // unused -- but a wrong value would be worse than an absent one.
      Node::Overlay(_) | Node::Git(_) | Node::Odb(_) => None,
    }
  }

  /// Every name the base has in a directory.
  async fn base_child_names(&self, dir: &BytePath) -> Result<Vec<Vec<u8>>, GfsError> {
    if self.pinned().overlay.masks_base(dir) {
      return Ok(Vec::new());
    }
    let listing = self.base_listing(dir).await?;
    Ok(
      listing
        .entries()
        .iter()
        .map(|entry| entry.path.file_name().unwrap_or_default().to_vec())
        .collect(),
    )
  }

  /// Whether a directory is empty in the merged view.
  async fn merged_dir_is_empty(&self, dir: &BytePath) -> Result<bool, GfsError> {
    let names = self.base_child_names(dir).await?;
    Ok(self.pinned().overlay.merged_dir_is_empty(dir, &names))
  }

  /// Every base descendant of a directory, for a rename that has to materialize
  /// the subtree as metadata.
  ///
  /// Bounded by the overlay's own rename limit so that a `mv` of a monorepo root
  /// fails before it has fetched a million directory pages rather than after.
  async fn base_descendants(&self, dir: &BytePath) -> Result<Vec<BaseDescendant>, GfsError> {
    let mut out = Vec::new();
    if self.pinned().overlay.masks_base(dir) {
      return Ok(out);
    }
    let limit = self.pinned().overlay.config().max_rename_entries;
    let mut queue = vec![BytePath::root()];
    while let Some(relative) = queue.pop() {
      let absolute = if relative.is_empty() {
        dir.clone()
      } else {
        BytePath::new(join(dir.as_bytes(), relative.as_bytes()))
      };
      let listing = self.base_listing(&absolute).await?;
      for entry in listing.entries() {
        let name = entry.path.file_name().unwrap_or_default().to_vec();
        let child = BytePath::new(if relative.is_empty() {
          name
        } else {
          join(relative.as_bytes(), &name)
        });
        if entry.kind == EntryKind::Directory {
          queue.push(child.clone());
        }
        let Some(facts) = base_facts(entry) else {
          continue;
        };
        out.push(BaseDescendant {
          relative: child,
          facts,
          symlink_target: entry.symlink_target.clone(),
        });
        if out.len() > limit {
          return Err(GfsError::new(
            ErrorCode::ResourceLimit,
            format!(
              "renaming {} would move more than {limit} entries",
              dir.escaped()
            ),
          ));
        }
      }
    }
    Ok(out)
  }

  /// Resolve a directory's full merged listing into its handle state.
  ///
  /// Filled to completion on the first call: the base half is one cached
  /// listing (see [`Gfs::base_listing`]), so there are no pages left to
  /// stream, and a complete `children` is what keeps every child's offset
  /// fixed for the life of the handle.
  /// A directory's listing state, before anything is listed: what `opendir`
  /// stores behind a handle, and what a handle-less `readdir` builds.
  /// The listing state a `readdir` or `readdirplus` call reads from: its
  /// handle's, or under zero-message opendir the one kept from this
  /// listing's earlier calls, or a new one -- with the key to keep that one
  /// under once it is filled, when it is a merged-view directory.
  fn listing_state(
    &self,
    ino: u64,
    fh: u64,
  ) -> Result<(Arc<tokio::sync::Mutex<DirState>>, Option<ListingKey>), Errno> {
    if !(self.zero_message_dirs() && fh == 0) {
      let state = self.dirs.lock().expect("dir handles").get(&fh).cloned();
      return state.map(|state| (state, None)).ok_or(Errno::EBADF);
    }
    let key = self.listing_key();
    let kept = self
      .listing_states
      .lock()
      .expect("listing states")
      .get(ino, key);
    if let Some(state) = kept {
      return Ok((state, None));
    }
    let record = self.record(ino).ok_or(Errno::ESTALE)?;
    let state = self.dir_state(&record)?;
    let keep = matches!(record.node, Node::Base(_) | Node::Overlay(_)).then_some(key);
    Ok((Arc::new(tokio::sync::Mutex::new(state)), keep))
  }

  /// Keep a filled listing state for the listing's next calls, when
  /// [`Gfs::listing_state`] said it was worth keeping. Only states of base
  /// children alone (see [`ListingStates`]).
  fn keep_listing_state(
    &self,
    ino: u64,
    key: Option<ListingKey>,
    state: &DirState,
    state_arc: &Arc<tokio::sync::Mutex<DirState>>,
  ) {
    let Some(key) = key else {
      return;
    };
    if state.children.iter().all(|c| matches!(c, Child::Base(_))) {
      self
        .listing_states
        .lock()
        .expect("listing states")
        .insert(ino, key, Arc::clone(state_arc));
    }
  }

  fn dir_state(&self, record: &Record) -> Result<DirState, Errno> {
    let mut state = DirState {
      path: record.path.clone(),
      children: Vec::new(),
      cookies: Vec::new(),
      complete: false,
      git_pending: None,
    };
    match &record.node {
      Node::Git(meta) => {
        if !meta.is_dir() {
          return Err(Errno::ENOTDIR);
        }
        // The real listing is deferred to `fill_directory`, where it runs on
        // a blocking worker rather than on this event-loop thread.
        let rel = git_rel(&record.path)
          .map(<[u8]>::to_vec)
          .ok_or(Errno::ESTALE)?;
        state.git_pending = Some(rel);
      }
      Node::Odb(node) => {
        if !node.is_dir() {
          return Err(Errno::ENOTDIR);
        }
        // The projection's tree is interned in memory, so this is a map walk,
        // not disk.
        let rel = git_rel(&record.path)
          .and_then(odb_rel)
          .unwrap_or_default()
          .to_vec();
        state.children = self
          .git
          .odb_children(&rel)
          .into_iter()
          .map(|(name, node)| Child::Odb { name, node })
          .collect();
        state.complete = true;
      }
      // A created directory shadows the base; `fill_directory` checks the
      // mask itself before touching the base listing.
      Node::Overlay(entry) if entry.kind.is_dir() => {}
      Node::Overlay(_) => return Err(Errno::ENOTDIR),
      Node::Base(entry) => match entry.kind {
        // A submodule is an empty directory that lists successfully rather than
        // erroring, which is what DESIGN.md section 8.2 specifies.
        EntryKind::Gitlink => state.complete = true,
        EntryKind::Directory => {
          // The root carries `.git` as its first child, so the offset of
          // every other entry stays the same no matter how the listing pages.
          // Appending it last would require exhausting the listing before the
          // first entry could be emitted. The meta is a placeholder a
          // directory always satisfies; lookup and getattr re-stat.
          if record.ino == ROOT_INO {
            let directory = self.git.root_kind() == fuser::FileType::Directory;
            state.children.push(Child::Git {
              name: GIT_DIR_NAME.as_bytes().to_vec(),
              meta: GitMeta {
                kind: self.git.root_kind(),
                size: 0,
                perm: if directory { 0o755 } else { 0o644 },
                nlink: if directory { 2 } else { 1 },
                mtime: std::time::UNIX_EPOCH,
                ctime: std::time::UNIX_EPOCH,
              },
            });
          }
        }
        _ => return Err(Errno::ENOTDIR),
      },
    }
    Ok(state)
  }

  async fn fill_directory(&self, state: &mut DirState) -> Result<(), GfsError> {
    // A passthrough directory lists once, from the real disk, on a blocking
    // worker. `.git` directories are small; there is nothing to page.
    if let Some(rel) = state.git_pending.take() {
      let git = Arc::clone(&self.git);
      let listing_rel = rel.clone();
      let listed = tokio::task::spawn_blocking(move || git.list(&listing_rel))
        .await
        .map_err(|e| GfsError::internal(format!("the git listing task failed: {e}")))?
        .map_err(|e| match e.kind() {
          std::io::ErrorKind::NotFound => GfsError::not_found("the git directory vanished"),
          _ => GfsError::internal(format!("listing a git directory: {e}")),
        })?;
      state.children = listed
        .into_iter()
        .map(|(name, meta)| Child::Git { name, meta })
        .collect();
      // The projection appears at `.git/gfs/objects` — injected as an Odb
      // child, so the record behind its inode routes to the projection and
      // never to a disk stat of a name the disk does not have.
      if self.git.has_projection() && rel == crate::passthrough::STATE_SUBDIR.as_bytes() {
        state.children.push(Child::Odb {
          name: b"objects".to_vec(),
          node: OdbNode::Dir,
        });
      }
      state.complete = true;
      // Compute and sort by stable cookies for readdir offsets, handling collisions.
      let children = std::mem::take(&mut state.children);
      let (sorted_children, cookies) = compute_and_sort_cookies_and_children(children);
      state.children = sorted_children;
      state.cookies = cookies;
    }
    if !state.complete {
      // The overlay's rows directly under this directory, present or
      // whiteout, in one query. With the base not masked here, no ancestor
      // hides or shadows anything, so a base child's fate is exactly its own
      // row: present replaces it, a whiteout hides it, none keeps it -- what
      // `Overlay::resolve` would say per child, without walking every
      // child's ancestors under the overlay lock.
      let overlay = Arc::clone(&self.pinned().overlay);
      let mut rows: HashMap<Vec<u8>, OverlayEntry> = overlay
        .children(&state.path)
        .into_iter()
        .map(|row| (row.name(), row))
        .collect();
      if !overlay.masks_base(&state.path) {
        let listing = self.base_listing(&state.path).await?;
        state.children.reserve(listing.entries().len());
        for entry in listing.entries() {
          let name = entry.path.file_name().unwrap_or_default();
          match rows.remove(name) {
            None => state.children.push(Child::Base(entry.clone())),
            Some(row) if row.present => state.children.push(Child::Overlay(Box::new(row))),
            Some(_) => {}
          }
        }
      }
      // Anything the overlay holds that the base never named, appended after
      // the base children. Always last, so a child's offset cannot move
      // between two `readdir` calls on one handle.
      let mut extra: Vec<OverlayEntry> = rows.into_values().filter(|row| row.present).collect();
      extra.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
      state
        .children
        .extend(extra.into_iter().map(|row| Child::Overlay(Box::new(row))));
      state.complete = true;
      // Compute and sort by stable cookies for readdir offsets, handling collisions.
      let children = std::mem::take(&mut state.children);
      let (sorted_children, cookies) = compute_and_sort_cookies_and_children(children);
      state.children = sorted_children;
      state.cookies = cookies;
    }
    Ok(())
  }

  /// The bounds every prefetch runs inside, from this mount's configuration.
  fn prefetch_limits(&self) -> crate::prefetch::PrefetchLimits {
    crate::prefetch::PrefetchLimits {
      tree_page_entries: self.config.tree_page_entries,
      tree_max_entries: self.config.tree_prefetch_max_entries,
      content_max_bytes: self.config.read_prefetch_max_bytes,
      content_max_file_bytes: self.config.read_prefetch_max_file_bytes,
      content_concurrency: self.config.read_prefetch_concurrency,
      budget_reserve_percent: self.config.prefetch_budget_reserve_percent,
    }
  }

  /// Note that a base file was read, and fetch the rest of its directory once
  /// enough of them have been.
  fn note_read(&self, path: &BytePath) {
    if self.config.read_prefetch_threshold == 0 {
      return;
    }
    let pinned = self.pinned();
    let Some(dir) = pinned
      .prefetch
      .note_read(path, self.config.read_prefetch_threshold)
    else {
      return;
    };
    crate::prefetch::spawn_content(
      Arc::clone(&pinned),
      dir,
      self.prefetch_limits(),
      Arc::clone(&self.cache),
      Arc::clone(&self.budget),
      Arc::clone(&self.stats),
    );
  }

  /// Open a base blob for reading, fetching and verifying it if the cache lacks
  /// it.
  ///
  /// The ticket is minted here rather than at lookup time. A blob ticket is
  /// short-lived authorization state (the server issues it for five minutes), so
  /// one attached to every metadata lookup would usually expire unused; and when
  /// the blob is already cached, no ticket -- and no round trip -- is needed at
  /// all, which is what makes a warm reopen free.
  /// A `read` with no handle, under zero-message open.
  ///
  /// The kernel opened the file without asking, so what `open` would have
  /// built is found here from the inode alone. Base bytes come from the same
  /// place `open` gets them (memory in local mode, the cache otherwise);
  /// overlay and `.git` files through [`Gfs::content_descriptor`] and
  /// [`Gfs::git_descriptor`]. The record is the inode's, not the path's: an
  /// unlinked or renamed-over file keeps reading the content it had.
  async fn read_unopened(
    &self,
    ino: u64,
    offset: u64,
    size: u32,
    thread: u32,
    reply: fuser::ReplyData,
  ) {
    let Some(record) = self.record(ino) else {
      return reply.error(Errno::ESTALE);
    };
    if offset == 0 && matches!(record.node, Node::Base(_)) {
      let dir = entry_hash_base(parent_of(&record.path).as_bytes());
      self.walkers.lock().expect("walkers").read(thread, dir);
    }
    let range = |len: usize| {
      let start = (offset as usize).min(len);
      let end = start.saturating_add(size as usize).min(len);
      self.bump(|s| {
        s.reads += 1;
        s.read_bytes += (end - start) as u64;
      });
      start..end
    };
    let base_oid = match &record.node {
      Node::Base(entry) if matches!(entry.kind, EntryKind::Regular | EntryKind::Executable) => {
        Some(entry.oid.clone())
      }
      Node::Overlay(entry) if entry.content.local_id().is_none() => {
        entry.content.base_oid().cloned()
      }
      _ => None,
    };
    let file = if let Some(oid) = base_oid {
      match self.open_blob(&blob_path(&record), &oid).await {
        Ok(OpenedBlob::Memory(bytes)) => return reply.data(&bytes[range(bytes.len())]),
        Ok(OpenedBlob::File(file)) => Arc::new(file),
        Err(e) => return reply.error(errno_of(&e)),
      }
    } else {
      match &record.node {
        Node::Overlay(entry) => {
          let Some(id) = entry.content.local_id() else {
            return reply.error(Errno::EIO);
          };
          match self.content_descriptor(ino, id) {
            Ok(file) => file,
            Err(errno) => return reply.error(errno),
          }
        }
        Node::Git(meta) if meta.kind == fuser::FileType::RegularFile => {
          match self.git_descriptor(&record, false) {
            Ok(file) => file,
            Err(errno) => return reply.error(errno),
          }
        }
        Node::Git(_) => return reply.error(Errno::EISDIR),
        Node::Odb(OdbNode::File { path, .. }) => {
          // The projection is read block-wise from the shared store, with or
          // without a handle.
          let Some(store) = self.git.store().cloned() else {
            return reply.error(Errno::EIO);
          };
          return match store.read(path, offset, size).await {
            Ok((bytes, cost)) => {
              self.git.counters().add(&cost);
              self.bump(|s| {
                s.reads += 1;
                s.read_bytes += bytes.len() as u64;
              });
              reply.data(&bytes)
            }
            Err(e) if e.code == ErrorCode::FailedPrecondition => reply.error(Errno::ESTALE),
            Err(_) => reply.error(Errno::EIO),
          };
        }
        _ => return reply.error(Errno::EIO),
      }
    };
    let mut buffer = vec![0u8; size as usize];
    match file.read_at(&mut buffer, offset) {
      Ok(read) => {
        self.bump(|s| {
          s.reads += 1;
          s.read_bytes += read as u64;
        });
        reply.data(&buffer[..read])
      }
      Err(e) => reply.error(errno_io(&e)),
    }
  }

  /// A `write` with no handle, under zero-message open: `.git` files are
  /// written in place, everything else is copied up (once) and written into
  /// its content file. The row's size and mtime move in memory and are
  /// settled lazily ([`Gfs::settle_journal`], `fsync`, `forget`, the sweep).
  async fn write_unopened(&self, ino: u64, offset: u64, data: &[u8], reply: fuser::ReplyWrite) {
    let Some(record) = self.record(ino) else {
      return reply.error(Errno::ESTALE);
    };

    // `.git` files are written directly with no overlay.
    if let Node::Git(meta) = &record.node {
      if meta.kind != fuser::FileType::RegularFile {
        return reply.error(Errno::EISDIR);
      }
      let file = match self.git_descriptor(&record, true) {
        Ok(file) => file,
        Err(errno) => return reply.error(errno),
      };
      let data = data.to_vec();
      match tokio::task::spawn_blocking(move || file.write_at(&data, offset)).await
      {
        Ok(Ok(n)) => {
          self.bump(|s| {
            s.writes += 1;
            s.written_bytes += n as u64;
          });
          reply.written(n as u32)
        }
        Ok(Err(e)) => {
          self.bump(|s| s.errors += 1);
          reply.error(errno_io(&e))
        }
        Err(_) => reply.error(Errno::EIO),
      }
      return;
    }

    // Projection is read-only.
    if record.node.is_odb() {
      return reply.error(Errno::EROFS);
    }

    // An inode whose name now belongs to another file -- unlinked, renamed
    // over -- writes into the content it reads, which no row names: copying
    // up by path would write into the file that took the name.
    if let Node::Overlay(entry) = &record.node {
      if let Some(id) = entry.content.local_id() {
        let named = self
          .overlay()
          .get(&record.path)
          .filter(|row| row.present)
          .and_then(|row| row.content.local_id());
        if named != Some(id) {
          let file = match self.content_descriptor(ino, id) {
            Ok(file) => file,
            Err(errno) => return reply.error(errno),
          };
          let overlay = self.overlay();
          let data = data.to_vec();
          return match self
            .mutation(move || overlay.write_content(id, &file, offset, &data))
            .await
          {
            Ok(written) => {
              self.bump(|s| {
                s.writes += 1;
                s.written_bytes += written as u64;
              });
              let grown = OverlayEntry {
                size: entry.size.max(offset.saturating_add(written as u64)),
                ..(**entry).clone()
              };
              self
                .inodes
                .lock()
                .expect("inode table")
                .refresh(ino, Node::Overlay(Box::new(grown)));
              reply.written(written as u32)
            }
            Err(e) => {
              self.bump(|s| s.errors += 1);
              reply.error(errno_of_overlay(&e))
            }
          };
        }
      }
    }

    // Handle base and overlay files via copy-up and overlay write.
    match self.copy_up(&record, false).await {
      Ok(entry) => {
        let Some(id) = entry.content.local_id() else {
          return reply.error(Errno::EIO);
        };
        let _claim = WriteClaim::new(self.overlay(), id);
        match self.content_descriptor(ino, id) {
          Ok(file) => {
            let overlay = self.overlay();
            let data = data.to_vec();
            match self
              .mutation(move || overlay.write_content(id, &file, offset, &data))
              .await
            {
              Ok(written) => {
                self.bump(|s| {
                  s.writes += 1;
                  s.written_bytes += written as u64;
                });
                // Update the record's size.
                if let Some(record) = self.record(ino) {
                  match self.overlay().get(&record.path) {
                    Some(entry) => {
                      self.republish(&record.path, entry);
                    }
                    None => {
                      if let Node::Overlay(entry) = &record.node {
                        let grown = OverlayEntry {
                          size: entry.size.max(offset.saturating_add(written as u64)),
                          ..(**entry).clone()
                        };
                        self.inodes
                          .lock()
                          .expect("inode table")
                          .refresh(ino, Node::Overlay(Box::new(grown)));
                      }
                    }
                  }
                }
                reply.written(written as u32);
              }
              Err(e) => {
                self.bump(|s| s.errors += 1);
                reply.error(errno_of_overlay(&e));
              }
            }
          }
          Err(errno) => reply.error(errno),
        }
      }
      Err(e) => {
        self.bump(|s| s.errors += 1);
        reply.error(errno_of(&e));
      }
    }
  }

  /// An `fsync` with no handle, under zero-message open: the file the inode
  /// reads (a `.git` file is synced and nothing else, as with a handle), then
  /// for an overlay file the content published since the last sync and the
  /// journal, in that order.
  async fn fsync_unopened(&self, ino: u64, reply: fuser::ReplyEmpty) {
    let Some(record) = self.record(ino) else {
      return reply.error(Errno::ESTALE);
    };
    let (file, journal) = match &record.node {
      Node::Git(meta) if meta.kind == fuser::FileType::RegularFile => {
        match self.git_descriptor(&record, false) {
          Ok(file) => (Some(file), false),
          Err(errno) => return reply.error(errno),
        }
      }
      Node::Git(_) | Node::Odb(_) => return reply.ok(),
      Node::Overlay(entry) => match entry.content.local_id() {
        Some(id) => match self.content_descriptor(ino, id) {
          Ok(file) => (Some(file), true),
          Err(errno) => return reply.error(errno),
        },
        None => (None, true),
      },
      Node::Base(_) => (None, true),
    };
    let overlay = self.overlay();
    let result = tokio::task::spawn_blocking(move || {
      if let Some(file) = file {
        file
          .sync_all()
          .map_err(|e| OverlayError::io(format!("syncing {e}")))?;
      }
      if journal {
        overlay.sync()?;
      }
      Ok::<_, OverlayError>(())
    })
    .await;
    match result {
      Ok(Ok(())) => reply.ok(),
      Ok(Err(e)) => reply.error(errno_of_overlay(&e)),
      Err(_) => reply.error(Errno::EIO),
    }
  }

  async fn open_blob(&self, path: &BytePath, oid: &ObjectId) -> Result<OpenedBlob, GfsError> {
    // Evidence for the read detector, taken whether or not the blob is cached:
    // what makes a directory look read-through is which files a job asked for,
    // not which of them happened to be local already.
    self.note_read(path);
    let source = self.client();
    if source.serves_blobs_in_memory() {
      // No cache file, no hash, no budget: the bytes are already on this
      // machine, and the source hands out the inflated blob it holds.
      return Ok(OpenedBlob::Memory(source.read_blob_shared(oid, "").await?));
    }
    if !self.cache.contains(oid) {
      let fresh = self
        .base_entry(path, true)
        .await?
        .ok_or_else(|| GfsError::not_found("the path vanished from a pinned commit"))?;
      if fresh.oid != *oid {
        // Impossible against an immutable commit, and therefore worth refusing
        // loudly rather than serving: it means the server answered about a
        // different snapshot than the one this mount is pinned to.
        return Err(GfsError::internal(
          "the server returned a different blob for a pinned path",
        ));
      }
      // The budget is charged here and nowhere else, because this is the only
      // place bytes cross the network for a base blob -- and it runs inside
      // `open`, which is where ADR 0009 requires the refusal to land. Admitting
      // *before* the fetch is the whole point: an `EDQUOT` issued after the
      // download has already spent what it was meant to protect.
      if let Err(e) = self.budget.admit(oid, fresh.size) {
        self.bump(|s| s.hydration_refusals += 1);
        tracing::warn!(
          path = ?path,
          size = fresh.size,
          "hydration budget refused a read: {e}"
        );
        return Err(e);
      }
      let ticket = fresh.blob_ticket.unwrap_or_default();
      let (cached, _) = self
        .cache
        .open_blob(&self.pinned().client, oid, &ticket)
        .await?;
      return open_cached(&cached).map(OpenedBlob::File);
    }
    let (cached, _) = self.cache.open_blob(&self.pinned().client, oid, "").await?;
    open_cached(&cached).map(OpenedBlob::File)
  }

  /// Give a path local content, fetching the base blob only when the caller will
  /// actually read it.
  ///
  /// `truncating` is the `O_TRUNC` case PLAN.md M3.2 calls out: a caller
  /// replacing a whole file must not pay to download the version it is throwing
  /// away.
  ///
  /// Registers a writer on the content it returns (see
  /// [`gfs_overlay::Overlay::begin_write`]); the caller releases it with
  /// `writer_closed` when it is done writing -- at `release` for a descriptor,
  /// through a [`WriteClaim`] for a one-shot mutation.
  async fn copy_up(&self, record: &Record, truncating: bool) -> Result<OverlayEntry, GfsError> {
    let path = record.path.clone();
    let overlay = self.overlay();
    let ino = record.ino;

    // Already local: nothing to fetch. Asked of the overlay, not of the
    // record, which may predate the row becoming a blob reference.
    if let Some(entry) = overlay.begin_write(&path) {
      if truncating && entry.size > 0 {
        let id = entry.content.local_id();
        let target = path.clone();
        let truncated = self
          .mutation({
            let overlay = Arc::clone(&overlay);
            move || overlay.truncate(&target, 0)
          })
          .await
          .map_err(overlay_as_service_error);
        if truncated.is_err() {
          if let Some(id) = id {
            overlay.writer_closed(id);
          }
        }
        return truncated;
      }
      return Ok(entry);
    }

    let (base, source_oid) = match (overlay.get(&path), &record.node) {
      (Some(row), _) if row.present => (row.base.clone(), row.content.base_oid().cloned()),
      (_, Node::Overlay(entry)) => (entry.base.clone(), entry.content.base_oid().cloned()),
      (_, Node::Base(entry)) => (base_facts(entry), Some(entry.oid.clone())),
      // Passthrough and projection entries never copy up: `.git` writes go to
      // the real disk, and the projection is read-only.
      (_, Node::Git(_) | Node::Odb(_)) => {
        return Err(GfsError::invalid("the .git subtree has no overlay"))
      }
    };

    if truncating {
      let target = path.clone();
      let materialized = self
        .mutation({
          let overlay = Arc::clone(&overlay);
          move || overlay.materialize(&target, base, ino, Source::Empty)
        })
        .await
        .map_err(overlay_as_service_error)?;
      if let Some(id) = materialized.content.local_id() {
        overlay.writer_opened(id);
      }
      return Ok(materialized);
    }

    let Some(oid) = source_oid else {
      return Err(GfsError::internal("nothing to copy up from"));
    };
    let blob = self.open_blob(&blob_path(record), &oid).await?;
    let size = match &blob {
      OpenedBlob::File(file) => file.metadata().map(|m| m.len()).unwrap_or(0),
      OpenedBlob::Memory(bytes) => bytes.len() as u64,
    };
    self.bump(|s| {
      s.copy_ups += 1;
      s.copy_up_bytes += size;
    });
    let target = path.clone();
    let materialized = self
      .blocking({
        let overlay = Arc::clone(&overlay);
        move || match blob {
          OpenedBlob::File(file) => {
            let mut reader = std::io::BufReader::new(file);
            overlay.materialize(&target, base, ino, Source::Reader(&mut reader))
          }
          OpenedBlob::Memory(bytes) => {
            let mut reader = std::io::Cursor::new(bytes.as_slice());
            overlay.materialize(&target, base, ino, Source::Reader(&mut reader))
          }
        }
      })
      .await
      .map_err(overlay_as_service_error)?;
    if let Some(id) = materialized.content.local_id() {
      overlay.writer_opened(id);
    }
    Ok(materialized)
  }

  // -------------------------------------------------------------------------
  // Kernel passthrough
  // -------------------------------------------------------------------------

  /// Whether an `open` may hand the kernel a backing file: the kernel offered
  /// passthrough at `init` and has not refused a registration since.
  fn passthrough_possible(&self) -> bool {
    matches!(
      self.passthrough.load(Ordering::Relaxed),
      PASSTHROUGH_OFFERED | PASSTHROUGH_ACTIVE
    )
  }

  fn cached_backing(&self, key: &BackingKey) -> Option<Arc<Backing>> {
    self.backings.lock().expect("backing files").get(key)
  }

  /// Register a backing file for `key`, or record why the mount cannot.
  ///
  /// The first refusal decides for the mount, because the kernel refuses to
  /// mix passthrough and cached opens on one inode: a mount whose first
  /// registration failed must never try again, and one whose first succeeded
  /// keeps trying. `EPERM` is the expected refusal -- the ioctl needs
  /// `CAP_SYS_ADMIN` -- and is logged once.
  fn register_backing(
    &self,
    key: BackingKey,
    bytes: u64,
    open: impl FnOnce() -> std::io::Result<fuser::BackingId>,
  ) -> Option<Arc<Backing>> {
    match open() {
      Ok(id) => {
        self
          .passthrough
          .store(PASSTHROUGH_ACTIVE, Ordering::Relaxed);
        let backing = Arc::new(Backing {
          id,
          key: key.clone(),
          bytes,
        });
        self
          .backings
          .lock()
          .expect("backing files")
          .insert(key, Arc::clone(&backing));
        Some(backing)
      }
      Err(e) => {
        let first = self
          .passthrough
          .compare_exchange(
            PASSTHROUGH_OFFERED,
            PASSTHROUGH_REFUSED,
            Ordering::Relaxed,
            Ordering::Relaxed,
          )
          .is_ok();
        if first {
          tracing::warn!(
            "the kernel refused to register a backing file ({e}); reads and writes go \
             through the daemon. Passthrough needs CAP_SYS_ADMIN on gfs-fuse"
          );
        } else {
          tracing::warn!(?key, "registering a backing file failed: {e}");
        }
        None
      }
    }
  }

  /// Open a base blob for reading: through the kernel when passthrough is on,
  /// through the daemon otherwise.
  ///
  /// A blob whose backing file is still registered costs no inflate and no
  /// copy: the kernel reads the memfd (local mode) or the cache file (server
  /// mode) it was given the first time. Otherwise the blob is opened as
  /// before and, if the kernel accepts a backing file for it, handed over.
  async fn open_base(
    &self,
    reply: &dyn OpenReply,
    path: &BytePath,
    oid: &ObjectId,
  ) -> Result<FileState, GfsError> {
    let key = BackingKey::Blob(oid.to_hex());
    if self.passthrough_possible() {
      if let Some(backing) = self.cached_backing(&key) {
        self.note_read(path);
        return Ok(FileState::Kernel {
          backing,
          blob: None,
          writer: None,
        });
      }
    }
    let opened = self.open_blob(path, oid).await?;
    if !self.passthrough_possible() {
      return Ok(opened.into_state(oid));
    }
    match opened {
      OpenedBlob::Memory(bytes) => {
        let len = bytes.len() as u64;
        // A memcpy at tmpfs speed: inline for the common small file, on a
        // blocking worker for a large one so a FUSE thread never spends
        // milliseconds on it.
        let memfd = if len <= INLINE_MEMFD_BYTES {
          memfd_holding(&bytes)
        } else {
          let shared = Arc::clone(&bytes);
          match tokio::task::spawn_blocking(move || memfd_holding(&shared)).await {
            Ok(result) => result,
            Err(_) => Err(std::io::Error::other("the memfd task failed")),
          }
        };
        let memfd = match memfd {
          Ok(memfd) => memfd,
          Err(e) => {
            tracing::warn!("creating a memfd for a blob failed: {e}");
            return Ok(FileState::Memory { bytes });
          }
        };
        match self.register_backing(key, len, || reply.open_backing(memfd.as_fd())) {
          Some(backing) => {
            // The memfd holds the bytes now; the source need not.
            self.client().forget_blob(oid);
            Ok(FileState::Kernel {
              backing,
              blob: None,
              writer: None,
            })
          }
          None => Ok(FileState::Memory { bytes }),
        }
      }
      OpenedBlob::File(file) => {
        match self.register_backing(key, 0, || reply.open_backing(file.as_fd())) {
          Some(backing) => Ok(FileState::Kernel {
            backing,
            blob: Some(oid.clone()),
            writer: None,
          }),
          None => Ok(FileState::Blob {
            oid: oid.clone(),
            file: Arc::new(file),
          }),
        }
      }
    }
  }

  /// Open overlay content: through the kernel when passthrough is on.
  fn kernel_or_local(
    &self,
    reply: &dyn OpenReply,
    ino: u64,
    content_id: u64,
    file: std::fs::File,
    writable: bool,
  ) -> FileState {
    if self.passthrough_possible() {
      let key = BackingKey::Content(content_id);
      let backing = self
        .cached_backing(&key)
        .or_else(|| self.register_backing(key, 0, || reply.open_backing(file.as_fd())));
      if let Some(backing) = backing {
        let file = Arc::new(file);
        let writer = writable.then(|| {
          self.add_writer(ino, Arc::clone(&file));
          KernelWriter {
            ino,
            content_id,
            file,
          }
        });
        return FileState::Kernel {
          backing,
          blob: None,
          writer,
        };
      }
    }
    FileState::Local {
      content_id,
      file: Arc::new(file),
      writable,
    }
  }

  fn add_writer(&self, ino: u64, file: Arc<std::fs::File>) {
    let mut writers = self.writers.lock().expect("passthrough writers");
    writers
      .entry(ino)
      .and_modify(|(count, _)| *count += 1)
      .or_insert((1, file));
    self.writer_count.store(writers.len(), Ordering::Relaxed);
  }

  fn remove_writer(&self, ino: u64) {
    let mut writers = self.writers.lock().expect("passthrough writers");
    if let Some((count, _)) = writers.get_mut(&ino) {
      *count -= 1;
      if *count == 0 {
        writers.remove(&ino);
      }
    }
    self.writer_count.store(writers.len(), Ordering::Relaxed);
  }

  /// The content file a passthrough writer holds open on `ino`, if any.
  fn writer_file(&self, ino: u64) -> Option<Arc<std::fs::File>> {
    if self.writer_count.load(Ordering::Relaxed) == 0 {
      return None;
    }
    self
      .writers
      .lock()
      .expect("passthrough writers")
      .get(&ino)
      .map(|(_, file)| Arc::clone(file))
  }

  /// What a passthrough writer's content file reached while the kernel wrote
  /// it, read back at `release` into the journal row and the inode record.
  async fn settle_writer(&self, writer: &KernelWriter) {
    let (size, mtime) = match writer.file.metadata() {
      Ok(meta) => (
        meta.len(),
        meta
          .modified()
          .map(Timestamp::from_system_time)
          .unwrap_or_else(|_| Timestamp::now()),
      ),
      Err(e) => {
        tracing::warn!("fstat of a passthrough writer failed: {e}");
        return;
      }
    };
    let overlay = self.overlay();
    let content_id = writer.content_id;
    match self
      .mutation(move || overlay.refresh_content(content_id, size, mtime))
      .await
    {
      Ok(Some(entry)) => {
        let path = entry.path.clone();
        self.republish(&path, entry);
      }
      // Unlinked while open: no row is left, so the record carries the size.
      Ok(None) => {
        if let Some(record) = self.record(writer.ino) {
          if let Node::Overlay(entry) = &record.node {
            let grown = OverlayEntry {
              size,
              mtime,
              ..(**entry).clone()
            };
            self
              .inodes
              .lock()
              .expect("inode table")
              .refresh(writer.ino, Node::Overlay(Box::new(grown)));
          }
        }
      }
      Err(e) => tracing::warn!("recording a passthrough write failed: {e}"),
    }
  }

  /// Let go of the backing file a closed handle used. A blob's stays in the
  /// bounded cache for the next open. Overlay content's goes with the last
  /// handle on it, so a deleted file's blocks are not pinned by a kernel
  /// reference the daemon keeps for no one; the next open re-registers it.
  fn release_backing(&self, backing: &Arc<Backing>) {
    if let BackingKey::Content(_) = backing.key {
      let mut backings = self.backings.lock().expect("backing files");
      // Two references: the cache's and the closing handle's.
      if Arc::strong_count(backing) <= 2 {
        backings.remove(&backing.key);
      }
    }
  }

  /// A written file whose last writer just closed: if its bytes turned out to
  /// be the pinned commit's blob at the same path -- what a `git checkout`
  /// back to the pinned branch writes, file after file -- replace the copy with
  /// a reference to that blob (ADR 0017's overlay, plan 20260925-2220 step 2).
  ///
  /// In the background, off every FUSE thread: the hash reads the whole file.
  /// Only a file whose size already matches the base's is hashed, which is
  /// what keeps an ordinary edit from paying for it.
  fn reference_base_later(self: &Arc<Self>, entry: OverlayEntry) {
    if !may_reference_base(&entry) {
      return;
    }
    let fs = Arc::clone(self);
    tokio::spawn(async move { fs.reference_base(entry).await });
  }

  /// [`Gfs::reference_base_later`], awaited.
  async fn reference_base(self: &Arc<Self>, entry: OverlayEntry) {
    let Some(id) = entry.content.local_id() else {
      return;
    };
    if !may_reference_base(&entry) {
      return;
    }
    let overlay = self.overlay();
    let algorithm = self.pinned().client.binding().algorithm;
    let file = overlay.content_store().path_of(id).to_path_buf();
    let size = entry.size;
    let hashed = tokio::task::spawn_blocking(move || {
      let mut file = std::fs::File::open(file)
        .map_err(|e| gfs_overlay::OverlayError::io(format!("reopening content: {e}")))?;
      gfs_overlay::hash::blob_oid_of_file(algorithm, &mut file, size)
    })
    .await;
    let Ok(Ok(oid)) = hashed else {
      return;
    };
    if entry.base.as_ref().map(|b| &b.oid) != Some(&oid) {
      return;
    }
    let referenced = self
      .mutation({
        let overlay = Arc::clone(&overlay);
        let entry = entry.clone();
        let stats = Arc::clone(&self.stats);
        move || {
          let referenced = overlay.reference_base(id, &entry, &oid);
          // Counted with the commit that freed the bytes, so a report that
          // shows them gone shows the reference too.
          if let Ok(Some(_)) = &referenced {
            stats.lock().expect("fs stats").base_references += 1;
          }
          referenced
        }
      })
      .await;
    match referenced {
      Ok(Some(row)) => {
        // The record first, then the file: a reader that picked up the old
        // row before this still finds the copy it names.
        let path = row.path.clone();
        self.republish(&path, row);
        overlay.release_copy(id);
        self.reap_released();
      }
      Ok(None) => {}
      Err(e) => tracing::debug!(error = %e, "referencing a base blob failed"),
    }
  }

  /// Rows a settle committed under zero-message open: each is what
  /// `release` would have offered to [`Gfs::reference_base_later`], and is
  /// offered by whoever settled next ([`Gfs::offer_settled`]).
  fn note_settled(&self, rows: impl IntoIterator<Item = OverlayEntry>) {
    if !self.zero_message_open() {
      return;
    }
    let mut candidates = self.candidates.lock().expect("reference candidates");
    candidates.extend(rows.into_iter().filter(may_reference_base));
  }

  /// Offer every settled row to [`Gfs::reference_base`], and wait: a
  /// consumer that compares rows with a commit (status, a switch's carry
  /// plan) must see a file written back to its base's bytes as the reference
  /// `release` would have made it.
  async fn offer_settled(self: &Arc<Self>) {
    let candidates = std::mem::take(&mut *self.candidates.lock().expect("reference candidates"));
    let mut offers = tokio::task::JoinSet::new();
    for entry in candidates {
      let fs = Arc::clone(self);
      offers.spawn(async move { fs.reference_base(entry).await });
    }
    while offers.join_next().await.is_some() {}
  }

  fn republish(&self, path: &BytePath, entry: OverlayEntry) -> FileAttr {
    let record = self
      .inodes
      .lock()
      .expect("inode table")
      .insert_lookup(path.clone(), Node::Overlay(Box::new(entry)));
    let attr = self.attr(&record);
    // The lookup taken above is bookkeeping, not a kernel reference: a mutation
    // reply that also incremented the lookup count would leak a record per write.
    self
      .inodes
      .lock()
      .expect("inode table")
      .forget(record.ino, 1);
    attr
  }
}

/// Refuse a component longer than `NAME_MAX` on the way *in*.
///
/// The kernel does not enforce this for FUSE -- its own cap is 1024 bytes -- and
/// `f_namemax` from `statfs` is advisory, so the filesystem has to. The asymmetry
/// is deliberate: a base path that Git already holds with an over-long name stays
/// readable, because refusing to read what the commit contains would be worse.
/// What is refused is *creating* one, since the resulting tree could not be
/// checked out on any ordinary filesystem and the failure would surface on
/// someone else's machine rather than at the write that caused it.
/// Whether a written row could be its base's blob again: a regular file,
/// copied, at its own path, the base's size. Only these are hashed.
fn may_reference_base(entry: &OverlayEntry) -> bool {
  entry.content.local_id().is_some()
    && entry.renamed_from.is_none()
    && matches!(entry.kind, OverlayKind::Regular | OverlayKind::Executable)
    && entry.base.as_ref().is_some_and(|base| base.size == entry.size)
}

/// A descriptor on a `.git` file about to lose its name, to park on its
/// inode: read-write when it allows it, as [`Gfs::git_descriptor`] opens.
fn open_victim(real: &std::path::Path) -> Option<Arc<std::fs::File>> {
  std::fs::OpenOptions::new()
    .read(true)
    .write(true)
    .open(real)
    .or_else(|_| std::fs::File::open(real))
    .ok()
    .map(Arc::new)
}

fn check_name(name: &[u8]) -> Result<(), Errno> {
  if name.len() > gfs_types::limits::MAX_NAME_BYTES {
    return Err(Errno::ENAMETOOLONG);
  }
  Ok(())
}

fn join(prefix: &[u8], suffix: &[u8]) -> Vec<u8> {
  let mut out = prefix.to_vec();
  if !out.is_empty() {
    out.push(b'/');
  }
  out.extend_from_slice(suffix);
  out
}

/// The directory a validated path sits in; the root for a top-level name.
fn parent_of(path: &BytePath) -> BytePath {
  let bytes = path.as_bytes();
  match bytes.iter().rposition(|b| *b == b'/') {
    Some(slash) => BytePath::new(bytes[..slash].to_vec()),
    None => BytePath::root(),
  }
}

/// Where a row's base blob still lives in the pinned commit.
///
/// Almost always the row's own path. Not so after a rename: the blob is still in
/// the commit under the name it had there, and asking the server for the *new*
/// path gets an honest `ENOENT` for a file the workspace can plainly see. This is
/// what `renamed_from` is for on a `Content::Base` row.
fn blob_path(record: &Record) -> BytePath {
  match &record.node {
    Node::Overlay(entry) if entry.content.base_oid().is_some() => entry
      .renamed_from
      .clone()
      .unwrap_or_else(|| record.path.clone()),
    _ => record.path.clone(),
  }
}

/// The base facts a mutation records, from a tree entry.
///
/// `None` for kinds the overlay refuses to model — a gitlink or an unsupported
/// Git mode — so a mutation against one is refused rather than approximated.
fn base_facts(entry: &TreeEntryInfo) -> Option<BaseFacts> {
  OverlayKind::from_entry_kind(entry.kind)?;
  Some(BaseFacts {
    oid: entry.oid.clone(),
    kind: entry.kind,
    size: entry.size,
  })
}

/// An overlay refusal seen from a path that speaks the service vocabulary.
pub fn overlay_as_service_error(e: OverlayError) -> GfsError {
  GfsError::new(
    match e.condition {
      gfs_overlay::Condition::QuotaExceeded => ErrorCode::ResourceLimit,
      gfs_overlay::Condition::NoEntry => ErrorCode::NotFound,
      gfs_overlay::Condition::Io => ErrorCode::Internal,
      _ => ErrorCode::InvalidArgument,
    },
    e.message,
  )
}

fn open_cached(path: &std::path::Path) -> Result<std::fs::File, GfsError> {
  std::fs::File::open(path).map_err(|e| {
    GfsError::new(
      ErrorCode::Unavailable,
      format!("opening a cached blob: {}", e.kind()),
    )
  })
}

/// What the kernel may keep for a descriptor.
///
/// `NOFLUSH` for every file: nothing is buffered above the host filesystem (a
/// write reaches its content file inside the callback that carried it, see
/// `flush`), so the `FUSE_FLUSH` the kernel would otherwise send on every
/// `close` is a round trip that answers nothing. `KEEP_CACHE` for a base
/// blob: the bytes behind a pinned commit never change under one inode, so
/// the page cache may outlive the descriptor and the next open of the same
/// file reads from memory without asking. A write goes through the kernel,
/// which keeps its own cache coherent; a re-pin invalidates the inodes it
/// moves; and a path re-created after a delete announces a new size, which
/// the kernel treats as a reason to drop what it held.
fn fopen_flags(state: &FileState) -> fuser::FopenFlags {
  let mut flags = fuser::FopenFlags::FOPEN_NOFLUSH;
  if matches!(state, FileState::Memory { .. } | FileState::Blob { .. }) {
    flags |= fuser::FopenFlags::FOPEN_KEEP_CACHE;
  }
  flags
}

/// The `fuser` adapter: an `Arc<Gfs>` plus the runtime its callbacks dispatch to.
pub struct GfsFilesystem {
  fs: Arc<Gfs>,
  runtime: tokio::runtime::Handle,
}

impl std::fmt::Debug for GfsFilesystem {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("GfsFilesystem").finish_non_exhaustive()
  }
}

impl GfsFilesystem {
  pub fn new(fs: Arc<Gfs>, runtime: tokio::runtime::Handle) -> Self {
    GfsFilesystem { fs, runtime }
  }

  /// Run an operation and reply from wherever it finishes.
  ///
  /// The one place the ADR 0003 rule is implemented, so there is exactly one
  /// place to check that no callback blocks. The future is polled once right
  /// here, on the FUSE thread, inside the runtime's context: an operation the
  /// caches can answer -- a lookup in a listed directory, an open of a blob
  /// the source holds in memory, a read of that blob, a page of a directory
  /// already assembled -- completes without leaving this thread, and the
  /// reply is written before the next request is read. Only a future that
  /// has to wait (a fetch, a `spawn_blocking`, a lock someone holds) is handed
  /// to the runtime, which polls it again the moment a worker picks it up.
  ///
  /// Measured on the local-mode workspace: the hand-off alone was a third of
  /// the daemon's per-request wall time, and for a workload that opens and
  /// reads one small file after another every request is a cache hit.
  ///
  /// The first poll uses a waker that does nothing. That is sound because a
  /// spawned task is polled once unconditionally, and every primitive the
  /// futures here wait on re-registers whichever waker the current poll
  /// carries -- the `Future` contract, not a property of one crate.
  /// Open the trace span for one request; see [`crate::trace`].
  fn span(&self, op: Op, req: &Request, ino: INodeNo) -> Span {
    self.fs.trace.span(op, ino.0, req.pid(), req.uid())
  }

  fn spawn<F>(&self, future: F)
  where
    F: std::future::Future<Output = ()> + Send + 'static,
  {
    let mut future = Box::pin(future);
    let _runtime = self.runtime.enter();
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    if future.as_mut().poll(&mut context).is_pending() {
      self.runtime.spawn(future);
    }
  }
}

impl Filesystem for GfsFilesystem {
  fn init(&mut self, _req: &Request, config: &mut fuser::KernelConfig) -> std::io::Result<()> {
    // Without `ATOMIC_O_TRUNC` the kernel splits `open(O_TRUNC)` into an open
    // followed by `setattr(size = 0)`. The open then copies the whole blob up
    // before the truncate throws it away, which is exactly the hydration PLAN.md
    // M3.2's `O_TRUNC` bullet exists to avoid -- and `std::fs::File::create` is
    // the single most common way an agent replaces a file.
    //
    // With zero-message open, the kernel never sends `open`, so
    // `ATOMIC_O_TRUNC` cannot be used: `setattr(size = 0)` becomes the only
    // path, which the handler below is already careful not to fetch either.
    //
    // Requested rather than required: a kernel that refuses it still works, and
    // the `setattr(size = 0)` path below is careful not to fetch either.
    //
    // Kernel passthrough first, because it decides zero-message open: the
    // kernel reads and writes a backing file the daemon registers at `open`,
    // and no `read` or `write` request is made. Asked for only when the daemon
    // holds the capability the backing ioctl demands, so a mount without it
    // never pays a refused ioctl for a refusal it could have predicted, and
    // never when zero-message open is forced on (no `open`, nothing to
    // register at).
    let mode = self.fs.config.zero_message_open;
    if mode != ZeroMessageOpen::On
      && config
        .capabilities()
        .contains(fuser::InitFlags::FUSE_PASSTHROUGH)
    {
      if !has_cap_sys_admin() {
        tracing::info!(
          "the kernel offers passthrough but gfs-fuse lacks CAP_SYS_ADMIN; reads and \
           writes go through the daemon"
        );
      } else if config
        .add_capabilities(fuser::InitFlags::FUSE_PASSTHROUGH)
        .is_ok()
        && config.set_max_stack_depth(1).is_ok()
      {
        self
          .fs
          .passthrough
          .store(PASSTHROUGH_OFFERED, Ordering::Relaxed);
      }
    }
    let passthrough = self.fs.passthrough.load(Ordering::Relaxed) == PASSTHROUGH_OFFERED;
    let zero = match mode {
      ZeroMessageOpen::On => true,
      ZeroMessageOpen::Off => false,
      ZeroMessageOpen::Auto => !passthrough && self.fs.client().serves_blobs_in_memory(),
    };
    self.fs.zero_message.store(zero, Ordering::Relaxed);
    let zero_message_opendir_enabled =
      zero && self.fs.config.zero_message_opendir == ZeroMessageOpendir::On;
    self
      .fs
      .zero_message_dirs
      .store(zero_message_opendir_enabled, Ordering::Relaxed);
    // Content no row names may still be read by inode; the filesystem
    // removes it at `forget` instead.
    self.fs.overlay().defer_releases(zero);
    tracing::info!(
      zero_message_open = zero,
      zero_message_opendir = zero_message_opendir_enabled,
      passthrough,
      "file open mode"
    );
    if !zero
      && config
        .add_capabilities(fuser::InitFlags::FUSE_ATOMIC_O_TRUNC)
        .is_err()
    {
      tracing::warn!(
        "the kernel refused FUSE_ATOMIC_O_TRUNC; replacing a file will copy its \
         old contents up before discarding them"
      );
    }
    // Everything below trades daemon round trips for kernel-side state, and
    // each one is safe here for a reason worth writing down:
    // * `PARALLEL_DIROPS`: the kernel otherwise serializes lookups and
    //   listings inside one directory. Every handler here is already
    //   concurrent across directories; nothing in the listing cache or the
    //   overlay assumes one caller per parent.
    // * `DO_READDIRPLUS`: every listing the kernel does not have cached is
    //   read with `readdirplus`, and what a reply carries is decided per
    //   request (see `readdirplus` below): entries with attributes for a
    //   thread that looks up what it lists, plain dirents for anyone else --
    //   so ADR 0014's objection, an inode per entry for walks that never
    //   stat, does not apply. Bazel's `--watchfs` walk of universe:
    //   66 s -> 27 s. Not `READDIRPLUS_AUTO`: that asks for `readdirplus`
    //   past a listing's first page only after lookups in between, and a
    //   walker that reads a whole directory before it stats any of it
    //   (`find`, `grep -r`: fts) would look up every entry past that page.
    // Symlink caching is deliberately absent: a path keeps its inode number
    // across delete and re-create, and the kernel does not drop a cached link
    // target for a symlink whose inode it already holds.
    // * `WRITEBACK_CACHE`, when the mount asked for it (ADR 0016): the
    //   kernel gathers small writes into pages and sends them in
    //   `max_write`-sized requests instead of one per `write(2)`, and every
    //   overlay write request commits a journal row. Two prices: the kernel
    //   then owns size, mtime and ctime of every regular file and ignores
    //   what `getattr` says -- the one thing here that changes a regular file
    //   behind the kernel is a re-pin, which hands the kernel a new inode
    //   generation for every regular file it may hold -- and a refused write
    //   (quota, a lost server) is reported at `close`, not at `write(2)`.
    //   The kernel refuses the combination of passthrough and writeback
    //   cache -- it enables neither when both are asked for -- and
    //   passthrough already makes writes direct, so a mount that got
    //   passthrough drops the writeback request and says so.
    let mut wanted =
      fuser::InitFlags::FUSE_PARALLEL_DIROPS | fuser::InitFlags::FUSE_DO_READDIRPLUS;
    if self.fs.config.writeback_cache {
      if self.fs.passthrough.load(Ordering::Relaxed) == PASSTHROUGH_OFFERED {
        tracing::info!(
          "--writeback-cache ignored: the kernel does not combine it with passthrough, \
           which already writes files directly"
        );
      } else {
        wanted |= fuser::InitFlags::FUSE_WRITEBACK_CACHE;
      }
    }
    let offered = wanted & config.capabilities();
    if let Err(refused) = config.add_capabilities(offered) {
      tracing::warn!(
        ?refused,
        "the kernel refused directory capabilities it offered"
      );
    }
    if offered != wanted {
      tracing::info!(missing = ?(wanted - offered), "the kernel does not offer every directory capability");
    }
    Ok(())
  }

  fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: fuser::ReplyEntry) {
    let mut span = self.span(Op::Lookup, req, parent);
    span.name(name.as_bytes());
    let fs = Arc::clone(&self.fs);
    let name = name.as_bytes().to_vec();
    let thread = req.pid();
    self.spawn(async move {
      let Some(parent) = fs.record(parent.0) else {
        return reply.error(Errno::ESTALE);
      };

      // The `.git` subtree first, so a repository that somehow contained a
      // `.git` entry could not shadow it. Git refuses to record one, but the
      // ordering costs nothing and removes the question.
      if Gfs::routes_to_git(&parent, &name) {
        span.git();
        let path = parent.path.join(&name);
        let parent_rel = git_rel(&parent.path).unwrap_or_default().to_vec();
        match fs.lookup_git(&path).await {
          Ok(Some(node)) => {
            let record = fs
              .inodes
              .lock()
              .expect("inode table")
              .insert_lookup(path, node);
            fs.bump(|s| s.lookups += 1);
            reply.entry(&fs.git_ttl(&record.path), &fs.attr(&record), generation(&record));
          }
          Ok(None) => {
            fs.bump(|s| s.negative_lookups += 1);
            span.negative();
            // The negative dentry ADR 0011 requires on the object namespace:
            // Git probes thousands of absent loose objects per command, and
            // this is what keeps the repeats inside the kernel.
            reply.entry(
              &fs.git_negative_ttl(&parent_rel),
              &negative_attr(),
              GENERATION,
            );
          }
          Err(errno) => {
            fs.bump(|s| s.errors += 1);
            reply.error(errno);
          }
        }
        return;
      }

      let epoch = fs.negative_epoch();
      match fs.lookup_child(&parent, &name).await {
        Ok(Some(node)) => {
          if !node.is_dir() {
            fs.note_lookup(thread, &parent.path);
          }
          let path = match &node {
            Node::Base(entry) => entry.path.clone(),
            Node::Overlay(entry) => entry.path.clone(),
            Node::Git(_) | Node::Odb(_) => parent.path.join(&name),
          };
          let record = fs
            .inodes
            .lock()
            .expect("inode table")
            .insert_lookup(path, node);
          fs.bump(|s| s.lookups += 1);
          reply.entry(&fs.config.ttl, &fs.attr(&record), generation(&record));
        }
        Ok(None) => {
          fs.bump(|s| s.negative_lookups += 1);
          span.negative();
          // A negative entry with a TTL, which is what an immutable commit
          // permits: the kernel stops asking. Signalled by inode zero, the
          // low-level FUSE convention -- `reply.error(ENOENT)` would be correct
          // but would force an upcall for every repeated miss, and a compiler
          // searching an include path produces thousands of them. Recorded,
          // so the next re-pin can take it back.
          let ttl = fs.negative_ttl_for(epoch, parent.ino, &name);
          reply.entry(&ttl, &negative_attr(), GENERATION);
        }
        Err(e) => {
          fs.bump(|s| s.errors += 1);
          reply.error(errno_of(&e));
        }
      }
    });
  }

  fn forget(&self, req: &Request, ino: INodeNo, nlookup: u64) {
    let _span = self.span(Op::Forget, req, ino);
    let forgotten = self
      .fs
      .inodes
      .lock()
      .expect("inode table")
      .forget(ino.0, nlookup);
    if let Some(record) = forgotten {
      self.fs.forgotten(record);
    }
  }

  fn getattr(
    &self,
    req: &Request,
    ino: INodeNo,
    _fh: Option<FileHandle>,
    reply: fuser::ReplyAttr,
  ) {
    let mut span = self.span(Op::Getattr, req, ino);
    // Answered inline for the merged view: it never touches the network.
    // Everything `getattr` needs was recorded by the `lookup` that made the
    // kernel aware of the inode, and a mutation replies with the attributes it
    // produced. Git passthrough entries re-stat instead — the real file's
    // size and mtime move under lockfile churn, and Git compares them.
    match self.fs.record(ino.0) {
      Some(record) if record.node.is_git() => {
        span.git();
        let fs = Arc::clone(&self.fs);
        self.spawn(async move {
          let _span = span;
          let Some(rel) = git_rel(&record.path).map(<[u8]>::to_vec) else {
            return reply.error(Errno::ESTALE);
          };
          // An inode whose name a rename or unlink took is described by the
          // descriptor parked on it, never by whatever the path names now.
          let parked = fs.parked.lock().expect("parked descriptors").get(record.ino);
          if parked.is_none() && fs.zero_message_open() {
            let named = fs.inodes.lock().expect("inode table").ino_of_path(&record.path);
            if named != Some(record.ino) {
              return reply.error(Errno::ESTALE);
            }
          }
          let git = Arc::clone(&fs.git);
          let stat = move || match parked {
            Some(file) => file.metadata().map(|md| GitMeta::of(&md)),
            None => git.stat(&rel),
          };
          match tokio::task::spawn_blocking(stat).await {
            Ok(Ok(meta)) => {
              let refreshed = {
                let mut table = fs.inodes.lock().expect("inode table");
                table.refresh(record.ino, Node::Git(meta));
                table.get(record.ino)
              };
              match refreshed {
                Some(record) => reply.attr(&fs.git_ttl(&record.path), &fs.attr(&record)),
                None => reply.error(Errno::ESTALE),
              }
            }
            Ok(Err(e)) => reply.error(errno_io(&e)),
            Err(_) => reply.error(Errno::EIO),
          }
        });
      }
      Some(record) => reply.attr(&self.fs.config.ttl, &self.fs.attr(&record)),
      None => reply.error(Errno::ESTALE),
    }
  }

  fn readlink(&self, req: &Request, ino: INodeNo, reply: fuser::ReplyData) {
    let span = self.span(Op::Readlink, req, ino);
    let fs = Arc::clone(&self.fs);
    self.spawn(async move {
      let _span = span;
      let Some(record) = fs.record(ino.0) else {
        return reply.error(Errno::ESTALE);
      };
      if let Node::Git(meta) = &record.node {
        if meta.kind != fuser::FileType::Symlink {
          return reply.error(Errno::EINVAL);
        }
        let git = Arc::clone(&fs.git);
        let Some(rel) = git_rel(&record.path).map(<[u8]>::to_vec) else {
          return reply.error(Errno::ESTALE);
        };
        let target = tokio::task::spawn_blocking(move || std::fs::read_link(git.real(&rel))).await;
        return match target {
          Ok(Ok(target)) => reply.data(target.as_os_str().as_bytes()),
          Ok(Err(e)) => reply.error(errno_io(&e)),
          Err(_) => reply.error(Errno::EIO),
        };
      }
      let (oid, expected) = match &record.node {
        Node::Overlay(entry) => {
          if entry.kind != OverlayKind::Symlink {
            return reply.error(Errno::EINVAL);
          }
          // A created or moved symlink keeps its target in the row, so this
          // costs nothing. A symlink moved from the base keeps the base's blob.
          if let Some(target) = &entry.symlink_target {
            return reply.data(target);
          }
          match entry.content.base_oid() {
            Some(oid) => (oid.clone(), entry.size),
            None => return reply.error(Errno::EIO),
          }
        }
        Node::Base(entry) => {
          if entry.kind != EntryKind::Symlink {
            return reply.error(Errno::EINVAL);
          }
          // The server returns the target with the entry, so an `ls -l` of a
          // directory full of symlinks resolves every one without fetching a
          // blob.
          if let Some(target) = &entry.symlink_target {
            return reply.data(target);
          }
          (entry.oid.clone(), entry.size)
        }
        Node::Git(_) | Node::Odb(_) => return reply.error(Errno::EINVAL),
      };
      match fs.open_blob(&blob_path(&record), &oid).await {
        Ok(OpenedBlob::File(file)) => match read_all(&file, expected) {
          Ok(bytes) => reply.data(&bytes),
          Err(e) => reply.error(errno_of(&e)),
        },
        Ok(OpenedBlob::Memory(bytes)) => reply.data(&bytes),
        Err(e) => reply.error(errno_of(&e)),
      }
    });
  }

  fn open(&self, req: &Request, ino: INodeNo, flags: OpenFlags, reply: fuser::ReplyOpen) {
    let span = self.span(Op::Open, req, ino);
    if self.fs.zero_message_open() {
      // The kernel records that this filesystem has no `open` and never sends
      // another (nor a `release`); see `FsConfig::zero_message_open`.
      return reply.error(Errno::ENOSYS);
    }
    let fs = Arc::clone(&self.fs);
    let writable = flags.acc_mode() != OpenAccMode::O_RDONLY;
    let truncating = flags.0 & libc::O_TRUNC != 0;
    self.spawn(async move {
      let _span = span;
      let Some(record) = fs.record(ino.0) else {
        return reply.error(Errno::ESTALE);
      };
      if writable && record.node.is_odb() {
        // The projection is read-only by construction: its files are immutable
        // by name, and a write here could only corrupt the shared store.
        return reply.error(Errno::EROFS);
      }
      let state = match &record.node {
        Node::Git(meta) => match meta.kind {
          fuser::FileType::Directory => return reply.error(Errno::EISDIR),
          fuser::FileType::Symlink => return reply.error(Errno::ELOOP),
          _ => {
            let Some(rel) = git_rel(&record.path).map(<[u8]>::to_vec) else {
              return reply.error(Errno::ESTALE);
            };
            let git = Arc::clone(&fs.git);
            let acc = flags.0 & libc::O_ACCMODE;
            // O_APPEND is deliberately not forwarded: the kernel resolves
            // append offsets before they reach FUSE, and a double-append
            // would corrupt whatever Git was appending to (m05c's note).
            let opened = tokio::task::spawn_blocking(move || {
              std::fs::OpenOptions::new()
                .read(acc != libc::O_WRONLY)
                .write(acc != libc::O_RDONLY)
                .truncate(truncating && acc != libc::O_RDONLY)
                .open(git.real(&rel))
            })
            .await;
            match opened {
              Ok(Ok(file)) => FileState::Git {
                file: Arc::new(file),
                writable,
              },
              Ok(Err(e)) => return reply.error(errno_io(&e)),
              Err(_) => return reply.error(Errno::EIO),
            }
          }
        },
        Node::Odb(OdbNode::Dir) => return reply.error(Errno::EISDIR),
        Node::Odb(OdbNode::File { path, .. }) => FileState::Odb { path: path.clone() },
        Node::Overlay(entry) if entry.kind.is_dir() => return reply.error(Errno::EISDIR),
        Node::Overlay(entry) if entry.kind == OverlayKind::Symlink => {
          return reply.error(Errno::ELOOP)
        }
        Node::Base(entry) if entry.kind == EntryKind::Symlink => return reply.error(Errno::ELOOP),
        Node::Base(entry) if entry.kind.is_dir_like() => return reply.error(Errno::EISDIR),
        // Predictable rather than approximated: DESIGN.md section 8.2 refuses to
        // present a mode GFS does not model as the nearest one it does.
        Node::Base(entry) if matches!(entry.kind, EntryKind::Unsupported(_)) => {
          return reply.error(Errno::EIO)
        }
        _ if writable || truncating => match fs.copy_up(&record, truncating).await {
          Ok(entry) => {
            let Some(id) = entry.content.local_id() else {
              return reply.error(Errno::EIO);
            };
            match fs.overlay().content_store().open_write(id) {
              Ok(file) => {
                fs.republish(&record.path, entry);
                fs.kernel_or_local(&reply, ino.0, id, file, true)
              }
              Err(e) => {
                fs.overlay().writer_closed(id);
                return reply.error(errno_of_overlay(&e));
              }
            }
          }
          Err(e) => {
            fs.bump(|s| s.errors += 1);
            return reply.error(errno_of(&e));
          }
        },
        Node::Overlay(entry) => match entry.content.local_id() {
          Some(id) => match fs.overlay().content_store().open_read(id) {
            Ok(file) => fs.kernel_or_local(&reply, ino.0, id, file, false),
            Err(e) => return reply.error(errno_of_overlay(&e)),
          },
          // A row whose bytes are still the base's: a mode change or a rename.
          None => match entry.content.base_oid() {
            Some(oid) => match fs.open_base(&reply, &blob_path(&record), oid).await {
              Ok(state) => state,
              Err(e) => {
                fs.bump(|s| s.errors += 1);
                return reply.error(errno_of(&e));
              }
            },
            None => return reply.error(Errno::EIO),
          },
        },
        Node::Base(entry) => match fs.open_base(&reply, &record.path, &entry.oid).await {
          Ok(state) => state,
          Err(e) => {
            fs.bump(|s| s.errors += 1);
            return reply.error(errno_of(&e));
          }
        },
      };
      let flags = fopen_flags(&state);
      let handle = fs.new_handle();
      fs.inodes.lock().expect("inode table").open(ino.0);
      let state = Arc::new(state);
      fs.files
        .lock()
        .expect("file handles")
        .insert(handle, Arc::clone(&state));
      fs.bump(|s| s.opens += 1);
      match &*state {
        FileState::Kernel { backing, .. } => {
          fs.bump(|s| s.passthrough_opens += 1);
          reply.opened_passthrough(FileHandle(handle), flags, &backing.id)
        }
        _ => reply.opened(FileHandle(handle), flags),
      }
    });
  }

  fn create(
    &self,
    req: &Request,
    parent: INodeNo,
    name: &OsStr,
    mode: u32,
    umask: u32,
    flags: i32,
    reply: fuser::ReplyCreate,
  ) {
    let mut span = self.span(Op::Create, req, parent);
    span.name(name.as_bytes());
    let fs = Arc::clone(&self.fs);
    let name = name.as_bytes().to_vec();
    self.spawn(async move {
      let _span = span;
      let Some(parent) = fs.record(parent.0) else {
        return reply.error(Errno::ESTALE);
      };
      if parent.node.is_odb() {
        return reply.error(Errno::EROFS);
      }
      if let Err(e) = check_name(&name) {
        return reply.error(e);
      }
      let path = parent.path.join(&name);
      // The passthrough create. O_EXCL is forwarded faithfully — it is Git's
      // lockfile protocol, and mapping it to a plain create would make every
      // lock race invisible.
      if parent.node.is_git() {
        let Some(rel) = git_rel(&path).map(<[u8]>::to_vec) else {
          return reply.error(Errno::EROFS);
        };
        if odb_rel(&rel).is_some() {
          return reply.error(Errno::EROFS);
        }
        let git = Arc::clone(&fs.git);
        // Under zero-message open the descriptor serves this inode's reads
        // too, so it is always readable: the creating `open` may set any mode
        // (Git writes objects 0444), which binds only later opens.
        let readable = fs.zero_message_open();
        let created = tokio::task::spawn_blocking(move || {
          use std::os::unix::fs::OpenOptionsExt;
          let mut opts = std::fs::OpenOptions::new();
          let acc = flags & libc::O_ACCMODE;
          opts
            .read(acc != libc::O_WRONLY || readable)
            .write(true)
            .truncate(flags & libc::O_TRUNC != 0)
            .mode(mode & !umask & 0o7777);
          if flags & libc::O_EXCL != 0 {
            opts.create_new(true);
          } else {
            opts.create(true);
          }
          let file = opts.open(git.real(&rel))?;
          let meta = GitMeta::of(&file.metadata()?);
          Ok::<_, std::io::Error>((file, meta))
        })
        .await;
        return match created {
          Ok(Ok((file, meta))) if fs.zero_message_open() => {
            // No handle: the kernel will send no `release` for it. The
            // descriptor goes to the bounded cache, where the writes that
            // follow find it.
            let record = fs
              .inodes
              .lock()
              .expect("inode table")
              .insert_lookup(path, Node::Git(meta));
            let attr = fs.attr(&record);
            // `write(true)` above, whatever the access mode.
            fs.unopened.lock().expect("unopened descriptors").insert(
              record.ino,
              Backed::Git,
              true,
              Arc::new(file),
            );
            fs.bump(|s| s.lookups += 1);
            reply.created(
              &fs.git_ttl(&record.path),
              &attr,
              generation(&record),
              FileHandle(0),
              fuser::FopenFlags::FOPEN_NOFLUSH,
            )
          }
          Ok(Ok((file, meta))) => {
            let record = fs
              .inodes
              .lock()
              .expect("inode table")
              .insert_lookup(path, Node::Git(meta));
            let attr = fs.attr(&record);
            let handle = fs.new_handle();
            fs.inodes.lock().expect("inode table").open(record.ino);
            fs.files.lock().expect("file handles").insert(
              handle,
              Arc::new(FileState::Git {
                file: Arc::new(file),
                writable: true,
              }),
            );
            fs.bump(|s| {
              s.lookups += 1;
              s.opens += 1;
            });
            reply.created(
              &fs.git_ttl(&record.path),
              &attr,
              generation(&record),
              FileHandle(handle),
              fuser::FopenFlags::FOPEN_NOFLUSH,
            )
          }
          Ok(Err(e)) => {
            fs.bump(|s| s.errors += 1);
            reply.error(errno_io(&e))
          }
          Err(_) => reply.error(Errno::EIO),
        };
      }
      let resolved = match fs.resolve_path(&path).await {
        Ok(resolved) => resolved,
        Err(e) => return reply.error(errno_of(&e)),
      };
      if resolved.node.is_some() {
        return reply.error(Errno::EEXIST);
      }
      // Git records exactly one permission bit, so that is the one this reads.
      let executable = mode & !umask & 0o111 != 0;
      let overlay = fs.overlay();
      let dir = Parent::new(parent.ino, Gfs::parent_base(&parent));
      let target = path.clone();
      let ino = fs.number_for(&path);
      let created = fs
        .mutation(move || overlay.create_file(&target, resolved.base, dir, ino, executable))
        .await;
      let (entry, file) = match created {
        Ok(created) => created,
        Err(e) => {
          fs.bump(|s| s.errors += 1);
          return reply.error(errno_of_overlay(&e));
        }
      };
      let Some(id) = entry.content.local_id() else {
        return reply.error(Errno::EIO);
      };
      if fs.zero_message_open() {
        // No handle and no writer registration: no `release` will close
        // either. Each write registers itself for its own length.
        let record = fs
          .inodes
          .lock()
          .expect("inode table")
          .insert_lookup(path, Node::Overlay(Box::new(entry)));
        let attr = fs.attr(&record);
        fs.unopened.lock().expect("unopened descriptors").insert(
          record.ino,
          Backed::Content(id),
          true,
          Arc::new(file),
        );
        fs.bump(|s| s.lookups += 1);
        fs.republish_parent(&parent);
        return reply.created(
          &fs.config.ttl,
          &attr,
          generation(&record),
          FileHandle(0),
          fuser::FopenFlags::FOPEN_NOFLUSH,
        );
      }
      // Released with the descriptor, at `release`.
      fs.overlay().writer_opened(id);

      let record = fs
        .inodes
        .lock()
        .expect("inode table")
        .insert_lookup(path, Node::Overlay(Box::new(entry)));
      let attr = fs.attr(&record);
      let handle = fs.new_handle();
      fs.inodes.lock().expect("inode table").open(record.ino);
      let state = Arc::new(fs.kernel_or_local(&reply, record.ino, id, file, true));
      fs.files
        .lock()
        .expect("file handles")
        .insert(handle, Arc::clone(&state));
      fs.bump(|s| {
        s.lookups += 1;
        s.opens += 1;
      });
      fs.republish_parent(&parent);
      match &*state {
        FileState::Kernel { backing, .. } => {
          fs.bump(|s| s.passthrough_opens += 1);
          reply.created_passthrough(
            &fs.config.ttl,
            &attr,
            generation(&record),
            FileHandle(handle),
            fuser::FopenFlags::FOPEN_NOFLUSH,
            &backing.id,
          )
        }
        _ => reply.created(
          &fs.config.ttl,
          &attr,
          generation(&record),
          FileHandle(handle),
          fuser::FopenFlags::FOPEN_NOFLUSH,
        ),
      }
    });
  }

  fn read(
    &self,
    req: &Request,
    ino: INodeNo,
    fh: FileHandle,
    offset: u64,
    size: u32,
    _flags: OpenFlags,
    _lock_owner: Option<fuser::LockOwner>,
    reply: fuser::ReplyData,
  ) {
    let mut span = self.span(Op::Read, req, ino);
    span.bytes(u64::from(size));
    let fs = Arc::clone(&self.fs);
    let state = fs.files.lock().expect("file handles").get(&fh.0).cloned();
    let Some(state) = state else {
      if fs.zero_message_open() && fh.0 == 0 {
        let thread = req.pid();
        return self.spawn(async move {
          let _span = span;
          fs.read_unopened(ino.0, offset, size, thread, reply).await
        });
      }
      return reply.error(Errno::EBADF);
    };
    self.spawn(async move {
      let _span = span;
      let file = match &*state {
        FileState::Odb { path } => {
          // The projection read: absent blocks are fetched, resident ones
          // served, and the cost attributed to this workspace's view.
          let path = path.clone();
          let Some(store) = fs.git.store().cloned() else {
            return reply.error(Errno::EIO);
          };
          match store.read(&path, offset, size).await {
            Ok((bytes, cost)) => {
              fs.git.counters().add(&cost);
              fs.bump(|s| {
                s.reads += 1;
                s.read_bytes += bytes.len() as u64;
              });
              return reply.data(&bytes);
            }
            Err(e) => {
              // "Repacked away" is the one expected failure, and ESTALE is
              // its errno: the name is gone, not wrong (ADR 0009's retention
              // policy). Everything else is EIO.
              let errno = if e.code == ErrorCode::FailedPrecondition {
                Errno::ESTALE
              } else {
                Errno::EIO
              };
              tracing::warn!(path, offset, "odb read failed: {e}");
              fs.bump(|s| s.errors += 1);
              return reply.error(errno);
            }
          }
        }
        // The kernel reads a passthrough descriptor itself; a request for one
        // is a kernel that did not do what its open reply said.
        FileState::Kernel { .. } => return reply.error(Errno::EIO),
        FileState::Memory { bytes, .. } => {
          // A slice of the inflated blob. Nothing blocks and nothing is copied
          // beyond the reply itself.
          let start = (offset as usize).min(bytes.len());
          let end = start.saturating_add(size as usize).min(bytes.len());
          fs.bump(|s| {
            s.reads += 1;
            s.read_bytes += (end - start) as u64;
          });
          return reply.data(&bytes[start..end]);
        }
        FileState::Blob { file, .. }
        | FileState::Local { file, .. }
        | FileState::Git { file, .. } => Arc::clone(file),
      };
      // Even a page-cache hit is a blocking syscall, and ADR 0003's measurement
      // is about what one blocked worker costs the whole mount.
      let result = tokio::task::spawn_blocking(move || {
        let mut buffer = vec![0u8; size as usize];
        let read = file.read_at(&mut buffer, offset)?;
        buffer.truncate(read);
        Ok::<_, std::io::Error>(buffer)
      })
      .await;
      match result {
        Ok(Ok(bytes)) => {
          fs.bump(|s| {
            s.reads += 1;
            s.read_bytes += bytes.len() as u64;
          });
          reply.data(&bytes);
        }
        Ok(Err(_)) | Err(_) => {
          fs.bump(|s| s.errors += 1);
          reply.error(Errno::EIO);
        }
      }
    });
  }

  fn write(
    &self,
    req: &Request,
    ino: INodeNo,
    fh: FileHandle,
    offset: u64,
    data: &[u8],
    _write_flags: fuser::WriteFlags,
    _flags: OpenFlags,
    _lock_owner: Option<fuser::LockOwner>,
    reply: fuser::ReplyWrite,
  ) {
    let mut span = self.span(Op::Write, req, ino);
    span.bytes(data.len() as u64);
    let fs = Arc::clone(&self.fs);
    let state = fs.files.lock().expect("file handles").get(&fh.0).cloned();
    let Some(state) = state else {
      if fs.zero_message_open() && fh.0 == 0 {
        let data = data.to_vec();
        return self.spawn(async move {
          let _span = span;
          fs.write_unopened(ino.0, offset, &data, reply).await
        });
      }
      return reply.error(Errno::EBADF);
    };
    let data = data.to_vec();
    self.spawn(async move {
      let _span = span;
      // The passthrough write: straight to the real file. No overlay row, no
      // journal — `.git` is Git's own state and the disk is its journal.
      if let FileState::Git { file, writable } = &*state {
        if !writable {
          return reply.error(Errno::EBADF);
        }
        let file = Arc::clone(file);
        let written = tokio::task::spawn_blocking(move || file.write_at(&data, offset)).await;
        return match written {
          Ok(Ok(n)) => {
            fs.bump(|s| {
              s.writes += 1;
              s.written_bytes += n as u64;
            });
            reply.written(n as u32)
          }
          Ok(Err(e)) => {
            fs.bump(|s| s.errors += 1);
            reply.error(errno_io(&e))
          }
          Err(_) => reply.error(Errno::EIO),
        };
      }
      let (content_id, file) = match &*state {
        FileState::Local {
          content_id,
          file,
          writable: true,
        } => (*content_id, Arc::clone(file)),
        // Not `EROFS`: the filesystem is writable, this descriptor is not.
        _ => return reply.error(Errno::EBADF),
      };
      let overlay = fs.overlay();
      let written = fs
        .mutation(move || overlay.write_content(content_id, &file, offset, &data))
        .await;
      match written {
        Ok(written) => {
          fs.bump(|s| {
            s.writes += 1;
            s.written_bytes += written as u64;
          });
          // The record the kernel will consult for `size` on the next `getattr`.
          // An unlinked-but-open file has no row left, so its record is updated
          // in place instead -- otherwise `getattr` keeps reporting the size the
          // file had when its name was removed, and a read through the same
          // descriptor stops short.
          if let Some(record) = fs.record(ino.0) {
            // Only the row that still names this content: after a rename
            // over the path, the row there is another file's.
            match fs
              .overlay()
              .get(&record.path)
              .filter(|entry| entry.content.local_id() == Some(content_id))
            {
              Some(entry) => {
                fs.republish(&record.path, entry);
              }
              None => {
                if let Node::Overlay(entry) = &record.node {
                  let grown = OverlayEntry {
                    size: entry.size.max(offset.saturating_add(written as u64)),
                    ..(**entry).clone()
                  };
                  fs.inodes
                    .lock()
                    .expect("inode table")
                    .refresh(ino.0, Node::Overlay(Box::new(grown)));
                }
              }
            }
          }
          reply.written(written as u32);
        }
        Err(e) => {
          fs.bump(|s| s.errors += 1);
          reply.error(errno_of_overlay(&e));
        }
      }
    });
  }

  fn release(
    &self,
    req: &Request,
    ino: INodeNo,
    fh: FileHandle,
    _flags: OpenFlags,
    _lock_owner: Option<fuser::LockOwner>,
    _flush: bool,
    reply: fuser::ReplyEmpty,
  ) {
    let span = self.span(Op::Release, req, ino);
    let state = self.fs.files.lock().expect("file handles").remove(&fh.0);
    let fs = Arc::clone(&self.fs);
    if let Some(state) = state {
      match &*state {
        // Unpin only when this was the last reference to the state, which it is:
        // the map owned the only other `Arc`, and a concurrent `read` holding one
        // keeps the file open through its own clone.
        FileState::Blob { oid, .. } => fs.cache.release_blob(oid),
        FileState::Kernel {
          backing,
          blob,
          writer,
        } => {
          if let Some(oid) = blob {
            fs.cache.release_blob(oid);
          }
          if writer.is_some() {
            // The kernel wrote behind the daemon; read back what it left
            // before the descriptor is gone.
            self.spawn(async move {
              let _span = span;
              if let FileState::Kernel {
                backing,
                writer: Some(writer),
                ..
              } = &*state
              {
                fs.settle_writer(writer).await;
                fs.remove_writer(writer.ino);
                fs.release_backing(backing);
                fs.overlay().writer_closed(writer.content_id);
                if let Some(entry) = fs
                  .record(writer.ino)
                  .and_then(|record| fs.overlay().get(&record.path))
                {
                  fs.reference_base_later(entry);
                }
              }
              drop(state);
              fs.inodes.lock().expect("inode table").close(ino.0);
              reply.ok();
            });
            return;
          }
          fs.release_backing(backing);
        }
        // A descriptor the daemon served writes for: the row's size and mtime
        // moved in memory on each write and are committed once, here.
        FileState::Local {
          content_id,
          writable: true,
          ..
        } => {
          let content_id = *content_id;
          self.spawn(async move {
            let _span = span;
            let overlay = fs.overlay();
            let settled = fs
              .mutation({
                let overlay = Arc::clone(&overlay);
                move || overlay.settle_content(content_id)
              })
              .await;
            overlay.writer_closed(content_id);
            match settled {
              Ok(Some(entry)) => {
                let path = entry.path.clone();
                fs.republish(&path, entry.clone());
                fs.reference_base_later(entry);
              }
              Ok(None) => {}
              Err(e) => tracing::warn!(error = %e, "settling a written file's row failed"),
            }
            drop(state);
            fs.inodes.lock().expect("inode table").close(ino.0);
            reply.ok();
          });
          return;
        }
        _ => {}
      }
    }
    fs.inodes.lock().expect("inode table").close(ino.0);
    reply.ok();
  }

  fn flush(
    &self,
    req: &Request,
    ino: INodeNo,
    _fh: FileHandle,
    _lock_owner: fuser::LockOwner,
    reply: fuser::ReplyEmpty,
  ) {
    let _span = self.span(Op::Flush, req, ino);
    // Nothing is buffered above the host filesystem: a write reaches the content
    // file inside the callback that carried it, so there is nothing to flush.
    // Durability is `fsync`'s job, below. `ENOSYS` rather than success: the
    // kernel then records that this filesystem has no `flush` and never sends
    // another, which `FOPEN_NOFLUSH` alone does not achieve once the writeback
    // cache is on (ADR 0016) -- measured as 40 µs back on every `close`.
    reply.error(Errno::ENOSYS);
  }

  fn fsync(
    &self,
    req: &Request,
    _ino: INodeNo,
    fh: FileHandle,
    _datasync: bool,
    reply: fuser::ReplyEmpty,
  ) {
    let span = self.span(Op::Fsync, req, _ino);
    let fs = Arc::clone(&self.fs);
    let state = fs.files.lock().expect("file handles").get(&fh.0).cloned();
    if state.is_none() && fh.0 == 0 && fs.zero_message_open() {
      return self.spawn(async move {
        let _span = span;
        fs.fsync_unopened(_ino.0, reply).await
      });
    }
    self.spawn(async move {
      let _span = span;
      // A passthrough descriptor syncs the real file and nothing else: Git's
      // durability protocol (lockfile, fsync, rename) is talking to its own
      // directory, and the overlay journal has no part in it.
      if let Some(FileState::Git { file, .. }) = state.as_deref() {
        let file = Arc::clone(file);
        return match tokio::task::spawn_blocking(move || file.sync_all()).await {
          Ok(Ok(())) => reply.ok(),
          Ok(Err(e)) => reply.error(errno_io(&e)),
          Err(_) => reply.error(Errno::EIO),
        };
      }
      // A projected file has nothing local to make durable, and neither does a
      // blob held in memory.
      if let Some(
        FileState::Odb { .. } | FileState::Memory { .. } | FileState::Kernel { writer: None, .. },
      ) = state.as_deref()
      {
        return reply.ok();
      }
      // Both halves, and in this order: the content file, then the journal that
      // names it. The store's invariant is that a committed row's content
      // exists, and syncing the journal first would invert it for exactly the
      // window a power loss could land in.
      let file = match state.as_deref() {
        Some(FileState::Local { file, .. }) => Some(Arc::clone(file)),
        Some(FileState::Kernel {
          writer: Some(writer),
          ..
        }) => Some(Arc::clone(&writer.file)),
        _ => None,
      };
      let overlay = fs.overlay();
      let result = tokio::task::spawn_blocking(move || {
        if let Some(file) = file {
          file
            .sync_all()
            .map_err(|e| OverlayError::io(format!("syncing overlay content: {e}")))?;
        }
        overlay.sync()
      })
      .await;
      match result {
        Ok(Ok(())) => reply.ok(),
        Ok(Err(e)) => reply.error(errno_of_overlay(&e)),
        Err(_) => reply.error(Errno::EIO),
      }
    });
  }

  fn fsyncdir(
    &self,
    req: &Request,
    ino: INodeNo,
    _fh: FileHandle,
    _datasync: bool,
    reply: fuser::ReplyEmpty,
  ) {
    let span = self.span(Op::Fsyncdir, req, ino);
    let fs = Arc::clone(&self.fs);
    self.spawn(async move {
      let _span = span;
      // Routed by subtree, and this routing is load-bearing rather than tidy:
      // SQLite fsyncs the journal's own *directory* by its canonicalized
      // on-disk path — which resolves through this very mount — on some
      // commits. That request must sync the real directory and nothing else;
      // reaching `overlay.sync()` here would try to take the overlay lock the
      // committing thread already holds, and the mount would deadlock against
      // its own journal (found live, on the first `echo >>` into a workspace).
      if let Some(record) = fs.record(ino.0) {
        if record.node.is_git() {
          let git = Arc::clone(&fs.git);
          let Some(rel) = git_rel(&record.path).map(<[u8]>::to_vec) else {
            return reply.error(Errno::ESTALE);
          };
          let synced =
            tokio::task::spawn_blocking(move || std::fs::File::open(git.real(&rel))?.sync_all())
              .await;
          return match synced {
            Ok(Ok(())) => reply.ok(),
            Ok(Err(e)) => reply.error(errno_io(&e)),
            Err(_) => reply.error(Errno::EIO),
          };
        }
        if record.node.is_odb() {
          return reply.ok();
        }
      }
      let overlay = fs.overlay();
      match tokio::task::spawn_blocking(move || overlay.sync()).await {
        Ok(Ok(())) => reply.ok(),
        Ok(Err(e)) => reply.error(errno_of_overlay(&e)),
        Err(_) => reply.error(Errno::EIO),
      }
    });
  }

  fn lseek(
    &self,
    req: &Request,
    ino: INodeNo,
    _fh: FileHandle,
    offset: i64,
    whence: i32,
    reply: fuser::ReplyLseek,
  ) {
    let _span = self.span(Op::Lseek, req, ino);
    // Only `SEEK_DATA` and `SEEK_HOLE` reach a filesystem; ordinary seeks are the
    // kernel's business. Neither a Git blob nor an overlay file is sparse, so the
    // whole file is data and the only hole is at the end.
    let Some(record) = self.fs.record(ino.0) else {
      return reply.error(Errno::ESTALE);
    };
    let size = self.fs.attr(&record).size as i64;
    if offset < 0 || offset >= size {
      return reply.error(Errno::ENXIO);
    }
    match whence {
      libc::SEEK_DATA => reply.offset(offset),
      libc::SEEK_HOLE => reply.offset(size),
      _ => reply.error(Errno::EINVAL),
    }
  }

  fn opendir(&self, req: &Request, ino: INodeNo, _flags: OpenFlags, reply: fuser::ReplyOpen) {
    let _span = self.span(Op::Opendir, req, ino);
    if self.fs.zero_message_dirs() {
      // The kernel records that this filesystem has no `opendir` and never sends
      // another (nor a `releasedir`); readdir arrives with fh=0. See
      // `FsConfig::zero_message_opendir`.
      return reply.error(Errno::ENOSYS);
    }
    let Some(record) = self.fs.record(ino.0) else {
      return reply.error(Errno::ESTALE);
    };
    let state = match self.fs.dir_state(&record) {
      Ok(state) => state,
      Err(errno) => return reply.error(errno),
    };

    // The kernel may keep the listing of a merged-view directory in its page
    // cache across `opendir` calls: the base never changes under one pin, every
    // overlay mutation goes through the kernel (which bumps the directory's
    // version itself), and a re-pin invalidates the inodes it moves. The two
    // passthrough trees are excluded because the daemon writes into them
    // behind the kernel's back -- the index, `packed-refs`, the projection.
    //
    // `CACHE_DIR` alone is not enough: `fuse_dir_open` drops a directory's
    // pages on every open unless `KEEP_CACHE` is set too, and the listing
    // cache lives in those pages. Without both, the kernel refilled the cache
    // on every `opendir` and never once read from it.
    let flags = if record.node.is_git() || record.node.is_odb() {
      fuser::FopenFlags::empty()
    } else {
      fuser::FopenFlags::FOPEN_CACHE_DIR | fuser::FopenFlags::FOPEN_KEEP_CACHE
    };
    let handle = self.fs.new_handle();
    self.fs.inodes.lock().expect("inode table").open(ino.0);
    self
      .fs
      .dirs
      .lock()
      .expect("dir handles")
      .insert(handle, Arc::new(tokio::sync::Mutex::new(state)));
    reply.opened(FileHandle(handle), flags);
  }

  fn readdir(
    &self,
    req: &Request,
    ino: INodeNo,
    fh: FileHandle,
    offset: u64,
    mut reply: fuser::ReplyDirectory,
  ) {
    let span = self.span(Op::Readdir, req, ino);
    let fs = Arc::clone(&self.fs);
    let thread = req.pid();
    let (state, mut keep) = match fs.listing_state(ino.0, fh.0) {
      Ok(found) => found,
      Err(errno) => return reply.error(errno),
    };
    self.spawn(async move {
      let _span = span;
      let state_arc = state;
      let mut state = state_arc.lock().await;
      let mut cookie = offset;
      loop {
        // Two synthetic entries first. Not optional: `find`, `rm -r`, and any
        // `readdir` loop that checks for them treat their absence as a broken
        // directory.
        if cookie == 0 {
          if reply.add(INodeNo(ino.0), 1, fuser::FileType::Directory, ".") {
            break;
          }
          cookie = 1;
          continue;
        }
        if cookie == 1 {
          if reply.add(INodeNo(ino.0), 2, fuser::FileType::Directory, "..") {
            break;
          }
          cookie = 2;
          continue;
        }
        if let Err(e) = fs.fill_directory(&mut state).await {
          fs.bump(|s| s.errors += 1);
          return reply.error(errno_of(&e));
        }
        fs.keep_listing_state(ino.0, keep.take(), &state, &state_arc);
        if offset == 0 && cookie == 2 {
          fs.note_listing(thread, &state);
        }
        // Find the first child whose cookie is greater than the current offset.
        // Use partition_point for O(log n) lookup, then iterate sequentially.
        let start_idx = state
          .cookies
          .partition_point(|c| c <= &cookie);

        let Some((child_idx, &next_cookie)) = state
          .cookies
          .iter()
          .enumerate()
          .skip(start_idx)
          .next()
          .map(|(i, c)| (i, c))
        else {
          break;
        };

        let child = state.children[child_idx].clone();
        let name = child.name();
        // Inodes are still assigned here, because the caller of `readdir` will
        // almost always `stat` what it found, and assigning now keeps that
        // `lookup` from having to allocate under a different lock.
        let child_ino = {
          let path = state.path.join(&name);
          let mut table = fs.inodes.lock().expect("inode table");
          let record = table.insert_lookup(path, child.node());
          // `readdir` (unlike `readdirplus`) does *not* take a kernel reference,
          // so the lookup taken above is released immediately.
          table.forget(record.ino, 1);
          record.ino
        };
        if reply.add(
          INodeNo(child_ino),
          next_cookie,
          child.file_type(),
          OsStr::from_bytes(&name),
        ) {
          break;
        }
        cookie = next_cookie;
      }
      reply.ok();
    });
  }

  /// Every listing the kernel does not have cached arrives here (`init`
  /// asks for `DO_READDIRPLUS`), and what the reply carries depends on the
  /// caller ([`Walkers`]):
  ///
  /// * A thread that looks up the files it lists gets each entry with its
  ///   attributes. The kernel makes the dentry and inode from the reply and
  ///   takes a lookup reference on each (counted by
  ///   [`InodeTable::insert_readdirplus`]), so the `stat` that follows never
  ///   comes here. A whole-tree stat walk is one request per page of
  ///   entries instead of one per entry.
  /// * Anyone else gets plain dirents: `nodeid` 0, which the kernel passes
  ///   through as a `readdir` entry, with no dentry, inode or reference.
  ///   That is what ADR 0014 kept `readdirplus` unadvertised for -- an
  ///   inode per entry for a walk that never stats.
  ///
  /// The state is `readdir`'s: the handle's, or under zero-message opendir
  /// the one kept across the listing's calls.
  fn readdirplus(
    &self,
    req: &Request,
    ino: INodeNo,
    fh: FileHandle,
    offset: u64,
    mut reply: fuser::ReplyDirectoryPlus,
  ) {
    let span = self.span(Op::Readdirplus, req, ino);
    let fs = Arc::clone(&self.fs);
    let thread = req.pid();
    let full = fs.readdirplus_full(thread);
    let Some(self_record) = fs.record(ino.0) else {
      return reply.error(Errno::ESTALE);
    };
    let (state, mut keep) = match fs.listing_state(ino.0, fh.0) {
      Ok(found) => found,
      Err(errno) => return reply.error(errno),
    };
    self.spawn(async move {
      let _span = span;
      let state_arc = state;
      let mut state = state_arc.lock().await;
      let self_attr = fs.attr(&self_record);
      let mut cookie = offset;
      loop {
        // `.` and `..` carry attributes but no kernel reference: the protocol
        // special-cases them, and counting them as lookups would leak a record
        // for every directory the kernel ever reads.
        if cookie == 0 {
          if reply.add(
            INodeNo(ino.0),
            1,
            ".",
            &fs.config.ttl,
            &self_attr,
            GENERATION,
          ) {
            break;
          }
          cookie = 1;
          continue;
        }
        if cookie == 1 {
          if reply.add(
            INodeNo(ino.0),
            2,
            "..",
            &fs.config.ttl,
            &self_attr,
            GENERATION,
          ) {
            break;
          }
          cookie = 2;
          continue;
        }
        if let Err(e) = fs.fill_directory(&mut state).await {
          fs.bump(|s| s.errors += 1);
          return reply.error(errno_of(&e));
        }
        fs.keep_listing_state(ino.0, keep.take(), &state, &state_arc);
        if offset == 0 && cookie == 2 {
          fs.note_listing(thread, &state);
        }
        // Find the first child whose cookie is greater than the current offset.
        // Use partition_point for O(log n) lookup, then iterate sequentially.
        let start_idx = state
          .cookies
          .partition_point(|c| c <= &cookie);

        let Some((child_idx, &next_cookie)) = state
          .cookies
          .iter()
          .enumerate()
          .skip(start_idx)
          .next()
          .map(|(i, c)| (i, c))
        else {
          break;
        };

        let child = state.children[child_idx].clone();
        let name = child.name();
        let path = state.path.join(&name);
        if !full {
          // A plain dirent: `nodeid` 0 tells the kernel there is no entry to
          // link, so it takes no reference and makes no inode, exactly as
          // `readdir` would have. The number still goes in the dirent.
          let child_ino = {
            let mut table = fs.inodes.lock().expect("inode table");
            let record = table.insert_lookup(path, child.node());
            table.forget(record.ino, 1);
            record.ino
          };
          if reply.add(
            INodeNo(0),
            next_cookie,
            OsStr::from_bytes(&name),
            &Duration::ZERO,
            &dirent_attr(child_ino, child.file_type()),
            GENERATION,
          ) {
            break;
          }
          cookie = next_cookie;
          continue;
        }
        let record = fs
          .inodes
          .lock()
          .expect("inode table")
          .insert_readdirplus(path, child.node());
        let attr = fs.attr(&record);
        // Passthrough entries take the TTL lookup gives them.
        let ttl = if record.node.is_git() {
          fs.git_ttl(&record.path)
        } else {
          fs.config.ttl
        };
        if reply.add(
          INodeNo(record.ino),
          next_cookie,
          OsStr::from_bytes(&name),
          &ttl,
          &attr,
          generation(&record),
        ) {
          // The kernel did not take this entry, so the reference taken above
          // must be released or it leaks a record per full directory read.
          fs.inodes.lock().expect("inode table").forget(record.ino, 1);
          break;
        }
        fs.bump(|s| s.lookups += 1);
        cookie = next_cookie;
      }
      reply.ok();
    });
  }

  fn releasedir(
    &self,
    req: &Request,
    ino: INodeNo,
    fh: FileHandle,
    _flags: OpenFlags,
    reply: fuser::ReplyEmpty,
  ) {
    let _span = self.span(Op::Releasedir, req, ino);
    if self.fs.zero_message_dirs() && fh.0 == 0 {
      // Under zero-message opendir, the kernel never sent opendir and will
      // not send releasedir, so this is unreachable. Returning ok() anyway
      // for robustness.
      return reply.ok();
    }
    self.fs.dirs.lock().expect("dir handles").remove(&fh.0);
    self.fs.inodes.lock().expect("inode table").close(ino.0);
    reply.ok();
  }

  fn access(&self, req: &Request, ino: INodeNo, mask: AccessFlags, reply: fuser::ReplyEmpty) {
    let _span = self.span(Op::Access, req, ino);
    let Some(record) = self.fs.record(ino.0) else {
      return reply.error(Errno::ESTALE);
    };
    let attr = self.fs.attr(&record);
    if mask.contains(AccessFlags::W_OK) && record.node.is_odb() {
      // `EROFS` for the projection only. The rest of the mount — the overlay
      // view and the real `.git` — is writable, and POSIX distinguishes "you
      // may not" from "nobody may, because this is read-only".
      return reply.error(Errno::EROFS);
    }
    if mask.contains(AccessFlags::X_OK) && attr.perm & 0o111 == 0 {
      return reply.error(Errno::EACCES);
    }
    if mask.contains(AccessFlags::R_OK) && attr.perm & 0o444 == 0 {
      return reply.error(Errno::EACCES);
    }
    reply.ok();
  }

  fn statfs(&self, req: &Request, ino: INodeNo, reply: fuser::ReplyStatfs) {
    let _span = self.span(Op::Statfs, req, ino);
    // The overlay quota, not the host filesystem (DESIGN.md section 8.2, PLAN.md
    // M2.2). Reporting the host's free space would tell a build it has hundreds
    // of gigabytes when its real budget is the per-job quota, and the failure
    // would arrive as a surprise `EDQUOT` in the middle of a link step.
    const BLOCK: u64 = 4096;
    let stats = self.fs.overlay().stats();
    let blocks = stats.quota_bytes / BLOCK;
    let used = stats.local_bytes.div_ceil(BLOCK).min(blocks);
    let free = blocks - used;
    reply.statfs(
      blocks,
      free,
      free,
      // Inode counts are notional: there is no inode table to exhaust, and
      // reporting zero free makes some tools refuse to write before trying.
      1 << 20,
      (1 << 20) - stats.entries.min(1 << 20),
      BLOCK as u32,
      // `f_namemax`, not the path limit: this is what the kernel checks a
      // single component against, and reporting 4096 here let a 300-byte name
      // through into a tree nothing else could check out.
      gfs_types::limits::MAX_NAME_BYTES as u32,
      BLOCK as u32,
    );
  }

  // -------------------------------------------------------------------------
  // Mutations
  // -------------------------------------------------------------------------

  #[allow(clippy::too_many_arguments)]
  fn setattr(
    &self,
    req: &Request,
    ino: INodeNo,
    mode: Option<u32>,
    uid: Option<u32>,
    gid: Option<u32>,
    size: Option<u64>,
    // Accepted and discarded, deliberately. The mount is `noatime` (see
    // `session.rs`) and the overlay models one modification time per entry, so
    // there is no atime to set: `getattr` reports mtime for it, which is what a
    // `noatime` mount looks like, and Git could not record an atime an export
    // would have to reproduce.
    //
    // Discarded rather than refused, which is the part worth stating. `cp -p`,
    // `tar -x`, `rsync -a` and `touch` all set atime and mtime in one
    // `utimensat`, so returning an error whenever atime is requested would fail
    // every one of them — a far worse outcome than a timestamp that tracks mtime.
    // pjdfstest's `utimensat/02`, `/04`, `/05`, `/08` and `/09` fail against this
    // by design; `docs/reports/posix-conformance.md` records it as scope.
    atime: Option<fuser::TimeOrNow>,
    mtime: Option<fuser::TimeOrNow>,
    _ctime: Option<std::time::SystemTime>,
    _fh: Option<FileHandle>,
    _crtime: Option<std::time::SystemTime>,
    _chgtime: Option<std::time::SystemTime>,
    _bkuptime: Option<std::time::SystemTime>,
    _flags: Option<fuser::BsdFileFlags>,
    reply: fuser::ReplyAttr,
  ) {
    let span = self.span(Op::Setattr, req, ino);
    let fs = Arc::clone(&self.fs);
    self.spawn(async move {
      let _span = span;
      let Some(record) = fs.record(ino.0) else {
        return reply.error(Errno::ESTALE);
      };
      if record.node.is_odb() {
        // A `utimensat` on the projection is Git *freshening* a pack: before
        // writing an object it already has, `freshen_packed_object()` touches
        // the containing pack so `gc` will not prune it, and reads a failed
        // touch as "cannot vouch for this object" -- so it writes a duplicate
        // loose copy instead. Refusing this cost the first commit in a
        // workspace thousands of redundant objects.
        //
        // Accepted as a no-op rather than refused, because there is nothing here
        // for it to change and nothing for `gc` to prune: the projection's
        // mtimes are synthetic and its packs are the server's. Anything that
        // would really alter the projection -- a mode, a size, an owner -- is
        // still EROFS.
        let times_only = mode.is_none() && size.is_none() && uid.is_none() && gid.is_none();
        if times_only && (atime.is_some() || mtime.is_some()) {
          return reply.attr(&fs.config.ttl, &fs.attr(&record));
        }
        return reply.error(Errno::EROFS);
      }
      // The passthrough setattr: chmod, truncate, and utimens land on the real
      // file, exactly as they would without the mount in between. `tar -x` and
      // `cp -a` over a `.git` are the callers that need the times.
      if record.node.is_git() {
        let Some(rel) = git_rel(&record.path).map(<[u8]>::to_vec) else {
          return reply.error(Errno::ESTALE);
        };
        let git = Arc::clone(&fs.git);
        let requested_mtime = mtime.map(|m| match m {
          fuser::TimeOrNow::SpecificTime(t) => t,
          fuser::TimeOrNow::Now => std::time::SystemTime::now(),
        });
        let outcome = tokio::task::spawn_blocking(move || {
          let real = git.real(&rel);
          if let Some(mode) = mode {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&real, std::fs::Permissions::from_mode(mode & 0o7777))?;
          }
          if let Some(size) = size {
            std::fs::OpenOptions::new()
              .write(true)
              .open(&real)
              .and_then(|f| f.set_len(size))?;
          }
          if requested_mtime.is_some() {
            crate::passthrough::set_times(&real, None, requested_mtime)?;
          }
          git.stat(&rel)
        })
        .await;
        return match outcome {
          Ok(Ok(meta)) => {
            let refreshed = {
              let mut table = fs.inodes.lock().expect("inode table");
              table.refresh(record.ino, Node::Git(meta));
              table.get(record.ino)
            };
            match refreshed {
              Some(record) => reply.attr(&fs.git_ttl(&record.path), &fs.attr(&record)),
              None => reply.error(Errno::ESTALE),
            }
          }
          Ok(Err(e)) => reply.error(errno_io(&e)),
          Err(_) => reply.error(Errno::EIO),
        };
      }
      let base = match &record.node {
        Node::Overlay(entry) => entry.base.clone(),
        Node::Base(entry) => base_facts(entry),
        Node::Git(_) | Node::Odb(_) => None,
      };

      if let Some(size) = size {
        // Truncating to zero replaces the whole file, so the old bytes are never
        // fetched. Any other size needs them.
        let _claim = match fs.copy_up(&record, size == 0).await {
          Ok(entry) => entry
            .content
            .local_id()
            .map(|id| WriteClaim::new(fs.overlay(), id)),
          Err(e) => return reply.error(errno_of(&e)),
        };
        let overlay = fs.overlay();
        let path = record.path.clone();
        if let Err(e) = fs.mutation(move || overlay.truncate(&path, size)).await {
          return reply.error(errno_of_overlay(&e));
        }
      }

      if let Some(mode) = mode {
        let overlay = fs.overlay();
        let path = record.path.clone();
        let base = base.clone();
        let ino = record.ino;
        let executable = mode & 0o111 != 0;
        if let Err(e) = fs
          .mutation(move || overlay.set_executable(&path, base, ino, executable))
          .await
        {
          return reply.error(errno_of_overlay(&e));
        }
      }

      if let Some(mtime) = mtime {
        let requested = match mtime {
          fuser::TimeOrNow::SpecificTime(t) => Some(Timestamp::from_system_time(t)),
          fuser::TimeOrNow::Now => None,
        };
        let overlay = fs.overlay();
        let path = record.path.clone();
        let base = base.clone();
        let ino = record.ino;
        // `touch .` on the workspace root: the root keeps its times in meta
        // rather than in a row, so it cannot go through `set_times`.
        let outcome = if path.is_empty() {
          fs.mutation(move || overlay.touch_root(requested).map(|_| ()))
            .await
        } else {
          fs.mutation(move || overlay.set_times(&path, base, ino, requested).map(|_| ()))
            .await
        };
        if let Err(e) = outcome {
          return reply.error(errno_of_overlay(&e));
        }
      }

      // Nothing asked for: `truncate`-less `utimensat`-less `chmod`-less
      // `setattr` still has to answer with the current attributes.
      match fs.overlay().get(&record.path) {
        Some(entry) => {
          let attr = fs.republish(&record.path, entry);
          reply.attr(&fs.config.ttl, &attr);
        }
        None => reply.attr(&fs.config.ttl, &fs.attr(&record)),
      }
    });
  }

  fn mkdir(
    &self,
    req: &Request,
    parent: INodeNo,
    name: &OsStr,
    _mode: u32,
    _umask: u32,
    reply: fuser::ReplyEntry,
  ) {
    let mut span = self.span(Op::Mkdir, req, parent);
    span.name(name.as_bytes());
    let fs = Arc::clone(&self.fs);
    let name = name.as_bytes().to_vec();
    self.spawn(async move {
      let _span = span;
      let Some(parent) = fs.record(parent.0) else {
        return reply.error(Errno::ESTALE);
      };
      if parent.node.is_odb() {
        return reply.error(Errno::EROFS);
      }
      if let Err(e) = check_name(&name) {
        return reply.error(e);
      }
      let path = parent.path.join(&name);
      if parent.node.is_git() {
        // The passthrough mkdir: loose-object fan-out directories
        // (`objects/ab/`) are the common caller.
        return match fs
          .git_mutate_entry(&path, |real| std::fs::create_dir(real))
          .await
        {
          Ok(record) => reply.entry(&fs.git_ttl(&record.path), &fs.attr(&record), generation(&record)),
          Err(errno) => {
            fs.bump(|s| s.errors += 1);
            reply.error(errno)
          }
        };
      }
      let resolved = match fs.resolve_path(&path).await {
        Ok(resolved) => resolved,
        Err(e) => return reply.error(errno_of(&e)),
      };
      let overlay = fs.overlay();
      let dir = Parent::new(parent.ino, Gfs::parent_base(&parent));
      let target = path.clone();
      let ino = fs.number_for(&path);
      match fs
        .mutation(move || overlay.mkdir(&target, resolved.base, dir, ino))
        .await
      {
        Ok(entry) => {
          let record = fs
            .inodes
            .lock()
            .expect("inode table")
            .insert_lookup(path, Node::Overlay(Box::new(entry)));
          fs.bump(|s| s.lookups += 1);
          fs.republish_parent(&parent);
          reply.entry(&fs.config.ttl, &fs.attr(&record), generation(&record));
        }
        Err(e) => {
          fs.bump(|s| s.errors += 1);
          reply.error(errno_of_overlay(&e));
        }
      }
    });
  }

  fn symlink(
    &self,
    req: &Request,
    parent: INodeNo,
    name: &OsStr,
    link: &std::path::Path,
    reply: fuser::ReplyEntry,
  ) {
    let mut span = self.span(Op::Symlink, req, parent);
    span.name(name.as_bytes());
    let fs = Arc::clone(&self.fs);
    let name = name.as_bytes().to_vec();
    let target = link.as_os_str().as_bytes().to_vec();
    self.spawn(async move {
      let _span = span;
      let Some(parent) = fs.record(parent.0) else {
        return reply.error(Errno::ESTALE);
      };
      if parent.node.is_odb() {
        return reply.error(Errno::EROFS);
      }
      if let Err(e) = check_name(&name) {
        return reply.error(e);
      }
      let path = parent.path.join(&name);
      if parent.node.is_git() {
        let target = std::path::PathBuf::from(std::ffi::OsStr::from_bytes(&target).to_os_string());
        return match fs
          .git_mutate_entry(&path, move |real| std::os::unix::fs::symlink(&target, real))
          .await
        {
          Ok(record) => reply.entry(&fs.git_ttl(&record.path), &fs.attr(&record), generation(&record)),
          Err(errno) => {
            fs.bump(|s| s.errors += 1);
            reply.error(errno)
          }
        };
      }
      let resolved = match fs.resolve_path(&path).await {
        Ok(resolved) => resolved,
        Err(e) => return reply.error(errno_of(&e)),
      };
      let overlay = fs.overlay();
      let dir = Parent::new(parent.ino, Gfs::parent_base(&parent));
      let link_path = path.clone();
      let ino = fs.number_for(&path);
      match fs
        .mutation(move || overlay.symlink(&link_path, &target, resolved.base, dir, ino))
        .await
      {
        Ok(entry) => {
          let record = fs
            .inodes
            .lock()
            .expect("inode table")
            .insert_lookup(path, Node::Overlay(Box::new(entry)));
          fs.bump(|s| s.lookups += 1);
          fs.republish_parent(&parent);
          reply.entry(&fs.config.ttl, &fs.attr(&record), generation(&record));
        }
        Err(e) => {
          fs.bump(|s| s.errors += 1);
          reply.error(errno_of_overlay(&e));
        }
      }
    });
  }

  fn unlink(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: fuser::ReplyEmpty) {
    let mut span = self.span(Op::Unlink, req, parent);
    span.name(name.as_bytes());
    let fs = Arc::clone(&self.fs);
    let name = name.as_bytes().to_vec();
    self.spawn(async move {
      let _span = span;
      match fs.remove_child(parent.0, &name, false).await {
        Ok(()) => reply.ok(),
        Err(e) => reply.error(e),
      }
    });
  }

  fn rmdir(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: fuser::ReplyEmpty) {
    let mut span = self.span(Op::Rmdir, req, parent);
    span.name(name.as_bytes());
    let fs = Arc::clone(&self.fs);
    let name = name.as_bytes().to_vec();
    self.spawn(async move {
      let _span = span;
      match fs.remove_child(parent.0, &name, true).await {
        Ok(()) => reply.ok(),
        Err(e) => reply.error(e),
      }
    });
  }

  fn rename(
    &self,
    req: &Request,
    parent: INodeNo,
    name: &OsStr,
    newparent: INodeNo,
    newname: &OsStr,
    flags: fuser::RenameFlags,
    reply: fuser::ReplyEmpty,
  ) {
    let mut span = self.span(Op::Rename, req, parent);
    span.name(name.as_bytes());
    span.to(newparent.0, newname.as_bytes());
    let fs = Arc::clone(&self.fs);
    let name = name.as_bytes().to_vec();
    let newname = newname.as_bytes().to_vec();
    self.spawn(async move {
      let _span = span;
      match fs
        .rename_child(parent.0, &name, newparent.0, &newname, flags)
        .await
      {
        Ok(()) => reply.ok(),
        Err(e) => reply.error(e),
      }
    });
  }

  fn link(
    &self,
    req: &Request,
    ino: INodeNo,
    newparent: INodeNo,
    newname: &OsStr,
    reply: fuser::ReplyEntry,
  ) {
    let mut span = self.span(Op::Link, req, ino);
    span.to(newparent.0, newname.as_bytes());
    // Inside `.git`, hard links are real: `git clone --local` and pack
    // plumbing use them, and the passthrough forwards to a filesystem that
    // has them. Everywhere else `EPERM` stands — not `EROFS` — because
    // DESIGN.md section 8.2 fixes hard links as unsupported in the tree: Git
    // has no hard links to model and the overlay does not model them either.
    let fs = Arc::clone(&self.fs);
    let newname = newname.as_bytes().to_vec();
    self.spawn(async move {
      let _span = span;
      let (Some(source), Some(parent)) = (fs.record(ino.0), fs.record(newparent.0)) else {
        return reply.error(Errno::ESTALE);
      };
      if !(source.node.is_git() && parent.node.is_git()) {
        return reply.error(Errno::EPERM);
      }
      if let Err(e) = check_name(&newname) {
        return reply.error(e);
      }
      let Some(source_rel) = git_rel(&source.path).map(<[u8]>::to_vec) else {
        return reply.error(Errno::EPERM);
      };
      if odb_rel(&source_rel).is_some() {
        return reply.error(Errno::EROFS);
      }
      let path = parent.path.join(&newname);
      let git = Arc::clone(&fs.git);
      match fs
        .git_mutate_entry(&path, move |real| {
          std::fs::hard_link(git.real(&source_rel), real)
        })
        .await
      {
        Ok(record) => reply.entry(&fs.git_ttl(&record.path), &fs.attr(&record), generation(&record)),
        Err(errno) => {
          fs.bump(|s| s.errors += 1);
          reply.error(errno)
        }
      }
    });
  }

  fn mknod(
    &self,
    req: &Request,
    parent: INodeNo,
    name: &OsStr,
    mode: u32,
    _umask: u32,
    _rdev: u32,
    reply: fuser::ReplyEntry,
  ) {
    let mut span = self.span(Op::Mknod, req, parent);
    span.name(name.as_bytes());
    // Device nodes, FIFOs, and sockets are documented unsupported (DESIGN.md
    // section 8.2): none of them can be exported as a Git tree entry. A plain
    // file through `mknod` rather than `create` is rare but legal, and it is the
    // one form that has a representation, so it is refused with `EPERM` rather
    // than silently created as something else.
    let _ = mode;
    reply.error(Errno::EPERM);
  }

  fn fallocate(
    &self,
    req: &Request,
    ino: INodeNo,
    _fh: FileHandle,
    offset: u64,
    length: u64,
    mode: i32,
    reply: fuser::ReplyEmpty,
  ) {
    let span = self.span(Op::Fallocate, req, ino);
    // Only plain allocation. `FALLOC_FL_PUNCH_HOLE` and friends would need sparse
    // overlay files, which have no Git representation, so they are refused rather
    // than silently written as zeroes.
    if mode != 0 {
      return reply.error(Errno::EOPNOTSUPP);
    }
    let fs = Arc::clone(&self.fs);
    self.spawn(async move {
      let _span = span;
      let Some(record) = fs.record(ino.0) else {
        return reply.error(Errno::ESTALE);
      };
      if record.node.is_odb() {
        return reply.error(Errno::EROFS);
      }
      if record.node.is_git() {
        // Plain allocation on a real file: extend it, matching the overlay's
        // semantics below. Git itself never calls this; `pjdfstest` does.
        let wanted = offset.saturating_add(length);
        return match fs
          .git_mutate(&record.path, move |real| {
            let file = std::fs::OpenOptions::new().write(true).open(real)?;
            if file.metadata()?.len() < wanted {
              file.set_len(wanted)?;
            }
            Ok(())
          })
          .await
        {
          Ok(()) => reply.ok(),
          Err(errno) => reply.error(errno),
        };
      }
      let _claim = match fs.copy_up(&record, false).await {
        Ok(entry) => entry
          .content
          .local_id()
          .map(|id| WriteClaim::new(fs.overlay(), id)),
        Err(e) => return reply.error(errno_of(&e)),
      };
      let wanted = offset.saturating_add(length);
      let current = fs.overlay().get(&record.path).map(|e| e.size).unwrap_or(0);
      if wanted <= current {
        return reply.ok();
      }
      let overlay = fs.overlay();
      let path = record.path.clone();
      match fs.mutation(move || overlay.truncate(&path, wanted)).await {
        Ok(entry) => {
          fs.republish(&record.path, entry);
          reply.ok();
        }
        Err(e) => reply.error(errno_of_overlay(&e)),
      }
    });
  }

  fn setxattr(
    &self,
    req: &Request,
    ino: INodeNo,
    _name: &OsStr,
    _value: &[u8],
    _flags: i32,
    _position: u32,
    reply: fuser::ReplyEmpty,
  ) {
    let _span = self.span(Op::Setxattr, req, ino);
    reply.error(Errno::ENOTSUP);
  }

  fn removexattr(&self, req: &Request, ino: INodeNo, _name: &OsStr, reply: fuser::ReplyEmpty) {
    let _span = self.span(Op::Removexattr, req, ino);
    reply.error(Errno::ENOTSUP);
  }

  fn getxattr(
    &self,
    req: &Request,
    ino: INodeNo,
    _name: &OsStr,
    _size: u32,
    reply: fuser::ReplyXattr,
  ) {
    let _span = self.span(Op::Getxattr, req, ino);
    // Documented unsupported in the MVP (DESIGN.md section 8.2). `ENOTSUP` rather
    // than `ENOSYS` so tools that probe for xattrs -- `cp -a`, `tar`, `rsync` --
    // treat it as "this filesystem has none" and continue.
    reply.error(Errno::ENOTSUP);
  }

  fn listxattr(&self, req: &Request, ino: INodeNo, _size: u32, reply: fuser::ReplyXattr) {
    let _span = self.span(Op::Listxattr, req, ino);
    reply.error(Errno::ENOTSUP);
  }
}

impl Gfs {
  /// Run a passthrough mutation that creates `path`, stat what it made, and
  /// publish the record for the reply.
  ///
  /// The projection subtree is refused before the disk is touched: `.git/gfs/
  /// objects` is not backed by the real directory, and a mutation that landed
  /// there on disk would create the merged namespace ADR 0011 forbids.
  async fn git_mutate_entry<F>(&self, path: &BytePath, op: F) -> Result<Record, Errno>
  where
    F: FnOnce(&std::path::Path) -> std::io::Result<()> + Send + 'static,
  {
    let Some(rel) = git_rel(path).map(<[u8]>::to_vec) else {
      return Err(Errno::EROFS);
    };
    if odb_rel(&rel).is_some() {
      return Err(Errno::EROFS);
    }
    let git = Arc::clone(&self.git);
    let meta = tokio::task::spawn_blocking(move || {
      op(&git.real(&rel))?;
      git.stat(&rel)
    })
    .await
    .map_err(|_| Errno::EIO)?
    .map_err(|e| errno_io(&e))?;
    let record = self
      .inodes
      .lock()
      .expect("inode table")
      .insert_lookup(path.clone(), Node::Git(meta));
    self.bump(|s| s.lookups += 1);
    Ok(record)
  }

  /// A passthrough removal or rename: the operation itself, no record to
  /// publish.
  async fn git_mutate<F>(&self, path: &BytePath, op: F) -> Result<(), Errno>
  where
    F: FnOnce(&std::path::Path) -> std::io::Result<()> + Send + 'static,
  {
    let Some(rel) = git_rel(path).map(<[u8]>::to_vec) else {
      return Err(Errno::EROFS);
    };
    if odb_rel(&rel).is_some() {
      return Err(Errno::EROFS);
    }
    let git = Arc::clone(&self.git);
    tokio::task::spawn_blocking(move || op(&git.real(&rel)))
      .await
      .map_err(|_| Errno::EIO)?
      .map_err(|e| errno_io(&e))
  }

  /// `unlink` and `rmdir`, which differ only in what they expect to find.
  async fn remove_child(&self, parent: u64, name: &[u8], expect_dir: bool) -> Result<(), Errno> {
    let parent = self.record(parent).ok_or(Errno::ESTALE)?;
    if parent.node.is_odb() {
      return Err(Errno::EROFS);
    }
    let path = parent.path.join(name);
    if parent.node.is_git() {
      // The kernel may still read the file through an inode it holds: keep a
      // descriptor on it before its last name goes (zero-message open).
      let victim = if expect_dir { None } else { self.git_victim(&path) };
      let (victim_ino, cached) = match victim {
        Some((ino, cached)) => (Some(ino), cached),
        None => (None, None),
      };
      let opened = std::sync::Arc::new(std::sync::Mutex::new(None));
      let slot = Arc::clone(&opened);
      let open_first = victim_ino.is_some() && cached.is_none();
      self
        .git_mutate(&path, move |real| {
          if expect_dir {
            std::fs::remove_dir(real)
          } else {
            if open_first {
              *slot.lock().expect("victim") = open_victim(real);
            }
            std::fs::remove_file(real)
          }
        })
        .await?;
      self.inodes.lock().expect("inode table").removed(&path);
      if let Some(ino) = victim_ino {
        let file = cached.or_else(|| opened.lock().expect("victim").take());
        if let Some(file) = file {
          self.park_git(ino, file);
        }
      }
      return Ok(());
    }
    let resolved = self.resolve_path(&path).await.map_err(|e| errno_of(&e))?;
    if resolved.node.is_none() {
      return Err(Errno::ENOENT);
    }
    let empty = if expect_dir {
      self
        .merged_dir_is_empty(&path)
        .await
        .map_err(|e| errno_of(&e))?
    } else {
      true
    };
    let overlay = self.overlay();
    let target = path.clone();
    let dir = Parent::new(parent.ino, Gfs::parent_base(&parent));
    self
      .mutation(move || overlay.remove(&target, resolved.base, dir, expect_dir, empty))
      .await
      .map_err(|e| errno_of_overlay(&e))?;
    self.inodes.lock().expect("inode table").removed(&path);
    self.reap_released();
    self.republish_parent(&parent);
    Ok(())
  }

  /// Put a parent directory's new timestamps where `getattr` will find them.
  ///
  /// The overlay advanced them in the same transaction as the child's row
  /// (`gfs_overlay::Parent`); this only republishes the row into the inode
  /// table, which is what `getattr` and `lookup` answer from. Without it a
  /// directory reported the pinned commit's snapshot time forever, and a build
  /// system or watcher keyed on directory mtime -- the ordinary way to notice
  /// that something appeared in a directory -- saw nothing change.
  ///
  /// The root has no row; its times live in the journal's meta table and
  /// [`Gfs::attr`] reads them on every call.
  fn republish_parent(&self, parent: &Record) {
    if parent.node.is_git() || parent.node.is_odb() || parent.path.is_empty() {
      return;
    }
    if let Some(entry) = self.overlay().get(&parent.path) {
      self.republish(&parent.path, entry);
    }
  }

  async fn rename_child(
    &self,
    parent: u64,
    name: &[u8],
    newparent: u64,
    newname: &[u8],
    flags: fuser::RenameFlags,
  ) -> Result<(), Errno> {
    // `RENAME_EXCHANGE` would need two paths to swap atomically, which the
    // journal can express but nothing in the pilot's tooling uses. `EINVAL` is
    // what a filesystem returns for a flag it does not implement, and it is what
    // `renameat2` callers already handle.
    if flags.contains(fuser::RenameFlags::RENAME_EXCHANGE)
      || flags.contains(fuser::RenameFlags::RENAME_WHITEOUT)
    {
      return Err(Errno::EINVAL);
    }
    let no_replace = flags.contains(fuser::RenameFlags::RENAME_NOREPLACE);

    let from_parent = self.record(parent).ok_or(Errno::ESTALE)?;
    let to_parent = self.record(newparent).ok_or(Errno::ESTALE)?;
    if from_parent.node.is_odb() || to_parent.node.is_odb() {
      return Err(Errno::EROFS);
    }
    // A rename never crosses the passthrough boundary: `.git` and the tree
    // are different worlds with different backing, and `EXDEV` is what makes
    // `mv` fall back to copy+delete — the only correct translation.
    if from_parent.node.is_git() != to_parent.node.is_git() {
      return Err(Errno::EXDEV);
    }
    check_name(newname)?;
    let from = from_parent.path.join(name);
    let to = to_parent.path.join(newname);

    if from_parent.node.is_git() {
      let (Some(from_rel), Some(to_rel)) = (git_rel(&from), git_rel(&to)) else {
        return Err(Errno::EXDEV);
      };
      if odb_rel(from_rel).is_some() || odb_rel(to_rel).is_some() {
        return Err(Errno::EROFS);
      }
      let (from_rel, to_rel) = (from_rel.to_vec(), to_rel.to_vec());
      let git = Arc::clone(&self.git);
      // Git's lockfile protocol renames `index.lock` over `index` while
      // gitstatusd may have the old index mapped: under zero-message open
      // the kernel reads that inode through the daemon, so a descriptor on
      // the file being replaced is taken first and parked on its inode.
      let (victim_ino, cached) = match self.git_victim(&to) {
        Some((ino, cached)) => (Some(ino), cached),
        None => (None, None),
      };
      let open_first = victim_ino.is_some() && cached.is_none();
      let victim = tokio::task::spawn_blocking(move || {
        let target = git.real(&to_rel);
        // Emulated rather than `renameat2`: Git's own atomicity protocol is
        // `O_EXCL` create plus plain rename, so the small window here is not
        // one Git stands in.
        if no_replace && std::fs::symlink_metadata(&target).is_ok() {
          return Err(std::io::Error::from_raw_os_error(libc::EEXIST));
        }
        let victim = if open_first { open_victim(&target) } else { None };
        std::fs::rename(git.real(&from_rel), target)?;
        Ok(victim)
      })
      .await
      .map_err(|_| Errno::EIO)?
      .map_err(|e| errno_io(&e))?;
      if let Some(ino) = victim_ino {
        if let Some(file) = cached.or(victim) {
          self.park_git(ino, file);
        }
      }
      // The kernel relinks the dentry it has; the table must follow, exactly
      // as in the overlay case below. Git records carry no per-path state
      // beyond the meta snapshot, so no refresh pass is needed.
      let _ = self
        .inodes
        .lock()
        .expect("inode table")
        .rename_subtree(&from, &to);
      return Ok(());
    }

    let source = self.resolve_path(&from).await.map_err(|e| errno_of(&e))?;
    let Some(source_node) = &source.node else {
      return Err(Errno::ENOENT);
    };
    let target = self.resolve_path(&to).await.map_err(|e| errno_of(&e))?;

    let source_is_dir = match source_node {
      Node::Base(entry) => entry.kind.is_dir_like(),
      Node::Overlay(entry) => entry.kind.is_dir(),
      Node::Git(_) | Node::Odb(_) => return Err(Errno::EXDEV),
    };
    let descendants = if source_is_dir {
      self
        .base_descendants(&from)
        .await
        .map_err(|e| errno_of(&e))?
    } else {
      Vec::new()
    };
    // Only a directory can be "not empty", and asking the server to list a file
    // is an invalid request that surfaces as a confusing `EINVAL` on the rename.
    let target_is_dir = match &target.node {
      Some(Node::Base(entry)) => entry.kind.is_dir_like(),
      Some(Node::Overlay(entry)) => entry.kind.is_dir(),
      Some(Node::Git(meta)) => meta.is_dir(),
      Some(Node::Odb(node)) => node.is_dir(),
      None => false,
    };
    let to_empty = if target_is_dir {
      self
        .merged_dir_is_empty(&to)
        .await
        .map_err(|e| errno_of(&e))?
    } else {
      true
    };

    let overlay = self.overlay();
    let from_dir = Parent::new(from_parent.ino, Gfs::parent_base(&from_parent));
    let to_dir = Parent::new(to_parent.ino, Gfs::parent_base(&to_parent));
    let (from_path, to_path) = (from.clone(), to.clone());
    let from_base = source.base.clone();
    let to_base = target.base.clone();
    let from_ino = self.number_for(&from);
    self
      .mutation(move || {
        overlay.rename(
          &from_path,
          from_ino,
          from_base,
          from_dir,
          &to_path,
          to_base,
          to_dir,
          &descendants,
          to_empty,
          no_replace,
        )
      })
      .await
      .map_err(|e| errno_of_overlay(&e))?;
    self.reap_released();

    // The kernel relinks the dentry it already has rather than looking the
    // destination up again, so every inode number under `from` is now the
    // kernel's number for the corresponding path under `to`. A table that did not
    // follow would answer the next request for the destination out of the
    // source's record -- which is exactly what a moved directory listing empty
    // looks like.
    let moved = self
      .inodes
      .lock()
      .expect("inode table")
      .rename_subtree(&from, &to);
    for (ino, path) in moved {
      if let Some(entry) = self.pinned().overlay.get(&path) {
        self
          .inodes
          .lock()
          .expect("inode table")
          .refresh(ino, Node::Overlay(Box::new(entry)));
      }
    }
    // Both ends: the entry left one directory and arrived in another.
    self.republish_parent(&from_parent);
    if to_parent.path != from_parent.path {
      self.republish_parent(&to_parent);
    }
    Ok(())
  }
}

/// The snapshot root as a tree entry.
///
/// Synthesized from the commit's tree OID rather than fetched. `CreateMount`
/// already returned it, and a round trip to be told that the root of a tree is a
/// directory would be a network call whose answer is known before it is made.
pub fn root_entry(tree: ObjectId) -> TreeEntryInfo {
  TreeEntryInfo {
    path: BytePath::root(),
    kind: EntryKind::Directory,
    mode: gfs_types::mode::DIRECTORY,
    oid: tree,
    size: 0,
    symlink_target: None,
    blob_ticket: None,
  }
}

/// The attribute block for a cached negative lookup. Only the inode number is
/// read by the kernel, and zero is what marks the entry negative.
fn negative_attr() -> FileAttr {
  FileAttr {
    ino: INodeNo(0),
    size: 0,
    blocks: 0,
    atime: std::time::UNIX_EPOCH,
    mtime: std::time::UNIX_EPOCH,
    ctime: std::time::UNIX_EPOCH,
    crtime: std::time::UNIX_EPOCH,
    kind: fuser::FileType::RegularFile,
    perm: 0,
    nlink: 0,
    uid: 0,
    gid: 0,
    rdev: 0,
    blksize: 4096,
    flags: 0,
  }
}

/// What a plain dirent in a `readdirplus` reply needs: the number and the
/// type. The kernel reads nothing else of an entry whose `nodeid` is 0.
fn dirent_attr(ino: u64, kind: fuser::FileType) -> FileAttr {
  FileAttr {
    ino: INodeNo(ino),
    kind,
    ..negative_attr()
  }
}

fn file_type(kind: EntryKind) -> fuser::FileType {
  match kind {
    EntryKind::Directory | EntryKind::Gitlink => fuser::FileType::Directory,
    EntryKind::Symlink => fuser::FileType::Symlink,
    _ => fuser::FileType::RegularFile,
  }
}

fn read_all(file: &std::fs::File, size: u64) -> Result<Vec<u8>, GfsError> {
  let mut buffer = vec![0u8; size as usize];
  let read = file.read_at(&mut buffer, 0).map_err(|e| {
    GfsError::new(
      ErrorCode::Unavailable,
      format!("reading a blob: {}", e.kind()),
    )
  })?;
  buffer.truncate(read);
  Ok(buffer)
}

/// Compute a stable cookie for a directory entry name.
///
/// The cookie must be stable across multiple `readdir` calls and survive
/// concurrent mutations to the directory. It is used as the FUSE offset,
/// which the kernel passes back on the next `readdir` to resume listing.
///
/// Offsets 0, 1, 2 are reserved for `.`, `..`, and the initial marker.
/// Entry cookies are computed as a 63-bit hash with a fixed seed, ensuring
/// they never collide with the reserved values.
///
/// Collisions are handled deterministically: the name is lexicographically
/// ordered to ensure consistent ordering across multiple calls.
/// The high 55 bits of a directory entry's readdir cookie: a hash of the
/// name, fixed across restarts, with the low 8 bits left for the rank among
/// names that share it (see [`compute_and_sort_cookies_and_children`]).
///
/// The FNV pass alone is not enough: its last step xors the final byte into
/// the low 8 bits, which this clears, so `f00080` .. `f00089` all shared one
/// base and were told apart only by rank. Under zero-message opendir the
/// listing is rebuilt per page, so a reader that unlinked the low ranks it
/// had already seen renumbered the rest below its offset and never saw them
/// (78 of 5 000 files left behind by a read-and-unlink loop). The finalizer
/// (MurmurHash3's fmix64) spreads every byte over every bit, which makes a
/// shared base a 2^-55 event per pair, and the renumbering with it.
fn entry_hash_base(name: &[u8]) -> u64 {
  const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
  const FNV_PRIME: u64 = 0x100000001b3;
  let mut hash = FNV_OFFSET_BASIS;
  for &byte in name {
    hash ^= u64::from(byte);
    hash = hash.wrapping_mul(FNV_PRIME);
  }
  hash ^= hash >> 33;
  hash = hash.wrapping_mul(0xff51_afd7_ed55_8ccd);
  hash ^= hash >> 33;
  hash = hash.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
  hash ^= hash >> 33;
  // Below 0x100 the rank could reach 0, 1 or 2: the start, `.` and `..`.
  (hash & 0x7fff_ffff_ffff_ff00).max(0x100)
}

/// Compute stable cookie from hash base and collision rank.
/// Rank (0-255) is OR'd into the low 8 bits of base.
/// A directory can have up to 256 entries with the same hash base before
/// collisions become ambiguous; this is an extremely rare edge case.
fn entry_cookie(base: u64, rank: u8) -> u64 {
  (base & 0x7fff_ffff_ffff_ff00) | (rank as u64)
}

/// Compute stable cookies for a directory's children, handling hash collisions.
/// Sorts children and returns parallel sorted cookies.
/// Collisions (same hash base) are handled by assigning ranks 0-255 based
/// on lexicographic name order within each collision group.
/// Returns (reordered_children, cookies) both sorted by cookie.
fn compute_and_sort_cookies_and_children(children: Vec<Child>) -> (Vec<Child>, Vec<u64>) {
  // Collect (hash_base, name, original_child, index) for each child
  let mut entries: Vec<(u64, Vec<u8>, Child, usize)> = children
    .into_iter()
    .enumerate()
    .map(|(i, child)| (entry_hash_base(&child.name()), child.name(), child, i))
    .collect();

  // Sort by (hash_base, name) to group collisions together and get deterministic order
  entries.sort_by(|a, b| {
    if a.0 == b.0 {
      a.1.cmp(&b.1)  // Within same hash base, sort by name
    } else {
      a.0.cmp(&b.0)
    }
  });

  // Assign ranks and compute cookies in sorted order
  let mut sorted_children = Vec::new();
  let mut sorted_cookies = Vec::new();
  let mut rank: u8 = 0;
  let mut last_base: u64 = 0;

  for (base, _name, child, _orig_idx) in entries {
    if base != last_base {
      rank = 0;
      last_base = base;
    }
    let cookie = entry_cookie(base, rank);
    sorted_children.push(child);
    sorted_cookies.push(cookie);
    rank = rank.saturating_add(1);
  }

  (sorted_children, sorted_cookies)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_negative_entry_is_signalled_by_inode_zero() {
    // The whole mechanism: a nonzero TTL with inode zero is what tells the kernel
    // to remember the absence instead of asking again.
    assert_eq!(negative_attr().ino, INodeNo(0));
    assert!(FsConfig::default().negative_ttl > Duration::ZERO);
  }

  #[test]
  fn a_gitlink_reports_as_a_directory() {
    assert_eq!(file_type(EntryKind::Gitlink), fuser::FileType::Directory);
    assert_eq!(
      file_type(EntryKind::Unsupported(0o120_755)),
      fuser::FileType::RegularFile
    );
  }

  #[test]
  fn an_unmodelled_git_mode_yields_no_base_facts() {
    // A mutation against a gitlink or an unknown mode must be refused rather
    // than recorded against facts the overlay cannot represent.
    let entry = |kind| TreeEntryInfo {
      path: BytePath::new(b"x".to_vec()),
      kind,
      mode: 0,
      oid: ObjectId::from_raw(gfs_types::HashAlgorithm::Sha1, &[1; 20]).unwrap(),
      size: 0,
      symlink_target: None,
      blob_ticket: None,
    };
    assert!(base_facts(&entry(EntryKind::Regular)).is_some());
    assert!(base_facts(&entry(EntryKind::Gitlink)).is_none());
    assert!(base_facts(&entry(EntryKind::Unsupported(0o120_755))).is_none());
  }
}
