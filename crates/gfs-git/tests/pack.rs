//! The lock-free object reader against stock Git: every object of a repacked
//! fixture (so deltas, both kinds) and of a loose one reads back byte for byte
//! as `git cat-file` prints it.

use std::io::Write;
use std::process::{Command, Stdio};

use gfs_git::pack::{ObjectKind, ObjectStore};

fn all_objects(repo: &std::path::Path) -> Vec<(String, String)> {
  let out = gfs_test::git(
    repo,
    &[
      "cat-file",
      "--batch-all-objects",
      "--batch-check=%(objectname) %(objecttype)",
    ],
  )
  .unwrap();
  out
    .lines()
    .map(|l| {
      let (id, kind) = l.split_once(' ').unwrap();
      (id.to_owned(), kind.to_owned())
    })
    .collect()
}

fn git_bytes(repo: &std::path::Path, id: &str) -> Vec<u8> {
  let mut child = Command::new("git")
    .arg("-C")
    .arg(repo)
    .args(["cat-file", "--batch"])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .spawn()
    .unwrap();
  child
    .stdin
    .take()
    .unwrap()
    .write_all(format!("{id}\n").as_bytes())
    .unwrap();
  let out = child.wait_with_output().unwrap().stdout;
  let header_end = out.iter().position(|b| *b == b'\n').unwrap();
  let size: usize = std::str::from_utf8(&out[..header_end])
    .unwrap()
    .rsplit(' ')
    .next()
    .unwrap()
    .parse()
    .unwrap();
  out[header_end + 1..header_end + 1 + size].to_vec()
}

fn raw(id: &str) -> [u8; 20] {
  let mut out = [0u8; 20];
  for (i, byte) in out.iter_mut().enumerate() {
    *byte = u8::from_str_radix(&id[i * 2..i * 2 + 2], 16).unwrap();
  }
  out
}

fn check_every_object(repo: &std::path::Path) -> usize {
  let store = ObjectStore::open(&repo.join("objects")).unwrap();
  let objects = all_objects(repo);
  assert!(!objects.is_empty());
  for (id, kind) in &objects {
    let (got_kind, bytes) = store
      .read(&raw(id))
      .unwrap()
      .unwrap_or_else(|| panic!("{id} not found"));
    assert_eq!(got_kind.name(), kind, "{id}");
    assert_eq!(bytes, git_bytes(repo, id), "{id}");
    let (header_kind, size) = store.header(&raw(id)).unwrap().unwrap();
    assert_eq!((header_kind, size), (got_kind, bytes.len() as u64), "{id}");
  }
  objects.len()
}

/// A repository whose files change a little in each of many commits, so a
/// repack stores most versions as deltas of each other.
fn history(dir: &std::path::Path) -> std::path::PathBuf {
  let work = dir.join("work");
  gfs_test::git(dir, &["init", "--quiet", "-b", "main", work.to_str().unwrap()]).unwrap();
  let mut text = String::new();
  for round in 0..40 {
    for line in 0..200 {
      text.push_str(&format!("round {round} line {line} {}\n", "x".repeat(line % 37)));
    }
    std::fs::write(work.join("a.txt"), &text).unwrap();
    std::fs::write(work.join("b.txt"), text.replace("line", "row")).unwrap();
    std::fs::write(work.join(format!("small-{}.txt", round % 7)), format!("{round}\n")).unwrap();
    gfs_test::git(&work, &["add", "-A"]).unwrap();
    gfs_test::git(&work, &["commit", "--quiet", "-m", &format!("round {round}")]).unwrap();
  }
  let repo = dir.join("history.git");
  gfs_test::git(
    dir,
    &["clone", "--bare", "--quiet", work.to_str().unwrap(), repo.to_str().unwrap()],
  )
  .unwrap();
  repo
}

#[test]
fn every_object_of_a_repacked_repository_reads_back_as_git_prints_it() {
  let dir = tempfile::tempdir().unwrap();
  let repo = history(dir.path());
  // Aggressive offset deltas first, then reference deltas.
  gfs_test::git(&repo, &["repack", "-a", "-d", "-f", "--depth=50", "--window=250", "-q"]).unwrap();
  let pack = std::fs::read_dir(repo.join("objects/pack"))
    .unwrap()
    .flatten()
    .map(|e| e.path())
    .find(|p| p.extension().is_some_and(|x| x == "idx"))
    .unwrap();
  let verify = gfs_test::git(&repo, &["verify-pack", "-v", pack.to_str().unwrap()]).unwrap();
  assert!(
    verify.contains("chain length = 10"),
    "the repack should produce long delta chains:\n{verify}"
  );
  let n = check_every_object(&repo);
  assert!(n > 100, "{n} objects");
  gfs_test::git(
    &repo,
    &["-c", "repack.useDeltaBaseOffset=false", "repack", "-a", "-d", "-f", "-q"],
  )
  .unwrap();
  check_every_object(&repo);
}

#[test]
fn loose_objects_and_alternates_are_read_and_absent_ones_are_none() {
  let dir = tempfile::tempdir().unwrap();
  let repo = dir.path().join("borrower.git");
  gfs_test::git(dir.path(), &["init", "--bare", "--quiet", repo.to_str().unwrap()]).unwrap();
  let lender = gfs_test::bare("basic").join("objects");
  std::fs::write(
    repo.join("objects/info/alternates"),
    format!("{}\n", lender.display()),
  )
  .unwrap();
  // One loose object of the borrower's own.
  let mut child = Command::new("git")
    .arg("-C")
    .arg(&repo)
    .args(["hash-object", "-w", "--stdin"])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .spawn()
    .unwrap();
  child.stdin.take().unwrap().write_all(b"loose bytes\n").unwrap();
  let id = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
  let store = ObjectStore::open(&repo.join("objects")).unwrap();
  assert_eq!(
    store.read(&raw(id.trim())).unwrap(),
    Some((ObjectKind::Blob, b"loose bytes\n".to_vec()))
  );
  // Everything the lender has, through the alternate.
  for (id, _) in all_objects(&gfs_test::bare("basic")) {
    assert!(store.read(&raw(&id)).unwrap().is_some(), "{id}");
  }
  assert_eq!(store.read(&[0xab; 20]).unwrap(), None);
}
