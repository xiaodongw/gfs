//! One mounted workspace: its lease, its pinned commit, and its control socket.
//!
//! A [`Mount`] is everything that belongs to one workspace and nothing that
//! belongs to the process. [`crate::host`] owns however many of these a
//! `gfs-fuse` process is serving, which is why none of the state here is global:
//! every lock and cache handle is per-instance, so a mount that fails does so
//! alone.
//!
//! # Ordering is the whole design
//!
//! `CreateMount` **first**, then `mount.json`, then the FUSE session, then
//! publication. DESIGN.md section 7.1 makes `CreateMount` one atomic server-side
//! operation — resolve, authorize, write a `PREPARING` lease, create the
//! reachability anchor, mark it `ACTIVE` — so that there is no client-visible gap
//! between resolving a selector and pinning what it resolved to. A daemon that
//! mounted first and leased afterwards would have a window in which a force push
//! prunes the commit it is about to serve.
//!
//! Teardown runs in the opposite order: unpublish, unmount, release. Releasing
//! the lease while a mount can still read through it is the same window with the
//! sign flipped.
//!
//! # Re-pinning, and why it happens in place
//!
//! `gfs switch`, `gfs refresh`, and the re-pin after `gfs commit` all do the same
//! thing: resolve a selector, take out a lease on what it resolved to, and point
//! this filesystem at it. The mount does not move, the workspace path does not
//! change, and no second FUSE session is created.
//!
//! M2 did the opposite — a whole new generation at a new mount point, published
//! by swapping a symlink — for a guarantee that no reader ever observes a mixture
//! of two commits. ADR 0003's second amendment withdraws it. The guarantee was
//! strictly stronger than the one Git gives (`git switch` rewrites a working tree
//! in place and offers open descriptors nothing at all), and it was paid for with
//! the property this project exists to provide: a workspace that behaves like a
//! Git checkout. A symlinked workspace means `getcwd(2)` reports the generation
//! directory, so every tool that resolves its own working directory — which is
//! every tool that is not a shell — ends up pinned to a generation that the next
//! switch retires underneath it.
//!
//! What survives from the old model is the part that was load-bearing:
//!
//! * an **open descriptor keeps reading what it opened**, because a `FileState`
//!   holds a materialized cache file or overlay content file and never re-reads
//!   through the client. This costs nothing and needs no lease, which is why the
//!   old generation's lease can be released as soon as the swap is done.
//! * the kernel is **told** what changed, rather than left to time out. Every
//!   dentry the mount handed out, every name it answered as absent, and every
//!   `.git` file the re-seed wrote is invalidated after the swap, so the next
//!   access re-resolves against the new commit.
//!
//! What is genuinely given up: a job whose working directory exists on the old
//! commit and not on the new one gets `ENOENT` afterwards, which is what `git
//! switch` does.
//!
//! # Failure surfaces, it does not accumulate
//!
//! A renewal failure is counted and reported (ADR 0006: warn at two consecutive
//! failures). It does not stop the heartbeat, because the whole point of grace is
//! that a transient control-plane outage should be survivable.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gfs_overlay::{Binding, Overlay, OverlayConfig};
use gfs_proto::v1;
use gfs_types::error::{ErrorCode, GfsError};
use gfs_types::{
  HashAlgorithm, LeasePolicy, LeaseState, MountId, ObjectId, RepositoryId, Timestamp,
};

use crate::cache::BlobCache;
use crate::client::SnapshotClient;
use crate::control::{MountReport, RefreshReport, Request, Response};
use crate::fs::{FsConfig, Gfs, GfsFilesystem};
use crate::gitdir::GitDirFacts;
use crate::lease::{LeaseHealth, LeaseMonitor};
use crate::passthrough::{GitDirHandle, GitPassthrough, GIT_DIR_NAME};
use crate::publish::{DirectMountPublisher, MountPublisher};
use crate::session::MountConfig;
use crate::source::{MountBinding, SnapshotSource};
use crate::state::{
  prepare_state_dir, state_dir_for_workspace, workspace_control_socket, LeaseRecord, MountOptions,
  MountState,
};

#[derive(Clone, Debug)]
pub struct MountSpec {
  pub workspace: PathBuf,
  pub cache_dir: PathBuf,
  pub grpc_endpoint: String,
  pub http_endpoint: String,
  pub token: String,
  pub repository_id: RepositoryId,
  pub revision_selector: String,
  pub cache_quota_bytes: u64,
  pub fs: FsConfig,
  pub overlay: OverlayConfig,
  pub mount: MountConfig,
  pub lease_policy: LeasePolicy,
  /// Local mode (ADR 0013): read from this clone instead of the gateway named
  /// by the endpoints above, which are then unused.
  pub local_clone: Option<PathBuf>,
  /// Local mode: inflate the pinned tree's blobs into the source's memory in
  /// the background once the mount is up, so the first read of a file costs
  /// what the second does. Ignored without `local_clone`.
  pub prewarm: bool,
  /// A remount's recorded pin: resolved instead of `revision_selector`.
  pub pin: Option<crate::state::RecordedPin>,
}

/// How much of the tree a prewarm inflates: the source's blob memory, so
/// nothing it warms is evicted by the warming itself; and no single blob
/// above the cap, because a build's hot set is small files.
const PREWARM_BYTES: u64 = crate::local::BLOB_MEMORY_BYTES;
const PREWARM_MAX_BLOB_BYTES: u64 = 8 * 1024 * 1024;
const PREWARM_CONCURRENCY: usize = 8;

/// A background inflate of the pinned tree (`gfs mount --local --prewarm`).
#[derive(Debug, Default)]
pub struct Prewarm {
  done: AtomicBool,
  blobs: std::sync::atomic::AtomicU64,
  bytes: std::sync::atomic::AtomicU64,
  elapsed_ms: std::sync::atomic::AtomicU64,
}

impl Prewarm {
  pub fn report(&self) -> crate::control::PrewarmReport {
    crate::control::PrewarmReport {
      done: self.done.load(Ordering::Relaxed),
      blobs: self.blobs.load(Ordering::Relaxed),
      bytes: self.bytes.load(Ordering::Relaxed),
      elapsed_ms: self.elapsed_ms.load(Ordering::Relaxed),
    }
  }

  /// Walk the tree in order, then inflate the regular blobs that fit the
  /// budget, a few at a time. Errors are logged and skipped: a prewarm that
  /// stops early has only left the mount as it was.
  async fn run(self: Arc<Self>, client: Arc<dyn crate::source::SnapshotSource>) {
    let started = std::time::Instant::now();
    let mut token = Vec::new();
    let mut planned = 0u64;
    let mut seen = std::collections::HashSet::new();
    let mut queue = Vec::new();
    'pages: loop {
      let page = match client
        .list_tree(
          &gfs_types::BytePath::root(),
          token,
          gfs_types::limits::MAX_TREE_PAGE_ENTRIES as u32,
        )
        .await
      {
        Ok(page) => page,
        Err(e) => {
          tracing::warn!("prewarm stopped listing the tree: {e}");
          break;
        }
      };
      for entry in page.entries {
        let regular = matches!(
          entry.kind,
          gfs_types::EntryKind::Regular | gfs_types::EntryKind::Executable
        );
        if !regular || entry.size > PREWARM_MAX_BLOB_BYTES || !seen.insert(entry.oid.clone()) {
          continue;
        }
        if planned + entry.size > PREWARM_BYTES {
          break 'pages;
        }
        planned += entry.size;
        queue.push(entry.oid);
      }
      if page.next_page_token.is_empty() {
        break;
      }
      token = page.next_page_token;
    }
    let semaphore = Arc::new(tokio::sync::Semaphore::new(PREWARM_CONCURRENCY));
    let mut tasks = tokio::task::JoinSet::new();
    for oid in queue {
      let permit = match Arc::clone(&semaphore).acquire_owned().await {
        Ok(permit) => permit,
        Err(_) => break,
      };
      let client = Arc::clone(&client);
      let progress = Arc::clone(&self);
      tasks.spawn(async move {
        let _permit = permit;
        if let Ok(bytes) = client.read_blob_shared(&oid, "").await {
          progress.blobs.fetch_add(1, Ordering::Relaxed);
          progress
            .bytes
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        }
      });
    }
    while tasks.join_next().await.is_some() {}
    self
      .elapsed_ms
      .store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
    self.done.store(true, Ordering::Relaxed);
    tracing::info!(
      blobs = self.blobs.load(Ordering::Relaxed),
      bytes = self.bytes.load(Ordering::Relaxed),
      elapsed_ms = self.elapsed_ms.load(Ordering::Relaxed),
      "prewarm finished"
    );
  }
}

/// What stands behind a mount's object store.
#[derive(Debug)]
pub enum Backing {
  /// The gateway's object database, projected and block-cached (ADR 0009).
  Remote(Arc<crate::odb::OdbProjection>),
  /// A clone on this machine, borrowed through `alternates` (ADR 0013).
  Local(Arc<crate::local::LocalRepository>),
}

/// One path's contribution to a commit.
#[derive(Clone, Debug)]
pub enum CommitChange {
  Upsert {
    path: gfs_types::BytePath,
    mode: u32,
    content: Vec<u8>,
  },
  Delete {
    path: gfs_types::BytePath,
  },
}

/// Everything a commit needs from the workspace.
#[derive(Clone, Debug)]
pub struct PendingCommit {
  /// What the workspace diverged from. The server refuses if the branch has
  /// moved past this, rather than committing over someone else's work.
  pub base_commit: ObjectId,
  pub changes: Vec<CommitChange>,
  /// Directories the overlay deleted without per-file rows. Expanded by the
  /// server, which has the base tree; the workspace does not.
  pub deleted_directories: Vec<gfs_types::BytePath>,
}

/// Read one changed path's bytes out of the overlay.
///
/// A symlink's target is its content, and it is held in the entry rather than in
/// the content store -- reading it as a file would fail on the missing local id.
fn read_overlay_content(
  overlay: &Overlay,
  entry: &gfs_overlay::OverlayEntry,
) -> Result<Vec<u8>, GfsError> {
  if let Some(target) = &entry.symlink_target {
    return Ok(target.clone());
  }
  use std::io::Read;
  let mut file = overlay
    .open_content(entry)
    .map_err(crate::fs::overlay_as_service_error)?;
  let mut bytes = Vec::with_capacity(entry.size as usize);
  file
    .read_to_end(&mut bytes)
    .map_err(|e| GfsError::internal(format!("reading workspace content: {e}")))?;
  Ok(bytes)
}

/// What the mount is currently looking at.
///
/// The filesystem, the FUSE session, and the mount point are deliberately *not*
/// in here: they outlive every pin, which is the whole point of re-pinning in
/// place. This is only what a `gfs switch` replaces.
struct Pin {
  /// Counts re-pins. Not a generation — nothing is kept alive alongside it — but
  /// the `.git` surface reports it and an operator watching `gfs inspect` can
  /// tell one switch from the next.
  epoch: u64,
  client: Arc<dyn SnapshotSource>,
  monitor: Arc<LeaseMonitor>,
  commit: ObjectId,
  tree: ObjectId,
  ref_name: Option<String>,
  snapshot_time: Timestamp,
}

impl std::fmt::Debug for Pin {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Pin")
      .field("epoch", &self.epoch)
      .field("commit", &self.commit)
      .finish_non_exhaustive()
  }
}

/// How long an unmount may wait for the kernel before it is forced.
///
/// A plain `umount` of a filesystem with an open descriptor fails with `EBUSY`,
/// and `fuser`'s `umount_and_join` then waits for a session thread that will not
/// exit — so an unbounded teardown hangs for as long as one process holds one
/// file. That is the wrong failure for job cleanup: ADR 0003 already establishes
/// that a leaked mount point is visible and inert (`ENOTCONN`), while a cleanup
/// step that never returns strands the whole job.
const UNMOUNT_TIMEOUT: Duration = Duration::from_secs(5);

/// What the filesystem's request trace reports through: this workspace's
/// label and, when the host keeps one, the operation log. A log directory that
/// cannot be created costs the log, never the mount.
fn observer(fs: &Arc<Gfs>, workspace: &Path, config: &FsConfig) -> crate::trace::Observer {
  let oplog = config.oplog_dir.as_ref().and_then(|dir| {
    match crate::oplog::Writer::shared(dir) {
      Ok(writer) => Some(crate::oplog::OpLog::new(writer, config.slow_request)),
      Err(e) => {
        tracing::warn!(dir = %dir.display(), error = %e, "the operation log is off");
        None
      }
    }
  });
  let weak = Arc::downgrade(fs);
  crate::trace::Observer {
    workspace: workspace.display().to_string().into(),
    oplog,
    resolve: Box::new(move |ino| weak.upgrade()?.path_of(ino)),
  }
}

/// The fusectl entry of the connection serving `mountpoint`, read while it is
/// still mounted.
///
/// Taken from this process's mount table -- the topmost `fuse.gfs` mount at
/// exactly this path -- rather than from a `stat`, and only when the entry
/// exists under `/sys/fs/fuse/connections`: that directory also lists every
/// other user's and process's connections, so a number read from anything but
/// our own live mount would abort someone else's filesystem.
fn fuse_connection_of(mountpoint: &Path) -> Option<PathBuf> {
  let table = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
  let canonical = std::fs::canonicalize(mountpoint).ok()?;
  let wanted = canonical.to_str()?;
  let dev = table.lines().rev().find_map(|line| {
    let fields: Vec<&str> = line.split(' ').collect();
    let separator = fields.iter().position(|f| *f == "-")?;
    let point = fields.get(4)?.replace("\\040", " ");
    (point == wanted && fields.get(separator + 1)? == &"fuse.gfs").then(|| fields[2])
  })?;
  let (major, minor) = dev.split_once(':')?;
  if major != "0" {
    return None;
  }
  let entry = PathBuf::from(format!("/sys/fs/fuse/connections/{minor}"));
  entry.is_dir().then_some(entry)
}

/// Unmount, and force it if the kernel will not cooperate in time.
///
/// The lazy unmount detaches the mount point immediately and lets the kernel
/// release it once the last descriptor closes, which is exactly the semantics a
/// teardown wants: the workspace stops being reachable now, and the process that
/// is still reading finishes reading.
///
/// `connection` is the mount's fusectl entry, from [`fuse_connection_of`] at
/// mount time: the last resort when even the lazy unmount does not end it.
async fn unmount_session(
  session: fuser::BackgroundSession,
  mountpoint: PathBuf,
  connection: Option<PathBuf>,
) {
  let mut joined = Box::pin(tokio::task::spawn_blocking(move || {
    session.umount_and_join()
  }));
  if tokio::time::timeout(UNMOUNT_TIMEOUT, &mut joined)
    .await
    .is_ok()
  {
    return;
  }
  tracing::warn!(
    mountpoint = %mountpoint.display(),
    "the mount is still busy after the unmount timeout; forcing a lazy unmount"
  );
  let _ = std::process::Command::new("fusermount3")
    .args(["-u", "-z"])
    .arg(&mountpoint)
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .status();
  if tokio::time::timeout(UNMOUNT_TIMEOUT, &mut joined).await.is_ok() {
    return;
  }
  // Seen after a status storm on universe (2026-10-10): every mount detached,
  // nothing anywhere held a file, a cwd or a mapping in it, and still the
  // kernel never ended the connection -- the session's readers sat in
  // `fuse_dev_do_read` and the host could not exit even on SIGTERM. Aborting
  // the connection is what the kernel offers for exactly this; it ends the
  // readers at once.
  let Some(connection) = connection else {
    tracing::error!(
      mountpoint = %mountpoint.display(),
      "the FUSE session thread did not exit even after a lazy unmount"
    );
    return;
  };
  tracing::warn!(
    mountpoint = %mountpoint.display(),
    connection = %connection.display(),
    "the FUSE session thread did not exit after a lazy unmount; aborting the connection"
  );
  if let Err(e) = std::fs::write(connection.join("abort"), b"1") {
    tracing::error!(connection = %connection.display(), error = %e, "could not abort the FUSE connection");
    return;
  }
  if tokio::time::timeout(UNMOUNT_TIMEOUT, &mut joined).await.is_err() {
    tracing::error!(
      mountpoint = %mountpoint.display(),
      "the FUSE session thread did not exit even after aborting its connection"
    );
  }
}

impl Pin {
  /// Release the lease this pin held.
  ///
  /// Called *after* the filesystem has been re-pointed at the replacement, so
  /// nothing is reading through it any more. There is no unmount here and no
  /// waiting for handles to drain: a descriptor opened before the swap reads a
  /// materialized file, not the pinned commit, so the lease it was created under
  /// is already unreferenced. The overlay is not this pin's to clean up any
  /// more: it lives for the mount and was already re-bound to the new pin.
  async fn release(self) {
    if let Err(e) = self.client.release_mount(self.monitor.mount_id()).await {
      // Not fatal: the lease expires on its own. Logged because a release that
      // keeps failing means orphan leases are accumulating somewhere.
      tracing::warn!(epoch = self.epoch, error = %e.message, "releasing the lease failed");
    }
  }
}

