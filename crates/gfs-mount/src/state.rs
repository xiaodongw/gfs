//! `mount.json`: what a mount is, durably.
//!
//! DESIGN.md section 8.3 lists it as the first thing in a job's state directory,
//! and PLAN.md M2.1 fixes the contents: pinned repository, commit, snapshot time,
//! lease state, API version, and format version. It exists so that a restarted
//! daemon can resume a live mount rather than abandoning a job, and so that an
//! orchestrator cleaning up after a crash can tell what to release.
//!
//! # It holds a credential, and that is why it is 0600
//!
//! The mount capability is in this file. It has to be: a daemon that restarts
//! cannot renew a lease it cannot prove it holds, and the alternative — asking
//! the control plane to re-issue one — would make lease renewal depend on the
//! very authentication round trip that a control-plane outage removes. The file
//! is written 0600 in a directory the daemon owns, which is the same boundary
//! ADR 0006 puts around the blob cache.
//!
//! # Writes are atomic
//!
//! Temporary file, `fsync`, rename. A `mount.json` truncated by a crash is worse
//! than no `mount.json` at all: the orchestrator would read a valid-looking file
//! naming a lease it cannot release.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use gfs_types::error::{ErrorCode, GfsError};
use gfs_types::{LeaseState, Timestamp};

pub const MOUNT_STATE_FILE: &str = "mount.json";
pub const CONTROL_SOCKET_FILE: &str = "control.sock";

/// Where a workspace keeps its state: under its git dir, at `<git dir>/gfs`.
/// See [`git_dir_for_workspace`].
pub fn state_dir_for_workspace(workspace: &Path) -> PathBuf {
  git_dir_for_workspace(workspace).join(crate::passthrough::STATE_SUBDIR)
}

/// A workspace's git dir: the admin directory its gitfile names when it is a
/// local-mode worktree of its clone (`crate::worktree`), otherwise the real
/// `<workspace>/.git` inside the folder (ADR 0011). Read from the folder, so
/// it answers with nothing mounted; from inside the serving daemon, ask the
/// mount instead -- this path would read through its own mount.
pub fn git_dir_for_workspace(workspace: &Path) -> PathBuf {
  crate::worktree::gitfile_target(workspace)
    .unwrap_or_else(|| workspace.join(crate::passthrough::GIT_DIR_NAME))
}

/// The per-user runtime directory sockets live in.
///
/// Under `XDG_RUNTIME_DIR` because that is a per-user directory the system
/// already clears on logout, which is the right lifetime for a socket naming
/// a process. The fallback is uid-qualified so two users on one machine never
/// collide.
pub fn runtime_dir() -> PathBuf {
  match std::env::var_os("XDG_RUNTIME_DIR") {
    Some(dir) => PathBuf::from(dir).join("gfs"),
    None => {
      let uid = crate::attr::Ownership::current().uid;
      std::env::temp_dir().join(format!("gfs-{uid}"))
    }
  }
}

