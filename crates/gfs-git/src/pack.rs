//! A reader of a repository's objects that many threads can use at once.
//!
//! libgit2 keeps every packfile in one process-wide cache and takes that
//! pack's locks (and a global window mutex) for each read, so threads reading
//! one big pack take turns: 1.45x on 16 threads at best, measured on universe.
//! A local-mode mount reads blobs for whatever the kernel asks, from as many
//! threads as there are callers, so that ceiling is the mount's ceiling. This
//! reader holds no lock while it reads: every pack and index is an open
//! descriptor read with `pread`, which the kernel serves from the page cache
//! concurrently, and nothing is mapped -- a mapped pack is resident memory
//! charged to the daemon, which libgit2's 1 GiB windows made gigabytes of.
//!
//! # What it reads, and what it leaves to libgit2
//!
//! Pack index v2 files (every Git since 1.5.2 writes them), the packs beside
//! them, offset and reference deltas, loose objects, and alternates. Anything
//! else -- an index v1, a pack it cannot parse, an object it does not find --
//! is a `None` or an error, and the caller asks libgit2, which is slower and
//! just as correct. The multi-pack-index is not read: each pack has its own
//! index anyway, and the pack that answered last is asked first.
//!
//! # Why it cannot serve wrong bytes
//!
//! Every object it returns is hashed and compared with the id it was asked
//! for. A parsing bug, a torn read, or a pack rewritten underneath produces an
//! error, never content.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use sha1::{Digest, Sha1};

/// The four object types a pack or a loose object can hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectKind {
  Commit,
  Tree,
  Blob,
  Tag,
}

impl ObjectKind {
  fn from_pack_type(t: u8) -> Option<ObjectKind> {
    match t {
      1 => Some(ObjectKind::Commit),
      2 => Some(ObjectKind::Tree),
      3 => Some(ObjectKind::Blob),
      4 => Some(ObjectKind::Tag),
      _ => None,
    }
  }

  fn from_name(name: &[u8]) -> Option<ObjectKind> {
    match name {
      b"commit" => Some(ObjectKind::Commit),
      b"tree" => Some(ObjectKind::Tree),
      b"blob" => Some(ObjectKind::Blob),
      b"tag" => Some(ObjectKind::Tag),
      _ => None,
    }
  }

  pub fn name(self) -> &'static str {
    match self {
      ObjectKind::Commit => "commit",
      ObjectKind::Tree => "tree",
      ObjectKind::Blob => "blob",
      ObjectKind::Tag => "tag",
    }
  }
}

const OFS_DELTA: u8 = 6;
const REF_DELTA: u8 = 7;

/// Longest delta chain followed before the pack is declared corrupt. Git's
/// own `pack.depth` default is 50 and `--aggressive` uses 250; a loop in a
/// corrupt pack must end somewhere.
const MAX_CHAIN: usize = 10_000;

/// How long a miss trusts the pack list before looking for new packs: a
/// fetch or a repack adds them while the daemon runs.
const RESCAN_AFTER: Duration = Duration::from_secs(1);

/// Bytes of reconstructed delta bases kept, across all threads. A blob at
/// the tip is usually a base itself or one delta away, but a deep chain read
/// twice -- two files sharing history -- should not be inflated twice.
const BASE_CACHE_BYTES: usize = 64 * 1024 * 1024;
const BASE_CACHE_SHARDS: usize = 16;

/// One `.idx` + `.pack` pair.
struct Pack {
  id: u32,
  path: PathBuf,
  index: File,
  data: File,
  data_len: u64,
  count: u32,
  fanout: Box<[u32; 256]>,
  /// Read-around windows recently asked of the kernel (index + 1; 0 empty),
  /// direct-mapped, so a run of objects in one window asks once.
  advised: [std::sync::atomic::AtomicU64; ADVISED_SLOTS],
}

/// Bytes around an entry asked of the kernel before it is read. See
/// [`Pack::read_around`].
fn read_around_bytes() -> u64 {
  static BYTES: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
  *BYTES.get_or_init(|| {
    std::env::var("GFS_PACK_READAROUND_KB")
      .ok()
      .and_then(|kb| kb.parse::<u64>().ok())
      .map_or(READ_AROUND_BYTES, |kb| kb * 1024)
  })
}

const READ_AROUND_BYTES: u64 = 128 * 1024;

