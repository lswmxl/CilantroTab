# <img src="assets/icon.png" width="42" alt="CilantroTab logo"> CilantroTab

[English](README.md) | 简体中文

本地多环境指纹浏览器客户端。**原生支持 VLESS、AnyTLS、Hysteria2 等现代加密协议**——粘贴一条分享链接，即可为每个环境配置独立代理出口，无需另开代理软件中转。每个环境独立的浏览器数据目录与指纹参数，管理界面是桌面窗口（WebView2 承载本地页面），不依赖任何服务器。

**不止给人用——也给 AI Agent 用。** CilantroTab 开放完整的本地 API 与 CDP 调试接入：Agent 读一遍接口文档，就能自己创建、启动环境并接管页面操作，而你只需要在侧栏打开一个开关。

<details>
<summary><h2>✨ 特性</h2></summary>

- **加密协议原生支持**：内置 sing-box 驱动，VLESS（含 REALITY）、AnyTLS、Hysteria2、TUIC、VMess、Trojan、Shadowsocks 等现代加密协议可直接粘贴分享链接使用，每个环境独立出口、互不干扰。不像常见指纹浏览器只认 HTTP / SOCKS5——用节点还要先在代理软件里转成本地端口，再逐个环境填
- **AI Agent 直连**：本地 API 开放全部环境操作——增删改查、启动 / 停止、批量删除、导出 / 导入；环境的 CDP 调试端口按环境固定，Playwright、Puppeteer 等工具可直接连接接管页面。接口文档就在客户端里，Agent 打开即读；另附 `SKILL.md` 说明书，放进 Agent 的技能目录即会使用。API 带总开关与令牌鉴权：默认关闭，不用时谁也调不动；开启后无令牌一律拒绝
- **环境编号**：每个环境在创建时领一个永不重复的编号（删光 100 个，下一个仍是 101），列表、搜索（输 `3` 或 `#3` 精确命中）、关闭提醒、API 调用都认编号——跟 Agent 说「打开 3 号环境」就行
- **协议与出口检测**：保存环境时自动检测代理——协议类型、是否加密、出口 IP 与地理位置，直接标在环境列表上；多个环境共用同一条代理、或测出同一出口 IP 时自动提醒，避免多开撞车而不自知（只提醒，不拦你）
- **环境体检**：每个环境自动查四项——出口漂移（只看国家变化，IP 变了不报警）、时区 / 语言与出口是否一致、WebRTC 实测泄漏、指纹信号组合与其它环境是否撞车；结果以状态点加卡片上一行短结论呈现，只提醒、不拦截启动、不弹窗
- **指纹隔离**：基于自编译 Chromium 150 指纹内核（SHA256 校验），每个环境按种子派生独立指纹——Canvas、音频、WebGL 等指纹信号互不相同，同环境多次打开保持稳定。老环境升级内核不换硬件身份，新环境一步到位
- **跟随代理**：语言、时区可一键跟随代理出口——保存时真实连接代理解析出口地理并自动对齐，避免「IP 在洛杉矶、时区在纽约」这类不一致
- **指纹防护设置**：硬件噪音开关（WebGL / Canvas / AudioContext / ClientRects / 字体）、CPU 核数、硬件加速、Do Not Track、WebRTC 策略（可禁用非代理 UDP，防真实 IP 泄露）
- **环境管理**：批量打开 / 删除、分组与标签下拉点选（标签带颜色）、收藏；环境可导出为 `.cttap` 包（配置或含登录态的完整迁移）在另一台机器导入，出口检测结果随包迁移、新机器免重测
- **更新**：客户端、内核与 sing-box 只查官方 GitHub Releases，只提示、不强更；内核更新走自家清单，不再提示上游原版，手动下载导入任意版本不受影响

