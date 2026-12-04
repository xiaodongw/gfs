//! Build a Git index file for a commit, with stat data a projection satisfies.
//!
//! ADR 0009's workspace has a real `.git` on local disk whose index the gateway
//! ships, because building it client-side would mean walking the whole tree
//! through the snapshot API — the metadata sweep GFS exists to avoid. The server
//! walks its local object database instead and produces the file once per
//! commit, shared by every mount of it.
//!
//! The stat fields are the entire point. `git status` compares each entry's
//! recorded stat data against `lstat` of the working tree, and the spike
//! measured what happens when they disagree: with real values from another
//! filesystem, every entry is stat-dirty and Git re-hashes the tree — 1 615 MiB
//! on the Linux kernel. So every entry here records:
//!
//! * `mtime = snapshot_time` — the deterministic per-commit time DESIGN.md
//!   section 8.2 makes every projected entry report, identical on every host;
//! * `size` — the blob's true size, which the projection also reports;
//! * `dev`, `ino`, `uid`, `gid`, `ctime` — zero, which is why the workspace
//!   config must set `core.checkStat=minimal` and `core.trustctime=false`;
//!   those settings exclude exactly these fields from the comparison.
//!
//! One racy-clean subtlety: Git distrusts any entry whose mtime is not older
//! than the index file's own mtime, and re-hashes it. `snapshot_time` is
//! clamped below the commit's first-seen time (ADR 0006), and the index file is
//! written at mount time, so every entry is safely in the past.
//!
//! Format: built as index version 2, the format every check below is written
//! against, and re-encoded as version 4 by [`to_v4`] when a workspace's
//! `.git/index` is written, because version 4 is a third smaller on a monorepo
//! and Git never upgrades an index it did not create.
//!
//! One extension is written: `TREE`, the cache tree. Without it Git cannot know
//! that any directory is unchanged, so the *first* `git commit` in a workspace
//! re-derives every tree in the repository and writes each one out — measured at
//! 8.06 s and 3 254 loose objects on django, 12.34 s and 4 299 on vscode, for a
//! five-file change. With it, the same commits cost 0.10 s / 15 objects and
//! 0.206 s / 25. Git only paid that once per workspace, because it persists the
//! cache tree it was forced to build; a workspace's first commit is exactly the
//! one that matters here.
//!
//! The cache tree is safe to ship precisely because the index is generated from
//! a commit: every directory in it is unmodified by construction, so no node is
//! ever invalid. Git *trusts* a well-formed cache tree — a wrong OID or entry
//! count produces a wrong commit tree with no error — which is why both come
//! from the same walk that produces the entries, and why `write_index_v2` checks
//! their arithmetic against the entries it was handed.

use gfs_types::error::{ErrorCode, GfsError};
use gfs_types::{HashAlgorithm, ObjectId, Timestamp};
use sha1::{Digest, Sha1};

/// One index entry, in the order the walk yields them.
#[derive(Debug, Clone)]
pub struct IndexEntry {
  /// Repository-relative path, no leading slash.
  pub path: Vec<u8>,
  /// The Git tree mode: `0o100644`, `0o100755`, `0o120000`, or `0o160000`.
  pub mode: u32,
  pub oid: ObjectId,
  pub size: u64,
}

/// One directory of the `TREE` extension: the tree object it hashes to, how many
/// index entries it covers, and its subdirectories.
///
/// A gitlink is *not* a node here. It is one index entry in its parent, and the
/// tree it names lives in another repository — which is also why the walk that
/// builds this never recurses into one.
#[derive(Debug, Clone)]
pub struct CacheTree {
  /// The path component, empty for the root.
  pub name: Vec<u8>,
  /// The tree object this directory hashes to.
  pub oid: ObjectId,
  /// Index entries covered, counted recursively.
  pub entries: u32,
  /// Direct subdirectories. `write_index_v2` sorts these.
  pub children: Vec<CacheTree>,
}

