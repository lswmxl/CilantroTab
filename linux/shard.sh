#!/usr/bin/env bash
# Linux kernel158 relay: 4-way sharded Chromium build across Actions jobs.
#
# Roles (env ROLE):
#   setup  gate + first-time setup. If a committed snapshot already exists
#          this is a no-op; otherwise it fetches the portablelinux wrapper,
#          swaps in kernel158/core, downloads sources/toolchain/sysroot,
#          runs gn gen plus a short compile, and snapshots build/ as leg 1.
#          The shard jobs of the same run then compile from that snapshot.
#   shard  restore snapshot, compile a disjoint slice of dirty .o edges,
#          upload changed files + ninja state to the shards release.
#   merge  restore snapshot, overlay shard outputs, merge .ninja_log /
#          .ninja_deps, compile the tail itself, verify the remaining-edge
#          reduction gate, then snapshot (state.json last) and dispatch
#          the next production round. remaining=0 packages the tar.xz
#          to kernel158-result-linux.
# Fingerprint patches are baked into kernel158/core; no delta injection.
# Setup mirrors portablelinux 158.0.8127.107-1 scripts/shared.sh:
# rustup stable (+rustc-dev), crubit clone+build, system esbuild/
# typescript/go/clang-format links, RUSTC_BOOTSTRAP ninja env.
#
# No docker: on x86_64 the wrapper's toolchain steps download prebuilt
# clang/rust/sysroot (tools/clang/scripts/update.py, tools/rust/
# update_rust.py, install-sysroot.py), so the build tree lives directly
# on the runner and snapshots/shard tarballs move without container
# bind-mount gymnastics. Host packages come from apt (binary .debs).
set -uo pipefail

REPO="${GITHUB_REPOSITORY:?}"
ROLE="${ROLE:?}"
MODE="${MODE:-production}"
SHARD_INDEX="${SHARD_INDEX:-0}"
NSHARDS=4
ROUND_ID="${ROUND_ID:-manual}"
STATE_TAG="build-state-158-linux"
SHARDS_TAG="build-state-158-shards-linux"
RESULT_TAG="kernel158-result-linux"
RESULT_FILE="fingerprint-chromium-158.0.8127.107-linux-x64.tar.xz"
WRAPPER_REPO="https://github.com/ungoogled-software/ungoogled-chromium-portablelinux.git"
WRAPPER_TAG="158.0.8127.107-1"
CRUBIT_REV="d757594f6f7ac27c0cf9c8ea63d9136f8e1f77ae"
# portablelinux shared.sh maybe_build env: nightly features on stable
# rust + rustc_driver rpath for build tools. Needed by every ninja run.
export RUSTC_BOOTSTRAP=1
export RUSTFLAGS="${RUSTFLAGS:-} -Clink-args=-Wl,-z,origin -Clink-args=-Wl,-rpath,\$ORIGIN/../lib"
export GOPATH="${GOPATH:-/tmp/go}" GOCACHE="${GOCACHE:-/tmp/go-build-cache}"
MAX_LEG=80
START_TS="$(date +%s)"
# Compile window: shards/merge compile until DEADLINE-SNAP_RESERVE, i.e.
# roughly 150+ minutes of ninja after restore, keeping 25 minutes to
# package and upload. Job timeout is 240 minutes.
DEADLINE_TS=$((START_TS + 190 * 60))
SNAP_RESERVE=1500
WORK="${GITHUB_WORKSPACE:?}"
UCL="$WORK/ucl"
SRC="$UCL/build/src"
OUT="$SRC/out/Default"
STATE_DL="$WORK/.state-dl"
BASE_LEG=""
NINJA_RC=0
NINJA_TIMED_OUT=0

log() { echo "[linux158 $(date +%H:%M:%S)] $*" >&2; }
now() { date +%s; }
free_gb() { df -BG / | awk 'NR==2 {gsub("G","",$4); print $4}'; }

# ------------------------------------------------------------ host prep
cleanup_disk() {
  local avail
  avail="$(free_gb)"
  log "disk free before cleanup: ${avail} GB"
  df -h / | tail -1
  if [ "$avail" -ge 55 ]; then return 0; fi
  # Bounded in-shell: a hung rm must not eat the job. Best effort only.
  timeout -k 10 180 sudo docker image prune -af >/dev/null 2>&1 || true
  (
    sudo rm -rf /usr/share/dotnet /usr/local/lib/android /opt/ghc \
      /usr/local/share/boost /usr/share/swift /opt/hostedtoolcache/CodeQL \
      /usr/local/share/powershell /usr/share/miniconda 2>/dev/null || true
  ) &
  local pid=$! waited=0
  while kill -0 "$pid" 2>/dev/null && [ "$waited" -lt 480 ]; do
    sleep 15; waited=$((waited + 15))
  done
  if kill -0 "$pid" 2>/dev/null; then
    log "WARN: disk cleanup exceeded 8 min; killing and proceeding"
    sudo pkill -9 -f "rm -rf /usr/share/dotnet" 2>/dev/null || true
    kill -9 "$pid" 2>/dev/null || true
  fi
  wait "$pid" 2>/dev/null || true
  log "disk free after cleanup: $(free_gb) GB"
  df -h / | tail -1
}

