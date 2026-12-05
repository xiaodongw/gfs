# Local workspace as a real git worktree

## Summary
Make a local-mode workspace (`gfs mount --local <clone>`) a real linked
worktree of its clone: `<ws>/.git` becomes a gitfile pointing at
`<clone>/.git/worktrees/<id>/`, and refs and objects are the clone's own. A
commit made in a workspace then lands on a branch in the clone, so deleting the
workspace (`gfs remove`) can no longer take commits with it. Workspaces also see
each other's branches, which we accept for local mode: one developer owns the
clone and every workspace on it. Remote mode keeps ADR 0009's per-mount refs and
projected object store and does not change.

This amends ADR 0013. Its "Alternatives considered" rejected a real worktree for
two reasons: gfs's settings would have to move to per-worktree config, and the
workspace's ref writes would land in the clone. The first is cheap, because
`~/universe` already has `extensions.worktreeConfig=true`. The second is the
point of the change.

Context: `gfs remove` already refuses to delete unsaved work (commit "gfs
remove refuses to delete work that exists nowhere else"). This plan makes most
of that work safe by construction and narrows the guard.

## Plan
Implemented 2026-12-04 in one pass; status per phase.

### Phase 0: spike with plain Git (done, scratch clone)
A hand-built admin dir (`gitdir`, `commondir`, `HEAD`, `locked`,
`config.worktree`) plus a gitfile behaves as a native worktree on Git 2.54:
shared branches, `config.worktree` applied, `git switch` refusing a branch
checked out in the other worktree in both directions, and with the folder
moved away `git worktree prune` + `git gc --prune=now` keep the locked entry
and the objects its detached `HEAD` and staged index need. Unlocked, prune
drops it. Universe's `feature.manyFiles` needs no override: gfs already reads
and writes index v4 with `skipHash`. Hand-built was chosen over
`git worktree add --no-checkout` (no subprocess, no checkout logic, and the
same files).

### Phase 1: where the git dir lives (done)
- `state::git_dir_for_workspace` follows the gitfile; `state_dir_for_workspace`,
  CLI discovery, `registry::recorded` and `unsaved` use it. The hook binaries
  already followed gitfiles.
- `registry::recorded` detaches a dead mount before reading the gitfile
  (ENOTCONN otherwise made a crashed workspace look like "not gfs").
- The mount serves `.git` as the on-disk gitfile through the existing
  passthrough handle; the root listing reports its real kind.
- Changed from the plan: the overlay does not move into the admin dir. It
  stays in the folder at `<ws>/.gfs/overlay` (shadowed, never served), so
  written files stay on the workspace's disk. `mount.json`/`gfs.json` live in
  `<admin>/gfs`.

### Phase 2: seeding a worktree (done)
- `worktree.rs`: admin naming (`gfs-<folder>-<hash8>`), `register`
  (idempotent; turns on `extensions.worktreeConfig`, refusing `core.bare` /
  `core.worktree` in shared config), `deregister`, `checked_out_elsewhere`,
  `read_ref` (common-dir aware, loose or packed), `create_ref`/`delete_ref`/
  `set_upstream` through Git.
- `seed_git_dir` worktree branch: `HEAD`, index, `config.worktree` including
  `gfs/config`; hook paths absolute into the admin dir; no alternates, refs,
  packed-refs, copied remotes or `local`; clone's `logallrefupdates` kept.
- `gfs switch` skips `import_objects` in this layout.

### Phase 3: branches, switch, remount (done)
- Mount detaches when the branch is checked out elsewhere; `gfs switch` to
  such a branch is refused with Git's message.
- Remount: when the branch resolves to the worktree's own `HEAD` (its commits
  moved the clone's branch), the mount adopts them at the recorded base.
- Old-layout folders (a `.git` directory) keep the self-contained path,
  unchanged (changed from the plan's "refuse": 9 of 13 production workspaces
  hold local commits).

### Phase 4: remove, guard, docs (done)
- `gfs remove` deletes the admin dir, only when it looks like gfs's (a `gfs-`
  name under `worktrees/`, holding `gfs/`).
- Guard: in a worktree, branches and stash count as saved.
- ADR 0013 amended; README local-mode section rewritten.
- Tests: full workspace suite green (72 suites). New smoke tests: detach on
  a checked-out branch, the narrowed guard, the old layout kept. Manual run
  on an isolated host: mount, commit visible in clone, guarded remove,
  kill -9 + remount keeping commit and edit.

### Phase 5: performance check (done, 2026-12-05)
Real-work bench on universe at 088215b5, the new layout (`wt`) against the
previous commit's self-contained layout (`wtbase`) and a native worktree
(`regular`). Pass 1 ran under load 422 from other sessions and is discarded;
pass 2 ran interleaved after a quiet wait.

| run | grep cold | grep warm | bazel cold | bazel no-op | bazel restart |
| --- | --- | --- | --- | --- | --- |
| wt2 (new) | 152.7 s | 45.1 s | 228.9 s | 5.3 s | 67.5 s |
| wtbase2 (old) | 158.3 s | 117.4 s | 205.4 s | 2.2 s | 62.0 s |
| regular5 (native) | 242.7 s | 222.2 s | 258.5 s | 5.7 s | 74.2 s |

