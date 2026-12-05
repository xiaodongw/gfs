//! An in-process server plus a real FUSE mount.
//!
//! The tests drive the mount through ordinary syscalls -- `std::fs`, `openat`,
//! `readdir` -- rather than by calling the `Filesystem` trait directly. That is
//! the point: everything M2 is accountable for lives between the syscall and the
//! server, and a test that called `lookup` itself would exercise none of the
//! kernel's caching, offset handling, or permission checks.
//!
//! ADR 0003's amendment fixes the UID model: the daemon and the reader are the
//! same UID here, because `user_allow_other` is a privileged host action and
//! requiring it would make `cargo test` need one.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gfs_mount::client::MountBinding;
use gfs_mount::{
  BlobCache, FsConfig, Gfs, GitDirFacts, GitDirHandle, GitPassthrough, MountConfig, SnapshotClient,
  SnapshotSource,
};
use gfs_overlay::{Binding, Overlay, OverlayConfig};
use gfs_proto::v1;
use gfs_service::auth::{AllowList, CapabilityKey, StaticTokens};
use gfs_service::catalog::repositories::NewRepository;
use gfs_service::{Catalog, Server};
use gfs_types::{
  DisplayName, HashAlgorithm, LeasePolicy, MountId, ObjectId, RepositoryId, SubjectId,
};

pub const TOKEN: &str = "token-mount";

/// A running server, with no mount attached.
pub struct Backend {
  pub grpc: String,
  pub http: String,
  pub repo_id: RepositoryId,
  pub repo_path: PathBuf,
  pub server: Arc<Server>,
  shutdown: tokio::sync::watch::Sender<bool>,
  _tmp: tempfile::TempDir,
}

// Written out rather than derived because `Arc<Server>` and the watch sender
// are not `Debug`, and because a harness type's useful debug output is where it
// is listening and what repository it holds -- not its internals. The same
// applies to `Mount` and `Job` below. These became public, and so subject to the
// workspace's `missing_debug_implementations`, when the harness moved out of a
// `tests/` module and into this crate.
impl std::fmt::Debug for Backend {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Backend")
      .field("grpc", &self.grpc)
      .field("http", &self.http)
      .field("repo_id", &self.repo_id)
      .field("repo_path", &self.repo_path)
      .finish_non_exhaustive()
  }
}

impl Backend {
  pub async fn start(fixture: &str) -> Backend {
    let (tmp, repo_path) = crate::scratch_clone(fixture).unwrap();
    let catalog = Arc::new(Catalog::open_in_memory().unwrap());
    let repo_id = RepositoryId::parse("r-mount").unwrap();
    catalog
      .create_repository(&NewRepository {
        repository_id: repo_id.clone(),
        display_name: DisplayName::parse("acme/mounted").unwrap(),
        repo_path: repo_path.clone(),
        algorithm: HashAlgorithm::Sha1,
        upstream_url: None,
        credential_ref: None,
      })
      .unwrap();

    let subject = SubjectId::parse("job-mount").unwrap();
    let authenticator = Arc::new(StaticTokens::new().with_token(TOKEN, subject.clone()));
    let policy = Arc::new(AllowList::new().allow(&subject, &repo_id));
    let server = Arc::new(Server::new(
      Arc::clone(&catalog),
      authenticator,
      policy,
      CapabilityKey::generate().unwrap(),
      LeasePolicy::adr_0006(),
    ));
    server.registry.activate(&repo_id).unwrap();
    server.recover().await.unwrap();

    let (shutdown, shutdown_rx) = tokio::sync::watch::channel(false);

    let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let router = server.http_router();
    let mut http_shutdown = shutdown_rx.clone();
    tokio::spawn(async move {
      axum::serve(http_listener, router)
        .with_graceful_shutdown(async move {
          let _ = http_shutdown.changed().await;
        })
        .await
    });

    let grpc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let grpc_addr = grpc_listener.local_addr().unwrap();
    let api = server.snapshot_api();
    let search_api = server.search_api();
    let mut grpc_shutdown = shutdown_rx.clone();
    tokio::spawn(async move {
      tonic::transport::Server::builder()
        .add_service(gfs_proto::SnapshotServiceServer::new(api))
        .add_service(gfs_proto::SearchServiceServer::new(search_api))
        .serve_with_incoming_shutdown(
          tokio_stream::wrappers::TcpListenerStream::new(grpc_listener),
          async move {
            let _ = grpc_shutdown.changed().await;
          },
        )
        .await
    });

    Backend {
      grpc: format!("http://{grpc_addr}"),
      http: format!("http://{http_addr}"),
      repo_id,
      repo_path,
      server,
      shutdown,
      _tmp: tmp,
    }
  }

