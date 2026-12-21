//! 内核清单与状态（读取侧）：生效清单解析、chrome exe 定位、状态机初值、
//! 当前 sing-box 版本判定。与现版 kernel.py 的 load_manifest /
//! platform_entry / all_sources / chrome_exe / KernelManager.status 及
//! updates.current_singbox_version 对齐；下载管线属下一阶段。

use crate::paths;
use crate::util::{py_int_or0, read_json, str_or, truthy};
use serde_json::{json, Map, Value};

pub const BUNDLED_SINGBOX_VERSION: &str = "1.14.4";

pub fn load_builtin_manifest() -> Value {
    read_json(&paths::resource_dir().join("kernel.json")).unwrap_or(json!({}))
}

/// 清单合法性：有 version/sources，且带 platforms 或顶层 file/size/sha256 齐全。
pub fn validate_manifest(m: &Value) -> bool {
    if !m.is_object() {
        return false;
    }
    let has_platforms = truthy(m.get("platforms").unwrap_or(&Value::Null));
    let flat_ok = ["file", "size", "sha256"]
        .iter()
        .all(|k| truthy(m.get(k).unwrap_or(&Value::Null)));
    truthy(m.get("version").unwrap_or(&Value::Null))
        && truthy(m.get("sources").unwrap_or(&Value::Null))
        && (has_platforms || flat_ok)
}

/// 远程内核清单：公开仓 main 上的 resources/kernel.json。
/// 内核单独发版时只更新该文件，客户端下次启动/检查即拿到新清单；
/// 拉取失败或清单不合法时用内置清单兜底。
// Personal Intel test build: bundled manifest is authoritative (the
// public remote manifest still carries a pending macos-x64 entry and
// would override the filled-in personal entry below).
pub const REMOTE_MANIFEST_URL: &str = "";

pub fn fetch_remote_manifest() -> Option<Value> {
    if REMOTE_MANIFEST_URL.is_empty() {
        return None;
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .ok()?;
    let resp = client
        .get(REMOTE_MANIFEST_URL)
        .header("User-Agent", "CilantroTab")
        .send()
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let m: Value = serde_json::from_str(&resp.text().ok()?).ok()?;
    if validate_manifest(&m) {
        Some(m)
    } else {
        None
    }
}

fn ver_tuple(v: &str) -> Vec<i64> {
    v.split(|c: char| !c.is_ascii_digit())
        .filter(|x| !x.is_empty())
        .map(|x| x.parse().unwrap_or(0))
        .collect()
}

// ------------------------------------------------------------ 已安装内核记录
// 已安装内核与生效清单解耦：手动导入任意版本、远程清单先于内核到达时，
// 启动/量测/体检都按实际装好的那份走。记录在数据目录 kernel-installed.json。

fn installed_record_file() -> std::path::PathBuf {
    paths::app_home().join("kernel-installed.json")
}

pub fn installed_record() -> Option<Value> {
    let m = read_json(&installed_record_file())?;
    let exe = str_or(m.get("exe").unwrap_or(&Value::Null), "");
    if !exe.is_empty() && std::path::Path::new(&exe).is_file() {
        Some(m)
    } else {
        None
    }
}

fn write_installed_record(version: &str, exe: &std::path::Path, source: &str) {
    let rec = json!({
        "version": version,
        "exe": exe.to_string_lossy().to_string(),
        "source": source,
    });
    let _ = std::fs::write(
        installed_record_file(),
        serde_json::to_string(&rec).unwrap_or_default(),
    );
}

/// 实际已安装的内核 exe：先看安装记录，再回退生效/内置清单目录（旧版兼容）。
pub fn installed_exe() -> Option<std::path::PathBuf> {
    if let Some(rec) = installed_record() {
        return Some(std::path::PathBuf::from(str_or(
            rec.get("exe").unwrap_or(&Value::Null),
            "",
        )));
    }
    chrome_exe(&active_manifest()).or_else(|| chrome_exe(&load_builtin_manifest()))
}

/// 实际已安装的内核版本；没装返回空串。手动导入且文件名无版本号时为 "manual"。
pub fn installed_version() -> String {
    if let Some(rec) = installed_record() {
        return str_or(rec.get("version").unwrap_or(&Value::Null), "");
    }
    let m = active_manifest();
    if chrome_exe(&m).is_some() {
        return str_or(m.get("version").unwrap_or(&Value::Null), "");
    }
    let b = load_builtin_manifest();
    if chrome_exe(&b).is_some() {
        return str_or(b.get("version").unwrap_or(&Value::Null), "");
    }
    String::new()
}

/// 已装内核是否为 150.x（决定是否带 150 专属启动参数）。
pub fn installed_is_150() -> bool {
    installed_version().starts_with("150.")
}

/// 当前平台的内核条目：清单带 platforms 时按 kernel_platform_key 取
/// 分平台条目（macOS 分 macos-arm64 / macos-x64，补 version）；
/// 带 platforms 但缺本平台条目、或条目不可下载时返回空对象，表示
/// 本平台无可用内核——绝不回退顶层条目（顶层是 Windows 包，其他
/// 平台拿了也用不了）。条目不可下载包括占位条目：pending 为真、
/// sha256 不是 64 位十六进制、或 size 不为正数（内核包未就绪时
/// 清单先占位，填实 size/sha256 并去掉 pending 后才对外可用，
/// 占位期间状态显示无可用版本、更新候选为空、下载明确报错，
/// 不会下到坏包）。不带 platforms 的扁平清单（手动导入、旧候选
/// 清单）顶层即条目，原样返回，不受占位门控（手动导入不校验）。
pub fn platform_entry(manifest: &Value) -> Value {
    platform_entry_for(manifest, paths::kernel_platform_key())
}

pub fn platform_entry_for(manifest: &Value, key: &str) -> Value {
    let platforms = manifest.get("platforms").unwrap_or(&Value::Null);
    if platforms.is_object() && truthy(platforms) {
        if let Some(entry) = platforms.get(key).filter(|e| entry_downloadable(e)) {
            let mut merged = entry.as_object().unwrap().clone();
            if !merged.contains_key("version") {
                if let Some(v) = manifest.get("version") {
                    merged.insert("version".into(), v.clone());
                }
            }
            return Value::Object(merged);
        }
        return json!({});
    }
    manifest.clone()
}

/// platforms 条目是否可下载：file 非空、非占位、sha256 为 64 位
/// 十六进制、size 为正数。任一不满足按无可用内核处理（fail-closed）。
fn entry_downloadable(entry: &Value) -> bool {
    if !entry.is_object() || truthy(entry.get("pending").unwrap_or(&Value::Null)) {
        return false;
    }
    if !truthy(entry.get("file").unwrap_or(&Value::Null)) {
        return false;
    }
    let sha = str_or(entry.get("sha256").unwrap_or(&Value::Null), "");
    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    py_int_or0(entry.get("size").unwrap_or(&Value::Null)) > 0
}

/// 当前生效清单：数据目录有合法 kernel-remote.json 用它，否则内置清单。
pub fn active_manifest() -> Value {
    if REMOTE_MANIFEST_URL.is_empty() {
        return load_builtin_manifest();
    }
    let f = paths::app_home().join("kernel-remote.json");
    if f.is_file() {
        if let Some(m) = read_json(&f) {
            if validate_manifest(&m) {
                return m;
            }
        }
    }
    load_builtin_manifest()
}

/// 全部下载源：清单 sources + 数据目录 mirrors.json 追加的自定义源。
pub fn all_sources(manifest: &Value) -> Vec<Value> {
    let mut sources: Vec<Value> = manifest
        .get("sources")
        .and_then(|s| s.as_array())
        .cloned()
        .unwrap_or_default();
    if let Some(Value::Array(extra)) = read_json(&paths::mirrors_file()) {
        for item in &extra {
            if let Some(o) = item.as_object() {
                if truthy(o.get("url").unwrap_or(&Value::Null)) {
                    let name = {
                        let n = str_or(o.get("name").unwrap_or(&Value::Null), "");
                        if n.is_empty() {
                            "自定义镜像".to_string()
                        } else {
                            n
                        }
                    };
                    sources.push(json!({
                        "name": name,
                        "url": o.get("url").cloned().unwrap_or(Value::Null),
                    }));
                }
            }
        }
    }
    sources
}

fn find_exe_recursive(dir: &std::path::Path, exe_name: &str) -> Option<std::path::PathBuf> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let rd = match std::fs::read_dir(&d) {
            Ok(r) => r,
            Err(_) => continue,
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if entry.file_name().to_string_lossy() == exe_name {
                return Some(p);
            }
        }
    }
    None
}