pub struct Mount {
  config: MountSpec,
  /// The selector the next re-pin resolves.
  ///
  /// Held here rather than in `config` because `switch` changes it: a view is
  /// re-pointed at another branch by resolving a *different* selector, which is
  /// the same machinery `refresh` uses. The config's value is the starting one.
  selector: Mutex<String>,
  /// The work branch this view is on, when it is on one.
  ///
  /// Separate from `selector` because the selector is a resolved commit -- the
  /// reserved namespace cannot be named as a revision -- so the branch name
  /// would otherwise be lost the moment it was resolved, and `gfs commit` needs
  /// to know which ref to advance.
  work_branch: Mutex<Option<String>>,
  cache: Arc<BlobCache>,
  /// The per-repository object-database projection this workspace borrows.
  /// Held so the projection outlives every workspace that references it
  /// (ADR 0009). `None` in local mode, where there is nothing to project.
  odb: Option<Arc<crate::odb::OdbProjection>>,
  /// Local mode's clone, shared by every workspace mounted from it.
  local: Option<Arc<crate::local::LocalRepository>>,
  /// The retained handle to the real `.git` (ADR 0011). Opened before the
  /// workspace was mounted over its directory; everything the daemon does to
  /// its own state afterwards resolves through it, because the on-disk path
  /// now resolves into the mount.
  git: Arc<GitDirHandle>,
  /// A linked worktree of the clone (`crate::worktree`): its admin directory,
  /// which is the git dir `git` holds. `None` for a self-contained `.git`.
  worktree_admin: Option<PathBuf>,
  /// Held for its descriptor: a linked worktree's overlay content is read and
  /// written through it once the mount shadows the folder.
  _overlay_home: Option<Arc<GitDirHandle>>,
  /// The one overlay, for the life of the mount. Opened — SQLite connection
  /// and all — *before* the workspace was mounted over, because SQLite
  /// resolves symlinks in database paths: reopening it later, even through
  /// the retained `/proc` handle, would resolve back to the on-disk path and
  /// open the daemon's own journal through the daemon's own mount. A repin
  /// re-binds it in place instead ([`Overlay::rebind`]).
  overlay: Arc<Overlay>,
  publisher: Box<dyn MountPublisher>,
  /// The filesystem, created once and re-pointed by every switch. Outlives every
  /// [`Pin`], which is what makes the workspace path stable.
  fs: Arc<Gfs>,
  /// The background prewarm, when the mount asked for one.
  prewarm: Option<Arc<Prewarm>>,
  /// The one FUSE session. `None` only after shutdown has taken it.
  session: Mutex<Option<fuser::BackgroundSession>>,
  current: Mutex<Pin>,
  /// Serializes re-pins against each other.
  ///
  /// A `tokio` lock rather than a `std` one because the critical section awaits:
  /// two concurrent switches that interleaved their `CreateMount` and their swap
  /// would leave the filesystem on one commit and `mount.json` naming another.
  repinning: tokio::sync::Mutex<()>,
  shutting_down: AtomicBool,
  /// Set once the teardown has finished. Every caller of
  /// [`Mount::shutdown`] waits on it, so a second `Unmount` -- the control
  /// socket serves requests concurrently -- answers only once the first's
  /// unmount is really done, never before it.
  teardown: tokio::sync::OnceCell<()>,
  /// The connection's fusectl entry, for a teardown the kernel will not end
  /// (see [`unmount_session`]).
  connection: Option<PathBuf>,
}

impl std::fmt::Debug for Mount {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Mount")
      .field("workspace", &self.config.workspace)
      .finish_non_exhaustive()
  }
}

impl Mount {
  /// Create the lease, mount, and publish. Returns once the workspace is usable.
  ///
  /// The blob cache is passed in rather than opened here because it is the one
  /// thing a mount does *not* own alone: two mounts of the same repository on one
  /// host share it, and a cache opened per mount would make `--cache-quota` mean
  /// "per mount" rather than "per host". [`crate::host::MountHost`] keeps the
  /// registry that decides which mounts get the same handle.
  pub async fn start(
    config: MountSpec,
    cache: Arc<BlobCache>,
    backing: Backing,
  ) -> Result<Arc<Self>, GfsError> {
    let (odb, local) = match backing {
      Backing::Remote(odb) => (Some(odb), None),
      Backing::Local(local) => (None, Some(local)),
    };
    // Absolute before anything else, so the daemon keeps working if something
    // later changes its working directory, and so `mount.json` names a path an
    // orchestrator cleaning up after a crash can act on without knowing where
    // the daemon was started.
    let mut config = MountSpec {
      workspace: absolute(&config.workspace)?,
      cache_dir: absolute(&config.cache_dir)?,
      ..config
    };
    if local.is_some() {
      // Nothing crosses a network in local mode, so there is nothing for the
      // hydration budget to bound and nothing for the read detector to fetch
      // ahead of — blobs are served from memory, not copied into the cache.
      // Nor for the walk detector to batch: a local listing is one libgit2
      // call, and a walk prefetch is a serial traversal every miss under it
      // waits on — on universe, gitstatusd's 32 threads and an `ls` behind one
      // core, where listing per directory runs on all of them.
      config.fs.hydration_budget_bytes = 0;
      config.fs.read_prefetch_threshold = 0;
      config.fs.walk_prefetch_threshold = 0;
    }
    // Recovery ordering (ADR 0011, load-bearing): lazy-unmount whatever a dead
    // daemon left over the workspace, *then* open the real `.git`, then mount.
    // Opening first would open through the dead mount and get ENOTCONN.
    adopt_or_refuse_workspace(&config.workspace)?;

    // Local mode mounts a linked worktree of the clone (`crate::worktree`),
    // its git dir an admin directory in the clone and `.git` a gitfile --
    // unless the folder already holds a self-contained `.git` from before
    // that layout, which it keeps, local commits and all.
    let dotgit = config.workspace.join(GIT_DIR_NAME);
    let worktree = match &local {
      Some(local) if !dotgit.is_dir() => {
        let common = clone_common_dir(local);
        let admin = crate::worktree::gitfile_target(&config.workspace)
          .unwrap_or_else(|| crate::worktree::admin_dir(&common, &config.workspace));
        Some((admin, common))
      }
      _ => None,
    };
    let worktree_admin = worktree.as_ref().map(|(admin, _)| admin.clone());
    let real_git = worktree_admin.clone().unwrap_or_else(|| dotgit.clone());
    // Whether this call created the git dir, so a mount the server rejects can
    // remove exactly what it made: `CreateMount` runs after the directories
    // exist (the overlay needs them), but a refused mount must still leave no
    // trace behind — an orchestrator distinguishes "never mounted" from
    // "mounted and crashed" by what is on disk.
    let fresh = !real_git.exists();
    if let Some((admin, common)) = &worktree {
      crate::worktree::register(common, admin, &config.workspace)?;
    }
    prepare_state_dir(&real_git.join(crate::passthrough::STATE_SUBDIR))?;

    // The retained handle: the one way to the state once the mount shadows it.
    // A linked worktree's state is outside the mount, so the handle is only a
    // convenience there; what the mount serves at `.git` is then the gitfile,
    // through a handle of its own.
    let git = Arc::new(GitDirHandle::open(&real_git)?);
    let served_git = match &worktree {
      Some(_) => Arc::new(GitDirHandle::open(&dotgit)?),
      None => Arc::clone(&git),
    };
    // A linked worktree's overlay stays in the folder, under the mount point
    // (`OVERLAY_HOME`), reached after the mount through a handle of its own; a
    // self-contained `.git` keeps it in its state directory.
    let overlay_home = config.workspace.join(crate::passthrough::OVERLAY_HOME);
    let overlay_handle = match &worktree {
      Some(_) => {
        prepare_state_dir(&overlay_home)?;
        Some(Arc::new(GitDirHandle::open(&overlay_home)?))
      }
      None => None,
    };

    // A leftover `.git` from a previous session may hold local commits: a
    // `HEAD` past the last seeded commit. They are the agent's work, and the
    // seed below rewriting the branch ref is the one thing that would strand
    // them — so when the pin resolves to the very commit they were made on,
    // the mount adopts them instead (seed around the refs, keep the index,
    // let the overlay's binding check adopt the matching edits). Only a pin
    // that actually moves off their base is refused, below, once the selector
    // has been resolved and the two can be compared.
    let local_commits = match (
      crate::gitdir::local_head(git.root()),
      crate::gitdir::seeded_commit(git.root()),
    ) {
      (Some(local), Some(seeded)) if local != seeded => Some((local, seeded)),
      _ => None,
    };

    let publisher: Box<dyn MountPublisher> =
      Box::new(DirectMountPublisher::new(config.workspace.clone())?);

    let unwind = |e: GfsError| {
      if fresh {
        let _ = std::fs::remove_dir_all(&real_git);
        if worktree.is_some() {
          let _ = std::fs::remove_file(&dotgit);
          let _ = std::fs::remove_dir_all(&overlay_home);
        }
        let _ = std::fs::remove_dir(&config.workspace);
      }
      e
    };
    // A remount goes back to the commit it was on and keeps the ref it was
    // on (see `RecordedPin`); the selector stays the one `refresh` follows.
    let selector = match &config.pin {
      Some(pin) => pin.commit.clone(),
      None => config.revision_selector.clone(),
    };
    let step = std::time::Instant::now();
    let mut resolved = resolve_pin(&config, local.as_ref(), &selector, 1)
      .await
      .map_err(unwind)?;
    let resolve_ms = step.elapsed().as_millis();
    if let Some(pin) = &config.pin {
      resolved.facts.ref_name = pin.ref_name.clone();
      resolved.pin.ref_name = pin.ref_name.clone();
    }
    resolved.facts.worktree_admin = worktree_admin.clone();
    // A branch another worktree has checked out -- the clone's own `master`,
    // most often -- is mounted detached at its tip, as `git worktree add
    // --detach` would: two worktrees on one branch would each move it under
    // the other's index.
    if let (Some((admin, common)), Some(name)) = (&worktree, resolved.facts.ref_name.clone()) {
      if let Some(other) = crate::worktree::checked_out_elsewhere(common, admin, &name) {
        tracing::warn!(
          branch = %name,
          worktree = %other.display(),
          "the branch is checked out in another worktree; mounting detached at its tip"
        );
        resolved.facts.ref_name = None;
        resolved.pin.ref_name = None;
      }
    }
    // The refusal half of the local-commits story, now that the selector is a
    // commit and the two can be compared. Mounting past the base would need a
    // rebase nobody asked for; mounting *at* it (the arm below) is how the
    // commits get pushed or exported. Checked before the overlay opens, so
    // its binding check never sees the moved pin and never drops the edits
    // that belong with the local commits.
    if let Some((local_head, seeded)) = &local_commits {
      // A linked worktree's commits moved the clone's branch itself, so the
      // branch now resolves to them rather than to their base. That is the
      // same workspace coming back, not a request to move: mount at the base
      // the overlay and the view were on, as a remount of the commit would.
      if worktree.is_some() && resolved.pin.commit.to_hex() == *local_head {
        let ref_name = resolved.facts.ref_name.clone();
        let at_base = resolve_pin(&config, local.as_ref(), seeded, 1)
          .await
          .map_err(unwind)?;
        // The first resolution anchored its commit in the clone; that anchor
        // is released, or it would outlive every mount.
        std::mem::replace(&mut resolved, at_base).pin.release().await;
        resolved.facts.ref_name = ref_name.clone();
        resolved.pin.ref_name = ref_name;
        resolved.facts.worktree_admin = worktree_admin.clone();
      }
    }
    if let Some((local, seeded)) = &local_commits {
      let pinned = resolved.pin.commit.to_hex();
      if pinned != *seeded {
        return Err(unwind(GfsError::new(
          ErrorCode::FailedPrecondition,
          format!(
            "this workspace has local commits based on {} ({} is ahead of it), and \
             the requested revision resolves elsewhere ({}); mount at their base \
             (`gfs mount --rev {}`) to push or export them, or remove {} to discard \
             them",
            seeded.get(..12).unwrap_or(seeded),
            local.get(..12).unwrap_or(local),
            pinned.get(..12).unwrap_or(&pinned),
            seeded.get(..12).unwrap_or(seeded),
            real_git.display(),
          ),
        )));
      }
      tracing::info!(
        local = %local,
        base = %seeded,
        "adopting local commits left by a previous session"
      );
    }
    // The one overlay, opened at the *on-disk* path while it still resolves
    // to the real directory — this is the last moment that is true, and the
    // SQLite connection opened here is the one the mount keeps for its life.
    // The binding check inside `Overlay::open` does real work: a daemon
    // restarted against a moved branch cannot silently adopt the previous
    // pin's edits.
    let step = std::time::Instant::now();
    let (overlay_dir, overlay_store) = match &overlay_handle {
      Some(handle) => (overlay_home.join("overlay"), handle.root().join("overlay")),
      None => (
        git.real_path().join(crate::passthrough::STATE_SUBDIR).join("overlay"),
        git.state_dir().join("overlay"),
      ),
    };
    let overlay = open_overlay(&config, &overlay_dir, &overlay_store, &resolved).map_err(unwind)?;
    let overlay_ms = step.elapsed().as_millis();
    // The real `.git` (ADR 0009): seeded on local disk before the mount
    // shadows it, `objects/info/alternates` pointing at the projection with a
    // relative path. The index the gateway built is fetched once; a failure
    // there degrades to no index -- `git status` would report every file
    // deleted, which is wrong -- so it fails the mount instead. Adopted local
    // commits keep their own index (and refs) instead: the gateway's index
    // describes the pin, and their `HEAD` is past it.
    let step = std::time::Instant::now();
    let index = if local_commits.is_some() {
      None
    } else {
      Some(
        resolved
          .pin
          .client
          .commit_index(&resolved.pin.commit)
          .await
          .map_err(unwind)?,
      )
    };
    // Fetching the index loads the tree snapshot with it; adopted local
    // commits skipped that, and their mount must not lose the snapshot too.
    resolved.pin.client.load_tree_snapshot().await;
    let index_ms = step.elapsed().as_millis();
    let step = std::time::Instant::now();
    crate::gitdir::seed_git_dir(&crate::gitdir::SeedSpec {
      git_dir: git.root(),
      facts: &resolved.facts,
      index: index.as_deref(),
      preserve_local_head: local_commits.is_some(),
      workspace: Some(&config.workspace),
      instance_id: overlay.instance_id(),
      track_upstream: true,
    })?;
    let seed_ms = step.elapsed().as_millis();
    let fs = Gfs::new(
      Arc::clone(&resolved.pin.client),
      Arc::clone(&cache),
      Arc::new(GitPassthrough::new(
        served_git,
        odb.as_ref().map(|odb| Arc::clone(&odb.store)),
      )),
      Arc::clone(&overlay),
      resolved.root,
      config.fs.clone(),
    );
    fs.trace.attach(observer(&fs, &config.workspace, &config.fs));

    // A mount whose kernel sends no `release` settles written rows on a
    // timer instead; the sweep ends with the filesystem.
    tokio::spawn(Gfs::run_settle_sweep(Arc::downgrade(&fs)));
    tokio::spawn(Gfs::run_name_sweep(Arc::downgrade(&fs)));
    let prewarm_client = Arc::clone(&resolved.pin.client);
    let mountpoint = publisher.mountpoint().to_path_buf();
    let session = crate::session::spawn_mount(
      GfsFilesystem::new(Arc::clone(&fs), tokio::runtime::Handle::current()),
      &mountpoint,
      &config.mount,
    )?;
    fs.set_notifier(session.notifier());
    publisher.publish()?;

    let connection = fuse_connection_of(publisher.mountpoint());
    tracing::info!(
      mountpoint = %publisher.mountpoint().display(),
      connection = ?connection,
      resolve_ms,
      overlay_ms,
      index_ms,
      seed_ms,
      "mounted"
    );

    let mount = Arc::new(Mount {
      cache,
      odb,
      local,
      git,
      worktree_admin,
      _overlay_home: overlay_handle,
      overlay,
      publisher,
      fs,
      session: Mutex::new(Some(session)),
      current: Mutex::new(resolved.pin),
      repinning: tokio::sync::Mutex::new(()),
      shutting_down: AtomicBool::new(false),
      teardown: tokio::sync::OnceCell::new(),
      selector: Mutex::new(config.revision_selector.clone()),
      work_branch: Mutex::new(None),
      prewarm: (config.prewarm && config.local_clone.is_some())
        .then(|| Arc::new(Prewarm::default())),
      connection,
      config,
    });
    mount.persist()?;
    if let Some(prewarm) = &mount.prewarm {
      tokio::spawn(Arc::clone(prewarm).run(prewarm_client));
    }
    Ok(mount)
  }

  /// Where this mount's state lives, through the retained handle: valid after
  /// the workspace is shadowed, which is when it is needed.
  fn state_dir(&self) -> PathBuf {
    self.git.state_dir()
  }

  /// The state directory's on-disk location, for reports: what an operator or
  /// an orchestrator would act on from outside this process.
  fn state_dir_on_disk(&self) -> PathBuf {
    match &self.worktree_admin {
      Some(admin) => admin.join(crate::passthrough::STATE_SUBDIR),
      None => state_dir_for_workspace(&self.config.workspace),
    }
  }

  pub fn config(&self) -> &MountSpec {
    &self.config
  }

  /// Whether the kernel serves opens on this mount from backing files.
  pub fn passthrough_active(&self) -> bool {
    self.fs.passthrough_active()
  }

  /// A one-line view of this mount, for the host's `ListMounts`.
  pub fn summary(&self) -> crate::control::MountSummary {
    let current = self.current.lock().expect("current pin");
    crate::control::MountSummary {
      workspace: self.config.workspace.clone(),
      state_dir: self.state_dir_on_disk(),
      repository_id: self.config.repository_id.as_str().to_owned(),
      mount_id: current.monitor.mount_id().as_str().to_owned(),
      revision_selector: self.selector.lock().expect("selector").clone(),
      commit: current.commit.to_qualified(),
      generation: current.epoch,
      health: current.monitor.health().state,
    }
  }

  pub fn control_socket(&self) -> PathBuf {
    workspace_control_socket(&self.config.workspace)
  }

  fn persist(&self) -> Result<(), GfsError> {
    self.record(LeaseState::Active)
  }

