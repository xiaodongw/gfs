//! A commit's whole tree in one immutable buffer: every directory, every
//! entry's name, mode, object id and size, sorted for lookup.
//!
//! Local mode answers every metadata question about its pinned commit -- a
//! directory's children, one name's entry, a file's size -- from this, with
//! no libgit2 call, no lock, and no allocation beyond the answer. It replaces
//! a per-directory path that decoded the tree and read an object header per
//! blob through libgit2 (which serializes pack access process-wide), behind a
//! listing cache of 32 768 directories that a walk of a 518 k-directory
//! monorepo kept missing: `readdir` cost 430 us and `lookup` 96 us in a Bazel
//! build of universe.
//!
//! # Where it comes from
//!
//! The commit's index, which a mount builds (or reads from its cache) anyway:
//! it holds every file's path, mode, object id and size, sorted by path, and
//! its `TREE` extension holds every directory's tree id. One pass over it
//! builds this. The result is cached per commit beside the index and mapped
//! read-only, so its pages are page cache shared by every mount of the
//! commit, not daemon heap.
//!
//! # What the index cannot say
//!
//! * Sizes are 32 bits: a blob of 4 GiB or more is recorded modulo 2^32, and
//!   so is its size here. Git does not handle such blobs either.
//! * An empty tree has no index entries, so a commit that records one shows
//!   no directory for it here; Git does not create such trees, and a `TREE`
//!   extension naming a directory the entries lack fails the build, which
//!   leaves the mount on libgit2 rather than wrong.
//!
//! # Layout
//!
//! A header, the directories (16 bytes each: first entry, entry count,
//! parent, the entry naming it), the entries (40 bytes each, a directory's
//! contiguous and sorted by name bytes), the names (each symlink's target
//! right after its name), and a SHA-1 of everything before it, verified when
//! the file is opened. Every read is bounds-checked as well.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use gfs_types::error::{ErrorCode, GfsError};
use gfs_types::{mode, BytePath, EntryKind, HashAlgorithm, ObjectId, TreeEntryInfo};
use sha1::{Digest, Sha1};

const MAGIC: &[u8; 8] = b"GFSSNAP1";
const HEADER: usize = 64;
const DIR: usize = 16;
const ENTRY: usize = 40;
const NONE: u32 = u32::MAX;
/// A symlink whose target could not be read when the snapshot was built.
const TARGET_UNKNOWN: u16 = u16::MAX;

enum Bytes {
  Map(memmap2::Mmap),
  Heap(Vec<u8>),
}

impl std::ops::Deref for Bytes {
  type Target = [u8];
  fn deref(&self) -> &[u8] {
    match self {
      Bytes::Map(map) => map,
      Bytes::Heap(vec) => vec,
    }
  }
}

/// One commit's tree. See the module docs.
pub struct TreeSnapshot {
  bytes: Bytes,
  dirs: u32,
  entries: u32,
  entries_at: usize,
  names_at: usize,
  names_end: usize,
  root: [u8; 20],
}

impl std::fmt::Debug for TreeSnapshot {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("TreeSnapshot")
      .field("dirs", &self.dirs)
      .field("entries", &self.entries)
      .field("bytes", &self.bytes.len())
      .finish()
  }
}

/// One entry, borrowed from the snapshot.
#[derive(Clone, Copy, Debug)]
pub struct EntryRef<'a> {
  pub name: &'a [u8],
  pub mode: u32,
  pub size: u64,
  pub oid: &'a [u8; 20],
  /// The directory this entry is, for a directory.
  pub dir: Option<u32>,
  /// A symlink's target; `None` for anything else, and for a symlink whose
  /// blob could not be read when the snapshot was built.
  pub symlink_target: Option<&'a [u8]>,
}

