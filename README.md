# <img src="assets/icon.png" width="42" alt="CilantroTab logo"> CilantroTab

English | [简体中文](README.zh-CN.md)

A local multi-environment fingerprint browser client with **native support for modern encrypted proxy protocols such as VLESS, AnyTLS and Hysteria2** — paste a share link, and each environment gets its own proxy exit, no separate proxy client in between. Each environment gets its own browser profile directory and fingerprint parameters. The management UI is a desktop window (WebView2 hosting a local page) — no server required.

**Not just for humans — for AI agents too.** CilantroTab exposes a complete local API and CDP debugging access: an agent reads the API documentation once, then creates and starts profiles and takes over pages on its own — all you do is flip one switch in the sidebar.

<details>
<summary><h2>✨ Features</h2></summary>

- **Native encrypted protocols** — powered by sing-box: VLESS (incl. REALITY), AnyTLS, Hysteria2, TUIC, VMess, Trojan, Shadowsocks and more, pasted straight from share links, one independent exit per environment. Unlike most fingerprint browsers, which only accept HTTP / SOCKS5 and force you to convert nodes into local ports in a separate proxy client first
- **AI agent access** — the local API covers every profile operation: create, read, update, delete, start / stop, batch delete, export / import. Each profile's CDP debug port is fixed per profile, so Playwright, Puppeteer and similar tools can connect directly and drive pages. The API documentation lives inside the client for the agent to read, and a `SKILL.md` guide is included — drop it into an agent's skills directory and it knows how to use CilantroTab. The API has a master switch plus token authentication: off by default, so nothing can call it; once on, requests without the token are rejected
- **Profile numbers** — every profile gets a permanent, never-reused number at creation (delete all 100, the next one is still 101). The list, search (type `3` or `#3` for an exact match), the quit dialog and the API all address profiles by number — just tell your agent "open profile 3"
- **Protocol & exit probing** — saving a profile automatically probes its proxy: protocol type, whether it is encrypted, exit IP and geography, shown right in the profile list. When several profiles share one proxy link, or measure the same exit IP, you get a warning — no more silent multi-account collisions (advisory only, never blocking)
- **Profile health check** — every profile is checked on four points: exit drift (only a country change warns — an IP change alone is normal), timezone / language alignment with the exit, a measured WebRTC leak test, and fingerprint signal set collisions with other profiles. The verdict shows as a status dot plus one short line on the profile card — advisory only, never blocks a start, no dialogs
- **Fingerprint isolation** — built on a self-compiled Chromium 150 fingerprint kernel (SHA256-verified). Each environment derives an independent fingerprint from its seed — Canvas, audio, WebGL and other fingerprint signals all differ between environments, and stay stable across launches of the same environment. Existing environments keep their hardware identity across the kernel upgrade; new ones start on 150 directly
- **Follow proxy** — language and timezone can follow the proxy exit with one toggle: on save, the app dials through the proxy, resolves the exit's geography and aligns both automatically — no more "IP in Los Angeles, timezone in New York"
- **Fingerprint controls** — hardware-noise toggles (WebGL / Canvas / AudioContext / ClientRects / fonts), CPU core count, hardware acceleration, Do Not Track, and a WebRTC policy that can disable non-proxied UDP to prevent real-IP leaks
- **Environment management** — batch open/delete, groups and tags picked from searchable dropdowns (tags carry colors), favorites; environments export to `.cttap` packages (config-only or full migration with login state) and import on another machine — exit probe results travel with the package, so the new machine does not need to re-measure
- **Updates** — the app, kernel and sing-box check official GitHub Releases only, notify-only, never forced. Kernel updates follow our own manifest and no longer prompt for the upstream build; manually downloading and importing any kernel version still works

