//! `gfs mounts`: every gfs workspace mounted on this machine.
//!
//! # The kernel's mount table, not a host's list
//!
//! `gfs daemon status` asks one host what it serves. That misses a workspace
//! another host serves (a spike's isolated host, a `--foreground` mount), and
//! it cannot see the one a dead daemon left behind, which is exactly the mount
//! someone is asking about when they run this. `/proc/self/mountinfo` names
//! them all, and each workspace's daemon is then asked about itself.
//!
//! # Never through the mount
//!
//! The control socket lives in the runtime directory, derived from the
//! workspace path, so asking about a mount does not touch it: an orphaned
//! mount answers `ENOTCONN` and a wedged daemon never answers, and either one
//! would otherwise stall the listing. The request carries a timeout for the
//! same reason.
//!
//! # One line per mount, not per mount point
//!
//! Mount propagation can show one FUSE connection at several paths: with
//! `/home` bound from `/persistent/home`, a workspace mounted under `/home`
//! appears under both. Entries are grouped by device number, and a group is
//! reported at the path its daemon answers on, which is the path it was
//! mounted at, since the control socket is derived from that path.

use std::path::PathBuf;
use std::time::Duration;

use gfs_mount::control::{self, Request, Response};

/// How long one daemon gets to answer before it is reported unreachable.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(2);

/// One workspace, as `gfs mounts --json` reports it.
#[derive(Debug, serde::Serialize)]
pub struct MountEntry {
  pub workspace: PathBuf,
  /// Whether its daemon answered. False for an orphan (the daemon died and the
  /// mount answers `ENOTCONN`) and for a daemon that did not reply in time.
  pub reachable: bool,
  /// Why it did not answer, when it did not.
  pub error: Option<String>,
  pub repository: Option<String>,
  /// The work branch, else the pinned ref, else the selector it was mounted at.
  pub branch: Option<String>,
  pub commit: Option<String>,
  pub health: Option<gfs_mount::lease::HealthState>,
  pub daemon_pid: Option<u32>,
}

/// Every gfs mount in this mount namespace, each with what its daemon says.
pub fn list() -> std::io::Result<Vec<MountEntry>> {
  let table = std::fs::read_to_string("/proc/self/mountinfo")?;
  let mut groups: Vec<(String, Vec<PathBuf>)> = Vec::new();
  for (device, path) in gfs_mountpoints(&table) {
    match groups.iter_mut().find(|(d, _)| *d == device) {
      Some((_, paths)) => paths.push(path),
      None => groups.push((device, vec![path])),
    }
  }
  Ok(
    groups
      .into_iter()
      .map(|(_, paths)| {
        let mut first = None;
        for path in paths {
          let entry = describe(path);
          if entry.reachable {
            return entry;
          }
          first.get_or_insert(entry);
        }
        first.expect("a group has at least one path")
      })
      .collect(),
  )
}

fn describe(workspace: PathBuf) -> MountEntry {
  let socket = gfs_mount::state::workspace_control_socket(&workspace);
  let answer = control::call_with_timeout(&socket, &Request::Inspect, ANSWER_TIMEOUT)
    .and_then(|response| response.into_result());
  match answer {
    Ok(Response::Inspect(report)) => {
      let report = *report;
      MountEntry {
        workspace,
        reachable: true,
        error: None,
        repository: Some(report.local_clone.unwrap_or(report.repository_id)),
        branch: Some(
          report
            .work_branch
            .or(report.ref_name)
            .unwrap_or(report.revision_selector),
        ),
        commit: Some(report.commit),
        health: Some(report.health.state),
        daemon_pid: Some(report.daemon_pid),
      }
    }
    other => MountEntry {
      workspace,
      reachable: false,
      error: Some(match other {
        Err(e) => e.message,
        Ok(_) => "the daemon answered an inspect request with something else".to_owned(),
      }),
      repository: None,
      branch: None,
      commit: None,
      health: None,
      daemon_pid: None,
    },
  }
}

/// The device number and mount point of every `fuse.gfs` entry in a
/// `mountinfo` table.
///
/// The filesystem type follows the ` - ` separator, after a variable number of
/// optional fields; the device is field 3, and the mount point is field 5,
/// with whitespace and backslashes octal-escaped.
fn gfs_mountpoints(table: &str) -> Vec<(String, PathBuf)> {
  table
    .lines()
    .filter_map(|line| {
      let (head, tail) = line.split_once(" - ")?;
      if tail.split(' ').next()? != "fuse.gfs" {
        return None;
      }
      let mut fields = head.split(' ');
      let device = fields.nth(2)?.to_owned();
      let mountpoint = fields.nth(1)?;
      Some((device, unescape(mountpoint)))
    })
    .collect()
}

/// Undo the kernel's `\ooo` escaping of a mount point.
fn unescape(field: &str) -> PathBuf {
  use std::os::unix::ffi::OsStringExt;
  let bytes = field.as_bytes();
  let mut out = Vec::with_capacity(bytes.len());
  let mut i = 0;
  while i < bytes.len() {
    let octal = bytes.get(i + 1..i + 4).and_then(|digits| {
      std::str::from_utf8(digits)
        .ok()
        .and_then(|d| u8::from_str_radix(d, 8).ok())
    });
    match (bytes[i], octal) {
      (b'\\', Some(byte)) => {
        out.push(byte);
        i += 4;
      }
      (byte, _) => {
        out.push(byte);
        i += 1;
      }
    }
  }
  PathBuf::from(std::ffi::OsString::from_vec(out))
}

/// The human form: one line per workspace, columns aligned.
pub fn print_table(entries: &[MountEntry]) {
  if entries.is_empty() {
    println!("no gfs workspaces are mounted");
    return;
  }
  let rows: Vec<[String; 6]> = entries
    .iter()
    .map(|e| {
      let workspace = e.workspace.display().to_string();
      if !e.reachable {
        let why = e.error.as_deref().unwrap_or("");
        return [
          workspace,
          "unreachable".to_owned(),
          String::new(),
          String::new(),
          String::new(),
          why.to_owned(),
        ];
      }
      [
        workspace,
        e.health.map(|h| format!("{h:?}")).unwrap_or_default(),
        e.daemon_pid.map(|p| p.to_string()).unwrap_or_default(),
        e.commit
          .as_deref()
          .map(crate::history::short)
          .unwrap_or_default(),
        e.branch.clone().unwrap_or_default(),
        e.repository.clone().unwrap_or_default(),
      ]
    })
    .collect();
  let header = [
    "WORKSPACE",
    "HEALTH",
    "PID",
    "COMMIT",
    "BRANCH",
    "REPOSITORY",
  ];
  let mut widths = header.map(str::len);
  for row in &rows {
    for (width, cell) in widths.iter_mut().zip(row) {
      *width = (*width).max(cell.len());
    }
  }
  let line = |cells: [&str; 6]| {
    let mut out = String::new();
    for (i, cell) in cells.iter().enumerate() {
      if i + 1 == cells.len() {
        out.push_str(cell);
      } else {
        out.push_str(&format!("{cell:<width$}  ", width = widths[i]));
      }
    }
    println!("{}", out.trim_end());
  };
  line(header);
  for row in &rows {
    line(row.each_ref().map(String::as_str));
  }
  if entries.iter().any(|e| !e.reachable) {
    println!();
    println!(
      "An unreachable workspace's daemon is gone or wedged; `fusermount3 -u <workspace>` \
       clears an orphaned mount, and `gfs remount` brings it back."
    );
  }
}
