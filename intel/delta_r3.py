#!/usr/bin/env python3
"""Apply the r3 kernel delta to a restored Intel snapshot source tree.

The build-state-150 snapshot (leg 39, remaining 450 edges) predates the
r2/r3 rounds: its source tree is the r1 tree (dual-rule + canvas guard,
UA version table still 148, no 022/023/024). The relay restores that
snapshot and never re-applies the patch series, so this script injects,
in series order:

  022  Intl default locale follows --lang
  023  deviceMemory capped at 8 + canvas noise refinement
  024  canvas noise restricted to blend-line pixels (r3)
  025  macOS architecture/GPU pool follows build arch (r4)
  UA   Chromium/Edge version table 148 -> 150 in fingerprint_data.h
       (Win/Linux snapshots already carried this; Intel did not)

Source of truth for 022/023/024 is the patch series in the repo
checkout (kernel150/core/patches/extra/fingerprint/), applied here
with a small unified-diff applier. Idempotent: a hunk that already
reverse-applies is left alone, and files are only re-timestamped when
a change was actually applied, so a later relay leg whose snapshot
already contains the delta stays clean. If 024 is already present in
a file, earlier patches touching the same file (023 ->
static_bitmap_image.cc) can neither forward- nor reverse-apply and
are treated as applied.

Changed files (plus the ungoogled_switches.h includers when 022/023
actually changed, and the fingerprint_data.h includer when the UA
table changed) get a fixed mtime: newer than every snapshot object
(Dec 17), older than any object compiled in this or later rounds.
That makes ninja recompile exactly the affected translation units
(header deps in .ninja_deps cover the rest) without leaving the
tree dirty for a subsequent leg.

content/renderer/BUILD.gn is deliberately skipped: the delta must
not touch GN inputs (no gn regen on a restored tree), and the added
dep is only needed for fresh gn gen; the switch symbol already
links into the binary through existing deps (same call as Win/Linux).
"""
import os
import pathlib
import sys

FIXED_MTIME = 1797801600  # 2026-12-21T00:00:00Z

# Files including components/ungoogled/ungoogled_switches.h, whose
# content changes in 022.
SWITCH_INCLUDERS = [
    "chrome/browser/about_flags.cc",
    "components/ungoogled/ungoogled_switches.cc",
    "content/browser/renderer_host/render_process_host_impl.cc",
    "third_party/blink/renderer/core/dom/document.cc",
    "third_party/blink/renderer/core/dom/element.cc",
    "third_party/blink/renderer/core/dom/range.cc",
    "third_party/blink/renderer/core/execution_context/navigator_base.cc",
    "third_party/blink/renderer/core/frame/navigator.cc",
    "third_party/blink/renderer/core/frame/navigator_concurrent_hardware.cc",
    "third_party/blink/renderer/core/frame/navigator_device_memory.cc",
    "third_party/blink/renderer/core/html/canvas/html_canvas_element.cc",
    "third_party/blink/renderer/core/timezone/timezone_controller.cc",
    "third_party/blink/renderer/modules/canvas/canvas2d/base_rendering_context_2d.cc",
    "third_party/blink/renderer/modules/webaudio/offline_audio_context.cc",
    "third_party/blink/renderer/modules/webgl/webgl_fingerprint.cc",
    "third_party/blink/renderer/platform/fonts/font_cache.cc",
    "third_party/blink/renderer/platform/graphics/image_data_buffer.cc",
    "third_party/blink/renderer/platform/graphics/static_bitmap_image.cc",
]

UA_TABLE_FILE = "components/ungoogled/fingerprint_data.h"
UA_INCLUDERS = [
    "third_party/blink/common/user_agent/user_agent_metadata.cc",
]
UA_REPLACEMENTS = [
    ('"148.0.7778.217"', '"150.0.7871.186"'),
    ('"148.0.7778.179"', '"150.0.7871.181"'),
    ('"148.0.7778.168"', '"150.0.7871.128"'),
    ('"148.0.7778.97"', '"150.0.7871.124"'),
    ('"148.0.3967.54"', '"150.0.4078.105"'),
    ('"148.0.3967.96"', '"150.0.4078.99"'),
    ('"148.0.3967.83"', '"150.0.4078.96"'),
    ('"148.0.3967.70"', '"150.0.4078.83"'),
    ('"148.0.0.0"', '"150.0.0.0"'),
]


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
            pass  # "\ No newline at end of file" markers: not expected here
    return [(f["path"], f["hunks"]) for f in files if f["path"]]