install_deps() {
  export DEBIAN_FRONTEND=noninteractive
  timeout -k 30 600 sudo apt-get update -qq || log "WARN: apt-get update failed/timed out"
  # Binary packages only. Target libraries mostly come from the Chromium
  # sysroot (use_sysroot=true); these cover host tools (ninja/gperf/
  # pkg-config/bison/flex), gn's pkg-config probes, and the Qt shims.
  timeout -k 30 1200 sudo apt-get install -y -qq --no-install-recommends \
    ninja-build zstd xz-utils gperf pkg-config bison flex yasm \
    clang-format golang-go \
    python3-jinja2 libglib2.0-dev libnss3-dev libatk1.0-dev \
    libatk-bridge2.0-dev libcups2-dev libdrm-dev libxkbcommon-dev \
    libxcomposite-dev libxdamage-dev libxfixes-dev libxrandr-dev \
    libgbm-dev libasound2-dev libpango1.0-dev libcairo2-dev libgtk-3-dev \
    libx11-xcb-dev libxcb1-dev libxss-dev libxtst-dev libxshmfence-dev \
    libxext-dev libxi-dev libva-dev libpulse-dev libudev-dev \
    libusb-1.0-0-dev libkrb5-dev libevent-dev libffi-dev \
    libegl1-mesa-dev libgl1-mesa-dev libgles2-mesa-dev mesa-common-dev \
    qtbase5-dev qt6-base-dev \
    || log "WARN: apt-get install failed/timed out"
  # 158 wrapper docker uses Node 24; enforce >=22 with official binary.
  local node_major=0
  if command -v node >/dev/null 2>&1; then
    node_major="$(node -p 'process.versions.node.split(".")[0]' 2>/dev/null || echo 0)"
  fi
  if [ "${node_major:-0}" -lt 22 ] 2>/dev/null; then
    log "node major ${node_major:-none} < 22; downloading Node 24 binary"
    if timeout -k 30 300 curl -fsSL -o /tmp/node.tar.xz \
         https://nodejs.org/dist/v24.12.0/node-v24.12.0-linux-x64.tar.xz \
       && mkdir -p /tmp/node24 \
       && tar -xJf /tmp/node.tar.xz -C /tmp/node24 --strip-components=1; then
      export PATH="/tmp/node24/bin:$PATH"
    else
      log "WARN: node download failed"
    fi
  fi
  # System typescript/esbuild (wrapper patches point at /usr/bin/tsc and
  # /usr/bin/esbuild; docker image npm -g installs both). Pinned:
  # typescript 7.x changed package layout (no lib/*.d.ts) and breaks
  # tsgo.gni inputs; 6.0.3 has lib/lib.decorators.d.ts.
  if ! command -v tsc >/dev/null 2>&1 || ! command -v esbuild >/dev/null 2>&1; then
    timeout -k 30 600 sudo env PATH="$PATH" npm install -g --no-fund --no-audit \
      typescript@6.0.3 esbuild@0.28.2 || log "WARN: npm install typescript/esbuild failed"
  fi
  if ! command -v tsc >/dev/null 2>&1 || ! command -v esbuild >/dev/null 2>&1; then
    log "tsc/esbuild still missing after npm -g; retrying with --prefix /usr/local"
    timeout -k 30 600 sudo env PATH="$PATH" npm install -g --prefix /usr/local \
      --no-fund --no-audit typescript@6.0.3 esbuild@0.28.2 \
      || log "WARN: npm --prefix /usr/local install failed"
    export PATH="/usr/local/bin:$PATH"
  fi
  log "host tools: node=$(command -v node || echo missing) $(node --version 2>/dev/null) npm=$(command -v npm || echo missing) tsc=$(command -v tsc || echo missing) esbuild=$(command -v esbuild || echo missing) go=$(command -v go || echo missing) clang-format=$(command -v clang-format || echo missing)"
  if command -v tsc >/dev/null 2>&1 && [ ! -e /usr/bin/tsc ]; then
    sudo ln -sf "$(command -v tsc)" /usr/bin/tsc || true
  fi
  if command -v esbuild >/dev/null 2>&1 && [ ! -e /usr/bin/esbuild ]; then
    sudo ln -sf "$(command -v esbuild)" /usr/bin/esbuild || true
  fi
  log_versions
  command -v ninja >/dev/null && command -v zstd >/dev/null \
    && command -v node >/dev/null && command -v gperf >/dev/null \
    && command -v go >/dev/null && command -v tsc >/dev/null \
    && command -v esbuild >/dev/null
}

log_versions() {
  log "system: $(uname -srm) $(lsb_release -ds 2>/dev/null || echo unknown) nproc=$(nproc)"
  log "python3: $(python3 --version 2>&1) ninja: $(ninja --version 2>/dev/null || echo missing) node: $(node --version 2>/dev/null || echo missing) zstd: $(zstd --version 2>/dev/null | head -1) gcc: $(gcc -dumpfullversion 2>/dev/null || echo missing) gh: $(gh --version 2>/dev/null | head -1)"
}

# ------------------------------------------------------------ gh helpers
# Probe a release: prints asset names, or NOTFOUND, or ERROR. Transient
# failures retry; callers must never read ERROR as "no snapshot".
probe_release() {
  local tag="$1" i out err
  for i in 1 2 3 4 5; do
    if out="$(gh api "repos/$REPO/releases/tags/$tag" 2>/tmp/gh-err.txt)"; then
      printf '%s' "$out" | python3 -c \
        'import json,sys; [print(a["name"]) for a in json.load(sys.stdin).get("assets",[])]'
      return 0
    fi
    err="$(cat /tmp/gh-err.txt)"
    case "$err" in
      *"404"*|*"Not Found"*|*"not found"*) echo "NOTFOUND"; return 0 ;;
    esac
    log "probe $tag failed (try $i): $err"
    sleep 20
  done
  echo "ERROR"
}

ensure_release() {
  local i
  for i in 1 2 3 4 5; do
    if gh release view "$1" --repo "$REPO" >/dev/null 2>&1; then return 0; fi
    if gh release create "$1" --repo "$REPO" --title "$2" \
        --notes "internal build relay; delete after use" >/dev/null 2>&1; then
      return 0
    fi
    log "ensure_release $1 failed (try $i); retrying"
    sleep 20
  done
  return 1
}

download_asset() {
  # $1 tag, $2 asset name, $3 dest dir; retries, never guesses
  local i
  for i in 1 2 3 4 5; do
    rm -f "$3/$2"
    if gh release download "$1" --repo "$REPO" --dir "$3" --pattern "$2"; then
      return 0
    fi
    log "download $2 from $1 failed (try $i)"
    sleep 30
  done
  return 1
}

upload_retry() {
  # $1 file, $2 tag, $3 optional extra flag (--clobber)
  local f="$1" tag="$2" extra="${3:-}" i name size
  name="$(basename "$f")"
  size="$(stat -c%s "$f")"
  for i in 1 2 3 4 5; do
    # shellcheck disable=SC2086
    if gh release upload "$tag" --repo "$REPO" $extra "$f"; then return 0; fi
    log "upload of $name failed (attempt $i/5); checking whether it landed"
    # An upload can complete server-side despite a client-side failure;
    # a same-name asset at the exact size counts as success. Otherwise
    # clear the partial asset with --clobber on the next attempt.
    if python3 - "$REPO" "$tag" "$name" "$size" <<'PYEOF'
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

# ------------------------------------------------------------ snapshot I/O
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

restore_base() {
  local assets
  assets="$(probe_release "$STATE_TAG")"
  case "$assets" in
    ERROR) log "ERROR: cannot probe $STATE_TAG; aborting (not fresh)"; exit 1 ;;
    NOTFOUND) log "ERROR: no snapshot release $STATE_TAG; setup must run first"; exit 1 ;;
  esac
  case "$assets" in
    *state.json*) : ;;
    *) log "ERROR: $STATE_TAG has no committed state.json; aborting"; exit 1 ;;
  esac
  rm -rf "$STATE_DL"; mkdir -p "$STATE_DL"
  download_asset "$STATE_TAG" "state.json" "$STATE_DL" \
    || { log "ERROR: state.json download failed; aborting"; exit 1; }
  BASE_LEG="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["leg"])' "$STATE_DL/state.json")" \
    || { log "ERROR: state.json unreadable; aborting"; exit 1; }
  local names n
  names="$(python3 -c 'import json,sys; [print(p["name"]) for p in json.load(open(sys.argv[1]))["parts"]]' "$STATE_DL/state.json")"
  for n in $names; do
    download_asset "$STATE_TAG" "$n" "$STATE_DL" \
      || { log "ERROR: part $n download failed; aborting"; exit 1; }
  done
  python3 - "$STATE_DL" <<'PYEOF' || { log "ERROR: snapshot hash verify failed; aborting"; exit 1; }
