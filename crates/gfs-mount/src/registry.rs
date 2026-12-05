//! Which workspaces this machine has mounted, so `gfs remount` can bring them
//! all back after a reboot.
//!
//! # An index of paths, not of mounts
//!
//! The file names workspaces and nothing else. What each one was mounted at,
//! and how, is its own `mount.json`, which the mount already rewrites on every
//! re-pin; a second copy here would go stale on the first `gfs switch`, and
//! would carry state out of the 0600 directory the mount owns.
//!
//! # Why it outlives the host
//!
//! Under `$XDG_STATE_HOME` because it must survive exactly what the runtime
//! directory does not: a reboot. The cache directory is the wrong home too —
//! it is the one a user is told they may delete.
//!
//! # Who writes it
//!
//! The host adds a workspace once it is mounted and removes it on an explicit
//! unmount, and nothing else: a host stopped by `gfs daemon stop` or by the
//! SIGTERM a shutdown sends keeps its entries, because those are the mounts a
//! remount is for. `gfs remount` removes a workspace whose `mount.json` is
//! gone. Two processes, so every read-modify-write holds an `flock`.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use gfs_types::error::{ErrorCode, GfsError};

use crate::control::MountRequest;
use crate::state::{state_dir_for_workspace, MountOptions, MountState, RecordedPin};

/// `$XDG_STATE_HOME/gfs/workspaces.json`, or under `~/.local/state`.
pub fn default_path() -> PathBuf {
  std::env::var_os("XDG_STATE_HOME")
    .map(PathBuf::from)
    .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
    .unwrap_or_else(std::env::temp_dir)
    .join("gfs")
    .join("workspaces.json")
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Index {
  workspaces: Vec<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct Registry {
  path: PathBuf,
}

impl Registry {
  pub fn new(path: impl Into<PathBuf>) -> Self {
    Registry { path: path.into() }
  }

  pub fn path(&self) -> &Path {
    &self.path
  }

  /// Every remembered workspace, sorted. A missing file is an empty registry.
  pub fn list(&self) -> Result<Vec<PathBuf>, GfsError> {
    let _lock = self.lock()?;
    Ok(self.read()?.workspaces)
  }

  pub fn add(&self, workspace: &Path) -> Result<(), GfsError> {
    self.update(|index| {
      if !index.workspaces.iter().any(|w| w == workspace) {
        index.workspaces.push(workspace.to_path_buf());
        index.workspaces.sort();
      }
    })
  }

  pub fn remove(&self, workspace: &Path) -> Result<(), GfsError> {
    self.update(|index| index.workspaces.retain(|w| w != workspace))
  }

  fn update(&self, change: impl FnOnce(&mut Index)) -> Result<(), GfsError> {
    let _lock = self.lock()?;
    let mut index = self.read()?;
    change(&mut index);
    self.write(&index)
  }

  fn read(&self) -> Result<Index, GfsError> {
    match std::fs::read(&self.path) {
      Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
        GfsError::internal(format!(
          "the workspace registry {} is unreadable: {e}",
          self.path.display()
        ))
      }),
      Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Index::default()),
      Err(e) => Err(GfsError::internal(format!(
        "reading the workspace registry {}: {e}",
        self.path.display()
      ))),
    }
  }

  /// Temporary file, `fsync`, rename, as `mount.json` is written: a registry
  /// truncated by a crash would forget every workspace at once.
  fn write(&self, index: &Index) -> Result<(), GfsError> {
    let fail = |what: &str, e: std::io::Error| {
      GfsError::internal(format!(
        "{what} the workspace registry {}: {e}",
        self.path.display()
      ))
    };
    let temporary = self.path.with_extension("json.tmp");
    let mut bytes = serde_json::to_vec_pretty(index)
      .map_err(|e| GfsError::internal(format!("serializing the workspace registry: {e}")))?;
    bytes.push(b'\n');
    {
      let mut file = std::fs::File::create(&temporary).map_err(|e| fail("creating", e))?;
      file.write_all(&bytes).map_err(|e| fail("writing", e))?;
      file.sync_all().map_err(|e| fail("syncing", e))?;
    }
    std::fs::rename(&temporary, &self.path).map_err(|e| fail("publishing", e))
  }

  /// Blocking, unlike the host's singleton lock: two writers here only ever
  /// hold it for a read and a rename.
  fn lock(&self) -> Result<std::fs::File, GfsError> {
    use std::os::fd::AsRawFd;

    if let Some(parent) = self.path.parent() {
      std::fs::create_dir_all(parent)
        .map_err(|e| GfsError::internal(format!("creating {}: {e}", parent.display())))?;
      // 0700: it lists where a user's work is.
      let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    let path = self.path.with_extension("lock");
    let file = std::fs::OpenOptions::new()
      .create(true)
      .truncate(false)
      .write(true)
      .open(&path)
      .map_err(|e| GfsError::internal(format!("opening {}: {e}", path.display())))?;
    // The same documented opt-out as the host's `SingletonLock`: `flock` takes
    // a descriptor the `File` above owns and outlives, and touches no memory.
    #[allow(unsafe_code)]
    let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    if locked != 0 {
      return Err(GfsError::internal(format!(
        "locking {}: {}",
        path.display(),
        std::io::Error::last_os_error()
      )));
    }
    Ok(file)
  }
}