/// 定位已安装内核 exe：先读 kernels/<版本>/.installed 标记，失效再递归找。
pub fn chrome_exe(manifest: &Value) -> Option<std::path::PathBuf> {
    let version = manifest.get("version").and_then(|v| v.as_str()).unwrap_or("");
    let d = paths::kernels_dir().join(version);
    let marker = d.join(".installed");
    if marker.is_file() {
        if let Ok(text) = std::fs::read_to_string(&marker) {
            let exe = std::path::PathBuf::from(text.trim());
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    if d.is_dir() {
        let entry = platform_entry(manifest);
        if entry.as_object().map(|o| o.is_empty()).unwrap_or(false) {
            return None; // 清单无本平台条目，不按其他平台的 exe 名乱找
        }
        let exe_name = entry
            .get("exe_name")
            .and_then(|v| v.as_str())
            .unwrap_or("chrome.exe");
        return find_exe_recursive(&d, exe_name);
    }
    None
}

/// 量测/体检/抓 Cookie 用：与启动器一致，按实际已安装内核定位。
pub fn chrome_exe_builtin() -> Option<std::path::PathBuf> {
    installed_exe()
}

// ------------------------------------------------------------ 下载/安装管理
use std::sync::{Arc, Mutex, RwLock};

pub struct KernelMgr {
    pub builtin: Value,
    pub manifest: RwLock<Value>,
    state: Arc<Mutex<Map<String, Value>>>,
    thread_alive: std::sync::atomic::AtomicBool,
}

static MGR: std::sync::OnceLock<Arc<KernelMgr>> = std::sync::OnceLock::new();

pub fn manager() -> Arc<KernelMgr> {
    MGR.get_or_init(|| {
        let builtin = load_builtin_manifest();
        let manifest = active_manifest();
        let total = py_int_or0(
            platform_entry(&manifest)
                .get("size")
                .unwrap_or(&Value::Null),
        );
        let mut st = Map::new();
        st.insert("status".into(), json!("idle"));
        st.insert("source".into(), json!(""));
        st.insert("received".into(), json!(0));
        st.insert("total".into(), json!(total));
        st.insert("error".into(), json!(""));
        st.insert("speed".into(), json!(0));
        st.insert("note".into(), json!(""));
        let mgr = Arc::new(KernelMgr {
            builtin,
            manifest: RwLock::new(manifest),
            state: Arc::new(Mutex::new(st)),
            thread_alive: std::sync::atomic::AtomicBool::new(false),
        });
        mgr.refresh_remote_manifest();
        mgr
    })
    .clone()
}

impl KernelMgr {
    pub fn active(&self) -> Value {
        self.manifest.read().unwrap().clone()
    }

    /// 后台拉远程清单：合法且版本不低于内置才采用并持久化；
    /// 与内置一致时清掉旧的远程清单缓存。失败静默，继续用现有清单。
    pub fn refresh_remote_manifest(self: &Arc<Self>) {
        let me = self.clone();
        std::thread::spawn(move || {
            let remote = match fetch_remote_manifest() {
                Some(m) => m,
                None => return,
            };
            let rv = str_or(remote.get("version").unwrap_or(&Value::Null), "");
            let bv = str_or(me.builtin.get("version").unwrap_or(&Value::Null), "");
            if ver_tuple(&rv) < ver_tuple(&bv) {
                return;
            }
            if remote == me.builtin {
                let _ = std::fs::remove_file(paths::app_home().join("kernel-remote.json"));
            } else {
                let text = serde_json::to_string(&remote).unwrap_or_default();
                let _ = std::fs::write(paths::app_home().join("kernel-remote.json"), text);
            }
            *me.manifest.write().unwrap() = remote;
        });
    }

    fn set_state(&self, patch: &[(&str, Value)]) {
        let mut st = self.state.lock().unwrap();
        for (k, v) in patch {
            st.insert(k.to_string(), v.clone());
        }
    }

    /// 状态视图（不含 singbox_version——由 server 层补，与现版分工一致）。
    pub fn status(&self) -> Value {
        let manifest = self.active();
        let entry = platform_entry(&manifest);
        let size = py_int_or0(entry.get("size").unwrap_or(&Value::Null));
        let exe = installed_exe();
        let source_names: Vec<Value> = all_sources(&manifest)
            .iter()
            .map(|s| json!(s.get("name").map(|v| str_or(v, "")).unwrap_or_default()))
            .collect();
        let mut out = self.state.lock().unwrap().clone();
        out.insert("installed".into(), json!(exe.is_some()));
        out.insert(
            "exe".into(),
            json!(exe
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default()),
        );
        // 可用版本按本平台条目显示；缺本平台条目时为 null，不拿其他平台的充数。
        out.insert(
            "version".into(),
            entry.get("version").cloned().unwrap_or(Value::Null),
        );
        out.insert("installed_version".into(), json!(installed_version()));
        out.insert("size".into(), json!(size));
        out.insert("sources".into(), Value::Array(source_names));
        out.insert(
            "singbox".into(),
            json!(paths::singbox_bin()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default()),
        );
        Value::Object(out)
    }

    /// 启动下载线程；已有线程在跑返回 false。
    pub fn start_download(self: &Arc<Self>, manifest: Option<Value>) -> bool {
        use std::sync::atomic::Ordering;
        if self.thread_alive.load(Ordering::SeqCst) {
            return false;
        }
        self.thread_alive.store(true, Ordering::SeqCst);
        let me = self.clone();
        let m = manifest.unwrap_or_else(|| self.active());
        std::thread::spawn(move || {
            me.download_all(&m);
            me.thread_alive.store(false, Ordering::SeqCst);
        });
        true
    }

    fn download_all(&self, m: &Value) {
        let entry = platform_entry(m);
        let total = py_int_or0(entry.get("size").unwrap_or(&Value::Null));
        let file = str_or(entry.get("file").unwrap_or(&Value::Null), "");
        if file.is_empty() {
            // 清单没有本平台条目：明确报错，不拿其他平台的包下载。
            self.set_state(&[
                ("status", json!("error")),
                ("error", json!("当前平台暂无可用内核")),
            ]);
            return;
        }
        let dl_dir = paths::kernels_dir().join("downloads");
        let _ = std::fs::create_dir_all(&dl_dir);
        let part = dl_dir.join(format!("{}.part", file));
        let mut last_err = String::new();
        let sources = all_sources(m);
        self.set_state(&[("note", json!(""))]);
        let n = sources.len();
        for (i, src) in sources.iter().enumerate() {
            let name = str_or(src.get("name").unwrap_or(&Value::Null), "");
            let url = str_or(src.get("url").unwrap_or(&Value::Null), "")
                .replace("{file}", &file);
            self.set_state(&[
                ("status", json!("downloading")),
                ("source", json!(name)),
                ("error", json!("")),
                ("speed", json!(0)),
            ]);
            let st = self.state.clone();
            let mut cb = |r: u64, _t: u64, sp: u64| {
                let mut g = st.lock().unwrap();
                g.insert("received".into(), json!(r));
                g.insert("speed".into(), json!(sp));
            };
            match crate::dlutil::download(
                &url,
                &part,
                total as u64,
                &mut cb,
                i < n - 1,
                "CilantroTab",
            ) {
                Ok(_) => {}
                Err(e) => {
                    if e.is_too_slow() {
                        last_err = format!("{}：{}", name, e.message());
                        self.set_state(&[(
                            "note",
                            json!("上一个源速度过慢，已自动切换下载源"),
                        )]);
                    } else {
                        last_err = format!("{}：{}", name, e.message());
                    }
                    continue;
                }
            }
            self.set_state(&[("status", json!("verifying"))]);
            let want_sha = str_or(entry.get("sha256").unwrap_or(&Value::Null), "");
            if crate::util::sha256_of(&part) != want_sha {
                let _ = std::fs::remove_file(&part);
                last_err = format!("{}：SHA256 校验不通过，已丢弃该文件", name);
                continue;
            }
            let final_path = dl_dir.join(&file);
            if std::fs::rename(&part, &final_path).is_err() {
                last_err = format!("{}：下载文件落盘失败", name);
                continue;
            }
            match install_pkg(&final_path, m, self) {
                Ok(_) => {}
                Err(e) => {
                    last_err = format!("{}：{}", name, e);
                    continue;
                }
            }
            // 下载成功才切换生效清单；官方更新来的清单持久化
            *self.manifest.write().unwrap() = m.clone();
            let builtin_entry = platform_entry(&self.builtin);
            if entry.get("sha256") != builtin_entry.get("sha256") {
                let text = serde_json::to_string(m).unwrap_or_default();
                let _ = std::fs::write(paths::app_home().join("kernel-remote.json"), text);
            }
            self.set_state(&[("status", json!("done")), ("received", json!(total))]);
            return;
        }
        self.set_state(&[
            ("status", json!("error")),
            (
                "error",
                json!(if last_err.is_empty() {
                    "所有下载源都失败".to_string()
                } else {
                    last_err
                }),
            ),
        ]);
    }

    /// 手动导入：用户自选文件直接替换已安装内核，不对清单校验大小/哈希，
    /// 版本号从文件名解析（解析不到记 "manual"，150 参数门控按非 150 处理）。
    pub fn import_any(
        &self,
        pkg_path: &std::path::Path,
        filename: &str,
    ) -> Result<std::path::PathBuf, String> {
        let version = parse_version_from_name(filename).unwrap_or_else(|| "manual".to_string());
        let exe_name = match paths::platform_key() {
            "windows" => "chrome.exe",
            "macos" => "Chromium",
            _ => "chrome",
        };
        let m = json!({
            "name": "fingerprint-chromium",
            "version": version,
            "file": filename,
            "exe_name": exe_name,
            "kind": sniff_kind(pkg_path, filename),
        });
        self.set_state(&[("status", json!("extracting")), ("error", json!(""))]);
        match install_pkg(pkg_path, &m, self) {
            Ok(exe) => {
                self.set_state(&[("status", json!("done"))]);
                Ok(exe)
            }
            Err(e) => {
                self.set_state(&[("status", json!("error")), ("error", json!(e.clone()))]);
                Err(e)
            }
        }
    }

}

/// 从文件名解析四段版本号（如 fingerprint-chromium-150.0.7871.186-x86_64.zip）。
pub fn parse_version_from_name(name: &str) -> Option<String> {
    let bytes = name.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            let mut dots = 0;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                if bytes[i] == b'.' {
                    dots += 1;
                }
                i += 1;
            }
            let cand = name[start..i].trim_end_matches('.');
            if dots >= 3 && cand.split('.').count() == 4 {
                return Some(cand.to_string());
            }
        } else {
            i += 1;
        }
    }
    None
}