/// Have the kernel read a whole pack index into the page cache, in the
/// background.
///
/// Every object lookup probes the index at a place its id alone decides, so
/// a cold index costs a disk read or two per object, on the reader's thread,
/// until most of it has been read anyway: universe's indexes are 1.1 GB, and
/// a walk of 1.9 M blobs reads nearly every page of them, 4 KiB at a time.
/// Read up front, they arrive in about a second of sequential I/O while the
/// mount is still starting. Page cache, not daemon memory: the kernel drops
/// it under pressure like any other file pages. `GFS_PACK_WARM_INDEX=0`
/// turns it off.
fn warm_index(index: &File) {
  static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
  if *OFF.get_or_init(|| std::env::var("GFS_PACK_WARM_INDEX").is_ok_and(|v| v == "0")) {
    return;
  }
  let Ok(index) = index.try_clone() else {
    return;
  };
  // Read, not `POSIX_FADV_WILLNEED`: the kernel caps one such request at a
  // readahead window (128 KiB here), so asking for the whole file reads its
  // first window. A sequential read gets the kernel's full readahead.
  let _ = std::thread::Builder::new()
    .name("gfs-idx-warm".to_owned())
    .spawn(move || {
      let mut buf = vec![0u8; 1 << 20];
      let mut at = 0u64;
      while let Ok(n) = index.read_at(&mut buf, at) {
        if n == 0 {
          break;
        }
        at += n as u64;
      }
    });
}
const ADVISED_SLOTS: usize = 64;

impl std::fmt::Debug for Pack {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Pack")
      .field("path", &self.path)
      .field("count", &self.count)
      .finish_non_exhaustive()
  }
}

/// Entries read per probe of the index's object-id table: a probe is one
/// `pread`, and object ids are uniform, so an interpolated guess lands within
/// a window this size of its target in two or three probes.
const PROBE_WINDOW: usize = 64;

impl Pack {
  fn open(id: u32, idx_path: &Path) -> io::Result<Pack> {
    let index = File::open(idx_path)?;
    let pack_path = idx_path.with_extension("pack");
    let data = File::open(&pack_path)?;
    let data_len = data.metadata()?.len();
    let mut head = [0u8; 8 + 256 * 4];
    index.read_exact_at(&mut head, 0)?;
    if head[..4] != [0xff, b't', b'O', b'c'] || u32::from_be_bytes(head[4..8].try_into().unwrap()) != 2
    {
      return Err(io::Error::new(io::ErrorKind::InvalidData, "not a version 2 pack index"));
    }
    let mut fanout = Box::new([0u32; 256]);
    for (i, slot) in fanout.iter_mut().enumerate() {
      let at = 8 + i * 4;
      *slot = u32::from_be_bytes(head[at..at + 4].try_into().unwrap());
    }
    let mut magic = [0u8; 4];
    data.read_exact_at(&mut magic, 0)?;
    if &magic != b"PACK" {
      return Err(io::Error::new(io::ErrorKind::InvalidData, "not a pack"));
    }
    warm_index(&index);
    Ok(Pack {
      id,
      path: pack_path,
      index,
      data,
      data_len,
      count: fanout[255],
      fanout,
      advised: std::array::from_fn(|_| std::sync::atomic::AtomicU64::new(0)),
    })
  }

  /// Ask the kernel for the aligned window around `offset` before reading
  /// there.
  ///
  /// A small `pread` at a random offset reads exactly its pages: the
  /// kernel's readahead leaves random reads alone. A fault in a mapping
  /// reads 128 KiB around itself instead, which is what made libgit2 (which
  /// maps packs) the faster reader of a cold pack for a tree walk: `git
  /// pack-objects` stores the blobs of nearby paths near each other, so the
  /// next file's blob usually arrived with this one's. Asking for the same
  /// window up front gets the same effect without a mapping in the
  /// daemon's address space. The request is asynchronous and cheap when the
  /// window is already cached; a run of objects in one window asks once.
  fn read_around(&self, offset: u64) {
    use std::os::fd::AsRawFd;
    let bytes = read_around_bytes();
    if bytes == 0 {
      return;
    }
    let window = offset / bytes;
    let slot = &self.advised[window as usize % ADVISED_SLOTS];
    if slot.swap(window + 1, std::sync::atomic::Ordering::Relaxed) == window + 1 {
      return;
    }
    let (Ok(start), Ok(len)) = (
      libc::off_t::try_from(window * bytes),
      libc::off_t::try_from(bytes),
    ) else {
      return;
    };
    // SAFETY: `posix_fadvise` reads no memory of ours; the descriptor is
    // this pack's, open for as long as `self` is. A failure only means no
    // read-around, so its result is ignored.
    #[allow(unsafe_code)]
    unsafe {
      libc::posix_fadvise(
        self.data.as_raw_fd(),
        start,
        len,
        libc::POSIX_FADV_WILLNEED,
      );
    }
  }

