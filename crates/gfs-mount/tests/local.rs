//! Local mode (ADR 0013): a workspace over a clone on this machine, no server.
//!
//! Smoke tests for the major entry points, against a real FUSE mount and a
//! real `git clone` of a fixture. The host these run through is pointed at a
//! closed port, so anything that reached for a server would fail loudly.

use gfs_mount::search::SearchRequest;
use gfs_search::SearchOutcome;
use gfs_test::mount::{on_fs, Job};
use gfs_test::{diff_trees, materialize_raw, snapshot_tree};

fn git_in(dir: &std::path::Path, args: &[&str]) -> (bool, String) {
  let out = std::process::Command::new("git")
    .env_clear()
    .env("GIT_CONFIG_GLOBAL", "/dev/null")
    .env("GIT_CONFIG_SYSTEM", "/dev/null")
    .env("PATH", "/usr/bin:/bin")
    .env("GIT_AUTHOR_NAME", "agent")
    .env("GIT_AUTHOR_EMAIL", "agent@example.com")
    .env("GIT_COMMITTER_NAME", "agent")
    .env("GIT_COMMITTER_EMAIL", "agent@example.com")
    .current_dir(dir)
    .args(args)
    .output()
    .unwrap();
  (
    out.status.success(),
    format!(
      "{}{}",
      String::from_utf8_lossy(&out.stdout),
      String::from_utf8_lossy(&out.stderr)
    ),
  )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_local_mount_presents_the_clone_commit_without_a_server() {
  // The clone outlives the job, so the post-unmount check can read it.
  let clone_dir = tempfile::tempdir().unwrap();
  let clone = clone_dir.path().join("clone");
  Job::clone_fixture("basic", &clone);
  let job = Job::local_from(&clone, "main", tempfile::tempdir().unwrap()).await;
  let ws = job.workspace.clone();

  // The tree is the clone's HEAD, byte for byte, by the real-Git oracle.
  let oracle = tempfile::tempdir().unwrap();
  materialize_raw(&clone, "HEAD", oracle.path()).unwrap();
  let expected = snapshot_tree(oracle.path()).unwrap();
  let actual = on_fs({
    let ws = ws.clone();
    move || snapshot_tree(&ws).unwrap()
  })
  .await;
  let differences = diff_trees(&expected, &actual);
  assert!(differences.is_empty(), "{differences:?}");

  // The report says where the bytes come from, and the lease is not a thing.
  let report = job.daemon.inspect();
  assert_eq!(
    report.local_clone.as_deref(),
    Some(clone.to_str().unwrap()),
    "{report:?}"
  );
  assert_eq!(report.health.state, gfs_mount::HealthState::Healthy);
  assert!(report.repository_id.starts_with("local-"), "{report:?}");

  // The workspace is a linked worktree of the clone: `.git` is a gitfile into
  // the clone's `worktrees/`, and the clone lists the entry, locked.
  let (gitfile, worktrees) = on_fs({
    let ws = ws.clone();
    let clone = clone.clone();
    move || {
      (
        std::fs::read_to_string(ws.join(".git")).unwrap(),
        git_in(&clone, &["worktree", "list", "--porcelain"]).1,
      )
    }
  })
  .await;
  let worktrees_dir = clone.canonicalize().unwrap().join(".git/worktrees/gfs-");
  assert!(
    gitfile.starts_with(&format!("gitdir: {}", worktrees_dir.display())),
    "{gitfile}"
  );
  assert!(
    worktrees.contains(&format!("worktree {}\n", ws.display())),
    "{worktrees}"
  );
  assert!(worktrees.contains("locked gfs workspace"), "{worktrees}");

  // Stock Git over the workspace: clean, with history, with the clone's own
  // remotes and branches (so a push goes where the clone's would), and the
  // pinned commit anchored in the clone.
  let head = git_in(&clone, &["rev-parse", "HEAD"]).1.trim().to_owned();
  let clone_origin = git_in(&clone, &["remote", "get-url", "origin"]).1;
  let (status, log, remotes, refs, anchors) = on_fs({
    let ws = ws.clone();
    let clone = clone.clone();
    move || {
      (
        git_in(&ws, &["status", "--porcelain", "--branch"]),
        git_in(&ws, &["log", "-1", "--format=%H"]),
        git_in(&ws, &["remote", "get-url", "origin"]).1 + &git_in(&ws, &["remote"]).1,
        git_in(&ws, &["rev-parse", "origin/main", "main"]),
        git_in(&clone, &["for-each-ref", "refs/gfs/mounts/"]),
      )
    }
  })
  .await;
  assert!(status.0, "{}", status.1);
  assert_eq!(
    status.1, "## main...origin/main\n",
    "clean, tracking what the clone's main tracks"
  );
  assert_eq!(log.1.trim(), head, "{}", log.1);
  assert_eq!(
    remotes,
    format!("{clone_origin}origin\n"),
    "the clone's remotes, and no `local`: the branches already are the clone's"
  );
  assert!(refs.0, "{}", refs.1);
  assert_eq!(refs.1, format!("{head}\n{head}\n"));
  assert!(
    anchors.1.contains(&head) && anchors.1.contains(&report.mount_id),
    "the pin is anchored in the clone: {}",
    anchors.1
  );

  // Search scans the pack: a line from the fixture, found with no index.
  let search = job
    .daemon
    .search(&SearchRequest {
      pattern: "println".to_owned(),
      literal: true,
      case_insensitive: false,
      scope: Vec::new(),
      include_globs: Vec::new(),
      exclude_globs: Vec::new(),
      context_before: 0,
      context_after: 0,
      max_results: 0,
      max_line_bytes: 0,
      search_ignored: false,
    })
    .await
    .unwrap();
  let SearchOutcome::Completed(result) = search.outcome else {
    panic!("the search did not complete: {:?}", search.outcome);
  };
  let paths: Vec<Vec<u8>> = result.matches.iter().map(|m| m.path.clone()).collect();
  assert_eq!(paths, vec![b"src/main.rs".to_vec()], "{result:?}");
  assert_eq!(
    result.completion.execution_status,
    gfs_search::ExecutionStatus::Complete
  );

  // Edit and commit with stock Git on a new branch: the commit lands on a
  // branch of the clone, with no push.
  let (edit, switch, add, commit, landed) = on_fs({
    let ws = ws.clone();
    let clone = clone.clone();
    move || {
      std::fs::write(
        ws.join("src/main.rs"),
        b"fn main() { println!(\"local\"); }\n",
      )
      .unwrap();
      std::fs::write(ws.join("NOTES.md"), b"from a local-mode workspace\n").unwrap();
      let edit = git_in(&ws, &["status", "--porcelain"]);
      let switch = git_in(&ws, &["switch", "-q", "-c", "from-workspace"]);
      let add = git_in(&ws, &["add", "-A"]);
      let commit = git_in(&ws, &["commit", "-q", "-m", "local edit"]);
      let landed = git_in(&clone, &["show", "from-workspace:NOTES.md"]);
      (edit, switch, add, commit, landed)
    }
  })
  .await;
  assert!(
    edit.1.contains(" M src/main.rs") && edit.1.contains("?? NOTES.md"),
    "{}",
    edit.1
  );
  assert!(switch.0, "{}", switch.1);
  assert!(add.0, "{}", add.1);
  assert!(commit.0, "{}", commit.1);
  assert_eq!(
    landed.1.trim(),
    "from a local-mode workspace",
    "{}",
    landed.1
  );

  // Unmounting releases the anchor; the branch and the worktree entry stay.
  drop(job);
  let anchors = git_in(&clone, &["for-each-ref", "refs/gfs/"]).1;
  assert!(anchors.trim().is_empty(), "anchors linger: {anchors}");
}

/// Every tree shape the fixtures hold -- symlinks of every kind, a gitlink,
/// non-UTF-8 names, a 5000-entry directory, 40 levels of nesting, empty and
/// large blobs -- served from the commit's tree snapshot, which the mount
/// builds from the index and caches beside it, matches real Git.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_local_mount_serves_every_tree_shape_from_its_tree_snapshot() {
  for fixture in ["modes", "bytes", "bigdir", "deep", "content"] {
    let clone_dir = tempfile::tempdir().unwrap();
    let clone = clone_dir.path().join("clone");
    Job::clone_fixture(fixture, &clone);
    let job = Job::local_from(&clone, "HEAD", tempfile::tempdir().unwrap()).await;

    let head = git_in(&clone, &["rev-parse", "HEAD"]).1.trim().to_owned();
    let snapshots: Vec<_> = walkdir(job.cache_dir())
      .into_iter()
      .filter(|p| p.extension().is_some_and(|x| x == "snap"))
      .collect();
    assert_eq!(
      snapshots
        .iter()
        .map(|p| p.file_stem().unwrap().to_str().unwrap().to_owned())
        .collect::<Vec<_>>(),
      vec![head],
      "{fixture}: one snapshot, of the pinned commit"
    );

    let oracle = tempfile::tempdir().unwrap();
    materialize_raw(&clone, "HEAD", oracle.path()).unwrap();
    let expected = snapshot_tree(oracle.path()).unwrap();
    let actual = on_fs({
      let ws = job.workspace.clone();
      move || snapshot_tree(&ws).unwrap()
    })
    .await;
    let differences = diff_trees(&expected, &actual);
    assert!(differences.is_empty(), "{fixture}: {differences:?}");
  }
}