import hashlib, json, os, sys
d = sys.argv[1]
st = json.load(open(os.path.join(d, "state.json")))
for p in st["parts"]:
    h = hashlib.sha256()
    with open(os.path.join(d, p["name"]), "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    assert h.hexdigest() == p["sha256"], p["name"]
print("snapshot verified, leg", st["leg"], "progress", st.get("progress"))
PYEOF
  mkdir -p "$UCL"
  local joined="$STATE_DL/.joined"; : > "$joined"
  for n in $names; do cat "$STATE_DL/$n" >> "$joined"; done
  zstd -d -T0 -c "$joined" | tar -xf - -C "$UCL" \
    || { log "ERROR: snapshot extract failed; aborting"; exit 1; }
  rm -rf "$STATE_DL"
  fix_canvas_call
  heal_158_tail_tus
  log "restored snapshot leg $BASE_LEG from $STATE_TAG; disk free $(free_gb) GB"
}

save_snapshot() {
  # $1 leg, $2 progress label. Parts first, state.json last (commit point).
  local leg="$1" progress="$2"
  local parts_dir="$WORK/.parts"
  rm -rf "$parts_dir"; mkdir -p "$parts_dir"
  local prefix="s${START_TS}"
  log "snapshotting build tree (leg $leg, $progress); disk free $(free_gb) GB"
  tar --exclude 'build/download_cache' \
      --exclude 'build/src/crubit/.git' \
      --exclude 'build/src/crubit/target' \
      --exclude 'build/src/rustup/registry' \
      --exclude 'build/src/rustup/git' \
      -cf - -C "$UCL" build \
    | zstd -T0 -3 -q | split -b 1900m -a 3 - "$parts_dir/${prefix}.tar.zst." \
    || return 1
  ls -la "$parts_dir"
  python3 - "$parts_dir" "$leg" "$progress" "$prefix" <<'PYEOF' || return 1
import hashlib, json, os, sys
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
assert parts, "no snapshot parts produced"
json.dump({"leg": leg, "progress": progress, "parts": parts},
          open(os.path.join(d, "state.json"), "w"))
print("state.json:", len(parts), "parts")
PYEOF
  ensure_release "$STATE_TAG" "kernel158 linux build state (internal)" || return 1
  local f
  for f in "$parts_dir"/${prefix}.tar.zst.*; do
    upload_retry "$f" "$STATE_TAG" || return 1
  done
  upload_retry "$parts_dir/state.json" "$STATE_TAG" "--clobber" || return 1
  log "snapshot leg $leg committed to $STATE_TAG"
  # Best-effort removal of superseded parts so the release stays small.
  python3 - "$parts_dir/state.json" "$REPO" "$STATE_TAG" <<'PYEOF' || true
import json, subprocess, sys
keep = {"state.json"} | {p["name"] for p in json.load(open(sys.argv[1]))["parts"]}
repo, tag = sys.argv[2], sys.argv[3]
out = subprocess.run(["gh", "api", "repos/%s/releases/tags/%s" % (repo, tag)],
                     capture_output=True, text=True)
if out.returncode == 0:
    for a in json.loads(out.stdout).get("assets", []):
        if a["name"] not in keep:
            subprocess.run(["gh", "api", "-X", "DELETE",
                            "repos/%s/releases/assets/%s" % (repo, a["id"])],
                           capture_output=True)
PYEOF
  rm -rf "$parts_dir"
}

# ------------------------------------------------------------ toolchain
fix_link() {
  if [ -e "$1" ] && [ ! -e "$2" ]; then
    mkdir -p "$(dirname "$2")"; rm -f "$2"; ln -s "$1" "$2"
    log "repaired symlink $2"
  fi
}

