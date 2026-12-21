//! 环境体检的读取侧：记录规范化、撞车现算、汇总与视图。
//! 与现版 health.py 的 normalize_record / collision_map / summarize / view
//! 对齐；拨测与 WebRTC 实测（写侧）属下一阶段。

use crate::persona;
use crate::util::{py_int_or0, py_str, truthy};
use serde_json::{json, Map, Value};

const ITEM_KEYS: [&str; 3] = ["exit", "align", "webrtc"];

fn item(status: &str, detail: &str, at: i64, code: &str, args: Value) -> Value {
    json!({
        "status": status,
        "detail": detail,
        "at": at,
        "code": code,
        "args": args,
    })
}

fn empty_item() -> Value {
    item("unknown", "", 0, "", json!({}))
}

pub fn empty_record() -> Value {
    json!({
        "checked_at": 0,
        "exit": null,
        "items": {
            "exit": empty_item(),
            "align": empty_item(),
            "webrtc": empty_item(),
        },
    })
}

/// 把任意来源的 health 字段收敛成标准形状（坏数据回落为空记录）。
pub fn normalize_record(rec: &Value) -> Value {
    let r = match rec.as_object() {
        Some(r) => r,
        None => return empty_record(),
    };
    let mut out = empty_record();
    let om = out.as_object_mut().unwrap();
    om.insert(
        "checked_at".into(),
        Value::from(py_int_or0(r.get("checked_at").unwrap_or(&Value::Null))),
    );
    if let Some(ex) = r.get("exit").and_then(|v| v.as_object()) {
        if truthy(ex.get("ip").unwrap_or(&Value::Null)) {
            om.insert(
                "exit".into(),
                json!({
                    "ip": crate::util::str_or(ex.get("ip").unwrap_or(&Value::Null), ""),
                    "country": crate::util::str_or(ex.get("country").unwrap_or(&Value::Null), ""),
                    "region": crate::util::str_or(ex.get("region").unwrap_or(&Value::Null), ""),
                    "timezone": crate::util::str_or(ex.get("timezone").unwrap_or(&Value::Null), ""),
                    "at": py_int_or0(ex.get("at").unwrap_or(&Value::Null)),
                }),
            );
        }
    }
    if let Some(items) = r.get("items").and_then(|v| v.as_object()) {
        let out_items = om
            .get_mut("items")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .clone();
        let mut new_items = out_items;
        for k in ITEM_KEYS {
            if let Some(it) = items.get(k).and_then(|v| v.as_object()) {
                let status = it.get("status").and_then(|v| v.as_str()).unwrap_or("");
                if ["ok", "warn", "bad", "unknown"].contains(&status) {
                    let args = match it.get("args") {
                        Some(a @ Value::Object(_)) => a.clone(),
                        _ => json!({}),
                    };
                    new_items.insert(
                        k.into(),
                        item(
                            status,
                            &it.get("detail").map(|v| py_str(v)).unwrap_or_default(),
                            py_int_or0(it.get("at").unwrap_or(&Value::Null)),
                            &it.get("code").map(|v| py_str(v)).unwrap_or_default(),
                            args,
                        ),
                    );
                }
            }
        }
        om.insert("items".into(), Value::Object(new_items));
    }
    out
}

/// {tap_id: [撞车的环境名, ...]}：信号组合键相同的已定案环境互撞。
pub fn collision_map(taps: &[Value]) -> Map<String, Value> {
    let mut by_key: Vec<(String, Vec<&Map<String, Value>>)> = Vec::new();
    for t in taps {
        if let Some(o) = t.as_object() {
            if let Some(k) = persona::key_of(o.get("persona").unwrap_or(&Value::Null)) {
                if let Some(entry) = by_key.iter_mut().find(|(kk, _)| *kk == k) {
                    entry.1.push(o);
                } else {
                    by_key.push((k, vec![o]));
                }
            }
        }
    }
    let mut out = Map::new();
    for (_, group) in &by_key {
        if group.len() < 2 {
            continue;
        }
        for t in group {
            let tid = t.get("id").map(|v| py_str(v)).unwrap_or_default();
            let mut names: Vec<Value> = Vec::new();
            for x in group {
                if x.get("id") == t.get("id") {
                    continue;
                }
                let num = x.get("num").unwrap_or(&Value::Null);
                let prefix = if truthy(num) {
                    format!("#{} ", py_str(num))
                } else {
                    String::new()
                };
                names.push(Value::String(format!(
                    "{}{}",
                    prefix,
                    x.get("name").map(|v| crate::util::str_or(v, "")).unwrap_or_default()
                )));
            }
            out.insert(tid, Value::Array(names));
        }
    }
    out
}

