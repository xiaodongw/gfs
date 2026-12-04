//! Local mode: a pinned commit served from a clone on this machine.
//!
//! The use case is a developer who already has a full clone of a monorepo and
//! wants one working tree per change. `git worktree add` copies the tree every
//! time — seconds and hundreds of megabytes on vscode, more on a real monorepo.
//! The mount already presents a commit lazily; this module lets it do so from
//! the clone's own object database, with no server, no lease, and nothing on
//! `PATH`.
//!
//! # What is local and what is not
//!
//! Everything. The tree, blob bytes, the shipped index, the ref view, history,
//! diff, blame, and search all come from `gfs-git` over the clone. The workspace
//! borrows the clone's object store outright — `objects/info/alternates` names
//! its `objects` directory, which is what `git worktree` does — so there is no
//! projection, no block cache, and no hydration budget: nothing crosses a
//! network, and the disk the bytes would be copied to is the disk they are
//! already on.
//!
//! # The pin is still a pin
//!
//! The selector is resolved once, at mount time, and the workspace never moves
//! with the branch. A lease anchor under `refs/gfs/mounts/` is written into the
//! clone so `git gc` there cannot prune the commit a workspace is standing on;
//! it is removed at unmount. That is the one thing local mode writes into the
//! clone, and it is the same reserved-namespace ref the server writes.
//!
//! # Blobs are served from memory
//!
//! The verified on-disk cache exists to make a network fetch happen once. Here a
//! read inflates the blob from the pack, holds it for the life of the
//! descriptor, and keeps a bounded LRU of recently inflated blobs so a build
//! re-opening the same headers thousands of times pays the inflate once. No
//! second copy of any file is written to disk.
//!
//! # Search is a scan, not an index
//!
//! The server answers search from a trigram index it builds per snapshot. Local
//! mode walks the tree and scans every eligible blob straight from the pack,
//! across as many threads as the handle pool allows, with the same scanner the
//! overlay half already uses. No index means no `SNAPSHOT_BUILDING`; the answer
//! reports coverage and truncation exactly as the server's does.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime};

use gfs_git::repository::{AsyncRepository, DiffRequest, LogOptions, WalkEntry};
use gfs_git::Libgit2Repository;
use gfs_search::{
  Completion, CorpusPolicy, Coverage, ExecutionStatus, IgnoreRules, LocalBudget, LocalOutcome,
  LocalPath, Match, Query, SearchOutcome, SearchResult, TruncationReason,
};
use gfs_types::error::{ErrorCode, GfsError};
use gfs_types::{
  limits, BytePath, CommitMeta, HashAlgorithm, MountId, ObjectId, RepositoryId, RevisionExpression,
  Timestamp, TreeEntryInfo, RESERVED_REF_PREFIX,
};

use crate::snapshot::{SnapshotCache, TreeSnapshot};
use crate::source::{
  Blame, DiffQuery, DirectoryPage, LogQuery, MountBinding, RevDiff, SnapshotSource, TreePage,
};

/// Bytes of inflated blobs kept in memory per clone.
///
/// Small, because it is not the cache a reader re-reads from: the kernel
/// keeps a file's pages once read (zero-message open keeps the page cache),
/// so what lands here is a blob between its inflate and the reads that
/// copy it out -- a large file's 128 KiB reads, and the walk prefetch's
/// window ahead of its reader. 256 MiB of it was a quarter of the daemon
/// after a whole-tree `grep`.
pub const BLOB_MEMORY_BYTES: u64 = 96 * 1024 * 1024;

/// Bytes of decoded trees kept per clone.
///
/// Every listing, lookup, and index build decodes trees, and a miss is a pack
/// lookup and an inflate. The server-sized default (2 MiB) held 5 695 of
/// universe's ~370k trees, so a first `git status` decoded nearly every tree
/// it touched twice or more. This holds all of them with room to spare, once
/// per clone rather than per workspace.
const TREE_CACHE_BYTES: usize = 256 * 1024 * 1024;

/// How long a local search may run before it reports itself truncated.
///
/// Generous against the overlay scanner's five seconds, because this is the
/// *whole* tree and a monorepo's worth of source at pack-inflate speed is tens
/// of seconds on the worst case; and finite, because an answer that never comes
/// is worse than one that says it stopped.
const SEARCH_TIME_BUDGET: Duration = Duration::from_secs(120);

/// Built indexes kept per clone, most recently used first.
///
/// One is 206 MiB on universe and takes seconds to build, while a mount of a
/// commit already built only has to read it back. Eight covers a developer
/// moving between a handful of branches without letting the directory grow
/// with every commit ever mounted.
const INDEX_CACHE_ENTRIES: usize = 8;

/// Built indexes on disk, one file per commit, under the host's cache
/// directory -- never in the clone, which local mode writes nothing into but
/// its anchor refs.
///
/// Every operation is plain filesystem work, safe to run from several mounts
/// at once: a file appears whole by rename or not at all, a reader verifies
/// what it reads, and eviction counts what is on disk rather than what this
/// process wrote, so the bound holds across daemon restarts.
#[derive(Clone, Debug)]
struct IndexCache {
  dir: PathBuf,
}

impl IndexCache {
  fn path(&self, commit_hex: &str) -> PathBuf {
    self.dir.join(format!("{commit_hex}.index"))
  }

  /// A cached index whose trailer checks out, touched so eviction keeps it.
  /// Anything else -- absent, truncated, corrupt -- is a miss, and a corrupt
  /// file is removed so the next build replaces it.
  fn get(&self, commit_hex: &str) -> Option<Vec<u8>> {
    let path = self.path(commit_hex);
    let bytes = std::fs::read(&path).ok()?;
    if !verify_index_sha1(&bytes) {
      let _ = std::fs::remove_file(&path);
      return None;
    }
    if let Ok(file) = std::fs::File::options().write(true).open(&path) {
      let _ = file.set_modified(SystemTime::now());
    }
    Some(bytes)
  }

  /// Store an index: written whole to a file only this writer names, synced,
  /// then renamed into place, so no reader ever sees a partial index -- one
  /// reused as `.git/index` would make `git status` report every file deleted.
  fn put(&self, commit_hex: &str, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(&self.dir)?;
    let nanos = SystemTime::now()
      .duration_since(std::time::UNIX_EPOCH)
      .map(|d| d.as_nanos())
      .unwrap_or_default();
    let temp = self
      .dir
      .join(format!(".{commit_hex}.{}.{nanos}.tmp", std::process::id()));
    let written = (|| {
      let mut file = std::fs::File::create(&temp)?;
      file.write_all(bytes)?;
      file.sync_all()?;
      std::fs::rename(&temp, self.path(commit_hex))
    })();
    if written.is_err() {
      let _ = std::fs::remove_file(&temp);
    }
    written?;
    self.evict();
    Ok(())
  }

