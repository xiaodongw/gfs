//! A local-mode workspace as a linked worktree of its clone (ADR 0013,
//! amendment of 2026-12-04).
//!
//! The workspace's `.git` is a gitfile naming an admin directory inside the
//! clone, `<clone>/.git/worktrees/gfs-<name>/`, exactly the layout
//! `git worktree add` produces: `HEAD`, the index and `config.worktree` are the
//! workspace's own, and refs, objects and the shared config are the clone's.
//! A commit made in the workspace is a commit on a branch of the clone, so
//! deleting the workspace cannot take it along.
//!
//! The admin directory sits on the clone's disk, outside the mount, so no Git
//! command run in the clone or another workspace ever reads through a FUSE
//! mount to iterate worktrees -- a hung daemon cannot hang Git elsewhere. It
//! also holds the daemon's state (`gfs/`), which therefore needs no
//! passthrough at all.
//!
//! Every entry is locked: an unmounted workspace still has its gitfile on disk
//! under the mount point, but `git worktree prune` must not drop an entry
//! whose folder is gone either, and a lock makes `git worktree remove` and
//! `move` in the clone refuse instead of deleting files through a mount.
//!
//! What gfs writes that Git owns -- a new branch, an upstream -- goes through
//! Git itself (`update-ref`, `config`), so locks, packed refs and reflogs
//! behave as they do for any other worktree.

use std::path::{Path, PathBuf};

use gfs_types::error::{ErrorCode, GfsError};

/// The prefix of every admin directory gfs registers, so the clone's
/// `git worktree list` says which entries are workspaces.
pub const ADMIN_PREFIX: &str = "gfs-";

/// Why the entry is locked, as `git worktree list` shows it.
pub const LOCK_REASON: &str = "gfs workspace: remove it with `gfs remove`";

/// The admin directory a workspace gets in `common`'s `worktrees/`: the
/// workspace's folder name for a reader, plus a hash of its absolute path so
/// two folders of the same name never share one.
pub fn admin_dir(common: &Path, workspace: &Path) -> PathBuf {
  use sha1::{Digest, Sha1};
  use std::os::unix::ffi::OsStrExt;
  let absolute = std::path::absolute(workspace).unwrap_or_else(|_| workspace.to_path_buf());
  let digest = Sha1::digest(absolute.as_os_str().as_bytes());
  let base: String = absolute
    .file_name()
    .map(|n| n.to_string_lossy().into_owned())
    .unwrap_or_default()
    .chars()
    .map(|c| {
      if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
        c
      } else {
        '_'
      }
    })
    .take(48)
    .collect();
  let mut name = format!("{ADMIN_PREFIX}{base}-");
  for byte in &digest[..4] {
    name.push_str(&format!("{byte:02x}"));
  }
  common.join("worktrees").join(name)
}

/// The admin directory a workspace's gitfile names, when `<workspace>/.git`
/// is one.
pub fn gitfile_target(workspace: &Path) -> Option<PathBuf> {
  let dotgit = workspace.join(crate::passthrough::GIT_DIR_NAME);
  if !std::fs::symlink_metadata(&dotgit).ok()?.is_file() {
    return None;
  }
  let text = std::fs::read_to_string(&dotgit).ok()?;
  let target = PathBuf::from(text.trim().strip_prefix("gitdir: ")?);
  Some(if target.is_absolute() {
    target
  } else {
    workspace.join(target)
  })
}

/// The admin directory `workspace`'s gitfile names, only when it looks like
/// one gfs registered: a `gfs-` entry under some `worktrees/`, holding gfs's
/// state. `gfs remove` deletes it recursively, so a gitfile naming anything
/// else is not trusted.
pub fn owned_admin(workspace: &Path) -> Option<PathBuf> {
  gitfile_target(workspace).filter(|admin| {
    let ours = admin
      .file_name()
      .is_some_and(|n| n.to_string_lossy().starts_with(ADMIN_PREFIX));
    let in_worktrees = admin
      .parent()
      .and_then(|p| p.file_name())
      .is_some_and(|n| n == "worktrees");
    ours && in_worktrees && admin.join(crate::passthrough::STATE_SUBDIR).is_dir()
  })
}

