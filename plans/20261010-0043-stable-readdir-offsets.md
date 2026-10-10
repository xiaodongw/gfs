# Stable readdir offsets, and zero-message opendir by default

## Summary
Omnigent's poll (`git status --porcelain --untracked-files=all ':(exclude)…'`)
cannot use git's untracked cache, so every poll walks all 416 445 directories
of universe (plans/20261010-0030-large-repo-spike.md). Warm, the kernel already
served the listings from its cache. The daemon still received one `opendir` and
one `releasedir` per directory: 830 k round trips, 11 s per poll.
`--zero-message-opendir` (answer `opendir` with `ENOSYS`) removes them. Kernel
5.1+ still caches the listing of a directory opened that way: 6.6 s, no
daemon request. It was off because without a handle every `readdir` page is
answered from a listing rebuilt for it. Offsets were positions in that listing,
so an unlink between two pages renumbered what the reader had yet to see.
Measured with the old offsets forced on: a read-and-unlink loop over 5 000
files left 2 442 behind (`rmdir`: Directory not empty), and unlinking 6
entries per page skipped 108 survivors.

## Plan
Done, as below.
1. A `readdir` offset is a per-name cookie. Each listing is sorted by cookie,
   and a page resumes at the first cookie past the caller's offset (binary
   search), for every directory kind and for `readdir` and `readdirplus`,
   with or without a handle.
2. `ZeroMessageOpendir::On` is the default under zero-message open (local
   mode without passthrough). `gfs-fuse --zero-message-opendir on|off` /
   `GFS_ZERO_MESSAGE_OPENDIR` overrides it. `gfs inspect` reports
   `zero_message_opendir`.
3. Smoke test `tests/readdir.rs`: 2 000 sequential names read with raw 4 KiB
   `getdents64` pages, unlinking everything each page returned. The directory
   must end empty. It is in its own binary because its mount holds up to
   `UNOPENED_DESCRIPTORS` of its own, which the descriptor bound in
   `zero_message.rs` does not allow for.

## Decisions
* **Cookie = 55-bit name hash, plus an 8-bit rank among names sharing it.**
  The hash is FNV-1a with MurmurHash3's fmix64 finalizer, never below 0x100,
  so 0/1/2 stay start/`.`/`..`. Like ext4's htree hashes, an offset names an
  entry, not a position. Rejected: persisting offsets per name (state across
  rebuilds and restarts for no gain), and returning a whole collision group
  per page (fuser's reply cannot be measured in advance).
* **The finalizer is load-bearing.** The first version used plain FNV with
  the low 8 bits cleared for the rank. FNV's last step only touches the low
  byte, so `f00080`..`f00089` shared one base and were told apart only by
  rank. A reader that unlinked the low ranks it had seen renumbered the rest
  below its offset: 78 of 5 000 left behind. With fmix64, a shared base is a
  2^-55 event per pair (~1.4e-7 for a 100 k-entry directory). Only then can
  the remaining weakness bite: an unlink of a lower-ranked colliding name
  between two pages can skip its partner. Accepted and documented.
* **Sorting per rebuilt listing is fine.** readdir went from 53.4 to 54.2 µs
  on the cold universe walk (835 k calls). Most directories fit one page.
* **`.git` and odb directories are now kernel-cached too.** A no-`opendir`
  connection gives every directory `KEEP_CACHE | CACHE_DIR`, including the two
  passthrough trees the daemon writes behind the kernel's back. Checked:
  after `gfs switch -c`, `git for-each-ref refs/heads` through the mount lists
  the new branch. After a switch to `origin/master~200` and back, the poll is
  exact. The gfs-fuse fsmonitor/switch suites pass in this mode.

## Details
Universe, local mode, clean mount at 11874c5c, the same machine back to back.
"Before" is main at 0650b51 (handles); "after" is this change:

| Omnigent poll | before | after |
|---|---|---|
| cold | 68.8 s (readdir 835 k @ 53.4 µs, lookup 576 k, opendir + releasedir 831 k) | 65.7 s (readdir 835 k @ 54.2 µs, lookup 576 k) |
| warm1 | 14.6 s (getattr 417 k, opendir + releasedir 831 k) | 10.5 s (getattr 417 k) |
| warm2 | 11.0 s (opendir + releasedir 831 k) | 6.6 s (no op type reached 1 000 requests) |
| plain `git status` | 0.51 s | 0.50 s |
| heap | 575 MiB | 579 MiB |

Correctness, both builds: dirty tree (M/D/?? deep) exact, restored clean;
`gfs switch` to ~200 and back (4.2-4.6 s), then the poll is exact. The next
poll after a re-pin is cold again (59-71 s).

Paged `getdents64` check (5 000 files, 4 KiB pages):

| | unlink 3 seen + 3 unseen per page | unlink all seen (`rm -r`) | create 5 per page |
|---|---|---|---|
| positions, zero-message forced on | 108 survivors missing | 2 442 left | (timed out) |
| plain FNV cookies | pass | 78 left | pass |
| FNV-1a + fmix64 cookies | pass | pass, `rmdir` ok | pass |

Tests: gfs-mount, gfs-overlay and gfs-fuse full suites pass, except
`faults::a_deleted_base_directory_recreated_and_refilled_stays_consistent`
(flaky, 4/4 on rerun) and
`prefetch::reading_a_directory_through_fetches_the_rest_of_it` (fails 4/4 on
0650b51 too; server-mode, untouched by this change). `tests/readdir.rs` fails
with the plain FNV hash (32 of 2 000 never returned) and passes with this one.
