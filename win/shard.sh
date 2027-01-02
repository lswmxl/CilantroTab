#!/usr/bin/env bash
# Windows patched-158 tri-rule kernel: 4-way sharded checkpointed relay.
#
# Roles (env ROLE): setup | shard (SHARD_INDEX 0..3) | merge
#   setup  fresh tree via win/setup.py, short compile, snapshot leg 1 to
#          build-state-158-win, trigger a production round. Refuses to run
#          over an existing committed snapshot.
#   shard  restore snapshot, compile a disjoint .obj slice, upload changed
#          files + .ninja_log/.ninja_deps to build-state-158-shards-win.
#   merge  restore snapshot, overlay shard outputs, merge ninja log/deps,
#          self-compile chrome/chromedriver for the rest of the budget,
#          verify remaining-edge reduction >= 50, then snapshot leg+1
#          (state.json last = commit point) and trigger the next round.
#          remaining=0 packages kernel158-result-win instead.
# Fingerprint patches are baked into kernel158/core; no delta injection.
#
# Runs in Git Bash on windows-latest; WORK uses mixed D:/ paths so both
# bash tools and native python.exe accept them.
set -uo pipefail

REPO="${GITHUB_REPOSITORY:?}"
STATE_TAG="build-state-158-win"
SHARDS_TAG="build-state-158-shards-win"
RESULT_TAG="kernel158-result-win"
RESULT_FILE="fingerprint-chromium-158.0.8127.107-windows-x64.zip"
ROLE="${ROLE:?}"
SHARD_INDEX="${SHARD_INDEX:-0}"
NSHARDS=4
ROUND_ID="${ROUND_ID:-manual}"
START_TS="$(date +%s)"
# ~150 min compile budget per round; snapshot/upload runs after that inside
# the 240 min job timeout (25+ min reserve). Setup gets a longer runway
# because clone+patch+gn+bindgen precede its short compile.
if [ "$ROLE" = "setup" ]; then
  COMPILE_DEADLINE=$((START_TS + 200 * 60))
else
  COMPILE_DEADLINE=$((START_TS + 150 * 60))
fi
WORK="$(cygpath -m "$GITHUB_WORKSPACE")"
STATE_DL="$WORK/.state-dl"
SRC="$WORK/ucw/build/src"
OUT="$SRC/out/Default"
cd "$WORK" || exit 1

log() { echo "[win-relay $(date +%H:%M:%S)] $*" >&2; }
now() { date +%s; }

# Run fix_sdk_paths.py, keep its output, and upload it to the shards
# release so the watcher can read it unauthenticated (run #8 compiled
# with NTDDI_WIN11_BR despite the fix; need to see what it did).
run_fix_sdk() {
  local out="$WORK/fix-sdk-${ROLE}-${ROUND_ID}-${SHARD_INDEX}.txt"
  python win/fix_sdk_paths.py "$OUT" > "$out" 2>&1 \
    || log "WARN: fix_sdk_paths failed"
  cat "$out" >&2
  log "NTDDI_WIN11_BR occurrences left in build.ninja: $(grep -c 'NTDDI_WIN11_BR' "$OUT/build.ninja" 2>/dev/null || echo unknown)"
  ensure_release "$SHARDS_TAG" "shard outputs win158 (internal)" || true
  upload_retry "$out" "$SHARDS_TAG" "--clobber" || true
}

# ------------------------------------------------------------ state I/O
# Committed-snapshot check. Returns 0 = state.json asset exists,
# 1 = confirmed absent (no release or no state.json), 2 = unknown after
# retries. Transient gh failures must never be read as "no snapshot":
# that mistake once sent a relay into fresh setup over good progress.
snapshot_status() {
  local i err
  for i in 1 2 3 4 5; do
    if err="$(gh api "repos/$REPO/releases/tags/$STATE_TAG" 2>&1 >/dev/null)"; then
      if gh api "repos/$REPO/releases/tags/$STATE_TAG" \
           --jq '.assets[].name' 2>/dev/null | tr -d '\r' | grep -qx 'state.json'; then
        return 0
      fi
      return 1
    fi
    case "$err" in *"404"*|*"Not Found"*) return 1;; esac
    log "snapshot check failed (try $i): $err"; sleep 20
  done
  return 2
}

