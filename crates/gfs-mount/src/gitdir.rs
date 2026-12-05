//! The real `.git`: what the daemon seeds it with, and what it reads back.
//!
//! ADR 0009 replaced ADR 0005's synthesized read-only surface with a real git
//! directory on local disk; ADR 0011 moved that directory *inside* the
//! workspace (`<workspace>/.git`), shadowed by the mount and served back
//! through [`crate::passthrough`]. What remains here is the seeding: `HEAD`,
//! the pinned branch ref, the shipped index, the configuration Git needs to
//! be fast over a projection, and `gfs.json`, the machine-readable facts the
//! shim and the fsmonitor hook read.

use gfs_types::path::b64url_encode;
use gfs_types::{CommitMeta, MountId, ObjectId, RepositoryId, Timestamp};

/// What the seeded git dir describes.
#[derive(Clone, Debug)]
pub struct GitDirFacts {
  pub repository_id: RepositoryId,
  pub commit: ObjectId,
  pub tree: ObjectId,
  /// The full ref name the selector resolved to, when it named one.
  pub ref_name: Option<String>,
  pub mount_id: MountId,
  pub snapshot_time: Timestamp,
  pub grpc_endpoint: String,
  pub http_endpoint: String,
  /// The mount generation `gfs refresh` produced this surface for.
  pub generation: u64,
  /// The daemon's control socket.
  ///
  /// The shim's `status`, `diff`, and `ls-files` need the overlay journal, which
  /// only the daemon has. A local `SOCK_STREAM` at mode 0600 is not a credential
  /// and does not make the shim one -- it carries no token, and a process that
  /// can open it can already read the workspace.
  pub control_socket: std::path::PathBuf,
  /// The pinned commit's metadata, fetched once at mount time.
  ///
  /// Embedded rather than fetched on demand so that the `git` shim's bounded
  /// `log -1` needs no network and no credential: DESIGN.md section 8.6 says
  /// `GetCommit` supplies "the one commit of metadata" the shim needs, and one
  /// commit's worth is small enough to carry in the surface itself. A shim that
  /// had to call the server would need the mount capability, which would put a
  /// credential in a `PATH`-installed convenience wrapper.
  pub commit_meta: Option<CommitMeta>,
  /// Every ref the repository shows this credential, fetched once at pin time.
  ///
  /// Written as `packed-refs`: tags verbatim, branches as
  /// `refs/remotes/origin/*` (in local mode, the clone's remote-tracking refs
  /// verbatim and its branches as `local/*`). `None` means the call did not answer — an older
  /// server, or a transient failure on a repin — and the seed then leaves
  /// whatever is on disk alone rather than deleting a good ref view because one
  /// request failed.
  pub refs: Option<Vec<gfs_types::RefTarget>>,
  /// The caller's push namespace (`refs/gfs/work/<subject>`, no trailing
  /// slash), from `CreateMount`. What the seeded `origin` push refspec maps
  /// local branches into; `None` on servers that predate the field, which
  /// seeds no remote and leaves `gfs push` as the only push path.
  pub work_ref_root: Option<String>,
  /// Local mode (ADR 0013): the clone this workspace was mounted from, and
  /// the object directory `objects/info/alternates` borrows outright. `None`
  /// seeds the relative pointer at the projection instead.
  pub local_clone: Option<std::path::PathBuf>,
  pub objects_dir: Option<std::path::PathBuf>,
  /// Local mode as a linked worktree of the clone (`crate::worktree`): the
  /// admin directory's on-disk path. The seed then writes only what is the
  /// worktree's own -- `HEAD`, the index, `config.worktree` -- and leaves
  /// refs, objects and the shared config to the clone. `None` is the
  /// self-contained `.git` of ADR 0011, which a workspace mounted before the
  /// worktree layout keeps.
  pub worktree_admin: Option<std::path::PathBuf>,
}

/// A commit's identity lines, with the byte-exact fields base64url-encoded.
///
/// Git does not constrain author names, emails, or commit messages to UTF-8, and
/// JSON strings must be. Encoding them keeps the bytes exact; the `_text` fields
/// alongside are a lossy convenience for a human reading the file and are never
/// what the shim prints.
fn signature_json(signature: &gfs_types::Signature) -> serde_json::Value {
  serde_json::json!({
    "name_b64url": b64url_encode(&signature.name),
    "name_text": String::from_utf8_lossy(&signature.name),
    "email_b64url": b64url_encode(&signature.email),
    "email_text": String::from_utf8_lossy(&signature.email),
    "time": { "secs": signature.time.secs, "nanos": signature.time.nanos },
    "tz_offset_minutes": signature.tz_offset_minutes,
  })
}

fn commit_json(meta: &CommitMeta) -> serde_json::Value {
  serde_json::json!({
    "parents": meta.parents.iter().map(ObjectId::to_qualified).collect::<Vec<_>>(),
    "author": signature_json(&meta.author),
    "committer": signature_json(&meta.committer),
    "message_b64url": b64url_encode(&meta.message),
    "message_text": String::from_utf8_lossy(&meta.message),
  })
}

/// `gfs.json`: the machine-readable description DESIGN.md section 8.6 asks for.
fn gfs_json(facts: &GitDirFacts) -> Vec<u8> {
  let value = serde_json::json!({
    "api_version": gfs_types::API_VERSION,
    "state_format_version": gfs_types::STATE_FORMAT_VERSION,
    "repository_id": facts.repository_id.as_str(),
    "commit": facts.commit.to_qualified(),
    "tree": facts.tree.to_qualified(),
    "ref": facts.ref_name,
    "mount_id": facts.mount_id.as_str(),
    "generation": facts.generation,
    "snapshot_time": { "secs": facts.snapshot_time.secs, "nanos": facts.snapshot_time.nanos },
    "grpc_endpoint": facts.grpc_endpoint,
    "http_endpoint": facts.http_endpoint,
    // Historical shape, kept for readers: the seeded metadata is read-only in
    // spirit (the daemon rewrites it on a repin), the workspace is not.
    "read_only": true,
    "workspace_writable": true,
    "control_socket": facts.control_socket.display().to_string(),
    "surface": "real",
    "adr": "docs/adr/0011-single-mount-workspace.md",
    "commit_meta": facts.commit_meta.as_ref().map(commit_json),
    "local_clone": facts.local_clone.as_ref().map(|p| p.display().to_string()),
  });
  let mut bytes = serde_json::to_vec_pretty(&value).unwrap_or_else(|_| b"{}".to_vec());
  bytes.push(b'\n');
  bytes
}

// ---------------------------------------------------------------------------
// Seeding the real `.git` (ADR 0009, layout per ADR 0011)
// ---------------------------------------------------------------------------

/// Everything the seeded git dir is built from.
///
/// The workspace's `.git` is a real directory at the workspace root. The
/// object database is never fully here: `objects/info/alternates` borrows the
/// projection presented at `.git/gfs/objects`, and everything Git writes
/// (index refreshes, local commits, refs) lands on local disk where lockfiles
/// and renames behave exactly as Git expects.
#[derive(Debug)]
pub struct SeedSpec<'a> {
  /// The real git dir, `<workspace>/.git` — through the retained handle when
  /// the workspace is already mounted over.
  pub git_dir: &'a std::path::Path,
  pub facts: &'a GitDirFacts,
  /// The gateway-built index for the pinned commit. `None` reuses whatever
  /// index is already seeded, which is how a repin that failed to fetch keeps a
  /// working workspace instead of none.
  pub index: Option<&'a [u8]>,
  /// Leave `HEAD` and the branch ref exactly as they are on disk.
  ///
  /// This is the adoption path: a leftover workspace whose `HEAD` has moved
  /// past the seeded commit holds local commits, and when the pin being seeded
  /// *is* the commit they were made on, rewriting the refs is the only thing
  /// that would strand them. The caller passes `index: None` alongside, for the
  /// same reason — the on-disk index describes the local `HEAD`, not the pin.
  pub preserve_local_head: bool,
  /// The worktree, when the index should carry the caches Git builds on a
  /// workspace's first `git status` (see [`workspace_caches`]). `None` seeds
  /// the index as it came.
  pub workspace: Option<&'a std::path::Path>,
  /// The instance ID for this overlay. Used in the fsmonitor token to distinguish
  /// this process instance from previous ones.
  pub instance_id: u64,
  /// Give the pinned branch an upstream in `.git/config` when it has none --
  /// `origin/<branch>` when the gateway has that branch, what `git clone` and
  /// `git switch <remote branch>` do; in local mode, the clone's branch's own
  /// upstream, what a worktree would see. Off for a branch created with
  /// `gfs switch -c`, which Git would leave without one.
  pub track_upstream: bool,
}