/// The common directory of `git_dir` when it is a linked worktree's admin
/// directory, from its `commondir` file.
pub fn common_dir(git_dir: &Path) -> Option<PathBuf> {
  let text = std::fs::read_to_string(git_dir.join("commondir")).ok()?;
  let common = PathBuf::from(text.trim());
  Some(if common.is_absolute() {
    common
  } else {
    git_dir.join(common)
  })
}

/// Register `workspace` as a linked worktree of the repository whose common
/// directory is `common`, with `admin` as its admin directory, and write the
/// gitfile. Idempotent: a remount re-asserts every file, which also repairs an
/// entry someone pruned while the workspace was away.
///
/// Must run before the workspace is mounted over: the gitfile lives in the
/// folder underneath, where discovery finds it with nothing mounted.
pub fn register(common: &Path, admin: &Path, workspace: &Path) -> Result<(), GfsError> {
  let io = |what: &str, e: std::io::Error| {
    GfsError::internal(format!(
      "registering the workspace as a worktree ({what}): {e}"
    ))
  };
  ensure_worktree_config(common)?;
  std::fs::create_dir_all(admin).map_err(|e| io("admin dir", e))?;
  std::fs::create_dir_all(workspace).map_err(|e| io("workspace", e))?;
  let dotgit = workspace.join(crate::passthrough::GIT_DIR_NAME);
  write_if_changed(&admin.join("gitdir"), &format!("{}\n", dotgit.display()))
    .map_err(|e| io("gitdir", e))?;
  // Relative, as Git writes it: `worktrees/<id>` is two levels below.
  write_if_changed(&admin.join("commondir"), "../..\n").map_err(|e| io("commondir", e))?;
  write_if_changed(&admin.join("locked"), &format!("{LOCK_REASON}\n"))
    .map_err(|e| io("locked", e))?;
  write_if_changed(&dotgit, &format!("gitdir: {}\n", admin.display()))
    .map_err(|e| io("gitfile", e))?;
  Ok(())
}

/// Forget the worktree: delete its admin directory, which is all Git keeps of
/// one. The folder itself is the caller's to delete.
pub fn deregister(admin: &Path) -> Result<(), GfsError> {
  match std::fs::remove_dir_all(admin) {
    Ok(()) => Ok(()),
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
    Err(e) => Err(GfsError::internal(format!(
      "deleting the worktree entry {}: {e}",
      admin.display()
    ))),
  }
}

/// `config.worktree` only applies under `extensions.worktreeConfig`. Turned on
/// when the clone does not have it, except where Git documents that doing so
/// changes the main worktree's meaning: a `core.bare` or `core.worktree` in
/// the shared config would then apply to every worktree.
fn ensure_worktree_config(common: &Path) -> Result<(), GfsError> {
  let config = common.join("config");
  let get = |key: &str| {
    git_plain(&[
      "config".as_ref(),
      "--file".as_ref(),
      config.as_os_str(),
      "--get".as_ref(),
      key.as_ref(),
    ])
    .ok()
    .map(|v| v.trim().to_owned())
  };
  if get("extensions.worktreeConfig").as_deref() == Some("true") {
    return Ok(());
  }
  if get("core.bare").as_deref() == Some("true") || get("core.worktree").is_some() {
    return Err(GfsError::new(
      ErrorCode::FailedPrecondition,
      format!(
        "{} sets core.bare or core.worktree in its shared config, so gfs cannot turn on \
         extensions.worktreeConfig for it; move them to config.worktree (see `git help \
         worktree`) and mount again",
        common.display()
      ),
    ));
  }
  git_plain(&[
    "config".as_ref(),
    "--file".as_ref(),
    config.as_os_str(),
    "extensions.worktreeConfig".as_ref(),
    "true".as_ref(),
  ])
  .map(|_| ())
}

/// The worktree, other than the one `admin` is for, that has `refname`
/// checked out: its folder. The main worktree counts, unless the clone is
/// bare. Read from the admin directories' `HEAD` files, which sit on the
/// clone's disk; Git refuses the same overlap for the same reason -- a commit
/// in one would move the branch under the other's index.
pub fn checked_out_elsewhere(common: &Path, admin: &Path, refname: &str) -> Option<PathBuf> {
  let common = &common
    .canonicalize()
    .unwrap_or_else(|_| common.to_path_buf());
  let names = |git_dir: &Path| {
    std::fs::read_to_string(git_dir.join("HEAD"))
      .ok()
      .and_then(|head| head.trim().strip_prefix("ref: ").map(str::to_owned))
      .as_deref()
      == Some(refname)
  };
  if names(common) {
    if let Some(main) = common.parent() {
      if main.join(crate::passthrough::GIT_DIR_NAME) == *common {
        return Some(main.to_path_buf());
      }
    }
  }
  let own = admin.canonicalize().ok();
  for entry in std::fs::read_dir(common.join("worktrees")).ok()?.flatten() {
    let path = entry.path();
    if path.canonicalize().ok() == own || !names(&path) {
      continue;
    }
    let folder = std::fs::read_to_string(path.join("gitdir"))
      .ok()
      .and_then(|g| PathBuf::from(g.trim()).parent().map(Path::to_path_buf))
      .unwrap_or(path);
    return Some(folder);
  }
  None
}

