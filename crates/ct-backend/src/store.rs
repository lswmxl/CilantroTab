//! 环境配置存储：taps.json 原子读写、编号计数器、端口分配、代理脱敏。
//! 与现版 store.py 逐项对齐（含 validate_tap 的全部回落规则）。

use crate::health;
use crate::paths;
use crate::persona;
use crate::util::{atomic_write_json, py_float, py_int, py_str, read_json, str_or, trunc, truthy};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::Mutex;

static LOCK: Mutex<()> = Mutex::new(());

pub const PORT_BASE: i64 = 18081;
pub const PORT_MAX: i64 = 18299;

const PLATFORMS: [&str; 3] = ["windows", "macos", "linux"];
const BRANDS: [&str; 4] = ["Chrome", "Edge", "Opera", "Vivaldi"];
const DPRS: [f64; 3] = [1.0, 1.25, 1.5];
const EXTRA_KEYS: [&str; 4] = ["id", "proxy_port", "created_at", "num"];

pub fn host_platform() -> &'static str {
    crate::paths::platform_key()
}

/// 宿主机 Windows build 号（RtlGetVersion，不受 GetVersionEx 兼容性谎报影响）。
/// 非 Windows / 探测失败返回 None，调用方留空不传、绝不猜。
pub fn host_windows_build() -> Option<u32> {
    #[cfg(target_os = "windows")]
    {
        use std::sync::OnceLock;
        static BUILD: OnceLock<Option<u32>> = OnceLock::new();
        *BUILD.get_or_init(|| {
            #[link(name = "ntdll")]
            unsafe extern "system" {
                fn RtlGetVersion(info: *mut u8) -> i32;
            }
            // RTL_OSVERSIONINFOW 共 284 字节：size/major/minor/build 各 u32 在头部
            let mut buf = [0u8; 284];
            buf[0..4].copy_from_slice(&284u32.to_le_bytes());
            let status = unsafe { RtlGetVersion(buf.as_mut_ptr()) };
            if status != 0 {
                return None;
            }
            let major = u32::from_le_bytes(buf[4..8].try_into().ok()?);
            let build = u32::from_le_bytes(buf[12..16].try_into().ok()?);
            if major == 10 && build > 0 {
                Some(build)
            } else {
                None
            }
        })
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// 宿主机 macOS 版本（如 "13.7.8"），读 SystemVersion.plist 的
/// ProductVersion 并归一为三段式（内核版本表同为 x.y.z，手填值
/// 亦原样透传）。非 macOS / 读取或格式异常返回 None，绝不猜。
pub fn host_macos_version() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        use std::sync::OnceLock;
        static VERSION: OnceLock<Option<String>> = OnceLock::new();
        VERSION
            .get_or_init(|| {
                let text = std::fs::read_to_string(
                    "/System/Library/CoreServices/SystemVersion.plist",
                )
                .ok()?;
                parse_macos_product_version(&text)
            })
            .clone()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// 从 SystemVersion.plist 文本提取 ProductVersion 并归一三段式。
pub fn parse_macos_product_version(plist: &str) -> Option<String> {
    let key = plist.find("<key>ProductVersion</key>")?;
    let rest = &plist[key..];
    let start = rest.find("<string>")? + "<string>".len();
    let end = rest[start..].find("</string>")? + start;
    let raw = rest[start..end].trim();
    let mut parts: Vec<&str> = raw.split('.').collect();
    if parts.is_empty() || parts.len() > 3 {
        return None;
    }
    if !parts
        .iter()
        .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    while parts.len() < 3 {
        parts.push("0");
    }
    Some(parts.join("."))
}

/// 有效系统版本解析（纯函数，启动/量测/体检三路共用）：
/// 手填非空永远优先；留空且模拟系统=宿主机时跟随——Win10 宿主机
/// （build<22000）传 "10"，Win11 维持留空（内核默认即 Win11 24H2，
/// 不传未经验证的 "11"）；macOS 传宿主机真实版本（留空时内核按
/// 种子抽 15.x/26.x，与宿主字体/系统对不上会被判虚拟机）；
/// Linux 本常为空，留空不传；跨系统留空不传；探测失败留空不传。
pub fn resolve_platform_version(
    platform: &str,
    manual: &str,
    host: &str,
    host_build: Option<u32>,
    host_macos: Option<&str>,
) -> Option<String> {
    let manual = manual.trim();
    if !manual.is_empty() {
        return Some(manual.to_string());
    }
    if platform != host {
        return None;
    }
    match platform {
        "windows" => match host_build {
            Some(b) if b < 22000 => Some("10".to_string()),
            _ => None,
        },
        "macos" => host_macos.map(|v| v.to_string()),
        _ => None,
    }
}

/// 环境的有效系统版本（按当前宿主机解析）。
pub fn effective_platform_version(tap: &Map<String, Value>) -> Option<String> {
    let platform = str_or(tap.get("platform").unwrap_or(&Value::Null), "");
    let manual = str_or(tap.get("platform_version").unwrap_or(&Value::Null), "");
    resolve_platform_version(
        &platform,
        &manual,
        host_platform(),
        host_windows_build(),
        host_macos_version().as_deref(),
    )
}

/// --fingerprint-platform-version 参数（无有效版本时 None，三路共用）。
pub fn platform_version_arg(tap: &Map<String, Value>) -> Option<String> {
    effective_platform_version(tap)
        .map(|v| format!("--fingerprint-platform-version={}", v))
}

fn defaults() -> Map<String, Value> {
    let mut m = Map::new();
    let mut ins = |k: &str, v: Value| {
        m.insert(k.to_string(), v);
    };
    ins("name", json!(""));
    ins("tags", json!([]));
    ins("group", json!(""));
    ins("note", json!(""));
    ins("favorite", json!(false));
    ins("last_opened", json!(0));
    ins("seed", json!(0));
    ins("platform", json!(host_platform()));
    ins("platform_version", json!(""));
    ins("brand", json!("Chrome"));
    ins("language", json!("en-US"));
    ins("timezone", json!("America/New_York"));
    ins("dpr", json!(1.0));
    ins("window", json!("maximized"));
    ins("proxy_link", json!(""));
    ins("extra_flags", json!(""));
    ins("noise_webgl", json!(true));
    ins("noise_canvas", json!(true));
    ins("noise_audio", json!(true));
    ins("noise_clientrects", json!(true));
    ins("noise_font", json!(true));
    ins("disable_webgpu", json!(false));
    ins("cpu_cores", json!(0));
    // GPU 规则档：存量环境无此字段，默认 148 保持原硬件身份；新建环境记 150
    ins("gpu_rule", json!(148));
    // 新建环境默认硬件加速：软件渲染（SwiftShader）会被检测站判为虚拟机；
    // 存量环境在 update_tap 里保留原值，不随默认值变化。
    ins("gpu_accel", json!("on"));
    ins("dnt", json!("default"));
    ins("webrtc_policy", json!("default"));
    ins("lang_follow", json!(true));
    ins("tz_follow", json!(true));
    ins("cdp_enabled", json!(false));
    ins("cdp_port", json!(0));
    ins("saved_tabs", json!([]));
    ins("persona", Value::Null);
    ins("health", Value::Null);
    m
}

/// 环境的 GPU 规则档：只有明确记 150 才走 150 规则，其余（含存量无字段）一律 148。
pub fn gpu_rule(tap: &Map<String, Value>) -> i64 {
    if int_field(tap.get("gpu_rule").unwrap_or(&Value::Null)) == 150 {
        150
    } else {
        148
    }
}

/// 品牌与 UA 版本参数（启动/量测/健康检查三路共用）。
/// 门控：已装内核不是 150.x 时只带品牌本身、不带 gpu-rule/brand-version，
/// 老实报 148（UA 报 150 而引擎 148 会被特性检测识破）。
/// 已装 150 时：老环境 gpu-rule=148 保硬件身份、UA 随内核升 150
/// （真人硬件不变升级浏览器）；新环境 gpu-rule=150。
/// Chrome 带构建号 150.0.7871.186；Edge 带真实 Edge 版本 150.0.4078.48
/// （补丁语义：--fingerprint-brand=edge 时 brand-version 即 Edg/ 后缀与
/// Client Hints 的 Edge 版本）；Opera/Vivaldi 补丁无默认版本表、
/// 无可核实的对应真实版本，只带品牌不带版本。
pub fn brand_version_args(tap: &Map<String, Value>) -> Vec<String> {
    brand_version_args_for(tap, crate::kernel::installed_is_150())
}

pub fn brand_version_args_for(tap: &Map<String, Value>, kernel_is_150: bool) -> Vec<String> {
    let brand = tap.get("brand").and_then(|v| v.as_str()).unwrap_or("");
    if !kernel_is_150 {
        if brand.is_empty() {
            return Vec::new();
        }
        return vec![format!("--fingerprint-brand={}", brand)];
    }
    let mut args = vec![format!("--fingerprint-gpu-rule={}", gpu_rule(tap))];
    if brand.is_empty() || brand.eq_ignore_ascii_case("chrome") {
        args.push("--fingerprint-brand=Chrome".to_string());
        args.push("--fingerprint-brand-version=150.0.7871.186".to_string());
    } else if brand.eq_ignore_ascii_case("edge") {
        args.push("--fingerprint-brand=Edge".to_string());
        args.push("--fingerprint-brand-version=150.0.4078.48".to_string());
    } else {
        args.push(format!("--fingerprint-brand={}", brand));
    }
    args
}

/// 内核进程的区域环境变量：Intl API 的默认区域取 ICU 默认值，
/// 跟随系统区域而非 --lang / intl.app_locale（台架实测：系统 zh-CN 时
/// --lang=en-GB 下 Intl 仍报 zh-CN，注入 LANG/LC_ALL 后跟随环境语言）。
/// 启动、量测、健康检查三条拉起内核的路径统一注入。
pub fn locale_env(tap: &Map<String, Value>) -> Vec<(String, String)> {
    let lang = tap
        .get("language")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if lang.is_empty() {
        return Vec::new();
    }
    // en-GB -> en_GB.UTF-8；已是下划线/带编码的原样归一
    let base = lang.split('.').next().unwrap_or(lang).replace('-', "_");
    let posix = format!("{}.UTF-8", base);
    let short = base.split('_').next().unwrap_or(&base);
    let language = if short == base {
        base.clone()
    } else {
        format!("{}:{}", base, short)
    };
    vec![
        ("LANG".to_string(), posix.clone()),
        ("LC_ALL".to_string(), posix),
        ("LANGUAGE".to_string(), language),
    ]
}

/// Python `int(v or 0)`，失败回 0。
fn int_field(v: &Value) -> i64 {
    if truthy(v) {
        py_int(v).unwrap_or(0)
    } else {
        0
    }
}

// ------------------------------------------------------------ 原始读写
fn load_raw() -> Vec<Value> {
    let f = paths::store_file();
    let file = if f.is_file() {
        f
    } else {
        let legacy = paths::legacy_store_file();
        if legacy.is_file() {
            legacy
        } else {
            return Vec::new();
        }
    };
    match read_json(&file) {
        Some(Value::Array(a)) => a.into_iter().filter(|v| v.is_object()).collect(),
        _ => Vec::new(),
    }
}

fn save_raw(taps: &[Value]) {
    paths::ensure_dirs();
    let v = Value::Array(taps.to_vec());
    let _ = atomic_write_json(&paths::store_file(), &v, true);
}

// ------------------------------------------------------------ 编号计数器
fn seq_file() -> std::path::PathBuf {
    paths::app_home().join("tap-seq.json")
}

fn read_seq() -> i64 {
    match read_json(&seq_file()) {
        Some(Value::Object(m)) => int_field(m.get("seq").unwrap_or(&Value::Null)),
        _ => 0,
    }
}

fn write_seq(n: i64) {
    paths::ensure_dirs();
    let _ = atomic_write_json(&seq_file(), &json!({ "seq": n }), false);
}

fn tap_num(e: &Map<String, Value>) -> i64 {
    int_field(e.get("num").unwrap_or(&Value::Null))
}

/// 给缺编号的存量环境按 (created_at, id) 顺序补号，计数器推到不低于
/// 现存最大号。有补号返回 true。
fn ensure_nums(taps: &mut [Value]) -> bool {
    let seq = read_seq();
    let mut nxt = seq;
    for e in taps.iter() {
        if let Some(o) = e.as_object() {
            nxt = nxt.max(tap_num(o));
        }
    }
    let mut idxs: Vec<usize> = taps
        .iter()
        .enumerate()
        .filter(|(_, e)| e.as_object().map(|o| tap_num(o) <= 0).unwrap_or(false))
        .map(|(i, _)| i)
        .collect();
    idxs.sort_by(|&a, &b| {
        let (oa, ob) = (taps[a].as_object().unwrap(), taps[b].as_object().unwrap());
        let ca = int_field(oa.get("created_at").unwrap_or(&Value::Null));
        let cb = int_field(ob.get("created_at").unwrap_or(&Value::Null));
        ca.cmp(&cb).then_with(|| {
            py_str(oa.get("id").unwrap_or(&Value::Null))
                .cmp(&py_str(ob.get("id").unwrap_or(&Value::Null)))
        })
    });
    let mut changed = false;
    for i in idxs {
        nxt += 1;
        if let Some(o) = taps[i].as_object_mut() {
            o.insert("num".into(), json!(nxt));
        }
        changed = true;
    }
    if nxt != seq {
        write_seq(nxt);
    }
    changed
}

pub fn get_tap_by_num(num: i64) -> Option<Value> {
    let _g = LOCK.lock().unwrap();
    let mut taps = load_raw();
    if ensure_nums(&mut taps) {
        save_raw(&taps);
    }
    if num <= 0 {
        return None;
    }
    taps.into_iter()
        .find(|e| e.as_object().map(|o| tap_num(o) == num).unwrap_or(false))
}

// ------------------------------------------------------------ 端口
fn port_free(port: i64) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port as u16)).is_ok()
}

