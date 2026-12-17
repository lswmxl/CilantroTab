#!/usr/bin/env python3
"""Shard helpers for the Windows patched-150 dual-rule kernel relay.

Subcommands:
  plan OUTDIR SHARD NSHARDS PLANJSON
      Parse build.ninja, find dirty edges reachable from chrome/chromedriver,
      partition the compile edges (.obj outputs; all dirty edges in the tail)
      across NSHARDS balanced by source size, append a phony shard_target to
      build.ninja, and write a JSON summary. Every shard restores the same
      snapshot, so the partition must be deterministic.
  manifest OUTDIR MANIFESTJSON   record out/Default file mtimes/sizes
  diff OUTDIR MANIFESTJSON LIST  list changed/new files vs manifest
  merge-log BASE SHARDLOG...     merge .ninja_log files into BASE (in place)
  merge-deps BASE SHARDDEPS...   merge .ninja_deps files into BASE (in place)
"""
import json
import os
import struct
import sys


# ------------------------------------------------------------------ ninja io
def split_escaped(text):
    """Split a build-statement fragment on unescaped spaces, unescaping
    ninja's $ , $: and $$ sequences."""
    toks, cur, i = [], "", 0
    while i < len(text):
        c = text[i]
        if c == "$" and i + 1 < len(text) and text[i + 1] in " :$":
            cur += text[i + 1]
            i += 2
        elif c == " ":
            if cur:
                toks.append(cur)
                cur = ""
            i += 1
        else:
            cur += c
            i += 1
    if cur:
        toks.append(cur)
    return toks


def escape_path(path):
    return path.replace("$", "$$").replace(" ", "$ ").replace(":", "$:")


def parse_edges(outdir):
    """Return [(outputs, rule, inputs)] from build.ninja + subninja files.
    Paths are kept exactly as written (forward slashes, drive colons
    unescaped), which is also how ninja records them in .ninja_deps."""
    edges = []
    visited = set()

    def parse_file(path):
        if path in visited or not os.path.exists(path):
            return
        visited.add(path)
        with open(path, errors="replace") as f:
            raw = f.read().splitlines()
        # join continuation lines (trailing ' $')
        lines, buf = [], ""
        for ln in raw:
            if ln.endswith(" $"):
                buf += ln[:-2] + " "
            else:
                lines.append(buf + ln)
                buf = ""
        if buf:
            lines.append(buf)
        for ln in lines:
            if ln.startswith("subninja "):
                parse_file(os.path.join(outdir, ln[len("subninja "):].strip()))
            elif ln.startswith("build "):
                body = ln[len("build "):]
                idx = body.find(": ")
                if idx < 0:
                    continue
                # explicit outputs only; drop implicit outputs after ' | '
                outs = split_escaped(body[:idx].split(" | ")[0])
                parts = split_escaped(body[idx + 2:])
                if not outs or not parts:
                    continue
                inputs = [t for t in parts[1:] if t not in ("|", "||")]
                edges.append((outs, parts[0], inputs))

    parse_file(os.path.join(outdir, "build.ninja"))
    return edges


def dirty_edges(outdir, edges):
    """Approximate ninja's dirty set for edges reachable from the final
    targets. Iterative post-order so deep dependency chains cannot blow
    the Python call stack."""
    by_output = {}
    for idx, (outs, _rule, _inputs) in enumerate(edges):
        for o in outs:
            by_output.setdefault(o, idx)

    reachable = set()
    stack = [by_output[t] for t in ("chrome", "chromedriver") if t in by_output]
    while stack:
        idx = stack.pop()
        if idx in reachable:
            continue
        reachable.add(idx)
        for inp in edges[idx][2]:
            if inp in by_output:
                stack.append(by_output[inp])

    mtime_cache = {}

    def mtime(path):
        if path not in mtime_cache:
            try:
                mtime_cache[path] = os.stat(os.path.join(outdir, path)).st_mtime
            except OSError:
                mtime_cache[path] = None
        return mtime_cache[path]

    dirty = {}
    for root in reachable:
        if root in dirty:
            continue
        # stack of (edge index, expanded?) for iterative post-order
        work = [(root, False)]
        while work:
            idx, expanded = work.pop()
            if idx in dirty:
                continue
            outs, rule, inputs = edges[idx]
            deps = [by_output[i] for i in inputs if i in by_output]
            if not expanded:
                work.append((idx, True))
                for d in deps:
                    if d not in dirty:
                        work.append((d, False))
                continue
            if rule == "phony":
                dirty[idx] = any(dirty.get(d, False) for d in deps)
                continue
            out_mtimes = [mtime(o) for o in outs]
            if any(m is None for m in out_mtimes):
                dirty[idx] = True
                continue
            oldest = min(out_mtimes)
            result = any(dirty.get(d, False) for d in deps)
            if not result:
                for inp in inputs:
                    im = mtime(inp)
                    if im is not None and im > oldest:
                        result = True
                        break
            dirty[idx] = result

    return [(edges[i][0][0], edges[i][1], edges[i][2])
            for i in reachable if dirty.get(i) and edges[i][1] != "phony"]


