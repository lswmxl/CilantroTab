#!/usr/bin/env bash
# Relay driver for building fingerprint-chromium 148 (arm64) across several
# GitHub Actions jobs: each leg compiles until its time budget runs out, then
# snapshots the build tree into a GitHub Release ("build-state") and triggers
# the next leg. The final leg packages the app and publishes "kernel-result".
#
# Runs on the Actions runner with CWD = repo root; expects ./ucm to contain
# ungoogled-chromium-macos @148.0.7778.215-1.1 with its core submodule
# replaced by adryfish/fingerprint-chromium @148.0.7778.215.
# Requires: GH_TOKEN (contents+actions write), gh, zstd, coreutils.
set -uo pipefail

REPO="${GITHUB_REPOSITORY:?}"
STATE_TAG="build-state-158-arm64"
RESULT_TAG="kernel158-result-arm64"
RESULT_FILE="fingerprint-chromium-158.0.8127.107-macos-arm64.zip"
MAX_LEG=150
ARCH="arm64"
START_TS="$(date +%s)"
DEADLINE_TS=$((START_TS + 150 * 60))   # short legs: snapshot before runner-loss zone; compile stops SNAP_RESERVE earlier
SNAP_RESERVE=2700                      # keep 45min for snapshot + upload
WORK="$GITHUB_WORKSPACE"
STATE_DL="$WORK/.state-dl"

# retrieve_and_unpack_resource.sh resolves its root with `greadlink -f`.
# coreutils has no ARM64 bottle anymore, so greadlink is usually missing;
# the script then falls back to _root_dir=. and creates RELATIVE toolchain
# symlinks (./build/src/...) that dangle from inside rust-toolchain/bin,
# which silently breaks cargo/rustc/bindgen (leg 1 failure, 2026-12-13).
# Shim greadlink with python3 realpath so paths come out absolute.
if ! command -v greadlink >/dev/null 2>&1; then
  mkdir -p "$WORK/.shim"
  cat > "$WORK/.shim/greadlink" <<'SHIMEOF'
#!/bin/sh
# minimal greadlink -f: print canonical path of last argument
for last; do :; done
python3 -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "$last"
SHIMEOF
  chmod +x "$WORK/.shim/greadlink"
  PATH="$WORK/.shim:$PATH"
  export PATH
fi
LEG=1
RESTORED=0

log() { echo "[relay $(date +%H:%M:%S)] $*" >&2; }
now() { date +%s; }

# ---------------------------------------------------------------- state I/O
state_valid() {
  # $1 = dir containing state.json + parts; verifies part hashes
  python3 - "$1" <<'PYEOF'
import json, hashlib, os, sys
d = sys.argv[1]
try:
    st = json.load(open(os.path.join(d, "state.json")))
    for p in st["parts"]:
        fp = os.path.join(d, p["name"])
        h = hashlib.sha256()
        with open(fp, "rb") as f:
            for chunk in iter(lambda: f.read(1 << 20), b""):
                h.update(chunk)
        if h.hexdigest() != p["sha256"]:
            sys.exit(1)
    print(st.get("leg", 1))
except SystemExit:
    raise
except Exception:
    sys.exit(1)
PYEOF
}