No regression attributable to the layout: the serving path is unchanged and
the differences are within this host's run-to-run noise (pass 1 had wt's cold
build fastest). wtbase2's warm grep lost to kernel inode eviction (3.45 M
forgets); its 0-target no-op is the outlier, as every other run re-analyzed
3372 targets. Mount 1.3-2.8 s; listing identical to the old layout; host RSS
0.65-0.75 GB.

## Decisions
- **Gitfile into a standard admin dir in the clone, not a `.git/` folder with a
  `commondir` file.** The other option keeps ADR 0011's layout: `<ws>/.git`
  stays a real folder with `commondir` pointing at the clone, symlinked into
  `<clone>/.git/worktrees/<id>`. It changes far less code. But every Git
  command that iterates worktrees, including any `git switch` or `git branch`
  in the clone, would then read each workspace's `HEAD` through that
  workspace's FUSE mount. A hung or crashed daemon would hang or break Git
  across the clone and all its workspaces. With the standard layout the clone
  never touches a mount, its `git worktree` commands understand the entry, and
  the index and `HEAD` writes go to plain disk.
- **Lock every workspace's worktree.** When nothing is mounted, the gitfile is
  still on disk under the mount point, but locking also covers the "folder
  gone" case. It also makes `git worktree remove/move` in the clone refuse,
  where they would otherwise delete files through a mount.
- **Remote mode is unchanged.** Per-mount refs exist there because many
  subjects share a gateway (ADR 0009), and none of that applies here.
- **Keep the `refs/gfs/mounts/<id>` anchor for now.** The worktree's `HEAD`,
  index and reflog already protect the pin from `gc`, but the anchor also
  covers a pin left behind when `HEAD` moves off it (a commit, then a branch
  deleted in the clone). Drop it only if Phase 0 shows the reflog is enough.
- **Overlay in the folder, not in the clone.** The plan put all state in the
  admin dir. The overlay holds every file a workspace writes (2 GB in one
  production workspace), and a user who put the workspace on a bigger disk
  than the clone would have had it moved silently. Git's admin files and the
  index stay in the clone, exactly where a native worktree's are.
- **Old layout kept, not refused** (changes the decision below): refusing
  would strand local commits in 9 of the 13 production workspaces, and keeping
  the existing path costs no new code. Delete it once those are gone.
- **Resolved: a branch checked out elsewhere** -- (b) for mount, (a) for
  switch, as recommended.
- **Superseded: a branch checked out elsewhere.** `gfs mount --rev
  master` while the clone has `master` checked out could (a) refuse with
  Git's message, (b) detach at the tip with a note, which is what `git worktree
  add --detach` does, or (c) require `-c <new>`. Recommend (b) for `mount` and
  (a) for `switch`.
- **Superseded: existing local workspaces.** No backward
  compatibility, so an old-layout workspace is refused at remount with a
  message: push its branches with `git push local`, `gfs remove` it, mount
  again. The other option is a one-time migration, which needs code we would
  then delete.

## Details
- Shared config now reaches every workspace. On universe that includes
  `feature.manyFiles` (index v4, `index.skipHash`) and the Databricks-managed
  include file. Anything that changes how gfs's seeded index is read or written
  is overridden in `config.worktree`; Phase 0 produces the list.
- The clone's hooks (its `.git/hooks`) now run in workspaces. The global
  `core.hooksPath` already did.
- An agent in a workspace can now delete or move the clone's branches and
  tags, prune its remotes, and run `gc` against its object store. This is the
  same exposure as a native worktree, and it is accepted.
- `git gc` from a workspace is now the clone's gc. Reachability is complete
  because refs and every worktree's `HEAD` and index are shared, so it is safe,
  but slow on universe. `config.worktree` keeps `gc.auto=0` so a commit never
  triggers it.
- Two workspaces on one branch are what Git itself refuses, and gfs's own
  `HEAD` writes must refuse it too. Otherwise a commit in one moves the branch
  under the other's index, and the second workspace shows the whole repository
  as modified.
- The mount's "detached because checked out elsewhere" note goes to the host
  log only; `gfs mount` prints the ref it mounted, so a detached mount shows
  no branch there.
- Disk per new universe workspace: 173 MB in the clone's admin dir (the
  172 MB index; the rest ~30 KB) plus 56 KB in the folder (`.gfs/` and the
  gitfile), against 176 MB in the folder for the old layout and a 26.4 GB
  checkout plus a 205 MB index for a native worktree. The 441 MB `gfs-cache`
  is shared, once per commit. The index now lands on the clone's disk, as a
  native worktree's does.
- `git worktree remove -f -f <ws>` in the clone deletes an unmounted gfs
  workspace and its entry cleanly (two `-f` because the entry is locked).
- Found during the bench, older than this change and fixed after it:
  `gfs unmount` deletes `mount.json` (so `remount` skips it), and `gfs remove`
  then refused the folder as "not a gfs workspace"; the `rm -rf` fallback
  left the locked entry and its index in the clone. `gfs remove` now
  recognizes the state directory or the overlay instead.
