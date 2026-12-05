//! The seeded untracked cache under `status.showUntrackedFiles=all`.
//!
//! Its own test binary because the setting has to be in the global config,
//! the one the seed and Git both read, and the environment is per process.
//! With this setting Git invalidates only the parent of a path the fsmonitor
//! hook names, so a leaf of a pruned cache above a new file would stay
//! trusted and hide it; the seed records every directory instead.

use gfs_test::mount::{on_fs, Job};

/// The global config every Git here reads, the daemon's included.
fn global_config() -> std::path::PathBuf {
  std::env::temp_dir().join(format!(
    "gfs-show-untracked-all-{}.gitconfig",
    std::process::id()
  ))
}

/// Point the daemon's Git at [`global_config`] and its fsmonitor hook at the
/// binary Cargo built. Once per process; see `fsmonitor.rs` for why `PATH`.
fn setup() {
  static ONCE: std::sync::Once = std::sync::Once::new();
  ONCE.call_once(|| {
    std::fs::write(global_config(), "[status]\n\tshowUntrackedFiles = all\n").unwrap();
    std::env::set_var("GIT_CONFIG_GLOBAL", global_config());
    std::env::set_var("GIT_CONFIG_SYSTEM", "/dev/null");
    std::env::set_var("XDG_CONFIG_HOME", "/nonexistent/gfs-test");
    let hook_dir = std::path::Path::new(env!("CARGO_BIN_EXE_gfs-fsmonitor"))
      .parent()
      .unwrap()
      .to_path_buf();
    let old_path = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![hook_dir];
    paths.extend(std::env::split_paths(&old_path));
    std::env::set_var("PATH", std::env::join_paths(paths).unwrap());
  });
}

/// `git status --porcelain`, the directories its untracked walk opened from
/// disk, and Git's answer with neither cache. The uncached answer takes no lock, so it
/// cannot write the caches out of the index.
fn traced_status(ws: &std::path::Path) -> (String, u64, String) {
  let git = |trace: Option<&std::path::Path>, args: &[&str]| {
    let mut command = std::process::Command::new("git");
    command
      .env_clear()
      .env("GIT_CONFIG_GLOBAL", global_config())
      .env("GIT_CONFIG_SYSTEM", "/dev/null")
      .env("PATH", "/usr/bin:/bin")
      .current_dir(ws)
      .args(args);
    if let Some(trace) = trace {
      command.env("GIT_TRACE2_PERF", trace);
    }
    let out = command.output().unwrap();
    assert!(
      out.status.success(),
      "{}",
      String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
  };
  let trace = gfs_mount::state::git_dir_for_workspace(&ws).join("status-trace2");
  let _ = std::fs::remove_file(&trace);
  let status = git(Some(&trace), &["status", "--porcelain"]);
  let text = std::fs::read_to_string(&trace).unwrap();
  let opened = text
    .rsplit("opendir:")
    .next()
    .and_then(|rest| {
      rest
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
    })
    .expect("trace2 reports opendir");
  let plain = git(
    None,
    &[
      "--no-optional-locks",
      "-c",
      "core.fsmonitor=false",
      "-c",
      "core.untrackedCache=false",
      "status",
      "--porcelain",
    ],
  );
  (status, opened, plain)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_file_deep_below_a_leaf_is_seen_with_show_untracked_files_all() {
  setup();
  let job = Job::local("wide", "main").await;
  let ws = job.workspace.clone();
  on_fs(move || {
    let (status, opened, _) = traced_status(&ws);
    assert_eq!(status, "");
    assert_eq!(opened, 0, "the seeded untracked cache was not trusted");
    // Three levels below `deep/`, which is a leaf under the default setting.
    std::fs::write(ws.join("deep/a/b/c/new.txt"), b"new\n").unwrap();
    let (status, _, plain) = traced_status(&ws);
    assert_eq!(status, plain);
    assert_eq!(status, "?? deep/a/b/c/new.txt\n");
  })
  .await;
  let _ = std::fs::remove_file(global_config());
}