# Re-point host-tool symlinks at this runner (snapshot links may carry
# another runner image's paths). Mirrors shared.sh setup_toolchain links.
host_tool_links() {
  # npm global root depends on which node/npm installed the packages
  # (system, /usr/local prefix retry, or /tmp/node24); search all.
  local npm_root="" cand
  for cand in "$(npm root -g 2>/dev/null || true)" \
              /usr/local/lib/node_modules /usr/lib/node_modules \
              /tmp/node24/lib/node_modules; do
    if [ -n "$cand" ] && [ -d "$cand/esbuild" ]; then npm_root="$cand"; break; fi
  done
  if [ -z "$npm_root" ]; then
    for cand in /usr/local/lib/node_modules /usr/lib/node_modules \
                /tmp/node24/lib/node_modules; do
      if [ -d "$cand/esbuild" ]; then npm_root="$cand"; break; fi
    done
  fi
  log "npm global root for host links: ${npm_root:-none}"
  mkdir -p "$SRC/third_party/node/linux/node-linux-x64/bin"
  ln -sf "$(command -v node)" "$SRC/third_party/node/linux/node-linux-x64/bin/node"
  mkdir -p "$SRC/third_party/gperf/cipd/bin"
  ln -sf "$(command -v gperf)" "$SRC/third_party/gperf/cipd/bin/gperf"
  if command -v go >/dev/null 2>&1; then
    mkdir -p "$SRC/third_party/dawn/tools/golang/linux-amd64/bin"
    ln -sf "$(command -v go)" "$SRC/third_party/dawn/tools/golang/linux-amd64/bin/go"
  fi
  if command -v clang-format >/dev/null 2>&1; then
    mkdir -p "$SRC/buildtools/linux64-format"
    ln -sf "$(command -v clang-format)" "$SRC/buildtools/linux64-format/clang-format"
  fi
  if command -v tsc >/dev/null 2>&1; then
    mkdir -p "$SRC/third_party/typescript/linux-amd64/src/lib"
    ln -sf "$(command -v tsc)" "$SRC/third_party/typescript/linux-amd64/src/lib/tsc"
  fi
  if [ -n "$npm_root" ] && [ -d "$npm_root/esbuild" ]; then
    mkdir -p "$SRC/third_party/devtools-frontend/src/node_modules"
    rm -rf "$SRC/third_party/devtools-frontend/src/node_modules/esbuild"
    ln -s "$npm_root/esbuild" \
      "$SRC/third_party/devtools-frontend/src/node_modules/esbuild"
  fi
  if [ -d "$SRC/crubit" ]; then
    mkdir -p "$SRC/third_party/rust-toolchain/crubit/lib/third_party"
    rm -rf "$SRC/third_party/rust-toolchain/crubit/lib/third_party/crubit"
    ln -s "$SRC/crubit" \
      "$SRC/third_party/rust-toolchain/crubit/lib/third_party/crubit"
  fi
  # Backdate host-tool inputs. tsc/esbuild are npm-installed fresh on
  # every runner and the links above are recreated per job, so their
  # mtimes are always newer than snapshot outputs: every restore
  # re-dirtied ~727 typescript/devtools ACTION edges, the merge job
  # spent its whole compile window redoing them, and net remaining
  # stalled at single digits per round. Pin tool mtimes to the epoch
  # (links and targets) so restored outputs stay clean.
  local tool
  for tool in node gperf go clang-format tsc esbuild; do
    if command -v "$tool" >/dev/null 2>&1; then
      sudo touch -h -d @0 "$(command -v "$tool")" 2>/dev/null || true
      sudo touch -d @0 "$(readlink -f "$(command -v "$tool")")" \
        2>/dev/null || true
    fi
  done
  if [ -n "$npm_root" ]; then
    local pkg
    for pkg in typescript esbuild @esbuild; do
      if [ -d "$npm_root/$pkg" ]; then
        sudo find "$npm_root/$pkg" -exec touch -h -d @0 {} + \
          2>/dev/null || true
      fi
    done
  fi
  touch -h -d @0 \
    "$SRC/third_party/node/linux/node-linux-x64/bin/node" \
    "$SRC/third_party/typescript/linux-amd64/src/lib/tsc" \
    "$SRC/third_party/devtools-frontend/src/node_modules/esbuild" \
    2>/dev/null || true
  log "host tool mtimes backdated to epoch"
}

ensure_toolchain() {
  local rust="$SRC/third_party/rust-toolchain"
  local llvm_bin="$SRC/third_party/llvm-build/Release+Asserts/bin"
  host_tool_links
  if [ -d "$SRC/rustup/bin" ]; then
    export RUSTUP_HOME="$SRC/rustup" CARGO_HOME="$SRC/rustup"
    case ":$PATH:" in *":$SRC/rustup/bin:"*) ;; *) export PATH="$SRC/rustup/bin:$PATH";; esac
  fi
  [ -x "$rust/crubit/bin/cc_bindings_from_rs" ] \
    || { log "ERROR: crubit cc_bindings_from_rs missing (setup must build it)"; return 1; }
  fix_link "$rust/rustc/bin/rustc" "$rust/bin/rustc"
  fix_link "$rust/cargo/bin/cargo" "$rust/bin/cargo"
  fix_link "$rust/rustfmt-preview/bin/rustfmt" "$rust/bin/rustfmt"
  [ -x "$llvm_bin/clang" ] || { log "ERROR: clang missing under $llvm_bin"; return 1; }
  [ -x "$rust/bin/rustc" ] && [ -x "$rust/bin/cargo" ] \
    || { log "ERROR: rust toolchain incomplete"; ls -la "$rust/bin" 2>/dev/null || true; return 1; }
  if [ ! -x "$rust/bin/bindgen" ]; then
    log "bindgen missing; building it (bounded)"
    ( cd "$SRC" && timeout -k 60 1800 ./tools/rust/build_bindgen.py --skip-test ) \
      || return 1
  fi
  [ -x "$rust/bin/bindgen" ] || { log "ERROR: bindgen still missing"; return 1; }
  ls -d "$SRC"/build/linux/debian_*_amd64-sysroot >/dev/null 2>&1 \
    || log "WARN: no debian amd64 sysroot dir found under build/linux"
  log "toolchain OK: clang=$("$llvm_bin/clang" --version 2>/dev/null | head -1) rustc=$("$rust/bin/rustc" --version 2>/dev/null)"
}

remaining_edges() {
  local out
  out="$(cd "$SRC" && timeout -k 30 900 ninja -n -C out/Default chrome chromedriver 2>&1 | tail -5)"
  case "$out" in
    *"no work to do"*) echo 0; return 0 ;;
  esac
  local n
  n="$(printf '%s' "$out" | grep -o '\[[0-9][0-9]*/[0-9][0-9]*\]' | tail -1 | sed 's/.*\///;s/\]//')"
  if [ -z "$n" ]; then
    log "WARN: cannot parse remaining edges; ninja dry-run tail: $out"
    echo -1
  else
    echo "$n"
  fi
}

# Diagnostic: dump the full dry-run dirty list and upload it to the
# shards release so watch rounds can see which edges re-dirty on
# restore (net progress stalled at single digits while ~723 edges
# reappear every round). Non-fatal.
dump_dirty() {
  local label="$1"
  local f="$WORK/dirty-${label}-${ROUND_ID}.txt"
  ( cd "$SRC" && timeout -k 30 900 ninja -n -C out/Default chrome chromedriver ) > "$f" 2>&1 || true
  log "dirty list $label: $(wc -l < "$f" | tr -d ' ') lines"
  ensure_release "$SHARDS_TAG" "kernel158 linux shard outputs (internal)" || true
  upload_retry "$f" "$SHARDS_TAG" "--clobber" || true
}