restore_state() {
  rm -rf "$STATE_DL"; mkdir -p "$STATE_DL"
  # transient gh failures must not be read as "no state" (leg 23 fell into
  # a fresh setup and died); retry, and only a real not-found means fresh
  local view_ok=0 view_err="" i
  for i in 1 2 3 4 5; do
    if view_err="$(gh release view "$STATE_TAG" --repo "$REPO" 2>&1 >/dev/null)"; then
      view_ok=1; break
    fi
    case "$view_err" in *"not found"*|*"Not Found"*) break;; esac
    log "gh release view failed (try $i): $view_err"
    sleep 20
  done
  if [ "$view_ok" != 1 ]; then
    case "$view_err" in
      *"not found"*|*"Not Found"*)
        log "no saved state; starting fresh"; return 1;;
      *)
        log "ERROR: cannot check saved state; aborting leg instead of fresh setup"
        exit 1;;
    esac
  fi
  log "downloading saved state..."
  # state.json is the commit point; fetch it first so a half-uploaded or
  # orphaned snapshot never triggers a multi-GB download. Once a committed
  # snapshot exists, ANY download/verify/extract failure must retry and then
  # abort the leg -- never fall into fresh setup (run 26: part download
  # timed out, caller read it as "no state", fresh setup died on DNS and
  # would have thrown away 24 legs of progress).
  local sj_ok=0 sj_err=""
  for i in 1 2 3 4 5; do
    rm -f "$STATE_DL/state.json"
    if sj_err="$(gh release download "$STATE_TAG" --repo "$REPO" --dir "$STATE_DL" --pattern "state.json" 2>&1 >/dev/null)"; then
      sj_ok=1; break
    fi
    case "$sj_err" in *"no assets"*|*"not found"*|*"Not Found"*) break;; esac
    log "state.json download failed (try $i): $sj_err"
    sleep 20
  done
  if [ "$sj_ok" != 1 ]; then
    case "$sj_err" in
      *"no assets"*|*"not found"*|*"Not Found"*)
        log "no committed snapshot; starting fresh"; return 1;;
      *)
        log "ERROR: cannot fetch committed state.json; aborting leg instead of fresh setup"
        exit 1;;
    esac
  fi
  local names
  names="$(python3 -c 'import json,sys; [print(p["name"]) for p in json.load(open(sys.argv[1]))["parts"]]' "$STATE_DL/state.json")" \
    || { log "ERROR: committed state.json unreadable; aborting leg instead of fresh setup"; exit 1; }
  local n attempt prev_leg=""
  for attempt in 1 2; do
    for n in $names; do
      local dl_ok=0
      for i in 1 2 3 4 5; do
        rm -f "$STATE_DL/$n"
        if gh release download "$STATE_TAG" --repo "$REPO" --dir "$STATE_DL" --pattern "$n"; then
          dl_ok=1; break
        fi
        log "download of $n failed (attempt $attempt, try $i/5); retrying in 30s"
        sleep 30
      done
      if [ "$dl_ok" != 1 ]; then
        log "ERROR: cannot download snapshot part $n; aborting leg instead of fresh setup"
        exit 1
      fi
    done
    if prev_leg="$(state_valid "$STATE_DL")"; then break; fi
    log "saved state failed verification (attempt $attempt); re-downloading"
    prev_leg=""
  done
  if [ -z "$prev_leg" ]; then
    log "ERROR: saved state failed verification twice; aborting leg instead of fresh setup"
    exit 1
  fi
  LEG=$((prev_leg + 1))
  log "restoring state from leg $prev_leg (this is leg $LEG)..."
  local joined="$STATE_DL/.joined"
  : > "$joined"
  for n in $names; do cat "$STATE_DL/$n" >> "$joined"; done
  if ! zstd -d -T0 -c "$joined" | tar -xf - -C ucm; then
    log "ERROR: snapshot extract failed; aborting leg instead of fresh setup"
    exit 1
  fi
  RESTORED=1
  return 0
}

upload_retry() {
  # $1 = file, $2 = release tag, $3 = extra flags (optional, e.g. --clobber)
  local f="$1" tag="$2" extra="${3:-}"
  local i name size
  name="$(basename "$f")"
  size="$(stat -f%z "$f" 2>/dev/null || stat -c%s "$f")"
  for i in 1 2 3 4 5; do
    if gh release upload "$tag" --repo "$REPO" $extra "$f"; then return 0; fi
    log "upload of $name failed (attempt $i/5); checking whether it landed"
    # The upload may have completed server-side despite a client timeout
    # (leg 32, run 34: asset created at full size, plain retries then hit
    # "asset under the same name already exists" and the snapshot died).
    # A same-name asset with matching size counts as success.
    if python3 - "$REPO" "$tag" "$name" "$size" <<'PYEOF'
import json, subprocess, sys
repo, tag, name, size = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
out = subprocess.run(["gh", "api", f"repos/{repo}/releases/tags/{tag}"],
                     capture_output=True, text=True)
if out.returncode != 0:
    sys.exit(1)
for a in json.loads(out.stdout).get("assets", []):
    if a["name"] == name and a["size"] == size and a.get("state") == "uploaded":
        sys.exit(0)
sys.exit(1)
PYEOF
    then
      log "asset $name already uploaded at matching size; treating as success"
      return 0
    fi
    # Clear any partial same-name asset so the retry cannot collide with it.
    extra="--clobber"
    sleep 30
  done
  return 1
}

