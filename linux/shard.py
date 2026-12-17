#!/usr/bin/env python3
"""Partition / manifest / merge helpers for the Linux kernel150 relay.

Subcommands:
  plan OUTDIR INDEX NSHARDS PLANJSON
      Work out which ninja edges reachable from chrome+chromedriver are
      still dirty, hand this shard a disjoint slice of them (object-file
      edges only while plenty remain, balanced greedily by source size),
      and expose the slice as a phony `shard_target` in build.ninja.
  manifest OUTDIR FILE      snapshot {relpath: [mtime_ns, size]} of OUTDIR
  diff OUTDIR MANIFEST FILE list paths created/changed since the manifest
  merge-log BASE OTHER...   union .ninja_log files into BASE
  merge-deps BASE OTHER...  union .ninja_deps files into BASE

The partition must be a pure function of the restored snapshot: every
shard restores the same tree and has to derive the identical split, so
all sorting keys are total and no timestamps or randomness sneak in.
"""
import json
import os
import struct
import sys

# --------------------------------------------------------------------------
# ninja build-file parsing (escapes: '$ ' space, '$:' colon, '$$' dollar)
# --------------------------------------------------------------------------

def split_escaped(text):
    """Split on unescaped spaces, resolving ninja $ escapes per token."""
    if "$" not in text:  # fast path: the overwhelming majority of lines
        return text.split()
    tokens, buf, i, n = [], [], 0, len(text)
    while i < n:
        ch = text[i]
        if ch == "$" and i + 1 < n and text[i + 1] in " :$":
            buf.append(text[i + 1])
            i += 2
        elif ch == " ":
            if buf:
                tokens.append("".join(buf))
                buf = []
            i += 1
        else:
            buf.append(ch)
            i += 1
    if buf:
        tokens.append("".join(buf))
    return tokens


def escape_path(path):
    return path.replace("$", "$$").replace(" ", "$ ").replace(":", "$:")


def normalize(path):
    # gn writes root outputs as ./chrome while ninja (and we) call the
    # target "chrome"; without folding ./ away, the chrome edge is never
    # found and the plan comes out empty (first Linux round: all four
    # shards uploaded nothing).
    while path.startswith("./"):
        path = path[2:]
    return path


def read_edges(outdir):
    """All (outputs, rule, inputs) edges from build.ninja + subninjas."""
    edges, visited = [], set()

    def parse(relpath):
        full = os.path.join(outdir, relpath)
        if relpath in visited or not os.path.isfile(full):
            return
        visited.add(relpath)
        with open(full, errors="replace") as fh:
            physical = fh.read().splitlines()
        # fold continuation lines (trailing ' $')
        logical, pending = [], ""
        for line in physical:
            if line.endswith(" $"):
                pending += line[:-2] + " "
            else:
                logical.append(pending + line)
                pending = ""
        if pending:
            logical.append(pending)
        for line in logical:
            if line.startswith("subninja "):
                parse(line[len("subninja "):].strip())
            elif line.startswith("build "):
                body = line[len("build "):]
                cut = body.find(": ")
                if cut < 0:
                    continue
                # explicit outputs only; drop implicit outputs after ' | '
                outputs = split_escaped(body[:cut].split(" | ")[0])
                rest = split_escaped(body[cut + 2:])
                if not outputs or not rest:
                    continue
                inputs = [normalize(t) for t in rest[1:] if t not in ("|", "||")]
                edges.append(([normalize(o) for o in outputs], rest[0], inputs))

    parse("build.ninja")
    return edges


def dirty_edges(outdir, edges):
    """Approximate ninja's dirty set over edges reachable from the two
    final targets. An edge is dirty when an output is missing, an input
    file is newer than the oldest output, or a producing edge is dirty.
    .ninja_deps header dependencies are ignored here -- this only sizes
    and partitions the work; ninja itself decides what really runs."""
    producer = {}
    for idx, (outputs, _rule, _inputs) in enumerate(edges):
        for out in outputs:
            producer.setdefault(out, idx)

    reachable, stack = set(), []
    for target in ("chrome", "chromedriver"):
        if target in producer:
            stack.append(producer[target])
    while stack:
        idx = stack.pop()
        if idx in reachable:
            continue
        reachable.add(idx)
        for inp in edges[idx][2]:
            if inp in producer:
                stack.append(producer[inp])

    mtimes = {}

    def mtime(rel):
        if rel not in mtimes:
            try:
                mtimes[rel] = os.stat(os.path.join(outdir, rel)).st_mtime
            except OSError:
                mtimes[rel] = None
        return mtimes[rel]

    sys.setrecursionlimit(1000000)
    memo = {}

    def is_dirty(idx, active):
        if idx in memo:
            return memo[idx]
        if idx in active:  # dependency cycle guard; treat as clean
            return False
        active.add(idx)
        outputs, rule, inputs = edges[idx]
        if rule == "phony":
            result = any(is_dirty(producer[i], active)
                         for i in inputs if i in producer)
        else:
            out_times = [mtime(o) for o in outputs]
            if any(t is None for t in out_times):
                result = True
            else:
                oldest = min(out_times)
                result = False
                for inp in inputs:
                    if inp in producer and is_dirty(producer[inp], active):
                        result = True
                        break
                    t = mtime(inp)
                    if t is not None and t > oldest:
                        result = True
                        break
        active.discard(idx)
        memo[idx] = result
        return result

    return [(edges[i][0][0], edges[i][1], edges[i][2])
            for i in sorted(reachable)
            if edges[i][1] != "phony" and is_dirty(i, set())]


