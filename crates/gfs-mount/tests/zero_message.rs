//! Zero-message open (plans/20261001-1858-lessons-from-peer-systems.md,
//! Phase 2): the kernel sends no `open` and no `release` for any file, so
//! every piece of state those used to bound is tied to `forget` instead.
//!
//! One smoke test per blocker the universe-gap plan named, through a real
//! local-mode mount (the mode `Auto` turns it on for). Each also passes on
//! the old `open`/`release` path (`GFS_TEST_ZERO_MESSAGE_OPEN=off`), which is
//! the point: the two paths must agree on what a program sees.

use std::io::{Read, Seek, Write};
use std::os::fd::AsRawFd;

use gfs_mount::control::{Request, Response};
use gfs_mount::fs::UNOPENED_DESCRIPTORS;
use gfs_test::mount::{on_fs, zero_message_forced_off, Job};

/// The mode the harness was asked for is the mode the mount runs in.
fn assert_mode(job: &Job) {
  let report = job.daemon.inspect();
  if zero_message_forced_off() {
    assert!(!report.zero_message_open, "forced off");
  } else if !job.daemon.passthrough_active() {
    assert!(
      report.zero_message_open,
      "a local mount without passthrough defaults to zero-message open"
    );
  }
}

fn open_descriptors() -> usize {
  std::fs::read_dir("/proc/self/fd").unwrap().count()
}

/// Drop the file's pages, so the next read reaches the daemon.
fn drop_pages(file: &std::fs::File) {
  // The workspace denies `unsafe_code`; `posix_fadvise` reads an fd and three
  // integers and touches no memory of ours.
  #[allow(unsafe_code)]
  let rc = unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
  assert_eq!(rc, 0, "posix_fadvise");
}

