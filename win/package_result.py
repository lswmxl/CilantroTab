#!/usr/bin/env python3
"""Package the finished Windows kernel as a portable zip + result.json.

File list follows the wrapper's package.py logic: FILES.cfg from the
source tree (official build, 64bit), excluding the mini-installer/setup
artifacts, plus chromedriver.exe. Unsigned, per relay policy.
"""
import hashlib
import json
import sys
import zipfile
from pathlib import Path

RESULT_FILE = "fingerprint-chromium-150.0.7871.186-windows-x64.zip"
ROOT_NAME = "fingerprint-chromium-150.0.7871.186-windows-x64"


def main():
    work = Path.cwd()
    src = work / "ucw" / "build" / "src"
    out = src / "out" / "Default"
    sys.path.insert(0, str(work / "kernel150" / "core" / "utils"))
    import filescfg
    sys.path.pop(0)

    excluded = {Path("mini_installer.exe"),
                Path("mini_installer_exe_version.rc"),
                Path("setup.exe"),
                Path("chrome.packed.7z")}
    files = list(filescfg.filescfg_generator(
        src / "chrome" / "tools" / "build" / "win" / "FILES.cfg",
        out, "64bit", excluded))
    names = {str(f).replace("\\", "/") for f in files}
    for extra in ("chromedriver.exe",):
        if extra not in names and (out / extra).exists():
            files.append(Path(extra))
            names.add(extra)
    for required in ("chrome.exe", "chrome.dll"):
        if required not in names:
            raise RuntimeError("%s missing from package file list (%s)"
                               % (required, sorted(names)[:20]))
    print("packaging %d files" % len(files))
    for f in files:
        print("  %s" % f)

    zip_path = work / RESULT_FILE
    with zipfile.ZipFile(zip_path, "w", zipfile.ZIP_DEFLATED,
                         compresslevel=6) as zf:
        for rel in files:
            zf.write(out / rel, "%s/%s" % (ROOT_NAME, str(rel).replace("\\", "/")))

    h = hashlib.sha256()
    with open(zip_path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    result = {"file": RESULT_FILE, "sha256": h.hexdigest(),
              "size": zip_path.stat().st_size}
    (work / "result.json").write_text(json.dumps(result))
    print(json.dumps(result))


if __name__ == "__main__":
    main()