fn allocate_port(used: &HashSet<i64>) -> Option<i64> {
    for port in PORT_BASE..=PORT_MAX {
        if !used.contains(&port) && port_free(port) {
            return Some(port);
        }
    }
    None
}

// ------------------------------------------------------------ 脱敏
/// 把代理链接脱敏成 scheme://***@host:port（vmess 显示 vmess://***，
/// 解析失败显示 ***）。
pub fn mask_proxy(link: &str) -> String {
    let link = link.trim();
    if link.is_empty() {
        return String::new();
    }
    if link.starts_with("vmess://") {
        return "vmess://***".to_string();
    }
    let pos = match link.find("://") {
        Some(p) => p,
        None => return "***".to_string(),
    };
    let scheme = link[..pos].to_lowercase();
    let rest = &link[pos + 3..];
    let auth_end = rest
        .find(|c| c == '/' || c == '?' || c == '#')
        .unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    let hostport = match authority.rfind('@') {
        Some(at) => &authority[at + 1..],
        None => authority,
    };
    let (host, port_suffix): (String, String) = if hostport.starts_with('[') {
        match hostport.find(']') {
            Some(end) => {
                let h = hostport[1..end].to_lowercase();
                let tail = &hostport[end + 1..];
                if let Some(p) = tail.strip_prefix(':') {
                    if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) {
                        (h, format!(":{}", p))
                    } else if p.is_empty() {
                        (h, String::new())
                    } else {
                        return "***".to_string();
                    }
                } else {
                    (h, String::new())
                }
            }
            None => return "***".to_string(),
        }
    } else if let Some(c) = hostport.rfind(':') {
        let tail = &hostport[c + 1..];
        if tail.is_empty() {
            (hostport[..c].to_lowercase(), String::new())
        } else if tail.chars().all(|ch| ch.is_ascii_digit()) {
            (hostport[..c].to_lowercase(), format!(":{}", tail))
        } else {
            return "***".to_string();
        }
    } else {
        (hostport.to_lowercase(), String::new())
    };
    if host.is_empty() {
        format!("{}://***", scheme)
    } else {
        format!("{}://***@{}{}", scheme, host, port_suffix)
    }
}