  /// Keep the most recently used [`INDEX_CACHE_ENTRIES`], by mtime.
  fn evict(&self) {
    let Ok(listing) = std::fs::read_dir(&self.dir) else {
      return;
    };
    let mut cached: Vec<(SystemTime, PathBuf)> = listing
      .filter_map(Result::ok)
      .filter(|e| e.path().extension().is_some_and(|x| x == "index"))
      .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
      .collect();
    cached.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    for (_, path) in cached.into_iter().skip(INDEX_CACHE_ENTRIES) {
      let _ = std::fs::remove_file(path);
    }
  }
}

/// One clone opened by this host, shared by every workspace mounted from it.
pub struct LocalRepository {
  clone: PathBuf,
  repository_id: RepositoryId,
  objects: PathBuf,
  repo: AsyncRepository,
  /// Blob reads, from any number of threads at once; libgit2 (`repo`)
  /// answers whatever this cannot.
  reader: Arc<gfs_git::pack::ObjectStore>,
  blobs: Mutex<BlobMemory>,
  index_cache: IndexCache,
  snapshot_cache: SnapshotCache,
  /// Snapshots open in this process, by commit, so every workspace of one
  /// commit shares one mapping.
  snapshots: Mutex<HashMap<String, Weak<TreeSnapshot>>>,
  /// Blobs being inflated, so a reader and the prefetch (or two readers)
  /// asking for one at once inflate it once.
  inflating: Mutex<HashMap<String, Arc<tokio::sync::OnceCell<Arc<Vec<u8>>>>>>,
  prefetch: Arc<Prefetch>,
}

impl Drop for LocalRepository {
  fn drop(&mut self) {
    self.prefetch.wake.notify_waiters();
  }
}

impl std::fmt::Debug for LocalRepository {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("LocalRepository")
      .field("clone", &self.clone)
      .field("repository_id", &self.repository_id)
      .finish_non_exhaustive()
  }
}

impl LocalRepository {
  /// Bytes this clone keeps in memory for every workspace over it: inflated
  /// blobs, then decoded trees.
  pub fn memory(&self) -> (u64, u64) {
    let blobs = self.blobs.lock().expect("blob memory").bytes;
    (blobs, self.repo.blocking().tree_cache_stats().bytes as u64)
  }

  /// Open a clone. Blocking: libgit2 opens its handles here. Built indexes
  /// are kept under `cache_dir`, beside the per-repository state the blob
  /// cache and the odb projection keep there.
  pub fn open(clone: &Path, cache_dir: &Path) -> Result<Arc<Self>, GfsError> {
    let clone = clone.canonicalize().map_err(|e| {
      GfsError::new(
        ErrorCode::NotFound,
        format!("no clone at {}: {e}", clone.display()),
      )
    })?;
    let repo = Libgit2Repository::open(&clone, limits::DEFAULT_REPO_HANDLES, TREE_CACHE_BYTES)?
      .with_git_size_lookup();
    let objects = repo.objects_directory()?;
    let repository_id = repository_id_for(&clone);
    let reader = gfs_git::pack::ObjectStore::open(&objects).map_err(|e| {
      GfsError::internal(format!(
        "opening the object store at {}: {e}",
        objects.display()
      ))
    })?;

    let index_cache = IndexCache {
      dir: cache_dir.join(repository_id.as_str()).join("indices"),
    };
    let snapshot_cache = SnapshotCache {
      dir: cache_dir.join(repository_id.as_str()).join("snapshots"),
    };

    Ok(Arc::new(LocalRepository {
      clone,
      repository_id,
      objects,
      repo: AsyncRepository::new(Arc::new(repo), limits::DEFAULT_REPO_HANDLES),
      reader,
      blobs: Mutex::new(BlobMemory::new(BLOB_MEMORY_BYTES)),
      index_cache,
      snapshot_cache,
      snapshots: Mutex::new(HashMap::new()),
      inflating: Mutex::new(HashMap::new()),
      prefetch: Arc::new(Prefetch::default()),
    }))
  }

  pub fn clone_path(&self) -> &Path {
    &self.clone
  }

  /// The identifier the blob cache, the overlay binding, and `mount.json` use
  /// for this clone. Derived from the canonical path so two workspaces of one
  /// clone agree and two clones never collide.
  pub fn repository_id(&self) -> &RepositoryId {
    &self.repository_id
  }

  /// The clone's object store, for `objects/info/alternates`.
  pub fn objects_directory(&self) -> &Path {
    &self.objects
  }

  /// What a revision expression names in the clone, without pinning it.
  pub async fn resolve(&self, selector: &str) -> Result<ObjectId, GfsError> {
    let expression = RevisionExpression::parse(selector, HashAlgorithm::Sha1)?;
    Ok(self.repo.resolve_expression(expression).await?.commit)
  }

  /// What a commit has at each path, `None` where it has nothing. Unlike
  /// [`SnapshotSource::batch_get_entry`], a failed lookup is an error, not an
  /// absence: `gfs switch` decides what to carry from these answers.
  ///
  /// A large batch is split across the repository's handles and looked up
  /// in parallel: after a stock checkout a switch asks for 200k paths in
  /// each of two commits, 3.2 s on one handle.
  pub async fn entries_at(
    &self,
    commit: &ObjectId,
    paths: Vec<BytePath>,
  ) -> Result<Vec<Option<TreeEntryInfo>>, GfsError> {
    const PARALLEL_FROM: usize = 4096;
    let chunk = if paths.len() < PARALLEL_FROM {
      paths.len().max(1)
    } else {
      paths.len().div_ceil(limits::DEFAULT_REPO_HANDLES)
    };
    let mut lookups = tokio::task::JoinSet::new();
    for (index, part) in paths.chunks(chunk).enumerate() {
      let repo = self.repo.clone();
      let (commit, part) = (commit.clone(), part.to_vec());
      lookups.spawn(async move { (index, repo.batch_entries(commit, part).await) });
    }
    let mut parts = Vec::new();
    while let Some(joined) = lookups.join_next().await {
      let (index, found) =
        joined.map_err(|e| GfsError::internal(format!("a tree lookup failed: {e}")))?;
      parts.push((index, found?));
    }
    parts.sort_by_key(|(index, _)| *index);
    let mut out = Vec::with_capacity(paths.len());
    for (_, part) in parts {
      for found in part {
        out.push(found?);
      }
    }
    Ok(out)
  }