BASE_LEG=""
# Idempotent source fix: patch 023 added a 4-arg ShuffleSubchannelColorData
# call in image_data_buffer.cc, but the 158 signature takes 2 args (Intel
# leg 5 / Linux round 27 compile error). Snapshots already carry the buggy
# tree and patches only apply at setup, so heal the restored source here.
fix_canvas_call() {
  python - "$SRC/third_party/blink/renderer/platform/graphics/image_data_buffer.cc" <<'PYEOF' || { log "ERROR: canvas call fix failed"; exit 1; }
import sys
p = sys.argv[1]
s = open(p, encoding="utf-8", errors="surrogateescape").read()
old = "pixmap.info(), 0, 0"
if old in s:
    open(p, "w", encoding="utf-8", errors="surrogateescape").write(s.replace(old, "pixmap.info()"))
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
  python - "$SRC" <<'PYEOF' || { log "ERROR: heal 158 tail TUs failed"; exit 1; }
import os, sys
root = sys.argv[1]
def fix(rel, pairs):
    p = os.path.join(root, rel)
    if not os.path.exists(p):
        print("heal158: missing", p); return
    s = open(p, encoding="utf-8", errors="surrogateescape").read(); orig = s
    for old, new in pairs:
        s = s.replace(old, new)
    s = s.replace("::::switches::", "::switches::")
    if s != orig:
        open(p, "w", encoding="utf-8", errors="surrogateescape").write(s); print("heal158: fixed", rel)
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

# Idempotent source fix: base/win/windows_version.cc hard-requires the
# phantom 10.0.28000.0 SDK (#error at line 31); the runner only has
# 10.0.26100.0 installed. That one TU blocks base.lib and, via ninja
# dependency closure, stalled run #15 at ~14 edges (reduction 2).
# Neutralize the #error; headers/API surface come from the installed
# SDK via fix_sdk_paths. Idempotent.
heal_windows_version_sdk() {
  python - "$SRC/base/win/windows_version.cc" <<'PYEOF' || { log "ERROR: windows_version SDK heal failed"; exit 1; }
import re, sys
p = sys.argv[1]
s = open(p, encoding="utf-8", errors="surrogateescape").read()
s2, n = re.subn(r'(?m)^\s*#error\s+Windows 10\.0\.28000\.0 SDK or higher required\.\s*$',
                '// healed: installed SDK 10.0.26100.0 (28000 not on runner)', s)
if n:
    open(p, "w", encoding="utf-8", errors="surrogateescape").write(s2)
    print("windows_version SDK check healed in", p)
else:
    print("windows_version SDK check already healed/absent in", p)
PYEOF
}

restore_base() {
  rm -rf "$STATE_DL"; mkdir -p "$STATE_DL" ucw
  local i ok=0 n names
  for i in 1 2 3 4 5; do
    rm -f "$STATE_DL/state.json"
    if gh release download "$STATE_TAG" --repo "$REPO" --dir "$STATE_DL" \
         --pattern "state.json"; then ok=1; break; fi
    log "state.json download failed (try $i)"; sleep 20
  done
  [ "$ok" = 1 ] || { log "ERROR: cannot download state.json; aborting"; exit 1; }
  # Native python.exe prints CRLF; strip \r or bash arithmetic and
  # gh --pattern matching break on the captured values (run #7 died here).
  BASE_LEG="$(python -c 'import json,sys; print(json.load(open(sys.argv[1]))["leg"])' "$STATE_DL/state.json" | tr -d '\r')" \
    || { log "ERROR: state.json unreadable; aborting"; exit 1; }
  names="$(python -c 'import json,sys; [print(p["name"]) for p in json.load(open(sys.argv[1]))["parts"]]' "$STATE_DL/state.json" | tr -d '\r')"
  for n in $names; do
    ok=0
    for i in 1 2 3 4 5; do
      rm -f "$STATE_DL/$n"
      if gh release download "$STATE_TAG" --repo "$REPO" --dir "$STATE_DL" \
           --pattern "$n"; then ok=1; break; fi
      log "download $n failed (try $i)"; sleep 30
    done
    [ "$ok" = 1 ] || { log "ERROR: cannot download part $n; aborting"; exit 1; }
  done
  python - "$STATE_DL" <<'PYEOF' || { log "ERROR: snapshot hash verify failed; aborting"; exit 1; }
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
  # Git Bash tar cannot create the source tree's symlinks on Windows
  # (run #8: 28 symlink errors, everything else extracted). Tolerate
  # that specific failure: verify sentinels, then materialize each
  # failed symlink as a copy of its target (or a git-style placeholder
  # file when the target does not exist on Windows, e.g. mac paths).
  # Materialized copies enter the next snapshot as regular files, so
  # this self-heals after one round.
  local tar_err="$STATE_DL/tar-err.txt"
  zstd -d -T0 -c "$joined" | tar -xf - -C ucw 2>"$tar_err"
  local pipe_rc=("${PIPESTATUS[@]}")
  if [ "${pipe_rc[0]}" != 0 ]; then
    cat "$tar_err" >&2
    log "ERROR: snapshot decompress failed (zstd rc ${pipe_rc[0]}); aborting"
    exit 1
  fi
  if [ "${pipe_rc[1]}" != 0 ]; then
    cat "$tar_err" >&2
    if [ ! -f ucw/build/src/out/Default/build.ninja ] \
       || [ ! -f ucw/build/src/out/Default/.ninja_log ]; then
      log "ERROR: snapshot extract failed and sentinels missing; aborting"
      exit 1
    fi
    log "WARN: tar rc ${pipe_rc[1]} but sentinels present; materializing failed symlinks"
    python - "$tar_err" <<'PYEOF' || { log "ERROR: symlink materialize failed; aborting"; exit 1; }
import os, re, shutil, sys
pat = re.compile(r"^tar: (.+): Cannot create symlink to '(.+)'")
made = 0
for line in open(sys.argv[1], errors="ignore"):
    m = pat.match(line.strip())
    if not m:
        continue
    link, target = m.group(1), m.group(2)
    dest = os.path.join("ucw", link)
    src = os.path.normpath(os.path.join(os.path.dirname(dest), target))
    if os.path.lexists(dest):
        continue
    os.makedirs(os.path.dirname(dest), exist_ok=True)
    if os.path.isdir(src):
        shutil.copytree(src, dest)
    elif os.path.isfile(src):
        shutil.copy2(src, dest)
    else:
        with open(dest, "w", newline="\n") as f:
            f.write(target)
    made += 1
print("materialized", made, "symlinks")
PYEOF
  fi
  rm -rf "$STATE_DL"
  fix_canvas_call
  heal_158_tail_tus
  heal_windows_version_sdk
  log "restored base leg $BASE_LEG from $STATE_TAG"
  df -h . | tail -1
}

upload_retry() {
  # $1 = file, $2 = release tag, $3 = extra flags (optional, e.g. --clobber)
  local f="$1" tag="$2" extra="${3:-}"
  local i name size
  name="$(basename "$f")"
  size="$(stat -c%s "$f")"
  for i in 1 2 3 4 5; do
    # shellcheck disable=SC2086
    if gh release upload "$tag" --repo "$REPO" $extra "$f"; then return 0; fi
    log "upload of $name failed (attempt $i/5); checking whether it landed"
    # An upload can complete server-side despite a client timeout; a
    # same-name asset at matching size counts as success, otherwise clear
    # any partial asset with --clobber on the retry.
    if python - "$REPO" "$tag" "$name" "$size" <<'PYEOF'
import json, subprocess, sys
repo, tag, name, size = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
out = subprocess.run(["gh", "api", "repos/%s/releases/tags/%s" % (repo, tag)],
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
    extra="--clobber"
    sleep 30
  done
  return 1
}

ensure_release() {
  local i
  for i in 1 2 3; do
    if gh release view "$1" --repo "$REPO" >/dev/null 2>&1; then return 0; fi
    if gh release create "$1" --repo "$REPO" --title "$2" \
         --notes "internal relay state; delete after use" >/dev/null 2>&1; then
      return 0
    fi
    sleep 10  # another shard may have created it concurrently
  done
  gh release view "$1" --repo "$REPO" >/dev/null 2>&1
}

upload_fail_tail() {
  # $1 = log file, $2 = asset name. Shard jobs exit 0 even when ninja
  # failed (salvage), so run_role.sh never publishes their tail; do it
  # here so the watcher can read the error without auth. Best effort.
  local src="$1" name="$2"
  [ -f "$src" ] || return 0
  tail -c 300000 "$src" | tr -d '\r' > "$WORK/$name" || return 0
  ensure_release "$SHARDS_TAG" "shard outputs win158 (internal)" || return 0
  upload_retry "$WORK/$name" "$SHARDS_TAG" "--clobber" \
    || log "WARN: fail tail $name upload failed"
}

save_snapshot() {
  # $1 = leg, $2 = progress label; state.json uploaded last (commit point)
  local leg="$1" progress="$2"
  local parts_dir="$WORK/.parts"; rm -rf "$parts_dir"; mkdir -p "$parts_dir"
  local prefix="s${START_TS}"
  log "snapshotting build tree (leg $leg, $progress)"
  df -h . | tail -1
  # Excludes: download cache (re-downloadable), src/.git and uc_staging
  # (clone-time only), unused rust target toolchains (x86/arm sources and
  # the x64 source tree already copied into rust-toolchain).
  tar -cf - -C ucw \
      --exclude='build/download_cache' \
      --exclude='build/src/.git' \
      --exclude='build/src/uc_staging' \
      --exclude='build/src/third_party/rust-toolchain-x64' \
      --exclude='build/src/third_party/rust-toolchain-x86' \
      --exclude='build/src/third_party/rust-toolchain-arm' \
      --exclude='build/src/third_party/rust-toolchain-x64-dev' \
      --exclude='build/src/out/crubit' \
      build \
    | zstd -T0 -3 -q | split -b 1900m -a 3 - "$parts_dir/${prefix}.tar.zst." \
    || return 1
  ls -la "$parts_dir"
  python - "$parts_dir" "$leg" "$progress" "$prefix" <<'PYEOF' || return 1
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
assert parts, "no snapshot parts"
json.dump({"leg": leg, "progress": progress, "parts": parts},
          open(os.path.join(d, "state.json"), "w"))
print("state.json:", len(parts), "parts")
PYEOF
  ensure_release "$STATE_TAG" "build state win158 (internal)" || return 1
  local f
  for f in "$parts_dir"/${prefix}.tar.zst.*; do
    upload_retry "$f" "$STATE_TAG" || return 1
  done
  upload_retry "$parts_dir/state.json" "$STATE_TAG" "--clobber" || return 1
  log "snapshot leg $leg uploaded to $STATE_TAG"
  # delete stale assets not in the committed snapshot (best effort)
  python - "$parts_dir/state.json" "$REPO" "$STATE_TAG" <<'PYEOF' || true
import json, subprocess, sys
keep = {"state.json"} | {p["name"] for p in json.load(open(sys.argv[1]))["parts"]}
repo, tag = sys.argv[2], sys.argv[3]
out = subprocess.run(["gh", "api", "repos/%s/releases/tags/%s" % (repo, tag)],
                     capture_output=True, text=True)
if out.returncode == 0:
    for a in json.loads(out.stdout).get("assets", []):
        if a["name"] not in keep:
            subprocess.run(["gh", "api", "-X", "DELETE",
                            "repos/%s/releases/assets/%d" % (repo, a["id"])],
                           capture_output=True)
PYEOF
}

trigger_next_round() {
  local i
  for i in 1 2 3 4 5; do
    if gh workflow run kernel158-win.yml --repo "$REPO" \
         --ref kernel158-win -f mode=production; then
      log "next production round triggered"
      return 0
    fi
    log "trigger failed (try $i)"; sleep 30
  done
  log "ERROR: could not trigger next round; snapshot is saved, retrigger manually"
  return 1
}

remaining_edges() {
  python win/run_ninja.py --src "$SRC" --remaining chrome chromedriver \
    | tail -1 | tr -d '\r'
}

compile_until() {
  # $1 = log file, rest = targets; returns run_ninja rc (124 = partial)
  local logfile="$1"; shift
  : > "$logfile"
  python win/run_ninja.py --src "$SRC" --log "$logfile" \
    --deadline-ts "$COMPILE_DEADLINE" -j 4 "$@"
}

progress_of() {
  grep -o '\[[0-9][0-9]*/[0-9][0-9]*\]' "$1" 2>/dev/null | tail -1 \
    || echo unknown
}

# ------------------------------------------------------------ setup role
run_setup() {
  local st=0
  snapshot_status || st=$?
  if [ "$st" = 0 ]; then
    log "ERROR: committed snapshot already exists in $STATE_TAG; refusing fresh setup over it"
    exit 1
  elif [ "$st" = 2 ]; then
    log "ERROR: cannot confirm snapshot absence; aborting instead of fresh setup"
    exit 1
  fi
  log "no committed snapshot; running fresh setup"
  python win/setup.py || { log "ERROR: setup.py failed"; exit 1; }
  heal_windows_version_sdk
  run_fix_sdk
  local remaining
  remaining="$(remaining_edges)"
  log "remaining edges after setup: $remaining"
  local rc=0
  if [ $((COMPILE_DEADLINE - $(now))) -gt 600 ]; then
    compile_until "$WORK/setup-ninja-log.txt" chrome chromedriver || rc=$?
    log "setup compile rc=$rc progress $(progress_of "$WORK/setup-ninja-log.txt")"
    if [ "$rc" != 0 ] && [ "$rc" != 124 ] \
       && ! grep -q '\[' "$WORK/setup-ninja-log.txt"; then
      log "ERROR: ninja failed immediately after setup"
      tail -50 "$WORK/setup-ninja-log.txt"; exit 1
    fi
  else
    log "setup consumed the compile budget; snapshotting without compiling"
  fi
  remaining="$(remaining_edges)"
  log "remaining edges before snapshot: $remaining"
  if [ "$remaining" = 0 ]; then
    run_package || exit 1
    log "BUILD COMPLETE in setup leg"
    return 0
  fi
  save_snapshot 1 "setup remaining $remaining" \
    || { log "ERROR: snapshot failed"; exit 1; }
  trigger_next_round || exit 1
  log "setup leg done"
}

# ------------------------------------------------------------ shard role
run_shard() {
  restore_base
  run_fix_sdk
  python win/shard.py plan "$OUT" "$SHARD_INDEX" "$NSHARDS" "$WORK/plan.json" \
    || exit 1
  python win/shard.py manifest "$OUT" "$WORK/manifest.json" || exit 1
  local rc=0
  compile_until "$WORK/shard-ninja-log.txt" shard_target || rc=$?
  local prog
  prog="$(progress_of "$WORK/shard-ninja-log.txt")"
  log "shard $SHARD_INDEX ninja rc=$rc progress $prog"
  if [ "$rc" != 0 ] && [ "$rc" != 124 ]; then
    upload_fail_tail "$WORK/shard-ninja-log.txt" \
      "fail-win-shard-${ROUND_ID}-${SHARD_INDEX}.txt"
  fi
  if [ "$rc" != 0 ] && [ "$rc" != 124 ] \
     && ! grep -q '\[' "$WORK/shard-ninja-log.txt"; then
    log "ERROR: ninja failed immediately"
    tail -50 "$WORK/shard-ninja-log.txt"; exit 1
  fi
  python win/shard.py diff "$OUT" "$WORK/manifest.json" "$WORK/changed.txt" \
    || exit 1
  local changed_count
  changed_count="$(wc -l < "$WORK/changed.txt" | tr -d ' \r')"
  local pkg="$WORK/shard-pkg"; rm -rf "$pkg"; mkdir -p "$pkg/files"
  if [ "$changed_count" -gt 0 ]; then
    ( cd "$OUT" && tar -cf - -T "$WORK/changed.txt" ) \
      | tar -xf - -C "$pkg/files" || exit 1
  fi
  cp "$OUT/.ninja_log" "$pkg/ninja_log" 2>/dev/null || true
  cp "$OUT/.ninja_deps" "$pkg/ninja_deps" 2>/dev/null || true
  local log_sz deps_sz
  log_sz="$(stat -c%s "$pkg/ninja_log" 2>/dev/null || echo missing)"
  deps_sz="$(stat -c%s "$pkg/ninja_deps" 2>/dev/null || echo missing)"
  log "shard $SHARD_INDEX ninja_log=$log_sz ninja_deps=$deps_sz"
  if [ "$log_sz" = 0 ] || [ "$log_sz" = missing ] \
     || [ "$deps_sz" = 0 ] || [ "$deps_sz" = missing ]; then
    echo "::warning::shard $SHARD_INDEX empty/missing ninja log/deps (log=$log_sz deps=$deps_sz)"
  fi
  cp "$WORK/plan.json" "$pkg/plan.json"
  python - "$pkg/shard-result.json" "$SHARD_INDEX" "$BASE_LEG" "$prog" \
         "$changed_count" <<'PYEOF'
import json, sys
json.dump({"shard": int(sys.argv[2]), "base_leg": int(sys.argv[3]),
           "progress": sys.argv[4], "changed_files": int(sys.argv[5])},
          open(sys.argv[1], "w"))
PYEOF
  local asset="shard-${ROUND_ID}-${SHARD_INDEX}.tar.zst"
  tar -cf - -C "$pkg" . | zstd -T0 -3 -q > "$WORK/$asset" || exit 1
  ls -la "$WORK/$asset"
  ensure_release "$SHARDS_TAG" "shard outputs win158 (internal)" || exit 1
  upload_retry "$WORK/$asset" "$SHARDS_TAG" "--clobber" || exit 1
  cp "$pkg/shard-result.json" "$WORK/shard-result.json"
  log "shard $SHARD_INDEX done: $changed_count changed files as $asset"
}

# ------------------------------------------------------------ merge role
run_package() {
  log "package phase"
  python win/package_result.py || return 1
  ls -la "$RESULT_FILE" result.json
  gh release delete "$RESULT_TAG" --repo "$REPO" --yes >/dev/null 2>&1 || true
  local i ok=0
  for i in 1 2 3; do
    if gh release create "$RESULT_TAG" --repo "$REPO" \
         --title "fingerprint-chromium 158 tri-rule windows x64 (personal build)" \
         --notes "Self-built Windows kernel, unsigned. Personal use; delete after download."; then
      ok=1; break
    fi
    sleep 15
  done
  [ "$ok" = 1 ] || return 1
  upload_retry "$WORK/$RESULT_FILE" "$RESULT_TAG" "--clobber" || return 1
  upload_retry "$WORK/result.json" "$RESULT_TAG" "--clobber" || return 1
  log "result published to $RESULT_TAG"
}

# Tail-link fixup (runs #13/#14): blink/common's user_agent_metadata.cc
# (002 patch) references switches::kFingerprint* defined in
# components/ungoogled, but no BUILD.gn dep pulls ungoogled_switches
# into chromedriver's link, so lld-link fails with undefined symbols
# (Linux/macOS tolerate this in shared libs; Windows does not).
# Replace the five switch constants with their literal values in that
# one TU: same strings, no link dependency, one recompile. Idempotent;
# the fixed source enters the next snapshot and persists. Core patches
# untouched on purpose (relay self-heals on every merge).
apply_tail_link_fixup() {
  python - "$SRC" <<'PYEOF' || { log "ERROR: tail link fixup failed"; exit 1; }
import os, re, sys
path = os.path.join(sys.argv[1], "third_party", "blink", "common",
                    "user_agent", "user_agent_metadata.cc")
data = open(path, "rb").read()
repls = [
    (rb"switches::kFingerprintBrandVersion(?![A-Za-z])",
     b'"fingerprint-brand-version"'),
    (rb"switches::kFingerprintBrand(?![A-Za-z])", b'"fingerprint-brand"'),
    (rb"switches::kFingerprintPlatformVersion(?![A-Za-z])",
     b'"fingerprint-platform-version"'),
    (rb"switches::kFingerprintPlatform(?![A-Za-z])",
     b'"fingerprint-platform"'),
    (rb"switches::kFingerprint(?![A-Za-z])", b'"fingerprint"'),
]
total = 0
for pat, new in repls:
    data, n = re.subn(pat, new, data)
    total += n
if total:
    open(path, "wb").write(data)
print("tail link fixup: replaced %d switches:: refs" % total)
PYEOF
}

run_merge() {
  restore_base
  run_fix_sdk
  apply_tail_link_fixup
  local before after
  before="$(remaining_edges)"
  log "remaining edges before merge: $before"
  local dl="$WORK/.shard-dl"; rm -rf "$dl"; mkdir -p "$dl"
  # A shard runner can die mid-compile; its slice stays dirty for the next
  # round. Merge whatever arrived (>=2) instead of wasting the round; the
  # reduction gate below decides whether the result is kept.
  local n asset i ok present=""
  for n in 0 1 2 3; do
    asset="shard-${ROUND_ID}-${n}.tar.zst"
    ok=0
    for i in 1 2 3 4 5; do
      rm -f "$dl/$asset"
      if gh release download "$SHARDS_TAG" --repo "$REPO" --dir "$dl" \
           --pattern "$asset"; then ok=1; break; fi
      log "download $asset failed (try $i)"; sleep 30
    done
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
    present="$present $n"
    log "shard $n result: $(cat "$dl/s$n/shard-result.json" 2>/dev/null || echo unknown)"
  done
  local present_count
  present_count="$(echo $present | wc -w | tr -d ' \r')"
  log "shards present:$present ($present_count/4)"
  if [ "$present_count" -lt 2 ]; then
    log "ERROR: only $present_count shard(s) present; aborting merge, base untouched"
    exit 1
  fi
  for n in $present; do
    if [ -d "$dl/s$n/files" ]; then
      ( cd "$dl/s$n/files" && tar -cf - . ) | tar -xf - -C "$OUT" || exit 1
    fi
  done
  local log_args="" deps_args=""
  for n in $present; do
    log_args="$log_args $dl/s$n/ninja_log"
    deps_args="$deps_args $dl/s$n/ninja_deps"
  done
  # shellcheck disable=SC2086
  python win/shard.py merge-log "$OUT/.ninja_log" $log_args || exit 1
  # shellcheck disable=SC2086
  python win/shard.py merge-deps "$OUT/.ninja_deps" $deps_args || exit 1
  after="$(remaining_edges)"
  log "remaining edges after merge: $after (before: $before)"
  # Tail phase: shards only compile .obj edges, so as remaining work shifts
  # to link/package edges the shard-only reduction collapses. The merge
  # runner has the full tree: spend its remaining budget compiling
  # chrome/chromedriver itself, covering the final links too.
  if [ "$after" != 0 ] && [ "$after" -le 50 ]; then
    log "tail edges remaining (dry-run list):"
    python win/run_ninja.py --src "$SRC" --remaining --list \
      chrome chromedriver 2>&1 | tr -d '\r' || true
  fi
  if [ "$after" != 0 ] && [ $((COMPILE_DEADLINE - $(now))) -gt 600 ]; then
    local rc=0
    compile_until "$WORK/merge-ninja-log.txt" chrome chromedriver || rc=$?
    log "merge compile rc=$rc progress $(progress_of "$WORK/merge-ninja-log.txt")"
    if [ "$rc" != 0 ] && [ "$rc" != 124 ]; then
      # Surface the actual ninja error in the role log; without this the
      # fail-*.txt tail shows only the gate verdict (run #13: rc=1 at
      # [1/5], cause invisible).
      log "merge ninja log tail:"
      tail -n 150 "$WORK/merge-ninja-log.txt" 2>/dev/null | tr -d '\r'
    fi
    after="$(remaining_edges)"
    log "remaining edges after merge compile: $after (before: $before)"
  fi
  python - "$WORK/merge-result.json" "$BASE_LEG" "$before" "$after" \
         "$present" <<'PYEOF'
import json, sys
json.dump({"base_leg": int(sys.argv[2]),
           "remaining_before": int(sys.argv[3]),
           "remaining_after": int(sys.argv[4]),
           "reduction": int(sys.argv[3]) - int(sys.argv[4]),
           "shards_present": [int(x) for x in sys.argv[5].split()]},
          open(sys.argv[1], "w"))
PYEOF
  cat "$WORK/merge-result.json"; echo
  echo "::notice::merge remaining before=$before after=$after reduction=$((before - after))"
  ensure_release "$SHARDS_TAG" "shard outputs win158 (internal)" || true
  cp "$WORK/merge-result.json" "$WORK/merge-result-${ROUND_ID}.json"
  upload_retry "$WORK/merge-result-${ROUND_ID}.json" "$SHARDS_TAG" \
    "--clobber" || true
  # Gate: the round must clearly reduce remaining work, else discard it and
  # keep the base snapshot. The threshold is low on purpose: tail rounds
  # legitimately clear only a few hundred edges; the gate catches a broken
  # merge (~0/negative reduction), not slow rounds. When fewer than 50
  # edges remain in total, any positive reduction passes (a 5->1 tail
  # round can never clear 50).
  if [ "$after" != 0 ] \
     && { [ "$after" -ge "$before" ] \
          || { [ "$before" -ge 50 ] && [ $((before - after)) -lt 50 ]; }; }; then
    log "ERROR: merge gate FAILED (reduction $((before - after))); discarding, base snapshot untouched"
    echo "::error::merge gate FAILED before=$before after=$after reduction=$((before - after))"
    exit 1
  fi
  log "merge gate passed: reduced remaining by $((before - after)) edges"
  if [ "$after" = 0 ]; then
    run_package || exit 1
    log "BUILD COMPLETE via shards"
    return 0
  fi
  save_snapshot $((BASE_LEG + 1)) "shard-merge remaining $after" \
    || { log "ERROR: snapshot failed"; exit 1; }
  trigger_next_round || exit 1
  log "merge done"
}

log "role=$ROLE shard=$SHARD_INDEX round=$ROUND_ID repo=$REPO"
df -h . | tail -1
case "$ROLE" in
  setup) run_setup ;;
  shard) run_shard ;;
  merge) run_merge ;;
  *) log "ERROR: unknown ROLE $ROLE"; exit 1 ;;
esac
