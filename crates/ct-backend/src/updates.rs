//! 更新检测：只提示、永不自动更新。
//! 内核候选来自自家远程清单（resources/kernel.json），不再查上游
//! fingerprint-chromium 的 latest——上游原版与自编译内核同版本号但
//! 内容不同，提示下载必须走清单里钉死的包与 sources。手动导入任意
//! 版本（含上游原版）不受此影响，仍不锁版本、不校验。
//! sing-box 与客户端本体仍查各自 GitHub Releases；资产必须带官方
//! sha256 digest 才提供更新（sing-box）。

use crate::dlutil;
use crate::kernel;
use crate::paths;
use crate::util::{read_json, str_or, truthy};
use serde_json::{json, Value};
use std::io::Read;
use std::sync::{Arc, Mutex};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const BUNDLED_SINGBOX_VERSION: &str = "1.14.4";
const API: &str = "https://api.github.com";
const SINGBOX_REPO: &str = "SagerNet/sing-box";
const APP_REPO: &str = "CilantroPU/CilantroTab";
pub const MIRRORS: [&str; 2] = ["https://gh-proxy.com/", "https://ghfast.top/"];

fn get_json(url: &str) -> Option<Value> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .ok()?;
    let resp = client
        .get(url)
        .header("User-Agent", format!("CilantroTab/{}", VERSION))
        .header("Accept", "application/vnd.github+json")
        .send()
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let text = resp.text().ok()?;
    serde_json::from_str(&text).ok()
}

/// 版本号数字元组（抓全部数字段）。
pub fn ver_tuple(v: &str) -> Vec<i64> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in v.chars() {
        if c.is_ascii_digit() {
            cur.push(c);
        } else if !cur.is_empty() {
            out.push(cur.parse().unwrap_or(0));
            cur.clear();
        }
    }
    if !cur.is_empty() {
        out.push(cur.parse().unwrap_or(0));
    }
    out
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    let a = ver_tuple(latest);
    let b = ver_tuple(current);
    let n = a.len().max(b.len());
    for i in 0..n {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        if x != y {
            return x > y;
        }
    }
    false
}

/// 已知问题内核版本名单（升到这些版本会踩已确认缺陷）。
/// 只针对上游原版（origin == "upstream"）：自编译内核与上游同版本号
/// （150.0.7871.186）但已修复缺陷，清单来的候选 origin == "manifest"，
/// 不标已知问题。手动导入不走候选提示，也不受此名单拦截。
pub fn chromium_known_bad(version: &str, origin: &str) -> bool {
    origin == "upstream" && version == "150.0.7871.186"
}

fn asset_info<F: Fn(&str) -> bool>(release: &Value, pred: F) -> Option<Value> {
    let assets = release.get("assets").and_then(|v| v.as_array())?;
    for asset in assets {
        let name = str_or(asset.get("name").unwrap_or(&Value::Null), "");
        if !pred(&name) {
            continue;
        }
        let digest = str_or(asset.get("digest").unwrap_or(&Value::Null), "");
        if !digest.starts_with("sha256:") {
            return None; // 官方没给哈希就不提供更新
        }
        return Some(json!({
            "version": str_or(release.get("tag_name").unwrap_or(&Value::Null), "")
                .trim_start_matches('v').to_string(),
            "file": name,
            "size": crate::util::py_int(asset.get("size").unwrap_or(&Value::Null)).unwrap_or(0),
            "sha256": digest.split(':').nth(1).unwrap_or("").to_lowercase(),
            "url": str_or(asset.get("browser_download_url").unwrap_or(&Value::Null), ""),
        }));
    }
    None
}

pub fn host_os() -> &'static str {
    paths::platform_key()
}

pub fn host_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" | "arm64" => "arm64",
        _ => "amd64",
    }
}