  /// A commit as a pin of it would see it: its tree and snapshot time.
  pub async fn revision(
    &self,
    commit: &ObjectId,
  ) -> Result<gfs_types::ResolvedRevision, GfsError> {
    let expression = RevisionExpression::parse(&commit.to_hex(), HashAlgorithm::Sha1)?;
    self.repo.resolve_expression(expression).await
  }

  /// Every path whose entry differs between two commits.
  pub async fn changed_paths(
    &self,
    from: &ObjectId,
    to: &ObjectId,
  ) -> Result<Vec<BytePath>, GfsError> {
    self.repo.changed_paths(from.clone(), to.clone()).await
  }

  /// Every non-directory path under `root` in a commit.
  pub async fn files_under(
    &self,
    commit: &ObjectId,
    root: &BytePath,
  ) -> Result<Vec<BytePath>, GfsError> {
    Ok(
      self
        .repo
        .walk_paths(commit.clone(), root.clone())
        .await?
        .into_iter()
        .filter(|(_, mode)| *mode != gfs_types::mode::DIRECTORY)
        .map(|(path, _)| path)
        .collect(),
    )
  }

  /// Copy the objects a workspace wrote itself -- its commits, trees and
  /// blobs, which only its own `objects` holds (everything else it borrows
  /// from this clone through `objects/info/alternates`) -- into the clone,
  /// so a commit made in the workspace can be resolved, pinned and anchored
  /// here like any other. Returns how many files were copied.
  ///
  /// Additive and content-addressed, as `git push` into the clone would be:
  /// loose objects byte for byte, packs by name, each renamed into place so
  /// a reader never sees half a file. The lease anchor keeps what a pin
  /// needs; anything else is the clone's `git gc` to prune.
  pub async fn import_objects(&self, workspace_objects: PathBuf) -> Result<u64, GfsError> {
    let clone = self.objects.clone();
    tokio::task::spawn_blocking(move || import_objects(&workspace_objects, &clone))
      .await
      .map_err(|e| GfsError::internal(format!("the object import failed: {e}")))?
      .map_err(|e| GfsError::internal(format!("importing the workspace's objects: {e}")))
  }

  /// Pin a selector: resolve it, anchor the commit in the clone, and build the
  /// source that reads through it.
  pub async fn pin(
    self: &Arc<Self>,
    selector: &str,
    workspace: &Path,
  ) -> Result<LocalPin, GfsError> {
    let expression = RevisionExpression::parse(selector, HashAlgorithm::Sha1)?;
    let resolved = self.repo.resolve_expression(expression).await?;
    let mount_id = new_mount_id(workspace);
    let anchor = format!("{RESERVED_REF_PREFIX}mounts/{}", mount_id.as_str());
    {
      let anchor = anchor.clone();
      let commit = resolved.commit.clone();
      self
        .repo
        .run(move |r| r.create_lease_anchor(&anchor, &commit))
        .await?;
    }
    let source = Arc::new(LocalSource {
      repo: Arc::clone(self),
      binding: MountBinding {
        repository_id: self.repository_id.clone(),
        commit: resolved.commit.clone(),
        algorithm: HashAlgorithm::Sha1,
        snapshot_time: resolved.snapshot_time,
      },
      anchor,
      snapshot: OnceLock::new(),
    });
    Ok(LocalPin {
      source,
      mount_id,
      commit: resolved.commit,
      tree: resolved.tree,
      ref_name: resolved.ref_name,
      snapshot_time: resolved.snapshot_time,
    })
  }

  /// The index for a commit: the cached one when it verifies, otherwise built
  /// and cached. The file work runs on blocking threads with no lock held, so
  /// a 206 MiB read never stalls a runtime worker or another mount.
  pub async fn cached_index(
    &self,
    commit: &ObjectId,
    snapshot_time: Timestamp,
  ) -> Result<Vec<u8>, GfsError> {
    let commit_hex = commit.to_hex();
    let cache = self.index_cache.clone();
    let key = commit_hex.clone();
    if let Some(bytes) = tokio::task::spawn_blocking(move || cache.get(&key))
      .await
      .map_err(|e| GfsError::internal(format!("the index cache read failed: {e}")))?
    {
      return Ok(bytes);
    }

    let index = Arc::new(
      self
        .repo
        .index_for_commit(commit.clone(), snapshot_time)
        .await?,
    );
    // Best effort: a mount whose index could not be kept is still a mount.
    // The file stays pristine; each workspace's caches are added at seed time
    // (`gitdir::seed_git_dir`), because their ident names the worktree.
    let cache = self.index_cache.clone();
    let bytes = Arc::clone(&index);
    let stored = tokio::task::spawn_blocking(move || cache.put(&commit_hex, &bytes)).await;
    if let Ok(Err(e)) = &stored {
      tracing::debug!("could not cache the index: {e}");
    }
    Ok(Arc::try_unwrap(index).unwrap_or_else(|shared| (*shared).clone()))
  }

  /// The tree snapshot of a commit: open in this process already, cached on
  /// disk, or built from `index` (the commit's) and cached. `None` when it
  /// is not there and there is no `index` to build it from, or when it cannot
  /// be built, which leaves the workspace on libgit2's listings -- slower,
  /// never wrong.
  pub async fn tree_snapshot(
    &self,
    commit: &ObjectId,
    index: Option<&Arc<Vec<u8>>>,
  ) -> Option<Arc<TreeSnapshot>> {
    let commit_hex = commit.to_hex();
    let open = |snapshots: &mut HashMap<String, Weak<TreeSnapshot>>| {
      snapshots.retain(|_, weak| weak.strong_count() > 0);
      snapshots.get(&commit_hex).and_then(Weak::upgrade)
    };
    if let Some(snapshot) = open(&mut self.snapshots.lock().expect("snapshots")) {
      return Some(snapshot);
    }
    let started = Instant::now();
    let cache = self.snapshot_cache.clone();
    let reader = Arc::clone(&self.reader);
    let index = index.map(Arc::clone);
    let key = commit_hex.clone();
    let built = tokio::task::spawn_blocking(move || {
      if let Some(snapshot) = cache.get(&key) {
        return Ok(Some((snapshot, false)));
      }
      let Some(index) = index else {
        return Ok(None);
      };
      let snapshot = cache.build(&key, &index, |oid| reader.read_blob(oid).ok().flatten())?;
      Ok::<_, GfsError>(Some((snapshot, true)))
    })
    .await;
    let snapshot = match built {
      Ok(Ok(None)) => return None,
      Ok(Ok(Some((snapshot, built)))) => {
        tracing::info!(
          commit = %commit_hex,
          built,
          dirs = snapshot.dir_count(),
          entries = snapshot.entry_count(),
          bytes = snapshot.len_bytes(),
          ms = started.elapsed().as_millis() as u64,
          "tree snapshot ready"
        );
        Arc::new(snapshot)
      }
      Ok(Err(e)) => {
        tracing::warn!(commit = %commit_hex, "no tree snapshot, listing through libgit2: {e}");
        return None;
      }
      Err(e) => {
        tracing::warn!("the tree snapshot task failed: {e}");
        return None;
      }
    };
    let mut snapshots = self.snapshots.lock().expect("snapshots");
    // Another workspace may have opened it meanwhile; share that one.
    if let Some(snapshot) = open(&mut snapshots) {
      return Some(snapshot);
    }
    snapshots.insert(commit_hex, Arc::downgrade(&snapshot));
    Some(snapshot)
  }

