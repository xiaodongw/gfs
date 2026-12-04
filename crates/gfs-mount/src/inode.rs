//! The inode table.
//!
//! DESIGN.md section 8.2 states the contract: base inodes are stable while in
//! use within the mount (see the sweep, below), and are deliberately *not*
//! stable across mounts, so build tooling that caches state
//! keyed on `(device, inode)` between jobs misses rather than producing a stale
//! hit.
//!
//! # Names, with different lifetimes from records, and that is the point
//!
//! * Every number handed out has a **name**: its parent's number and its own
//!   last path component. An index from `(parent, name)` to the number is what
//!   makes a number stable: a path that is looked up, forgotten, and looked up
//!   again gets the same number both times.
//! * A **record** -- the metadata behind a live inode and the kernel's counts
//!   -- hangs off the name and is dropped when the kernel's lookup count
//!   reaches zero and no descriptor is open.
//!
//! Keeping every record would make a full tree walk retain every entry's
//! metadata for the life of the mount, and a monorepo has millions of them.
//! Keeping every name costs less but still grows without bound: ~73 bytes per
//! path any tool ever listed, in any commit the mount was switched to (3.9 M
//! names across two universe mounts on 2026-10-23, against 584 k held).
//!
//! # Which names are swept, and what that costs
//!
//! A sweep ([`InodeTable::plan_sweep`], then [`InodeTable::drop_idle`]) drops
//! a name the kernel does not hold and that no held inode descends from (a
//! held inode's path is spelled through its parents), once nothing has looked
//! anything up through it for two sweeps in a row: two, so that the
//! forget/lookup churn of the kernel's reclaim mid-walk, and a `readdir`
//! followed by the `stat` of what it listed, keep their numbers. A name with
//! an overlay number gets the same number back regardless: the journal row
//! carries it and [`InodeTable::insert_lookup`] binds it again.
//!
//! What a swept base path gives up is its number: looked up again, it gets a
//! fresh one. Numbers are never reused, so this can only make a tool that
//! compares `(device, inode)` see "changed" where nothing did -- never a stale
//! hit, which is the hazard DESIGN.md section 8.2 is about. Git in a workspace
//! compares no inode numbers (`core.checkStat=minimal`); Bazel re-digests.
//!
//! # Why a name is a component and not a path
//!
//! Memory (plans/20261001-1858-lessons-from-peer-systems.md, Phase 4). The
//! table used to key a map by each path's full bytes and keep a second copy of
//! the path, and a third inside the base entry, in every record. After an
//! `lstat` walk of universe (1.80M names, all held by the kernel) that was
//! 1.08 GB of the daemon's 2.0 GB of anonymous memory: 139 bytes per name for
//! the path map, 459 per live record. A component, a parent number and a
//! compact record cost a fraction of that (see the plan for the measured
//! figures). A path is rebuilt by walking the parents, which a sweep never
//! drops from under a held inode and which are a handful of levels deep; that
//! costs what cloning the stored path used to.
//!
//! It also makes a directory rename move one name: everything under it follows
//! its parent number, as it does in the kernel's dentry tree.
//!
//! Because a number is never reused for a different path, the FUSE generation is
//! zero unless a re-pin changed a regular file's bytes (see
//! [`Record::generation`]).
//!
//! # Why `.git` shares the table
//!
//! Git refuses to record a tree entry named `.git` at any level, so a `.git`
//! path can never collide with a base path. One table therefore needs no
//! namespace tag, and `lookup` does not have to ask which world a path belongs
//! to before it can answer.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, RandomState};

use gfs_types::{BytePath, EntryKind, HashAlgorithm, ObjectId, TreeEntryInfo};

use gfs_overlay::OverlayEntry;

use crate::passthrough::{GitMeta, OdbNode};
use crate::snapshot::TreeSnapshot;

/// The FUSE root inode. Fixed by the protocol, not by us.
pub const ROOT_INO: u64 = 1;

/// What an inode is backed by.
#[derive(Clone, Debug)]
pub enum Node {
  /// An entry of the pinned commit's tree.
  Base(TreeEntryInfo),
  /// An entry the overlay supplies: created, copied up, renamed, or with a mode
  /// the base does not have.
  Overlay(Box<OverlayEntry>),
  /// A real entry of the shadowed `.git`, passed through (ADR 0011). The meta
  /// is a snapshot; the passthrough re-stats on lookup and getattr.
  Git(GitMeta),
  /// An entry of the object-store projection at `.git/gfs/objects` (ADR 0009,
  /// presented inside the one mount by ADR 0011).
  Odb(OdbNode),
}

impl Node {
  /// Whether this inode belongs to the `.git` passthrough subtree.
  pub fn is_git(&self) -> bool {
    matches!(self, Node::Git(_))
  }

  /// Whether this inode belongs to the read-only object projection.
  pub fn is_odb(&self) -> bool {
    matches!(self, Node::Odb(_))
  }

  /// A regular file, which is the one kind whose size the kernel owns under
  /// writeback caching (see `Record::generation`).
  pub fn is_regular_file(&self) -> bool {
    match self {
      Node::Base(entry) => matches!(entry.kind, EntryKind::Regular | EntryKind::Executable),
      Node::Overlay(entry) => matches!(
        entry.kind,
        gfs_overlay::OverlayKind::Regular | gfs_overlay::OverlayKind::Executable
      ),
      Node::Git(meta) => meta.kind == fuser::FileType::RegularFile,
      Node::Odb(node) => !node.is_dir(),
    }
  }

  /// A directory, the one kind that can have anything under it.
  pub fn is_dir(&self) -> bool {
    match self {
      Node::Base(entry) => matches!(entry.kind, EntryKind::Directory | EntryKind::Gitlink),
      Node::Overlay(entry) => entry.kind.is_dir(),
      Node::Git(meta) => meta.kind == fuser::FileType::Directory,
      Node::Odb(node) => node.is_dir(),
    }
  }

  /// The inode number the node insists on, if it has one of its own.
  ///
  /// An overlay row carries its number in the journal, so it survives a daemon
  /// restart and a rename. Base entries have no opinion and take whatever the
  /// table's counter hands them.
  pub fn preferred_ino(&self) -> Option<u64> {
    match self {
      Node::Overlay(entry) => Some(entry.ino),
      _ => None,
    }
  }
}