/// What [`gfs_git::index::with_workspace_caches`] needs about this workspace,
/// owned.
#[derive(Debug)]
pub struct SeededCaches {
  ident: String,
  dir_flags: u32,
  info_exclude: Option<[u8; 20]>,
  excludes_file: Option<[u8; 20]>,
  token: String,
}

impl SeededCaches {
  fn borrow(&self) -> gfs_git::index::WorkspaceCaches<'_> {
    gfs_git::index::WorkspaceCaches {
      ident: &self.ident,
      dir_flags: self.dir_flags,
      info_exclude: self.info_exclude,
      excludes_file: self.excludes_file,
      fsmonitor_token: &self.token,
    }
  }
}

/// The facts Git keys its untracked cache and fsmonitor state on, read the
/// way Git reads them: the worktree's realpath and the kernel name for the
/// ident, `status.showUntrackedFiles` for the flags, the blob IDs of
/// `info/exclude` and `core.excludesFile` (default `$XDG_CONFIG_HOME/git/ignore`),
/// and the daemon's token for this instance (`gfs:<generation>:<instance>:0`,
/// the prefix `Mount::fsmonitor_changes` accepts).
///
/// `None` when Git's configuration cannot be read, and then nothing is
/// seeded: a guess here is only ever a slower first status, but there is no
/// reason to write a cache already known to be discarded.
fn workspace_caches(
  git_dir: &std::path::Path,
  workspace: &std::path::Path,
  generation: u64,
  instance_id: u64,
) -> Option<SeededCaches> {
  let worktree = workspace.canonicalize().ok()?;
  // `uname(2)`'s sysname, which Linux also publishes here; the ident is
  // compared as a string, so the two must agree exactly.
  let sysname = std::fs::read_to_string("/proc/sys/kernel/ostype").ok()?;
  let sysname = sysname.trim_end();

  let config = std::process::Command::new("git")
    .arg("--git-dir")
    .arg(git_dir)
    .args([
      "config",
      "--type=path",
      "--get-regexp",
      "^(status\\.showuntrackedfiles|core\\.excludesfile)$",
    ])
    .env_remove("GIT_DIR")
    .env_remove("GIT_CONFIG")
    .env_remove("GIT_CONFIG_PARAMETERS")
    .stdin(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .output()
    .ok()?;
  // Exit 1 is "no such key", which is an answer: every default applies.
  if !config.status.success() && config.status.code() != Some(1) {
    return None;
  }
  let (mut show_untracked, mut excludes_file) = (None, None);
  for line in String::from_utf8_lossy(&config.stdout).lines() {
    match line.split_once(' ') {
      Some(("status.showuntrackedfiles", value)) => show_untracked = Some(value.to_owned()),
      Some(("core.excludesfile", value)) => excludes_file = Some(value.into()),
      _ => {}
    }
  }
  let excludes_file: std::path::PathBuf = match excludes_file {
    Some(path) => path,
    None => {
      let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(xdg) => std::path::PathBuf::from(xdg),
        None => std::path::PathBuf::from(std::env::var_os("HOME")?).join(".config"),
      };
      base.join("git/ignore")
    }
  };
  // Git's own rule (dir.c `add_patterns`): a missing file has a null ID, an
  // empty one the empty blob's, and anything else is hashed *with a newline
  // appended* -- Git terminates the buffer before it hashes it. A mismatch
  // here invalidates the whole cache, so it has to be exact.
  let blob = |path: &std::path::Path| {
    std::fs::read(path).ok().map(|mut content| {
      if !content.is_empty() {
        content.push(b'\n');
      }
      gfs_git::index::blob_id(&content)
    })
  };

  Some(SeededCaches {
    ident: format!("Location {}, system {sysname}", worktree.display()),
    dir_flags: if show_untracked.as_deref() == Some("all") {
      0
    } else {
      // DIR_SHOW_OTHER_DIRECTORIES | DIR_HIDE_EMPTY_DIRECTORIES
      (1 << 1) | (1 << 2)
    },
    // A linked worktree's `info/exclude` is the clone's.
    info_exclude: blob(
      &crate::worktree::common_dir(git_dir)
        .unwrap_or_else(|| git_dir.to_path_buf())
        .join("info/exclude"),
    ),
    excludes_file: blob(&excludes_file),
    token: format!("gfs:{generation}:{instance_id}:0"),
  })
}

/// Replace a seeded file by rename, never by truncation.
///
/// `std::fs::write` truncates in place, and truncation is visible to every
/// process holding the old file — most dangerously **gitstatusd, which keeps
/// `.git/index` mmap'ed**: shrink the file under a live mapping and the next
/// page access is SIGBUS. gitstatusd dying mid-request is what turned a prompt
/// redraw into a wedged terminal on 2026-08-02 (the plugin's watchdog holds
/// the response pipe open, so the reader never even sees EOF). A rename swaps
/// the directory entry while the old inode — and any mmap of it — lives on
/// untouched, which is also how Git itself replaces the index.
///
/// The temp file sits beside the target so the rename cannot cross a
/// filesystem, and its name is unique per process so two seeding daemons
/// racing (mount vs. repin cannot race, but belt and braces) never rename each
/// other's half-written file.
fn write_atomic(target: &std::path::Path, bytes: &[u8]) -> Result<(), std::io::Error> {
  write_atomic_with(target, |out| std::io::Write::write_all(out, bytes))
}

/// [`write_atomic`] with the content produced into a buffered writer.
fn write_atomic_with(
  target: &std::path::Path,
  write: impl FnOnce(&mut std::io::BufWriter<std::fs::File>) -> std::io::Result<()>,
) -> Result<(), std::io::Error> {
  use std::io::Write as _;
  let mut temp = target.as_os_str().to_owned();
  temp.push(format!(".gfs-new.{}", std::process::id()));
  let temp = std::path::PathBuf::from(temp);
  let written = std::fs::File::create(&temp).and_then(|file| {
    let mut out = std::io::BufWriter::with_capacity(1 << 20, file);
    write(&mut out)?;
    out.flush()
  });
  written
    .and_then(|()| std::fs::rename(&temp, target))
    .inspect_err(|_| {
      let _ = std::fs::remove_file(&temp);
    })
}

/// Create `rel` and its missing ancestors under `dir`, recording each one
/// created: a directory the kernel may have been told is absent.
pub(crate) fn create_dirs(
  dir: &std::path::Path,
  rel: &str,
  wrote: &mut Vec<String>,
) -> Result<(), std::io::Error> {
  let mut prefix = String::new();
  for component in rel.split('/').filter(|c| !c.is_empty()) {
    if !prefix.is_empty() {
      prefix.push('/');
    }
    prefix.push_str(component);
    match std::fs::create_dir(dir.join(&prefix)) {
      Ok(()) => wrote.push(prefix.clone()),
      Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
      Err(e) => return Err(e),
    }
  }
  Ok(())
}