impl EntryRef<'_> {
  pub fn kind(&self) -> EntryKind {
    EntryKind::from_mode(self.mode)
  }

  /// The API entry for this one, at `path`: what libgit2's listing reports
  /// for the same entry.
  pub fn info(&self, path: BytePath) -> TreeEntryInfo {
    TreeEntryInfo {
      path,
      kind: self.kind(),
      mode: self.mode,
      oid: ObjectId::from_raw(HashAlgorithm::Sha1, self.oid).expect("20 bytes"),
      size: self.size,
      symlink_target: self.symlink_target.map(<[u8]>::to_vec),
      blob_ticket: None,
    }
  }
}

fn u16_at(b: &[u8], at: usize) -> u16 {
  b.get(at..at + 2)
    .map(|s| u16::from_le_bytes([s[0], s[1]]))
    .unwrap_or(0)
}

fn u32_at(b: &[u8], at: usize) -> u32 {
  b.get(at..at + 4)
    .map(|s| u32::from_le_bytes(s.try_into().expect("4 bytes")))
    .unwrap_or(NONE)
}

fn u64_at(b: &[u8], at: usize) -> u64 {
  b.get(at..at + 8)
    .map(|s| u64::from_le_bytes(s.try_into().expect("8 bytes")))
    .unwrap_or(0)
}

fn malformed(what: &str) -> GfsError {
  GfsError::new(
    ErrorCode::FailedPrecondition,
    format!("tree snapshot: {what}"),
  )
}

impl TreeSnapshot {
  fn from_bytes(bytes: Bytes) -> Result<TreeSnapshot, GfsError> {
    let b: &[u8] = &bytes;
    if b.len() < HEADER + 20 || &b[..8] != MAGIC {
      return Err(malformed("not a snapshot"));
    }
    let dirs = u32_at(b, 8);
    let entries = u32_at(b, 12);
    let names_len = u64_at(b, 16) as usize;
    let root: [u8; 20] = b[24..44].try_into().expect("20 bytes");
    let entries_at = HEADER + dirs as usize * DIR;
    let names_at = entries_at + entries as usize * ENTRY;
    let names_end = names_at
      .checked_add(names_len)
      .ok_or_else(|| malformed("its counts overflow"))?;
    if names_end.checked_add(20) != Some(b.len()) {
      return Err(malformed("its length does not match its counts"));
    }
    let (body, trailer) = b.split_at(names_end);
    if Sha1::digest(body).as_slice() != trailer {
      return Err(malformed("its checksum does not match"));
    }
    if dirs == 0 {
      return Err(malformed("no root directory"));
    }
    Ok(TreeSnapshot {
      bytes,
      dirs,
      entries,
      entries_at,
      names_at,
      names_end,
      root,
    })
  }

  /// Map a cached snapshot, verified.
  pub fn open(path: &Path) -> Result<TreeSnapshot, GfsError> {
    let file = std::fs::File::open(path)
      .map_err(|e| GfsError::new(ErrorCode::NotFound, format!("no snapshot: {e}")))?;
    // SAFETY: a snapshot file is only ever replaced by rename and removed by
    // unlink, never written or truncated in place, so the mapped bytes cannot
    // change under the mapping; every read is bounds-checked regardless.
    #[allow(unsafe_code)]
    let map = unsafe { memmap2::Mmap::map(&file) }
      .map_err(|e| GfsError::internal(format!("mapping a snapshot: {e}")))?;
    TreeSnapshot::from_bytes(Bytes::Map(map))
  }

  /// A snapshot held in memory, for when it could not be written to disk.
  pub fn from_vec(bytes: Vec<u8>) -> Result<TreeSnapshot, GfsError> {
    TreeSnapshot::from_bytes(Bytes::Heap(bytes))
  }

  pub fn len_bytes(&self) -> usize {
    self.bytes.len()
  }

  pub fn entry_count(&self) -> u32 {
    self.entries
  }

  pub fn dir_count(&self) -> u32 {
    self.dirs
  }

