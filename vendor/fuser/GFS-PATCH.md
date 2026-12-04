# fuser 0.18.0, patched for gfs

Upstream: https://github.com/cberner/fuser, crate version 0.18.0 as published
on crates.io (`src/`, `build.rs`, `Cargo.toml`, `LICENSE.md`, `README.md`; the
examples, tests and CI files are left out, and the `[[example]]` and
`[dev-dependencies]` sections of `Cargo.toml` with them).

One change, in `src/ll/reply.rs` (`DirEntPlusList::push`): the
`fuse_entry_out.nodeid` of a `readdirplus` entry is the `ino` argument of
`ReplyDirectoryPlus::add` instead of `attr.ino`. Upstream ignores that argument
and uses the attributes' inode number for both the entry and the dirent.

Why: the kernel treats a `readdirplus` entry with `nodeid` 0 as a plain dirent
(`fuse_direntplus_link` returns early: no dentry, no inode, no lookup
reference). gfs answers `readdirplus` with full entries only to a thread that
looks up what it lists, and plain dirents to everyone else (see
`GfsFilesystem::readdirplus` in `crates/gfs-mount/src/fs.rs`). The dirent's own
inode number must stay nonzero: glibc's `readdir` skips entries whose `d_ino`
is 0.

`Cargo.toml` also allows `dead_code`: cargo caps lints only for registry
dependencies, and upstream leaves five ABI structs unused.