/// 汇总：有 bad 取 bad，其次 warn，其次 ok，全未检测才是 unknown。
pub fn summarize(statuses: &[&str]) -> &'static str {
    if statuses.contains(&"bad") {
        "bad"
    } else if statuses.contains(&"warn") {
        "warn"
    } else if statuses.contains(&"ok") {
        "ok"
    } else {
        "unknown"
    }
}

/// 体检视图：落盘的三项 + 现算的撞车项 + 汇总 + 卡片短结论 top。
pub fn view(tap: &Map<String, Value>, all_taps: &[Value]) -> Value {
    let rec = normalize_record(tap.get("health").unwrap_or(&Value::Null));
    let checked_at = rec.get("checked_at").cloned().unwrap_or(Value::Null);
    let mut items = rec
        .get("items")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let cmap = collision_map(all_taps);
    let tid = tap.get("id").map(|v| py_str(v)).unwrap_or_default();
    let collision = match cmap.get(&tid) {
        Some(names) => {
            let name_strs: Vec<String> = names
                .as_array()
                .map(|a| a.iter().map(|v| py_str(v)).collect())
                .unwrap_or_default();
            item(
                "warn",
                &format!("与 {} 指纹信号相同", name_strs.join("、")),
                py_int_or0(&checked_at),
                "collision_same",
                json!({ "names": names }),
            )
        }
        None => {
            if persona::key_of(tap.get("persona").unwrap_or(&Value::Null)).is_some() {
                item("ok", "指纹信号无撞车", py_int_or0(&checked_at), "collision_ok", json!({}))
            } else {
                item(
                    "unknown",
                    "指纹信号未定案",
                    py_int_or0(&checked_at),
                    "collision_pending",
                    json!({}),
                )
            }
        }
    };
    items.insert("collision".into(), collision);
    let statuses: Vec<&str> = items
        .values()
        .map(|i| i.get("status").and_then(|v| v.as_str()).unwrap_or(""))
        .collect();
    let summary = summarize(&statuses);
    let mut top = Value::Null;
    if summary == "warn" || summary == "bad" {
        for key in ["webrtc", "exit", "align", "collision"] {
            if let Some(it) = items.get(key) {
                if it.get("status").and_then(|v| v.as_str()) == Some(summary) {
                    top = json!({
                        "key": key,
                        "status": summary,
                        "detail": it.get("detail").cloned().unwrap_or(Value::Null),
                        "code": it.get("code").cloned().unwrap_or(Value::Null),
                        "args": it.get("args").cloned().unwrap_or(json!({})),
                    });
                    break;
                }
            }
        }
    }
    json!({
        "checked_at": checked_at,
        "exit": rec.get("exit").cloned().unwrap_or(Value::Null),
        "items": items,
        "summary": summary,
        "top": top,
    })
}

// ------------------------------------------------------------ 写侧（体检）

pub fn set_item(rec: &mut Value, key: &str, it: Value) {
    let om = crate::util::obj_mut(rec);
    if !om.get("items").map(|v| v.is_object()).unwrap_or(false) {
        om.insert("items".into(), json!({}));
    }
    om.get_mut("items")
        .unwrap()
        .as_object_mut()
        .unwrap()
        .insert(key.into(), it);
}