/// The control socket for one workspace.
///
/// **Not inside the workspace**, deliberately. The state directory sits under
/// the mount (ADR 0011), and a Unix socket cannot be connected to through a
/// FUSE passthrough — `connect(2)` needs the inode the daemon bound, and the
/// passthrough can only present a look-alike. So the socket lives in the
/// runtime directory, at a name derived from the workspace path; `gfs.json`
/// inside the git dir records the same path for tools that discover the
/// workspace by walking up.
///
/// Derived by hash rather than by sanitized path because a Unix socket path is
/// capped near 108 bytes and the failure when exceeded is an opaque bind
/// error. SHA-1 here is a name, not a credential.
pub fn workspace_control_socket(workspace: &Path) -> PathBuf {
  use sha1::{Digest, Sha1};
  use std::os::unix::ffi::OsStrExt;
  let absolute = std::path::absolute(workspace).unwrap_or_else(|_| workspace.to_path_buf());
  let digest = Sha1::digest(absolute.as_os_str().as_bytes());
  let mut name = String::with_capacity(3 + 16 + 5);
  name.push_str("ws-");
  for byte in &digest[..8] {
    name.push_str(&format!("{byte:02x}"));
  }
  name.push_str(".sock");
  runtime_dir().join(name)
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct LeaseRecord {
  pub state: LeaseState,
  pub expires_at: Timestamp,
  pub heartbeat_interval_secs: u64,
  /// The capability. See the module docs: this is why the file is 0600.
  pub capability: String,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct MountState {
  /// Refused rather than misread when it does not match this build.
  pub state_format_version: u32,
  pub api_version: String,
  pub mount_id: String,
  pub repository_id: String,
  /// The selector the job asked for. Kept because `gfs refresh` re-resolves it,
  /// and because an operator reading the file wants to know what was requested,
  /// not only what it resolved to.
  pub revision_selector: String,
  pub commit: String,
  pub tree: String,
  pub ref_name: Option<String>,
  pub snapshot_time: Timestamp,
  pub grpc_endpoint: String,
  pub http_endpoint: String,
  /// Local mode (ADR 0013): the clone the workspace reads. Endpoints above
  /// are empty when this is set.
  #[serde(default)]
  pub local_clone: Option<PathBuf>,
  /// The path the job uses, which is also the FUSE mount point. A crashed
  /// daemon's mount is unmounted through this, so it is stored absolute.
  pub workspace: PathBuf,
  /// How many times this mount has been re-pinned. Incremented by `gfs refresh`,
  /// `gfs switch`, and the re-pin after `gfs commit`.
  pub generation: u64,
  pub lease: LeaseRecord,
  pub daemon_pid: u32,
  /// What the mount was asked for beyond its pin, so `gfs remount` can ask
  /// again. Absent in a file written before it was recorded.
  #[serde(default)]
  pub options: Option<MountOptions>,
}

/// The knobs a `gfs mount` set, as `mount.json` keeps them for a remount.
///
/// Never the token: a remount takes the caller's, as a mount does.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct MountOptions {
  pub cache_dir: PathBuf,
  pub cache_quota_bytes: u64,
  pub overlay_quota_bytes: u64,
  pub allow_other: bool,
  /// `None` when the mount took the host's default, so a remount takes the
  /// default of the host it lands on rather than freezing an old one.
  pub fuse_threads: Option<usize>,
  pub dispatch: crate::fs::Dispatch,
  pub writeback_cache: bool,
  pub prewarm: bool,
}

/// The commit a remount goes back to, and the ref it was on.
///
/// Asked for instead of re-resolving the selector: after a reboot `main` may
/// have moved, and the overlay refuses to reopen edits against a different
/// base, as the local-commits check refuses commits based elsewhere. The ref
/// name is carried because resolving a bare commit names no branch, and the
/// seeded `HEAD` would come back detached.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct RecordedPin {
  /// Unqualified hex, the form a selector takes.
  pub commit: String,
  pub ref_name: Option<String>,
}

impl MountState {
  pub fn path(state_dir: &Path) -> PathBuf {
    state_dir.join(MOUNT_STATE_FILE)
  }

  pub fn load(state_dir: &Path) -> Result<Self, GfsError> {
    let path = MountState::path(state_dir);
    let bytes = std::fs::read(&path).map_err(|e| {
      GfsError::new(
        ErrorCode::NotFound,
        format!("no mount state at {}: {}", path.display(), e.kind()),
      )
    })?;
    let state: MountState = serde_json::from_slice(&bytes)
      .map_err(|e| GfsError::internal(format!("mount state is unreadable: {e}")))?;
    if state.state_format_version != gfs_types::STATE_FORMAT_VERSION {
      return Err(GfsError::new(
        ErrorCode::FailedPrecondition,
        format!(
          "mount state format {} was written by a different GFS version (this build speaks {})",
          state.state_format_version,
          gfs_types::STATE_FORMAT_VERSION
        ),
      ));
    }
    Ok(state)
  }

  pub fn store(&self, state_dir: &Path) -> Result<(), GfsError> {
    let path = MountState::path(state_dir);
    let temporary = state_dir.join(".mount.json.tmp");
    let mut bytes = serde_json::to_vec_pretty(self)
      .map_err(|e| GfsError::internal(format!("serializing mount state: {e}")))?;
    bytes.push(b'\n');
    {
      let mut file = std::fs::File::create(&temporary)
        .map_err(|e| GfsError::internal(format!("creating the mount state temporary: {e}")))?;
      file
        .set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(|e| GfsError::internal(format!("restricting mount state permissions: {e}")))?;
      file
        .write_all(&bytes)
        .map_err(|e| GfsError::internal(format!("writing mount state: {e}")))?;
      file
        .sync_all()
        .map_err(|e| GfsError::internal(format!("syncing mount state: {e}")))?;
    }
    std::fs::rename(&temporary, &path)
      .map_err(|e| GfsError::internal(format!("publishing mount state: {e}")))?;
    Ok(())
  }

