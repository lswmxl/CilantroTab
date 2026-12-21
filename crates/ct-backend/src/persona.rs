//! 指纹信号分配（persona）：目录查表分配、信号键、effective 状态。
//! 与现版 persona.py 的 allocate / key_of / effective_status / catalog_supported
//! 逐行对齐；量测（measure_tap，无头启动内核）属下一阶段，本阶段未实现。

use crate::paths;
use crate::util::{now_ts, py_int_or0};
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

pub const CHECK_DEADLINE: i64 = 10; // checking 硬上限（秒）

fn load_catalog(file: &str) -> Option<Value> {
    let p = paths::resource_dir().join(file);
    let text = std::fs::read_to_string(p).ok()?;
    let data: Value = serde_json::from_str(&text).ok()?;
    if !data.is_object() || data.get("buckets").map(|b| b.is_array()).unwrap_or(false) == false {
        return None;
    }
    if data
        .get("buckets")
        .and_then(|b| b.as_array())
        .map(|a| a.is_empty())
        .unwrap_or(true)
    {
        return None;
    }
    Some(data)
}

/// 双目录：已装 150 内核用 150 目录（mem 归一 8），装 148 用旧目录。
/// 两份各缓存一份、每次按已装版本选，运行中升级内核后新建环境即切目录。
fn catalog() -> Option<&'static Value> {
    static CAT148: OnceLock<Option<Value>> = OnceLock::new();
    static CAT150: OnceLock<Option<Value>> = OnceLock::new();
    if crate::kernel::installed_is_150() {
        CAT150
            .get_or_init(|| load_catalog("persona_catalog_150.json"))
            .as_ref()
            .or_else(|| CAT148.get_or_init(|| load_catalog("persona_catalog.json")).as_ref())
    } else {
        CAT148
            .get_or_init(|| load_catalog("persona_catalog.json"))
            .as_ref()
    }
}

/// 目录只覆盖默认映射：windows 平台 + 系统版本留空。
pub fn catalog_supported(tap: &Map<String, Value>) -> bool {
    tap.get("platform").and_then(|v| v.as_str()) == Some("windows")
        && tap
            .get("platform_version")
            .map(|v| crate::util::str_or(v, "").trim().is_empty())
            .unwrap_or(true)
}

/// 指纹信号唯一键：显卡|内存|音频|核数。没量到显卡的记录不参与占用。
pub fn key_of(persona: &Value) -> Option<String> {
    let p = persona.as_object()?;
    if p.get("status").and_then(|v| v.as_str()) != Some("ready") {
        return None;
    }
    let gpu = p.get("gpu").map(|v| crate::util::str_or(v, "")).unwrap_or_default();
    if gpu.is_empty() {
        return None;
    }
    Some(format!(
        "{}|{}|{}|{}",
        gpu,
        py_int_or0(p.get("mem").unwrap_or(&Value::Null)),
        p.get("audio").map(|v| crate::util::str_or(v, "")).unwrap_or_default(),
        py_int_or0(p.get("cores").unwrap_or(&Value::Null))
    ))
}

/// checking 超过硬上限即视为 ready（放行）。
pub fn effective_status(tap: &Map<String, Value>) -> String {
    let p = match tap.get("persona").and_then(|v| v.as_object()) {
        Some(p) => p,
        None => return "ready".to_string(),
    };
    if p.get("status").and_then(|v| v.as_str()) != Some("checking") {
        return "ready".to_string();
    }
    let since = py_int_or0(p.get("since").unwrap_or(&Value::Null));
    if since != 0 && now_ts() - since > CHECK_DEADLINE {
        return "ready".to_string();
    }
    "checking".to_string()
}