cleanup_old_parts() {
  # best effort: delete release assets that are not in the committed snapshot
  python3 - "$1" "$REPO" "$STATE_TAG" <<'PYEOF' || true
import json, subprocess, sys
keep = {"state.json"} | {p["name"] for p in json.load(open(sys.argv[1]))["parts"]}
repo, tag = sys.argv[2], sys.argv[3]
out = subprocess.run(["gh", "api", f"repos/{repo}/releases/tags/{tag}"],
                     capture_output=True, text=True)
if out.returncode != 0:
    sys.exit(0)
for a in json.loads(out.stdout).get("assets", []):
    if a["name"] not in keep:
        subprocess.run(["gh", "api", "-X", "DELETE",
                        f"repos/{repo}/releases/assets/{a['id']}"],
                       capture_output=True)
        print("deleted stale asset", a["name"])
PYEOF
}

save_state() {
  local progress="$1"
  log "snapshotting build tree (leg $LEG, progress $progress)..."
  df -h / | tail -1
  local parts_dir="$WORK/.parts"
  rm -rf "$parts_dir"; mkdir -p "$parts_dir"
  # part names are unique per leg run: the release is never deleted/recreated,
  # so an upload can never collide with a previous snapshot's asset names
  # (the leg-2 failure: delete+recreate raced GitHub's async asset cleanup
  # and part aac got HTTP 422 "name already exists")
  local prefix="s${START_TS}"
  tar --no-xattrs --exclude 'build/download_cache' --exclude 'build/src/out/crubit' -cf - -C ucm build \
    | zstd -T0 -3 -q \
    | split -b 1900m -a 3 - "$parts_dir/${prefix}.tar.zst." || return 1
  ls -la "$parts_dir"
  python3 - "$parts_dir" "$LEG" "$progress" "$prefix" <<'PYEOF'
import json, hashlib, os, sys
d, leg, progress, prefix = sys.argv[1], int(sys.argv[2]), sys.argv[3], sys.argv[4]
parts = []
for name in sorted(os.listdir(d)):
    if name.startswith(prefix + ".tar.zst."):
        fp = os.path.join(d, name)
        h = hashlib.sha256()
        with open(fp, "rb") as f:
            for chunk in iter(lambda: f.read(1 << 20), b""):
                h.update(chunk)
        parts.append({"name": name, "sha256": h.hexdigest(),
                      "size": os.path.getsize(fp)})
json.dump({"leg": leg, "progress": progress, "parts": parts},
          open(os.path.join(d, "state.json"), "w"))
print("state.json:", len(parts), "parts")
PYEOF
  gh release view "$STATE_TAG" --repo "$REPO" >/dev/null 2>&1 \
    || gh release create "$STATE_TAG" --repo "$REPO" \
         --title "build state (internal)" --notes "relay snapshot; delete after use" || return 1
  local f
  for f in "$parts_dir"/${prefix}.tar.zst.*; do
    upload_retry "$f" "$STATE_TAG" || return 1
  done
  # state.json goes last: it is the commit point for a valid snapshot
  upload_retry "$parts_dir/state.json" "$STATE_TAG" "--clobber" || return 1
  log "snapshot uploaded"
  cleanup_old_parts "$parts_dir/state.json" || true
}