/// Write (or re-point) the real git dir inside a workspace.
///
/// Idempotent, and called again on every repin: `HEAD`, the branch ref, and the
/// index are rewritten to the new pin; local loose objects and any local
/// branches survive, because they are the agent's work and a re-pin is not a
/// reset. The caller is responsible for refusing the repin when [`local_head`]
/// shows unpushed commits — or, when the pin equals the commit they were made
/// on, for seeding around them with `preserve_local_head`.
///
/// Returns every path it wrote or created, relative to the git dir: on a
/// mounted workspace these changed behind the kernel, and the caller must
/// invalidate each name (`Mount::invalidate_git`), which is what lets `.git`
/// keep long TTLs.
pub fn seed_git_dir(spec: &SeedSpec<'_>) -> Result<Vec<String>, gfs_types::error::GfsError> {
  use gfs_types::error::GfsError;
  let io = |what: &str, e: std::io::Error| {
    GfsError::internal(format!("seeding the workspace git dir ({what}): {e}"))
  };
  let dir = spec.git_dir;
  // The git dir itself exists whenever the workspace is mounted, so its
  // creation is never news to the kernel.
  std::fs::create_dir_all(dir).map_err(|e| io("git dir", e))?;
  let mut wrote = Vec::new();
  let facts = spec.facts;
  let linked = facts.worktree_admin.as_deref();
  if linked.is_none() {
    create_dirs(dir, "objects/info", &mut wrote).map_err(|e| io("objects", e))?;
    create_dirs(dir, "refs/heads", &mut wrote).map_err(|e| io("refs", e))?;
  }
  create_dirs(dir, "hooks", &mut wrote).map_err(|e| io("hooks", e))?;

  // The pinned ref view: one branch, captured at pin time. A live-projected ref
  // would move under an index that still describes the old commit, and Git
  // would report the whole repository as modified.
  //
  // A linked worktree's branches are the clone's: `HEAD` names one, and the
  // branch is created there only when it does not exist yet. An existing one
  // is never moved -- the pin was resolved from it, or it is the clone's to
  // move.
  match facts.ref_name.as_deref() {
    _ if spec.preserve_local_head => {}
    Some(name) if name.starts_with("refs/heads/") && linked.is_some() => {
      std::fs::write(dir.join("HEAD"), format!("ref: {name}\n")).map_err(|e| io("HEAD", e))?;
      wrote.push("HEAD".to_owned());
      if crate::worktree::read_ref(dir, name).is_none() {
        crate::worktree::create_ref(linked.expect("linked"), name, &facts.commit.to_hex())?;
      }
    }
    Some(name) if name.starts_with("refs/heads/") => {
      std::fs::write(dir.join("HEAD"), format!("ref: {name}\n")).map_err(|e| io("HEAD", e))?;
      wrote.push("HEAD".to_owned());
      let parent = name.rsplit_once('/').map_or("", |(parent, _)| parent);
      create_dirs(dir, parent, &mut wrote).map_err(|e| io("ref dir", e))?;
      std::fs::write(dir.join(name), format!("{}\n", facts.commit.to_hex()))
        .map_err(|e| io("branch ref", e))?;
      wrote.push(name.to_owned());
    }
    _ => {
      std::fs::write(dir.join("HEAD"), format!("{}\n", facts.commit.to_hex()))
        .map_err(|e| io("HEAD", e))?;
      wrote.push("HEAD".to_owned());
    }
  }

  // Relative on purpose, and load-bearing (ADR 0011): Git resolves it against
  // the objects directory, so `objects/../gfs/objects` names the projection
  // wherever the folder happens to sit — copied to another machine included.
  // An absolute path would silently re-introduce the location dependence the
  // single-mount layout exists to remove.
  //
  // Local mode is the deliberate exception: the workspace borrows the clone's
  // object store where it stands, exactly as `git worktree` does, and an
  // absolute path is the truthful one — this folder cannot outlive that
  // clone, wherever it is copied.
  //
  // A linked worktree has no objects directory of its own: the clone's is
  // its common one.
  if linked.is_none() {
    let alternates = match &facts.objects_dir {
      Some(objects) => format!("{}\n", objects.display()),
      None => format!("{}\n", crate::passthrough::ALTERNATES_POINTER),
    };
    std::fs::write(dir.join("objects/info/alternates"), alternates)
      .map_err(|e| io("alternates", e))?;
    wrote.push("objects/info/alternates".to_owned());
  }

  // The required configuration, and the reason each line exists. None of this
  // is enforceable -- `git -c` overrides any of it -- which is why the
  // hydration budget is mandatory (ADR 0009); this is the fast path, the
  // budget is the guarantee.
  let fsmonitor = helper_hook(dir, "gfs-fsmonitor")?;
  let lfs_filter = helper_hook(dir, "gfs-lfs-filter")?;
  for (hook, name) in [
    (&fsmonitor, "gfs-fsmonitor"),
    (&lfs_filter, "gfs-lfs-filter"),
  ] {
    if hook.is_some() {
      wrote.push(format!("hooks/{name}"));
    }
  }
  // No `core.worktree`: the git dir sits inside the working tree, so Git
  // infers the parent directory — and an absolute worktree path here would
  // break the copied-folder story the relative alternates exists for.
  // Hook paths: relative to the worktree root inside a self-contained
  // `.git`, so a copied folder keeps working (ADR 0011); absolute into the
  // admin directory for a linked worktree, whose `.git` is a file.
  let hooks = match linked {
    Some(admin) => format!("{}/hooks", admin.display()),
    None => ".git/hooks".to_owned(),
  };
  let mut config = String::from(if linked.is_some() {
    "# Written by gfs on every seed; included from `config.worktree`, which is\n\
     # yours. The clone's shared config applies underneath both.\n\
     [core]\n"
  } else {
    // A linked worktree keeps the clone's `logallrefupdates`: its branches
    // are the clone's, and so are their reflogs.
    "# Written by gfs on every seed; included from `.git/config`, which is\n\
     # yours. A setting there overrides the same one here.\n\
     [core]\n\
     \tlogallrefupdates = false\n"
  });
  config.push_str(
    "\tfilemode = true\n\
     \tautocrlf = false\n\
     # A shipped index's dev/ino/uid/gid cannot match this host; comparing them\n\
     # would re-hash the whole tree (1 615 MiB on linux, measured).\n\
     \tcheckStat = minimal\n\
     \ttrustctime = false\n\
     # The untracked cache kills the readdir walk; fsmonitor kills the lstat\n\
     # sweep. Together: 108 445 lookups to 170 on the kernel tree.\n\
     \tuntrackedCache = true\n",
  );
  if fsmonitor.is_some() {
    // Relative to the worktree root, where Git runs the hook — never the
    // daemon's own handle path, which no other process can exec, and never
    // an absolute path, which would break the copied folder (ADR 0011).
    config.push_str(&format!("\tfsmonitor = {hooks}/gfs-fsmonitor\n"));
  }
  if lfs_filter.is_some() {
    // The filter is a correctness requirement, not an optimization (ADR 0012,
    // m05d): without a clean filter, `git status` misreports every LFS file
    // and `git add` writes the expanded content into the object database.
    // `required = true` makes a broken shim fail the command loudly instead
    // of silently producing that corruption.
    // The `process` line is load-bearing beyond performance: a host with
    // git-lfs installed has `filter.lfs.process = git-lfs filter-process` in
    // its global config, and Git prefers the process form over clean/smudge
    // across scopes — real git-lfs would then hijack the driver, derive a
    // batch endpoint the gateway does not serve, and fail every checkout.
    // Only a local process entry wins that precedence (a set-but-empty one
    // poisons the driver rather than falling back; measured on Git 2.53), so
    // the shim speaks the long-running protocol and is named here. The
    // clean/smudge pair stays as documentation-by-configuration and for
    // manual invocation.
    config.push_str(&format!(
      "[filter \"lfs\"]\n\
       \tclean = {hooks}/gfs-lfs-filter clean %f\n\
       \tsmudge = {hooks}/gfs-lfs-filter smudge %f\n\
       \tprocess = {hooks}/gfs-lfs-filter process\n\
       \trequired = true\n",
    ));
  } else {
    // Without the shim, an expanded workspace is one `git add` away from
    // committing expanded content. Entries only expand when the server has an
    // LFS store, so a deployment that never configured one is unaffected —
    // but a missing binary in an LFS-serving deployment deserves a loud line.
    tracing::warn!(
      "gfs-lfs-filter not found next to the daemon or on PATH; \
       LFS filter config omitted — `git add` of an expanded LFS file would \
       commit its content"
    );
  }
  if facts.local_clone.is_some() {
    // A stock branch checkout writes every differing file through the mount
    // (tens of thousands between universe branches, ~400 us each) where
    // `gfs switch` re-pins; say so once it has happened. A config hook, not
    // `.git/hooks/post-checkout`: a global `core.hooksPath` (Databricks sets
    // one) makes Git skip the repository's hooks directory, while config
    // hooks run beside it (measured on Git 2.54); a Git without them ignores
    // the section.
    let hint = dir.join("hooks/gfs-post-checkout");
    std::fs::write(&hint, POST_CHECKOUT_HINT).map_err(|e| io("post-checkout hint", e))?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&hint, std::fs::Permissions::from_mode(0o755))
      .map_err(|e| io("post-checkout hint", e))?;
    wrote.push("hooks/gfs-post-checkout".to_owned());
    config.push_str(&format!(
      "[hook \"gfs-switch-hint\"]\n\
       \tevent = post-checkout\n\
       \tcommand = {hooks}/gfs-post-checkout\n",
    ));
  }
  config.push_str(
    "# `repack -a` without `-l` copies every borrowed object out of the\n\
     # projection -- 6.6 GiB on linux, measured. Maintenance is an operator\n\
     # action against the gateway, never a side effect here.\n\
     [gc]\n\
     \tauto = 0\n\
     [maintenance]\n\
     \tauto = false\n\
     # A stock branch checkout writes through FUSE; parallel workers took one\n\
     # of 161k files on universe from 93 s to 77 s. 32 were no faster: the\n\
     # rest is serial unlinks and lstats in the main process.\n\
     [checkout]\n\
     \tworkers = 8\n\
     # Scalar's `feature.manyFiles` index: v4 prefix-compresses paths (248 to\n\
     # 154 MB on universe) and skipHash drops the SHA-1 over the whole file on\n\
     # every write (`git add` of one file 1.52 to 1.22 s there). The seed\n\
     # writes v4 itself; `version` is for an index Git creates from nothing.\n\
     [index]\n\
     \tversion = 4\n\
     \tskipHash = true\n",
  );
  if facts.work_ref_root.is_some() {
    // The push path (ADR 0009's receive-pack surface). Branches push to real
    // branches: the gateway is a fork of its upstream, its sync fast-forward
    // only, so `git push origin <branch>` lands where every other Git host
    // would put it and the next clone sees it. The credential helper reads
    // the job's own GFS_TOKEN at push time; the token itself is never written
    // to disk here.
    //
    // **No `remote.origin.push`.** It used to say `refs/heads/*:refs/heads/*`,
    // from when pushes were confined to the work namespace and the mapping had
    // to be spelled out. Once the gateway became a fork, that refspec was
    // exactly what Git already does for `git push origin <branch>` — so it
    // changed nothing except the *bare* `git push`, which it silently turned
    // into "push every local branch": a configured `remote.<name>.push`
    // overrides `push.default` entirely. An agent that makes scratch branches
    // would publish all of them by typing the most ordinary Git command there
    // is. `push.default` is named explicitly rather than left to Git's default
    // for the same reason: this config is what the workspace guarantees, and a
    // host's global `push.default = matching` would otherwise reintroduce the
    // same fan-out.
    config.push_str(&format!(
      "[remote \"origin\"]\n\
       \turl = {url}/v1/repos/{repository}\n\
       \tfetch = +refs/heads/*:refs/remotes/origin/*\n\
       [push]\n\
       \tdefault = simple\n\
       [credential]\n\
       \thelper = \"!f() {{ echo username=x-access-token; echo password=$GFS_TOKEN; }}; f\"\n",
      url = facts.http_endpoint.trim_end_matches('/'),
      repository = facts.repository_id.as_str(),
    ));
  }
  // Local mode: the clone's remotes, so `git push origin` reaches the host the
  // clone pushes to, and the clone itself as `local` (see [`CloneRemotes`]).
  // A linked worktree reads the clone's remotes from the shared config, and
  // needs no `local`: its branches already are the clone's.
  let clone_remotes = match (&facts.work_ref_root, &facts.local_clone) {
    (None, Some(clone)) if linked.is_none() => Some(CloneRemotes::read(clone)),
    _ => None,
  };
  if let Some(remotes) = &clone_remotes {
    config.push_str(
      "# The clone's remotes, as a worktree of it sees them; `local` is the\n\
       # clone. Re-read from the clone on every seed.\n",
    );
    config.push_str(&remotes.config_sections());
    config.push_str("[push]\n\tdefault = simple\n");
  }
  config.push_str(&format!(
    "[gfs]\n\
     \trepository = {repository}\n\
     \tcommit = {commit}\n\
     \tmount = {mount}\n\
     \tgeneration = {generation}\n",
    repository = facts.repository_id.as_str(),
    commit = facts.commit.to_qualified(),
    mount = facts.mount_id.as_str(),
    generation = facts.generation,
  ));
  create_dirs(dir, crate::passthrough::STATE_SUBDIR, &mut wrote).map_err(|e| io("gfs dir", e))?;
  write_atomic(&dir.join(GFS_CONFIG), config.as_bytes()).map_err(|e| io("gfs config", e))?;
  wrote.push(GFS_CONFIG.to_owned());
  if linked.is_some() {
    // `config.worktree` is the worktree's own file, as `.git/config` is a
    // self-contained one's; the shared config already names every upstream.
    if write_worktree_config(dir).map_err(|e| io("config.worktree", e))? {
      wrote.push("config.worktree".to_owned());
    }
  } else {
    if write_user_config(dir, facts, clone_remotes.as_ref(), spec.track_upstream)
      .map_err(|e| io("config", e))?
    {
      wrote.push("config".to_owned());
    }
    if write_packed_refs(dir, facts, clone_remotes.as_ref()).map_err(|e| io("packed-refs", e))? {
      wrote.push("packed-refs".to_owned());
    }
  }

  if let Some(index) = spec.index {
    // With the fsmonitor hook in place, the first `git status` can start
    // from the state it would otherwise spend a full walk building.
    let caches = match (fsmonitor.is_some(), spec.workspace) {
      (true, Some(workspace)) => workspace_caches(dir, workspace, facts.generation, spec.instance_id)
        .and_then(|caches| gfs_git::index::workspace_cache_extensions(index, &caches.borrow())),
      _ => None,
    };
    // Atomic above all for the *index*: this is the file gitstatusd mmaps.
    // Written as it is encoded: universe's is 200 MB, and building the
    // seeded copy and then its v4 copy held three of it at once -- the
    // daemon's high-water mark, at every mount.
    write_atomic_with(&dir.join("index"), |out| {
      if !gfs_git::index::write_v4(index, caches.as_deref().unwrap_or_default(), out)? {
        std::io::Write::write_all(out, index)?;
      }
      Ok(())
    })
    .map_err(|e| io("index", e))?;
    wrote.push("index".to_owned());
  }

  // The same machine-readable facts the synthesized surface carried, now inside
  // the real git dir where the shim and the fsmonitor hook find them by
  // resolving the `.git` file.
  write_atomic(&dir.join("gfs.json"), &gfs_json(facts)).map_err(|e| io("gfs.json", e))?;
  wrote.push("gfs.json".to_owned());
  Ok(wrote)
}