/// A workspace with local commits keeps its own index on a remount, so the
/// mount does not fetch the pinned commit's -- and must still list from the
/// commit's tree snapshot rather than fall back to libgit2's listings.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_remount_over_local_commits_still_lists_from_the_tree_snapshot() {
  let clone_dir = tempfile::tempdir().unwrap();
  let clone = clone_dir.path().join("clone");
  Job::clone_fixture("basic", &clone);
  let tmp = tempfile::tempdir().unwrap();
  let cache = tempfile::tempdir().unwrap();
  let workspace = tmp.path().join("ws");

  let mount = |sockets: std::path::PathBuf| {
    let (workspace, cache, clone) = (workspace.clone(), cache.path().to_owned(), clone.clone());
    async move {
      let (host, listener) = gfs_mount::MountHost::bind(gfs_mount::HostConfig {
        socket: sockets.join("host.sock"),
        grpc_endpoint: "http://127.0.0.1:1".to_owned(),
        http_endpoint: "http://127.0.0.1:1".to_owned(),
        token: String::new(),
        lease_policy: gfs_types::LeasePolicy::adr_0006(),
        fs: gfs_test::mount::fs_config(),
        odb_residency_bytes: 0,
        registry: None,
      })
      .unwrap();
      tokio::spawn(std::sync::Arc::clone(&host).serve(listener));
      let daemon = host
        .mount(gfs_mount::MountSpec {
          workspace,
          cache_dir: cache,
          grpc_endpoint: String::new(),
          http_endpoint: String::new(),
          token: String::new(),
          repository_id: gfs_types::RepositoryId::parse("local-pending").unwrap(),
          revision_selector: "main".to_owned(),
          cache_quota_bytes: 1 << 30,
          fs: gfs_test::mount::fs_config(),
          overlay: gfs_overlay::OverlayConfig::default(),
          mount: gfs_mount::MountConfig::default(),
          lease_policy: gfs_types::LeasePolicy::adr_0006(),
          local_clone: Some(clone),
          prewarm: false,
          pin: None,
        })
        .await
        .unwrap();
      (host, daemon)
    }
  };

  let first_sockets = tempfile::tempdir().unwrap();
  let (host, _daemon) = mount(first_sockets.path().to_owned()).await;
  let ws = workspace.clone();
  on_fs(move || {
    std::fs::write(ws.join("local.txt"), b"unpushed\n").unwrap();
    let (ok, out) = git_in(&ws, &["add", "local.txt"]);
    assert!(ok, "{out}");
    let (ok, out) = git_in(&ws, &["commit", "-q", "-m", "left behind"]);
    assert!(ok, "{out}");
  })
  .await;
  host.shutdown().await;

  let second_sockets = tempfile::tempdir().unwrap();
  let (host, daemon) = mount(second_sockets.path().to_owned()).await;
  let ws = workspace.clone();
  let (head, status) = on_fs(move || {
    snapshot_tree(&ws).unwrap();
    let head = git_in(&ws, &["log", "-1", "--format=%s"]).1;
    let (ok, status) = git_in(&ws, &["status", "--porcelain"]);
    assert!(ok, "{status}");
    (head, status)
  })
  .await;
  assert_eq!(head.trim(), "left behind", "the local commit was adopted");
  assert_eq!(status.trim(), "", "the kept index matches the local HEAD");
  let report = daemon.inspect();
  assert_eq!(
    (report.stats.directory_pages, report.listing_dirs),
    (0, 0),
    "a walk of the remount lists from the snapshot: {:?}",
    report.stats
  );
  host.shutdown().await;
  // Mounting at the base re-resolved the pin; no anchor of either outlives it.
  let anchors = git_in(&clone, &["for-each-ref", "refs/gfs/mounts/"]).1;
  assert!(anchors.trim().is_empty(), "anchors linger: {anchors}");
}

