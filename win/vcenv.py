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
    proc = subprocess.run(
        ["cmd.exe", "/c", 'call "%s" >nul && set' % bat],
        check=True, capture_output=True, text=True)
    env = dict(os.environ)
    for line in proc.stdout.splitlines():
        if "=" in line:
            key, _, value = line.partition("=")
            env[key] = value
    env["DEPOT_TOOLS_WIN_TOOLCHAIN"] = "0"
    # ninja fails if TMP/TEMP point at missing directories
    for var in ("TMP", "TEMP"):
        if env.get(var):
            Path(env[var]).mkdir(parents=True, exist_ok=True)
    return env