  /// The root directory's entry: what libgit2 reports for the empty path.
  pub fn root_info(&self) -> TreeEntryInfo {
    TreeEntryInfo {
      path: BytePath::root(),
      kind: EntryKind::Directory,
      mode: mode::DIRECTORY,
      oid: ObjectId::from_raw(HashAlgorithm::Sha1, &self.root).expect("20 bytes"),
      size: 0,
      symlink_target: None,
      blob_ticket: None,
    }
  }

  /// The entries of a directory, as a range of entry numbers.
  pub fn children(&self, dir: u32) -> std::ops::Range<u32> {
    if dir >= self.dirs {
      return 0..0;
    }
    let at = HEADER + dir as usize * DIR;
    let (first, count) = (u32_at(&self.bytes, at), u32_at(&self.bytes, at + 4));
    let end = first.saturating_add(count).min(self.entries);
    first.min(end)..end
  }

  pub fn entry(&self, entry: u32) -> EntryRef<'_> {
    let b: &[u8] = &self.bytes;
    let at = self.entries_at + entry as usize * ENTRY;
    let rec = match b.get(at..at + ENTRY) {
      Some(rec) if entry < self.entries => rec,
      _ => &[0u8; ENTRY],
    };
    let name_off = u32_at(rec, 0) as usize;
    let name_len = u16_at(rec, 4) as usize;
    let target_len = u16_at(rec, 6);
    let mode = u32_at(rec, 8);
    let dir = u32_at(rec, 12);
    let size = u32_at(rec, 16);
    let oid: &[u8; 20] = rec[20..40].try_into().expect("20 bytes");
    let names = &b[self.names_at..self.names_end];
    let name = names.get(name_off..name_off + name_len).unwrap_or(&[]);
    let symlink_target = (mode == mode::SYMLINK && target_len != TARGET_UNKNOWN).then(|| {
      let start = name_off + name_len;
      names.get(start..start + target_len as usize).unwrap_or(&[])
    });
    EntryRef {
      name,
      mode,
      size: u64::from(size),
      oid,
      dir: (dir != NONE).then_some(dir),
      symlink_target,
    }
  }

  /// The entry called `name` in `dir`.
  pub fn find(&self, dir: u32, name: &[u8]) -> Option<u32> {
    let range = self.children(dir);
    let (mut lo, mut hi) = (range.start, range.end);
    while lo < hi {
      let mid = lo + (hi - lo) / 2;
      match self.entry(mid).name.cmp(name) {
        std::cmp::Ordering::Less => lo = mid + 1,
        std::cmp::Ordering::Greater => hi = mid,
        std::cmp::Ordering::Equal => return Some(mid),
      }
    }
    None
  }

  /// The entry at a repository-relative path. `None` for the empty path (the
  /// root, which no directory names; see [`TreeSnapshot::root_info`]), and
  /// for a path that does not exist.
  pub fn entry_at(&self, path: &[u8]) -> Option<u32> {
    if path.is_empty() {
      return None;
    }
    let mut dir = 0;
    let mut components = path.split(|b| *b == b'/').peekable();
    while let Some(component) = components.next() {
      let entry = self.find(dir, component)?;
      if components.peek().is_none() {
        return Some(entry);
      }
      dir = self.entry(entry).dir?;
    }
    None
  }

  /// The API entry at a path, root included.
  pub fn info_at(&self, path: &BytePath) -> Option<TreeEntryInfo> {
    if path.is_empty() {
      return Some(self.root_info());
    }
    let entry = self.entry_at(path.as_bytes())?;
    Some(self.entry(entry).info(path.clone()))
  }

  /// What listing the directory at `path` means: its entry range; nothing
  /// for a gitlink (a submodule lists empty, as libgit2's listing has it);
  /// not found for a missing path; invalid for a file.
  pub fn directory_at(&self, path: &BytePath) -> Result<std::ops::Range<u32>, GfsError> {
    if path.is_empty() {
      return Ok(self.children(0));
    }
    let Some(entry) = self.entry_at(path.as_bytes()) else {
      return Err(GfsError::not_found("no such directory"));
    };
    let entry = self.entry(entry);
    match (entry.dir, entry.mode) {
      (Some(dir), _) => Ok(self.children(dir)),
      (None, mode::GITLINK) => Ok(0..0),
      _ => Err(GfsError::new(ErrorCode::InvalidArgument, "not a directory")),
    }
  }

  /// Every entry of the directory at `path`, as API entries.
  pub fn list(&self, path: &BytePath) -> Result<Vec<TreeEntryInfo>, GfsError> {
    let range = self.directory_at(path)?;
    Ok(
      range
        .map(|e| {
          let entry = self.entry(e);
          entry.info(path.join(entry.name))
        })
        .collect(),
    )
  }
}