  const SHA_TABLE: u64 = 8 + 256 * 4;

  fn sha_at(&self, first: usize, out: &mut [u8]) -> io::Result<()> {
    self
      .index
      .read_exact_at(out, Self::SHA_TABLE + (first as u64) * 20)
  }

  /// The pack offset of an object, if this pack has it.
  fn find(&self, oid: &[u8; 20]) -> io::Result<Option<u64>> {
    let first = oid[0] as usize;
    let mut lo = if first == 0 { 0 } else { self.fanout[first - 1] as usize };
    let mut hi = self.fanout[first] as usize;
    if lo >= hi {
      return Ok(None);
    }
    let key = |id: &[u8]| u64::from_be_bytes(id[..8].try_into().unwrap());
    let target = key(oid);
    // Keys bounding [lo, hi): the bucket shares its first byte.
    let mut klo = (first as u64) << 56;
    let mut khi = ((first as u64) << 56) | ((1u64 << 56) - 1);
    let mut window = vec![0u8; PROBE_WINDOW * 20];
    loop {
      let n = hi - lo;
      let start = if n <= PROBE_WINDOW {
        lo
      } else {
        let span = (khi - klo).max(1) as u128;
        let frac = (target.saturating_sub(klo)) as u128;
        let guess = lo + ((frac * n as u128) / span) as usize;
        guess
          .saturating_sub(PROBE_WINDOW / 2)
          .clamp(lo, hi - PROBE_WINDOW)
      };
      let len = (hi - start).min(PROBE_WINDOW);
      let buf = &mut window[..len * 20];
      self.sha_at(start, buf)?;
      let entry = |i: usize| &buf[i * 20..i * 20 + 20];
      if oid.as_slice() < entry(0) {
        if start == lo {
          return Ok(None);
        }
        hi = start;
        khi = key(entry(0));
        continue;
      }
      if oid.as_slice() > entry(len - 1) {
        if start + len == hi {
          return Ok(None);
        }
        lo = start + len;
        klo = key(entry(len - 1));
        continue;
      }
      // Inside the window: it is here or nowhere.
      let (mut a, mut b) = (0usize, len);
      while a < b {
        let mid = (a + b) / 2;
        match entry(mid).cmp(oid.as_slice()) {
          std::cmp::Ordering::Less => a = mid + 1,
          std::cmp::Ordering::Greater => b = mid,
          std::cmp::Ordering::Equal => return self.offset_of(start + mid).map(Some),
        }
      }
      return Ok(None);
    }
  }

  fn offset_of(&self, position: usize) -> io::Result<u64> {
    let n = self.count as u64;
    let off32_table = Self::SHA_TABLE + n * 24;
    let mut word = [0u8; 4];
    self
      .index
      .read_exact_at(&mut word, off32_table + position as u64 * 4)?;
    let small = u32::from_be_bytes(word);
    if small & 0x8000_0000 == 0 {
      return Ok(u64::from(small));
    }
    let large = u64::from(small & 0x7fff_ffff);
    let mut big = [0u8; 8];
    self
      .index
      .read_exact_at(&mut big, off32_table + n * 4 + large * 8)?;
    Ok(u64::from_be_bytes(big))
  }