内核下载（手动导入任意版本不受限制）：
- 补丁版 150（推荐）：修复 Canvas 崩溃与噪声 → [CilantroTab-Kernel](https://github.com/CilantroPU/CilantroTab-Kernel/releases/tag/150.0.7871.186)
- 上游 148：adryfish 原版稳定版，可手动导入 → [148.0.7778.215](https://github.com/adryfish/fingerprint-chromium/releases/tag/148.0.7778.215)
- 上游 150：原版有 Canvas 崩溃，不推荐，仅供自行测试 → [150.0.7871.186](https://github.com/adryfish/fingerprint-chromium/releases/tag/150.0.7871.186)

</details>

<details>
<summary><h2>🔌 支持的协议</h2></summary>

| 协议 | 分享链接 | 说明 |
| --- | --- | --- |
| VLESS | `vless://` | 支持 REALITY、xtls-rprx-vision |
| AnyTLS | `anytls://` |  |
| Hysteria2 | `hysteria2://` / `hy2://` |  |
| TUIC | `tuic://` |  |
| VMess | `vmess://` |  |
| Trojan | `trojan://` |  |
| Shadowsocks | `ss://` |  |
| SOCKS5 / SOCKS4 | `socks5://` / `socks4://` |  |
| HTTP / HTTPS | `http://` / `https://` |  |

在环境里粘贴任意一条链接即可使用；每个环境走自己的 sing-box 出口，本地端口自动分配，不用手动映射。

</details>

<details>
<summary><h2>🤖 本地 Agent 接管指纹浏览器</h2></summary>

Agent 接入 CilantroTab：

1. 在客户端侧栏「本地 API（Agent 接入）」打开**启用 API**开关，把令牌给你的 Agent；
2. 让 Agent 读接口文档 `http://127.0.0.1:60606/apidocs.html`（客户端里点「接口文档」也能打开）——接口、令牌用法、CDP 接法都写在里面；或者把仓库里的 `agent-skill/SKILL.md` 放进它的技能目录；
3. Agent 即可按编号调用环境，并通过 CDP 接管页面：

```
POST /api/taps/3/start          → 启动 3 号环境，返回里带 cdp.ws
GET  /api/taps/3                → 环境详情：出口、指纹、CDP 地址
POST /api/taps/3/stop           → 停止环境
```

**API 管环境（建、开、关、改），CDP 管页面（点、填、读）**。接口绑定 `127.0.0.1`；开关不开、令牌不对，拒绝调用。

完整接口文档：[docs/API.md](docs/API.md)

</details>

<details>
<summary><h2>🔒 隐私与节点安全</h2></summary>

- **节点链接存在本地**：保存在本机数据目录，不经过任何服务器——本项目没有服务器，也没有账号系统
- **本地 API 默认关闭**：开启后必须带令牌，且只监听 `127.0.0.1`；控制台自身走独立内部凭证，与给 Agent 的令牌互不影响
- **零遥测**：不收集、不上报任何使用数据。软件的对外请求只有三类：向 GitHub 官方检查更新、下载内核与 sing-box（均带 SHA256 校验）、以及开启「跟随代理」时经你自己的代理查询出口地理
- **开源可验**：全部代码公开，介意的话可以自行审查、自行构建，不必信任作者的口头保证
- **提醒**：导出的 `.cttap` 环境包包含节点链接（完整包还含登录态），请像保管密码一样保管，不要公开分享

</details>

<details>
<summary><h2>🖥 界面预览</h2></summary>

**环境列表**——每个环境的编号、代理协议、出口地理与体检状态一目了然；分组、标签与收藏方便管理大量环境：

![环境列表](docs/images/ui-list-zh.png)

**编辑环境**——粘贴分享链接即自动检测出口；语言、时区可跟随代理，指纹防护设置（硬件噪音、CPU 核数、硬件加速、WebRTC 策略）都在同一弹窗里：

![编辑环境](docs/images/ui-edit-zh.png)

**环境体检**——出口漂移、时区 / 语言一致性、WebRTC 实测泄漏、指纹撞车四项检查，结论直接显示在环境卡片上：

![环境体检](docs/images/ui-health-zh.png)

</details>

<details>
<summary><h2>📊 实测效果</h2></summary>

一个 macOS 环境，伦敦出口，开启「跟随代理」后语言与时区自动对齐出口（en-GB / Europe/London）。下面两个检测站都可以打开链接，用你自己的环境复测。

**[BrowserScan](https://www.browserscan.net/)**——指纹真实度 **100%**，未识别为代理、未判定为机器人；浏览器、平台、语言、时区与出口全部一致：

![BrowserScan 检测结果](docs/images/browserscan-100-zh.png)

**[who.1ms.dog](https://who.1ms.dog/)**——「装成在别处」口径只剩往返延迟与连接指纹两项，都是使用代理出口固有的、任何浏览器都改不了的，没有「环境被篡改」；「只看隐私」口径等级 **A**，唯一一项是指纹可追踪——这正是环境指纹应有的稳定身份（一环境一身份）：

| 装成在别处 | 只看隐私 |
|---|---|
| ![who.1ms.dog 伪装检测](docs/images/who-disguise-zh.png) | ![who.1ms.dog 隐私检测](docs/images/who-privacy-zh.png) |

> 注：不同地理库对同一出口 IP 的定位可能不一致，跟随结果以应用查询的地理库为准；如与常用检测站结论不同，可关闭跟随手动指定时区。

</details>

<details>
<summary><h2>🛠 从源码构建</h2></summary>

本应用为 Rust（Tauri 2）实现。需要 [Rust](https://rustup.rs/)（stable）、Node.js 20 和 Tauri CLI：

```
npm i -g @tauri-apps/cli@^2
```

**Windows**——另需 Visual Studio 2022 生成工具（「使用 C++ 的桌面开发」工作负载）和 WebView2 运行时（当前 Windows 10/11 已预装）：

```
cd crates\ct-app
tauri build
```

输出：`target\release\bundle\` 下的 NSIS 安装版与主程序。绿色版把 `resources\web`、`resources\kernel.json`、`resources\persona_catalog.json` 放到主程序旁，再加一个空的 `portable.txt` 即可。

**macOS**——Apple 芯片与 Intel 均支持，按架构分开出 `.dmg`（Apple 芯片选 `macos-arm64`，Intel 选 `macos-x64`）。从源码构建另需 Xcode 命令行工具（`xcode-select --install`），两个架构均在本机原生构建：

```
cd crates/ct-app
tauri build
```

输出：`target/release/bundle/` 下的应用与 `.dmg`。与本机架构匹配的指纹内核在首次运行时自动下载（SHA256 校验），也可随时手动导入内核包。

**Linux**——Debian/Ubuntu 系先装 Tauri 系统库：

```
sudo apt install libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev librsvg2-dev libsoup-3.0-dev patchelf
cd crates/ct-app
tauri build
```

加 `--no-bundle` 只出主程序，绿色版组装方式同 Windows。

**GitHub Actions**：官方 Windows、Linux 与 macOS 构建也可在 Actions 页手动触发（`build-windows` / `build-linux` / `build-macos`）；手动触发的 Windows 构建会把输出挂到对应版本的 Release。

> 构建未做代码签名：Windows 首次运行可能出现 SmartScreen 提示，选「更多信息 → 仍要运行」即可；macOS 首次打开请用右键 → 打开，macOS 15 及以后若仍被 Gatekeeper 拦截，到「系统设置 → 隐私与安全性」里点「仍要打开」。

</details>

<details>
<summary><h2>📁 项目结构</h2></summary>

| 目录 | 用途 |
| --- | --- |
| `crates/` | 当前源码（Rust）：后端服务与 Tauri 桌面壳 |
| `app/` | 已归档的 Python 实现（v1.1.2 之前），留作参考 |
| `agent-skill/` | 给 AI Agent 的接入说明书（SKILL.md） |
| `assets/` | 应用图标（icon.ico / icon.png） |
| `build/` | 已归档 Python 版的旧构建脚本 |
| `docs/` | 文档素材（图片） |
| `scripts/` | 维护脚本（仓库浏览量曲线图生成器） |
| `tests/` | 核心逻辑自测：`python tests/test_core.py` |
| `.github/` | GitHub Actions 云端构建工作流 |

</details>

## 致谢

本项目引用了以下两个优秀开源项目：

- [fingerprint-chromium](https://github.com/adryfish/fingerprint-chromium)——每个环境运行的指纹浏览器内核
- [sing-box](https://github.com/SagerNet/sing-box)——每个环境独立出口背后的代理核心

在此向两个项目的作者与维护者们致以诚挚的谢意！

---

<a href="https://github.com/CilantroPU/CilantroTab/graphs/traffic">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/views-chart-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="docs/views-chart.svg">
    <img alt="仓库浏览量曲线图" src="docs/views-chart.svg">
  </picture>
</a>

[GPL-3.0](LICENSE)