  /// Write `mount.json`. `Released` is what a teardown short of an explicit
  /// unmount leaves: the record a remount reads, holding no credential, since
  /// the lease it named is gone.
  fn record(&self, lease: LeaseState) -> Result<(), GfsError> {
    let current = self.current.lock().expect("current pin");
    let health = current.monitor.health();
    let config = &self.config;
    MountState {
      state_format_version: gfs_types::STATE_FORMAT_VERSION,
      api_version: gfs_types::API_VERSION.to_owned(),
      mount_id: current.monitor.mount_id().as_str().to_owned(),
      repository_id: self.config.repository_id.as_str().to_owned(),
      revision_selector: self.selector.lock().expect("selector").clone(),
      commit: current.commit.to_qualified(),
      tree: current.tree.to_qualified(),
      ref_name: current.ref_name.clone(),
      snapshot_time: current.snapshot_time,
      grpc_endpoint: self.config.grpc_endpoint.clone(),
      http_endpoint: self.config.http_endpoint.clone(),
      local_clone: self.config.local_clone.clone(),
      workspace: self.config.workspace.clone(),
      generation: current.epoch,
      lease: LeaseRecord {
        state: lease,
        expires_at: health.lease_expiry,
        heartbeat_interval_secs: health.heartbeat_interval_secs,
        capability: match lease {
          LeaseState::Active => current.client.capability_for_persistence(),
          _ => String::new(),
        },
      },
      daemon_pid: std::process::id(),
      options: Some(MountOptions {
        cache_dir: config.cache_dir.clone(),
        cache_quota_bytes: config.cache_quota_bytes,
        overlay_quota_bytes: config.overlay.quota_bytes,
        allow_other: config.mount.allow_other,
        fuse_threads: (config.mount.threads != MountConfig::default().threads)
          .then_some(config.mount.threads),
        dispatch: config.fs.dispatch,
        writeback_cache: config.fs.writeback_cache,
        prewarm: config.prewarm,
      }),
    }
    .store(&self.state_dir())?;
    drop(current);
    // `mount.json` is a regular file inside the passthrough `.git` tree, and
    // this rewrote it behind the kernel; a kernel that has it cached must see
    // a new inode, not the old size (writeback cache). Not awaited: the state
    // directory keeps a short TTL anyway, and nothing waits on this file.
    let stale = self.git_entries([format!("{}/mount.json", crate::passthrough::STATE_SUBDIR)]);
    if let (Some(notifier), Ok(handle)) = (self.notifier(), tokio::runtime::Handle::try_current()) {
      handle.spawn_blocking(move || crate::fs::send_invalidations(&notifier, stale));
    }
    Ok(())
  }

  fn notifier(&self) -> Option<fuser::Notifier> {
    let session = self.session.lock().expect("fuse session");
    session.as_ref().map(|s| s.notifier())
  }

  /// The kernel entries for `.git` paths (relative to it) the daemon
  /// created, rewrote or removed behind the kernel. A held regular file
  /// moves to a new generation; see [`Gfs::behind_kernel`].
  fn git_entries(
    &self,
    git_relative: impl IntoIterator<Item = String>,
  ) -> Vec<crate::inode::StaleEntry> {
    // A linked worktree's git dir is not in the mount: the kernel holds
    // nothing of it to forget.
    if self.worktree_admin.is_some() {
      return Vec::new();
    }
    git_relative
      .into_iter()
      .filter_map(|rel| {
        let path = gfs_types::BytePath::new(format!("{}/{rel}", crate::passthrough::GIT_DIR_NAME));
        self.fs.behind_kernel(&path)
      })
      .collect()
  }

  /// Tell the kernel about `.git` paths the daemon wrote behind it, and wait
  /// until it has been told: the name, present or absent, and the pages.
  /// This is what lets `.git` keep `FsConfig::git_ttl` (an hour) when the
  /// daemon moves `HEAD` or a branch: without it a same-sized rewrite (`HEAD`
  /// naming a branch of the same length) would be read stale under
  /// `KEEP_CACHE`, and a ref Git had probed for and found absent would stay
  /// absent.
  async fn invalidate_git(&self, git_relative: impl IntoIterator<Item = String>) {
    let stale = self.git_entries(git_relative);
    self.invalidate(stale).await;
  }

  pub fn health(&self) -> LeaseHealth {
    self
      .current
      .lock()
      .expect("current generation")
      .monitor
      .health()
  }