trigger_shards() {
  # Dispatch must not fail silently: run #25 setup succeeded and snapshotted
  # but no shard run appeared (no set -e, gh error swallowed). Retry, then
  # fail the leg so the break is visible.
  local i
  for i in 1 2 3 4 5; do
    if gh workflow run kernel158-arm-shard.yml --repo "$REPO" --ref kernel158-arm \
        -f mode=production -f base_tag=build-state-158-arm64 -f out_tag=build-state-158-arm64; then
      log "shard dispatch accepted (attempt $i)"
      return 0
    fi
    log "shard dispatch attempt $i failed; retrying in 30s"
    sleep 30
  done
  log "ERROR: shard dispatch failed after 5 attempts"
  return 1
}

trigger_next_leg() {
  log "triggering shard production after leg $LEG..."
  trigger_shards
}

# Repair toolchain symlinks that may dangle (see greadlink note above) and
# make sure bindgen exists before ninja starts. Idempotent; runs every leg
# so a snapshot taken with broken links heals itself on restore.
fix_link() {
  # $1 = absolute target, $2 = link path; only touch missing/broken links
  if [ -e "$1" ] && [ ! -e "$2" ]; then
    mkdir -p "$(dirname "$2")"
    rm -f "$2"
    ln -s "$1" "$2"
    log "repaired symlink $2 -> $1"
  fi
}

ensure_toolchain() {
  local src="$WORK/ucm/build/src"
  local rust="$src/third_party/rust-toolchain"
  local llvm_bin="$src/third_party/llvm-build/Release+Asserts/bin"
  fix_link "$rust/rustc/bin/rustc" "$rust/bin/rustc"
  fix_link "$rust/cargo/bin/cargo" "$rust/bin/cargo"
  fix_link "$rust/rustfmt-preview/bin/rustfmt" "$rust/bin/rustfmt"
  fix_link "$rust/rust-std-aarch64-apple-darwin/lib/rustlib/aarch64-apple-darwin/lib" \
           "$rust/rustc/lib/rustlib/aarch64-apple-darwin/lib"
  fix_link "$rust/rustc/lib" "$rust/rustfmt-preview/lib"
  fix_link "$llvm_bin/llvm-install-name-tool" "$llvm_bin/install_name_tool"
  if [ ! -x "$rust/bin/cargo" ] || [ ! -x "$rust/bin/rustc" ]; then
    log "ERROR: rust toolchain incomplete (cargo/rustc missing under $rust/bin)"
    ls -la "$rust/bin" 2>/dev/null || true
    return 1
  fi
  if [ ! -x "$rust/bin/bindgen" ]; then
    log "bindgen missing; building it now"
    [ -f "$src/tools/rust/build_bindgen.py" ] && sed -i '' \
      's/chromium.9oo91esource.qjz9zk/chromium.googlesource.com/g' \
      "$src/tools/rust/build_bindgen.py"
    ( cd "$src" && ./tools/rust/build_bindgen.py --skip-test ) || return 1
  fi
  if [ ! -x "$rust/bin/bindgen" ]; then
    log "ERROR: bindgen still missing after build_bindgen.py"
    return 1
  fi
  if [ ! -x "$rust/crubit/bin/cc_bindings_from_rs" ]; then
    log "crubit cc_bindings_from_rs missing; building it now"
    "$WORK/ucm/build_crubit.sh" || return 1
  fi
  [ -x "$rust/crubit/bin/cc_bindings_from_rs" ] \
    || { log "ERROR: crubit cc_bindings_from_rs still missing"; return 1; }
  if command -v go >/dev/null 2>&1; then
    fix_link "$(command -v go)" "$src/third_party/dawn/tools/golang/mac-arm64/bin/go"
  fi
  log "toolchain OK: $("$rust/bin/rustc" --version 2>/dev/null || echo 'rustc ?'), bindgen+crubit present"
}