  /// A blob's bytes, inflated once and shared.
  async fn blob(&self, oid: &ObjectId) -> Result<Arc<Vec<u8>>, GfsError> {
    self.blob_for(oid, false).await
  }

  /// [`LocalRepository::blob`], for a reader or (`ahead`) for the prefetch.
  async fn blob_for(&self, oid: &ObjectId, ahead: bool) -> Result<Arc<Vec<u8>>, GfsError> {
    let key = oid.to_hex();
    let held = {
      let mut blobs = self.blobs.lock().expect("blob memory");
      if ahead {
        blobs.peek(&key).map(|bytes| (bytes, false))
      } else {
        blobs.get(&key)
      }
    };
    if let Some((bytes, was_ahead)) = held {
      if was_ahead {
        self.prefetch.wake.notify_waiters();
      }
      return Ok(bytes);
    }
    let cell = Arc::clone(
      self
        .inflating
        .lock()
        .expect("inflating blobs")
        .entry(key.clone())
        .or_default(),
    );
    let inflated = cell
      .get_or_try_init(|| async {
        let bytes = Arc::new(self.read_blob_uncached(oid).await?);
        // Kept before the in-flight entry goes, so a later caller finds it
        // in one place or the other.
        self
          .blobs
          .lock()
          .expect("blob memory")
          .insert(key.clone(), Arc::clone(&bytes), ahead);
        Ok::<_, GfsError>(bytes)
      })
      .await
      .cloned();
    let mut inflating = self.inflating.lock().expect("inflating blobs");
    if inflating.get(&key).is_some_and(|c| Arc::ptr_eq(c, &cell)) {
      inflating.remove(&key);
    }
    drop(inflating);
    if !ahead && inflated.is_ok() {
      // A reader that waited on the prefetch's inflate reads it now.
      if let Some((_, true)) = self.blobs.lock().expect("blob memory").get(&key) {
        self.prefetch.wake.notify_waiters();
      }
    }
    inflated
  }

  /// Queue a directory's blobs to inflate ahead of a reader. See [`Prefetch`].
  pub fn prefetch(self: &Arc<Self>, blobs: Vec<ObjectId>) {
    if blobs.is_empty() {
      return;
    }
    {
      let mut queue = self.prefetch.queue.lock().expect("prefetch queue");
      queue.push(blobs.into());
      if queue.len() > PREFETCH_DIRS {
        queue.remove(0);
      }
    }
    if !self
      .prefetch
      .started
      .swap(true, std::sync::atomic::Ordering::AcqRel)
    {
      for _ in 0..PREFETCH_WORKERS {
        tokio::spawn(prefetch_worker(
          Arc::downgrade(self),
          Arc::clone(&self.prefetch),
        ));
      }
    }
    self.prefetch.wake.notify_waiters();
  }

  /// The next blob to inflate ahead, if the queue has one and the prefetch
  /// is not already as far ahead as it may go.
  fn next_prefetch(&self) -> Option<ObjectId> {
    let blobs = self.blobs.lock().expect("blob memory");
    if blobs.unread >= PREFETCH_AHEAD_BYTES {
      return None;
    }
    let mut queue = self.prefetch.queue.lock().expect("prefetch queue");
    while let Some(dir) = queue.last_mut() {
      match dir.pop_front() {
        Some(oid) if blobs.contains(&oid.to_hex()) => continue,
        Some(oid) => return Some(oid),
        None => {
          queue.pop();
        }
      }
    }
    None
  }

  /// A blob inflated from the pack: by the lock-free reader on a blocking
  /// worker, or by libgit2 when the reader does not have it or cannot read
  /// it (an object it does not find, a format it does not parse). Both are
  /// verified; neither serves bytes that do not hash to `oid`.
  async fn read_blob_uncached(&self, oid: &ObjectId) -> Result<Vec<u8>, GfsError> {
    if let Ok(raw) = <[u8; 20]>::try_from(oid.as_bytes()) {
      let reader = Arc::clone(&self.reader);
      match tokio::task::spawn_blocking(move || reader.read_blob(&raw)).await {
        Ok(Ok(Some(bytes))) => return Ok(bytes),
        Ok(Ok(None)) => {}
        Ok(Err(e)) => tracing::debug!(oid = %oid.to_hex(), "the pack reader failed, using libgit2: {e}"),
        Err(e) => tracing::debug!("the pack reader task failed: {e}"),
      }
    }
    self.repo.read_blob(oid.clone()).await
  }

  /// [`LocalRepository::read_blob_uncached`] for a thread that may block.
  fn read_blob_blocking(&self, oid: &ObjectId) -> Result<Vec<u8>, GfsError> {
    if let Ok(raw) = <[u8; 20]>::try_from(oid.as_bytes()) {
      match self.reader.read_blob(&raw) {
        Ok(Some(bytes)) => return Ok(bytes),
        Ok(None) => {}
        Err(e) => tracing::debug!(oid = %oid.to_hex(), "the pack reader failed, using libgit2: {e}"),
      }
    }
    self.repo.blocking().read_blob(oid)
  }
}