// ---------------------------------------------------------------------------
// Building one from an index
// ---------------------------------------------------------------------------

struct BuildEntry {
  name_off: u32,
  name_len: u16,
  target_len: u16,
  mode: u32,
  dir: u32,
  size: u32,
  oid: [u8; 20],
}

struct BuildDir {
  parent: u32,
  entries: Vec<BuildEntry>,
}

fn name_of<'a>(names: &'a [u8], e: &BuildEntry) -> &'a [u8] {
  &names[e.name_off as usize..e.name_off as usize + e.name_len as usize]
}

/// Build a snapshot from a commit's index (version 2 or 3, which is what the
/// mount's index builder writes). `symlink_target` reads a symlink's blob: a
/// link's target is its content, and `readlink` is on the hot path of every
/// build that symlinks a toolchain.
pub fn build_from_index(
  index: &[u8],
  mut symlink_target: impl FnMut(&[u8; 20]) -> Option<Vec<u8>>,
) -> Result<Vec<u8>, GfsError> {
  if index.len() < 12 + 20 || &index[..4] != b"DIRC" {
    return Err(malformed("the index is not a Git index"));
  }
  let version = u32::from_be_bytes(index[4..8].try_into().expect("4 bytes"));
  if !(2..=3).contains(&version) {
    return Err(malformed("only index versions 2 and 3 are read"));
  }
  let count = u32::from_be_bytes(index[8..12].try_into().expect("4 bytes")) as usize;
  let body_end = index.len() - 20;
  let truncated = || malformed("the index is truncated");

  let mut names: Vec<u8> = Vec::with_capacity(count * 16);
  let push_name = |names: &mut Vec<u8>, name: &[u8]| -> Result<(u32, u16), GfsError> {
    let off = u32::try_from(names.len()).map_err(|_| malformed("names exceed 4 GiB"))?;
    let len = u16::try_from(name.len()).map_err(|_| malformed("a name is 64 KiB or longer"))?;
    names.extend_from_slice(name);
    Ok((off, len))
  };
  let mut dirs: Vec<BuildDir> = vec![BuildDir {
    parent: NONE,
    entries: Vec::new(),
  }];
  // The directories from the root to the one the previous entry was in, each
  // with the length of its path, trailing slash included; `current` is the
  // deepest one's path. An index sorts by full path, so a directory's entries
  // are contiguous: once the walk leaves one it never comes back.
  let mut stack: Vec<(u32, usize)> = vec![(0, 0)];
  let mut current: Vec<u8> = Vec::new();

  let mut pos = 12;
  for _ in 0..count {
    let start = pos;
    let fixed = index.get(start..start + 62).ok_or_else(truncated)?;
    let entry_mode = u32::from_be_bytes(fixed[24..28].try_into().expect("4 bytes"));
    let size = u32::from_be_bytes(fixed[36..40].try_into().expect("4 bytes"));
    let oid: [u8; 20] = fixed[40..60].try_into().expect("20 bytes");
    let flags = u16::from_be_bytes(fixed[60..62].try_into().expect("2 bytes"));
    let mut p = start + 62;
    if version >= 3 && flags & 0x4000 != 0 {
      p += 2;
    }
    let rest = index.get(p..body_end).ok_or_else(truncated)?;
    let len = match (flags & 0xFFF) as usize {
      0xFFF => rest.iter().position(|b| *b == 0).ok_or_else(truncated)?,
      len => len,
    };
    let path = rest.get(..len).ok_or_else(truncated)?;
    // NUL-padded to a multiple of 8 from the entry's start, at least one NUL.
    pos = start + ((p - start + len) / 8 + 1) * 8;
    if (flags >> 12) & 3 != 0 {
      return Err(malformed("the index records a conflict"));
    }

    let (dir_path, name) = match path.iter().rposition(|b| *b == b'/') {
      Some(slash) => (&path[..slash + 1], &path[slash + 1..]),
      None => (&path[..0], path),
    };
    while let Some(&(_, len)) = stack.last() {
      if dir_path.len() >= len && dir_path[..len] == current[..len] {
        break;
      }
      stack.pop();
    }
    let (mut dir, mut len) = *stack.last().ok_or_else(|| malformed("lost the root"))?;
    current.truncate(len);
    while len < dir_path.len() {
      let end = len
        + dir_path[len..]
          .iter()
          .position(|b| *b == b'/')
          .expect("a directory path ends in a slash");
      let child = u32::try_from(dirs.len()).map_err(|_| malformed("too many directories"))?;
      let (name_off, name_len) = push_name(&mut names, &dir_path[len..end])?;
      dirs[dir as usize].entries.push(BuildEntry {
        name_off,
        name_len,
        target_len: 0,
        mode: mode::DIRECTORY,
        dir: child,
        size: 0,
        oid: [0; 20],
      });
      dirs.push(BuildDir {
        parent: dir,
        entries: Vec::new(),
      });
      current.extend_from_slice(&dir_path[len..=end]);
      dir = child;
      len = end + 1;
      stack.push((dir, len));
    }

    let (name_off, name_len) = push_name(&mut names, name)?;
    let (mut target_len, mut size) = (0, size);
    match entry_mode {
      mode::SYMLINK => match symlink_target(&oid) {
        Some(target) => {
          target_len = u16::try_from(target.len())
            .ok()
            .filter(|len| *len != TARGET_UNKNOWN)
            .ok_or_else(|| malformed("a link target is 64 KiB or longer"))?;
          size = u32::from(target_len);
          names.extend_from_slice(&target);
        }
        None => target_len = TARGET_UNKNOWN,
      },
      mode::REGULAR | mode::EXECUTABLE => {}
      // Nothing else has blob content to size; libgit2's listing says 0.
      _ => size = 0,
    }
    dirs[dir as usize].entries.push(BuildEntry {
      name_off,
      name_len,
      target_len,
      mode: entry_mode,
      dir: NONE,
      size,
      oid,
    });
  }

  for dir in &mut dirs {
    dir
      .entries
      .sort_unstable_by(|a, b| name_of(&names, a).cmp(name_of(&names, b)));
  }

  // Directory ids, from the `TREE` extension.
  let mut root = None;
  let mut ext = pos;
  while ext + 8 <= body_end {
    let signature = &index[ext..ext + 4];
    let len = u32::from_be_bytes(index[ext + 4..ext + 8].try_into().expect("4 bytes")) as usize;
    let body = index.get(ext + 8..ext + 8 + len).ok_or_else(truncated)?;
    if signature == b"TREE" {
      let mut at = 0;
      root = cache_tree_node(body, &mut at, 0, &mut dirs, &names)?;
    }
    ext += 8 + len;
  }
  let root = root.ok_or_else(|| malformed("the index has no complete cache tree"))?;
  if dirs
    .iter()
    .flat_map(|d| &d.entries)
    .any(|e| e.dir != NONE && e.oid == [0; 20])
  {
    return Err(malformed("the index's cache tree misses a directory"));
  }

  // Serialize: directories in id order, each one's entries contiguous.
  let total: usize = dirs.iter().map(|d| d.entries.len()).sum();
  let entries_u32 = u32::try_from(total).map_err(|_| malformed("too many entries"))?;
  let mut firsts = Vec::with_capacity(dirs.len());
  let mut next = 0u32;
  for dir in &dirs {
    firsts.push(next);
    next += dir.entries.len() as u32;
  }
  let mut named_by = vec![NONE; dirs.len()];
  for (d, dir) in dirs.iter().enumerate() {
    for (i, e) in dir.entries.iter().enumerate() {
      if e.dir != NONE {
        named_by[e.dir as usize] = firsts[d] + i as u32;
      }
    }
  }
  let mut out = Vec::with_capacity(HEADER + dirs.len() * DIR + total * ENTRY + names.len() + 20);
  out.extend_from_slice(MAGIC);
  out.extend_from_slice(&(dirs.len() as u32).to_le_bytes());
  out.extend_from_slice(&entries_u32.to_le_bytes());
  out.extend_from_slice(&(names.len() as u64).to_le_bytes());
  out.extend_from_slice(&root);
  out.resize(HEADER, 0);
  for (d, dir) in dirs.iter().enumerate() {
    out.extend_from_slice(&firsts[d].to_le_bytes());
    out.extend_from_slice(&(dir.entries.len() as u32).to_le_bytes());
    out.extend_from_slice(&dir.parent.to_le_bytes());
    out.extend_from_slice(&named_by[d].to_le_bytes());
  }
  for e in dirs.iter().flat_map(|d| &d.entries) {
    out.extend_from_slice(&e.name_off.to_le_bytes());
    out.extend_from_slice(&e.name_len.to_le_bytes());
    out.extend_from_slice(&e.target_len.to_le_bytes());
    out.extend_from_slice(&e.mode.to_le_bytes());
    out.extend_from_slice(&e.dir.to_le_bytes());
    out.extend_from_slice(&e.size.to_le_bytes());
    out.extend_from_slice(&e.oid);
  }
  out.extend_from_slice(&names);
  let digest = Sha1::digest(&out);
  out.extend_from_slice(&digest);
  Ok(out)
}

