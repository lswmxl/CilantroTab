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
  - align NTDDI_* macros with the installed SDK: Chromium 158 compiles
    with -DNTDDI_VERSION=NTDDI_WIN11_BR, but the installed SDK
    10.0.26100.0 sdkddkver.h does not define NTDDI_WIN11_BR (it belongs
    to the phantom 28000 SDK), so NTDDI_VERSION evaluates to 0 and
    every windows.h TU loses NTDDI-gated declarations
    (FILE_INFO_BY_HANDLE_CLASS, QUERY_USER_NOTIFICATION_STATE, ...).
    Rewrite undefined NTDDI_* tokens to the newest NTDDI macro the
    installed sdkddkver.h does define.
  - patch environment.* (rc-wrapper reads it for INCLUDE/LIB): same
    phantom rewrite, plus prepend installed SDK dirs to INCLUDE/LIB
    when missing (snapshot's copy predates the vcenv prepend, so
    rc.exe could not find windows.h).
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


def defined_ntddi(inc):
    """NTDDI_* macros the installed sdkddkver.h defines: name -> value."""
    out = {}
    header = inc / "shared" / "sdkddkver.h"
    if header.exists():
        for name, val in re.findall(
                r"#define\s+(NTDDI_\w+)\s+(0x[0-9A-Fa-f]+)",
                header.read_text(errors="replace")):
            out[name] = int(val, 16)
    return out


def main():
    outdir = Path(sys.argv[1])
    ver = installed_sdk_version()
    if not ver:
        print("fix_sdk_paths: no installed Windows SDK found; skipping")
        return 0
    inc = KITS / "Include" / ver
    lib = KITS / "Lib" / ver
    ntddi = defined_ntddi(inc)
    newest_ntddi = max(ntddi, key=ntddi.get) if ntddi else None
    print("fix_sdk_paths: sdkddkver.h defines %d NTDDI macros, newest %s"
          % (len(ntddi), newest_ntddi))
    # Numeric fallback (NTDDI_WIN11_GE, the 26100 SDK's own level) when
    # sdkddkver.h could not be parsed: a numeric NTDDI_VERSION needs no
    # macro definition at all. Run #8 still compiled with
    # NTDDI_WIN11_BR after this script ran, so do not depend on the
    # header parse succeeding.
    ntddi_value = ("0x%08X" % ntddi[newest_ntddi]) if newest_ntddi \
        else "0x0A000010"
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
    targets = sorted(outdir.rglob("*.ninja")) + sorted(
        p for p in outdir.glob("environment.*") if p.is_file())
    print("fix_sdk_paths: %d target file(s) under %s"
          % (len(targets), outdir))
    for ninja in targets:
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
        # NTDDI macros the installed SDK does not define -> numeric
        # value of the newest defined level (or the fallback above).
        for token in sorted(set(re.findall(r"NTDDI_\w+", text))):
            if token not in ntddi and token != "NTDDI_VERSION":
                text, n = re.subn(r"\b%s\b" % token, ntddi_value, text)
                total += n
                print("fix_sdk_paths: %s %s -> %s (%d occurrence(s))"
                      % (ninja.name, token, ntddi_value, n))
        # environment.*: ensure INCLUDE/LIB carry the installed SDK dirs
        if ninja.name.startswith("environment."):
            additions = {
                "INCLUDE": [str(inc / sub) for sub in
                            ("um", "shared", "winrt", "cppwinrt", "ucrt")
                            if (inc / sub).exists()],
                "LIB": [str(lib / sub / "x64") for sub in ("um", "ucrt")
                        if (lib / sub / "x64").exists()],
            }
            # environment.* is a NUL-separated environment block
            # (tool_wrapper._GetEnv / midl.py split on '\0'), NOT
            # newline KEY=value lines. The old line-based prepend
            # therefore never triggered: rc/midl kept failing to
            # find SDK headers (winresrc.h / oaidl.idl, run #15
            # reduction 2) while this script reported 0 changes.
            sep = "\0" if "\0" in text else "\n"
            pairs = [p for p in text.split(sep) if p.strip()]
            seen = set()
            for i, pair in enumerate(pairs):
                if "=" not in pair:
                    print("fix_sdk_paths: %s unparsed pair: %r"
                          % (ninja.name, pair[:120]))
                    continue
                key, _, value = pair.partition("=")
                var = key.strip().upper()
                if var in additions:
                    print("fix_sdk_paths: %s %s=%s"
                          % (ninja.name, var, value[:400]))
                    seen.add(var)
                    dirs = additions[var]
                    existing = [d.strip().strip('"')
                                for d in value.split(";") if d.strip()]
                    have = {d.lower() for d in existing}
                    missing = [d for d in dirs if d.lower() not in have]
                    if missing:
                        pairs[i] = "%s=%s" % (
                            key, ";".join(missing + existing))
                        total += 1
                        print("fix_sdk_paths: %s prepended %d %s dir(s)"
                              % (ninja.name, len(missing), var))
            for var, dirs in additions.items():
                if var not in seen and dirs:
                    pairs.append("%s=%s" % (var, ";".join(dirs)))
                    total += 1
                    print("fix_sdk_paths: %s appended missing %s"
                          % (ninja.name, var))
            text = sep.join(pairs) + (sep + sep if sep == "\0" else "\n")
        if text != orig:
            ninja.write_text(text)
            print("fix_sdk_paths: rewrote %s" % ninja.name)
    print("fix_sdk_paths: %d replacement(s)" % total)
    return 0


if __name__ == "__main__":
    sys.exit(main())
