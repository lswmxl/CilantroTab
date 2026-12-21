//! 环境导入导出：自有 .cttap 格式（zip 容器 + 清单），兼容旧 .ctenv。
//! 与现版 transfer.py 对齐：config/full 两档、剔除字段、档案剔缓存、
//! CDP 抓 Cookie、导入重领编号、出口记录随包恢复。

use crate::cdp;
use crate::paths;
use crate::procutil;
use crate::proxycache;
use crate::store;
use crate::util::{py_int_or0, str_or, truthy};
use serde_json::{json, Map, Value};
use std::io::{Read, Write};
use std::process::{Command, Stdio};

pub const FORMAT: &str = "cilantrotab-cttap";
pub const LEGACY_FORMATS: [&str; 1] = ["cilantrotab-ctenv"];
pub const FORMAT_VERSION: i64 = 1;
pub const PENDING_COOKIES: &str = "pending-cookies.json";

const EXCLUDE_DIRS: [&str; 7] = [
    "Cache",
    "Code Cache",
    "GPUCache",
    "DawnCache",
    "GrShaderCache",
    "ShaderCache",
    "BrowserMetrics",
];
const EXCLUDE_FILES: [&str; 4] = ["SingletonLock", "SingletonCookie", "SingletonSocket", "lockfile"];
const CONFIG_DROP: [&str; 8] = [
    "id",
    "proxy_port",
    "last_opened",
    "created_at",
    "cdp_port",
    "persona",
    "health",
    "saved_tabs",
];

type TErr = (u16, String);

fn terr(msg: impl Into<String>) -> TErr {
    (500, msg.into())
}

pub fn exports_dir() -> std::path::PathBuf {
    let d = paths::app_home().join("exports");
    let _ = std::fs::create_dir_all(&d);
    d
}

fn export_config(tap: &Map<String, Value>) -> Value {
    let mut out = Map::new();
    for (k, v) in tap {
        if !CONFIG_DROP.contains(&k.as_str()) {
            out.insert(k.clone(), v.clone());
        }
    }
    Value::Object(out)
}

/// 无头拉起该环境的浏览器一次，用 CDP 抓全部 Cookie 后关掉。
fn capture_cookies(tap: &Map<String, Value>) -> Result<Vec<Value>, TErr> {
    let exe = crate::kernel::chrome_exe_builtin()
        .ok_or_else(|| terr("内核未安装，无法抓取 Cookie"))?;
    let tap_id = str_or(tap.get("id").unwrap_or(&Value::Null), "");
    let profile = store::profile_dir(&tap_id);
    let port = cdp::free_port();
    let mut args: Vec<String> = vec![
        exe.to_string_lossy().to_string(),
        format!("--user-data-dir={}", profile.to_string_lossy()),
        "--headless=new".into(),
        format!("--remote-debugging-port={}", port),
        "--remote-allow-origins=*".into(),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        "--disable-gpu".into(),
    ];
    // 测试台注入（如 --no-sandbox）：产品运行时环境变量为空，等价现版
    // CAPTURE_EXTRA_ARGS=[] 的行为。
    let extra_env = std::env::var("CILANTROTAB_CAPTURE_EXTRA_ARGS").unwrap_or_default();
    if !extra_env.trim().is_empty() {
        args.extend(crate::util::shlex_split(extra_env.trim(), true));
    }
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    procutil::configure_spawn(&mut cmd, true);
    let mut proc = cmd.spawn().map_err(|e| terr(e.to_string()))?;
    let result = (|| -> Result<Vec<Value>, TErr> {
        if !cdp::wait_ready(port, 40) {
            return Err(terr(format!(
                "环境「{}」的浏览器启动超时，Cookie 未抓取",
                str_or(tap.get("name").unwrap_or(&Value::Null), "")
            )));
        }
        cdp::get_cookies(port).map_err(terr)
    })();
    cdp::close_browser(port);
    if !procutil::wait_timeout(&mut proc, std::time::Duration::from_secs(3)) {
        #[cfg(unix)]
        procutil::kill_group(&mut proc, libc::SIGTERM);
        #[cfg(not(unix))]
        procutil::terminate_child(&mut proc);
        if !procutil::wait_timeout(&mut proc, std::time::Duration::from_secs(8)) {
            let _ = proc.kill();
        }
    }
    result
}

fn safe_filename(name: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for c in name.trim().chars() {
        let bad = matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            || c.is_whitespace();
        if bad {
            if !last_dash {
                out.push('-');
                last_dash = true;
            }
        } else {
            out.push(c);
            last_dash = false;
        }
    }
    let trimmed = out.trim_matches('-');
    let s: String = trimmed.chars().take(40).collect();
    if s.is_empty() {
        "tap".to_string()
    } else {
        s
    }
}