# ---------------------------------------------------------------- phases
run_setup() {
  # fail fast at the step that broke: without set -e a clone.py failure
  # used to cascade silently and only surface 10 min later as missing
  # gn/build/gen.py + bindgen (r6, 2026-12-21)
  log "setup phase (fresh): fetch source, patch, gn gen"
  cd "$WORK/ucm"
  mkdir -p build/download_cache
  python3 ./retrieve_and_unpack_resource.py -g "$ARCH" \
    || { log "ERROR: retrieve -g (clone.py) failed"; cd "$WORK"; return 1; }
  if [ ! -f build/src/tools/gn/build/gen.py ]; then
    log "WARN: tools/gn/build/gen.py missing after retrieve; ls tools/gn:"
    ls build/src/tools/gn 2>/dev/null || true
    # clone.py stages the gn repo in uc_staging/gn and copies it into
    # tools/gn at the end; salvage that copy if staging survived
    if [ -f build/src/uc_staging/gn/build/gen.py ]; then
      log "salvaging gn tree from uc_staging/gn"
      cp -R build/src/uc_staging/gn/build build/src/uc_staging/gn/src \
            build/src/tools/gn/ 2>/dev/null || true
      [ -f build/src/uc_staging/gn/out/last_commit_position.h ] \
        && cp build/src/uc_staging/gn/out/last_commit_position.h \
              build/src/tools/gn/bootstrap/ || true
    fi
  fi
  [ -f build/src/tools/gn/build/gen.py ] \
    || { log "ERROR: gn source incomplete after retrieve"; cd "$WORK"; return 1; }
  mkdir -p build/src/out/Default
  python3 ungoogled-chromium/utils/prune_binaries.py build/src ungoogled-chromium/pruning.list \
    || { log "ERROR: prune_binaries failed"; cd "$WORK"; return 1; }
  python3 ungoogled-chromium/utils/patches.py apply build/src ungoogled-chromium/patches patches \
    || { log "ERROR: patches.py apply failed"; cd "$WORK"; return 1; }
  python3 ungoogled-chromium/utils/domain_substitution.py apply \
    -r ungoogled-chromium/domain_regex.list \
    -f ungoogled-chromium/domain_substitution.list build/src \
    || { log "ERROR: domain substitution failed"; cd "$WORK"; return 1; }
  # domain substitution rewrites the googlesource host inside the
  # tool-download scripts; undo it there or build_bindgen.py tries to
  # clone from a nonexistent host (same fix as the linux158 setup)
  local f
  for f in build/src/tools/rust/build_bindgen.py \
           build/src/tools/rust/build_rust.py \
           build/src/tools/clang/scripts/build.py; do
    [ -f "$f" ] && sed -i '' 's/chromium.9oo91esource.qjz9zk/chromium.googlesource.com/g' "$f"
  done
  cat ungoogled-chromium/flags.gn flags.macos.gn > build/src/out/Default/args.gn
  echo 'target_cpu = "arm64"' >> build/src/out/Default/args.gn
  mkdir -p build/src/third_party/llvm-build/Release+Asserts
  mkdir -p build/src/third_party/rust-toolchain/bin
  python3 ./retrieve_and_unpack_resource.py -p "$ARCH" \
    || { log "ERROR: retrieve -p (toolchain) failed"; cd "$WORK"; return 1; }
  # Fix ESBuild (wrapper build.sh): module must match /opt/homebrew bin
  local esbuild_version esbuild_module
  esbuild_version="$(/opt/homebrew/bin/esbuild --version)" \
    || { log "ERROR: /opt/homebrew/bin/esbuild missing"; cd "$WORK"; return 1; }
  esbuild_module="$WORK/ucm/build/esbuild-node/node_modules/esbuild"
  if [ ! -f "$esbuild_module/package.json" ] || \
     [ "$(node -p 'require(process.argv[1]).version' "$esbuild_module/package.json" 2>/dev/null)" != "$esbuild_version" ]; then
    npm install --prefix "$WORK/ucm/build/esbuild-node" --no-save \
      --package-lock=false --no-bin-links --ignore-scripts --omit=optional \
      --no-audit --no-fund "esbuild@$esbuild_version" \
      || { log "ERROR: esbuild module install failed"; cd "$WORK"; return 1; }
  fi
  rm -rf build/src/third_party/devtools-frontend/src/node_modules/esbuild
  ln -s "$esbuild_module" build/src/third_party/devtools-frontend/src/node_modules/esbuild
  cd build/src
  ./tools/gn/bootstrap/bootstrap.py -o out/Default/gn --skip-generate-buildfiles \
    || { log "ERROR: gn bootstrap failed"; cd "$WORK"; return 1; }
  ./tools/rust/build_bindgen.py --skip-test \
    || { log "ERROR: build_bindgen.py failed"; cd "$WORK"; return 1; }
  # fail setup loudly instead of snapshotting a tree ninja cannot build
  if [ ! -x third_party/rust-toolchain/bin/bindgen ]; then
    log "ERROR: bindgen missing after build_bindgen.py; setup incomplete"
    cd "$WORK"
    return 1
  fi
  "$WORK/ucm/build_crubit.sh" \
    || { log "ERROR: build_crubit.sh failed"; cd "$WORK"; return 1; }
  ./out/Default/gn gen out/Default --fail-on-unused-args \
    || { log "ERROR: gn gen failed"; cd "$WORK"; return 1; }
  touch "$WORK/ucm/build/.setup-done"
  cd "$WORK"
  log "setup done"
}