/// 按文件头魔数（优先）与扩展名判定内核包类型。
fn sniff_kind(pkg: &std::path::Path, filename: &str) -> &'static str {
    use std::io::Read;
    let mut head = [0u8; 6];
    if let Ok(mut f) = std::fs::File::open(pkg) {
        let _ = f.read_exact(&mut head);
    }
    if head[..2] == [0x50, 0x4b] {
        return "zip";
    }
    if head == [0xfd, b'7', b'z', b'X', b'Z', 0x00] {
        return "tar.xz";
    }
    if head[..2] == [0x1f, 0x8b] {
        return "tar.gz";
    }
    let name = filename.to_lowercase();
    if name.ends_with(".dmg") {
        "dmg"
    } else if name.ends_with(".tar.xz") || name.ends_with(".txz") {
        "tar.xz"
    } else if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        "tar.gz"
    } else {
        "zip"
    }
}

fn version_dir(m: &Value) -> std::path::PathBuf {
    paths::kernels_dir().join(str_or(m.get("version").unwrap_or(&Value::Null), ""))
}

/// 把解开到 tmp 的内核目录转正，并写 .installed 标记。
fn finish_install(
    tmp: &std::path::Path,
    m: &Value,
    exe_name: &str,
) -> Result<std::path::PathBuf, String> {
    let dest = version_dir(m);
    let mut found = find_exe_recursive(tmp, exe_name);
    if found.is_none() {
        for cand in ["chrome.exe", "chrome", "Chromium"] {
            if cand != exe_name {
                found = find_exe_recursive(tmp, cand);
                if found.is_some() {
                    break;
                }
            }
        }
    }
    let exe = match found {
        Some(e) => e,
        None => {
            let _ = std::fs::remove_dir_all(tmp);
            return Err(format!("安装包里找不到 {}，可能下错了包", exe_name));
        }
    };
    let rel = exe.strip_prefix(tmp).unwrap().to_path_buf();
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::rename(tmp, &dest).map_err(|e| e.to_string())?;
    let real_exe = dest.join(&rel);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&real_exe, std::fs::Permissions::from_mode(0o755));
    }
    let _ = std::fs::write(dest.join(".installed"), real_exe.to_string_lossy().as_bytes());
    let version = str_or(m.get("version").unwrap_or(&Value::Null), "");
    let source = if version == "manual" || m.get("sources").is_none() {
        "manual"
    } else {
        "download"
    };
    write_installed_record(&version, &real_exe, source);
    Ok(real_exe)
}

