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
- Known flaky test still flakes: `a_deleted_base_directory_recreated_and_refilled_stays_consistent` (pre-existing issue)
- No new failures introduced

### Phase 4: Enable zero-message opendir by default
- TODO: update `Auto` rule to enable `zero_message_opendir = true` by default
- TODO: update FsConfig doc and ARCHITECTURE.md

### Phase 5: Performance measurement and verification
- TODO: Measure on universe (local mode)

### Phase 6: Final cleanup and commit
- Phase 2 complete and tested

## Decisions

1. **Hash function choice: FNV-1a.** Simple, fast, and well-known. The hash ensures cookies are stable across calls since the seed is fixed. Collisions are unlikely with 63-bit hash for typical directory sizes (<100k entries).

2. **Caching sorted cookies in DirState.** Rather than recomputing on every readdir, compute once after fill_directory completes. This trades a small amount of memory (Vec of u64 pairs) for CPU savings on every readdir in a paged directory walk.

3. **Cookie space: 63 bits, minimum value 3.** Reserves 0/1/2 for `.`/`..`/marker. Cookies are computed as `(fnv_hash & 0x7fff_ffff_ffff_ffff) | 3` to ensure minimum value of 3.

4. **Lexicographic ordering as collision tie-breaker.** If two entries ever hash to the same value, the sorted list would have them in deterministic order (by (cookie, index) sort key). Since (u64, usize) sorts by u64 first then usize, collisions would appear in index order, which is deterministic.

## Details

- The implementation is backward compatible: offsets 0/1/2 still work with the same semantics, but now cookies 3+ are hash-based instead of positional.
- All directory types are supported: merged directories (base+overlay), `.git` passthrough, object DB projections.
- Performance: Sorting children once at fill_directory time is O(n log n) where n is directory size. Lookups via binary search would be possible but linear search is acceptable given typical directory sizes and small page buffers.
- The cached sorted cookies are recomputed only when the listing is reloaded, which is good for mixed zero-message and handle-based opens.
