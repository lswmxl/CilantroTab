#!/usr/bin/env python3
"""Apply the r3 canvas delta to a restored snapshot source tree.

The snapshot already contains the r2 delta (deviceMemory/Intl/canvas
refine). This script injects only the r3 canvas change
(024-canvas-noise-r3.patch: blend-line-restricted readback noise plus
one-pixel context expansion in getImageData) so ninja recompiles exactly
the two affected translation units.

Idempotent: a file that already reverse-applies is left alone, and files
are only re-timestamped when a change was actually applied, so later
relay rounds (whose snapshot already contains the delta) stay clean.

Changed files get a fixed mtime: newer than every r2 snapshot object
(compiled 2026-12-20 morning UTC), older than any object compiled in
this or later rounds. That keeps shard-compiled objects clean when the
merge job overlays them onto its own restored tree, even though merge
applies the delta after the shards have finished.
"""
import os
import pathlib
import sys

FIXED_MTIME = 1797765340  # set at r3 dispatch time (2026-12-20)


def parse_patch(text):
    """Yield (path, hunks); each hunk is (old_lines, new_lines)."""
    files = []
    current = None
    hunk = None
    for line in text.splitlines(keepends=True):
        if line.startswith("diff --git "):
            current = {"path": None, "hunks": []}
            files.append(current)
            hunk = None
        elif line.startswith("+++ b/"):
            current["path"] = line[6:].strip()
        elif line.startswith("@@ "):
            hunk = ([], [])
            current["hunks"].append(hunk)
        elif hunk is not None and line[:1] in (" ", "-", "+"):
            if line[0] in (" ", "-"):
                hunk[0].append(line[1:])
            if line[0] in (" ", "+"):
                hunk[1].append(line[1:])
        elif line.startswith("\\"):
            pass
    return [(f["path"], f["hunks"]) for f in files if f["path"]]


def apply_hunks(lines, hunks):
    out = list(lines)
    search_from = 0
    for old, new in hunks:
        found = -1
        for i in range(search_from, len(out) - len(old) + 1):
            if out[i:i + len(old)] == old:
                found = i
                break
        if found < 0:
            return None
        out[found:found + len(old)] = new
        search_from = found + len(new)
    return out


def main():
    src = pathlib.Path(sys.argv[1])
    patch_dir = pathlib.Path(sys.argv[2])
    patch_path = patch_dir / "024-canvas-noise-r3.patch"
    if not patch_path.is_file():
        print(f"delta_r3: ERROR missing {patch_path}", file=sys.stderr)
        return 1
    changed = []
    for rel, hunks in parse_patch(patch_path.read_text(encoding="utf-8")):
        target = src / rel
        if not target.is_file():
            print(f"delta_r3: ERROR missing source {target}", file=sys.stderr)
            return 1
        lines = target.read_bytes().decode("utf-8").splitlines(keepends=True)
        reversed_hunks = [(new, old) for old, new in hunks]
        if apply_hunks(lines, reversed_hunks) is not None:
            print(f"delta_r3: already applied: {rel}")
            continue
        result = apply_hunks(lines, hunks)
        if result is None:
            print(f"delta_r3: ERROR 024 does not apply to {rel}",
                  file=sys.stderr)
            return 1
        target.write_bytes("".join(result).encode("utf-8"))
        changed.append(rel)
        print(f"delta_r3: applied 024 -> {rel}")
    if not changed:
        print("delta_r3: delta already present, no timestamps touched")
        return 0
    for rel in changed:
        os.utime(src / rel, (FIXED_MTIME, FIXED_MTIME))
    print(f"delta_r3: {len(changed)} files changed and re-timestamped")
    return 0


if __name__ == "__main__":
    sys.exit(main())
