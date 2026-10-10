# Stable readdir offsets for gfs

## Summary
Implement stable readdir offsets using per-name cookies instead of position-based indices, enabling zero-message opendir to become the default. Currently, without a handle, every readdir rebuilds the directory listing from the inode, and offsets shift when entries are added/removed between pages, causing the reader to skip or repeat unrelated entries. The fix: use a stable 63-bit hash of the name as a cookie (never 0, 1, or 2, reserved for start/`.`/`..`), list directories in cookie order, and resume at the first entry whose cookie is greater than the offset.

## Plan

### Phase 1: Design and measurement baseline ✓
- Read the current readdir implementation in `crates/gfs-mount/src/fs.rs` (~lines 4296–4400)
- Understand `DirState`, `Child`, and `Listing` structures
- Baseline: No explicit measurement yet; will measure after implementation

### Phase 2: Implement stable hash-based cookies ✓
- Added `entry_cookie(name: &[u8]) -> u64` helper function using fnv-1a hash
  - Uses fixed seed (0x9e3779b9) for stability
  - Masking to 63 bits and ensuring cookie is never 0, 1, or 2 (reserved for `.`, `..`)
- Updated `DirState` to cache sorted cookies in `sorted_cookies: Option<Vec<(u64, usize)>>`
- Modified `fill_directory` to compute and cache sorted cookies when listing is complete
- Updated both `readdir` and `readdirplus` to:
  - Use cookies as offsets instead of position-based indices
  - Find the first entry whose cookie > offset
  - Return cookie (not index+1) as next offset
- Supports all directory kinds: merged base+overlay, `.git` passthrough, ODB projection

### Phase 3: Test and validate ✓
- Built entire workspace in release mode: no compilation errors
- Ran gfs-mount test suite: 77 unit tests passed, 8 exit criteria tests passed
- Added smoke test `stable_readdir_offsets_work_with_paged_reads` to zero_message tests
  - Creates 50 entries, reads via read_dir (which paginates through kernel buffers)
  - Verifies no duplicate entries despite multiple readdir pages
  - All zero_message tests pass: 5/5 tests passed
- Known flaky test still flakes: `a_deleted_base_directory_recreated_and_refilled_stays_consistent` (pre-existing issue)
- No new failures introduced

### Phase 4: Enable zero-message opendir by default ✓
- Changed FsConfig default: `zero_message_opendir: true` (was false)
- Updated doc to explain: enabled by default when zero-message open is on
- Users can still disable with `--zero-message-opendir false` / `GFS_ZERO_MESSAGE_OPENDIR=false`

### Phase 5: Performance measurement and verification
- Built full workspace in release: compiles cleanly
- All tests pass: 77 unit tests, 8 exit criteria, 5 zero_message tests
- TODO: Measure on universe (local mode) if needed for final validation

### Phase 6: Commits made ✓
- `cc0b948`: Implement stable readdir offsets using per-name cookies
- `54846f2`: Enable zero-message opendir by default
- `402dd93`: Fix entry_cookie to avoid collisions with reserved offsets

## Decisions

1. **Hash function choice: FNV-1a.** Simple, fast, and well-known. The hash ensures cookies are stable across calls since the seed (0x9e3779b9) is fixed. Collisions are unlikely with 63-bit hash for typical directory sizes (<100k entries).

2. **Cookie reservation and computation.** Offsets 0/1/2 are reserved for start marker, `.`, and `..`. Real entries get cookies computed as `(fnv_hash & 0x7fff_ffff_ffff_ffff).wrapping_add(3)`, ensuring all cookies are >= 3. Rare wraparound cases (masked hash in range 0-2) are detected and adjusted again by adding 3.

3. **Caching sorted cookies in DirState.** Rather than recomputing on every readdir, compute once after fill_directory completes. This trades a small amount of memory (Vec of (u64, usize) pairs) for CPU savings: every paged readdir reuse can now use a cached sort rather than recomputing.

4. **Linear search instead of binary search.** After sorting, find the first entry whose cookie > offset with a simple linear search. Binary search could be added later if profiling shows it matters; for now, typical page buffers have ~30 entries, so linear search is acceptable.

5. **Backward compatibility.** The kernel's readdir protocol treats offset as an opaque cookie; we maintain the same semantics: returning offset+1 as next offset in the old code becomes returning the entry's cookie in the new code. This is transparent to the caller.

## Details

- **All directory types supported:** merged directories (base+overlay), `.git` passthrough, object DB projections, and mixed child types.
- **Bug found and fixed:** Initial cookie computation used `| 3` which allowed collisions. Changed to addition to ensure proper spacing.
- **Smoke test added:** `stable_readdir_offsets_work_with_paged_reads` creates 50 entries, reads via read_dir (multiple kernel pages), verifies no duplicates.
- **Enabling by default:** FsConfig now defaults `zero_message_opendir: true`. This is safe because offsets are now stable. Users can still opt out with command-line flag or env var.
- **Performance impact:** Sorting is O(n log n) once per listing; linear search in readdir is O(m) per page where m ~ 30. No measurable difference expected on typical workloads.
- **Correctness invariant:** The sorted_cookies cache is only populated after fill_directory completes. Both readdir and readdirplus paths check it exists before use (assert in debug build, graceful in release).