/// [`LocalRepository::import_objects`]: every loose object and pack in
/// `from` that `to` does not have by name.
fn import_objects(from: &Path, to: &Path) -> std::io::Result<u64> {
  fn hex(name: &str, len: usize) -> bool {
    name.len() == len && name.bytes().all(|b| b.is_ascii_hexdigit())
  }
  fn copy_into_place(src: &Path, dest: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let tmp = dest.with_file_name(format!(
      "tmp_gfs_import_{}_{}",
      std::process::id(),
      dest.file_name().and_then(|n| n.to_str()).unwrap_or("object")
    ));
    std::fs::copy(src, &tmp)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o444))?;
    std::fs::rename(&tmp, dest)
  }
  let mut copied = 0;
  let Ok(entries) = std::fs::read_dir(from) else {
    return Ok(0);
  };
  for entry in entries {
    let entry = entry?;
    let name = entry.file_name();
    let Some(name) = name.to_str() else { continue };
    if hex(name, 2) {
      for object in std::fs::read_dir(entry.path())? {
        let object = object?;
        let file = object.file_name();
        let Some(file) = file.to_str() else { continue };
        let dest = to.join(name).join(file);
        if !hex(file, 38) || dest.exists() {
          continue;
        }
        std::fs::create_dir_all(to.join(name))?;
        copy_into_place(&object.path(), &dest)?;
        copied += 1;
      }
    } else if name == "pack" {
      for pack in std::fs::read_dir(entry.path())? {
        let pack = pack?.path();
        if pack.extension().and_then(|e| e.to_str()) != Some("pack") {
          continue;
        }
        let index = pack.with_extension("idx");
        let (Some(pack_name), Some(index_name)) = (pack.file_name(), index.file_name()) else {
          continue;
        };
        let dest_index = to.join("pack").join(index_name);
        if !index.is_file() || dest_index.exists() {
          continue;
        }
        // The pack before its index: Git and libgit2 find packs by index.
        copy_into_place(&pack, &to.join("pack").join(pack_name))?;
        copy_into_place(&index, &dest_index)?;
        copied += 2;
      }
    }
  }
  Ok(copied)
}

/// What pinning a selector produced.
#[derive(Debug)]
pub struct LocalPin {
  pub source: Arc<LocalSource>,
  pub mount_id: MountId,
  pub commit: ObjectId,
  pub tree: ObjectId,
  pub ref_name: Option<String>,
  pub snapshot_time: Timestamp,
}

/// `local-<digest of the canonical clone path>`.
fn repository_id_for(clone: &Path) -> RepositoryId {
  use sha1::Digest;
  use std::os::unix::ffi::OsStrExt;
  let digest = sha1::Sha1::digest(clone.as_os_str().as_bytes());
  let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
  RepositoryId::parse(&format!("local-{hex}")).expect("a hex digest is a valid repository id")
}

/// A mount id nobody else on this host will produce: the workspace path, the
/// clock, and the process, digested. Interpolated into a ref name, so it is
/// limited to the characters `MountId` allows.
fn new_mount_id(workspace: &Path) -> MountId {
  use sha1::Digest;
  use std::os::unix::ffi::OsStrExt;
  let mut hasher = sha1::Sha1::new();
  hasher.update(workspace.as_os_str().as_bytes());
  let now = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map(|d| d.as_nanos())
    .unwrap_or_default();
  hasher.update(now.to_le_bytes());
  hasher.update(std::process::id().to_le_bytes());
  let hex: String = hasher
    .finalize()
    .iter()
    .take(10)
    .map(|b| format!("{b:02x}"))
    .collect();
  MountId::parse(&format!("local-{hex}")).expect("a hex digest is a valid mount id")
}

// ---------------------------------------------------------------------------
// The source
// ---------------------------------------------------------------------------

/// One pin's view of a local clone.
pub struct LocalSource {
  repo: Arc<LocalRepository>,
  binding: MountBinding,
  /// The ref holding the pinned commit reachable, deleted on release.
  anchor: String,
  /// The pinned commit's tree, set when the mount first reads the commit's
  /// index (before it serves anything); listings and entries of the pinned
  /// commit come from it from then on.
  snapshot: OnceLock<Arc<TreeSnapshot>>,
}

impl std::fmt::Debug for LocalSource {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("LocalSource")
      .field("clone", &self.repo.clone)
      .field("binding", &self.binding)
      .finish_non_exhaustive()
  }
}

fn page_limit(requested: u32, default: usize, max: usize) -> usize {
  if requested == 0 {
    default
  } else {
    (requested as usize).min(max)
  }
}

fn page_after(token: Vec<u8>) -> Option<Vec<u8>> {
  (!token.is_empty()).then_some(token)
}

/// A snapshot listing's page token: `@` and the offset of the next entry in
/// the directory. libgit2's tokens are names, which never start with `@`
/// followed by digits only... but a name could, so the snapshot only accepts
/// its own tokens on a listing it started -- an empty token -- or one that
/// parses; anything else goes to libgit2, which wrote it.
fn snapshot_offset(token: &[u8]) -> Option<usize> {
  if token.is_empty() {
    return Some(0);
  }
  std::str::from_utf8(token.strip_prefix(b"@")?).ok()?.parse().ok()
}

impl LocalSource {
  /// The snapshot, when `commit` is the one it describes.
  fn snapshot_of(&self, commit: &ObjectId) -> Option<&Arc<TreeSnapshot>> {
    (*commit == self.binding.commit)
      .then(|| self.snapshot.get())
      .flatten()
  }
}

#[async_trait::async_trait]
impl SnapshotSource for LocalSource {
  fn binding(&self) -> &MountBinding {
    &self.binding
  }

  fn leased(&self) -> bool {
    false
  }

  fn serves_blobs_in_memory(&self) -> bool {
    true
  }

  fn tree_snapshot(&self) -> Option<Arc<TreeSnapshot>> {
    self.snapshot.get().cloned()
  }

  fn prefetch_blobs(&self, blobs: Vec<ObjectId>) {
    self.repo.prefetch(blobs);
  }

  async fn get_entry_at(
    &self,
    commit: &ObjectId,
    path: &BytePath,
    _want_blob_ticket: bool,
  ) -> Result<Option<TreeEntryInfo>, GfsError> {
    if let Some(snapshot) = self.snapshot_of(commit) {
      return Ok(snapshot.info_at(path));
    }
    self.repo.repo.entry(commit.clone(), path.clone()).await
  }

  async fn list_directory_at(
    &self,
    commit: &ObjectId,
    path: &BytePath,
    page_token: Vec<u8>,
    page_size: u32,
    _want_blob_tickets: bool,
  ) -> Result<DirectoryPage, GfsError> {
    let limit = page_limit(
      page_size,
      limits::DEFAULT_DIRECTORY_PAGE_SIZE,
      limits::MAX_DIRECTORY_PAGE_SIZE,
    );
    if let Some((snapshot, offset)) = self
      .snapshot_of(commit)
      .zip(snapshot_offset(&page_token))
    {
      let range = snapshot.directory_at(path)?;
      let start = (range.start as usize + offset).min(range.end as usize);
      let end = (start + limit).min(range.end as usize);
      let entries = (start as u32..end as u32)
        .map(|e| {
          let entry = snapshot.entry(e);
          entry.info(path.join(entry.name))
        })
        .collect();
      let next_page_token = if end < range.end as usize {
        format!("@{}", end - range.start as usize).into_bytes()
      } else {
        Vec::new()
      };
      return Ok(DirectoryPage {
        entries,
        next_page_token,
      });
    }
    let page = self
      .repo
      .repo
      .list_directory(commit.clone(), path.clone(), page_after(page_token), limit)
      .await?;
    Ok(DirectoryPage {
      entries: page.entries,
      next_page_token: page.next_page_token.unwrap_or_default(),
    })
  }