/// Git's `subtree_name_cmp`: shorter names first, then bytes.
///
/// This is *not* the order the enclosing tree lists them in — a Git tree sorts a
/// directory as though its name ended in `/`, so `a-b` precedes `a` there and
/// follows it here. The corpus hits the difference (vscode's `extensions/`
/// among others), so the walk's order cannot be reused.
fn subtree_name_cmp(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
  a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

fn write_cache_tree(out: &mut Vec<u8>, node: &CacheTree) -> Result<(), GfsError> {
  out.extend_from_slice(&node.name);
  out.push(0);
  out.extend_from_slice(node.entries.to_string().as_bytes());
  out.push(b' ');
  out.extend_from_slice(node.children.len().to_string().as_bytes());
  out.push(b'\n');
  if node.oid.algorithm() != HashAlgorithm::Sha1 {
    return Err(GfsError::new(
      ErrorCode::UnsupportedRepositoryFormat,
      "index v2 records SHA-1 object IDs (ADR 0001)",
    ));
  }
  out.extend_from_slice(node.oid.as_bytes());
  for child in &node.children {
    write_cache_tree(out, child)?;
  }
  Ok(())
}

/// Put every level in Git's order, and refuse a level that names a directory
/// twice.
fn sort_cache_tree(node: &mut CacheTree) -> Result<(), GfsError> {
  node
    .children
    .sort_by(|a, b| subtree_name_cmp(&a.name, &b.name));
  for pair in node.children.windows(2) {
    if subtree_name_cmp(&pair[0].name, &pair[1].name) != std::cmp::Ordering::Less {
      return Err(GfsError::internal(format!(
        "cache tree names the directory {:?} twice",
        String::from_utf8_lossy(&pair[0].name)
      )));
    }
  }
  for child in &mut node.children {
    sort_cache_tree(child)?;
  }
  Ok(())
}

/// Check every recorded entry count against the entries themselves.
///
/// Git trusts these numbers: a directory whose count is right is reused whole at
/// the next commit, and one whose count is wrong yields a wrong tree with no
/// diagnostic. Entries are sorted by path, so the ones under a directory are a
/// contiguous run and the true count is a range lookup — cheap enough to pay on
/// every index rather than trusting the walk.
fn verify_cache_tree(
  node: &CacheTree,
  prefix: &mut Vec<u8>,
  entries: &[IndexEntry],
) -> Result<(), GfsError> {
  let start = entries.partition_point(|e| e.path.as_slice() < prefix.as_slice());
  let covered = entries[start..]
    .iter()
    .take_while(|e| e.path.starts_with(prefix))
    .count();
  if covered != node.entries as usize {
    return Err(GfsError::internal(format!(
      "cache tree for {:?} claims {} entries but the index holds {}",
      String::from_utf8_lossy(prefix),
      node.entries,
      covered
    )));
  }
  for child in &node.children {
    let mark = prefix.len();
    prefix.extend_from_slice(&child.name);
    prefix.push(b'/');
    verify_cache_tree(child, prefix, entries)?;
    prefix.truncate(mark);
  }
  Ok(())
}

/// What seeding a workspace's caches needs to know about that workspace.
///
/// A fresh workspace's first `git status` pays for two things Git builds on
/// first run and persists afterwards: an `lstat` of every entry (no fsmonitor
/// state yet) and a `readdir` of every directory (no untracked cache yet). On
/// universe that is 14 s and 61 s through FUSE. Both describe the pristine
/// pin, which this index already describes, so the mount writes them itself.
#[derive(Debug)]
pub struct WorkspaceCaches<'a> {
  /// Git's untracked-cache ident: `Location <worktree>, system <sysname>`,
  /// with the worktree as Git resolves it (its realpath).
  pub ident: &'a str,
  /// The `dir_flags` Git will ask for: `status.showUntrackedFiles=all` asks
  /// for none, anything else for `SHOW_OTHER_DIRECTORIES|HIDE_EMPTY_DIRECTORIES`.
  pub dir_flags: u32,
  /// Blob IDs of `$GIT_DIR/info/exclude` and `core.excludesFile`, `None` when
  /// the file does not exist.
  pub info_exclude: Option<[u8; 20]>,
  pub excludes_file: Option<[u8; 20]>,
  /// The token the fsmonitor hook will next be asked about.
  pub fsmonitor_token: &'a str,
}

/// Git's `DIR_SHOW_OTHER_DIRECTORIES` (`dir.h`), set in `dir_flags` unless
/// `status.showUntrackedFiles=all`.
const DIR_SHOW_OTHER_DIRECTORIES: u32 = 1 << 1;

/// A directory with at most this many directories below it is recorded as a
/// leaf of the seeded untracked cache: no children, so Git never walks below
/// it until something there changes. That bounds the first status after a
/// change to one leaf's subtree. Measured on universe (406 122 directories,
/// local mount, release build), warm status / first status after a new file
/// under the largest leaf: 256 -> 47 834 records, 0.56 s / 1.33 s; 1 024 ->
/// 21 513 records, 0.47 s / 1.35 s; 4 096 -> 12 245 records, 0.42 s / 1.69 s.
/// The full cache was 1.93 s warm. 1 024 is within 0.05 s of the best warm
/// status while capping a first touch at ~1 000 `opendir`s, which matters
/// more where a listing is a round trip.
const UNTR_LEAF_DIRS: usize = 1024;