/// 从自家清单组装内核更新候选：取本平台条目，缺条目返回 None
/// （不提供其他平台的包）。候选带整份清单，下载走清单 sources。
pub fn chromium_candidate_from_manifest(manifest: &Value) -> Option<Value> {
    let entry = kernel::platform_entry(manifest);
    let file = str_or(entry.get("file").unwrap_or(&Value::Null), "");
    let version = str_or(entry.get("version").unwrap_or(&Value::Null), "");
    if file.is_empty() || version.is_empty() {
        return None;
    }
    Some(json!({
        "version": version,
        "file": file,
        "size": entry.get("size").cloned().unwrap_or(Value::Null),
        "sha256": entry.get("sha256").cloned().unwrap_or(Value::Null),
        "origin": "manifest",
        "manifest": manifest.clone(),
    }))
}

/// 内核更新候选：同步拉远程清单（与 refresh_remote_manifest 同一来源），
/// 拉不到用生效清单兜底（缓存的远程清单或内置清单）。远程清单合法但
/// 缺本平台条目时直接返回 None，不回退旧清单给其他平台/旧包；
/// 远程版本低于内置时同样不用（与 refresh 的采用规则一致）。
pub fn latest_chromium() -> Option<Value> {
    if let Some(remote) = kernel::fetch_remote_manifest() {
        let rv = str_or(remote.get("version").unwrap_or(&Value::Null), "");
        let bv = str_or(
            kernel::load_builtin_manifest()
                .get("version")
                .unwrap_or(&Value::Null),
            "",
        );
        if !is_newer(&bv, &rv) {
            return chromium_candidate_from_manifest(&remote);
        }
    }
    chromium_candidate_from_manifest(&kernel::active_manifest())
}

pub fn latest_singbox() -> Option<Value> {
    let rel = get_json(&format!("{}/repos/{}/releases/latest", API, SINGBOX_REPO))?;
    let suffix = match host_os() {
        "windows" => "-windows-amd64.zip".to_string(),
        "macos" => format!("-darwin-{}.tar.gz", host_arch()),
        _ => format!("-linux-{}.tar.gz", host_arch()),
    };
    asset_info(&rel, |n| {
        n.starts_with("sing-box-") && n.ends_with(&suffix)
    })
}

/// 本平台客户端资产名后缀（Release 资产命名规则）：任一命中即
/// 该 Release 有本平台可下载的包。macOS 双架构分开认，arm64 的
/// 包不能让 Intel 用户收到「可更新」。
pub fn app_asset_suffixes_for(kernel_key: &str) -> &'static [&'static str] {
    match kernel_key {
        "windows" => &["-windows-amd64-setup.exe", "-windows-amd64-portable.zip"],
        "macos-arm64" => &["-macos-arm64.dmg"],
        "macos-x64" => &["-macos-x64.dmg"],
        _ => &["-linux-amd64.tar.gz"],
    }
}

fn release_has_platform_asset(release: &Value, kernel_key: &str) -> bool {
    let suffixes = app_asset_suffixes_for(kernel_key);
    match release.get("assets").and_then(|v| v.as_array()) {
        Some(assets) => assets.iter().any(|a| {
            let name = str_or(a.get("name").unwrap_or(&Value::Null), "");
            suffixes.iter().any(|s| name.ends_with(s))
        }),
        None => false,
    }
}

/// 从 releases 列表里挑客户端最新版：只认 v 开头（v 后跟数字）的标签，
/// 跳过 draft / prerelease；内核包等非 v 标签的 Release 不会触发假
/// 「可更新」。还须带本平台资产——某版没挂本平台包（或资产还在
/// 上传中）时不提示，退而取带本平台包的最新版。取版本号最大者，
/// 不依赖列表顺序。
pub fn pick_app_release(releases: &Value) -> Option<Value> {
    pick_app_release_for(releases, paths::kernel_platform_key())
}