  async fn list_tree(
    &self,
    root: &BytePath,
    page_token: Vec<u8>,
    max_entries: u32,
  ) -> Result<TreePage, GfsError> {
    let limit = page_limit(
      max_entries,
      limits::DEFAULT_TREE_PAGE_ENTRIES,
      limits::MAX_TREE_PAGE_ENTRIES,
    );
    let page = self
      .repo
      .repo
      .list_tree(
        self.binding.commit.clone(),
        root.clone(),
        page_after(page_token),
        limit,
      )
      .await?;
    Ok(TreePage {
      entries: page.entries,
      directories: page.directories,
      next_page_token: page.next_page_token.unwrap_or_default(),
    })
  }

  async fn batch_get_entry(
    &self,
    paths: &[BytePath],
    _want_blob_tickets: bool,
  ) -> Result<Vec<Option<TreeEntryInfo>>, GfsError> {
    if let Some(snapshot) = self.snapshot.get() {
      return Ok(paths.iter().map(|path| snapshot.info_at(path)).collect());
    }
    let looked_up = self
      .repo
      .repo
      .batch_entries(self.binding.commit.clone(), paths.to_vec())
      .await?;
    Ok(
      looked_up
        .into_iter()
        .map(|result| result.ok().flatten())
        .collect(),
    )
  }

  async fn read_blob(&self, oid: &ObjectId, _ticket: &str) -> Result<Vec<u8>, GfsError> {
    Ok(self.repo.blob(oid).await?.as_ref().clone())
  }

  async fn read_blob_shared(
    &self,
    oid: &ObjectId,
    _ticket: &str,
  ) -> Result<Arc<Vec<u8>>, GfsError> {
    self.repo.blob(oid).await
  }

  fn forget_blob(&self, oid: &ObjectId) {
    self
      .repo
      .blobs
      .lock()
      .expect("blob memory")
      .remove(&oid.to_hex());
  }

  async fn commit_index(&self, commit: &ObjectId) -> Result<Vec<u8>, GfsError> {
    let index = self
      .repo
      .cached_index(commit, self.binding.snapshot_time)
      .await?;
    if *commit != self.binding.commit || self.snapshot.get().is_some() {
      return Ok(index);
    }
    let index = Arc::new(index);
    if let Some(snapshot) = self.repo.tree_snapshot(commit, Some(&index)).await {
      let _ = self.snapshot.set(snapshot);
    }
    Ok(Arc::try_unwrap(index).unwrap_or_else(|shared| (*shared).clone()))
  }

  async fn load_tree_snapshot(&self) {
    if self.snapshot.get().is_some() {
      return;
    }
    let commit = &self.binding.commit;
    let mut snapshot = self.repo.tree_snapshot(commit, None).await;
    if snapshot.is_none() {
      match self.repo.cached_index(commit, self.binding.snapshot_time).await {
        Ok(index) => snapshot = self.repo.tree_snapshot(commit, Some(&Arc::new(index))).await,
        Err(e) => tracing::warn!(commit = %commit.to_hex(), "no tree snapshot, no index to build it from: {e}"),
      }
    }
    if let Some(snapshot) = snapshot {
      let _ = self.snapshot.set(snapshot);
    }
  }

  async fn get_commit_at(&self, commit: &ObjectId) -> Result<CommitMeta, GfsError> {
    self.repo.repo.read_commit(commit.clone()).await
  }

  async fn log(
    &self,
    from: Option<&ObjectId>,
    options: &LogQuery,
  ) -> Result<(Vec<CommitMeta>, bool), GfsError> {
    self
      .repo
      .repo
      .log(
        from.unwrap_or(&self.binding.commit).clone(),
        LogOptions {
          skip: options.skip as usize,
          limit: page_limit(
            options.limit,
            limits::DEFAULT_LOG_LIMIT,
            limits::MAX_LOG_LIMIT,
          ),
          first_parent: options.first_parent,
          paths: options.paths.clone(),
        },
      )
      .await
  }

  async fn resolve(&self, selector: &str) -> Result<ObjectId, GfsError> {
    let expression = RevisionExpression::parse(selector, self.binding.algorithm)?;
    Ok(self.repo.repo.resolve_expression(expression).await?.commit)
  }

  async fn list_refs(&self) -> Result<Vec<gfs_types::RefTarget>, GfsError> {
    self.repo.repo.visible_ref_targets().await
  }

  async fn diff_commits(
    &self,
    from: Option<&ObjectId>,
    to: &ObjectId,
    query: &DiffQuery,
  ) -> Result<RevDiff, GfsError> {
    let output = self
      .repo
      .repo
      .diff(DiffRequest {
        from: from.cloned(),
        to: to.clone(),
        paths: query.paths.clone(),
        format: query.format,
        context_lines: query
          .context_lines
          .unwrap_or(gfs_types::diff::DEFAULT_CONTEXT_LINES)
          .min(limits::MAX_DIFF_CONTEXT_LINES),
        max_bytes: if query.max_bytes == 0 {
          limits::DEFAULT_DIFF_BYTES
        } else {
          (query.max_bytes as usize).min(limits::MAX_DIFF_BYTES)
        },
      })
      .await?;
    Ok(RevDiff {
      rendered: output.rendered,
      files: output.files,
      truncated: output.truncated,
    })
  }

  async fn blame(&self, commit: &ObjectId, path: &BytePath) -> Result<Blame, GfsError> {
    let output = self
      .repo
      .repo
      .blame(
        commit.clone(),
        path.clone(),
        limits::MAX_SEARCHABLE_BLOB_BYTES,
      )
      .await?;
    Ok(Blame {
      hunks: output.hunks,
      content: output.content,
      truncated: output.truncated,
    })
  }

  /// A scan needs no preparation.
  async fn prepare_snapshot(&self) -> Result<bool, GfsError> {
    Ok(true)
  }

  async fn search(&self, query: &Query, max_results: u32) -> Result<SearchOutcome, GfsError> {
    let started = Instant::now();
    let commit = self.binding.commit.clone();
    let entries = self.searchable_entries(&commit, &query.scope).await?;
    let repo = Arc::clone(&self.repo);
    let query = query.clone();
    tokio::task::spawn_blocking(move || scan(&repo, &commit, &query, entries, max_results, started))
      .await
      .map_err(|e| GfsError::internal(format!("the local search task failed: {e}")))?
  }

  async fn renew_mount(&self, _mount_id: &MountId) -> Result<Timestamp, GfsError> {
    Ok(far_future())
  }