/// The index with the untracked cache (`UNTR`) and fsmonitor (`FSMN`)
/// extensions appended, as Git would have written them after one status of
/// the pristine pin. `None` for an index this did not write — anything but
/// SHA-1 version 2 without extended flags — which the caller seeds unchanged.
///
/// Why each piece is safe, read against Git's `dir.c` and `fsmonitor.c`:
///
/// * `FSMN` marks every entry valid under the given token. Git asks the hook
///   what changed since it; the daemon answers with every overlay path
///   stamped after it (every overlay change, for the seeded token), or `/`
///   for a token from another generation, which makes Git re-check everything.
/// * `UNTR` records directories as valid with no untracked entries. Git
///   trusts a valid directory without `lstat` only after a non-trivial
///   fsmonitor answer (`valid_cached_dir`), and then visits only the children
///   the record lists whose `recurse` bit is set (`read_cached_dir`); after a
///   `/` answer it compares each record's stat data, which is zero here, so
///   every recorded directory is re-read from disk, and with it everything
///   below.
/// * Not every directory is recorded. A directory with more than
///   [`UNTR_LEAF_DIRS`] directories below it lists its children; any other is
///   a valid leaf that lists none, so its subtree is never walked. Universe's
///   406k records cost 1.5 s of Git CPU per status; 21k cost 0.06 s. A leaf
///   is safe because of how Git takes a path the fsmonitor answer names
///   (`invalidate_one_component`): it creates the missing records on the way
///   (`lookup_untracked`, invalid and with `recurse` clear) and, when
///   `dir_flags` has `DIR_SHOW_OTHER_DIRECTORIES`, invalidates every
///   directory from the path's parent up to the root. The leaf is among them,
///   so Git opens it from disk, finds no record for its children, and reads
///   its whole subtree once, recording it; the siblings' records stay valid.
///   Every overlay path is named, so nothing untracked hides below a leaf.
/// * Without `DIR_SHOW_OTHER_DIRECTORIES` (`status.showUntrackedFiles=all`)
///   Git invalidates only the path's parent. A leaf two or more levels above
///   a new file stays valid, the record created below it has `recurse` clear,
///   so `read_cached_dir` skips it and `git status` would not show the file.
///   Worse, a command that refreshes and writes the index (`git add`) drops
///   records with `recurse` clear (`write_one_dir`) and advances the token,
///   so it would stay hidden. So for those flags every directory is recorded,
///   which is what Git itself builds.
/// * Each recorded directory's `.gitignore` blob ID, and the two global
///   exclude files', are compared with what is there now; a mismatch
///   invalidates rather than trusts. So a wrong guess anywhere below costs a
///   walk, never an answer.
pub fn with_workspace_caches(index: &[u8], caches: &WorkspaceCaches<'_>) -> Option<Vec<u8>> {
  const HASH: usize = 20;
  let extensions = workspace_cache_extensions(index, caches)?;
  let mut out = Vec::with_capacity(index.len() + extensions.len());
  out.extend_from_slice(&index[..index.len() - HASH]);
  out.extend_from_slice(&extensions);
  let digest = Sha1::digest(&out);
  out.extend_from_slice(&digest);
  Some(out)
}