  pub fn control_socket(state_dir: &Path) -> PathBuf {
    state_dir.join(CONTROL_SOCKET_FILE)
  }
}

/// Create the state directory tree with the permissions the daemon owns.
pub fn prepare_state_dir(state_dir: &Path) -> Result<(), GfsError> {
  std::fs::create_dir_all(state_dir)
    .map_err(|e| GfsError::internal(format!("creating the state directory: {e}")))?;
  // 0700: the state directory holds the capability and, from M3, the overlay.
  // Jobs reach content through the mount, never by reading the daemon's state.
  std::fs::set_permissions(state_dir, std::fs::Permissions::from_mode(0o700))
    .map_err(|e| GfsError::internal(format!("restricting the state directory: {e}")))?;
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  fn sample(dir: &Path) -> MountState {
    MountState {
      state_format_version: gfs_types::STATE_FORMAT_VERSION,
      api_version: gfs_types::API_VERSION.to_owned(),
      mount_id: "m-1".to_owned(),
      repository_id: "r-1".to_owned(),
      revision_selector: "main".to_owned(),
      commit: "sha1:".to_owned() + &"ab".repeat(20),
      tree: "sha1:".to_owned() + &"cd".repeat(20),
      ref_name: Some("refs/heads/main".to_owned()),
      snapshot_time: Timestamp::from_secs(1_600_000_000),
      grpc_endpoint: "http://127.0.0.1:8431".to_owned(),
      http_endpoint: "http://127.0.0.1:8430".to_owned(),
      local_clone: None,
      workspace: dir.join("ws"),
      generation: 1,
      lease: LeaseRecord {
        state: LeaseState::Active,
        expires_at: Timestamp::from_secs(1_600_001_800),
        heartbeat_interval_secs: 300,
        capability: "gfs1.secret".to_owned(),
      },
      daemon_pid: 4242,
      options: None,
    }
  }

  #[test]
  fn mount_state_round_trips() {
    let tmp = tempfile::tempdir().unwrap();
    prepare_state_dir(tmp.path()).unwrap();
    let state = sample(tmp.path());
    state.store(tmp.path()).unwrap();
    let loaded = MountState::load(tmp.path()).unwrap();
    assert_eq!(loaded.commit, state.commit);
    assert_eq!(loaded.generation, 1);
    assert_eq!(loaded.lease.capability, "gfs1.secret");
  }

  #[test]
  fn the_capability_is_never_world_readable() {
    let tmp = tempfile::tempdir().unwrap();
    prepare_state_dir(tmp.path()).unwrap();
    sample(tmp.path()).store(tmp.path()).unwrap();
    let mode = std::fs::metadata(MountState::path(tmp.path()))
      .unwrap()
      .permissions()
      .mode();
    assert_eq!(mode & 0o777, 0o600, "mount.json holds a credential");
    assert_eq!(
      std::fs::metadata(tmp.path()).unwrap().permissions().mode() & 0o777,
      0o700
    );
  }

  #[test]
  fn a_state_file_from_another_format_version_is_refused_not_misread() {
    let tmp = tempfile::tempdir().unwrap();
    prepare_state_dir(tmp.path()).unwrap();
    let mut state = sample(tmp.path());
    state.state_format_version = gfs_types::STATE_FORMAT_VERSION + 1;
    state.store(tmp.path()).unwrap();
    let e = MountState::load(tmp.path()).unwrap_err();
    assert_eq!(e.code, ErrorCode::FailedPrecondition);
  }

  #[test]
  fn a_missing_state_file_is_not_found_rather_than_internal() {
    // The orchestrator distinguishes "no mount here" from "this mount is broken",
    // and cleanup retries only the second.
    let tmp = tempfile::tempdir().unwrap();
    let e = MountState::load(tmp.path()).unwrap_err();
    assert_eq!(e.code, ErrorCode::NotFound);
  }
}