/// 把 zip 解到 tmp。unix 符号链接条目（Chromium.app 的 Framework
/// 链接就是这种）按链接重建——旧实现把链接目标文本写成普通文件，
/// 装完的 .app 是坏的。链接目标必须是相对路径且解析后仍在 tmp
/// 内（防 zip slip 经链接逃逸；正常内核包的链接都在 bundle 内
/// 相对指向），不合规的链接让整个安装明确失败，不静默写坏包。
fn extract_zip_archive<R: std::io::Read + std::io::Seek>(
    z: &mut zip::ZipArchive<R>,
    tmp: &std::path::Path,
) -> Result<(), String> {
    for i in 0..z.len() {
        let mut entry = z.by_index(i).map_err(|e| e.to_string())?;
        let rel = match entry.enclosed_name() {
            Some(p) => p.to_path_buf(),
            None => continue,
        };
        let target = tmp.join(&rel);
        #[cfg(unix)]
        if entry.is_symlink() {
            use std::io::Read;
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf).map_err(|e| e.to_string())?;
            use std::os::unix::ffi::OsStringExt;
            let link = std::path::PathBuf::from(std::ffi::OsString::from_vec(buf));
            let parent = target.parent().unwrap_or(tmp);
            if link.is_absolute() || !lexically_within(tmp, &parent.join(&link)) {
                return Err(format!(
                    "内核包内符号链接指向包外，已拒绝安装：{} -> {}",
                    rel.display(),
                    link.display()
                ));
            }
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            remove_path_if_exists(&target);
            std::os::unix::fs::symlink(&link, &target).map_err(|e| e.to_string())?;
            continue;
        }
        if entry.is_dir() {
            std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
        } else {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            // 同名位置先前是链接时先删掉，避免 File::create 穿链接写到别处。
            if std::fs::symlink_metadata(&target)
                .map(|md| md.file_type().is_symlink())
                .unwrap_or(false)
            {
                let _ = std::fs::remove_file(&target);
            }
            let mut out = std::fs::File::create(&target).map_err(|e| e.to_string())?;
            std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
            #[cfg(unix)]
            {
                if let Some(mode) = entry.unix_mode() {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(
                        &target,
                        std::fs::Permissions::from_mode(mode & 0o7777),
                    );
                }
            }
        }
    }
    Ok(())
}