/// The two extensions [`with_workspace_caches`] adds, encoded (signature,
/// length, body each), for a writer that appends them itself instead of
/// copying the whole index to do it: [`write_v4`]. `None` for an index this
/// module did not write.
pub fn workspace_cache_extensions(index: &[u8], caches: &WorkspaceCaches<'_>) -> Option<Vec<u8>> {
  const HASH: usize = 20;
  if index.len() < 12 + HASH || &index[..4] != b"DIRC" || index[4..8] != 2u32.to_be_bytes() {
    return None;
  }
  let count = u32::from_be_bytes(index[8..12].try_into().ok()?) as usize;

  // The directory tree, from the entries' paths. Index order is byte order of
  // whole paths, so everything under a directory is contiguous and one pass
  // with the chain of open directories builds the tree without a lookup.
  struct Dir {
    name: Vec<u8>,
    children: Vec<usize>,
    gitignore: Option<[u8; HASH]>,
  }
  let mut dirs = vec![Dir {
    name: Vec::new(),
    children: Vec::new(),
    gitignore: None,
  }];
  let mut open: Vec<usize> = Vec::new();
  let mut pos = 12;
  for _ in 0..count {
    let fixed = index.get(pos..pos + 62)?;
    let mode = u32::from_be_bytes(fixed[24..28].try_into().ok()?);
    let oid: [u8; HASH] = fixed[40..60].try_into().ok()?;
    let flags = u16::from_be_bytes(fixed[60..62].try_into().ok()?);
    if flags & 0x4000 != 0 {
      return None; // extended flags: not an index this wrote
    }
    let rest = index.get(pos + 62..)?;
    let len = match (flags & 0xFFF) as usize {
      0xFFF => rest.iter().position(|b| *b == 0)?,
      len => len,
    };
    let path = rest.get(..len)?;
    pos += (62 + len) / 8 * 8 + 8;

    let mut components: Vec<&[u8]> = path.split(|b| *b == b'/').collect();
    let file = components.pop()?;
    let kept = open
      .iter()
      .zip(&components)
      .take_while(|(dir, name)| dirs[**dir].name == **name)
      .count();
    open.truncate(kept);
    for name in &components[kept..] {
      let parent = open.last().copied().unwrap_or(0);
      let child = dirs.len();
      dirs.push(Dir {
        name: name.to_vec(),
        children: Vec::new(),
        gitignore: None,
      });
      dirs[parent].children.push(child);
      open.push(child);
    }
    if file == b".gitignore" && matches!(mode, 0o100644 | 0o100755) {
      dirs[open.last().copied().unwrap_or(0)].gitignore = Some(oid);
    }
  }
  // Siblings in plain byte order of their names: Git's `lookup_untracked`
  // binary-searches them with `strncmp`, and index order is not that order
  // (`a-b/` sorts before `a/` there).
  for dir in 0..dirs.len() {
    let mut children = std::mem::take(&mut dirs[dir].children);
    children.sort_by(|a, b| dirs[*a].name.cmp(&dirs[*b].name));
    dirs[dir].children = children;
  }
  if index.len() < pos + HASH {
    return None;
  }

  // Directories below each one. A child is always pushed after its parent,
  // so one pass from the end sees every child before its parent.
  let mut below = vec![0usize; dirs.len()];
  for dir in (0..dirs.len()).rev() {
    below[dir] = dirs[dir].children.iter().map(|c| 1 + below[*c]).sum();
  }
  let prune = caches.dir_flags & DIR_SHOW_OTHER_DIRECTORIES != 0;
  let recorded = |dir: usize| -> &[usize] {
    if prune && below[dir] <= UNTR_LEAF_DIRS {
      &[]
    } else {
      &dirs[dir].children
    }
  };

  // Depth-first, parents before children: the order Git writes and reads.
  let mut order = Vec::with_capacity(dirs.len());
  let mut stack = vec![0usize];
  while let Some(dir) = stack.pop() {
    order.push(dir);
    stack.extend(recorded(dir).iter().rev());
  }

  let mut untr = Vec::with_capacity(dirs.len() * 64);
  let mut ident = caches.ident.as_bytes().to_vec();
  ident.push(0); // Git stores the ident NUL-terminated and counts the NUL
  encode_varint(ident.len() as u64, &mut untr);
  untr.extend_from_slice(&ident);
  untr.extend_from_slice(&[0u8; 36 * 2]); // stat data of the two exclude files: unchecked
  untr.extend_from_slice(&caches.dir_flags.to_be_bytes());
  untr.extend_from_slice(&caches.info_exclude.unwrap_or([0; HASH]));
  untr.extend_from_slice(&caches.excludes_file.unwrap_or([0; HASH]));
  untr.extend_from_slice(b".gitignore\0");
  encode_varint(order.len() as u64, &mut untr);
  for &dir in &order {
    encode_varint(0, &mut untr); // untracked entries
    encode_varint(recorded(dir).len() as u64, &mut untr);
    untr.extend_from_slice(&dirs[dir].name);
    untr.push(0);
  }
  untr.extend_from_slice(&ewah(order.len(), |_| true)); // valid
  untr.extend_from_slice(&ewah(order.len(), |_| false)); // check-only
  untr.extend_from_slice(&ewah(order.len(), |i| dirs[order[i]].gitignore.is_some()));
  // Stat data per valid directory. Zero never matches a real directory, so a
  // run without a usable fsmonitor answer re-reads every one.
  untr.resize(untr.len() + 36 * order.len(), 0);
  for &dir in &order {
    if let Some(oid) = dirs[dir].gitignore {
      untr.extend_from_slice(&oid);
    }
  }
  untr.push(0);

  let mut fsmn = Vec::with_capacity(64);
  fsmn.extend_from_slice(&2u32.to_be_bytes());
  fsmn.extend_from_slice(caches.fsmonitor_token.as_bytes());
  fsmn.push(0);
  let dirty = ewah(count, |_| false);
  fsmn.extend_from_slice(&(dirty.len() as u32).to_be_bytes());
  fsmn.extend_from_slice(&dirty);

  let mut out = Vec::with_capacity(untr.len() + fsmn.len() + 16);
  for (signature, body) in [(b"UNTR", &untr), (b"FSMN", &fsmn)] {
    out.extend_from_slice(signature);
    out.extend_from_slice(&u32::try_from(body.len()).ok()?.to_be_bytes());
    out.extend_from_slice(body);
  }
  Some(out)
}

