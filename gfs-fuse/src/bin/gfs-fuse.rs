//! `gfs-fuse`: the host daemon, serving however many mounts it is asked for.
//!
//! Started on demand by `gfs clone` and `gfs mount`, or in the foreground for
//! debugging. It binds one host socket, answers `CreateMount` on it, and from
//! there each mount runs its own lease, its own generations, and its own control
//! socket beside its workspace — see [`gfs_mount::host`] for why the per-mount
//! socket survived the consolidation.
//!
//! The process owns no mount-specific state of its own. That is deliberate: it is
//! what keeps a failing workspace from being a failing host.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;
use gfs_mount::host::{HostConfig, MountHost};
use gfs_mount::{FsConfig, ZeroMessageOpen};
use gfs_types::LeasePolicy;

#[derive(Parser, Debug)]
#[command(name = "gfs-fuse", version, about = "The GFS mount host daemon")]
struct Args {
  /// Where to listen. One host per socket, enforced by an `flock` beside it.
  #[arg(long, env = "GFS_HOST_SOCKET")]
  socket: Option<PathBuf>,

  #[arg(long, env = "GFS_ENDPOINT", default_value = "http://127.0.0.1:8431")]
  endpoint: String,

  #[arg(
    long,
    env = "GFS_HTTP_ENDPOINT",
    default_value = "http://127.0.0.1:8430"
  )]
  http_endpoint: String,

  #[arg(long, env = "GFS_TOKEN", hide_env_values = true, default_value = "")]
  token: String,

  /// Bytes a job may hydrate from the server before reads fail with EDQUOT.
  /// 0 disables the budget. Mandatory-by-default per ADR 0009: the Git
  /// configuration that keeps a workspace cheap is overridable per invocation,
  /// so this is the only enforcement a mount actually has.
  #[arg(long, env = "GFS_HYDRATION_BUDGET", default_value_t = FsConfig::default().hydration_budget_bytes)]
  hydration_budget: u64,

  /// Bytes each repository's odb projection may hold on local disk before it
  /// evicts and re-fetches instead of growing (ADR 0009's residency budget).
  /// 0 — the default — is unbounded; set it on hosts whose disk is smaller
  /// than the repositories they mount. Eviction degrades to re-fetching, never
  /// to refusal.
  #[arg(long, env = "GFS_ODB_RESIDENCY_BUDGET", default_value_t = 0)]
  odb_residency_budget: u64,

  /// Listing misses inside a two-second window that make the daemon treat a
  /// descent as a tree walk and fetch the subtree in one request. 0 turns
  /// metadata prefetching off, which costs a cold walk one round trip per
  /// directory — 5 328 of them for a first `git status` on vscode.
  #[arg(long, env = "GFS_WALK_PREFETCH_THRESHOLD", default_value_t = FsConfig::default().walk_prefetch_threshold)]
  walk_prefetch_threshold: usize,

  /// Distinct files read from one directory that make the daemon fetch the
  /// rest of that directory's content in the background. 0 turns content
  /// prefetching off; unlike the metadata half, this one moves speculative
  /// bytes, so a metered link is a reason to disable it.
  #[arg(long, env = "GFS_READ_PREFETCH_THRESHOLD", default_value_t = FsConfig::default().read_prefetch_threshold)]
  read_prefetch_threshold: usize,

  /// Answer `open` with `ENOSYS` so the kernel stops sending `open` and
  /// `release` for every file (kernel 5.1+): `auto` (the default) does for a
  /// local-mode mount the kernel offers no passthrough to, `on` always, `off`
  /// never. See `FsConfig::zero_message_open`.
  #[arg(
    long,
    env = "GFS_ZERO_MESSAGE_OPEN",
    default_value = "auto",
    num_args = 0..=1,
    default_missing_value = "on"
  )]
  zero_message_open: ZeroMessageOpen,

  /// With zero-message open, answer `opendir` with `ENOSYS` too: no
  /// `opendir`/`releasedir` per directory. `on` (the default) or `off`.
  #[arg(long, env = "GFS_ZERO_MESSAGE_OPENDIR", value_parser = clap::value_parser!(gfs_mount::fs::ZeroMessageOpendir))]
  zero_message_opendir: Option<gfs_mount::fs::ZeroMessageOpendir>,

  /// Remember every workspace mounted here in this file, so `gfs remount`
  /// can bring them back after a reboot. Unset remembers nothing; `gfs`
  /// passes the default (`$XDG_STATE_HOME/gfs/workspaces.json`) to the
  /// background hosts it starts.
  #[arg(long)]
  registry: Option<PathBuf>,

  /// Where the operation log goes: `slow.jsonl` always, `ops.jsonl` while
  /// `gfs oplog start` has it on. Default `$XDG_STATE_HOME/gfs/oplog`.
  #[arg(long, env = "GFS_OPLOG_DIR")]
  oplog_dir: Option<PathBuf>,

  /// Serve Prometheus metrics at `http://<addr>/metrics`, e.g.
  /// `127.0.0.1:9464`. Off by default: a TCP port is readable by every user on
  /// the machine, which the 0600 sockets are not. The page names workspaces,
  /// never files. `gfs daemon metrics` prints the same page without it.
  #[arg(long, env = "GFS_METRICS_LISTEN")]
  metrics_listen: Option<std::net::SocketAddr>,

  /// Requests at least this slow, in milliseconds, go to `slow.jsonl`.
  #[arg(long, env = "GFS_SLOW_REQUEST_MS", default_value_t = 10)]
  slow_request_ms: u64,
}