  /// The entry header at `offset`: type, inflated size, where the zlib
  /// stream starts, and the base of a delta.
  fn entry(&self, offset: u64) -> io::Result<EntryHeader> {
    let mut buf = [0u8; 32];
    let want = (self.data_len.saturating_sub(offset)).min(32) as usize;
    if want == 0 {
      return Err(corrupt("an entry offset past the end of the pack"));
    }
    self.read_around(offset);
    self.data.read_exact_at(&mut buf[..want], offset)?;
    let buf = &buf[..want];
    let mut i = 0;
    let mut c = *buf.first().ok_or_else(|| corrupt("empty entry"))?;
    i += 1;
    let kind = (c >> 4) & 7;
    let mut size = u64::from(c & 15);
    let mut shift = 4;
    while c & 0x80 != 0 {
      c = *buf.get(i).ok_or_else(|| corrupt("entry size runs off its header"))?;
      i += 1;
      if shift > 60 {
        return Err(corrupt("entry size overflows"));
      }
      size |= u64::from(c & 0x7f) << shift;
      shift += 7;
    }
    let base = match kind {
      OFS_DELTA => {
        let mut c = *buf.get(i).ok_or_else(|| corrupt("delta offset missing"))?;
        i += 1;
        let mut back = u64::from(c & 0x7f);
        while c & 0x80 != 0 {
          c = *buf.get(i).ok_or_else(|| corrupt("delta offset runs off its header"))?;
          i += 1;
          back = back
            .checked_add(1)
            .and_then(|b| b.checked_mul(128))
            .ok_or_else(|| corrupt("delta offset overflows"))?
            | u64::from(c & 0x7f);
        }
        let at = offset
          .checked_sub(back)
          .filter(|_| back > 0)
          .ok_or_else(|| corrupt("delta base before the pack"))?;
        Base::Offset(at)
      }
      REF_DELTA => {
        let id: [u8; 20] = buf
          .get(i..i + 20)
          .ok_or_else(|| corrupt("delta base id missing"))?
          .try_into()
          .unwrap();
        i += 20;
        Base::Id(id)
      }
      1..=4 => Base::None,
      _ => return Err(corrupt("unknown entry type")),
    };
    Ok(EntryHeader {
      kind,
      size,
      data: offset + i as u64,
      base,
    })
  }

  /// Inflate the zlib stream at `at` into exactly `size` bytes.
  fn inflate(&self, at: u64, size: u64) -> io::Result<Vec<u8>> {
    let size = usize::try_from(size).map_err(|_| corrupt("object too large"))?;
    // One extra byte of room, so a stream longer than its header says shows
    // up as a length mismatch instead of a stall.
    let mut out = Vec::with_capacity(size + 1);
    let mut z = flate2::Decompress::new(true);
    // Compressed data is rarely longer than its result plus zlib's framing;
    // asking for that much makes a small object one `pread`.
    let mut chunk = vec![0u8; (size + 64).clamp(512, 256 * 1024)];
    let mut pos = at;
    loop {
      let n = self.data.read_at(&mut chunk, pos)?;
      if n == 0 {
        return Err(corrupt("a zlib stream runs off the end of the pack"));
      }
      let (in_before, out_before) = (z.total_in(), z.total_out());
      let status = z
        .decompress_vec(&chunk[..n], &mut out, flate2::FlushDecompress::None)
        .map_err(|e| corrupt(&format!("inflating an object: {e}")))?;
      pos += z.total_in() - in_before;
      if status == flate2::Status::StreamEnd {
        break;
      }
      if z.total_in() == in_before && z.total_out() == out_before {
        return Err(corrupt("a zlib stream makes no progress"));
      }
      if out.len() > size {
        break;
      }
    }
    if out.len() != size {
      return Err(corrupt("an object inflates to the wrong size"));
    }
    Ok(out)
  }

  /// The first bytes of an entry's zlib stream, for a delta's result size.
  fn inflate_prefix(&self, at: u64, want: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(want);
    let mut z = flate2::Decompress::new(true);
    let mut chunk = [0u8; 256];
    let mut pos = at;
    while out.len() < want {
      let n = self.data.read_at(&mut chunk, pos)?;
      if n == 0 {
        break;
      }
      let (in_before, out_before) = (z.total_in(), z.total_out());
      let status = z
        .decompress_vec(&chunk[..n], &mut out, flate2::FlushDecompress::None)
        .map_err(|e| corrupt(&format!("inflating a delta header: {e}")))?;
      pos += z.total_in() - in_before;
      if status == flate2::Status::StreamEnd
        || (z.total_in() == in_before && z.total_out() == out_before)
      {
        break;
      }
    }
    Ok(out)
  }
}

#[derive(Clone, Copy, Debug)]
enum Base {
  None,
  Offset(u64),
  Id([u8; 20]),
}

#[derive(Clone, Copy, Debug)]
struct EntryHeader {
  kind: u8,
  size: u64,
  data: u64,
  base: Base,
}