/// The configuration gfs owns, relative to the git dir. Rewritten on every
/// seed; `.git/config` includes it and is otherwise left to Git and the user.
pub const GFS_CONFIG: &str = "gfs/config";

/// The remote a local-mode workspace reaches its clone by, over the
/// filesystem. The clone's own remotes keep their names, `origin` included.
pub const LOCAL_REMOTE: &str = "local";

/// A branch's upstream, as `branch.<name>.remote` and `.merge` say it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upstream {
  pub remote: String,
  /// The full ref name on the remote.
  pub merge: String,
}

/// The clone's remotes and branch upstreams: what a `git worktree` of it
/// would see, and what a local-mode workspace copies (ADR 0013).
///
/// A workspace stands in for a worktree, and a worktree pushes where its
/// clone pushes. Seeding the clone itself as `origin` instead made `git push`
/// and every tool built on it land the work in the clone, a second hop away
/// from the host the change was for. Read on every seed, so a remote changed
/// in the clone reaches the workspace at its next re-pin.
#[derive(Clone, Debug, Default)]
pub struct CloneRemotes {
  /// Every remote with its settings, in the order Git listed them (`fetch`
  /// repeats).
  remotes: Vec<(String, Vec<(String, String)>)>,
  /// The sectionless ones, `remote.pushDefault` and `branch.autoSetupMerge`
  /// among them: section, variable, value.
  sectionless: Vec<(&'static str, String, String)>,
  /// Every branch with both `remote` and `merge` set.
  upstreams: Vec<(String, Upstream)>,
  /// Whether [`LOCAL_REMOTE`] is the clone, added here, rather than a remote
  /// of the clone's that happens to have the name.
  local_added: bool,
}

impl CloneRemotes {
  /// Read from the clone's own config file. Never fails: a clone Git cannot
  /// read the config of still gets its [`LOCAL_REMOTE`].
  pub fn read(clone: &std::path::Path) -> Self {
    let output = std::process::Command::new("git")
      .arg("-C")
      .arg(clone)
      .args([
        "config",
        "--local",
        "--includes",
        "--null",
        "--get-regexp",
        "^(remote|branch)\\.",
      ])
      .env_remove("GIT_DIR")
      .env_remove("GIT_CONFIG")
      .env_remove("GIT_CONFIG_PARAMETERS")
      .stdin(std::process::Stdio::null())
      .stderr(std::process::Stdio::null())
      .output();
    let text = match output {
      Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
      // Exit 1 is "no such key": a clone with no remotes.
      Ok(out) if out.status.code() == Some(1) => String::new(),
      result => {
        tracing::warn!(
          clone = %clone.display(),
          status = ?result.map(|out| out.status).map_err(|e| e.to_string()),
          "the clone's remotes are unreadable; the workspace gets only `{LOCAL_REMOTE}`"
        );
        String::new()
      }
    };
    Self::parse(clone, &text)
  }