/// 把一次拨测结果并入体检记录：更新出口项与已知出口快照。
/// probe 为 None 表示本地组件问题（不记坏账）；拨测失败不覆盖已知出口。
pub fn apply_probe(rec: &mut Value, probe: Option<&Value>, now: i64) {
    let probe = match probe {
        None => {
            set_item(
                rec,
                "exit",
                item("unknown", "本地代理组件未就绪，未能拨测", now, "exit_no_component", json!({})),
            );
            return;
        }
        Some(p) => p,
    };
    if !truthy(probe.get("ok").unwrap_or(&Value::Null)) {
        let err = crate::util::trunc(
            &crate::util::str_or(probe.get("error").unwrap_or(&Value::Null), "未知错误"),
            60,
        );
        set_item(
            rec,
            "exit",
            item(
                "bad",
                &format!("拨测失败：{}", err),
                now,
                "exit_probe_failed",
                json!({ "error": err }),
            ),
        );
        return;
    }
    let old = rec.get("exit").cloned().unwrap_or(Value::Null);
    let snap = json!({
        "ip": crate::util::str_or(probe.get("ip").unwrap_or(&Value::Null), ""),
        "country": crate::util::str_or(probe.get("country").unwrap_or(&Value::Null), ""),
        "region": crate::util::str_or(probe.get("region").unwrap_or(&Value::Null), ""),
        "timezone": crate::util::str_or(probe.get("timezone").unwrap_or(&Value::Null), ""),
        "at": now,
    });
    let old_country = crate::util::str_or(old.get("country").unwrap_or(&Value::Null), "");
    let new_country = crate::util::str_or(snap.get("country").unwrap_or(&Value::Null), "");
    let ip = crate::util::str_or(snap.get("ip").unwrap_or(&Value::Null), "");
    if !old_country.is_empty() && !new_country.is_empty() && old_country != new_country {
        set_item(
            rec,
            "exit",
            item(
                "warn",
                &format!("出口国家变化：{} → {}（现出口 {}）", old_country, new_country, ip),
                now,
                "exit_country_changed",
                json!({ "old": old_country, "new": new_country, "ip": ip }),
            ),
        );
    } else {
        set_item(
            rec,
            "exit",
            item(
                "ok",
                &format!("出口 {}（{}）", ip, new_country),
                now,
                "exit_ok",
                json!({ "ip": ip, "country": new_country }),
            ),
        );
    }
    let om = crate::util::obj_mut(rec);
    om.insert("exit".into(), snap);
    om.insert("checked_at".into(), json!(now));
}

/// 无代理环境的出口查询：直连查一次地理信息（不走任何代理）。
pub fn direct_probe() -> Value {
    let data = match crate::proxy::direct_geo(std::time::Duration::from_secs(8)) {
        Ok(d) => d,
        Err(e) => {
            return json!({ "ok": false, "error": crate::util::trunc(&e, 60) });
        }
    };
    if data.get("status").and_then(|v| v.as_str()) == Some("success") {
        json!({
            "ok": true,
            "ip": crate::util::str_or(data.get("query").unwrap_or(&Value::Null), ""),
            "country": crate::util::str_or(data.get("countryCode").unwrap_or(&Value::Null), ""),
            "region": crate::util::str_or(data.get("regionName").unwrap_or(&Value::Null), ""),
            "timezone": crate::util::str_or(data.get("timezone").unwrap_or(&Value::Null), ""),
        })
    } else {
        let msg = crate::util::str_or(data.get("message").unwrap_or(&Value::Null), "");
        json!({ "ok": false, "error": format!("查询失败：{}", crate::util::trunc(&msg, 40)) })
    }
}

