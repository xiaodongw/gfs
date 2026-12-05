//! `gfs remove` on a workspace given up with `gfs unmount`, the usual way a
//! workspace ends: `mount.json` is gone, yet the folder, its overlay and its
//! worktree entry in the clone are still there to delete.

use gfs_mount::control::{Request, Response};
use gfs_test::mount::{on_fs, Job};

fn gfs_remove(
  workspace: &std::path::Path,
  state_home: &std::path::Path,
  force: bool,
) -> (bool, String) {
  let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_gfs"));
  command
    .env("XDG_STATE_HOME", state_home)
    .env("GFS_SHIM_BYPASS", "1")
    .arg("remove")
    .arg(workspace);
  if force {
    command.arg("--force");
  }
  let out = command.output().unwrap();
  let text = format!(
    "{}{}",
    String::from_utf8_lossy(&out.stdout),
    String::from_utf8_lossy(&out.stderr)
  );
  (out.status.success(), text)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cleanly_unmounted_workspace_can_be_removed() {
  let job = Job::local("basic", "main").await;
  let ws = job.workspace.clone();
  let admin = gfs_mount::worktree::owned_admin(&ws).expect("a gfs worktree entry");
  assert!(matches!(
    job.call(Request::Unmount).await,
    Response::Unmounted
  ));

  let state_home = tempfile::tempdir().unwrap();
  let state = state_home.path().to_path_buf();
  on_fs(move || {
    assert!(
      gfs_mount::registry::recorded(&ws).unwrap().is_none(),
      "unmount deletes mount.json"
    );

    // Unmounted, its working tree cannot be read: refused as unknown, not
    // as "not a gfs workspace".
    let (ok, out) = gfs_remove(&ws, &state, false);
    assert!(!ok, "{out}");
    assert!(out.contains("uncommitted changes: unknown"), "{out}");
    assert!(ws.exists() && admin.exists());

    let (ok, out) = gfs_remove(&ws, &state, true);
    assert!(ok, "{out}");
    assert!(!ws.exists(), "the folder is deleted");
    assert!(
      !admin.exists(),
      "its worktree entry in the clone is deleted"
    );

    let plain = tempfile::tempdir().unwrap();
    let (ok, out) = gfs_remove(plain.path(), &state, true);
    assert!(!ok && out.contains("not a gfs workspace"), "{out}");
    assert!(plain.path().exists());
  })
  .await;
}
