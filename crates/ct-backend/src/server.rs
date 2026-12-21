//! 本地控制台 HTTP 服务（axum）：只绑 127.0.0.1。
//! 路由、鉴权闸门、响应格式、环境视图组装与现版 server.py 对齐。
//! 第二阶段补齐：启停、sing-box 编排、真实拨测、体检写侧、内核与
//! sing-box 下载/导入、更新检查、.cttap 导入导出、/ip 自检页、/api/system。

use crate::health;
use crate::kernel;
use crate::launcher::Launcher;
use crate::paths;
use crate::persona;
use crate::proxy;
use crate::proxycache;
use crate::settings;
use crate::singboxmgr::SingboxManager;
use crate::store;
use crate::sysinfo;
use crate::transfer;
use crate::updates;
use crate::util::{now_ts, py_int, py_str, str_or, trunc, truthy};
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::any;
use axum::Router;
use serde_json::{json, Map, Value};
use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub struct AppState {
    pub ui_lang: Mutex<String>,
    pub ui_theme: Mutex<Option<String>>,
    pub web_dir: PathBuf,
    pub launcher: Arc<Launcher>,
    pub proxy_mgr: Arc<proxy::ProxyManager>,
    pub singbox_mgr: Arc<SingboxManager>,
    pub singbox_updater: Arc<updates::SingboxUpdater>,
    pub candidates: Mutex<Map<String, Value>>,
    pub measure: Arc<MeasureQueue>,
    pub local_base: String,
    pub port: u16,
    pub check_alive: std::sync::atomic::AtomicBool,
    /// 桌面壳注册的窗口控制实现（第三阶段）；无壳运行时为 None。
    pub window_ctl: Mutex<Option<Arc<dyn crate::wctl::WindowControl>>>,
}

impl AppState {
    /// Tauri 壳启动时注册窗口控制实现（POST /api/internal/window 用）。
    pub fn set_window_control(&self, ctl: Arc<dyn crate::wctl::WindowControl>) {
        *self.window_ctl.lock().unwrap() = Some(ctl);
    }
}

/// 指纹信号量测队列：单线程逐个量（与现版 App._measure_* 对齐）。
pub struct MeasureQueue {
    inner: Mutex<(HashSet<String>, VecDeque<String>)>,
    alive: std::sync::atomic::AtomicBool,
    local_base: String,
}

impl MeasureQueue {
    fn new(local_base: String) -> Self {
        MeasureQueue {
            inner: Mutex::new((HashSet::new(), VecDeque::new())),
            alive: std::sync::atomic::AtomicBool::new(false),
            local_base,
        }
    }

    fn ensure(self: &Arc<Self>, tap: &Map<String, Value>) {
        let p = tap.get("persona").cloned().unwrap_or(Value::Null);
        if p.get("status").and_then(|v| v.as_str()) != Some("checking") {
            return;
        }
        let id = str_or(tap.get("id").unwrap_or(&Value::Null), "");
        if id.is_empty() {
            return;
        }
        let spawn = {
            let mut g = self.inner.lock().unwrap();
            if g.0.contains(&id) {
                false
            } else {
                g.0.insert(id.clone());
                g.1.push_back(id);
                if !self.alive.load(std::sync::atomic::Ordering::SeqCst) {
                    self.alive.store(true, std::sync::atomic::Ordering::SeqCst);
                    true
                } else {
                    false
                }
            }
        };
        if spawn {
            let me = self.clone();
            std::thread::spawn(move || me.worker());
        }
    }

    fn worker(&self) {
        loop {
            let tap_id = {
                let mut g = self.inner.lock().unwrap();
                match g.1.pop_front() {
                    Some(id) => id,
                    None => {
                        self.alive.store(false, std::sync::atomic::Ordering::SeqCst);
                        return;
                    }
                }
            };
            self.measure_one(&tap_id);
            let mut g = self.inner.lock().unwrap();
            g.0.remove(&tap_id);
        }
    }