  fn parse(clone: &std::path::Path, text: &str) -> Self {
    let mut remotes: Vec<(String, Vec<(String, String)>)> = Vec::new();
    let mut sectionless = Vec::new();
    let mut branches: std::collections::BTreeMap<&str, (Option<&str>, Option<&str>)> =
      std::collections::BTreeMap::new();
    // `--null`: the key, a newline, the value, a NUL; a key set with no value
    // has no newline, and means true.
    for entry in text.split('\0').filter(|e| !e.is_empty()) {
      let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
      // Subsection names keep their dots (`branch.a.b/c.remote`); the
      // variable is the last component.
      if let Some(rest) = key.strip_prefix("remote.") {
        let Some((name, var)) = rest.rsplit_once('.') else {
          sectionless.push(("remote", rest.to_owned(), value.to_owned()));
          continue;
        };
        let setting = (var.to_owned(), value.to_owned());
        match remotes.iter_mut().find(|(n, _)| n == name) {
          Some((_, settings)) => settings.push(setting),
          None => remotes.push((name.to_owned(), vec![setting])),
        }
      } else if let Some(rest) = key.strip_prefix("branch.") {
        let Some((name, var)) = rest.rsplit_once('.') else {
          sectionless.push(("branch", rest.to_owned(), value.to_owned()));
          continue;
        };
        let slot = branches.entry(name).or_default();
        match var {
          "remote" => slot.0 = Some(value),
          "merge" => slot.1 = Some(value),
          _ => {}
        }
      }
    }
    let local_added = !remotes.iter().any(|(n, _)| n == LOCAL_REMOTE);
    if local_added {
      // Pushing here lands work in the clone, and Git refuses a push onto
      // the clone's checked-out branch, which is the right refusal.
      remotes.push((
        LOCAL_REMOTE.to_owned(),
        vec![
          ("url".to_owned(), clone.display().to_string()),
          (
            "fetch".to_owned(),
            format!("+refs/heads/*:refs/remotes/{LOCAL_REMOTE}/*"),
          ),
        ],
      ));
    } else {
      tracing::warn!(
        clone = %clone.display(),
        "the clone has its own `{LOCAL_REMOTE}` remote; the workspace reaches the clone by no remote"
      );
    }
    let upstreams = branches
      .into_iter()
      .filter_map(|(name, slot)| {
        let (Some(remote), Some(merge)) = slot else {
          return None;
        };
        // `.` is the clone's own branches, which the workspace calls `local`.
        let remote = match remote {
          "." if local_added => LOCAL_REMOTE,
          "." => return None,
          remote => remote,
        };
        let upstream = Upstream {
          remote: remote.to_owned(),
          merge: merge.to_owned(),
        };
        Some((name.to_owned(), upstream))
      })
      .collect();
    Self {
      remotes,
      sectionless,
      upstreams,
      local_added,
    }
  }

  /// The clone's upstream for `branch`, if it has one. A branch the clone
  /// never pushed has none, here as in a worktree.
  pub fn upstream(&self, branch: &str) -> Option<Upstream> {
    self
      .upstreams
      .iter()
      .find(|(name, _)| name == branch)
      .map(|(_, upstream)| upstream.clone())
  }

  /// The upstream a branch started from the remote-tracking ref `tracking`
  /// gets, by the fetch refspec that writes it -- `branch.autoSetupMerge`.
  pub fn tracking(&self, tracking: &str) -> Option<Upstream> {
    self.remotes.iter().find_map(|(remote, settings)| {
      settings
        .iter()
        .filter(|(var, _)| var == "fetch")
        .find_map(|(_, refspec)| {
          let (src, dst) = refspec
            .strip_prefix('+')
            .unwrap_or(refspec)
            .split_once(':')?;
          let merge = match dst.split_once('*') {
            Some((prefix, suffix)) => {
              let middle = tracking.strip_prefix(prefix)?.strip_suffix(suffix)?;
              src.replacen('*', middle, 1)
            }
            None if dst == tracking => src.to_owned(),
            None => return None,
          };
          Some(Upstream {
            remote: remote.clone(),
            merge,
          })
        })
    })
  }

  /// The `[remote]` sections, each value reading back as the clone's did.
  fn config_sections(&self) -> String {
    let mut out = String::new();
    for (section, var, value) in &self.sectionless {
      out.push_str(&format!("[{section}]\n\t{var} = {}\n", config_value(value)));
    }
    for (name, settings) in &self.remotes {
      out.push_str(&format!("[remote \"{}\"]\n", escape_subsection(name)));
      for (var, value) in settings {
        out.push_str(&format!("\t{var} = {}\n", config_value(value)));
      }
    }
    out
  }

