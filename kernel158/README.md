# Patched fingerprint-chromium 158 (tri-rule) — personal build

Self-built Chromium 158.0.8127.107 kernel for CilantroTab.
Base: ungoogled-chromium 158.0.8127.107-1 core with fingerprint patches
000-025 in `core/patches/extra/fingerprint/` (series: 132 entries).
GPU rule switch `--fingerprint-gpu-rule=148|150|158` (default 158):
148/150 keep legacy environment hardware identity, 158 is the native
table for new environments.

- `core/` — ungoogled-chromium 158.0.8127.107-1 + fingerprint patches
- Build (Windows): `.github/workflows/kernel158-win.yml` + `win/shard.sh`
  (4-way sharded relay; state in `build-state-158-win` release,
  result in `kernel158-result-win`).
- Build (Linux): `.github/workflows/kernel158-linux.yml` + `linux/shard.sh`
  (state in `build-state-158-linux`, result in `kernel158-result-linux`).
