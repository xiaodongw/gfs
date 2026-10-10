//! Latency distributions in fixed buckets, and a mutex that records how long
//! its callers waited.
//!
//! Here rather than in `gfs-mount` because the overlay's lock is in
//! `gfs-overlay`, and "what was the fsmonitor answer waiting on" (2026-10-09:
//! five minutes, cause unknown) needs the overlay lock and the inode table's
//! measured the same way.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LockResult, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::Instant;

/// Upper bounds of the buckets, in microseconds: 10 µs to a minute, roughly
/// 1-2.5-5 per decade. Slower than the last lands in `+Inf`.
pub const BUCKETS_MICROS: [u64; 21] = [
  10, 25, 50, 100, 250, 500, 1_000, 2_500, 5_000, 10_000, 25_000, 50_000, 100_000, 250_000,
  500_000, 1_000_000, 2_500_000, 5_000_000, 10_000_000, 30_000_000, 60_000_000,
];

/// A latency distribution: non-cumulative bucket counts (the last is `+Inf`),
/// and the count and sum Prometheus reports beside them.
#[derive(Debug, Default)]
pub struct Latency {
  pub buckets: [AtomicU64; BUCKETS_MICROS.len() + 1],
  pub count: AtomicU64,
  pub micros: AtomicU64,
}

impl Latency {
  pub fn observe(&self, micros: u64) {
    let bucket = BUCKETS_MICROS.partition_point(|&bound| bound < micros);
    self.buckets[bucket].fetch_add(1, Ordering::Relaxed);
    self.count.fetch_add(1, Ordering::Relaxed);
    self.micros.fetch_add(micros, Ordering::Relaxed);
  }
}

/// A `std` mutex that records, in [`TimedMutex::waits`], every acquisition
/// that had to wait and for how long. An uncontended acquisition records
/// nothing and costs one `try_lock`, so measuring a hot lock does not add a
/// shared cache line to every caller.
#[derive(Debug, Default)]
pub struct TimedMutex<T> {
  inner: Mutex<T>,
  waits: Latency,
}

impl<T> TimedMutex<T> {
  pub fn new(value: T) -> TimedMutex<T> {
    TimedMutex {
      inner: Mutex::new(value),
      waits: Latency::default(),
    }
  }

  /// [`Mutex::lock`], timed when it has to wait.
  pub fn lock(&self) -> LockResult<MutexGuard<'_, T>> {
    match self.inner.try_lock() {
      Ok(guard) => Ok(guard),
      Err(TryLockError::Poisoned(poisoned)) => Err(PoisonError::new(poisoned.into_inner())),
      Err(TryLockError::WouldBlock) => {
        let started = Instant::now();
        let guard = self.inner.lock();
        self
          .waits
          .observe(u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX));
        guard
      }
    }
  }

  /// The contended acquisitions so far.
  pub fn waits(&self) -> &Latency {
    &self.waits
  }
}