SOURCE_SUFFIXES = (".cc", ".cpp", ".cxx", ".c", ".m", ".mm", ".S", ".s", ".rs")


def edge_weight(outdir, inputs):
    """Compile-cost proxy: capped total size of the edge's source inputs.
    Toolchain binaries / PCH headers are implicit inputs shared by every
    compile and would flatten the balance, so they do not count."""
    total = 0
    for inp in inputs:
        if inp.endswith(SOURCE_SUFFIXES):
            try:
                total += min(os.path.getsize(os.path.join(outdir, inp)),
                             2_000_000)
            except OSError:
                pass
    return total


def cmd_plan(outdir, index, nshards, plan_path):
    dirty = dirty_edges(outdir, read_edges(outdir))
    objects = [d for d in dirty if d[0].endswith(".o")]
    # While object compiles dominate, shard only those: each .o belongs
    # to exactly one shard, whereas archive/link edges would drag the
    # same prerequisite objects into every shard and the merged progress
    # would barely move. Near the tail (<1000 objects left) partition
    # everything so links and packaging edges also get split.
    pool = objects if len(objects) >= 1000 else dirty
    ranked = sorted(((edge_weight(outdir, ins), out)
                     for out, _rule, ins in pool),
                    key=lambda item: (-item[0], item[1]))
    buckets = [[] for _ in range(nshards)]
    loads = [0] * nshards
    for weight, out in ranked:  # greedy longest-processing-time assignment
        dest = min(range(nshards), key=lambda i: (loads[i], len(buckets[i])))
        buckets[dest].append(out)
        loads[dest] += weight
    mine = sorted(buckets[index])
    # Appending also makes build.ninja newer than the gn inputs, so ninja
    # will not regenerate it and wipe the phony target. The merge job
    # keeps the pristine build.ninja from the snapshot.
    with open(os.path.join(outdir, "build.ninja"), "a") as fh:
        fh.write("\nbuild shard_target: phony %s\n"
                 % " ".join(escape_path(o) for o in mine))
    plan = {
        "remaining_edges_approx": len(dirty),
        "compile_candidates": len(objects),
        "shard": index,
        "nshards": nshards,
        "shard_targets": len(mine),
        "shard_sizes": [len(b) for b in buckets],
        "shard_loads": loads,
    }
    with open(plan_path, "w") as fh:
        json.dump(plan, fh)
    print(json.dumps(plan))


# --------------------------------------------------------------------------
# manifest / diff over the output tree
# --------------------------------------------------------------------------

# build.ninja is mutated by `plan`; the ninja state files travel
# separately and are merged, never overlaid.
EXCLUDED = {"build.ninja", ".ninja_log", ".ninja_deps", ".ninja_lock"}


def scan_tree(outdir):
    found = {}
    for root, _dirs, files in os.walk(outdir):
        for name in files:
            full = os.path.join(root, name)
            rel = os.path.relpath(full, outdir)
            if rel in EXCLUDED:
                continue
            try:
                st = os.stat(full)
            except OSError:
                continue
            found[rel] = [st.st_mtime_ns, st.st_size]
    return found


def cmd_manifest(outdir, manifest_path):
    files = scan_tree(outdir)
    with open(manifest_path, "w") as fh:
        json.dump(files, fh)
    print("manifest: %d files" % len(files))


def cmd_diff(outdir, manifest_path, list_path):
    with open(manifest_path) as fh:
        before = json.load(fh)
    changed = sorted(rel for rel, meta in scan_tree(outdir).items()
                     if before.get(rel) != meta)
    with open(list_path, "w") as fh:
        for rel in changed:
            fh.write(rel + "\n")
    print("diff: %d changed/new files" % len(changed))


# --------------------------------------------------------------------------
# .ninja_log union (plain text, one record per line)
# --------------------------------------------------------------------------

def cmd_merge_log(base, others):
    header, seen, records = None, set(), []
    for path in [base] + list(others):
        if not os.path.isfile(path) or os.path.getsize(path) == 0:
            print("WARN: skipping missing/empty ninja_log %s" % path)
            continue
        with open(path, errors="replace") as fh:
            for line in fh:
                if line.startswith("# ninja log"):
                    header = header or line
                elif line not in seen:
                    seen.add(line)
                    records.append(line)
    with open(base, "w") as fh:
        fh.write(header or "# ninja log v5\n")
        fh.writelines(records)
    print("merged ninja_log: %d entries" % len(records))