// ------------------------------------------------------------ 校验
/// 校验并补全环境配置，返回规范化后的对象。错误为 (状态码, 文案)。
pub fn validate_tap(data: &Map<String, Value>) -> Result<Value, (u16, String)> {
    let mut tap = defaults();
    let default_keys: Vec<String> = tap.keys().cloned().collect();
    for (k, v) in data.iter() {
        if default_keys.contains(k) || EXTRA_KEYS.contains(&k.as_str()) {
            tap.insert(k.clone(), v.clone());
        }
    }
    let err = |msg: &str| (400u16, msg.to_string());
    let get = |m: &Map<String, Value>, k: &str| m.get(k).cloned().unwrap_or(Value::Null);

    let mut num = int_field(&get(&tap, "num"));
    if num < 0 {
        num = 0;
    }
    tap.insert("num".into(), json!(num));

    let mut cdp_port = int_field(&get(&tap, "cdp_port"));
    if !(0..=65535).contains(&cdp_port) {
        cdp_port = 0;
    }
    tap.insert("cdp_port".into(), json!(cdp_port));

    if !data.contains_key("platform") {
        tap.insert("platform".into(), json!(host_platform()));
    }

    let name = str_or(&get(&tap, "name"), "").trim().to_string();
    if name.is_empty() {
        return Err(err("环境名称不能为空"));
    }
    tap.insert("name".into(), json!(name));

    // tags：字符串按中英文逗号切分；数组逐项转字符串；每项截 24 字、最多 8 个
    let raw_tags = get(&tap, "tags");
    let tag_items: Vec<String> = match &raw_tags {
        Value::String(s) => s
            .split(|c| c == ',' || c == '，')
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect(),
        Value::Array(a) => a.iter().map(|t| py_str(t)).collect(),
        Value::Object(o) => o.keys().cloned().collect(),
        _ => Vec::new(),
    };
    let tags: Vec<Value> = tag_items
        .into_iter()
        .map(|t| json!(trunc(&t, 24)))
        .take(8)
        .collect();
    tap.insert("tags".into(), Value::Array(tags));

    tap.insert(
        "group".into(),
        json!(trunc(str_or(&get(&tap, "group"), "").trim(), 24)),
    );
    tap.insert(
        "note".into(),
        json!(trunc(str_or(&get(&tap, "note"), "").trim(), 200)),
    );
    tap.insert("favorite".into(), json!(truthy(&get(&tap, "favorite"))));
    tap.insert("last_opened".into(), json!(int_field(&get(&tap, "last_opened"))));

    let seed_raw = get(&tap, "seed");
    let mut seed = if truthy(&seed_raw) {
        match py_int(&seed_raw) {
            Some(v) => v,
            None => return Err(err("指纹种子必须是整数")),
        }
    } else {
        0
    };
    if seed <= 0 {
        seed = rand::Rng::gen_range(&mut rand::thread_rng(), 10_000_000..100_000_000);
    }
    tap.insert("seed".into(), json!(seed));

    let platform = get(&tap, "platform");
    match platform.as_str() {
        Some(p) if PLATFORMS.contains(&p) => {}
        _ => return Err(err("模拟系统只能是 windows / macos / linux")),
    }
    let brand = get(&tap, "brand");
    if !matches!(brand.as_str(), Some(b) if BRANDS.contains(&b)) {
        tap.insert("brand".into(), json!("Chrome"));
    }
    tap.insert(
        "language".into(),
        json!(str_or(&get(&tap, "language"), "en-US").trim().to_string()),
    );
    tap.insert(
        "timezone".into(),
        json!(str_or(&get(&tap, "timezone"), "UTC").trim().to_string()),
    );
    let dpr_raw = get(&tap, "dpr");
    let mut dpr = if truthy(&dpr_raw) {
        py_float(&dpr_raw).unwrap_or(1.0)
    } else {
        1.0
    };
    if !DPRS.contains(&dpr) {
        dpr = 1.0;
    }
    tap.insert(
        "dpr".into(),
        serde_json::Number::from_f64(dpr).map(Value::Number).unwrap_or(json!(1.0)),
    );
    let mut window = str_or(&get(&tap, "window"), "maximized").trim().to_string();
    if window.is_empty() {
        window = "maximized".to_string();
    }
    tap.insert("window".into(), json!(window));
    tap.insert(
        "proxy_link".into(),
        json!(str_or(&get(&tap, "proxy_link"), "").trim().to_string()),
    );
    tap.insert(
        "extra_flags".into(),
        json!(str_or(&get(&tap, "extra_flags"), "").trim().to_string()),
    );
    for k in [
        "noise_webgl",
        "noise_canvas",
        "noise_audio",
        "noise_clientrects",
        "noise_font",
        "disable_webgpu",
    ] {
        let v = truthy(&get(&tap, k));
        tap.insert(k.into(), json!(v));
    }
    let rule = gpu_rule(&tap);
    tap.insert("gpu_rule".into(), json!(rule));
    let mut cpu = int_field(&get(&tap, "cpu_cores"));
    if !(0..=128).contains(&cpu) {
        cpu = 0;
    }
    tap.insert("cpu_cores".into(), json!(cpu));
    for k in ["gpu_accel", "dnt"] {
        let v = get(&tap, k);
        let ok = matches!(v.as_str(), Some("default") | Some("on") | Some("off"));
        if !ok {
            tap.insert(k.into(), json!("default"));
        }
    }
    if get(&tap, "gpu_accel").as_str() == Some("off") {
        tap.insert("gpu_accel".into(), json!("default"));
    }
    let wp = get(&tap, "webrtc_policy");
    if !matches!(wp.as_str(), Some("default") | Some("public") | Some("noudp")) {
        tap.insert("webrtc_policy".into(), json!("default"));
    }
    for k in ["lang_follow", "tz_follow", "cdp_enabled"] {
        let v = truthy(&get(&tap, k));
        tap.insert(k.into(), json!(v));
    }
    // saved_tabs：标签页快照（关窗恢复用），只留可恢复 scheme、上限 20 条
    let saved_tabs: Vec<Value> = match get(&tap, "saved_tabs") {
        Value::Array(a) => a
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
            .map(Value::String)
            .collect(),
        _ => Vec::new(),
    };
    tap.insert("saved_tabs".into(), Value::Array(saved_tabs));
    // persona：只认标准形状，规范化
    let p = get(&tap, "persona");
    if let Some(po) = p.as_object() {
        let status = if po.get("status").and_then(|v| v.as_str()) == Some("checking") {
            "checking"
        } else {
            "ready"
        };
        tap.insert(
            "persona".into(),
            json!({
                "gpu": trunc(&str_or(po.get("gpu").unwrap_or(&Value::Null), ""), 200),
                "mem": int_field(po.get("mem").unwrap_or(&Value::Null)),
                "audio": trunc(&str_or(po.get("audio").unwrap_or(&Value::Null), ""), 64),
                "cores": int_field(po.get("cores").unwrap_or(&Value::Null)),
                "source": trunc(&str_or(po.get("source").unwrap_or(&Value::Null), ""), 24),
                "status": status,
                "since": int_field(po.get("since").unwrap_or(&Value::Null)),
            }),
        );
    } else {
        tap.insert("persona".into(), Value::Null);
    }
    // health：只认标准形状，坏数据丢弃
    let h = get(&tap, "health");
    if h.is_object() {
        tap.insert("health".into(), health::normalize_record(&h));
    } else {
        tap.insert("health".into(), Value::Null);
    }
    Ok(Value::Object(tap))
}

