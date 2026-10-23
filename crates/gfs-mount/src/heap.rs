//! A counting global allocator, so `gfs inspect` can put the daemon's live heap
//! beside its RSS.
//!
//! The two differ by whatever the allocator holds but the program does not:
//! on 2026-10-09 the host daemon had 9.4 GB of anonymous memory, nearly all of
//! it in glibc's per-thread arenas, and nothing could say how much of that was
//! live. A live heap far below RSS is fragmentation and an allocator problem; a
//! live heap close to RSS is a data structure to shrink.
//!
//! Sharded across cache lines by thread: the daemon allocates on ~80 threads,
//! and one shared counter would be a contended line on every allocation. The
//! shard is a thread-local index fixed at a thread's first allocation, so a
//! block freed on another thread lands in a different shard; only the sum is
//! meaningful, and that is all [`allocated`] reports.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};

const SHARDS: usize = 64;

#[repr(align(64))]
struct Shard(AtomicI64);

static COUNTS: [Shard; SHARDS] = [const { Shard(AtomicI64::new(0)) }; SHARDS];
static NEXT_SHARD: AtomicUsize = AtomicUsize::new(0);
static INSTALLED: AtomicBool = AtomicBool::new(false);

thread_local! {
  // `const` and `Copy`: initializing it cannot allocate, which a global
  // allocator's thread-local must not.
  static SHARD: Cell<usize> = const { Cell::new(usize::MAX) };
}

fn shard() -> &'static AtomicI64 {
  let index = SHARD
    .try_with(|cell| {
      let mut index = cell.get();
      if index == usize::MAX {
        index = NEXT_SHARD.fetch_add(1, Ordering::Relaxed) % SHARDS;
        cell.set(index);
      }
      index
    })
    // A thread being torn down has no thread-locals left.
    .unwrap_or(0);
  &COUNTS[index].0
}

/// An allocator -- the system's unless the binary picks another -- counting
/// the bytes it has handed out and not had back.
#[derive(Debug)]
pub struct Counting<A = System>(pub A);

// `GlobalAlloc` is an unsafe trait; every method forwards to the inner
// allocator with the caller's own arguments and adds only an atomic counter
// update.
#[allow(unsafe_code)]
unsafe impl<A: GlobalAlloc> GlobalAlloc for Counting<A> {
  unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
    let ptr = unsafe { self.0.alloc(layout) };
    if !ptr.is_null() {
      shard().fetch_add(layout.size() as i64, Ordering::Relaxed);
    }
    ptr
  }

  unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
    let ptr = unsafe { self.0.alloc_zeroed(layout) };
    if !ptr.is_null() {
      shard().fetch_add(layout.size() as i64, Ordering::Relaxed);
    }
    ptr
  }

  unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
    unsafe { self.0.dealloc(ptr, layout) };
    shard().fetch_sub(layout.size() as i64, Ordering::Relaxed);
  }

  unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
    let new = unsafe { self.0.realloc(ptr, layout, new_size) };
    if !new.is_null() {
      shard().fetch_add(new_size as i64 - layout.size() as i64, Ordering::Relaxed);
    }
    new
  }
}

/// Called by the binary that installs [`Counting`], so a report from a process
/// without it (the tests, an embedding) says nothing rather than zero.
pub fn mark_installed() {
  INSTALLED.store(true, Ordering::Relaxed);
}

/// Bytes Rust code has requested and not freed. Not libgit2's: it allocates
/// through `malloc` directly. A large zeroed buffer nothing has touched yet is
/// counted but not resident, so on a quiet daemon this can exceed
/// [`resident_anonymous`]; the signal is the other way round -- resident far
/// above live is the allocator's overhead. `None` when [`Counting`] is not the
/// global allocator.
pub fn allocated() -> Option<u64> {
  if !INSTALLED.load(Ordering::Relaxed) {
    return None;
  }
  let sum: i64 = COUNTS.iter().map(|s| s.0.load(Ordering::Relaxed)).sum();
  Some(sum.max(0) as u64)
}

/// The process's resident anonymous memory (`RssAnon`), which is what the
/// allocators -- Rust's and libgit2's -- hold, live or not.
pub fn resident_anonymous() -> Option<u64> {
  let status = std::fs::read_to_string("/proc/self/status").ok()?;
  let line = status.lines().find(|l| l.starts_with("RssAnon:"))?;
  let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
  Some(kb * 1024)
}