  /// Stop answering. Used by the server-loss cases.
  pub fn stop(&self) {
    let _ = self.shutdown.send(true);
  }

  pub async fn grpc_client(
    &self,
  ) -> v1::snapshot_service_client::SnapshotServiceClient<tonic::transport::Channel> {
    v1::snapshot_service_client::SnapshotServiceClient::connect(self.grpc.clone())
      .await
      .unwrap()
  }
}

/// A mounted workspace.
pub struct Mount {
  pub path: PathBuf,
  pub fs: Arc<Gfs>,
  pub overlay: Arc<Overlay>,
  pub commit: ObjectId,
  pub mount_id: MountId,
  pub capability: String,
  session: Option<fuser::BackgroundSession>,
  _cache_dir: tempfile::TempDir,
  _overlay_dir: tempfile::TempDir,
  _mount_dir: tempfile::TempDir,
}

impl std::fmt::Debug for Mount {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Mount")
      .field("path", &self.path)
      .field("commit", &self.commit)
      .field("mount_id", &self.mount_id)
      .field("mounted", &self.session.is_some())
      .finish_non_exhaustive()
  }
}

impl Mount {
  pub async fn new(backend: &Backend, revision: &str) -> Mount {
    Mount::with_config(backend, revision, FsConfig::default()).await
  }