# Run ninja until budget_end (epoch); sets NINJA_RC / NINJA_TIMED_OUT.
run_ninja_until() {
  local budget_end="$1" logfile="$2"; shift 2
  NINJA_TIMED_OUT=0
  log "ninja $* until $(date -d "@$budget_end" +%H:%M:%S 2>/dev/null || echo "$budget_end")"
  ( cd "$SRC" && exec ninja -k 0 -j4 -C out/Default "$@" ) > "$logfile" 2>&1 &
  local pid=$! tick=0
  while kill -0 "$pid" 2>/dev/null; do
    tick=$((tick + 1))
    if [ $((tick % 15)) = 0 ]; then
      log "progress: $(grep -o '\[[0-9][0-9]*/[0-9][0-9]*\]' "$logfile" 2>/dev/null | tail -1) disk free $(free_gb) GB"
    fi
    if [ "$(now)" -ge "$budget_end" ]; then
      log "time budget reached; stopping ninja"
      NINJA_TIMED_OUT=1
      kill -INT "$pid" 2>/dev/null || true
      local i=0
      while kill -0 "$pid" 2>/dev/null && [ $i -lt 15 ]; do sleep 20; i=$((i + 1)); done
      kill -TERM "$pid" 2>/dev/null || true; sleep 5
      kill -KILL "$pid" 2>/dev/null || true
      break
    fi
    sleep 20
  done
  wait "$pid" 2>/dev/null
  NINJA_RC=$?
  log "ninja rc=$NINJA_RC timed_out=$NINJA_TIMED_OUT progress $(grep -o '\[[0-9][0-9]*/[0-9][0-9]*\]' "$logfile" 2>/dev/null | tail -1 || echo unknown)"
}

# On a real ninja failure (not budget timeout), upload the error context
# to the shards release so the failing TU is visible without auth.
upload_ninja_tail() {
  [ "$NINJA_RC" != 0 ] && [ "$NINJA_TIMED_OUT" = 0 ] || return 0
  local f="$WORK/ninja-fail-$1-${ROUND_ID:-x}.txt"
  { grep -B2 -A8 -i 'error:' "$2" | head -c 100000; echo ---TAIL---; tail -c 50000 "$2"; } > "$f" 2>/dev/null || true
  ensure_release "$SHARDS_TAG" "kernel158 linux shard outputs (internal)" || true
  upload_retry "$f" "$SHARDS_TAG" "--clobber" || true
}