def apply_hunks(lines, hunks):
    """Apply hunks to lines (list of str with endings). Return new lines
    or None if any hunk's old block is not found in order."""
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


def apply_ua_table(src):
    """148 -> 150 version table. Return True if changed, False if
    already applied, None on error."""
    target = src / UA_TABLE_FILE
    if not target.is_file():
        print(f"delta_r3: ERROR missing source {target}", file=sys.stderr)
        return None
    text = target.read_bytes().decode("utf-8")
    changed = False
    for old, new in UA_REPLACEMENTS:
        n_old = text.count(old)
        n_new = text.count(new)
        if n_old == 1 and n_new == 0:
            text = text.replace(old, new)
            changed = True
        elif n_old == 0 and n_new == 1:
            continue  # already applied
        else:
            print(f"delta_r3: ERROR UA table {old} count={n_old} "
                  f"{new} count={n_new} in {UA_TABLE_FILE}",
                  file=sys.stderr)
            return None
    if changed:
        target.write_bytes(text.encode("utf-8"))
        print(f"delta_r3: applied UA version table 148->150 -> "
              f"{UA_TABLE_FILE}")
    else:
        print(f"delta_r3: already applied: {UA_TABLE_FILE} (UA table)")
    return changed


def main():
    src = pathlib.Path(sys.argv[1])
    patch_dir = pathlib.Path(sys.argv[2])
    changed = []
    base_changed = False
    superseded = set()
    patch024 = patch_dir / "024-canvas-noise-r3.patch"
    if patch024.is_file():
        for rel, hunks in parse_patch(
                patch024.read_text(encoding="utf-8")):
            target = src / rel
            if not target.is_file():
                continue
            lines = target.read_bytes().decode("utf-8").splitlines(
                keepends=True)
            if apply_hunks(lines, [(new, old) for old, new in hunks]) \
                    is not None:
                superseded.add(rel)
    for name in ("022-intl-default-locale.patch",
                 "023-canvas-noise-refine.patch",
                 "024-canvas-noise-r3.patch",
                 "025-mac-arch-gpu-pool.patch"):
        patch_path = patch_dir / name
        if not patch_path.is_file():
            print(f"delta_r3: ERROR missing {patch_path}", file=sys.stderr)
            return 1
        for rel, hunks in parse_patch(patch_path.read_text(encoding="utf-8")):
            if rel in superseded and not name.startswith("024"):
                print(f"delta_r3: superseded by 024, skip {rel}")
                continue
            if rel == "content/renderer/BUILD.gn":
                print(f"delta_r3: skip {rel} (GN input, fresh builds only)")
                continue
            target = src / rel
            if not target.is_file():
                print(f"delta_r3: ERROR missing source {target}",
                      file=sys.stderr)
                return 1
            lines = target.read_bytes().decode("utf-8").splitlines(
                keepends=True)
            reversed_hunks = [(new, old) for old, new in hunks]
            if apply_hunks(lines, reversed_hunks) is not None:
                print(f"delta_r3: already applied: {rel}")
                continue
            result = apply_hunks(lines, hunks)
            if result is None:
                print(f"delta_r3: ERROR {name} does not apply to {rel}",
                      file=sys.stderr)
                return 1
            target.write_bytes("".join(result).encode("utf-8"))
            changed.append(rel)
            if not name.startswith("024"):
                base_changed = True
            print(f"delta_r3: applied {name} -> {rel}")

    ua_changed = apply_ua_table(src)
    if ua_changed is None:
        return 1
    if ua_changed:
        changed.append(UA_TABLE_FILE)

    if not changed:
        print("delta_r3: delta already present, no timestamps touched")
        return 0
    touched = set(changed)
    if base_changed:
        touched |= set(SWITCH_INCLUDERS)
    if ua_changed:
        touched |= set(UA_INCLUDERS)
    for rel in sorted(touched):
        path = src / rel
        if path.is_file():
            os.utime(path, (FIXED_MTIME, FIXED_MTIME))
        else:
            print(f"delta_r3: WARN touch target missing: {rel}",
                  file=sys.stderr)
    print(f"delta_r3: {len(changed)} files changed, "
          f"{len(touched)} files re-timestamped")
    return 0


if __name__ == "__main__":
    sys.exit(main())