fn walkdir(root: &std::path::Path) -> Vec<std::path::PathBuf> {
  let mut out = Vec::new();
  let mut stack = vec![root.to_path_buf()];
  while let Some(dir) = stack.pop() {
    for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
      let path = entry.path();
      if path.is_dir() {
        stack.push(path);
      } else {
        out.push(path);
      }
    }
  }
  out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_local_mount_reads_history_and_blame_from_the_clone() {
  let job = Job::local("basic", "main").await;
  let ws = job.workspace.clone();

  // Stock `git log` and `git blame` answer from the borrowed object store, and
  // the daemon's own history surface answers from the same libgit2 handle.
  let (log, blame) = on_fs(move || {
    (
      git_in(&ws, &["log", "--oneline"]),
      git_in(&ws, &["blame", "--porcelain", "src/main.rs"]),
    )
  })
  .await;
  assert!(log.0 && log.1.lines().count() == 2, "{}", log.1);
  assert!(blame.0 && blame.1.contains("second"), "{}", blame.1);

  let report = job.daemon.inspect();
  assert_eq!(
    report.cache.fetches, 0,
    "nothing is copied into the blob cache in local mode: {:?}",
    report.cache
  );
  assert_eq!(
    report.budget.limit_bytes, 0,
    "no hydration budget in local mode"
  );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writes_are_visible_by_size_before_close_and_to_git_after() {
  // The write path has two shapes -- every write through the daemon, or the
  // kernel writing a backing file directly when passthrough is on -- and the
  // contract is the same for both: `stat` on an open, half-written file tells
  // the truth, the bytes read back, and Git sees the modification.
  let clone_dir = tempfile::tempdir().unwrap();
  let clone = clone_dir.path().join("clone");
  Job::clone_fixture("basic", &clone);
  let job = Job::local_from(&clone, "main", tempfile::tempdir().unwrap()).await;
  let ws = job.workspace.clone();

  let (base_len, mid_size, after_size, appended, chunked, status) = on_fs({
    let ws = ws.clone();
    move || {
      use std::io::{Read, Write};
      let readme = ws.join("README.md");
      let base_len = std::fs::metadata(&readme).unwrap().len();
      // Append to a base file: copy-up, then bytes the row does not know yet.
      let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&readme)
        .unwrap();
      file.write_all(b"more\n").unwrap();
      let mid_size = std::fs::metadata(&readme).unwrap().len();
      drop(file);
      let after_size = std::fs::metadata(&readme).unwrap().len();
      let mut appended = String::new();
      std::fs::File::open(&readme)
        .unwrap()
        .read_to_string(&mut appended)
        .unwrap();
      // A new file written in small pieces, read back whole.
      let fresh = ws.join("chunks.bin");
      let mut file = std::fs::File::create(&fresh).unwrap();
      let chunk = vec![7u8; 4096];
      for _ in 0..64 {
        file.write_all(&chunk).unwrap();
      }
      drop(file);
      let chunked = std::fs::read(&fresh).unwrap();
      let status = git_in(&ws, &["status", "--porcelain"]).1;
      (base_len, mid_size, after_size, appended, chunked, status)
    }
  })
  .await;

  assert_eq!(
    mid_size,
    base_len + 5,
    "size is live while the file is open"
  );
  assert_eq!(after_size, base_len + 5);
  assert!(appended.ends_with("more\n"), "{appended:?}");
  assert_eq!(chunked.len(), 64 * 4096);
  assert!(chunked.iter().all(|b| *b == 7));
  assert!(status.contains(" M README.md"), "{status}");
  assert!(status.contains("?? chunks.bin"), "{status}");

  let stats = job.daemon.inspect().stats;
  if job.daemon.passthrough_active() {
    assert!(stats.passthrough_opens > 0, "{stats:?}");
  }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_prewarmed_local_mount_inflates_the_tree_in_the_background() {
  let clone_dir = tempfile::tempdir().unwrap();
  let clone = clone_dir.path().join("clone");
  Job::clone_fixture("basic", &clone);
  let job = Job::local_from_with(&clone, "main", tempfile::tempdir().unwrap(), true).await;

  let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
  let report = loop {
    let report = job
      .daemon
      .inspect()
      .prewarm
      .expect("a prewarm was asked for");
    if report.done || std::time::Instant::now() > deadline {
      break report;
    }
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
  };
  assert!(report.done, "{report:?}");
  assert!(report.blobs > 0 && report.bytes > 0, "{report:?}");

  // The mount still reads correctly after the walk.
  let readme = job.workspace.join("README.md");
  let content = on_fs(move || std::fs::read(&readme).unwrap()).await;
  assert_eq!(content, b"# basic\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_checkout_back_to_the_pinned_commit_leaves_no_copies_behind() {
  // A stock `git checkout` writes every differing file through the mount.
  // Going back to the pinned commit writes the base's own bytes again, and
  // once each file's last writer closes the copy gives way to a reference to
  // the base blob: no quota held, same stat, same bytes.
  let clone_dir = tempfile::tempdir().unwrap();
  let clone = clone_dir.path().join("clone");
  Job::clone_fixture("basic", &clone);
  let job = Job::local_from(&clone, "main", tempfile::tempdir().unwrap()).await;
  let ws = job.workspace.clone();

  let settle = |job: &Job| {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
      let report = job.daemon.inspect();
      if report.overlay.local_bytes == 0 || std::time::Instant::now() > deadline {
        return report;
      }
      std::thread::sleep(std::time::Duration::from_millis(20));
    }
  };

  // The same bytes over a base file.
  let before = on_fs({
    let ws = ws.clone();
    move || {
      use std::os::unix::fs::MetadataExt;
      std::fs::write(ws.join("README.md"), b"# basic\n").unwrap();
      let m = std::fs::metadata(ws.join("README.md")).unwrap();
      (m.ino(), m.len(), m.mtime(), m.mtime_nsec())
    }
  })
  .await;
  let report = tokio::task::block_in_place(|| settle(&job));
  assert_eq!(report.overlay.local_bytes, 0, "{:?}", report.overlay);
  assert!(report.stats.base_references >= 1, "{:?}", report.stats);
  let (after, bytes) = on_fs({
    let ws = ws.clone();
    move || {
      use std::os::unix::fs::MetadataExt;
      let m = std::fs::metadata(ws.join("README.md")).unwrap();
      (
        (m.ino(), m.len(), m.mtime(), m.mtime_nsec()),
        std::fs::read(ws.join("README.md")).unwrap(),
      )
    }
  })
  .await;
  assert_eq!(after, before, "the reference keeps the stat Git recorded");
  assert_eq!(bytes, b"# basic\n");

  // A write after that copies up again, from the blob.
  let appended = on_fs({
    let ws = ws.clone();
    move || {
      use std::io::Write;
      let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(ws.join("README.md"))
        .unwrap();
      f.write_all(b"more\n").unwrap();
      drop(f);
      std::fs::read(ws.join("README.md")).unwrap()
    }
  })
  .await;
  assert_eq!(appended, b"# basic\nmore\n");
  assert!(job.daemon.inspect().overlay.local_bytes > 0);

  // A checkout away and back.
  let plain = |ws: &std::path::Path| {
    git_in(
      ws,
      &[
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.untrackedCache=false",
        "status",
        "--porcelain",
      ],
    )
    .1
  };
  let status = on_fs({
    let ws = ws.clone();
    move || {
      assert!(git_in(&ws, &["checkout", "-q", "--", "README.md"]).0);
      let (ok, out) = git_in(&ws, &["checkout", "-q", "v1.0"]);
      assert!(ok, "{out}");
      assert_eq!(
        std::fs::read(ws.join("src/main.rs")).unwrap(),
        b"fn main() { println!(\"hi\"); }\n"
      );
      let (ok, out) = git_in(&ws, &["checkout", "-q", "main"]);
      assert!(ok, "{out}");
      git_in(&ws, &["status", "--porcelain"]).1
    }
  })
  .await;
  assert_eq!(status, "", "back on the pinned commit, nothing to report");
  let report = tokio::task::block_in_place(|| settle(&job));
  assert_eq!(report.overlay.local_bytes, 0, "{:?}", report.overlay);
  let (status, oracle, main_rs) = on_fs({
    let ws = ws.clone();
    move || {
      (
        git_in(&ws, &["status", "--porcelain"]).1,
        plain(&ws),
        std::fs::read(ws.join("src/main.rs")).unwrap(),
      )
    }
  })
  .await;
  assert_eq!(status, oracle);
  assert_eq!(main_rs, b"fn main() { println!(\"bye\"); }\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gfs_switch_moves_a_local_view_between_branches_without_a_checkout() {
  // `gfs switch` does what `git switch` does to `.git` -- HEAD, the branch,
  // its upstream, the index -- and re-pins the view instead of writing the
  // difference through the mount, so the overlay stays empty.
  use gfs_mount::control::{Request, Response};
  let clone_dir = tempfile::tempdir().unwrap();
  let clone = clone_dir.path().join("clone");
  Job::clone_fixture("basic", &clone);
  assert!(git_in(&clone, &["branch", "old", "v1.0"]).0);
  let job = Job::local_from(&clone, "main", tempfile::tempdir().unwrap()).await;
  let ws = job.workspace.clone();

  // The refusal's message, or `None` when the request was not refused.
  let refusal = |request: Request| {
    let socket = job.socket();
    async move {
      let response = on_fs(move || gfs_mount::control::call(&socket, &request).unwrap()).await;
      match response {
        Response::Error { message, .. } => Some(message),
        _ => None,
      }
    }
  };
  let refused = |request: Request| {
    let refusal = refusal(request);
    async move { refusal.await.is_some() }
  };
  let switch = |target: &str, create: bool, detach: bool| Request::Switch {
    selector: target.to_owned(),
    branch: None,
    create,
    start_point: None,
    detach,
  };
  let oracle = |ws: &std::path::Path| {
    git_in(
      ws,
      &[
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.untrackedCache=false",
        "status",
        "--porcelain",
      ],
    )
    .1
  };
  let look = |ws: std::path::PathBuf| {
    on_fs(move || {
      (
        std::fs::read_to_string(gfs_mount::state::git_dir_for_workspace(&ws).join("HEAD")).unwrap(),
        std::fs::read(ws.join("src/main.rs")).unwrap(),
        git_in(&ws, &["status", "--porcelain"]).1,
        oracle(&ws),
        git_in(&ws, &["branch", "-vv"]).1,
      )
    })
  };
  on_fs({
    let ws = ws.clone();
    move || assert!(git_in(&ws, &["config", "user.name", "someone"]).0)
  })
  .await;

  // The clone's branch, never pushed: shared with no upstream, as in any
  // worktree of the clone.
  let Response::Refresh(report) = job.call(switch("old", false, false)).await else {
    panic!("switch refused");
  };
  assert!(!report.unchanged);
  let (head, main_rs, status, plain, branches) = look(ws.clone()).await;
  assert_eq!(head, "ref: refs/heads/old\n");
  assert_eq!(main_rs, b"fn main() { println!(\"hi\"); }\n");
  assert_eq!(status, "");
  assert_eq!(status, plain);
  let old_line = |branches: &str| {
    branches
      .lines()
      .find(|l| l.get(2..).is_some_and(|l| l.starts_with("old ")))
      .map(str::to_owned)
      .unwrap_or_default()
  };
  assert!(!old_line(&branches).contains('['), "{branches}");
  assert_eq!(job.daemon.inspect().overlay.entries, 0);

  // A branch from a remote-tracking ref: it tracks `origin/main`, as
  // `git switch -c` would, and is created in the clone.
  let Response::Refresh(_) = job
    .call(Request::Switch {
      selector: "topic".to_owned(),
      branch: None,
      create: true,
      start_point: Some("origin/main".to_owned()),
      detach: false,
    })
    .await
  else {
    panic!("switch -c from origin/main refused");
  };
  let (head, _, status, plain, branches) = look(ws.clone()).await;
  assert_eq!(head, "ref: refs/heads/topic\n");
  assert_eq!(status, plain);
  let topic_tracks = |branches: &str| {
    branches
      .lines()
      .any(|l| l.get(2..).is_some_and(|l| l.starts_with("topic ")) && l.contains("[origin/main]"))
  };
  assert!(topic_tracks(&branches), "{branches}");
  assert!(
    git_in(&clone, &["rev-parse", "--verify", "-q", "topic"]).0,
    "the new branch is the clone's"
  );

  // A new branch where HEAD is: only HEAD moves.
  let Response::Refresh(report) = job.call(switch("new", true, false)).await else {
    panic!("switch -c refused");
  };
  assert!(report.unchanged);
  let (head, _, status, plain, _) = look(ws.clone()).await;
  assert_eq!(head, "ref: refs/heads/new\n");
  assert_eq!(status, plain);
  assert!(
    refused(switch("new", true, false)).await,
    "an existing branch"
  );

  // Back to the workspace's own main; everything Git and the user wrote in
  // `.git/config` survived the re-pins.
  let Response::Refresh(_) = job.call(switch("main", false, false)).await else {
    panic!("switch back refused");
  };
  let (head, main_rs, status, plain, branches) = look(ws.clone()).await;
  assert_eq!(head, "ref: refs/heads/main\n");
  assert_eq!(main_rs, b"fn main() { println!(\"bye\"); }\n");
  assert_eq!(status, plain);
  assert!(branches.contains("[origin/main]"), "{branches}");
  assert!(!old_line(&branches).contains('['), "{branches}");
  assert!(topic_tracks(&branches), "{branches}");
  assert!(branches.contains(" new "), "{branches}");
  let name = on_fs({
    let ws = ws.clone();
    move || git_in(&ws, &["config", "user.name"]).1
  })
  .await;
  assert_eq!(name.trim(), "someone");

  // Not a branch: refused, with the way to get there.
  assert!(
    refused(switch("v1.0", false, false)).await,
    "a tag is not a branch"
  );
  // A branch another worktree has checked out -- here the clone -- is
  // refused with Git's own message, never shared.
  assert!(git_in(&clone, &["switch", "-q", "new"]).0);
  let message = refusal(switch("new", false, false)).await.unwrap_or_default();
  assert!(message.contains("is already used by worktree"), "{message}");
  assert!(git_in(&clone, &["checkout", "-q", "--detach"]).0);

  // A stock checkout gets the hint hook; a small one stays quiet (the hint
  // starts at a thousand files written).
  let (hook, stock) = on_fs({
    let ws = ws.clone();
    move || {
      (
        git_in(&ws, &["config", "hook.gfs-switch-hint.event"]).1
          + &git_in(&ws, &["config", "checkout.workers"]).1,
        git_in(&ws, &["switch", "old"]),
      )
    }
  })
  .await;
  assert_eq!(hook, "post-checkout\n8\n");
  assert!(stock.0, "{}", stock.1);
  assert!(!stock.1.contains("gfs switch"), "{}", stock.1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_switch_changes_behind_the_kernel_is_visible_when_it_returns() {
  // The kernel caches names, attributes and absences for an hour, in the
  // merged view and in `.git` alike, so everything `gfs switch` changes from
  // behind it must be invalidated before the switch returns: no sleep below.
  // Each of these is first looked up, so the kernel holds what goes stale.
  use gfs_mount::control::{Request, Response};
  let clone_dir = tempfile::tempdir().unwrap();
  let clone = clone_dir.path().join("clone");
  Job::clone_fixture("basic", &clone);
  assert!(git_in(&clone, &["branch", "old", "v1.0"]).0);
  let rev = |name: &str| git_in(&clone, &["rev-parse", name]).1.trim().to_owned();
  let (main, v1) = (rev("main"), rev("v1.0^{commit}"));
  let job = Job::local_from(&clone, "main", tempfile::tempdir().unwrap()).await;
  let ws = job.workspace.clone();
  let switch = |target: &str, create: bool| Request::Switch {
    selector: target.to_owned(),
    branch: None,
    create,
    start_point: None,
    detach: false,
  };
  let look = |ws: std::path::PathBuf| {
    on_fs(move || {
      let git = |args: &[&str]| git_in(&ws, args).1.trim().to_owned();
      (
        std::fs::read(ws.join("docs/guide.md")).ok(),
        ws.join("src/new.rs").exists(),
        git(&["rev-parse", "HEAD"]),
        git(&["symbolic-ref", "HEAD"]),
        git(&["rev-parse", "--verify", "-q", "refs/heads/old"]),
        git(&["rev-parse", "--verify", "-q", "refs/heads/fresh"]),
        git(&["status", "--porcelain"]),
      )
    })
  };

  // `docs` is absent at the root on main, as is the ref `-c` adds; `old` is
  // the clone's branch, which a worktree of it shares.
  let (guide, new_rs, head, branch, old, fresh, status) = look(ws.clone()).await;
  assert_eq!(guide, None);
  assert!(new_rs);
  assert_eq!(
    (head.as_str(), branch.as_str()),
    (main.as_str(), "refs/heads/main")
  );
  assert_eq!((old.as_str(), fresh.as_str()), (v1.as_str(), ""));
  assert_eq!(status, "");

  // A re-pin: the merged view moves (a name appears at the root, one goes),
  // and the re-seed writes `HEAD`, the new branch's ref and the index.
  let Response::Refresh(report) = job.call(switch("old", false)).await else {
    panic!("switch refused");
  };
  assert!(!report.unchanged);
  let (guide, new_rs, head, branch, old, _, status) = look(ws.clone()).await;
  assert_eq!(
    guide.as_deref(),
    Some(&b"guide\n"[..]),
    "a name the new pin adds"
  );
  assert!(!new_rs, "a name the new pin removes");
  assert_eq!(head, v1);
  assert_eq!(branch, "refs/heads/old");
  assert_eq!(old, v1, "the clone's branch, unmoved");
  assert_eq!(status, "");

  // The HEAD-only path: a new branch where HEAD is, no re-pin.
  let Response::Refresh(report) = job.call(switch("fresh", true)).await else {
    panic!("switch -c refused");
  };
  assert!(report.unchanged);
  let (_, _, head, branch, _, fresh, status) = look(ws.clone()).await;
  assert_eq!(head, v1);
  assert_eq!(branch, "refs/heads/fresh");
  assert_eq!(fresh, v1, "a ref Git had found absent");
  assert_eq!(status, "");
}

/// `gfs oplog start` logs every request with its file, process and user; the
/// control request that started it is logged too, under the caller's pid.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_operation_log_records_each_request_with_its_name_process_and_user() {
  use gfs_mount::control::{OpLogAction, Request, Response};

  let job = Job::local("basic", "main").await;
  let Response::OpLog(status) = job
    .call(Request::OpLog {
      action: OpLogAction::Start,
      seconds: Some(60),
      pid: None,
      max_bytes: None,
    })
    .await
  else {
    panic!("expected an oplog status");
  };
  assert!(status.all_until.is_some(), "logging everything after start");

  let workspace = job.workspace.clone();
  on_fs(move || {
    assert!(workspace.join("README.md").exists());
    assert!(!workspace.join("no-such-name").exists());
  })
  .await;

  // The writer flushes once its queue drains.
  let log = status.dir.join(gfs_mount::oplog::ALL_FILE);
  let mut records: Vec<serde_json::Value> = Vec::new();
  for _ in 0..50 {
    records = std::fs::read_to_string(&log)
      .unwrap_or_default()
      .lines()
      .map(|line| serde_json::from_str(line).unwrap())
      .collect();
    if records.iter().any(|r| r["path"] == "no-such-name") {
      break;
    }
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
  }
  let pid = std::process::id();
  #[allow(unsafe_code)]
  let uid = unsafe { libc::getuid() };
  let lookup = |name: &str| {
    records
      .iter()
      .find(|r| r["op"] == "lookup" && r["path"] == name)
      .unwrap_or_else(|| panic!("a lookup of {name} in {records:#?}"))
  };
  let found = lookup("README.md");
  assert_eq!(found["pid"], pid);
  assert_eq!(found["uid"], uid);
  assert!(found["us"].as_u64().is_some());
  assert!(found.get("negative").is_none());
  assert_eq!(lookup("no-such-name")["negative"], true);
  let control = records
    .iter()
    .find(|r| r["op"] == "control:op_log")
    .expect("the start request itself");
  assert_eq!(control["pid"], pid);
}

/// `gfs remove`'s guard: a workspace reports exactly the work that would die
/// with it. Its branches are the clone's, so a commit on one is saved the
/// moment it is made; uncommitted edits and a detached commit no ref reaches
/// are not. Unmounted, its working tree cannot be read, so it never reports
/// clean.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_workspace_reports_the_work_that_exists_only_in_it() {
  use gfs_mount::unsaved::{unsaved_work, UnpushedRef};

  let job = Job::local("basic", "main").await;
  let ws = job.workspace.clone();
  let clone = job.clone.clone().unwrap();
  on_fs(move || {
    let clean = unsaved_work(&ws, true).unwrap();
    assert!(clean.is_empty(), "{clean:?}");

    std::fs::write(ws.join("NOTES.md"), b"unsaved\n").unwrap();
    let edited = unsaved_work(&ws, true).unwrap();
    assert_eq!(edited.changes, Some(vec!["?? NOTES.md".to_owned()]));
    assert!(edited.unpushed.is_empty(), "{edited:?}");

    let git = |args: &[&str]| {
      let (ok, out) = git_in(&ws, args);
      assert!(ok, "git {args:?}: {out}");
    };
    git(&["switch", "-q", "-c", "feature"]);
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "on a branch"]);
    let committed = unsaved_work(&ws, true).unwrap();
    assert!(committed.is_empty(), "{committed:?}");
    assert!(
      git_in(&clone, &["rev-parse", "--verify", "-q", "feature"]).0,
      "the commit is on the clone's branch"
    );

    git(&["switch", "-q", "--detach"]);
    std::fs::write(ws.join("NOTES.md"), b"detached\n").unwrap();
    git(&["commit", "-q", "-am", "on no branch"]);
    let detached = unsaved_work(&ws, true).unwrap();
    assert_eq!(
      detached.unpushed,
      vec![UnpushedRef {
        name: "HEAD".to_owned(),
        commits: 1
      }]
    );

    let unmounted = unsaved_work(&ws, false).unwrap();
    assert_eq!(unmounted.changes, None);
    assert!(!unmounted.is_empty());
  })
  .await;
}

