//! The inode table's name sweep on a mount: names nothing uses go, a held
//! inode keeps its number, and the tree still reads the same afterwards.

use std::os::unix::fs::MetadataExt;

use gfs_test::bigtree::{big_tree, expected_entries};
use gfs_test::mount::{on_fs, Job};

/// Above the sweep's floor of 65 536 unheld names.
const DIRS: usize = 100;
const FILES_PER_DIR: usize = 700;

/// Every file under `root`, counted by listing alone: `read_dir` without a
/// `stat`, so the kernel numbers each file through `readdir` and holds none.
fn count_files(root: &std::path::Path) -> usize {
  let mut files = 0;
  let mut stack = vec![root.to_path_buf()];
  while let Some(dir) = stack.pop() {
    for entry in std::fs::read_dir(&dir).unwrap() {
      let entry = entry.unwrap();
      if entry.file_name() == ".git" {
        continue;
      }
      if entry.file_type().unwrap().is_dir() {
        stack.push(entry.path());
      } else {
        files += 1;
      }
    }
  }
  files
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sweep_drops_unused_names_and_keeps_held_ones() {
  let bare = big_tree(DIRS, FILES_PER_DIR).unwrap();
  let tmp = tempfile::tempdir().unwrap();
  let clone = tmp.path().join("clone");
  let status = std::process::Command::new("git")
    .env("GIT_CONFIG_GLOBAL", "/dev/null")
    .args(["clone", "-q", "--no-checkout"])
    .arg(&bare)
    .arg(&clone)
    .status()
    .unwrap();
  assert!(status.success(), "cloning the big tree");
  let job = Job::local_from(&clone, "main", tmp).await;

  let ws = job.workspace.clone();
  let (held, held_ino) = on_fs(move || {
    let held = std::fs::File::open(ws.join("d0000/f000000.txt")).unwrap();
    let ino = held.metadata().unwrap().ino();
    assert_eq!(count_files(&ws), expected_entries(DIRS, FILES_PER_DIR));
    (held, ino)
  })
  .await;
  let before = job.daemon.inspect().assigned_inodes;
  assert!(
    before > DIRS * FILES_PER_DIR,
    "every listed file was numbered: {before}"
  );

  assert_eq!(
    job.daemon.sweep_names(),
    0,
    "the first sweep only marks names idle"
  );
  let dropped = job.daemon.sweep_names();
  let after = job.daemon.inspect().assigned_inodes;
  assert!(
    dropped > DIRS * FILES_PER_DIR - FILES_PER_DIR,
    "dropped {dropped} of {before}"
  );
  assert_eq!(after, before - dropped);

  let ws = job.workspace.clone();
  on_fs(move || {
    assert_eq!(
      held.metadata().unwrap().ino(),
      held_ino,
      "the open file keeps its number"
    );
    let path = ws.join("d0000/f000000.txt");
    assert_eq!(
      std::fs::metadata(&path).unwrap().ino(),
      held_ino,
      "and so does its path"
    );
    assert_eq!(count_files(&ws), expected_entries(DIRS, FILES_PER_DIR));
    assert_eq!(std::fs::read(ws.join("d0099/f000699.txt")).unwrap(), b"x\n");
  })
  .await;
}