  async fn release_mount(&self, _mount_id: &MountId) -> Result<(), GfsError> {
    let anchor = self.anchor.clone();
    self
      .repo
      .repo
      .run(move |r| r.delete_lease_anchor(&anchor))
      .await
  }
}

/// A lease expiry that never arrives, for the monitor of an unleased pin.
pub fn far_future() -> Timestamp {
  let now = Timestamp::now();
  Timestamp::new(now.secs + 100 * 365 * 24 * 3600, 0)
}

impl LocalSource {
  /// Every blob-bearing entry a search over `scope` could read.
  ///
  /// A scope naming a directory walks only that subtree; one naming a file
  /// yields that file; one naming nothing yields nothing. The whole tree is
  /// walked only for the whole-tree question.
  async fn searchable_entries(
    &self,
    commit: &ObjectId,
    scope: &[u8],
  ) -> Result<Vec<WalkEntry>, GfsError> {
    let root = if scope.is_empty() {
      BytePath::root()
    } else {
      let path = BytePath::new(scope.to_vec());
      match self.repo.repo.entry(commit.clone(), path.clone()).await? {
        None => return Ok(Vec::new()),
        Some(entry) if entry.kind.is_dir_like() => path,
        Some(entry) => {
          return Ok(vec![WalkEntry {
            path,
            mode: entry.mode,
            oid: entry.oid,
            size: entry.size,
          }])
        }
      }
    };
    self.repo.repo.walk_tree(commit.clone(), root).await
  }
}

/// The scan: every regular file in `entries`, across as many threads as the
/// handle pool has handles, each running the overlay's own scanner over its
/// slice of the sorted path list and reading straight from the pack.
fn scan(
  repo: &LocalRepository,
  commit: &ObjectId,
  query: &Query,
  entries: Vec<WalkEntry>,
  max_results: u32,
  started: Instant,
) -> Result<SearchOutcome, GfsError> {
  let policy = CorpusPolicy::default();
  let mut files: Vec<(LocalPath, ObjectId)> = entries
    .into_iter()
    .filter(|e| matches!(e.mode, 0o100644 | 0o100755))
    .map(|e| {
      (
        LocalPath {
          path: e.path.as_bytes().to_vec(),
          tracked_in_base: true,
          size: e.size,
        },
        e.oid,
      )
    })
    .collect();
  files.sort_by(|a, b| a.0.path.cmp(&b.0.path));
  let candidates = files.len() as u64;

  let max_results = (max_results.max(1)) as usize;
  let budget = LocalBudget {
    max_time: SEARCH_TIME_BUDGET,
    max_bytes_read: u64::MAX,
    max_results,
  };
  let threads = std::thread::available_parallelism()
    .map(|n| n.get())
    .unwrap_or(1)
    .clamp(1, limits::DEFAULT_REPO_HANDLES);
  let chunk = files.len().div_ceil(threads).max(1);
  let ignore = IgnoreRules::default();

  // Contiguous slices of one sorted list, so concatenating the outcomes in
  // slice order is already in path order.
  let outcomes: Vec<Result<LocalOutcome, GfsError>> = std::thread::scope(|scope| {
    let handles: Vec<_> = files
      .chunks(chunk)
      .map(|slice| {
        let (paths, oids): (Vec<&LocalPath>, Vec<&ObjectId>) =
          slice.iter().map(|(p, o)| (p, o)).unzip();
        let by_path: HashMap<&[u8], &ObjectId> = paths
          .iter()
          .zip(oids.iter())
          .map(|(p, o)| (p.path.as_slice(), *o))
          .collect();
        let owned: Vec<LocalPath> = paths.into_iter().cloned().collect();
        let ignore = &ignore;
        let policy = &policy;
        scope.spawn(move || {
          gfs_search::search_local(&owned, query, policy, ignore, &budget, true, |local| {
            let Some(oid) = by_path.get(local.path.as_slice()) else {
              return Ok(None);
            };
            match repo.read_blob_blocking(oid) {
              Ok(bytes) => Ok(Some(bytes)),
              // Missing from the pack: a gap, not a miss.
              Err(e) if e.code == ErrorCode::NotFound => Ok(None),
              Err(e) => Err(e),
            }
          })
        })
      })
      .collect();
    handles
      .into_iter()
      .map(|h| {
        h.join()
          .unwrap_or_else(|_| Err(GfsError::internal("a search thread panicked")))
      })
      .collect()
  });

  let mut matches: Vec<Match> = Vec::new();
  let mut excluded: BTreeMap<String, u64> = BTreeMap::new();
  let mut eligible_paths = 0u64;
  let mut bytes_read = 0u64;
  let mut truncated = false;
  for outcome in outcomes {
    let outcome = outcome?;
    matches.extend(outcome.matches);
    for (reason, count) in outcome.excluded {
      *excluded.entry(reason.as_str().to_owned()).or_default() += count;
    }
    eligible_paths += outcome.eligible_paths;
    bytes_read += outcome.bytes_read;
    truncated |= outcome.truncated;
  }
  let over_limit = matches.len() > max_results;
  if over_limit {
    matches.truncate(max_results);
    truncated = true;
  }

  Ok(SearchOutcome::Completed(SearchResult {
    matches,
    completion: Completion {
      execution_status: if truncated {
        ExecutionStatus::Truncated
      } else {
        ExecutionStatus::Complete
      },
      truncation: truncated.then_some(if over_limit {
        TruncationReason::ResultLimit
      } else {
        TruncationReason::TimeBudget
      }),
      coverage: Coverage {
        scope: query.scope.clone(),
        eligible_paths,
        excluded,
        declared_exclusions: policy
          .declared_exclusions()
          .into_iter()
          .map(|r| r.as_str().to_owned())
          .collect(),
      },
      // No index: every answer is computed against the pack as it is.
      index_generation: 0,
      commit: commit.to_qualified(),
      stop_budget: truncated.then(|| {
        if over_limit {
          "the result limit".to_owned()
        } else {
          "the local scan's time budget".to_owned()
        }
      }),
      candidates_considered: candidates,
      bytes_read,
      elapsed_ms: started.elapsed().as_millis() as u64,
    },
  }))
}

// ---------------------------------------------------------------------------
// Index file utilities
// ---------------------------------------------------------------------------

/// Verify the SHA-1 trailer on an index file.
/// Git index files end with a 20-byte SHA-1 hash of the preceding content.
fn verify_index_sha1(index_bytes: &[u8]) -> bool {
  if index_bytes.len() < 20 {
    return false;
  }
  let (content, trailer) = index_bytes.split_at(index_bytes.len() - 20);
  use sha1::Digest;
  let hash = sha1::Sha1::digest(content);
  &hash[..] == trailer
}

// ---------------------------------------------------------------------------
// Blob memory
// ---------------------------------------------------------------------------