/// A live inode, as the rest of the filesystem sees it: built from the table
/// on each request, so the path is the inode's current one.
#[derive(Clone, Debug)]
pub struct Record {
  pub ino: u64,
  pub path: BytePath,
  pub node: Node,
  /// The inode generation the kernel is told at lookup. Bumped when a regular
  /// file's bytes change behind the kernel -- a re-pin -- because with the
  /// writeback cache on, the kernel trusts its own size and mtime for a
  /// regular file over anything `getattr` says, and only a new generation
  /// makes it drop the inode and start over.
  pub generation: u64,
}

/// A base entry as a live record keeps it: the path is the name's, the object
/// id inline. A [`TreeEntryInfo`] carries its own path and a heap-allocated
/// object id, which was 230 of a live record's 459 bytes on universe.
#[derive(Clone, Debug)]
struct BaseEntry {
  size: u64,
  mode: u32,
  kind: EntryKind,
  algorithm: HashAlgorithm,
  oid: [u8; 32],
  /// What only symlinks (the target) and server-mode entries (a blob
  /// ticket) have; `None` for nearly every entry.
  extra: Option<Box<BaseExtra>>,
}

#[derive(Clone, Debug)]
struct BaseExtra {
  symlink_target: Option<Vec<u8>>,
  blob_ticket: Option<String>,
}

impl BaseEntry {
  fn of(entry: TreeEntryInfo) -> BaseEntry {
    let mut oid = [0; 32];
    let raw = entry.oid.as_bytes();
    // An object id is at most 32 bytes (`HashAlgorithm::raw_len`).
    oid[..raw.len()].copy_from_slice(raw);
    let extra = (entry.symlink_target.is_some() || entry.blob_ticket.is_some()).then(|| {
      Box::new(BaseExtra {
        symlink_target: entry.symlink_target,
        blob_ticket: entry.blob_ticket,
      })
    });
    BaseEntry {
      size: entry.size,
      mode: entry.mode,
      kind: entry.kind,
      algorithm: entry.oid.algorithm(),
      oid,
      extra,
    }
  }

  fn entry(&self, path: BytePath) -> TreeEntryInfo {
    let raw = &self.oid[..self.algorithm.raw_len()];
    TreeEntryInfo {
      path,
      kind: self.kind,
      mode: self.mode,
      oid: ObjectId::from_raw(self.algorithm, raw).expect("stored at its algorithm's length"),
      size: self.size,
      symlink_target: self.extra.as_ref().and_then(|e| e.symlink_target.clone()),
      blob_ticket: self.extra.as_ref().and_then(|e| e.blob_ticket.clone()),
    }
  }
}

/// [`Node`] as a live record stores it: 16 bytes, so a [`Live`] is 32.
///
/// A whole-tree walk leaves the kernel holding every inode it touched --
/// 2.4 M on universe after a `grep -r` -- so a record's size is the daemon's
/// memory. A base entry of the pinned commit is its entry number in the
/// commit's tree snapshot, which holds everything else about it already;
/// anything else is boxed.
#[derive(Clone, Debug)]
enum Stored {
  Snap(u32),
  Base(Box<BaseEntry>),
  Overlay(Box<OverlayEntry>),
  Git(Box<GitMeta>),
  Odb(Box<OdbNode>),
}

impl Stored {
  /// Stored without the snapshot: boxed.
  fn of(node: Node) -> Stored {
    match node {
      Node::Base(entry) => Stored::Base(Box::new(BaseEntry::of(entry))),
      Node::Overlay(entry) => Stored::Overlay(entry),
      Node::Git(meta) => Stored::Git(Box::new(meta)),
      Node::Odb(node) => Stored::Odb(Box::new(node)),
    }
  }

  fn node(&self, path: &BytePath, snapshot: Option<&TreeSnapshot>) -> Node {
    match self {
      Stored::Snap(entry) => Node::Base(
        snapshot
          .expect("a snapshot record outlives its snapshot only materialized")
          .entry(*entry)
          .info(path.clone()),
      ),
      Stored::Base(entry) => Node::Base(entry.entry(path.clone())),
      Stored::Overlay(entry) => Node::Overlay(entry.clone()),
      Stored::Git(meta) => Node::Git(**meta),
      Stored::Odb(node) => Node::Odb((**node).clone()),
    }
  }

  /// The overlay content file this reads from, if it has one.
  fn content(&self) -> Option<u64> {
    match self {
      Stored::Overlay(entry) => entry.content.local_id(),
      _ => None,
    }
  }

  fn kind(&self, snapshot: Option<&TreeSnapshot>) -> Option<EntryKind> {
    match self {
      Stored::Snap(entry) => snapshot.map(|s| s.entry(*entry).kind()),
      Stored::Base(entry) => Some(entry.kind),
      _ => None,
    }
  }

  fn is_regular_file(&self, snapshot: Option<&TreeSnapshot>) -> bool {
    match self {
      Stored::Snap(_) | Stored::Base(_) => matches!(
        self.kind(snapshot),
        Some(EntryKind::Regular | EntryKind::Executable)
      ),
      Stored::Overlay(entry) => matches!(
        entry.kind,
        gfs_overlay::OverlayKind::Regular | gfs_overlay::OverlayKind::Executable
      ),
      Stored::Git(meta) => meta.kind == fuser::FileType::RegularFile,
      Stored::Odb(node) => !node.is_dir(),
    }
  }

  fn is_dir(&self, snapshot: Option<&TreeSnapshot>) -> bool {
    match self {
      Stored::Snap(_) | Stored::Base(_) => matches!(
        self.kind(snapshot),
        Some(EntryKind::Directory | EntryKind::Gitlink)
      ),
      Stored::Overlay(entry) => entry.kind.is_dir(),
      Stored::Git(meta) => meta.kind == fuser::FileType::Directory,
      Stored::Odb(node) => node.is_dir(),
    }
  }
}

/// What the kernel holds an inode by, beside what backs it.
#[derive(Debug)]
struct Live {
  node: Stored,
  /// The kernel's outstanding lookup count. Decremented by `forget`.
  lookups: u64,
  /// See [`Record::generation`]. One per re-pin, so 32 bits is decades.
  generation: u32,
  /// Open file and directory handles. An inode is not dropped while any exist,
  /// even at zero lookups: the kernel is entitled to forget a name while a
  /// descriptor obtained through it is still open.
  opens: u32,
}

