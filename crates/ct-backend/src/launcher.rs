//! Chromium 进程管理：按环境配置拼 fingerprint-chromium 启动参数，启停单个环境。
//! 与现版 launcher.py 逐项对齐（参数顺序、Preferences 写入、CDP 回填、
//! Cookie 注入、POSIX 进程组回收 / Windows taskkill）。

use crate::cdp;
use crate::kernel::KernelMgr;
use crate::paths;
use crate::procutil;
use crate::proxy::{parse_proxy_link, ProxyManager};
use crate::store;
use crate::util::{py_float, py_int, py_int_or0, py_str, shlex_split, str_or, truthy};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

pub const PENDING_COOKIES: &str = "pending-cookies.json";

type ApiErr = (u16, String);

fn bool_default_true(tap: &Map<String, Value>, key: &str) -> bool {
    match tap.get(key) {
        None => true,
        Some(v) => truthy(v),
    }
}

fn py_float_str(f: f64) -> String {
    if f.is_finite() && f == f.trunc() && f.abs() < 1e16 {
        format!("{:.1}", f)
    } else {
        format!("{}", f)
    }
}

pub fn build_args(
    tap: &Map<String, Value>,
    exe: &str,
    proxy_port: Option<i64>,
) -> Result<Vec<String>, ApiErr> {
    let g = |k: &str| tap.get(k).cloned().unwrap_or(Value::Null);
    let mut args: Vec<String> = vec![
        exe.to_string(),
        format!(
            "--user-data-dir={}",
            store::profile_dir(&str_or(&g("id"), "")).to_string_lossy()
        ),
        format!("--fingerprint={}", py_str(&g("seed"))),
        format!("--fingerprint-platform={}", py_str(&g("platform"))),
        format!("--lang={}", py_str(&g("language"))),
        format!("--timezone={}", py_str(&g("timezone"))),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        "--hide-crash-restore-bubble".into(),
        "--disable-session-crashed-bubble".into(),
        "--disable-crashpad".into(),
        "--disable-crash-reporter".into(),
    ];
    // 有标签页快照时按快照恢复（见 monitor），不再叠 --restore-last-session
    // 免得重复开页；无快照走 Chromium 自身会话恢复。
    let saved_tabs = restorable_tabs(tap);
    if saved_tabs.is_empty() {
        args.push("--restore-last-session".into());
    }
    // macOS 点红点只关窗口不退进程：关后台模式辅助退出，
    // 真正收尾靠 monitor 盯页面 target 消失后收进程。
    if cfg!(target_os = "macos") {
        args.push("--disable-background-mode".into());
    }
    if tap.get("gpu_accel").and_then(|v| v.as_str()) != Some("on") {
        args.push("--disable-gpu".into());
        args.push("--enable-unsafe-swiftshader".into());
    }
    let wrtc = str_or(&g("webrtc_policy"), "default");
    if wrtc == "public" {
        args.push("--force-webrtc-ip-handling-policy=default_public_interface_only".into());
    } else if wrtc == "noudp" {
        args.push("--force-webrtc-ip-handling-policy=disable_non_proxied_udp".into());
    }
    let mut spoof_off: Vec<&str> = Vec::new();
    if !bool_default_true(tap, "noise_webgl") {
        spoof_off.push("gpu");
    }
    if !bool_default_true(tap, "noise_canvas") {
        spoof_off.push("canvas");
    }
    if !bool_default_true(tap, "noise_audio") {
        spoof_off.push("audio");
    }
    if !bool_default_true(tap, "noise_clientrects") {
        spoof_off.push("clientrects");
    }
    if !bool_default_true(tap, "noise_font") {
        spoof_off.push("font");
    }
    if !spoof_off.is_empty() {
        args.push(format!("--disable-spoofing={}", spoof_off.join(",")));
    }
    let cores = py_int_or0(&g("cpu_cores"));
    if cores > 0 {
        args.push(format!("--fingerprint-hardware-concurrency={}", cores));
    }
    if truthy(&g("disable_webgpu")) {
        args.push("--disable-features=WebGPU".into());
        args.push("--disable-unsafe-webgpu".into());
    }
    if let Some(arg) = store::platform_version_arg(tap) {
        args.push(arg);
    }
    // 品牌/UA 版本/gpu-rule 统一由 store 按已装内核版本门控
    args.extend(store::brand_version_args(tap));
    let dpr_v = g("dpr");
    let dpr = if truthy(&dpr_v) {
        match py_float(&dpr_v) {
            Some(f) => f,
            None => {
                return Err((
                    400,
                    format!("could not convert string to float: '{}'", py_str(&dpr_v)),
                ))
            }
        }
    } else {
        1.0
    };
    if dpr != 1.0 {
        args.push(format!("--force-device-scale-factor={}", py_float_str(dpr)));
    }
    let window = str_or(&g("window"), "maximized");
    if window == "maximized" {
        args.push("--start-maximized".into());
    } else if window.contains('x') {
        args.push(format!("--window-size={}", window.replace('x', ",")));
    }
    if let Some(port) = proxy_port {
        args.push(format!("--proxy-server=socks5://127.0.0.1:{}", port));
        let sep = if cfg!(windows) { ";" } else { "," };
        args.push(format!("--proxy-bypass-list=127.0.0.1{}localhost", sep));
    }
    let extra = str_or(&g("extra_flags"), "").trim().to_string();
    if !extra.is_empty() {
        args.extend(shlex_split(&extra, !cfg!(windows)));
    }
    args.extend(saved_tabs);
    Ok(args)
}