/// A workspace's `mount.json`, or `None` when there is none to remount from.
///
/// A workspace whose host was killed is still a FUSE mount answering ENOTCONN
/// to everything, including the read of its own record; it is detached first,
/// the way the next mount over it would detach it anyway.
pub fn recorded(workspace: &Path) -> Result<Option<MountState>, GfsError> {
  // Detached before the git dir is resolved: a local-mode workspace's `.git`
  // is a gitfile naming it, and reading that through a dead mount fails too.
  let dotgit = workspace.join(crate::passthrough::GIT_DIR_NAME);
  if std::fs::symlink_metadata(&dotgit).is_err_and(|e| e.raw_os_error() == Some(libc::ENOTCONN)) {
    crate::mount::detach(workspace);
  }
  let state_dir = state_dir_for_workspace(workspace);
  let path = MountState::path(&state_dir);
  let probe = match std::fs::metadata(&path) {
    Err(e) if e.raw_os_error() == Some(libc::ENOTCONN) => {
      crate::mount::detach(workspace);
      std::fs::metadata(&path)
    }
    other => other,
  };
  match probe {
    Ok(_) => MountState::load(&state_dir).map(Some),
    // `NotADirectory`: the path is no longer a gfs workspace at all -- a
    // `git worktree add` over it leaves `.git` a file -- which is as gone as
    // a missing record.
    Err(e)
      if matches!(
        e.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
      ) =>
    {
      Ok(None)
    }
    Err(e) => Err(GfsError::internal(format!(
      "reading {}: {e}",
      path.display()
    ))),
  }
}

/// Whether `workspace` is a folder gfs made, mounted or not: gfs's state
/// directory is there (`.git/gfs/`, or `gfs/` in the worktree entry its
/// gitfile names), or the overlay (`.gfs/overlay/`). `gfs unmount` deletes
/// `mount.json` so `remount` skips the folder, which leaves this, not
/// [`recorded`], to say that a cleanly unmounted folder is still a workspace.
///
/// Call [`recorded`] first: it detaches a dead mount, which would otherwise
/// answer every probe here with ENOTCONN.
pub fn is_workspace_folder(workspace: &Path) -> bool {
  state_dir_for_workspace(workspace).is_dir()
    || workspace
      .join(crate::passthrough::OVERLAY_HOME)
      .join("overlay")
      .is_dir()
}

/// The request that mounts a workspace again as its record describes it.
///
/// `fallback` supplies the options a record written before they were kept
/// does not have. The token is the caller's to add; endpoints are the
/// record's, because that is where the repository lives.
pub fn remount_request(
  state: &MountState,
  fallback: &MountOptions,
) -> Result<MountRequest, GfsError> {
  let commit = gfs_types::ObjectId::parse_qualified(&state.commit)
    .map_err(|e| {
      GfsError::new(
        ErrorCode::FailedPrecondition,
        format!("the recorded commit {} is unparseable: {e}", state.commit),
      )
    })?
    .to_hex();
  let options = state.options.clone().unwrap_or_else(|| fallback.clone());
  let endpoint = |e: &str| (!e.is_empty()).then(|| e.to_owned());
  Ok(MountRequest {
    state_format_version: gfs_types::STATE_FORMAT_VERSION,
    workspace: state.workspace.clone(),
    cache_dir: options.cache_dir,
    repository_id: state.repository_id.clone(),
    revision_selector: state.revision_selector.clone(),
    cache_quota_bytes: options.cache_quota_bytes,
    overlay_quota_bytes: options.overlay_quota_bytes,
    allow_other: options.allow_other,
    fuse_threads: options.fuse_threads,
    dispatch: options.dispatch,
    grpc_endpoint: endpoint(&state.grpc_endpoint),
    http_endpoint: endpoint(&state.http_endpoint),
    token: None,
    local_clone: state.local_clone.clone(),
    writeback_cache: options.writeback_cache,
    prewarm: options.prewarm,
    pin: Some(RecordedPin {
      commit,
      ref_name: state.ref_name.clone(),
    }),
  })
}
