#!/usr/bin/env python3
"""Supervised ninja runner for the Windows kernel relay.

Usage:
  run_ninja.py --src DIR --log FILE --deadline-ts EPOCH [-j N] TARGET...
  run_ninja.py --src DIR --remaining TARGET...   (dry-run edge count)

Exit codes: ninja's own code on completion, 124 when the deadline stopped
ninja gracefully (partial progress, snapshot-worthy), 1 on runner errors.
The deadline stop sends CTRL_BREAK to ninja's process group (the same
signal build.py's --ci timeout uses), waits for in-flight compiles to
finish and flush .ninja_log/.ninja_deps, then force-kills the tree.
"""
import argparse
import os
import re
import subprocess
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from vcenv import build_env  # noqa: E402

CREATE_NEW_PROCESS_GROUP = 0x00000200


def ninja_exe(src):
    exe = Path(src, "third_party", "ninja", "ninja.exe")
    if not exe.exists():
        raise RuntimeError("ninja.exe missing at %s" % exe)
    return str(exe)


def remaining(src, targets, list_edges=False):
    """Print remaining edge count from a ninja dry run (0 when clean).

    With list_edges, print the dry-run edge lines first (tail diagnosis:
    which few edges are left), then the count as the last line.
    """
    cmd = [ninja_exe(src), "-n", "-C", "out/Default"] + targets
    proc = subprocess.run(cmd, cwd=src, env=build_env(),
                          capture_output=True, text=True)
    out = proc.stdout + proc.stderr
    if list_edges:
        print(out[-8000:])
    counts = re.findall(r"\[(\d+)/(\d+)\]", out)
    if counts:
        print(counts[-1][1])
    elif "no work to do" in out:
        print(0)
    else:
        print("ninja dry-run failed rc=%d:\n%s" % (proc.returncode, out[-2000:]),
              file=sys.stderr)
        return 1
    return 0


def run(src, targets, jobs, log_path, deadline_ts):
    # -k 0: one failing TU must not halt the whole slice; independent
    # edges keep compiling and the failure stays dirty for a later fix.
    cmd = [ninja_exe(src), "-k", "0", "-j", str(jobs),
           "-C", "out/Default"] + targets
    print("running: %s (deadline in %.0f min)" %
          (" ".join(cmd), max(0, deadline_ts - time.time()) / 60), flush=True)
    with open(log_path, "ab") as log:
        proc = subprocess.Popen(
            cmd, cwd=src, env=build_env(), stdout=log,
            stderr=subprocess.STDOUT,
            creationflags=CREATE_NEW_PROCESS_GROUP)
        last_report = 0
        while True:
            rc = proc.poll()
            if rc is not None:
                print("ninja exited rc=%d" % rc, flush=True)
                return rc
            now = time.time()
            if now - last_report >= 300:
                last_report = now
                print("ninja still running, %.0f min to deadline" %
                      (max(0, deadline_ts - now) / 60), flush=True)
            if now >= deadline_ts:
                print("deadline reached; interrupting ninja", flush=True)
                import ctypes
                for _ in range(3):
                    # CTRL_BREAK_EVENT to ninja's process group
                    ctypes.windll.kernel32.GenerateConsoleCtrlEvent(1, proc.pid)
                    time.sleep(1)
                    if proc.poll() is not None:
                        break
                try:
                    proc.wait(timeout=180)
                    print("ninja stopped gracefully rc=%s" % proc.returncode,
                          flush=True)
                except subprocess.TimeoutExpired:
                    print("ninja did not stop; killing process tree",
                          flush=True)
                    subprocess.run(["taskkill", "/PID", str(proc.pid),
                                    "/T", "/F"], capture_output=True)
                    proc.wait()
                return 124
            time.sleep(10)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--src", required=True)
    parser.add_argument("--log")
    parser.add_argument("--deadline-ts", type=float)
    parser.add_argument("-j", type=int, default=4)
    parser.add_argument("--remaining", action="store_true")
    parser.add_argument("--list", action="store_true",
                        help="with --remaining, also print the edge list")
    parser.add_argument("targets", nargs="+")
    args = parser.parse_args()
    if args.remaining:
        return remaining(args.src, args.targets, list_edges=args.list)
    if not args.log or not args.deadline_ts:
        parser.error("--log and --deadline-ts are required unless --remaining")
    return run(args.src, args.targets, args.j, args.log, args.deadline_ts)


if __name__ == "__main__":
    sys.exit(main())