/// A number's name, and its record while the kernel holds it.
///
/// `parent` 0 marks a number never handed out: no inode is numbered 0, and the
/// root (whose parent is also 0) is told apart by its own number.
#[derive(Debug, Default)]
struct Entry {
  parent: u64,
  name: Box<[u8]>,
  live: Option<Box<Live>>,
}

const PAGE_BITS: u32 = 12;
const PAGE: usize = 1 << PAGE_BITS;
/// Numbers below this live in pages indexed by number; the table hands its
/// own out from 2 upward, so they are dense. Overlay numbers (from
/// [`gfs_overlay::OVERLAY_INO_BASE`]) and anything else far out go in a map.
const DENSE_LIMIT: u64 = 1 << 32;

/// Entries by number: pages of 4 096 for the dense range, a map beyond it.
/// Pages rather than one `Vec` so the table never copies a million entries to
/// grow, and a gap in the numbering -- or a page a sweep emptied -- costs a
/// page pointer, not a page.
#[derive(Debug, Default)]
struct Entries {
  pages: Vec<Option<Box<[Entry]>>>,
  sparse: HashMap<u64, Entry>,
}

impl Entries {
  fn get(&self, ino: u64) -> Option<&Entry> {
    let entry = if ino < DENSE_LIMIT {
      let page = self.pages.get((ino >> PAGE_BITS) as usize)?.as_ref()?;
      &page[(ino as usize) & (PAGE - 1)]
    } else {
      self.sparse.get(&ino)?
    };
    (entry.parent != 0 || ino == ROOT_INO).then_some(entry)
  }

  fn get_mut(&mut self, ino: u64) -> Option<&mut Entry> {
    let entry = if ino < DENSE_LIMIT {
      let page = self.pages.get_mut((ino >> PAGE_BITS) as usize)?.as_mut()?;
      &mut page[(ino as usize) & (PAGE - 1)]
    } else {
      self.sparse.get_mut(&ino)?
    };
    (entry.parent != 0 || ino == ROOT_INO).then_some(entry)
  }

  /// The slot for `ino`, named or not, made if missing.
  fn slot(&mut self, ino: u64) -> &mut Entry {
    if ino < DENSE_LIMIT {
      let index = (ino >> PAGE_BITS) as usize;
      if self.pages.len() <= index {
        self.pages.resize_with(index + 1, || None);
      }
      let page = self.pages[index]
        .get_or_insert_with(|| (0..PAGE).map(|_| Entry::default()).collect());
      &mut page[(ino as usize) & (PAGE - 1)]
    } else {
      self.sparse.entry(ino).or_default()
    }
  }

  fn all(&self) -> impl Iterator<Item = (u64, &Entry)> + '_ {
    let dense = self.pages.iter().enumerate().flat_map(|(index, page)| {
      page.iter().flat_map(move |page| {
        page
          .iter()
          .enumerate()
          .map(move |(slot, entry)| (((index << PAGE_BITS) + slot) as u64, entry))
      })
    });
    dense.chain(self.sparse.iter().map(|(ino, entry)| (*ino, entry)))
  }

  /// Every number with a live record.
  fn live(&self) -> impl Iterator<Item = (u64, &Entry)> + '_ {
    self.all().filter(|(_, entry)| entry.live.is_some())
  }

  /// Every named number, the root's included.
  fn live_mut(&mut self) -> impl Iterator<Item = &mut Live> + '_ {
    self
      .pages
      .iter_mut()
      .flatten()
      .flat_map(|page| page.iter_mut())
      .chain(self.sparse.values_mut())
      .filter_map(|entry| entry.live.as_deref_mut())
  }

  fn named(&self) -> impl Iterator<Item = (u64, &Entry)> + '_ {
    self
      .all()
      .filter(|(ino, entry)| entry.parent != 0 || *ino == ROOT_INO)
  }

  /// Free every page with nothing named in it. Returns how many.
  fn free_empty_pages(&mut self) -> usize {
    let mut freed = 0;
    for (index, page) in self.pages.iter_mut().enumerate() {
      // The root's page is never empty, but say so rather than rely on it.
      if index == 0 {
        continue;
      }
      if page
        .as_ref()
        .is_some_and(|p| p.iter().all(|e| e.parent == 0 && e.live.is_none()))
      {
        *page = None;
        freed += 1;
      }
    }
    freed
  }
}

#[derive(Debug)]
pub struct InodeTable {
  entries: Entries,
  /// `(parent, name)` to number, for every name an entry has and no other
  /// number has taken since (a rename over it, a re-numbering at seed). Holds
  /// only numbers: the key is read from the entry, so a name is stored once.
  index: hashbrown::HashTable<u64>,
  hasher: RandomState,
  next: u64,
  named: usize,
  live: usize,
  /// Bytes of the names' components, for [`InodeTable::heap_bytes`].
  name_bytes: usize,
  /// Live records per overlay content id they read from. A content file a
  /// live record names must not be removed while the kernel can still read
  /// it by inode (zero-message open: no descriptor of the daemon's own keeps
  /// it alive), so the filesystem asks here before removing one.
  content_holders: HashMap<u64, u32>,
  /// Named numbers unused at the last sweep plan and not walked through
  /// since. The next plan drops what is still here.
  idle: Numbers,
  /// The pinned commit's tree, when the source has one: see [`Stored`].
  snapshot: Option<std::sync::Arc<TreeSnapshot>>,
}

/// Names past the held ones below which a sweep is not worth its pause:
/// ~5 MB of names, and a sweep holds the table for a pass over every page.
const SWEEP_FLOOR: usize = 65_536;

/// A set of numbers: a bit per dense number, a hash set beyond.
#[derive(Debug, Default)]
struct Numbers {
  dense: Vec<u64>,
  sparse: HashSet<u64>,
}

impl Numbers {
  /// Whether `ino` was newly inserted.
  fn insert(&mut self, ino: u64) -> bool {
    if ino >= DENSE_LIMIT {
      return self.sparse.insert(ino);
    }
    let word = (ino / 64) as usize;
    if self.dense.len() <= word {
      self.dense.resize(word + 1, 0);
    }
    let bit = 1u64 << (ino % 64);
    let fresh = self.dense[word] & bit == 0;
    self.dense[word] |= bit;
    fresh
  }