// ------------------------------------------------------------ CRUD
pub fn list_taps() -> Vec<Value> {
    let _g = LOCK.lock().unwrap();
    let mut taps = load_raw();
    if ensure_nums(&mut taps) {
        save_raw(&taps);
    }
    taps
}

pub fn get_tap(tap_id: &str) -> Option<Value> {
    let _g = LOCK.lock().unwrap();
    load_raw()
        .into_iter()
        .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(tap_id))
}

pub fn create_tap(data: &Map<String, Value>) -> Result<Value, (u16, String)> {
    let _g = LOCK.lock().unwrap();
    let mut taps = load_raw();
    ensure_nums(&mut taps);
    let auto_seed = !truthy(data.get("seed").unwrap_or(&Value::Null));
    let mut tap = validate_tap(data)?;
    // 新建环境走 150 规则；调用方显式带 gpu_rule 时尊重其值（导入环境带 148）
    if !data.contains_key("gpu_rule") {
        tap.as_object_mut().unwrap().insert("gpu_rule".into(), json!(150));
    }
    let tap_obj = tap.as_object().unwrap().clone();
    // 指纹信号分配（与现版 create_tap 一致）
    let persona_val: Value = if auto_seed && persona::catalog_supported(&tap_obj) {
        let pinned = int_field(tap_obj.get("cpu_cores").unwrap_or(&Value::Null));
        match persona::allocate(&taps, pinned) {
            Some(alloc) => {
                let ao = alloc.as_object().unwrap();
                tap.as_object_mut()
                    .unwrap()
                    .insert("seed".into(), ao.get("seed").cloned().unwrap_or(Value::Null));
                if int_field(tap_obj.get("cpu_cores").unwrap_or(&Value::Null)) == 0 {
                    tap.as_object_mut().unwrap().insert(
                        "cpu_cores".into(),
                        ao.get("cores_override").cloned().unwrap_or(json!(0)),
                    );
                }
                ao.get("persona").cloned().unwrap_or(Value::Null)
            }
            None => json!({
                "status": "checking", "source": "auto",
                "since": crate::util::now_ts(),
            }),
        }
    } else {
        json!({
            "status": "checking",
            "source": if auto_seed { "auto" } else { "manual" },
            "since": crate::util::now_ts(),
        })
    };
    tap.as_object_mut().unwrap().insert("persona".into(), persona_val);

    // 编号只增不复用：id 与 num 共用同一序列，初值取
    // max(计数器, 现存 id 数字, 现存 num)，删掉的编号永不回填，
    // 否则新环境会命中旧档案目录、带回旧标签页/Cookie（隔离被打破）。
    // 残留的无主目录（旧版删除未清）也跳过，绝不继承。
    let existing: HashSet<String> = taps
        .iter()
        .filter_map(|e| e.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()))
        .collect();
    let mut n = read_seq();
    for e in taps.iter() {
        if let Some(o) = e.as_object() {
            n = n.max(tap_num(o));
            if let Some(id) = o.get("id").and_then(|v| v.as_str()) {
                if let Some(m) = tap_id_num(id) {
                    n = n.max(m);
                }
            }
        }
    }
    loop {
        n += 1;
        let cand = format!("tap-{:02}", n);
        if !existing.contains(&cand) && !paths::taps_dir().join(&cand).exists() {
            break;
        }
    }
    write_seq(n);
    tap.as_object_mut().unwrap().insert("num".into(), json!(n));
    let tap_id = format!("tap-{:02}", n);
    tap.as_object_mut().unwrap().insert("id".into(), json!(tap_id));
    let used: HashSet<i64> = taps
        .iter()
        .map(|e| int_field(e.get("proxy_port").unwrap_or(&Value::Null)))
        .collect();
    let port = match allocate_port(&used) {
        Some(p) => p,
        None => return Err((500, "本地代理端口已用尽".to_string())),
    };
    tap.as_object_mut().unwrap().insert("proxy_port".into(), json!(port));
    tap.as_object_mut()
        .unwrap()
        .insert("created_at".into(), json!(crate::util::now_ts()));
    taps.push(tap.clone());
    save_raw(&taps);
    let _ = std::fs::create_dir_all(paths::taps_dir().join(&tap_id).join("profile"));
    Ok(tap)
}

