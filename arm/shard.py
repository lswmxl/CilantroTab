#!/usr/bin/env python3
"""Shard helpers for parallel kernel150 relay.

Subcommands:
  plan OUTDIR SHARD NSHARDS   parse build.ninja, compute dirty edges reachable
                              from chrome/chromedriver, assign to shards,
                              append phony shard_target to build.ninja,
                              write plan.json in OUTDIR
  manifest OUTDIR MANIFEST    record out/Default file mtimes/sizes
  diff OUTDIR MANIFEST LIST   list changed/new files vs manifest
  merge-log BASE SHARDLOG...  merge .ninja_log files into BASE (in place)
  merge-deps BASE SHARDDEPS... merge .ninja_deps files into BASE (in place)
"""
import hashlib
import json
import os
import struct
import sys


# ---------------------------------------------------------------- plan
def ninja_tokens(s):
    """Split a build-statement fragment on unescaped spaces, unescape."""
    toks, cur, i = [], "", 0
    while i < len(s):
        c = s[i]
        if c == "$" and i + 1 < len(s) and s[i + 1] in " :$":
            cur += s[i + 1]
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


def ninja_escape(path):
    return path.replace("$", "$$").replace(" ", "$ ").replace(":", "$:")


def parse_build_ninja(outdir):
    """Return list of edges: (outputs, rule, inputs) with paths as written."""
    edges = []
    seen_files = set()

    def parse_file(path):
        if path in seen_files or not os.path.exists(path):
            return
        seen_files.add(path)
        with open(path, errors="replace") as f:
            raw_lines = f.read().splitlines()
        # join continuations: line ending with ' $'
        lines = []
        buf = ""
        for ln in raw_lines:
            if ln.endswith(" $"):
                buf += ln[:-2] + " "
            else:
                lines.append(buf + ln)
                buf = ""
        if buf:
            lines.append(buf)
        for ln in lines:
            if ln.startswith("subninja "):
                parse_file(os.path.join(outdir, ln[9:].strip()))
            elif ln.startswith("build "):
                body = ln[6:]
                # split at ': ' separating outputs from rule+inputs
                # outputs may contain escaped spaces '$ '; handle simply
                idx = body.find(": ")
                if idx < 0:
                    continue
                outs_part = body[:idx]
                rest = body[idx + 2:]
                # implicit outputs after ' | '; paths may contain escaped
                # spaces/colons ($ , $:) -- tokenize respecting escapes.
                # (Run #1 failure: plain split() glued multi-output edges
                # with $-escaped spaces into one bogus target name.)
                outs = ninja_tokens(outs_part.split(" | ")[0])
                parts = ninja_tokens(rest)
                if not parts:
                    continue
                rule = parts[0]
                inputs = [tok for tok in parts[1:] if tok not in ("|", "||")]
                if outs:
                    edges.append((outs, rule, inputs))

    parse_file(os.path.join(outdir, "build.ninja"))
    return edges


def compute_dirty(outdir, edges):
    """Approximate ninja dirty set for edges reachable from chrome targets."""
    by_output = {}
    for idx, (outs, rule, inputs) in enumerate(edges):
        for o in outs:
            by_output.setdefault(o, idx)

    # reachable edges from chrome / chromedriver
    reachable = set()
    stack = []
    for target in ("chrome", "chromedriver"):
        if target in by_output:
            stack.append(by_output[target])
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

    def is_dirty(idx, visiting):
        if idx in dirty:
            return dirty[idx]
        if idx in visiting:
            return False
        visiting.add(idx)
        outs, rule, inputs = edges[idx]
        if rule == "phony":
            result = any(
                is_dirty(by_output[i], visiting) for i in inputs if i in by_output
            )
        else:
            out_mtimes = [mtime(o) for o in outs]
            if any(m is None for m in out_mtimes):
                result = True
            else:
                oldest_out = min(out_mtimes)
                result = False
                for inp in inputs:
                    if inp in by_output and is_dirty(by_output[inp], visiting):
                        result = True
                        break
                    im = mtime(inp)
                    if im is not None and im > oldest_out:
                        result = True
                        break
        visiting.discard(idx)
        dirty[idx] = result
        return result

    sys.setrecursionlimit(100000)
    result = []
    for idx in reachable:
        outs, rule, inputs = edges[idx]
        if rule == "phony":
            continue
        if is_dirty(idx, set()):
            result.append((outs[0], rule, inputs))
    return result