/// A bounded LRU of inflated blobs, keyed by object id.
/// One prefetch worker: inflate what the queue holds, then wait for more (or
/// for the reader to catch up). Holds the repository weakly, so a clone no
/// workspace uses any more is not kept open by its prefetch; dropping it
/// wakes the workers, which then find it gone and end.
async fn prefetch_worker(repo: Weak<LocalRepository>, prefetch: Arc<Prefetch>) {
  loop {
    let notified = prefetch.wake.notified();
    tokio::pin!(notified);
    // Registered before the queue is looked at, so a push or a read between
    // the look and the wait still wakes this worker.
    notified.as_mut().enable();
    let Some(strong) = repo.upgrade() else {
      return;
    };
    match strong.next_prefetch() {
      Some(oid) => {
        if let Err(e) = strong.blob_for(&oid, true).await {
          tracing::debug!(oid = %oid.to_hex(), "prefetch inflate failed: {e}");
        }
      }
      None => {
        drop(strong);
        notified.await;
      }
    }
  }
}

struct BlobMemory {
  cap: u64,
  bytes: u64,
  tick: u64,
  /// Each blob with its recency tick and whether it was inflated ahead of a
  /// reader that has not asked for it yet.
  entries: HashMap<String, (u64, Arc<Vec<u8>>, bool)>,
  order: BTreeMap<u64, String>,
  /// Bytes inflated ahead and not yet read: what bounds how far ahead the
  /// prefetch runs, so it never evicts what it inflated before it is used.
  unread: u64,
}

impl BlobMemory {
  fn new(cap: u64) -> Self {
    BlobMemory {
      cap,
      bytes: 0,
      tick: 0,
      entries: HashMap::new(),
      order: BTreeMap::new(),
      unread: 0,
    }
  }

  /// A blob, if held; a read of one inflated ahead counts it as read.
  /// Returns whether it was, so the caller can let the prefetch go on.
  fn get(&mut self, key: &str) -> Option<(Arc<Vec<u8>>, bool)> {
    let (tick, bytes, unread) = self.entries.get_mut(key)?;
    self.order.remove(tick);
    self.tick += 1;
    *tick = self.tick;
    self.order.insert(self.tick, key.to_owned());
    let was_unread = std::mem::take(unread);
    if was_unread {
      self.unread -= bytes.len() as u64;
    }
    Some((Arc::clone(bytes), was_unread))
  }

  fn contains(&self, key: &str) -> bool {
    self.entries.contains_key(key)
  }

  /// A blob, if held, without counting it as used.
  fn peek(&self, key: &str) -> Option<Arc<Vec<u8>>> {
    self.entries.get(key).map(|(_, bytes, _)| Arc::clone(bytes))
  }

  fn remove(&mut self, key: &str) {
    if let Some((tick, bytes, unread)) = self.entries.remove(key) {
      self.order.remove(&tick);
      self.bytes -= bytes.len() as u64;
      if unread {
        self.unread -= bytes.len() as u64;
      }
    }
  }

  fn insert(&mut self, key: String, bytes: Arc<Vec<u8>>, unread: bool) {
    let size = bytes.len() as u64;
    if size > self.cap || self.entries.contains_key(&key) {
      return;
    }
    while self.bytes + size > self.cap {
      let Some((_, oldest)) = self.order.pop_first() else {
        break;
      };
      if let Some((_, evicted, was_unread)) = self.entries.remove(&oldest) {
        self.bytes -= evicted.len() as u64;
        if was_unread {
          self.unread -= evicted.len() as u64;
        }
      }
    }
    self.tick += 1;
    self.order.insert(self.tick, key.clone());
    self.entries.insert(key, (self.tick, bytes, unread));
    self.bytes += size;
    if unread {
      self.unread += size;
    }
  }
}

/// Blobs inflated ahead of a reader that walks the tree: directories queued
/// most recent first, each one's files in listing order.
///
/// A whole-tree `grep` reads one file after another, and in local mode each
/// read waited for its blob to be found and inflated -- out of a cold pack,
/// a few random disk reads per delta chain -- on the reader's thread: 111 us
/// a read over 1.9 M files of universe. The filesystem queues a directory
/// here when a thread that has been reading what it lists lists another
/// (see `Walkers` in `fs.rs`); workers inflate its files into the blob memory
/// in parallel, so the reader finds them there. Most recent first, because a
/// depth-first walk reads the directory it just listed before it returns to
/// the rest of its parent; and never more than [`PREFETCH_AHEAD_BYTES`] ahead
/// of what has been read, so what it inflates is not evicted before use.
#[derive(Default)]
struct Prefetch {
  queue: Mutex<Vec<std::collections::VecDeque<ObjectId>>>,
  wake: tokio::sync::Notify,
  started: std::sync::atomic::AtomicBool,
}

/// Parallel inflates the prefetch runs at once.
const PREFETCH_WORKERS: usize = 16;
/// Directories queued at most; the oldest go first, being the least likely
/// to be read next.
const PREFETCH_DIRS: usize = 64;
/// How far ahead of the reader the prefetch may run, in inflated bytes.
const PREFETCH_AHEAD_BYTES: u64 = 32 * 1024 * 1024;
/// Files larger than this are left to their reader: one would take a large
/// share of the window, and a reader of a big file pays its inflate once
/// over many reads.
pub const PREFETCH_MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn blob_memory_evicts_least_recently_used_first() {
    let mut memory = BlobMemory::new(10);
    memory.insert("a".to_owned(), Arc::new(vec![0; 4]), false);
    memory.insert("b".to_owned(), Arc::new(vec![0; 4]), false);
    assert!(memory.get("a").is_some());
    // 4 + 4 + 4 > 10: the least recently used, `b`, goes.
    memory.insert("c".to_owned(), Arc::new(vec![0; 4]), false);
    assert!(memory.get("b").is_none());
    assert!(memory.get("a").is_some());
    assert!(memory.get("c").is_some());
    assert_eq!(memory.bytes, 8);
  }

  #[test]
  fn a_blob_larger_than_the_memory_is_not_kept() {
    let mut memory = BlobMemory::new(10);
    memory.insert("big".to_owned(), Arc::new(vec![0; 11]), false);
    assert!(memory.get("big").is_none());
    assert_eq!(memory.bytes, 0);
  }

  #[test]
  fn repository_ids_are_stable_and_distinct() {
    let a = repository_id_for(Path::new("/tmp/a"));
    let b = repository_id_for(Path::new("/tmp/b"));
    assert_eq!(a, repository_id_for(Path::new("/tmp/a")));
    assert_ne!(a, b);
    assert!(a.as_str().starts_with("local-"));
  }
}