// 量测时读四项信号的脚本（与现版 persona.py 的 COLLECT_JS 逐字一致，
// 亦与出厂扫描同算法同口径——规格第 238 条红线，不得改动）
pub const COLLECT_JS: &str = r#"(async () => {
  const H = (s) => { let h1=0xdeadbeef, h2=0x41c6ce57; const str=String(s); for(let i=0;i<str.length;i++){const ch=str.charCodeAt(i); h1=Math.imul(h1^ch,2654435761); h2=Math.imul(h2^ch,1597334677);} h1=Math.imul(h1^(h1>>>16),2246822507)^Math.imul(h2^(h2>>>13),3266489909); h2=Math.imul(h2^(h2>>>16),2246822507)^Math.imul(h1^(h1>>>13),3266489909); return (h2>>>0).toString(16).padStart(8,'0')+(h1>>>0).toString(16).padStart(8,'0'); };
  let renderer = '';
  try {
    const gl = document.createElement('canvas').getContext('webgl');
    const ext = gl.getExtension('WEBGL_debug_renderer_info');
    renderer = ext ? gl.getParameter(ext.UNMASKED_RENDERER_WEBGL) : gl.getParameter(gl.RENDERER);
  } catch(e) { renderer = ''; }
  let audioHash = '';
  try {
    const oc = new OfflineAudioContext(1, 5000, 44100);
    const osc = oc.createOscillator(); osc.type='triangle'; osc.frequency.value=10000;
    const comp = oc.createDynamicsCompressor();
    osc.connect(comp); comp.connect(oc.destination); osc.start(0);
    const buf = await oc.startRendering();
    const d = buf.getChannelData(0); let s=0; for(let i=0;i<d.length;i++) s+=Math.abs(d[i]);
    audioHash = H(s.toPrecision(15));
  } catch(e) { audioHash = ''; }
  return { gpu: renderer, mem: navigator.deviceMemory || 0,
           cores: navigator.hardwareConcurrency || 0, audio: audioHash };
})()"#;