/// A version 2 index this module wrote, re-encoded as version 4 with the
/// all-zero trailer of `index.skipHash`: what Scalar's `feature.manyFiles`
/// makes Git write. `None` for anything else, which the caller writes as is.
///
/// Version 4 stores each path as the number of bytes to drop from the end of
/// the previous one plus the new suffix, with no padding. Measured on
/// universe (1.39M entries): 248 MB to 154 MB, reading it 0.30 s to 0.27 s
/// per command. Git keeps whatever version an index already has -- the
/// `index.version` setting applies only to an index Git creates -- so the
/// seed has to write v4 itself for any of that to arrive. The zero trailer
/// is what Git writes under `index.skipHash` (seeded in `gfs/config`), and it
/// spares this function a SHA-1 over the whole file; Git does not verify the
/// trailer on read, and gitstatusd's libgit2 accepts it (checked against
/// gitstatusd v1.5.4). Extensions are copied unchanged: none of them depends
/// on the path encoding.
pub fn to_v4(index: &[u8]) -> Option<Vec<u8>> {
  let mut out = Vec::with_capacity(index.len());
  match write_v4(index, &[], &mut out) {
    Ok(true) => Some(out),
    _ => None,
  }
}

/// [`to_v4`] into a writer, with `extensions` (encoded, as
/// [`workspace_cache_extensions`] returns them) appended after the index's
/// own: the seed writes a 200 MB index this way without holding a second
/// and third copy of it. `Ok(false)`, with nothing written, for an index
/// this module did not write.
pub fn write_v4(
  index: &[u8],
  extensions: &[u8],
  out: &mut impl std::io::Write,
) -> std::io::Result<bool> {
  const HASH: usize = 20;
  // Every entry checked before a byte is written, so a refusal leaves the
  // writer untouched for the caller's fallback.
  let Some((count, entries_end)) = v4_entries_end(index) else {
    return Ok(false);
  };
  out.write_all(b"DIRC")?;
  out.write_all(&4u32.to_be_bytes())?;
  out.write_all(&count.to_be_bytes())?;
  let mut previous: &[u8] = &[];
  let mut pos = 12;
  let mut varint = Vec::with_capacity(10);
  for _ in 0..count {
    let fixed = &index[pos..pos + 62];
    let flags = u16::from_be_bytes([fixed[60], fixed[61]]);
    let rest = &index[pos + 62..];
    let len = match (flags & 0xFFF) as usize {
      0xFFF => rest.iter().position(|b| *b == 0).unwrap_or(0),
      len => len,
    };
    let path = &rest[..len];
    pos += (62 + len) / 8 * 8 + 8;

    let common = previous
      .iter()
      .zip(path)
      .take_while(|(a, b)| a == b)
      .count();
    out.write_all(fixed)?;
    varint.clear();
    encode_varint((previous.len() - common) as u64, &mut varint);
    out.write_all(&varint)?;
    out.write_all(&path[common..])?;
    out.write_all(&[0])?;
    previous = path;
  }
  debug_assert_eq!(pos, entries_end);
  out.write_all(&index[entries_end..index.len() - HASH])?;
  out.write_all(extensions)?;
  out.write_all(&[0u8; HASH])?;
  Ok(true)
}

/// The entry count and where the entries of a version 2 index this module
/// wrote end; `None` for anything else.
fn v4_entries_end(index: &[u8]) -> Option<(u32, usize)> {
  const HASH: usize = 20;
  if index.len() < 12 + HASH || &index[..4] != b"DIRC" || index[4..8] != 2u32.to_be_bytes() {
    return None;
  }
  let count = u32::from_be_bytes(index[8..12].try_into().ok()?);
  let mut pos = 12;
  for _ in 0..count {
    let fixed = index.get(pos..pos + 62)?;
    let flags = u16::from_be_bytes(fixed[60..62].try_into().ok()?);
    if flags & 0x4000 != 0 {
      return None; // extended flags: not an index this wrote
    }
    let rest = index.get(pos + 62..)?;
    let len = match (flags & 0xFFF) as usize {
      0xFFF => rest.iter().position(|b| *b == 0)?,
      len => len,
    };
    rest.get(..len)?;
    pos += (62 + len) / 8 * 8 + 8;
  }
  (pos <= index.len() - HASH).then_some((count, pos))
}

/// The first path whose staged state differs between two index files, `None`
/// when they stage the same thing.
///
/// Compares what `git diff --cached` would: path, stage, mode, and object ID,
/// plus intent-to-add (`git add -N`), which stages an empty placeholder. Stat
/// data, assume-unchanged and skip-worktree bits, and every extension are
/// ignored -- `git status` rewrites those without staging anything. Reads
/// versions 2 to 4, since Git keeps whatever version the file already has and
/// `index.version` or `feature.manyFiles` can move it.
pub fn first_staged_difference(a: &[u8], b: &[u8]) -> Result<Option<Vec<u8>>, GfsError> {
  let mut a = EntryCursor::new(a)?;
  let mut b = EntryCursor::new(b)?;
  loop {
    match (a.next()?, b.next()?) {
      (None, None) => return Ok(None),
      (Some(_), None) => return Ok(Some(a.path.clone())),
      (None, Some(_)) => return Ok(Some(b.path.clone())),
      (Some(left), Some(right)) => {
        if left != right || a.path != b.path {
          let first = if a.path <= b.path { &a.path } else { &b.path };
          return Ok(Some(first.clone()));
        }
      }
    }
  }
}

