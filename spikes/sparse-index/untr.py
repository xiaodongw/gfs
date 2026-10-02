#!/usr/bin/env python3
"""Phase 6a spike: inspect a Git index and prune its untracked cache (UNTR).

  untr.py stats <index>
  untr.py prune <index-in> <index-out> --expand <spec>

<spec> names the directories whose UNTR records keep their children:
  root          only the root keeps children (every top-level directory
                stays as a valid leaf with none)
  depth:N       directories shallower than N keep children
  cone:a,b/c    the root, every ancestor of each listed directory, and
                everything under each listed directory
  only:a,b/c    as cone:, but every other directory is dropped rather than
                kept as a leaf (what a sparse index needs: Git probes a leaf's
                .gitignore, and a probe inside a sparse directory expands it)

--untr-from <index> takes the UNTR to prune from another index file (same
worktree), for an index that has none yet; --fsmn-from <index> takes that
index's fsmonitor token and marks every entry of this one clean under it.

Every other recorded directory is written as a valid leaf with no children
and no untracked entries, keeping its own valid / check-only / .gitignore
state. With fsmonitor on, Git trusts a valid record without lstat and visits
only the children a record lists (dir.c `read_cached_dir`), so the leaves cut
the walk; a path fsmonitor names below a leaf invalidates the leaf and Git
re-reads that subtree from disk. Entries and every other extension are copied
unchanged; the trailer is a real SHA-1.
"""
import hashlib
import struct
import sys


def varint(data, pos):
    b = data[pos]; pos += 1
    val = b & 127
    while b & 128:
        val += 1
        b = data[pos]; pos += 1
        val = (val << 7) + (b & 127)
    return val, pos


def enc_varint(value):
    buf = [value & 127]
    value >>= 7
    while value:
        value -= 1
        buf.append(128 | (value & 127))
        value >>= 7
    return bytes(reversed(buf))


def read_ewah(data, pos):
    bits, nwords = struct.unpack_from(">II", data, pos); pos += 8
    words = struct.unpack_from(">%dQ" % nwords, data, pos); pos += 8 * nwords
    pos += 4  # rlw position
    out = []
    i = 0
    while i < len(words):
        rlw = words[i]; i += 1
        run_bit = rlw & 1
        run = (rlw >> 1) & 0xFFFFFFFF
        lits = rlw >> 33
        out.extend([run_bit] * (64 * run))
        for w in words[i:i + lits]:
            out.extend((w >> b) & 1 for b in range(64))
        i += lits
    return out[:bits], pos