pub fn pick_app_release_for(releases: &Value, kernel_key: &str) -> Option<Value> {
    let list = releases.as_array()?;
    let mut best: Option<Value> = None;
    for rel in list {
        if truthy(rel.get("draft").unwrap_or(&Value::Null))
            || truthy(rel.get("prerelease").unwrap_or(&Value::Null))
        {
            continue;
        }
        if !release_has_platform_asset(rel, kernel_key) {
            continue;
        }
        let tag = str_or(rel.get("tag_name").unwrap_or(&Value::Null), "");
        let version = match tag.strip_prefix('v') {
            Some(v) if v.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false) => v,
            _ => continue,
        };
        let cand = json!({
            "version": version,
            "url": str_or(rel.get("html_url").unwrap_or(&Value::Null), ""),
        });
        let better = match &best {
            None => true,
            Some(b) => is_newer(
                version,
                &str_or(b.get("version").unwrap_or(&Value::Null), ""),
            ),
        };
        if better {
            best = Some(cand);
        }
    }
    best
}

pub fn latest_app() -> Option<Value> {
    let rels = get_json(&format!(
        "{}/repos/{}/releases?per_page=30",
        API, APP_REPO
    ))?;
    pick_app_release(&rels)
}

/// 把候选组装成 kernel 能用的清单。清单来的候选带整份清单，
/// 原样返回（下载走清单 sources + 本平台条目）；无清单的旧形状
/// 候选才按直连 + 公共镜像源组装扁平清单。
pub fn candidate_chromium_manifest(info: &Value) -> Value {
    if let Some(m) = info.get("manifest").filter(|m| m.is_object()) {
        return m.clone();
    }
    let url = str_or(info.get("url").unwrap_or(&Value::Null), "");
    let fname = str_or(info.get("file").unwrap_or(&Value::Null), "").to_lowercase();
    let (exe_name, kind) = if fname.ends_with(".dmg") {
        ("Chromium", "dmg")
    } else if fname.ends_with(".tar.xz") || fname.ends_with(".tar.gz") {
        ("chrome", "tar.xz")
    } else {
        ("chrome.exe", "zip")
    };
    let mut sources = vec![json!({ "name": "GitHub 直连", "url": url })];
    for (i, m) in MIRRORS.iter().enumerate() {
        sources.push(json!({
            "name": format!("公共镜像 {}", i + 1),
            "url": format!("{}{}", m, url),
        }));
    }
    json!({
        "name": "fingerprint-chromium",
        "version": info.get("version").cloned().unwrap_or(Value::Null),
        "file": info.get("file").cloned().unwrap_or(Value::Null),
        "size": info.get("size").cloned().unwrap_or(Value::Null),
        "sha256": info.get("sha256").cloned().unwrap_or(Value::Null),
        "exe_name": exe_name,
        "kind": kind,
        "sources": sources,
    })
}

/// 从 sing-box 压缩包（zip 或 tar.gz）里取出主程序字节（按文件头识别格式）。
pub fn extract_singbox_member(archive_path: &std::path::Path) -> Result<Vec<u8>, String> {
    let mut f = std::fs::File::open(archive_path).map_err(|e| e.to_string())?;
    let mut magic = [0u8; 2];
    let _ = f.read_exact(&mut magic);
    drop(f);
    let is_member = |name: &str| {
        name.ends_with("/sing-box")
            || name == "sing-box"
            || name.ends_with("/sing-box.exe")
            || name == "sing-box.exe"
    };
    if magic == [0x1f, 0x8b] {
        let f = std::fs::File::open(archive_path).map_err(|e| e.to_string())?;
        let dec = flate2::read::GzDecoder::new(f);
        let mut ar = tar::Archive::new(dec);
        let mut entries = ar.entries().map_err(|e| e.to_string())?;
        for entry in entries.by_ref() {
            let mut e = entry.map_err(|e| e.to_string())?;
            let name = e.path().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
            if is_member(&name) {
                let mut buf = Vec::new();
                e.read_to_end(&mut buf).map_err(|e| e.to_string())?;
                return Ok(buf);
            }
        }
        return Err("压缩包里找不到 sing-box 主程序".to_string());
    }
    let f = std::fs::File::open(archive_path).map_err(|e| e.to_string())?;
    let mut z = zip::ZipArchive::new(f).map_err(|e| e.to_string())?;
    for i in 0..z.len() {
        let mut entry = z.by_index(i).map_err(|e| e.to_string())?;
        if is_member(entry.name()) {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf).map_err(|e| e.to_string())?;
            return Ok(buf);
        }
    }
    Err("压缩包里找不到 sing-box 主程序".to_string())
}