  /// Fail loudly, not silently, when FUSE is unavailable.
  ///
  /// A suite that skipped here would report green while verifying nothing about
  /// the filesystem, which is the one thing M2 is accountable for. ADR 0003
  /// names the prerequisites; this repeats them so a fresh container says what
  /// it needs rather than what it could not do.
  fn require_fuse() {
    assert!(
      Path::new("/dev/fuse").exists(),
      "/dev/fuse is missing: M2's suite mounts a real filesystem. \
       ADR 0003's prerequisites are /dev/fuse and fuse3 (`fusermount3`)."
    );
    assert!(
      std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|d| d.join("fusermount3").is_file()))
        .unwrap_or(false),
      "fusermount3 is not on PATH: install fuse3 (ADR 0003)."
    );
  }

  pub async fn with_config(backend: &Backend, revision: &str, config: FsConfig) -> Mount {
    Mount::with_configs(backend, revision, config, OverlayConfig::default()).await
  }

  pub async fn with_configs(
    backend: &Backend,
    revision: &str,
    mut config: FsConfig,
    overlay_config: OverlayConfig,
  ) -> Mount {
    Mount::require_fuse();
    apply_test_overrides(&mut config);
    let mut grpc = backend.grpc_client().await;
    let mut request = tonic::Request::new(v1::CreateMountRequest {
      repository_id: backend.repo_id.as_str().to_owned(),
      revision_selector: revision.to_owned(),
      requested_ttl_seconds: 0,
    });
    request
      .metadata_mut()
      .insert("authorization", format!("Bearer {TOKEN}").parse().unwrap());
    let grant = grpc.create_mount(request).await.unwrap().into_inner();

    let commit = ObjectId::parse_qualified(&grant.commit_oid).unwrap();
    let tree = ObjectId::parse_qualified(&grant.tree_oid).unwrap();
    let snapshot_time = grant
      .snapshot_time
      .map(|t| gfs_types::Timestamp::new(t.secs, t.nanos))
      .unwrap();
    let mount_id = MountId::parse(&grant.mount_id).unwrap();

    let client = SnapshotClient::connect(
      &backend.grpc,
      &backend.http,
      TOKEN,
      MountBinding {
        repository_id: backend.repo_id.clone(),
        commit: commit.clone(),
        algorithm: HashAlgorithm::Sha1,
        snapshot_time,
      },
      grant.mount_capability.clone(),
    )
    .await
    .unwrap();

    let cache_dir = tempfile::tempdir().unwrap();
    let cache = BlobCache::open(
      cache_dir.path(),
      &backend.repo_id,
      HashAlgorithm::Sha1,
      1 << 30,
    )
    .unwrap();

    let facts = GitDirFacts {
      repository_id: backend.repo_id.clone(),
      commit: commit.clone(),
      tree: tree.clone(),
      ref_name: grant.ref_name.clone(),
      mount_id: mount_id.clone(),
      // No daemon here, so no control socket. The shim subcommands that need one
      // are covered against a real `Job` in `tests/export.rs`.
      control_socket: mount_dir_placeholder(),
      snapshot_time,
      grpc_endpoint: backend.grpc.clone(),
      http_endpoint: backend.http.clone(),
      generation: 1,
      // Fetched the way the daemon fetches it, so the shim's `log -1` is
      // exercised against real metadata rather than a hand-built value.
      commit_meta: client.get_commit().await.ok(),
      // Also as the daemon does: the seeded `packed-refs` is part of the
      // surface the shim and stock Git are tested against.
      refs: client.list_refs().await.ok(),
      work_ref_root: (!grant.work_ref_root.is_empty()).then(|| grant.work_ref_root.clone()),
      local_clone: None,
      objects_dir: None,
      worktree_admin: None,
    };

    let overlay_dir = tempfile::tempdir().unwrap();
    let overlay = Arc::new(
      Overlay::open(
        overlay_dir.path(),
        &Binding {
          repository_id: backend.repo_id.as_str().to_owned(),
          base_commit: commit.to_qualified(),
        },
        snapshot_time,
        overlay_config,
      )
      .unwrap(),
    );

    let mount_dir = tempfile::tempdir().unwrap();
    let path = mount_dir.path().join("workspace");

    // The single-mount layout (ADR 0011): a real `.git` inside the workspace,
    // seeded before mounting over it, retained through a handle, and served
    // back by the same filesystem alongside the projected object store.
    let real_git = path.join(".git");
    std::fs::create_dir_all(real_git.join("gfs")).unwrap();
    gfs_mount::gitdir::seed_git_dir(&gfs_mount::gitdir::SeedSpec {
      git_dir: &real_git,
      facts: &facts,
      index: None,
      preserve_local_head: false,
      workspace: None,
      instance_id: 0,
      track_upstream: true,
    })
    .unwrap();
    let handle = Arc::new(GitDirHandle::open(&real_git).unwrap());
    let odb = gfs_mount::odb::OdbProjection::open(
      gfs_mount::odb::OdbClient::new(&backend.http, TOKEN, backend.repo_id.clone()),
      &cache_dir.path().join("odb"),
      0,
    )
    .await
    .unwrap();
    let git = Arc::new(GitPassthrough::new(handle, Some(Arc::clone(&odb.store))));

    let fs = Gfs::new(
      client,
      cache,
      git,
      Arc::clone(&overlay),
      gfs_mount::root_entry(tree),
      config,
    );

    let session = gfs_mount::spawn_mount(
      gfs_mount::GfsFilesystem::new(Arc::clone(&fs), tokio::runtime::Handle::current()),
      &path,
      &MountConfig::default(),
    )
    .unwrap();

    Mount {
      path,
      fs,
      overlay,
      commit,
      mount_id,
      capability: grant.mount_capability,
      session: Some(session),
      _cache_dir: cache_dir,
      _overlay_dir: overlay_dir,
      _mount_dir: mount_dir,
    }
  }

  pub fn join(&self, relative: &str) -> PathBuf {
    self.path.join(relative)
  }

  /// Unmount explicitly, so a test can assert on what happens afterwards.
  pub fn unmount(&mut self) {
    if let Some(session) = self.session.take() {
      let _ = session.umount_and_join();
    }
  }
}