  fn remove(&mut self, ino: u64) {
    if ino >= DENSE_LIMIT {
      self.sparse.remove(&ino);
    } else if let Some(word) = self.dense.get_mut((ino / 64) as usize) {
      *word &= !(1u64 << (ino % 64));
    }
  }

  fn contains(&self, ino: u64) -> bool {
    if ino >= DENSE_LIMIT {
      return self.sparse.contains(&ino);
    }
    self
      .dense
      .get((ino / 64) as usize)
      .is_some_and(|word| word & (1u64 << (ino % 64)) != 0)
  }

  fn remove_all(&mut self, other: &Numbers) {
    for (word, theirs) in self.dense.iter_mut().zip(&other.dense) {
      *word &= !theirs;
    }
    self.sparse.retain(|ino| !other.sparse.contains(ino));
  }
}

/// A kernel-cached name the daemon changed from behind the kernel: the dentry
/// to drop (`parent` + `name`, positive or negative) and, when the kernel may
/// hold an inode for it, the inode whose cached attributes and pages -- file
/// content, or a directory listing -- may no longer describe what the path
/// holds. A name the kernel only knows as absent has no inode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaleEntry {
  pub parent: u64,
  pub name: Vec<u8>,
  pub ino: Option<u64>,
}

/// `parent/name` split at the last slash; the parent of a top-level name is
/// the root's empty path.
fn split_parent(path: &[u8]) -> (&[u8], &[u8]) {
  match path.iter().rposition(|b| *b == b'/') {
    Some(slash) => (&path[..slash], &path[slash + 1..]),
    None => (&path[..0], path),
  }
}

/// How deep a parent chain may go before it is called broken. Far past any
/// real tree (`PATH_MAX` is 4 096 bytes); only a cycle reaches it, and a
/// rename into its own subtree is refused by the kernel before it gets here.
const MAX_DEPTH: usize = 4096;

impl InodeTable {
  /// Build a table whose root is the snapshot root.
  pub fn new(root: TreeEntryInfo) -> Self {
    let mut table = InodeTable {
      entries: Entries::default(),
      index: hashbrown::HashTable::new(),
      hasher: RandomState::new(),
      next: ROOT_INO + 1,
      named: 1,
      live: 1,
      name_bytes: 0,
      content_holders: HashMap::new(),
      idle: Numbers::default(),
      snapshot: None,
    };
    *table.entries.slot(ROOT_INO) = Entry {
      parent: 0,
      name: Box::default(),
      live: Some(Box::new(Live {
        node: Stored::of(Node::Base(root)),
        // The root is never forgotten by the kernel, and a `forget` for it would
        // otherwise be able to drop the record every other operation depends on.
        lookups: 1,
        generation: 0,
        opens: 0,
      })),
    };
    table
  }

  fn key_hash(hasher: &RandomState, parent: u64, name: &[u8]) -> u64 {
    hasher.hash_one((parent, name))
  }

  /// The number `name` has under `parent`, if it has one.
  fn child(&self, parent: u64, name: &[u8]) -> Option<u64> {
    let hash = Self::key_hash(&self.hasher, parent, name);
    let entries = &self.entries;
    self
      .index
      .find(hash, |ino| {
        entries
          .get(*ino)
          .is_some_and(|e| e.parent == parent && *e.name == *name)
      })
      .copied()
  }

  /// Take `ino`'s name out of the index, if the index still gives it that
  /// number. The entry keeps the name: it is what the inode's path is built
  /// from while the kernel still holds it.
  fn unindex(&mut self, ino: u64) {
    let Some(entry) = self.entries.get(ino) else {
      return;
    };
    let hash = Self::key_hash(&self.hasher, entry.parent, &entry.name);
    if let Ok(found) = self.index.find_entry(hash, |i| *i == ino) {
      found.remove();
    }
  }

  /// Name `ino` as `name` under `parent` and index it. The caller has made
  /// sure no other number holds that name.
  fn name(&mut self, ino: u64, parent: u64, name: &[u8]) {
    let slot = self.entries.slot(ino);
    if slot.parent == 0 && ino != ROOT_INO {
      self.named += 1;
    }
    slot.parent = parent;
    self.name_bytes = self.name_bytes - slot.name.len() + name.len();
    slot.name = name.into();
    let hash = Self::key_hash(&self.hasher, parent, name);
    let (entries, hasher) = (&self.entries, &self.hasher);
    self.index.insert_unique(hash, ino, |i| {
      let e = entries.get(*i).expect("an indexed number is named");
      Self::key_hash(hasher, e.parent, &e.name)
    });
  }

  /// The number a path has, walking from the root one component at a time.
  fn resolve(&self, path: &[u8]) -> Option<u64> {
    let mut ino = ROOT_INO;
    for component in path.split(|b| *b == b'/').filter(|c| !c.is_empty()) {
      ino = self.child(ino, component)?;
    }
    Some(ino)
  }

  /// The number a path has, numbering it and any ancestor that has none yet.
  /// Every name on the way is in use: a sweep does not drop it next time.
  fn resolve_or_number(&mut self, path: &[u8]) -> u64 {
    let mut ino = ROOT_INO;
    for component in path.split(|b| *b == b'/').filter(|c| !c.is_empty()) {
      ino = match self.child(ino, component) {
        Some(child) => {
          self.idle.remove(child);
          child
        }
        None => {
          let fresh = self.next;
          self.next += 1;
          self.name(fresh, ino, component);
          fresh
        }
      };
    }
    ino
  }

  /// The path `ino`'s name chain spells, root first.
  fn path_of(&self, ino: u64) -> Option<BytePath> {
    let mut names: Vec<&[u8]> = Vec::new();
    let mut at = ino;
    while at != ROOT_INO {
      let entry = self.entries.get(at)?;
      names.push(&entry.name);
      at = entry.parent;
      if names.len() > MAX_DEPTH {
        return None;
      }
    }
    let mut path = Vec::with_capacity(names.iter().map(|n| n.len() + 1).sum());
    for name in names.iter().rev() {
      if !path.is_empty() {
        path.push(b'/');
      }
      path.extend_from_slice(name);
    }
    Some(BytePath::new(path))
  }

