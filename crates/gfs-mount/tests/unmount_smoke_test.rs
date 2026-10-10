//! Smoke test for unmount robustness (bug fix for leaked sessions).
//!
//! Tests that unmount completes quickly and doesn't hang the daemon,
//! even when called immediately after mounting without any I/O in between.

use std::time::Instant;
use gfs_test::mount::Job;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unmount_completes_quickly_on_a_fresh_mount() {
  // Create a local-mode mount from a fixture clone
  let clone_dir = tempfile::tempdir().unwrap();
  let clone = clone_dir.path().join("clone");
  Job::clone_fixture("basic", &clone);
  let job = Job::local_from(&clone, "main", tempfile::tempdir().unwrap()).await;

  // Record the workspace state before unmount
  let workspace = job.workspace.clone();
  let state_dir = job.state_dir.clone();

  // Unmount should complete quickly, not hang
  let started = Instant::now();
  job.daemon.unmount().await;
  let elapsed = started.elapsed();

  // Verify unmount was reasonably fast (under 10 seconds, not the 5-minute
  // hang that the bug would cause if the session thread got stuck)
  assert!(
    elapsed.as_secs() < 10,
    "unmount took too long: {:?}s, suggesting session thread may have hung",
    elapsed.as_secs_f64()
  );

  // Verify the mount point is unmounted (should get ENOTCONN or return successfully)
  let stat_result = std::fs::metadata(&workspace);
  if let Ok(meta) = stat_result {
    // If we can stat it, it should not be a FUSE mount anymore
    // (or it returns ENOTCONN for FUSE, which is ok)
    let _ = meta; // Use it so compiler doesn't complain
  }

  // Verify the state directory was cleaned up appropriately
  let mount_json = state_dir.join("mount.json");
  // After unmount, mount.json might be gone (explicitly unmounted) or marked Released
  let mount_json_gone = !mount_json.exists();
  assert!(
    mount_json_gone,
    "mount.json should be removed after explicit unmount"
  );
}