pub fn update_tap(tap_id: &str, data: &Map<String, Value>) -> Result<Value, (u16, String)> {
    let _g = LOCK.lock().unwrap();
    let mut taps = load_raw();
    let idx = taps
        .iter()
        .position(|e| e.get("id").and_then(|v| v.as_str()) == Some(tap_id))
        .ok_or((404u16, "环境不存在".to_string()))?;
    let stored = taps[idx].as_object().unwrap().clone();
    let mut merged = stored.clone();
    for (k, v) in data.iter() {
        merged.insert(k.clone(), v.clone());
    }
    // 新建默认值已改为硬件加速，但存量环境身份不动：旧记录缺字段/杂值
    // 原本等同软件渲染，编辑时未显式改 gpu_accel 就保留该语义。
    if !data.contains_key("gpu_accel")
        && !matches!(
            stored.get("gpu_accel").and_then(|v| v.as_str()),
            Some("default") | Some("on") | Some("off")
        )
    {
        merged.insert("gpu_accel".into(), json!("default"));
    }
    merged.insert("id".into(), json!(tap_id));
    for k in ["proxy_port", "created_at", "num"] {
        if let Some(v) = stored.get(k) {
            merged.insert(k.into(), v.clone());
        } else {
            merged.remove(k);
        }
    }
    let new_tap = validate_tap(&merged)?;
    let mut new_obj = new_tap.as_object().unwrap().clone();
    // 影响指纹信号映射的字段一改，旧 persona 作废重排量测（本阶段只标 checking）
    for f in ["seed", "platform", "platform_version", "cpu_cores"] {
        if new_obj.get(f) != stored.get(f) {
            new_obj.insert(
                "persona".into(),
                json!({
                    "status": "checking", "source": "edited",
                    "since": crate::util::now_ts(),
                }),
            );
            break;
        }
    }
    let out = Value::Object(new_obj);
    taps[idx] = out.clone();
    save_raw(&taps);
    Ok(out)
}