impl Drop for Mount {
  fn drop(&mut self) {
    // Before the temporary directories go, or the unmount races the removal of
    // its own mount point.
    self.unmount();
  }
}

/// `GFS_TEST_ZERO_MESSAGE_OPEN=on|off|auto` forces the file open mode of every
/// mount the harness creates, so the whole suite can be run once with the
/// default and once on the old `open`/`release` path (or with zero-message
/// open forced on in server mode too).
pub fn apply_test_overrides(config: &mut FsConfig) {
  if let Ok(mode) = std::env::var("GFS_TEST_ZERO_MESSAGE_OPEN") {
    config.zero_message_open = mode
      .parse()
      .expect("GFS_TEST_ZERO_MESSAGE_OPEN is on, off, or auto");
  }
}

/// [`FsConfig::default`] with the harness's overrides applied.
pub fn fs_config() -> FsConfig {
  let mut config = FsConfig::default();
  apply_test_overrides(&mut config);
  config
}

/// Whether the harness forces the old `open`/`release` path.
pub fn zero_message_forced_off() -> bool {
  std::env::var("GFS_TEST_ZERO_MESSAGE_OPEN").is_ok_and(|mode| mode == "off" || mode == "false")
}

fn mount_dir_placeholder() -> PathBuf {
  PathBuf::from("/nonexistent/gfs-harness/control.sock")
}

/// A host of its own, on a socket inside `socket_dir`.
///
/// Never the default socket: a test that attached to the developer's own running
/// host would mount into their session and, worse, tear it down on drop.
pub fn host_config(backend: &Backend, socket_dir: &Path) -> gfs_mount::HostConfig {
  gfs_mount::HostConfig {
    socket: socket_dir.join("host.sock"),
    grpc_endpoint: backend.grpc.clone(),
    http_endpoint: backend.http.clone(),
    token: TOKEN.to_owned(),
    lease_policy: gfs_types::LeasePolicy::adr_0006(),
    fs: fs_config(),
    odb_residency_bytes: 0,
    registry: None,
  }
}

/// The spec a job mounts with, so a test that varies one field does not restate
/// the other thirteen.
pub fn mount_spec(
  backend: &Backend,
  revision: &str,
  workspace: &Path,
  cache_dir: &Path,
  overlay: gfs_overlay::OverlayConfig,
) -> gfs_mount::MountSpec {
  gfs_mount::MountSpec {
    workspace: workspace.to_path_buf(),
    cache_dir: cache_dir.to_path_buf(),
    grpc_endpoint: backend.grpc.clone(),
    http_endpoint: backend.http.clone(),
    token: TOKEN.to_owned(),
    repository_id: backend.repo_id.clone(),
    revision_selector: revision.to_owned(),
    cache_quota_bytes: 1 << 30,
    fs: fs_config(),
    overlay,
    mount: MountConfig::default(),
    lease_policy: gfs_types::LeasePolicy::adr_0006(),
    local_clone: None,
    prewarm: false,
    pin: None,
  }
}