  /// Whether `ancestor` is `ino` or above it.
  fn is_under(&self, ino: u64, ancestor: u64) -> bool {
    let mut at = ino;
    for _ in 0..=MAX_DEPTH {
      if at == ancestor {
        return true;
      }
      if at == ROOT_INO {
        return false;
      }
      match self.entries.get(at) {
        Some(entry) => at = entry.parent,
        None => return false,
      }
    }
    false
  }

  fn live_of(&self, ino: u64) -> Option<&Live> {
    self.entries.get(ino)?.live.as_deref()
  }

  fn live_mut(&mut self, ino: u64) -> Option<&mut Live> {
    self.entries.get_mut(ino)?.live.as_deref_mut()
  }

  fn record_of(&self, ino: u64) -> Option<Record> {
    let live = self.live_of(ino)?;
    let path = self.path_of(ino)?;
    Some(Record {
      ino,
      node: live.node.node(&path, self.snapshot.as_deref()),
      path,
      generation: u64::from(live.generation),
    })
  }

  /// A live inode's record, built from the table.
  pub fn get(&self, ino: u64) -> Option<Record> {
    self.record_of(ino)
  }

  /// The number a path currently has, if it was ever numbered. After a
  /// rename over it or a re-pin, a record's path may name a different
  /// number: the record is then an inode the kernel holds with no name.
  pub fn ino_of_path(&self, path: &BytePath) -> Option<u64> {
    self.resolve(path.as_bytes())
  }

  /// Whether the kernel holds `ino` through a lookup it has not forgotten.
  pub fn is_held(&self, ino: u64) -> bool {
    self.live_of(ino).is_some_and(|live| live.lookups > 0)
  }

  /// Whether any live record reads from overlay content `id`.
  pub fn holds_content(&self, id: u64) -> bool {
    self.content_holders.contains_key(&id)
  }

  fn hold(&mut self, id: Option<u64>) {
    if let Some(id) = id {
      *self.content_holders.entry(id).or_default() += 1;
    }
  }

  fn unhold(&mut self, id: Option<u64>) {
    if let Some(id) = id {
      if let Some(count) = self.content_holders.get_mut(&id) {
        *count -= 1;
        if *count == 0 {
          self.content_holders.remove(&id);
        }
      }
    }
  }

  /// How `ino`'s record stores `node`: as its snapshot entry when it is
  /// one -- found through the parent's record, one binary search -- boxed
  /// otherwise. An entry that differs from the snapshot's in anything the
  /// record reports (another commit's, a server's with a ticket) is boxed.
  fn store(&self, ino: u64, node: Node) -> Stored {
    let Node::Base(entry) = node else {
      return Stored::of(node);
    };
    match self.snapshot_entry(ino, &entry) {
      Some(found) => Stored::Snap(found),
      None => Stored::of(Node::Base(entry)),
    }
  }

  fn snapshot_entry(&self, ino: u64, entry: &TreeEntryInfo) -> Option<u32> {
    let snapshot = self.snapshot.as_deref()?;
    if entry.blob_ticket.is_some() || ino == ROOT_INO {
      return None;
    }
    let named = self.entries.get(ino)?;
    let dir = if named.parent == ROOT_INO {
      0
    } else {
      match &self.live_of(named.parent)?.node {
        Stored::Snap(parent) => snapshot.entry(*parent).dir?,
        _ => return None,
      }
    };
    let found = snapshot.find(dir, &named.name)?;
    let stored = snapshot.entry(found);
    (stored.mode == entry.mode
      && stored.size == entry.size
      && stored.oid.as_slice() == entry.oid.as_bytes()
      && stored.symlink_target == entry.symlink_target.as_deref())
    .then_some(found)
  }

  /// Change the snapshot records are stored against. Records of the old one
  /// are copied out of it first: the kernel may hold them past a re-pin.
  pub fn set_snapshot(&mut self, snapshot: Option<std::sync::Arc<TreeSnapshot>>) {
    let same = match (&self.snapshot, &snapshot) {
      (Some(a), Some(b)) => std::sync::Arc::ptr_eq(a, b),
      (None, None) => true,
      _ => false,
    };
    if same {
      return;
    }
    if let Some(old) = self.snapshot.take() {
      for live in self.entries.live_mut() {
        if let Stored::Snap(entry) = live.node {
          let info = old.entry(entry).info(BytePath::root());
          live.node = Stored::Base(Box::new(BaseEntry::of(info)));
        }
      }
    }
    self.snapshot = snapshot;
  }

  /// Point a live record at a new node, keeping the content index straight.
  fn set_node(&mut self, ino: u64, node: Node) {
    let stored = self.store(ino, node);
    let Some(live) = self.live_mut(ino) else {
      return;
    };
    let old = std::mem::replace(&mut live.node, stored);
    let (old, new) = (old.content(), live.node.content());
    if old != new {
      self.unhold(old);
      self.hold(new);
    }
  }

  /// Drop a record, keeping its name. Returns it as it was.
  fn remove_record(&mut self, ino: u64) -> Option<Record> {
    let record = self.record_of(ino);
    let live = self.entries.get_mut(ino)?.live.take()?;
    self.live -= 1;
    self.unhold(live.node.content());
    record
  }

  pub fn path(&self, ino: u64) -> Option<BytePath> {
    self.live_of(ino)?;
    self.path_of(ino)
  }

  /// The stable inode number for a path, assigning one on first sight.
  fn number_for(&mut self, path: &BytePath) -> u64 {
    self.resolve_or_number(path.as_bytes())
  }