/// 环境 id 白名单：tap-<正整数>。删目录前必验，防路径穿越。
fn tap_id_num(tap_id: &str) -> Option<i64> {
    let rest = tap_id.strip_prefix("tap-")?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match rest.parse::<i64>() {
        Ok(n) if n > 0 => Some(n),
        _ => None,
    }
}

/// 删除环境档案目录整目录。目录不存在视为已删净；失败记日志返回
/// false，残留成为无主目录，由启动清理重试，绝不静默假装删净。
fn remove_tap_dir(tap_id: &str) -> bool {
    if tap_id_num(tap_id).is_none() {
        paths::slog(&format!("delete_tap: refuse bad id {tap_id:?}"));
        return false;
    }
    let dir = paths::taps_dir().join(tap_id);
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(e) => {
            paths::slog(&format!(
                "delete_tap: remove {} failed: {e} (startup cleanup will retry)",
                dir.display()
            ));
            false
        }
    }
}

pub fn delete_tap(tap_id: &str) {
    let _g = LOCK.lock().unwrap();
    let taps: Vec<Value> = load_raw()
        .into_iter()
        .filter(|e| e.get("id").and_then(|v| v.as_str()) != Some(tap_id))
        .collect();
    save_raw(&taps);
    // 记录删掉的同时删档案目录（调用方已先 stop 该环境）。
    // 删失败（文件占用等）不回滚记录：残留目录无主，启动清理重试；
    // 且新编号只增不复用，不会再被新环境命中。
    remove_tap_dir(tap_id);
}

/// 启动清理无主档案目录：taps_dir 下 tap-* 目录若 id 不在现存环境
/// 记录中，删除。仅在 prepare() 调用——此时本进程尚无环境在跑。
/// 清理失败只记日志，不阻断启动。返回删掉的目录数。
pub fn cleanup_orphan_tap_dirs() -> usize {
    let _g = LOCK.lock().unwrap();
    let alive: HashSet<String> = load_raw()
        .iter()
        .filter_map(|e| e.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()))
        .collect();
    let mut removed = 0;
    let entries = match std::fs::read_dir(paths::taps_dir()) {
        Ok(rd) => rd,
        Err(_) => return 0,
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if tap_id_num(&name).is_none() || alive.contains(&name) {
            continue;
        }
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) && remove_tap_dir(&name) {
            removed += 1;
        }
    }
    if removed > 0 {
        paths::slog(&format!("startup: removed {removed} orphan tap dir(s)"));
    }
    removed
}

/// 量测线程专用：直接写指纹信号记录，不走 validate/变更检测（避免自触发）。
/// rec 为 None 时写 null（与现版 set_persona(rec) 一致地原样落盘）。
pub fn set_persona(tap_id: &str, rec: Option<Value>) {
    let _g = LOCK.lock().unwrap();
    let mut taps = load_raw();
    for e in taps.iter_mut() {
        if e.get("id").and_then(|v| v.as_str()) == Some(tap_id) {
            e.as_object_mut()
                .unwrap()
                .insert("persona".into(), rec.unwrap_or(Value::Null));
            save_raw(&taps);
            return;
        }
    }
}