/// The tree the index stages, when Git has recorded it: the root of a valid
/// cache tree (`TREE`), with no conflict or intent-to-add entries, which the
/// cache tree does not describe. `None` means unknown, not "differs".
///
/// Git invalidates the cache tree along every path whose entry it changes and
/// `git commit` rebuilds it, so right after a commit this is the commit's
/// tree, and an index whose root still equals `HEAD^{tree}` stages nothing --
/// without building an index for `HEAD` to compare with.
pub fn staged_tree(index: &[u8]) -> Result<Option<[u8; 20]>, GfsError> {
  let mut cursor = EntryCursor::new(index)?;
  while let Some((stage, _, _, intent_to_add)) = cursor.next()? {
    if stage != 0 || intent_to_add {
      return Ok(None);
    }
  }
  let mut pos = cursor.pos;
  // Extensions until the trailing checksum: a signature, a length, a body.
  while pos + 8 + 20 <= index.len() {
    let signature = &index[pos..pos + 4];
    let len = u32::from_be_bytes(index[pos + 4..pos + 8].try_into().expect("4 bytes")) as usize;
    let body = index.get(pos + 8..pos + 8 + len).ok_or_else(|| {
      GfsError::new(ErrorCode::FailedPrecondition, "the index is truncated")
    })?;
    if signature == b"TREE" {
      // The root first: an empty path, NUL, "<entry count> <subtrees>\n",
      // and the tree ID only when the count is not -1 (invalid).
      let Some(rest) = body.strip_prefix(b"\0") else {
        return Ok(None);
      };
      let Some(line_end) = rest.iter().position(|b| *b == b'\n') else {
        return Ok(None);
      };
      let count = std::str::from_utf8(&rest[..line_end])
        .ok()
        .and_then(|line| line.split(' ').next())
        .and_then(|count| count.parse::<i64>().ok());
      return Ok(match count {
        Some(count) if count >= 0 => rest
          .get(line_end + 1..line_end + 21)
          .and_then(|oid| oid.try_into().ok()),
        _ => None,
      });
    }
    pos += 8 + len;
  }
  Ok(None)
}

/// What an entry stages, apart from its path: stage, mode, object ID, and
/// whether it is intent-to-add.
type Staged = (u16, u32, [u8; 20], bool);

/// Walks an index file's entries in order, keeping the current path (version
/// 4 compresses each path against the one before it).
struct EntryCursor<'a> {
  bytes: &'a [u8],
  version: u32,
  remaining: usize,
  pos: usize,
  path: Vec<u8>,
}

impl<'a> EntryCursor<'a> {
  fn new(bytes: &'a [u8]) -> Result<Self, GfsError> {
    let malformed = || GfsError::new(ErrorCode::FailedPrecondition, "the index is not a Git index");
    if bytes.len() < 12 || &bytes[..4] != b"DIRC" {
      return Err(malformed());
    }
    let version = u32::from_be_bytes(bytes[4..8].try_into().map_err(|_| malformed())?);
    if !(2..=4).contains(&version) {
      return Err(GfsError::new(
        ErrorCode::FailedPrecondition,
        format!("index version {version} is not supported"),
      ));
    }
    let remaining = u32::from_be_bytes(bytes[8..12].try_into().map_err(|_| malformed())?) as usize;
    Ok(EntryCursor {
      bytes,
      version,
      remaining,
      pos: 12,
      path: Vec::new(),
    })
  }

  fn next(&mut self) -> Result<Option<Staged>, GfsError> {
    if self.remaining == 0 {
      return Ok(None);
    }
    self.remaining -= 1;
    let truncated = || GfsError::new(ErrorCode::FailedPrecondition, "the index is truncated");
    let start = self.pos;
    let fixed = self.bytes.get(start..start + 62).ok_or_else(truncated)?;
    let mode = u32::from_be_bytes(fixed[24..28].try_into().expect("4 bytes"));
    let oid: [u8; 20] = fixed[40..60].try_into().expect("20 bytes");
    let flags = u16::from_be_bytes(fixed[60..62].try_into().expect("2 bytes"));
    let mut pos = start + 62;
    let mut intent_to_add = false;
    if flags & 0x4000 != 0 {
      let extended = self.bytes.get(pos..pos + 2).ok_or_else(truncated)?;
      intent_to_add = u16::from_be_bytes(extended.try_into().expect("2 bytes")) & 0x2000 != 0;
      pos += 2;
    }
    let stage = (flags >> 12) & 3;
    if self.version == 4 {
      // A varint of bytes to drop from the previous path, then the rest,
      // NUL-terminated, with no padding.
      let mut strip = 0usize;
      loop {
        let byte = *self.bytes.get(pos).ok_or_else(truncated)?;
        pos += 1;
        strip = (strip << 7) | (byte & 127) as usize;
        if byte & 128 == 0 {
          break;
        }
        strip += 1;
      }
      let rest = self.bytes.get(pos..).ok_or_else(truncated)?;
      let len = rest.iter().position(|b| *b == 0).ok_or_else(truncated)?;
      let keep = self.path.len().checked_sub(strip).ok_or_else(truncated)?;
      self.path.truncate(keep);
      self.path.extend_from_slice(&rest[..len]);
      self.pos = pos + len + 1;
    } else {
      let rest = self.bytes.get(pos..).ok_or_else(truncated)?;
      let len = match (flags & 0xFFF) as usize {
        0xFFF => rest.iter().position(|b| *b == 0).ok_or_else(truncated)?,
        len => len,
      };
      self.path.clear();
      self.path.extend_from_slice(rest.get(..len).ok_or_else(truncated)?);
      // Padded with one to eight NULs to a multiple of eight from the start.
      self.pos = start + (pos - start + len) / 8 * 8 + 8;
    }
    Ok(Some((stage, mode, oid, intent_to_add)))
  }
}