  /// What the clone's ref `name` is called in the workspace: tags as they
  /// are, remote-tracking refs as they are, the clone's branches under
  /// [`LOCAL_REMOTE`]. `None` for anything the workspace does not carry.
  fn workspace_ref(&self, name: &str) -> Option<String> {
    if name.starts_with("refs/tags/") {
      return Some(name.to_owned());
    }
    if let Some(branch) = name.strip_prefix("refs/heads/") {
      return self
        .local_added
        .then(|| format!("refs/remotes/{LOCAL_REMOTE}/{branch}"));
    }
    if name.starts_with("refs/remotes/") {
      // `<remote>/HEAD` is symbolic in the clone and no fetch refreshes it;
      // a remote-tracking ref under the added `local` would collide with
      // the clone's branches.
      let shadowed = self.local_added
        && name
          .strip_prefix("refs/remotes/")
          .and_then(|rest| rest.strip_prefix(LOCAL_REMOTE))
          .is_some_and(|rest| rest.starts_with('/'));
      return (!name.ends_with("/HEAD") && !shadowed).then(|| name.to_owned());
    }
    None
  }
}

/// The `post-checkout` hint (see the seed): one line on stderr after a
/// branch checkout that moved `HEAD` to another commit and wrote at least a
/// thousand files, naming the `gfs switch` that would have re-pinned instead.
/// Informational: it always exits 0, so it cannot fail a checkout.
const POST_CHECKOUT_HINT: &str = r#"#!/bin/sh
# Written by gfs on every seed. See `gfs switch --help`.
[ "$3" = 1 ] && [ "$1" != "$2" ] || exit 0
n=$(git diff-tree -r --no-renames --name-only "$1" "$2" 2>/dev/null | wc -l)
[ "$n" -ge 1000 ] || exit 0
to=$(git symbolic-ref --short -q HEAD) || to="--detach $2"
echo "gfs: this checkout wrote $n files through the mount; 'gfs switch $to' re-pins the view instead, without writing them (about 2 s)" >&2
exit 0
"#;

/// The line that makes `.git/config` a gfs workspace's: Git resolves a
/// relative include path against the including file's directory.
const GFS_CONFIG_INCLUDE: &str = "[include]\n\tpath = gfs/config\n";

/// A linked worktree's `config.worktree`: [`GFS_CONFIG`] included, and the
/// rest Git's and the user's (`git config --worktree` writes here). Written
/// only when it does not include the gfs file yet. Returns whether it wrote.
fn write_worktree_config(dir: &std::path::Path) -> Result<bool, std::io::Error> {
  let path = dir.join("config.worktree");
  let existing = std::fs::read_to_string(&path).unwrap_or_default();
  if existing.contains(GFS_CONFIG_INCLUDE) {
    return Ok(false);
  }
  write_atomic(&path, format!("{GFS_CONFIG_INCLUDE}{existing}").as_bytes())?;
  Ok(true)
}

/// `.git/config` belongs to Git and the user, as in any repository:
/// `git config`, `git branch -u` and `git switch` write here, and a repin must
/// not undo them. gfs's own settings live in [`GFS_CONFIG`], included first
/// so anything written here overrides them.
///
/// Written whole only when it does not include [`GFS_CONFIG`] yet -- a new
/// workspace, or one seeded before the split, whose file gfs wrote entirely
/// and whose settings now live in the included file. After that the only
/// change is an upstream for the pinned branch, when `track_upstream` asks
/// for one, the branch has no section yet, and there is an upstream: the
/// gateway's branch of the same name, or in local mode whatever the clone's
/// branch tracks.
///
/// `core.repositoryformatversion` and `core.bare` stay in this file: Git reads
/// the repository format from it before it follows any include.
///
/// Returns whether it wrote the file.
fn write_user_config(
  dir: &std::path::Path,
  facts: &GitDirFacts,
  clone_remotes: Option<&CloneRemotes>,
  track_upstream: bool,
) -> Result<bool, std::io::Error> {
  let path = dir.join("config");
  let existing = std::fs::read_to_string(&path).ok();
  let mut config = match existing.as_deref() {
    Some(text) if text.contains(GFS_CONFIG_INCLUDE) => text.to_owned(),
    _ => format!("[core]\n\trepositoryformatversion = 0\n\tbare = false\n{GFS_CONFIG_INCLUDE}"),
  };
  if let Some(branch) = facts
    .ref_name
    .as_deref()
    .and_then(|n| n.strip_prefix("refs/heads/"))
    .filter(|_| track_upstream)
  {
    let upstream = match clone_remotes {
      Some(remotes) => remotes.upstream(branch),
      None => {
        let upstream_has_it = facts.refs.as_ref().is_none_or(|refs| {
          refs
            .iter()
            .any(|r| r.name.strip_prefix("refs/heads/") == Some(branch))
        });
        (facts.work_ref_root.is_some() && upstream_has_it).then(|| Upstream {
          remote: "origin".to_owned(),
          merge: format!("refs/heads/{branch}"),
        })
      }
    };
    if let Some(upstream) = upstream {
      // Without it `git status -sb` prints a bare `## main` — no
      // `...origin/main`, no ahead/behind — because a branch with no
      // configured upstream has nothing to count against.
      add_upstream(&mut config, branch, &upstream);
    }
  }
  if existing.as_deref() == Some(config.as_str()) {
    return Ok(false);
  }
  write_atomic(&path, config.as_bytes())?;
  Ok(true)
}

/// Append `branch.<branch>.remote` and `.merge` unless the branch already has
/// a section, which is Git's or the user's.
pub(crate) fn add_upstream(config: &mut String, branch: &str, upstream: &Upstream) {
  let header = format!("[branch \"{}\"]", escape_subsection(branch));
  if config.lines().any(|line| line.trim() == header) {
    return;
  }
  if !config.is_empty() && !config.ends_with('\n') {
    config.push('\n');
  }
  config.push_str(&format!(
    "{header}\n\tremote = {}\n\tmerge = {}\n",
    config_value(&upstream.remote),
    config_value(&upstream.merge),
  ));
}

/// A config subsection name, quoted the way Git reads it back.
fn escape_subsection(name: &str) -> String {
  name.replace('\\', "\\\\").replace('"', "\\\"")
}

/// A config value as Git writes one: bare unless a comment character, an
/// escape, or edge whitespace would change how it reads back.
fn config_value(value: &str) -> String {
  let plain = !value.contains(['"', '\\', '#', ';', '\n', '\t']) && value.trim() == value;
  if plain {
    return value.to_owned();
  }
  let escaped = value
    .replace('\\', "\\\\")
    .replace('"', "\\\"")
    .replace('\n', "\\n")
    .replace('\t', "\\t");
  format!("\"{escaped}\"")
}

/// Write the pinned ref view as `packed-refs`.
///
/// What the seed produced before this was one branch ref and `HEAD`, which is
/// why a workspace answered `git describe` with "No names found" and
/// `origin/main` with "unknown revision" — messages that read as a corrupt
/// repository rather than as a surface nobody had materialized. The gateway
/// advertises the whole set; this brings it into `.git`.
///
/// Two rules shape the mapping:
///
/// * **tags go in verbatim**, with their peel lines. `git describe`,
///   `hatch-vcs`, and `setuptools-scm` all want `refs/tags/*`, and the peel is
///   what keeps them from reading an annotated tag object out of the network
///   projection.
/// * **branches become `refs/remotes/origin/*`**, never `refs/heads/*`. A local
///   branch is the agent's own: writing upstream branches into `refs/heads/`
///   would collide with them, and packing one would resurrect a branch the
///   agent deleted. Remote-tracking is also what a real `clone` would have
///   produced, so `git log origin/main` and `@{upstream}` work the ordinary way.
///
/// Everything else the repository has — `HEAD`, notes, the mirror's own
/// remote-tracking refs — is left out: the seeded fetch refspec maps heads and
/// nothing else, and a ref the configuration cannot refresh is a ref that goes
/// stale silently.
///
/// Local mode maps by the same rules onto the clone's remotes
/// ([`CloneRemotes::workspace_ref`]): its remote-tracking refs are what its
/// remotes had at its last fetch, so they go in as they are, and its own
/// branches are `local`'s.
///
/// Rewritten on every seed, so a ref deleted locally comes back on the next
/// repin. That is the same "pinned view" contract `HEAD` and the index already
/// have. Returns whether it wrote the file.
fn write_packed_refs(
  dir: &std::path::Path,
  facts: &GitDirFacts,
  clone_remotes: Option<&CloneRemotes>,
) -> Result<bool, std::io::Error> {
  let Some(refs) = facts.refs.as_ref() else {
    return Ok(false);
  };
  let mut lines: Vec<(String, String, Option<String>)> = Vec::with_capacity(refs.len());
  for r in refs {
    let name = if let Some(remotes) = clone_remotes {
      match remotes.workspace_ref(&r.name) {
        Some(name) => name,
        None => continue,
      }
    } else if let Some(tag) = r.name.strip_prefix("refs/tags/") {
      format!("refs/tags/{tag}")
    } else if let Some(branch) = r.name.strip_prefix("refs/heads/") {
      format!("refs/remotes/origin/{branch}")
    } else {
      continue;
    };
    lines.push((
      name,
      r.target.to_hex(),
      r.peeled.as_ref().map(ObjectId::to_hex),
    ));
  }
  // The agent's own branches, when `git pack-refs` moved them here: they are
  // not the pinned view's to rewrite, and dropping them loses a branch.
  if let Ok(previous) = std::fs::read_to_string(dir.join("packed-refs")) {
    let mut kept: Option<usize> = None;
    for line in previous.lines() {
      if let Some(peeled) = line.strip_prefix('^') {
        if let Some(i) = kept {
          lines[i].2 = Some(peeled.to_owned());
        }
        continue;
      }
      kept = None;
      if let Some((target, name)) = line.split_once(' ') {
        if name.starts_with("refs/heads/") {
          lines.push((name.to_owned(), target.to_owned(), None));
          kept = Some(lines.len() - 1);
        }
      }
    }
  }
  // Sorted because the header claims it, and Git binary-searches a file that
  // claims it.
  lines.sort();
  let mut out = String::with_capacity(lines.len() * 64 + 64);
  // The trailing space is part of the trait line's grammar: Git parses
  // space-separated traits up to the newline.
  out.push_str("# pack-refs with: peeled fully-peeled sorted \n");
  for (name, target, peeled) in &lines {
    out.push_str(target);
    out.push(' ');
    out.push_str(name);
    out.push('\n');
    if let Some(peeled) = peeled {
      out.push('^');
      out.push_str(peeled);
      out.push('\n');
    }
  }
  // Git reads this file without a lock on the read path, and a partially
  // written one is a repository that has lost refs.
  write_atomic(&dir.join("packed-refs"), out.as_bytes())?;
  Ok(true)
}

/// Install a helper-binary hook wrapper when the binary can be found.
///
/// The hook is a one-line shell script pointing at an absolute binary path,
/// because the config value is read by whatever Git the *job* runs and the
/// job's `PATH` is not ours to assume — while the config itself references
/// the wrapper by a worktree-relative path, so a copied folder keeps working
/// (ADR 0011). Looked for next to this process's own executable first (the
/// deployment layout), then on `PATH`. Absent: the caller decides how loud
/// that is — the fsmonitor degrades to the lstat sweep, the LFS filter warns.
fn helper_hook(
  git_dir: &std::path::Path,
  name: &str,
) -> Result<Option<std::path::PathBuf>, gfs_types::error::GfsError> {
  let binary = std::env::current_exe()
    .ok()
    .and_then(|exe| exe.parent().map(|d| d.join(name)))
    .filter(|p| p.is_file())
    .or_else(|| {
      let path = std::env::var_os("PATH")?;
      std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
    });
  let Some(binary) = binary else {
    return Ok(None);
  };
  let hook = git_dir.join(format!("hooks/{name}"));
  let script = format!("#!/bin/sh\nexec {} \"$@\"\n", binary.display());
  std::fs::write(&hook, script)
    .map_err(|e| gfs_types::error::GfsError::internal(format!("writing the {name} hook: {e}")))?;
  let mut perms = std::fs::metadata(&hook)
    .map_err(|e| gfs_types::error::GfsError::internal(format!("hook metadata: {e}")))?
    .permissions();
  use std::os::unix::fs::PermissionsExt;
  perms.set_mode(0o755);
  std::fs::set_permissions(&hook, perms)
    .map_err(|e| gfs_types::error::GfsError::internal(format!("hook permissions: {e}")))?;
  Ok(Some(hook))
}

/// The commit the seeded git dir's `HEAD` currently names, if readable.
///
/// This is the repin guard: a value different from the pinned commit means the
/// agent has made local commits, and re-seeding would strand them on a branch
/// ref the next seed overwrites. Loose refs only -- `gc.auto=0` means nothing
/// packs them.
pub fn local_head(git_dir: &std::path::Path) -> Option<String> {
  let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
  let head = head.trim();
  if let Some(name) = head.strip_prefix("ref: ") {
    // A linked worktree's branch is in the clone, loose or packed.
    return crate::worktree::read_ref(git_dir, name.trim());
  }
  Some(head.to_owned())
}

/// The commit the git dir was last seeded at, from its on-disk `gfs.json`.
///
/// This is [`local_head`]'s counterpart for the *first* mount over a leftover
/// state directory, where there is no in-memory pin to compare against: the
/// last seed recorded what it pinned, and a `HEAD` that has moved past it means
/// local commits. Returns the bare hex, to match what `local_head` reads out of
/// a loose ref. Best-effort: anything missing or unparseable is `None`, and the
/// caller treats that as "no previous seed".
pub fn seeded_commit(git_dir: &std::path::Path) -> Option<String> {
  let bytes = std::fs::read(git_dir.join("gfs.json")).ok()?;
  let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
  let qualified = value.get("commit")?.as_str()?;
  let (_, hex) = qualified.split_once(':')?;
  Some(hex.to_owned())
}

#[cfg(test)]
mod tests {
  use super::*;
  use gfs_types::HashAlgorithm;