  /// This workspace's families on the host's metrics page.
  pub fn metrics(&self, out: &mut crate::prometheus::Exposition) {
    let report = self.inspect();
    let workspace = self.config.workspace.display().to_string();
    let labels = [("workspace", workspace.as_str())];
    let gauges: [(&'static str, &str, f64); 13] = [
      ("gfs_generation", "The published mount generation.", report.generation as f64),
      ("gfs_inodes_live", "Inodes the kernel holds, with a record each.", report.live_inodes as f64),
      ("gfs_inodes_numbered", "Names numbered and not swept: held, above a held inode, or used in the last sweeps.", report.assigned_inodes as f64),
      ("gfs_inode_table_bytes", "The inode table's heap, estimated.", report.inode_table_bytes as f64),
      ("gfs_negative_names", "Absent names recorded for the kernel's negative dentries.", report.negative_names as f64),
      ("gfs_listing_cache_dirs", "Directories in the base listing cache.", report.listing_dirs as f64),
      ("gfs_listing_cache_entries", "Entries in the base listing cache.", report.listing_entries as f64),
      ("gfs_unopened_descriptors", "Descriptors cached for zero-message open.", report.unopened_descriptors as f64),
      ("gfs_parked_git_files", "Descriptors parked on replaced .git files.", report.parked_git_files as f64),
      ("gfs_deferred_content", "Content files kept for inodes the kernel still holds.", report.deferred_content as f64),
      ("gfs_overlay_entries", "Overlay rows: paths the workspace changed.", report.overlay.entries as f64),
      ("gfs_overlay_whiteouts", "Overlay rows that delete a base path.", report.overlay.whiteouts as f64),
      ("gfs_overlay_bytes", "Bytes of local content the overlay holds.", report.overlay.local_bytes as f64),
    ];
    for (name, help, value) in gauges {
      out.gauge(name, help, &labels, value);
    }
    crate::prometheus::counters_of(
      out,
      "gfs_fs",
      "Filesystem counters, as `gfs inspect` reports them.",
      &labels,
      &report.stats,
    );
    crate::prometheus::requests(out, &workspace, &self.fs.trace);
    crate::prometheus::control(out, &workspace, &self.fs.trace);
    for (lock, waits) in [
      ("overlay", self.overlay.lock_waits()),
      ("inode_table", self.fs.inode_lock_waits()),
    ] {
      out.histogram(
        "gfs_lock_wait_seconds",
        "Acquisitions of a daemon lock that had to wait, and for how long. Uncontended ones are not counted.",
        &[("workspace", &workspace), ("lock", lock)],
        waits,
      );
    }
  }

  /// The operation log's host-wide counters, through this mount's switch.
  pub fn oplog_status(&self) -> Option<crate::oplog::OpLogStatus> {
    self.fs.trace.oplog().map(|oplog| oplog.status())
  }

  /// Sweep the inode table's unused names now rather than on the timer.
  /// Returns the names dropped.
  pub fn sweep_names(&self) -> usize {
    self.fs.sweep_names()
  }

  pub fn inspect(&self) -> MountReport {
    let current = self.current.lock().expect("current pin");
    MountReport {
      mount_id: current.monitor.mount_id().as_str().to_owned(),
      repository_id: self.config.repository_id.as_str().to_owned(),
      local_clone: self
        .config
        .local_clone
        .as_ref()
        .map(|p| p.display().to_string()),
      revision_selector: self.selector.lock().expect("selector").clone(),
      work_branch: self.work_branch.lock().expect("work branch").clone(),
      commit: current.commit.to_qualified(),
      tree: current.tree.to_qualified(),
      ref_name: current.ref_name.clone(),
      snapshot_time: current.snapshot_time,
      workspace: self.config.workspace.display().to_string(),
      publication: self.publisher.describe(),
      generation: current.epoch,
      state_dir: self.state_dir_on_disk().display().to_string(),
      daemon_pid: std::process::id(),
      owner_uid: crate::attr::Ownership::current().uid,
      read_only: false,
      overlay: self.overlay.stats(),
      health: current.monitor.health(),
      stats: self.fs.stats(),
      cache: self.cache.stats(),
      budget: self.fs.budget_report(),
      odb: self
        .odb
        .as_ref()
        .map(|odb| odb.store.stats())
        .unwrap_or_default(),
      odb_job: self.fs.git().view_stats(),
      heap_allocated: crate::heap::allocated(),
      resident_anonymous: crate::heap::resident_anonymous(),
      live_inodes: self.fs.inode_counts().0,
      assigned_inodes: self.fs.inode_counts().1,
      inode_table_bytes: self.fs.inode_table_bytes(),
      negative_names: self.fs.negative_names(),
      listing_dirs: self.fs.listing_counts().0,
      listing_entries: self.fs.listing_counts().1,
      zero_message_open: self.fs.zero_message_open(),
      zero_message_opendir: self.fs.zero_message_dirs(),
      unopened_descriptors: self.fs.unopened_state().0,
      parked_git_files: self.fs.unopened_state().1,
      deferred_content: self.fs.unopened_state().2,
      prewarm: self.prewarm.as_ref().map(|p| p.report()),
    }
  }

  /// Renew the pinned commit's lease.
  ///
  /// One lease, because there is one pin. The generation model had to renew
  /// superseded generations too — they still had descriptors reading through
  /// their pinned commits — but a descriptor now reads a materialized file and
  /// holds nothing on the server, so a superseded lease is released outright
  /// rather than kept warm.
  pub async fn renew_all(&self) {
    let entries: Vec<(Arc<dyn SnapshotSource>, Arc<LeaseMonitor>)> = {
      let current = self.current.lock().expect("current pin");
      vec![(Arc::clone(&current.client), Arc::clone(&current.monitor))]
    };

    for (client, monitor) in entries {
      match client.renew_mount(monitor.mount_id()).await {
        Ok(expiry) => monitor.record_success(expiry),
        Err(e) => {
          let failures = monitor.record_failure(e.message.clone());
          if failures >= self.config.lease_policy.alert_after_failures {
            // ADR 0006's alert threshold. At `error` level because this is the
            // point at which a human has roughly ten minutes to act before the
            // grace period starts running out.
            tracing::error!(
              mount_id = monitor.mount_id().as_str(),
              failures,
              error = %e.message,
              "lease renewal is failing; the workspace will stop serving uncached reads after grace"
            );
          } else {
            tracing::warn!(
              mount_id = monitor.mount_id().as_str(),
              failures,
              error = %e.message,
              "lease renewal failed"
            );
          }
        }
      }
    }
    let _ = self.persist();
  }

  /// Ask the server to start building the pinned commit's search index.
  ///
  /// Spawned rather than awaited at mount time: a mount is 0.06 s and indexing a
  /// large repository is not, so blocking one on the other would trade the
  /// property the project exists for against a query the job may never run. The
  /// search path prepares on demand as well, so this is a warm-up and not the
  /// mechanism — losing it costs the first search some latency and nothing else.
  ///
  /// Failure is logged and dropped for the same reason: a repository whose index
  /// cannot be built still serves every read, and refusing to mount over it
  /// would turn a degraded search into a job that cannot start.
  pub fn spawn_index_warmup(self: &Arc<Self>) {
    let client = {
      let current = self.current.lock().expect("current pin");
      Arc::clone(&current.client)
    };
    tokio::spawn(async move {
      match client.prepare_snapshot().await {
        Ok(true) => tracing::info!("the search index for the pinned commit is ready"),
        Ok(false) => tracing::info!("the search index for the pinned commit is building"),
        Err(e) => tracing::warn!(error = %e.message, "could not prepare the search index"),
      }
    });
  }

  /// Run the heartbeat until shutdown.
  pub async fn run_heartbeat(self: Arc<Self>) {
    // An unleased pin (local mode) has nothing to renew, and a heartbeat that
    // failed every interval would report a critical lease on a workspace that
    // cannot lose one.
    let leased = self.current.lock().expect("current pin").client.leased();
    if !leased {
      return;
    }
    loop {
      let interval = self
        .current
        .lock()
        .expect("current generation")
        .monitor
        .interval();
      tokio::time::sleep(interval).await;
      if self.shutting_down.load(Ordering::SeqCst) {
        return;
      }
      self.renew_all().await;
    }
  }

  /// Replace the published generation with a freshly resolved one.
  pub async fn refresh(self: &Arc<Self>) -> Result<RefreshReport, GfsError> {
    // PLAN.md M2.1: refuse when the overlay is non-empty; three-way refresh is
    // out of scope. A re-pin is a new pinned commit, and an overlay is bound to
    // the commit it diverged from -- carrying edits across would make every
    // `status` answer be about a base the workspace is no longer on. `git pull`
    // refuses a dirty tree for the same reason.
    if !self.workspace_is_clean().await? {
      return Err(GfsError::new(
        ErrorCode::FailedPrecondition,
        "the workspace has local changes; export them or discard them before refreshing \
         (three-way refresh is out of scope)",
      ));
    }
    self.repin().await
  }

  /// Resolve the current selector and point the filesystem at what it resolved
  /// to -- without asking whether the overlay is clean.
  ///
  /// Split out because the three callers disagree about that precondition and
  /// agree about everything else. `refresh` and `switch` require a clean
  /// workspace; `commit` requires a *dirty* one and is the reason the check
  /// cannot live in here.
  ///
  /// The new pin gets its own overlay directory, so a committed overlay is never
  /// reset in place -- it is left behind with the pin it belonged to and removed
  /// once nothing points at it. That is what makes commit-then-re-pin safe
  /// without a two-phase protocol: there is no window in which one overlay is
  /// half-cleared.
  ///
  /// # Order, and the window it leaves
  ///
  /// `CreateMount` runs before anything is swapped, so a failure to resolve the
  /// new selector leaves the mount exactly as it was — a `gfs switch` at a
  /// typo'd branch name changes nothing. Then, in order: swap the filesystem's
  /// pin, invalidate the kernel's dentries, persist, release the old lease.
  ///
  /// Between the swap and the end of invalidation the kernel may still answer
  /// from a dentry it cached under the old commit. This is a real window and it
  /// is the one Git also has — `git switch` writes a working tree file by file —
  /// so it is bounded and reported rather than designed away. Invalidation is
  /// bounded by the paths the job actually touched, not by the size of the tree.
  async fn repin(self: &Arc<Self>) -> Result<RefreshReport, GfsError> {
    self.repin_with(false, None, false).await
  }

  /// [`Mount::repin`], optionally giving the branch it lands on an upstream
  /// (`gfs switch` onto a branch taken from the clone, as `git switch` does),
  /// and keeping the overlay rows `carry` names instead of discarding them.
  /// `past_local_commits` is `gfs switch` in local mode, which leaves them on
  /// their branch and has judged the edits against them.
  async fn repin_with(
    self: &Arc<Self>,
    track_upstream: bool,
    carry: Option<gfs_overlay::Carry>,
    past_local_commits: bool,
  ) -> Result<RefreshReport, GfsError> {
    // Held across the whole operation, so two switches cannot interleave and
    // leave the filesystem on one commit with `mount.json` naming another.
    let _serialized = self.repinning.lock().await;

    let (previous_epoch, previous_commit) = {
      let current = self.current.lock().expect("current pin");
      (current.epoch, current.commit.clone())
    };
    let next_epoch = previous_epoch + 1;
    let selector = self.selector.lock().expect("selector").clone();

    // Local commits are the agent's work and a re-seed would overwrite the
    // branch ref they hang from. `git push` (or an export) is how they leave;
    // until then the workspace stays where it is. The overlay-dirty check made
    // by the callers does not see these, because a commit empties nothing in
    // `.git`. Read through the retained handle: the on-disk path is shadowed.
    let git_dir_path = self.git.root().to_path_buf();
    if let Some(local) = crate::gitdir::local_head(&git_dir_path).filter(|_| !past_local_commits) {
      if local != previous_commit.to_hex() {
        return Err(GfsError::new(
          ErrorCode::FailedPrecondition,
          format!(
            "the workspace has local commits ({} is ahead of the pinned {}); \
             push them before switching",
            local.get(..12).unwrap_or(&local),
            previous_commit.to_hex()
          ),
        ));
      }
    }

    let started = std::time::Instant::now();
    let mut resolved = resolve_pin(&self.config, self.local.as_ref(), &selector, next_epoch).await?;
    resolved.facts.worktree_admin = self.worktree_admin.clone();
    let commit = resolved.pin.commit.clone();
    // A local-mode switch pins a commit and names the branch separately: the
    // branch may exist only in the workspace, where the clone cannot resolve
    // it. Server mode's work branch lives in the reserved namespace and never
    // becomes `HEAD`'s ref.
    if self.local.is_some() {
      if let Some(branch) = self.work_branch() {
        let name = format!("refs/heads/{branch}");
        resolved.facts.ref_name = Some(name.clone());
        resolved.pin.ref_name = Some(name);
      }
    }

    // Re-seed HEAD, the branch ref, and the index to the new pin. The index
    // fetch is the only network dependency; failing the switch here leaves the
    // old pin fully intact, which is the same guarantee resolve_pin's ordering
    // already gives.
    let resolved_at = started.elapsed();
    let index = resolved.pin.client.commit_index(&commit).await?;
    let indexed_at = started.elapsed();
    let seeded = crate::gitdir::seed_git_dir(&crate::gitdir::SeedSpec {
      git_dir: &git_dir_path,
      facts: &resolved.facts,
      index: Some(&index),
      preserve_local_head: false,
      workspace: Some(&self.config.workspace),
      instance_id: self.overlay.instance_id(),
      track_upstream,
    })?;

    // The one overlay, re-pointed in place. One SQLite transaction, so a
    // crash leaves either the old binding with its rows or the new one with
    // only the carried ones; the callers already decided the rest are
    // disposable (`switch` and `refresh` refused a dirty workspace or planned
    // what to carry, `commit` made them durable).
    self
      .overlay
      .rebind(
        &Binding {
          repository_id: self.config.repository_id.as_str().to_owned(),
          base_commit: commit.to_qualified(),
        },
        carry.as_ref(),
      )
      .map_err(crate::fs::overlay_as_service_error)?;

    let seeded_at = started.elapsed();
    let mut stale = self.fs.repin(
      Arc::clone(&resolved.pin.client),
      Arc::clone(&self.overlay),
      resolved.pin.snapshot_time,
      resolved.root,
    );
    let superseded = {
      let mut current = self.current.lock().expect("current pin");
      std::mem::replace(&mut *current, resolved.pin)
    };

    let swapped_at = started.elapsed();
    // The re-seed's writes, which may be names the kernel holds as absent (a
    // new branch's ref); the rest of `.git` the kernel holds is in `stale`.
    stale.extend(self.git_entries(seeded));
    let invalidated = stale.len();
    self.invalidate(stale).await;
    let invalidated_at = started.elapsed();
    self.persist()?;
    superseded.release().await;
    let ms = |d: Duration| d.as_millis() as u64;
    tracing::info!(
      commit = %commit.to_hex(),
      resolve_ms = ms(resolved_at),
      index_ms = ms(indexed_at - resolved_at),
      seed_and_rebind_ms = ms(seeded_at - indexed_at),
      swap_ms = ms(swapped_at - seeded_at),
      invalidate_ms = ms(invalidated_at - swapped_at),
      invalidated,
      total_ms = ms(started.elapsed()),
      "re-pinned"
    );

    Ok(RefreshReport {
      previous_generation: previous_epoch,
      generation: next_epoch,
      previous_commit: previous_commit.to_qualified(),
      commit: commit.to_qualified(),
      unchanged: previous_commit == commit,
    })
  }

  /// Tell the kernel to forget every name the old commit answered for, as
  /// present or as absent, and every `.git` name the daemon wrote.
  ///
  /// Runs on a blocking worker and never on a FUSE session thread.
  /// `FUSE_NOTIFY_INVAL_ENTRY` blocks until the kernel has finished with the
  /// dentry, and the kernel may need this filesystem to answer a request first —
  /// so issuing it from inside a callback is how a mount deadlocks against
  /// itself.
  ///
  /// Individual failures are dropped rather than propagated. `ENOENT` is the
  /// common one and means the kernel had already forgotten the entry, which is
  /// the outcome being asked for; none is a reason to fail a switch that has
  /// already happened.
  async fn invalidate(&self, entries: Vec<crate::inode::StaleEntry>) {
    if entries.is_empty() {
      return;
    }
    let Some(notifier) = self.notifier() else {
      return;
    };
    let count = entries.len();
    let _ =
      tokio::task::spawn_blocking(move || crate::fs::send_invalidations(&notifier, entries)).await;
    tracing::debug!(entries = count, "invalidated cached names");
  }

  /// Re-point this view at another revision, and remember it.
  ///
  /// `refresh` re-resolves the *same* selector; this changes which one is
  /// resolved and is what `gfs switch` and the re-pin after `gfs commit` both
  /// use. The machinery underneath is identical, because a view changing branch
  /// and a view following a moved branch are the same operation with a different
  /// selector.
  ///
  /// Refuses a dirty workspace for the reason `refresh` does, and for the reason
  /// `git switch` does: an overlay is bound to the commit it diverged from, and
  /// carrying edits to a different base would make every later `status` describe
  /// a base the workspace is not on. `gfs commit` does not hit this, because
  /// committing empties the overlay before re-pinning.
  pub async fn switch_to(
    self: &Arc<Self>,
    selector: &str,
    branch: Option<String>,
  ) -> Result<RefreshReport, GfsError> {
    if !self.workspace_is_clean().await? {
      return Err(GfsError::new(
        ErrorCode::FailedPrecondition,
        "the workspace has local changes; commit or discard them before switching",
      ));
    }
    {
      let mut current = self.selector.lock().expect("selector");
      *current = selector.to_owned();
    }
    {
      let mut current = self.work_branch.lock().expect("work branch");
      *current = branch;
    }
    self.repin().await
  }

  /// `gfs switch` in local mode: what `git switch` does to `.git`, without
  /// the checkout (plan 20260925-2220 step 3a).
  ///
  /// `target` is a branch: the workspace's own (`refs/heads/<target>`) first,
  /// then the clone's, which becomes a workspace branch tracking what the
  /// clone's tracks, as in a worktree of the clone. With `create` it is a new
  /// branch at `start_point` (default `HEAD`); with `detach`, any revision.
  ///
  /// When the target is the commit `HEAD` is already on, nothing is re-pinned:
  /// the index and the working tree already describe it, so only `HEAD` moves.
  /// That is also why `-c` works over local edits and local commits, as it
  /// does in Git. Anything else is a re-pin, which needs nothing staged and no
  /// local commits for now, and carries the edits [`Mount::plan_carry`] keeps.
  pub async fn switch_local(
    self: &Arc<Self>,
    target: &str,
    create: bool,
    start_point: Option<&str>,
    detach: bool,
  ) -> Result<RefreshReport, GfsError> {
    let local = Arc::clone(
      self
        .local
        .as_ref()
        .ok_or_else(|| GfsError::invalid("not a local-mode workspace"))?,
    );
    // Held across the whole operation, as `repin` holds it: two switches must
    // not interleave their ref writes.
    let serialized = self.repinning.lock().await;
    let git_dir = self.git.root().to_path_buf();
    let head = crate::gitdir::local_head(&git_dir);
    let linked = self.worktree_admin.clone();
    // Commits made in a self-contained `.git` live in the workspace's own
    // objects. Copied into the clone first, so every commit a branch or
    // revision here names resolves there -- to pin it, anchor it, and read
    // `HEAD` when judging edits. A linked worktree's commits are the clone's
    // already.
    if linked.is_none() {
      local.import_objects(git_dir.join("objects")).await?;
    }

    // Where to go: the commit, the branch `HEAD` will name, whether the
    // branch still has to be created, the upstream it gets, and whether that
    // is the clone's branch's own (which the re-seed then writes).
    let (commit, branch, create_ref, upstream, track) = if detach {
      (
        local.resolve(target).await?.to_hex(),
        None,
        false,
        None,
        false,
      )
    } else if create {
      check_branch_name(target)?;
      if workspace_branch(&git_dir, target).is_some() {
        return Err(GfsError::new(
          ErrorCode::Conflict,
          format!("a branch named '{target}' already exists"),
        ));
      }
      match start_point {
        None => {
          let head = head
            .clone()
            .ok_or_else(|| GfsError::internal("the workspace has no readable HEAD"))?;
          (head, Some(target.to_owned()), true, None, false)
        }
        Some(point) => {
          let (commit, upstream) = resolve_start_point(&local, &git_dir, point).await?;
          (commit, Some(target.to_owned()), true, upstream, false)
        }
      }
    } else if let Some(commit) = workspace_branch(&git_dir, target) {
      // Git's rule for worktrees: a branch checked out in another one is
      // refused, never shared.
      if let Some(admin) = &linked {
        let common = crate::worktree::common_dir(admin).unwrap_or_else(|| admin.clone());
        let refname = format!("refs/heads/{target}");
        if let Some(other) = crate::worktree::checked_out_elsewhere(&common, admin, &refname) {
          return Err(GfsError::new(
            ErrorCode::FailedPrecondition,
            format!("'{target}' is already used by worktree at '{}'", other.display()),
          ));
        }
      }
      (commit, Some(target.to_owned()), false, None, false)
    } else if let Ok(commit) = local.resolve(&format!("refs/heads/{target}")).await {
      let upstream = crate::gitdir::CloneRemotes::read(local.clone_path()).upstream(target);
      (
        commit.to_hex(),
        Some(target.to_owned()),
        true,
        upstream,
        true,
      )
    } else {
      let hint = if local.resolve(target).await.is_ok() {
        format!("'{target}' is not a branch; `gfs switch --detach {target}` switches to it")
      } else {
        format!("invalid reference: {target}")
      };
      return Err(GfsError::new(ErrorCode::NotFound, hint));
    };

    let (epoch, pinned) = {
      let current = self.current.lock().expect("current pin");
      (current.epoch, current.commit.clone())
    };
    let pinned_hex = pinned.to_hex();

    // Every `.git` path this switch writes before or without a re-pin, for
    // the kernel to be told about before it returns.
    let mut wrote = Vec::new();
    if head.as_deref() == Some(commit.as_str()) {
      // Only `HEAD` moves.
      if create_ref {
        write_branch_ref(&git_dir, linked.as_deref(), target, &commit, &mut wrote)?;
      }
      if let (Some(branch), Some(upstream)) = (&branch, &upstream) {
        add_branch_upstream(&git_dir, linked.as_deref(), branch, upstream, &mut wrote)?;
      }
      let head_line = match &branch {
        Some(branch) => format!("ref: refs/heads/{branch}\n"),
        None => format!("{commit}\n"),
      };
      std::fs::write(git_dir.join("HEAD"), head_line)
        .map_err(|e| GfsError::internal(format!("writing HEAD: {e}")))?;
      wrote.push("HEAD".to_owned());
      self.invalidate_git(wrote).await;
      *self.work_branch.lock().expect("work branch") = branch.clone();
      self.current.lock().expect("current pin").ref_name =
        branch.as_ref().map(|b| format!("refs/heads/{b}"));
      self.persist()?;
      return Ok(RefreshReport {
        previous_generation: epoch,
        generation: epoch,
        previous_commit: pinned.to_qualified(),
        commit: pinned.to_qualified(),
        unchanged: true,
      });
    }

    // A re-pin, checked before anything is written so a refused switch
    // creates no branch. `HEAD` may be ahead of the pin -- commits made here
    // with a stock `git commit` -- and `HEAD` is what Git judges staged
    // changes and edits against, so here too. The commits stay where Git put
    // them, on their branch.
    let head = match head {
      Some(head) if head != pinned_hex => ObjectId::from_hex(pinned.algorithm(), &head)
        .map_err(|e| GfsError::internal(format!("unparseable HEAD {head}: {e}")))?,
      _ => pinned.clone(),
    };
    // The re-seeded index describes the target, so anything staged would be
    // dropped; edits are carried where the two commits agree on the path.
    if let Some(path) = self.staged_difference(&local, &head).await? {
      return Err(GfsError::new(
        ErrorCode::FailedPrecondition,
        format!(
          "the index has staged changes ({}); commit them, or unstage them with \
           `git restore --staged .`, before `gfs switch`",
          String::from_utf8_lossy(&path)
        ),
      ));
    }
    let target_oid = ObjectId::from_hex(pinned.algorithm(), &commit)
      .map_err(|e| GfsError::internal(format!("unparseable target commit: {e}")))?;
    let carry = self
      .plan_carry(&local, &pinned, &head, &target_oid, target)
      .await?;
    if create_ref {
      write_branch_ref(&git_dir, linked.as_deref(), target, &commit, &mut wrote)?;
    }
    if let (Some(branch), Some(upstream), false) = (&branch, &upstream, track) {
      add_branch_upstream(&git_dir, linked.as_deref(), branch, upstream, &mut wrote)?;
    }
    let previous = (
      self.selector.lock().expect("selector").clone(),
      self.work_branch(),
    );
    *self.selector.lock().expect("selector") = commit.clone();
    *self.work_branch.lock().expect("work branch") = branch.clone();
    drop(serialized);
    let repinned = self.repin_with(track, carry, true).await;
    if repinned.is_err() {
      *self.selector.lock().expect("selector") = previous.0;
      *self.work_branch.lock().expect("work branch") = previous.1;
      if create_ref {
        match &linked {
          Some(admin) => {
            let _ = crate::worktree::delete_ref(admin, &format!("refs/heads/{target}"));
          }
          None => {
            let _ = std::fs::remove_file(git_dir.join("refs/heads").join(target));
          }
        }
      }
    }
    // What was written ahead of the re-pin (the re-seed may not rewrite an
    // unchanged `config`), and what the failure path removed.
    self.invalidate_git(wrote).await;
    repinned
  }

  /// The first path the workspace's index stages differently from `head`,
  /// `None` when it stages nothing.
  ///
  /// Settled by the index's own cache tree when Git has kept it valid (it
  /// always has right after `git commit`); otherwise compared entry by entry
  /// with the index gfs seeds for `head`, which is exactly what an unstaged
  /// index holds -- built now if no mount has pinned `head` yet.
  async fn staged_difference(
    &self,
    local: &crate::local::LocalRepository,
    head: &ObjectId,
  ) -> Result<Option<Vec<u8>>, GfsError> {
    let path = self.git.root().join("index");
    let workspace = tokio::task::spawn_blocking(move || match std::fs::read(&path) {
      Ok(bytes) => Ok(Some(bytes)),
      Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
      Err(e) => Err(GfsError::internal(format!("reading the index: {e}"))),
    })
    .await
    .map_err(|e| GfsError::internal(format!("the index read failed: {e}")))??;
    // No index stages the deletion of every path.
    let Some(workspace) = workspace else {
      return Ok(Some(b"index".to_vec()));
    };
    let revision = local.revision(head).await?;
    if gfs_git::index::staged_tree(&workspace)?.as_ref().map(|t| &t[..])
      == Some(revision.tree.as_bytes())
    {
      return Ok(None);
    }
    let pristine = local.cached_index(head, revision.snapshot_time).await?;
    tokio::task::spawn_blocking(move || {
      gfs_git::index::first_staged_difference(&workspace, &pristine)
    })
    .await
    .map_err(|e| GfsError::internal(format!("the index comparison failed: {e}")))?
  }

  /// Which overlay rows survive a re-pin from `from` (the pin) to `to`, or
  /// the refusal naming the ones that cannot (plan 20260925-2220 steps 3b-3c).
  ///
  /// Git's rule for `git switch`, judged against `head`, which is what Git
  /// compares with: a path the working tree changed relative to `HEAD` is
  /// carried when `HEAD` and the target agree on it and refused when not; a
  /// path the working tree has exactly as `HEAD` does takes the target's
  /// version. `head` is the pin unless commits were made here since; then an
  /// edit since committed is clean, not an edit. Per row, with `h` and `t`
  /// what `head` and `to` have at its path:
  ///
  /// * a file, link or deletion the working tree has as `h` is kept (as a
  ///   reference to the blob, its copy freed) where `t == h`, else dropped;
  /// * a directory `h` tracks, adopted for its times or recreated with all of
  ///   `h`'s files, takes `t`'s tree where `t` is a directory; where `t` has
  ///   none it stays as a created one if something kept is under it, else it
  ///   goes; a directory `h` does not track becomes `t`'s where `t` has one;
  /// * a deletion of what `t` lacks too is dropped;
  /// * anything else -- an edit, a deletion, a new file or directory, a
  ///   rename (both names) -- needs `t == h`, and a rename's source must be
  ///   the same in the pin and the target, because the row's bytes are the
  ///   pin's blob there. A kept path's directories that `to` does not have
  ///   are made; one that is a file in `to` is a conflict.
  ///
  /// Refused outright: a path where `HEAD` differs from the pin but the
  /// working tree was never written (`git reset --soft`), since carrying it
  /// would need the pin's bytes copied into the overlay.
  async fn plan_carry(
    &self,
    local: &crate::local::LocalRepository,
    from: &ObjectId,
    head: &ObjectId,
    to: &ObjectId,
    target: &str,
  ) -> Result<Option<gfs_overlay::Carry>, GfsError> {
    use std::collections::{BTreeSet, HashMap, HashSet};

    use gfs_overlay::{BaseFacts, Carried, Content, OverlayKind, Resolution};
    use gfs_types::{BytePath, EntryKind, TreeEntryInfo};

    // The rows as `release` would have left them: settled, and a file
    // written back to its base's bytes a reference again (zero-message open
    // has no `release` to do either at close).
    self.fs.settle_and_reference().await;
    // The sequence before the rows: a mutation in between moves it, and the
    // rebind then refuses the plan.
    let started = std::time::Instant::now();
    let sequence = self.overlay.sequence();
    let rows = self.overlay.entries();
    let adopting = from != head;
    let mut conflicts: Vec<String> = Vec::new();

    let by_path: HashMap<&[u8], &gfs_overlay::OverlayEntry> =
      rows.iter().map(|r| (r.path.as_bytes(), r)).collect();
    if rows.is_empty() && !adopting {
      return Ok(None);
    }

    // Every row's path, a present row's directories, and a rename's source.
    let mut wanted: BTreeSet<BytePath> = BTreeSet::new();
    let mut sources: BTreeSet<BytePath> = BTreeSet::new();
    for row in &rows {
      wanted.insert(row.path.clone());
      if row.present {
        for dir in gfs_overlay::ancestors_of(&row.path) {
          if !dir.is_empty() {
            wanted.insert(dir);
          }
        }
      }
      if let Some(source) = &row.renamed_from {
        wanted.insert(source.clone());
        sources.insert(source.clone());
      }
    }
    let wanted: Vec<BytePath> = wanted.into_iter().collect();
    let sources: Vec<BytePath> = sources.into_iter().collect();
    let row_paths: Vec<BytePath> = if adopting {
      rows.iter().map(|r| r.path.clone()).collect()
    } else {
      Vec::new()
    };
    let prepared_at = started.elapsed();
    // Independent, so at once: the pin-to-HEAD diff alone is 3 s after a
    // stock checkout on universe, and each lookup about as long.
    let changed = async {
      if adopting {
        local.changed_paths(from, head).await
      } else {
        Ok(Vec::new())
      }
    };
    let (changed, found, before, found_in_head) = tokio::try_join!(
      changed,
      local.entries_at(to, wanted.clone()),
      local.entries_at(from, sources.clone()),
      local.entries_at(head, row_paths),
    )?;
    for path in changed {
      // A path with a row is the rows' business below; only one without can
      // be served from the pin unwritten. After a stock checkout that is
      // almost none of them, and the check takes the overlay's lock.
      if by_path.contains_key(path.as_bytes()) {
        continue;
      }
      if matches!(self.overlay.resolve(&path), Resolution::Base) {
        conflicts.push(format!(
          "{} (differs between HEAD and the working tree, which was never written \
           here: `git restore {0}` makes it HEAD's)",
          String::from_utf8_lossy(path.as_bytes())
        ));
      }
    }
    let diffed_at = started.elapsed();
    if rows.is_empty() {
      return refuse_or(conflicts, target, None);
    }
    let next: HashMap<&[u8], Option<&TreeEntryInfo>> = wanted
      .iter()
      .map(|p| p.as_bytes())
      .zip(found.iter().map(Option::as_ref))
      .collect();

    let facts = |info: &TreeEntryInfo| BaseFacts {
      oid: info.oid.clone(),
      kind: info.kind,
      size: info.size,
    };
    // What `head` has at each row's path: the row's own base when `head` is
    // the pin.
    let heads: HashMap<&[u8], Option<BaseFacts>> = if adopting {
      rows
        .iter()
        .zip(found_in_head)
        .map(|(r, info)| (r.path.as_bytes(), info.as_ref().map(facts)))
        .collect()
    } else {
      rows
        .iter()
        .map(|r| (r.path.as_bytes(), r.base.clone()))
        .collect()
    };
    let head_at = |row: &gfs_overlay::OverlayEntry| heads[row.path.as_bytes()].clone();
    let looked_up_at = started.elapsed();

    // The bytes of a copied file whose path `head` changed since the pin, to
    // tell a committed edit from one made after the commit.
    let algorithm = from.algorithm();
    let to_hash: Vec<gfs_overlay::OverlayEntry> = rows
      .iter()
      .filter(|row| {
        adopting
          && row.present
          && row.kind.is_file()
          && row.content.local_id().is_some()
          && head_at(row).is_some_and(|h| {
            h.size == row.size && row.base.as_ref().is_none_or(|b| b.oid != h.oid)
          })
      })
      .cloned()
      .collect();
    let hashed: HashMap<Vec<u8>, ObjectId> = {
      let overlay = Arc::clone(&self.overlay);
      // On several threads: 82k files, 2.2 GB, after a stock checkout on
      // universe took 5.7 s on one.
      tokio::task::spawn_blocking(move || {
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(16));
        let chunk = to_hash.len().div_ceil(threads).max(1);
        std::thread::scope(|scope| {
          let workers: Vec<_> = to_hash
            .chunks(chunk)
            .map(|part| {
              let overlay = &overlay;
              scope.spawn(move || {
                part
                  .iter()
                  .filter_map(|row| {
                    let mut file = overlay.open_content(row).ok()?;
                    let oid =
                      gfs_overlay::hash::blob_oid_of_file(algorithm, &mut file, row.size).ok()?;
                    Some((row.path.as_bytes().to_vec(), oid))
                  })
                  .collect::<Vec<_>>()
              })
            })
            .collect();
          workers
            .into_iter()
            .flat_map(|worker| worker.join().expect("a hashing thread panicked"))
            .collect()
        })
      })
      .await
      .map_err(|e| GfsError::internal(format!("hashing the workspace's edits failed: {e}")))?
    };
    let hashed_at = started.elapsed();

    let same = |base: Option<&BaseFacts>, info: Option<&TreeEntryInfo>| match (base, info) {
      (None, None) => true,
      (Some(base), Some(info)) => base.oid == info.oid && base.kind == info.kind,
      _ => false,
    };
    let at = |path: &BytePath| next.get(path.as_bytes()).copied().flatten();
    let is_dir = |kind: EntryKind| kind == EntryKind::Directory;

    let mut kept: Vec<Carried> = Vec::new();
    // Tracked directories `to` does not have: kept only if something is.
    let mut orphans: Vec<&gfs_overlay::OverlayEntry> = Vec::new();
    for row in &rows {
      let there = at(&row.path);
      let h = head_at(row);
      let name = String::from_utf8_lossy(row.path.as_bytes()).into_owned();
      let keep = |base: Option<BaseFacts>, opaque: bool, report: bool| Carried {
        path: row.path.clone(),
        base,
        opaque,
        report,
        rehome: None,
      };

      if row.present && row.kind.is_dir() {
        let tracked = h.as_ref().is_some_and(|h| is_dir(h.kind));
        let as_adopted = tracked
          && (!row.opaque
            || (adopting && {
              // Recreated, but holding every file `head` has under it: as
              // good as adopted, so `to`'s files may show through.
              let files = local.files_under(head, &row.path).await?;
              files
                .iter()
                .all(|f| by_path.get(f.as_bytes()).is_some_and(|r| r.present))
            }));
        if as_adopted {
          match there {
            Some(info) if is_dir(info.kind) => kept.push(keep(Some(facts(info)), false, false)),
            None => orphans.push(row),
            Some(_) => conflicts.push(format!("{name} (not a directory on {target})")),
          }
        } else if h.is_none() {
          match there {
            None => kept.push(keep(None, row.opaque, true)),
            // Made here where `to` tracks one: it becomes that directory, its
            // files showing through; what was made in it is checked path by
            // path. Git keeps no directories, so it would do the same.
            Some(info) if is_dir(info.kind) => kept.push(keep(Some(facts(info)), false, true)),
            Some(_) => conflicts.push(format!("{name} (untracked here, tracked on {target})")),
          }
        } else if same(h.as_ref(), there) {
          kept.push(keep(h, row.opaque, true));
        } else {
          conflicts.push(format!("{name} (changed locally and on {target})"));
        }
        continue;
      }

      // A file, a link, or a deletion: is the working tree `head`'s here?
      let bytes = match &row.content {
        Content::Base(oid) => Some(oid.clone()),
        Content::Local(_) => hashed.get(row.path.as_bytes()).cloned(),
        Content::None => row
          .symlink_target
          .as_ref()
          .and_then(|target| gfs_overlay::hash::blob_oid(algorithm, target).ok()),
      };
      let clean = match &h {
        None => !row.present,
        Some(h) => {
          row.present
            && OverlayKind::from_entry_kind(h.kind) == Some(row.kind)
            && bytes.as_ref() == Some(&h.oid)
        }
      };
      if clean {
        if row.present && same(h.as_ref(), there) {
          let oid = h.as_ref().map(|h| h.oid.clone()).expect("present and clean");
          let rehome = (row.content != Content::Base(oid.clone()) || row.renamed_from.is_some())
            && row.kind.is_file();
          kept.push(Carried {
            rehome: rehome.then_some(oid),
            ..keep(h, row.opaque, false)
          });
        }
        // Otherwise the target's version, or nothing, replaces it.
      } else if !row.present && there.is_none() {
        // Deleted here and absent there: nothing left to carry.
      } else if !same(h.as_ref(), there) {
        conflicts.push(match (&h, there) {
          (None, Some(_)) => format!("{name} (untracked here, tracked on {target})"),
          _ => format!("{name} (changed locally and on {target})"),
        });
      } else if let Some(source) = &row.renamed_from {
        let index = sources.binary_search(source).expect("looked up");
        let was = before[index].as_ref();
        let is = at(source);
        let unchanged = match (was, is) {
          (None, None) => true,
          (Some(a), Some(b)) => a.oid == b.oid && a.kind == b.kind,
          _ => false,
        };
        if unchanged {
          kept.push(keep(h, row.opaque, true));
        } else {
          conflicts.push(format!(
            "{name} (renamed from {}, which {target} changes)",
            String::from_utf8_lossy(source.as_bytes())
          ));
        }
      } else if matches!(&row.content, Content::Base(oid) if there.is_some_and(|t| t.oid != *oid))
      {
        // The pin's bytes under a mode or time change, where `head` has
        // other bytes: they would need copying in to survive the pin.
        conflicts.push(format!(
          "{name} (differs between HEAD and the working tree, which was never written \
           here: `git restore {name}` makes it HEAD's)"
        ));
      } else {
        kept.push(keep(h, row.opaque, true));
      }
    }

    // An orphaned directory stays, as a created one, when a kept row is under
    // it: Git leaves a directory that still holds untracked files.
    let under_kept: HashSet<Vec<u8>> = kept
      .iter()
      .filter(|c| by_path.get(c.path.as_bytes()).is_some_and(|r| r.present))
      .flat_map(|c| gfs_overlay::ancestors_of(&c.path))
      .map(BytePath::into_bytes)
      .collect();
    for row in orphans {
      if under_kept.contains(row.path.as_bytes()) {
        kept.push(Carried {
          path: row.path.clone(),
          base: None,
          // No base listing to merge any more, as for a `mkdir`.
          opaque: true,
          report: true,
          rehome: None,
        });
      }
    }

    // Every kept path's directories exist in the new view: directories in
    // `to`, kept rows, or directories made for them, as Git leaves a directory
    // that still holds untracked files.
    let kept_paths: HashSet<&[u8]> = kept.iter().map(|c| c.path.as_bytes()).collect();
    let mut made: BTreeSet<BytePath> = BTreeSet::new();
    let mut missing: BTreeSet<String> = BTreeSet::new();
    for carried in &kept {
      if !by_path.get(carried.path.as_bytes()).is_some_and(|r| r.present) {
        continue;
      }
      for dir in gfs_overlay::ancestors_of(&carried.path) {
        if dir.is_empty() || kept_paths.contains(dir.as_bytes()) || made.contains(&dir) {
          continue;
        }
        match at(&dir) {
          Some(info) if is_dir(info.kind) => {}
          None => {
            made.insert(dir);
          }
          Some(_) => {
            missing.insert(format!(
              "{} (its directory {} is a file on {target})",
              String::from_utf8_lossy(carried.path.as_bytes()),
              String::from_utf8_lossy(dir.as_bytes())
            ));
            break;
          }
        }
      }
    }
    conflicts.extend(missing);

    let ms = |d: Duration| d.as_millis() as u64;
    tracing::info!(
      rows = rows.len(),
      hashed = hashed.len(),
      kept = kept.len(),
      conflicts = conflicts.len(),
      prepare_ms = ms(prepared_at),
      diff_and_lookup_ms = ms(diffed_at - prepared_at),
      index_rows_ms = ms(looked_up_at - diffed_at),
      hash_ms = ms(hashed_at - looked_up_at),
      classify_ms = ms(started.elapsed() - hashed_at),
      "planned the carry"
    );
    let directories = made
      .into_iter()
      .map(|dir| {
        let ino = self.fs.number_for(&dir);
        (dir, ino)
      })
      .collect();
    refuse_or(
      conflicts,
      target,
      Some(gfs_overlay::Carry {
        rows: kept,
        directories,
        sequence,
      }),
    )
  }

