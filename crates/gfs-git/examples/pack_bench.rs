//! `pack_bench <objects-dir> <oid-list> <threads> [libgit2]`: read every listed
//! blob through the lock-free reader (or libgit2) on N threads; report rate.
use std::sync::atomic::{AtomicUsize, Ordering};

fn raw(id: &str) -> [u8; 20] {
  let mut out = [0u8; 20];
  for (i, b) in out.iter_mut().enumerate() {
    *b = u8::from_str_radix(&id[i * 2..i * 2 + 2], 16).unwrap();
  }
  out
}

fn main() {
  let args: Vec<String> = std::env::args().collect();
  let objects = std::path::PathBuf::from(&args[1]);
  let ids: Vec<[u8; 20]> = std::fs::read_to_string(&args[2])
    .unwrap()
    .lines()
    .map(|l| raw(l.trim()))
    .collect();
  let threads: usize = args[3].parse().unwrap();
  let use_git2 = args.get(4).is_some_and(|a| a == "libgit2");
  let store = gfs_git::pack::ObjectStore::open(&objects).unwrap();
  let next = AtomicUsize::new(0);
  let bytes = AtomicUsize::new(0);
  let missing = AtomicUsize::new(0);
  let started = std::time::Instant::now();
  std::thread::scope(|s| {
    for _ in 0..threads {
      s.spawn(|| {
        let repo = use_git2.then(|| git2::Repository::open(objects.parent().unwrap()).unwrap());
        loop {
          let i = next.fetch_add(1, Ordering::Relaxed);
          let Some(id) = ids.get(i) else { break };
          let n = if let Some(repo) = &repo {
            repo.find_blob(git2::Oid::from_bytes(id).unwrap()).map(|b| b.content().len()).ok()
          } else {
            store.read_blob(id).unwrap_or_else(|e| panic!("{e}")).map(|b| b.len())
          };
          match n {
            Some(n) => { bytes.fetch_add(n, Ordering::Relaxed); }
            None => { missing.fetch_add(1, Ordering::Relaxed); }
          }
        }
      });
    }
  });
  let secs = started.elapsed().as_secs_f64();
  let io = std::fs::read_to_string("/proc/self/io").unwrap_or_default();
  let field = |name: &str| io.lines().find_map(|l| l.strip_prefix(name)).map(|v| v.trim().to_owned()).unwrap_or_default();
  let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
  let majflt = stat.rsplit(')').next().unwrap_or("").split_whitespace().nth(9).unwrap_or("?").to_owned();
  eprintln!("io: read_bytes={} syscr={} majflt={}", field("read_bytes:"), field("syscr:"), majflt);
  println!(
    "{} blobs, {} threads{}: {:.2} s, {:.0} blobs/s, {:.0} MB/s, {} missing",
    ids.len(), threads, if use_git2 { " (libgit2)" } else { "" }, secs,
    ids.len() as f64 / secs, bytes.load(Ordering::Relaxed) as f64 / secs / 1e6,
    missing.load(Ordering::Relaxed)
  );
}
