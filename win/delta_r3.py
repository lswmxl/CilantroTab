#!/usr/bin/env python3
"""Apply the r3 kernel delta to a restored snapshot source tree.

The snapshot is the pre-r2 tree (merge only saves a snapshot when work
remains; the r2 rounds completed in one round, so no r2 snapshot was
ever committed -- each round re-injects the delta). This script applies
022 (Intl), 023 (deviceMemory + canvas refine) and 024 (canvas r3:
blend-line-restricted noise) in series order. If a future snapshot does
contain some of these, the reverse-apply check skips them, so the
script is idempotent either way.

Changed files (plus the switches.h includers when 022/023 actually
changed, since the shard planner ignores header deps) get a fixed
mtime: newer than every snapshot object, older than any object compiled
in this or later rounds, keeping shard objects clean under merge
overlay. content/renderer/BUILD.gn is skipped (GN input).
"""
import os
import pathlib
import sys

FIXED_MTIME = 1797765613  # set at r3 dispatch time (2026-12-20)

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

def parse_patch(text):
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
    changed = []
    base_changed = False
    # If 024 is already present in a file, earlier patches touching the
    # same file (023 -> static_bitmap_image.cc) can neither forward- nor
    # reverse-apply; treat them as applied. This keeps the script
    # idempotent on a snapshot that already contains the full r3 delta.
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
                 "024-canvas-noise-r3.patch"):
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
    if not changed:
        print("delta_r3: delta already present, no timestamps touched")
        return 0
    touched = set(changed)
    if base_changed:
        touched |= set(SWITCH_INCLUDERS)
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