/// One node of the `TREE` extension (`name NUL count SP subtrees LF`, then
/// the tree id when `count` is not -1) and, recursively, its subtrees, whose
/// ids land on the entries naming them in `dir`. Returns this node's id,
/// `None` when the index marks it invalid.
fn cache_tree_node(
  body: &[u8],
  at: &mut usize,
  dir: u32,
  dirs: &mut [BuildDir],
  names: &[u8],
) -> Result<Option<[u8; 20]>, GfsError> {
  let bad = || malformed("the index's cache tree does not parse");
  let field = |at: usize, end: u8| -> Result<usize, GfsError> {
    let rest = body.get(at..).ok_or_else(bad)?;
    Ok(at + rest.iter().position(|b| *b == end).ok_or_else(bad)?)
  };
  let nul = field(*at, 0)?;
  let lf = field(nul + 1, b'\n')?;
  let line = std::str::from_utf8(&body[nul + 1..lf]).map_err(|_| bad())?;
  *at = lf + 1;
  let mut parts = line.split(' ');
  let count: i64 = parts.next().and_then(|c| c.parse().ok()).ok_or_else(bad)?;
  let subtrees: usize = parts.next().and_then(|c| c.parse().ok()).ok_or_else(bad)?;
  let oid = if count >= 0 {
    let oid: [u8; 20] = body
      .get(*at..*at + 20)
      .ok_or_else(bad)?
      .try_into()
      .expect("20 bytes");
    *at += 20;
    Some(oid)
  } else {
    None
  };
  for _ in 0..subtrees {
    let name = &body[*at..field(*at, 0)?];
    let entries = &dirs[dir as usize].entries;
    let index = entries
      .binary_search_by(|e| name_of(names, e).cmp(name))
      .ok()
      .filter(|i| entries[*i].dir != NONE)
      .ok_or_else(|| malformed("the index's cache tree names a directory it has no entries for"))?;
    let child = entries[index].dir;
    if let Some(child_oid) = cache_tree_node(body, at, child, dirs, names)? {
      dirs[dir as usize].entries[index].oid = child_oid;
    }
  }
  Ok(oid)
}