fn remove_path_if_exists(p: &std::path::Path) {
    if let Ok(md) = std::fs::symlink_metadata(p) {
        if md.is_dir() && !md.file_type().is_symlink() {
            let _ = std::fs::remove_dir_all(p);
        } else {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// 词法判断 path（可含 ./..）解析后是否仍在 base 内，不碰文件系统
/// （链接目标此刻可能还不存在）。
fn lexically_within(base: &std::path::Path, path: &std::path::Path) -> bool {
    fn normalize(p: &std::path::Path) -> Vec<std::ffi::OsString> {
        let mut out: Vec<std::ffi::OsString> = Vec::new();
        for c in p.components() {
            match c {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    out.pop();
                }
                std::path::Component::RootDir => out.push("/".into()),
                std::path::Component::Prefix(pre) => out.push(pre.as_os_str().to_os_string()),
                std::path::Component::Normal(s) => out.push(s.to_os_string()),
            }
        }
        out
    }
    let b = normalize(base);
    let p = normalize(path);
    p.len() >= b.len() && p[..b.len()] == b[..]
}

fn install_zip_pkg(
    pkg: &std::path::Path,
    m: &Value,
    mgr: &KernelMgr,
) -> Result<std::path::PathBuf, String> {
    mgr.set_state(&[("status", json!("extracting"))]);
    let tmp = paths::kernels_dir().join(format!(
        "{}.tmp",
        str_or(m.get("version").unwrap_or(&Value::Null), "")
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let f = std::fs::File::open(pkg).map_err(|e| e.to_string())?;
    let mut z = zip::ZipArchive::new(f).map_err(|e| e.to_string())?;
    extract_zip_archive(&mut z, &tmp)?;
    let entry = platform_entry(m);
    let exe_name = str_or(entry.get("exe_name").unwrap_or(&Value::Null), "chrome.exe");
    finish_install(&tmp, m, &exe_name)
}

fn install_tar_pkg(
    pkg: &std::path::Path,
    m: &Value,
    mgr: &KernelMgr,
) -> Result<std::path::PathBuf, String> {
    mgr.set_state(&[("status", json!("extracting"))]);
    let tmp = paths::kernels_dir().join(format!(
        "{}.tmp",
        str_or(m.get("version").unwrap_or(&Value::Null), "")
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let f = std::fs::File::open(pkg).map_err(|e| e.to_string())?;
    let name = pkg
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if name.ends_with(".tar.xz") || name.ends_with(".txz") {
        let dec = xz2::read::XzDecoder::new(f);
        let mut ar = tar::Archive::new(dec);
        ar.unpack(&tmp).map_err(|e| e.to_string())?;
    } else if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        let dec = flate2::read::GzDecoder::new(f);
        let mut ar = tar::Archive::new(dec);
        ar.unpack(&tmp).map_err(|e| e.to_string())?;
    } else {
        let mut ar = tar::Archive::new(f);
        ar.unpack(&tmp).map_err(|e| e.to_string())?;
    }
    let entry = platform_entry(m);
    let exe_name = str_or(entry.get("exe_name").unwrap_or(&Value::Null), "chrome");
    finish_install(&tmp, m, &exe_name)
}

#[cfg(target_os = "macos")]
fn install_dmg_pkg(
    pkg: &std::path::Path,
    m: &Value,
    mgr: &KernelMgr,
) -> Result<std::path::PathBuf, String> {
    mgr.set_state(&[("status", json!("extracting"))]);
    let ver = str_or(m.get("version").unwrap_or(&Value::Null), "");
    let tmp = paths::kernels_dir().join(format!("{}.tmp", ver));
    let mnt = paths::kernels_dir().join(format!("{}.mnt", ver));
    let _ = std::fs::remove_dir_all(&tmp);
    let _ = std::fs::remove_dir_all(&mnt);
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&mnt).map_err(|e| e.to_string())?;
    let attach = std::process::Command::new("hdiutil")
        .args([
            "attach", "-nobrowse", "-readonly", "-mountpoint",
            &mnt.to_string_lossy(), &pkg.to_string_lossy(),
        ])
        .output()
        .map_err(|e| e.to_string())?;
    if !attach.status.success() {
        let _ = std::fs::remove_dir_all(&tmp);
        let _ = std::fs::remove_dir_all(&mnt);
        return Err("挂载 dmg 失败".to_string());
    }
    let mut app_found: Option<std::path::PathBuf> = None;
    let mut stack = vec![mnt.clone()];
    while let Some(d) = stack.pop() {
        if let Ok(rd) = std::fs::read_dir(&d) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    if p.extension().map(|x| x == "app").unwrap_or(false) {
                        app_found = Some(p.clone());
                    }
                    stack.push(p);
                }
            }
        }
    }
    let app = match app_found {
        Some(a) => a,
        None => {
            let _ = std::process::Command::new("hdiutil")
                .args(["detach", &mnt.to_string_lossy(), "-force"])
                .output();
            let _ = std::fs::remove_dir_all(&tmp);
            let _ = std::fs::remove_dir_all(&mnt);
            return Err("dmg 里找不到 .app，可能下错了包".to_string());
        }
    };
    let app_name = app.file_name().unwrap().to_os_string();
    let copy_res = copy_dir_recursive(&app, &tmp.join(&app_name));
    let _ = std::process::Command::new("hdiutil")
        .args(["detach", &mnt.to_string_lossy(), "-force"])
        .output();
    let _ = std::fs::remove_dir_all(&mnt);
    copy_res?;
    let entry = platform_entry(m);
    let exe_name = str_or(entry.get("exe_name").unwrap_or(&Value::Null), "Chromium");
    let exe = finish_install(&tmp, m, &exe_name)?;
    // 去掉隔离属性（失败不致命）
    let mut app_dir = exe.clone();
    let mut cur = exe.parent().map(|p| p.to_path_buf());
    while let Some(p) = cur {
        if p.extension().map(|x| x == "app").unwrap_or(false) {
            app_dir = p;
            break;
        }
        cur = p.parent().map(|x| x.to_path_buf());
    }
    let _ = std::process::Command::new("xattr")
        .args(["-dr", "com.apple.quarantine", &app_dir.to_string_lossy()])
        .output();
    Ok(exe)
}

#[cfg(target_os = "macos")]
fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    for e in std::fs::read_dir(src).map_err(|e| e.to_string())?.flatten() {
        let p = e.path();
        let target = dst.join(e.file_name());
        let ft = e.file_type().map_err(|e| e.to_string())?;
        if ft.is_symlink() {
            #[cfg(unix)]
            {
                let link = std::fs::read_link(&p).map_err(|e| e.to_string())?;
                let _ = std::fs::remove_file(&target);
                std::os::unix::fs::symlink(&link, &target).map_err(|e| e.to_string())?;
            }
        } else if ft.is_dir() {
            copy_dir_recursive(&p, &target)?;
        } else {
            std::fs::copy(&p, &target).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn install_dmg_pkg(
    _pkg: &std::path::Path,
    _m: &Value,
    _mgr: &KernelMgr,
) -> Result<std::path::PathBuf, String> {
    Err("dmg 内核包只能在 macOS 上安装".to_string())
}

fn install_pkg(
    pkg: &std::path::Path,
    m: &Value,
    mgr: &KernelMgr,
) -> Result<std::path::PathBuf, String> {
    let entry = platform_entry(m);
    let kind = str_or(entry.get("kind").unwrap_or(&Value::Null), "").to_lowercase();
    let name = pkg
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if kind == "dmg" || name.ends_with(".dmg") {
        return install_dmg_pkg(pkg, m, mgr);
    }
    if ["tar.xz", "tar.gz", "tar"].contains(&kind.as_str())
        || name.ends_with(".tar.xz")
        || name.ends_with(".tar.gz")
        || name.ends_with(".tgz")
        || name.ends_with(".txz")
    {
        return install_tar_pkg(pkg, m, mgr);
    }
    install_zip_pkg(pkg, m, mgr)
}

/// 当前生效的 sing-box 版本：实测运行二进制解析（按路径+大小+修改时间缓存），
/// 探测失败才回退版本标记文件/内置版本；没装返回空串。
pub fn current_singbox_version() -> String {
    let bin = match paths::singbox_bin() {
        Some(b) => b,
        None => return String::new(),
    };
    static CACHE: std::sync::OnceLock<Mutex<Option<(String, String)>>> =
        std::sync::OnceLock::new();
    let meta = std::fs::metadata(&bin).ok();
    let key = format!(
        "{}|{}|{}",
        bin.to_string_lossy(),
        meta.as_ref().map(|m| m.len()).unwrap_or(0),
        meta.as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0)
    );
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(g) = cache.lock() {
        if let Some((k, v)) = g.as_ref() {
            if *k == key && !v.is_empty() {
                return v.clone();
            }
        }
    }
    let probed = crate::singboxmgr::detect_version(&bin);
    if !probed.is_empty() {
        if let Ok(mut g) = cache.lock() {
            *g = Some((key, probed.clone()));
        }
        return probed;
    }
    for fname in ["singbox-version.json", "singbox-update.json"] {
        if let Some(Value::Object(m)) = read_json(&paths::app_home().join(fname)) {
            let v = str_or(m.get("version").unwrap_or(&Value::Null), "");
            if !v.is_empty() {
                return v;
            }
        }
    }
    BUNDLED_SINGBOX_VERSION.to_string()
}

/// GET /api/kernel/status 的 data：下载状态机初值 + 安装状态 + singbox_version。
pub fn status() -> Value {
    let manifest = active_manifest();
    let entry = platform_entry(&manifest);
    let size = py_int_or0(entry.get("size").unwrap_or(&Value::Null));
    let exe = installed_exe();
    let source_names: Vec<Value> = all_sources(&manifest)
        .iter()
        .map(|s| {
            json!(s
                .get("name")
                .map(|v| str_or(v, ""))
                .unwrap_or_default())
        })
        .collect();
    json!({
        "status": "idle",
        "source": "",
        "received": 0,
        "total": size,
        "error": "",
        "speed": 0,
        "note": "",
        "installed": exe.is_some(),
        "exe": exe.map(|p| p.to_string_lossy().to_string()).unwrap_or_default(),
        // 可用版本按本平台条目显示；缺本平台条目时为 null。
        "version": entry.get("version").cloned().unwrap_or(Value::Null),
        "installed_version": installed_version(),
        "size": size,
        "sources": source_names,
        "singbox": paths::singbox_bin().map(|p| p.to_string_lossy().to_string()).unwrap_or_default(),
        "singbox_version": current_singbox_version(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_version_from_filenames() {
        assert_eq!(
            parse_version_from_name("fingerprint-chromium-150.0.7871.186-x86_64.zip").as_deref(),
            Some("150.0.7871.186")
        );
        assert_eq!(
            parse_version_from_name("ungoogled-chromium_148.0.7778.215-1.1_windows_x64.zip")
                .as_deref(),
            Some("148.0.7778.215")
        );
        assert_eq!(parse_version_from_name("kernel.zip"), None);
        assert_eq!(parse_version_from_name("chrome-150.zip"), None);
    }

    #[test]
    fn validate_manifest_shapes() {
        assert!(validate_manifest(&json!({
            "version": "148.0.7778.215",
            "sources": [{"name": "x", "url": "https://example.com/{file}"}],
            "platforms": {"linux": {"file": "a.tar.xz"}}
        })));
        assert!(!validate_manifest(&json!({"version": "1"})));
        assert!(!validate_manifest(&json!({})));
    }

    #[test]
    fn platform_entry_never_falls_back_to_top_level() {
        let key = paths::kernel_platform_key();
        let sha = "a".repeat(64);
        // 带 platforms 但缺本平台：空条目，绝不回退顶层（Windows 包）。
        let missing = json!({
            "version": "150.0.7871.186",
            "file": "win.zip",
            "platforms": { "no-such-platform": { "file": "other.zip" } }
        });
        assert_eq!(platform_entry(&missing), json!({}));
        // 本平台条目存在且可下载：取它并补 version。
        let mut platforms = serde_json::Map::new();
        platforms.insert(
            key.to_string(),
            json!({ "file": "mine.zip", "size": 3, "sha256": sha }),
        );
        let present = json!({
            "version": "150.0.7871.186",
            "file": "win.zip",
            "platforms": Value::Object(platforms)
        });
        let entry = platform_entry(&present);
        assert_eq!(entry.get("file").unwrap(), "mine.zip");
        assert_eq!(entry.get("version").unwrap(), "150.0.7871.186");
        // 扁平清单（手动导入等，无 platforms）：顶层即条目，不受占位门控。
        let flat = json!({ "version": "manual", "file": "x.zip", "exe_name": "chrome" });
        assert_eq!(platform_entry(&flat), flat);
    }

    #[test]
    fn platform_entry_splits_macos_by_arch() {
        let sha = "b".repeat(64);
        let manifest = json!({
            "version": "150.0.7871.186",
            "file": "win.zip",
            "platforms": {
                "windows": { "file": "win.zip", "size": 1, "sha256": sha },
                "macos-arm64": { "file": "mac-arm64.zip", "size": 2, "sha256": sha },
                "macos-x64": { "file": "mac-x64.zip", "size": 3, "sha256": sha },
                "linux": { "file": "linux.tar.xz", "size": 4, "sha256": sha }
            }
        });
        // 双架构各取各的包，互不串。
        let arm = platform_entry_for(&manifest, "macos-arm64");
        assert_eq!(arm.get("file").unwrap(), "mac-arm64.zip");
        assert_eq!(arm.get("version").unwrap(), "150.0.7871.186");
        let x64 = platform_entry_for(&manifest, "macos-x64");
        assert_eq!(x64.get("file").unwrap(), "mac-x64.zip");
        // 旧版只认 "macos" 键的清单形态：新清单已无此键，明确无可用内核。
        assert_eq!(platform_entry_for(&manifest, "macos"), json!({}));
        // 非 Mac 键不受影响。
        assert_eq!(
            platform_entry_for(&manifest, "windows").get("file").unwrap(),
            "win.zip"
        );
        assert_eq!(
            platform_entry_for(&manifest, "linux").get("file").unwrap(),
            "linux.tar.xz"
        );
    }

    #[test]
    fn placeholder_entry_is_not_downloadable() {
        let sha = "c".repeat(64);
        // 内核未就绪的占位条目（pending + 空 sha + size 0）：无可用内核。
        let pending = json!({
            "version": "150.0.7871.186",
            "platforms": {
                "macos-arm64": {
                    "file": "fingerprint-chromium-150.0.7871.186-macos-arm64.zip",
                    "sha256": "", "size": 0, "exe_name": "Chromium",
                    "kind": "zip", "pending": true
                }
            }
        });
        assert_eq!(platform_entry_for(&pending, "macos-arm64"), json!({}));
        // 填了 sha/size 但 pending 还在：仍不可用（发包时须一并去掉）。
        let mut still = pending.clone();
        still["platforms"]["macos-arm64"]["sha256"] = json!(sha);
        still["platforms"]["macos-arm64"]["size"] = json!(123);
        assert_eq!(platform_entry_for(&still, "macos-arm64"), json!({}));
        // 去掉 pending 且 sha/size 齐全：可用。
        let mut ready = still.clone();
        ready["platforms"]["macos-arm64"]
            .as_object_mut()
            .unwrap()
            .remove("pending");
        assert_eq!(
            platform_entry_for(&ready, "macos-arm64").get("size").unwrap(),
            123
        );
        // sha 形状不对 / size 不为正：同样 fail-closed。
        let mut bad_sha = ready.clone();
        bad_sha["platforms"]["macos-arm64"]["sha256"] = json!("xyz");
        assert_eq!(platform_entry_for(&bad_sha, "macos-arm64"), json!({}));
        let mut bad_size = ready.clone();
        bad_size["platforms"]["macos-arm64"]["size"] = json!(0);
        assert_eq!(platform_entry_for(&bad_size, "macos-arm64"), json!({}));
    }
    #[cfg(unix)]
    #[test]
    fn zip_symlinks_are_rebuilt_not_written_as_files() {
        use std::io::Write;
        // 仿 Chromium.app Framework 结构：实体文件 + Versions/Current
        // 目录链接 + 顶层文件链接。
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut buf);
            let file_opts = zip::write::SimpleFileOptions::default()
                .unix_permissions(0o100755);
            let link_opts = zip::write::SimpleFileOptions::default()
                .unix_permissions(0o120777);
            let fw = "Chromium.app/Contents/Frameworks/F.framework";
            zw.start_file(format!("{}/Versions/150/F", fw), file_opts).unwrap();
            zw.write_all(b"framework-binary").unwrap();
            zw.add_symlink(format!("{}/Versions/Current", fw), "150", link_opts).unwrap();
            zw.add_symlink(format!("{}/F", fw), "Versions/Current/F", link_opts).unwrap();
            zw.start_file("Chromium.app/Contents/MacOS/Chromium", file_opts).unwrap();
            zw.write_all(b"exe").unwrap();
            zw.finish().unwrap();
        }
        let tmp = std::env::temp_dir().join(format!(
            "ct-zip-link-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        buf.set_position(0);
        let mut z = zip::ZipArchive::new(buf).unwrap();
        extract_zip_archive(&mut z, &tmp).unwrap();
        let fw = tmp.join("Chromium.app/Contents/Frameworks/F.framework");
        // 链接是真链接、目标正确、穿链接能读到实体内容。
        assert!(std::fs::symlink_metadata(fw.join("Versions/Current"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::read_link(fw.join("Versions/Current")).unwrap(),
            std::path::PathBuf::from("150")
        );
        assert!(std::fs::symlink_metadata(fw.join("F"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(fw.join("F")).unwrap(), b"framework-binary");
        assert_eq!(
            std::fs::read(tmp.join("Chromium.app/Contents/MacOS/Chromium")).unwrap(),
            b"exe"
        );
        let _ = std::fs::remove_dir_all(&tmp);

        // 指向包外的链接：明确拒绝，不写出逃逸链接。
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut buf);
            let link_opts = zip::write::SimpleFileOptions::default()
                .unix_permissions(0o120777);
            zw.add_symlink("evil", "../../etc", link_opts).unwrap();
            zw.finish().unwrap();
        }
        let tmp2 = std::env::temp_dir().join(format!(
            "ct-zip-link-test2-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp2);
        std::fs::create_dir_all(&tmp2).unwrap();
        buf.set_position(0);
        let mut z = zip::ZipArchive::new(buf).unwrap();
        assert!(extract_zip_archive(&mut z, &tmp2).is_err());
        assert!(std::fs::symlink_metadata(tmp2.join("evil")).is_err());
        let _ = std::fs::remove_dir_all(&tmp2);
    }

    #[test]
    fn bundled_manifest_entries_are_complete_or_pending() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../resources/kernel.json");
        let m: Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert!(validate_manifest(&m));
        // 已发布的 Windows/Linux 条目必须可下载。
        for key in ["windows", "linux"] {
            assert_ne!(platform_entry_for(&m, key), json!({}), "key={}", key);
        }
        // Mac 双架构条目：要么 pending 占位（明确不可用），
        // 要么已填实（可下载），不允许半填状态对外。
        for key in ["macos-arm64", "macos-x64"] {
            let e = &m["platforms"][key];
            assert!(e.is_object(), "key={}", key);
            if truthy(e.get("pending").unwrap_or(&Value::Null)) {
                assert_eq!(platform_entry_for(&m, key), json!({}), "key={}", key);
            } else {
                assert_ne!(platform_entry_for(&m, key), json!({}), "key={}", key);
            }
        }
        // 旧单键 macos 条目已删除，不再保留。
        assert!(m["platforms"].get("macos").is_none());
    }

}