fn corrupt(what: &str) -> io::Error {
  io::Error::new(io::ErrorKind::InvalidData, what.to_owned())
}

/// Reconstructed objects that are delta bases, by pack and offset.
struct BaseCache {
  shards: Vec<Mutex<BaseShard>>,
}

#[derive(Default)]
struct BaseShard {
  bytes: usize,
  map: HashMap<(u32, u64), (ObjectKind, Arc<Vec<u8>>)>,
  order: VecDeque<(u32, u64)>,
}

impl BaseCache {
  fn new() -> BaseCache {
    BaseCache {
      shards: (0..BASE_CACHE_SHARDS)
        .map(|_| Mutex::new(BaseShard::default()))
        .collect(),
    }
  }

  fn shard(&self, key: (u32, u64)) -> &Mutex<BaseShard> {
    let h = (key.1 ^ (u64::from(key.0) << 48)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    &self.shards[(h >> 60) as usize % BASE_CACHE_SHARDS]
  }

  fn get(&self, key: (u32, u64)) -> Option<(ObjectKind, Arc<Vec<u8>>)> {
    self
      .shard(key)
      .lock()
      .expect("base cache")
      .map
      .get(&key)
      .cloned()
  }

  fn put(&self, key: (u32, u64), kind: ObjectKind, bytes: Arc<Vec<u8>>) {
    let cap = BASE_CACHE_BYTES / BASE_CACHE_SHARDS;
    if bytes.len() > cap / 4 {
      return;
    }
    let mut shard = self.shard(key).lock().expect("base cache");
    if shard.map.contains_key(&key) {
      return;
    }
    shard.bytes += bytes.len();
    shard.map.insert(key, (kind, bytes));
    shard.order.push_back(key);
    while shard.bytes > cap {
      let Some(old) = shard.order.pop_front() else { break };
      if let Some((_, evicted)) = shard.map.remove(&old) {
        shard.bytes -= evicted.len();
      }
    }
  }
}

/// Counters for what the reader did, for the daemon's gauges.
#[derive(Debug, Default, Clone, Copy)]
pub struct StoreStats {
  pub packs: usize,
  pub reads: u64,
  pub misses: u64,
}

/// Every object a repository can see: its packs, its loose objects, and its
/// alternates', read without locks.
pub struct ObjectStore {
  dirs: Vec<PathBuf>,
  packs: RwLock<Arc<Vec<Arc<Pack>>>>,
  scanned: Mutex<Instant>,
  next_id: AtomicU32,
  /// The pack that answered last, asked first.
  hint: AtomicUsize,
  bases: BaseCache,
  reads: std::sync::atomic::AtomicU64,
  misses: std::sync::atomic::AtomicU64,
}

impl std::fmt::Debug for ObjectStore {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("ObjectStore")
      .field("dirs", &self.dirs)
      .finish_non_exhaustive()
  }
}

impl ObjectStore {
  /// Open a repository's object store: `objects_dir` and every alternate it
  /// names, transitively.
  pub fn open(objects_dir: &Path) -> io::Result<Arc<ObjectStore>> {
    let mut dirs = Vec::new();
    collect_alternates(objects_dir, &mut dirs, 0);
    let store = ObjectStore {
      dirs,
      packs: RwLock::new(Arc::new(Vec::new())),
      scanned: Mutex::new(Instant::now()),
      next_id: AtomicU32::new(0),
      hint: AtomicUsize::new(0),
      bases: BaseCache::new(),
      reads: Default::default(),
      misses: Default::default(),
    };
    store.rescan();
    Ok(Arc::new(store))
  }

  pub fn stats(&self) -> StoreStats {
    StoreStats {
      packs: self.packs.read().expect("pack list").len(),
      reads: self.reads.load(Ordering::Relaxed),
      misses: self.misses.load(Ordering::Relaxed),
    }
  }