  /// The work branch this view is on, if any.
  pub fn work_branch(&self) -> Option<String> {
    self.work_branch.lock().expect("work branch").clone()
  }

  /// Everything the workspace changed, with the bytes, ready to commit.
  ///
  /// The overlay reports six kinds of change and a tree understands two, so this
  /// is where the mapping is decided:
  ///
  /// * `Added`, `Modified`, `TypeChanged` and `ModeChanged` all become an
  ///   upsert. A type change is an upsert because writing a path with a new mode
  ///   and new content *is* the change; a mode change is an upsert whose content
  ///   happens to be unchanged, and re-sending those bytes is what keeps this a
  ///   single uniform operation rather than a special case that has to look up
  ///   the old blob.
  /// * `Deleted` becomes a delete.
  /// * `Renamed` becomes **both**: a delete of the old path and an upsert of the
  ///   new one. The overlay keeps `renamed_from` so export can emit a rename
  ///   record, but a Git tree has no rename -- it is a content-addressed map, and
  ///   the pair is exactly what `git` itself stores.
  ///
  /// Directory deletions are *not* expanded here. The overlay records them
  /// without a per-file row, and expanding one needs the base tree, which the
  /// workspace does not have -- so they travel separately and the server, which
  /// does have it, expands them.
  pub async fn changes_for_commit(&self) -> Result<PendingCommit, GfsError> {
    self.fs.settle_and_reference().await;
    let overlay = Arc::clone(&self.overlay);
    let commit = {
      let current = self.current.lock().expect("current pin");
      current.commit.clone()
    };
    let algorithm = commit.algorithm();

    tokio::task::spawn_blocking(move || {
      let status = overlay
        .status(algorithm)
        .map_err(crate::fs::overlay_as_service_error)?;
      let mut changes = Vec::with_capacity(status.changes.len());

      for change in &status.changes {
        use gfs_overlay::status::ChangeKind as K;
        match change.kind {
          K::Deleted => changes.push(CommitChange::Delete {
            path: change.path.clone(),
          }),
          K::Added | K::Modified | K::TypeChanged | K::ModeChanged | K::Renamed => {
            if change.kind == K::Renamed {
              if let Some(from) = &change.from {
                changes.push(CommitChange::Delete { path: from.clone() });
              }
            }
            let entry = overlay.get(&change.path).ok_or_else(|| {
              // The journal said this path changed and the state has no row for
              // it. That is an inconsistency, not an empty file: committing a
              // zero-byte blob here would silently destroy the content.
              GfsError::internal(format!(
                "the overlay reports {} as changed but holds no entry for it",
                change.path.escaped()
              ))
            })?;
            let mode = change.new_mode.ok_or_else(|| {
              GfsError::internal(format!(
                "{} changed with no new mode",
                change.path.escaped()
              ))
            })?;
            let content = read_overlay_content(&overlay, &entry)?;
            changes.push(CommitChange::Upsert {
              path: change.path.clone(),
              mode,
              content,
            });
          }
        }
      }

      Ok(PendingCommit {
        base_commit: commit,
        changes,
        deleted_directories: status.directory_deletions.clone(),
      })
    })
    .await
    .map_err(|e| GfsError::internal(format!("collecting changes failed: {e}")))?
  }

  /// The commit this view is pinned to.
  pub fn pinned_commit(&self) -> ObjectId {
    self
      .current
      .lock()
      .expect("current generation")
      .commit
      .clone()
  }

  /// The commit the CLI should ask the gateway to make.
  ///
  /// The daemon collects and the CLI sends, rather than the daemon talking to
  /// the gateway itself: the control socket carries no credential, and a commit
  /// has to be attributed to the caller rather than to whatever token the daemon
  /// was started with.
  pub async fn commit_plan(&self) -> Result<crate::control::CommitPlan, GfsError> {
    use gfs_types::path::b64url_encode;
    let pending = self.changes_for_commit().await?;
    if pending.changes.is_empty() && pending.deleted_directories.is_empty() {
      return Err(GfsError::new(
        ErrorCode::FailedPrecondition,
        "nothing to commit; the workspace is clean",
      ));
    }
    Ok(crate::control::CommitPlan {
      base_commit: pending.base_commit.to_qualified(),
      work_branch: self.work_branch(),
      changes: pending
        .changes
        .into_iter()
        .map(|c| match c {
          CommitChange::Upsert {
            path,
            mode,
            content,
          } => crate::control::PlannedChange::Upsert {
            path: b64url_encode(path.as_bytes()),
            mode,
            content_b64url: b64url_encode(&content),
          },
          CommitChange::Delete { path } => crate::control::PlannedChange::Delete {
            path: b64url_encode(path.as_bytes()),
          },
        })
        .collect(),
      deleted_directories: pending
        .deleted_directories
        .into_iter()
        .map(|p| b64url_encode(p.as_bytes()))
        .collect(),
    })
  }

  /// Re-pin to a commit that was just made, keeping the work branch.
  ///
  /// Deliberately does **not** check that the overlay is clean: it is not, and
  /// that is the point. The changes it holds are now in the commit being pinned,
  /// so the new pin's fresh overlay starts empty and correct while the old one
  /// is released with the pin it belonged to.
  pub async fn adopt_commit(self: &Arc<Self>, commit: &str) -> Result<RefreshReport, GfsError> {
    {
      let mut current = self.selector.lock().expect("selector");
      *current = commit.to_owned();
    }
    self.repin().await
  }

  /// Answer the fsmonitor hook (ADR 0009).
  ///
  /// The contract with Git: return every path changed since the caller's
  /// token, or tell it to rescan. A superset is always safe, because Git
  /// re-checks listed paths and trusts only the unlisted ones -- but every
  /// listed path costs Git an `lstat` and an untracked-cache invalidation, and
  /// an invalidation makes Git rewrite the whole index. So the answer is a
  /// delta whenever it can be.
  ///
  /// The token is `gfs:<generation>:<instance>:<sequence>`:
  ///
  /// * **generation** -- a repin discards or re-bases the overlay, which
  ///   changes what an *unlisted* path means, so a token from another
  ///   generation forces the one full rescan that re-grounds Git.
  /// * **instance** -- this opening of the overlay. The per-path stamps a delta
  ///   is computed from live in memory, so a token from before a daemon
  ///   restart cannot be answered as a delta and gets the full list.
  /// * **sequence** -- the overlay's mutation count in this instance. Same
  ///   generation and instance: the answer is exactly the paths stamped after
  ///   it, and when nothing was, the token comes back byte-identical and Git
  ///   has nothing to write.
  ///
  /// The full list is every overlay change **plus the paths whose rows are
  /// gone.** `Status` is derived from the journal's rows, and a file created
  /// and then deleted leaves none, so the change set alone silently forgets
  /// it. Git's answer to a path it is not told about is to trust what it
  /// already believed: `?? f.txt` for a file that no longer exists, and --
  /// worse -- a clean report for a staged path that was deleted, because the
  /// index entry keeps its fsmonitor-valid flag and is never `lstat`ed.
  /// [`gfs_overlay::Overlay::vanished`] keeps those names for exactly this.
  pub async fn fsmonitor_changes(
    &self,
    caller_token: &str,
  ) -> Result<crate::control::FsMonitorAnswer, GfsError> {
    self.fs.settle_journal().await;
    let overlay = Arc::clone(&self.overlay);
    let (commit, generation) = {
      let current = self.current.lock().expect("current pin");
      (current.commit.clone(), current.epoch)
    };
    let algorithm = commit.algorithm();
    let instance = overlay.instance_id();
    let caller = parse_fsmonitor_token(caller_token);
    let same_generation = caller.is_some_and(|(g, _, _)| g == generation);
    let delta_from = caller
      .filter(|&(g, i, _)| g == generation && i == instance)
      .map(|(_, _, sequence)| sequence);

    // One trip to the blocking pool: the overlay's lock is held across content
    // I/O by a concurrent copy-up, and waiting for it on a reactor thread
    // would stall every other request on the daemon.
    let answer = tokio::task::spawn_blocking(move || {
      let (vanished, overflow) = overlay.vanished();
      // Try incremental changes whenever we have a previous token from this instance.
      // Gone paths are now stamped even after overflow (lib.rs), so changes_since
      // returns complete answers throughout the overlay's lifetime.
      if let Some((sequence, paths)) = delta_from.and_then(|after| overlay.changes_since(after)) {
        let paths = paths
          .iter()
          .map(|p| String::from_utf8_lossy(p.as_bytes()).into_owned())
          .collect();
        return Ok((sequence, paths, false));
      }
      // Fallback: full scan needed when the caller's token is from a different
      // instance or generation (e.g., after daemon restart or `gfs switch`).
      // Read before the status, so a mutation racing this answer is either in
      // the list or after the token: listed twice is fine, never missed.
      let sequence = overlay.sequence();
      let status = overlay.status(algorithm)?;
      let mut paths = Vec::with_capacity(status.changes.len() * 2 + vanished.len());
      for change in &status.changes {
        paths.push(String::from_utf8_lossy(change.path.as_bytes()).into_owned());
        // A rename changed both names: the new one exists, the old one is
        // gone, and Git must re-stat both.
        if let Some(from) = &change.from {
          paths.push(String::from_utf8_lossy(from.as_bytes()).into_owned());
        }
      }
      for dir in &status.directory_deletions {
        // Git's protocol: a trailing slash marks a directory whose contents
        // all changed.
        paths.push(format!("{}/", String::from_utf8_lossy(dir.as_bytes())));
      }
      for path in &vanished {
        paths.push(String::from_utf8_lossy(path.as_bytes()).into_owned());
      }
      // The names were dropped at the cap, so no list can be complete any more.
      Ok((sequence, paths, !same_generation || overflow))
    })
    .await
    .map_err(|e| GfsError::internal(format!("the fsmonitor task failed: {e}")))?
    .map_err(crate::fs::overlay_as_service_error)?;
    let (sequence, paths, full_rescan) = answer;
    Ok(crate::control::FsMonitorAnswer {
      token: format!("gfs:{generation}:{instance}:{sequence}"),
      paths,
      full_rescan,
    })
  }