/// 时区/语言与已知出口比对（纯本地）。snap 为空标未检测。
pub fn compute_align(tap: &Map<String, Value>, snap: Option<&Value>, now: i64) -> Value {
    let snap = match snap {
        Some(s) if !s.is_null() => s,
        _ => {
            return item("unknown", "尚无出口记录，先做一次体检", now, "align_no_exit", json!({}));
        }
    };
    let mut texts: Vec<String> = Vec::new();
    let mut problems: Vec<Value> = Vec::new();
    let tz = crate::util::str_or(tap.get("timezone").unwrap_or(&Value::Null), "");
    let snap_tz = crate::util::str_or(snap.get("timezone").unwrap_or(&Value::Null), "");
    if !snap_tz.is_empty() && !tz.is_empty() && tz != snap_tz {
        texts.push(format!("时区 {} 与出口时区 {} 不一致", tz, snap_tz));
        problems.push(json!({ "code": "tz_mismatch", "tz": tz, "exit_tz": snap_tz }));
    }
    let country = crate::util::str_or(snap.get("country").unwrap_or(&Value::Null), "");
    let lang = crate::util::str_or(tap.get("language").unwrap_or(&Value::Null), "");
    if let Some(exp) = crate::proxy::country_locale(&country) {
        if !lang.is_empty() && exp.split('-').next() != lang.split('-').next() {
            texts.push(format!("语言 {} 与出口国家常用语言 {} 不符", lang, exp));
            problems.push(json!({ "code": "lang_mismatch", "lang": lang, "expected": exp }));
        }
    }
    if !problems.is_empty() {
        return item(
            "warn",
            &texts.join("；"),
            now,
            "align_mismatch",
            json!({ "problems": problems }),
        );
    }
    item("ok", "时区与语言和出口对齐", now, "align_ok", json!({}))
}

// ------------------------------------------------------------ WebRTC
pub const WEBRTC_JS: &str = r##"(async () => {
  const found = [];
  try {
    const pc = new RTCPeerConnection({iceServers: [{urls: "stun:stun.l.google.com:19302"}]});
    pc.createDataChannel("ct");
    pc.onicecandidate = (e) => { if (e.candidate && e.candidate.candidate) found.push(e.candidate.candidate); };
    const offer = await pc.createOffer();
    await pc.setLocalDescription(offer);
    const t0 = Date.now();
    while (Date.now() - t0 < 5000) {
      if (pc.iceGatheringState === "complete") break;
      await new Promise(r => setTimeout(r, 200));
    }
    try { pc.close(); } catch (e) {}
  } catch (e) {}
  return found;
})()"##;

/// 解析 ICE 候选：(srflx 公网 IP, host 裸局域网 IP)。mDNS 名视为已遮蔽。
pub fn parse_candidates(cands: &[Value]) -> (Vec<String>, Vec<String>) {
    let mut srflx: Vec<String> = Vec::new();
    let mut host_ip: Vec<String> = Vec::new();
    for c in cands {
        let s = crate::util::str_or(c, "");
        let toks: Vec<&str> = s.split_whitespace().collect();
        if toks.len() < 8 || !toks[0].starts_with("candidate:") || toks[6] != "typ" {
            continue;
        }
        if toks[1].parse::<i64>().is_err()
            || toks[3].parse::<i64>().is_err()
            || toks[5].parse::<i64>().is_err()
        {
            continue;
        }
        let addr = toks[4].to_string();
        let typ = toks[7];
        if typ == "srflx" {
            if !srflx.contains(&addr) {
                srflx.push(addr);
            }
        } else if typ == "host" && is_ipv4(&addr) {
            if !host_ip.contains(&addr) {
                host_ip.push(addr);
            }
        }
    }
    (srflx, host_ip)
}