COMPILE_RESULT="failed"
run_compile() {
  # sets COMPILE_RESULT to one of: done | partial | failed
  local src="$WORK/ucm/build/src"
  local nlog="$WORK/ucm/build/ninja-log.txt"
  local budget_end=$((DEADLINE_TS - SNAP_RESERVE))
  log "compile phase: ninja until $(date -r "$budget_end" +%H:%M:%S 2>/dev/null || echo "$budget_end")"
  cd "$src"
  ninja -j3 -C out/Default chrome chromedriver >>"$nlog" 2>&1 &
  local npid=$!
  local partial=0
  local tick=0
  while kill -0 "$npid" 2>/dev/null; do
    tick=$((tick + 1))
    if [ $((tick % 15)) = 0 ]; then
      log "progress: $(grep -o '\[[0-9][0-9]*/[0-9][0-9]*\]' "$nlog" 2>/dev/null | tail -1)"
    fi
    if [ "$(now)" -ge "$budget_end" ]; then
      log "time budget reached; stopping ninja gracefully"
      kill -INT "$npid" 2>/dev/null || true
      partial=1
      # grace period, then escalate
      local i=0
      while kill -0 "$npid" 2>/dev/null && [ $i -lt 15 ]; do sleep 20; i=$((i + 1)); done
      kill -TERM "$npid" 2>/dev/null || true
      sleep 5
      kill -KILL "$npid" 2>/dev/null || true
      break
    fi
    sleep 20
  done
  wait "$npid" 2>/dev/null
  local rc=$?
  cd "$WORK"
  if [ "$partial" = 1 ]; then COMPILE_RESULT="partial"; return 0; fi
  if [ "$rc" = 0 ]; then COMPILE_RESULT="done"; return 0; fi
  COMPILE_RESULT="failed"
  return 0
}