def cmd_plan(outdir, shard, nshards, plan_path):
    edges = parse_edges(outdir)
    dirty = dirty_edges(outdir, edges)
    # Partition ONLY compile edges while plenty remain: each shard then
    # builds a disjoint set of objects and the merge reduction is real.
    # Partitioning by directory/final target makes every shard rebuild the
    # same shared prerequisites. Windows compile outputs are .obj.
    # In the tail (<1000 compiles left) partition everything dirty so the
    # link/package edges also get spread out.
    compiles = [d for d in dirty if d[0].lower().endswith(".obj")]
    candidates = compiles if len(compiles) >= 1000 else dirty

    def weight(inputs):
        # Source size correlates with compile time (jumbo units are huge).
        # Only count source inputs; toolchain/PCH inputs are common to all
        # compiles and would swamp the balance signal.
        total = 0
        for inp in inputs:
            if not inp.lower().endswith(
                    (".cc", ".cpp", ".cxx", ".c", ".m", ".mm", ".s", ".rs")):
                continue
            try:
                total += min(os.path.getsize(os.path.join(outdir, inp)),
                             2000000)
            except OSError:
                pass
        return total

    weighted = sorted(((weight(inputs), out) for out, _r, inputs in candidates),
                      key=lambda t: (-t[0], t[1]))
    shards = [[] for _ in range(nshards)]
    loads = [0] * nshards
    for w, out in weighted:
        tgt = min(range(nshards), key=lambda i: (loads[i], len(shards[i])))
        shards[tgt].append(out)
        loads[tgt] += w
    mine = sorted(shards[shard])
    # Appending makes build.ninja newer than its gn inputs, so ninja will
    # not try to regenerate it. The merge job keeps the base build.ninja.
    with open(os.path.join(outdir, "build.ninja"), "a", newline="\n") as f:
        f.write("\nbuild shard_target: phony " +
                " ".join(escape_path(o) for o in mine) + "\n")
    plan = {
        "remaining_edges_approx": len(dirty),
        "compile_candidates": len(compiles),
        "shard": shard,
        "nshards": nshards,
        "shard_targets": len(mine),
        "shard_sizes": [len(s) for s in shards],
        "shard_loads": loads,
    }
    with open(plan_path, "w") as f:
        json.dump(plan, f)
    print(json.dumps(plan))


# ------------------------------------------------------------------ manifest
EXCLUDE = {"build.ninja", ".ninja_log", ".ninja_deps", ".ninja_lock"}


def walk_files(outdir):
    result = {}
    for root, _dirs, files in os.walk(outdir):
        for name in files:
            full = os.path.join(root, name)
            rel = os.path.relpath(full, outdir).replace(os.sep, "/")
            if rel in EXCLUDE:
                continue
            try:
                st = os.stat(full)
            except OSError:
                continue
            result[rel] = [st.st_mtime_ns, st.st_size]
    return result


def cmd_manifest(outdir, manifest_path):
    files = walk_files(outdir)
    with open(manifest_path, "w") as f:
        json.dump(files, f)
    print("manifest: %d files" % len(files))


def cmd_diff(outdir, manifest_path, list_path):
    with open(manifest_path) as f:
        before = json.load(f)
    after = walk_files(outdir)
    changed = sorted(rel for rel, meta in after.items()
                     if before.get(rel) != meta)
    # newline="\n": tar -T would otherwise see a trailing \r per name
    with open(list_path, "w", newline="\n") as f:
        for rel in changed:
            f.write(rel + "\n")
    print("diff: %d changed/new files" % len(changed))


# ------------------------------------------------------------------ merge log
def cmd_merge_log(base, others):
    lines, seen, header = [], set(), None
    for path in [base] + others:
        if not os.path.exists(path) or os.path.getsize(path) == 0:
            print("WARN: skipping missing/empty ninja_log %s" % path)
            continue
        with open(path, errors="replace") as f:
            for ln in f:
                if ln.startswith("# ninja log"):
                    header = header or ln
                    continue
                if ln not in seen:
                    seen.add(ln)
                    lines.append(ln)
    with open(base, "w", newline="\n") as f:
        f.write(header or "# ninja log v5\n")
        f.writelines(lines)
    print("merged ninja_log: %d entries" % len(lines))