fn is_ipv4(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 4
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

/// 根据候选与已知出口判泄漏，返回 webrtc 体检项。
pub fn judge_webrtc(
    srflx: &[String],
    host_ip: &[String],
    exit_ip: &str,
    has_proxy: bool,
    now: i64,
) -> Value {
    if !srflx.is_empty() {
        if has_proxy && !exit_ip.is_empty() {
            let leaked: Vec<String> = srflx
                .iter()
                .filter(|ip| ip.as_str() != exit_ip)
                .cloned()
                .collect();
            if !leaked.is_empty() {
                return item(
                    "bad",
                    &format!("WebRTC 暴露了非出口公网 IP：{}", leaked.join("、")),
                    now,
                    "webrtc_leak",
                    json!({ "ips": leaked, "exit": exit_ip }),
                );
            }
            return item("ok", "WebRTC 公网候选与出口一致", now, "webrtc_ok_exit", json!({}));
        }
        if has_proxy {
            return item(
                "unknown",
                &format!("收集到公网候选 {}，但无出口记录可比对", srflx.join("、")),
                now,
                "webrtc_no_exit",
                json!({ "ips": srflx }),
            );
        }
        return item(
            "ok",
            &format!("WebRTC 公网候选为 {}", srflx.join("、")),
            now,
            "webrtc_ok_direct",
            json!({ "ips": srflx }),
        );
    }
    if !host_ip.is_empty() {
        return item(
            "warn",
            &format!("WebRTC 暴露了局域网地址：{}", host_ip.join("、")),
            now,
            "webrtc_host",
            json!({ "ips": host_ip }),
        );
    }
    item(
        "unknown",
        "未收集到公网候选，无法确认（代理可能不支持 UDP）",
        now,
        "webrtc_none",
        json!({}),
    )
}

/// 临时档案按环境的代理与 WebRTC 策略实测一次，返回 webrtc 体检项。
/// 失败返回 Err（消息与现版异常文本对应），调用方兜底记 unknown。
pub fn measure_webrtc(
    tap: &Map<String, Value>,
    base_url: &str,
    exit_ip: &str,
) -> Result<Value, String> {
    use std::process::{Command, Stdio};
    let now = crate::util::now_ts();
    let exe = crate::kernel::chrome_exe_builtin()
        .ok_or_else(|| "内核未安装，无法检测 WebRTC".to_string())?;
    let link = crate::util::str_or(tap.get("proxy_link").unwrap_or(&Value::Null), "")
        .trim()
        .to_string();
    let mut sb_proc: Option<std::process::Child> = None;
    let mut cfg_tmp: Option<std::path::PathBuf> = None;
    let mut proxy_port: Option<u16> = None;
    if !link.is_empty() {
        let sb = crate::paths::singbox_bin()
            .ok_or_else(|| "找不到 sing-box 程序".to_string())?;
        let outbound = crate::proxy::parse_proxy_link(&link)?;
        let pp = crate::cdp::free_port();
        proxy_port = Some(pp);
        let mut cfg = crate::proxy::build_singbox_config(&outbound, pp as i64);
        cfg["inbounds"][0]["type"] = json!("mixed");
        crate::paths::ensure_dirs();
        let tmp_cfg = crate::paths::run_dir().join(format!("_rtc-{}.json", std::process::id()));
        std::fs::write(&tmp_cfg, serde_json::to_string(&cfg).unwrap_or_default())
            .map_err(|e| e.to_string())?;
        cfg_tmp = Some(tmp_cfg.clone());
        let (rc, _o, _e) = crate::procutil::run_capture(
            &sb.to_string_lossy(),
            &["check", "-c", &tmp_cfg.to_string_lossy()],
            std::time::Duration::from_secs(20),
        )
        .map_err(|e| e)?;
        if rc != 0 {
            let _ = std::fs::remove_file(&tmp_cfg);
            return Err("代理配置不合法，无法检测 WebRTC".to_string());
        }
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(crate::paths::logs_dir().join("singbox-rtc.log"))
            .map_err(|e| e.to_string())?;
        let log2 = log.try_clone().map_err(|e| e.to_string())?;
        let mut cmd = Command::new(&sb);
        cmd.args(["run", "-c", &tmp_cfg.to_string_lossy()])
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log2));
        crate::procutil::configure_spawn(&mut cmd, false);
        let proc = cmd.spawn().map_err(|e| e.to_string())?;
        crate::procutil::winjob_assign(&proc);
        sb_proc = Some(proc);
        if !crate::proxy::wait_port(pp, std::time::Duration::from_secs(6)) {
            if let Some(mut p) = sb_proc.take() {
                crate::procutil::terminate_child(&mut p);
            }
            let _ = std::fs::remove_file(&tmp_cfg);
            return Err("本地代理启动失败，无法检测 WebRTC".to_string());
        }
    }
    let cleanup = |sb_proc: &mut Option<std::process::Child>,
                   cfg_tmp: &Option<std::path::PathBuf>| {
        if let Some(mut p) = sb_proc.take() {
            if matches!(p.try_wait(), Ok(None)) {
                crate::procutil::terminate_child(&mut p);
                if !crate::procutil::wait_timeout(&mut p, std::time::Duration::from_secs(3)) {
                    let _ = p.kill();
                }
            }
        }
        if let Some(f) = cfg_tmp {
            let _ = std::fs::remove_file(f);
        }
    };
    let port = crate::cdp::pick_port(0);
    let tmp = std::env::temp_dir().join(format!(
        "ct-rtc-{}-{}",
        std::process::id(),
        crate::util::now_ts()
    ));
    let _ = std::fs::create_dir_all(&tmp);
    let mut args: Vec<String> = vec![
        exe.to_string_lossy().to_string(),
        "--headless=new".into(),
        format!("--user-data-dir={}", tmp.to_string_lossy()),
        format!(
            "--fingerprint={}",
            crate::util::py_str(tap.get("seed").unwrap_or(&Value::Null))
        ),
        format!(
            "--fingerprint-platform={}",
            crate::util::py_str(tap.get("platform").unwrap_or(&Value::Null))
        ),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        format!("--remote-debugging-port={}", port),
        "--remote-allow-origins=*".into(),
    ];
    let lang = crate::util::str_or(tap.get("language").unwrap_or(&Value::Null), "");
    if !lang.is_empty() {
        args.push(format!("--lang={}", lang));
    }
    args.extend(crate::store::brand_version_args(tap));
    if let Some(arg) = crate::store::platform_version_arg(tap) {
        args.push(arg);
    }
    if tap.get("gpu_accel").and_then(|v| v.as_str()) != Some("on") {
        args.push("--disable-gpu".into());
        args.push("--enable-unsafe-swiftshader".into());
    }
    let wrtc = crate::util::str_or(tap.get("webrtc_policy").unwrap_or(&Value::Null), "default");
    if wrtc == "public" {
        args.push("--force-webrtc-ip-handling-policy=default_public_interface_only".into());
    } else if wrtc == "noudp" {
        args.push("--force-webrtc-ip-handling-policy=disable_non_proxied_udp".into());
    }
    if let Some(pp) = proxy_port {
        args.push(format!("--proxy-server=socks5://127.0.0.1:{}", pp));
        let sep = if cfg!(windows) { ";" } else { "," };
        args.push(format!("--proxy-bypass-list=127.0.0.1{}localhost", sep));
    }
    let extra = crate::util::str_or(tap.get("extra_flags").unwrap_or(&Value::Null), "")
        .trim()
        .to_string();
    if !extra.is_empty() {
        args.extend(crate::util::shlex_split(&extra, true));
    }
    args.push(base_url.to_string());
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..])
        .envs(crate::store::locale_env(tap))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::procutil::configure_spawn(&mut cmd, false);
    let mut proc = match cmd.spawn() {
        Ok(p) => p,
        Err(e) => {
            cleanup(&mut sb_proc, &cfg_tmp);
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(e.to_string());
        }
    };
    let result = (|| -> Result<Value, String> {
        if !crate::cdp::wait_ready(port, 32) {
            return Err("检测浏览器未就绪".to_string());
        }
        let mut client = crate::cdp::Cdp::new(port);
        let r = (|| -> Result<Value, String> {
            client.connect()?;
            client.call("Runtime.enable", None)?;
            std::thread::sleep(std::time::Duration::from_millis(900));
            client.call(
                "Runtime.evaluate",
                Some(json!({
                    "expression": WEBRTC_JS, "returnByValue": true, "awaitPromise": true,
                })),
            )
        })();
        client.close();
        let r = r?;
        let val = r
            .get("result")
            .and_then(|x| x.get("value"))
            .cloned()
            .unwrap_or(Value::Null);
        let cands: Vec<Value> = match &val {
            Value::Array(a) => a.clone(),
            _ => Vec::new(),
        };
        let (srflx, host_ip) = parse_candidates(&cands);
        Ok(judge_webrtc(&srflx, &host_ip, exit_ip, !link.is_empty(), now))
    })();
    crate::procutil::terminate_child(&mut proc);
    if !crate::procutil::wait_timeout(&mut proc, std::time::Duration::from_secs(5)) {
        let _ = proc.kill();
    }
    let _ = std::fs::remove_dir_all(&tmp);
    cleanup(&mut sb_proc, &cfg_tmp);
    result
}