run_package() {
  log "package phase"
  local src="$WORK/ucm/build/src"
  cd "$src"
  file out/Default/Chromium.app/Contents/MacOS/Chromium
  file out/Default/Chromium.app/Contents/MacOS/Chromium | grep -q arm64 \
    || { log "ERROR: built binary is not arm64"; exit 1; }
  # headless acceptance measure (non-fatal: never lose a finished build
  # to a measure-harness quirk; measure.json ships with the result)
  ( cd "$WORK" && python3 arm/measure.py \
      "$src/out/Default/Chromium.app/Contents/MacOS/Chromium" ) \
    || log "WARN: headless measure checks did not all pass; see measure.json"
  xattr -cs out/Default/Chromium.app 2>/dev/null || true
  codesign --force --deep --sign - out/Default/Chromium.app \
    || log "WARN: ad-hoc signing failed; shipping unsigned"
  # Keep symlinks: ditto -c -k preserves Framework links (materializing
  # them produced the 467MB/2339-entry package; client handles links)
  ditto -c -k --keepParent out/Default/Chromium.app "$WORK/$RESULT_FILE"
  local entries
  entries="$(python3 -c 'import zipfile,sys; print(len(zipfile.ZipFile(sys.argv[1]).namelist()))' "$WORK/$RESULT_FILE")"
  log "package zip entries: $entries"
  if [ "$entries" -gt 1500 ]; then
    log "ERROR: zip has $entries entries; symlinks likely materialized, refusing to publish"
    exit 1
  fi
  cd "$WORK"
  ls -la "$RESULT_FILE"
  python3 - "$RESULT_FILE" <<'PYEOF'
import hashlib, json, os, sys
fp = sys.argv[1]
h = hashlib.sha256()
with open(fp, "rb") as f:
    for chunk in iter(lambda: f.read(1 << 20), b""):
        h.update(chunk)
json.dump({"file": os.path.basename(fp), "sha256": h.hexdigest(),
           "size": os.path.getsize(fp)}, open("result.json", "w"))
print("result.json written")
PYEOF
  gh release delete "$RESULT_TAG" --repo "$REPO" --yes >/dev/null 2>&1 || true
  gh release create "$RESULT_TAG" --repo "$REPO" \
    --title "fingerprint-chromium 158 tri-rule arm64 (personal build)" \
    --notes "Self-built Apple Silicon macOS kernel. Personal use; delete after download."
  upload_retry "$RESULT_FILE" "$RESULT_TAG" "--clobber"
  upload_retry result.json "$RESULT_TAG" "--clobber"
  [ -f measure.json ] && upload_retry measure.json "$RESULT_TAG" "--clobber" || true
  gh release delete "$STATE_TAG" --repo "$REPO" --yes >/dev/null 2>&1 || true
  log "result published and state cleaned up"
}

progress_line() {
  grep -o '\[[0-9][0-9]*/[0-9][0-9]*\]' "$WORK/ucm/build/ninja-log.txt" 2>/dev/null | tail -1 || echo "unknown"
}

# ---------------------------------------------------------------- main
log "leg starting; repo=$REPO"
df -h / | tail -1

if [ "${FRESH_START:-0}" = "1" ]; then
  log "FRESH_START=1: ignoring saved state"
  gh release delete "$STATE_TAG" --repo "$REPO" --yes >/dev/null 2>&1 || true
else
  restore_state || true
fi

if [ "$LEG" -gt "$MAX_LEG" ]; then
  log "ERROR: exceeded max legs ($MAX_LEG); stopping the relay"
  exit 1
fi
log "this is leg $LEG (restored=$RESTORED)"

if [ "$RESTORED" = 0 ] || [ ! -f "$WORK/ucm/build/.setup-done" ]; then
  if ! run_setup; then
    log "setup FAILED"
    tail -50 "$WORK/ucm/build/ninja-log.txt" 2>/dev/null || true
    exit 1
  fi
fi

if ! ensure_toolchain; then
  log "toolchain check FAILED; not starting ninja"
  exit 1
fi

if [ "${SETUP_ONLY:-0}" = "1" ]; then
  if [ "$RESTORED" = "1" ] && [ -f "$WORK/ucm/build/.setup-done" ]; then
    # Snapshot already holds the setup tree (retrigger after a lost shard
    # dispatch): do not re-upload ~6GB, just dispatch the shards.
    log "restored setup snapshot; skipping re-snapshot"
  else
    save_state "setup-done" || { log "snapshot FAILED"; exit 1; }
  fi
  log "triggering 4-way shard production"
  trigger_shards || exit 1
  log "setup leg done; shards triggered"
  exit 0
fi

run_compile
RESULT="$COMPILE_RESULT"
PROG="$(progress_line)"
log "compile result: $RESULT (progress $PROG)"

case "$RESULT" in
  done)
    run_package
    log "BUILD COMPLETE on leg $LEG"
    ;;
  partial)
    save_state "$PROG" || { log "snapshot FAILED"; exit 1; }
    trigger_next_leg || exit 1
    log "leg $LEG done; next leg triggered"
    ;;
  failed)
    log "compile FAILED on leg $LEG; last log lines:"
    tail -80 "$WORK/ucm/build/ninja-log.txt" 2>/dev/null || true
    save_state "$PROG" || true
    log "state saved for inspection; NOT chaining (needs a fix first)"
    exit 1
    ;;
esac
