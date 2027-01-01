#!/usr/bin/env python3
"""Align baked SDK paths in out/Default/*.ninja with the installed SDK.

VS18 vcvars advertises Windows SDK 10.0.28000.0, which is not installed
on the runner; setup_toolchain.py drops the nonexistent entries, so the
generated build.ninja -imsvc list ends up with only ucrt + NETFXSDK um
and no Kits um/shared. Every TU including windows.h then fails
(FILE_INFO_BY_HANDLE_CLASS unknown, mixed/trimmed headers).

Run after snapshot restore (shard/merge) and after gn gen (setup):
  - replace the NETFXSDK -imsvc entry with the installed SDK's
    um/shared/winrt/cppwinrt include dirs
  - rewrite any phantom SDK version string to the installed version
  - replace NETFXSDK /LIBPATH entries with Kits um/ucrt lib dirs
Idempotent; prints what it changed.
"""
import glob
import os
import re
import sys
from pathlib import Path

KITS = Path(r"C:\Program Files (x86)\Windows Kits\10")


def installed_sdk_version():
    cands = []
    for d in glob.glob(str(KITS / "Include" / "10.*")):
        if (Path(d) / "um" / "windows.h").exists():
            cands.append(Path(d).name)
    if not cands:
        return None
    return sorted(cands)[-1]


def main():
    outdir = Path(sys.argv[1])
    ver = installed_sdk_version()
    if not ver:
        print("fix_sdk_paths: no installed Windows SDK found; skipping")
        return 0
    inc = KITS / "Include" / ver
    lib = KITS / "Lib" / ver
    # GN writes these as "-imsvc<path>" (quote before -imsvc).
    imsvc = " ".join(
        '"-imsvc%s"' % (inc / sub)
        for sub in ("um", "shared", "winrt", "cppwinrt")
        if (inc / sub).exists())
    libpath = " ".join(
        '/LIBPATH:"%s"' % (lib / sub / "x64")
        for sub in ("um", "ucrt")
        if (lib / sub / "x64").exists())
    print("fix_sdk_paths: installed SDK %s" % ver)

    total = 0
    for ninja in sorted(outdir.glob("*.ninja")):
        text = ninja.read_text(errors="replace")
        orig = text
        # NETFXSDK include entry -> installed SDK include dirs
        text, n = re.subn(
            r'"-imsvc[^"]*NETFXSDK[^"]*"', lambda m: imsvc, text)
        total += n
        text, n = re.subn(
            r'-imsvc"[^"]*NETFXSDK[^"]*"', lambda m: imsvc, text)
        total += n
        # NETFXSDK lib entry -> installed SDK lib dirs
        if libpath:
            text, n = re.subn(
                r'/LIBPATH:"[^"]*NETFXSDK[^"]*"', lambda m: libpath, text)
            total += n
        # Phantom SDK version strings -> installed version
        for phantom in sorted(set(re.findall(r"10\.0\.\d+\.0", text))):
            if phantom != ver and not (KITS / "Include" / phantom).exists():
                text = text.replace(phantom, ver)
                total += 1
                print("fix_sdk_paths: %s %s -> %s" % (ninja.name, phantom, ver))
        if text != orig:
            ninja.write_text(text)
            print("fix_sdk_paths: rewrote %s" % ninja.name)
    print("fix_sdk_paths: %d replacement(s)" % total)
    return 0


if __name__ == "__main__":
    sys.exit(main())