/// A host-backed job: the whole client, in process.
///
/// The host runs in-process rather than as a subprocess because what it is
/// accountable for -- ordering, generations, the control protocol -- is not a
/// property of process boundaries. `scripts/dev-stack.sh` exercises the
/// subprocess path.
///
/// Each `Job` gets its own host on its own socket, so tests stay independent;
/// [`Job::alongside`] is how a test asks for a *second* mount on the same host.
pub struct Job {
  pub host: Arc<gfs_mount::MountHost>,
  pub daemon: Arc<gfs_mount::Mount>,
  pub workspace: PathBuf,
  pub state_dir: PathBuf,
  /// Local mode only: the clone the workspace was mounted from.
  pub clone: Option<PathBuf>,
  _tmp: tempfile::TempDir,
  _cache: tempfile::TempDir,
}

impl std::fmt::Debug for Job {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Job")
      .field("workspace", &self.workspace)
      .field("state_dir", &self.state_dir)
      .finish_non_exhaustive()
  }
}

impl Job {
  /// The host cache directory this job's mount was given.
  pub fn cache_dir(&self) -> &Path {
    self._cache.path()
  }

  pub async fn start(backend: &Backend, revision: &str) -> Job {
    Job::with_overlay(backend, revision, gfs_overlay::OverlayConfig::default()).await
  }

  /// Start a daemon over an *existing* workspace folder, which is what a
  /// supervisor restarting a killed job does. The state travels inside the
  /// folder (ADR 0011), so the folder is all there is to name.
  pub async fn with_workspace(backend: &Backend, revision: &str, workspace: &Path) -> Job {
    Job::build(
      backend,
      revision,
      gfs_overlay::OverlayConfig::default(),
      Some(workspace.to_path_buf()),
    )
    .await
  }

  pub async fn with_overlay(
    backend: &Backend,
    revision: &str,
    overlay: gfs_overlay::OverlayConfig,
  ) -> Job {
    Job::build(backend, revision, overlay, None).await
  }

  async fn build(
    backend: &Backend,
    revision: &str,
    overlay: gfs_overlay::OverlayConfig,
    existing_workspace: Option<PathBuf>,
  ) -> Job {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let workspace = existing_workspace.unwrap_or_else(|| tmp.path().join("ws"));
    let state_dir = gfs_mount::state::state_dir_for_workspace(&workspace);

    let (host, listener) = gfs_mount::MountHost::bind(host_config(backend, tmp.path())).unwrap();
    tokio::spawn(Arc::clone(&host).serve(listener));

    // No polling for the control socket: the host binds it before `mount`
    // returns, which is the property `Mount::bind_control` exists to give.
    let daemon = host
      .mount(mount_spec(
        backend,
        revision,
        &workspace,
        cache.path(),
        overlay,
      ))
      .await
      .unwrap();

    Job {
      host,
      daemon,
      workspace,
      state_dir,
      clone: None,
      _tmp: tmp,
      _cache: cache,
    }
  }

  /// A local-mode job (ADR 0013): a non-bare clone of the fixture in a
  /// temporary directory, mounted through an in-process host with no server
  /// behind it. The endpoints in the host config point at a closed port, which
  /// is the assertion that nothing reaches for one.
  pub async fn local(fixture: &str, revision: &str) -> Job {
    let tmp = tempfile::tempdir().unwrap();
    let clone = tmp.path().join("clone");
    Job::clone_fixture(fixture, &clone);
    Job::local_from(&clone, revision, tmp).await
  }

  /// A non-bare `git clone` of a fixture at `dest`, the shape local mode is for.
  pub fn clone_fixture(fixture: &str, dest: &Path) {
    let status = std::process::Command::new("git")
      .env_clear()
      .env("GIT_CONFIG_GLOBAL", "/dev/null")
      .env("GIT_CONFIG_SYSTEM", "/dev/null")
      .env("PATH", "/usr/bin:/bin")
      .args(["clone", "-q"])
      .arg(crate::fixtures::bare(fixture))
      .arg(dest)
      .status()
      .unwrap();
    assert!(status.success(), "cloning the fixture");
    // Detached, so the clone has no branch checked out: a local-mode
    // workspace is a worktree of the clone, and Git keeps one branch in one
    // worktree -- mounting `main` over a clone on `main` would be detached.
    let status = std::process::Command::new("git")
      .env_clear()
      .env("GIT_CONFIG_GLOBAL", "/dev/null")
      .env("GIT_CONFIG_SYSTEM", "/dev/null")
      .env("PATH", "/usr/bin:/bin")
      .arg("-C")
      .arg(dest)
      .args(["checkout", "-q", "--detach"])
      .status()
      .unwrap();
    assert!(status.success(), "detaching the clone");
  }