    fn measure_one(&self, tap_id: &str) {
        let tap = match store::get_tap(tap_id) {
            Some(t) => t,
            None => return,
        };
        let tap_obj = tap.as_object().cloned().unwrap_or_default();
        let p = tap_obj.get("persona").cloned().unwrap_or(Value::Null);
        if p.get("status").and_then(|v| v.as_str()) != Some("checking") {
            return;
        }
        let seed0 = tap_obj.get("seed").cloned().unwrap_or(Value::Null);
        let src = {
            let s = str_or(p.get("source").unwrap_or(&Value::Null), "");
            if s.is_empty() { "measured".to_string() } else { s }
        };
        let base = if self.local_base.is_empty() {
            "http://127.0.0.1:60606/".to_string()
        } else {
            self.local_base.clone()
        };
        let sig = persona::measure_tap(&tap_obj, &base).ok();
        let cur = match store::get_tap(tap_id) {
            Some(t) => t,
            None => return,
        };
        let cur_obj = cur.as_object().cloned().unwrap_or_default();
        let cur_p = cur_obj.get("persona").cloned().unwrap_or(Value::Null);
        if cur_obj.get("seed").cloned().unwrap_or(Value::Null) == seed0
            && cur_p.get("status").and_then(|v| v.as_str()) == Some("checking")
        {
            let rec = match sig {
                Some(s) => json!({
                    "gpu": s.get("gpu").cloned().unwrap_or(Value::Null),
                    "mem": s.get("mem").cloned().unwrap_or(Value::Null),
                    "audio": s.get("audio").cloned().unwrap_or(Value::Null),
                    "cores": s.get("cores").cloned().unwrap_or(Value::Null),
                    "source": src,
                    "status": "ready",
                    "since": now_ts(),
                }),
                None => json!({
                    "gpu": "",
                    "mem": 0,
                    "audio": "",
                    "cores": 0,
                    "source": "unmeasured",
                    "status": "ready",
                    "since": now_ts(),
                }),
            };
            store::set_persona(tap_id, Some(rec));
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum AuthKind {
    Internal,
    External,
    None,
}

const MSG_DISABLED_EXTERNAL: &str = "CilantroTab 本地 API 未启用：请让用户在主界面侧栏「本地 API（Agent 接入）」打开「启用 API」开关。 The API is disabled: ask the user to turn on the API switch in CilantroTab's sidebar (Local API).";
const MSG_DISABLED_ANON: &str = "CilantroTab 本地 API 未启用：请让用户在主界面侧栏「本地 API（Agent 接入）」打开「启用 API」开关，并把令牌提供给你。 The API is disabled: ask the user to turn on the API switch in CilantroTab's sidebar (Local API) and give you the token.";
const MSG_BAD_TOKEN: &str = "API 令牌无效或缺失：请向用户索取 CilantroTab 侧栏「本地 API」里显示的令牌，并在请求头带上 X-CT-Token。 Invalid or missing token: ask the user for the token shown in CilantroTab's sidebar and send it as the X-CT-Token header.";

// ------------------------------------------------------------ 响应 helpers
fn json_resp(status: u16, v: &Value) -> Response {
    let body = serde_json::to_vec(v).unwrap_or_default();
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
        .header("Content-Type", "application/json; charset=utf-8")
        .header("Cache-Control", "no-store")
        .body(Body::from(body))
        .unwrap()
}

fn ok(data: Value) -> Response {
    json_resp(200, &json!({ "ok": true, "data": data }))
}

fn err(status: u16, msg: &str) -> Response {
    json_resp(status, &json!({ "ok": false, "error": msg }))
}

fn body_json(bytes: &Bytes) -> Result<Map<String, Value>, Response> {
    if bytes.is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Ok(Map::new()),
        Err(e) => Err(err(400, &e.to_string())),
    }
}

// ------------------------------------------------------------ 鉴权 + 请求日志
fn percent_decode(s: &str, plus_as_space: bool) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h = (bytes[i + 1] as char).to_digit(16);
            let l = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (h, l) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' && plus_as_space {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn query_param(query: Option<&str>, name: &str) -> String {
    let q = match query {
        Some(q) => q,
        None => return String::new(),
    };
    for pair in q.split('&') {
        let mut it = pair.splitn(2, '=');
        if it.next() == Some(name) {
            return percent_decode(it.next().unwrap_or(""), true);
        }
    }
    String::new()
}

fn log_request(method: &Method, uri: &Uri, status: u16) {
    let pq = uri
        .path_and_query()
        .map(|p| p.to_string())
        .unwrap_or_else(|| uri.path().to_string());
    let line = format!("\"{} {} HTTP/1.1\" {} -\n", method, pq, status);
    let lp = paths::logs_dir().join("requests.log");
    if let Ok(meta) = std::fs::metadata(&lp) {
        if meta.len() > 512 * 1024 {
            let _ = std::fs::write(&lp, "");
        }
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&lp) {
        use std::io::Write;
        let _ = f.write_all(line.as_bytes());
    }
}

async fn gate(mut req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let path = percent_decode(uri.path(), false);
    let mut kind = AuthKind::None;
    let mut blocked: Option<(u16, &str)> = None;
    if path.starts_with("/api/") && path != "/api/health" && path != "/api/ui-theme" {
        let s = settings::load_api_settings();
        let mut given = req
            .headers()
            .get("X-CT-Token")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        if given.is_empty() {
            given = query_param(uri.query(), "token");
        }
        if !s.internal.is_empty() && given == s.internal {
            kind = AuthKind::Internal;
        } else if !s.token.is_empty() && given == s.token {
            kind = AuthKind::External;
            if !s.api_enabled {
                blocked = Some((403, MSG_DISABLED_EXTERNAL));
            }
        } else if !s.api_enabled {
            blocked = Some((403, MSG_DISABLED_ANON));
        } else {
            blocked = Some((401, MSG_BAD_TOKEN));
        }
    }
    req.extensions_mut().insert(kind);
    let resp = match blocked {
        Some((code, msg)) => err(code, msg),
        None => next.run(req).await,
    };
    log_request(&method, &uri, resp.status().as_u16());
    resp
}

// ------------------------------------------------------------ 同出口警告
fn compute_warnings(taps: &[Value], records: &Map<String, Value>) -> Map<String, Value> {
    let link_of = |t: &Value| -> String {
        t.get("proxy_link")
            .map(|v| str_or(v, "").trim().to_string())
            .unwrap_or_default()
    };
    let name_of = |t: &Value| -> String {
        t.get("name").map(|v| str_or(v, "")).unwrap_or_default()
    };
    let id_of = |t: &Value| -> String {
        t.get("id").map(|v| py_str(v)).unwrap_or_default()
    };
    let mut by_link: Vec<(String, Vec<&Value>)> = Vec::new();
    let mut by_ip: Vec<(String, Vec<&Value>)> = Vec::new();
    let mut direct: Vec<&Value> = Vec::new();
    for t in taps {
        let link = link_of(t);
        if !link.is_empty() {
            if let Some(e) = by_link.iter_mut().find(|(k, _)| *k == link) {
                e.1.push(t);
            } else {
                by_link.push((link.clone(), vec![t]));
            }
            if let Some(rec) = records.get(&link) {
                if truthy(rec.get("ok").unwrap_or(&Value::Null)) {
                    let ip = str_or(rec.get("ip").unwrap_or(&Value::Null), "");
                    if !ip.is_empty() {
                        if let Some(e) = by_ip.iter_mut().find(|(k, _)| *k == ip) {
                            e.1.push(t);
                        } else {
                            by_ip.push((ip, vec![t]));
                        }
                    }
                }
            }
        } else {
            direct.push(t);
        }
    }
    let mut out = Map::new();
    for t in taps {
        let tid = id_of(t);
        let link = link_of(t);
        let mut ws: Vec<Value> = Vec::new();
        if !link.is_empty() {
            if let Some((_, group)) = by_link.iter().find(|(k, _)| *k == link) {
                let same: Vec<Value> = group
                    .iter()
                    .filter(|x| id_of(x) != tid)
                    .map(|x| json!(name_of(x)))
                    .collect();
                if !same.is_empty() {
                    ws.push(json!({ "type": "same_link", "with": same }));
                }
            }
            if let Some(rec) = records.get(&link) {
                if truthy(rec.get("ok").unwrap_or(&Value::Null)) {
                    let ip = str_or(rec.get("ip").unwrap_or(&Value::Null), "");
                    if !ip.is_empty() {
                        if let Some((_, group)) = by_ip.iter().find(|(k, _)| *k == ip) {
                            let others: Vec<Value> = group
                                .iter()
                                .filter(|x| id_of(x) != tid && link_of(x) != link)
                                .map(|x| json!(name_of(x)))
                                .collect();
                            if !others.is_empty() {
                                ws.push(json!({ "type": "same_exit", "ip": ip, "with": others }));
                            }
                        }
                    }
                }
            }
        } else if direct.len() > 1 {
            let others: Vec<Value> = direct
                .iter()
                .filter(|x| id_of(x) != tid)
                .map(|x| json!(name_of(x)))
                .collect();
            ws.push(json!({ "type": "direct_shared", "with": others }));
        }
        if !ws.is_empty() {
            out.insert(tid, Value::Array(ws));
        }
    }
    out
}

// ------------------------------------------------------------ 环境视图
fn tap_view(
    tap: &Value,
    full: bool,
    all: &[Value],
    warn_ctx: &Map<String, Value>,
    launcher: &Launcher,
) -> Value {
    let tap_obj = tap.as_object().cloned().unwrap_or_default();
    let mut v = tap_obj.clone();
    let link = str_or(tap_obj.get("proxy_link").unwrap_or(&Value::Null), "")
        .trim()
        .to_string();
    v.insert("proxy_masked".into(), json!(store::mask_proxy(&link)));
    if !full {
        v.remove("proxy_link");
    }
    // runtime 来自启动器（未运行时同形状：running=false、其余 null/false）
    let tid0 = tap_obj.get("id").map(|x| py_str(x)).unwrap_or_default();
    let rt = launcher.runtime(&tid0);
    if let Some(ro) = rt.as_object() {
        for (k, val) in ro {
            v.insert(k.clone(), val.clone());
        }
    }
    let exit_v = if link.is_empty() {
        Value::Null
    } else {
        match proxycache::get(&link) {
            Some(rec) => {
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
                    "source",
                    "error",
                ] {
                    m.insert(k.into(), rec.get(k).cloned().unwrap_or(Value::Null));
                }
                Value::Object(m)
            }
            None => Value::Null,
        }
    };
    v.insert("exit".into(), exit_v);
    let tid = tap_obj.get("id").map(|x| py_str(x)).unwrap_or_default();
    v.insert(
        "warnings".into(),
        warn_ctx.get(&tid).cloned().unwrap_or(json!([])),
    );
    v.insert(
        "persona_status".into(),
        json!(persona::effective_status(&tap_obj)),
    );
    let hv = health::view(&tap_obj, all);
    v.insert(
        "health_summary".into(),
        hv.get("summary").cloned().unwrap_or(Value::Null),
    );
    v.insert(
        "health_checked_at".into(),
        hv.get("checked_at").cloned().unwrap_or(Value::Null),
    );
    v.insert(
        "health_top".into(),
        hv.get("top").cloned().unwrap_or(Value::Null),
    );
    if full {
        v.insert("health".into(), hv);
    }
    Value::Object(v)
}

fn views_for(taps: &[Value], full_id: Option<&str>, launcher: &Launcher) -> Vec<Value> {
    let records = proxycache::all_records();
    let warn_ctx = compute_warnings(taps, &records);
    taps.iter()
        .map(|t| {
            let full = full_id
                .map(|id| t.get("id").and_then(|v| v.as_str()) == Some(id))
                .unwrap_or(false);
            tap_view(t, full, taps, &warn_ctx, launcher)
        })
        .collect()
}

fn single_view(st: &AppState, tap: &Value, full: bool) -> Value {
    let all = store::list_taps();
    let records = proxycache::all_records();
    let warn_ctx = compute_warnings(&all, &records);
    tap_view(tap, full, &all, &warn_ctx, &st.launcher)
}

// ------------------------------------------------------------ 跟随代理
fn country_locale(cc: &str) -> Option<&'static str> {
    Some(match cc {
        "US" => "en-US",
        "GB" => "en-GB",
        "SG" => "en-SG",
        "JP" => "ja-JP",
        "KR" => "ko-KR",
        "DE" => "de-DE",
        "FR" => "fr-FR",
        "CN" => "zh-CN",
        "TW" => "zh-TW",
        "HK" => "zh-TW",
        "ES" => "es-ES",
        "BR" => "pt-BR",
        "RU" => "ru-RU",
        "TH" => "th-TH",
        "VN" => "vi-VN",
        "ID" => "id-ID",
        "MY" => "ms-MY",
        "IT" => "it-IT",
        "NL" => "nl-NL",
        "TR" => "tr-TR",
        "SA" => "ar-SA",
        "AE" => "ar-SA",
        _ => return None,
    })
}