/// 可恢复的标签页 URL：只留 http/https/file，上限 20 条。
fn restorable_tabs(tap: &Map<String, Value>) -> Vec<String> {
    match tap.get("saved_tabs") {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|v| v.as_str())
            .map(|u| u.trim().to_string())
            .filter(|u| {
                u.len() <= 2048
                    && (u.starts_with("http://")
                        || u.starts_with("https://")
                        || u.starts_with("file://"))
            })
            .take(20)
            .collect(),
        _ => Vec::new(),
    }
}

/// 从 /json/list 目标里抽标签页快照；exclude_prefix 为自检页地址前缀，不入快照。
fn tabs_from_targets(targets: &Value, exclude_prefix: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(arr) = targets.as_array() {
        for t in arr {
            if t.get("type").and_then(|v| v.as_str()) != Some("page") {
                continue;
            }
            let url = str_or(t.get("url").unwrap_or(&Value::Null), "");
            if !exclude_prefix.is_empty() && url.starts_with(exclude_prefix) {
                continue;
            }
            if url.len() <= 2048
                && (url.starts_with("http://")
                    || url.starts_with("https://")
                    || url.starts_with("file://"))
            {
                out.push(url);
            }
            if out.len() >= 20 {
                break;
            }
        }
    }
    out
}

fn accept_chain(lang: &str) -> String {
    let base = lang.split('-').next().unwrap_or("");
    let second = if base != "en" && base != lang { base } else { "" };
    let mut parts: Vec<&str> = Vec::new();
    for cand in [lang, second, "en-US", "en"] {
        if !cand.is_empty() && !parts.contains(&cand) {
            parts.push(cand);
        }
    }
    parts.join(",")
}

/// 把语言链与 app_locale 同步进一份偏好 Map 的 intl 节，返回是否有改动。
/// app_locale 正位在 Local State（prefs::kApplicationLocale），Preferences
/// 里也写一份无害；Intl 默认区域实际靠进程环境变量（store::locale_env），
/// 台架实测单写 app_locale 不足以让 Intl 跟随。
fn sync_intl_prefs(prefs: &mut Map<String, Value>, lang: &str) -> bool {
    let chain = accept_chain(lang);
    let mut intl: Map<String, Value> = match prefs.get("intl") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    let mut changed = false;
    for (key, want) in [
        ("accept_languages", chain.as_str()),
        ("selected_languages", chain.as_str()),
        ("app_locale", lang),
    ] {
        if intl.get(key).and_then(|v| v.as_str()) != Some(want) {
            intl.insert(key.into(), json!(want));
            changed = true;
        }
    }
    if changed {
        prefs.insert("intl".into(), Value::Object(intl));
    }
    changed
}