  /// Re-read the pack directories, keeping every pack already open (an
  /// in-flight read holds its own reference) and adding new ones, biggest
  /// first so a cold lookup asks the pack most likely to have the object.
  fn rescan(&self) {
    let current = Arc::clone(&self.packs.read().expect("pack list"));
    let mut by_path: HashMap<PathBuf, Arc<Pack>> = current
      .iter()
      .map(|p| (p.path.with_extension("idx"), Arc::clone(p)))
      .collect();
    let mut next = Vec::new();
    for dir in &self.dirs {
      let Ok(listing) = std::fs::read_dir(dir.join("pack")) else {
        continue;
      };
      for entry in listing.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("idx") {
          continue;
        }
        if let Some(open) = by_path.remove(&path) {
          next.push(open);
          continue;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        match Pack::open(id, &path) {
          Ok(pack) => next.push(Arc::new(pack)),
          Err(e) => tracing::debug!(pack = %path.display(), "pack reader skips a pack: {e}"),
        }
      }
    }
    next.sort_by_key(|p| std::cmp::Reverse(p.count));
    *self.packs.write().expect("pack list") = Arc::new(next);
    *self.scanned.lock().expect("scan time") = Instant::now();
  }

  fn locate_in(&self, packs: &[Arc<Pack>], oid: &[u8; 20]) -> io::Result<Option<(Arc<Pack>, u64)>> {
    if packs.is_empty() {
      return Ok(None);
    }
    let hint = self.hint.load(Ordering::Relaxed) % packs.len();
    if let Some(offset) = packs[hint].find(oid)? {
      return Ok(Some((Arc::clone(&packs[hint]), offset)));
    }
    for (i, pack) in packs.iter().enumerate() {
      if i == hint {
        continue;
      }
      if let Some(offset) = pack.find(oid)? {
        self.hint.store(i, Ordering::Relaxed);
        return Ok(Some((Arc::clone(pack), offset)));
      }
    }
    Ok(None)
  }

  /// Where an object is packed, rescanning once for a pack added since.
  fn locate(&self, oid: &[u8; 20]) -> io::Result<Option<(Arc<Pack>, u64)>> {
    let packs = Arc::clone(&self.packs.read().expect("pack list"));
    if let Some(found) = self.locate_in(&packs, oid)? {
      return Ok(Some(found));
    }
    let stale = self.scanned.lock().expect("scan time").elapsed() > RESCAN_AFTER;
    if stale {
      self.rescan();
      let packs = Arc::clone(&self.packs.read().expect("pack list"));
      return self.locate_in(&packs, oid);
    }
    Ok(None)
  }

  /// An object's type and bytes, verified against its id. `Ok(None)` when no
  /// pack and no loose file has it.
  pub fn read(&self, oid: &[u8; 20]) -> io::Result<Option<(ObjectKind, Vec<u8>)>> {
    self.reads.fetch_add(1, Ordering::Relaxed);
    let found = match self.locate(oid)? {
      Some((pack, offset)) => Some(self.read_packed(&pack, offset)?),
      None => self.read_loose(oid)?,
    };
    let Some((kind, bytes)) = found else {
      self.misses.fetch_add(1, Ordering::Relaxed);
      return Ok(None);
    };
    if object_id(kind, &bytes) != *oid {
      return Err(corrupt("an object does not hash to its id"));
    }
    Ok(Some((kind, bytes)))
  }

  /// A blob's bytes, verified. `Ok(None)` for an absent object; an error for
  /// an object that is not a blob or could not be read.
  pub fn read_blob(&self, oid: &[u8; 20]) -> io::Result<Option<Vec<u8>>> {
    match self.read(oid)? {
      None => Ok(None),
      Some((ObjectKind::Blob, bytes)) => Ok(Some(bytes)),
      Some(_) => Err(io::Error::new(io::ErrorKind::InvalidInput, "not a blob")),
    }
  }

  /// An object's type and size without reconstructing it: a delta's result
  /// size is the second number at the front of the delta.
  pub fn header(&self, oid: &[u8; 20]) -> io::Result<Option<(ObjectKind, u64)>> {
    let Some((pack, offset)) = self.locate(oid)? else {
      return Ok(self.read_loose(oid)?.map(|(k, b)| (k, b.len() as u64)));
    };
    let mut entry = pack.entry(offset)?;
    let mut pack = pack;
    let mut size = None;
    for _ in 0..MAX_CHAIN {
      if let Some(kind) = ObjectKind::from_pack_type(entry.kind) {
        return Ok(Some((kind, size.unwrap_or(entry.size))));
      }
      if size.is_none() {
        let front = pack.inflate_prefix(entry.data, 20)?;
        let mut at = 0;
        let _source = varint(&front, &mut at)?;
        size = Some(varint(&front, &mut at)?);
      }
      let (next_pack, next) = self.base_of(&pack, &entry)?;
      entry = next_pack.entry(next)?;
      pack = next_pack;
    }
    Err(corrupt("a delta chain does not end"))
  }

