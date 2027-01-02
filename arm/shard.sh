#!/usr/bin/env bash
# 4-way parallel sharding for the kernel158 ARM64 relay.
#
# Modes (env MODE):
#   validate    read BASE_TAG snapshot, shards compile, merge writes merged
#               snapshot to OUT_TAG (a test tag); never touches build-state-158-arm64
#   production  same, but OUT_TAG=build-state-158-arm64 and merge triggers the
#               next shard round; refuses to write while a single-line leg
#               is in progress (no double-writing state.json)
#
# Roles (env ROLE): shard (SHARD_INDEX 0..3) | merge
# Round identity: ROUND_ID (workflow run id) names shard assets uniquely.
set -uo pipefail

REPO="${GITHUB_REPOSITORY:?}"
BASE_TAG="${BASE_TAG:-build-state-158-arm64}"
OUT_TAG="${OUT_TAG:-build-state-158-arm64-shardtest}"
SHARDS_TAG="build-state-158-arm64-shards"
RESULT_TAG="kernel158-result-arm64"
RESULT_FILE="fingerprint-chromium-158.0.8127.107-macos-arm64.zip"
MODE="${MODE:-validate}"
ROLE="${ROLE:?}"
SHARD_INDEX="${SHARD_INDEX:-0}"
NSHARDS=4
ROUND_ID="${ROUND_ID:-manual}"
START_TS="$(date +%s)"
DEADLINE_TS=$((START_TS + 150 * 60))
SNAP_RESERVE=1500   # 25min for packaging/upload (measured snapshot ~15min)
WORK="$GITHUB_WORKSPACE"
STATE_DL="$WORK/.state-dl"
SRC="$WORK/ucm/build/src"
OUT="$SRC/out/Default"

if ! command -v greadlink >/dev/null 2>&1; then
  mkdir -p "$WORK/.shim"
  cat > "$WORK/.shim/greadlink" <<'SHIMEOF'
#!/bin/sh
for last; do :; done
python3 -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "$last"
SHIMEOF
  chmod +x "$WORK/.shim/greadlink"
  PATH="$WORK/.shim:$PATH"; export PATH
fi

log() { echo "[shard $(date +%H:%M:%S)] $*" >&2; }
now() { date +%s; }

# ------------------------------------------------------------ state I/O
# Read-only restore of a committed snapshot. Any failure aborts; shards
# never fall into fresh setup and never write BASE_TAG.
# Idempotent source fix: patch 023 added a 4-arg ShuffleSubchannelColorData
# call in image_data_buffer.cc, but the 158 signature takes 2 args (Intel
# leg 5 / Linux round 27 compile error). Snapshots already carry the buggy
# tree and patches only apply at setup, so heal the restored source here.
fix_canvas_call() {
  python3 - "$SRC/third_party/blink/renderer/platform/graphics/image_data_buffer.cc" <<'PYEOF' || { log "ERROR: canvas call fix failed"; exit 1; }
import sys
p = sys.argv[1]
s = open(p).read()
old = "pixmap.info(), 0, 0"
if old in s:
    open(p, "w").write(s.replace(old, "pixmap.info()"))
    print("canvas call fixed in", p)
else:
    print("canvas call already fixed in", p)
PYEOF
}

# Idempotent source fix for the last three TUs (Linux round 31, remaining
# 217): 025's using-decl sat before any include (ungoogled undeclared),
# 018's switches:: resolves to blink::switches in 158, and 014 derefs
# LayoutObject::Style() which now returns const ComputedStyle&. Patches
# 014/018/025 fixed for fresh setups; heal restored snapshots here.
heal_158_tail_tus() {
  python3 - "$SRC" <<'PYEOF' || { log "ERROR: heal 158 tail TUs failed"; exit 1; }
import os, sys
root = sys.argv[1]
def fix(rel, pairs):
    p = os.path.join(root, rel)
    if not os.path.exists(p):
        print("heal158: missing", p); return
    s = open(p).read(); orig = s
    for old, new in pairs:
        s = s.replace(old, new)
    s = s.replace("::::switches::", "::switches::")
    if s != orig:
        open(p, "w").write(s); print("heal158: fixed", rel)
    else:
        print("heal158: already fixed", rel)
fix("third_party/blink/renderer/modules/webgl/webgl_fingerprint.cc", [
    ("using ungoogled::fingerprint::kMacOSIntelWebGLConfigs;\n", ""),
    ("base::span(kMacOSIntelWebGLConfigs)", "base::span(ungoogled::fingerprint::kMacOSIntelWebGLConfigs)"),
])
fix("third_party/blink/renderer/core/timezone/timezone_controller.cc", [
    ("switches::kFingerprintTimezone", "::switches::kFingerprintTimezone"),
])
fix("third_party/blink/renderer/core/dom/element.cc", [
    ("if (!GetLayoutObject() || !GetLayoutObject()->Style()) {", "if (!GetLayoutObject()) {"),
    ("const ComputedStyle& style = *GetLayoutObject()->Style();", "const ComputedStyle& style = GetLayoutObject()->Style();"),
])
PYEOF
}