  pub async fn status(&self) -> Result<crate::control::StatusReport, GfsError> {
    // Every row is already right in memory; the journal's consumers are one
    // of the points a mount with no `release` makes it durable at.
    self.fs.settle_and_reference().await;
    let overlay = Arc::clone(&self.overlay);
    let (commit, ref_name) = {
      let current = self.current.lock().expect("current pin");
      (current.commit.clone(), current.ref_name.clone())
    };
    let algorithm = commit.algorithm();
    let status = tokio::task::spawn_blocking(move || overlay.status(algorithm))
      .await
      .map_err(|e| GfsError::internal(format!("the status task failed: {e}")))?
      .map_err(crate::fs::overlay_as_service_error)?;
    Ok(crate::control::StatusReport {
      base_commit: commit.to_qualified(),
      ref_name,
      work_branch: self.work_branch(),
      status,
    })
  }

  pub async fn diff(&self) -> Result<Vec<u8>, GfsError> {
    let (status, base, overlay, commit) = self.export_inputs().await?;
    let exporter = gfs_overlay::Exporter::new(
      &overlay,
      &base,
      commit.algorithm(),
      self.config.repository_id.as_str(),
      commit.to_qualified(),
    );
    exporter
      .patch(&status)
      .map_err(crate::fs::overlay_as_service_error)
  }

  /// Search the merged workspace.
  ///
  /// Reads the generation's client and overlay under the lock and then releases
  /// it: a search can take seconds, and holding the generation lock for its
  /// duration would block `refresh`, `status`, and every other control command
  /// behind one agent's query.
  pub async fn search(
    &self,
    request: &crate::search::SearchRequest,
  ) -> Result<crate::search::SearchReport, GfsError> {
    let overlay = Arc::clone(&self.overlay);
    let (client, commit, ref_name) = {
      let current = self.current.lock().expect("current pin");
      (
        Arc::clone(&current.client),
        current.commit.clone(),
        current.ref_name.clone(),
      )
    };
    let (outcome, local_matches) = crate::search::search(&client, &overlay, request).await?;
    Ok(crate::search::SearchReport {
      base_commit: commit.to_qualified(),
      ref_name,
      local_matches,
      outcome,
    })
  }

  /// The pinned commit's ancestry.
  ///
  /// No overlay half. The overlay holds file changes, not commits — a workspace
  /// with local edits still has exactly the history its pin has — so there is
  /// nothing to merge and pretending otherwise would invent commits.
  pub async fn log(
    &self,
    from: Option<&str>,
    query: crate::client::LogQuery,
  ) -> Result<crate::control::LogReport, GfsError> {
    let (client, commit, ref_name) = {
      let current = self.current.lock().expect("current pin");
      (
        Arc::clone(&current.client),
        current.commit.clone(),
        current.ref_name.clone(),
      )
    };
    // A named start point is its own base, and it is not on the pinned ref.
    let (start, ref_name) = match from {
      Some(selector) => (self.resolve_here(&client, &commit, selector).await?, None),
      None => (commit, ref_name),
    };
    let (commits, has_more) = client.log(Some(&start), &query).await?;
    Ok(crate::control::LogReport {
      base_commit: start.to_qualified(),
      ref_name,
      commits: commits.into_iter().map(log_entry).collect(),
      has_more,
    })
  }

  /// Resolve a revision expression the way a caller standing in this workspace
  /// means it.
  ///
  /// `HEAD` is the **pin**, not the repository's default branch. After
  /// `gfs switch -c` those are different commits, and sending `HEAD` to the
  /// gateway would silently answer about a branch the caller is not on. The pin
  /// is substituted here and any `~n`/`^n` suffix travels with it, so the server
  /// walks the ancestry of the right commit.
  async fn resolve_here(
    &self,
    client: &Arc<dyn SnapshotSource>,
    pin: &ObjectId,
    selector: &str,
  ) -> Result<ObjectId, GfsError> {
    let suffix_at = selector.find(['~', '^']).unwrap_or(selector.len());
    let (base, suffix) = selector.split_at(suffix_at);
    if base != "HEAD" {
      return client.resolve(selector).await;
    }
    if suffix.is_empty() {
      return Ok(pin.clone());
    }
    client
      .resolve(&format!("{}{suffix}", pin.to_qualified()))
      .await
  }

  /// What changed between two revisions, answered by the gateway.
  pub async fn diff_revs(
    &self,
    request: &crate::control::Request,
  ) -> Result<crate::control::RevDiffReport, GfsError> {
    let crate::control::Request::DiffRevs {
      from,
      to,
      parent,
      format,
      context_lines,
      paths_b64url,
    } = request
    else {
      return Err(GfsError::internal("not a diff request"));
    };

    let (client, pin) = {
      let current = self.current.lock().expect("current pin");
      (Arc::clone(&current.client), current.commit.clone())
    };
    let to_commit = self.resolve_here(&client, &pin, to).await?;

    // An absent `from` means "the parent this commit is being reviewed against",
    // which is what `git show` diffs. Resolved here rather than on the server
    // because it is a *presentation* choice -- which parent of a merge -- and the
    // server should be told the two commits, not asked to guess.
    let base = match from {
      Some(selector) => Some(self.resolve_here(&client, &pin, selector).await?),
      None => {
        let meta = client.get_commit_at(&to_commit).await?;
        let index = parent.unwrap_or(1).max(1) as usize - 1;
        match meta.parents.get(index) {
          Some(p) => Some(p.clone()),
          // A root commit has no parent and is diffed against the empty tree,
          // which is what `git show` does for the first commit in a history.
          None if index == 0 => None,
          None => {
            return Err(GfsError::invalid(format!(
              "that commit has {} parent(s), so there is no parent {}",
              meta.parents.len(),
              index + 1
            )))
          }
        }
      }
    };

    let mut paths = Vec::with_capacity(paths_b64url.len());
    for encoded in paths_b64url {
      paths.push(gfs_types::BytePath::new(gfs_types::path::b64url_decode(
        encoded,
      )?));
    }
    let diff = client
      .diff_commits(
        base.as_ref(),
        &to_commit,
        &crate::client::DiffQuery {
          paths,
          format: *format,
          context_lines: *context_lines,
          max_bytes: 0,
        },
      )
      .await?;

    Ok(crate::control::RevDiffReport {
      base_commit: base.map(|b| b.to_qualified()),
      commit: to_commit.to_qualified(),
      rendered_b64url: gfs_types::path::b64url_encode(&diff.rendered),
      files: diff
        .files
        .into_iter()
        .map(|f| crate::control::DiffFileEntry {
          path_b64url: gfs_types::path::b64url_encode(f.path.as_bytes()),
          old_path_b64url: f
            .old_path
            .map(|p| gfs_types::path::b64url_encode(p.as_bytes())),
          status: f.status,
          additions: f.additions,
          deletions: f.deletions,
          binary: f.binary,
          old_mode: f.old_mode,
          new_mode: f.new_mode,
        })
        .collect(),
      truncated: diff.truncated,
    })
  }

  /// One directory of a snapshot, answered by the gateway.
  pub async fn ls(
    &self,
    rev: Option<&str>,
    path: &gfs_types::BytePath,
    page_size: u32,
  ) -> Result<crate::control::LsReport, GfsError> {
    let (client, pin) = {
      let current = self.current.lock().expect("current pin");
      (Arc::clone(&current.client), current.commit.clone())
    };
    let commit = match rev {
      Some(selector) => self.resolve_here(&client, &pin, selector).await?,
      None => pin,
    };

    // Paged to the end here rather than by the caller. A directory listing is
    // one question, and a CLI that had to thread a page token would be
    // reimplementing what the daemon already does for the filesystem.
    let mut entries = Vec::new();
    let mut token = Vec::new();
    loop {
      let page = client
        .list_directory_at(&commit, path, token, page_size, false)
        .await?;
      for entry in page.entries {
        entries.push(crate::control::LsEntry {
          path_b64url: gfs_types::path::b64url_encode(entry.path.as_bytes()),
          mode: entry.mode,
          size: entry.size,
          oid: entry.oid.to_qualified(),
        });
      }
      if page.next_page_token.is_empty() {
        break;
      }
      token = page.next_page_token;
    }
    Ok(crate::control::LsReport {
      commit: commit.to_qualified(),
      entries,
    })
  }

  /// One file's raw bytes at a revision, answered by the gateway.
  pub async fn cat(
    &self,
    rev: Option<&str>,
    path: &gfs_types::BytePath,
  ) -> Result<(String, Vec<u8>), GfsError> {
    let (client, pin) = {
      let current = self.current.lock().expect("current pin");
      (Arc::clone(&current.client), current.commit.clone())
    };
    let commit = match rev {
      Some(selector) => self.resolve_here(&client, &pin, selector).await?,
      None => pin,
    };
    let entry = client
      .get_entry_at(&commit, path, true)
      .await?
      .ok_or_else(|| GfsError::not_found("no such path in this commit"))?;
    let ticket = entry
      .blob_ticket
      .clone()
      .ok_or_else(|| GfsError::invalid("that path has no file content to print"))?;
    // Read through the blob cache the mount already has: catting a file at
    // the pinned commit costs nothing the second time, shares with the
    // filesystem's own reads, and — the part that is not optional — verifies
    // the bytes against the content key, for `lfs-sha256:` entries exactly as
    // for git blobs. A direct `read_blob` here served unverified bytes.
    let content = self.cache.read(&client, &entry.oid, &ticket).await?;
    Ok((commit.to_qualified(), content))
  }

  /// The clean filter's fast path (ADR 0012, m05d arm C): a base-identical
  /// LFS path's canonical pointer, from entry metadata alone — no content
  /// read, no hashing. `None` sends the shim down the hash-stdin path: the
  /// path is overlaid (genuinely edited), or is not an expanded LFS entry.
  pub async fn lfs_clean(&self, path: &gfs_types::BytePath) -> Result<Option<String>, GfsError> {
    if self.overlay.get(path).is_some() {
      return Ok(None);
    }
    let (client, commit) = {
      let current = self.current.lock().expect("current pin");
      (Arc::clone(&current.client), current.commit.clone())
    };
    let Some(entry) = client.get_entry_at(&commit, path, false).await? else {
      return Ok(None);
    };
    if entry.oid.algorithm() != gfs_types::HashAlgorithm::LfsSha256 {
      return Ok(None);
    }
    Ok(Some(
      gfs_types::lfs::LfsPointer {
        oid: entry.oid,
        size: entry.size,
      }
      .to_pointer_text(),
    ))
  }

  /// The smudge filter's hydration (ADR 0012, m05d arm D): bring the expanded
  /// object into the shared verified cache and return its on-disk path for
  /// the shim to stream. The ticket is minted from the path's entry at the
  /// pinned commit, so a pointer this revision does not name is refused —
  /// hydrating arbitrary oids is exactly what the ticket discipline forbids.
  pub async fn lfs_smudge(
    &self,
    path: &gfs_types::BytePath,
    oid: &gfs_types::ObjectId,
  ) -> Result<std::path::PathBuf, GfsError> {
    let (client, commit) = {
      let current = self.current.lock().expect("current pin");
      (Arc::clone(&current.client), current.commit.clone())
    };
    let ticket = if self.cache.contains(oid) {
      String::new()
    } else {
      let entry = client
        .get_entry_at(&commit, path, true)
        .await?
        .ok_or_else(|| GfsError::not_found("no such path in the pinned commit"))?;
      if entry.oid != *oid {
        return Err(GfsError::invalid(
          "the pointer names an object the pinned revision does not; \
           switch revisions with `gfs switch` rather than stock checkout",
        ));
      }
      entry.blob_ticket.unwrap_or_default()
    };
    let (cached, _) = self.cache.open_blob(&client, oid, &ticket).await?;
    // The pin held the entry across the call; from here recency is what keeps
    // the file alive while the shim streams it, the bounded seam the plan
    // records.
    self.cache.release_blob(oid);
    Ok(cached)
  }

  /// Line attribution for one path, answered by the gateway.
  pub async fn blame(
    &self,
    rev: Option<&str>,
    path: &gfs_types::BytePath,
  ) -> Result<crate::control::BlameReport, GfsError> {
    let (client, pin) = {
      let current = self.current.lock().expect("current pin");
      (Arc::clone(&current.client), current.commit.clone())
    };
    let commit = match rev {
      Some(selector) => self.resolve_here(&client, &pin, selector).await?,
      None => pin,
    };
    let blame = client.blame(&commit, path).await?;
    Ok(crate::control::BlameReport {
      commit: commit.to_qualified(),
      path_b64url: gfs_types::path::b64url_encode(path.as_bytes()),
      hunks: blame
        .hunks
        .into_iter()
        .map(|h| crate::control::BlameHunkEntry {
          final_start_line: h.final_start_line,
          lines: h.lines,
          commit: h.commit.to_qualified(),
          orig_path_b64url: gfs_types::path::b64url_encode(h.orig_path.as_bytes()),
          orig_start_line: h.orig_start_line,
          author_name: h.author.name,
          author_email: h.author.email,
          author_time: h.author.time.secs,
          author_tz_offset_minutes: h.author.tz_offset_minutes,
          boundary: h.boundary,
        })
        .collect(),
      content_b64url: gfs_types::path::b64url_encode(&blame.content),
      truncated: blame.truncated,
    })
  }

  pub async fn export(&self, bundle: &Path) -> Result<gfs_overlay::ExportReport, GfsError> {
    let (status, base, overlay, commit) = self.export_inputs().await?;
    let exporter = gfs_overlay::Exporter::new(
      &overlay,
      &base,
      commit.algorithm(),
      self.config.repository_id.as_str(),
      commit.to_qualified(),
    );
    exporter
      .write_bundle(&status, bundle)
      .map_err(crate::fs::overlay_as_service_error)
  }

  /// Compute the status and pre-fetch every base blob a diff or export needs.
  ///
  /// The fetch happens here, in async code, because the exporter is synchronous
  /// and the blob path is not. Pre-fetching *only the changed paths* is the
  /// property DESIGN.md section 8.5 asks for -- "diff reads only changed overlay
  /// files and their base blobs" -- and doing it in one place makes that
  /// checkable rather than incidental.
  async fn export_inputs(
    &self,
  ) -> Result<
    (
      gfs_overlay::Status,
      crate::blobs::PreloadedBase,
      Arc<Overlay>,
      ObjectId,
    ),
    GfsError,
  > {
    let report = self.status().await?;
    let overlay = Arc::clone(&self.overlay);
    let (client, commit) = {
      let current = self.current.lock().expect("current pin");
      (Arc::clone(&current.client), current.commit.clone())
    };
    let base =
      crate::blobs::PreloadedBase::fetch(&client, &self.cache, &report.status, &overlay).await?;
    Ok((report.status, base, overlay, commit))
  }

  /// Whether the workspace has changes, by the same definition `gfs status`
  /// reports.
  ///
  /// **Not `Overlay::is_empty`.** That answers "does the journal have rows",
  /// which is a different question: opening a base file for writing copies it up
  /// and leaves a row whether or not the bytes end up different. A caller who
  /// edited a file and undid the edit is told `nothing to commit, working tree
  /// clean` by `status` — and was then refused by `switch` with "the workspace
  /// has local changes", naming a change the tool it had just run said did not
  /// exist and offering nothing to discard.
  ///
  /// `Status::is_clean` is the definition a user can act on, so it is the one the
  /// gate uses. `status` hashes local content rather than reading rows, which is
  /// why the cheap version was reached for; the cost is bounded by the number of
  /// *modified* paths, not by the tree, and this runs only on a re-pin.
  async fn workspace_is_clean(&self) -> Result<bool, GfsError> {
    let overlay = Arc::clone(&self.overlay);
    let algorithm = {
      let current = self.current.lock().expect("current pin");
      current.commit.algorithm()
    };
    let status = tokio::task::spawn_blocking(move || overlay.status(algorithm))
      .await
      .map_err(|e| GfsError::internal(format!("the status task failed: {e}")))?
      .map_err(crate::fs::overlay_as_service_error)?;
    Ok(status.is_clean())
  }