  fn facts(ref_name: Option<&str>) -> GitDirFacts {
    GitDirFacts {
      repository_id: RepositoryId::parse("r-git").unwrap(),
      commit: ObjectId::from_raw(HashAlgorithm::Sha1, &[0xab; 20]).unwrap(),
      tree: ObjectId::from_raw(HashAlgorithm::Sha1, &[0xcd; 20]).unwrap(),
      ref_name: ref_name.map(str::to_owned),
      mount_id: MountId::parse("m-1").unwrap(),
      control_socket: std::path::PathBuf::from("/run/gfs/control.sock"),
      snapshot_time: Timestamp::from_secs(1_600_000_000),
      grpc_endpoint: "http://127.0.0.1:8431".to_owned(),
      http_endpoint: "http://127.0.0.1:8430".to_owned(),
      generation: 1,
      commit_meta: None,
      local_clone: None,
      objects_dir: None,
      worktree_admin: None,
      refs: Some(vec![
        gfs_types::RefTarget {
          name: "refs/heads/main".to_owned(),
          target: ObjectId::from_raw(HashAlgorithm::Sha1, &[0xab; 20]).unwrap(),
          peeled: None,
        },
        // An annotated tag: the target is the tag object, the peel is the
        // commit, and both have to reach `packed-refs` for `git describe` to
        // answer without reading the projection.
        gfs_types::RefTarget {
          name: "refs/tags/v1.0".to_owned(),
          target: ObjectId::from_raw(HashAlgorithm::Sha1, &[0x11; 20]).unwrap(),
          peeled: Some(ObjectId::from_raw(HashAlgorithm::Sha1, &[0xab; 20]).unwrap()),
        },
        // Neither a head nor a tag: the seeded refspec cannot refresh it, so it
        // is left out rather than materialized stale.
        gfs_types::RefTarget {
          name: "refs/notes/commits".to_owned(),
          target: ObjectId::from_raw(HashAlgorithm::Sha1, &[0x22; 20]).unwrap(),
          peeled: None,
        },
      ]),
      work_ref_root: Some("refs/gfs/work/job-owner".to_owned()),
    }
  }

  #[test]
  fn the_seed_packs_tags_verbatim_and_branches_as_remote_tracking() {
    let tmp = tempfile::tempdir().unwrap();
    let git = tmp.path().join(".git");
    seed_git_dir(&SeedSpec {
      git_dir: &git,
      facts: &facts(Some("refs/heads/main")),
      index: None,
      preserve_local_head: false,
      workspace: None,
      instance_id: 0,
      track_upstream: true,
    })
    .unwrap();

    let packed = std::fs::read_to_string(git.join("packed-refs")).unwrap();
    let expected = format!(
      "# pack-refs with: peeled fully-peeled sorted \n\
       {commit} refs/remotes/origin/main\n\
       {tag} refs/tags/v1.0\n\
       ^{commit}\n",
      commit = "ab".repeat(20),
      tag = "11".repeat(20),
    );
    assert_eq!(
      packed, expected,
      "branches are remote-tracking, tags keep their name and carry their peel"
    );
    assert!(
      !packed.contains("refs/heads/"),
      "an upstream branch in refs/heads would collide with the agent's own"
    );
    assert!(
      !packed.contains("refs/notes/"),
      "a ref the seeded refspec cannot refresh is left out"
    );
    // The upstream that makes `git status -sb` print ahead/behind.
    let config = std::fs::read_to_string(git.join("config")).unwrap();
    assert!(config.contains("[branch \"main\"]"), "{config}");
    assert!(config.contains("merge = refs/heads/main"), "{config}");
  }

