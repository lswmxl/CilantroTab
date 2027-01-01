#!/usr/bin/env python3
"""Fresh-tree setup for the Windows patched-158 kernel relay.

Mirrors the setup half of ungoogled-chromium-windows build.py at tag
158.0.8127.107-1.1 (clone via core clone.py + MINIBRANCH, windows
downloads, prune, unpack, core+windows patches, domain substitution,
rust-toolchain copy incl. rustc-dev, args.gn incl. v8_metagen libclang
paths, gn bootstrap+gen, bindgen, Crubit cc_bindings_from_rs) and stops
before ninja so the relay can snapshot the tree and shard the compile.
The wrapper's ungoogled-chromium directory must already be replaced
with kernel158/core (the workflow does that). The 158 wrapper added
MINIBRANCH generation, rustc-dev, v8_metagen args and the Crubit build
versus the 150 wrapper; all four are mirrored here.

Every subprocess step carries an explicit timeout so a hang fails the leg
instead of burning the whole job.
"""
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from vcenv import build_env  # noqa: E402

ROOT = Path.cwd() / "ucw"          # wrapper checkout (core swapped in)
SRC = ROOT / "build" / "src"
CACHE = ROOT / "build" / "download_cache"
PATCH_BIN = Path("third_party/git/usr/bin/patch.exe")


def log(msg):
    print("[setup %s] %s" % (time.strftime("%H:%M:%S"), msg), flush=True)


def run_step(name, cmd, timeout, cwd=None, env=None):
    log("%s: %s (timeout %ds)" % (name, " ".join(map(str, cmd)), timeout))
    start = time.time()
    subprocess.run([str(c) for c in cmd], check=True, cwd=cwd, env=env,
                   timeout=timeout)
    log("%s done in %.1f min" % (name, (time.time() - start) / 60))