# ------------------------------------------------------------ setup role
run_setup() {
  local assets
  assets="$(probe_release "$STATE_TAG")"
  case "$assets" in
    ERROR)
      log "ERROR: cannot determine whether a snapshot exists; aborting setup gate"
      exit 1 ;;
    *state.json*)
      log "committed snapshot already exists in $STATE_TAG; setup is a no-op"
      return 0 ;;
  esac
  log "no committed snapshot (probe: ${assets:-empty release}); running fresh setup"
  cleanup_disk
  install_deps || { log "ERROR: essential host tools missing"; exit 1; }

  local attempt
  rm -rf "$UCL"
  for attempt in 1 2 3 4 5; do
    if timeout -k 30 600 git clone --depth 1 --branch "$WRAPPER_TAG" \
        "$WRAPPER_REPO" "$UCL"; then break; fi
    log "WARN: wrapper clone failed (attempt $attempt)"
    rm -rf "$UCL"; sleep 30
  done
  [ -d "$UCL" ] || { log "ERROR: wrapper clone failed"; exit 1; }
  # Swap the wrapper's core submodule for our patched tri-rule core.
  rm -rf "$UCL/ungoogled-chromium"
  cp -r "$WORK/kernel158/core" "$UCL/ungoogled-chromium"
  log "core chromium_version: $(cat "$UCL/ungoogled-chromium/chromium_version.txt")"

  cd "$UCL"
  mkdir -p build/download_cache build/src
  log "downloading chromium sources"
  timeout -k 60 3600 ./ungoogled-chromium/utils/downloads.py retrieve \
    -i ungoogled-chromium/downloads.ini -c build/download_cache \
    || { log "ERROR: source retrieve failed"; exit 1; }
  timeout -k 60 3600 ./ungoogled-chromium/utils/downloads.py unpack \
    -i ungoogled-chromium/downloads.ini -c build/download_cache build/src \
    || { log "ERROR: source unpack failed"; exit 1; }
  touch build/src/.downloaded.stamp
  # Crubit sources (shared.sh fetch_sources; rev pinned by wrapper).
  log "cloning crubit $CRUBIT_REV"
  local cattempt
  for cattempt in 1 2 3 4 5; do
    rm -rf build/src/crubit
    if timeout -k 30 900 git clone -q \
         https://chromium.googlesource.com/external/github.com/google/crubit.git \
         build/src/crubit \
       && ( cd build/src/crubit && git checkout -q "$CRUBIT_REV" \
            && rm -f rust-toolchain.toml ); then break; fi
    log "WARN: crubit clone failed (attempt $cattempt)"
    sleep 30
  done
  [ -d build/src/crubit ] || { log "ERROR: crubit clone failed"; exit 1; }
  log "pruning + applying patches (core + portablelinux)"
  timeout -k 60 1800 ./ungoogled-chromium/utils/prune_binaries.py \
    build/src ungoogled-chromium/pruning.list \
    || { log "ERROR: prune_binaries failed"; exit 1; }
  timeout -k 60 1800 ./ungoogled-chromium/utils/patches.py apply \
    build/src ungoogled-chromium/patches patches \
    || { log "ERROR: patches.py apply failed"; exit 1; }
  touch build/src/.patched.stamp
  timeout -k 60 1800 ./ungoogled-chromium/utils/domain_substitution.py apply \
    -r ungoogled-chromium/domain_regex.list \
    -f ungoogled-chromium/domain_substitution.list build/src \
    || { log "ERROR: domain substitution failed"; exit 1; }
  touch build/src/.domsub.stamp

  # Rustup inside the tree (shared.sh install_rustup); the toolchain
  # persists in the snapshot, args.gn points at it. Pinned to 1.99.0:
  # the wrapper's crubit rev (2026-10-14) does not compile on current
  # stable (1.101 removed Attribute::doc_str); 1.99 is its supported era.
  log "installing rustup 1.99.0 + components"
  export RUSTUP_HOME="$SRC/rustup" CARGO_HOME="$SRC/rustup"
  local rattempt
  for rattempt in 1 2 3; do
    if timeout -k 30 1200 bash -c \
         'curl --proto "=https" --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- --no-modify-path -y --default-toolchain 1.99.0' \
       && timeout -k 30 1200 "$SRC/rustup/bin/rustup" component add \
            rust-src rustc-dev llvm-tools rustfmt; then break; fi
    log "WARN: rustup install failed (attempt $rattempt)"
    sleep 30
  done
  local rust_tc="$SRC/rustup/toolchains/1.99.0-x86_64-unknown-linux-gnu"
  [ -x "$rust_tc/bin/rustc" ] || { log "ERROR: rustup 1.99.0 missing"; exit 1; }
  export PATH="$SRC/rustup/bin:$PATH"
  log "rustup rustc: $("$rust_tc/bin/rustc" --version)"

  mkdir -p "$OUT"
  cat ungoogled-chromium/flags.gn flags.linux.gn > "$OUT/args.gn"
  printf 'rust_sysroot_absolute="%s/"\n' "$rust_tc" >> "$OUT/args.gn"
  printf 'rustc_version="%s"\n' \
    "$("$rust_tc/bin/rustc" --version | awk '{print $2}')" >> "$OUT/args.gn"
  printf 'target_cpu = "x64"\nv8_target_cpu = "x64"\n' >> "$OUT/args.gn"
  log "args.gn:"; cat "$OUT/args.gn"

  # Undo domain substitution inside the tool-download scripts so the
  # prebuilt clang/rust/sysroot can actually be fetched (wrapper logic).
  local f
  for f in build/src/build/linux/sysroot_scripts/sysroots.json \
           build/src/tools/clang/scripts/update.py \
           build/src/tools/clang/scripts/build.py; do
    [ -f "$f" ] && sed -i 's/commondatastorage.9oo91eapis.qjz9zk/commondatastorage.googleapis.com/g' "$f"
  done
  for f in build/src/tools/clang/scripts/build.py \
           build/src/tools/rust/build_rust.py \
           build/src/tools/rust/build_bindgen.py; do
    [ -f "$f" ] && sed -i 's/chromium.9oo91esource.qjz9zk/chromium.googlesource.com/g' "$f"
  done
  [ -f build/src/tools/rust/build_rust.py ] && sed -i \
    's/chrome-infra-packages.8pp2p8t.qjz9zk/chrome-infra-packages.appspot.com/g' \
    build/src/tools/rust/build_rust.py

  log "fetching prebuilt rust + clang + sysroot (x86_64)"
  ( cd "$SRC" && timeout -k 60 3600 ./tools/rust/update_rust.py ) \
    || { log "ERROR: update_rust.py failed"; exit 1; }
  ( cd "$SRC" && timeout -k 60 3600 ./tools/clang/scripts/update.py ) \
    || { log "ERROR: clang update.py failed"; exit 1; }
  ( cd "$SRC" && timeout -k 60 3600 ./build/linux/sysroot_scripts/install-sysroot.py --arch=x64 ) \
    || { log "ERROR: install-sysroot.py failed"; exit 1; }

  host_tool_links
  # Build Crubit cc_bindings_from_rs (shared.sh setup_toolchain tail).
  log "building crubit cc_bindings_from_rs"
  ( cd "$SRC/third_party/rust-toolchain/crubit/lib/third_party/crubit" \
    && export CARGO_TARGET_DIR=target \
    && export RUSTFLAGS="${RUSTFLAGS:-} -Clink-args=-Wl,-z,origin -Clink-args=-Wl,-rpath,$rust_tc/lib/rustlib/x86_64-unknown-linux-gnu/lib" \
    && timeout -k 60 2400 cargo build --locked --release \
         -p cc_bindings_from_rs --bin cc_bindings_from_rs \
    && install -Dm755 -t "$SRC/third_party/rust-toolchain/crubit/bin/" \
         target/release/cc_bindings_from_rs ) \
    || { log "ERROR: crubit build failed"; exit 1; }
  "$SRC/third_party/rust-toolchain/crubit/bin/cc_bindings_from_rs" --help \
    >/dev/null 2>&1 || log "WARN: cc_bindings_from_rs --help nonzero"

  local llvm_bin="$SRC/third_party/llvm-build/Release+Asserts/bin"
  export CC="$llvm_bin/clang" CXX="$llvm_bin/clang++"
  export AR="$llvm_bin/llvm-ar" NM="$llvm_bin/llvm-nm" LLVM_BIN="$llvm_bin"
  local resource_dir
  resource_dir="$("$CC" --print-resource-dir)"
  export CXXFLAGS="${CXXFLAGS:-} -resource-dir=$resource_dir -B$llvm_bin"
  export CPPFLAGS="${CPPFLAGS:-} -resource-dir=$resource_dir -B$llvm_bin"
  export CFLAGS="${CFLAGS:-} -resource-dir=$resource_dir -B$llvm_bin"

  ensure_toolchain || { log "ERROR: toolchain incomplete after setup downloads"; exit 1; }

  log "gn bootstrap + gen"
  ( cd "$SRC" && timeout -k 60 1800 ./tools/gn/bootstrap/bootstrap.py \
      -o out/Default/gn --skip-generate-buildfiles ) \
    || { log "ERROR: gn bootstrap failed"; exit 1; }
  ( cd "$SRC" && timeout -k 60 1800 ./out/Default/gn gen out/Default --fail-on-unused-args ) \
    || { log "ERROR: gn gen failed"; exit 1; }
  touch "$UCL/build/.setup-done"
  cd "$WORK"

  local before
  before="$(remaining_edges)"
  log "remaining edges after gn gen: $before"
  [ "$before" != "-1" ] || { log "ERROR: ninja dry-run failed after gn gen"; exit 1; }

  # Short compile to prove the tree builds before snapshotting it.
  local budget_end=$(( $(now) + 12 * 60 ))
  local hard_end=$((DEADLINE_TS - 2700))
  [ "$budget_end" -gt "$hard_end" ] && budget_end="$hard_end"
  if [ "$budget_end" -gt "$(now)" ]; then
    run_ninja_until "$budget_end" "$WORK/setup-ninja-log.txt" chrome chromedriver
    if [ "$NINJA_TIMED_OUT" = 0 ] && [ "$NINJA_RC" != 0 ]; then
      log "ERROR: short compile failed early; FAILED context + tail:"
      grep -B5 -A25 'FAILED:' "$WORK/setup-ninja-log.txt" | head -120 || true
      tail -40 "$WORK/setup-ninja-log.txt"
      exit 1
    fi
    if ! grep -q '\[[0-9][0-9]*/' "$WORK/setup-ninja-log.txt"; then
      log "ERROR: short compile made no progress; tail:"
      tail -80 "$WORK/setup-ninja-log.txt"
      exit 1
    fi
  else
    log "WARN: no time left for short compile; snapshotting gn-gen tree only"
  fi
  local after_short
  after_short="$(remaining_edges)"
  save_snapshot 1 "setup remaining $after_short" \
    || { log "ERROR: setup snapshot failed"; exit 1; }
  log "setup complete; shard jobs of this run take it from here"
}