  #[test]
  fn an_unanswered_ref_listing_leaves_the_previous_view_alone() {
    // A repin whose `ListRefs` failed must not delete a good ref view: an empty
    // answer and a failed one are indistinguishable at the seed, so `None`
    // means "do not touch".
    let tmp = tempfile::tempdir().unwrap();
    let git = tmp.path().join(".git");
    seed_git_dir(&SeedSpec {
      git_dir: &git,
      facts: &facts(Some("refs/heads/main")),
      index: None,
      preserve_local_head: false,
      workspace: None,
      instance_id: 0,
      track_upstream: true,
    })
    .unwrap();
    let before = std::fs::read_to_string(git.join("packed-refs")).unwrap();

    let mut unanswered = facts(Some("refs/heads/main"));
    unanswered.refs = None;
    seed_git_dir(&SeedSpec {
      git_dir: &git,
      facts: &unanswered,
      index: None,
      preserve_local_head: false,
      workspace: None,
      instance_id: 0,
      track_upstream: true,
    })
    .unwrap();
    assert_eq!(
      std::fs::read_to_string(git.join("packed-refs")).unwrap(),
      before
    );
  }

  #[test]
  // The documented opt-out from the workspace `deny(unsafe_code)`: `Mmap::map`
  // is unsafe because another process could truncate the file under the map —
  // which is the exact hazard this test exists to prove absent.
  #[allow(unsafe_code)]
  fn a_reseed_replaces_the_index_under_a_live_mmap_without_sigbus() {
    // gitstatusd keeps `.git/index` mmap'ed for the life of the shell session.
    // The seed used to rewrite it with `std::fs::write` — truncate-in-place —
    // and shrinking a file under a live mapping makes the next page access
    // SIGBUS: gitstatusd dies mid-request and the terminal wedges (2026-08-02).
    // A rename swaps the directory entry and leaves the mapped inode alone.
    let tmp = tempfile::tempdir().unwrap();
    let git = tmp.path().join(".git");
    let big = vec![b'A'; 8192];
    seed_git_dir(&SeedSpec {
      git_dir: &git,
      facts: &facts(Some("refs/heads/main")),
      index: Some(&big),
      preserve_local_head: false,
      workspace: None,
      instance_id: 0,
      track_upstream: true,
    })
    .unwrap();

    // Map the seeded index the way gitstatusd does, then re-seed with a much
    // smaller one. Through a truncating write this read faults; through a
    // rename the old inode still holds every byte.
    let file = std::fs::File::open(git.join("index")).unwrap();
    let map = unsafe { memmap2::Mmap::map(&file).unwrap() };
    seed_git_dir(&SeedSpec {
      git_dir: &git,
      facts: &facts(Some("refs/heads/main")),
      index: Some(b"tiny"),
      preserve_local_head: false,
      workspace: None,
      instance_id: 0,
      track_upstream: true,
    })
    .unwrap();

    assert_eq!(map.len(), 8192);
    assert!(
      map.iter().all(|b| *b == b'A'),
      "the old mapping must survive the re-seed byte for byte"
    );
    assert_eq!(std::fs::read(git.join("index")).unwrap(), b"tiny");
    // And no temp file left behind.
    let leftovers: Vec<_> = std::fs::read_dir(&git)
      .unwrap()
      .filter_map(|e| e.ok())
      .map(|e| e.file_name().to_string_lossy().into_owned())
      .filter(|n| n.contains(".gfs-new"))
      .collect();
    assert!(
      leftovers.is_empty(),
      "temp files must not linger: {leftovers:?}"
    );
  }

  #[test]
  fn the_seed_writes_a_relative_alternates_and_no_worktree() {
    // The two lines ADR 0011 legislates. A copied folder works because the
    // alternates travels with it, and would stop working if either an absolute
    // odb path or a `core.worktree` naming the old location crept back in.
    let tmp = tempfile::tempdir().unwrap();
    let git = tmp.path().join(".git");
    seed_git_dir(&SeedSpec {
      git_dir: &git,
      facts: &facts(Some("refs/heads/main")),
      index: None,
      preserve_local_head: false,
      workspace: None,
      instance_id: 0,
      track_upstream: true,
    })
    .unwrap();

    let alternates = std::fs::read_to_string(git.join("objects/info/alternates")).unwrap();
    assert_eq!(alternates, "../gfs/objects\n");
    let config = std::fs::read_to_string(git.join("config")).unwrap()
      + &std::fs::read_to_string(git.join(GFS_CONFIG)).unwrap();
    assert!(
      !config.contains("worktree"),
      "no location dependence:\n{config}"
    );
    assert!(config.contains("checkStat = minimal"));
  }

  #[test]
  fn a_branch_seed_produces_a_symbolic_head_and_a_tag_a_detached_one() {
    let tmp = tempfile::tempdir().unwrap();
    let git = tmp.path().join("a/.git");
    seed_git_dir(&SeedSpec {
      git_dir: &git,
      facts: &facts(Some("refs/heads/main")),
      index: None,
      preserve_local_head: false,
      workspace: None,
      instance_id: 0,
      track_upstream: true,
    })
    .unwrap();
    assert_eq!(
      std::fs::read_to_string(git.join("HEAD")).unwrap(),
      "ref: refs/heads/main\n"
    );
    assert_eq!(
      local_head(&git).unwrap(),
      "ab".repeat(20),
      "the branch ref names the pinned commit"
    );

    let detached = tmp.path().join("b/.git");
    seed_git_dir(&SeedSpec {
      git_dir: &detached,
      facts: &facts(Some("refs/tags/v1")),
      index: None,
      preserve_local_head: false,
      workspace: None,
      instance_id: 0,
      track_upstream: true,
    })
    .unwrap();
    assert_eq!(
      std::fs::read_to_string(detached.join("HEAD")).unwrap(),
      format!("{}\n", "ab".repeat(20))
    );
  }

  #[test]
  fn a_preserving_seed_leaves_the_moved_head_and_refreshes_everything_else() {
    // The adoption path: local commits moved the branch ref past the seed, and
    // a re-seed at their base must not move it back — while the config and
    // `gfs.json` (endpoints, mount id, generation) are still rewritten.
    let tmp = tempfile::tempdir().unwrap();
    let git = tmp.path().join(".git");
    seed_git_dir(&SeedSpec {
      git_dir: &git,
      facts: &facts(Some("refs/heads/main")),
      index: None,
      preserve_local_head: false,
      workspace: None,
      instance_id: 0,
      track_upstream: true,
    })
    .unwrap();
    let local = "cd".repeat(20);
    std::fs::write(git.join("refs/heads/main"), format!("{local}\n")).unwrap();

    seed_git_dir(&SeedSpec {
      git_dir: &git,
      facts: &facts(Some("refs/heads/main")),
      index: None,
      preserve_local_head: true,
      workspace: None,
      instance_id: 0,
      track_upstream: true,
    })
    .unwrap();
    assert_eq!(
      local_head(&git).unwrap(),
      local,
      "the local commit survives"
    );
    assert_eq!(
      seeded_commit(&git).unwrap(),
      "ab".repeat(20),
      "gfs.json still names the base the seed pinned"
    );
  }

  #[test]
  fn gfs_json_is_valid_json_naming_the_pinned_commit() {
    let bytes = gfs_json(&facts(Some("refs/heads/main")));
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
      value["commit"],
      "sha1:abababababababababababababababababababab"
    );
    assert_eq!(value["control_socket"], "/run/gfs/control.sock");
    // What `seeded_commit` reads back for the adoption guard.
    let tmp = tempfile::tempdir().unwrap();
    let git = tmp.path().join(".git");
    seed_git_dir(&SeedSpec {
      git_dir: &git,
      facts: &facts(None),
      index: None,
      preserve_local_head: false,
      workspace: None,
      instance_id: 0,
      track_upstream: true,
    })
    .unwrap();
    assert_eq!(seeded_commit(&git).unwrap(), "ab".repeat(20));
  }
}