  fn base_of(&self, pack: &Arc<Pack>, entry: &EntryHeader) -> io::Result<(Arc<Pack>, u64)> {
    match entry.base {
      Base::Offset(at) => Ok((Arc::clone(pack), at)),
      Base::Id(id) => self
        .locate(&id)?
        .ok_or_else(|| corrupt("a delta's base object is missing")),
      Base::None => Err(corrupt("not a delta")),
    }
  }

  fn read_packed(&self, pack: &Arc<Pack>, offset: u64) -> io::Result<(ObjectKind, Vec<u8>)> {
    // Walk to the base, remembering each delta on the way.
    let mut chain: Vec<(Arc<Pack>, u64, EntryHeader)> = Vec::new();
    let mut at = (Arc::clone(pack), offset);
    let (kind, mut bytes): (ObjectKind, Arc<Vec<u8>>) = loop {
      if !chain.is_empty() {
        if let Some(hit) = self.bases.get((at.0.id, at.1)) {
          break hit;
        }
      }
      let entry = at.0.entry(at.1)?;
      if let Some(kind) = ObjectKind::from_pack_type(entry.kind) {
        break (kind, Arc::new(at.0.inflate(entry.data, entry.size)?));
      }
      if chain.len() >= MAX_CHAIN {
        return Err(corrupt("a delta chain does not end"));
      }
      let next = self.base_of(&at.0, &entry)?;
      chain.push((Arc::clone(&at.0), at.1, entry));
      at = next;
    };
    // The base, then every delta from the innermost out. Each intermediate
    // result is a base of the next, and worth keeping for the next reader.
    if !chain.is_empty() {
      self.bases.put((at.0.id, at.1), kind, Arc::clone(&bytes));
    }
    while let Some((p, off, entry)) = chain.pop() {
      let delta = p.inflate(entry.data, entry.size)?;
      let result = Arc::new(apply_delta(&bytes, &delta)?);
      if !chain.is_empty() {
        self.bases.put((p.id, off), kind, Arc::clone(&result));
      }
      bytes = result;
    }
    let bytes = Arc::try_unwrap(bytes).unwrap_or_else(|shared| (*shared).clone());
    Ok((kind, bytes))
  }

  fn read_loose(&self, oid: &[u8; 20]) -> io::Result<Option<(ObjectKind, Vec<u8>)>> {
    let hex = hex(oid);
    for dir in &self.dirs {
      let path = dir.join(&hex[..2]).join(&hex[2..]);
      let raw = match std::fs::read(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
        Err(e) => return Err(e),
      };
      let mut out = Vec::new();
      let mut z = flate2::Decompress::new(true);
      out.reserve(raw.len() * 4 + 64);
      loop {
        let consumed = z.total_in() as usize;
        let status = z
          .decompress_vec(&raw[consumed..], &mut out, flate2::FlushDecompress::Finish)
          .map_err(|e| corrupt(&format!("inflating a loose object: {e}")))?;
        if status == flate2::Status::StreamEnd {
          break;
        }
        if out.len() == out.capacity() {
          out.reserve(out.capacity().max(4096));
        } else if z.total_in() as usize == consumed {
          return Err(corrupt("a loose object is truncated"));
        }
      }
      let nul = out
        .iter()
        .position(|b| *b == 0)
        .ok_or_else(|| corrupt("a loose object has no header"))?;
      let header = &out[..nul];
      let space = header
        .iter()
        .position(|b| *b == b' ')
        .ok_or_else(|| corrupt("a loose object header has no size"))?;
      let kind =
        ObjectKind::from_name(&header[..space]).ok_or_else(|| corrupt("unknown loose object type"))?;
      let size: usize = std::str::from_utf8(&header[space + 1..])
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| corrupt("a loose object size does not parse"))?;
      let body = out.split_off(nul + 1);
      if body.len() != size {
        return Err(corrupt("a loose object has the wrong size"));
      }
      return Ok(Some((kind, body)));
    }
    Ok(None)
  }
}

/// The object id Git would give these bytes.
pub fn object_id(kind: ObjectKind, bytes: &[u8]) -> [u8; 20] {
  let mut hasher = Sha1::new();
  hasher.update(kind.name().as_bytes());
  hasher.update(b" ");
  hasher.update(bytes.len().to_string().as_bytes());
  hasher.update([0u8]);
  hasher.update(bytes);
  hasher.finalize().into()
}