def ewah(bits):
    """EWAH of a 0/1 list, same encoding as gfs_git::index::ewah."""
    n = len(bits)
    plain = [0] * ((n + 63) // 64)
    for i, b in enumerate(bits):
        if b:
            plain[i // 64] |= 1 << (i % 64)
    full = (1 << 64) - 1
    words, last, i = [], 0, 0
    while i < len(plain) or not words:
        run_bit = 1 if i < len(plain) and plain[i] == full else 0
        target = full if run_bit else 0
        run = 0
        while i < len(plain) and plain[i] == target and run < (1 << 32) - 1:
            run += 1; i += 1
        start = i
        while i < len(plain) and plain[i] not in (0, full):
            i += 1
        last = len(words)
        words.append(run_bit | (run << 1) | ((i - start) << 33))
        words.extend(plain[start:i])
    return struct.pack(">II", n, len(words)) + struct.pack(">%dQ" % len(words), *words) + struct.pack(">I", last)


def parse_index(data):
    assert data[:4] == b"DIRC", "not an index"
    version, count = struct.unpack_from(">II", data, 4)
    pos = 12
    prev = b""
    entries = []  # (path, mode, flags, extflags)
    for _ in range(count):
        start = pos
        mode = struct.unpack_from(">I", data, pos + 24)[0]
        flags = struct.unpack_from(">H", data, pos + 60)[0]
        pos += 62
        ext = 0
        if flags & 0x4000:
            ext = struct.unpack_from(">H", data, pos)[0]; pos += 2
        if version == 4:
            strip, pos = varint(data, pos)
            end = data.index(b"\0", pos)
            path = prev[:len(prev) - strip] + data[pos:end]
            pos = end + 1
        else:
            end = data.index(b"\0", pos)
            path = data[pos:end]
            pos = start + ((end - start) // 8 + 1) * 8
        prev = path
        entries.append((path, mode, flags, ext))
    exts = []
    while pos + 8 <= len(data) - 20:
        sig = data[pos:pos + 4]
        size = struct.unpack_from(">I", data, pos + 4)[0]
        exts.append((sig, data[pos + 8:pos + 8 + size]))
        pos += 8 + size
    return version, entries, exts


class Dir:
    __slots__ = ("name", "untracked", "children", "valid", "check_only", "sha1_valid", "stat", "oid")


def parse_untr(body):
    pos = 0
    ident_len, pos = varint(body, pos)
    head_end = pos + ident_len + 36 * 2 + 4 + 40
    exclude_end = body.index(b"\0", head_end) + 1
    header = body[:exclude_end]
    pos = exclude_end
    ndirs, pos = varint(body, pos)
    if ndirs == 0:
        return header, None, []
    order = []

    def read_dir(pos):
        d = Dir()
        nu, pos = varint(body, pos)
        nd, pos = varint(body, pos)
        end = body.index(b"\0", pos)
        d.name = body[pos:end]; pos = end + 1
        d.untracked = []
        for _ in range(nu):
            end = body.index(b"\0", pos)
            d.untracked.append(body[pos:end]); pos = end + 1
        order.append(d)
        d.children = []
        for _ in range(nd):
            c, pos = read_dir(pos)
            d.children.append(c)
        return d, pos

    sys.setrecursionlimit(100000)
    root, pos = read_dir(pos)
    assert len(order) == ndirs
    valid, pos = read_ewah(body, pos)
    check, pos = read_ewah(body, pos)
    sha1, pos = read_ewah(body, pos)
    # Git's EWAH bit count stops at the last set bit: pad with zeros.
    valid, check, sha1 = (b + [0] * (ndirs - len(b)) for b in (valid, check, sha1))
    for i, d in enumerate(order):
        d.valid, d.check_only, d.sha1_valid = valid[i], check[i], sha1[i]
    for d in order:
        d.stat = body[pos:pos + 36] if d.valid else None
        pos += 36 if d.valid else 0
    for d in order:
        d.oid = body[pos:pos + 20] if d.sha1_valid else None
        pos += 20 if d.sha1_valid else 0
    return header, root, order


def write_untr(header, root, expand, include=lambda p: True):
    order = []
    out = bytearray(header)
    body = bytearray()

    def walk(d, path):
        order.append(d)
        keep = expand(path)
        kids = [c for c in d.children
                if include(path + c.name.decode("utf-8", "surrogateescape") + "/")] if keep else []
        untracked = d.untracked  # never drop a listed untracked name
        body.extend(enc_varint(len(untracked)) + enc_varint(len(kids)) + d.name + b"\0")
        for u in untracked:
            body.extend(u + b"\0")
        for c in kids:
            walk(c, path + c.name.decode("utf-8", "surrogateescape") + "/")

    walk(root, "")
    out += enc_varint(len(order)) + body
    # A leaf keeps its valid bit: that is what stops Git below it.
    out += ewah([d.valid for d in order])
    out += ewah([d.check_only for d in order])
    out += ewah([d.sha1_valid for d in order])
    for d in order:
        if d.valid:
            out += d.stat
    for d in order:
        if d.sha1_valid:
            out += d.oid
    out += b"\0"
    return bytes(out), len(order)


def expander(spec):
    if spec == "root":
        return lambda p: p == ""
    if spec.startswith("depth:"):
        n = int(spec[6:])
        return lambda p: p.count("/") < n
    if spec.startswith("cone:") or spec.startswith("only:"):
        cones = [c.strip("/") + "/" for c in spec[5:].split(",") if c]

        def f(p):
            return p == "" or any(c.startswith(p) or p.startswith(c) for c in cones)
        return f
    raise SystemExit("bad --expand spec: " + spec)


def main():
    cmd = sys.argv[1]
    data = open(sys.argv[2], "rb").read()
    version, entries, exts = parse_index(data)
    if cmd == "stats":
        sparse = sum(1 for e in entries if (e[1] & 0o170000) == 0o040000)
        skip = sum(1 for e in entries if e[3] & 0x4000)
        print("version %d, %d entries (%d sparse directories, %d skip-worktree), %d bytes"
              % (version, len(entries), sparse, skip, len(data)))
        for sig, body in exts:
            line = "  %s %d bytes" % (sig.decode(), len(body))
            if sig == b"UNTR":
                header, root, order = parse_untr(body)
                line += ", %d directories, %d valid" % (len(order), sum(d.valid for d in order))
            print(line)
        return
    if cmd == "prune":
        out_path = sys.argv[3]
        spec = sys.argv[sys.argv.index("--expand") + 1]
        ext_start = len(data) - 20 - sum(8 + len(b) for _, b in exts)
        out = bytearray(data[:ext_start])
        if "--untr-from" in sys.argv:
            other = open(sys.argv[sys.argv.index("--untr-from") + 1], "rb").read()
            untr = [e for e in parse_index(other)[2] if e[0] == b"UNTR"]
            exts = [e for e in exts if e[0] != b"UNTR"] + untr
        if "--fsmn-from" in sys.argv:
            other = open(sys.argv[sys.argv.index("--fsmn-from") + 1], "rb").read()
            fsmn = [e for e in parse_index(other)[2] if e[0] == b"FSMN"][0][1]
            token = fsmn[4:fsmn.index(b"\0", 4) + 1]
            dirty = ewah([0] * len(entries))
            body = fsmn[:4] + token + struct.pack(">I", len(dirty)) + dirty
            exts = [e for e in exts if e[0] != b"FSMN"] + [(b"FSMN", body)]
        include = expander(spec) if spec.startswith("only:") else (lambda p: True)
        for sig, body in exts:
            if sig == b"UNTR":
                header, root, order = parse_untr(body)
                if root is not None:
                    body, kept = write_untr(header, root, expander(spec), include)
                    print("UNTR: %d -> %d directories" % (len(order), kept))
            out += sig + struct.pack(">I", len(body)) + body
        out += hashlib.sha1(out).digest()
        open(out_path, "wb").write(out)
        return
    raise SystemExit(__doc__)


if __name__ == "__main__":
    main()
