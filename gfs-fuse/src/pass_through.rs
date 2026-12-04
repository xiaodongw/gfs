//! Handing a shimmed command over to the real tool.
//!
//! A shim execs the first `tool` on PATH that is not itself. Another wrapper
//! on the same PATH that does the same -- Arca's `command_shims/git` timer is
//! one -- picks this shim back, and the two bounce until one gives up
//! ("Recursion detected wrapping 'git'"). So every candidate a shim execs is
//! recorded in `GFS_SHIM_TRIED`, and a shim entered again skips them: the
//! second pass goes straight past the other wrapper to the tool itself.

use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;

/// Canonical paths a gfs shim has already handed this command to.
const TRIED: &str = "GFS_SHIM_TRIED";

/// Exec the real `tool` with `args`. Returns only on failure, with the
/// message to print.
pub fn exec(tool: &str, args: &[String]) -> String {
  let tried: Vec<PathBuf> = std::env::var_os(TRIED)
    .map(|v| std::env::split_paths(&v).collect())
    .unwrap_or_default();
  let Some(real) = next(tool, &tried) else {
    return format!("gfs: no real `{tool}` found on PATH beyond this shim");
  };
  let mut now = tried;
  now.push(real.canonicalize().unwrap_or_else(|_| real.clone()));
  let joined = std::env::join_paths(&now).unwrap_or_else(|_| OsString::new());
  let error = std::process::Command::new(&real)
    .args(args)
    .env(TRIED, joined)
    .exec();
  format!("gfs: cannot exec real {tool}: {error}")
}

/// The first `tool` on PATH that is neither this shim nor already tried;
/// failing that, the first that is not this shim, so a stale `GFS_SHIM_TRIED`
/// inherited by an unrelated command never hides the tool.
///
/// Compared by canonical path rather than by directory, so a symlink installed
/// under another name still cannot exec itself in a loop.
fn next(tool: &str, tried: &[PathBuf]) -> Option<PathBuf> {
  let own = std::env::current_exe()
    .ok()
    .and_then(|p| p.canonicalize().ok());
  let path = std::env::var_os("PATH")?;
  let candidates: Vec<(PathBuf, PathBuf)> = std::env::split_paths(&path)
    .map(|dir| dir.join(tool))
    .filter(|c| c.is_file())
    .map(|c| {
      let resolved = c.canonicalize().unwrap_or_else(|_| c.clone());
      (c, resolved)
    })
    .filter(|(_, resolved)| own.as_deref() != Some(resolved.as_path()))
    .collect();
  let untried = |(_, resolved): &&(PathBuf, PathBuf)| !tried.iter().any(|t| t == resolved);
  candidates
    .iter()
    .find(untried)
    .or(candidates.first())
    .map(|(c, _)| c.clone())
}