/// 环境档案目录（不存在则创建），与现版 store.profile_dir 一致。
pub fn profile_dir(tap_id: &str) -> std::path::PathBuf {
    let d = paths::taps_dir().join(tap_id).join("profile");
    let _ = std::fs::create_dir_all(&d);
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    // CILANTROTAB_HOME 是进程级环境变量，用它的测试须串行。
    static HOME_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn gpu_rule_defaults() {
        let _home_guard = HOME_LOCK.lock().unwrap();
        // 存量环境无字段 -> 148；明确 150 -> 150；杂值 -> 148
        assert_eq!(gpu_rule(&Map::new()), 148);
        let mut m = Map::new();
        m.insert("gpu_rule".into(), json!(150));
        assert_eq!(gpu_rule(&m), 150);
        m.insert("gpu_rule".into(), json!("150"));
        assert_eq!(gpu_rule(&m), 150);
        m.insert("gpu_rule".into(), json!(999));
        assert_eq!(gpu_rule(&m), 148);

        let home = std::env::temp_dir().join(format!("ct-test-{}", std::process::id()));
        std::env::set_var("CILANTROTAB_HOME", &home);
        // 新建环境默认 150
        let mut data = Map::new();
        data.insert("name".into(), json!("new-env"));
        let tap = create_tap(&data).unwrap();
        assert_eq!(tap.get("gpu_rule"), Some(&json!(150)));
        // 显式带 148（导入路径）尊重其值
        let mut data2 = Map::new();
        data2.insert("name".into(), json!("imported-env"));
        data2.insert("gpu_rule".into(), json!(148));
        let tap2 = create_tap(&data2).unwrap();
        assert_eq!(tap2.get("gpu_rule"), Some(&json!(148)));
        // 存量环境编辑保存后落 148
        let id = tap2.get("id").unwrap().as_str().unwrap().to_string();
        let mut edit = Map::new();
        edit.insert("note".into(), json!("x"));
        let updated = update_tap(&id, &edit).unwrap();
        assert_eq!(updated.get("gpu_rule"), Some(&json!(148)));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn gpu_accel_new_default_on_existing_preserved() {
        let _home_guard = HOME_LOCK.lock().unwrap();
        let home = std::env::temp_dir().join(format!("ct-test-gpu-accel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::env::set_var("CILANTROTAB_HOME", &home);

        // 新建未显式传 gpu_accel -> 硬件加速
        let mut data = Map::new();
        data.insert("name".into(), json!("new-env"));
        let tap = create_tap(&data).unwrap();
        assert_eq!(tap.get("gpu_accel"), Some(&json!("on")));

        // 存量显式软件渲染，编辑其它字段不被新默认值改掉
        let mut data2 = Map::new();
        data2.insert("name".into(), json!("existing-env"));
        data2.insert("gpu_accel".into(), json!("default"));
        let tap2 = create_tap(&data2).unwrap();
        let id2 = tap2.get("id").unwrap().as_str().unwrap().to_string();
        let mut edit = Map::new();
        edit.insert("note".into(), json!("x"));
        let updated = update_tap(&id2, &edit).unwrap();
        assert_eq!(updated.get("gpu_accel"), Some(&json!("default")));

        // 更旧的存量记录缺 gpu_accel 字段，原本等同软件渲染，编辑后仍保留
        let mut taps = load_raw();
        for tap in taps.iter_mut() {
            if tap.get("id").and_then(|v| v.as_str()) == Some(id2.as_str()) {
                tap.as_object_mut().unwrap().remove("gpu_accel");
            }
        }
        save_raw(&taps);
        let updated = update_tap(&id2, &edit).unwrap();
        assert_eq!(updated.get("gpu_accel"), Some(&json!("default")));

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn platform_version_follows_host_when_blank() {
        // 手填永远优先（含跨系统）
        assert_eq!(
            resolve_platform_version("windows", "10", "windows", Some(26100), None),
            Some("10".to_string())
        );
        assert_eq!(
            resolve_platform_version("linux", "6.1", "windows", Some(19045), None),
            Some("6.1".to_string())
        );
        // Win10 宿主机留空 -> 10；Win11 留空 -> 不传（内核默认）
        assert_eq!(
            resolve_platform_version("windows", "", "windows", Some(19045), None),
            Some("10".to_string())
        );
        assert_eq!(
            resolve_platform_version("windows", "", "windows", Some(26100), None),
            None
        );
        // 探测失败 -> 不传，绝不猜
        assert_eq!(resolve_platform_version("windows", "", "windows", None, None), None);
        // 跨系统留空 -> 不跟随
        assert_eq!(
            resolve_platform_version("windows", "", "linux", None, None),
            None
        );
        assert_eq!(
            resolve_platform_version("macos", "", "windows", Some(19045), None),
            None
        );
        // Linux 同系统留空 -> 不传；macOS 同系统留空 -> 跟随宿主版本
        assert_eq!(resolve_platform_version("linux", "", "linux", None, None), None);
        assert_eq!(
            resolve_platform_version("macos", "", "macos", None, Some("13.7.8")),
            Some("13.7.8".to_string())
        );
        // macOS 探测失败 -> 不传；跨系统模拟 macos 不跟随
        assert_eq!(resolve_platform_version("macos", "", "macos", None, None), None);
        assert_eq!(
            resolve_platform_version("macos", "", "windows", Some(26100), Some("13.7.8")),
            None
        );
        // plist 解析：三段原样、两段补 0、异常不猜
        let plist = "<key>ProductVersion</key>\n<string>13.7.8</string>";
        assert_eq!(parse_macos_product_version(plist).as_deref(), Some("13.7.8"));
        let plist2 = "<key>ProductVersion</key><string>15.3</string>";
        assert_eq!(parse_macos_product_version(plist2).as_deref(), Some("15.3.0"));
        assert_eq!(parse_macos_product_version("<string>13.7.8</string>"), None);
        let plist3 = "<key>ProductVersion</key><string>13.x</string>";
        assert_eq!(parse_macos_product_version(plist3), None);
        // 新建默认模拟系统 = 宿主机
        assert_eq!(
            defaults().get("platform"),
            Some(&json!(host_platform()))
        );
    }

    #[test]
    fn brand_version_args_gated_by_installed_kernel() {
        let mut m = Map::new();
        m.insert("gpu_rule".into(), json!(148));
        m.insert("brand".into(), json!("Chrome"));
        // 148 内核：不带 gpu-rule/brand-version，只带品牌，老实报 148
        assert_eq!(
            brand_version_args_for(&m, false),
            vec!["--fingerprint-brand=Chrome".to_string()]
        );
        assert!(brand_version_args_for(&Map::new(), false).is_empty());
        // 150 内核 + 老环境：GPU 148 档保硬件身份，UA 升 150
        let args = brand_version_args_for(&m, true);
        assert!(args.iter().any(|a| a == "--fingerprint-gpu-rule=148"));
        assert!(args
            .iter()
            .any(|a| a == "--fingerprint-brand-version=150.0.7871.186"));
        // 150 内核 + 新环境：GPU 150 档
        m.insert("gpu_rule".into(), json!(150));
        assert!(brand_version_args_for(&m, true)
            .iter()
            .any(|a| a == "--fingerprint-gpu-rule=150"));
        // Edge 带真实 Edge 版本；Opera 只带品牌
        m.insert("brand".into(), json!("Edge"));
        let args = brand_version_args_for(&m, true);
        assert!(args.iter().any(|a| a == "--fingerprint-brand=Edge"));
        assert!(args
            .iter()
            .any(|a| a == "--fingerprint-brand-version=150.0.4078.48"));
        m.insert("brand".into(), json!("Opera"));
        let args = brand_version_args_for(&m, true);
        assert!(args.iter().any(|a| a == "--fingerprint-brand=Opera"));
        assert!(!args.iter().any(|a| a.starts_with("--fingerprint-brand-version")));
    }

    #[test]
    fn delete_removes_profile_and_id_not_reused() {
        let _home_guard = HOME_LOCK.lock().unwrap();
        let home = std::env::temp_dir().join(format!("ct-test-del-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::env::set_var("CILANTROTAB_HOME", &home);

        let mk = |name: &str| {
            let mut d = Map::new();
            d.insert("name".into(), json!(name));
            create_tap(&d).unwrap()
        };
        let a = mk("a");
        let a_id = a.get("id").unwrap().as_str().unwrap().to_string();
        // 模拟旧环境档案内容（标签页/Cookie 落盘处）
        let marker = paths::taps_dir().join(&a_id).join("profile").join("Cookies");
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, b"old").unwrap();

        delete_tap(&a_id);
        assert!(!paths::taps_dir().join(&a_id).exists(), "档案目录应随删除清掉");
        assert!(get_tap(&a_id).is_none());

        // 删后新建：编号不复用，档案为空
        let b = mk("b");
        let b_id = b.get("id").unwrap().as_str().unwrap().to_string();
        assert_ne!(b_id, a_id);
        assert!(tap_id_num(&b_id).unwrap() > tap_id_num(&a_id).unwrap());
        let b_profile = paths::taps_dir().join(&b_id).join("profile");
        assert!(!b_profile.join("Cookies").exists());

        // 无主目录启动清理：现存环境目录保留，无主/非法名不动活的
        let orphan = paths::taps_dir().join("tap-999").join("profile");
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::write(orphan.join("Cookies"), b"x").unwrap();
        let stray = paths::taps_dir().join("not-a-tap");
        std::fs::create_dir_all(&stray).unwrap();
        assert_eq!(cleanup_orphan_tap_dirs(), 1);
        assert!(!paths::taps_dir().join("tap-999").exists());
        assert!(paths::taps_dir().join(&b_id).exists(), "现存环境目录不能误删");
        assert!(stray.exists(), "非 tap-* 目录不归清理管");

        // 路径穿越 id 拒绝删目录
        assert!(!remove_tap_dir("../tap-01"));
        assert!(!remove_tap_dir("tap-"));
        assert!(!remove_tap_dir("tap-0"));
        assert!(paths::taps_dir().join(&b_id).exists());

        // 存量 id 不撞：计数器落后于现存最大 id 时新号在其后
        write_seq(1);
        let c = mk("c");
        let c_id = c.get("id").unwrap().as_str().unwrap().to_string();
        assert!(tap_id_num(&c_id).unwrap() > tap_id_num(&b_id).unwrap());

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn locale_env_follows_language() {
        assert!(locale_env(&Map::new()).is_empty());
        let mut m = Map::new();
        m.insert("language".into(), json!("en-GB"));
        let env = locale_env(&m);
        assert!(env.contains(&("LANG".to_string(), "en_GB.UTF-8".to_string())));
        assert!(env.contains(&("LC_ALL".to_string(), "en_GB.UTF-8".to_string())));
        assert!(env.contains(&("LANGUAGE".to_string(), "en_GB:en".to_string())));
        m.insert("language".into(), json!("de"));
        let env = locale_env(&m);
        assert!(env.contains(&("LANG".to_string(), "de.UTF-8".to_string())));
        assert!(env.contains(&("LANGUAGE".to_string(), "de".to_string())));
    }
}