def main():
    sys.path.insert(0, str(ROOT / "ungoogled-chromium" / "utils"))
    import downloads
    import domain_substitution
    import patches
    import prune_binaries
    from _common import ENCODING, USE_REGISTRY, ExtractorEnum, get_logger
    sys.path.pop(0)

    version = (ROOT / "ungoogled-chromium" / "chromium_version.txt") \
        .read_text().strip()
    log("core chromium_version=%s" % version)
    if version != "158.0.8127.107":
        raise RuntimeError("unexpected core version %s" % version)

    SRC.mkdir(parents=True, exist_ok=True)
    CACHE.mkdir(parents=True, exist_ok=True)
    for var in ("TMP", "TEMP"):
        if os.environ.get(var):
            Path(os.environ[var]).mkdir(parents=True, exist_ok=True)

    # 1. Clone chromium sources (small checkout config, win64 PGO profile).
    #    Retried once: a transient network failure here must not waste the
    #    leg, but a second failure is real.
    clone_cmd = [sys.executable,
                 ROOT / "ungoogled-chromium" / "utils" / "clone.py",
                 "-o", r"build\src", "-p", "win64"]
    try:
        run_step("clone", clone_cmd, timeout=5400, cwd=ROOT)
    except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as e:
        log("clone failed (%s); retrying once" % e)
        run_step("clone-retry", clone_cmd, timeout=5400, cwd=ROOT)
    if not (SRC / "BUILD.gn").exists():
        raise RuntimeError("clone did not produce build/src/BUILD.gn")
    # 1b. MINIBRANCH (the 'minibranch' DEPS hook, which clone.py does
    #     not run; 158 wrapper build.py generates it explicitly).
    run_step("minibranch",
             [sys.executable, SRC / "build" / "util" / "lastchange.py",
              "--minibranch-out", SRC / "build" / "util" / "MINIBRANCH"],
             timeout=600, cwd=ROOT)

    # 2. Windows downloads (LLVM, ninja, git, node, rust, ...) via 7-Zip.
    extractors = {ExtractorEnum.SEVENZIP: USE_REGISTRY,
                  ExtractorEnum.WINRAR: USE_REGISTRY}
    log("downloading windows dependencies")
    info_win = downloads.DownloadInfo([ROOT / "downloads.ini"])
    downloads.retrieve_downloads(info_win, CACHE, None, True, False)
    downloads.check_downloads(info_win, CACHE, None)

    # 3. Prune binaries (wrapper list, matching build.py non-tarball mode).
    log("pruning binaries")
    unremovable = prune_binaries.prune_files(
        SRC, (ROOT / "pruning.list").read_text(encoding=ENCODING).splitlines())
    if unremovable:
        raise RuntimeError("files could not be pruned: %s" % unremovable)

    # 4. Unpack downloads over the pruned tree.
    for rel in ("third_party/microsoft_dxheaders/src",
                "third_party/devtools-frontend/src/third_party/esbuild"):
        target = SRC / rel
        if target.exists():
            shutil.rmtree(target)
            target.mkdir(parents=True)
    log("unpacking downloads")
    downloads.unpack_downloads(info_win, CACHE, None, SRC, extractors)

    # 5. Patches: core (incl. fingerprint tri-rule) then windows-specific.
    log("applying core patches")
    patches.apply_patches(
        patches.generate_patches_from_series(
            ROOT / "ungoogled-chromium" / "patches", resolve=True),
        SRC, patch_bin_path=SRC / PATCH_BIN)
    log("applying windows patches")
    patches.apply_patches(
        patches.generate_patches_from_series(ROOT / "patches", resolve=True),
        SRC, patch_bin_path=SRC / PATCH_BIN)

    # 6. Domain substitution (wrapper list, non-tarball mode).
    log("domain substitution")
    domain_substitution.apply_substitution(
        ROOT / "ungoogled-chromium" / "domain_regex.list",
        ROOT / "domain_substitution.list", SRC, None)

    # 7. Assemble third_party/rust-toolchain from the downloaded nightly
    #    (host x64 bin/ + every target's lib/, as build.py does).
    log("assembling rust-toolchain")
    rust_dst = SRC / "third_party" / "rust-toolchain"
    for name in ("rust-toolchain-x64", "rust-toolchain-x86",
                 "rust-toolchain-arm"):
        rust_src = SRC / "third_party" / name
        for sub in ("bin", "lib"):
            if sub == "bin" and name != "rust-toolchain-x64":
                continue  # host is x64
            target_dir = rust_dst / sub
            target_dir.mkdir(parents=True, exist_ok=True)
            for cp_src in rust_src.glob("*/%s/*" % sub):
                cp_dst = target_dir / cp_src.name
                if cp_src.is_dir():
                    shutil.copytree(cp_src, cp_dst, dirs_exist_ok=True)
                else:
                    shutil.copy2(cp_src, cp_dst)
    # rustc-dev (rustc_private crates for the x64 host, needed by Crubit)
    dev_src = SRC / "third_party" / "rust-toolchain-x64-dev"
    for cp_src in dev_src.glob("*/lib/*"):
        cp_dst = rust_dst / "lib" / cp_src.name
        if cp_src.is_dir():
            shutil.copytree(cp_src, cp_dst, dirs_exist_ok=True)
        else:
            shutil.copy2(cp_src, cp_dst)
    with open(rust_dst / "INSTALLED_VERSION", "w") as f:
        subprocess.run([str(SRC / "third_party" / "rust-toolchain-x64" /
                            "rustc" / "bin" / "rustc.exe"), "--version"],
                       stdout=f, check=True)

    # 8. args.gn = core flags + windows flags (windows wins on duplicates,
    #    e.g. chrome_pgo_phase 0 -> 2).
    out_dir = SRC / "out" / "Default"
    out_dir.mkdir(parents=True, exist_ok=True)
    gn_flags = (ROOT / "ungoogled-chromium" / "flags.gn") \
        .read_text(encoding=ENCODING)
    gn_flags += "\n" + (ROOT / "flags.windows.gn").read_text(encoding=ENCODING)
    # Point V8 metagen at the local libclang and Python cindex bindings
    # (158 wrapper build.py does this; requires pip clang==21.1.7,
    # installed by win/prereqs.ps1). NOTE: absolute runner paths land in
    # args.gn inside the snapshot; later legs run on the same runner
    # image layout (D:\\a\\<repo>\\<repo>), and gn regen on a path
    # change would rewrite them -- same assumption as the rest of the
    # snapshot tree.
    import importlib.util
    clang_spec = importlib.util.find_spec("clang")
    if clang_spec is None or not clang_spec.submodule_search_locations:
        raise RuntimeError("Python clang bindings not found; "
                           "pip install clang==21.1.7 (prereqs.ps1)")
    libclang_dll = (SRC / "third_party" / "llvm-build" / "Release+Asserts"
                    / "bin" / "libclang.dll")
    libclang_bindings_dir = Path(
        list(clang_spec.submodule_search_locations)[0]).parent
    gn_flags += ('\nv8_metagen_libclang_so="%s"\n'
                 % libclang_dll.resolve().as_posix())
    gn_flags += ('v8_metagen_libclang_bindings_dir="%s"\n'
                 % libclang_bindings_dir.resolve().as_posix())
    (out_dir / "args.gn").write_text(gn_flags, encoding=ENCODING)
    log("args.gn written")

    env = build_env()

    # 8b. VS18 vcvars advertises Windows SDK 10.0.28000.0 include/lib
    # dirs that do not exist on the runner; setup_toolchain.py (run by
    # gn gen via exec_script, invoking vcvars itself) hard-fails on
    # them. Patch it to drop nonexistent include/lib entries instead.
    stc = SRC / "build" / "toolchain" / "win" / "setup_toolchain.py"
    stc_text = stc.read_text(encoding=ENCODING)
    raise_block = """                    for part in setting.split(';'):
                        if not os.path.exists(part) and len(part) != 0:
                            raise Exception(
                                'Path "%s" from environment variable "%s" does not exist. '
                                'Make sure the necessary SDK is installed.'
                                % (part, envvar)
                            )"""
    filter_block = """                    setting = ';'.join(
                        part for part in setting.split(';')
                        if len(part) == 0 or os.path.exists(part))"""
    if raise_block in stc_text:
        stc.write_text(stc_text.replace(raise_block, filter_block),
                       encoding=ENCODING)
        log("setup_toolchain.py patched: drop nonexistent SDK paths")
    else:
        log("WARN: setup_toolchain.py raise block not found; unpatched")

    # 9. GN bootstrap + gen.
    run_step("gn-bootstrap",
             [sys.executable, r"tools\gn\bootstrap\bootstrap.py",
              "-o", r"out\Default\gn.exe", "--skip-generate-buildfiles"],
             timeout=1200, cwd=SRC, env=env)
    # Absolute exe path: CreateProcess resolves a relative executable
    # against the parent's cwd, not the child's (setup run #4 failure).
    run_step("gn-gen",
             [SRC / "out" / "Default" / "gn.exe", "gen", r"out\Default",
              "--fail-on-unused-args"],
             timeout=1200, cwd=SRC, env=env)

    # 10. bindgen.
    run_step("bindgen",
             [sys.executable, r"tools\rust\build_bindgen.py", "--skip-test"],
             timeout=1800, cwd=SRC, env=env)
    bindgen = SRC / "third_party" / "rust-toolchain" / "bin" / "bindgen.exe"
    if not bindgen.exists():
        raise RuntimeError("bindgen.exe missing after build_bindgen.py")

    # 11. Crubit's cc_bindings_from_rs (rust_crubit_root in
    #     flags.windows.gn; new in the 158 wrapper). Built once in setup;
    #     the exe + dlls live under third_party/rust-toolchain/crubit/bin
    #     inside the snapshot, out/crubit (cargo target) is excluded.
    crubit_root = SRC / "third_party" / "rust-toolchain" / "crubit"
    crubit_exe = crubit_root / "bin" / "cc_bindings_from_rs.exe"
    if not crubit_exe.exists():
        rust_bin = (SRC / "third_party" / "rust-toolchain" / "bin").resolve()
        crubit_target = (SRC / "out" / "crubit").resolve()
        crubit_env = dict(env)
        crubit_env["RUSTC"] = str(rust_bin / "rustc.exe")
        crubit_env["CARGO_HOME"] = str(crubit_target / "cargo_home")
        crubit_env["RUSTFLAGS"] = "-Ctarget-feature=+crt-static"
        run_step("crubit",
                 [rust_bin / "cargo.exe", "build", "--release", "--locked",
                  "-p", "cc_bindings_from_rs", "--bin", "cc_bindings_from_rs",
                  "--manifest-path",
                  (crubit_root / "lib" / "third_party" / "crubit"
                   / "Cargo.toml").resolve(),
                  "--target-dir", crubit_target],
                 timeout=3600, cwd=SRC, env=crubit_env)
        crubit_exe.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(crubit_target / "release" / "cc_bindings_from_rs.exe",
                     crubit_exe)
        for dll in rust_bin.glob("*.dll"):
            shutil.copy2(dll, crubit_exe.parent / dll.name)
        subprocess.run([str(crubit_exe), "--help"],
                       stdout=subprocess.DEVNULL, check=True, env=env)
    log("crubit cc_bindings_from_rs present")

    (ROOT / "build" / ".setup-done").write_text(version + "\n")
    get_logger().info("setup complete")
    log("setup complete")


if __name__ == "__main__":
    main()