# ------------------------------------------------------------ shard role
run_shard() {
  cleanup_disk
  install_deps || log "WARN: some host tools missing; continuing to toolchain check"
  restore_base
  ensure_toolchain || exit 1
  python3 linux/shard.py plan "$OUT" "$SHARD_INDEX" "$NSHARDS" "$WORK/plan.json" || exit 1
  # An empty plan while ninja still has work means the partitioner is
  # broken; fail loudly instead of uploading an empty shard tarball.
  local planned remaining_now
  planned="$(python3 -c 'import json; print(json.load(open("'"$WORK"'/plan.json"))["remaining_edges_approx"])')"
  if [ "$planned" = 0 ]; then
    remaining_now="$(remaining_edges)"
    if [ "$remaining_now" != 0 ]; then
      log "ERROR: plan found 0 dirty edges but ninja reports $remaining_now remaining"
      exit 1
    fi
    log "plan and ninja agree: nothing left to compile"
  fi
  python3 linux/shard.py manifest "$OUT" "$WORK/manifest.json" || exit 1
  run_ninja_until $((DEADLINE_TS - SNAP_RESERVE)) \
    "$WORK/shard-ninja-log.txt" shard_target
  upload_ninja_tail "shard$SHARD_INDEX" "$WORK/shard-ninja-log.txt"
  if [ "$NINJA_TIMED_OUT" = 0 ] && [ "$NINJA_RC" != 0 ] \
      && ! grep -q '\[[0-9][0-9]*/' "$WORK/shard-ninja-log.txt"; then
    log "ERROR: ninja failed immediately; tail:"
    tail -50 "$WORK/shard-ninja-log.txt"
    exit 1
  fi
  local prog
  prog="$(grep -o '\[[0-9][0-9]*/[0-9][0-9]*\]' "$WORK/shard-ninja-log.txt" | tail -1 || echo unknown)"
  python3 linux/shard.py diff "$OUT" "$WORK/manifest.json" "$WORK/changed.txt" || exit 1
  local changed_count
  changed_count="$(wc -l < "$WORK/changed.txt" | tr -d ' ')"
  local pkg="$WORK/shard-pkg"
  rm -rf "$pkg"; mkdir -p "$pkg/files"
  if [ "$changed_count" -gt 0 ]; then
    ( cd "$OUT" && tar -cf - -T "$WORK/changed.txt" ) | tar -xf - -C "$pkg/files" \
      || { log "ERROR: packaging changed files failed"; exit 1; }
  fi
  sync 2>/dev/null || true
  cp "$OUT/.ninja_log" "$pkg/ninja_log" 2>/dev/null || true
  cp "$OUT/.ninja_deps" "$pkg/ninja_deps" 2>/dev/null || true
  local log_sz deps_sz
  log_sz="$(stat -c%s "$pkg/ninja_log" 2>/dev/null || echo missing)"
  deps_sz="$(stat -c%s "$pkg/ninja_deps" 2>/dev/null || echo missing)"
  log "shard $SHARD_INDEX ninja_log=$log_sz ninja_deps=$deps_sz changed=$changed_count"
  if [ "$log_sz" = 0 ] || [ "$log_sz" = missing ] \
      || [ "$deps_sz" = 0 ] || [ "$deps_sz" = missing ]; then
    echo "::warning::shard $SHARD_INDEX empty/missing ninja state (log=$log_sz deps=$deps_sz)"
  fi
  cp "$WORK/plan.json" "$pkg/plan.json"
  python3 - "$pkg/shard-result.json" "$SHARD_INDEX" "$BASE_LEG" "$prog" "$changed_count" <<'PYEOF'
import json, sys
json.dump({"shard": int(sys.argv[2]), "base_leg": int(sys.argv[3]),
           "progress": sys.argv[4], "changed_files": int(sys.argv[5])},
          open(sys.argv[1], "w"))
PYEOF
  local asset="shard-${ROUND_ID}-${SHARD_INDEX}.tar.zst"
  tar -cf - -C "$pkg" . | zstd -T0 -3 -q > "$WORK/$asset" || exit 1
  ls -la "$WORK/$asset"
  ensure_release "$SHARDS_TAG" "kernel158 linux shard outputs (internal)" || exit 1
  upload_retry "$WORK/$asset" "$SHARDS_TAG" "--clobber" || exit 1
  cp "$pkg/shard-result.json" "$WORK/shard-result.json"
  log "shard $SHARD_INDEX done: $changed_count changed files as $asset"
}

# ------------------------------------------------------------ package
run_package() {
  log "package phase"
  local stage="$WORK/pkg-stage"
  local dirname="fingerprint-chromium-158.0.8127.107-linux-x64"
  rm -rf "$stage"; mkdir -p "$stage/$dirname"
  local files="chrome chrome_100_percent.pak chrome_200_percent.pak
    chrome_crashpad_handler chromedriver chrome-wrapper icudtl.dat
    libEGL.so libGLESv2.so libqt5_shim.so libqt6_shim.so
    libvk_swiftshader.so libvulkan.so.1 locales product_logo_48.png
    resources.pak v8_context_snapshot.bin vk_swiftshader_icd.json
    xdg-mime xdg-settings"
  local f
  for f in $files; do
    if [ -e "$OUT/$f" ]; then
      cp -r "$OUT/$f" "$stage/$dirname/"
    else
      log "WARN: package file missing, skipping: $f"
    fi
  done
  [ -x "$stage/$dirname/chrome" ] || { log "ERROR: chrome missing from package"; exit 1; }
  [ -x "$stage/$dirname/chromedriver" ] || { log "ERROR: chromedriver missing from package"; exit 1; }
  chmod +x "$stage/$dirname/chrome" "$stage/$dirname/chromedriver" \
    "$stage/$dirname/chrome_crashpad_handler" 2>/dev/null || true
  tar -cf - -C "$stage" "$dirname" | xz -T0 -6 > "$WORK/$RESULT_FILE" \
    || { log "ERROR: tar.xz packaging failed"; exit 1; }
  ls -la "$WORK/$RESULT_FILE"
  python3 - "$WORK/$RESULT_FILE" "$WORK/result.json" <<'PYEOF'
import hashlib, json, os, sys
fp = sys.argv[1]
h = hashlib.sha256()
with open(fp, "rb") as f:
    for chunk in iter(lambda: f.read(1 << 20), b""):
        h.update(chunk)
json.dump({"file": os.path.basename(fp), "sha256": h.hexdigest(),
           "size": os.path.getsize(fp)}, open(sys.argv[2], "w"))
print(open(sys.argv[2]).read())
PYEOF
  ensure_release "$RESULT_TAG" "fingerprint-chromium 150 tri-rule linux x64" || exit 1
  upload_retry "$WORK/$RESULT_FILE" "$RESULT_TAG" "--clobber" || exit 1
  upload_retry "$WORK/result.json" "$RESULT_TAG" "--clobber" || exit 1
  log "result published to $RESULT_TAG"
}