/// A branch the clone has checked out is mounted detached at its tip, as
/// `git worktree add --detach` would: Git keeps one branch in one worktree.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_branch_checked_out_in_the_clone_is_mounted_detached() {
  let clone_dir = tempfile::tempdir().unwrap();
  let clone = clone_dir.path().join("clone");
  Job::clone_fixture("basic", &clone);
  assert!(git_in(&clone, &["switch", "-q", "main"]).0);
  let job = Job::local_from(&clone, "main", tempfile::tempdir().unwrap()).await;
  let ws = job.workspace.clone();
  let (branch, head) = on_fs(move || {
    (
      git_in(&ws, &["symbolic-ref", "-q", "HEAD"]),
      git_in(&ws, &["rev-parse", "HEAD"]).1,
    )
  })
  .await;
  assert!(!branch.0, "HEAD names a branch: {}", branch.1);
  assert_eq!(head, git_in(&clone, &["rev-parse", "main"]).1);
}

/// A workspace mounted before the worktree layout keeps its self-contained
/// `.git` (ADR 0011): own refs and loose objects, the clone borrowed through
/// `alternates`, and the clone reached as the `local` remote.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_workspace_with_a_self_contained_git_keeps_that_layout() {
  let job = Job::local_self_contained("basic", "main").await;
  let ws = job.workspace.clone();
  let clone = job.clone.clone().unwrap();
  on_fs(move || {
    assert!(ws.join(".git").is_dir());
    let alternates = std::fs::read_to_string(ws.join(".git/objects/info/alternates")).unwrap();
    assert_eq!(
      std::path::Path::new(alternates.trim()),
      clone.canonicalize().unwrap().join(".git/objects")
    );
    std::fs::write(ws.join("NOTES.md"), b"old layout\n").unwrap();
    for args in [
      &["add", "-A"][..],
      &["commit", "-q", "-m", "old layout"],
      &["push", "-q", "local", "HEAD:refs/heads/from-old"],
    ] {
      let (ok, out) = git_in(&ws, args);
      assert!(ok, "git {args:?}: {out}");
    }
    assert_eq!(
      git_in(&clone, &["show", "from-old:NOTES.md"]).1,
      "old layout\n"
    );
  })
  .await;
}