  /// Unpublish, unmount, release the lease, and leave `mount.json` saying so.
  ///
  /// Every teardown short of an explicit unmount comes here — `gfs daemon
  /// stop`, the SIGTERM a reboot sends, a control socket that failed — and
  /// each is one a remount should be able to undo, so the record stays, marked
  /// `Released`. [`Mount::unmount`] is the one path that removes it.
  pub async fn shutdown(self: &Arc<Self>) {
    self.teardown.get_or_init(|| self.tear_down()).await;
  }

  async fn tear_down(self: &Arc<Self>) {
    self.shutting_down.store(true, Ordering::SeqCst);
    // Unpublish first: the job must stop being able to reach the mount before
    // the mount stops being able to serve it, or a read in flight sees ENOTCONN
    // rather than a missing workspace. With a direct mount the unmount below is
    // what actually does it, and this stays because a privileged publisher's
    // unpublish is a real step that must keep happening in this order.
    let _ = self.publisher.unpublish();

    // Taken out under the lock and unmounted outside it: `unmount_session`
    // awaits, and holding a `std::sync::Mutex` across an await is how a daemon
    // deadlocks on its own shutdown.
    let session = self.session.lock().expect("fuse session").take();
    let mountpoint = self.publisher.mountpoint().to_path_buf();
    if let Some(session) = session {
      unmount_session(session, mountpoint.clone(), self.connection.clone()).await;
    }
    let (client, monitor) = {
      let current = self.current.lock().expect("current pin");
      (Arc::clone(&current.client), Arc::clone(&current.monitor))
    };
    if let Err(e) = client.release_mount(monitor.mount_id()).await {
      tracing::warn!(error = %e.message, "releasing the lease failed during shutdown");
    }
    // The workspace directory is the mount point now, so removing it is removing
    // what the job was told to use. Only the daemon's own runtime state goes:
    // the socket. `mount.json` is rewritten through the handle — the unmount
    // just made the on-disk path valid again, but the handle is still the
    // reliable route.
    if let Err(e) = self.record(LeaseState::Released) {
      tracing::warn!(error = %e.message, "recording the released mount failed");
    }
    let _ = std::fs::remove_file(self.control_socket());
  }

  /// `gfs unmount`: shut down, and remove `mount.json`, so cleanup — and
  /// `gfs remount` — can tell a workspace given up on purpose from one whose
  /// host merely stopped.
  pub async fn unmount(self: &Arc<Self>) {
    self.shutdown().await;
    let _ = std::fs::remove_file(MountState::path(&self.state_dir()));
  }

