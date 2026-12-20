#!/usr/bin/env python3
"""Apply the r2 kernel delta to a restored snapshot source tree.

The shard relay restores a snapshot containing the previously patched
source + build outputs; it never re-applies the patch series. This script
injects the r2 changes (deviceMemory cap, Intl default locale, canvas
noise refinement) into that restored tree so ninja recompiles exactly the
affected translation units instead of packaging the old binary.

r2.1: canvas channel selection must reduce (z >> 16) modulo 3 before
casting to int; the raw cast can go negative and trap the renderer.
Source of truth is the patch series in the repo checkout
(kernel150/core/patches/extra/fingerprint/022-*.patch, 023-*.patch),
applied here with a small unified-diff applier. Idempotent: a file that
already reverse-applies is left alone, and files are only re-timestamped
when a change was actually applied, so later relay rounds (whose snapshot
already contains the delta) stay clean.

Changed/touched files get a fixed mtime (2026-12-20T00:00:00Z): newer
than every pre-delta snapshot object (Dec 17-19), older than any object
compiled in this or later rounds. That keeps shard-compiled objects
clean when the merge job overlays them onto its own restored tree, even
though merge applies the delta after the shards have finished.

content/renderer/BUILD.gn is deliberately skipped: the delta must not
touch GN inputs (the shard planner suppresses regen), and the added dep
is only needed for fresh gn gen; the switch symbol already links into
the binary through existing deps.
"""
import os
import pathlib
import sys

FIXED_MTIME = 1797724800  # 2026-12-20T00:00:00Z

# Files including components/ungoogled/ungoogled_switches.h, whose content
# changes in 022. The shard planner only looks at explicit build.ninja
# inputs and ignores .ninja_deps header dependencies, so these .cc files
# must be re-timestamped for the shards to claim their edges.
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
    or None if any hunk's old block is not found exactly once in order."""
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

    for name in ("022-intl-default-locale.patch",
                 "023-canvas-noise-refine.patch"):
        patch_path = patch_dir / name
        if not patch_path.is_file():
            print(f"delta_r2: ERROR missing {patch_path}", file=sys.stderr)
            return 1
        for rel, hunks in parse_patch(
                patch_path.read_text(encoding="utf-8")):
            if rel == "content/renderer/BUILD.gn":
                print(f"delta_r2: skip {rel} (GN input, fresh builds only)")
                continue
            target = src / rel
            if not target.is_file():
                print(f"delta_r2: ERROR missing source {target}",
                      file=sys.stderr)
                return 1
            lines = target.read_bytes().decode("utf-8").splitlines(
                keepends=True)
            reversed_hunks = [(new, old) for old, new in hunks]
            if apply_hunks(lines, reversed_hunks) is not None:
                print(f"delta_r2: already applied: {rel}")
                continue
            result = apply_hunks(lines, hunks)
            if result is None:
                print(f"delta_r2: ERROR {name} does not apply to {rel}",
                      file=sys.stderr)
                return 1
            target.write_bytes("".join(result).encode("utf-8"))
            changed.append(rel)
            print(f"delta_r2: applied {name} -> {rel}")

    if not changed:
        print("delta_r2: delta already present, no timestamps touched")
        return 0

    touched = set(changed) | set(SWITCH_INCLUDERS)
    for rel in sorted(touched):
        path = src / rel
        if path.is_file():
            os.utime(path, (FIXED_MTIME, FIXED_MTIME))
        else:
            print(f"delta_r2: WARN touch target missing: {rel}",
                  file=sys.stderr)
    print(f"delta_r2: {len(changed)} files changed, "
          f"{len(touched)} files re-timestamped")
    return 0


if __name__ == "__main__":
    sys.exit(main())