/// The blob ID Git gives `content`, as `git hash-object` would.
pub fn blob_id(content: &[u8]) -> [u8; 20] {
  let mut hasher = Sha1::new();
  hasher.update(format!("blob {}\0", content.len()).as_bytes());
  hasher.update(content);
  hasher.finalize().into()
}

/// Git's `encode_varint` (varint.c): big-endian base-128 where each
/// continuation also subtracts one, so every value has one encoding.
fn encode_varint(mut value: u64, out: &mut Vec<u8>) {
  let mut buf = [0u8; 16];
  let mut pos = buf.len() - 1;
  buf[pos] = (value & 127) as u8;
  loop {
    value >>= 7;
    if value == 0 {
      break;
    }
    value -= 1;
    pos -= 1;
    buf[pos] = 128 | (value & 127) as u8;
  }
  out.extend_from_slice(&buf[pos..]);
}

/// A serialized EWAH bitmap of `bits` bits (ewah/ewah_io.c): bit count, word
/// count, the words, then the index of the last run-length word. Runs of
/// all-zero or all-one words collapse into the run-length word before a
/// stretch of literal words; bit 0 of a run-length word is the run's bit,
/// bits 1-32 its length, bits 33-63 how many literal words follow.
fn ewah(bits: usize, set: impl Fn(usize) -> bool) -> Vec<u8> {
  const MAX_RUN: usize = (1 << 32) - 1;
  const MAX_LITERALS: usize = (1 << 31) - 1;
  let mut plain = vec![0u64; bits.div_ceil(64)];
  for bit in (0..bits).filter(|&b| set(b)) {
    plain[bit / 64] |= 1 << (bit % 64);
  }
  let mut words: Vec<u64> = Vec::new();
  let mut last_rlw = 0usize;
  let mut i = 0;
  while i < plain.len() || words.is_empty() {
    let (run_bit, mut run) = match plain.get(i) {
      Some(&0) => (0u64, 0usize),
      Some(&u64::MAX) => (1, 0),
      _ => (0, 0),
    };
    while run < MAX_RUN && plain.get(i) == Some(&if run_bit == 1 { u64::MAX } else { 0 }) {
      run += 1;
      i += 1;
    }
    let start = i;
    while i < plain.len() && i - start < MAX_LITERALS && plain[i] != 0 && plain[i] != u64::MAX {
      i += 1;
    }
    last_rlw = words.len();
    words.push(run_bit | (run as u64) << 1 | ((i - start) as u64) << 33);
    words.extend_from_slice(&plain[start..i]);
  }
  let mut out = Vec::with_capacity(12 + words.len() * 8);
  out.extend_from_slice(&(bits as u32).to_be_bytes());
  out.extend_from_slice(&(words.len() as u32).to_be_bytes());
  for word in &words {
    out.extend_from_slice(&word.to_be_bytes());
  }
  out.extend_from_slice(&(last_rlw as u32).to_be_bytes());
  out
}