/// 取一条代理的出口记录：有新鲜缓存直接用，否则真实拨测一次并落盘。
/// 本地环境问题（sing-box 未安装，stage=start）不落盘、返回 None。
pub fn probe_link(link: &str, force: bool) -> Option<Value> {
    let link = link.trim();
    if link.is_empty() {
        return None;
    }
    if !force {
        if let Some(rec) = proxycache::get(link) {
            if proxycache::is_fresh(&rec) {
                let mut r = rec.as_object().cloned().unwrap_or_default();
                r.insert("_from_cache".into(), json!(true));
                return Some(Value::Object(r));
            }
        }
    }
    let info = match proxy::link_info(link) {
        Ok(i) => i,
        Err(e) => {
            let rec = json!({
                "ok": false, "protocol": "", "encrypted": false,
                "error": trunc(&e, 60), "checked_at": now_ts(), "source": "local",
            });
            return Some(proxycache::put(link, &rec));
        }
    };
    let geo = match proxy::geo_via_proxy(link) {
        Ok(v) => v,
        Err(e) => json!({ "success": false, "stage": "parse", "error": e }),
    };
    if !truthy(geo.get("success").unwrap_or(&Value::Null)) {
        if geo.get("stage").and_then(|v| v.as_str()) == Some("start") {
            return None;
        }
        let rec = json!({
            "ok": false,
            "protocol": info.get("protocol").cloned().unwrap_or(Value::Null),
            "encrypted": info.get("encrypted").cloned().unwrap_or(Value::Null),
            "error": trunc(&str_or(geo.get("error").unwrap_or(&Value::Null), "拨测失败"), 60),
            "checked_at": now_ts(), "source": "local",
        });
        return Some(proxycache::put(link, &rec));
    }
    let rec = json!({
        "ok": true,
        "ip": str_or(geo.get("ip").unwrap_or(&Value::Null), ""),
        "country": str_or(geo.get("country").unwrap_or(&Value::Null), ""),
        "region": str_or(geo.get("region").unwrap_or(&Value::Null), ""),
        "timezone": str_or(geo.get("timezone").unwrap_or(&Value::Null), ""),
        "protocol": info.get("protocol").cloned().unwrap_or(Value::Null),
        "encrypted": info.get("encrypted").cloned().unwrap_or(Value::Null),
        "checked_at": now_ts(), "source": "local",
    });
    Some(proxycache::put(link, &rec))
}

/// 保存/启动时顺带验代理：该环境的代理没有新鲜出口记录时拨测一次。
fn ensure_probe(tap: &Map<String, Value>) {
    let link = str_or(tap.get("proxy_link").unwrap_or(&Value::Null), "")
        .trim()
        .to_string();
    if !link.is_empty() {
        let _ = probe_link(&link, false);
    }
}

/// 跟随代理解析，返回 (要写回的字段, 跟随结果说明)。
fn follow_patch(tap: &Map<String, Value>) -> (Map<String, Value>, Option<Value>) {
    let empty = Map::new();
    let lang_follow = truthy(tap.get("lang_follow").unwrap_or(&Value::Null));
    let tz_follow = truthy(tap.get("tz_follow").unwrap_or(&Value::Null));
    if !lang_follow && !tz_follow {
        return (empty, None);
    }
    let link = str_or(tap.get("proxy_link").unwrap_or(&Value::Null), "")
        .trim()
        .to_string();
    if link.is_empty() {
        return (empty, Some(json!({ "failed": true, "error": "未填代理" })));
    }
    let rec = match probe_link(&link, false) {
        Some(r) => r,
        None => {
            return (
                empty,
                Some(json!({ "failed": true, "error": "本地代理组件未就绪" })),
            )
        }
    };
    if !truthy(rec.get("ok").unwrap_or(&Value::Null)) {
        let e = str_or(rec.get("error").unwrap_or(&Value::Null), "解析失败");
        return (
            empty,
            Some(json!({ "failed": true, "error": trunc(&e, 60) })),
        );
    }
    let mut patch = Map::new();
    if tz_follow {
        let tz = rec.get("timezone").unwrap_or(&Value::Null);
        if truthy(tz) {
            patch.insert("timezone".into(), tz.clone());
        }
    }
    if lang_follow {
        let cc = str_or(rec.get("country").unwrap_or(&Value::Null), "");
        if let Some(loc) = country_locale(&cc) {
            patch.insert("language".into(), json!(loc));
        }
    }
    let info = json!({
        "applied": patch,
        "ip": rec.get("ip").cloned().unwrap_or(Value::Null),
        "country": rec.get("country").cloned().unwrap_or(Value::Null),
        "cached": truthy(rec.get("_from_cache").unwrap_or(&Value::Null)),
    });
    let patch = match info.get("applied") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    (patch, Some(info))
}

// ------------------------------------------------------------ ref 解析
fn resolve_tap_ref(r: &str) -> Option<String> {
    let r = r.trim();
    let digits = r.strip_prefix('#').unwrap_or(r);
    if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
        if let Ok(num) = digits.parse::<i64>() {
            return store::get_tap_by_num(num)
                .and_then(|t| t.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()));
        }
        return None;
    }
    store::get_tap(r).map(|_| r.to_string())
}

// ------------------------------------------------------------ handlers
fn h_health() -> Response {
    ok(json!({ "app": "CilantroTab" }))
}

fn h_get_ui_theme(st: &AppState) -> Response {
    let t = st.ui_theme.lock().unwrap().clone();
    ok(json!({ "theme": t }))
}

fn h_post_ui_theme(st: &AppState, body: &Map<String, Value>) -> Response {
    let t = str_or(body.get("theme").unwrap_or(&Value::Null), "");
    if t == "light" || t == "dark" {
        *st.ui_theme.lock().unwrap() = Some(t);
    }
    h_get_ui_theme(st)
}

fn h_post_ui_lang(st: &AppState, body: &Map<String, Value>) -> Response {
    let lang = str_or(body.get("lang").unwrap_or(&Value::Null), "zh");
    let lang = if lang == "zh" || lang == "en" { lang } else { "zh".to_string() };
    *st.ui_lang.lock().unwrap() = lang.clone();
    ok(json!({ "lang": lang }))
}

fn h_get_api_token() -> Response {
    let s = settings::load_api_settings();
    let hint = if s.token.is_empty() {
        String::new()
    } else {
        let chars: Vec<char> = s.token.chars().collect();
        let last4: String = chars[chars.len().saturating_sub(4)..].iter().collect();
        format!("…{}", last4)
    };
    ok(json!({ "enabled": s.api_enabled, "token_hint": hint }))
}

fn h_post_api_token(kind: AuthKind, body: &Map<String, Value>) -> Response {
    let action = str_or(body.get("action").unwrap_or(&Value::Null), "");
    let mut s = settings::load_api_settings();
    match action.as_str() {
        "enable" => {
            if s.token.is_empty() {
                s.token = settings::new_api_token();
            }
            s.api_enabled = true;
        }
        "disable" => s.api_enabled = false,
        "regen" => s.token = settings::new_api_token(),
        "reveal" => {
            if kind != AuthKind::Internal {
                return err(403, "仅控制台可读取完整令牌");
            }
            return ok(json!({ "enabled": s.api_enabled, "token": s.token }));
        }
        _ => return err(400, "action 只能是 enable / disable / regen / reveal"),
    }
    settings::save_api_settings(&s);
    ok(json!({ "enabled": s.api_enabled, "token": s.token }))
}