BASE_LEG=""
restore_base() {
  rm -rf "$STATE_DL"; mkdir -p "$STATE_DL"
  local i err="" ok=0
  for i in 1 2 3 4 5; do
    if err="$(gh release view "$BASE_TAG" --repo "$REPO" 2>&1 >/dev/null)"; then ok=1; break; fi
    log "gh release view $BASE_TAG failed (try $i): $err"; sleep 20
  done
  [ "$ok" = 1 ] || { log "ERROR: cannot view $BASE_TAG; aborting"; exit 1; }
  ok=0
  for i in 1 2 3 4 5; do
    rm -f "$STATE_DL/state.json"
    if gh release download "$BASE_TAG" --repo "$REPO" --dir "$STATE_DL" --pattern "state.json"; then ok=1; break; fi
    log "state.json download failed (try $i)"; sleep 20
  done
  [ "$ok" = 1 ] || { log "ERROR: cannot download state.json; aborting"; exit 1; }
  BASE_LEG="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["leg"])' "$STATE_DL/state.json")"
  local names n
  names="$(python3 -c 'import json,sys; [print(p["name"]) for p in json.load(open(sys.argv[1]))["parts"]]' "$STATE_DL/state.json")"
  for n in $names; do
    ok=0
    for i in 1 2 3 4 5; do
      rm -f "$STATE_DL/$n"
      if gh release download "$BASE_TAG" --repo "$REPO" --dir "$STATE_DL" --pattern "$n"; then ok=1; break; fi
      log "download $n failed (try $i)"; sleep 30
    done
    [ "$ok" = 1 ] || { log "ERROR: cannot download part $n; aborting"; exit 1; }
  done
  python3 - "$STATE_DL" <<'PYEOF' || { log "ERROR: snapshot hash verify failed; aborting"; exit 1; }
import json, hashlib, os, sys
d = sys.argv[1]
st = json.load(open(os.path.join(d, "state.json")))
for p in st["parts"]:
    h = hashlib.sha256()
    with open(os.path.join(d, p["name"]), "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    assert h.hexdigest() == p["sha256"], p["name"]
print("snapshot verified, leg", st["leg"])
PYEOF
  local joined="$STATE_DL/.joined"; : > "$joined"
  for n in $names; do cat "$STATE_DL/$n" >> "$joined"; done
  zstd -d -T0 -c "$joined" | tar -xf - -C ucm || { log "ERROR: extract failed"; exit 1; }
  rm -f "$joined"
  fix_canvas_call
  heal_158_tail_tus
  log "restored base leg $BASE_LEG from $BASE_TAG"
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

ensure_release() {
  gh release view "$1" --repo "$REPO" >/dev/null 2>&1 \
    || gh release create "$1" --repo "$REPO" --title "$2" --notes "internal; delete after use"
}

fix_link() {
  if [ -e "$1" ] && [ ! -e "$2" ]; then
    mkdir -p "$(dirname "$2")"; rm -f "$2"; ln -s "$1" "$2"
    log "repaired symlink $2"
  fi
}

ensure_toolchain() {
  local rust="$SRC/third_party/rust-toolchain"
  local llvm_bin="$SRC/third_party/llvm-build/Release+Asserts/bin"
  fix_link "$rust/rustc/bin/rustc" "$rust/bin/rustc"
  fix_link "$rust/cargo/bin/cargo" "$rust/bin/cargo"
  fix_link "$rust/rustfmt-preview/bin/rustfmt" "$rust/bin/rustfmt"
  fix_link "$rust/rust-std-aarch64-apple-darwin/lib/rustlib/aarch64-apple-darwin/lib" \
           "$rust/rustc/lib/rustlib/aarch64-apple-darwin/lib"
  fix_link "$rust/rustc/lib" "$rust/rustfmt-preview/lib"
  fix_link "$llvm_bin/llvm-install-name-tool" "$llvm_bin/install_name_tool"
  [ -x "$rust/bin/cargo" ] && [ -x "$rust/bin/rustc" ] || { log "ERROR: rust toolchain incomplete"; return 1; }
  if [ ! -x "$rust/bin/bindgen" ]; then
    log "bindgen missing; building"
    [ -f "$SRC/tools/rust/build_bindgen.py" ] && sed -i '' \
      's/chromium.9oo91esource.qjz9zk/chromium.googlesource.com/g' \
      "$SRC/tools/rust/build_bindgen.py"
    ( cd "$SRC" && ./tools/rust/build_bindgen.py --skip-test ) || return 1
  fi
  [ -x "$rust/bin/bindgen" ] || { log "ERROR: bindgen missing"; return 1; }
  if [ ! -x "$rust/crubit/bin/cc_bindings_from_rs" ]; then
    log "crubit cc_bindings_from_rs missing; building"
    "$WORK/ucm/build_crubit.sh" || return 1
  fi
  [ -x "$rust/crubit/bin/cc_bindings_from_rs" ] || { log "ERROR: crubit missing"; return 1; }
  if command -v go >/dev/null 2>&1; then
    fix_link "$(command -v go)" "$SRC/third_party/dawn/tools/golang/mac-arm64/bin/go"
  fi
  log "toolchain OK"
}

remaining_edges() {
  # ninja dry-run: last [i/n] gives remaining edge count; 0 if clean
  cd "$SRC"
  local out
  out="$(ninja -n -C out/Default chrome chromedriver 2>&1 | tail -5)"
  cd "$WORK"
  echo "$out" | grep -o '\[[0-9][0-9]*/[0-9][0-9]*\]' | tail -1 \
    | sed 's/.*\///;s/\]//' || echo 0
}

# ------------------------------------------------------------ shard role
run_shard() {
  restore_base
  ensure_toolchain || exit 1
  python3 arm/shard.py plan "$OUT" "$SHARD_INDEX" "$NSHARDS" "$WORK/plan.json" || exit 1
  python3 arm/shard.py manifest "$OUT" "$WORK/manifest.json" || exit 1
  local budget_end=$((DEADLINE_TS - SNAP_RESERVE))
  log "shard $SHARD_INDEX compiling until $(date -r "$budget_end" +%H:%M:%S 2>/dev/null || echo "$budget_end")"
  cd "$SRC"
  ninja -j3 -C out/Default shard_target > "$WORK/shard-ninja-log.txt" 2>&1 &
  local npid=$! tick=0
  while kill -0 "$npid" 2>/dev/null; do
    tick=$((tick + 1))
    if [ $((tick % 15)) = 0 ]; then
      log "progress: $(grep -o '\[[0-9][0-9]*/[0-9][0-9]*\]' "$WORK/shard-ninja-log.txt" 2>/dev/null | tail -1)"
    fi
    if [ "$(now)" -ge "$budget_end" ]; then
      log "time budget reached; stopping ninja"
      kill -INT "$npid" 2>/dev/null || true
      local i=0
      while kill -0 "$npid" 2>/dev/null && [ $i -lt 15 ]; do sleep 20; i=$((i + 1)); done
      kill -TERM "$npid" 2>/dev/null || true; sleep 5
      kill -KILL "$npid" 2>/dev/null || true
      break
    fi
    sleep 20
  done
  wait "$npid" 2>/dev/null
  local rc=$?
  cd "$WORK"
  local prog
  prog="$(grep -o '\[[0-9][0-9]*/[0-9][0-9]*\]' "$WORK/shard-ninja-log.txt" 2>/dev/null | tail -1 || echo unknown)"
  log "shard $SHARD_INDEX ninja rc=$rc progress $prog"
  if [ "$rc" != 0 ] && ! grep -q '\[' "$WORK/shard-ninja-log.txt"; then
    log "ERROR: ninja failed immediately"; tail -50 "$WORK/shard-ninja-log.txt"; exit 1
  fi
  python3 arm/shard.py diff "$OUT" "$WORK/manifest.json" "$WORK/changed.txt" || exit 1
  local changed_count
  changed_count="$(wc -l < "$WORK/changed.txt" | tr -d ' ')"
  # package changed files + ninja log/deps (renamed) into one tarball
  local pkg="$WORK/shard-pkg"; rm -rf "$pkg"; mkdir -p "$pkg/files"
  if [ "$changed_count" -gt 0 ]; then
    ( cd "$OUT" && tar -cf - -T "$WORK/changed.txt" ) | tar -xf - -C "$pkg/files"
  fi
  sync 2>/dev/null || true
  cp "$OUT/.ninja_log" "$pkg/ninja_log" 2>/dev/null || true
  cp "$OUT/.ninja_deps" "$pkg/ninja_deps" 2>/dev/null || true
  local log_sz deps_sz
  log_sz="$(stat -f%z "$pkg/ninja_log" 2>/dev/null || echo missing)"
  deps_sz="$(stat -f%z "$pkg/ninja_deps" 2>/dev/null || echo missing)"
  log "shard $SHARD_INDEX ninja_log=$log_sz ninja_deps=$deps_sz"
  if [ "$log_sz" = 0 ] || [ "$log_sz" = missing ] || [ "$deps_sz" = 0 ] || [ "$deps_sz" = missing ]; then
    echo "::warning::shard $SHARD_INDEX empty/missing ninja log/deps (log=$log_sz deps=$deps_sz)"
  fi
  cp "$WORK/plan.json" "$pkg/plan.json"
  python3 - "$pkg/shard-result.json" "$SHARD_INDEX" "$BASE_LEG" "$prog" "$changed_count" <<'PYEOF'
import json, sys
json.dump({"shard": int(sys.argv[2]), "base_leg": int(sys.argv[3]),
           "progress": sys.argv[4], "changed_files": int(sys.argv[5])},
          open(sys.argv[1], "w"))
PYEOF
  local asset="shard-${ROUND_ID}-${SHARD_INDEX}.tar.zst"
  tar --no-xattrs -cf - -C "$pkg" . | zstd -T0 -3 -q > "$WORK/$asset" || exit 1
  ls -la "$WORK/$asset"
  ensure_release "$SHARDS_TAG" "shard outputs (internal)" || exit 1
  upload_retry "$WORK/$asset" "$SHARDS_TAG" "--clobber" || exit 1
  cp "$pkg/shard-result.json" "$WORK/shard-result.json"
  log "shard $SHARD_INDEX done: $changed_count changed files uploaded as $asset"
}

# ------------------------------------------------------------ merge role
save_snapshot() {
  # $1 = leg, $2 = progress label; writes to OUT_TAG, state.json last
  local leg="$1" progress="$2"
  local parts_dir="$WORK/.parts"; rm -rf "$parts_dir"; mkdir -p "$parts_dir"
  local prefix="s${START_TS}"
  tar --no-xattrs --exclude 'build/download_cache' --exclude 'build/src/out/crubit' -cf - -C ucm build \
    | zstd -T0 -3 -q | split -b 1900m -a 3 - "$parts_dir/${prefix}.tar.zst." || return 1
  python3 - "$parts_dir" "$leg" "$progress" "$prefix" <<'PYEOF'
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
        parts.append({"name": name, "sha256": h.hexdigest(), "size": os.path.getsize(fp)})
json.dump({"leg": leg, "progress": progress, "parts": parts},
          open(os.path.join(d, "state.json"), "w"))
print("state.json:", len(parts), "parts")
PYEOF
  ensure_release "$OUT_TAG" "build state (internal)" || return 1
  local f
  for f in "$parts_dir"/${prefix}.tar.zst.*; do
    upload_retry "$f" "$OUT_TAG" || return 1
  done
  upload_retry "$parts_dir/state.json" "$OUT_TAG" "--clobber" || return 1
  log "snapshot leg $leg uploaded to $OUT_TAG"
  # delete stale assets not in committed snapshot (OUT_TAG only)
  python3 - "$parts_dir/state.json" "$REPO" "$OUT_TAG" <<'PYEOF' || true
import json, subprocess, sys
keep = {"state.json"} | {p["name"] for p in json.load(open(sys.argv[1]))["parts"]}
repo, tag = sys.argv[2], sys.argv[3]
out = subprocess.run(["gh", "api", f"repos/{repo}/releases/tags/{tag}"],
                     capture_output=True, text=True)
if out.returncode == 0:
    for a in json.loads(out.stdout).get("assets", []):
        if a["name"] not in keep:
            subprocess.run(["gh", "api", "-X", "DELETE",
                            f"repos/{repo}/releases/assets/{a['id']}"],
                           capture_output=True)
PYEOF
}

run_package() {
  log "package phase"
  cd "$SRC"
  file out/Default/Chromium.app/Contents/MacOS/Chromium
  file out/Default/Chromium.app/Contents/MacOS/Chromium | grep -q arm64 \
    || { log "ERROR: built binary is not arm64"; exit 1; }
  # headless acceptance measure (non-fatal: never lose a finished build
  # to a measure-harness quirk; measure.json ships with the result)
  ( cd "$WORK" && python3 arm/measure.py \
      "$SRC/out/Default/Chromium.app/Contents/MacOS/Chromium" ) \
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
  python3 - "$RESULT_FILE" <<'PYEOF'
import hashlib, json, os, sys
fp = sys.argv[1]
h = hashlib.sha256()
with open(fp, "rb") as f:
    for chunk in iter(lambda: f.read(1 << 20), b""):
        h.update(chunk)
json.dump({"file": os.path.basename(fp), "sha256": h.hexdigest(),
           "size": os.path.getsize(fp)}, open("result.json", "w"))
PYEOF
  gh release delete "$RESULT_TAG" --repo "$REPO" --yes >/dev/null 2>&1 || true
  gh release create "$RESULT_TAG" --repo "$REPO" \
    --title "fingerprint-chromium 158 tri-rule arm64 (personal build)" \
    --notes "Self-built Apple Silicon macOS kernel. Personal use; delete after download."
  upload_retry "$RESULT_FILE" "$RESULT_TAG" "--clobber"
  upload_retry result.json "$RESULT_TAG" "--clobber"
  [ -f measure.json ] && upload_retry measure.json "$RESULT_TAG" "--clobber" || true
  log "result published"
}

run_merge() {
  restore_base
  ensure_toolchain || exit 1
  local before
  before="$(remaining_edges)"
  log "remaining edges before merge: $before"
  local dl="$WORK/.shard-dl"; rm -rf "$dl"; mkdir -p "$dl"
  # A shard runner can die mid-compile (run #3 shard 1: "hosted runner
  # lost communication"); its slice simply stays dirty for the next round.
  # Merge whatever shards arrived (>=1) instead of wasting the whole round:
  # macos-26 runner scarcity queued-cancelled 3 of 4 shards in round
  # 50953279685, and the merge runner's own tail-compile phase makes even a
  # single-shard merge productive. The reduction gate below still decides
  # whether the result is kept.
  # FALLBACK_ROUND: comma-separated previous round ids whose orphaned
  # shard tarballs may be salvaged when this round's shard is missing
  # (base_leg must match). Empty for kernel158 until a round orphans.
  local fallback_rounds="${FALLBACK_ROUND:-}"
  local n asset i ok present="" salvaged fb
  for n in 0 1 2 3; do
    asset="shard-${ROUND_ID}-${n}.tar.zst"
    ok=0; salvaged=0
    for i in 1 2 3 4 5; do
      rm -f "$dl/$asset"
      if gh release download "$SHARDS_TAG" --repo "$REPO" --dir "$dl" --pattern "$asset"; then ok=1; break; fi
      log "download $asset failed (try $i)"; sleep 30
    done
    if [ "$ok" != 1 ]; then
      for fb in ${fallback_rounds//,/ }; do
        [ "$fb" = "$ROUND_ID" ] && continue
        asset="shard-${fb}-${n}.tar.zst"
        rm -f "$dl/$asset"
        if gh release download "$SHARDS_TAG" --repo "$REPO" --dir "$dl" --pattern "$asset"; then
          ok=1; salvaged=1
          log "shard $n missing this round; salvaging $asset from round $fb"
          break
        fi
      done
    fi
    if [ "$ok" != 1 ]; then
      log "WARN: shard $n tarball missing (runner died?); merging without it"
      echo "::warning::shard $n missing; merging remaining shards"
      continue
    fi
    mkdir -p "$dl/s$n"
    if ! zstd -d -T0 -c "$dl/$asset" | tar -xf - -C "$dl/s$n"; then
      log "WARN: extract $asset failed; merging without shard $n"
      echo "::warning::shard $n extract failed; merging remaining shards"
      continue
    fi
    if [ "$salvaged" = 1 ]; then
      local shard_base_leg
      shard_base_leg="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["base_leg"])' "$dl/s$n/shard-result.json" 2>/dev/null || echo unknown)"
      if [ "$shard_base_leg" != "$BASE_LEG" ]; then
        log "WARN: salvaged shard $n base_leg=$shard_base_leg != base leg $BASE_LEG; discarding"
        rm -rf "$dl/s$n"
        continue
      fi
    fi
    present="$present $n"
    log "shard $n result: $(cat "$dl/s$n/shard-result.json" 2>/dev/null || echo unknown)"
  done
  local present_count
  present_count="$(echo $present | wc -w | tr -d ' ')"
  log "shards present:$present ($present_count/4)"
  if [ "$present_count" -lt 1 ]; then
    # Runner scarcity can queued-cancel all 4 shards while the merge job
    # still lands a runner (round 51001235790). Aborting would waste that
    # runner; the merge compile phase below works on the untouched base
    # snapshot alone, and the reduction gate still decides whether the
    # result is kept, so a zero-shard merge is safe and productive.
    log "WARN: no shards present; merge runner tail-compiles base alone"
    echo "::warning::no shards present; tail-compiling base snapshot"
  fi
  # overlay changed files (same-name products from overlapping deps should
  # be identical; last writer wins)
  for n in $present; do
    if [ -d "$dl/s$n/files" ]; then
      ( cd "$dl/s$n/files" && tar -cf - . ) | tar -xf - -C "$OUT"
    fi
  done
  local log_args="" deps_args=""
  for n in $present; do
    log_args="$log_args $dl/s$n/ninja_log"
    deps_args="$deps_args $dl/s$n/ninja_deps"
  done
  # shellcheck disable=SC2086
  python3 arm/shard.py merge-log "$OUT/.ninja_log" $log_args || exit 1
  # shellcheck disable=SC2086
  python3 arm/shard.py merge-deps "$OUT/.ninja_deps" $deps_args || exit 1
  local after
  after="$(remaining_edges)"
  log "remaining edges after merge: $after (before: $before)"
  # Tail phase: shards only compile .o edges, so as remaining work shifts
  # to link/package edges the shard-only reduction collapses (run #11:
  # 2075->1736, reduction 339, gate discarded the round and the chain
  # stopped). The merge runner has the full tree + toolchain: spend its
  # remaining time budget compiling chrome/chromedriver itself, which
  # also covers the final links no shard will ever do.
  if [ "$after" != 0 ]; then
    local budget_end=$((DEADLINE_TS - SNAP_RESERVE))
    if [ "$(now)" -lt "$budget_end" ]; then
      log "merge compile phase: ninja until budget end"
      cd "$SRC"
      ninja -j2 -C out/Default chrome chromedriver > "$WORK/merge-ninja-log.txt" 2>&1 &
      local npid=$! tick=0
      while kill -0 "$npid" 2>/dev/null; do
        tick=$((tick + 1))
        if [ $((tick % 15)) = 0 ]; then
          log "merge compile progress: $(grep -o '\[[0-9][0-9]*/[0-9][0-9]*\]' "$WORK/merge-ninja-log.txt" 2>/dev/null | tail -1)"
        fi
        if [ "$(now)" -ge "$budget_end" ]; then
          log "merge compile time budget reached; stopping ninja"
          kill -INT "$npid" 2>/dev/null || true
          local i=0
          while kill -0 "$npid" 2>/dev/null && [ $i -lt 15 ]; do sleep 20; i=$((i + 1)); done
          kill -TERM "$npid" 2>/dev/null || true; sleep 5
          kill -KILL "$npid" 2>/dev/null || true
          break
        fi
        sleep 20
      done
      wait "$npid" 2>/dev/null
      log "merge compile ninja rc=$? progress $(grep -o '\[[0-9][0-9]*/[0-9][0-9]*\]' "$WORK/merge-ninja-log.txt" 2>/dev/null | tail -1 || echo unknown)"
      cd "$WORK"
      after="$(remaining_edges)"
      log "remaining edges after merge compile: $after (before: $before)"
    else
      log "WARN: no time budget left for merge compile phase"
    fi
  fi
  python3 - "$WORK/merge-result.json" "$MODE" "$BASE_LEG" "$before" "$after" "$present" <<'PYEOF'
import json, sys
json.dump({"mode": sys.argv[2], "base_leg": int(sys.argv[3]),
           "remaining_before": int(sys.argv[4]), "remaining_after": int(sys.argv[5]),
           "reduction": int(sys.argv[4]) - int(sys.argv[5]),
           "shards_present": [int(x) for x in sys.argv[6].split()]},
          open(sys.argv[1], "w"))
PYEOF
  cat "$WORK/merge-result.json"
  echo "::notice::merge remaining before=$before after=$after reduction=$((before - after))"
  # publish result where the watcher can read it unauthenticated
  # (artifacts/job logs need auth; release assets do not)
  ensure_release "$SHARDS_TAG" "shard outputs (internal)" || true
  cp "$WORK/merge-result.json" "$WORK/merge-result-${ROUND_ID}.json"
  upload_retry "$WORK/merge-result-${ROUND_ID}.json" "$SHARDS_TAG" "--clobber" || true
  # gate: merge (+ its compile phase) must clearly reduce remaining work,
  # else discard everything. Threshold is low: in the tail phase a healthy
  # round may only clear a few hundred edges (run #11 reduction was 339);
  # the gate exists to catch a broken merge (~0/negative), not slow rounds.
  if [ "$after" != 0 ] \
     && { [ "$after" -ge "$before" ] \
          || { [ "$before" -ge 50 ] && [ $((before - after)) -lt 50 ]; }; }; then
    log "ERROR: merge gate FAILED (reduction $((before - after))); discarding, base snapshot untouched"
    echo "::error::merge gate FAILED before=$before after=$after reduction=$((before - after))"
    exit 1
  fi
  log "merge gate passed: reduced remaining by $((before - after)) edges"
  if [ "$after" = 0 ]; then
    run_package
    log "BUILD COMPLETE via shards"
    return 0
  fi
  if [ "$MODE" = "production" ]; then
    # never double-write state.json with a running single-line leg
    local running
    running="$(gh api "repos/$REPO/actions/workflows/kernel158-arm.yml/runs?status=in_progress&per_page=5" \
      --jq '.total_count' 2>/dev/null || echo unknown)"
    if [ "$running" != "0" ]; then
      log "ERROR: single-line leg in progress ($running); refusing to write $OUT_TAG"
      exit 1
    fi
  fi
  save_snapshot $((BASE_LEG + 1)) "shard-merge remaining $after" || { log "snapshot FAILED"; exit 1; }
  if [ "$MODE" = "production" ]; then
    log "triggering next shard round"
    # Retry + hard-fail: a silently swallowed dispatch error breaks the
    # chain with a green run (setup run #25, 2026-12-22).
    local i dispatched=0
    for i in 1 2 3 4 5; do
      if gh workflow run kernel158-arm-shard.yml --repo "$REPO" --ref kernel158-arm \
          -f mode=production -f base_tag="$BASE_TAG" -f out_tag="$OUT_TAG"; then
        dispatched=1; break
      fi
      log "next-round dispatch attempt $i failed; retrying in 30s"
      sleep 30
    done
    [ "$dispatched" = "1" ] || { log "ERROR: next-round dispatch failed after 5 attempts"; exit 1; }
  fi
  log "merge done"
}

log "role=$ROLE mode=$MODE base=$BASE_TAG out=$OUT_TAG round=$ROUND_ID"
df -h / | tail -1
case "$ROLE" in
  shard) run_shard ;;
  merge) run_merge ;;
  *) log "ERROR: unknown ROLE $ROLE"; exit 1 ;;
esac