/// 无头启动一次内核（临时档案，不碰环境自身数据），读回四项指纹信号。
/// 与现版 measure_tap 对齐：内核定位用内置清单（现版默认参数即如此）。
pub fn measure_tap(tap: &Map<String, Value>, base_url: &str) -> Result<Value, String> {
    use std::process::{Command, Stdio};
    let exe = crate::kernel::chrome_exe_builtin()
        .ok_or_else(|| "内核未安装，无法量测指纹信号".to_string())?;
    let port = crate::cdp::pick_port(0);
    let tmp = std::env::temp_dir().join(format!(
        "ct-persona-{}-{}",
        std::process::id(),
        crate::util::now_ts()
    ));
    let _ = std::fs::create_dir_all(&tmp);
    let seed = py_int_or0(tap.get("seed").unwrap_or(&Value::Null));
    let platform = crate::util::str_or(tap.get("platform").unwrap_or(&Value::Null), "");
    let mut args: Vec<String> = vec![
        exe.to_string_lossy().to_string(),
        "--headless=new".into(),
        format!("--user-data-dir={}", tmp.to_string_lossy()),
        format!("--fingerprint={}", seed),
        format!("--fingerprint-platform={}", platform),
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
    if tap.get("gpu_accel").and_then(|v| v.as_str()) != Some("on") {
        args.push("--disable-gpu".into());
        args.push("--enable-unsafe-swiftshader".into());
    }
    if let Some(arg) = crate::store::platform_version_arg(tap) {
        args.push(arg);
    }
    let cores = py_int_or0(tap.get("cpu_cores").unwrap_or(&Value::Null));
    if cores > 0 {
        args.push(format!("--fingerprint-hardware-concurrency={}", cores));
    }
    let extra = crate::util::str_or(tap.get("extra_flags").unwrap_or(&Value::Null), "");
    if !extra.trim().is_empty() {
        args.extend(crate::util::shlex_split(extra.trim(), true));
    }
    args.push(base_url.to_string());
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..])
        .envs(crate::store::locale_env(tap))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::procutil::configure_spawn(&mut cmd, false);
    let mut proc = cmd.spawn().map_err(|e| e.to_string())?;
    let result = (|| -> Result<Value, String> {
        if !crate::cdp::wait_ready(port, 32) {
            return Err("量测浏览器未就绪".to_string());
        }
        let mut client = crate::cdp::Cdp::new(port);
        let r = (|| -> Result<Value, String> {
            client.connect()?;
            client.call("Runtime.enable", None)?;
            std::thread::sleep(std::time::Duration::from_millis(900));
            client.call(
                "Runtime.evaluate",
                Some(json!({
                    "expression": COLLECT_JS, "returnByValue": true, "awaitPromise": true,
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
        let gpu = crate::util::str_or(val.get("gpu").unwrap_or(&Value::Null), "");
        if val.is_null() || gpu.is_empty() {
            return Err("量测未读到显卡信号".to_string());
        }
        Ok(json!({
            "gpu": gpu,
            "mem": crate::util::py_int(val.get("mem").unwrap_or(&Value::Null)).unwrap_or(0),
            "audio": crate::util::str_or(val.get("audio").unwrap_or(&Value::Null), ""),
            "cores": crate::util::py_int(val.get("cores").unwrap_or(&Value::Null)).unwrap_or(0),
        }))
    })();
    crate::procutil::terminate_child(&mut proc);
    if !crate::procutil::wait_timeout(&mut proc, std::time::Duration::from_secs(5)) {
        let _ = proc.kill();
    }
    let _ = std::fs::remove_dir_all(&tmp);
    result
}

fn persona_rec(bucket: &Map<String, Value>, cores: i64, now: i64) -> Value {
    json!({
        "gpu": bucket.get("gpu").cloned().unwrap_or(Value::Null),
        "mem": bucket.get("mem").cloned().unwrap_or(Value::Null),
        "audio": bucket.get("audio").cloned().unwrap_or(Value::Null),
        "cores": cores,
        "source": "catalog",
        "status": "ready",
        "since": now,
    })
}

/// 从目录里发一个没被占用的组合。规则与现版 allocate 完全一致：
/// 已占用种子绝不复发；第一遍发天然组合；第二遍同桶换核数；
/// pinned_cores > 0 时按用户核数找没人占的桶。耗尽/无目录返回 None。
pub fn allocate(taps: &[Value], pinned_cores: i64) -> Option<Value> {
    allocate_from(catalog()?, taps, pinned_cores)
}

fn allocate_from(cat: &Value, taps: &[Value], pinned_cores: i64) -> Option<Value> {
    let buckets = cat.get("buckets")?.as_array()?;
    let mut used_keys: std::collections::HashSet<String> = Default::default();
    let mut used_seeds: std::collections::HashSet<i64> = Default::default();
    for t in taps {
        if let Some(o) = t.as_object() {
            if let Some(k) = key_of(o.get("persona").unwrap_or(&Value::Null)) {
                // 150 内核 deviceMemory 恒 8：老环境登记的 mem（16/32）归一为 8
                // 一并占用，防新分配的实际信号与老环境撞车。
                if let Some(p) = o.get("persona").and_then(|v| v.as_object()) {
                    used_keys.insert(format!(
                        "{}|8|{}|{}",
                        crate::util::str_or(p.get("gpu").unwrap_or(&Value::Null), ""),
                        crate::util::str_or(p.get("audio").unwrap_or(&Value::Null), ""),
                        py_int_or0(p.get("cores").unwrap_or(&Value::Null))
                    ));
                }
                used_keys.insert(k);
            }
            let s = py_int_or0(o.get("seed").unwrap_or(&Value::Null));
            if s != 0 {
                used_seeds.insert(s);
            }
        }
    }
    let now = now_ts();

    if pinned_cores > 0 {
        for bucket in buckets {
            let b = bucket.as_object()?;
            let k = format!(
                "{}|{}|{}|{}",
                crate::util::str_or(b.get("gpu").unwrap_or(&Value::Null), ""),
                py_int_or0(b.get("mem").unwrap_or(&Value::Null)),
                crate::util::str_or(b.get("audio").unwrap_or(&Value::Null), ""),
                pinned_cores
            );
            if used_keys.contains(&k) {
                continue;
            }
            let free = b
                .get("seeds")
                .and_then(|s| s.as_array())
                .and_then(|arr| {
                    arr.iter().find(|r| {
                        !used_seeds.contains(&py_int_or0(r.get("seed").unwrap_or(&Value::Null)))
                    })
                });
            if let Some(rec) = free {
                return Some(json!({
                    "seed": rec.get("seed").cloned().unwrap_or(Value::Null),
                    "cores_override": pinned_cores,
                    "persona": persona_rec(b, pinned_cores, now),
                }));
            }
        }
        return None;
    }

    // 第一遍：种子的天然组合没被占用，直接发
    for bucket in buckets {
        let b = bucket.as_object()?;
        let seeds = b.get("seeds").and_then(|s| s.as_array()).cloned().unwrap_or_default();
        for rec in &seeds {
            let seed = py_int_or0(rec.get("seed").unwrap_or(&Value::Null));
            if used_seeds.contains(&seed) {
                continue;
            }
            let cores = py_int_or0(rec.get("cores").unwrap_or(&Value::Null));
            let k = format!(
                "{}|{}|{}|{}",
                crate::util::str_or(b.get("gpu").unwrap_or(&Value::Null), ""),
                py_int_or0(b.get("mem").unwrap_or(&Value::Null)),
                crate::util::str_or(b.get("audio").unwrap_or(&Value::Null), ""),
                cores
            );
            if !used_keys.contains(&k) {
                return Some(json!({
                    "seed": seed,
                    "cores_override": 0,
                    "persona": persona_rec(b, cores, now),
                }));
            }
        }
    }
    // 第二遍：桶还在，只是天然核数被占满——换一个没人用的核数
    let pool: Vec<i64> = cat
        .get("cores_pool")
        .and_then(|p| p.as_array())
        .map(|a| a.iter().map(|v| py_int_or0(v)).collect())
        .unwrap_or_default();
    for bucket in buckets {
        let b = bucket.as_object()?;
        let prefix = format!(
            "{}|{}|{}|",
            crate::util::str_or(b.get("gpu").unwrap_or(&Value::Null), ""),
            py_int_or0(b.get("mem").unwrap_or(&Value::Null)),
            crate::util::str_or(b.get("audio").unwrap_or(&Value::Null), "")
        );
        let taken: std::collections::HashSet<String> = used_keys
            .iter()
            .filter_map(|k| k.strip_prefix(&prefix).map(|s| s.to_string()))
            .collect();
        let free_seed = b
            .get("seeds")
            .and_then(|s| s.as_array())
            .and_then(|arr| {
                arr.iter().find(|r| {
                    !used_seeds.contains(&py_int_or0(r.get("seed").unwrap_or(&Value::Null)))
                })
            });
        if free_seed.is_none() {
            continue;
        }
        for c in &pool {
            if !taken.contains(&c.to_string()) {
                return Some(json!({
                    "seed": free_seed.unwrap().get("seed").cloned().unwrap_or(Value::Null),
                    "cores_override": c,
                    "persona": persona_rec(b, *c, now),
                }));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(file: &str) -> Value {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../resources")
            .join(file);
        serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
    }

    #[test]
    fn catalog150_natural_87_and_allocate_30_no_collision() {
        let cat = load("persona_catalog_150.json");
        assert_eq!(cat["kernel"], "150.0.7871.186");
        let buckets = cat["buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 87);
        assert!(buckets.iter().all(|b| b["mem"] == 8));
        // 连建 30 个：key 与 seed 两两不撞
        let mut taps: Vec<Value> = Vec::new();
        let mut keys = std::collections::HashSet::new();
        let mut seeds = std::collections::HashSet::new();
        for _ in 0..30 {
            let a = allocate_from(&cat, &taps, 0).expect("allocate");
            let seed = a["seed"].as_i64().unwrap();
            assert!(seeds.insert(seed), "seed collision {seed}");
            let k = key_of(&a["persona"]).unwrap();
            assert!(keys.insert(k.clone()), "key collision {k}");
            taps.push(json!({"seed": seed, "persona": a["persona"]}));
        }
    }

    #[test]
    fn old_env_mem_normalized_blocks_collision() {
        let cat = load("persona_catalog_150.json");
        // 老环境登记 mem=32、同 gpu/audio/cores 与 150 目录首桶天然组合一致时，
        // 该组合不得再发给新环境。
        let b = &cat["buckets"][0];
        let seed0 = b["seeds"][0]["seed"].as_i64().unwrap();
        let cores0 = b["seeds"][0]["cores"].as_i64().unwrap();
        let taps = vec![json!({
            "seed": 42424242,
            "persona": {"gpu": b["gpu"], "mem": 32, "audio": b["audio"],
                        "cores": cores0, "status": "ready"}
        })];
        let a = allocate_from(&cat, &taps, 0).expect("allocate");
        assert_ne!(a["seed"].as_i64().unwrap(), seed0);
    }
}