fn h_post_taps(st: &AppState, body: &Map<String, Value>) -> Response {
    let tap = match store::create_tap(body) {
        Ok(t) => t,
        Err((code, msg)) => return err(code, &msg),
    };
    let tap_obj = tap.as_object().unwrap().clone();
    let (patch, finfo) = follow_patch(&tap_obj);
    let tap = if !patch.is_empty() {
        let id = tap_obj.get("id").and_then(|v| v.as_str()).unwrap_or("");
        match store::update_tap(id, &patch) {
            Ok(t) => t,
            Err(_) => tap,
        }
    } else {
        tap
    };
    let tap_obj2 = tap.as_object().unwrap().clone();
    ensure_probe(&tap_obj2);
    st.measure.ensure(&tap_obj2);
    let mut view = single_view(st, &tap, false);
    if let Some(f) = finfo {
        view.as_object_mut().unwrap().insert("follow".into(), f);
    }
    ok(view)
}

fn h_put_tap(st: &AppState, ref_: &str, body: &Map<String, Value>) -> Response {
    let rid = match resolve_tap_ref(ref_) {
        Some(id) => id,
        None => return err(404, "环境不存在"),
    };
    let tap = match store::update_tap(&rid, body) {
        Ok(t) => t,
        Err((code, msg)) => return err(code, &msg),
    };
    let tap_obj = tap.as_object().unwrap().clone();
    let (patch, finfo) = follow_patch(&tap_obj);
    let tap = if !patch.is_empty() {
        match store::update_tap(&rid, &patch) {
            Ok(t) => t,
            Err(_) => tap,
        }
    } else {
        tap
    };
    let tap_obj2 = tap.as_object().unwrap().clone();
    ensure_probe(&tap_obj2);
    st.measure.ensure(&tap_obj2);
    let mut view = single_view(st, &tap, false);
    if let Some(f) = finfo {
        view.as_object_mut().unwrap().insert("follow".into(), f);
    }
    ok(view)
}

// ------------------------------------------------------------ 静态文件
fn content_type(name: &str) -> &'static str {
    let lower = name.to_lowercase();
    if lower.ends_with(".html") {
        "text/html"
    } else if lower.ends_with(".css") {
        "text/css"
    } else if lower.ends_with(".js") {
        "text/javascript"
    } else if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".svg") {
        "image/svg+xml"
    } else if lower.ends_with(".json") {
        "application/json"
    } else if lower.ends_with(".ico") {
        "image/x-icon"
    } else if lower.ends_with(".txt") {
        "text/plain"
    } else {
        "application/octet-stream"
    }
}

fn serve_static(st: &AppState, raw_path: &str) -> Response {
    let path = percent_decode(raw_path, false);
    let rel_raw = if path.is_empty() || path == "/" {
        "index.html".to_string()
    } else {
        path.trim_start_matches('/').to_string()
    };
    let rel = rel_raw.strip_prefix("static/").unwrap_or(&rel_raw);
    let mut comps: Vec<&str> = Vec::new();
    for c in rel.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                if comps.pop().is_none() {
                    return err(403, "禁止访问");
                }
            }
            _ => comps.push(c),
        }
    }
    let mut target: PathBuf = st.web_dir.clone();
    for c in &comps {
        target.push(c);
    }
    if !target.is_file() {
        return err(404, "文件不存在");
    }
    match std::fs::read(&target) {
        Ok(bytes) => Response::builder()
            .status(StatusCode::OK)
            .header(
                "Content-Type",
                content_type(&target.file_name().unwrap_or_default().to_string_lossy()),
            )
            .header("Cache-Control", "no-store")
            .body(Body::from(bytes))
            .unwrap(),
        Err(_) => err(404, "文件不存在"),
    }
}

// ------------------------------------------------------------ 第二阶段：更新/体检/启停/自检页
fn kernel_status_data() -> Value {
    let mut st = kernel::manager().status();
    if let Some(o) = st.as_object_mut() {
        o.insert(
            "singbox_version".into(),
            json!(kernel::current_singbox_version()),
        );
    }
    st
}