/// 启动前把 Do Not Track 与语言链写进档案 Preferences（写坏不挡启动）。
pub fn apply_launch_prefs(tap_id: &str, tap: &Map<String, Value>) {
    let _ = (|| -> Result<(), String> {
        let prefs_path = store::profile_dir(tap_id)
            .join("Default")
            .join("Preferences");
        let mut prefs: Map<String, Value> = if prefs_path.is_file() {
            match crate::util::read_json(&prefs_path) {
                Some(Value::Object(m)) => m,
                _ => Map::new(),
            }
        } else {
            Map::new()
        };
        let mut changed = false;
        let mode = str_or(
            tap.get("dnt").unwrap_or(&Value::Null),
            "default",
        );
        if mode == "on" || mode == "off" {
            let want = Value::Bool(mode == "on");
            if prefs.get("enable_do_not_track") != Some(&want) {
                prefs.insert("enable_do_not_track".into(), want);
                changed = true;
            }
        }
        // 关后台模式：关最后一个窗口即退进程（macOS 红点收尾辅助）
        let bg = json!({"enabled": false});
        if prefs.get("background_mode") != Some(&bg) {
            prefs.insert("background_mode".into(), bg);
            changed = true;
        }
        let lang = str_or(tap.get("language").unwrap_or(&Value::Null), "")
            .trim()
            .to_string();
        if !lang.is_empty() && sync_intl_prefs(&mut prefs, &lang) {
            changed = true;
        }
        if changed {
            if let Some(parent) = prefs_path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let text = serde_json::to_string(&Value::Object(prefs)).unwrap_or_default();
            crate::util::atomic_write_text(&prefs_path, &text).map_err(|e| e.to_string())?;
        }
        // app_locale 正位：user-data-dir 下的 Local State
        if !lang.is_empty() {
            let ls_path = store::profile_dir(tap_id).join("Local State");
            let mut ls: Map<String, Value> = if ls_path.is_file() {
                match crate::util::read_json(&ls_path) {
                    Some(Value::Object(m)) => m,
                    _ => Map::new(),
                }
            } else {
                Map::new()
            };
            if sync_intl_prefs(&mut ls, &lang) {
                if let Some(parent) = ls_path.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                let text = serde_json::to_string(&Value::Object(ls)).unwrap_or_default();
                crate::util::atomic_write_text(&ls_path, &text).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    })();
}

struct CdpInfo {
    port: u16,
    ws: Option<String>,
}

struct State {
    procs: HashMap<String, std::process::Child>,
    started: HashMap<String, i64>,
    cdp: HashMap<String, CdpInfo>,
    /// 内部调试口（绑 127.0.0.1、随机口、不对外暴露）：盯页面 target
    /// 做关窗收尾与标签页快照，与用户 CDP 开关独立；用户开 CDP 时共用其口。
    internal_port: HashMap<String, u16>,
    gen: HashMap<String, u64>,
    next_gen: u64,
}

pub struct Launcher {
    proxy: Arc<ProxyManager>,
    kernel: Arc<KernelMgr>,
    pub ui_base: String,
    state: Mutex<State>,
    op_lock: Mutex<()>,
}

impl Launcher {
    pub fn new(proxy: Arc<ProxyManager>, kernel: Arc<KernelMgr>, ui_base: String) -> Self {
        Launcher {
            proxy,
            kernel,
            ui_base,
            state: Mutex::new(State {
                procs: HashMap::new(),
                started: HashMap::new(),
                cdp: HashMap::new(),
                internal_port: HashMap::new(),
                gen: HashMap::new(),
                next_gen: 0,
            }),
            op_lock: Mutex::new(()),
        }
    }

    fn reap_locked(&self, st: &mut State, tap_id: &str) {
        let exited = match st.procs.get_mut(tap_id) {
            Some(p) => matches!(p.try_wait(), Ok(Some(_))),
            None => false,
        };
        if exited {
            st.procs.remove(tap_id);
            st.started.remove(tap_id);
            st.cdp.remove(tap_id);
            st.internal_port.remove(tap_id);
            st.gen.remove(tap_id);
            self.proxy.stop(tap_id);
        }
    }

    pub fn is_running(&self, tap_id: &str) -> bool {
        let mut st = self.state.lock().unwrap();
        self.reap_locked(&mut st, tap_id);
        match st.procs.get_mut(tap_id) {
            Some(p) => matches!(p.try_wait(), Ok(None)),
            None => false,
        }
    }

    pub fn runtime(&self, tap_id: &str) -> Value {
        let running = self.is_running(tap_id);
        let (pid, started_at, cdp_v) = {
            let st = self.state.lock().unwrap();
            let pid = if running {
                st.procs.get(tap_id).map(|p| json!(p.id()))
            } else {
                None
            };
            let started_at = if running {
                st.started.get(tap_id).map(|s| json!(s))
            } else {
                None
            };
            let cdp_v = if running {
                st.cdp.get(tap_id).map(|c| {
                    json!({
                        "port": c.port,
                        "http": format!("http://127.0.0.1:{}", c.port),
                        "ws": c.ws,
                    })
                })
            } else {
                None
            };
            (pid, started_at, cdp_v)
        };
        json!({
            "running": running,
            "pid": pid.unwrap_or(Value::Null),
            "started_at": started_at.unwrap_or(Value::Null),
            "proxy_running": self.proxy.is_running(tap_id),
            "cdp": cdp_v.unwrap_or(Value::Null),
        })
    }

    pub fn start(self: &Arc<Self>, tap_id: &str) -> Result<Value, ApiErr> {
        let _op = self.op_lock.lock().unwrap();
        if self.is_running(tap_id) {
            return Ok(self.runtime(tap_id));
        }
        let tap = match store::get_tap(tap_id) {
            Some(t) => t,
            None => return Err((409, "环境不存在".to_string())),
        };
        let tap_obj = tap.as_object().cloned().unwrap_or_default();
        let exe = match crate::kernel::installed_exe() {
            Some(e) => e,
            None => return Err((409, "内核未安装，请先下载或导入内核".to_string())),
        };
        let mut proxy_port: Option<i64> = None;
        let link = str_or(tap_obj.get("proxy_link").unwrap_or(&Value::Null), "")
            .trim()
            .to_string();
        if !link.is_empty() {
            let outbound = parse_proxy_link(&link).map_err(|e| (400, e))?;
            let port_v = tap_obj.get("proxy_port").cloned().unwrap_or(Value::Null);
            let port = match py_int(&port_v) {
                Some(p) if truthy(&port_v) => p,
                _ => {
                    return Err((
                        400,
                        format!("'{}'", py_str(&port_v)),
                    ))
                }
            };
            self.proxy
                .apply(tap_id, &outbound, port)
                .map_err(|e| (409, e.msg()))?;
            proxy_port = Some(port);
        }
        let mut args = build_args(&tap_obj, &exe.to_string_lossy(), proxy_port)?;
        let first_open = !truthy(tap_obj.get("last_opened").unwrap_or(&Value::Null));
        if !self.ui_base.is_empty() && first_open {
            args.push(format!("{}/ip/{}", self.ui_base, tap_id));
        }
        apply_launch_prefs(tap_id, &tap_obj);
        let pending = store::profile_dir(tap_id).join(PENDING_COOKIES);
        let inject_port: Option<u16> = if pending.is_file() {
            Some(cdp::free_port())
        } else {
            None
        };
        let cdp_port: Option<u16> = if truthy(tap_obj.get("cdp_enabled").unwrap_or(&Value::Null)) {
            Some(match inject_port {
                Some(p) => p,
                None => cdp::pick_port(py_int_or0(
                    tap_obj.get("cdp_port").unwrap_or(&Value::Null),
                )),
            })
        } else {
            None
        };
        // 内部调试口常开（关窗收尾/标签页快照靠它）：绑 127.0.0.1、
        // 随机口、地址不进 API/UI；仅用户显式开 CDP 时才放行跨源 ws。
        let debug_port = cdp_port.or(inject_port).unwrap_or_else(cdp::free_port);
        args.push(format!("--remote-debugging-port={}", debug_port));
        args.push("--remote-debugging-address=127.0.0.1".into());
        if cdp_port.is_some() {
            args.push("--remote-allow-origins=*".into());
        }
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(paths::logs_dir().join(format!("chrome-{}.log", tap_id)))
            .map_err(|e| (500, e.to_string()))?;
        let log2 = log.try_clone().map_err(|e| (500, e.to_string()))?;
        let mut cmd = Command::new(&args[0]);
        cmd.args(&args[1..])
            .envs(store::locale_env(&tap_obj))
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log2));
        procutil::configure_spawn(&mut cmd, true);
        let proc = cmd.spawn().map_err(|e| (500, e.to_string()))?;
        procutil::winjob_assign(&proc);
        {
            let mut st = self.state.lock().unwrap();
            st.procs.insert(tap_id.to_string(), proc);
            st.started.insert(tap_id.to_string(), crate::util::now_ts());
        }
        let mut patch = Map::new();
        patch.insert("last_opened".into(), json!(crate::util::now_ts()));
        let _ = store::update_tap(tap_id, &patch);
        if let Some(cp) = cdp_port {
            if py_int_or0(tap_obj.get("cdp_port").unwrap_or(&Value::Null)) != cp as i64 {
                let mut p2 = Map::new();
                p2.insert("cdp_port".into(), json!(cp));
                let _ = store::update_tap(tap_id, &p2);
            }
        }
        if let Some(cp) = cdp_port {
            {
                let mut st = self.state.lock().unwrap();
                st.cdp.insert(
                    tap_id.to_string(),
                    CdpInfo { port: cp, ws: None },
                );
            }
            let me = self.clone();
            let tid = tap_id.to_string();
            std::thread::spawn(move || me.fetch_ws(&tid, cp));
        }
        if let Some(ip) = inject_port {
            let pending2 = pending.clone();
            std::thread::spawn(move || inject_cookies(ip, &pending2));
        }
        let gen = {
            let mut st = self.state.lock().unwrap();
            st.next_gen += 1;
            let g = st.next_gen;
            st.gen.insert(tap_id.to_string(), g);
            st.internal_port.insert(tap_id.to_string(), debug_port);
            g
        };
        {
            let me = self.clone();
            let tid = tap_id.to_string();
            std::thread::spawn(move || me.monitor(&tid, debug_port, gen));
        }
        Ok(self.runtime(tap_id))
    }

    fn gen_current(&self, tap_id: &str, gen: u64) -> bool {
        let st = self.state.lock().unwrap();
        st.gen.get(tap_id) == Some(&gen)
    }

    /// 盯页面 target：周期快照标签页；最后一个页面消失（关窗口/关完
    /// 标签页）后收进程走正常 stop（sing-box 随停），状态变停止。
    /// 快照只在非空时写：关窗瞬间不把快照清掉，下次启动按它恢复。
    fn monitor(self: &Arc<Self>, tap_id: &str, port: u16, gen: u64) {
        let mut had_pages = false;
        let mut empty_streak = 0u32;
        let mut last_saved: Vec<String> = store::get_tap(tap_id)
            .and_then(|t| t.as_object().map(|o| restorable_tabs(o)))
            .unwrap_or_default();
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            if !self.gen_current(tap_id, gen) || !self.is_running(tap_id) {
                return;
            }
            let targets = match cdp::http_get_json_local(
                port,
                "/json/list",
                std::time::Duration::from_secs(2),
            ) {
                Some(v) => v,
                None => continue, // 调试口暂未就绪/瞬时失败，不误杀
            };
            let page_count = targets
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter(|t| t.get("type").and_then(|v| v.as_str()) == Some("page"))
                        .count()
                })
                .unwrap_or(0);
            if page_count > 0 {
                had_pages = true;
                empty_streak = 0;
                let tabs = tabs_from_targets(&targets, &self.ui_base);
                if !tabs.is_empty() && tabs != last_saved {
                    let mut patch = Map::new();
                    patch.insert(
                        "saved_tabs".into(),
                        Value::Array(tabs.iter().cloned().map(Value::String).collect()),
                    );
                    if store::update_tap(tap_id, &patch).is_ok() {
                        last_saved = tabs;
                    }
                }
            } else {
                // 见过页面后空 2 秒即关窗收尾；从未见过页面（开窗极快
                // 关掉/启动异常）空满 10 秒也收，避免残留进程挂运行中。
                empty_streak += 1;
                if empty_streak >= if had_pages { 2 } else { 10 } {
                    self.stop(tap_id);
                    return;
                }
            }
        }
    }

    fn fetch_ws(&self, tap_id: &str, port: u16) {
        if !cdp::wait_ready(port, 60) {
            return;
        }
        let data = match cdp::http_get_json_local(
            port,
            "/json/version",
            std::time::Duration::from_secs(5),
        ) {
            Some(v) => v,
            None => return,
        };
        let ws = str_or(data.get("webSocketDebuggerUrl").unwrap_or(&Value::Null), "");
        let mut st = self.state.lock().unwrap();
        if let Some(c) = st.cdp.get_mut(tap_id) {
            if c.port == port {
                c.ws = if ws.is_empty() { None } else { Some(ws) };
            }
        }
    }

    pub fn stop(&self, tap_id: &str) -> Value {
        let _op = self.op_lock.lock().unwrap();
        self.stop_inner(tap_id)
    }

    fn stop_inner(&self, tap_id: &str) -> Value {
        // 停前抓最后一份标签页快照（手动停止同样保留，下次启动恢复）；
        // 关窗触发的 stop 此时页面已消失、快照为空，不覆盖旧快照。
        let internal = {
            let st = self.state.lock().unwrap();
            st.internal_port.get(tap_id).copied()
        };
        if let Some(port) = internal {
            if let Some(targets) = cdp::http_get_json_local(
                port,
                "/json/list",
                std::time::Duration::from_secs(2),
            ) {
                let tabs = tabs_from_targets(&targets, &self.ui_base);
                if !tabs.is_empty() {
                    let mut patch = Map::new();
                    patch.insert(
                        "saved_tabs".into(),
                        Value::Array(tabs.into_iter().map(Value::String).collect()),
                    );
                    let _ = store::update_tap(tap_id, &patch);
                }
            }
        }
        let proc = {
            let mut st = self.state.lock().unwrap();
            st.started.remove(tap_id);
            st.cdp.remove(tap_id);
            st.internal_port.remove(tap_id);
            st.gen.remove(tap_id);
            st.procs.remove(tap_id)
        };
        if let Some(mut p) = proc {
            if matches!(p.try_wait(), Ok(None)) {
                kill_browser(&mut p);
            }
        }
        self.proxy.stop(tap_id);
        self.runtime(tap_id)
    }

    pub fn stop_all(&self) {
        let _op = self.op_lock.lock().unwrap();
        let ids: Vec<String> = {
            let st = self.state.lock().unwrap();
            st.procs.keys().cloned().collect()
        };
        for id in ids {
            self.stop_inner(&id);
        }
        self.proxy.stop_all();
    }
}