  /// Bind the control socket, without serving it.
  ///
  /// Separate from [`Mount::serve_control`] because the two have to happen at
  /// different times: the host must be able to tell a caller "your workspace is
  /// ready" only once the socket it will use is *bound*, while serving it is an
  /// endless loop that has to run on its own task.
  ///
  /// Binding inside the serve loop instead left a race that the test harness had
  /// to poll around — `gfs mount` returned as soon as the daemon said it was
  /// ready and then sent `Inspect` to a socket the spawned task had not reached
  /// yet. Handing the bound listener back makes readiness mean what it says.
  pub fn bind_control(&self) -> Result<tokio::net::UnixListener, GfsError> {
    use std::os::unix::fs::PermissionsExt;

    let path = self.control_socket();
    if let Some(parent) = path.parent() {
      std::fs::create_dir_all(parent)
        .map_err(|e| GfsError::internal(format!("creating the socket directory: {e}")))?;
      // 0700, the same boundary as the host socket's directory.
      let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    let _ = std::fs::remove_file(&path);
    let listener = tokio::net::UnixListener::bind(&path)
      .map_err(|e| GfsError::internal(format!("binding the control socket: {e}")))?;
    // 0600 (ADR 0006). Set after bind, which is the only order available; the
    // window is one syscall wide and inside a 0700 directory.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
      .map_err(|e| GfsError::internal(format!("restricting the control socket: {e}")))?;
    Ok(listener)
  }

  /// Serve the control socket until `Unmount` is received or the future is
  /// dropped.
  ///
  /// Each connection is its own task. Serving them one at a time let one slow
  /// request hold every other caller in the listen backlog: on 2026-10-09 an
  /// `FsMonitorChanges` from a `git status` hook took minutes under load, and
  /// `gfs unmount` waited behind it for eight. `Unmount` stops the accept loop
  /// once its reply is written; requests already in flight finish on their own
  /// tasks.
  pub async fn serve_control(
    self: Arc<Self>,
    listener: tokio::net::UnixListener,
  ) -> Result<(), GfsError> {
    let (unmounted, mut stop) = tokio::sync::watch::channel(false);
    loop {
      tokio::select! {
        accepted = listener.accept() => {
          let Ok((stream, _)) = accepted else {
            continue;
          };
          let daemon = Arc::clone(&self);
          let unmounted = unmounted.clone();
          tokio::spawn(async move {
            if daemon.serve_connection(stream).await {
              let _ = unmounted.send(true);
            }
          });
        }
        _ = stop.wait_for(|&stop| stop) => return Ok(()),
      }
    }
  }

  /// One control request and its reply. True when the request was `Unmount`.
  async fn serve_connection(self: &Arc<Self>, stream: tokio::net::UnixStream) -> bool {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let peer = stream.peer_cred().ok();
    let (reader, mut writer) = tokio::io::split(stream);
    let mut lines = BufReader::new(reader).lines();
    let Ok(Some(line)) = lines.next_line().await else {
      return false;
    };
    let response = match serde_json::from_str::<Request>(&line) {
      Ok(request) => {
        let name = request.name();
        let started = std::time::Instant::now();
        let response = self.handle(request).await;
        self.fs.trace.control(
          name,
          started.elapsed(),
          peer.map_or(0, |p| p.uid()),
          peer.and_then(|p| p.pid()).map_or(0, |pid| pid as u32),
        );
        response
      }
      Err(e) => Response::from_error(&GfsError::invalid(format!(
        "unrecognized control request: {e}"
      ))),
    };
    let stop = matches!(response, Response::Unmounted);
    // A response that will not encode still has to produce a line. Dropping it
    // silently closes the connection, and the caller sees only "the daemon
    // closed the control connection without replying" — which names the
    // transport for a fault that is entirely in the payload.
    let encoded = serde_json::to_string(&response).unwrap_or_else(|e| {
      tracing::error!(error = %e, "a control response could not be encoded");
      serde_json::to_string(&Response::from_error(&GfsError::internal(format!(
        "the daemon could not encode its response: {e}"
      ))))
      .expect("an error response encodes")
    });
    let _ = writer.write_all(format!("{encoded}\n").as_bytes()).await;
    let _ = writer.flush().await;
    stop
  }

  async fn handle(self: &Arc<Self>, request: Request) -> Response {
    match request {
      Request::Inspect => Response::Inspect(Box::new(self.inspect())),
      Request::Trace => Response::Trace(Box::new(self.fs.trace.report(32))),
      Request::Health => Response::Health(self.health()),
      Request::Refresh => match self.refresh().await {
        Ok(report) => Response::Refresh(report),
        Err(e) => Response::from_error(&e),
      },
      Request::CommitPlan => match self.commit_plan().await {
        Ok(plan) => Response::CommitPlan(Box::new(plan)),
        Err(e) => Response::from_error(&e),
      },
      Request::AdoptCommit { commit } => match self.adopt_commit(commit.as_str()).await {
        Ok(report) => Response::Refresh(report),
        Err(e) => Response::from_error(&e),
      },
      Request::Switch {
        selector,
        branch,
        create,
        start_point,
        detach,
      } => {
        let switched = if self.local.is_some() {
          self
            .switch_local(&selector, create, start_point.as_deref(), detach)
            .await
        } else {
          self.switch_to(selector.as_str(), branch.clone()).await
        };
        match switched {
          Ok(report) => Response::Refresh(report),
          Err(e) => Response::from_error(&e),
        }
      }
      Request::Status => match self.status().await {
        Ok(report) => Response::Status(Box::new(report)),
        Err(e) => Response::from_error(&e),
      },
      Request::FsMonitorChanges { token } => match self.fsmonitor_changes(&token).await {
        Ok(answer) => Response::FsMonitorChanges(Box::new(answer)),
        Err(e) => Response::from_error(&e),
      },
      Request::Diff => match self.diff().await {
        Ok(patch) => Response::Diff {
          patch_b64url: gfs_types::path::b64url_encode(&patch),
        },
        Err(e) => Response::from_error(&e),
      },
      Request::Export { bundle } => match self.export(&bundle).await {
        Ok(report) => Response::Export(report),
        Err(e) => Response::from_error(&e),
      },
      Request::Search(request) => match self.search(&request).await {
        Ok(report) => Response::Search(Box::new(report)),
        Err(e) => Response::from_error(&e),
      },
      Request::Log {
        skip,
        limit,
        ref from,
        first_parent,
        ref paths_b64url,
      } => {
        let decoded: Result<Vec<gfs_types::BytePath>, GfsError> = paths_b64url
          .iter()
          .map(|p| Ok(gfs_types::BytePath::new(gfs_types::path::b64url_decode(p)?)))
          .collect();
        match decoded {
          Ok(paths) => {
            let query = crate::client::LogQuery {
              skip,
              limit,
              first_parent,
              paths,
            };
            match self.log(from.as_deref(), query).await {
              Ok(report) => Response::Log(Box::new(report)),
              Err(e) => Response::from_error(&e),
            }
          }
          Err(e) => Response::from_error(&e),
        }
      }
      Request::DiffRevs { .. } => match self.diff_revs(&request).await {
        Ok(report) => Response::RevDiff(Box::new(report)),
        Err(e) => Response::from_error(&e),
      },
      Request::Ls {
        ref rev,
        ref path_b64url,
        page_size,
      } => match gfs_types::path::b64url_decode(path_b64url) {
        Ok(path) => {
          match self
            .ls(rev.as_deref(), &gfs_types::BytePath::new(path), page_size)
            .await
          {
            Ok(report) => Response::Ls(Box::new(report)),
            Err(e) => Response::from_error(&e),
          }
        }
        Err(e) => Response::from_error(&e),
      },
      Request::Cat {
        ref rev,
        ref path_b64url,
      } => match gfs_types::path::b64url_decode(path_b64url) {
        Ok(path) => {
          match self
            .cat(rev.as_deref(), &gfs_types::BytePath::new(path))
            .await
          {
            Ok((commit, content)) => Response::Cat {
              commit,
              content_b64url: gfs_types::path::b64url_encode(&content),
            },
            Err(e) => Response::from_error(&e),
          }
        }
        Err(e) => Response::from_error(&e),
      },
      Request::Blame {
        ref rev,
        ref path_b64url,
      } => match gfs_types::path::b64url_decode(path_b64url) {
        Ok(path) => {
          match self
            .blame(rev.as_deref(), &gfs_types::BytePath::new(path))
            .await
          {
            Ok(report) => Response::Blame(Box::new(report)),
            Err(e) => Response::from_error(&e),
          }
        }
        Err(e) => Response::from_error(&e),
      },
      Request::LfsClean { ref path_b64url } => match gfs_types::path::b64url_decode(path_b64url) {
        Ok(path) => match self.lfs_clean(&gfs_types::BytePath::new(path)).await {
          Ok(pointer) => Response::LfsClean { pointer },
          Err(e) => Response::from_error(&e),
        },
        Err(e) => Response::from_error(&e),
      },
      Request::LfsSmudge {
        ref path_b64url,
        ref oid,
      } => {
        let decoded = gfs_types::path::b64url_decode(path_b64url).and_then(|path| {
          gfs_types::ObjectId::parse_qualified(oid)
            .map(|oid| (path, oid))
            .map_err(|e| GfsError::invalid(format!("not a content key: {e}")))
        });
        match decoded {
          Ok((path, oid)) => match self.lfs_smudge(&gfs_types::BytePath::new(path), &oid).await {
            Ok(path) => Response::LfsSmudge { path },
            Err(e) => Response::from_error(&e),
          },
          Err(e) => Response::from_error(&e),
        }
      }
      Request::OpLog {
        action,
        seconds,
        pid,
        max_bytes,
      } => {
        let Some(oplog) = self.fs.trace.oplog() else {
          return Response::from_error(&GfsError::new(
            ErrorCode::FailedPrecondition,
            "this host keeps no operation log",
          ));
        };
        match action {
          crate::control::OpLogAction::Start => oplog.start(
            seconds.map_or(crate::oplog::DEFAULT_WINDOW, Duration::from_secs),
            pid,
            max_bytes,
          ),
          crate::control::OpLogAction::Stop => oplog.stop(),
          crate::control::OpLogAction::Status => {}
        }
        Response::OpLog(Box::new(oplog.status()))
      }
      Request::Unmount => {
        self.unmount().await;
        Response::Unmounted
      }
    }
  }
}

/// One commit, as the control socket carries it.
fn log_entry(c: gfs_types::CommitMeta) -> crate::control::LogEntry {
  crate::control::LogEntry {
    commit: c.commit.to_qualified(),
    tree: c.tree.to_qualified(),
    parents: c.parents.iter().map(|p| p.to_qualified()).collect(),
    author_name: c.author.name,
    author_email: c.author.email,
    author_time: c.author.time.secs,
    author_tz_offset_minutes: c.author.tz_offset_minutes,
    committer_name: c.committer.name,
    committer_email: c.committer.email,
    committer_time: c.committer.time.secs,
    committer_tz_offset_minutes: c.committer.tz_offset_minutes,
    message: c.message,
  }
}

/// Make a path absolute without requiring it to exist.
///
/// `canonicalize` would be stronger but demands that every component already
/// exists, which the workspace path deliberately does not: it is about to be
/// created as a directory to mount on.
fn absolute(path: &Path) -> Result<PathBuf, GfsError> {
  std::path::absolute(path)
    .map_err(|e| GfsError::invalid(format!("{} cannot be made absolute: {e}", path.display())))
}

/// A pin, plus the two things the filesystem needs that the pin does not hold.
///
/// `gitdir` and `root` belong to the *filesystem's* view of a commit rather than
/// to the mount's bookkeeping, so they are handed straight to [`Gfs::new`] or
/// [`Gfs::repin`] and not stored twice.
struct Resolved {
  pin: Pin,
  facts: GitDirFacts,
  root: gfs_types::TreeEntryInfo,
}

/// Take out a lease on what a selector resolves to, and build everything that
/// reads through it.
///
/// Creates no FUSE session and touches no live filesystem: the caller decides
/// whether this is the first pin (mount it) or a replacement (swap it in). That
/// split is what makes a failed `gfs switch` a no-op — the mount is only
/// disturbed once this has already succeeded.
async fn resolve_pin(
  config: &MountSpec,
  local: Option<&Arc<crate::local::LocalRepository>>,
  selector: &str,
  epoch: u64,
) -> Result<Resolved, GfsError> {
  if let Some(local) = local {
    return resolve_local_pin(config, local, selector, epoch).await;
  }
  let grant = create_mount(config, selector).await?;

  let commit = ObjectId::parse_qualified(&grant.commit_oid)
    .map_err(|e| GfsError::internal(format!("server returned an unparseable commit: {e}")))?;
  let tree = ObjectId::parse_qualified(&grant.tree_oid)
    .map_err(|e| GfsError::internal(format!("server returned an unparseable tree: {e}")))?;
  let mount_id = MountId::parse(&grant.mount_id)?;
  let snapshot_time = grant
    .snapshot_time
    .map(|t| Timestamp::new(t.secs, t.nanos))
    .ok_or_else(|| GfsError::internal("server returned no snapshot time"))?;
  let expiry = grant
    .lease_expiry
    .map(|t| Timestamp::new(t.secs, t.nanos))
    .ok_or_else(|| GfsError::internal("server returned no lease expiry"))?;
  let interval = if grant.heartbeat_interval_seconds == 0 {
    config.lease_policy.heartbeat_interval
  } else {
    Duration::from_secs(grant.heartbeat_interval_seconds)
  };

  let client: Arc<dyn SnapshotSource> = SnapshotClient::connect(
    &config.grpc_endpoint,
    &config.http_endpoint,
    &config.token,
    MountBinding {
      repository_id: config.repository_id.clone(),
      commit: commit.clone(),
      algorithm: HashAlgorithm::Sha1,
      snapshot_time,
    },
    grant.mount_capability,
  )
  .await?;

  // One call, at mount time, so the `git` shim's `log -1` needs neither a
  // network round trip nor a credential. A failure here degrades `log -1` and
  // nothing else, so it must not fail the mount.
  let commit_meta = match client.get_commit().await {
    Ok(meta) => Some(meta),
    Err(e) => {
      tracing::warn!(error = %e.message, "commit metadata unavailable; `git log -1` will be unsupported");
      None
    }
  };

  // The ref view, also once, also best-effort. A failure costs `git describe`
  // and `origin/main`; failing the mount for it would be a worse trade, and the
  // seed leaves the previous view in place rather than emptying it.
  let refs = match client.list_refs().await {
    Ok(refs) => Some(refs),
    Err(e) => {
      tracing::warn!(
        error = %e.message,
        "ref listing unavailable; tags and remote-tracking refs will not be materialized"
      );
      None
    }
  };

  let facts = GitDirFacts {
    repository_id: config.repository_id.clone(),
    commit: commit.clone(),
    tree: tree.clone(),
    ref_name: grant.ref_name.clone(),
    mount_id: mount_id.clone(),
    control_socket: workspace_control_socket(&config.workspace),
    snapshot_time,
    grpc_endpoint: config.grpc_endpoint.clone(),
    http_endpoint: config.http_endpoint.clone(),
    generation: epoch,
    commit_meta,
    refs,
    work_ref_root: (!grant.work_ref_root.is_empty()).then(|| grant.work_ref_root.clone()),
    local_clone: None,
    objects_dir: None,
    worktree_admin: None,
  };

  let root = crate::fs::root_entry(tree.clone());

  Ok(Resolved {
    facts,
    root,
    pin: Pin {
      epoch,
      client,
      monitor: LeaseMonitor::new(mount_id, expiry, interval, config.lease_policy),
      commit,
      tree,
      ref_name: grant.ref_name,
      snapshot_time,
    },
  })
}

/// The local-mode half of [`resolve_pin`]: the same shape, answered by the
/// clone. No lease, so the monitor is given an expiry that never arrives and
/// the heartbeat never runs; the anchor ref in the clone is what holds the
/// commit, and `release_mount` removes it.
async fn resolve_local_pin(
  config: &MountSpec,
  local: &Arc<crate::local::LocalRepository>,
  selector: &str,
  epoch: u64,
) -> Result<Resolved, GfsError> {
  let started = std::time::Instant::now();
  let pin = local.pin(selector, &config.workspace).await?;
  let client: Arc<dyn SnapshotSource> = pin.source;
  let pinned_at = started.elapsed();

  // Both best-effort, as on the remote path, and for the same reasons.
  let commit_meta = match client.get_commit().await {
    Ok(meta) => Some(meta),
    Err(e) => {
      tracing::warn!(error = %e.message, "commit metadata unavailable; `git log -1` will be unsupported");
      None
    }
  };
  let refs = match client.list_refs().await {
    Ok(refs) => Some(refs),
    Err(e) => {
      tracing::warn!(error = %e.message, "ref listing unavailable; tags and remote-tracking refs will not be materialized");
      None
    }
  };
  tracing::info!(
    pin_ms = pinned_at.as_millis() as u64,
    facts_ms = (started.elapsed() - pinned_at).as_millis() as u64,
    refs = refs.as_ref().map_or(0, Vec::len),
    "resolved a local pin"
  );

  let facts = GitDirFacts {
    repository_id: config.repository_id.clone(),
    commit: pin.commit.clone(),
    tree: pin.tree.clone(),
    ref_name: pin.ref_name.clone(),
    mount_id: pin.mount_id.clone(),
    control_socket: workspace_control_socket(&config.workspace),
    snapshot_time: pin.snapshot_time,
    grpc_endpoint: String::new(),
    http_endpoint: String::new(),
    generation: epoch,
    commit_meta,
    refs,
    work_ref_root: None,
    local_clone: Some(local.clone_path().to_path_buf()),
    objects_dir: Some(local.objects_directory().to_path_buf()),
    worktree_admin: None,
  };
  let root = crate::fs::root_entry(pin.tree.clone());
  Ok(Resolved {
    facts,
    root,
    pin: Pin {
      epoch,
      client,
      monitor: LeaseMonitor::new(
        pin.mount_id,
        crate::local::far_future(),
        config.lease_policy.heartbeat_interval,
        config.lease_policy,
      ),
      commit: pin.commit,
      tree: pin.tree,
      ref_name: pin.ref_name,
      snapshot_time: pin.snapshot_time,
    },
  })
}

/// Open (or adopt) the mount's one overlay, pre-mount.
///
/// The journal opens at the on-disk path — the last moment it resolves to
/// the real directory — and its connection is kept; content I/O roots at the
/// retained handle, which stays true after the mount shadows the path.
fn open_overlay(
  config: &MountSpec,
  overlay_dir: &Path,
  store_root: &Path,
  resolved: &Resolved,
) -> Result<Arc<Overlay>, GfsError> {
  let overlay = Arc::new(
    Overlay::open_with_store_root(
      overlay_dir,
      store_root,
      &Binding {
        repository_id: config.repository_id.as_str().to_owned(),
        base_commit: resolved.pin.commit.to_qualified(),
      },
      resolved.pin.snapshot_time,
      config.overlay.clone(),
    )
    .map_err(crate::fs::overlay_as_service_error)?,
  );
  let recovery = overlay.recovery();
  if !recovery.is_clean() {
    tracing::warn!(
      orphan_files = recovery.orphan_files_removed,
      orphan_bytes = recovery.orphan_bytes_removed,
      temporaries = recovery.temporary_files_removed,
      missing = recovery.missing_content.len(),
      "recovered an overlay left behind by a previous process"
    );
  }
  if !recovery.missing_content.is_empty() {
    // The store's invariant says this cannot happen. Reported at `error` because
    // it means bytes a job was told were written are not on disk, and continuing
    // quietly would serve an empty file in their place.
    tracing::error!(
      ids = ?recovery.missing_content,
      "overlay content referenced by the journal is missing"
    );
  }
  Ok(overlay)
}

async fn create_mount(
  config: &MountSpec,
  selector: &str,
) -> Result<v1::CreateMountResponse, GfsError> {
  let channel = tonic::transport::Endpoint::from_shared(config.grpc_endpoint.clone())
    .map_err(|e| GfsError::invalid(format!("invalid gRPC endpoint: {e}")))?
    .connect()
    .await
    .map_err(|e| {
      GfsError::new(
        ErrorCode::Unavailable,
        format!("connecting to the GFS server: {e}"),
      )
    })?;
  let mut client = v1::snapshot_service_client::SnapshotServiceClient::new(channel);
  let mut request = tonic::Request::new(v1::CreateMountRequest {
    repository_id: config.repository_id.as_str().to_owned(),
    revision_selector: selector.to_owned(),
    requested_ttl_seconds: 0,
  });
  if !config.token.is_empty() {
    let value = format!("Bearer {}", config.token)
      .parse()
      .map_err(|_| GfsError::invalid("token is not a valid header value"))?;
    request.metadata_mut().insert("authorization", value);
  }
  Ok(
    client
      .create_mount(request)
      .await
      .map_err(|s| gfs_proto::convert::from_status(&s))?
      .into_inner(),
  )
}

/// Refuse to start on top of a live daemon; clean up after a dead one.
///
/// ADR 0003 measured that a mount point survives its daemon and returns
/// `ENOTCONN` until something calls `fusermount3 -u`, so orphan cleanup is an
/// explicit responsibility rather than something the kernel does. The ordering
/// here is ADR 0011's load-bearing recovery sequence: **lazy-unmount first**,
/// so that opening the real `.git` afterwards reaches the disk and not a dead
/// mount, then reopen, then remount.
fn adopt_or_refuse_workspace(workspace: &Path) -> Result<(), GfsError> {
  let socket = workspace_control_socket(workspace);
  if socket.exists() {
    if crate::control::is_live(&socket) {
      return Err(GfsError::new(
        ErrorCode::Conflict,
        format!(
          "a live GFS daemon already serves {}; unmount it before mounting again",
          workspace.display()
        ),
      ));
    }
    let _ = std::fs::remove_file(&socket);
  }

  // Unmount anything a killed daemon left behind. Every operation on such a
  // mount point returns ENOTCONN, so a new mount over it would be unreachable
  // -- and so would the real `.git` beneath it, which the retained-handle open
  // needs next. Unmounting a path that is not mounted is harmless and quiet.
  //
  // The legacy sweep set stays: a daemon killed before ADR 0011 left a
  // sibling state directory with its own odb view mount (and, before ADR
  // 0003's second amendment, a `generations/` tree). An upgrade must not
  // require the operator to know that the layout moved.
  let legacy_state = legacy_state_dir(workspace);
  let mut orphans = vec![workspace.to_path_buf(), legacy_state.join("odb")];
  if let Ok(entries) = std::fs::read_dir(legacy_state.join("generations")) {
    orphans.extend(entries.flatten().map(|entry| entry.path()));
  }
  for path in orphans {
    detach(&path);
  }

  // `mount.json` stays: the mount about to start rewrites it, and one that
  // fails leaves the previous record for the next remount to retry from.
  migrate_legacy_state(workspace, &legacy_state);
  Ok(())
}

/// Lazily unmount whatever is mounted at `path`. Quiet and harmless when
/// nothing is.
pub(crate) fn detach(path: &Path) {
  let _ = std::process::Command::new("fusermount3")
    .args(["-u", "-z"])
    .arg(path)
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .status();
}

/// Where a pre-ADR-0011 mount kept its state: the sibling `<workspace>.gfs`.
/// The clone's common git directory: where its refs, objects and shared
/// config live, and where its `worktrees/` are.
fn clone_common_dir(local: &crate::local::LocalRepository) -> PathBuf {
  let objects = local.objects_directory();
  let common = objects.parent().unwrap_or(objects);
  common
    .canonicalize()
    .unwrap_or_else(|_| common.to_path_buf())
}

fn legacy_state_dir(workspace: &Path) -> PathBuf {
  let mut name = workspace.as_os_str().to_os_string();
  name.push(".gfs");
  PathBuf::from(name)
}

/// Adopt a two-place workspace into the single-mount layout.
///
/// Moves the real git dir to `<workspace>/.git` and the overlay under
/// `.git/gfs/overlay`, which is a rename on the same filesystem — the state
/// directory was a sibling of the workspace. Local commits and unexported
/// edits survive because they are moved, not recreated; the alternates file
/// is rewritten by the seed that follows. Best-effort beyond the git dir
/// move: a failure leaves the old directory in place and the mount proceeds
/// as a fresh workspace, which is what a missing legacy directory means too.
fn migrate_legacy_state(workspace: &Path, legacy: &Path) {
  let legacy_git = legacy.join("git");
  if !legacy_git.is_dir() {
    return;
  }
  let real_git = workspace.join(GIT_DIR_NAME);
  if real_git.exists() {
    // Both layouts present: the new one wins, and the old one is left for the
    // operator rather than guessed about.
    tracing::warn!(
      legacy = %legacy.display(),
      "both a legacy state directory and a workspace .git exist; ignoring the legacy one"
    );
    return;
  }
  if std::fs::create_dir_all(workspace).is_err() || std::fs::rename(&legacy_git, &real_git).is_err()
  {
    tracing::warn!(legacy = %legacy.display(), "could not adopt the legacy git dir");
    return;
  }
  let state = real_git.join(crate::passthrough::STATE_SUBDIR);
  let _ = std::fs::create_dir_all(&state);
  // The old layout kept one overlay directory per epoch; the new one keeps
  // exactly one. The highest epoch is the live overlay — the others were
  // superseded and only survived a crash before their cleanup ran.
  let legacy_overlay = legacy.join("overlay");
  if let Ok(entries) = std::fs::read_dir(&legacy_overlay) {
    let newest = entries
      .flatten()
      .filter_map(|entry| {
        let epoch: u64 = entry.file_name().to_str()?.parse().ok()?;
        Some((epoch, entry.path()))
      })
      .max_by_key(|(epoch, _)| *epoch);
    if let Some((_, dir)) = newest {
      let _ = std::fs::rename(&dir, state.join("overlay"));
    }
  }
  // What remains is runtime debris: the old mount.json, socket, odb view
  // mountpoint. The directory goes with it.
  let _ = std::fs::remove_dir_all(legacy);
  tracing::info!(
    workspace = %workspace.display(),
    "adopted a pre-ADR-0011 state directory into the workspace"
  );
}

/// The commit a workspace branch points at, loose or packed.
/// The carry plan, or -- when anything conflicts -- the refusal `git switch`
/// would give, naming up to twenty paths.
fn refuse_or<T>(mut conflicts: Vec<String>, target: &str, plan: T) -> Result<T, GfsError> {
  if conflicts.is_empty() {
    return Ok(plan);
  }
  conflicts.sort();
  conflicts.dedup();
  let shown = conflicts.len().min(20);
  let mut message =
    format!("your local changes to these paths would be overwritten by switching to {target}:\n");
  for line in &conflicts[..shown] {
    message.push_str(&format!("  {line}\n"));
  }
  if conflicts.len() > shown {
    message.push_str(&format!("  ... and {} more\n", conflicts.len() - shown));
  }
  message.push_str(
    "commit or discard them before `gfs switch`, or use `git switch`, which merges them \
     file by file",
  );
  Err(GfsError::new(ErrorCode::FailedPrecondition, message))
}

fn workspace_branch(git_dir: &std::path::Path, name: &str) -> Option<String> {
  workspace_ref(git_dir, &format!("refs/heads/{name}"))
}

/// A ref's commit in the workspace, loose or packed; `None` for a symbolic
/// one. A linked worktree's are the clone's.
fn workspace_ref(git_dir: &std::path::Path, refname: &str) -> Option<String> {
  crate::worktree::read_ref(git_dir, refname)
}

/// Write `refs/heads/<name>`, recording it and any directory it created in
/// `wrote` (relative to the git dir) for the kernel to be told. A linked
/// worktree's branch is created in the clone, through Git.
fn write_branch_ref(
  git_dir: &std::path::Path,
  linked: Option<&std::path::Path>,
  name: &str,
  commit: &str,
  wrote: &mut Vec<String>,
) -> Result<(), GfsError> {
  let rel = format!("refs/heads/{name}");
  if let Some(admin) = linked {
    return crate::worktree::create_ref(admin, &rel, commit);
  }
  let io = |e: std::io::Error| GfsError::internal(format!("writing {rel}: {e}"));
  let parent = rel.rsplit_once('/').map_or("", |(parent, _)| parent);
  crate::gitdir::create_dirs(git_dir, parent, wrote).map_err(io)?;
  std::fs::write(git_dir.join(&rel), format!("{commit}\n")).map_err(io)?;
  wrote.push(rel.clone());
  Ok(())
}

/// `branch.<branch>` tracking `upstream`, in the user's `.git/config` where
/// Git would put it -- unless the branch already has a section.
fn add_branch_upstream(
  git_dir: &std::path::Path,
  linked: Option<&std::path::Path>,
  branch: &str,
  upstream: &crate::gitdir::Upstream,
  wrote: &mut Vec<String>,
) -> Result<(), GfsError> {
  if let Some(admin) = linked {
    return crate::worktree::set_upstream(admin, branch, upstream);
  }
  let path = git_dir.join("config");
  let io = |e: std::io::Error| GfsError::internal(format!("updating .git/config: {e}"));
  let mut config = std::fs::read_to_string(&path).map_err(io)?;
  let before = config.len();
  crate::gitdir::add_upstream(&mut config, branch, upstream);
  if config.len() != before {
    std::fs::write(&path, config).map_err(io)?;
    wrote.push("config".to_owned());
  }
  Ok(())
}

/// Git's rules for a branch name, from Git itself.
fn check_branch_name(name: &str) -> Result<(), GfsError> {
  let ok = std::process::Command::new("git")
    .args(["check-ref-format", "--branch", name])
    .env_remove("GIT_DIR")
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .status()
    .map(|s| s.success())
    .unwrap_or(false);
  // `--branch` also accepts `@{-1}` and friends, which name no new branch.
  if ok && !name.starts_with('@') && !name.starts_with('-') {
    Ok(())
  } else {
    Err(GfsError::invalid(format!("'{name}' is not a valid branch name")))
  }
}

/// `gfs switch -c <new> <start_point>`: a workspace branch, a remote-tracking
/// ref such as `origin/<x>` or `local/<x>` (which the new branch then tracks,
/// as `branch.autoSetupMerge` does), or any revision the clone resolves.
/// Remote-tracking refs are read in the workspace, where `git fetch` moves
/// them; the switch has already copied the objects they name into the clone.
async fn resolve_start_point(
  local: &crate::local::LocalRepository,
  git_dir: &std::path::Path,
  point: &str,
) -> Result<(String, Option<crate::gitdir::Upstream>), GfsError> {
  if let Some(commit) = workspace_branch(git_dir, point) {
    return Ok((commit, None));
  }
  let tracking = format!("refs/remotes/{point}");
  if let Some(commit) = workspace_ref(git_dir, &tracking) {
    let upstream = crate::gitdir::CloneRemotes::read(local.clone_path()).tracking(&tracking);
    return Ok((commit, upstream));
  }
  Ok((local.resolve(point).await?.to_hex(), None))
}

/// `gfs:<generation>:<instance>:<sequence>`, or `None` for anything else --
/// including the seeded index's token from before this format, which then
/// gets the full answer.
fn parse_fsmonitor_token(token: &str) -> Option<(u64, u64, u64)> {
  let mut parts = token.strip_prefix("gfs:")?.split(':');
  let generation = parts.next()?.parse().ok()?;
  let instance = parts.next()?.parse().ok()?;
  let sequence = parts.next()?.parse().ok()?;
  parts.next().is_none().then_some((generation, instance, sequence))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_stale_socket_is_removed_and_a_live_one_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let socket = workspace_control_socket(&workspace);
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();

    // A stale socket file with nothing listening: adopted.
    std::fs::write(&socket, b"").unwrap();
    adopt_or_refuse_workspace(&workspace).unwrap();
    assert!(!socket.exists());

    // A real listener: refused, because two daemons over one workspace would
    // each believe they own the lease.
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let e = adopt_or_refuse_workspace(&workspace).unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict);
    let _ = std::fs::remove_file(&socket);
  }

  #[test]
  fn a_legacy_state_directory_is_adopted_into_the_workspace() {
    // The upgrade path: `<ws>.gfs/git` becomes `<ws>/.git`, the *newest*
    // epoch's overlay becomes the one `.git/gfs/overlay`, and local state
    // survives the move.
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("ws");
    let legacy = tmp.path().join("ws.gfs");
    std::fs::create_dir_all(legacy.join("git/refs/heads")).unwrap();
    std::fs::write(legacy.join("git/HEAD"), b"ref: refs/heads/main\n").unwrap();
    std::fs::create_dir_all(legacy.join("overlay/1")).unwrap();
    std::fs::write(legacy.join("overlay/1/overlay.sqlite"), b"old").unwrap();
    std::fs::create_dir_all(legacy.join("overlay/2")).unwrap();

    std::fs::write(legacy.join("overlay/2/overlay.sqlite"), b"live").unwrap();
    std::fs::write(legacy.join("mount.json"), b"{}").unwrap();

    adopt_or_refuse_workspace(&workspace).unwrap();

    assert_eq!(
      std::fs::read_to_string(workspace.join(".git/HEAD")).unwrap(),
      "ref: refs/heads/main\n"
    );
    assert_eq!(
      std::fs::read(workspace.join(".git/gfs/overlay/overlay.sqlite")).unwrap(),
      b"live",
      "the newest epoch is the one adopted"
    );
    assert!(!legacy.exists(), "the legacy directory is gone");
  }
}