fn updates_view(st: &AppState) -> Value {
    let cand = st.candidates.lock().unwrap().clone();
    let ch = cand.get("chromium").cloned().unwrap_or(Value::Null);
    let sb = cand.get("singbox").cloned().unwrap_or(Value::Null);
    let ap = cand.get("app").cloned().unwrap_or(Value::Null);
    // 当前版本以实际已安装为准，不用清单版本：清单翻到新版后，
    // 已装旧版的用户要能收到提示（清单版本 == 候选版本会把提示吞掉）。
    let ch_cur_s = kernel::installed_version();
    let ch_cur = json!(ch_cur_s);
    let ch_installed = truthy(
        kernel::manager()
            .status()
            .get("installed")
            .unwrap_or(&Value::Null),
    );
    let sb_cur = kernel::current_singbox_version();
    let ch_latest = if ch.is_object() {
        ch.get("version").cloned().unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let sb_latest = if sb.is_object() {
        sb.get("version").cloned().unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    json!({
        "chromium": {
            "current": ch_cur,
            "latest": ch_latest,
            "installed": ch_installed,
            "known_bad": ch.is_object()
                && updates::chromium_known_bad(
                    &str_or(ch.get("version").unwrap_or(&Value::Null), ""),
                    &str_or(ch.get("origin").unwrap_or(&Value::Null), "")),
            // 手动导入且版本未知（manual）时不提示：无法判断候选是否更新。
            "available": ch.is_object() && ch_installed
                && !ch_cur_s.is_empty() && ch_cur_s != "manual"
                && updates::is_newer(
                    &str_or(ch.get("version").unwrap_or(&Value::Null), ""), &ch_cur_s),
        },
        "singbox": {
            "current": sb_cur,
            "latest": sb_latest,
            "size": if sb.is_object() {
                sb.get("size").cloned().unwrap_or(Value::Null)
            } else {
                Value::Null
            },
            "available": sb.is_object() && !sb_cur.is_empty()
                && updates::is_newer(
                    &str_or(sb.get("version").unwrap_or(&Value::Null), ""), &sb_cur),
            "state": st.singbox_updater.state(),
        },
        "app": {
            "current": updates::VERSION,
            "latest": if ap.is_object() {
                ap.get("version").cloned().unwrap_or(Value::Null)
            } else {
                Value::Null
            },
            // 候选已由 latest_app 校验带本平台资产，无本平台包不进候选。
            "available": ap.is_object(),
            "url": if ap.is_object() {
                str_or(ap.get("url").unwrap_or(&Value::Null), "")
            } else {
                String::new()
            },
        },
    })
}

fn start_update_check(st: &Arc<AppState>) {
    kernel::manager().refresh_remote_manifest();
    use std::sync::atomic::Ordering;
    if st.check_alive.load(Ordering::SeqCst) {
        return;
    }
    st.check_alive.store(true, Ordering::SeqCst);
    let me = st.clone();
    std::thread::spawn(move || {
        if let Some(info) = updates::latest_chromium() {
            // 与实际已安装版本比（清单已翻新版时仍要提示已装旧版的用户）；
            // 手动导入版本未知时不提示。
            let cur = kernel::installed_version();
            if !cur.is_empty()
                && cur != "manual"
                && updates::is_newer(&str_or(info.get("version").unwrap_or(&Value::Null), ""), &cur)
            {
                me.candidates
                    .lock()
                    .unwrap()
                    .insert("chromium".into(), info);
            }
        }
        if let Some(info) = updates::latest_app() {
            if updates::is_newer(
                &str_or(info.get("version").unwrap_or(&Value::Null), ""),
                updates::VERSION,
            ) {
                me.candidates.lock().unwrap().insert("app".into(), info);
            }
        }
        if let Some(info) = updates::latest_singbox() {
            let cur = kernel::current_singbox_version();
            if updates::is_newer(&str_or(info.get("version").unwrap_or(&Value::Null), ""), &cur) {
                me.candidates
                    .lock()
                    .unwrap()
                    .insert("singbox".into(), info);
            }
        }
        me.check_alive.store(false, Ordering::SeqCst);
    });
}

/// 手动体检：拨测出口 → 对齐比对 → WebRTC 实测，落盘后返回体检视图。
fn run_health_check(st: &AppState, tap: &Value) -> Value {
    let tap_obj = tap.as_object().cloned().unwrap_or_default();
    let now = now_ts();
    let mut rec = health::normalize_record(tap_obj.get("health").unwrap_or(&Value::Null));
    let link = str_or(tap_obj.get("proxy_link").unwrap_or(&Value::Null), "")
        .trim()
        .to_string();
    let probe = if !link.is_empty() {
        probe_link(&link, true)
    } else {
        Some(health::direct_probe())
    };
    health::apply_probe(&mut rec, probe.as_ref(), now);
    let exit_snap = rec.get("exit").cloned().unwrap_or(Value::Null);
    let align = health::compute_align(
        &tap_obj,
        if exit_snap.is_null() { None } else { Some(&exit_snap) },
        now,
    );
    health::set_item(&mut rec, "align", align);
    let exit_ip = str_or(exit_snap.get("ip").unwrap_or(&Value::Null), "");
    let webrtc = match health::measure_webrtc(&tap_obj, &st.local_base, &exit_ip) {
        Ok(item) => item,
        Err(e) => json!({
            "status": "unknown",
            "detail": trunc(&format!("WebRTC 检测未完成：{}", e), 70),
            "at": now_ts(),
            "code": "webrtc_error",
            "args": { "error": trunc(&e, 50) },
        }),
    };
    health::set_item(&mut rec, "webrtc", webrtc);
    if let Some(o) = rec.as_object_mut() {
        o.insert("checked_at".into(), json!(now_ts()));
    }
    let tap_id = str_or(tap_obj.get("id").unwrap_or(&Value::Null), "");
    let mut patch = Map::new();
    patch.insert("health".into(), rec);
    let _ = store::update_tap(&tap_id, &patch);
    let fresh = store::get_tap(&tap_id).unwrap_or(tap.clone());
    let all = store::list_taps();
    health::view(fresh.as_object().unwrap(), &all)
}

/// 启动后后台补体检（不挡启动、不弹窗）。
fn health_after_start(st: Arc<AppState>, tap_id: String) {
    let tap = match store::get_tap(&tap_id) {
        Some(t) => t,
        None => return,
    };
    let tap_obj = tap.as_object().cloned().unwrap_or_default();
    let now = now_ts();
    let mut rec = health::normalize_record(tap_obj.get("health").unwrap_or(&Value::Null));
    let mut changed = false;
    let link = str_or(tap_obj.get("proxy_link").unwrap_or(&Value::Null), "")
        .trim()
        .to_string();
    if !link.is_empty() {
        if let Some(prec) = proxycache::get(&link) {
            if truthy(prec.get("ok").unwrap_or(&Value::Null)) {
                health::apply_probe(&mut rec, Some(&prec), now);
                let exit_snap = rec.get("exit").cloned().unwrap_or(Value::Null);
                let align = health::compute_align(
                    &tap_obj,
                    if exit_snap.is_null() { None } else { Some(&exit_snap) },
                    now,
                );
                health::set_item(&mut rec, "align", align);
                changed = true;
            }
        }
    }
    let w_at = rec
        .get("items")
        .and_then(|i| i.get("webrtc"))
        .and_then(|w| w.get("at"))
        .map(|v| crate::util::py_int_or0(v))
        .unwrap_or(0);
    if now - w_at > 24 * 3600 {
        let exit_snap = rec.get("exit").cloned().unwrap_or(Value::Null);
        let exit_ip = str_or(exit_snap.get("ip").unwrap_or(&Value::Null), "");
        let item = match health::measure_webrtc(&tap_obj, &st.local_base, &exit_ip) {
            Ok(i) => i,
            Err(_) => json!({
                "status": "unknown", "detail": "WebRTC 检测未完成",
                "at": now, "code": "webrtc_error", "args": {},
            }),
        };
        health::set_item(&mut rec, "webrtc", item);
        changed = true;
    }
    if changed {
        if let Some(o) = rec.as_object_mut() {
            o.insert("checked_at".into(), json!(now));
        }
        let mut patch = Map::new();
        patch.insert("health".into(), rec);
        let _ = store::update_tap(&tap_id, &patch);
    }
}

/// 启动巡检：老环境（无指纹信号记录）标 checking 并排进量测队列。
fn sweep_personas(st: &Arc<AppState>) {
    for tap in store::list_taps() {
        let obj = tap.as_object().cloned().unwrap_or_default();
        let mut cur = tap.clone();
        if obj.get("persona").map(|v| v.is_null()).unwrap_or(true) {
            let id = str_or(obj.get("id").unwrap_or(&Value::Null), "");
            store::set_persona(
                &id,
                Some(json!({
                    "status": "checking", "source": "legacy", "since": now_ts(),
                })),
            );
            cur = store::get_tap(&id).unwrap_or(cur);
        }
        if let Some(o) = cur.as_object() {
            st.measure.ensure(o);
        }
    }
}

/// 存量环境一次性补测：用到的代理若从没测过出口，后台补齐记录。
fn backfill_exits() {
    if paths::singbox_bin().is_none() {
        return;
    }
    let mut links: Vec<String> = Vec::new();
    for t in store::list_taps() {
        let l = str_or(t.get("proxy_link").unwrap_or(&Value::Null), "")
            .trim()
            .to_string();
        if !l.is_empty() && !links.contains(&l) {
            links.push(l);
        }
    }
    for l in links {
        if proxycache::get(&l).is_none() {
            let _ = probe_link(&link_fix(&l), false);
        }
    }
}

fn link_fix(s: &str) -> String {
    s.to_string()
}

/// 服务启动时的后台任务：更新检测 + 出口补测 + persona 巡检。
pub fn start_background(st: &Arc<AppState>) {
    start_update_check(st);
    let st2 = st.clone();
    std::thread::spawn(move || {
        backfill_exits();
        sweep_personas(&st2);
    });
}

// ------------------------------------------------------------ multipart
fn parse_multipart_content(
    body: &Bytes,
    headers: &HeaderMap,
) -> Result<Vec<u8>, (u16, String)> {
    let ctype = headers
        .get("Content-Type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let boundary = ctype
        .split("boundary=")
        .nth(1)
        .map(|s| s.trim().trim_matches('"').to_string())
        .unwrap_or_default();
    if boundary.is_empty() {
        return Err((400, "缺少 multipart boundary".to_string()));
    }
    let head_end = find_subslice(body, b"\r\n\r\n")
        .ok_or_else(|| (400, "上传内容为空".to_string()))?;
    let rest = &body[head_end + 4..];
    let tail = format!("\r\n--{}", boundary);
    let end = find_subslice(rest, tail.as_bytes()).unwrap_or(rest.len());
    Ok(rest[..end].to_vec())
}

/// 从 multipart 头里取上传文件名（内核导入靠它解析版本号与包类型）。
fn parse_multipart_filename(body: &Bytes) -> String {
    let head_end = find_subslice(body, b"\r\n\r\n").unwrap_or(body.len().min(4096));
    let head = String::from_utf8_lossy(&body[..head_end]).to_string();
    if let Some(i) = head.find("filename=\"") {
        let rest = &head[i + "filename=\"".len()..];
        if let Some(j) = rest.find('"') {
            let name = &rest[..j];
            // 只取 basename，防路径穿越
            return name
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(name)
                .to_string();
        }
    }
    String::new()
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

fn write_temp_upload(data: &[u8], suffix: &str) -> Result<PathBuf, (u16, String)> {
    let p = std::env::temp_dir().join(format!(
        "ct-upload-{}-{}{}",
        std::process::id(),
        now_ts(),
        suffix
    ));
    std::fs::write(&p, data).map_err(|e| (500, e.to_string()))?;
    Ok(p)
}

// ------------------------------------------------------------ 启停 / 体检 / 自检页
fn h_start_stop(st: &Arc<AppState>, kind: AuthKind, ref_: &str, action: &str) -> Response {
    let tap_id = match resolve_tap_ref(ref_) {
        Some(id) => id,
        None => return err(404, "环境不存在"),
    };
    let tap0 = match store::get_tap(&tap_id) {
        Some(t) => t,
        None => return err(404, "环境不存在"),
    };
    let tap0_obj = tap0.as_object().cloned().unwrap_or_default();
    if action == "start" && persona::effective_status(&tap0_obj) == "checking" {
        let src = str_or(
            tap0_obj
                .get("persona")
                .and_then(|p| p.get("source"))
                .unwrap_or(&Value::Null),
            "",
        );
        if src == "legacy" {
            return err(409, "环境载入中，请稍候");
        }
        return err(409, "环境创建中，请稍候");
    }
    let mut probe_rec: Option<Value> = None;
    if action == "start" && kind == AuthKind::External {
        let link0 = str_or(tap0_obj.get("proxy_link").unwrap_or(&Value::Null), "")
            .trim()
            .to_string();
        if !link0.is_empty() {
            probe_rec = probe_link(&link0, false);
        }
    }
    let rt = if action == "start" {
        match st.launcher.start(&tap_id) {
            Ok(v) => v,
            Err((code, msg)) => return err(code, &msg),
        }
    } else {
        st.launcher.stop(&tap_id)
    };
    if action == "start" {
        let link = str_or(tap0_obj.get("proxy_link").unwrap_or(&Value::Null), "")
            .trim()
            .to_string();
        if !link.is_empty() {
            let rec = proxycache::get(&link).unwrap_or(Value::Null);
            if !proxycache::is_fresh(&rec) {
                std::thread::spawn(move || {
                    let _ = probe_link(&link, false);
                });
            }
        }
        let stc = st.clone();
        let tid = tap_id.clone();
        std::thread::spawn(move || health_after_start(stc, tid));
    }
    let tap = store::get_tap(&tap_id).unwrap_or(tap0);
    let mut resp = single_view(st, &tap, false);
    if let (Some(ro), Some(vo)) = (rt.as_object(), resp.as_object_mut()) {
        for (k, v) in ro {
            vo.insert(k.clone(), v.clone());
        }
    }
    if let Some(pr) = probe_rec {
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
            m.insert(k.into(), pr.get(k).cloned().unwrap_or(Value::Null));
        }
        resp.as_object_mut()
            .unwrap()
            .insert("probe".into(), Value::Object(m));
    }
    ok(resp)
}

fn h_health_check(st: &AppState, ref_: &str) -> Response {
    let tap_id = match resolve_tap_ref(ref_) {
        Some(id) => id,
        None => return err(404, "环境不存在"),
    };
    let tap0 = match store::get_tap(&tap_id) {
        Some(t) => t,
        None => return err(404, "环境不存在"),
    };
    ok(json!({ "health": run_health_check(st, &tap0) }))
}

fn h_ip_page(st: &AppState, id: &str) -> Response {
    let tap = match store::get_tap(id) {
        Some(t) => t,
        None => return err(404, "环境不存在"),
    };
    let tap_obj = tap.as_object().cloned().unwrap_or_default();
    let tpl_path = st.web_dir.join("ip.html");
    if !tpl_path.is_file() {
        return err(404, "自检页模板缺失");
    }
    let tpl = match std::fs::read_to_string(&tpl_path) {
        Ok(t) => t,
        Err(_) => return err(404, "自检页模板缺失"),
    };
    let expect = json!({
        "name": tap_obj.get("name").cloned().unwrap_or(Value::Null),
        "language": tap_obj.get("language").cloned().unwrap_or(Value::Null),
        "timezone": tap_obj.get("timezone").cloned().unwrap_or(Value::Null),
        "platform": tap_obj.get("platform").cloned().unwrap_or(Value::Null),
        "brand": tap_obj.get("brand").cloned().unwrap_or(Value::Null),
    });
    let enabled = truthy(tap_obj.get("cdp_enabled").unwrap_or(&Value::Null));
    let mut cdp_v = json!({ "enabled": enabled, "ws": "", "http": "" });
    if enabled {
        let rt = st.launcher.runtime(id);
        let mut info = rt.get("cdp").cloned().unwrap_or(Value::Null);
        if truthy(info.get("port").unwrap_or(&Value::Null)) {
            for _ in 0..12 {
                if truthy(info.get("ws").unwrap_or(&Value::Null)) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(150));
                let rt2 = st.launcher.runtime(id);
                info = rt2.get("cdp").cloned().unwrap_or(Value::Null);
            }
            if let Some(o) = cdp_v.as_object_mut() {
                o.insert(
                    "ws".into(),
                    info.get("ws").cloned().unwrap_or(json!("")),
                );
                o.insert(
                    "http".into(),
                    info.get("http").cloned().unwrap_or(json!("")),
                );
            }
        }
    }
    let name = str_or(tap_obj.get("name").unwrap_or(&Value::Null), "");
    let page = tpl
        .replace("__TAP_NAME__", &crate::util::html_escape(&name))
        .replace("__TAP_JSON__", &serde_json::to_string(&expect).unwrap_or_default())
        .replace("__CDP_JSON__", &serde_json::to_string(&cdp_v).unwrap_or_default())
        .replace("__UI_LANG__", &st.ui_lang.lock().unwrap().clone());
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "text/html; charset=utf-8")
        .header("Cache-Control", "no-store")
        .body(Body::from(page))
        .unwrap()
}

fn h_export_download(fname_raw: &str) -> Response {
    let fname = std::path::Path::new(fname_raw)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let fp = transfer::exports_dir().join(&fname);
    if !fp.is_file() {
        return err(404, "导出文件不存在");
    }
    let body = match std::fs::read(&fp) {
        Ok(b) => b,
        Err(_) => return err(404, "导出文件不存在"),
    };
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/octet-stream")
        .header(
            "Content-Disposition",
            format!("attachment; filename*=UTF-8''{}", crate::util::url_quote(&fname)),
        )
        .header("Content-Length", body.len().to_string())
        .body(Body::from(body))
        .unwrap()
}

/// 官网地址（写死白名单）：右下角版本标签点击打开，只此一个地址，
/// 不接受前端传入的任意 URL。
const SITE_URL: &str = "https://cilantrotab.xyz";

/// 打开官网：仅控制台内部凭证可用（同窗口控制的边界），外部令牌
/// 即使 API 已启用也不能借此在用户机器上开页面。
fn h_open_site(kind: AuthKind) -> Response {
    if !matches!(kind, AuthKind::Internal) {
        return err(403, "该接口仅供控制台内部调用");
    }
    open_url(SITE_URL);
    ok(json!({ "opened": true, "url": SITE_URL }))
}

fn open_url(url: &str) {
    #[cfg(target_os = "windows")]
    {
        let mut cmd = std::process::Command::new("cmd");
        cmd.args(["/C", "start", "", url]);
        crate::procutil::configure_spawn(&mut cmd, false);
        let _ = cmd.spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

// ------------------------------------------------------------ 窗口控制（第三阶段）
// 页面标题栏经壳注入的垫片调用本端点执行窗口操作。仅内部凭证可用：
// 闸门只负责区分身份，这里再硬性要求 Internal——外部令牌（哪怕 API
// 已启用）与匿名一律 403。无壳运行时未注册实现，返回 501。
fn h_internal_window(st: &AppState, kind: AuthKind, body: &Map<String, Value>) -> Response {
    if !matches!(kind, AuthKind::Internal) {
        return err(403, "该接口仅供控制台内部调用");
    }
    let ctl = st.window_ctl.lock().unwrap().clone();
    let ctl = match ctl {
        Some(c) => c,
        None => return err(501, "窗口控制不可用（当前为无窗口模式）"),
    };
    let field = |k: &str| body.get(k).unwrap_or(&Value::Null);
    match str_or(field("action"), "").as_str() {
        "minimize" => {
            ctl.minimize();
            ok(json!({}))
        }
        "toggle_maximize" => {
            let m = ctl.toggle_maximize();
            ok(json!({ "maximized": m }))
        }
        "close" => {
            ctl.close();
            ok(json!({}))
        }
        "quit" => {
            ctl.quit();
            ok(json!({}))
        }
        "drag" => {
            ctl.start_dragging();
            ok(json!({}))
        }
        "open_local_page" => {
            // 地址白名单（规格第 223 条）：只允许本机地址，防页面脚本滥用
            let url = str_or(field("url"), "");
            if !(url.starts_with("http://127.0.0.1:") || url.starts_with("http://localhost:")) {
                return ok(json!({ "opened": false }));
            }
            ok(json!({ "opened": ctl.open_local_page(&url) }))
        }
        "pick_save_path" => {
            let name = str_or(field("default_name"), "export.cttap");
            let name = if name.is_empty() { "export.cttap".to_string() } else { name };
            let mut p = ctl.pick_save_path(&name);
            if !p.is_empty() && !p.to_lowercase().ends_with(".cttap") {
                p.push_str(".cttap");
            }
            ok(json!({ "path": p }))
        }
        _ => err(400, "未知窗口动作"),
    }
}

// ------------------------------------------------------------ 分发与路由
async fn dispatch(
    State(st): State<Arc<AppState>>,
    kind: axum::Extension<AuthKind>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // 与现版一致：路由前先对路径做百分号解码（/api/taps/%232 → #2）
    let path = percent_decode(uri.path(), false);
    if method == Method::HEAD {
        return Response::builder()
            .status(StatusCode::OK)
            .header("Content-Length", "0")
            .body(Body::empty())
            .unwrap();
    }
    if method == Method::OPTIONS {
        return Response::builder()
            .status(StatusCode::OK)
            .header("Allow", "GET, POST, PUT, DELETE, HEAD, OPTIONS")
            .header("Content-Length", "0")
            .body(Body::empty())
            .unwrap();
    }
    let get = method == Method::GET;
    let post = method == Method::POST;
    let parsed = |b: &Bytes| body_json(b);
    match (path.as_str(), &method) {
        ("/api/health", _) if get => h_health(),
        ("/api/ui-theme", _) if get => h_get_ui_theme(&st),
        ("/api/ui-theme", _) if post => match parsed(&body) {
            Ok(b) => h_post_ui_theme(&st, &b),
            Err(r) => r,
        },
        ("/api/ui-lang", _) if post => match parsed(&body) {
            Ok(b) => h_post_ui_lang(&st, &b),
            Err(r) => r,
        },
        ("/api/api-token", _) if get => h_get_api_token(),
        ("/api/api-token", _) if post => match parsed(&body) {
            Ok(b) => h_post_api_token(kind.0, &b),
            Err(r) => r,
        },
        ("/api/internal/window", _) if post => match parsed(&body) {
            Ok(b) => h_internal_window(&st, kind.0, &b),
            Err(r) => r,
        },
        ("/api/kernel/status", _) if get => ok(kernel_status_data()),
        ("/api/updates", _) if get => ok(updates_view(&st)),
        ("/api/system", _) if get => {
            let mut info = sysinfo::system_info();
            let running = store::list_taps()
                .iter()
                .filter(|t| {
                    st.launcher.is_running(
                        t.get("id").and_then(|v| v.as_str()).unwrap_or(""),
                    )
                })
                .count();
            if let Some(o) = info.as_object_mut() {
                o.insert("running".into(), json!(running));
            }
            ok(info)
        }
        ("/api/updates/check", _) if post => {
            start_update_check(&st);
            ok(updates_view(&st))
        }
        ("/api/site/open", _) if post => h_open_site(kind.0),
        ("/api/updates/app/open", _) if post => {
            let ap = st
                .candidates
                .lock()
                .unwrap()
                .get("app")
                .cloned()
                .unwrap_or(Value::Null);
            let url = str_or(ap.get("url").unwrap_or(&Value::Null), "");
            if !ap.is_object() || url.is_empty() {
                err(400, "当前没有可用的软件更新")
            } else {
                open_url(&url);
                ok(json!({ "opened": true }))
            }
        }
        ("/api/kernel/download", _) if post => {
            let started = kernel::manager().start_download(None);
            let mut data = kernel::manager().status();
            if let Some(o) = data.as_object_mut() {
                o.insert("started".into(), json!(started));
            }
            ok(data)
        }
        ("/api/kernel/update", _) if post => {
            let info = st
                .candidates
                .lock()
                .unwrap()
                .get("chromium")
                .cloned()
                .unwrap_or(Value::Null);
            if !info.is_object() {
                err(400, "当前没有可用的内核更新")
            } else {
                let manifest = updates::candidate_chromium_manifest(&info);
                let started = kernel::manager().start_download(Some(manifest));
                let mut data = kernel::manager().status();
                if let Some(o) = data.as_object_mut() {
                    o.insert("started".into(), json!(started));
                }
                ok(data)
            }
        }
        ("/api/kernel/import", _) if post => {
            match parse_multipart_content(&body, &headers) {
                Ok(data) => match write_temp_upload(&data, ".zip") {
                    Ok(tmp) => {
                        let fname = parse_multipart_filename(&body);
                        let r = kernel::manager().import_any(&tmp, &fname);
                        let _ = std::fs::remove_file(&tmp);
                        match r {
                            Ok(exe) => ok(json!({
                                "installed": true,
                                "exe": exe.to_string_lossy().to_string(),
                            })),
                            Err(e) => err(500, &e),
                        }
                    }
                    Err((code, msg)) => err(code, &msg),
                },
                Err((code, msg)) => err(code, &msg),
            }
        }
        ("/api/singbox/status", _) if get => ok(st.singbox_mgr.status()),
        ("/api/singbox/download", _) if post => {
            if st.singbox_mgr.start_download() {
                ok(json!({ "started": true }))
            } else {
                err(409, "sing-box 正在下载中")
            }
        }
        ("/api/singbox/import", _) if post => {
            match parse_multipart_content(&body, &headers) {
                Ok(data) => match st.singbox_mgr.import_zip(&data) {
                    Ok(v) => ok(v),
                    Err(e) => err(500, &e),
                },
                Err((code, msg)) => err(code, &msg),
            }
        }
        ("/api/singbox/update", _) if post => {
            let info = st
                .candidates
                .lock()
                .unwrap()
                .get("singbox")
                .cloned()
                .unwrap_or(Value::Null);
            if !info.is_object() {
                err(400, "当前没有可用的 sing-box 更新")
            } else {
                let started = st.singbox_updater.start(info);
                let mut data = updates_view(&st);
                if let Some(o) = data.as_object_mut() {
                    o.insert("started".into(), json!(started));
                }
                ok(data)
            }
        }
        ("/api/proxy/check", _) if post => match parsed(&body) {
            Ok(b) => {
                let link = str_or(b.get("link").unwrap_or(&Value::Null), "");
                match proxy::parse_proxy_link(&link) {
                    Ok(outbound) => {
                        let pv = b.get("port").cloned().unwrap_or(Value::Null);
                        let port = if !truthy(&pv) {
                            store::PORT_BASE
                        } else {
                            match py_int(&pv) {
                                Some(p) => p,
                                None => {
                                    return err(
                                        400,
                                        &format!(
                                            "invalid literal for int(): '{}'",
                                            py_str(&pv)
                                        ),
                                    )
                                }
                            }
                        };
                        match st.proxy_mgr.check_config(&outbound, port) {
                            Ok(()) => ok(json!({
                                "type": outbound.get("type").cloned().unwrap_or(Value::Null),
                                "server": outbound.get("server").cloned().unwrap_or(Value::Null),
                                "server_port": outbound
                                    .get("server_port")
                                    .cloned()
                                    .unwrap_or(Value::Null),
                            })),
                            Err(e) => err(409, &e.msg()),
                        }
                    }
                    Err(e) => err(400, &e),
                }
            }
            Err(r) => r,
        },
        ("/api/proxy/test", _) if post => match parsed(&body) {
            Ok(b) => {
                let link = str_or(b.get("link").unwrap_or(&Value::Null), "");
                match proxy::parse_proxy_link(&link) {
                    Err(e) => ok(json!({
                        "success": false, "stage": "parse", "error": trunc(&e, 60),
                    })),
                    Ok(outbound) => {
                        let mut result = proxy::test_connection(&outbound, 10.0);
                        if let Some(o) = result.as_object_mut() {
                            o.insert(
                                "type".into(),
                                outbound.get("type").cloned().unwrap_or(Value::Null),
                            );
                            o.insert(
                                "server".into(),
                                json!(str_or(
                                    outbound.get("server").unwrap_or(&Value::Null),
                                    ""
                                )),
                            );
                            o.insert(
                                "server_port".into(),
                                json!(crate::util::py_int(
                                    outbound.get("server_port").unwrap_or(&Value::Null)
                                )
                                .unwrap_or(0)),
                            );
                        }
                        if truthy(result.get("success").unwrap_or(&Value::Null)) {
                            if let Ok(info) = proxy::link_info(&link) {
                                let rec = json!({
                                    "ok": true,
                                    "ip": str_or(result.get("ip").unwrap_or(&Value::Null), ""),
                                    "country": str_or(
                                        result.get("country").unwrap_or(&Value::Null), ""),
                                    "region": str_or(
                                        result.get("region").unwrap_or(&Value::Null), ""),
                                    "timezone": str_or(
                                        result.get("timezone").unwrap_or(&Value::Null), ""),
                                    "protocol": info
                                        .get("protocol")
                                        .cloned()
                                        .unwrap_or(Value::Null),
                                    "encrypted": info
                                        .get("encrypted")
                                        .cloned()
                                        .unwrap_or(Value::Null),
                                    "checked_at": now_ts(),
                                    "source": "local",
                                });
                                proxycache::put(&link, &rec);
                            }
                        }
                        ok(result)
                    }
                }
            }
            Err(r) => r,
        },
        ("/api/labels", _) if get => ok(settings::load_labels()),
        ("/api/labels/group", _) if post => match parsed(&body) {
            Ok(b) => {
                let name = str_or(b.get("name").unwrap_or(&Value::Null), "")
                    .trim()
                    .to_string();
                if name.is_empty() {
                    err(400, "分组名不能为空")
                } else {
                    ok(settings::add_label_group(&name))
                }
            }
            Err(r) => r,
        },
        ("/api/labels/tag", _) if post => match parsed(&body) {
            Ok(b) => {
                let name = str_or(b.get("name").unwrap_or(&Value::Null), "")
                    .trim()
                    .to_string();
                if name.is_empty() {
                    err(400, "标签名不能为空")
                } else {
                    let color = str_or(b.get("color").unwrap_or(&Value::Null), "purple");
                    ok(settings::add_label_tag(&name, &color))
                }
            }
            Err(r) => r,
        },
        ("/api/taps", _) if get => {
            let taps = store::list_taps();
            ok(Value::Array(views_for(&taps, None, &st.launcher)))
        }
        ("/api/taps", _) if post => match parsed(&body) {
            Ok(b) => h_post_taps(&st, &b),
            Err(r) => r,
        },
        ("/api/taps/delete", _) if post => match parsed(&body) {
            Ok(b) => {
                let mut deleted: Vec<Value> = Vec::new();
                if let Some(Value::Array(ids)) = b.get("ids") {
                    for x in ids {
                        if let Some(id) = resolve_tap_ref(&py_str(x)) {
                            st.launcher.stop(&id);
                            store::delete_tap(&id);
                            deleted.push(json!(id));
                        }
                    }
                }
                ok(json!({ "deleted": deleted }))
            }
            Err(r) => r,
        },
        ("/api/taps/export", _) if post => match parsed(&body) {
            Ok(b) => {
                let ids: Vec<String> = match b.get("ids") {
                    Some(Value::Array(a)) => a
                        .iter()
                        .map(|x| {
                            let s = py_str(x);
                            resolve_tap_ref(&s).unwrap_or(s)
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                let mode = str_or(b.get("mode").unwrap_or(&Value::Null), "config");
                let out_path = str_or(b.get("path").unwrap_or(&Value::Null), "")
                    .trim()
                    .to_string();
                let out_path = if out_path.is_empty() {
                    None
                } else {
                    Some(PathBuf::from(out_path))
                };
                let launcher = st.launcher.clone();
                let is_running = move |id: &str| launcher.is_running(id);
                match transfer::export_package(&ids, &mode, &is_running, out_path) {
                    Ok(pkg) => ok(json!({
                        "filename": pkg
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default(),
                        "path": pkg.to_string_lossy().to_string(),
                    })),
                    Err((code, msg)) => err(code, &msg),
                }
            }
            Err(r) => r,
        },
        ("/api/taps/import", _) if post => {
            match parse_multipart_content(&body, &headers) {
                Ok(data) => match write_temp_upload(&data, ".zip") {
                    Ok(tmp) => {
                        let r = transfer::import_package(&tmp);
                        let _ = std::fs::remove_file(&tmp);
                        match r {
                            Ok(created) => {
                                // 与现版一致：对 created 的 {id,name} 调
                                // ensure_measuring（无 persona 字段，实际为空操作）
                                for c in &created {
                                    let mut m = Map::new();
                                    m.insert(
                                        "id".into(),
                                        c.get("id").cloned().unwrap_or(Value::Null),
                                    );
                                    m.insert(
                                        "name".into(),
                                        c.get("name").cloned().unwrap_or(Value::Null),
                                    );
                                    st.measure.ensure(&m);
                                }
                                ok(json!({ "created": created }))
                            }
                            Err((code, msg)) => err(code, &msg),
                        }
                    }
                    Err((code, msg)) => err(code, &msg),
                },
                Err((code, msg)) => err(code, &msg),
            }
        },
        _ => {
            if get {
                if let Some(fname) = path.strip_prefix("/api/exports/") {
                    return h_export_download(fname);
                }
                if let Some(id) = path.strip_prefix("/ip/") {
                    if !id.is_empty()
                        && id
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                    {
                        return h_ip_page(&st, id);
                    }
                }
            }
            // /api/taps/<ref> 与 /api/taps/<ref>/health
            if let Some(rest) = path.strip_prefix("/api/taps/") {
                if post && rest.ends_with("/health/check") {
                    let r = rest.trim_end_matches("/health/check").trim_matches('/');
                    return h_health_check(&st, r);
                }
                if post && (rest.ends_with("/start") || rest.ends_with("/stop")) {
                    let (r, action) = if let Some(x) = rest.strip_suffix("/start") {
                        (x.trim_matches('/'), "start")
                    } else {
                        (rest.strip_suffix("/stop").unwrap_or("").trim_matches('/'), "stop")
                    };
                    return h_start_stop(&st, kind.0, r, action);
                }
                if get && rest.ends_with("/health") {
                    let r = rest.trim_end_matches("/health").trim_matches('/');
                    return match resolve_tap_ref(r) {
                        Some(id) => match store::get_tap(&id) {
                            Some(tap) => {
                                let all = store::list_taps();
                                ok(json!({ "health": health::view(
                                    tap.as_object().unwrap(), &all) }))
                            }
                            None => err(404, "环境不存在"),
                        },
                        None => err(404, "环境不存在"),
                    };
                }
                let r = rest.trim_matches('/');
                if !r.contains('/') {
                    if get {
                        return match resolve_tap_ref(r) {
                            Some(id) => match store::get_tap(&id) {
                                Some(tap) => ok(single_view(&st, &tap, true)),
                                None => err(404, "环境不存在"),
                            },
                            None => err(404, "环境不存在"),
                        };
                    }
                    if method == Method::PUT {
                        return match parsed(&body) {
                            Ok(b) => h_put_tap(&st, r, &b),
                            Err(r2) => r2,
                        };
                    }
                    if method == Method::DELETE {
                        return match resolve_tap_ref(r) {
                            Some(id) => {
                                st.launcher.stop(&id);
                                store::delete_tap(&id);
                                ok(json!({ "deleted": id }))
                            }
                            None => err(404, "环境不存在"),
                        };
                    }
                }
            }
            if get {
                serve_static(&st, &path)
            } else {
                err(404, "接口不存在")
            }
        }
    }
}

pub fn build_router(st: Arc<AppState>) -> Router {
    Router::new()
        .route("/", any(dispatch))
        .route("/{*path}", any(dispatch))
        .layer(DefaultBodyLimit::max(1024 * 1024 * 1024))
        .layer(middleware::from_fn(gate))
        .with_state(st)
}

pub fn new_state(port: u16) -> Arc<AppState> {
    let proxy_mgr = Arc::new(proxy::ProxyManager::new());
    let kernel_mgr = kernel::manager();
    let ui_base = format!("http://127.0.0.1:{}", port);
    let local_base = format!("http://127.0.0.1:{}/", port);
    let launcher = Arc::new(Launcher::new(
        proxy_mgr.clone(),
        kernel_mgr,
        ui_base,
    ));
    let mut candidates = Map::new();
    candidates.insert("chromium".into(), Value::Null);
    candidates.insert("singbox".into(), Value::Null);
    candidates.insert("app".into(), Value::Null);
    Arc::new(AppState {
        ui_lang: Mutex::new("zh".to_string()),
        ui_theme: Mutex::new(None),
        web_dir: paths::resource_dir().join("web"),
        launcher,
        proxy_mgr,
        singbox_mgr: Arc::new(SingboxManager::new()),
        singbox_updater: Arc::new(updates::SingboxUpdater::new()),
        candidates: Mutex::new(candidates),
        measure: Arc::new(MeasureQueue::new(local_base.clone())),
        local_base,
        port,
        check_alive: std::sync::atomic::AtomicBool::new(false),
        window_ctl: Mutex::new(None),
    })
}