  /// What the next sweep drops: the names nothing needs (see the module
  /// docs) -- not held, nothing held under them, and idle since the previous
  /// plan. Everything else unheld becomes idle. Empty below [`SWEEP_FLOOR`]
  /// unheld names.
  ///
  /// A plan rather than the sweep itself, so the caller can drop the names in
  /// batches and let requests in between: on universe, planning is ~35 ms and
  /// dropping 1.45 M names ~350 ms. A name used after the plan is no longer
  /// idle, and [`InodeTable::drop_idle`] skips it.
  pub fn plan_sweep(&mut self) -> Vec<u64> {
    if self.named.saturating_sub(self.live) < SWEEP_FLOOR {
      return Vec::new();
    }
    let kept = self.held_and_above();
    let mut doomed = Vec::new();
    let mut ageing = Vec::new();
    for (ino, _) in self.entries.named() {
      if ino == ROOT_INO || kept.contains(ino) {
        continue;
      }
      if self.idle.contains(ino) {
        doomed.push(ino);
      } else {
        ageing.push(ino);
      }
    }
    // A kept name is in use however it got there.
    self.idle.remove_all(&kept);
    for ino in ageing {
      self.idle.insert(ino);
    }
    doomed
  }

  /// Drop the planned names that are still idle and unheld. Returns how many.
  ///
  /// Idle is enough: a name only gains a held descendant through a lookup,
  /// and a lookup walks every name above it, which makes each one in use.
  pub fn drop_idle(&mut self, planned: &[u64]) -> usize {
    let mut dropped = 0;
    for ino in planned {
      if self.idle.contains(*ino) && self.live_of(*ino).is_none() {
        self.unname(*ino);
        dropped += 1;
      }
    }
    dropped
  }

  /// Give back what dropped names left behind: emptied pages, and the index's
  /// spare room once it is mostly empty. Returns the pages freed.
  ///
  /// Shrinking the index rehashes every name left (~500 ns each, the entry
  /// read for its key being a cache miss), so it waits until few are left --
  /// an idle mount -- rather than pausing a busy one for every sweep.
  pub fn compact(&mut self) -> usize {
    let pages = self.entries.free_empty_pages();
    if self.index.len() * 8 < self.index.capacity() {
      let (entries, hasher) = (&self.entries, &self.hasher);
      self.index.shrink_to_fit(|i| {
        let e = entries.get(*i).expect("an indexed number is named");
        Self::key_hash(hasher, e.parent, &e.name)
      });
    }
    if self.entries.sparse.len() * 8 < self.entries.sparse.capacity() {
      self.entries.sparse.shrink_to_fit();
    }
    pages
  }

  /// Every held number and every number above one: the names a sweep keeps.
  fn held_and_above(&self) -> Numbers {
    let mut kept = Numbers::default();
    for (ino, _) in self.entries.live() {
      let mut at = ino;
      // Up to the first number already kept: its ancestors are, too.
      for _ in 0..=MAX_DEPTH {
        if !kept.insert(at) || at == ROOT_INO {
          break;
        }
        match self.entries.get(at) {
          Some(entry) => at = entry.parent,
          None => break,
        }
      }
    }
    kept
  }

  /// Forget `ino`'s name. Its number is not handed out again.
  fn unname(&mut self, ino: u64) {
    self.unindex(ino);
    self.idle.remove(ino);
    if let Some(entry) = self.entries.get(ino) {
      self.name_bytes -= entry.name.len();
    }
    if ino < DENSE_LIMIT {
      if let Some(entry) = self.entries.get_mut(ino) {
        *entry = Entry::default();
      }
    } else {
      self.entries.sparse.remove(&ino);
    }
    self.named -= 1;
  }

  /// The stable inode number for a path, assigning one on first sight.
  ///
  /// Public because a mutation has to know the number *before* it writes the
  /// journal row: the row records it so a restarted daemon can hand out the same
  /// one, and a row that disagreed with the live table would make a path change
  /// identity across a restart for no reason.
  pub fn number_for_path(&mut self, path: &BytePath) -> u64 {
    self.number_for(path)
  }

  /// Adopt a number a node brought with it, unless the path already has one.
  ///
  /// Advisory rather than authoritative, and that direction matters: the kernel
  /// keeps a dentry's inode across a `rename(2)` without ever asking, so a live
  /// number always outranks a number recorded in the journal. The journal's copy
  /// is what a restart falls back to, when there are no dentries left to disagree
  /// with. For the same reason a number the kernel holds under another name
  /// keeps that name, and this path is numbered afresh.
  fn bind_if_absent(&mut self, path: &BytePath, ino: u64) {
    let bytes = path.as_bytes();
    if ino == ROOT_INO || self.resolve(bytes).is_some() {
      return;
    }
    if self.entries.get(ino).is_some() {
      if self.live_of(ino).is_some() {
        return;
      }
      self.unindex(ino);
    }
    let (parent, name) = split_parent(bytes);
    let parent = self.resolve_or_number(parent);
    self.name(ino, parent, name);
    if ino >= self.next && ino < gfs_overlay::OVERLAY_INO_BASE {
      self.next = ino + 1;
    }
  }

  /// Move a path and everything under it, keeping every inode number.
  ///
  /// The kernel does not re-look-up after a `rename(2)`: it relinks the dentry it
  /// already has, so the inode it will send in the *next* request for the new
  /// name is the one it learned under the old one. A table that did not follow
  /// would answer `readdir` for the destination out of the source's record, which
  /// is exactly what a moved directory listing empty looks like.
  /// Returns the moved live `(inode, new path)` pairs, so the caller can refresh
  /// the node behind each one: the record still holds whatever the path *used* to
  /// be backed by, and a moved directory whose record still says "base entry"
  /// makes `opendir` page a base listing that no longer describes it.
  ///
  /// The move itself is one name: whatever is under it names it by number.
  /// Only a directory has names under it, so only a directory's rename looks
  /// for moved records: a file's -- every lockfile Git commits into place,
  /// every editor's save -- moves one.
  pub fn rename_subtree(&mut self, from: &BytePath, to: &BytePath) -> Vec<(u64, BytePath)> {
    let Some(moving) = self.resolve(from.as_bytes()) else {
      return Vec::new();
    };
    if moving == ROOT_INO {
      return Vec::new();
    }
    let (to_parent, to_name) = split_parent(to.as_bytes());
    let to_parent = self.resolve_or_number(to_parent);
    if let Some(replaced) = self.child(to_parent, to_name) {
      if replaced != moving {
        self.unindex(replaced);
      }
    }
    self.unindex(moving);
    self.name(moving, to_parent, to_name);

    let snapshot = self.snapshot.as_deref();
    let may_have_children = self
      .live_of(moving)
      .is_none_or(|live| live.node.is_dir(snapshot));
    if !may_have_children {
      return vec![(moving, to.clone())];
    }
    let under: Vec<u64> = self
      .entries
      .live()
      .map(|(ino, _)| ino)
      .filter(|ino| self.is_under(*ino, moving))
      .collect();
    under
      .into_iter()
      .filter_map(|ino| Some((ino, self.path_of(ino)?)))
      .collect()
  }