  /// Where this job's overlay lives on disk: in the folder, beside the
  /// gitfile, for a local-mode worktree; in the state directory otherwise.
  /// Read with nothing mounted, or through the mount from a test thread.
  pub fn overlay_dir(&self) -> PathBuf {
    match gfs_mount::worktree::gitfile_target(&self.workspace) {
      Some(_) => self
        .workspace
        .join(gfs_mount::passthrough::OVERLAY_HOME)
        .join("overlay"),
      None => self.state_dir.join("overlay"),
    }
  }

  /// A local-mode job in the self-contained `.git` layout a workspace mounted
  /// before the worktree layout keeps (ADR 0011): the folder already has a
  /// `.git` directory, so the daemon seeds that instead of registering a
  /// worktree of the clone.
  pub async fn local_self_contained(fixture: &str, revision: &str) -> Job {
    let tmp = tempfile::tempdir().unwrap();
    let clone = tmp.path().join("clone");
    Job::clone_fixture(fixture, &clone);
    std::fs::create_dir_all(tmp.path().join("ws").join(".git")).unwrap();
    Job::local_from(&clone, revision, tmp).await
  }

  /// A local-mode job over an existing clone. `tmp` holds the workspace and
  /// the host socket and is dropped with the job; the clone is the caller's.
  pub async fn local_from(clone: &Path, revision: &str, tmp: tempfile::TempDir) -> Job {
    Self::local_from_with(clone, revision, tmp, false).await
  }

  /// [`Job::local_from`] with the background prewarm on or off.
  pub async fn local_from_with(
    clone: &Path,
    revision: &str,
    tmp: tempfile::TempDir,
    prewarm: bool,
  ) -> Job {
    Mount::require_fuse();
    let cache = tempfile::tempdir().unwrap();
    let clone = clone.to_path_buf();
    let workspace = tmp.path().join("ws");

    let config = gfs_mount::HostConfig {
      socket: tmp.path().join("host.sock"),
      grpc_endpoint: "http://127.0.0.1:1".to_owned(),
      http_endpoint: "http://127.0.0.1:1".to_owned(),
      token: String::new(),
      lease_policy: gfs_types::LeasePolicy::adr_0006(),
      fs: fs_config(),
      odb_residency_bytes: 0,
      registry: None,
    };
    let (host, listener) = gfs_mount::MountHost::bind(config).unwrap();
    tokio::spawn(Arc::clone(&host).serve(listener));

    let daemon = host
      .mount(gfs_mount::MountSpec {
        workspace: workspace.clone(),
        cache_dir: cache.path().to_path_buf(),
        grpc_endpoint: String::new(),
        http_endpoint: String::new(),
        token: String::new(),
        repository_id: gfs_types::RepositoryId::parse("local-pending").unwrap(),
        revision_selector: revision.to_owned(),
        cache_quota_bytes: 1 << 30,
        // The host daemon's default: an operation log, here in the job's
        // temporary directory.
        fs: FsConfig {
          oplog_dir: Some(tmp.path().join("oplog")),
          ..fs_config()
        },
        overlay: gfs_overlay::OverlayConfig::default(),
        mount: MountConfig::default(),
        lease_policy: gfs_types::LeasePolicy::adr_0006(),
        local_clone: Some(clone.clone()),
        prewarm,
        pin: None,
      })
      .await
      .unwrap();
    // Asked of the daemon: a worktree's state is in the clone, named by a
    // gitfile that only exists once the mount has registered it.
    let state_dir = PathBuf::from(daemon.inspect().state_dir);

    Job {
      host,
      daemon,
      workspace,
      state_dir,
      clone: Some(clone),
      _tmp: tmp,
      _cache: cache,
    }
  }