fn stamp_now() -> String {
    // 本地时间戳（%Y%m%d-%H%M%S）：用系统 date 命令取，避免引入时间库；
    // 失败时回落固定串（仅影响多环境打包文件名）。
    match std::process::Command::new("date")
        .args(["+%Y%m%d-%H%M%S"])
        .output()
    {
        Ok(o) => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if s.len() == 15 {
                s
            } else {
                "00000000-000000".to_string()
            }
        }
        Err(_) => "00000000-000000".to_string(),
    }
}

fn walk_files(dir: &std::path::Path, base: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let mut entries: Vec<std::path::PathBuf> = match std::fs::read_dir(dir) {
        Ok(rd) => rd.flatten().map(|e| e.path()).collect(),
        Err(_) => return,
    };
    entries.sort();
    for p in entries {
        if p.is_dir() {
            walk_files(&p, base, out);
        } else if p.is_file() {
            out.push(p);
        }
    }
}

pub fn export_package(
    tap_ids: &[String],
    mode: &str,
    is_running: &dyn Fn(&str) -> bool,
    out_path: Option<std::path::PathBuf>,
) -> Result<std::path::PathBuf, TErr> {
    if mode != "config" && mode != "full" {
        return Err(terr("导出档位不对"));
    }
    let mut taps: Vec<Map<String, Value>> = Vec::new();
    for tap_id in tap_ids {
        let tap = match store::get_tap(tap_id) {
            Some(t) => t,
            None => return Err(terr(format!("环境不存在：{}", tap_id))),
        };
        let tap_obj = tap.as_object().cloned().unwrap_or_default();
        if mode == "full" && is_running(tap_id) {
            return Err(terr(format!(
                "环境「{}」正在运行，整包导出前请先停止它",
                str_or(tap_obj.get("name").unwrap_or(&Value::Null), "")
            )));
        }
        taps.push(tap_obj);
    }
    if taps.is_empty() {
        return Err(terr("没有选中任何环境"));
    }
    let fname = if taps.len() == 1 {
        format!(
            "{}.cttap",
            safe_filename(&str_or(taps[0].get("name").unwrap_or(&Value::Null), ""))
        )
    } else {
        format!("cilantrotab-taps-{}.cttap", stamp_now())
    };
    let out = match out_path {
        Some(p) => {
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            p
        }
        None => exports_dir().join(&fname),
    };
    let mut manifest = json!({
        "format": FORMAT,
        "version": FORMAT_VERSION,
        "app": crate::updates::VERSION,
        "exported_at": crate::util::now_ts(),
        "mode": mode,
        "taps": [],
    });
    let file = std::fs::File::create(&out).map_err(|e| terr(e.to_string()))?;
    let mut z = zip::ZipWriter::new(file);
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    let manifest_taps = manifest
        .get_mut("taps")
        .unwrap()
        .as_array_mut()
        .unwrap();
    for (i, tap) in taps.iter().enumerate() {
        let key = format!("e{}", i + 1);
        let mut entry = json!({
            "key": key,
            "config": export_config(tap),
            "has_profile": false,
        });
        let link = str_or(tap.get("proxy_link").unwrap_or(&Value::Null), "")
            .trim()
            .to_string();
        if !link.is_empty() {
            if let Some(rec) = proxycache::get(&link) {
                let mut m = Map::new();
                for k in [
                    "ok",
                    "ip",
                    "country",
                    "region",
                    "timezone",
                    "protocol",
                    "encrypted",
                    "checked_at",
                    "error",
                ] {
                    m.insert(k.into(), rec.get(k).cloned().unwrap_or(Value::Null));
                }
                entry
                    .as_object_mut()
                    .unwrap()
                    .insert("exit".into(), Value::Object(m));
            }
        }
        if mode == "full" {
            let tap_id = str_or(tap.get("id").unwrap_or(&Value::Null), "");
            let profile = store::profile_dir(&tap_id);
            if profile.is_dir() {
                let cookies = capture_cookies(tap)?;
                z.start_file(format!("profiles/{}.cookies.json", key), opts)
                    .map_err(|e| terr(e.to_string()))?;
                z.write_all(serde_json::to_string(&Value::Array(cookies))
                    .unwrap_or_default()
                    .as_bytes())
                    .map_err(|e| terr(e.to_string()))?;
                let mut files = Vec::new();
                walk_files(&profile, &profile, &mut files);
                files.sort();
                for fp in files {
                    let rel = fp.strip_prefix(&profile).unwrap().to_path_buf();
                    let parts: Vec<String> = rel
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy().to_string())
                        .collect();
                    if parts.iter().any(|p| EXCLUDE_DIRS.contains(&p.as_str())) {
                        continue;
                    }
                    let fname2 = fp
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    if EXCLUDE_FILES.contains(&fname2.as_str()) || fname2 == PENDING_COOKIES {
                        continue;
                    }
                    let rel_posix = parts.join("/");
                    z.start_file(format!("profiles/{}/{}", key, rel_posix), opts)
                        .map_err(|e| terr(e.to_string()))?;
                    let data = std::fs::read(&fp).map_err(|e| terr(e.to_string()))?;
                    z.write_all(&data).map_err(|e| terr(e.to_string()))?;
                }
                entry
                    .as_object_mut()
                    .unwrap()
                    .insert("has_profile".into(), json!(true));
            }
        }
        manifest_taps.push(entry);
    }
    z.start_file("manifest.json", opts)
        .map_err(|e| terr(e.to_string()))?;
    z.write_all(
        serde_json::to_string_pretty(&manifest)
            .unwrap_or_default()
            .as_bytes(),
    )
    .map_err(|e| terr(e.to_string()))?;
    z.finish().map_err(|e| terr(e.to_string()))?;
    Ok(out)
}