  /// `unlink(2)` or `rmdir(2)` took `path` away: its number goes with the
  /// object it named, and whatever is created there next is numbered afresh.
  ///
  /// The kernel finds inodes by number. One it still holds for the removed
  /// object -- an open descriptor, an async `RELEASEDIR` from `rm -rf` still in
  /// flight -- would otherwise be handed back as the new object: a directory
  /// the VFS has marked dead, so creating anything in it is `ENOENT`, or a file
  /// whose old descriptor now reads the new bytes. The rename of a replaced
  /// destination does the same, for the same reason.
  pub fn removed(&mut self, path: &BytePath) {
    if let Some(ino) = self.resolve(path.as_bytes()) {
      if ino != ROOT_INO {
        self.unindex(ino);
      }
    }
  }

  /// Replace what a live inode is backed by, keeping its number and its counts.
  pub fn refresh(&mut self, ino: u64, node: Node) {
    self.set_node(ino, node);
  }

  /// Restore the numbers a previous process handed out.
  ///
  /// Without this a restarted daemon would re-issue a low number that a surviving
  /// journal row already claims, and two paths would share an inode. Parents
  /// first, so a directory row's number is not taken by numbering it as an
  /// ancestor of a row under it.
  pub fn seed(&mut self, entries: &[OverlayEntry]) {
    let mut by_depth: Vec<&OverlayEntry> = entries.iter().collect();
    by_depth.sort_by_key(|entry| entry.path.components().count());
    for entry in by_depth {
      self.bind_if_absent(&entry.path, entry.ino);
    }
  }

  /// Record a successful lookup, refreshing the node and incrementing the
  /// kernel's reference count.
  pub fn insert_lookup(&mut self, path: BytePath, node: Node) -> Record {
    if let Some(ino) = node.preferred_ino() {
      self.bind_if_absent(&path, ino);
    }
    let ino = self.number_for(&path);
    let generation = match self.live_mut(ino) {
      Some(live) => {
        live.lookups += 1;
        let generation = live.generation;
        self.set_node(ino, node.clone());
        generation
      }
      None => {
        let stored = self.store(ino, node.clone());
        self.hold(stored.content());
        self.entries.slot(ino).live = Some(Box::new(Live {
          node: stored,
          lookups: 1,
          generation: 0,
          opens: 0,
        }));
        self.live += 1;
        0
      }
    };
    Record {
      ino,
      path,
      node,
      generation: u64::from(generation),
    }
  }

  /// Record an entry returned by `readdirplus`, which counts as a lookup.
  ///
  /// Identical to [`InodeTable::insert_lookup`]; named separately because the
  /// reason is different, and because getting this wrong is a slow leak rather
  /// than a visible bug: the kernel sends one `forget` per `readdirplus` entry,
  /// and a table that did not count them would drop records out from under live
  /// inodes.
  pub fn insert_readdirplus(&mut self, path: BytePath, node: Node) -> Record {
    self.insert_lookup(path, node)
  }

  /// Drop `nlookup` of the kernel's references. Returns the record when this
  /// dropped it, so the caller can let go of what it kept for the inode.
  pub fn forget(&mut self, ino: u64, nlookup: u64) -> Option<Record> {
    if ino == ROOT_INO {
      return None;
    }
    let live = self.live_mut(ino)?;
    live.lookups = live.lookups.saturating_sub(nlookup);
    if live.lookups == 0 && live.opens == 0 {
      // Only the record. The name keeps its number, which is what makes the
      // number stable across a forget/lookup cycle.
      return self.remove_record(ino);
    }
    None
  }

  pub fn open(&mut self, ino: u64) {
    if let Some(live) = self.live_mut(ino) {
      live.opens += 1;
    }
  }

  pub fn close(&mut self, ino: u64) -> Option<Record> {
    let live = self.live_mut(ino)?;
    live.opens = live.opens.saturating_sub(1);
    if live.lookups == 0 && live.opens == 0 && ino != ROOT_INO {
      return self.remove_record(ino);
    }
    None
  }

  /// Re-point the table at another commit's root, and report what the kernel
  /// must be told to forget.
  ///
  /// Names are left completely alone. DESIGN.md section 8.2 promises a path
  /// in use keeps its inode number within the *mount*, and a re-pin does not
  /// end the mount — `gfs switch` is the same mount looking at a different
  /// commit, exactly as `git switch` is. Renumbering every path here would
  /// make every tool that compares `(device, inode)` see each file replaced.
  ///
  /// Records are also left alone, and that is deliberate rather than lazy. The
  /// kernel still holds a dentry for each one; dropping the record first would
  /// make the `getattr` it is entitled to send next answer `ESTALE` for a file
  /// that exists perfectly well on the new commit. Instead the caller
  /// invalidates the returned names, the kernel drops the dentries and sends
  /// `forget`, and the records leave through the door they normally leave by.
  /// The next access is a fresh `lookup` resolved against the new commit.
  ///
  /// Only the root is rewritten in place, because nothing ever invalidates it:
  /// inode 1 is never forgotten, so it would otherwise keep describing the tree
  /// the mount was created with.
  ///
  /// The result is `(parent inode, name)` pairs because that is what
  /// `FUSE_NOTIFY_INVAL_ENTRY` takes, and it is exactly what a name is.
  pub fn repin(
    &mut self,
    root: TreeEntryInfo,
    snapshot: Option<std::sync::Arc<TreeSnapshot>>,
  ) -> Vec<StaleEntry> {
    self.set_snapshot(snapshot);
    self.set_node(ROOT_INO, Node::Base(root));
    let held: Vec<u64> = self
      .entries
      .live()
      .map(|(ino, _)| ino)
      .filter(|ino| *ino != ROOT_INO)
      .collect();
    let mut stale = Vec::with_capacity(held.len());
    for ino in held {
      let Some(entry) = self.entries.get_mut(ino) else {
        continue;
      };
      // Every regular file the kernel may hold comes back as a new inode: the
      // pin has changed what its bytes are, and under writeback caching the
      // kernel would otherwise keep the old size. Directories keep theirs, so
      // a shell's working directory survives the switch.
      if let Some(live) = entry.live.as_deref_mut() {
        if live.node.is_regular_file(self.snapshot.as_deref()) {
          live.generation = live.generation.wrapping_add(1);
        }
      }
      if entry.name.is_empty() {
        continue;
      }
      stale.push(StaleEntry {
        parent: entry.parent,
        name: entry.name.to_vec(),
        ino: Some(ino),
      });
    }
    stale
  }

