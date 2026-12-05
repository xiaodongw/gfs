//! What a workspace holds that exists nowhere else, so `gfs remove` can refuse
//! to delete it.
//!
//! Three kinds of work die with the folder: commits on a local branch (or a
//! detached `HEAD`) that no remote-tracking ref has, a stash, and edits not yet
//! committed. The first two live in the workspace's own `.git`, so they can be
//! checked whether or not it is mounted. The third needs the working tree, and
//! when the workspace is not mounted there is no working tree to ask -- the
//! answer is then "unknown", and the caller treats unknown as unsafe.
//!
//! Stock Git answers every question, the same Git the agent used to make the
//! work, so "unsaved" means exactly what `git status` and `git log` would show.
//!
//! A local-mode workspace that is a linked worktree of its clone
//! (`crate::worktree`) keeps its branches and stash in the clone, where they
//! outlive the folder; only a detached `HEAD` no ref reaches and uncommitted
//! edits are its alone.

use std::ffi::OsStr;
use std::path::Path;

/// A ref holding commits that no remote-tracking ref (or tag) reaches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnpushedRef {
  /// `refs/heads/<branch>`, or `HEAD` when it is detached.
  pub name: String,
  pub commits: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsavedWork {
  pub unpushed: Vec<UnpushedRef>,
  pub stash: bool,
  /// `git status --porcelain` lines. `None` when the workspace is not mounted,
  /// so its working tree could not be read.
  pub changes: Option<Vec<String>>,
}

impl UnsavedWork {
  /// Nothing would be lost by deleting the workspace.
  pub fn is_empty(&self) -> bool {
    self.unpushed.is_empty() && !self.stash && self.changes.as_ref().is_some_and(Vec::is_empty)
  }
}

/// Ask Git what `workspace` holds that exists nowhere else. `mounted` says
/// whether the working tree can be read; the commit check runs either way.
///
/// Commits count as saved when a remote-tracking ref or a tag reaches them:
/// tags so that a workspace pinned to a release tag does not report its whole
/// history, at the price of not noticing a commit whose only name is a tag the
/// agent made. A detached `HEAD` at a commit on no ref -- a mount pinned to a
/// bare SHA -- is reported, because nothing can tell that pin apart from work.
pub fn unsaved_work(workspace: &Path, mounted: bool) -> Result<UnsavedWork, String> {
  let git_dir = crate::state::git_dir_for_workspace(workspace);
  let linked = crate::worktree::common_dir(&git_dir).is_some();
  let refs_git = |args: &[&str]| {
    git(
      [OsStr::new("--git-dir"), git_dir.as_os_str()]
        .into_iter()
        .chain(args.iter().map(OsStr::new)),
    )
  };

  let mut refs: Vec<String> = if linked {
    Vec::new()
  } else {
    refs_git(&["for-each-ref", "--format=%(refname)", "refs/heads/"])?
      .lines()
      .map(str::to_owned)
      .collect()
  };
  // `symbolic-ref -q` fails exactly when HEAD is detached.
  if refs_git(&["symbolic-ref", "-q", "HEAD"]).is_err() {
    refs.insert(0, "HEAD".to_owned());
  }
  let mut unpushed = Vec::new();
  // What counts as saved: anything a remote-tracking ref or a tag reaches,
  // and in a linked worktree any branch too, since branches are the clone's.
  let mut saved = vec!["--not", "--remotes", "--tags"];
  if linked {
    saved.push("--branches");
  }
  for name in refs {
    let mut args = vec!["rev-list", "--count", name.as_str()];
    args.extend(&saved);
    let count = refs_git(&args)?;
    let commits = count
      .trim()
      .parse()
      .map_err(|_| format!("git rev-list --count {name} printed {count:?}"))?;
    if commits > 0 {
      unpushed.push(UnpushedRef { name, commits });
    }
  }

  let stash = !linked
    && !refs_git(&["for-each-ref", "--format=%(refname)", "refs/stash"])?
      .trim()
      .is_empty();

  let changes = if mounted {
    let out = git(
      [
        OsStr::new("-C"),
        workspace.as_os_str(),
        OsStr::new("--no-optional-locks"),
        OsStr::new("status"),
        OsStr::new("--porcelain"),
      ]
      .into_iter(),
    )?;
    Some(out.lines().map(str::to_owned).collect())
  } else {
    None
  };

  Ok(UnsavedWork {
    unpushed,
    stash,
    changes,
  })
}

/// Run Git with the caller's repository overrides cleared, so the answer is
/// about the workspace and nothing else; the shims pass straight through.
fn git<'a>(args: impl Iterator<Item = &'a OsStr>) -> Result<String, String> {
  let args: Vec<&OsStr> = args.collect();
  let rendered = || {
    args
      .iter()
      .map(|a| a.to_string_lossy())
      .collect::<Vec<_>>()
      .join(" ")
  };
  let mut command = std::process::Command::new("git");
  for var in [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
  ] {
    command.env_remove(var);
  }
  let out = command
    .env("GFS_SHIM_BYPASS", "1")
    .args(&args)
    .output()
    .map_err(|e| format!("running git {}: {e}", rendered()))?;
  if !out.status.success() {
    return Err(format!(
      "git {} failed: {}",
      rendered(),
      String::from_utf8_lossy(&out.stderr).trim()
    ));
  }
  Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}