  /// A second workspace on the *same* host, which is what one `gfs-fuse` process
  /// serving two clones looks like.
  ///
  /// Returns the mount and its paths rather than a `Job`, because the host and
  /// the temporary directories belong to the job this was called on.
  pub async fn alongside(
    &self,
    backend: &Backend,
    revision: &str,
    name: &str,
  ) -> (Arc<gfs_mount::Mount>, PathBuf, PathBuf) {
    let workspace = self._tmp.path().join(name);
    let state_dir = gfs_mount::state::state_dir_for_workspace(&workspace);
    let mount = self
      .host
      .mount(mount_spec(
        backend,
        revision,
        &workspace,
        self._cache.path(),
        gfs_overlay::OverlayConfig::default(),
      ))
      .await
      .unwrap();
    (mount, workspace, state_dir)
  }

  pub fn socket(&self) -> PathBuf {
    gfs_mount::state::workspace_control_socket(&self.workspace)
  }

  /// Tear down every mount this job's host serves, on a scratch runtime.
  ///
  /// Called from `Drop`, which cannot await — a plain thread with its own
  /// small runtime is the one place a synchronous teardown can run without
  /// blocking the workers the daemon answers on.
  fn teardown(&self) {
    let host = Arc::clone(&self.host);
    let _ = std::thread::spawn(move || {
      let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a teardown runtime");
      runtime.block_on(host.shutdown());
      // `unmount_session`'s timeout path abandons a blocking task stuck in
      // `Session::join` when a busy mount had to be lazily detached. A plain
      // runtime drop would wait for that task forever; a bounded shutdown
      // abandons it the way the timeout already decided to.
      runtime.shutdown_timeout(std::time::Duration::from_secs(15));
    })
    .join();
  }
}

impl Drop for Job {
  fn drop(&mut self) {
    // Unmount before the process can exit with live sessions. A FUSE mount
    // leaked to `exit_group` is an exit-time deadlock in waiting: a thread
    // caught mid-request into a mount whose daemon threads have just been
    // killed waits in the kernel for an answer that will never come, and the
    // process wedges as a zombie. Tearing down here, while the runtime that
    // answers requests is still alive, closes that window — and is also what
    // a real job supervisor does. `shutdown` is idempotent, so tests that
    // already unmounted explicitly lose nothing.
    self.teardown();
  }
}

impl Job {
  pub async fn call(&self, request: gfs_mount::control::Request) -> gfs_mount::control::Response {
    let socket = self.socket();
    on_fs(move || gfs_mount::control::call(&socket, &request).unwrap())
      .await
      .into_result()
      .unwrap()
  }
}

/// Run blocking filesystem work off the runtime's worker threads.
///
/// Every syscall against the mount blocks until the daemon answers, and the
/// daemon answers on this runtime. Blocking a worker with the reply still queued
/// is how a test deadlocks instead of failing.
pub async fn on_fs<T, F>(f: F) -> T
where
  F: FnOnce() -> T + Send + 'static,
  T: Send + 'static,
{
  tokio::task::spawn_blocking(f).await.unwrap()
}

/// The entries of a directory, sorted, as raw bytes.
pub fn read_dir_names(path: &Path) -> Vec<Vec<u8>> {
  use std::os::unix::ffi::OsStrExt;
  let mut names: Vec<Vec<u8>> = std::fs::read_dir(path)
    .unwrap()
    .map(|e| e.unwrap().file_name().as_bytes().to_vec())
    .collect();
  names.sort();
  names
}