def shard_key(output):
    parts = output.split("/")
    if parts[0] == "obj" and len(parts) > 2:
        return "/".join(parts[:3])
    if len(parts) > 1:
        return "/".join(parts[:2])
    return output


def cmd_plan(outdir, shard, nshards, plan_path):
    edges = parse_build_ninja(outdir)
    dirty = compute_dirty(outdir, edges)
    # Run #4 post-mortem: partitioning ALL dirty outputs by directory made
    # every shard's dependency closure start with the same prerequisite
    # compiles (archive/link targets pull in whole directories): 3 shards
    # built 1025 edges but only 475 unique files, merge reduction 102.
    # While plenty of compile edges remain, shard ONLY .o outputs: each
    # shard compiles a disjoint set of objects; shared gen/PCH
    # prerequisites are rebuilt per shard but are comparatively cheap.
    # Archives/links/bundles stay dirty for the tail phase, where the
    # fallback below partitions everything (remaining is small then, or
    # a single-line leg can finish it).
    compiles = [d for d in dirty if d[0].endswith(".o")]
    candidates = compiles if len(compiles) >= 1000 else dirty
    # Balance by total input size (source size correlates with compile
    # time; jumbo units are huge). Deterministic: every shard restores
    # the same snapshot and must compute the identical partition.
    def weight(inputs):
        # source inputs only: implicit/order-only inputs (toolchain
        # binaries, PCH) are common to all compiles and would swamp the
        # balance signal
        total = 0
        for inp in inputs:
            if not inp.endswith((".cc", ".cpp", ".c", ".m", ".mm", ".S", ".rs")):
                continue
            try:
                total += min(os.path.getsize(os.path.join(outdir, inp)), 2000000)
            except OSError:
                pass
        return total

    weighted = sorted(
        ((weight(inputs), out) for out, _rule, inputs in candidates),
        key=lambda t: (-t[0], t[1]),
    )
    shards = [[] for _ in range(nshards)]
    loads = [0] * nshards
    for w, out in weighted:
        tgt = min(range(nshards), key=lambda i: (loads[i], len(shards[i])))
        shards[tgt].append(out)
        loads[tgt] += w
    mine = sorted(shards[shard])
    # append phony target; build.ninja mtime becomes newer than gn inputs,
    # so ninja will not regen. Merge keeps the base build.ninja.
    with open(os.path.join(outdir, "build.ninja"), "a") as f:
        f.write("\nbuild shard_target: phony " + " ".join(
            ninja_escape(o) for o in mine) + "\n")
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


# ---------------------------------------------------------------- manifest
EXCLUDE = {"build.ninja", ".ninja_log", ".ninja_deps", ".ninja_lock"}


def walk_files(outdir):
    result = {}
    for root, dirs, files in os.walk(outdir):
        for name in files:
            full = os.path.join(root, name)
            rel = os.path.relpath(full, outdir)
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
    print(f"manifest: {len(files)} files")


def cmd_diff(outdir, manifest_path, list_path):
    with open(manifest_path) as f:
        before = json.load(f)
    after = walk_files(outdir)
    changed = [rel for rel, meta in after.items() if before.get(rel) != meta]
    with open(list_path, "w") as f:
        for rel in sorted(changed):
            f.write(rel + "\n")
    print(f"diff: {len(changed)} changed/new files")