  /// A name the daemon created, rewrote or removed behind the kernel: the
  /// dentry to drop, whether the kernel holds it as present or as absent. A
  /// regular file the kernel holds moves to a new generation, so the kernel
  /// replaces the inode rather than trusting the size it cached (writeback
  /// cache). `None` when the kernel cannot hold the name at all: a dentry
  /// is only ever made by a lookup through its parent, which numbers it.
  pub fn behind_kernel(&mut self, path: &BytePath) -> Option<StaleEntry> {
    let (parent, name) = split_parent(path.as_bytes());
    if name.is_empty() {
      return None;
    }
    let parent = self.resolve(parent)?;
    let ino = self.child(parent, name);
    let snapshot = self.snapshot.clone();
    let ino = match ino.and_then(|ino| Some((ino, self.live_mut(ino)?))) {
      Some((ino, live)) => {
        if live.node.is_regular_file(snapshot.as_deref()) {
          live.generation = live.generation.wrapping_add(1);
        }
        Some(ino)
      }
      None => None,
    };
    Some(StaleEntry {
      parent,
      name: name.to_vec(),
      ino,
    })
  }

  /// Live records. Reported by `gfs inspect`, and the number that would grow
  /// without bound if `forget` were ignored.
  pub fn live(&self) -> usize {
    self.live
  }

  /// The heap the table holds, near enough: what its structures have room
  /// for, without the allocator's own overhead or an overlay entry's heap.
  pub fn heap_bytes(&self) -> usize {
    use std::mem::size_of;
    let pages = self.entries.pages.iter().flatten().count();
    pages * PAGE * size_of::<Entry>()
      + self.entries.pages.capacity() * size_of::<Option<Box<[Entry]>>>()
      + self.entries.sparse.capacity() * (size_of::<(u64, Entry)>() + 1)
      + self.index.capacity() * (size_of::<u64>() + 1)
      + self.name_bytes
      + self.live * size_of::<Live>()
      + self.idle.dense.capacity() * size_of::<u64>()
      + self.idle.sparse.capacity() * (size_of::<u64>() + 1)
  }

  /// Numbers with a name, the root's included: handed out and not swept.
  pub fn assigned(&self) -> usize {
    self.named
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use gfs_types::{EntryKind, HashAlgorithm, ObjectId};

  fn oid(byte: u8) -> ObjectId {
    ObjectId::from_raw(HashAlgorithm::Sha1, &[byte; 20]).unwrap()
  }

  fn entry(path: &str, kind: EntryKind) -> TreeEntryInfo {
    TreeEntryInfo {
      path: BytePath::new(path.as_bytes().to_vec()),
      kind,
      mode: 0o100_644,
      oid: oid(1),
      size: 0,
      symlink_target: None,
      blob_ticket: None,
    }
  }

  fn table() -> InodeTable {
    InodeTable::new(entry("", EntryKind::Directory))
  }

  #[test]
  fn the_root_is_present_before_any_lookup() {
    let table = table();
    assert!(table.get(ROOT_INO).is_some());
    assert_eq!(table.path(ROOT_INO).unwrap(), BytePath::root());
  }

  #[test]
  fn an_inode_number_survives_a_forget_and_lookup_cycle() {
    // The property the two-map split exists for. A build tool that cached
    // (device, inode) inside one job must not see the same path change identity.
    let mut table = table();
    let path = BytePath::new(b"src/main.rs".to_vec());
    let first = table
      .insert_lookup(
        path.clone(),
        Node::Base(entry("src/main.rs", EntryKind::Regular)),
      )
      .ino;

    table.forget(first, 1);
    assert!(table.get(first).is_none(), "the record is dropped");

    let second = table
      .insert_lookup(path, Node::Base(entry("src/main.rs", EntryKind::Regular)))
      .ino;
    assert_eq!(first, second, "the number must be stable");
  }

  #[test]
  fn distinct_paths_never_share_a_number() {
    let mut table = table();
    let a = table
      .insert_lookup(
        BytePath::new(b"a".to_vec()),
        Node::Base(entry("a", EntryKind::Regular)),
      )
      .ino;
    let b = table
      .insert_lookup(
        BytePath::new(b"b".to_vec()),
        Node::Base(entry("b", EntryKind::Regular)),
      )
      .ino;
    assert_ne!(a, b);
  }

  #[test]
  fn a_record_survives_forget_while_a_descriptor_is_open() {
    // The kernel may forget a name while a descriptor obtained through it is
    // still open. Dropping the record there would fail an in-progress read.
    let mut table = table();
    let ino = table
      .insert_lookup(
        BytePath::new(b"f".to_vec()),
        Node::Base(entry("f", EntryKind::Regular)),
      )
      .ino;
    table.open(ino);
    table.forget(ino, 1);
    assert!(table.get(ino).is_some(), "an open handle pins the record");
    table.close(ino);
    assert!(table.get(ino).is_none());
  }

  #[test]
  fn repeated_lookups_need_matching_forgets() {
    let mut table = table();
    let path = BytePath::new(b"x".to_vec());
    let node = Node::Base(entry("x", EntryKind::Regular));
    let ino = table.insert_lookup(path.clone(), node.clone()).ino;
    table.insert_lookup(path.clone(), node.clone());
    table.insert_lookup(path, node);

    table.forget(ino, 2);
    assert!(table.get(ino).is_some(), "one reference remains");
    table.forget(ino, 1);
    assert!(table.get(ino).is_none());
  }

  #[test]
  fn the_root_cannot_be_forgotten() {
    let mut table = table();
    table.forget(ROOT_INO, u64::MAX);
    assert!(table.get(ROOT_INO).is_some());
  }
}