# ------------------------------------------------------------ merge role
run_merge() {
  cleanup_disk
  install_deps || log "WARN: some host tools missing; continuing to toolchain check"
  restore_base
  ensure_toolchain || exit 1
  if [ "$BASE_LEG" -ge "$MAX_LEG" ]; then
    log "ERROR: base leg $BASE_LEG reached MAX_LEG $MAX_LEG; stopping relay"
    exit 1
  fi
  local before
  before="$(remaining_edges)"
  log "remaining edges before merge: $before"
  dump_dirty before
  [ "$before" != "-1" ] || { log "ERROR: cannot measure remaining edges"; exit 1; }

  local dl="$WORK/.shard-dl"
  rm -rf "$dl"; mkdir -p "$dl"
  local present="" n asset
  for n in 0 1 2 3; do
    asset="shard-${ROUND_ID}-${n}.tar.zst"
    if ! download_asset "$SHARDS_TAG" "$asset" "$dl"; then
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
    rm -f "$dl/$asset"
    present="$present $n"
    log "shard $n result: $(cat "$dl/s$n/shard-result.json" 2>/dev/null || echo unknown)"
  done
  local present_count
  present_count="$(echo $present | wc -w | tr -d ' ')"
  log "shards present:$present ($present_count/4)"
  if [ "$present_count" -lt 2 ]; then
    log "ERROR: only $present_count shard(s) present; aborting, snapshot untouched"
    exit 1
  fi
  for n in $present; do
    if [ -d "$dl/s$n/files" ]; then
      ( cd "$dl/s$n/files" && tar -cf - . ) | tar -xf - -C "$OUT" \
        || { log "ERROR: overlay of shard $n failed"; exit 1; }
    fi
  done
  local log_args="" deps_args=""
  for n in $present; do
    log_args="$log_args $dl/s$n/ninja_log"
    deps_args="$deps_args $dl/s$n/ninja_deps"
  done
  # shellcheck disable=SC2086
  python3 linux/shard.py merge-log "$OUT/.ninja_log" $log_args || exit 1
  # shellcheck disable=SC2086
  python3 linux/shard.py merge-deps "$OUT/.ninja_deps" $deps_args || exit 1
  rm -rf "$dl"

  local after
  after="$(remaining_edges)"
  log "remaining edges after merge: $after (before: $before)"

  # Tail phase: shards only compile .o edges while plenty remain, so
  # link/package edges are the merge job's own work; it also spends any
  # leftover budget compiling, which keeps late rounds productive.
  if [ "$after" != 0 ] && [ "$(now)" -lt $((DEADLINE_TS - SNAP_RESERVE)) ]; then
    run_ninja_until $((DEADLINE_TS - SNAP_RESERVE)) \
      "$WORK/merge-ninja-log.txt" chrome chromedriver
    upload_ninja_tail merge "$WORK/merge-ninja-log.txt"
    if [ "$NINJA_TIMED_OUT" = 0 ] && [ "$NINJA_RC" != 0 ] \
        && ! grep -q '\[[0-9][0-9]*/' "$WORK/merge-ninja-log.txt"; then
      log "ERROR: merge compile failed immediately; tail:"
      tail -50 "$WORK/merge-ninja-log.txt"
      exit 1
    fi
    after="$(remaining_edges)"
    log "remaining edges after merge compile: $after (before: $before)"
  fi
  [ "$after" != "-1" ] || { log "ERROR: cannot measure remaining after merge"; exit 1; }

  python3 - "$WORK/merge-result.json" "$MODE" "$BASE_LEG" "$before" "$after" "$present" <<'PYEOF'
import json, sys
json.dump({"mode": sys.argv[2], "base_leg": int(sys.argv[3]),
           "remaining_before": int(sys.argv[4]),
           "remaining_after": int(sys.argv[5]),
           "reduction": int(sys.argv[4]) - int(sys.argv[5]),
           "shards_present": [int(x) for x in sys.argv[6].split()]},
          open(sys.argv[1], "w"))
PYEOF
  dump_dirty after
  cat "$WORK/merge-result.json"; echo
  echo "::notice::merge remaining before=$before after=$after reduction=$((before - after))"
  ensure_release "$SHARDS_TAG" "kernel158 linux shard outputs (internal)" || true
  cp "$WORK/merge-result.json" "$WORK/merge-result-${ROUND_ID}.json"
  upload_retry "$WORK/merge-result-${ROUND_ID}.json" "$SHARDS_TAG" "--clobber" || true

  if [ "$after" != 0 ] \
     && { [ "$after" -ge "$before" ] \
          || { [ "$before" -ge 50 ] && [ $((before - after)) -lt 50 ]; }; }; then
    log "ERROR: merge gate FAILED (reduction $((before - after))); discarding, snapshot untouched"
    echo "::error::merge gate FAILED before=$before after=$after reduction=$((before - after))"
    exit 1
  fi
  log "merge gate passed: reduced remaining by $((before - after)) edges"

  if [ "$after" = 0 ]; then
    run_package
    log "BUILD COMPLETE via shards"
    return 0
  fi
  save_snapshot $((BASE_LEG + 1)) "shard-merge remaining $after" \
    || { log "ERROR: snapshot failed"; exit 1; }
  log "triggering next production round"
  local i
  for i in 1 2 3 4 5; do
    if gh workflow run kernel158-linux.yml --repo "$REPO" \
        --ref kernel158-linux -f mode=production; then
      log "next round dispatched"
      return 0
    fi
    log "dispatch failed (try $i); retrying"
    sleep 30
  done
  log "ERROR: snapshot saved but next-round dispatch failed; retrigger manually"
  exit 1
}

log "role=$ROLE mode=$MODE round=$ROUND_ID shard=$SHARD_INDEX repo=$REPO"
log_versions
case "$ROLE" in
  setup) run_setup ;;
  shard) run_shard ;;
  merge) run_merge ;;
  *) log "ERROR: unknown ROLE $ROLE"; exit 1 ;;
esac