# ---------------------------------------------------------------- merge log
def cmd_merge_log(base, others):
    lines = []
    seen = set()
    header = None
    for path in [base] + others:
        if not os.path.exists(path):
            continue
        with open(path, errors="replace") as f:
            for ln in f:
                if ln.startswith("# ninja log"):
                    header = header or ln
                    continue
                if ln not in seen:
                    seen.add(ln)
                    lines.append(ln)
    with open(base, "w") as f:
        f.write(header or "# ninja log v5\n")
        f.writelines(lines)
    print(f"merged ninja_log: {len(lines)} entries")


# ---------------------------------------------------------------- merge deps
def parse_deps(path):
    """Return (version, paths list, deps list of (out_path, mtime, [in_paths]))."""
    with open(path, "rb") as f:
        data = f.read()
    sig = b"# ninjadeps\n"
    if not data.startswith(sig):
        raise ValueError(f"{path}: bad signature")
    off = len(sig)
    version = struct.unpack_from("<I", data, off)[0]
    off += 4
    if version not in (3, 4):
        raise ValueError(f"{path}: unsupported ninjadeps version {version}")
    paths = []
    deps = []
    while off + 4 <= len(data):
        size_flag = struct.unpack_from("<I", data, off)[0]
        off += 4
        size = size_flag & 0x7FFFFFFF
        is_deps = bool(size_flag & 0x80000000)
        payload = data[off:off + size]
        if len(payload) < size:
            break  # truncated tail record; ignore
        off += size
        if not is_deps:
            # payload: path padded to 4-byte boundary + uint32 checksum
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
    # resolve ids to paths; later deps record for same output wins
    by_out = {}
    for out_id, mtime, in_ids in deps:
        if out_id < 0 or out_id >= len(paths):
            continue
        ins = [paths[i] for i in in_ids if 0 <= i < len(paths)]
        by_out[paths[out_id]] = (mtime, ins)
    return version, paths, by_out


def write_deps(path, version, deps_by_out):
    # assign ids in deterministic order: outputs and inputs as encountered
    ids = {}
    order = []

    def get_id(p):
        if p not in ids:
            ids[p] = len(order)
            order.append(p)
        return ids[p]

    records = []
    for out in sorted(deps_by_out):
        mtime, ins = deps_by_out[out]
        out_id = get_id(out)
        in_ids = [get_id(i) for i in ins]
        records.append((out_id, mtime, in_ids))
    with open(path, "wb") as f:
        f.write(b"# ninjadeps\n")
        f.write(struct.pack("<I", version))
        for i, p in enumerate(order):
            raw = p.encode()
            padded_len = (len(raw) + 3) & ~3
            payload = raw + b"\x00" * (padded_len - len(raw))
            payload += struct.pack("<I", (~i) & 0xFFFFFFFF)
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
    print(f"wrote ninjadeps v{version}: {len(order)} paths, {len(records)} deps")


def cmd_merge_deps(base, others):
    if os.path.exists(base) and os.path.getsize(base) > 0:
        version, _, merged = parse_deps(base)
    else:
        # fresh tree (setup-only snapshot): no base deps yet; seed from
        # the first valid shard file below
        version, merged = None, {}
    total = len(merged)
    for path in others:
        if not os.path.exists(path) or os.path.getsize(path) == 0:
            # Run #2: shard 3 shipped a 0-byte ninja_deps (and shards 2/3
            # 0-byte ninja_log); crashing merge on it wastes the whole
            # round. Skip it: those edges may re-dirty, gate decides.
            print(f"WARN: skipping missing/empty deps file {path}")
            continue
        try:
            v, _, deps = parse_deps(path)
        except Exception as e:
            print(f"WARN: skipping unparsable deps file {path}: {e}")
            continue
        if version is None:
            version = v
        elif v != version:
            raise ValueError(f"version mismatch {v} vs {version}")
        merged.update(deps)
        print(f"{path}: {len(deps)} deps records")
    if version is None:
        print("WARN: no valid deps anywhere; leaving base untouched")
        return
    write_deps(base, version, merged)
    print(f"merged ninjadeps: {total} -> {len(merged)} outputs")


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
        sys.exit(f"unknown command {cmd}")


if __name__ == "__main__":
    main()
