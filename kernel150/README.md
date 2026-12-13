# Patched fingerprint-chromium 150 (dual-rule) — personal build

Self-built Chromium 150.0.7871.186 kernel for CilantroTab.

## Why self-built
Upstream adryfish/fingerprint-chromium 150 binaries crash the renderer on
canvas/WebGL pixel readback with canvas spoofing enabled (issues #112/#104/
#114/#115), and the 150 patch source is not yet published (delayed-release
policy). This build ports the published 148 fingerprint patch set onto
ungoogled-chromium 150.0.7871.186-1, with two changes:

1. **Dual GPU seed-mapping rules.** `--fingerprint-gpu-rule=148` selects the
   legacy 148 Windows WebGL config table (old profiles keep their hardware
   identity); default/`150` selects the native 150 table. Index formula is
   `seed % 13` in both. The 150 table's renderer strings and slot order were
   measured from the upstream 150 binary (verified 1439/1439 seeds);
   non-string WebGL parameters are cloned from same-vendor 148 templates
   until upstream publishes the 150 source. macOS table is unchanged.
   hardwareConcurrency / deviceMemory / audio algorithms are identical in
   148 and 150 (verified per-seed), so they are shared by both rules.
2. **Canvas readback crash fix.** `readPixels` shuffling now only runs for
   the exact RGBA/UNSIGNED_BYTE layout (assuming RGBA8888 for narrower
   formats wrote out of bounds), and `ShuffleSubchannelColorData` gained
   bounds guards. Canvas spoofing stays on.

## Layout
- `core/` — ungoogled-chromium 150.0.7871.186-1 + fingerprint patches
  (`core/patches/extra/fingerprint/`, appended to `core/patches/series`).
- Build: `.github/workflows/kernel150-intel.yml` + `intel/relay.sh`
  (checkpointed relay on macos-26-intel; state in `build-state-150`
  release, result in `kernel150-result`).

Personal use; not distributed.