/// jemalloc, counted, so `gfs inspect` can tell live heap from allocator
/// overhead.
///
/// Not glibc's: with every mount of a four-mount universe host unmounted and
/// the live heap back to nothing, glibc still held 2.4 GB resident in its
/// per-thread arenas, and capping the arenas did not change that. jemalloc,
/// tuned below, held 0.14 GB; cold walks were also ~1.9x faster.
#[global_allocator]
static ALLOCATOR: gfs_mount::heap::Counting<tikv_jemallocator::Jemalloc> =
  gfs_mount::heap::Counting(tikv_jemallocator::Jemalloc);

/// jemalloc's compiled-in options; `MALLOC_CONF` in the environment still
/// overrides them. A background thread returns freed pages on a timer rather
/// than on the next allocation, which an idle daemon never makes; a zero
/// muzzy decay returns them with `MADV_DONTNEED`, so `RssAnon` falls when
/// memory is freed instead of when the kernel next runs short (`MADV_FREE`):
/// untuned, the same host still held 1.97 GB. One second, not five, of
/// dirty decay: a walk ends inside a burst of inflates (16 prefetch workers
/// on deltified multi-MB files), and right after a cold `grep -r` of
/// universe the daemon held 0.91-0.97 GB at five seconds, 0.80 GB at one, in
/// the same time.
#[allow(unsafe_code)]
#[export_name = "malloc_conf"]
pub static MALLOC_CONF: &[u8; 60] = b"background_thread:true,dirty_decay_ms:1000,muzzy_decay_ms:0\0";

#[tokio::main]
async fn main() -> Result<()> {
  gfs_mount::heap::mark_installed();
  tracing_subscriber::fmt()
    .with_env_filter(
      tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
    )
    // stderr: a spawned host's stdout is /dev/null and its stderr is
    // `host.log`, which otherwise never received a line.
    .with_writer(std::io::stderr)
    .init();

  let args = Args::parse();
  let metrics_listen = args.metrics_listen;
  let config = HostConfig {
    socket: args.socket.unwrap_or_else(gfs_mount::host::default_socket),
    grpc_endpoint: args.endpoint,
    http_endpoint: args.http_endpoint,
    token: args.token,
    lease_policy: LeasePolicy::adr_0006(),
    fs: FsConfig {
      hydration_budget_bytes: args.hydration_budget,
      walk_prefetch_threshold: args.walk_prefetch_threshold,
      read_prefetch_threshold: args.read_prefetch_threshold,
      zero_message_open: args.zero_message_open,
      zero_message_opendir: args.zero_message_opendir.unwrap_or_default(),
      oplog_dir: Some(args.oplog_dir.unwrap_or_else(gfs_mount::oplog::default_dir)),
      slow_request: std::time::Duration::from_millis(args.slow_request_ms),
      ..FsConfig::default()
    },
    odb_residency_bytes: args.odb_residency_budget,
    registry: args.registry,
  };

  let (host, listener) =
    MountHost::bind(config).map_err(|e| anyhow::anyhow!("{}: {}", e.code.as_str(), e.message))?;
  tracing::info!(
    socket = %host.config().socket.display(),
    pid = std::process::id(),
    "the GFS host is listening"
  );

  if let Some(addr) = metrics_listen {
    let listener = tokio::net::TcpListener::bind(addr)
      .await
      .with_context(|| format!("binding the metrics listener on {addr}"))?;
    tracing::info!(%addr, "serving metrics at /metrics");
    let served = Arc::clone(&host);
    let app = axum::Router::new().route(
      "/metrics",
      axum::routing::get(move || {
        let host = Arc::clone(&served);
        async move {
          let page = host.render_metrics().await.unwrap_or_default();
          (
            [(axum::http::header::CONTENT_TYPE, "text/plain; version=0.0.4")],
            page,
          )
        }
      }),
    );
    tokio::spawn(async move {
      if let Err(e) = axum::serve(listener, app).await {
        tracing::error!(error = %e, "the metrics listener stopped");
      }
    });
  }

  // A signal is a *request* to tear down cleanly, not a reason to abandon leases.
  // ADR 0003 measured that a mount point survives its daemon and returns ENOTCONN
  // until something unmounts it, so exiting without this leaves every workspace
  // this host was serving failing every operation.
  let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    .context("installing the SIGTERM handler")?;
  let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
    .context("installing the SIGINT handler")?;

  // `serve` resolving is not by itself good news: it returns `Ok` when a client
  // asked the host to stop and `Err` when it could not serve at all. Reporting a
  // bind failure as a clean shutdown is how a cause ends up recorded nowhere.
  let mut failure = None;
  let served = tokio::spawn(Arc::clone(&host).serve(listener));
  tokio::select! {
    _ = sigterm.recv() => tracing::info!("SIGTERM: tearing down every mount"),
    _ = sigint.recv() => tracing::info!("SIGINT: tearing down every mount"),
    outcome = served => match outcome {
      Ok(Ok(())) => tracing::info!("shutdown requested over the host socket"),
      Ok(Err(e)) => {
        tracing::error!(error = %e.message, "the host socket stopped serving");
        failure = Some(anyhow::anyhow!("{}: {}", e.code.as_str(), e.message));
      }
      Err(e) => {
        tracing::error!(error = %e, "the host task did not finish");
        failure = Some(anyhow::anyhow!("the host task did not finish: {e}"));
      }
    },
  }

  // Teardown happens either way: a host socket that failed still leaves mount
  // points that return ENOTCONN until something unmounts them (ADR 0003).
  host.shutdown().await;
  match failure {
    Some(e) => Err(e),
    None => Ok(()),
  }
}