/// Serialize entries into a version-2 index file, with an optional cache tree.
///
/// Entries must arrive in Git's index order: byte-wise by path. The tree walk
/// that produces them yields exactly that order, and this asserts it rather than
/// sorting, because a mis-ordered index is silently misread by Git — entries
/// after the first inversion are simply not found.
pub fn write_index_v2(
  entries: &[IndexEntry],
  snapshot_time: Timestamp,
  cache_tree: Option<CacheTree>,
) -> Result<Vec<u8>, GfsError> {
  let mut out = Vec::with_capacity(entries.len() * 80 + 32);
  out.extend_from_slice(b"DIRC");
  out.extend_from_slice(&2u32.to_be_bytes());
  let count = u32::try_from(entries.len())
    .map_err(|_| GfsError::new(ErrorCode::ResourceLimit, "too many entries for an index"))?;
  out.extend_from_slice(&count.to_be_bytes());

  // Truncation to u32 is the index format's own: seconds wrap in 2106, and
  // nanoseconds always fit.
  let secs = snapshot_time.secs as u32;
  let nanos = snapshot_time.nanos;

  let mut previous: Option<&[u8]> = None;
  for entry in entries {
    if let Some(prev) = previous {
      if prev >= entry.path.as_slice() {
        return Err(GfsError::internal(format!(
          "index entries out of order: {:?} then {:?}",
          String::from_utf8_lossy(prev),
          String::from_utf8_lossy(&entry.path)
        )));
      }
    }
    previous = Some(entry.path.as_slice());

    if entry.oid.algorithm() != HashAlgorithm::Sha1 {
      return Err(GfsError::new(
        ErrorCode::UnsupportedRepositoryFormat,
        "index v2 records SHA-1 object IDs (ADR 0001)",
      ));
    }

    let start = out.len();
    out.extend_from_slice(&secs.to_be_bytes()); // ctime seconds
    out.extend_from_slice(&nanos.to_be_bytes()); // ctime nanoseconds
    out.extend_from_slice(&secs.to_be_bytes()); // mtime seconds
    out.extend_from_slice(&nanos.to_be_bytes()); // mtime nanoseconds
    out.extend_from_slice(&0u32.to_be_bytes()); // dev  -- excluded by checkStat=minimal
    out.extend_from_slice(&0u32.to_be_bytes()); // ino  -- excluded by checkStat=minimal
    out.extend_from_slice(&entry.mode.to_be_bytes());
    out.extend_from_slice(&0u32.to_be_bytes()); // uid  -- excluded by checkStat=minimal
    out.extend_from_slice(&0u32.to_be_bytes()); // gid  -- excluded by checkStat=minimal
                                                // A >4 GiB file's size wraps; Git handles that by re-hashing on match
                                                // failure, which is the correct degradation for a case the corpus does not
                                                // contain.
    out.extend_from_slice(&(entry.size as u32).to_be_bytes());
    out.extend_from_slice(entry.oid.as_bytes());
    let name_len = entry.path.len().min(0xFFF) as u16;
    out.extend_from_slice(&name_len.to_be_bytes()); // flags: no assume-valid, stage 0
    out.extend_from_slice(&entry.path);
    // Pad with NULs until the entry length is a multiple of 8, always at least
    // one NUL so the path is terminated.
    let entry_len = out.len() - start;
    let padded = (entry_len / 8 + 1) * 8;
    out.resize(start + padded, 0);
  }

  if let Some(mut root) = cache_tree {
    sort_cache_tree(&mut root)?;
    verify_cache_tree(&root, &mut Vec::new(), entries)?;
    let mut body = Vec::with_capacity(root.entries as usize * 8);
    write_cache_tree(&mut body, &root)?;
    let size = u32::try_from(body.len()).map_err(|_| {
      GfsError::new(
        ErrorCode::ResourceLimit,
        "cache tree is too large to record",
      )
    })?;
    out.extend_from_slice(b"TREE");
    out.extend_from_slice(&size.to_be_bytes());
    out.extend_from_slice(&body);
  }

  let digest = Sha1::digest(&out);
  out.extend_from_slice(&digest);
  Ok(out)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn ts(secs: i64) -> Timestamp {
    Timestamp { secs, nanos: 0 }
  }

  fn entry(path: &str, mode: u32, size: u64) -> IndexEntry {
    IndexEntry {
      path: path.as_bytes().to_vec(),
      mode,
      oid: ObjectId::from_raw(HashAlgorithm::Sha1, &[7u8; 20]).unwrap(),
      size,
    }
  }

  #[test]
  fn the_header_counts_and_the_trailer_hashes() {
    let bytes = write_index_v2(&[entry("a.txt", 0o100644, 3)], ts(1_600_000_000), None).unwrap();
    assert_eq!(&bytes[0..4], b"DIRC");
    assert_eq!(u32::from_be_bytes(bytes[4..8].try_into().unwrap()), 2);
    assert_eq!(u32::from_be_bytes(bytes[8..12].try_into().unwrap()), 1);
    let body = &bytes[..bytes.len() - 20];
    let trailer = &bytes[bytes.len() - 20..];
    assert_eq!(trailer, Sha1::digest(body).as_slice());
  }

  #[test]
  fn out_of_order_entries_are_refused_not_silently_misread() {
    // Git binary-searches the index, so entries after an inversion are simply
    // not found -- a quiet lie. Refusing loudly is the only safe behaviour.
    let err = write_index_v2(
      &[entry("b.txt", 0o100644, 1), entry("a.txt", 0o100644, 1)],
      ts(1_600_000_000),
      None,
    )
    .unwrap_err();
    assert!(format!("{err}").contains("out of order"), "{err}");
  }
}