fn kill_browser(p: &mut std::process::Child) {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("taskkill");
        cmd.args(["/PID", &p.id().to_string(), "/T", "/F"]);
        procutil::configure_spawn(&mut cmd, false);
        let _ = cmd.output();
    }
    #[cfg(unix)]
    {
        procutil::kill_group(p, libc::SIGTERM);
        if !procutil::wait_timeout(p, std::time::Duration::from_secs(5)) {
            procutil::kill_group(p, libc::SIGKILL);
            let _ = p.wait();
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = p.kill();
    }
}

fn inject_cookies(port: u16, pending: &std::path::Path) {
    if !cdp::wait_ready(port, 60) {
        return;
    }
    let text = match std::fs::read_to_string(pending) {
        Ok(t) => t,
        Err(_) => return,
    };
    let cookies: Vec<Value> = match serde_json::from_str::<Value>(&text) {
        Ok(Value::Array(a)) => a,
        _ => return,
    };
    if !cookies.is_empty() && cdp::set_cookies(port, &cookies).is_err() {
        return;
    }
    let _ = std::fs::remove_file(pending);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tabs_from_targets_filters_pages_and_selfcheck() {
        let targets = json!([
            {"type": "page", "url": "https://example.com/a"},
            {"type": "page", "url": "http://127.0.0.1:60606/ip/tap-01"},
            {"type": "page", "url": "chrome://newtab/"},
            {"type": "page", "url": "about:blank"},
            {"type": "service_worker", "url": "https://example.com/sw.js"},
            {"type": "page", "url": "https://example.org/b"},
        ]);
        assert_eq!(
            tabs_from_targets(&targets, "http://127.0.0.1:60606"),
            vec!["https://example.com/a", "https://example.org/b"]
        );
    }

    #[test]
    fn build_args_restores_saved_tabs_without_session_flag() {
        let mut tap = Map::new();
        tap.insert("id".into(), json!("tap-01"));
        tap.insert("seed".into(), json!(12345678));
        tap.insert("platform".into(), json!("macos"));
        tap.insert("language".into(), json!("en-US"));
        tap.insert("timezone".into(), json!("UTC"));
        tap.insert(
            "saved_tabs".into(),
            json!(["https://example.com/a", "https://example.org/b"]),
        );
        let args = build_args(&tap, "chrome", None).unwrap();
        assert!(!args.iter().any(|a| a == "--restore-last-session"));
        assert_eq!(
            &args[args.len() - 2..],
            ["https://example.com/a", "https://example.org/b"]
        );
        // 无快照走会话恢复
        tap.insert("saved_tabs".into(), json!([]));
        let args = build_args(&tap, "chrome", None).unwrap();
        assert!(args.iter().any(|a| a == "--restore-last-session"));
    }

    #[test]
    fn sync_intl_prefs_writes_app_locale() {
        let mut prefs = Map::new();
        assert!(sync_intl_prefs(&mut prefs, "en-GB"));
        let intl = prefs.get("intl").unwrap().as_object().unwrap();
        assert_eq!(intl.get("app_locale").unwrap(), "en-GB");
        assert_eq!(intl.get("accept_languages").unwrap(), "en-GB,en-US,en");
        assert_eq!(intl.get("selected_languages").unwrap(), "en-GB,en-US,en");
        // 已同步时无改动
        assert!(!sync_intl_prefs(&mut prefs, "en-GB"));
        // 语言变更时三键一起更新
        assert!(sync_intl_prefs(&mut prefs, "de-DE"));
        let intl = prefs.get("intl").unwrap().as_object().unwrap();
        assert_eq!(intl.get("app_locale").unwrap(), "de-DE");
        assert_eq!(intl.get("accept_languages").unwrap(), "de-DE,de,en-US,en");
    }
}
