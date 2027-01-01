#!/usr/bin/env python3
"""Capture the Visual Studio build environment (vcvars64) as a dict.

Chromium's Windows build needs the MSVC/SDK environment that vcvars64.bat
sets up, plus DEPOT_TOOLS_WIN_TOOLCHAIN=0 so gn/ninja use the locally
installed VS instead of a depot_tools-downloaded toolchain. Capturing the
environment once lets us launch ninja/gn/bindgen directly (and supervise
them) instead of going through cmd.exe /k wrappers.
"""
import os
import subprocess
from pathlib import Path


def vcvars_path():
    vswhere = Path(os.environ.get("ProgramFiles(x86)", r"C:\Program Files (x86)"),
                   "Microsoft Visual Studio", "Installer", "vswhere.exe")
    out = subprocess.run(
        [str(vswhere), "-products", "*", "-prerelease", "-latest",
         "-property", "installationPath"],
        check=True, capture_output=True, text=True)
    install = out.stdout.strip()
    if not install:
        raise RuntimeError("vswhere found no Visual Studio installation")
    path = Path(install, "VC", "Auxiliary", "Build", "vcvars64.bat")
    if not path.exists():
        raise RuntimeError("vcvars64.bat not found at %s" % path)
    print("VS install: %s" % install, flush=True)
    return path


def build_env():
    """Return os.environ overlaid with vcvars64 variables."""
    bat = vcvars_path()
    # shell=True with a single string: passing this as a list makes Python
    # quote the whole cmd /c argument, and cmd then fails to parse the
    # embedded quotes around the vcvars path (setup run #3 failure).
    proc = subprocess.run(
        'call "%s" >nul && set' % bat,
        shell=True, capture_output=True, text=True)
    if proc.returncode != 0:
        raise RuntimeError(
            "vcvars64.bat failed rc=%d\nstdout tail:\n%s\nstderr tail:\n%s"
            % (proc.returncode, proc.stdout[-2000:], proc.stderr[-2000:]))
    env = dict(os.environ)
    for line in proc.stdout.splitlines():
        if "=" in line:
            key, _, value = line.partition("=")
            env[key] = value
    # VS18 runner image: vcvars64 puts a Windows SDK version in
    # INCLUDE/LIB that is not actually installed (10.0.28000.0), and
    # gn's setup_toolchain.py hard-fails on the nonexistent path.
    # Drop nonexistent entries from the search-path variables.
    for var in ("INCLUDE", "LIB", "LIBPATH"):
        for key in list(env):
            if key.upper() == var:
                kept = [d for d in env[key].split(";")
                        if d and Path(d).exists()]
                dropped = [d for d in env[key].split(";")
                           if d and not Path(d).exists()]
                if dropped:
                    print("vcenv: dropping nonexistent %s entries: %s"
                          % (key, dropped), flush=True)
                env[key] = ";".join(kept)
    # Dropping the phantom SDK leaves INCLUDE/LIB without Kits um/shared
    # (only ucrt + NETFXSDK survive), and every TU including windows.h
    # fails. Prepend the actually-installed SDK's dirs so header/lib
    # search is consistent. build.ninja's baked -imsvc list is aligned
    # separately by win/fix_sdk_paths.py.
    kits = Path(r"C:\Program Files (x86)\Windows Kits\10")
    versions = sorted(
        d.name for d in (kits / "Include").glob("10.*")
        if (d / "um" / "windows.h").exists()) if (kits / "Include").exists() else []
    if versions:
        ver = versions[-1]
        print("vcenv: installed Windows SDK %s" % ver, flush=True)
        additions = {
            "INCLUDE": [str(kits / "Include" / ver / sub)
                        for sub in ("um", "shared", "winrt", "cppwinrt", "ucrt")],
            "LIB": [str(kits / "Lib" / ver / sub / "x64")
                    for sub in ("um", "ucrt")],
        }
        for var, dirs in additions.items():
            dirs = [d for d in dirs if Path(d).exists()]
            if not dirs:
                continue
            key = next((k for k in env if k.upper() == var), var)
            existing = [d for d in env.get(key, "").split(";") if d]
            env[key] = ";".join(dirs + [d for d in existing
                                         if d not in dirs])
    env["DEPOT_TOOLS_WIN_TOOLCHAIN"] = "0"
    # ninja fails if TMP/TEMP point at missing directories
    for var in ("TMP", "TEMP"):
        if env.get(var):
            Path(env[var]).mkdir(parents=True, exist_ok=True)
    return env