// ---------------------------------------------------------------------------
// The cache on disk
// ---------------------------------------------------------------------------

/// Snapshots kept per clone, most recently used first.
///
/// More than indexes: a snapshot is half an index's size, and it is all a
/// remount of a workspace with local commits reads -- that mount keeps its
/// own index. A host restart remounts every workspace in the same order, so
/// a cap below the number of workspaces is an LRU that never hits: twelve
/// universe worktrees against the old cap of 8 rebuilt all twelve snapshots
/// and their indexes on each restart (64 s). 32 is ~5 GB at universe's size.
const SNAPSHOT_CACHE_ENTRIES: usize = 32;

/// Snapshots on disk, one per commit, beside the index cache. Written whole
/// and renamed into place, so concurrent mounts and restarted daemons share
/// them safely, and eviction counts what is on disk.
#[derive(Clone, Debug)]
pub struct SnapshotCache {
  pub dir: PathBuf,
}

impl SnapshotCache {
  fn path(&self, commit_hex: &str) -> PathBuf {
    self.dir.join(format!("{commit_hex}.snap"))
  }

  /// The cached snapshot of a commit, if one is on disk and verifies. A
  /// damaged one is removed so the next build replaces it.
  pub fn get(&self, commit_hex: &str) -> Option<TreeSnapshot> {
    let path = self.path(commit_hex);
    match TreeSnapshot::open(&path) {
      Ok(snapshot) => {
        if let Ok(file) = std::fs::File::options().write(true).open(&path) {
          let _ = file.set_modified(SystemTime::now());
        }
        Some(snapshot)
      }
      Err(e) if e.code == ErrorCode::NotFound => None,
      Err(e) => {
        tracing::warn!(path = %path.display(), "discarding a cached tree snapshot: {e}");
        let _ = std::fs::remove_file(&path);
        None
      }
    }
  }