fn hex(oid: &[u8; 20]) -> String {
  oid.iter().map(|b| format!("{b:02x}")).collect()
}

fn varint(bytes: &[u8], at: &mut usize) -> io::Result<u64> {
  let mut value = 0u64;
  let mut shift = 0;
  loop {
    let c = *bytes.get(*at).ok_or_else(|| corrupt("a delta header is truncated"))?;
    *at += 1;
    if shift > 63 {
      return Err(corrupt("a delta size overflows"));
    }
    value |= u64::from(c & 0x7f) << shift;
    shift += 7;
    if c & 0x80 == 0 {
      return Ok(value);
    }
  }
}

/// Git's delta format: the source and result sizes, then copy and insert
/// instructions.
fn apply_delta(base: &[u8], delta: &[u8]) -> io::Result<Vec<u8>> {
  let mut at = 0;
  let source = varint(delta, &mut at)?;
  let size = varint(delta, &mut at)?;
  if source != base.len() as u64 {
    return Err(corrupt("a delta's base has the wrong size"));
  }
  let size = usize::try_from(size).map_err(|_| corrupt("a delta result is too large"))?;
  let mut out = Vec::with_capacity(size);
  while at < delta.len() {
    let op = delta[at];
    at += 1;
    if op & 0x80 != 0 {
      let mut offset = 0usize;
      let mut len = 0usize;
      for bit in 0..4 {
        if op & (1 << bit) != 0 {
          let b = *delta.get(at).ok_or_else(|| corrupt("a copy runs off the delta"))?;
          at += 1;
          offset |= usize::from(b) << (8 * bit);
        }
      }
      for bit in 0..3 {
        if op & (0x10 << bit) != 0 {
          let b = *delta.get(at).ok_or_else(|| corrupt("a copy runs off the delta"))?;
          at += 1;
          len |= usize::from(b) << (8 * bit);
        }
      }
      if len == 0 {
        len = 0x10000;
      }
      let end = offset
        .checked_add(len)
        .filter(|end| *end <= base.len())
        .ok_or_else(|| corrupt("a copy reads past its base"))?;
      out.extend_from_slice(&base[offset..end]);
    } else if op != 0 {
      let len = usize::from(op);
      let end = at
        .checked_add(len)
        .filter(|end| *end <= delta.len())
        .ok_or_else(|| corrupt("an insert runs off the delta"))?;
      out.extend_from_slice(&delta[at..end]);
      at = end;
    } else {
      return Err(corrupt("a reserved delta instruction"));
    }
    if out.len() > size {
      return Err(corrupt("a delta writes past its result"));
    }
  }
  if out.len() != size {
    return Err(corrupt("a delta result has the wrong size"));
  }
  Ok(out)
}

/// `objects_dir`, then every directory its `info/alternates` names, depth
/// first, each once. Git stops at five levels; so does this.
fn collect_alternates(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
  let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
  if depth > 5 || out.contains(&dir) {
    return;
  }
  out.push(dir.clone());
  let Ok(text) = std::fs::read_to_string(dir.join("info").join("alternates")) else {
    return;
  };
  for line in text.lines() {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
      continue;
    }
    let path = Path::new(line);
    let path = if path.is_absolute() {
      path.to_path_buf()
    } else {
      dir.join(path)
    };
    collect_alternates(&path, out, depth + 1);
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_delta_copies_and_inserts() {
    let base = b"hello, world".to_vec();
    // source 12, result 11: copy "hello" (offset 0, len 5), insert " you", copy "ld" ...
    let mut delta = vec![12u8, 11u8];
    delta.extend_from_slice(&[0x80 | 0x10, 5]); // copy offset 0 (omitted), len 5
    delta.extend_from_slice(&[4, b' ', b'y', b'o', b'u']);
    delta.extend_from_slice(&[0x80 | 0x01 | 0x10, 10, 2]); // copy offset 10, len 2
    assert_eq!(apply_delta(&base, &delta).unwrap(), b"hello yould");
  }

  #[test]
  fn a_delta_with_a_wrong_base_size_is_refused() {
    assert!(apply_delta(b"abc", &[4, 1, 1, b'x']).is_err());
  }
}