pub fn import_package(pkg_path: &std::path::Path) -> Result<Vec<Value>, TErr> {
    let file = std::fs::File::open(pkg_path).map_err(|e| terr(e.to_string()))?;
    let mut z = match zip::ZipArchive::new(file) {
        Ok(z) => z,
        Err(_) => return Err(terr("文件不是有效的 .cttap 环境包")),
    };
    let manifest: Value = {
        let mut entry = match z.by_name("manifest.json") {
            Ok(e) => e,
            Err(_) => return Err(terr("包里缺少清单，不是 CilantroTab 的环境包")),
        };
        let mut text = String::new();
        entry
            .read_to_string(&mut text)
            .map_err(|e| terr(e.to_string()))?;
        serde_json::from_str(&text).map_err(|e| (400, e.to_string()))?
    };
    let fmt = str_or(manifest.get("format").unwrap_or(&Value::Null), "");
    if fmt != FORMAT && !LEGACY_FORMATS.contains(&fmt.as_str()) {
        return Err(terr("格式不认识：这不是 CilantroTab 的环境包"));
    }
    if py_int_or0(manifest.get("version").unwrap_or(&Value::Null)) > FORMAT_VERSION {
        return Err(terr("这个包的格式版本比当前软件新，请先升级 CilantroTab"));
    }
    let mut names: Vec<String> = Vec::new();
    for i in 0..z.len() {
        if let Ok(e) = z.by_index(i) {
            names.push(e.name().to_string());
        }
    }
    let mut created: Vec<Value> = Vec::new();
    let entries: Vec<Value> = manifest
        .get("taps")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    for entry in &entries {
        let mut config: Map<String, Value> = entry
            .get("config")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        // 导入环境身份来自别处，未带规则时按 148 保身份（包内带了则尊重包内值）
        if !config.contains_key("gpu_rule") {
            config.insert("gpu_rule".into(), json!(148));
        }
        let tap = store::create_tap(&config)?;
        let tap_obj = tap.as_object().cloned().unwrap_or_default();
        let new_id = str_or(tap_obj.get("id").unwrap_or(&Value::Null), "");
        if let Some(rec) = entry.get("exit").filter(|v| v.is_object()) {
            let link = str_or(config.get("proxy_link").unwrap_or(&Value::Null), "")
                .trim()
                .to_string();
            if !link.is_empty() {
                proxycache::put_import(&link, rec);
            }
        }
        if truthy(entry.get("has_profile").unwrap_or(&Value::Null)) {
            let key = str_or(entry.get("key").unwrap_or(&Value::Null), "");
            let prefix = format!("profiles/{}/", key);
            let dest = store::profile_dir(&new_id);
            let _ = std::fs::create_dir_all(&dest);
            for name in &names {
                if !name.starts_with(&prefix) || name.ends_with('/') {
                    continue;
                }
                let rel = &name[prefix.len()..];
                let bad = rel
                    .split('/')
                    .any(|p| p == ".." || p.is_empty())
                    || rel.starts_with('/');
                if bad {
                    continue;
                }
                let target = dest.join(rel);
                if let Some(parent) = target.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let mut src = match z.by_name(name) {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                let mut buf = Vec::new();
                if src.read_to_end(&mut buf).is_ok() {
                    let _ = std::fs::write(&target, &buf);
                }
            }
            let ck_name = format!("profiles/{}.cookies.json", key);
            if names.contains(&ck_name) {
                let cookies: Vec<Value> = (|| {
                    let mut src = z.by_name(&ck_name).ok()?;
                    let mut text = String::new();
                    src.read_to_string(&mut text).ok()?;
                    match serde_json::from_str::<Value>(&text) {
                        Ok(Value::Array(a)) => Some(a),
                        _ => None,
                    }
                })()
                .unwrap_or_default();
                if !cookies.is_empty() {
                    let _ = std::fs::write(
                        dest.join(PENDING_COOKIES),
                        serde_json::to_string(&Value::Array(cookies)).unwrap_or_default(),
                    );
                }
            }
        }
        created.push(json!({
            "id": new_id,
            "name": str_or(tap_obj.get("name").unwrap_or(&Value::Null), ""),
        }));
    }
    Ok(created)
}