  /// Build a commit's snapshot from its index and cache it; the mapped copy
  /// when it could be written, the built bytes otherwise.
  pub fn build(
    &self,
    commit_hex: &str,
    index: &[u8],
    symlink_target: impl FnMut(&[u8; 20]) -> Option<Vec<u8>>,
  ) -> Result<TreeSnapshot, GfsError> {
    let bytes = build_from_index(index, symlink_target)?;
    match self.put(commit_hex, &bytes) {
      Ok(()) => match TreeSnapshot::open(&self.path(commit_hex)) {
        Ok(snapshot) => return Ok(snapshot),
        Err(e) => tracing::warn!("a tree snapshot just written does not open: {e}"),
      },
      Err(e) => tracing::debug!("could not cache the tree snapshot: {e}"),
    }
    TreeSnapshot::from_vec(bytes)
  }

  fn put(&self, commit_hex: &str, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(&self.dir)?;
    let nanos = SystemTime::now()
      .duration_since(std::time::UNIX_EPOCH)
      .map(|d| d.as_nanos())
      .unwrap_or_default();
    let temp = self
      .dir
      .join(format!(".{commit_hex}.{}.{nanos}.tmp", std::process::id()));
    let written = (|| {
      let mut file = std::fs::File::create(&temp)?;
      file.write_all(bytes)?;
      std::fs::rename(&temp, self.path(commit_hex))
    })();
    if written.is_err() {
      let _ = std::fs::remove_file(&temp);
    }
    written?;
    self.evict();
    Ok(())
  }

  fn evict(&self) {
    let Ok(listing) = std::fs::read_dir(&self.dir) else {
      return;
    };
    let mut cached: Vec<(SystemTime, PathBuf)> = listing
      .filter_map(Result::ok)
      .filter(|e| e.path().extension().is_some_and(|x| x == "snap"))
      .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
      .collect();
    cached.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    for (_, path) in cached.into_iter().skip(SNAPSHOT_CACHE_ENTRIES) {
      let _ = std::fs::remove_file(path);
    }
  }
}