/// A ref's commit as the workspace sees it, loose or packed; `None` when it
/// does not exist or is symbolic. In a linked worktree everything but `HEAD`
/// and the per-worktree namespaces is read from the common directory.
pub fn read_ref(git_dir: &Path, refname: &str) -> Option<String> {
  let per_worktree = refname == "HEAD"
    || refname.starts_with("refs/worktree/")
    || refname.starts_with("refs/bisect/")
    || refname.starts_with("refs/rewritten/");
  let dir = match common_dir(git_dir) {
    Some(common) if !per_worktree => common,
    _ => git_dir.to_path_buf(),
  };
  if let Ok(loose) = std::fs::read_to_string(dir.join(refname)) {
    return (!loose.starts_with("ref: ")).then(|| loose.trim().to_owned());
  }
  let packed = std::fs::read_to_string(dir.join("packed-refs")).ok()?;
  packed.lines().find_map(|line| {
    let (target, name) = line.split_once(' ')?;
    (name == refname).then(|| target.to_owned())
  })
}

/// Create `refname` at `commit` in the clone, through Git so its locking and
/// reflog apply; refuses to move a ref that already exists.
pub fn create_ref(admin: &Path, refname: &str, commit: &str) -> Result<(), GfsError> {
  git_in(admin, &["update-ref", refname, commit, ""]).map(|_| ())
}

/// Delete `refname` from the clone -- the undo of [`create_ref`] when the
/// switch that made it fails.
pub fn delete_ref(admin: &Path, refname: &str) -> Result<(), GfsError> {
  git_in(admin, &["update-ref", "-d", refname]).map(|_| ())
}

/// `branch.<branch>.remote` and `.merge`, in the shared config where Git puts
/// them, unless the branch already has a remote.
pub fn set_upstream(
  admin: &Path,
  branch: &str,
  upstream: &crate::gitdir::Upstream,
) -> Result<(), GfsError> {
  let key = |k: &str| format!("branch.{branch}.{k}");
  if git_in(admin, &["config", "--get", &key("remote")]).is_ok() {
    return Ok(());
  }
  git_in(admin, &["config", &key("remote"), &upstream.remote])?;
  git_in(admin, &["config", &key("merge"), &upstream.merge])?;
  Ok(())
}

fn git_in(admin: &Path, args: &[&str]) -> Result<String, GfsError> {
  let mut full: Vec<&std::ffi::OsStr> = vec!["--git-dir".as_ref(), admin.as_os_str()];
  full.extend(args.iter().map(|a| std::ffi::OsStr::new(*a)));
  git_plain(&full)
}

fn git_plain(args: &[&std::ffi::OsStr]) -> Result<String, GfsError> {
  let out = std::process::Command::new("git")
    .args(args)
    .env_remove("GIT_DIR")
    .env_remove("GIT_WORK_TREE")
    .env_remove("GIT_COMMON_DIR")
    .env_remove("GIT_INDEX_FILE")
    .env("GFS_SHIM_BYPASS", "1")
    .stdin(std::process::Stdio::null())
    .output()
    .map_err(|e| GfsError::internal(format!("running git: {e}")))?;
  if !out.status.success() {
    let rendered: Vec<_> = args.iter().map(|a| a.to_string_lossy()).collect();
    return Err(GfsError::internal(format!(
      "git {} failed: {}",
      rendered.join(" "),
      String::from_utf8_lossy(&out.stderr).trim()
    )));
  }
  Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn write_if_changed(path: &Path, content: &str) -> std::io::Result<()> {
  if std::fs::read_to_string(path).ok().as_deref() == Some(content) {
    return Ok(());
  }
  std::fs::write(path, content)
}