# ------------------------------------------------------------------ merge deps
def parse_deps(path):
    """Return (version, {output_path: (mtime, [input_paths])})."""
    with open(path, "rb") as f:
        data = f.read()
    sig = b"# ninjadeps\n"
    if not data.startswith(sig):
        raise ValueError("%s: bad signature" % path)
    off = len(sig)
    version = struct.unpack_from("<I", data, off)[0]
    off += 4
    if version not in (3, 4):
        raise ValueError("%s: unsupported ninjadeps version %d" % (path, version))
    paths, deps = [], []
    while off + 4 <= len(data):
        size_flag = struct.unpack_from("<I", data, off)[0]
        off += 4
        size = size_flag & 0x7FFFFFFF
        is_deps = bool(size_flag & 0x80000000)
        payload = data[off:off + size]
        if len(payload) < size:
            break  # truncated tail record (killed mid-write); ignore it
        off += size
        if not is_deps:
            raw = payload[:-4].rstrip(b"\x00")
            paths.append(raw.decode(errors="replace"))
        else:
            out_id = struct.unpack_from("<i", payload, 0)[0]
            if version == 4:
                mtime = struct.unpack_from("<q", payload, 4)[0]
                rest = payload[12:]
            else:
                mtime = struct.unpack_from("<i", payload, 4)[0]
                rest = payload[8:]
            in_ids = struct.unpack("<%di" % (len(rest) // 4), rest)
            deps.append((out_id, mtime, list(in_ids)))
    by_out = {}
    for out_id, mtime, in_ids in deps:
        if 0 <= out_id < len(paths):
            ins = [paths[i] for i in in_ids if 0 <= i < len(paths)]
            by_out[paths[out_id]] = (mtime, ins)  # later record wins
    return version, by_out


def write_deps(path, version, deps_by_out):
    ids, order = {}, []

    def get_id(p):
        if p not in ids:
            ids[p] = len(order)
            order.append(p)
        return ids[p]

    records = []
    for out in sorted(deps_by_out):
        mtime, ins = deps_by_out[out]
        records.append((get_id(out), mtime, [get_id(i) for i in ins]))
    with open(path, "wb") as f:
        f.write(b"# ninjadeps\n")
        f.write(struct.pack("<I", version))
        for i, p in enumerate(order):
            raw = p.encode()
            padded = raw + b"\x00" * (((len(raw) + 3) & ~3) - len(raw))
            payload = padded + struct.pack("<I", (~i) & 0xFFFFFFFF)
            f.write(struct.pack("<I", len(payload)))
            f.write(payload)
        for out_id, mtime, in_ids in records:
            if version == 4:
                payload = struct.pack("<iq", out_id, mtime)
            else:
                payload = struct.pack("<ii", out_id, mtime)
            payload += struct.pack("<%di" % len(in_ids), *in_ids)
            f.write(struct.pack("<I", len(payload) | 0x80000000))
            f.write(payload)
    print("wrote ninjadeps v%d: %d paths, %d deps" %
          (version, len(order), len(records)))


def cmd_merge_deps(base, others):
    if os.path.exists(base) and os.path.getsize(base) > 0:
        version, merged = parse_deps(base)
    else:
        # No usable base (should not happen after setup); adopt the first
        # shard's version so the merge can still proceed.
        print("WARN: base ninja_deps missing/empty; starting from shards")
        version, merged = None, {}
    total = len(merged)
    for path in others:
        if not os.path.exists(path) or os.path.getsize(path) == 0:
            # A shard can ship an empty deps file if ninja was killed early;
            # crashing the merge on it wastes the whole round. Skip it:
            # those edges may re-dirty and the reduction gate decides.
            print("WARN: skipping missing/empty deps file %s" % path)
            continue
        try:
            v, deps = parse_deps(path)
        except Exception as e:  # noqa: BLE001 - warn and continue merging
            print("WARN: skipping unparsable deps file %s: %s" % (path, e))
            continue
        if version is None:
            version = v
        elif v != version:
            print("WARN: skipping deps file %s: version %d != %d" %
                  (path, v, version))
            continue
        merged.update(deps)
        print("%s: %d deps records" % (path, len(deps)))
    if version is None:
        print("WARN: no deps records at all; leaving base untouched")
        return
    write_deps(base, version, merged)
    print("merged ninjadeps: %d -> %d outputs" % (total, len(merged)))


def main():
    cmd = sys.argv[1]
    if cmd == "plan":
        cmd_plan(sys.argv[2], int(sys.argv[3]), int(sys.argv[4]), sys.argv[5])
    elif cmd == "manifest":
        cmd_manifest(sys.argv[2], sys.argv[3])
    elif cmd == "diff":
        cmd_diff(sys.argv[2], sys.argv[3], sys.argv[4])
    elif cmd == "merge-log":
        cmd_merge_log(sys.argv[2], sys.argv[3:])
    elif cmd == "merge-deps":
        cmd_merge_deps(sys.argv[2], sys.argv[3:])
    else:
        sys.exit("unknown command %s" % cmd)


if __name__ == "__main__":
    main()
