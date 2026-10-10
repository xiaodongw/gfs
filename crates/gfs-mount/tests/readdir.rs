//! Directory listings paged through `readdir`, against a mount whose
//! directories have no `opendir` handle (zero-message opendir, the local-mode
//! default), so every page is answered from a listing rebuilt for it.
//!
//! Its own binary: the mount here holds up to `UNOPENED_DESCRIPTORS` of its
//! own, which the descriptor bound in `zero_message.rs` does not allow for.

use std::os::fd::AsRawFd;

use gfs_test::mount::{on_fs, zero_message_forced_off, Job};

/// One `getdents64` into `buffer`, returning the bytes filled.
///
/// One small call is one FUSE `readdir`: `read_dir` asks for 32 KiB and would
/// hide the paging the caller is about. There is no safe wrapper in `std`;
/// the buffer outlives the call and its length is what the kernel is told.
#[allow(unsafe_code)]
fn getdents(directory: &std::fs::File, buffer: &mut [u8]) -> usize {
  let n = unsafe {
    libc::syscall(libc::SYS_getdents64, directory.as_raw_fd(), buffer.as_mut_ptr(), buffer.len())
  };
  assert!(n >= 0, "getdents64: {}", std::io::Error::last_os_error());
  n as usize
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_loop_that_unlinks_what_it_reads_empties_the_directory() {
  // With no `opendir` handle the listing is rebuilt for every `readdir`, so
  // an offset must name an entry, not a position: a reader that unlinks what
  // each page returned -- `rm -r`, `git clean` -- otherwise has the rest
  // renumbered under it and skips them (2 442 of 5 000 left with positions;
  // 78 with cookies that kept sequential names apart only by rank).
  let job = Job::local("basic", "main").await;
  let report = job.daemon.inspect();
  if !zero_message_forced_off() && !job.daemon.passthrough_active() {
    assert!(report.zero_message_opendir, "a local mount without passthrough has no `opendir`");
  }
  let ws = job.workspace.clone();
  on_fs(move || {
    let dir = ws.join("paged");
    std::fs::create_dir(&dir).unwrap();
    for i in 0..2_000 {
      std::fs::write(dir.join(format!("f{i:05}")), b"").unwrap();
    }
    let handle = std::fs::File::open(&dir).unwrap();
    let mut seen = std::collections::HashSet::new();
    let mut buffer = vec![0u8; 4096];
    loop {
      let n = getdents(&handle, &mut buffer);
      if n == 0 {
        break;
      }
      let mut at = 0;
      while at < n {
        let reclen = u16::from_ne_bytes([buffer[at + 16], buffer[at + 17]]) as usize;
        let name = &buffer[at + 19..at + reclen];
        let name = String::from_utf8_lossy(&name[..name.iter().position(|b| *b == 0).unwrap()]).into_owned();
        at += reclen;
        if name != "." && name != ".." {
          assert!(seen.insert(name.clone()), "{name} returned twice");
          std::fs::remove_file(dir.join(&name)).unwrap();
        }
      }
    }
    drop(handle);
    let left: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert!(left.is_empty(), "{} entries were never returned: {:?}", left.len(), &left[..left.len().min(5)]);
    std::fs::remove_dir(&dir).unwrap();
  })
  .await;
}