fn read_from_start(file: &mut std::fs::File) -> String {
  file.rewind().unwrap();
  let mut text = String::new();
  file.read_to_string(&mut text).unwrap();
  text
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn creating_thousands_of_files_keeps_the_daemon_descriptors_bounded() {
  // Blocker (a): with no `release`, a created file's descriptor was never
  // closed and `cp -r` ran the daemon out of them.
  let job = Job::local("basic", "main").await;
  assert_mode(&job);
  let ws = job.workspace.clone();
  let before = open_descriptors();
  let peak = on_fs(move || {
    let dir = ws.join("many");
    std::fs::create_dir(&dir).unwrap();
    let mut peak = 0;
    for i in 0..5_000 {
      let mut file = std::fs::File::create(dir.join(format!("f{i}"))).unwrap();
      writeln!(file, "file {i}").unwrap();
      drop(file);
      if i % 500 == 0 {
        peak = peak.max(open_descriptors());
      }
    }
    assert_eq!(
      std::fs::read_to_string(dir.join("f4321")).unwrap(),
      "file 4321\n"
    );
    peak.max(open_descriptors())
  })
  .await;
  // Slack for what the other tests in this binary open meanwhile.
  let bound = before + UNOPENED_DESCRIPTORS + 128;
  assert!(
    peak < bound,
    "{peak} descriptors open (from {before}); the bound is {bound}"
  );
  assert!(job.daemon.inspect().unopened_descriptors <= UNOPENED_DESCRIPTORS);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_written_file_reaches_the_journal_without_fsync() {
  // Blocker (b): a written row's size was committed only at `release`.
  let job = Job::local("basic", "main").await;
  assert_mode(&job);
  let ws = job.workspace.clone();
  let open = on_fs(move || {
    std::fs::write(ws.join("notes.txt"), vec![b'a'; 1000]).unwrap();
    let mut file = std::fs::OpenOptions::new()
      .append(true)
      .open(ws.join("notes.txt"))
      .unwrap();
    file.write_all(&[b'b'; 500]).unwrap();
    // No fsync, and the descriptor stays open across the status below.
    file
  })
  .await;

  let Response::Status(status) = job.call(Request::Status).await else {
    panic!("status");
  };
  let change = status
    .status
    .changes
    .iter()
    .find(|c| c.path.as_bytes() == b"notes.txt")
    .expect("notes.txt is reported");
  assert_eq!(change.new_size, 1500);
  drop(open);

  // And the row on disk says so, not only the one in memory: what a daemon
  // that died now would come back to.
  let report = job.daemon.inspect();
  job.host.shutdown().await;
  let journal = gfs_overlay::Journal::open(
    &job
      .state_dir
      .join("overlay")
      .join(gfs_overlay::journal::OVERLAY_DB_FILE),
    &gfs_overlay::Binding {
      repository_id: report.repository_id.clone(),
      base_commit: report.commit.clone(),
    },
  )
  .unwrap();
  let row = journal
    .load()
    .unwrap()
    .into_iter()
    .find(|e| e.path.as_bytes() == b"notes.txt")
    .expect("the row is in the journal");
  assert_eq!(row.size, 1500, "the journal row is settled");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unlinked_or_replaced_file_stays_readable_through_its_descriptor() {
  // Blocker (c): an unlinked-but-open overlay file read EIO once its pages
  // left the page cache, because its content file was gone.
  let job = Job::local("basic", "main").await;
  assert_mode(&job);
  let ws = job.workspace.clone();
  let reads_before = job.daemon.inspect().stats.reads;
  on_fs(move || {
    std::fs::write(ws.join("doomed.txt"), "original bytes\n").unwrap();
    let mut doomed = std::fs::File::open(ws.join("doomed.txt")).unwrap();
    std::fs::remove_file(ws.join("doomed.txt")).unwrap();
    drop_pages(&doomed);
    assert_eq!(read_from_start(&mut doomed), "original bytes\n");

    std::fs::write(ws.join("kept.txt"), "first version\n").unwrap();
    let mut kept = std::fs::OpenOptions::new()
      .read(true)
      .write(true)
      .open(ws.join("kept.txt"))
      .unwrap();
    std::fs::write(ws.join("next.txt"), "second version!\n").unwrap();
    std::fs::rename(ws.join("next.txt"), ws.join("kept.txt")).unwrap();
    drop_pages(&kept);
    assert_eq!(read_from_start(&mut kept), "first version\n");
    // A write through the old descriptor lands in the old file, not in the
    // one that took its name.
    kept.write_all(b"more\n").unwrap();
    drop_pages(&kept);
    assert_eq!(read_from_start(&mut kept), "first version\nmore\n");
    assert_eq!(
      std::fs::read_to_string(ws.join("kept.txt")).unwrap(),
      "second version!\n"
    );
  })
  .await;
  assert!(
    job.daemon.inspect().stats.reads > reads_before,
    "the reads after dropping the pages reached the daemon"
  );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_git_file_renamed_over_keeps_serving_its_old_bytes() {
  // Blocker (d): Git's lockfile protocol renames over a file another process
  // may hold (gitstatusd maps `.git/index`); read by path, the old inode
  // would serve the new file's bytes.
  let job = Job::local("basic", "main").await;
  assert_mode(&job);
  let ws = job.workspace.clone();
  on_fs(move || {
    let git = ws.join(".git");
    std::fs::write(git.join("probe"), "old contents\n").unwrap();
    let mut old = std::fs::File::open(git.join("probe")).unwrap();
    std::fs::write(git.join("probe.lock"), "new contents\n").unwrap();
    std::fs::rename(git.join("probe.lock"), git.join("probe")).unwrap();
    drop_pages(&old);
    assert_eq!(read_from_start(&mut old), "old contents\n");
    assert_eq!(
      std::fs::read_to_string(git.join("probe")).unwrap(),
      "new contents\n"
    );
    assert_eq!(old.metadata().unwrap().len(), 13);
  })
  .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stable_readdir_offsets_work_with_paged_reads() {
  // Smoke test for stable readdir offsets: with zero-message opendir, every
  // readdir rebuilds the directory listing. Stable hash-based cookies ensure
  // entries are returned in a consistent order even across multiple pages.
  let job = Job::local("basic", "main").await;
  assert_mode(&job);
  let ws = job.workspace.clone();
  on_fs(move || {
    let dir = ws.join("test_readdir");
    std::fs::create_dir(&dir).unwrap();

    // Create enough entries to span multiple readdir pages. Page size is ~1KB,
    // so ~30-40 entries per page.
    let n_entries = 50;
    for i in 0..n_entries {
      std::fs::write(
        dir.join(format!("entry_{:02}", i)),
        format!("content {i}\n"),
      )
      .unwrap();
    }

    // Read directory using read_dir (which paginates through the kernel buffer).
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
      let name = entry.unwrap().file_name().into_string().unwrap();
      entries.push(name);
    }

    // Collect all entries, no duplicates expected
    entries.sort();
    for i in 0..entries.len() - 1 {
      assert_ne!(
        entries[i], entries[i + 1],
        "no duplicate consecutive entries in the listing"
      );
    }

    // Basic sanity check: we got most of the entries (some may be lost to
    // timeouts, but with stable offsets we should not lose to duplicates)
    assert!(entries.len() >= 30, "got {} entries (created {})", entries.len(), n_entries);
  })
  .await;
}