Kernel downloads (manual import of any version is unrestricted):
- Patched 150 (recommended): fixes Canvas crash and noise → [CilantroTab-Kernel](https://github.com/CilantroPU/CilantroTab-Kernel/releases/tag/150.0.7871.186)
- Upstream 148: original stable build by adryfish, manual import supported → [148.0.7778.215](https://github.com/adryfish/fingerprint-chromium/releases/tag/148.0.7778.215)
- Upstream 150: original build has a Canvas crash; not recommended, for testing only → [150.0.7871.186](https://github.com/adryfish/fingerprint-chromium/releases/tag/150.0.7871.186)

</details>

<details>
<summary><h2>🔌 Supported protocols</h2></summary>

| Protocol | Share link | Notes |
|---|---|---|
| VLESS | `vless://` | REALITY and xtls-rprx-vision supported |
| AnyTLS | `anytls://` | |
| Hysteria2 | `hysteria2://` / `hy2://` | |
| TUIC | `tuic://` | |
| VMess | `vmess://` | |
| Trojan | `trojan://` | |
| Shadowsocks | `ss://` | |
| SOCKS5 / SOCKS4 | `socks5://` / `socks4://` | |
| HTTP / HTTPS | `http://` / `https://` | |

Paste any share link into an environment and it just works — each environment runs through its own sing-box exit with automatically assigned local ports, no manual port mapping.

</details>

<details>
<summary><h2>🤖 A local agent takes over the fingerprint browser</h2></summary>

Connecting an agent to CilantroTab:

1. Turn on the **Enable API** switch in the sidebar's "Local API (Agent access)" block, and give the token to your agent;
2. Have the agent read the API documentation at `http://127.0.0.1:60606/apidocs.en.html` (or open "API docs" inside the client) — endpoints, token usage and CDP wiring are all in there; or drop the repo's `agent-skill/SKILL.md` into its skills directory;
3. The agent can then address profiles by number and take over pages via CDP:

```
POST /api/taps/3/start          → Start profile #3; the response carries cdp.ws
GET  /api/taps/3                → Profile detail: exit, fingerprint, CDP address
POST /api/taps/3/stop           → Stop the profile
```

**The API manages profiles (create, start, stop, edit); CDP manages pages (click, type, read).** The interface binds 127.0.0.1 only; with the switch off or a wrong token, calls are rejected.

Full API documentation: [docs/API.en.md](docs/API.en.md)

</details>

<details>
<summary><h2>🔒 Privacy & your nodes</h2></summary>

- **Your proxy links stay local**: stored in the local data directory, never sent to any server — this project has no server and no account system
- **Local API off by default**: when on, a token is required and it listens on 127.0.0.1 only; the console itself uses a separate internal credential, independent of the token given to agents
- **Zero telemetry**: nothing is collected or reported. The app's only outbound requests are update checks and downloads from official GitHub Releases (SHA256-verified), and — when Follow proxy is on — a geo lookup made through your own proxy
- **Open source, verifiable**: all code is public; audit it or build it yourself instead of taking the author's word for it
- **Caution**: exported `.cttap` packages contain your proxy links (full packages also contain login state) — treat them like passwords and don't share them publicly

</details>

<details>
<summary><h2>🖥 Screenshots</h2></summary>

**Profile list** — every profile shows its number, proxy protocol, exit geography and health status at a glance; groups, tags and favorites keep large collections organized:

![Profile list](docs/images/ui-list-en.png)

**Edit profile** — paste a share link and the exit is probed automatically; language and timezone can follow the proxy, and fingerprint controls (hardware noise, CPU cores, hardware acceleration, WebRTC policy) live in the same dialog:

![Edit profile](docs/images/ui-edit-en.png)

**Profile health check** — exit drift, timezone / language alignment, a measured WebRTC leak test and fingerprint collisions, summarized on the profile card:

![Profile health check](docs/images/ui-health-en.png)

</details>

<details>
<summary><h2>📊 Field test</h2></summary>

A macOS profile with a London exit and "follow proxy" enabled — language and timezone auto-aligned to the exit (en-GB / Europe/London). You can run the same checks on your own profiles with the links below.

**[BrowserScan](https://www.browserscan.net/)** — fingerprint authenticity **100%**, not detected as a proxy, not flagged as a bot; browser, platform, language and timezone all consistent with the exit:

![BrowserScan result](docs/images/browserscan-100-en.png)

**[who.1ms.dog](https://who.1ms.dog/)** — in the "seeming to be elsewhere" view, the only two findings are round-trip latency and the TCP connection fingerprint, both inherent to using a proxy exit and not something any browser can change; no environment-tampering finding. In the "privacy only" view it grades **A**, with a stable trackable fingerprint being the only item — exactly what a fingerprint browser is supposed to provide (one stable identity per profile):

| Seeming to be elsewhere | Privacy only |
|---|---|
| ![who.1ms.dog disguise check](docs/images/who-disguise-en.png) | ![who.1ms.dog privacy check](docs/images/who-privacy-en.png) |

> Note: geolocation databases disagree on some exit IPs. Follow-proxy uses the database the app queries; if a checker site you use locates the exit differently, turn follow off for that field and set the timezone manually.

</details>

<details>
<summary><h2>🛠 Build from source</h2></summary>

The app is written in Rust (Tauri 2). You need [Rust](https://rustup.rs/) (stable), Node.js 20, and the Tauri CLI:

```
npm i -g @tauri-apps/cli@^2
```

**Windows** — also needs the Visual Studio 2022 Build Tools ("Desktop development with C++" workload) and the WebView2 runtime (preinstalled on current Windows 10/11):

```
cd crates\ct-app
tauri build
```

Output: the NSIS installer and the app exe under `target\release\bundle\`. For a portable copy, place `resources\web`, `resources\kernel.json` and `resources\persona_catalog.json` next to the exe and add an empty `portable.txt`.

**macOS** — Apple Silicon and Intel are both supported, with a separate `.dmg` per architecture (`macos-arm64` for Apple Silicon, `macos-x64` for Intel). Building from source also needs the Xcode Command Line Tools (`xcode-select --install`); each architecture builds natively:

```
cd crates/ct-app
tauri build
```

Output: the app and a `.dmg` under `target/release/bundle/`. The fingerprint kernel matching your architecture is downloaded on first run (SHA256-verified); a kernel package can also be imported manually at any time.

**Linux** — on Debian/Ubuntu, install the Tauri system libraries first:

```
sudo apt install libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev librsvg2-dev libsoup-3.0-dev patchelf
cd crates/ct-app
tauri build
```

Add `--no-bundle` to build just the binary, then assemble a portable copy the same way as on Windows.

**GitHub Actions**: the official Windows, Linux and macOS builds can also be run manually from the Actions tab (`build-windows` / `build-linux` / `build-macos`); a manual Windows run attaches its output to the matching release.

> Builds are unsigned; Windows SmartScreen may warn on first run — choose "More info → Run anyway". On macOS, open the app the first time with right-click → Open; on macOS 15 and later, if Gatekeeper still blocks it, go to System Settings → Privacy & Security and choose "Open Anyway".

</details>

<details>
<summary><h2>📁 Project structure</h2></summary>

| Directory | Purpose |
|---|---|
| `crates/` | Current source (Rust): the backend service and the Tauri desktop shell |
| `app/` | Archived Python implementation (before v1.1.2), kept for reference |
| `agent-skill/` | The agent access guide (SKILL.md) |
| `assets/` | App icons (icon.ico / icon.png) |
| `build/` | Legacy build scripts of the archived Python version |
| `docs/` | Documentation and assets (API docs, images) |
| `scripts/` | Maintenance scripts (the repository-views chart generator) |
| `tests/` | Core logic self-tests: `python tests/test_core.py` |
| `.github/` | GitHub Actions workflows for cloud builds |

</details>

## Acknowledgements

CilantroTab builds on these two excellent open-source projects:

- [fingerprint-chromium](https://github.com/adryfish/fingerprint-chromium) — the fingerprint-resistant Chromium kernel every environment runs
- [sing-box](https://github.com/SagerNet/sing-box) — the proxy core behind the per-environment exits

Sincere thanks to their authors and maintainers!

---

<a href="https://github.com/CilantroPU/CilantroTab/graphs/traffic">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/views-chart-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="docs/views-chart.svg">
    <img alt="Repository views chart" src="docs/views-chart.svg">
  </picture>
</a>

![Visitor count](https://komarev.com/ghpvc/?username=CilantroPU&style=flat-square)

[GPL-3.0](LICENSE)
