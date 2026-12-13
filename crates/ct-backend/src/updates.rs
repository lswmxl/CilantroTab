//! 官方更新检测：只查 GitHub 官方 Releases，与现版 updates.py 对齐。
//! 只提示、永不自动更新；资产必须带官方 sha256 digest 才提供更新。

use crate::dlutil;
use crate::paths;
use crate::util::{read_json, str_or};
use serde_json::{json, Value};
use std::io::Read;
use std::sync::{Arc, Mutex};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const BUNDLED_SINGBOX_VERSION: &str = "1.14.4";
const API: &str = "https://api.github.com";
const CHROMIUM_REPO: &str = "adryfish/fingerprint-chromium";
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
pub fn chromium_known_bad(version: &str) -> bool {
    version == "150.0.7871.186"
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

pub fn latest_chromium() -> Option<Value> {
    let rel = get_json(&format!("{}/repos/{}/releases/latest", API, CHROMIUM_REPO))?;
    match host_os() {
        "windows" => asset_info(&rel, |n| {
            n.starts_with("ungoogled-chromium_") && n.ends_with("_windows_x64.zip")
        }),
        // 个人版（Intel 自编内核）：禁用内核在线更新，避免被换回上游 arm64 dmg。
        "macos" => None,
        _ => asset_info(&rel, |n| {
            n.starts_with("ungoogled-chromium-") && n.ends_with("_linux.tar.xz")
        }),
    }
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

pub fn latest_app() -> Option<Value> {
    let rel = get_json(&format!("{}/repos/{}/releases/latest", API, APP_REPO))?;
    let tag = release_tag(&rel)
        .map(|v| str_or(v, ""))
        .unwrap_or_default()
        .trim_start_matches('v')
        .to_string();
    if tag.is_empty() {
        return None;
    }
    Some(json!({
        "version": tag,
        "url": str_or(rel.get("html_url").unwrap_or(&Value::Null), ""),
    }))
}

fn release_tag(rel: &Value) -> Option<&Value> {
    rel.get("tag_name")
}

/// 把官方资产信息组装成 kernel 能用的清单（直连 + 公共镜像源）。
pub fn candidate_chromium_manifest(info: &Value) -> Value {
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