/// 记录数据目录 bin/ 里 sing-box 的版本（安装与更新共用）。
pub fn write_singbox_version(version: &str) {
    let f = paths::app_home().join("singbox-version.json");
    let _ = std::fs::write(
        f,
        serde_json::to_string(&json!({ "version": version })).unwrap_or_default(),
    );
}

// ------------------------------------------------------------ sing-box 更新器
pub struct SingboxUpdater {
    pub state: Arc<Mutex<serde_json::Map<String, Value>>>,
    thread_alive: std::sync::atomic::AtomicBool,
}

impl SingboxUpdater {
    pub fn new() -> Self {
        let mut m = serde_json::Map::new();
        m.insert("status".into(), json!("idle"));
        m.insert("error".into(), json!(""));
        m.insert("version".into(), json!(""));
        SingboxUpdater {
            state: Arc::new(Mutex::new(m)),
            thread_alive: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub fn state(&self) -> Value {
        Value::Object(self.state.lock().unwrap().clone())
    }

    pub fn start(self: &Arc<Self>, info: Value) -> bool {
        use std::sync::atomic::Ordering;
        if self.thread_alive.load(Ordering::SeqCst) {
            return false;
        }
        self.thread_alive.store(true, Ordering::SeqCst);
        let me = self.clone();
        std::thread::spawn(move || {
            me.run(&info);
            me.thread_alive.store(false, Ordering::SeqCst);
        });
        true
    }

    fn set(&self, status: &str, error: &str, version: &str) {
        let mut st = self.state.lock().unwrap();
        st.insert("status".into(), json!(status));
        st.insert("error".into(), json!(error));
        st.insert("version".into(), json!(version));
    }

    fn run(&self, info: &Value) {
        let version = str_or(info.get("version").unwrap_or(&Value::Null), "");
        let result = (|| -> Result<(), String> {
            self.set("downloading", "", &version);
            let dl_dir = paths::kernels_dir().join("downloads");
            std::fs::create_dir_all(&dl_dir).map_err(|e| e.to_string())?;
            let file = str_or(info.get("file").unwrap_or(&Value::Null), "");
            let zip_path = dl_dir.join(&file);
            let url0 = str_or(info.get("url").unwrap_or(&Value::Null), "");
            let mut urls = vec![url0.clone()];
            for m in MIRRORS {
                urls.push(format!("{}{}", m, url0));
            }
            let part = dl_dir.join(format!("{}.part", file));
            let size = crate::util::py_int(info.get("size").unwrap_or(&Value::Null)).unwrap_or(0);
            let mut last_err: Option<String> = None;
            let n = urls.len();
            let mut downloaded = false;
            for (i, url) in urls.iter().enumerate() {
                let mut noop = |_r: u64, _t: u64, _s: u64| {};
                match dlutil::download(url, &part, size as u64, &mut noop, i < n - 1,
                                        &format!("CilantroTab/{}", VERSION)) {
                    Ok(_) => {
                        std::fs::rename(&part, &zip_path).map_err(|e| e.to_string())?;
                        downloaded = true;
                        break;
                    }
                    Err(e) => last_err = Some(e.message()),
                }
            }
            if !downloaded {
                return Err(format!(
                    "所有下载源都失败：{}",
                    last_err.unwrap_or_default()
                ));
            }
            let actual = std::fs::metadata(&zip_path).map(|m| m.len() as i64).unwrap_or(0);
            if actual != size {
                return Err("下载大小与官方不一致，已放弃".to_string());
            }
            self.set("verifying", "", &version);
            let want = str_or(info.get("sha256").unwrap_or(&Value::Null), "");
            if crate::util::sha256_of(&zip_path) != want {
                return Err("SHA256 校验不通过，已放弃".to_string());
            }
            let exe_name = if cfg!(target_os = "windows") {
                "sing-box.exe"
            } else {
                "sing-box"
            };
            let data = extract_singbox_member(&zip_path)?;
            let bin_dir = paths::app_home().join("bin");
            std::fs::create_dir_all(&bin_dir).map_err(|e| e.to_string())?;
            let target = bin_dir.join(exe_name);
            let tmp = bin_dir.join(format!("{}.tmp", exe_name));
            std::fs::write(&tmp, &data).map_err(|e| e.to_string())?;
            if std::fs::rename(&tmp, &target).is_err() {
                let _ = std::fs::remove_file(&tmp);
                return Err("sing-box 正在被运行中的环境占用，请先停止所有环境再更新".to_string());
            }
            write_singbox_version(&version);
            Ok(())
        })();
        match result {
            Ok(()) => self.set("done", "", &version),
            Err(e) => self.set("error", &e, &version),
        }
    }
}

/// 读 singbox 版本标记（供 kernel::current_singbox_version 复用已有实现处参考）。
pub fn read_version_marker() -> Option<String> {
    for fname in ["singbox-version.json", "singbox-update.json"] {
        if let Some(Value::Object(m)) = read_json(&paths::app_home().join(fname)) {
            let v = str_or(m.get("version").unwrap_or(&Value::Null), "");
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_bad_only_flags_upstream_stock() {
        assert!(chromium_known_bad("150.0.7871.186", "upstream"));
        // 自编译内核同版本号、清单来源：不标。
        assert!(!chromium_known_bad("150.0.7871.186", "manifest"));
        assert!(!chromium_known_bad("150.0.7871.186", ""));
        assert!(!chromium_known_bad("148.0.7778.215", "upstream"));
    }

    #[test]
    fn candidate_comes_from_manifest_platform_entry() {
        let key = paths::kernel_platform_key();
        let mut platforms = serde_json::Map::new();
        platforms.insert(
            key.to_string(),
            json!({ "file": "mine.zip", "size": 10, "sha256": "d".repeat(64) }),
        );
        let manifest = json!({
            "version": "150.0.7871.186",
            "file": "win.zip",
            "sources": [{ "name": "s", "url": "https://example.com/{file}" }],
            "platforms": Value::Object(platforms)
        });
        let cand = chromium_candidate_from_manifest(&manifest).unwrap();
        assert_eq!(cand.get("version").unwrap(), "150.0.7871.186");
        assert_eq!(cand.get("file").unwrap(), "mine.zip");
        assert_eq!(cand.get("origin").unwrap(), "manifest");
        // 下载清单即整份自家清单（sources 在内）。
        assert_eq!(candidate_chromium_manifest(&cand), manifest);
        // 缺本平台条目：无候选，不拿顶层 Windows 包。
        let missing = json!({
            "version": "150.0.7871.186",
            "file": "win.zip",
            "sources": [{ "name": "s", "url": "https://example.com/{file}" }],
            "platforms": { "no-such-platform": { "file": "other.zip" } }
        });
        assert!(chromium_candidate_from_manifest(&missing).is_none());
        // 本平台条目是占位（内核未就绪）：同样无候选，不提示更新。
        let mut platforms = serde_json::Map::new();
        platforms.insert(
            key.to_string(),
            json!({ "file": "mine.zip", "size": 0, "sha256": "", "pending": true }),
        );
        let pending = json!({
            "version": "150.0.7871.186",
            "sources": [{ "name": "s", "url": "https://example.com/{file}" }],
            "platforms": Value::Object(platforms)
        });
        assert!(chromium_candidate_from_manifest(&pending).is_none());
    }

    #[test]
    fn app_release_only_accepts_v_tags() {
        // 本平台资产名（后缀随平台变），夹具按本机平台组装。
        let suffix = app_asset_suffixes_for(paths::kernel_platform_key())[0];
        let asset = |v: &str| json!([{ "name": format!("CilantroTab-v{}{}", v, suffix) }]);
        let rels = json!([
            { "tag_name": "kernel-150.0.7871.186", "html_url": "https://example.com/k",
              "assets": asset("9.9.9") },
            { "tag_name": "v1.1.3", "html_url": "https://example.com/113",
              "assets": asset("1.1.3") },
            { "tag_name": "v1.1.4", "html_url": "https://example.com/114", "draft": true,
              "assets": asset("1.1.4") },
            { "tag_name": "v9.9.9", "html_url": "https://example.com/pre", "prerelease": true,
              "assets": asset("9.9.9") },
            { "tag_name": "150.0.7871.186", "html_url": "https://example.com/bare",
              "assets": asset("9.9.9") }
        ]);
        let picked = pick_app_release(&rels).unwrap();
        assert_eq!(picked.get("version").unwrap(), "1.1.3");
        assert_eq!(picked.get("url").unwrap(), "https://example.com/113");
        // 只有非 v 标签时无候选。
        assert!(pick_app_release(&json!([
            { "tag_name": "kernel-150", "html_url": "https://example.com/k",
              "assets": asset("9.9.9") }
        ]))
        .is_none());
    }

    #[test]
    fn app_release_requires_own_platform_asset() {
        let rel = |tag: &str, names: &[&str]| {
            json!({
                "tag_name": tag,
                "html_url": format!("https://example.com/{}", tag),
                "assets": names.iter().map(|n| json!({ "name": n })).collect::<Vec<_>>()
            })
        };
        // v1.1.5 只有 Windows/Linux 包，v1.1.4 双架构 Mac 包齐。
        let rels = json!([
            rel("v1.1.5", &[
                "CilantroTab-v1.1.5-windows-amd64-setup.exe",
                "CilantroTab-v1.1.5-linux-amd64.tar.gz"
            ]),
            rel("v1.1.4", &[
                "CilantroTab-v1.1.4-macos-arm64.dmg",
                "CilantroTab-v1.1.4-macos-x64.dmg"
            ])
        ]);
        // Mac 双架构：不被无 Mac 包的 v1.1.5 假提示，退取 v1.1.4。
        for key in ["macos-arm64", "macos-x64"] {
            let picked = pick_app_release_for(&rels, key).unwrap();
            assert_eq!(picked.get("version").unwrap(), "1.1.4", "key={}", key);
        }
        // Windows/Linux 行为不回归：正常取 v1.1.5。
        for key in ["windows", "linux"] {
            let picked = pick_app_release_for(&rels, key).unwrap();
            assert_eq!(picked.get("version").unwrap(), "1.1.5", "key={}", key);
        }
        // 只有 arm64 包时 Intel 不提示、arm64 提示（架构不串）。
        let arm_only = json!([rel("v1.1.5", &["CilantroTab-v1.1.5-macos-arm64.dmg"])]);
        assert!(pick_app_release_for(&arm_only, "macos-x64").is_none());
        assert!(pick_app_release_for(&arm_only, "macos-arm64").is_some());
        // Windows portable zip 单独存在也算有包；无 assets 字段不提示。
        let portable = json!([rel("v1.1.5", &["CilantroTab-v1.1.5-windows-amd64-portable.zip"])]);
        assert!(pick_app_release_for(&portable, "windows").is_some());
        let no_assets = json!([{ "tag_name": "v1.1.5", "html_url": "https://example.com/x" }]);
        assert!(pick_app_release_for(&no_assets, "windows").is_none());
    }
}