# --------------------------------------------------------------------------
# .ninja_deps union (binary: path records + deps records, id-indexed)
# --------------------------------------------------------------------------

def read_deps(path):
    """Return (version, {output_path: (mtime, [input_path, ...])})."""
    with open(path, "rb") as fh:
        data = fh.read()
    magic = b"# ninjadeps\n"
    if not data.startswith(magic):
        raise ValueError("%s: bad ninjadeps signature" % path)
    off = len(magic)
    version = struct.unpack_from("<I", data, off)[0]
    off += 4
    if version not in (3, 4):
        raise ValueError("%s: unsupported ninjadeps version %d" % (path, version))
    paths, raw_deps = [], []
    while off + 4 <= len(data):
        size_flag = struct.unpack_from("<I", data, off)[0]
        off += 4
        size = size_flag & 0x7FFFFFFF
        payload = data[off:off + size]
        if len(payload) < size:
            break  # truncated tail record from a killed ninja; ignore it
        off += size
        if not (size_flag & 0x80000000):
            # path record: NUL-padded path + trailing uint32 checksum
            paths.append(payload[:-4].rstrip(b"\x00").decode(errors="replace"))
        else:
            out_id = struct.unpack_from("<i", payload, 0)[0]
            if version == 4:
                mtime, rest = struct.unpack_from("<q", payload, 4)[0], payload[12:]
            else:
                mtime, rest = struct.unpack_from("<i", payload, 4)[0], payload[8:]
            in_ids = struct.unpack("<%di" % (len(rest) // 4), rest)
            raw_deps.append((out_id, mtime, in_ids))
    by_output = {}
    for out_id, mtime, in_ids in raw_deps:  # later record for an output wins
        if 0 <= out_id < len(paths):
            by_output[paths[out_id]] = (
                mtime, [paths[i] for i in in_ids if 0 <= i < len(paths)])
    return version, by_output


def write_deps(path, version, by_output):
    ids, order = {}, []

    def intern(p):
        if p not in ids:
            ids[p] = len(order)
            order.append(p)
        return ids[p]

    records = []
    for out in sorted(by_output):
        mtime, inputs = by_output[out]
        records.append((intern(out), mtime, [intern(i) for i in inputs]))
    with open(path, "wb") as fh:
        fh.write(b"# ninjadeps\n")
        fh.write(struct.pack("<I", version))
        for i, p in enumerate(order):
            raw = p.encode()
            payload = raw + b"\x00" * (((len(raw) + 3) & ~3) - len(raw))
            payload += struct.pack("<I", (~i) & 0xFFFFFFFF)
            fh.write(struct.pack("<I", len(payload)))
            fh.write(payload)
        for out_id, mtime, in_ids in records:
            if version == 4:
                payload = struct.pack("<iq", out_id, mtime)
            else:
                payload = struct.pack("<ii", out_id, mtime)
            payload += struct.pack("<%di" % len(in_ids), *in_ids)
            fh.write(struct.pack("<I", len(payload) | 0x80000000))
            fh.write(payload)
    print("wrote ninjadeps v%d: %d paths, %d deps"
          % (version, len(order), len(records)))


def cmd_merge_deps(base, others):
    if os.path.isfile(base) and os.path.getsize(base) > 0:
        version, merged = read_deps(base)
    else:
        # No usable base (fresh tree): adopt the first shard file as base
        # material instead of crashing the whole merge.
        version, merged = 4, {}
        print("WARN: base ninja_deps missing/empty; starting from shards only")
    before = len(merged)
    for path in others:
        if not os.path.isfile(path) or os.path.getsize(path) == 0:
            # A shard that died early can ship an empty deps file; its
            # edges simply stay dirty and the reduction gate judges.
            print("WARN: skipping missing/empty ninja_deps %s" % path)
            continue
        try:
            other_version, deps = read_deps(path)
        except Exception as exc:  # corrupt shard file must not kill merge
            print("WARN: skipping unparsable ninja_deps %s: %s" % (path, exc))
            continue
        if merged and other_version != version:
            print("WARN: skipping %s: ninjadeps v%d != base v%d"
                  % (path, other_version, version))
            continue
        version = other_version
        merged.update(deps)
        print("%s: %d deps records" % (path, len(deps)))
    write_deps(base, version, merged)
    print("merged ninjadeps: %d -> %d outputs" % (before, len(merged)))


def main(argv):
    cmd, args = argv[1], argv[2:]
    if cmd == "plan":
        cmd_plan(args[0], int(args[1]), int(args[2]), args[3])
    elif cmd == "manifest":
        cmd_manifest(args[0], args[1])
    elif cmd == "diff":
        cmd_diff(args[0], args[1], args[2])
    elif cmd == "merge-log":
        cmd_merge_log(args[0], args[1:])
    elif cmd == "merge-deps":
        cmd_merge_deps(args[0], args[1:])
    else:
        sys.exit("unknown command %s" % cmd)


if __name__ == "__main__":
    main(sys.argv)
